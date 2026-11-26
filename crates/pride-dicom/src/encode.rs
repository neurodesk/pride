//! Output pixel encoding strategies for discrete label maps and continuous quantitative maps.

use dicom::core::value::DataSetSequence;
use dicom::core::{DataElement, PrimitiveValue, VR};
use dicom::dictionary_std::tags;
use dicom::object::InMemDicomObject;

use crate::{DicomError, Result};

/// Linear `u16` rescaling parameters (`physical = stored * slope + intercept`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuantitativeRescale {
    /// Positive linear slope (`RescaleSlope` and `RealWorldValueSlope`).
    pub slope: f64,
    /// Linear intercept (`RescaleIntercept` and `RealWorldValueIntercept`).
    pub intercept: f64,
    /// Reserved stored value for invalid / background / outside-ROI pixels when `Some`.
    pub invalid_stored_value: Option<u16>,
}

impl QuantitativeRescale {
    /// Fixed linear scaling (recommended for bounded clinical relaxation maps such as T1rho/T2 ms:
    /// e.g. `slope = 0.01`, `intercept = 0.0`, `SV = 0` reserved for background/invalid, range
    /// `0.01..=655.35 ms`).
    ///
    /// # Errors
    /// Returns [`DicomError::Scaling`] if `slope` is non-finite or `<= 0.0`.
    pub fn fixed(slope: f64, intercept: f64, reserve_zero_for_invalid: bool) -> Result<Self> {
        if !slope.is_finite() || slope <= 0.0 || !intercept.is_finite() {
            return Err(DicomError::Scaling {
                reason: format!("invalid fixed scale slope={slope}, intercept={intercept}"),
            });
        }
        Ok(Self {
            slope,
            intercept,
            invalid_stored_value: reserve_zero_for_invalid.then_some(0),
        })
    }

    /// Dynamic full-range `u16` scaling across all finite values (used for signed maps like QSM ppm).
    ///
    /// # Errors
    /// Returns [`DicomError::Scaling`] when no finite values exist.
    pub fn dynamic_from_finite(values: impl IntoIterator<Item = f32>) -> Result<Self> {
        let mut iter = values.into_iter().filter(|v| v.is_finite());
        let first = iter.next().ok_or_else(|| DicomError::Scaling {
            reason: "quantitative volume contains no finite voxel values".to_string(),
        })?;
        let (min, max) = iter.fold((first, first), |(lo, hi), v| (lo.min(v), hi.max(v)));
        let slope = if max == min {
            1.0
        } else {
            (f64::from(max) - f64::from(min)) / f64::from(u16::MAX)
        };
        Ok(Self {
            slope,
            intercept: f64::from(min),
            invalid_stored_value: None,
        })
    }

    /// Encode one optional physical float value into a stored `u16` pixel.
    pub fn encode(self, value: Option<f32>) -> u16 {
        let Some(v) = value.filter(|v| v.is_finite()) else {
            return self.invalid_stored_value.unwrap_or(0);
        };
        let min_stored = if self.invalid_stored_value == Some(0) {
            1.0
        } else {
            0.0
        };
        let raw = ((f64::from(v) - self.intercept) / self.slope).round();
        raw.clamp(min_stored, f64::from(u16::MAX)) as u16
    }

    /// Build a DICOM `RealWorldValueMappingSequence` item for this rescale and UCUM unit.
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
        let first_mapped = if self.invalid_stored_value == Some(0) {
            1_u16
        } else {
            0_u16
        };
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
            PrimitiveValue::from(first_mapped),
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

/// Format a floating-point number within DICOM's 16-character `DS` limit.
pub fn format_ds(value: f64) -> String {
    let fixed = format!("{value:.6}");
    let trimmed = fixed.trim_end_matches('0').trim_end_matches('.');
    if !trimmed.is_empty() && trimmed.len() <= 16 && trimmed != "-0" {
        return trimmed.to_string();
    }
    format!("{value:.8e}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_ms_scaling_reserves_zero_for_invalid_and_decodes_accurately() {
        let scale = QuantitativeRescale::fixed(0.01, 0.0, true).unwrap();
        assert_eq!(scale.encode(None), 0);
        assert_eq!(scale.encode(Some(f32::NAN)), 0);
        assert_eq!(scale.encode(Some(45.23)), 4523);
        let decoded = f64::from(scale.encode(Some(45.23))) * scale.slope + scale.intercept;
        assert!((decoded - 45.23).abs() < 1e-6);
    }

    #[test]
    fn dynamic_ppm_scaling_covers_signed_range() {
        let scale = QuantitativeRescale::dynamic_from_finite([-0.25_f32, 0.0, 0.5]).unwrap();
        assert_eq!(scale.encode(Some(-0.25)), 0);
        assert_eq!(scale.encode(Some(0.5)), u16::MAX);
    }
}
