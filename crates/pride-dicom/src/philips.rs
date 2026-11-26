//! Philips private DICOM creator resolution, floating-point intensity decoding, and write-side
//! scaling/window normalization.

use dicom::core::{DataElement, PrimitiveValue, Tag, VR};
use dicom::dictionary_std::tags;
use dicom::object::mem::InMemElement;
use dicom::object::InMemDicomObject;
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

/// Offsets in `Philips MR Imaging DD 005` (`2005,xx09` / `2005,xx0A` duplicate rescale,
/// `2005,xx0F` nested MR Image Attributes Sequence).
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

/// Decode a private element string value, handling both Explicit VR strings and Implicit VR bytes.
pub fn decode_private_ascii(element: &InMemElement) -> Option<String> {
    if let Ok(text) = element.to_str() {
        return Some(text.trim_end_matches(['\0', ' ']).trim().to_string());
    }
    let bytes = element.to_bytes().ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;
    Some(text.trim_end_matches(['\0', ' ']).trim().to_string())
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
    /// Enhanced MR functional-group item.
    pub fn from_object(object: &InMemDicomObject) -> Self {
        let rescale_slope = read_f64(object, tags::RESCALE_SLOPE).unwrap_or(1.0);
        let rescale_intercept = read_f64(object, tags::RESCALE_INTERCEPT).unwrap_or(0.0);
        let (scale_intercept, scale_slope) = if let Some(block) =
            find_private_creator_block(object, PHILIPS_MR_GROUP, PHILIPS_MR_IMAGING_DD_001)
        {
            (
                read_f64(
                    object,
                    private_tag(PHILIPS_MR_GROUP, block, PHILIPS_MR_SCALE_INTERCEPT),
                ),
                read_f64(
                    object,
                    private_tag(PHILIPS_MR_GROUP, block, PHILIPS_MR_SCALE_SLOPE),
                ),
            )
        } else {
            (None, None)
        };

        Self {
            rescale_slope,
            rescale_intercept,
            scale_slope,
            scale_intercept,
        }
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

fn read_f64(object: &InMemDicomObject, tag: Tag) -> Option<f64> {
    let element = object.element(tag).ok()?;
    if let Ok(value) = element.to_float64() {
        return value.is_finite().then_some(value);
    }
    if let Ok(value) = element.to_float32() {
        let wide = f64::from(value);
        return wide.is_finite().then_some(wide);
    }
    element
        .to_str()
        .ok()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_philips_fp_across_different_per_echo_scale_slopes() {
        // Two echoes with the same true physical signal FP = 1000.0, stored differently
        // because Philips chose different per-echo RS and SS.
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
        // Echo 1: DV = 500 * 2 = 1000, FP = 1000 / (2 * 0.5) = 1000.
        // Echo 2: DV = 250 * 5 = 1250, FP = 1250 / (5 * 0.25) = 1000.
        assert!((echo1.decode_floating_point(500.0).unwrap() - 1000.0).abs() < 1e-9);
        assert!((echo2.decode_floating_point(250.0).unwrap() - 1000.0).abs() < 1e-9);
    }
}
