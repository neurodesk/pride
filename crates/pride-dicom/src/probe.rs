//! Phase 0 scanner DICOM probe: inspects Classic & Enhanced MR series, Philips private scaling,
//! and timing-to-scaling associations while remapping UIDs and omitting free text by default so
//! reports are safe to share outside the scanner console.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::Serialize;

use crate::catalog::{DicomCatalog, MrStorageKind};
use crate::Result;

/// Observed combination of acquisition timing attributes and Philips/public intensity scaling.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TimingScalingGroup {
    /// `EchoTime` / `EffectiveEchoTime` (ms).
    pub echo_time_ms: Option<f64>,
    /// `TriggerTime` / `NominalCardiacTriggerDelayTime` (ms).
    pub trigger_time_ms: Option<f64>,
    /// `InversionTime` / `InversionTimes[0]` (ms).
    pub inversion_time_ms: Option<f64>,
    /// `TemporalPositionIdentifier` / `TemporalPositionIndex`.
    pub temporal_position: Option<i64>,
    /// Public `RescaleSlope`.
    pub rescale_slope: f64,
    /// Public `RescaleIntercept`.
    pub rescale_intercept: f64,
    /// Philips private `ScaleSlope (2005,xx0E)` when present.
    pub philips_scale_slope: Option<f64>,
    /// Number of frames sharing this exact timing/scaling tuple.
    pub frame_count: usize,
}

/// De-identified per-series metadata summary for offline scanner protocol discovery.
#[derive(Debug, Clone, Serialize)]
pub struct SeriesProbeSummary {
    /// Deterministic de-identified alias (`series_01`, `series_02`, ...).
    pub series_alias: String,
    /// `SeriesNumber`.
    pub series_number: Option<i64>,
    /// Optional `SeriesDescription` (omitted unless explicitly requested with `--include-free-text`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub series_description: Option<String>,
    /// Optional `ProtocolName` (omitted unless explicitly requested with `--include-free-text`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol_name: Option<String>,
    /// Storage representations observed in this series.
    pub storage_kinds: Vec<MrStorageKind>,
    /// Total number of normalized 2D frames across files in this series.
    pub frame_count: usize,
    /// Deterministic de-identified `FrameOfReferenceUID` aliases (`for_01`, ...).
    pub frame_of_reference_aliases: Vec<String>,
    /// Distinct `(rows, columns)` dimensions observed.
    pub matrix_sizes: Vec<(usize, usize)>,
    /// Distinct timing/scaling tuples observed (preserving per-echo/per-TSL scale associations).
    pub timing_scaling_groups: Vec<TimingScalingGroup>,
    /// Whether Philips private `ScaleSlope` was present on at least one frame.
    pub has_philips_scale_slope: bool,
    /// Count of distinct scaling parameter tuples observed across frames in this series.
    pub distinct_scaling_count: usize,
}

/// Complete Phase 0 scanner export probe report.
#[derive(Debug, Clone, Serialize)]
pub struct ProbeReport {
    /// Number of valid non-MR DICOM files intentionally skipped (`DICOMDIR`, spectroscopy, etc.).
    pub skipped_non_mr_files: usize,
    /// Number of unreadable files that failed DICOM parsing.
    pub unreadable_file_count: usize,
    /// Per-series de-identified summaries ordered deterministically.
    pub series: Vec<SeriesProbeSummary>,
}

/// Scan an exported `DICOM_<id>` directory and build a de-identified [`ProbeReport`].
///
/// Original `SeriesInstanceUID` and `FrameOfReferenceUID` values are remapped to deterministic
/// aliases (`series_01..`, `for_01..`), and free-text fields (`SeriesDescription`, `ProtocolName`)
/// are omitted unless `include_free_text` is `true`.
///
/// # Errors
/// Returns [`crate::DicomError`] if scanning fails or encounters a symbolic link.
pub fn probe_directory(
    root: &Path,
    include_free_text: bool,
) -> Result<(DicomCatalog, ProbeReport)> {
    let catalog = DicomCatalog::scan(root)?;
    let report = build_probe_report(&catalog, include_free_text);
    Ok((catalog, report))
}

/// Build a [`ProbeReport`] from an already scanned [`DicomCatalog`].
pub fn build_probe_report(catalog: &DicomCatalog, include_free_text: bool) -> ProbeReport {
    let mut for_aliases: BTreeMap<String, String> = BTreeMap::new();
    let mut next_for_id = 1usize;

    let series = catalog
        .series
        .values()
        .enumerate()
        .map(|(idx, frames)| {
            let series_alias = format!("series_{:02}", idx + 1);
            let first = frames.first();
            let mut storage_kinds = Vec::new();
            for frame in frames {
                if !storage_kinds.contains(&frame.storage_kind) {
                    storage_kinds.push(frame.storage_kind);
                }
            }

            let mut frame_of_reference_aliases = BTreeSet::new();
            for frame in frames {
                if let Some(ref for_uid) = frame.frame_of_reference_uid {
                    let alias = for_aliases
                        .entry(for_uid.clone())
                        .or_insert_with(|| {
                            let label = format!("for_{next_for_id:02}");
                            next_for_id += 1;
                            label
                        })
                        .clone();
                    frame_of_reference_aliases.insert(alias);
                }
            }

            let matrix_sizes = frames
                .iter()
                .filter_map(|f| f.rows.zip(f.columns))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();

            let mut groups: BTreeMap<String, TimingScalingGroup> = BTreeMap::new();
            let mut scaling_keys = BTreeSet::new();
            for f in frames {
                let s_key = format!(
                    "{:.8}|{:.8}|{}",
                    f.intensity_scaling.rescale_slope,
                    f.intensity_scaling.rescale_intercept,
                    f.intensity_scaling
                        .scale_slope
                        .map(|v| format!("{v:.8}"))
                        .unwrap_or_else(|| "none".to_string())
                );
                scaling_keys.insert(s_key.clone());

                let group_key = format!(
                    "{}|{}|{}|{}|{}",
                    fmt_opt_f64(f.echo_time_ms),
                    fmt_opt_f64(f.trigger_time_ms),
                    fmt_opt_f64(f.inversion_time_ms),
                    f.temporal_position
                        .map(|t| t.to_string())
                        .unwrap_or_else(|| "none".to_string()),
                    s_key
                );
                groups
                    .entry(group_key)
                    .and_modify(|g| g.frame_count += 1)
                    .or_insert_with(|| TimingScalingGroup {
                        echo_time_ms: f.echo_time_ms,
                        trigger_time_ms: f.trigger_time_ms,
                        inversion_time_ms: f.inversion_time_ms,
                        temporal_position: f.temporal_position,
                        rescale_slope: f.intensity_scaling.rescale_slope,
                        rescale_intercept: f.intensity_scaling.rescale_intercept,
                        philips_scale_slope: f.intensity_scaling.scale_slope,
                        frame_count: 1,
                    });
            }

            let has_philips_scale_slope = frames
                .iter()
                .any(|f| f.intensity_scaling.scale_slope.is_some());

            SeriesProbeSummary {
                series_alias,
                series_number: first.and_then(|f| f.series_number),
                series_description: include_free_text
                    .then(|| first.and_then(|f| f.series_description.clone()))
                    .flatten(),
                protocol_name: include_free_text
                    .then(|| first.and_then(|f| f.protocol_name.clone()))
                    .flatten(),
                storage_kinds,
                frame_count: frames.len(),
                frame_of_reference_aliases: frame_of_reference_aliases.into_iter().collect(),
                matrix_sizes,
                timing_scaling_groups: groups.into_values().collect(),
                has_philips_scale_slope,
                distinct_scaling_count: scaling_keys.len(),
            }
        })
        .collect();

    ProbeReport {
        skipped_non_mr_files: catalog.skipped_non_mr_files,
        unreadable_file_count: catalog.unreadable_files.len(),
        series,
    }
}

fn fmt_opt_f64(v: Option<f64>) -> String {
    v.map(|x| format!("{x:.4}"))
        .unwrap_or_else(|| "none".to_string())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use dicom::core::value::DataSetSequence;
    use dicom::core::{DataElement, PrimitiveValue, Tag, VR};
    use dicom::dictionary_std::{tags, uids};
    use dicom::object::{FileMetaTableBuilder, InMemDicomObject};

    use super::*;
    use crate::philips::{
        private_tag, PHILIPS_MR_DD005_IMAGE_ATTRS_SEQ, PHILIPS_MR_GROUP, PHILIPS_MR_IMAGING_DD_001,
        PHILIPS_MR_IMAGING_DD_005, PHILIPS_MR_SCALE_SLOPE,
    };
    use crate::{CLASSIC_MR_IMAGE_STORAGE, ENHANCED_MR_IMAGE_STORAGE};

    #[test]
    fn probes_enhanced_mr_philips_private_per_frame_scaling_and_deidentifies_output() {
        let temp = tempfile::tempdir().unwrap();
        // Unreadable junk file must be counted separately from valid non-MR DICOM.
        fs::write(temp.path().join("corrupt.bin"), b"not-dicom").unwrap();

        let series_uid = "1.2.840.10008.99.1";
        let study_uid = "1.2.840.10008.99.0";
        let for_uid = "1.2.840.10008.99.42";
        let sop = "1.2.840.10008.99.1.1";

        let mut per_frames = Vec::new();
        for (idx, (te, ss)) in [(4.5_f64, 0.5_f32), (12.0_f64, 0.25_f32)]
            .into_iter()
            .enumerate()
        {
            let mut priv_attr = InMemDicomObject::new_empty();
            priv_attr.put_element(DataElement::new(tags::RESCALE_SLOPE, VR::DS, "2.0"));
            priv_attr.put_element(DataElement::new(tags::RESCALE_INTERCEPT, VR::DS, "0.0"));
            priv_attr.put_element(DataElement::new(
                Tag(PHILIPS_MR_GROUP, 0x0010),
                VR::LO,
                PHILIPS_MR_IMAGING_DD_001,
            ));
            priv_attr.put_element(DataElement::new(
                private_tag(PHILIPS_MR_GROUP, 0x10, PHILIPS_MR_SCALE_SLOPE),
                VR::FL,
                PrimitiveValue::from(ss),
            ));

            let mut echo_item = InMemDicomObject::new_empty();
            echo_item.put_element(DataElement::new(
                tags::EFFECTIVE_ECHO_TIME,
                VR::FD,
                PrimitiveValue::from(te),
            ));

            let mut fc_item = InMemDicomObject::new_empty();
            fc_item.put_element(DataElement::new(
                tags::TEMPORAL_POSITION_INDEX,
                VR::UL,
                PrimitiveValue::from((idx + 1) as u32),
            ));

            let mut pf = InMemDicomObject::new_empty();
            pf.put_element(DataElement::new(
                tags::MR_ECHO_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![echo_item]),
            ));
            pf.put_element(DataElement::new(
                tags::FRAME_CONTENT_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![fc_item]),
            ));
            pf.put_element(DataElement::new(
                Tag(PHILIPS_MR_GROUP, 0x0014),
                VR::LO,
                PHILIPS_MR_IMAGING_DD_005,
            ));
            pf.put_element(DataElement::new(
                private_tag(PHILIPS_MR_GROUP, 0x14, PHILIPS_MR_DD005_IMAGE_ATTRS_SEQ),
                VR::SQ,
                DataSetSequence::from(vec![priv_attr]),
            ));
            per_frames.push(pf);
        }

        let mut obj = InMemDicomObject::new_empty();
        obj.put_element(DataElement::new(
            tags::SOP_CLASS_UID,
            VR::UI,
            ENHANCED_MR_IMAGE_STORAGE,
        ));
        obj.put_element(DataElement::new(tags::SOP_INSTANCE_UID, VR::UI, sop));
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
            tags::FRAME_OF_REFERENCE_UID,
            VR::UI,
            for_uid,
        ));
        obj.put_element(DataElement::new(
            tags::SERIES_DESCRIPTION,
            VR::LO,
            "PATIENT_SECRET_DESC",
        ));
        obj.put_element(DataElement::new(tags::NUMBER_OF_FRAMES, VR::IS, "2"));
        obj.put_element(DataElement::new(
            tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
            VR::SQ,
            DataSetSequence::from(per_frames),
        ));
        obj.put_element(DataElement::new(
            tags::PIXEL_DATA,
            VR::OW,
            PrimitiveValue::U16(vec![10_u16; 2].into()),
        ));
        obj.with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                .media_storage_sop_class_uid(ENHANCED_MR_IMAGE_STORAGE)
                .media_storage_sop_instance_uid(sop),
        )
        .unwrap()
        .write_to_file(temp.path().join("enhanced.dcm"))
        .unwrap();

        let (catalog, report) = probe_directory(temp.path(), false).unwrap();
        assert_eq!(catalog.unreadable_files.len(), 1);
        assert_eq!(report.unreadable_file_count, 1);
        assert_eq!(report.series.len(), 1);
        let s = &report.series[0];
        assert_eq!(s.series_alias, "series_01");
        assert_eq!(s.frame_of_reference_aliases, vec!["for_01"]);
        assert!(s.series_description.is_none());
        assert!(s.has_philips_scale_slope);
        assert_eq!(s.distinct_scaling_count, 2);
        assert_eq!(s.timing_scaling_groups.len(), 2);

        let serialized = serde_json::to_string(&report).unwrap();
        assert!(!serialized.contains(series_uid));
        assert!(!serialized.contains(for_uid));
        assert!(!serialized.contains("PATIENT_SECRET_DESC"));
        let _ = CLASSIC_MR_IMAGE_STORAGE;
    }
}
