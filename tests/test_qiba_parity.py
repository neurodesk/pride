"""Unit tests for scripts/verify-qiba-parity.py (pure stdlib, offline)."""

from __future__ import annotations

import gzip
import hashlib
import importlib.util
import json
from pathlib import Path
import stat
import struct
import sys
import tempfile
import unittest

REPO_ROOT = Path(__file__).resolve().parent.parent
SCRIPT_PATH = REPO_ROOT / "scripts" / "verify-qiba-parity.py"


def _load_module():
    spec = importlib.util.spec_from_file_location("verify_qiba_parity", SCRIPT_PATH)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules["verify_qiba_parity"] = mod
    spec.loader.exec_module(mod)
    return mod


vqp = _load_module()


def _write_nifti_u16(
    path: Path,
    shape: tuple[int, int, int],
    labels: list[int],
    srow_x: tuple[float, float, float, float] = (-1.0, 0.0, 0.0, 0.0),
    srow_y: tuple[float, float, float, float] = (0.0, -1.0, 0.0, 0.0),
    srow_z: tuple[float, float, float, float] = (0.0, 0.0, 2.0, 0.0),
    magic: bytes = b"n+1\x00",
) -> None:
    nx, ny, nz = shape
    assert len(labels) == nx * ny * nz
    hdr = bytearray(352)
    struct.pack_into("<i", hdr, 0, 348)
    struct.pack_into("<8h", hdr, 40, 3, nx, ny, nz, 1, 1, 1, 1)
    struct.pack_into("<h", hdr, 70, 512)  # DT_UINT16
    struct.pack_into("<h", hdr, 72, 16)
    struct.pack_into("<f", hdr, 108, 352.0)
    struct.pack_into("<2f", hdr, 112, 1.0, 0.0)
    hdr[123] = 2  # mm
    struct.pack_into("<2h", hdr, 252, 0, 1)  # sform_code = 1
    struct.pack_into("<4f", hdr, 280, *srow_x)
    struct.pack_into("<4f", hdr, 296, *srow_y)
    struct.pack_into("<4f", hdr, 312, *srow_z)
    hdr[344:348] = magic
    payload = struct.pack(f"<{len(labels)}H", *labels)
    if path.name.endswith(".gz"):
        with gzip.open(path, "wb") as fh:
            fh.write(hdr)
            fh.write(payload)
    else:
        path.write_bytes(bytes(hdr) + payload)


def _write_minimal_s01_dicom(
    path: Path,
    inst: int,
    rows: int,
    cols: int,
    z_mm: float,
    pixels: list[int],
    include_ts: bool = True,
    inject_undef_un: bool = False,
    inject_defined_sq_undef_un: bool = False,
    x_mm: float = 0.0,
) -> None:
    def elem_short(g: int, e: int, vr: bytes, payload: bytes) -> bytes:
        if len(payload) % 2 == 1:
            payload += b" " if vr in (b"IS", b"CS", b"DS") else b"\x00"
        return struct.pack("<HH2sH", g, e, vr, len(payload)) + payload

    def elem_long(g: int, e: int, vr: bytes, payload: bytes) -> bytes:
        return struct.pack("<HH2sHI", g, e, vr, 0, len(payload)) + payload

    out = bytearray(128) + bytearray(b"DICM")
    if include_ts:
        out += elem_short(0x0002, 0x0010, b"UI", b"1.2.840.10008.1.2.1")
    out += elem_short(0x0018, 0x0050, b"DS", b"2")
    out += elem_short(0x0020, 0x0013, b"IS", str(inst).encode("ascii"))
    out += elem_short(0x0020, 0x0032, b"DS", f"{x_mm}\\0\\{z_mm}".encode("ascii"))
    out += elem_short(0x0020, 0x0037, b"DS", b"1\\0\\0\\0\\1\\0")
    out += elem_short(0x0028, 0x0010, b"US", struct.pack("<H", rows))
    out += elem_short(0x0028, 0x0011, b"US", struct.pack("<H", cols))
    out += elem_short(0x0028, 0x0030, b"DS", b"1\\1")
    out += elem_short(0x0028, 0x0100, b"US", struct.pack("<H", 16))
    if inject_undef_un:
        out += struct.pack("<HH2sHI", 0x2005, 0x100F, b"UN", 0, 0xFFFFFFFF)
        out += struct.pack("<HHI", 0xFFFE, 0xE0DD, 0)
    if inject_defined_sq_undef_un:
        inner_un = struct.pack("<HH2sHI", 0x2005, 0x100F, b"UN", 0, 0xFFFFFFFF) + struct.pack(
            "<HHI", 0xFFFE, 0xE0DD, 0
        )
        item = struct.pack("<HHI", 0xFFFE, 0xE000, len(inner_un)) + inner_un
        out += elem_long(0x0008, 0x2112, b"SQ", item)
    out += elem_long(0x7FE0, 0x0010, b"OW", struct.pack(f"<{len(pixels)}H", *pixels))
    path.write_bytes(bytes(out))


class TestVerifyQibaParity(unittest.TestCase):
    def test_physical_alignment_handles_permuted_flipped_nifti_and_rejects_shift(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            # DICOM LPS grid: shape (col=2, row=3, slice=2), origin=(0,0,0),
            # col_step=(+1,0,0), row_step=(0,+1,0), slice_step=(0,0,+2).
            # Place label 2 at (c=1, r=0, s=0) -> LPS (1, 0, 0) -> RAS (-1, 0, 0)
            # Place label 1 at (c=0, r=2, s=1) -> LPS (0, 2, 2) -> RAS (0, -2, 2)
            pred_dir = root / "pred_s01"
            pred_dir.mkdir()
            s0 = [0, 2, 0, 0, 0, 0]  # rows=3, cols=2
            s1 = [0, 0, 0, 0, 1, 0]
            _write_minimal_s01_dicom(pred_dir / "S01_IM_0001.dcm", 1, 3, 2, 0.0, s0)
            _write_minimal_s01_dicom(pred_dir / "S01_IM_0002.dcm", 2, 3, 2, 2.0, s1)
            pred_vol = vqp.load_label_volume(pred_dir)

            # Build a NIfTI reference in a DIFFERENT (permuted + flipped) orientation:
            # shape (nx=2 [SI], ny=2 [RL], nz=3 [AP]):
            #   x=0..1 -> RAS Z = 2 - 2*x (flipped!)
            #   y=0..1 -> RAS X = -1 + 1*y (flipped!)
            #   z=0..2 -> RAS Y = 0 - 1*z
            # Verify:
            #   LPS (1, 0, 0) = RAS (-1, 0, 0) => x=1, y=0, z=0 => flat idx = (0*2 + 0)*2 + 1 = 1
            #   LPS (0, 2, 2) = RAS (0, -2, 2) => x=0, y=1, z=2 => flat idx = (2*2 + 1)*2 + 0 = 10
            perm_labels = [0] * 12
            perm_labels[1] = 2
            perm_labels[10] = 1
            ref_perm = root / "ref_perm.nii.gz"
            _write_nifti_u16(
                ref_perm,
                (2, 2, 3),
                perm_labels,
                srow_x=(0.0, 1.0, 0.0, -1.0),
                srow_y=(0.0, 0.0, -1.0, 0.0),
                srow_z=(-2.0, 0.0, 0.0, 2.0),
            )
            res = vqp.compute_cartilage_parity(vqp.load_label_volume(ref_perm), pred_vol)
            self.assertEqual(res["min_cartilage_dice"], 1.0)
            self.assertEqual(res["compartment_dice"], {"PC": 1.0, "FC": 1.0})

            # Translated by 100 mm along X MUST fail closed (even with identical shape/values).
            ref_shifted = root / "ref_shifted.nii.gz"
            _write_nifti_u16(
                ref_shifted,
                (2, 3, 2),
                s0 + s1,
                srow_x=(-1.0, 0.0, 0.0, 100.0),
                srow_y=(0.0, -1.0, 0.0, 0.0),
                srow_z=(0.0, 0.0, 2.0, 0.0),
            )
            with self.assertRaisesRegex(vqp.ParityError, "Physical LPS misalignment"):
                vqp.compute_cartilage_parity(vqp.load_label_volume(ref_shifted), pred_vol)

            # A 3-slice DICOM stack with its 3rd slice shifted 100 mm in-plane MUST fail closed.
            shifted_slice_dir = root / "inplane_shift_s01"
            shifted_slice_dir.mkdir()
            _write_minimal_s01_dicom(shifted_slice_dir / "S01_IM_0001.dcm", 1, 2, 2, 0.0, [0, 1, 0, 0])
            _write_minimal_s01_dicom(shifted_slice_dir / "S01_IM_0002.dcm", 2, 2, 2, 2.0, [0, 1, 0, 0])
            _write_minimal_s01_dicom(
                shifted_slice_dir / "S01_IM_0003.dcm", 3, 2, 2, 4.0, [0, 1, 0, 0], x_mm=100.0
            )
            with self.assertRaisesRegex(vqp.ParityError, "Non-collinear or in-plane shifted"):
                vqp.load_label_volume(shifted_slice_dir)

    def test_rejects_ni1_magic_missing_transfer_syntax_and_undef_un(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            ni1 = root / "detached.nii"
            _write_nifti_u16(ni1, (2, 2, 1), [0, 1, 0, 0], magic=b"ni1\x00")
            with self.assertRaisesRegex(vqp.ParityError, "Unsupported NIfTI-1 magic"):
                vqp.load_label_volume(ni1)

            no_ts_dir = root / "no_ts"
            no_ts_dir.mkdir()
            _write_minimal_s01_dicom(
                no_ts_dir / "S01_IM_0001.dcm", 1, 2, 2, 0.0, [0, 1, 0, 0], include_ts=False
            )
            with self.assertRaisesRegex(vqp.ParityError, "TransferSyntaxUID"):
                vqp.load_label_volume(no_ts_dir)

            un_dir = root / "undef_un"
            un_dir.mkdir()
            _write_minimal_s01_dicom(
                un_dir / "S01_IM_0001.dcm", 1, 2, 2, 0.0, [0, 1, 0, 0], inject_undef_un=True
            )
            with self.assertRaisesRegex(vqp.ParityError, "undefined-length"):
                vqp.load_label_volume(un_dir)

            nested_un_dir = root / "defined_sq_undef_un"
            nested_un_dir.mkdir()
            _write_minimal_s01_dicom(
                nested_un_dir / "S01_IM_0001.dcm",
                1,
                2,
                2,
                0.0,
                [0, 1, 0, 0],
                inject_defined_sq_undef_un=True,
            )
            with self.assertRaisesRegex(vqp.ParityError, "undefined-length"):
                vqp.load_label_volume(nested_un_dir)

    def test_live_replay_cli_and_check_mode(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            model = root / "goyal_sagittal.onnx"
            model.write_bytes(b"synthetic-onnx-bytes")
            model_sha = hashlib.sha256(model.read_bytes()).hexdigest()

            labels_s0 = [0, 2, 2, 0]
            labels_s1 = [0, 1, 0, 0]
            ref_nii = root / "ref.nii.gz"
            _write_nifti_u16(ref_nii, (2, 2, 2), labels_s0 + labels_s1)

            # Create fake replay DICOM source directory so our cross-platform mock runner outputs it.
            expected_out = root / "expected_replay_out"
            expected_out.mkdir()
            _write_minimal_s01_dicom(expected_out / "S01_IM_0001.dcm", 1, 2, 2, 0.0, labels_s0)
            _write_minimal_s01_dicom(expected_out / "S01_IM_0002.dcm", 2, 2, 2, 2.0, labels_s1)
            (expected_out / "S02_IM_0001.dcm").write_bytes(b"stub")
            (expected_out / "S04_IM_0001.dcm").write_bytes(b"stub")

            helper_py = root / "mock_runner.py"
            helper_py.write_text(
                "import pathlib, shutil, sys\n"
                "cmd = sys.argv[1]\n"
                "manifest = pathlib.Path(sys.argv[3]).read_text(encoding='utf-8')\n"
                f"assert 'file_sha256 = \"{model_sha}\"' in manifest, 'missing pinned sha'\n"
                "if cmd == 'replay':\n"
                "    out_idx = sys.argv.index('--output-dir') + 1\n"
                "    out_dir = pathlib.Path(sys.argv[out_idx])\n"
                f"    shutil.copytree({str(expected_out)!r}, out_dir)\n"
                "    work = pathlib.Path(f'{out_dir}.work')\n"
                "    work.mkdir()\n"
                "    (work / 'qiba-msk-metrics.json').write_text('{}', encoding='utf-8')\n",
                encoding="utf-8",
            )
            if sys.platform == "win32":
                fake_runner = root / "fake-runner.cmd"
                fake_runner.write_text(
                    f'@echo off\r\n"{sys.executable}" "{helper_py}" %*\r\n',
                    encoding="utf-8",
                )
            else:
                fake_runner = root / "fake-runner.sh"
                fake_runner.write_text(
                    f'#!/bin/sh\nexec "{sys.executable}" "{helper_py}" "$@"\n',
                    encoding="utf-8",
                )
                fake_runner.chmod(fake_runner.stat().st_mode | stat.S_IXUSR)

            study_dir = root / "study"
            study_dir.mkdir()
            out_fixture = root / "PARITY-FIXTURE.json"
            rc = vqp.main(
                [
                    "--model",
                    str(model),
                    "--reference-labels",
                    str(ref_nii),
                    "--runner",
                    str(fake_runner),
                    "--manifest",
                    str(REPO_ROOT / "apps" / "qiba-msk" / "app.toml"),
                    "--input-dir",
                    str(study_dir),
                    "--output",
                    str(out_fixture),
                    "--skip-ram-check",
                ]
            )
            self.assertEqual(rc, 0)
            doc = json.loads(out_fixture.read_text(encoding="utf-8"))
            self.assertEqual(doc["schema_version"], 1)
            self.assertEqual(doc["model_sha256"], model_sha)
            self.assertEqual(doc["status"], "passed")
            self.assertIs(doc["rust_tract_onnx_verified"], True)
            self.assertIs(doc["replay_metrics_present"], True)
            self.assertIs(doc["spatial_alignment_verified"], True)
            self.assertEqual(doc["min_cartilage_dice"], 1.0)

            self.assertEqual(vqp.main(["--model", str(model), "--check", str(out_fixture)]), 0)
            model.write_bytes(b"different-onnx-bytes")
            self.assertEqual(vqp.main(["--model", str(model), "--check", str(out_fixture)]), 1)

    def test_validate_parity_fixture_rejects_bad_types_missing_flags_and_low_dice(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "fixture.json"
            sha = "a" * 64
            base = {
                "schema_version": 1,
                "model_sha256": sha,
                "status": "passed",
                "rust_tract_onnx_verified": True,
                "replay_metrics_present": True,
                "spatial_alignment_verified": True,
                "min_cartilage_dice": 0.995,
            }
            p.write_text(json.dumps(base), encoding="utf-8")
            vqp.validate_parity_fixture(p, sha)

            for key, bad_val in [
                ("schema_version", True),
                ("schema_version", 0),
                ("status", "PASSED"),
                ("rust_tract_onnx_verified", "true"),
                ("rust_tract_onnx_verified", False),
                ("replay_metrics_present", False),
                ("spatial_alignment_verified", False),
                ("min_cartilage_dice", 0.989),
                ("min_cartilage_dice", True),
                ("model_sha256", "b" * 64),
            ]:
                mut = dict(base)
                mut[key] = bad_val
                p.write_text(json.dumps(mut), encoding="utf-8")
                with self.assertRaises(vqp.ParityError, msg=f"expected rejection for {key}={bad_val!r}"):
                    vqp.validate_parity_fixture(p, sha)


if __name__ == "__main__":
    unittest.main()
