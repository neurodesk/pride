#!/usr/bin/env python3
"""Verify DOSMA Python vs. Rust tract-onnx parity for `apps/qiba-msk` and emit PARITY-FIXTURE.json.

Executes BOTH `pride-runner self-check` (proving `tract-onnx` loads and executes the pinned ONNX
model) AND live `pride-runner replay --input-dir` on the pinned model, then compares the Rust
`S01_IM_*.dcm` cartilage segmentation against a DOSMA Python reference label map in verified
physical DICOM LPS coordinates (supporting axis permutations/flips such as nibabel RAS vs. DICOM
LPS while rejecting translations, spacing mismatches, or unaligned grids fail-closed).

Produces and validates the exact JSON schema enforced by `scripts/build-bundle.ps1`
(`Assert-ValidParityFixture`):
  - schema_version: integer >= 1
  - model_sha256: 64-character lowercase SHA-256 of `models/goyal_sagittal.onnx`
  - status: "passed"
  - rust_tract_onnx_verified: true
  - replay_metrics_present: true
  - spatial_alignment_verified: true
  - min_cartilage_dice: float in [0.99, 1.0]

Pure Python standard library (zero third-party runtime dependencies).
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
from datetime import datetime, timezone
import gzip
import hashlib
import json
import math
from pathlib import Path
import re
import shutil
import struct
import subprocess
import sys
import tempfile

SCHEMA_VERSION = 1
DEFAULT_MIN_DICE = 0.99
VOXEL_ALIGN_TOL = 0.05
DET_UNIT_TOL = 1e-3
DOSMA_COMPARTMENTS: tuple[tuple[int, str], ...] = (
    (1, "PC"),
    (2, "FC"),
    (3, "MTC"),
    (4, "LTC"),
)
HEX64_RE = re.compile(r"^[0-9a-fA-F]{64}$")


class ParityError(RuntimeError):
    """Raised when parity verification or fixture validation fails."""


@dataclass(frozen=True)
class LabelVolume:
    """3D discrete label volume with verified 4x4 voxel-to-physical DICOM LPS affine."""

    shape: tuple[int, int, int]  # (nx, ny, nz)
    labels: list[int]  # flat x-fastest: idx = z * (nx * ny) + y * nx + x
    lps_affine: tuple[tuple[float, float, float, float], ...]  # 4x4 voxel -> LPS mm

    def voxel(self, x: int, y: int, z: int) -> int:
        nx, ny, _ = self.shape
        return self.labels[(z * ny + y) * nx + x]


def sha256_file(path: Path) -> str:
    """Compute lowercase hexadecimal SHA-256 digest of a file."""
    h = hashlib.sha256()
    with path.open("rb") as fh:
        while True:
            chunk = fh.read(1024 * 1024)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest().lower()


def _mat4_mul(
    a: tuple[tuple[float, float, float, float], ...],
    b: tuple[tuple[float, float, float, float], ...],
) -> tuple[tuple[float, float, float, float], ...]:
    out = []
    for r in range(4):
        row = []
        for c in range(4):
            row.append(sum(a[r][k] * b[k][c] for k in range(4)))
        out.append((row[0], row[1], row[2], row[3]))
    return tuple(out)


def _det3(m: tuple[tuple[float, float, float, float], ...]) -> float:
    return (
        m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
        - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0])
    )


def _inv_affine(
    m: tuple[tuple[float, float, float, float], ...],
) -> tuple[tuple[float, float, float, float], ...]:
    det = _det3(m)
    if not math.isfinite(det) or abs(det) <= 1e-12:
        raise ParityError(f"Singular or degenerate 4x4 affine matrix (det={det})")
    a, b, c = m[0][0], m[0][1], m[0][2]
    d, e, f = m[1][0], m[1][1], m[1][2]
    g, h, i = m[2][0], m[2][1], m[2][2]
    inv3 = (
        ((e * i - f * h) / det, (c * h - b * i) / det, (b * f - c * e) / det),
        ((f * g - d * i) / det, (a * i - c * g) / det, (c * d - a * f) / det),
        ((d * h - e * g) / det, (b * g - a * h) / det, (a * e - b * d) / det),
    )
    tx, ty, tz = m[0][3], m[1][3], m[2][3]
    itx = -(inv3[0][0] * tx + inv3[0][1] * ty + inv3[0][2] * tz)
    ity = -(inv3[1][0] * tx + inv3[1][1] * ty + inv3[1][2] * tz)
    itz = -(inv3[2][0] * tx + inv3[2][1] * ty + inv3[2][2] * tz)
    return (
        (inv3[0][0], inv3[0][1], inv3[0][2], itx),
        (inv3[1][0], inv3[1][1], inv3[1][2], ity),
        (inv3[2][0], inv3[2][1], inv3[2][2], itz),
        (0.0, 0.0, 0.0, 1.0),
    )


def _ras_to_lps_affine(
    ras: tuple[tuple[float, float, float, float], ...],
) -> tuple[tuple[float, float, float, float], ...]:
    return (
        (-ras[0][0], -ras[0][1], -ras[0][2], -ras[0][3]),
        (-ras[1][0], -ras[1][1], -ras[1][2], -ras[1][3]),
        (ras[2][0], ras[2][1], ras[2][2], ras[2][3]),
        (0.0, 0.0, 0.0, 1.0),
    )


def _nifti_qform_ras(header: bytes, endian: str) -> tuple[tuple[float, float, float, float], ...]:
    pixdim = struct.unpack(f"{endian}8f", header[76:108])
    qfac = -1.0 if pixdim[0] < 0.0 else 1.0
    dx, dy, dz = float(pixdim[1]), float(pixdim[2]), float(pixdim[3]) * qfac
    qb, qc, qd, qx, qy, qz = struct.unpack(f"{endian}6f", header[256:280])
    a_sq = max(0.0, 1.0 - (qb * qb + qc * qc + qd * qd))
    qa = math.sqrt(a_sq)
    r00 = qa * qa + qb * qb - qc * qc - qd * qd
    r01 = 2.0 * (qb * qc - qa * qd)
    r02 = 2.0 * (qb * qd + qa * qc)
    r10 = 2.0 * (qb * qc + qa * qd)
    r11 = qa * qa + qc * qc - qb * qb - qd * qd
    r12 = 2.0 * (qc * qd - qa * qb)
    r20 = 2.0 * (qb * qd - qa * qc)
    r21 = 2.0 * (qc * qd + qa * qb)
    r22 = qa * qa + qd * qd - qb * qb - qc * qc
    return (
        (r00 * dx, r01 * dy, r02 * dz, float(qx)),
        (r10 * dx, r11 * dy, r12 * dz, float(qy)),
        (r20 * dx, r21 * dy, r22 * dz, float(qz)),
        (0.0, 0.0, 0.0, 1.0),
    )


def _read_nifti_volume(path: Path) -> LabelVolume:
    """Read a single-file 3D NIfTI-1 (.nii or .nii.gz) label volume and its LPS affine."""
    opener = gzip.open if path.name.lower().endswith(".nii.gz") else open
    with opener(path, "rb") as fh:
        header = fh.read(348)
        if len(header) < 348:
            raise ParityError(f"Truncated NIfTI-1 header in {path}")
        magic = header[344:348]
        if magic != b"n+1\x00":
            raise ParityError(
                f"Unsupported NIfTI-1 magic in {path}: {magic!r} (only single-file n+1 NIfTI-1 is supported)"
            )
        sizeof_hdr_le = struct.unpack("<i", header[0:4])[0]
        sizeof_hdr_be = struct.unpack(">i", header[0:4])[0]
        if sizeof_hdr_le == 348:
            endian = "<"
        elif sizeof_hdr_be == 348:
            endian = ">"
        else:
            raise ParityError(f"Invalid NIfTI-1 sizeof_hdr in {path}")

        dims = struct.unpack(f"{endian}8h", header[40:56])
        ndim = dims[0]
        if ndim < 3 or (ndim >= 4 and any(d > 1 for d in dims[4 : ndim + 1])):
            raise ParityError(f"Expected 3D NIfTI label volume in {path}, got dims={dims[: ndim + 1]}")
        nx, ny, nz = dims[1], dims[2], dims[3]
        if nx <= 0 or ny <= 0 or nz <= 0:
            raise ParityError(f"Non-positive NIfTI dimensions {(nx, ny, nz)} in {path}")

        qform_code, sform_code = struct.unpack(f"{endian}2h", header[252:256])
        if sform_code > 0:
            sx = struct.unpack(f"{endian}4f", header[280:296])
            sy = struct.unpack(f"{endian}4f", header[296:312])
            sz = struct.unpack(f"{endian}4f", header[312:328])
            ras_aff = (
                (float(sx[0]), float(sx[1]), float(sx[2]), float(sx[3])),
                (float(sy[0]), float(sy[1]), float(sy[2]), float(sy[3])),
                (float(sz[0]), float(sz[1]), float(sz[2]), float(sz[3])),
                (0.0, 0.0, 0.0, 1.0),
            )
        elif qform_code > 0:
            ras_aff = _nifti_qform_ras(header, endian)
        else:
            raise ParityError(
                f"NIfTI label volume {path} has uncoded geometry (sform_code={sform_code}, qform_code={qform_code})"
            )

        # Apply NIfTI spatial unit scaling (xyzt_units bits 0..2: 1=m, 2=mm, 3=um).
        xyzt_units = header[123] & 0x07
        if xyzt_units == 1:
            unit_scale = 1000.0
        elif xyzt_units in (0, 2):
            unit_scale = 1.0
        elif xyzt_units == 3:
            unit_scale = 0.001
        else:
            raise ParityError(f"Unsupported NIfTI spatial unit code {xyzt_units} in {path}")
        if unit_scale != 1.0:
            ras_aff = (
                tuple(v * unit_scale for v in ras_aff[0]),  # type: ignore[misc]
                tuple(v * unit_scale for v in ras_aff[1]),  # type: ignore[misc]
                tuple(v * unit_scale for v in ras_aff[2]),  # type: ignore[misc]
                (0.0, 0.0, 0.0, 1.0),
            )

        lps_aff = _ras_to_lps_affine(ras_aff)
        if not math.isfinite(_det3(lps_aff)) or abs(_det3(lps_aff)) <= 1e-12:
            raise ParityError(f"NIfTI label volume {path} has singular spatial affine")

        datatype = struct.unpack(f"{endian}h", header[70:72])[0]
        vox_offset = int(struct.unpack(f"{endian}f", header[108:112])[0])
        scl_slope, scl_inter = struct.unpack(f"{endian}2f", header[112:120])
        if not math.isfinite(scl_slope) or scl_slope == 0.0:
            scl_slope = 1.0
        if not math.isfinite(scl_inter):
            scl_inter = 0.0

        dtype_map = {
            2: ("B", 1),
            4: ("h", 2),
            8: ("i", 4),
            16: ("f", 4),
            64: ("d", 8),
            256: ("b", 1),
            512: ("H", 2),
            768: ("I", 4),
        }
        if datatype not in dtype_map:
            raise ParityError(f"Unsupported NIfTI datatype code {datatype} in {path}")
        fmt_char, elem_size = dtype_map[datatype]
        total = nx * ny * nz
        if vox_offset < 348:
            raise ParityError(f"Invalid NIfTI vox_offset={vox_offset} in {path}")
        skip = vox_offset - 348
        if skip > 0:
            fh.read(skip)
        raw = fh.read(total * elem_size)
        if len(raw) != total * elem_size:
            raise ParityError(
                f"Truncated NIfTI voxel payload in {path}: expected {total * elem_size} bytes, got {len(raw)}"
            )

    unpacked = struct.unpack(f"{endian}{total}{fmt_char}", raw)
    labels: list[int] = []
    use_scale = (scl_slope != 1.0) or (scl_inter != 0.0)
    for idx, val in enumerate(unpacked):
        fval = (float(val) * scl_slope + scl_inter) if use_scale else float(val)
        if not math.isfinite(fval) or fval < 0.0 or fval > 65535.0:
            raise ParityError(f"Invalid label value {fval} at voxel {idx} in {path}")
        rounded = round(fval)
        if abs(fval - rounded) > 1e-4:
            raise ParityError(f"Non-integer label value {fval} at voxel {idx} in {path}")
        labels.append(int(rounded))
    return LabelVolume(shape=(nx, ny, nz), labels=labels, lps_affine=lps_aff)


def _parse_ds_floats(raw: bytes, expected_len: int, name: str, path: Path) -> list[float]:
    text = raw.decode("ascii", errors="strict").strip("\x00 ")
    parts = [p.strip() for p in text.split("\\")]
    if len(parts) != expected_len:
        raise ParityError(f"{name} in {path} expected {expected_len} floats, got {text!r}")
    out: list[float] = []
    for p in parts:
        val = float(p)
        if not math.isfinite(val):
            raise ParityError(f"Non-finite {name} value in {path}: {text!r}")
        out.append(val)
    return out


def _validate_explicit_vr_sequence_bytes(
    data: bytes, start: int, end: int, long_vrs: set[bytes], path: Path
) -> None:
    """Validate that a defined-length Explicit-VR sequence payload contains no undefined-length non-SQ VRs."""
    p = start
    while p + 8 <= end:
        sg, se = struct.unpack_from("<HH", data, p)
        p += 4
        if sg == 0xFFFE:
            ilen = struct.unpack_from("<I", data, p)[0]
            p += 4
            if se == 0xE000:
                if ilen == 0xFFFFFFFF:
                    continue
                if p + ilen > end:
                    raise ParityError(f"Truncated sequence item in {path}")
                _validate_explicit_vr_sequence_bytes(data, p, p + ilen, long_vrs, path)
                p += ilen
            elif se in (0xE00D, 0xE0DD):
                continue
            else:
                if ilen != 0xFFFFFFFF:
                    p += ilen
            continue
        svr = data[p : p + 2]
        p += 2
        if svr in long_vrs:
            if p + 6 > end:
                raise ParityError(f"Truncated sequence element ({sg:04X},{se:04X}) in {path}")
            p += 2
            slen = struct.unpack_from("<I", data, p)[0]
            p += 4
        else:
            if p + 2 > end:
                raise ParityError(f"Truncated sequence element ({sg:04X},{se:04X}) in {path}")
            slen = struct.unpack_from("<H", data, p)[0]
            p += 2
        if slen == 0xFFFFFFFF:
            if svr != b"SQ":
                raise ParityError(
                    f"Unsupported nested undefined-length VR={svr!r} at ({sg:04X},{se:04X}) in {path}"
                )
        else:
            if p + slen > end:
                raise ParityError(f"Truncated sequence element ({sg:04X},{se:04X}) in {path}")
            if svr == b"SQ":
                _validate_explicit_vr_sequence_bytes(data, p, p + slen, long_vrs, path)
            p += slen


def _parse_classic_mr_slice(
    path: Path,
) -> tuple[int, int, tuple[float, float, float], tuple[float, float, float, float, float, float], tuple[float, float], float | None, list[int]]:
    """Parse Explicit VR Little Endian Classic MR geometry and u16 pixels."""
    data = path.read_bytes()
    if len(data) < 132 or data[128:132] != b"DICM":
        raise ParityError(f"File is not a Part 10 DICOM with DICM preamble: {path}")

    pos = 132
    ts_uid: str | None = None
    rows: int | None = None
    cols: int | None = None
    ipp: tuple[float, float, float] | None = None
    iop: tuple[float, float, float, float, float, float] | None = None
    pixel_spacing: tuple[float, float] | None = None
    slice_thickness: float | None = None
    pixels_bytes: bytes | None = None

    long_vrs = {b"OB", b"OD", b"OF", b"OL", b"OV", b"OW", b"SQ", b"SV", b"UC", b"UN", b"UR", b"UT", b"UV"}
    while pos + 8 <= len(data):
        group, elem = struct.unpack_from("<HH", data, pos)
        pos += 4
        if group == 0xFFFE:
            length = struct.unpack_from("<I", data, pos)[0]
            pos += 4
            if length != 0xFFFFFFFF:
                pos += length
            continue
        vr = data[pos : pos + 2]
        pos += 2
        if vr in long_vrs:
            pos += 2  # reserved
            length = struct.unpack_from("<I", data, pos)[0]
            pos += 4
        else:
            length = struct.unpack_from("<H", data, pos)[0]
            pos += 2

        if length == 0xFFFFFFFF:
            if vr != b"SQ":
                raise ParityError(
                    f"Unsupported undefined-length VR={vr!r} at ({group:04X},{elem:04X}) in {path}"
                )
            # Skip undefined-length explicit-VR SQ cleanly by matching delimiters and scanning
            # defined-length nested items/sequences for disallowed undefined-length non-SQ VRs.
            depth = 1
            while pos + 8 <= len(data) and depth > 0:
                sg, se = struct.unpack_from("<HH", data, pos)
                pos += 4
                if sg == 0xFFFE and se == 0xE000:
                    ilen = struct.unpack_from("<I", data, pos)[0]
                    pos += 4
                    if ilen == 0xFFFFFFFF:
                        depth += 1
                    else:
                        if pos + ilen > len(data):
                            raise ParityError(f"Truncated sequence item in {path}")
                        _validate_explicit_vr_sequence_bytes(data, pos, pos + ilen, long_vrs, path)
                        pos += ilen
                elif sg == 0xFFFE and se in (0xE00D, 0xE0DD):
                    pos += 4
                    depth -= 1
                else:
                    svr = data[pos : pos + 2]
                    pos += 2
                    if svr in long_vrs:
                        pos += 2
                        slen = struct.unpack_from("<I", data, pos)[0]
                        pos += 4
                    else:
                        slen = struct.unpack_from("<H", data, pos)[0]
                        pos += 2
                    if slen == 0xFFFFFFFF:
                        if svr != b"SQ":
                            raise ParityError(
                                f"Unsupported nested undefined-length VR={svr!r} at ({sg:04X},{se:04X}) in {path}"
                            )
                        depth += 1
                    else:
                        if pos + slen > len(data):
                            raise ParityError(f"Truncated sequence element ({sg:04X},{se:04X}) in {path}")
                        if svr == b"SQ":
                            _validate_explicit_vr_sequence_bytes(data, pos, pos + slen, long_vrs, path)
                        pos += slen
            continue

        val_end = pos + length
        if val_end > len(data):
            raise ParityError(f"Truncated DICOM element ({group:04X},{elem:04X}) in {path}")
        if vr == b"SQ":
            _validate_explicit_vr_sequence_bytes(data, pos, val_end, long_vrs, path)
        val = data[pos:val_end]
        pos = val_end

        if (group, elem) == (0x0002, 0x0010):
            ts_uid = val.decode("ascii", errors="strict").strip("\x00 ")
            if ts_uid != "1.2.840.10008.1.2.1":
                raise ParityError(
                    f"Unsupported DICOM TransferSyntaxUID '{ts_uid}' in {path} (expected Explicit VR Little Endian 1.2.840.10008.1.2.1)"
                )
        elif (group, elem) == (0x0028, 0x0010) and len(val) == 2:
            rows = struct.unpack("<H", val)[0]
        elif (group, elem) == (0x0028, 0x0011) and len(val) == 2:
            cols = struct.unpack("<H", val)[0]
        elif (group, elem) == (0x0028, 0x0100) and len(val) == 2:
            bits_alloc = struct.unpack("<H", val)[0]
            if bits_alloc != 16:
                raise ParityError(f"Expected 16-bit label map in {path}, got BitsAllocated={bits_alloc}")
        elif (group, elem) == (0x0020, 0x0032):
            vals = _parse_ds_floats(val, 3, "ImagePositionPatient", path)
            ipp = (vals[0], vals[1], vals[2])
        elif (group, elem) == (0x0020, 0x0037):
            vals = _parse_ds_floats(val, 6, "ImageOrientationPatient", path)
            iop = (vals[0], vals[1], vals[2], vals[3], vals[4], vals[5])
        elif (group, elem) == (0x0028, 0x0030):
            vals = _parse_ds_floats(val, 2, "PixelSpacing", path)
            if vals[0] <= 0.0 or vals[1] <= 0.0:
                raise ParityError(f"Non-positive PixelSpacing {vals} in {path}")
            pixel_spacing = (vals[0], vals[1])
        elif (group, elem) == (0x0018, 0x0050):
            raw_st = val.decode("ascii", errors="strict").strip("\x00 ")
            if raw_st:
                st = float(raw_st)
                if math.isfinite(st) and st > 0.0:
                    slice_thickness = st
        elif (group, elem) == (0x7FE0, 0x0010):
            pixels_bytes = val

    if ts_uid is None:
        raise ParityError(f"Missing required TransferSyntaxUID (0002,0010) in {path}")
    if not rows or not cols or pixels_bytes is None or ipp is None or iop is None or pixel_spacing is None:
        raise ParityError(
            f"Missing required Classic MR geometry/pixel attributes in {path} "
            "(Rows, Columns, ImagePositionPatient, ImageOrientationPatient, PixelSpacing, PixelData)"
        )
    expected_bytes = rows * cols * 2
    if len(pixels_bytes) != expected_bytes:
        raise ParityError(
            f"PixelData length mismatch in {path}: expected {expected_bytes}, got {len(pixels_bytes)}"
        )
    pixels = list(struct.unpack(f"<{rows * cols}H", pixels_bytes))
    return rows, cols, ipp, iop, pixel_spacing, slice_thickness, pixels


def _read_dicom_s01_volume(directory: Path) -> LabelVolume:
    """Read a derived S01 Classic MR label series directory with full physical LPS geometry."""
    s01_files = sorted(
        p for p in directory.iterdir() if p.is_file() and re.match(r"^S01_IM_\d{4}\.dcm$", p.name)
    )
    if not s01_files:
        s01_files = sorted(p for p in directory.iterdir() if p.is_file() and p.suffix.lower() == ".dcm")
    if not s01_files:
        raise ParityError(f"No derived Classic MR label DICOM files found in {directory}")

    slices = []
    ref_rc: tuple[int, int] | None = None
    ref_iop: tuple[float, float, float, float, float, float] | None = None
    ref_ps: tuple[float, float] | None = None
    for fpath in s01_files:
        rows, cols, ipp, iop, ps, st, px = _parse_classic_mr_slice(fpath)
        if ref_rc is None:
            ref_rc = (rows, cols)
            ref_iop = iop
            ref_ps = ps
        else:
            assert ref_iop is not None and ref_ps is not None
            if ref_rc != (rows, cols):
                raise ParityError(f"Inconsistent slice dimensions in {directory}: {fpath.name}")
            if max(abs(a - b) for a, b in zip(ref_iop, iop)) > 1e-3:
                raise ParityError(f"Inconsistent ImageOrientationPatient in {directory}: {fpath.name}")
            if max(abs(a - b) for a, b in zip(ref_ps, ps)) > 1e-3:
                raise ParityError(f"Inconsistent PixelSpacing in {directory}: {fpath.name}")
        slices.append((ipp, st, px))

    assert ref_rc is not None and ref_iop is not None and ref_ps is not None
    rows, cols = ref_rc
    rdir = (ref_iop[0], ref_iop[1], ref_iop[2])
    cdir = (ref_iop[3], ref_iop[4], ref_iop[5])
    normal = (
        rdir[1] * cdir[2] - rdir[2] * cdir[1],
        rdir[2] * cdir[0] - rdir[0] * cdir[2],
        rdir[0] * cdir[1] - rdir[1] * cdir[0],
    )
    nlen = math.sqrt(normal[0] ** 2 + normal[1] ** 2 + normal[2] ** 2)
    if nlen <= 1e-6:
        raise ParityError(f"Degenerate ImageOrientationPatient normal in {directory}")
    normal = (normal[0] / nlen, normal[1] / nlen, normal[2] / nlen)

    slices_proj = [
        (ipp[0] * normal[0] + ipp[1] * normal[1] + ipp[2] * normal[2], ipp, st, px)
        for ipp, st, px in slices
    ]
    slices_proj.sort(key=lambda item: item[0])

    row_sp, col_sp = ref_ps  # PixelSpacing = [row_spacing, col_spacing]
    origin = slices_proj[0][1]
    if len(slices_proj) >= 2:
        step0 = (
            slices_proj[1][1][0] - origin[0],
            slices_proj[1][1][1] - origin[1],
            slices_proj[1][1][2] - origin[2],
        )
        proj_step0 = slices_proj[1][0] - slices_proj[0][0]
        if proj_step0 <= 0.02:
            raise ParityError(f"Duplicate or zero-spaced DICOM slices in {directory}")
        for prev, curr in zip(slices_proj, slices_proj[1:]):
            pstep = curr[0] - prev[0]
            if abs(pstep - proj_step0) > 0.05:
                raise ParityError(f"Uneven DICOM slice spacing in {directory}: {pstep} vs {proj_step0}")
            vec_step = (
                curr[1][0] - prev[1][0],
                curr[1][1] - prev[1][1],
                curr[1][2] - prev[1][2],
            )
            if (
                abs(vec_step[0] - step0[0]) > 0.05
                or abs(vec_step[1] - step0[1]) > 0.05
                or abs(vec_step[2] - step0[2]) > 0.05
            ):
                raise ParityError(
                    f"Non-collinear or in-plane shifted DICOM slice step in {directory}: "
                    f"{vec_step} mm vs expected {step0} mm"
                )
        slice_step = step0
    else:
        thickness = slices_proj[0][2] or 1.0
        slice_step = (normal[0] * thickness, normal[1] * thickness, normal[2] * thickness)

    col_vec = (rdir[0] * col_sp, rdir[1] * col_sp, rdir[2] * col_sp)
    row_vec = (cdir[0] * row_sp, cdir[1] * row_sp, cdir[2] * row_sp)
    lps_aff = (
        (col_vec[0], row_vec[0], slice_step[0], origin[0]),
        (col_vec[1], row_vec[1], slice_step[1], origin[1]),
        (col_vec[2], row_vec[2], slice_step[2], origin[2]),
        (0.0, 0.0, 0.0, 1.0),
    )

    flat: list[int] = []
    for _, _, _, px in slices_proj:
        flat.extend(px)
    return LabelVolume(shape=(cols, rows, len(slices_proj)), labels=flat, lps_affine=lps_aff)


def load_label_volume(path: Path) -> LabelVolume:
    """Load integer 3D label volume with verified LPS affine from a NIfTI-1 file or DICOM directory."""
    if path.is_dir():
        return _read_dicom_s01_volume(path)
    if path.is_file():
        return _read_nifti_volume(path)
    raise ParityError(f"Label path does not exist: {path}")


def compute_cartilage_parity(ref: LabelVolume, pred: LabelVolume) -> dict[str, object]:
    """Compare predicted and reference volumes in verified physical DICOM LPS coordinates.

    Maps every predicted voxel `(c, r, s)` via `inv(ref.lps_affine) * pred.lps_affine` into the
    reference grid, requiring a 1-to-1 physical voxel bijection within `0.05` voxels (supporting
    axis permutations and flips such as nibabel RAS vs. DICOM LPS while rejecting translations,
    spacing mismatches, or unaligned grids fail-closed).
    """
    ref_total = ref.shape[0] * ref.shape[1] * ref.shape[2]
    pred_total = pred.shape[0] * pred.shape[1] * pred.shape[2]
    if ref_total != pred_total:
        raise ParityError(
            f"Label volume voxel count mismatch: reference {ref.shape} ({ref_total} voxels) "
            f"vs predicted {pred.shape} ({pred_total} voxels)"
        )

    pred_to_ref = _mat4_mul(_inv_affine(ref.lps_affine), pred.lps_affine)
    det_map = abs(_det3(pred_to_ref))
    if not math.isfinite(det_map) or abs(det_map - 1.0) > DET_UNIT_TOL:
        raise ParityError(
            f"Reference and predicted label grids have incompatible voxel volumes or spacing (|det(M)|={det_map:.6f})"
        )

    ref_nx, ref_ny, ref_nz = ref.shape
    pred_nx, pred_ny, pred_nz = pred.shape
    m0, m1, m2 = pred_to_ref[0], pred_to_ref[1], pred_to_ref[2]

    # Verify all 8 corners of the predicted grid map cleanly onto integer in-bounds reference
    # indices (linear map guarantees every interior voxel does too if all 8 corners do, plus we
    # verify exact rounding per voxel during comparison).
    for ck in (0, pred_nz - 1):
        for cr in (0, pred_ny - 1):
            for cc in (0, pred_nx - 1):
                rx = m0[0] * cc + m0[1] * cr + m0[2] * ck + m0[3]
                ry = m1[0] * cc + m1[1] * cr + m1[2] * ck + m1[3]
                rz = m2[0] * cc + m2[1] * cr + m2[2] * ck + m2[3]
                ix, iy, iz = round(rx), round(ry), round(rz)
                if (
                    abs(rx - ix) > VOXEL_ALIGN_TOL
                    or abs(ry - iy) > VOXEL_ALIGN_TOL
                    or abs(rz - iz) > VOXEL_ALIGN_TOL
                    or not (0 <= ix < ref_nx and 0 <= iy < ref_ny and 0 <= iz < ref_nz)
                ):
                    raise ParityError(
                        f"Physical LPS misalignment between predicted and reference label grids: "
                        f"predicted corner ({cc},{cr},{ck}) maps to reference ({rx:.3f},{ry:.3f},{rz:.3f}) "
                        f"outside aligned integer grid {ref.shape}"
                    )

    inter_by_id = {cid: 0 for cid, _ in DOSMA_COMPARTMENTS}
    ref_by_id = {cid: 0 for cid, _ in DOSMA_COMPARTMENTS}
    pred_by_id = {cid: 0 for cid, _ in DOSMA_COMPARTMENTS}
    whole_inter = 0
    whole_ref = 0
    whole_pred = 0
    cartilage_ids = {cid for cid, _ in DOSMA_COMPARTMENTS}

    for k in range(pred_nz):
        for r in range(pred_ny):
            for c in range(pred_nx):
                rx = m0[0] * c + m0[1] * r + m0[2] * k + m0[3]
                ry = m1[0] * c + m1[1] * r + m1[2] * k + m1[3]
                rz = m2[0] * c + m2[1] * r + m2[2] * k + m2[3]
                ix, iy, iz = round(rx), round(ry), round(rz)
                if (
                    abs(rx - ix) > VOXEL_ALIGN_TOL
                    or abs(ry - iy) > VOXEL_ALIGN_TOL
                    or abs(rz - iz) > VOXEL_ALIGN_TOL
                    or not (0 <= ix < ref_nx and 0 <= iy < ref_ny and 0 <= iz < ref_nz)
                ):
                    raise ParityError(
                        f"Voxel ({c},{r},{k}) maps to non-aligned reference coordinate ({rx:.3f},{ry:.3f},{rz:.3f})"
                    )
                rv = ref.voxel(ix, iy, iz)
                pv = pred.voxel(c, r, k)
                r_cart = rv in cartilage_ids
                p_cart = pv in cartilage_ids
                if r_cart:
                    ref_by_id[rv] += 1
                    whole_ref += 1
                if p_cart:
                    pred_by_id[pv] += 1
                    whole_pred += 1
                if r_cart and p_cart:
                    whole_inter += 1
                    if rv == pv:
                        inter_by_id[rv] += 1

    if whole_ref + whole_pred == 0:
        raise ParityError("Reference and predicted label volumes contain zero cartilage voxels (labels 1..4)")

    compartment_dice: dict[str, float] = {}
    ref_counts: dict[str, int] = {}
    pred_counts: dict[str, int] = {}
    for cid, name in DOSMA_COMPARTMENTS:
        rc = ref_by_id[cid]
        pc = pred_by_id[cid]
        ref_counts[name] = rc
        pred_counts[name] = pc
        if rc + pc > 0:
            compartment_dice[name] = (2.0 * inter_by_id[cid]) / float(rc + pc)

    ref_counts["Whole Cartilage"] = whole_ref
    pred_counts["Whole Cartilage"] = whole_pred
    whole_dice = (2.0 * whole_inter) / float(whole_ref + whole_pred)
    min_dice = min([whole_dice, *compartment_dice.values()])
    return {
        "min_cartilage_dice": round(min_dice, 6),
        "whole_cartilage_dice": round(whole_dice, 6),
        "compartment_dice": {k: round(v, 6) for k, v in compartment_dice.items()},
        "reference_voxel_counts": ref_counts,
        "predicted_voxel_counts": pred_counts,
        "reference_shape": list(ref.shape),
        "predicted_shape": list(pred.shape),
    }


def pin_qiba_manifest_model_sha(manifest_text: str, model_sha256: str) -> str:
    """Inject or update `file_sha256` inside the `dosma-goyal-sagittal-onnx` asset block."""
    pattern = re.compile(
        r'(\[\[assets\]\]\s*\r?\n(?:(?!\[\[|\[).*\r?\n)*?id\s*=\s*"dosma-goyal-sagittal-onnx"[^\[]*)',
        re.MULTILINE,
    )
    match = pattern.search(manifest_text)
    if not match:
        raise ParityError('Could not locate [[assets]] block for id = "dosma-goyal-sagittal-onnx"')
    block = match.group(1)
    if re.search(r"(?m)^\s*file_sha256\s*=", block):
        updated = re.sub(
            r'(?m)^(\s*file_sha256\s*=\s*)"[^"]*"',
            rf'\1"{model_sha256}"',
            block,
        )
    else:
        updated = block.rstrip() + f'\nfile_sha256 = "{model_sha256}"\n'
    return manifest_text[: match.start()] + updated + manifest_text[match.end() :]


def validate_parity_fixture(fixture_path: Path, expected_model_sha256: str) -> dict[str, object]:
    """Validate a PARITY-FIXTURE.json file against the exact build-bundle.ps1 contract."""
    raw = fixture_path.read_text(encoding="utf-8")
    if not raw.strip().startswith("{"):
        raise ParityError(f"Parity fixture '{fixture_path}' must be a JSON object")
    try:
        doc = json.loads(raw)
    except json.JSONDecodeError as exc:
        raise ParityError(f"Parity fixture '{fixture_path}' is not valid JSON: {exc}") from exc
    if not isinstance(doc, dict):
        raise ParityError(f"Parity fixture '{fixture_path}' must be a JSON object")

    required = (
        "schema_version",
        "model_sha256",
        "status",
        "rust_tract_onnx_verified",
        "replay_metrics_present",
        "spatial_alignment_verified",
        "min_cartilage_dice",
    )
    for field in required:
        if field not in doc:
            raise ParityError(f"Parity fixture '{fixture_path}' is missing required field '{field}'")

    schema_ver = doc["schema_version"]
    if isinstance(schema_ver, bool) or not isinstance(schema_ver, int) or schema_ver < 1:
        raise ParityError(f"schema_version must be an integer >= 1, got {schema_ver!r}")

    fixture_sha = doc["model_sha256"]
    if (
        not isinstance(fixture_sha, str)
        or not HEX64_RE.match(fixture_sha)
        or fixture_sha.lower() != expected_model_sha256.lower()
    ):
        raise ParityError(
            f"model_sha256 {fixture_sha!r} does not match expected model SHA-256 '{expected_model_sha256}'"
        )

    if doc["status"] != "passed":
        raise ParityError(f"status must be literal 'passed', got {doc['status']!r}")

    for bool_field in ("rust_tract_onnx_verified", "replay_metrics_present", "spatial_alignment_verified"):
        if doc[bool_field] is not True:
            raise ParityError(
                f"{bool_field} must be literal boolean true, got {doc[bool_field]!r}"
            )

    raw_dice = doc["min_cartilage_dice"]
    if isinstance(raw_dice, bool) or not isinstance(raw_dice, (int, float)):
        raise ParityError(f"min_cartilage_dice must be a JSON number, got {raw_dice!r}")
    min_dice = float(raw_dice)
    if not math.isfinite(min_dice) or min_dice < 0.99 or min_dice > 1.0:
        raise ParityError(f"min_cartilage_dice ({min_dice}) must lie in [0.99, 1.0]")

    return doc


def run_rust_replay_verification(
    runner: Path,
    manifest: Path,
    model_path: Path,
    model_sha256: str,
    input_dir: Path,
    skip_ram_check: bool,
) -> tuple[Path, tempfile.TemporaryDirectory[str]]:
    """Stage a pinned qiba-msk bundle, run `self-check`, and run live `pride-runner replay`."""
    tmp = tempfile.TemporaryDirectory(prefix="qiba-parity-")
    try:
        stage = Path(tmp.name) / "bundle"
        models_dir = stage / "models"
        models_dir.mkdir(parents=True)
        shutil.copy2(model_path, models_dir / "goyal_sagittal.onnx")
        pinned_manifest = pin_qiba_manifest_model_sha(
            manifest.read_text(encoding="utf-8"), model_sha256
        )
        staged_manifest = stage / "app.toml"
        staged_manifest.write_text(pinned_manifest, encoding="utf-8")
        pkg_lines = [
            "Neurodesk PRIDE package: qiba-msk",
            "Commit: parity-verification",
            "",
            "SHA-256  path",
            f"{sha256_file(staged_manifest).upper()}  app.toml",
            f"{model_sha256.upper()}  models/goyal_sagittal.onnx",
        ]
        (stage / "PACKAGE-MANIFEST.txt").write_text("\n".join(pkg_lines) + "\n", encoding="utf-8")

        sc_cmd = [str(runner), "self-check", "--manifest", str(staged_manifest)]
        if skip_ram_check:
            sc_cmd.append("--skip-ram-check")
        sc_res = subprocess.run(sc_cmd, capture_output=True, text=True, check=False)
        if sc_res.returncode != 0:
            raise ParityError(
                f"pride-runner self-check failed (exit {sc_res.returncode}):\n"
                f"stdout: {sc_res.stdout}\nstderr: {sc_res.stderr}"
            )

        replay_out = Path(tmp.name) / "replay-out"
        replay_cmd = [
            str(runner),
            "replay",
            "--manifest",
            str(staged_manifest),
            "--input-dir",
            str(input_dir),
            "--output-dir",
            str(replay_out),
        ]
        if skip_ram_check:
            replay_cmd.append("--skip-ram-check")
        rp_res = subprocess.run(replay_cmd, capture_output=True, text=True, check=False)
        if rp_res.returncode != 0:
            raise ParityError(
                f"pride-runner replay failed (exit {rp_res.returncode}):\n"
                f"stdout: {rp_res.stdout}\nstderr: {rp_res.stderr}"
            )
        metrics_json = Path(f"{replay_out}.work") / "qiba-msk-metrics.json"
        if not metrics_json.is_file():
            raise ParityError(f"Expected qiba-msk-metrics.json after replay at {metrics_json}")
        for required_series in ("S01_IM_0001.dcm", "S02_IM_0001.dcm", "S04_IM_0001.dcm"):
            if not (replay_out / required_series).is_file():
                raise ParityError(
                    f"Expected derived QIBA MSK output '{required_series}' in {replay_out}"
                )
        return replay_out, tmp
    except Exception:
        tmp.cleanup()
        raise


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Verify DOSMA Python vs Rust tract-onnx parity via live pride-runner replay and emit/check PARITY-FIXTURE.json."
    )
    parser.add_argument("--model", required=True, type=Path, help="Path to exported goyal_sagittal.onnx")
    parser.add_argument(
        "--check",
        type=Path,
        help="Validate an existing PARITY-FIXTURE.json against --model and exit",
    )
    parser.add_argument(
        "--reference-labels",
        type=Path,
        help="Reference DOSMA Python label map (.nii, .nii.gz, or Classic MR S01 directory)",
    )
    parser.add_argument(
        "--runner",
        type=Path,
        help="Path to pride-runner binary used for live tract-onnx self-check and replay",
    )
    parser.add_argument(
        "--manifest",
        type=Path,
        default=Path("apps/qiba-msk/app.toml"),
        help="Path to apps/qiba-msk/app.toml manifest template (default: apps/qiba-msk/app.toml)",
    )
    parser.add_argument(
        "--input-dir",
        type=Path,
        help="Input Classic MR study directory (DESS + MAPSS T1rho [+ T2]) for live `pride-runner replay`",
    )
    parser.add_argument(
        "--output",
        type=Path,
        help="Destination path to write verified PARITY-FIXTURE.json",
    )
    parser.add_argument(
        "--min-dice",
        type=float,
        default=DEFAULT_MIN_DICE,
        help="Minimum required compartment & whole-cartilage Sørensen-Dice in [0.99, 1.0] (default: 0.99)",
    )
    parser.add_argument(
        "--skip-ram-check",
        action="store_true",
        help="Forward --skip-ram-check to pride-runner self-check/replay (for CI/small hosts)",
    )
    args = parser.parse_args(argv)

    if not args.model.is_file():
        print(f"ERROR: ONNX model not found: {args.model}", file=sys.stderr)
        return 1
    model_sha = sha256_file(args.model)

    if args.check is not None:
        try:
            doc = validate_parity_fixture(args.check, model_sha)
        except ParityError as exc:
            print(f"ERROR: {exc}", file=sys.stderr)
            return 1
        print(
            f"Parity fixture valid: model_sha256={doc['model_sha256']} "
            f"min_cartilage_dice={doc['min_cartilage_dice']}"
        )
        return 0

    if not (0.99 <= args.min_dice <= 1.0) or not math.isfinite(args.min_dice):
        print(f"ERROR: --min-dice must lie in [0.99, 1.0], got {args.min_dice}", file=sys.stderr)
        return 1
    if (
        args.reference_labels is None
        or args.runner is None
        or args.input_dir is None
        or args.output is None
    ):
        print(
            "ERROR: verification mode requires --reference-labels, --runner, --input-dir, and --output "
            "(or pass --check <PARITY-FIXTURE.json>)",
            file=sys.stderr,
        )
        return 1

    try:
        replay_dir, tmp_ctx = run_rust_replay_verification(
            runner=args.runner,
            manifest=args.manifest,
            model_path=args.model,
            model_sha256=model_sha,
            input_dir=args.input_dir,
            skip_ram_check=args.skip_ram_check,
        )
        try:
            ref_vol = load_label_volume(args.reference_labels)
            pred_vol = load_label_volume(replay_dir)
            parity = compute_cartilage_parity(ref_vol, pred_vol)
        finally:
            tmp_ctx.cleanup()

        min_dice = float(parity["min_cartilage_dice"])  # type: ignore[arg-type]
        if min_dice < args.min_dice:
            raise ParityError(
                f"Cartilage parity failed: min_cartilage_dice={min_dice:.6f} < threshold {args.min_dice:.6f} "
                f"(compartments={parity['compartment_dice']}, whole={parity['whole_cartilage_dice']})"
            )

        fixture = {
            "schema_version": SCHEMA_VERSION,
            "model_sha256": model_sha,
            "status": "passed",
            "rust_tract_onnx_verified": True,
            "replay_metrics_present": True,
            "spatial_alignment_verified": True,
            "min_cartilage_dice": min_dice,
            "min_dice_threshold": args.min_dice,
            "whole_cartilage_dice": parity["whole_cartilage_dice"],
            "compartment_dice": parity["compartment_dice"],
            "reference_voxel_counts": parity["reference_voxel_counts"],
            "predicted_voxel_counts": parity["predicted_voxel_counts"],
            "reference_shape": parity["reference_shape"],
            "predicted_shape": parity["predicted_shape"],
            "generated_at_utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        }
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(fixture, indent=2) + "\n", encoding="utf-8")
        validate_parity_fixture(args.output, model_sha)
    except ParityError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1

    print(
        f"Verified QIBA MSK parity (model_sha256={model_sha}, min_cartilage_dice={min_dice:.6f}); "
        f"wrote {args.output}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
