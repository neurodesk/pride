//! Phase 0 scanner DICOM probe: inspects Classic & Enhanced MR series, Philips private scaling,
//! and candidate timing tags (EchoTime, TriggerTime, InversionTime) without leaking PHI.

use std::collections::BTreeSet;
use std::path::Path;

use serde::Serialize;

use crate::catalog::{DicomCatalog, MrStorageKind};
use crate::Result;

/// De-identified per-series metadata summary for offline scanner protocol discovery.
#[derive(Debug, Clone, Serialize)]
pub struct SeriesProbeSummary {
    /// `SeriesInstanceUID`.
    pub series_instance_uid: String,
    /// `SeriesNumber`.
    pub series_number: Option<i64>,
    /// `SeriesDescription`.
    pub series_description: Option<String>,
    /// `ProtocolName`.
    pub protocol_name: Option<String>,
    /// Storage representations observed in this series.
    pub storage_kinds: Vec<MrStorageKind>,
    /// Total number of normalized 2D frames across files in this series.
    pub frame_count: usize,
    /// Distinct `FrameOfReferenceUID`s observed.
    pub frame_of_reference_uids: Vec<String>,
    /// Distinct `(rows, columns)` dimensions observed.
    pub matrix_sizes: Vec<(usize, usize)>,
    /// Distinct `EchoTime` / `EffectiveEchoTime` values (ms).
    pub echo_times_ms: Vec<f64>,
    /// Distinct `TriggerTime` values (ms).
    pub trigger_times_ms: Vec<f64>,
    /// Distinct `InversionTime` values (ms).
    pub inversion_times_ms: Vec<f64>,
    /// Distinct `(RescaleSlope, RescaleIntercept, PhilipsScaleSlope)` tuples observed.
    /// Critical for detecting per-echo Philips `ScaleSlope (2005,xx0E)` variations on MAPSS/DESS.
    pub distinct_scaling_count: usize,
    /// Whether Philips private `ScaleSlope` was present on at least one frame.
    pub has_philips_scale_slope: bool,
}

/// Complete Phase 0 scanner export probe report.
#[derive(Debug, Clone, Serialize)]
pub struct ProbeReport {
    /// Number of non-MR files skipped (`DICOMDIR`, spectroscopy, etc.).
    pub skipped_non_mr_files: usize,
    /// Per-series summaries ordered by `SeriesInstanceUID`.
    pub series: Vec<SeriesProbeSummary>,
}

/// Scan an exported `DICOM_<id>` directory and build a de-identified [`ProbeReport`].
///
/// # Errors
/// Returns [`crate::DicomError`] if scanning fails or encounters a symbolic link.
pub fn probe_directory(root: &Path) -> Result<ProbeReport> {
    let catalog = DicomCatalog::scan(root)?;
    let series = catalog
        .series
        .into_iter()
        .map(|(uid, frames)| {
            let first = frames.first();
            let mut storage_kinds = Vec::new();
            for frame in &frames {
                if !storage_kinds.contains(&frame.storage_kind) {
                    storage_kinds.push(frame.storage_kind);
                }
            }
            let for_uids = frames
                .iter()
                .filter_map(|f| f.frame_of_reference_uid.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let matrix_sizes = frames
                .iter()
                .filter_map(|f| f.rows.zip(f.columns))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let collect_sorted_unique = |iter: Box<dyn Iterator<Item = f64> + '_>| {
                let mut vals: Vec<f64> = iter.collect();
                vals.sort_by(f64::total_cmp);
                vals.dedup_by(|a, b| (*a - *b).abs() <= 1e-4);
                vals
            };
            let echo_times_ms =
                collect_sorted_unique(Box::new(frames.iter().filter_map(|f| f.echo_time_ms)));
            let trigger_times_ms =
                collect_sorted_unique(Box::new(frames.iter().filter_map(|f| f.trigger_time_ms)));
            let inversion_times_ms =
                collect_sorted_unique(Box::new(frames.iter().filter_map(|f| f.inversion_time_ms)));

            let scaling_keys = frames
                .iter()
                .map(|f| {
                    format!(
                        "{:.8}|{:.8}|{:.8}",
                        f.intensity_scaling.rescale_slope,
                        f.intensity_scaling.rescale_intercept,
                        f.intensity_scaling.scale_slope.unwrap_or(-1.0)
                    )
                })
                .collect::<BTreeSet<_>>();
            let has_philips_scale_slope = frames
                .iter()
                .any(|f| f.intensity_scaling.scale_slope.is_some());

            SeriesProbeSummary {
                series_instance_uid: uid,
                series_number: first.and_then(|f| f.series_number),
                series_description: first.and_then(|f| f.series_description.clone()),
                protocol_name: first.and_then(|f| f.protocol_name.clone()),
                storage_kinds,
                frame_count: frames.len(),
                frame_of_reference_uids: for_uids,
                matrix_sizes,
                echo_times_ms,
                trigger_times_ms,
                inversion_times_ms,
                distinct_scaling_count: scaling_keys.len(),
                has_philips_scale_slope,
            }
        })
        .collect();

    Ok(ProbeReport {
        skipped_non_mr_files: catalog.skipped_non_mr_files,
        series,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use dicom::core::{DataElement, PrimitiveValue, Tag, VR};
    use dicom::dictionary_std::{tags, uids};
    use dicom::object::{FileMetaTableBuilder, InMemDicomObject};

    use super::*;
    use crate::philips::{PHILIPS_MR_GROUP, PHILIPS_MR_IMAGING_DD_001, PHILIPS_MR_SCALE_SLOPE};
    use crate::CLASSIC_MR_IMAGE_STORAGE;

    #[test]
    fn probes_multi_echo_philips_scaling_and_skips_non_mr_files() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("DICOMDIR"), b"not-an-mr-image").unwrap();

        let series_uid = "1.2.840.10008.99.1";
        let study_uid = "1.2.840.10008.99.0";
        for (idx, (te, ss)) in [(4.5_f64, 0.5_f32), (12.0_f64, 0.25_f32)]
            .into_iter()
            .enumerate()
        {
            let sop = format!("1.2.840.10008.99.1.{}", idx + 1);
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                sop.as_str(),
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                series_uid,
            ));
            obj.put_element(DataElement::new(
                tags::STUDY_INSTANCE_UID,
                VR::UI,
                study_uid,
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_DESCRIPTION,
                VR::LO,
                "MAPSS_T1rho",
            ));
            obj.put_element(DataElement::new(tags::ECHO_TIME, VR::DS, te.to_string()));
            obj.put_element(DataElement::new(tags::RESCALE_SLOPE, VR::DS, "2.0"));
            obj.put_element(DataElement::new(tags::RESCALE_INTERCEPT, VR::DS, "0.0"));
            obj.put_element(DataElement::new(
                Tag(PHILIPS_MR_GROUP, 0x0010),
                VR::LO,
                PHILIPS_MR_IMAGING_DD_001,
            ));
            obj.put_element(DataElement::new(
                Tag(PHILIPS_MR_GROUP, 0x1000 | u16::from(PHILIPS_MR_SCALE_SLOPE)),
                VR::FL,
                PrimitiveValue::from(ss),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![10_u16].into()),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid(&sop),
            )
            .unwrap()
            .write_to_file(temp.path().join(format!("echo_{idx}.dcm")))
            .unwrap();
        }

        let report = probe_directory(temp.path()).unwrap();
        assert_eq!(report.skipped_non_mr_files, 1);
        assert_eq!(report.series.len(), 1);
        let s = &report.series[0];
        assert_eq!(s.frame_count, 2);
        assert_eq!(s.echo_times_ms, vec![4.5, 12.0]);
        assert!(s.has_philips_scale_slope);
        assert_eq!(s.distinct_scaling_count, 2);
    }
}
