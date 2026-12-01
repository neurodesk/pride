//! Philips private DICOM creator resolution, Implicit/Explicit VR private decoding,
//! floating-point intensity decoding, and write-side scaling/window normalization.

use std::fs;
use std::io::Cursor;
use std::path::Path;

use dicom::core::dictionary::{DataDictionary, DataDictionaryEntry, VirtualVr};
use dicom::core::header::HasLength;
use dicom::core::{DataElement, PrimitiveValue, Tag, VR};
use dicom::dictionary_std::{tags, uids, StandardDataDictionary};
use dicom::encoding::{Codec, Endianness, TransferSyntaxIndex};
use dicom::object::mem::InMemElement;
use dicom::object::{from_reader, DefaultDicomObject, FileMetaTable, InMemDicomObject};
use dicom::transfer_syntax::entries::IMPLICIT_VR_LITTLE_ENDIAN;
use dicom::transfer_syntax::TransferSyntaxRegistry;
use serde::Serialize;

use crate::writer::{is_uncompressed_transfer_syntax, EXPLICIT_VR_BIG_ENDIAN_RETIRED};
use crate::{DicomError, Result};

/// Philips Imaging private group (`0x2001`).
pub const PHILIPS_IMAGING_GROUP: u16 = 0x2001;
/// Philips MR Imaging private group (`0x2005`).
pub const PHILIPS_MR_GROUP: u16 = 0x2005;
/// Philips MR/PART acquisition private group (`0x0019`).
pub const PHILIPS_PART_ACQ_GROUP: u16 = 0x0019;
/// Philips MR/PART slice private group (`0x0021`).
pub const PHILIPS_PART_SLICE_GROUP: u16 = 0x0021;

/// Philips Imaging DD 001 private creator identifier.
pub const PHILIPS_IMAGING_DD_001: &str = "Philips Imaging DD 001";
/// Philips MR Imaging DD 001 private creator identifier.
pub const PHILIPS_MR_IMAGING_DD_001: &str = "Philips MR Imaging DD 001";
/// Philips MR Imaging DD 005 private creator identifier.
pub const PHILIPS_MR_IMAGING_DD_005: &str = "Philips MR Imaging DD 005";
/// Philips MR/PART private creator identifier.
pub const PHILIPS_MR_PART: &str = "Philips MR/PART";

/// Offset for `Diffusion B-Factor` (`2001,xx03`) in `Philips Imaging DD 001`.
pub const PHILIPS_IMAGING_DIFFUSION_B_FACTOR: u8 = 0x03;
/// Offset for `Slice Number MR` in `Philips Imaging DD 001`.
pub const PHILIPS_IMAGING_SLICE_NUMBER: u8 = 0x0a;
/// Offset for `Slice Orientation` in `Philips Imaging DD 001`.
pub const PHILIPS_IMAGING_SLICE_ORIENTATION: u8 = 0x0b;
/// Offset for `Number of Echoes` (`2001,xx14`, `SL`) in `Philips Imaging DD 001`.
pub const PHILIPS_IMAGING_NUMBER_OF_ECHOES: u8 = 0x14;
/// Offset for `Number of Slices MR` in `Philips Imaging DD 001`.
pub const PHILIPS_IMAGING_NUMBER_OF_SLICES: u8 = 0x18;
/// Offset for `Reconstruction Number MR` (`2001,xx1D`, `IS`) in `Philips Imaging DD 001`.
pub const PHILIPS_IMAGING_RECONSTRUCTION_NUMBER: u8 = 0x1d;
/// Offset for `Acquisition Number MR` (`2001,xx7B`, `IS`) in `Philips Imaging DD 001`.
pub const PHILIPS_IMAGING_ACQUISITION_NUMBER: u8 = 0x7b;

/// Offset for `MR Scale Intercept` (`2005,xx0D`) in `Philips MR Imaging DD 001`.
pub const PHILIPS_MR_SCALE_INTERCEPT: u8 = 0x0d;
/// Offset for `MR Scale Slope` (`2005,xx0E`) in `Philips MR Imaging DD 001`.
pub const PHILIPS_MR_SCALE_SLOPE: u8 = 0x0e;
/// Offset for private `Window Center` (`2005,xx0F`) in `Philips MR Imaging DD 001`.
pub const PHILIPS_MR_WINDOW_CENTER: u8 = 0x0f;
/// Offset for private `Window Width` (`2005,xx10`) in `Philips MR Imaging DD 001`.
pub const PHILIPS_MR_WINDOW_WIDTH: u8 = 0x10;
/// Offset for `Diffusion Direction RL` (`2005,xxB0`) in `Philips MR Imaging DD 001`.
pub const PHILIPS_MR_DIFFUSION_DIR_RL: u8 = 0xb0;
/// Offset for `Diffusion Direction AP` (`2005,xxB1`) in `Philips MR Imaging DD 001`.
pub const PHILIPS_MR_DIFFUSION_DIR_AP: u8 = 0xb1;
/// Offset for `Diffusion Direction FH` (`2005,xxB2`) in `Philips MR Imaging DD 001`.
pub const PHILIPS_MR_DIFFUSION_DIR_FH: u8 = 0xb2;

/// Offsets in `Philips MR Imaging DD 005`: duplicate rescale (`0x09`/`0x0A`) and
/// per-frame `MR Image Attributes Sequence` (`0x0F`).
pub const PHILIPS_MR_DD005_RESCALE_INTERCEPT: u8 = 0x09;
pub const PHILIPS_MR_DD005_RESCALE_SLOPE: u8 = 0x0a;
pub const PHILIPS_MR_DD005_IMAGE_ATTRS_SEQ: u8 = 0x0f;

/// Offset for legacy `Reconstruction Number` (`0021,xx00`, `IS`) in `Philips MR/PART`.
pub const PHILIPS_PART_RECONSTRUCTION_NUMBER: u8 = 0x00;
/// Offset for `Slice Number` (`0021,xx20`) in `Philips MR/PART`.
pub const PHILIPS_PART_SLICE_NUMBER: u8 = 0x20;

const PHILIPS_IMAGING_STALE_DD001_OFFSETS: &[u8] = &[0x08, 0x15, 0x17, 0x2d, 0x35, 0x5f, 0x60];
const PHILIPS_MR_STALE_DD001_OFFSETS: &[u8] = &[
    0x00, 0x01, 0x02, 0x04, 0x08, 0x09, 0x0a, 0x47, 0x67, 0x71, 0x72, 0x73, 0x74, 0x75, 0x76, 0x78,
    0x79, 0x7a, 0x7e, 0x81, 0x86, 0x87, 0x95, 0x9e,
];
const PHILIPS_MR_STALE_DD005_OFFSETS: &[u8] = &[0x0f, 0x3c];

const MAX_DICOM_NESTING_DEPTH: usize = 64;

enum NormalizeOutcome {
    Unchanged,
    Normalized(Vec<u8>),
    Failed(String),
}

/// Open a DICOM file from disk, normalizing Explicit VR Little Endian Part 10 files that contain
/// DICOM PS3.5 §6.2.2 undefined-length `VR::UN` sequences BEFORE handing them to `dicom-rs`
/// (preventing `dicom-rs` 0.9 from either aborting or silently misparsing their Implicit-VR items
/// using the outer Explicit VR syntax).
///
/// # Errors
/// Returns [`DicomError::DicomRead`] or [`DicomError::Io`].
pub fn open_dicom_file(path: &Path) -> Result<DefaultDicomObject> {
    let raw = fs::read(path).map_err(|source| DicomError::Io {
        action: "reading DICOM file",
        path: path.to_path_buf(),
        source,
    })?;
    match normalize_part10_undef_un(&raw) {
        NormalizeOutcome::Normalized(normalized) => {
            from_reader(Cursor::new(normalized)).map_err(|err| DicomError::DicomRead {
                path: path.to_path_buf(),
                detail: err.to_string(),
            })
        }
        NormalizeOutcome::Unchanged => {
            from_reader(Cursor::new(raw)).map_err(|err| DicomError::DicomRead {
                path: path.to_path_buf(),
                detail: err.to_string(),
            })
        }
        NormalizeOutcome::Failed(detail) => Err(DicomError::DicomRead {
            path: path.to_path_buf(),
            detail,
        }),
    }
}

fn normalize_part10_undef_un(raw: &[u8]) -> NormalizeOutcome {
    // Fast-path byte scan: if the file does not contain the 8-byte Explicit-VR undefined-length UN
    // signature (`"UN" 0x00 0x00 0xFF 0xFF 0xFF 0xFF`), skip structural rewriting completely.
    const UNDEF_UN_MARKER: [u8; 8] = [b'U', b'N', 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF];
    if !raw.windows(8).any(|w| w == UNDEF_UN_MARKER) {
        return NormalizeOutcome::Unchanged;
    }
    let meta_start = if raw.len() >= 132 && &raw[128..132] == b"DICM" {
        128
    } else if raw.len() >= 4 && &raw[0..4] == b"DICM" {
        0
    } else {
        return NormalizeOutcome::Unchanged;
    };
    let mut cursor = Cursor::new(&raw[meta_start..]);
    let Ok(meta) = FileMetaTable::from_reader(&mut cursor) else {
        return NormalizeOutcome::Unchanged;
    };
    let ts_uid = meta.transfer_syntax().trim_end_matches(['\0', ' ']);
    let big_endian = if is_uncompressed_explicit_vr_le_dataset_ts(ts_uid) {
        false
    } else if ts_uid == EXPLICIT_VR_BIG_ENDIAN_RETIRED {
        true
    } else {
        return NormalizeOutcome::Unchanged;
    };
    let Ok(meta_len) = usize::try_from(cursor.position()) else {
        return NormalizeOutcome::Failed("Part 10 file meta offset overflow".to_string());
    };
    let dataset_start = meta_start + meta_len;
    let mut out = Vec::with_capacity(raw.len());
    out.extend_from_slice(&raw[..dataset_start]);
    match normalize_explicit_vr_elements(&raw[dataset_start..], false, 0, big_endian, &mut out) {
        Ok((_, true)) => NormalizeOutcome::Normalized(out),
        Ok((_, false)) => NormalizeOutcome::Unchanged,
        Err(reason) => NormalizeOutcome::Failed(reason),
    }
}

/// Returns `true` for Part 10 transfer syntaxes whose outer dataset (all non-pixel-data
/// attributes) is encoded as uncompressed Explicit VR Little Endian, including native Explicit VR
/// LE (`1.2.840.10008.1.2.1`) and encapsulated pixel-data syntaxes such as RLE Lossless
/// (`1.2.840.10008.1.2.5`) and JPEG / JPEG-LS / JPEG 2000 (DICOM PS3.5 §A.4).
fn is_uncompressed_explicit_vr_le_dataset_ts(ts_uid: &str) -> bool {
    if ts_uid == uids::EXPLICIT_VR_LITTLE_ENDIAN || ts_uid == uids::RLE_LOSSLESS {
        return true;
    }
    if ts_uid == uids::IMPLICIT_VR_LITTLE_ENDIAN || ts_uid == "1.2.840.113619.5.2" {
        return false;
    }
    let Some(ts) = TransferSyntaxRegistry.get(ts_uid) else {
        return false;
    };
    ts.endianness() == Endianness::Little && !matches!(ts.codec(), Codec::Dataset(_))
}

fn is_long_explicit_vr(vr: [u8; 2]) -> bool {
    matches!(
        &vr,
        b"OB"
            | b"OD"
            | b"OF"
            | b"OL"
            | b"OV"
            | b"OW"
            | b"SQ"
            | b"SV"
            | b"UC"
            | b"UN"
            | b"UR"
            | b"UT"
            | b"UV"
    )
}

fn read_u16_le(data: &[u8], pos: usize) -> Option<u16> {
    let slice = data.get(pos..pos + 2)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(data: &[u8], pos: usize) -> Option<u32> {
    let slice = data.get(pos..pos + 4)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u16_endian(data: &[u8], pos: usize, big_endian: bool) -> Option<u16> {
    let slice = data.get(pos..pos + 2)?;
    let bytes = [slice[0], slice[1]];
    Some(if big_endian {
        u16::from_be_bytes(bytes)
    } else {
        u16::from_le_bytes(bytes)
    })
}

fn read_u32_endian(data: &[u8], pos: usize, big_endian: bool) -> Option<u32> {
    let slice = data.get(pos..pos + 4)?;
    let bytes = [slice[0], slice[1], slice[2], slice[3]];
    Some(if big_endian {
        u32::from_be_bytes(bytes)
    } else {
        u32::from_le_bytes(bytes)
    })
}

fn is_standard_sq_tag(group: u16, elem: u16) -> bool {
    StandardDataDictionary
        .by_tag(Tag(group, elem))
        .is_some_and(|entry| entry.vr() == VirtualVr::Exact(VR::SQ))
}

fn write_u32_endian(val: u32, big_endian: bool) -> [u8; 4] {
    if big_endian {
        val.to_be_bytes()
    } else {
        val.to_le_bytes()
    }
}

/// Single-pass Explicit VR (Little or Big Endian) normalizer appending directly into shared `out`
/// with in-place length backpatching (zero per-level allocations or child buffer copies).
/// Per DICOM PS3.5 §6.2.2, undefined-length `UN` sequence bodies are always Implicit VR Little
/// Endian even inside Explicit VR Big Endian datasets.
/// Returns `Ok((consumed_input_len, changed))` or `Err(reason)` if depth/structure fails.
fn normalize_explicit_vr_elements(
    data: &[u8],
    stop_at_item_delim: bool,
    depth: usize,
    big_endian: bool,
    out: &mut Vec<u8>,
) -> std::result::Result<(usize, bool), String> {
    if depth > MAX_DICOM_NESTING_DEPTH {
        return Err(format!(
            "DICOM sequence nesting exceeded maximum supported depth ({MAX_DICOM_NESTING_DEPTH}) \
             while normalizing undefined-length UN sequences"
        ));
    }
    const UNDEF_LEN: u32 = 0xFFFF_FFFF;
    let mut pos = 0usize;
    let mut changed = false;

    while pos < data.len() {
        let group = read_u16_endian(data, pos, big_endian)
            .ok_or_else(|| "truncated DICOM tag group".to_string())?;
        let elem = read_u16_endian(data, pos + 2, big_endian)
            .ok_or_else(|| "truncated DICOM tag element".to_string())?;
        if group == 0xFFFE && elem == 0xE00D {
            let len = read_u32_endian(data, pos + 4, big_endian)
                .ok_or_else(|| "truncated item delimitation length".to_string())?;
            if len != 0 || !stop_at_item_delim {
                return Err("unexpected item delimitation tag in Explicit VR dataset".to_string());
            }
            out.extend_from_slice(&data[pos..pos + 8]);
            return Ok((pos + 8, changed));
        }
        if group == 0xFFFE {
            return Err(format!(
                "unexpected delimiter tag (FFFE,{elem:04X}) in Explicit VR dataset"
            ));
        }
        let vr = [
            *data
                .get(pos + 4)
                .ok_or_else(|| "truncated Explicit VR".to_string())?,
            *data
                .get(pos + 5)
                .ok_or_else(|| "truncated Explicit VR".to_string())?,
        ];
        if is_long_explicit_vr(vr) {
            let len = read_u32_endian(data, pos + 8, big_endian)
                .ok_or_else(|| "truncated long Explicit VR length".to_string())?;
            let val_start = pos + 12;
            if &vr == b"UN" && len == UNDEF_LEN {
                let (body_end, after_delim) =
                    scan_implicit_vr_sequence_body(data, val_start, depth + 1, None)?;
                let body = &data[val_start..body_end];
                let defined_len = u32::try_from(body.len())
                    .map_err(|_| "normalized UN sequence exceeds 4 GiB".to_string())?;
                out.extend_from_slice(&data[pos..pos + 8]);
                out.extend_from_slice(&write_u32_endian(defined_len, big_endian));
                out.extend_from_slice(body);
                pos = after_delim;
                changed = true;
            } else if &vr == b"SQ" {
                if len == UNDEF_LEN {
                    out.extend_from_slice(&data[pos..pos + 12]);
                    let (consumed_seq, sub_changed) = normalize_explicit_vr_sequence(
                        &data[val_start..],
                        true,
                        depth + 1,
                        big_endian,
                        out,
                    )?;
                    pos = val_start + consumed_seq;
                    changed |= sub_changed;
                } else {
                    let end = val_start
                        .checked_add(len as usize)
                        .filter(|&e| e <= data.len())
                        .ok_or_else(|| "defined-length SQ exceeds input buffer".to_string())?;
                    out.extend_from_slice(&data[pos..pos + 8]);
                    let len_patch_offset = out.len();
                    out.extend_from_slice(&[0, 0, 0, 0]);
                    let body_start = out.len();
                    let (_, sub_changed) = normalize_explicit_vr_sequence(
                        &data[val_start..end],
                        false,
                        depth + 1,
                        big_endian,
                        out,
                    )?;
                    let new_len = u32::try_from(out.len() - body_start)
                        .map_err(|_| "normalized SQ length exceeds 4 GiB".to_string())?;
                    out[len_patch_offset..len_patch_offset + 4]
                        .copy_from_slice(&write_u32_endian(new_len, big_endian));
                    pos = end;
                    changed |= sub_changed;
                }
            } else if len == UNDEF_LEN {
                // Encapsulated PixelData fragments (FFFE,E000 ... FFFE,E0DD): copy verbatim.
                let (_, after_delim) =
                    scan_implicit_vr_sequence_body(data, val_start, depth + 1, None)?;
                out.extend_from_slice(&data[pos..after_delim]);
                pos = after_delim;
            } else {
                let end = val_start
                    .checked_add(len as usize)
                    .filter(|&e| e <= data.len())
                    .ok_or_else(|| "long Explicit VR value exceeds input buffer".to_string())?;
                out.extend_from_slice(&data[pos..end]);
                pos = end;
            }
        } else {
            let len = usize::from(
                read_u16_endian(data, pos + 6, big_endian)
                    .ok_or_else(|| "truncated short Explicit VR length".to_string())?,
            );
            let end = (pos + 8)
                .checked_add(len)
                .filter(|&e| e <= data.len())
                .ok_or_else(|| "short Explicit VR value exceeds input buffer".to_string())?;
            out.extend_from_slice(&data[pos..end]);
            pos = end;
        }
    }

    if stop_at_item_delim {
        return Err("unterminated undefined-length Explicit VR sequence item".to_string());
    }
    Ok((pos, changed))
}

fn normalize_explicit_vr_sequence(
    data: &[u8],
    undef_seq: bool,
    depth: usize,
    big_endian: bool,
    out: &mut Vec<u8>,
) -> std::result::Result<(usize, bool), String> {
    if depth > MAX_DICOM_NESTING_DEPTH {
        return Err(format!(
            "DICOM sequence nesting exceeded maximum supported depth ({MAX_DICOM_NESTING_DEPTH}) \
             while normalizing undefined-length UN sequences"
        ));
    }
    const UNDEF_LEN: u32 = 0xFFFF_FFFF;
    let mut pos = 0usize;
    let mut changed = false;

    while pos < data.len() {
        let group = read_u16_endian(data, pos, big_endian)
            .ok_or_else(|| "truncated sequence item group".to_string())?;
        let elem = read_u16_endian(data, pos + 2, big_endian)
            .ok_or_else(|| "truncated sequence item element".to_string())?;
        let len = read_u32_endian(data, pos + 4, big_endian)
            .ok_or_else(|| "truncated sequence item length".to_string())?;
        if group == 0xFFFE && elem == 0xE0DD {
            if len != 0 || !undef_seq {
                return Err("unexpected sequence delimitation tag".to_string());
            }
            out.extend_from_slice(&data[pos..pos + 8]);
            return Ok((pos + 8, changed));
        }
        if group != 0xFFFE || elem != 0xE000 {
            return Err(format!(
                "expected DICOM Item tag inside sequence, found ({group:04X},{elem:04X})"
            ));
        }
        let item_start = pos + 8;
        if len == UNDEF_LEN {
            out.extend_from_slice(&data[pos..pos + 8]);
            let (consumed_item, sub_changed) =
                normalize_explicit_vr_elements(&data[item_start..], true, depth, big_endian, out)?;
            pos = item_start + consumed_item;
            changed |= sub_changed;
        } else {
            let end = item_start
                .checked_add(len as usize)
                .filter(|&e| e <= data.len())
                .ok_or_else(|| "defined-length sequence item exceeds input buffer".to_string())?;
            out.extend_from_slice(&data[pos..pos + 4]);
            let len_patch_offset = out.len();
            out.extend_from_slice(&[0, 0, 0, 0]);
            let body_start = out.len();
            let (_, sub_changed) = normalize_explicit_vr_elements(
                &data[item_start..end],
                false,
                depth,
                big_endian,
                out,
            )?;
            let new_len = u32::try_from(out.len() - body_start)
                .map_err(|_| "normalized sequence item exceeds 4 GiB".to_string())?;
            out[len_patch_offset..len_patch_offset + 4]
                .copy_from_slice(&write_u32_endian(new_len, big_endian));
            pos = end;
            changed |= sub_changed;
        }
    }

    if undef_seq {
        return Err("unterminated undefined-length Explicit VR sequence".to_string());
    }
    Ok((pos, changed))
}

fn scan_implicit_vr_sequence_body(
    data: &[u8],
    start: usize,
    depth: usize,
    reject_encapsulated_ts: Option<&str>,
) -> std::result::Result<(usize, usize), String> {
    if depth > MAX_DICOM_NESTING_DEPTH {
        return Err(format!(
            "Implicit VR UN sequence nesting exceeded maximum depth ({MAX_DICOM_NESTING_DEPTH})"
        ));
    }
    const UNDEF_LEN: u32 = 0xFFFF_FFFF;
    let mut pos = start;
    while pos < data.len() {
        let group = read_u16_le(data, pos)
            .ok_or_else(|| "truncated Implicit VR sequence tag".to_string())?;
        let elem = read_u16_le(data, pos + 2)
            .ok_or_else(|| "truncated Implicit VR sequence element".to_string())?;
        let len = read_u32_le(data, pos + 4)
            .ok_or_else(|| "truncated Implicit VR sequence length".to_string())?;
        if group == 0xFFFE && elem == 0xE0DD {
            return if len == 0 {
                Ok((pos, pos + 8))
            } else {
                Err("non-zero Implicit VR sequence delimitation length".to_string())
            };
        }
        if group != 0xFFFE || elem != 0xE000 {
            return Err(format!(
                "unexpected tag ({group:04X},{elem:04X}) inside Implicit VR UN sequence"
            ));
        }
        pos += 8;
        if len == UNDEF_LEN {
            pos = scan_implicit_vr_undefined_item(data, pos, depth, reject_encapsulated_ts)?;
        } else {
            let end = pos
                .checked_add(len as usize)
                .filter(|&e| e <= data.len())
                .ok_or_else(|| "defined Implicit VR item exceeds input buffer".to_string())?;
            if let Some(ts_uid) = reject_encapsulated_ts {
                validate_implicit_vr_le_wire(&data[pos..end], ts_uid, depth)?;
            }
            pos = end;
        }
    }
    Err("unterminated Implicit VR UN sequence".to_string())
}

fn scan_implicit_vr_undefined_item(
    data: &[u8],
    start: usize,
    depth: usize,
    reject_encapsulated_ts: Option<&str>,
) -> std::result::Result<usize, String> {
    if depth > MAX_DICOM_NESTING_DEPTH {
        return Err(format!(
            "Implicit VR UN item nesting exceeded maximum depth ({MAX_DICOM_NESTING_DEPTH})"
        ));
    }
    const UNDEF_LEN: u32 = 0xFFFF_FFFF;
    let mut pos = start;
    while pos < data.len() {
        let group =
            read_u16_le(data, pos).ok_or_else(|| "truncated Implicit VR item tag".to_string())?;
        let elem = read_u16_le(data, pos + 2)
            .ok_or_else(|| "truncated Implicit VR item element".to_string())?;
        let len = read_u32_le(data, pos + 4)
            .ok_or_else(|| "truncated Implicit VR item length".to_string())?;
        if group == 0xFFFE && elem == 0xE00D {
            return if len == 0 {
                Ok(pos + 8)
            } else {
                Err("non-zero Implicit VR item delimitation length".to_string())
            };
        }
        pos += 8;
        if len == UNDEF_LEN {
            if group == 0x7FE0 && elem == 0x0010 {
                if let Some(ts_uid) = reject_encapsulated_ts {
                    return Err(format!(
                        "uncompressed transfer syntax '{ts_uid}' cannot contain encapsulated PixelData"
                    ));
                }
            }
            let (_, after_seq) =
                scan_implicit_vr_sequence_body(data, pos, depth + 1, reject_encapsulated_ts)?;
            pos = after_seq;
        } else {
            let end = pos
                .checked_add(len as usize)
                .filter(|&e| e <= data.len())
                .ok_or_else(|| "Implicit VR element length exceeds input buffer".to_string())?;
            if let Some(ts_uid) = reject_encapsulated_ts {
                if is_standard_sq_tag(group, elem) {
                    validate_implicit_vr_defined_sequence(&data[pos..end], ts_uid, depth + 1)?;
                }
            }
            pos = end;
        }
    }
    Err("unterminated Implicit VR undefined-length item".to_string())
}

fn validate_implicit_vr_defined_sequence(
    data: &[u8],
    ts_uid: &str,
    depth: usize,
) -> std::result::Result<(), String> {
    if depth > MAX_DICOM_NESTING_DEPTH {
        return Err(format!(
            "DICOM sequence nesting exceeded maximum supported depth ({MAX_DICOM_NESTING_DEPTH})"
        ));
    }
    const UNDEF_LEN: u32 = 0xFFFF_FFFF;
    let mut pos = 0usize;
    while pos < data.len() {
        let group =
            read_u16_le(data, pos).ok_or_else(|| "truncated sequence item group".to_string())?;
        let elem = read_u16_le(data, pos + 2)
            .ok_or_else(|| "truncated sequence item element".to_string())?;
        let len = read_u32_le(data, pos + 4)
            .ok_or_else(|| "truncated sequence item length".to_string())?;
        if group != 0xFFFE || elem != 0xE000 {
            return Err(format!(
                "unexpected tag ({group:04X},{elem:04X}) inside defined-length Implicit VR sequence"
            ));
        }
        let body_start = pos + 8;
        if len == UNDEF_LEN {
            pos = scan_implicit_vr_undefined_item(data, body_start, depth, Some(ts_uid))?;
        } else {
            let end = body_start
                .checked_add(len as usize)
                .filter(|&e| e <= data.len())
                .ok_or_else(|| "defined Implicit VR item exceeds input buffer".to_string())?;
            validate_implicit_vr_le_wire(&data[body_start..end], ts_uid, depth)?;
            pos = end;
        }
    }
    Ok(())
}

/// Inspect raw on-disk Part 10 dataset wire framing for MR files to catch issues that `dicom-rs`
/// silently tolerates during parsing: odd on-disk value length on `NumberOfFrames` `(0028,0008)`
/// (PS3.5 §7.1.1), odd-length or truncated encapsulated `PixelData` fragments, and missing
/// Sequence Delimitation Items `(FFFE,E0DD)` (PS3.5 §A.4).
pub(crate) fn validate_part10_mr_wire(path: &Path) -> std::result::Result<(), String> {
    let raw = fs::read(path).map_err(|err| format!("reading DICOM bytes: {err}"))?;
    let meta_start = if raw.len() >= 132 && &raw[128..132] == b"DICM" {
        128
    } else if raw.len() >= 4 && &raw[0..4] == b"DICM" {
        0
    } else {
        return Ok(());
    };
    let mut cursor = Cursor::new(&raw[meta_start..]);
    let Ok(meta) = FileMetaTable::from_reader(&mut cursor) else {
        return Ok(());
    };
    let ts_uid = meta.transfer_syntax().trim_end_matches(['\0', ' ']);
    let meta_len = usize::try_from(cursor.position())
        .map_err(|_| "Part 10 file meta offset overflow".to_string())?;
    let dataset = &raw[meta_start + meta_len..];
    if is_uncompressed_explicit_vr_le_dataset_ts(ts_uid) {
        validate_explicit_vr_wire(dataset, false, 0, ts_uid, false).map(|_| ())
    } else if ts_uid == EXPLICIT_VR_BIG_ENDIAN_RETIRED {
        validate_explicit_vr_wire(dataset, false, 0, ts_uid, true).map(|_| ())
    } else if ts_uid == uids::IMPLICIT_VR_LITTLE_ENDIAN {
        validate_implicit_vr_le_wire(dataset, ts_uid, 0)
    } else {
        Ok(())
    }
}

fn validate_implicit_vr_le_wire(
    data: &[u8],
    ts_uid: &str,
    depth: usize,
) -> std::result::Result<(), String> {
    if depth > MAX_DICOM_NESTING_DEPTH {
        return Err(format!(
            "DICOM sequence nesting exceeded maximum supported depth ({MAX_DICOM_NESTING_DEPTH})"
        ));
    }
    const UNDEF_LEN: u32 = 0xFFFF_FFFF;
    let mut pos = 0usize;
    while pos < data.len() {
        let group =
            read_u16_le(data, pos).ok_or_else(|| "truncated Implicit VR tag group".to_string())?;
        let elem = read_u16_le(data, pos + 2)
            .ok_or_else(|| "truncated Implicit VR tag element".to_string())?;
        let len = read_u32_le(data, pos + 4)
            .ok_or_else(|| "truncated Implicit VR value length".to_string())?;
        let val_start = pos + 8;
        if depth == 0 && group == 0x0028 && elem == 0x0008 && len != UNDEF_LEN && len % 2 != 0 {
            return Err(format!(
                "MR image NumberOfFrames has odd on-disk value length {len} (DICOM PS3.5 requires even value lengths)"
            ));
        }
        if group == 0x7FE0 && elem == 0x0010 && len == UNDEF_LEN {
            return Err(format!(
                "uncompressed transfer syntax '{ts_uid}' cannot contain encapsulated PixelData"
            ));
        }
        if len == UNDEF_LEN {
            let (_, after_seq) =
                scan_implicit_vr_sequence_body(data, val_start, depth + 1, Some(ts_uid))?;
            pos = after_seq;
        } else {
            let end = val_start
                .checked_add(len as usize)
                .filter(|&e| e <= data.len())
                .ok_or_else(|| {
                    format!("Implicit VR element ({group:04X},{elem:04X}) exceeds input buffer")
                })?;
            if is_standard_sq_tag(group, elem) {
                validate_implicit_vr_defined_sequence(&data[val_start..end], ts_uid, depth + 1)?;
            }
            pos = end;
        }
    }
    Ok(())
}

fn validate_explicit_vr_wire(
    data: &[u8],
    stop_at_item_delim: bool,
    depth: usize,
    ts_uid: &str,
    big_endian: bool,
) -> std::result::Result<usize, String> {
    if depth > MAX_DICOM_NESTING_DEPTH {
        return Err(format!(
            "DICOM sequence nesting exceeded maximum supported depth ({MAX_DICOM_NESTING_DEPTH})"
        ));
    }
    const UNDEF_LEN: u32 = 0xFFFF_FFFF;
    let mut pos = 0usize;
    while pos < data.len() {
        let group = read_u16_endian(data, pos, big_endian)
            .ok_or_else(|| "truncated Explicit VR tag group".to_string())?;
        let elem = read_u16_endian(data, pos + 2, big_endian)
            .ok_or_else(|| "truncated Explicit VR tag element".to_string())?;
        if group == 0xFFFE && elem == 0xE00D {
            let len = read_u32_endian(data, pos + 4, big_endian)
                .ok_or_else(|| "truncated item delimitation length".to_string())?;
            if len != 0 || !stop_at_item_delim {
                return Err("unexpected item delimitation tag in Explicit VR dataset".to_string());
            }
            return Ok(pos + 8);
        }
        if group == 0xFFFE {
            return Err(format!(
                "unexpected delimiter tag (FFFE,{elem:04X}) in Explicit VR dataset"
            ));
        }
        let vr = [
            *data
                .get(pos + 4)
                .ok_or_else(|| "truncated Explicit VR".to_string())?,
            *data
                .get(pos + 5)
                .ok_or_else(|| "truncated Explicit VR".to_string())?,
        ];
        if is_long_explicit_vr(vr) {
            let len = read_u32_endian(data, pos + 8, big_endian)
                .ok_or_else(|| "truncated long Explicit VR length".to_string())?;
            let val_start = pos + 12;
            if group == 0x7FE0 && elem == 0x0010 && len == UNDEF_LEN {
                if is_uncompressed_transfer_syntax(ts_uid) {
                    return Err(format!(
                        "uncompressed transfer syntax '{ts_uid}' cannot contain encapsulated PixelData"
                    ));
                }
                if &vr != b"OB" {
                    let vr_label = String::from_utf8_lossy(&vr);
                    return Err(format!(
                        "encapsulated MR image PixelData must use VR OB (got {vr_label})"
                    ));
                }
                pos = validate_encapsulated_pixel_data_wire(data, val_start)?;
            } else if &vr == b"SQ" {
                if len == UNDEF_LEN {
                    let consumed = skip_explicit_vr_sequence(
                        &data[val_start..],
                        true,
                        depth + 1,
                        ts_uid,
                        big_endian,
                    )?;
                    pos = val_start + consumed;
                } else {
                    let end = val_start
                        .checked_add(len as usize)
                        .filter(|&e| e <= data.len())
                        .ok_or_else(|| "defined-length SQ exceeds input buffer".to_string())?;
                    skip_explicit_vr_sequence(
                        &data[val_start..end],
                        false,
                        depth + 1,
                        ts_uid,
                        big_endian,
                    )?;
                    pos = end;
                }
            } else if &vr == b"UN" && len == UNDEF_LEN {
                let reject_ts = is_uncompressed_transfer_syntax(ts_uid).then_some(ts_uid);
                let (_, after_delim) =
                    scan_implicit_vr_sequence_body(data, val_start, depth + 1, reject_ts)?;
                pos = after_delim;
            } else if len == UNDEF_LEN {
                return Err(format!(
                    "unexpected undefined-length element ({group:04X},{elem:04X})"
                ));
            } else {
                if depth == 0 && group == 0x7FE0 && matches!(elem, 0x0001 | 0x0002) {
                    let name = if elem == 0x0001 {
                        "ExtendedOffsetTable"
                    } else {
                        "ExtendedOffsetTableLengths"
                    };
                    if &vr != b"OV" {
                        let vr_label = String::from_utf8_lossy(&vr);
                        return Err(format!("MR image {name} must use VR OV (got {vr_label})"));
                    }
                    if len % 8 != 0 {
                        return Err(format!(
                            "MR image {name} has byte length {len} that is not a multiple of 8"
                        ));
                    }
                }
                pos = val_start
                    .checked_add(len as usize)
                    .filter(|&e| e <= data.len())
                    .ok_or_else(|| {
                        format!("Explicit VR element ({group:04X},{elem:04X}) exceeds input buffer")
                    })?;
            }
        } else {
            let len = usize::from(
                read_u16_endian(data, pos + 6, big_endian)
                    .ok_or_else(|| "truncated short Explicit VR length".to_string())?,
            );
            let val_start = pos + 8;
            if depth == 0 && group == 0x0028 && elem == 0x0008 && len % 2 != 0 {
                return Err(format!(
                    "MR image NumberOfFrames has odd on-disk value length {len} (DICOM PS3.5 requires even value lengths)"
                ));
            }
            if depth == 0 && group == 0x7FE0 && matches!(elem, 0x0001 | 0x0002) {
                let name = if elem == 0x0001 {
                    "ExtendedOffsetTable"
                } else {
                    "ExtendedOffsetTableLengths"
                };
                let vr_label = String::from_utf8_lossy(&vr);
                return Err(format!("MR image {name} must use VR OV (got {vr_label})"));
            }
            pos = val_start
                .checked_add(len)
                .filter(|&e| e <= data.len())
                .ok_or_else(|| {
                    format!("Explicit VR element ({group:04X},{elem:04X}) exceeds input buffer")
                })?;
        }
    }
    if stop_at_item_delim {
        return Err("unterminated undefined-length Explicit VR sequence item".to_string());
    }
    Ok(pos)
}

fn skip_explicit_vr_sequence(
    data: &[u8],
    undef_seq: bool,
    depth: usize,
    ts_uid: &str,
    big_endian: bool,
) -> std::result::Result<usize, String> {
    if depth > MAX_DICOM_NESTING_DEPTH {
        return Err(format!(
            "DICOM sequence nesting exceeded maximum supported depth ({MAX_DICOM_NESTING_DEPTH})"
        ));
    }
    const UNDEF_LEN: u32 = 0xFFFF_FFFF;
    let mut pos = 0usize;
    while pos < data.len() {
        let group = read_u16_endian(data, pos, big_endian)
            .ok_or_else(|| "truncated sequence item group".to_string())?;
        let elem = read_u16_endian(data, pos + 2, big_endian)
            .ok_or_else(|| "truncated sequence item element".to_string())?;
        let len = read_u32_endian(data, pos + 4, big_endian)
            .ok_or_else(|| "truncated sequence item length".to_string())?;
        if group == 0xFFFE && elem == 0xE0DD {
            if len != 0 || !undef_seq {
                return Err("unexpected sequence delimitation tag".to_string());
            }
            return Ok(pos + 8);
        }
        if group != 0xFFFE || elem != 0xE000 {
            return Err(format!(
                "unexpected tag ({group:04X},{elem:04X}) inside sequence"
            ));
        }
        let body_start = pos + 8;
        if len == UNDEF_LEN {
            let consumed =
                validate_explicit_vr_wire(&data[body_start..], true, depth, ts_uid, big_endian)?;
            pos = body_start + consumed;
        } else {
            let end = body_start
                .checked_add(len as usize)
                .filter(|&e| e <= data.len())
                .ok_or_else(|| "defined-length sequence item exceeds input buffer".to_string())?;
            validate_explicit_vr_wire(&data[body_start..end], false, depth, ts_uid, big_endian)?;
            pos = end;
        }
    }
    if undef_seq {
        return Err("unterminated undefined-length Explicit VR sequence".to_string());
    }
    Ok(pos)
}

fn validate_encapsulated_pixel_data_wire(
    data: &[u8],
    start: usize,
) -> std::result::Result<usize, String> {
    const UNDEF_LEN: u32 = 0xFFFF_FFFF;
    let mut pos = start;
    // Basic Offset Table Item (FFFE,E000) is mandatory as the first item of encapsulated PixelData.
    if pos + 8 > data.len() {
        return Err(
            "encapsulated MR image PixelData is missing Basic Offset Table item".to_string(),
        );
    }
    let bot_group = read_u16_le(data, pos).ok_or_else(|| "truncated BOT group".to_string())?;
    let bot_elem = read_u16_le(data, pos + 2).ok_or_else(|| "truncated BOT element".to_string())?;
    let bot_len = read_u32_le(data, pos + 4).ok_or_else(|| "truncated BOT length".to_string())?;
    if bot_group != 0xFFFE || bot_elem != 0xE000 || bot_len == UNDEF_LEN {
        return Err(
            "encapsulated MR image PixelData Basic Offset Table must be a defined-length item"
                .to_string(),
        );
    }
    if bot_len % 4 != 0 {
        return Err(format!(
            "encapsulated MR image Basic Offset Table length {bot_len} is not a multiple of 4"
        ));
    }
    let bot_val_start = pos + 8;
    let bot_end = bot_val_start
        .checked_add(bot_len as usize)
        .filter(|&e| e <= data.len())
        .ok_or_else(|| "encapsulated MR image Basic Offset Table is truncated".to_string())?;
    pos = bot_end;

    let mut frag_idx = 0usize;
    while pos < data.len() {
        if pos + 8 > data.len() {
            return Err(
                "encapsulated MR image PixelData is truncated inside fragment item header"
                    .to_string(),
            );
        }
        let group = read_u16_le(data, pos).ok_or_else(|| "truncated fragment group".to_string())?;
        let elem =
            read_u16_le(data, pos + 2).ok_or_else(|| "truncated fragment element".to_string())?;
        let len =
            read_u32_le(data, pos + 4).ok_or_else(|| "truncated fragment length".to_string())?;
        if group == 0xFFFE && elem == 0xE0DD {
            return if len == 0 {
                Ok(pos + 8)
            } else {
                Err(
                    "encapsulated MR image PixelData Sequence Delimitation Item must have zero length"
                        .to_string(),
                )
            };
        }
        if group != 0xFFFE || elem != 0xE000 {
            return Err(format!(
                "unexpected tag ({group:04X},{elem:04X}) inside encapsulated PixelData"
            ));
        }
        if len == UNDEF_LEN {
            return Err(format!(
                "encapsulated MR image PixelData fragment {frag_idx} must have defined length"
            ));
        }
        if len % 2 != 0 {
            return Err(format!(
                "encapsulated MR image PixelData fragment {frag_idx} has odd length {len} (DICOM requires even item lengths)"
            ));
        }
        let val_start = pos + 8;
        let available = data.len() - val_start;
        if (len as usize) > available {
            return Err(format!(
                "encapsulated MR image PixelData fragment {frag_idx} is truncated (declared {len} bytes, only {available} bytes available)"
            ));
        }
        pos = val_start + (len as usize);
        frag_idx += 1;
    }

    Err(
        "encapsulated MR image PixelData is missing Sequence Delimitation Item (FFFE,E0DD)"
            .to_string(),
    )
}

/// Construct a private DICOM tag from its odd group, creator block (`0x10..=0xFF`), and offset.
pub const fn private_tag(group: u16, block: u8, offset: u8) -> Tag {
    Tag(group, ((block as u16) << 8) | (offset as u16))
}

/// Decode a private element string value, handling both Explicit VR strings and Implicit VR (`UN`) bytes.
pub fn decode_private_ascii(element: &InMemElement) -> Option<String> {
    if matches!(element.vr(), VR::UN | VR::OB | VR::OW) {
        let bytes = element.to_bytes().ok()?;
        let text = std::str::from_utf8(&bytes).ok()?;
        return Some(text.trim_end_matches(['\0', ' ']).trim().to_string());
    }
    if let Ok(text) = element.to_str() {
        return Some(text.trim_end_matches(['\0', ' ']).trim().to_string());
    }
    let bytes = element.to_bytes().ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;
    Some(text.trim_end_matches(['\0', ' ']).trim().to_string())
}

/// Decode a Philips private `FL` floating-point element (`2005,xx0D` / `2005,xx0E`),
/// handling Explicit VR (`FL`/`FD`/`DS`) and Implicit VR (`UN` 4-byte little-endian `f32`
/// or 8-byte `f64`) without falling back to `dicom-rs`'s first-byte integer coercion.
pub fn decode_private_f64(element: &InMemElement) -> Option<f64> {
    match element.vr() {
        VR::FL => element
            .to_float32()
            .ok()
            .map(f64::from)
            .filter(|v| v.is_finite()),
        VR::FD => element.to_float64().ok().filter(|v| v.is_finite()),
        VR::DS | VR::IS | VR::LO | VR::SH | VR::LT | VR::ST | VR::CS => element
            .to_str()
            .ok()
            .and_then(|s| s.trim_end_matches(['\0', ' ']).trim().parse::<f64>().ok())
            .filter(|v| v.is_finite()),
        VR::UN | VR::OB | VR::OW => {
            let bytes = element.to_bytes().ok()?;
            if bytes.len() == 4 {
                let arr: [u8; 4] = bytes.as_ref().try_into().ok()?;
                let val = f64::from(f32::from_le_bytes(arr));
                if val.is_finite() {
                    return Some(val);
                }
            }
            if bytes.len() == 8 {
                let arr: [u8; 8] = bytes.as_ref().try_into().ok()?;
                let val = f64::from_le_bytes(arr);
                if val.is_finite() {
                    return Some(val);
                }
            }
            std::str::from_utf8(&bytes)
                .ok()
                .and_then(|s| s.trim_end_matches(['\0', ' ']).trim().parse::<f64>().ok())
                .filter(|v| v.is_finite())
        }
        _ => element.to_float64().ok().filter(|v| v.is_finite()),
    }
}

/// Decode a Philips private `DS` decimal-string element (`2005,xx09` / `2005,xx0A`),
/// preferring UTF-8 ASCII decimal parsing for Implicit VR `UN` bytes so 4/8-byte strings
/// like `"0.25"` are not misread as binary floats.
pub fn decode_private_ds(element: &InMemElement) -> Option<f64> {
    if matches!(element.vr(), VR::UN | VR::OB | VR::OW) {
        let bytes = element.to_bytes().ok()?;
        if let Some(val) = std::str::from_utf8(&bytes)
            .ok()
            .and_then(|s| s.trim_end_matches(['\0', ' ']).trim().parse::<f64>().ok())
            .filter(|v| v.is_finite())
        {
            return Some(val);
        }
    }
    decode_private_f64(element)
}

/// Locate the allocated block (`0x10..=0xFF`) and actual stored creator string for a private
/// creator inside `object`, optionally matching ASCII case-insensitively.
pub fn find_private_creator_block_matching(
    object: &InMemDicomObject,
    group: u16,
    creator: &str,
    ignore_case: bool,
) -> Option<(u8, String)> {
    for block in 0x0010_u16..=0x00ff_u16 {
        let Ok(element) = object.element(Tag(group, block)) else {
            continue;
        };
        let Some(found) = decode_private_ascii(element) else {
            continue;
        };
        let matches_creator = if ignore_case {
            found.eq_ignore_ascii_case(creator)
        } else {
            found == creator
        };
        if matches_creator {
            return u8::try_from(block).ok().map(|slot| (slot, found));
        }
    }
    None
}

/// Locate the allocated block (`0x10..=0xFF`) for a Philips private creator inside `object`.
pub fn find_private_creator_block(
    object: &InMemDicomObject,
    group: u16,
    creator: &str,
) -> Option<u8> {
    find_private_creator_block_matching(object, group, creator, false).map(|(block, _)| block)
}

#[derive(Debug, Clone, Copy)]
enum PrivateDisplayKind {
    IntegerString,
    SignedLong32,
}

fn decode_private_display_value(
    element: &InMemElement,
    kind: PrivateDisplayKind,
) -> Option<String> {
    match kind {
        PrivateDisplayKind::SignedLong32 => {
            if matches!(element.vr(), VR::SL | VR::SS | VR::UL | VR::US) {
                element.to_int::<i64>().ok().map(|value| value.to_string())
            } else if element.vr() == VR::UN {
                let bytes = element.to_bytes().ok()?;
                let raw = <[u8; 4]>::try_from(bytes.as_ref()).ok()?;
                Some(i32::from_le_bytes(raw).to_string())
            } else {
                None
            }
        }
        PrivateDisplayKind::IntegerString => {
            let raw = if matches!(element.vr(), VR::UN | VR::OB | VR::OW) {
                let bytes = element.to_bytes().ok()?;
                std::str::from_utf8(&bytes).ok()?.to_string()
            } else if let Ok(text) = element.to_str() {
                text.into_owned()
            } else {
                let bytes = element.to_bytes().ok()?;
                std::str::from_utf8(&bytes).ok()?.to_string()
            };
            let trimmed = raw.trim_matches(['\0', ' ']);
            if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
                return None;
            }
            trimmed.parse::<i64>().ok().map(|value| value.to_string())
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct InspectedPrivateGroup {
    group: u16,
    creator: &'static str,
    offsets: &'static [(u8, PrivateDisplayKind)],
}

const INSPECTED_PRIVATE_GROUPS: &[InspectedPrivateGroup] = &[
    InspectedPrivateGroup {
        group: PHILIPS_IMAGING_GROUP,
        creator: PHILIPS_IMAGING_DD_001,
        offsets: &[
            (
                PHILIPS_IMAGING_RECONSTRUCTION_NUMBER,
                PrivateDisplayKind::IntegerString,
            ),
            (
                PHILIPS_IMAGING_ACQUISITION_NUMBER,
                PrivateDisplayKind::IntegerString,
            ),
            (
                PHILIPS_IMAGING_NUMBER_OF_ECHOES,
                PrivateDisplayKind::SignedLong32,
            ),
        ],
    },
    InspectedPrivateGroup {
        group: PHILIPS_PART_SLICE_GROUP,
        creator: PHILIPS_MR_PART,
        offsets: &[(
            PHILIPS_PART_RECONSTRUCTION_NUMBER,
            PrivateDisplayKind::IntegerString,
        )],
    },
];

/// Inspect Philips series-numbering private tags in `object`, decoding each tag according to its
/// documented VR (`SL` vs `IS`) so Implicit VR `UN` binary integers are never misread as ASCII and
/// malformed/control-character payloads are omitted.
///
/// Returns creator-qualified `Creator(GGGG,EEEE)=value` entries preserving the actual stored
/// creator string (matched ASCII case-insensitively so legacy `"PHILIPS MR/PART"` is reported).
pub fn inspect_philips_identity_tags(object: &InMemDicomObject) -> Vec<String> {
    INSPECTED_PRIVATE_GROUPS
        .iter()
        .flat_map(|spec| {
            find_private_creator_block_matching(object, spec.group, spec.creator, true)
                .into_iter()
                .filter(|(_, actual_creator)| !actual_creator.chars().any(char::is_control))
                .flat_map(move |(block, actual_creator)| {
                    spec.offsets.iter().filter_map(move |&(offset, kind)| {
                        let tag = private_tag(spec.group, block, offset);
                        let element = object.element(tag).ok()?;
                        let value = decode_private_display_value(element, kind)?;
                        Some(format!(
                            "{actual_creator}({:04X},{:04X})={value}",
                            tag.0, tag.1
                        ))
                    })
                })
        })
        .collect()
}

/// Return the first item inside Philips `MR Image Attributes Sequence (2005,xx0F)` if present.
///
/// Handles both parsed `SQ` sequences (Explicit VR / undefined-length Implicit VR) and
/// defined-length `VR::UN` raw byte sequences (Implicit VR Little Endian per DICOM PS3.5 §6.2.2).
///
/// # Errors
/// Returns [`DicomError::Scaling`] if `(2005,xx0F)` is present but cannot be parsed as a DICOM sequence item.
pub fn find_philips_private_frame_attrs(
    object: &InMemDicomObject,
) -> Result<Option<InMemDicomObject>> {
    let Some(block) =
        find_private_creator_block(object, PHILIPS_MR_GROUP, PHILIPS_MR_IMAGING_DD_005)
    else {
        return Ok(None);
    };
    let seq_tag = private_tag(PHILIPS_MR_GROUP, block, PHILIPS_MR_DD005_IMAGE_ATTRS_SEQ);
    let Ok(element) = object.element(seq_tag) else {
        return Ok(None);
    };
    if let Some(items) = element.items() {
        return Ok(items.first().cloned());
    }
    if matches!(element.vr(), VR::UN | VR::OB | VR::OW) {
        let bytes = element.to_bytes().map_err(|err| DicomError::Scaling {
            reason: format!("failed reading raw bytes of Philips sequence {seq_tag}: {err}"),
        })?;
        if bytes.is_empty() {
            return Ok(None);
        }
        return parse_first_implicit_vr_sequence_item(&bytes, seq_tag).map(Some);
    }
    Err(DicomError::Scaling {
        reason: format!(
            "Philips private sequence {seq_tag} has unsupported VR {:?}",
            element.vr()
        ),
    })
}

fn parse_first_implicit_vr_sequence_item(bytes: &[u8], tag: Tag) -> Result<InMemDicomObject> {
    const ITEM_TAG_LE: [u8; 4] = [0xFE, 0xFF, 0x00, 0xE0];

    if bytes.len() < 8 || bytes[0..4] != ITEM_TAG_LE {
        return Err(DicomError::Scaling {
            reason: format!(
                "Philips private sequence {tag} raw UN payload does not start with a DICOM Item tag"
            ),
        });
    }
    let len_u32 = u32::try_from(bytes.len()).map_err(|_| DicomError::Scaling {
        reason: format!("Philips private sequence {tag} raw payload exceeds 4 GiB"),
    })?;

    // Wrap the raw Implicit VR Little Endian sequence bytes under a standard dictionary SQ tag
    // (ReferencedSeriesSequence 0008,1115) so dicom-rs parses arbitrary nested defined-length
    // and undefined-length items using its full DICOM sequence state machine.
    let mut wrapped = Vec::with_capacity(8 + bytes.len());
    wrapped.extend_from_slice(&[0x08, 0x00, 0x15, 0x11]);
    wrapped.extend_from_slice(&len_u32.to_le_bytes());
    wrapped.extend_from_slice(bytes);

    let container = InMemDicomObject::read_dataset_with_ts(
        Cursor::new(wrapped),
        &IMPLICIT_VR_LITTLE_ENDIAN.erased(),
    )
    .map_err(|err| DicomError::Scaling {
        reason: format!("failed parsing Implicit VR Philips sequence {tag}: {err}"),
    })?;

    container
        .element(tags::REFERENCED_SERIES_SEQUENCE)
        .ok()
        .and_then(|el| el.items())
        .and_then(|items| items.first())
        .cloned()
        .ok_or_else(|| DicomError::Scaling {
            reason: format!("Philips private sequence {tag} contained no parseable sequence items"),
        })
}

/// Resolved per-frame intensity scaling parameters (public + Philips private).
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct PhilipsIntensityScaling {
    /// Public `RescaleSlope (0028,1053)` (defaults to `1.0`).
    pub rescale_slope: f64,
    /// Public `RescaleIntercept (0028,1052)` (defaults to `0.0`).
    pub rescale_intercept: f64,
    /// Philips private `MR Scale Slope (2005,xx0E)` when present.
    pub scale_slope: Option<f64>,
    /// Philips private `MR Scale Intercept (2005,xx0D)` when present.
    pub scale_intercept: Option<f64>,
}

impl PhilipsIntensityScaling {
    /// Extract public and Philips private intensity scaling from a Classic MR object or
    /// Enhanced MR functional-group item (including `Philips MR Imaging DD 005` nested
    /// `MR Image Attributes Sequence` when present).
    ///
    /// # Errors
    /// Returns [`DicomError::Scaling`] if any present scaling attribute is malformed or non-positive.
    pub fn from_object(object: &InMemDicomObject) -> Result<Self> {
        Self::from_scopes([object])
    }

    /// Resolve per-frame scaling across a prioritized sequence of DICOM scopes
    /// (e.g. Enhanced per-frame private attrs -> per-frame pixel transform -> shared FG -> top-level).
    ///
    /// # Errors
    /// Returns [`DicomError::Scaling`] if any present scaling attribute is malformed or non-positive.
    pub fn from_scopes<'a>(scopes: impl IntoIterator<Item = &'a InMemDicomObject>) -> Result<Self> {
        let mut rs = None;
        let mut ri = None;
        let mut ss = None;
        let mut si = None;

        for scope in scopes {
            let private_item = find_philips_private_frame_attrs(scope)?;
            for candidate in [private_item.as_ref(), Some(scope)].into_iter().flatten() {
                let direct = extract_direct_scaling(candidate)?;
                if rs.is_none() {
                    rs = direct.rescale_slope;
                }
                if ri.is_none() {
                    ri = direct.rescale_intercept;
                }
                if ss.is_none() {
                    ss = direct.scale_slope;
                }
                if si.is_none() {
                    si = direct.scale_intercept;
                }
            }
        }

        Ok(Self {
            rescale_slope: rs.unwrap_or(1.0),
            rescale_intercept: ri.unwrap_or(0.0),
            scale_slope: ss,
            scale_intercept: si,
        })
    }

    /// Decode a stored pixel value `sv` into Philips quantitative Floating-Point (FP) signal space.
    ///
    /// Per the Philips DICOM Conformance Statement:
    /// - Display Value `DV = SV * RS + RI`
    /// - Floating Point Value `FP = DV / (RS * SS)` when `SS` (`ScaleSlope`) is present and positive.
    ///
    /// Falls back to `DV` when Philips `ScaleSlope` is absent.
    ///
    /// # Errors
    /// Returns [`DicomError::Scaling`] if `rescale_slope` or `scale_slope` is non-finite or `<= 0`.
    pub fn decode_floating_point(self, stored_value: f64) -> Result<f64> {
        if !self.rescale_slope.is_finite() || self.rescale_slope <= 0.0 {
            return Err(DicomError::Scaling {
                reason: format!("invalid RescaleSlope {}", self.rescale_slope),
            });
        }
        let display_value = stored_value * self.rescale_slope + self.rescale_intercept;
        match self.scale_slope {
            Some(ss) => {
                if !ss.is_finite() || ss <= 0.0 {
                    return Err(DicomError::Scaling {
                        reason: format!("invalid Philips ScaleSlope {ss}"),
                    });
                }
                Ok(display_value / (self.rescale_slope * ss))
            }
            None => Ok(display_value),
        }
    }
}

struct DirectScaling {
    rescale_slope: Option<f64>,
    rescale_intercept: Option<f64>,
    scale_slope: Option<f64>,
    scale_intercept: Option<f64>,
}

fn extract_direct_scaling(object: &InMemDicomObject) -> Result<DirectScaling> {
    let mut rs = read_optional_positive(
        object,
        tags::RESCALE_SLOPE,
        "RescaleSlope",
        decode_private_ds,
    )?;
    let mut ri = read_optional_finite(
        object,
        tags::RESCALE_INTERCEPT,
        "RescaleIntercept",
        decode_private_ds,
    )?;
    let (si, ss) = if let Some(block) =
        find_private_creator_block(object, PHILIPS_MR_GROUP, PHILIPS_MR_IMAGING_DD_001)
    {
        (
            read_optional_finite(
                object,
                private_tag(PHILIPS_MR_GROUP, block, PHILIPS_MR_SCALE_INTERCEPT),
                "Philips MR Scale Intercept (2005,xx0D)",
                decode_private_f64,
            )?,
            read_optional_positive(
                object,
                private_tag(PHILIPS_MR_GROUP, block, PHILIPS_MR_SCALE_SLOPE),
                "Philips MR Scale Slope (2005,xx0E)",
                decode_private_f64,
            )?,
        )
    } else {
        (None, None)
    };

    // Fallback to Philips DD 005 duplicate rescale tags (2005,xx09/xx0A) if standard RS/RI absent.
    if (rs.is_none() || ri.is_none())
        && find_private_creator_block(object, PHILIPS_MR_GROUP, PHILIPS_MR_IMAGING_DD_005).is_some()
    {
        if let Some(block) =
            find_private_creator_block(object, PHILIPS_MR_GROUP, PHILIPS_MR_IMAGING_DD_005)
        {
            if ri.is_none() {
                ri = read_optional_finite(
                    object,
                    private_tag(PHILIPS_MR_GROUP, block, PHILIPS_MR_DD005_RESCALE_INTERCEPT),
                    "Philips DD 005 Rescale Intercept (2005,xx09)",
                    decode_private_ds,
                )?;
            }
            if rs.is_none() {
                rs = read_optional_positive(
                    object,
                    private_tag(PHILIPS_MR_GROUP, block, PHILIPS_MR_DD005_RESCALE_SLOPE),
                    "Philips DD 005 Rescale Slope (2005,xx0A)",
                    decode_private_ds,
                )?;
            }
        }
    }

    Ok(DirectScaling {
        rescale_slope: rs,
        rescale_intercept: ri,
        scale_slope: ss,
        scale_intercept: si,
    })
}

fn read_optional_finite(
    object: &InMemDicomObject,
    tag: Tag,
    label: &str,
    decoder: fn(&InMemElement) -> Option<f64>,
) -> Result<Option<f64>> {
    let Ok(element) = object.element(tag) else {
        return Ok(None);
    };
    if element_is_empty(element) {
        return Err(DicomError::Scaling {
            reason: format!("empty present {label} ({tag})"),
        });
    }
    let val = decoder(element).ok_or_else(|| DicomError::Scaling {
        reason: format!("invalid or unparseable {label} ({tag})"),
    })?;
    Ok(Some(val))
}

fn read_optional_positive(
    object: &InMemDicomObject,
    tag: Tag,
    label: &str,
    decoder: fn(&InMemElement) -> Option<f64>,
) -> Result<Option<f64>> {
    let Some(val) = read_optional_finite(object, tag, label, decoder)? else {
        return Ok(None);
    };
    if !val.is_finite() || val <= 0.0 {
        return Err(DicomError::Scaling {
            reason: format!("non-positive {label} ({tag}): {val}"),
        });
    }
    Ok(Some(val))
}

fn element_is_empty(element: &InMemElement) -> bool {
    match element.value() {
        dicom::core::DicomValue::Primitive(p) => p.is_empty(),
        _ => false,
    }
}

/// Update Philips private slice indexing and scaling metadata on a derived Classic MR instance.
///
/// Sets `(2005,xx0D) = intercept` and `(2005,xx0E) = 1.0 / slope` so Philips software's
/// `(SV * RS + RI) / (RS * SS)` formula evaluates to the exact public rescaled value, updates
/// `(2001,xx0A)/(2001,xx18)/(0021,xx20)` slice counters, strips stale private geometry, and
/// sets or clears private window tags.
///
/// # Errors
/// Returns [`DicomError::Scaling`] if `slope` cannot be represented as a finite positive `f32`
/// Philips `ScaleSlope`.
pub fn update_philips_derived_metadata(
    object: &mut InMemDicomObject,
    slice_index_1based: usize,
    total_slices: usize,
    slope: f64,
    intercept: f64,
    window: Option<(&str, &str)>,
) -> Result<()> {
    if let Some(block) =
        find_private_creator_block(object, PHILIPS_IMAGING_GROUP, PHILIPS_IMAGING_DD_001)
    {
        let total = i32::try_from(total_slices).map_err(|_| DicomError::Scaling {
            reason: format!("slice count {total_slices} exceeds DICOM SL range"),
        })?;
        object.put_element(DataElement::new(
            private_tag(PHILIPS_IMAGING_GROUP, block, PHILIPS_IMAGING_SLICE_NUMBER),
            VR::IS,
            PrimitiveValue::from(slice_index_1based.to_string()),
        ));
        object.put_element(DataElement::new(
            private_tag(
                PHILIPS_IMAGING_GROUP,
                block,
                PHILIPS_IMAGING_NUMBER_OF_SLICES,
            ),
            VR::SL,
            PrimitiveValue::from(total),
        ));
        for &offset in PHILIPS_IMAGING_STALE_DD001_OFFSETS {
            object.remove_element(private_tag(PHILIPS_IMAGING_GROUP, block, offset));
        }
    }

    if let Some(block) =
        find_private_creator_block(object, PHILIPS_MR_GROUP, PHILIPS_MR_IMAGING_DD_001)
    {
        let philips_scale = (1.0 / slope) as f32;
        if !philips_scale.is_finite() || philips_scale <= 0.0 {
            return Err(DicomError::Scaling {
                reason: format!("slope {slope} cannot be represented as Philips ScaleSlope"),
            });
        }
        let philips_intercept = intercept as f32;
        if !philips_intercept.is_finite() {
            return Err(DicomError::Scaling {
                reason: format!(
                    "intercept {intercept} overflows finite IEEE f32 Philips ScaleIntercept"
                ),
            });
        }
        object.put_element(DataElement::new(
            private_tag(PHILIPS_MR_GROUP, block, PHILIPS_MR_SCALE_INTERCEPT),
            VR::FL,
            PrimitiveValue::from(philips_intercept),
        ));
        object.put_element(DataElement::new(
            private_tag(PHILIPS_MR_GROUP, block, PHILIPS_MR_SCALE_SLOPE),
            VR::FL,
            PrimitiveValue::from(philips_scale),
        ));
        match window {
            Some((center, width)) => {
                object.put_element(DataElement::new(
                    private_tag(PHILIPS_MR_GROUP, block, PHILIPS_MR_WINDOW_CENTER),
                    VR::DS,
                    PrimitiveValue::from(center),
                ));
                object.put_element(DataElement::new(
                    private_tag(PHILIPS_MR_GROUP, block, PHILIPS_MR_WINDOW_WIDTH),
                    VR::DS,
                    PrimitiveValue::from(width),
                ));
            }
            None => {
                object.remove_element(private_tag(
                    PHILIPS_MR_GROUP,
                    block,
                    PHILIPS_MR_WINDOW_CENTER,
                ));
                object.remove_element(private_tag(
                    PHILIPS_MR_GROUP,
                    block,
                    PHILIPS_MR_WINDOW_WIDTH,
                ));
            }
        }
        for &offset in PHILIPS_MR_STALE_DD001_OFFSETS {
            object.remove_element(private_tag(PHILIPS_MR_GROUP, block, offset));
        }
    }

    if let Some(block) =
        find_private_creator_block(object, PHILIPS_MR_GROUP, PHILIPS_MR_IMAGING_DD_005)
    {
        object.remove_element(private_tag(
            PHILIPS_MR_GROUP,
            block,
            PHILIPS_MR_DD005_RESCALE_INTERCEPT,
        ));
        object.remove_element(private_tag(
            PHILIPS_MR_GROUP,
            block,
            PHILIPS_MR_DD005_RESCALE_SLOPE,
        ));
        for &offset in PHILIPS_MR_STALE_DD005_OFFSETS {
            object.remove_element(private_tag(PHILIPS_MR_GROUP, block, offset));
        }
    }

    if let Some(block) =
        find_private_creator_block(object, PHILIPS_PART_SLICE_GROUP, PHILIPS_MR_PART)
    {
        object.put_element(DataElement::new(
            private_tag(PHILIPS_PART_SLICE_GROUP, block, PHILIPS_PART_SLICE_NUMBER),
            VR::IS,
            PrimitiveValue::from(slice_index_1based.to_string()),
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use dicom::dictionary_std::uids;
    use dicom::object::{open_file, FileMetaTableBuilder};
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn decodes_philips_fp_across_different_per_echo_scale_slopes() {
        let echo1 = PhilipsIntensityScaling {
            rescale_slope: 2.0,
            rescale_intercept: 0.0,
            scale_slope: Some(0.5),
            scale_intercept: Some(0.0),
        };
        let echo2 = PhilipsIntensityScaling {
            rescale_slope: 5.0,
            rescale_intercept: 0.0,
            scale_slope: Some(0.25),
            scale_intercept: Some(0.0),
        };
        assert!((echo1.decode_floating_point(500.0).unwrap() - 1000.0).abs() < 1e-9);
        assert!((echo2.decode_floating_point(250.0).unwrap() - 1000.0).abs() < 1e-9);
    }

    #[test]
    fn decodes_implicit_vr_un_private_fl_scale_slope_and_rejects_invalid_slope() {
        let mut obj = InMemDicomObject::new_empty();
        obj.put_element(DataElement::new(
            Tag(PHILIPS_MR_GROUP, 0x0010),
            VR::UN,
            PrimitiveValue::from(PHILIPS_MR_IMAGING_DD_001.as_bytes().to_vec()),
        ));
        obj.put_element(DataElement::new(
            private_tag(PHILIPS_MR_GROUP, 0x10, PHILIPS_MR_SCALE_SLOPE),
            VR::UN,
            PrimitiveValue::from(0.25_f32.to_le_bytes().to_vec()),
        ));
        obj.put_element(DataElement::new(
            private_tag(PHILIPS_MR_GROUP, 0x10, PHILIPS_MR_SCALE_INTERCEPT),
            VR::UN,
            PrimitiveValue::from(1.5_f32.to_le_bytes().to_vec()),
        ));
        let scaling = PhilipsIntensityScaling::from_object(&obj).unwrap();
        assert_eq!(scaling.scale_slope, Some(0.25));
        assert_eq!(scaling.scale_intercept, Some(1.5));

        // Present but invalid (zero or unparseable) ScaleSlope must fail rather than return None.
        let mut bad = InMemDicomObject::new_empty();
        bad.put_element(DataElement::new(
            Tag(PHILIPS_MR_GROUP, 0x0010),
            VR::LO,
            PHILIPS_MR_IMAGING_DD_001,
        ));
        bad.put_element(DataElement::new(
            private_tag(PHILIPS_MR_GROUP, 0x10, PHILIPS_MR_SCALE_SLOPE),
            VR::FL,
            PrimitiveValue::from(0.0_f32),
        ));
        assert!(PhilipsIntensityScaling::from_object(&bad).is_err());

        // Round-trip two Implicit VR Little Endian files with distinct FL ScaleSlopes (0.5 vs 0.25).
        let temp = tempdir().unwrap();
        for (idx, expected_ss) in [0.5_f32, 0.25_f32].into_iter().enumerate() {
            let mut file_obj = InMemDicomObject::new_empty();
            file_obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                PrimitiveValue::from("1.2.840.10008.5.1.4.1.1.4"),
            ));
            file_obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                PrimitiveValue::from(format!("1.2.826.0.1.3680043.10.511.90.{idx}")),
            ));
            file_obj.put_element(DataElement::new(
                Tag(PHILIPS_MR_GROUP, 0x0010),
                VR::LO,
                PrimitiveValue::from(PHILIPS_MR_IMAGING_DD_001),
            ));
            file_obj.put_element(DataElement::new(
                private_tag(PHILIPS_MR_GROUP, 0x10, PHILIPS_MR_SCALE_SLOPE),
                VR::FL,
                PrimitiveValue::from(expected_ss),
            ));
            file_obj.put_element(DataElement::new(
                private_tag(PHILIPS_MR_GROUP, 0x10, PHILIPS_MR_SCALE_INTERCEPT),
                VR::FL,
                PrimitiveValue::from(0.0_f32),
            ));
            let path = temp.path().join(format!("implicit_{idx}.dcm"));
            file_obj
                .with_meta(
                    FileMetaTableBuilder::new()
                        .transfer_syntax(uids::IMPLICIT_VR_LITTLE_ENDIAN)
                        .media_storage_sop_class_uid("1.2.840.10008.5.1.4.1.1.4")
                        .media_storage_sop_instance_uid(format!(
                            "1.2.826.0.1.3680043.10.511.90.{idx}"
                        )),
                )
                .unwrap()
                .write_to_file(&path)
                .unwrap();

            let loaded = open_file(&path).unwrap();
            let decoded = PhilipsIntensityScaling::from_object(&loaded).unwrap();
            assert_eq!(decoded.scale_slope, Some(f64::from(expected_ss)));
        }
    }

    #[test]
    fn decodes_defined_length_implicit_vr_un_private_sequence_2005_xx0f() {
        // Build an Implicit VR Little Endian inner item containing Philips DD 001 ScaleSlope = 0.25.
        let mut inner = InMemDicomObject::new_empty();
        inner.put_element(DataElement::new(
            Tag(PHILIPS_MR_GROUP, 0x0010),
            VR::LO,
            PHILIPS_MR_IMAGING_DD_001,
        ));
        inner.put_element(DataElement::new(
            private_tag(PHILIPS_MR_GROUP, 0x10, PHILIPS_MR_SCALE_SLOPE),
            VR::FL,
            PrimitiveValue::from(0.25_f32),
        ));
        let mut item_payload = Vec::new();
        inner
            .write_dataset_with_ts(&mut item_payload, &IMPLICIT_VR_LITTLE_ENDIAN.erased())
            .unwrap();
        let mut raw_seq = Vec::with_capacity(8 + item_payload.len());
        raw_seq.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]); // Item tag
        raw_seq.extend_from_slice(&(item_payload.len() as u32).to_le_bytes()); // Defined length
        raw_seq.extend_from_slice(&item_payload);

        let mut per_frame = InMemDicomObject::new_empty();
        per_frame.put_element(DataElement::new(
            Tag(PHILIPS_MR_GROUP, 0x0014),
            VR::UN,
            PrimitiveValue::from(PHILIPS_MR_IMAGING_DD_005.as_bytes().to_vec()),
        ));
        per_frame.put_element(DataElement::new(
            private_tag(PHILIPS_MR_GROUP, 0x14, PHILIPS_MR_DD005_IMAGE_ATTRS_SEQ),
            VR::UN,
            PrimitiveValue::from(raw_seq),
        ));

        let scaling = PhilipsIntensityScaling::from_scopes([&per_frame]).unwrap();
        assert_eq!(scaling.scale_slope, Some(0.25));

        // Nested undefined-length sequence inside an undefined-length 2005,xx0F UN item must not
        // truncate the outer item before ScaleSlope.
        let mut nested_item_payload = Vec::new();
        let mut nested = InMemDicomObject::new_empty();
        nested.put_element(DataElement::new(tags::CODE_VALUE, VR::SH, "NEST"));
        nested
            .write_dataset_with_ts(
                &mut nested_item_payload,
                &IMPLICIT_VR_LITTLE_ENDIAN.erased(),
            )
            .unwrap();

        let mut outer_payload = Vec::new();
        // Nested sequence tag (0008,1150 -> use standard SQ 0008,1115) with undefined length
        outer_payload.extend_from_slice(&[0x08, 0x00, 0x15, 0x11, 0xFF, 0xFF, 0xFF, 0xFF]);
        // Inner item with undefined length + payload + item delim + seq delim
        outer_payload.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0, 0xFF, 0xFF, 0xFF, 0xFF]);
        outer_payload.extend_from_slice(&nested_item_payload);
        outer_payload.extend_from_slice(&[0xFE, 0xFF, 0x0D, 0xE0, 0x00, 0x00, 0x00, 0x00]);
        outer_payload.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0, 0x00, 0x00, 0x00, 0x00]);
        // Followed by Philips DD 001 creator + ScaleSlope = 0.25
        outer_payload.extend_from_slice(&item_payload);

        let mut undef_seq = Vec::new();
        undef_seq.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0, 0xFF, 0xFF, 0xFF, 0xFF]);
        undef_seq.extend_from_slice(&outer_payload);
        undef_seq.extend_from_slice(&[0xFE, 0xFF, 0x0D, 0xE0, 0x00, 0x00, 0x00, 0x00]);

        let mut pf_nested = InMemDicomObject::new_empty();
        pf_nested.put_element(DataElement::new(
            Tag(PHILIPS_MR_GROUP, 0x0014),
            VR::UN,
            PrimitiveValue::from(PHILIPS_MR_IMAGING_DD_005.as_bytes().to_vec()),
        ));
        pf_nested.put_element(DataElement::new(
            private_tag(PHILIPS_MR_GROUP, 0x14, PHILIPS_MR_DD005_IMAGE_ATTRS_SEQ),
            VR::UN,
            PrimitiveValue::from(undef_seq),
        ));
        let nested_scaling = PhilipsIntensityScaling::from_scopes([&pf_nested]).unwrap();
        assert_eq!(nested_scaling.scale_slope, Some(0.25));

        // Zero-length present ScaleSlope must fail rather than silently fall back to None.
        let mut empty_ss = InMemDicomObject::new_empty();
        empty_ss.put_element(DataElement::new(
            Tag(PHILIPS_MR_GROUP, 0x0010),
            VR::LO,
            PHILIPS_MR_IMAGING_DD_001,
        ));
        empty_ss.put_element(DataElement::new(
            private_tag(PHILIPS_MR_GROUP, 0x10, PHILIPS_MR_SCALE_SLOPE),
            VR::FL,
            PrimitiveValue::Empty,
        ));
        assert!(PhilipsIntensityScaling::from_object(&empty_ss).is_err());
    }

    #[test]
    fn deep_nesting_with_undefined_length_un_errors_instead_of_silently_dropping_scale_slope() {
        let build_part10_with_nesting = |levels: usize| -> Vec<u8> {
            // Build a Part 10 Explicit VR LE file containing `levels` nested defined-length SQs
            // followed by an undefined-length VR::UN private sequence (2005,140F) with an
            // Implicit VR item containing InStackPositionNumber + Philips ScaleSlope = 0.25.
            let mut inner = InMemDicomObject::new_empty();
            inner.put_element(DataElement::new(
                tags::IN_STACK_POSITION_NUMBER,
                VR::UL,
                PrimitiveValue::from(1_u32),
            ));
            inner.put_element(DataElement::new(
                Tag(PHILIPS_MR_GROUP, 0x0010),
                VR::LO,
                PHILIPS_MR_IMAGING_DD_001,
            ));
            inner.put_element(DataElement::new(
                private_tag(PHILIPS_MR_GROUP, 0x10, PHILIPS_MR_SCALE_SLOPE),
                VR::FL,
                PrimitiveValue::from(0.25_f32),
            ));
            let mut item_payload = Vec::new();
            inner
                .write_dataset_with_ts(&mut item_payload, &IMPLICIT_VR_LITTLE_ENDIAN.erased())
                .unwrap();

            let mut dataset = Vec::new();
            // Build `levels` nested (0008,1115) defined-length SQs from inside out.
            let mut nested_sq = Vec::new();
            for _ in 0..levels {
                let mut wrapped = Vec::new();
                wrapped.extend_from_slice(&[0x08, 0x00, 0x15, 0x11, b'S', b'Q', 0, 0]);
                let item_total = (8 + nested_sq.len()) as u32;
                wrapped.extend_from_slice(&item_total.to_le_bytes());
                wrapped.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
                wrapped.extend_from_slice(&(nested_sq.len() as u32).to_le_bytes());
                wrapped.extend_from_slice(&nested_sq);
                nested_sq = wrapped;
            }
            dataset.extend_from_slice(&nested_sq);

            // Private creator (2005,0014) LO "Philips MR Imaging DD 005 "
            let creator = b"Philips MR Imaging DD 005 ";
            dataset.extend_from_slice(&[0x05, 0x20, 0x14, 0x00, b'L', b'O']);
            dataset.extend_from_slice(&(creator.len() as u16).to_le_bytes());
            dataset.extend_from_slice(creator);

            // Private sequence (2005,140F) UN undefined length containing Implicit VR item
            dataset.extend_from_slice(&[
                0x05, 0x20, 0x0F, 0x14, b'U', b'N', 0, 0, 0xFF, 0xFF, 0xFF, 0xFF,
            ]);
            dataset.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
            dataset.extend_from_slice(&(item_payload.len() as u32).to_le_bytes());
            dataset.extend_from_slice(&item_payload);
            dataset.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0, 0, 0, 0, 0]);

            // Wrap with valid Part 10 file meta header (Explicit VR LE).
            let mut stub = InMemDicomObject::new_empty();
            stub.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                uids::ENHANCED_MR_IMAGE_STORAGE,
            ));
            let mut part10 = Vec::new();
            stub.with_meta(
                FileMetaTableBuilder::new()
                    .media_storage_sop_class_uid(uids::ENHANCED_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.3.4.5.6.7.8.9")
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN),
            )
            .unwrap()
            .write_all(&mut part10)
            .unwrap();
            let mut cursor = Cursor::new(&part10[128..]);
            let _ = FileMetaTable::from_reader(&mut cursor).unwrap();
            let header_end = 128 + cursor.position() as usize;
            part10.truncate(header_end);
            part10.extend_from_slice(&dataset);
            part10
        };

        let temp = tempfile::tempdir().unwrap();
        // 33 levels (within MAX_DICOM_NESTING_DEPTH = 64) succeeds and preserves ScaleSlope = 0.25.
        let ok_path = temp.path().join("depth33.dcm");
        fs::write(&ok_path, build_part10_with_nesting(33)).unwrap();
        let ok_obj = open_dicom_file(&ok_path).unwrap();
        let ok_scaling = PhilipsIntensityScaling::from_object(&ok_obj).unwrap();
        assert_eq!(ok_scaling.scale_slope, Some(0.25));

        // Beyond MAX_DICOM_NESTING_DEPTH must return Err instead of silently losing ScaleSlope.
        let deep_path = temp.path().join("depth65.dcm");
        fs::write(
            &deep_path,
            build_part10_with_nesting(MAX_DICOM_NESTING_DEPTH + 1),
        )
        .unwrap();
        assert!(open_dicom_file(&deep_path).is_err());
    }

    #[test]
    fn rle_encapsulated_enhanced_mr_with_undef_un_recovers_philips_scale_slope() {
        let mut inner = InMemDicomObject::new_empty();
        inner.put_element(DataElement::new(
            tags::IN_STACK_POSITION_NUMBER,
            VR::UL,
            PrimitiveValue::from(1_u32),
        ));
        inner.put_element(DataElement::new(
            Tag(PHILIPS_MR_GROUP, 0x0010),
            VR::LO,
            PHILIPS_MR_IMAGING_DD_001,
        ));
        inner.put_element(DataElement::new(
            private_tag(PHILIPS_MR_GROUP, 0x10, PHILIPS_MR_SCALE_SLOPE),
            VR::FL,
            PrimitiveValue::from(0.25_f32),
        ));
        let mut item_payload = Vec::new();
        inner
            .write_dataset_with_ts(&mut item_payload, &IMPLICIT_VR_LITTLE_ENDIAN.erased())
            .unwrap();

        let mut dataset = Vec::new();
        let creator = b"Philips MR Imaging DD 005 ";
        dataset.extend_from_slice(&[0x05, 0x20, 0x14, 0x00, b'L', b'O']);
        dataset.extend_from_slice(&(creator.len() as u16).to_le_bytes());
        dataset.extend_from_slice(creator);
        dataset.extend_from_slice(&[
            0x05, 0x20, 0x0F, 0x14, b'U', b'N', 0, 0, 0xFF, 0xFF, 0xFF, 0xFF,
        ]);
        dataset.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
        dataset.extend_from_slice(&(item_payload.len() as u32).to_le_bytes());
        dataset.extend_from_slice(&item_payload);
        dataset.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0, 0, 0, 0, 0]);
        // Encapsulated PixelData (7FE0,0010 OB undefined length: empty BOT + 1 dummy RLE fragment)
        dataset.extend_from_slice(&[
            0xE0, 0x7F, 0x10, 0x00, b'O', b'B', 0, 0, 0xFF, 0xFF, 0xFF, 0xFF,
        ]);
        dataset.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0, 0, 0, 0, 0]);
        dataset.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0, 4, 0, 0, 0, 0, 0, 0, 0]);
        dataset.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0, 0, 0, 0, 0]);

        let mut stub = InMemDicomObject::new_empty();
        stub.put_element(DataElement::new(
            tags::SOP_CLASS_UID,
            VR::UI,
            uids::ENHANCED_MR_IMAGE_STORAGE,
        ));
        let mut part10 = Vec::new();
        stub.with_meta(
            FileMetaTableBuilder::new()
                .media_storage_sop_class_uid(uids::ENHANCED_MR_IMAGE_STORAGE)
                .media_storage_sop_instance_uid("1.2.3.4.5.6.7.8.99")
                .transfer_syntax(uids::RLE_LOSSLESS),
        )
        .unwrap()
        .write_all(&mut part10)
        .unwrap();
        let mut cursor = Cursor::new(&part10[128..]);
        let _ = FileMetaTable::from_reader(&mut cursor).unwrap();
        part10.truncate(128 + cursor.position() as usize);
        part10.extend_from_slice(&dataset);

        let temp = tempfile::tempdir().unwrap();
        let rle_path = temp.path().join("rle_undef_un.dcm");
        fs::write(&rle_path, part10).unwrap();
        let loaded = open_dicom_file(&rle_path).unwrap();
        let scaling = PhilipsIntensityScaling::from_object(&loaded).unwrap();
        assert_eq!(scaling.scale_slope, Some(0.25));
    }

    #[test]
    fn private_creator_lookup_accepts_non_lo_vr_for_scaling_and_sanitizes_identity_tags() {
        // Non-conforming anonymizers sometimes store private creators with VR::SH instead of LO;
        // find_private_creator_block and PhilipsIntensityScaling must still resolve them.
        let mut obj = InMemDicomObject::new_empty();
        obj.put_element(DataElement::new(
            Tag(PHILIPS_MR_GROUP, 0x0010),
            VR::SH,
            PHILIPS_MR_IMAGING_DD_001,
        ));
        obj.put_element(DataElement::new(
            private_tag(PHILIPS_MR_GROUP, 0x10, PHILIPS_MR_SCALE_SLOPE),
            VR::FL,
            PrimitiveValue::from(0.5_f32),
        ));
        obj.put_element(DataElement::new(
            private_tag(PHILIPS_MR_GROUP, 0x10, PHILIPS_MR_SCALE_INTERCEPT),
            VR::FL,
            PrimitiveValue::from(1.0_f32),
        ));
        assert_eq!(
            find_private_creator_block(&obj, PHILIPS_MR_GROUP, PHILIPS_MR_IMAGING_DD_001),
            Some(0x10)
        );
        let scaling = PhilipsIntensityScaling::from_object(&obj).unwrap();
        assert_eq!(scaling.scale_slope, Some(0.5));
        assert_eq!(scaling.scale_intercept, Some(1.0));

        // Malformed IS with embedded newline, non-4-byte UN for SL, and textual VR for SL
        // must be omitted rather than corrupting the one-line diagnostic summary.
        let mut diag = InMemDicomObject::new_empty();
        diag.put_element(DataElement::new(
            Tag(PHILIPS_IMAGING_GROUP, 0x0010),
            VR::LO,
            PHILIPS_IMAGING_DD_001,
        ));
        diag.put_element(DataElement::new(
            private_tag(
                PHILIPS_IMAGING_GROUP,
                0x10,
                PHILIPS_IMAGING_RECONSTRUCTION_NUMBER,
            ),
            VR::UN,
            PrimitiveValue::from(b"6\ninjected=1".to_vec()),
        ));
        diag.put_element(DataElement::new(
            private_tag(
                PHILIPS_IMAGING_GROUP,
                0x10,
                PHILIPS_IMAGING_ACQUISITION_NUMBER,
            ),
            VR::IS,
            "12",
        ));
        // 2-byte UN for SL (must be exact 4-byte LE i32) -> omitted.
        diag.put_element(DataElement::new(
            private_tag(
                PHILIPS_IMAGING_GROUP,
                0x10,
                PHILIPS_IMAGING_NUMBER_OF_ECHOES,
            ),
            VR::UN,
            PrimitiveValue::from(vec![0x36, 0x00]),
        ));
        // Leading control char (e.g. tab) in UN bytes for IS must also be omitted.
        diag.put_element(DataElement::new(
            Tag(PHILIPS_PART_SLICE_GROUP, 0x0010),
            VR::LO,
            PHILIPS_MR_PART,
        ));
        diag.put_element(DataElement::new(
            private_tag(
                PHILIPS_PART_SLICE_GROUP,
                0x10,
                PHILIPS_PART_RECONSTRUCTION_NUMBER,
            ),
            VR::UN,
            PrimitiveValue::from(b"\t12".to_vec()),
        ));
        let entries = inspect_philips_identity_tags(&diag);
        assert_eq!(entries, vec!["Philips Imaging DD 001(2001,107B)=12"]);
        assert!(entries
            .iter()
            .all(|e| !e.contains('\n') && !e.contains('\r')));
    }
}
