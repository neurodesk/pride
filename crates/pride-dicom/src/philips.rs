//! Philips private DICOM creator resolution, Implicit/Explicit VR private decoding,
//! floating-point intensity decoding, and write-side scaling/window normalization.

use std::io::Cursor;

use dicom::core::header::HasLength;
use dicom::core::{DataElement, PrimitiveValue, Tag, VR};
use dicom::dictionary_std::tags;
use dicom::object::mem::InMemElement;
use dicom::object::InMemDicomObject;
use dicom::transfer_syntax::entries::IMPLICIT_VR_LITTLE_ENDIAN;
use serde::Serialize;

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

/// Offset for `Slice Number MR` in `Philips Imaging DD 001`.
pub const PHILIPS_IMAGING_SLICE_NUMBER: u8 = 0x0a;
/// Offset for `Slice Orientation` in `Philips Imaging DD 001`.
pub const PHILIPS_IMAGING_SLICE_ORIENTATION: u8 = 0x0b;
/// Offset for `Number of Slices MR` in `Philips Imaging DD 001`.
pub const PHILIPS_IMAGING_NUMBER_OF_SLICES: u8 = 0x18;

/// Offset for `MR Scale Intercept` (`2005,xx0D`) in `Philips MR Imaging DD 001`.
pub const PHILIPS_MR_SCALE_INTERCEPT: u8 = 0x0d;
/// Offset for `MR Scale Slope` (`2005,xx0E`) in `Philips MR Imaging DD 001`.
pub const PHILIPS_MR_SCALE_SLOPE: u8 = 0x0e;
/// Offset for private `Window Center` (`2005,xx0F`) in `Philips MR Imaging DD 001`.
pub const PHILIPS_MR_WINDOW_CENTER: u8 = 0x0f;
/// Offset for private `Window Width` (`2005,xx10`) in `Philips MR Imaging DD 001`.
pub const PHILIPS_MR_WINDOW_WIDTH: u8 = 0x10;

/// Offsets in `Philips MR Imaging DD 005`: duplicate rescale (`0x09`/`0x0A`) and
/// per-frame `MR Image Attributes Sequence` (`0x0F`).
pub const PHILIPS_MR_DD005_RESCALE_INTERCEPT: u8 = 0x09;
pub const PHILIPS_MR_DD005_RESCALE_SLOPE: u8 = 0x0a;
pub const PHILIPS_MR_DD005_IMAGE_ATTRS_SEQ: u8 = 0x0f;

/// Offset for `Slice Number` (`0021,xx20`) in `Philips MR/PART`.
pub const PHILIPS_PART_SLICE_NUMBER: u8 = 0x20;

const PHILIPS_IMAGING_STALE_DD001_OFFSETS: &[u8] = &[0x08, 0x15, 0x17, 0x2d, 0x35, 0x5f, 0x60];
const PHILIPS_MR_STALE_DD001_OFFSETS: &[u8] = &[
    0x00, 0x01, 0x02, 0x04, 0x08, 0x09, 0x0a, 0x47, 0x67, 0x71, 0x72, 0x73, 0x74, 0x75, 0x76, 0x78,
    0x79, 0x7a, 0x7e, 0x81, 0x86, 0x87, 0x95, 0x9e,
];
const PHILIPS_MR_STALE_DD005_OFFSETS: &[u8] = &[0x0f, 0x3c];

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

/// Locate the allocated block (`0x10..=0xFF`) for a Philips private creator inside `object`.
pub fn find_private_creator_block(
    object: &InMemDicomObject,
    group: u16,
    creator: &str,
) -> Option<u8> {
    for block in 0x0010_u16..=0x00ff_u16 {
        if let Ok(element) = object.element(Tag(group, block)) {
            if decode_private_ascii(element).as_deref() == Some(creator) {
                return u8::try_from(block).ok();
            }
        }
    }
    None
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
        object.put_element(DataElement::new(
            private_tag(PHILIPS_MR_GROUP, block, PHILIPS_MR_SCALE_INTERCEPT),
            VR::FL,
            PrimitiveValue::from(intercept as f32),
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
}
