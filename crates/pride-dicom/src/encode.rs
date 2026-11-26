//! Output pixel encoding strategies for discrete label maps and continuous quantitative maps.
//!
//! Quantitative maps reserve `SV = 0` (`PixelPaddingValue = 0`) for missing/invalid/outside-ROI
//! voxels, map finite values onto `1..=65535`, and snap `slope` and `intercept` to exact 16-char
//! DICOM `DS` strings so public `RescaleSlope`/`RescaleIntercept` (`DS`) and `RWVM` (`FD`) match
//! identically.

use dicom::core::value::DataSetSequence;
use dicom::core::{DataElement, PrimitiveValue, VR};
use dicom::dictionary_std::tags;
use dicom::object::InMemDicomObject;

use crate::{DicomError, Result};

const DICOM_DS_MAX_LEN: usize = 16;
const QUANTITATIVE_MIN_STORED: u16 = 1;
const QUANTITATIVE_STORED_SPAN: f64 = (u16::MAX - QUANTITATIVE_MIN_STORED) as f64;

/// Linear `u16` rescaling parameters (`physical = stored * slope + intercept`) with `SV = 0`
/// reserved for invalid/background pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuantitativeRescale {
    /// Positive DS-exact linear slope (`RescaleSlope` and `RealWorldValueSlope`).
    pub slope: f64,
    /// DS-exact linear intercept (`RescaleIntercept` and `RealWorldValueIntercept`).
    pub intercept: f64,
}

impl QuantitativeRescale {
    /// Fixed linear scaling (recommended for bounded clinical relaxation maps such as T1rho/T2 ms:
    /// e.g. `slope = 0.01`, `intercept = 0.0`, `SV = 0` invalid, `1..=65535` -> `0.01..=655.35 ms`).
    ///
    /// Both `slope` and `intercept` are snapped to their exact DICOM `DS` representations so public
    /// `DS` tags and `RWVM` `FD` tags agree bit-for-bit.
    ///
    /// # Errors
    /// Returns [`DicomError::Scaling`] if `slope` is non-finite or `<= 0.0`, or cannot be
    /// represented as a positive DICOM `DS`.
    pub fn fixed(slope: f64, intercept: f64) -> Result<Self> {
        if !slope.is_finite() || slope <= 0.0 || !intercept.is_finite() {
            return Err(DicomError::Scaling {
                reason: format!("invalid fixed scale slope={slope}, intercept={intercept}"),
            });
        }
        let ds_slope = parse_ds(&format_ds(slope))?;
        let ds_intercept = parse_ds(&format_ds(intercept))?;
        if !ds_slope.is_finite() || ds_slope <= 0.0 || !ds_intercept.is_finite() {
            return Err(DicomError::Scaling {
                reason: format!("fixed scale slope={slope} underflowed DS representation"),
            });
        }
        Ok(Self {
            slope: ds_slope,
            intercept: ds_intercept,
        })
    }

    /// Dynamic full-range `u16` scaling across all finite values mapped onto `1..=65535` (with
    /// `SV = 0` reserved for missing/invalid pixels).
    ///
    /// Snaps `intercept` and `slope` to exact DICOM `DS` values covering `[min, max]`.
    ///
    /// # Errors
    /// Returns [`DicomError::Scaling`] when no finite values exist.
    pub fn dynamic_from_finite(values: impl IntoIterator<Item = f32>) -> Result<Self> {
        let mut iter = values.into_iter().filter(|v| v.is_finite());
        let first = iter.next().ok_or_else(|| DicomError::Scaling {
            reason: "quantitative volume contains no finite voxel values".to_string(),
        })?;
        let (min, max) = iter.fold((first, first), |(lo, hi), v| (lo.min(v), hi.max(v)));
        let min_f64 = f64::from(min);
        let max_f64 = f64::from(max);

        let raw_slope = if max_f64 == min_f64 {
            // For constant volumes (including large magnitudes like 2.68e16 where ULP(min) > 1.0),
            // choose a slope large enough that `min - slope < min` in both f64 and 16-char DICOM DS.
            (min_f64.abs() * 1e-9).max(1.0)
        } else {
            ((max_f64 - min_f64) / QUANTITATIVE_STORED_SPAN).max(min_f64.abs() * 1e-12)
        };
        let mut ds_slope = ds_at_or_above(raw_slope)?;
        let mut ds_intercept = ds_at_or_below(min_f64 - ds_slope)?;
        for _ in 0..4 {
            if f64::from(u16::MAX) * ds_slope + ds_intercept < max_f64 {
                ds_slope = ds_at_or_above((max_f64 - ds_intercept) / f64::from(u16::MAX))?;
            }
            if ds_slope + ds_intercept > min_f64 {
                ds_intercept = ds_at_or_below(min_f64 - ds_slope)?;
            } else if f64::from(u16::MAX) * ds_slope + ds_intercept >= max_f64 {
                break;
            }
        }

        let scale = Self {
            slope: ds_slope,
            intercept: ds_intercept,
        };
        // Guarantee both finite extrema encode cleanly onto 1..=65535.
        scale.encode(Some(min))?;
        scale.encode(Some(max))?;
        Ok(scale)
    }

    /// Encode one optional physical float value into a stored `u16` pixel (`0` = invalid/missing,
    /// `1..=65535` = valid quantitative value).
    ///
    /// # Errors
    /// Returns [`DicomError::Scaling`] if a finite `f32` value falls outside the representable
    /// `[min_phys, max_phys]` endpoints (compared in `f32` precision) rather than silently clamping.
    pub fn encode(self, value: Option<f32>) -> Result<u16> {
        let Some(v) = value.filter(|v| v.is_finite()) else {
            return Ok(0);
        };
        let min_stored = f64::from(QUANTITATIVE_MIN_STORED);
        let max_stored = f64::from(u16::MAX);
        let min_phys = min_stored * self.slope + self.intercept;
        let max_phys = max_stored * self.slope + self.intercept;
        let v_f64 = f64::from(v);
        let in_f64_range = v_f64 >= min_phys && v_f64 <= max_phys;
        let raw = (v_f64 - self.intercept) / self.slope;
        let rounds_into_stored_range =
            raw.is_finite() && raw >= min_stored - 0.5 && raw <= max_stored + 0.5;
        let matches_nonzero_endpoint_f32 = |endpoint: f64| -> bool {
            let rounded = endpoint as f32;
            rounded.is_finite() && rounded != 0.0 && v == rounded
        };
        if !rounds_into_stored_range
            || !(in_f64_range
                || matches_nonzero_endpoint_f32(min_phys)
                || matches_nonzero_endpoint_f32(max_phys))
        {
            return Err(DicomError::Scaling {
                reason: format!(
                    "quantitative value {v} is outside representable range [{min_phys}, {max_phys}] \
                     (slope={}, intercept={})",
                    self.slope, self.intercept
                ),
            });
        }
        Ok(raw.round().clamp(min_stored, max_stored) as u16)
    }

    /// Build a DICOM `RealWorldValueMappingSequence` item for this rescale and UCUM unit,
    /// mapping stored values `1..=65535` (leaving `0` as `PixelPaddingValue`).
    pub fn build_rwvm_item(
        self,
        lut_label: &str,
        lut_explanation: &str,
        ucum_code: &str,
        ucum_meaning: &str,
    ) -> InMemDicomObject {
        let units = InMemDicomObject::from_element_iter([
            DataElement::new(tags::CODE_VALUE, VR::SH, ucum_code),
            DataElement::new(tags::CODING_SCHEME_DESIGNATOR, VR::SH, "UCUM"),
            DataElement::new(tags::CODE_MEANING, VR::LO, ucum_meaning),
        ]);
        let mut item = InMemDicomObject::new_empty();
        item.put_element(DataElement::new(tags::LUT_LABEL, VR::SH, lut_label));
        item.put_element(DataElement::new(
            tags::LUT_EXPLANATION,
            VR::LO,
            lut_explanation,
        ));
        item.put_element(DataElement::new(
            tags::REAL_WORLD_VALUE_FIRST_VALUE_MAPPED,
            VR::US,
            PrimitiveValue::from(QUANTITATIVE_MIN_STORED),
        ));
        item.put_element(DataElement::new(
            tags::REAL_WORLD_VALUE_LAST_VALUE_MAPPED,
            VR::US,
            PrimitiveValue::from(u16::MAX),
        ));
        item.put_element(DataElement::new(
            tags::REAL_WORLD_VALUE_SLOPE,
            VR::FD,
            PrimitiveValue::from(self.slope),
        ));
        item.put_element(DataElement::new(
            tags::REAL_WORLD_VALUE_INTERCEPT,
            VR::FD,
            PrimitiveValue::from(self.intercept),
        ));
        item.put_element(DataElement::new(
            tags::MEASUREMENT_UNITS_CODE_SEQUENCE,
            VR::SQ,
            DataSetSequence::from(vec![units]),
        ));
        item
    }
}

/// Compute a display window covering `0..=max_label` so discrete label maps never render black.
pub fn label_window(max_label: u16) -> (String, String) {
    let hi = f64::from(max_label.max(1));
    (format!("{}", hi / 2.0), format!("{}", hi + 1.0))
}

/// Format a floating-point number with full precision within DICOM's 16-character `DS` limit.
///
/// Uses scientific notation for small/large magnitudes so values like `1/65535` or `4e-7`
/// never silently truncate or underflow to zero.
pub fn format_ds(value: f64) -> String {
    if value == 0.0 {
        return "0".to_string();
    }
    // Try compact full-precision Display first (Rust's Ryū shortest exact round-trip string).
    let exact = format!("{value}");
    if exact.len() <= DICOM_DS_MAX_LEN {
        return exact;
    }
    // Fall back to highest-precision scientific notation that fits in 16 bytes.
    for precision in (1..=10).rev() {
        let candidate = format!("{value:.precision$e}");
        if candidate.len() <= DICOM_DS_MAX_LEN {
            return candidate;
        }
    }
    format!("{value:.1e}")
}

fn parse_ds(text: &str) -> Result<f64> {
    text.parse::<f64>().map_err(|err| DicomError::Scaling {
        reason: format!("failed to parse DS string '{text}': {err}"),
    })
}

fn ds_at_or_above(target: f64) -> Result<f64> {
    if !target.is_finite() || target <= 0.0 {
        return Err(DicomError::Scaling {
            reason: format!("non-positive slope target {target}"),
        });
    }
    let mut candidate = parse_ds(&format_ds(target))?;
    let mut delta = (target * 1e-12).max(f64::MIN_POSITIVE);
    for _ in 0..64 {
        if candidate >= target {
            return Ok(candidate);
        }
        candidate = parse_ds(&format_ds(target + delta))?;
        delta *= 2.0;
    }
    Err(DicomError::Scaling {
        reason: format!("could not represent slope >= {target} within 16-char DICOM DS"),
    })
}

fn ds_at_or_below(target: f64) -> Result<f64> {
    if !target.is_finite() {
        return Err(DicomError::Scaling {
            reason: format!("non-finite intercept target {target}"),
        });
    }
    let mut candidate = parse_ds(&format_ds(target))?;
    let mut step = (target.abs() * 1e-12).max(f64::MIN_POSITIVE);
    for _ in 0..64 {
        if candidate <= target {
            return Ok(candidate);
        }
        candidate = parse_ds(&format_ds(target - step))?;
        step *= 2.0;
    }
    Err(DicomError::Scaling {
        reason: format!("could not represent intercept <= {target} within 16-char DICOM DS"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_ds_preserves_small_slopes_without_truncating_to_zero() {
        let s1 = format_ds(1.0 / 65535.0);
        assert!(s1.len() <= 16);
        let p1: f64 = s1.parse().unwrap();
        assert!((p1 * 65535.0 - 1.0).abs() < 1e-6);

        let s2 = format_ds(4e-7);
        assert!(s2.len() <= 16);
        assert_eq!(s2.parse::<f64>().unwrap(), 4e-7);
    }

    #[test]
    fn fixed_ms_scaling_reserves_zero_for_invalid_and_rejects_out_of_range() {
        let scale = QuantitativeRescale::fixed(0.01, 0.0).unwrap();
        assert_eq!(scale.encode(None).unwrap(), 0);
        assert_eq!(scale.encode(Some(f32::NAN)).unwrap(), 0);
        assert_eq!(scale.encode(Some(45.23)).unwrap(), 4523);
        let decoded = f64::from(scale.encode(Some(45.23)).unwrap()) * scale.slope + scale.intercept;
        assert!((decoded - 45.23).abs() < 1e-6);
        // Exact f32 endpoint comparison: reject values strictly outside [min_phys, max_phys].
        assert_eq!(scale.encode(Some(0.01)).unwrap(), 1);
        assert_eq!(scale.encode(Some(655.35)).unwrap(), u16::MAX);
        assert!(scale.encode(Some(0.0)).is_err());
        assert!(scale.encode(Some(0.006)).is_err());
        assert!(scale.encode(Some(0.009_999_5)).is_err());
        assert!(scale.encode(Some(655.354)).is_err());
        assert!(scale.encode(Some(1000.0)).is_err());

        // Shifting intercept by -0.01 allows exact [0.00, 655.34] ms while keeping SV = 0 reserved.
        let zero_inclusive = QuantitativeRescale::fixed(0.01, -0.01).unwrap();
        assert_eq!(zero_inclusive.encode(Some(0.0)).unwrap(), 1);
        assert_eq!(zero_inclusive.encode(Some(655.34)).unwrap(), u16::MAX);
        assert!(zero_inclusive.encode(Some(655.35)).is_err());

        // Underflowed positive f32 ranges (both endpoints rounding to 0.0_f32) must still reject 0.0.
        assert!(QuantitativeRescale::fixed(1e-50, 0.0)
            .unwrap()
            .encode(Some(0.0))
            .is_err());
        assert!(QuantitativeRescale::fixed(1e-50, -7.5e-51)
            .unwrap()
            .encode(Some(0.0))
            .is_err());

        // Large scale whose upper endpoint exceeds f32::MAX must still accept valid in-range f32 values.
        let large_scale = QuantitativeRescale::fixed(1e34, 0.0).unwrap();
        assert_eq!(large_scale.encode(Some(1e34_f32)).unwrap(), 1);
        assert_eq!(large_scale.encode(Some(2e34_f32)).unwrap(), 2);
        assert!(large_scale.encode(Some(0.5e34_f32)).is_err());

        // Endpoint f32 rounding must not accept values whose raw stored index is outside [0.5, 65535.5].
        let narrow_offset = QuantitativeRescale::fixed(1e-6, 100.0).unwrap();
        assert!(narrow_offset.encode(Some(100.0_f32)).is_err());
    }

    #[test]
    fn dynamic_scaling_preserves_tiny_distinct_values_and_matches_ds_exactly() {
        let scale = QuantitativeRescale::dynamic_from_finite([0.0_f32, 0.5, 1.0]).unwrap();
        assert_eq!(scale.encode(None).unwrap(), 0);
        assert_eq!(scale.encode(Some(f32::NAN)).unwrap(), 0);
        let encoded_min = scale.encode(Some(0.0)).unwrap();
        let encoded_max = scale.encode(Some(1.0)).unwrap();
        assert!(encoded_min >= 1);
        assert!(encoded_max > encoded_min);
        let ds_slope: f64 = format_ds(scale.slope).parse().unwrap();
        let ds_intercept: f64 = format_ds(scale.intercept).parse().unwrap();
        assert_eq!(ds_slope, scale.slope);
        assert_eq!(ds_intercept, scale.intercept);
        let decoded_max = f64::from(encoded_max) * ds_slope + ds_intercept;
        assert!((decoded_max - 1.0).abs() <= ds_slope);

        // Magnitude-aware DS rounding must distinguish tiny values like 1e-9 and 2e-9.
        let tiny = QuantitativeRescale::dynamic_from_finite([1e-9_f32, 2e-9_f32]).unwrap();
        let lo = tiny.encode(Some(1e-9_f32)).unwrap();
        let hi = tiny.encode(Some(2e-9_f32)).unwrap();
        assert_eq!(lo, 1);
        assert_eq!(hi, u16::MAX);

        // Large-magnitude constant volumes (where 1.0 < ULP(min) in f64) must still encode cleanly.
        for constant in [0.0_f32, 2.684_354_6e16_f32, -2.684_354_6e16_f32, f32::MAX] {
            let const_scale = QuantitativeRescale::dynamic_from_finite([constant]).unwrap();
            let stored = const_scale.encode(Some(constant)).unwrap();
            assert!(stored >= 1, "constant {constant} must not map to SV=0");
        }
        let full_span = QuantitativeRescale::dynamic_from_finite([0.0_f32, f32::MAX]).unwrap();
        assert!(full_span.encode(Some(0.0_f32)).unwrap() >= 1);
        assert!(full_span.encode(Some(f32::MAX)).unwrap() >= 1);
    }
}
