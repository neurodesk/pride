//! Phase 0 scanner DICOM probe: inspects Classic & Enhanced MR series, Philips private scaling,
//! and timing-to-scaling associations while remapping UIDs and omitting free text by default so
//! reports are safe to share outside the scanner console.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::catalog::{DicomCatalog, MrStorageKind};
use crate::pixels::estimate_series_contrast_count;
use crate::Result;

/// Observed combination of acquisition timing attributes and Philips/public intensity scaling.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeriesProbeSummary {
    /// Deterministic de-identified alias (`series_01`, `series_02`, ...).
    pub series_alias: String,
    /// `SeriesNumber`.
    pub series_number: Option<i64>,
    /// Optional `SeriesDescription` (omitted unless explicitly requested with `--include-free-text`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series_description: Option<String>,
    /// Optional `ProtocolName` (omitted unless explicitly requested with `--include-free-text`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_name: Option<String>,
    /// Storage representations observed in this series.
    pub storage_kinds: Vec<MrStorageKind>,
    /// Total number of normalized 2D frames across files in this series.
    pub frame_count: usize,
    /// Deterministic de-identified `FrameOfReferenceUID` aliases (`for_01`, ...).
    pub frame_of_reference_aliases: Vec<String>,
    /// Number of frames in this series missing `FrameOfReferenceUID` (`None` in legacy probe JSONs
    /// that predate per-frame completeness counters).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing_for_frame_count: Option<usize>,
    /// Number of frames in this series missing `ImagePositionPatient` (`None` in legacy probe JSONs
    /// that predate per-frame completeness counters).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing_position_frame_count: Option<usize>,
    /// Distinct `(rows, columns)` dimensions observed.
    pub matrix_sizes: Vec<(usize, usize)>,
    /// Representative `[row_spacing_mm, col_spacing_mm]` when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pixel_spacing_mm: Option<[f64; 2]>,
    /// Representative `SliceThickness` (mm) when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slice_thickness_mm: Option<f64>,
    /// Whether the slice orientation is oblique relative to cardinal patient axes.
    #[serde(default)]
    pub is_oblique: bool,
    /// Estimated number of distinct contrasts/volumes sharing each slice position (`0` if geometry missing).
    #[serde(default)]
    pub estimated_contrast_count: usize,
    /// Distinct `EchoNumbers` count observed across frames.
    #[serde(default)]
    pub distinct_echo_count: usize,
    /// Sorted distinct finite diffusion b-values (`s/mm^2`) observed across frames.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diffusion_b_values: Vec<f64>,
    /// Whether any frame carries non-zero diffusion gradient orientation vectors.
    #[serde(default)]
    pub has_diffusion_gradients: bool,
    /// Estimated number of diffusion-weighted (`b >= 50 s/mm^2`) volumes per slice position.
    #[serde(default)]
    pub dwi_weighted_volume_count: usize,
    /// Distinct timing/scaling tuples observed (preserving per-echo/per-TSL scale associations).
    pub timing_scaling_groups: Vec<TimingScalingGroup>,
    /// Whether Philips private `ScaleSlope` was present on at least one frame.
    pub has_philips_scale_slope: bool,
    /// Count of distinct scaling parameter tuples observed across frames in this series.
    pub distinct_scaling_count: usize,
}

/// Complete Phase 0 scanner export probe report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbeReport {
    /// Number of valid non-MR DICOM files intentionally skipped (`DICOMDIR`, spectroscopy, etc.).
    pub skipped_non_mr_files: usize,
    /// Number of unreadable files that failed DICOM parsing.
    pub unreadable_file_count: usize,
    /// Number of malformed MR files missing required tags or with invalid scaling.
    pub malformed_mr_file_count: usize,
    /// Per-series de-identified summaries ordered deterministically.
    pub series: Vec<SeriesProbeSummary>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OrderedF64(u64);

impl OrderedF64 {
    fn new(v: f64) -> Self {
        let normalized = if v == 0.0 { 0.0_f64 } else { v };
        Self(normalized.to_bits())
    }

    fn value(self) -> f64 {
        f64::from_bits(self.0)
    }
}

impl Ord for OrderedF64 {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.value().total_cmp(&other.value())
    }
}

impl PartialOrd for OrderedF64 {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct ScalingKey {
    rescale_slope: OrderedF64,
    rescale_intercept: OrderedF64,
    scale_slope: Option<OrderedF64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct TimingScalingKey {
    echo_time_ms: Option<OrderedF64>,
    trigger_time_ms: Option<OrderedF64>,
    inversion_time_ms: Option<OrderedF64>,
    temporal_position: Option<i64>,
    scaling: ScalingKey,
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
            let mut missing_for_frame_count = 0usize;
            let mut missing_position_frame_count = 0usize;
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
                } else {
                    missing_for_frame_count += 1;
                }
                if frame.position_lps.is_none() {
                    missing_position_frame_count += 1;
                }
            }

            let matrix_sizes = frames
                .iter()
                .filter_map(|f| f.rows.zip(f.columns))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();

            let mut groups: BTreeMap<TimingScalingKey, TimingScalingGroup> = BTreeMap::new();
            let mut scaling_keys: BTreeSet<ScalingKey> = BTreeSet::new();
            for f in frames {
                let s_key = ScalingKey {
                    rescale_slope: OrderedF64::new(f.intensity_scaling.rescale_slope),
                    rescale_intercept: OrderedF64::new(f.intensity_scaling.rescale_intercept),
                    scale_slope: f.intensity_scaling.scale_slope.map(OrderedF64::new),
                };
                scaling_keys.insert(s_key);

                let group_key = TimingScalingKey {
                    echo_time_ms: f.echo_time_ms.map(OrderedF64::new),
                    trigger_time_ms: f.trigger_time_ms.map(OrderedF64::new),
                    inversion_time_ms: f.inversion_time_ms.map(OrderedF64::new),
                    temporal_position: f.temporal_position,
                    scaling: s_key,
                };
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
            let pixel_spacing_mm = first.and_then(|f| f.pixel_spacing_mm);
            let slice_thickness_mm = first.and_then(|f| f.slice_thickness_mm);
            let is_oblique = first.and_then(|f| f.orientation_lps).is_some_and(|iop| {
                iop.iter().any(|&c| {
                    let a = c.abs();
                    a > 1e-3 && (1.0 - a).abs() > 1e-3
                })
            });
            let estimated_contrast_count = estimate_series_contrast_count(frames);
            let distinct_echo_count = frames
                .iter()
                .filter_map(|f| f.echo_number)
                .collect::<BTreeSet<_>>()
                .len();
            let diffusion_b_values: Vec<f64> = frames
                .iter()
                .filter_map(|f| f.diffusion_b_value.filter(|v| v.is_finite() && *v >= 0.0))
                .map(OrderedF64::new)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .map(OrderedF64::value)
                .collect();
            let has_diffusion_gradients = frames.iter().any(|f| {
                f.diffusion_gradient_orientation
                    .is_some_and(|g| (g[0] * g[0] + g[1] * g[1] + g[2] * g[2]).sqrt() > 1e-4)
            });
            let dwi_weighted_frames: Vec<_> = frames
                .iter()
                .filter(|f| {
                    f.diffusion_b_value
                        .is_some_and(|b| b.is_finite() && b >= 50.0)
                })
                .cloned()
                .collect();
            let dwi_weighted_volume_count = if dwi_weighted_frames.is_empty() {
                0
            } else {
                estimate_series_contrast_count(&dwi_weighted_frames)
            };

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
                missing_for_frame_count: Some(missing_for_frame_count),
                missing_position_frame_count: Some(missing_position_frame_count),
                matrix_sizes,
                pixel_spacing_mm,
                slice_thickness_mm,
                is_oblique,
                estimated_contrast_count,
                distinct_echo_count,
                diffusion_b_values,
                has_diffusion_gradients,
                dwi_weighted_volume_count,
                timing_scaling_groups: groups.into_values().collect(),
                has_philips_scale_slope,
                distinct_scaling_count: scaling_keys.len(),
            }
        })
        .collect();

    ProbeReport {
        skipped_non_mr_files: catalog.skipped_non_mr_files,
        unreadable_file_count: catalog.unreadable_files.len(),
        malformed_mr_file_count: catalog.malformed_mr_files.len(),
        series,
    }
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
        obj.put_element(DataElement::new(
            tags::SAMPLES_PER_PIXEL,
            VR::US,
            PrimitiveValue::from(1_u16),
        ));
        obj.put_element(DataElement::new(
            tags::ROWS,
            VR::US,
            PrimitiveValue::from(1_u16),
        ));
        obj.put_element(DataElement::new(
            tags::COLUMNS,
            VR::US,
            PrimitiveValue::from(1_u16),
        ));
        obj.put_element(DataElement::new(
            tags::BITS_ALLOCATED,
            VR::US,
            PrimitiveValue::from(16_u16),
        ));
        obj.put_element(DataElement::new(
            tags::BITS_STORED,
            VR::US,
            PrimitiveValue::from(16_u16),
        ));
        obj.put_element(DataElement::new(
            tags::HIGH_BIT,
            VR::US,
            PrimitiveValue::from(15_u16),
        ));
        obj.put_element(DataElement::new(
            tags::PIXEL_REPRESENTATION,
            VR::US,
            PrimitiveValue::from(0_u16),
        ));
        obj.put_element(DataElement::new(
            tags::PHOTOMETRIC_INTERPRETATION,
            VR::CS,
            "MONOCHROME2",
        ));
        obj.put_element(DataElement::new(tags::NUMBER_OF_FRAMES, VR::IS, "2"));
        obj.put_element(DataElement::new(
            tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
            VR::SQ,
            DataSetSequence::from(vec![InMemDicomObject::new_empty()]),
        ));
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
    }

    #[test]
    fn probe_preserves_tiny_distinct_slopes_and_flags_malformed_mr_files() {
        let temp = tempfile::tempdir().unwrap();
        let series_uid = "1.2.840.10008.77.1";
        let study_uid = "1.2.840.10008.77.0";

        // Two Classic MR slices with tiny distinct ScaleSlopes (1e-9 vs 2e-9) must not merge.
        for (idx, ss) in [1e-9_f32, 2e-9_f32].into_iter().enumerate() {
            let sop = format!("1.2.840.10008.77.1.{idx}");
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
                Tag(PHILIPS_MR_GROUP, 0x0010),
                VR::LO,
                PHILIPS_MR_IMAGING_DD_001,
            ));
            obj.put_element(DataElement::new(
                private_tag(PHILIPS_MR_GROUP, 0x10, PHILIPS_MR_SCALE_SLOPE),
                VR::FL,
                PrimitiveValue::from(ss),
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![10_u16; 2].into()),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid(&sop),
            )
            .unwrap()
            .write_to_file(temp.path().join(format!("tiny_{idx}.dcm")))
            .unwrap();
        }

        // Malformed MR without PixelData must be recorded in malformed_mr_files, not skipped_non_mr_files.
        let mut no_pix = InMemDicomObject::new_empty();
        no_pix.put_element(DataElement::new(
            tags::SOP_CLASS_UID,
            VR::UI,
            CLASSIC_MR_IMAGE_STORAGE,
        ));
        no_pix.put_element(DataElement::new(
            tags::SOP_INSTANCE_UID,
            VR::UI,
            "1.2.840.10008.77.99",
        ));
        no_pix.put_element(DataElement::new(
            tags::SERIES_INSTANCE_UID,
            VR::UI,
            series_uid,
        ));
        no_pix
            .with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.77.99"),
            )
            .unwrap()
            .write_to_file(temp.path().join("malformed_no_pix.dcm"))
            .unwrap();

        // Valid DICOMDIR (SOP Class UID only in File Meta) must be counted as skipped_non_mr_files,
        // never as a malformed MR file.
        let mut dicomdir = InMemDicomObject::new_empty();
        dicomdir.put_element(DataElement::new(tags::FILE_SET_ID, VR::CS, "PRIDE"));
        dicomdir
            .with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid("1.2.840.10008.1.3.10")
                    .media_storage_sop_instance_uid("1.2.840.10008.77.88"),
            )
            .unwrap()
            .write_to_file(temp.path().join("DICOMDIR"))
            .unwrap();

        let (catalog, report) = probe_directory(temp.path(), false).unwrap();
        assert_eq!(catalog.skipped_non_mr_files, 1);
        assert_eq!(catalog.malformed_mr_files.len(), 1);
        assert_eq!(report.malformed_mr_file_count, 1);
        assert_eq!(report.series.len(), 1);
        assert_eq!(report.series[0].distinct_scaling_count, 2);
        assert_eq!(report.series[0].timing_scaling_groups.len(), 2);
    }

    #[test]
    fn probes_on_disk_explicit_vr_undefined_length_un_2005_xx0f_and_rejects_empty_shared_fg() {
        use dicom::transfer_syntax::entries::IMPLICIT_VR_LITTLE_ENDIAN;

        let temp = tempfile::tempdir().unwrap();

        // 1. Build a real on-disk Explicit VR Little Endian Part 10 Enhanced MR file whose
        //    per-frame 2005,xx0F element is encoded as VR=UN with Undefined Length (0xFFFF_FFFF)
        //    containing an Implicit VR Little Endian item with ScaleSlope = 0.25 (DICOM PS3.5 §6.2.2).
        let mut priv_inner = InMemDicomObject::new_empty();
        // Include InStackPositionNumber before Philips tags (triggers silent misparse in dicom-rs
        // 0.9 if open_dicom_file does not normalize undefined-length UN before parsing).
        priv_inner.put_element(DataElement::new(
            tags::IN_STACK_POSITION_NUMBER,
            VR::UL,
            PrimitiveValue::from(1_u32),
        ));
        priv_inner.put_element(DataElement::new(
            Tag(PHILIPS_MR_GROUP, 0x0010),
            VR::LO,
            PHILIPS_MR_IMAGING_DD_001,
        ));
        priv_inner.put_element(DataElement::new(
            private_tag(PHILIPS_MR_GROUP, 0x10, PHILIPS_MR_SCALE_SLOPE),
            VR::FL,
            PrimitiveValue::from(0.25_f32),
        ));
        let mut inner_bytes = Vec::new();
        priv_inner
            .write_dataset_with_ts(&mut inner_bytes, &IMPLICIT_VR_LITTLE_ENDIAN.erased())
            .unwrap();

        // Build per-frame item raw Explicit VR LE bytes:
        //   (2005,0014) LO "Philips MR Imaging DD 005 "
        //   (2005,140F) UN FFFFFFFF -> (FFFE,E000) FFFFFFFF <inner_bytes> (FFFE,E00D) 0 (FFFE,E0DD) 0
        let mut pf_item = Vec::new();
        let creator_padded = b"Philips MR Imaging DD 005 "; // even length 26
        pf_item.extend_from_slice(&[0x05, 0x20, 0x14, 0x00]); // tag (2005,0014)
        pf_item.extend_from_slice(b"LO");
        pf_item.extend_from_slice(&(creator_padded.len() as u16).to_le_bytes());
        pf_item.extend_from_slice(creator_padded);

        pf_item.extend_from_slice(&[0x05, 0x20, 0x0F, 0x14]); // tag (2005,140F)
        pf_item.extend_from_slice(b"UN");
        pf_item.extend_from_slice(&[0x00, 0x00]); // reserved
        pf_item.extend_from_slice(&0xFFFF_FFFF_u32.to_le_bytes()); // undefined length UN
        pf_item.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]); // Item tag
        pf_item.extend_from_slice(&0xFFFF_FFFF_u32.to_le_bytes()); // undefined item len
        pf_item.extend_from_slice(&inner_bytes);
        pf_item.extend_from_slice(&[0xFE, 0xFF, 0x0D, 0xE0, 0x00, 0x00, 0x00, 0x00]); // Item delim
        pf_item.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0, 0x00, 0x00, 0x00, 0x00]); // Seq delim

        // Base Enhanced MR dataset (everything except PerFrameFunctionalGroupsSequence & PixelData).
        let sop = "1.2.840.10008.88.1.1";
        let mut base = InMemDicomObject::new_empty();
        base.put_element(DataElement::new(
            tags::SOP_CLASS_UID,
            VR::UI,
            ENHANCED_MR_IMAGE_STORAGE,
        ));
        base.put_element(DataElement::new(tags::SOP_INSTANCE_UID, VR::UI, sop));
        base.put_element(DataElement::new(
            tags::SERIES_INSTANCE_UID,
            VR::UI,
            "1.2.840.10008.88.1",
        ));
        base.put_element(DataElement::new(
            tags::STUDY_INSTANCE_UID,
            VR::UI,
            "1.2.840.10008.88.0",
        ));
        base.put_element(DataElement::new(
            tags::SAMPLES_PER_PIXEL,
            VR::US,
            PrimitiveValue::from(1_u16),
        ));
        base.put_element(DataElement::new(
            tags::ROWS,
            VR::US,
            PrimitiveValue::from(1_u16),
        ));
        base.put_element(DataElement::new(
            tags::COLUMNS,
            VR::US,
            PrimitiveValue::from(1_u16),
        ));
        base.put_element(DataElement::new(
            tags::BITS_ALLOCATED,
            VR::US,
            PrimitiveValue::from(16_u16),
        ));
        base.put_element(DataElement::new(
            tags::BITS_STORED,
            VR::US,
            PrimitiveValue::from(16_u16),
        ));
        base.put_element(DataElement::new(
            tags::HIGH_BIT,
            VR::US,
            PrimitiveValue::from(15_u16),
        ));
        base.put_element(DataElement::new(
            tags::PIXEL_REPRESENTATION,
            VR::US,
            PrimitiveValue::from(0_u16),
        ));
        base.put_element(DataElement::new(
            tags::PHOTOMETRIC_INTERPRETATION,
            VR::CS,
            "MONOCHROME2",
        ));
        base.put_element(DataElement::new(tags::NUMBER_OF_FRAMES, VR::IS, "1"));
        base.put_element(DataElement::new(
            tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
            VR::SQ,
            DataSetSequence::from(vec![InMemDicomObject::new_empty()]),
        ));
        let mut full_bytes = Vec::new();
        base.with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                .media_storage_sop_class_uid(ENHANCED_MR_IMAGE_STORAGE)
                .media_storage_sop_instance_uid(sop),
        )
        .unwrap()
        .write_all(&mut full_bytes)
        .unwrap();

        // Append PerFrameFunctionalGroupsSequence (5200,9230) SQ (undefined length) with our pf_item,
        // followed by PixelData (7FE0,0010) OW.
        full_bytes.extend_from_slice(&[0x00, 0x52, 0x30, 0x92]); // (5200,9230)
        full_bytes.extend_from_slice(b"SQ");
        full_bytes.extend_from_slice(&[0x00, 0x00]);
        full_bytes.extend_from_slice(&0xFFFF_FFFF_u32.to_le_bytes());
        full_bytes.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
        full_bytes.extend_from_slice(&(pf_item.len() as u32).to_le_bytes());
        full_bytes.extend_from_slice(&pf_item);
        full_bytes.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0, 0x00, 0x00, 0x00, 0x00]);
        // PixelData (7FE0,0010) OW 2 bytes
        full_bytes.extend_from_slice(&[0xE0, 0x7F, 0x10, 0x00]);
        full_bytes.extend_from_slice(b"OW");
        full_bytes.extend_from_slice(&[0x00, 0x00]);
        full_bytes.extend_from_slice(&2_u32.to_le_bytes());
        full_bytes.extend_from_slice(&[10, 0]);

        fs::write(temp.path().join("enhanced_undef_un.dcm"), &full_bytes).unwrap();

        let (catalog, report) = probe_directory(temp.path(), false).unwrap();
        assert!(catalog.unreadable_files.is_empty());
        assert!(catalog.malformed_mr_files.is_empty());
        assert_eq!(report.series.len(), 1);
        assert!(report.series[0].has_philips_scale_slope);
        assert_eq!(
            report.series[0].timing_scaling_groups[0].philips_scale_slope,
            Some(0.25)
        );

        // 2. Enhanced MR with 0 items in SharedFunctionalGroupsSequence must be flagged malformed.
        let empty_shared_dir = tempfile::tempdir().unwrap();
        let mut bad_emr = InMemDicomObject::new_empty();
        bad_emr.put_element(DataElement::new(
            tags::SOP_CLASS_UID,
            VR::UI,
            ENHANCED_MR_IMAGE_STORAGE,
        ));
        bad_emr.put_element(DataElement::new(
            tags::SOP_INSTANCE_UID,
            VR::UI,
            "1.2.840.10008.88.2.1",
        ));
        bad_emr.put_element(DataElement::new(
            tags::SERIES_INSTANCE_UID,
            VR::UI,
            "1.2.840.10008.88.2",
        ));
        bad_emr.put_element(DataElement::new(
            tags::SAMPLES_PER_PIXEL,
            VR::US,
            PrimitiveValue::from(1_u16),
        ));
        bad_emr.put_element(DataElement::new(
            tags::ROWS,
            VR::US,
            PrimitiveValue::from(1_u16),
        ));
        bad_emr.put_element(DataElement::new(
            tags::COLUMNS,
            VR::US,
            PrimitiveValue::from(1_u16),
        ));
        bad_emr.put_element(DataElement::new(
            tags::BITS_ALLOCATED,
            VR::US,
            PrimitiveValue::from(16_u16),
        ));
        bad_emr.put_element(DataElement::new(
            tags::BITS_STORED,
            VR::US,
            PrimitiveValue::from(16_u16),
        ));
        bad_emr.put_element(DataElement::new(
            tags::HIGH_BIT,
            VR::US,
            PrimitiveValue::from(15_u16),
        ));
        bad_emr.put_element(DataElement::new(
            tags::PIXEL_REPRESENTATION,
            VR::US,
            PrimitiveValue::from(0_u16),
        ));
        bad_emr.put_element(DataElement::new(
            tags::PHOTOMETRIC_INTERPRETATION,
            VR::CS,
            "MONOCHROME2",
        ));
        bad_emr.put_element(DataElement::new(tags::NUMBER_OF_FRAMES, VR::IS, "1"));
        bad_emr.put_element(DataElement::new(
            tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
            VR::SQ,
            DataSetSequence::empty(),
        ));
        bad_emr.put_element(DataElement::new(
            tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
            VR::SQ,
            DataSetSequence::from(vec![InMemDicomObject::new_empty()]),
        ));
        bad_emr.put_element(DataElement::new(
            tags::PIXEL_DATA,
            VR::OW,
            PrimitiveValue::U16(vec![1_u16].into()),
        ));
        bad_emr
            .with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(ENHANCED_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.2.1"),
            )
            .unwrap()
            .write_to_file(empty_shared_dir.path().join("bad_shared.dcm"))
            .unwrap();
        let (bad_cat, _) = probe_directory(empty_shared_dir.path(), false).unwrap();
        assert_eq!(bad_cat.malformed_mr_files.len(), 1);
        assert!(bad_cat.malformed_mr_files[0]
            .1
            .contains("SharedFunctionalGroupsSequence"));

        // 3. Two Classic MR files sharing one SOPInstanceUID (with different positions and echo
        // times) must be flagged as duplicate/malformed and excluded from series frame counts.
        let dup_sop_dir = tempfile::tempdir().unwrap();
        for (name, z, te) in [("a.dcm", "0", "10.0"), ("b.dcm", "3", "20.0")] {
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.9.1",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.9",
            ));
            obj.put_element(DataElement::new(
                tags::IMAGE_POSITION_PATIENT,
                VR::DS,
                format!("0\\0\\{z}"),
            ));
            obj.put_element(DataElement::new(tags::ECHO_TIME, VR::DS, te));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![1_u16].into()),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.9.1"),
            )
            .unwrap()
            .write_to_file(dup_sop_dir.path().join(name))
            .unwrap();
        }
        let (dup_cat, dup_report) = probe_directory(dup_sop_dir.path(), false).unwrap();
        assert_eq!(dup_cat.malformed_mr_files.len(), 2);
        assert_eq!(dup_report.malformed_mr_file_count, 2);
        assert!(dup_report.series.is_empty());
        for (_, reason) in &dup_cat.malformed_mr_files {
            assert!(
                reason.contains("duplicate SOPInstanceUID"),
                "unexpected duplicate SOP reason: {reason}"
            );
        }

        // 4. Conflicting Part 10 File Meta vs Dataset identifiers (MR-in-meta / CT-in-dataset,
        // CT-in-meta / MR-in-dataset, and genuinely absent MediaStorageSOPInstanceUID), empty
        // PixelData, text-VR PixelData, and truncated native PixelData must all be flagged with
        // their specific reasons.
        let bad_meta_dir = tempfile::tempdir().unwrap();
        let ct_class = "1.2.840.10008.5.1.4.1.1.2";
        let write_part10 = |name: &str,
                            meta_cls: &str,
                            ds_cls: &str,
                            meta_sop: Option<&str>,
                            ds_sop: &str,
                            dims: Option<(u16, u16, u16)>,
                            pixel_elem: DataElement<InMemDicomObject>| {
            use dicom::transfer_syntax::entries::EXPLICIT_VR_LITTLE_ENDIAN;
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(tags::SOP_CLASS_UID, VR::UI, ds_cls));
            obj.put_element(DataElement::new(tags::SOP_INSTANCE_UID, VR::UI, ds_sop));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            if let Some((rows, cols, bits_alloc)) = dims {
                obj.put_element(DataElement::new(
                    tags::SAMPLES_PER_PIXEL,
                    VR::US,
                    PrimitiveValue::from(1_u16),
                ));
                obj.put_element(DataElement::new(
                    tags::ROWS,
                    VR::US,
                    PrimitiveValue::from(rows),
                ));
                obj.put_element(DataElement::new(
                    tags::COLUMNS,
                    VR::US,
                    PrimitiveValue::from(cols),
                ));
                obj.put_element(DataElement::new(
                    tags::BITS_ALLOCATED,
                    VR::US,
                    PrimitiveValue::from(bits_alloc),
                ));
                obj.put_element(DataElement::new(
                    tags::BITS_STORED,
                    VR::US,
                    PrimitiveValue::from(bits_alloc),
                ));
                obj.put_element(DataElement::new(
                    tags::HIGH_BIT,
                    VR::US,
                    PrimitiveValue::from(bits_alloc.saturating_sub(1)),
                ));
                obj.put_element(DataElement::new(
                    tags::PIXEL_REPRESENTATION,
                    VR::US,
                    PrimitiveValue::from(0_u16),
                ));
                obj.put_element(DataElement::new(
                    tags::PHOTOMETRIC_INTERPRETATION,
                    VR::CS,
                    "MONOCHROME2",
                ));
            }
            obj.put_element(pixel_elem);
            let out_path = bad_meta_dir.path().join(name);
            if let Some(msop) = meta_sop {
                let meta = FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(meta_cls)
                    .media_storage_sop_instance_uid(msop)
                    .build()
                    .unwrap();
                let mut file_obj = obj.with_exact_meta(meta);
                file_obj.meta_mut().update_information_group_length();
                file_obj.write_to_file(&out_path).unwrap();
            } else {
                // Build raw Part 10 bytes omitting tag (0002,0003) completely (since
                // FileMetaTable::write always emits a zero-length (0002,0003) element).
                let pad_ui = |uid: &str| -> Vec<u8> {
                    let mut b = uid.as_bytes().to_vec();
                    if b.len() % 2 == 1 {
                        b.push(0);
                    }
                    b
                };
                let cls_bytes = pad_ui(meta_cls);
                let ts_bytes = pad_ui(uids::EXPLICIT_VR_LITTLE_ENDIAN);
                let mut meta_body = Vec::new();
                // (0002,0001) FileMetaInformationVersion OB 00 01
                meta_body.extend_from_slice(&[0x02, 0x00, 0x01, 0x00]);
                meta_body.extend_from_slice(b"OB\0\0");
                meta_body.extend_from_slice(&2_u32.to_le_bytes());
                meta_body.extend_from_slice(&[0x00, 0x01]);
                // (0002,0002) MediaStorageSOPClassUID UI
                meta_body.extend_from_slice(&[0x02, 0x00, 0x02, 0x00]);
                meta_body.extend_from_slice(b"UI");
                meta_body.extend_from_slice(&(cls_bytes.len() as u16).to_le_bytes());
                meta_body.extend_from_slice(&cls_bytes);
                // (0002,0010) TransferSyntaxUID UI (no (0002,0003) tag written at all)
                meta_body.extend_from_slice(&[0x02, 0x00, 0x10, 0x00]);
                meta_body.extend_from_slice(b"UI");
                meta_body.extend_from_slice(&(ts_bytes.len() as u16).to_le_bytes());
                meta_body.extend_from_slice(&ts_bytes);
                assert!(
                    !meta_body.windows(4).any(|w| w == [0x02, 0x00, 0x03, 0x00]),
                    "(0002,0003) tag must be genuinely absent from raw Part 10 file meta"
                );
                let mut raw = vec![0_u8; 128];
                raw.extend_from_slice(b"DICM");
                // (0002,0000) FileMetaInformationGroupLength UL
                raw.extend_from_slice(&[0x02, 0x00, 0x00, 0x00]);
                raw.extend_from_slice(b"UL");
                raw.extend_from_slice(&4_u16.to_le_bytes());
                raw.extend_from_slice(&(meta_body.len() as u32).to_le_bytes());
                raw.extend_from_slice(&meta_body);
                obj.write_dataset_with_ts(&mut raw, &EXPLICIT_VR_LITTLE_ENDIAN.erased())
                    .unwrap();
                fs::write(&out_path, &raw).unwrap();
            }
        };

        write_part10(
            "meta_mr_ds_ct.dcm",
            CLASSIC_MR_IMAGE_STORAGE,
            ct_class,
            Some("1.2.840.10008.88.10.1"),
            "1.2.840.10008.88.10.99",
            None,
            DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![1_u16].into()),
            ),
        );
        write_part10(
            "meta_ct_ds_mr.dcm",
            ct_class,
            CLASSIC_MR_IMAGE_STORAGE,
            Some("1.2.840.10008.88.10.2"),
            "1.2.840.10008.88.10.2",
            None,
            DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![1_u16].into()),
            ),
        );
        // Correctly encoded Part 10 file with (0002,0003) MediaStorageSOPInstanceUID truly absent.
        write_part10(
            "missing_meta_sop.dcm",
            CLASSIC_MR_IMAGE_STORAGE,
            CLASSIC_MR_IMAGE_STORAGE,
            None,
            "1.2.840.10008.88.10.3",
            None,
            DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![1_u16].into()),
            ),
        );
        write_part10(
            "empty_pixels.dcm",
            CLASSIC_MR_IMAGE_STORAGE,
            CLASSIC_MR_IMAGE_STORAGE,
            Some("1.2.840.10008.88.10.4"),
            "1.2.840.10008.88.10.4",
            Some((1, 1, 16)),
            DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(Vec::new().into()),
            ),
        );
        write_part10(
            "text_pixels.dcm",
            CLASSIC_MR_IMAGE_STORAGE,
            CLASSIC_MR_IMAGE_STORAGE,
            Some("1.2.840.10008.88.10.5"),
            "1.2.840.10008.88.10.5",
            Some((1, 1, 16)),
            DataElement::new(tags::PIXEL_DATA, VR::LO, "AB"),
        );
        // 2x2 16-bit native MR image containing only 1 sample (2 bytes < 8 bytes required).
        write_part10(
            "truncated_pixels.dcm",
            CLASSIC_MR_IMAGE_STORAGE,
            CLASSIC_MR_IMAGE_STORAGE,
            Some("1.2.840.10008.88.10.6"),
            "1.2.840.10008.88.10.6",
            Some((2, 2, 16)),
            DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![1_u16].into()),
            ),
        );
        // Missing Rows (0028,0010).
        {
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.7",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![1_u16; 4].into()),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.7"),
            )
            .unwrap()
            .write_to_file(bad_meta_dir.path().join("missing_rows.dcm"))
            .unwrap();
        }
        // Missing BitsAllocated (0028,0100).
        {
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.8",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![1_u16; 4].into()),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.8"),
            )
            .unwrap()
            .write_to_file(bad_meta_dir.path().join("missing_bits.dcm"))
            .unwrap();
        }
        // Multi-valued Rows (0028,0010) [2, 4].
        {
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.9",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::U16(vec![2_u16, 4_u16].into()),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![1_u16; 8].into()),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.9"),
            )
            .unwrap()
            .write_to_file(bad_meta_dir.path().join("multivalue_rows.dcm"))
            .unwrap();
        }
        // Classic MR declaring BitsAllocated=8 (DICOM PS3.3 C.8.3.1.1.4 requires 16).
        write_part10(
            "classic_8bit.dcm",
            CLASSIC_MR_IMAGE_STORAGE,
            CLASSIC_MR_IMAGE_STORAGE,
            Some("1.2.840.10008.88.10.10"),
            "1.2.840.10008.88.10.10",
            Some((2, 2, 8)),
            DataElement::new(
                tags::PIXEL_DATA,
                VR::OB,
                PrimitiveValue::U8(vec![1_u8; 4].into()),
            ),
        );
        // Enhanced MR with NumberOfFrames=2 and RLE Lossless transfer syntax containing only 1
        // encapsulated fragment (DICOM PS3.5 §A.4.2 requires one fragment per frame).
        {
            use dicom::core::value::PixelFragmentSequence;
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                ENHANCED_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.11",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(tags::NUMBER_OF_FRAMES, VR::IS, "2"));
            obj.put_element(DataElement::new(
                tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![InMemDicomObject::new_empty()]),
            ));
            obj.put_element(DataElement::new(
                tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![
                    InMemDicomObject::new_empty(),
                    InMemDicomObject::new_empty(),
                ]),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OB,
                PixelFragmentSequence::new(Vec::<u32>::new(), vec![vec![0_u8; 64]]),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::RLE_LOSSLESS)
                    .media_storage_sop_class_uid(ENHANCED_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.11"),
            )
            .unwrap()
            .write_to_file(bad_meta_dir.path().join("rle_short_fragments.dcm"))
            .unwrap();
        }
        // Classic MR declaring JPEG Lossless transfer syntax with native 16-bit PixelData.
        {
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.12",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![1_u16; 4].into()),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::JPEG_LOSSLESS_SV1)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.12"),
            )
            .unwrap()
            .write_to_file(bad_meta_dir.path().join("jpeg_lossless_native.dcm"))
            .unwrap();
        }
        // Two-frame RLE Enhanced MR with 2 fragments (starts [0, 72]) but invalid Basic Offset
        // Table [0, 1] pointing inside the first fragment item tag.
        {
            use dicom::core::value::PixelFragmentSequence;
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                ENHANCED_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.13",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(tags::NUMBER_OF_FRAMES, VR::IS, "2"));
            obj.put_element(DataElement::new(
                tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![InMemDicomObject::new_empty()]),
            ));
            obj.put_element(DataElement::new(
                tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![
                    InMemDicomObject::new_empty(),
                    InMemDicomObject::new_empty(),
                ]),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OB,
                PixelFragmentSequence::new(
                    vec![0_u32, 1_u32],
                    vec![vec![0_u8; 64], vec![0_u8; 64]],
                ),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::RLE_LOSSLESS)
                    .media_storage_sop_class_uid(ENHANCED_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.13"),
            )
            .unwrap()
            .write_to_file(bad_meta_dir.path().join("rle_bad_bot.dcm"))
            .unwrap();
        }
        // Classic MR declaring NumberOfFrames=2 (DICOM PS3.3 §A.4.3 is single-frame only).
        {
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.14",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(tags::NUMBER_OF_FRAMES, VR::IS, "2"));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![1_u16; 8].into()),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.14"),
            )
            .unwrap()
            .write_to_file(bad_meta_dir.path().join("classic_two_frames.dcm"))
            .unwrap();
        }
        // Classic MR with Rows encoded as VR::LO instead of VR::US.
        {
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.15",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(tags::ROWS, VR::LO, "2"));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![1_u16; 4].into()),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.15"),
            )
            .unwrap()
            .write_to_file(bad_meta_dir.path().join("rows_lo_vr.dcm"))
            .unwrap();
        }
        // Helper for raw encapsulated RLE Enhanced MR files with custom PixelData wire bytes.
        let write_raw_rle_emr = |filename: &str, sop: &str, pixel_tail: &[u8]| {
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
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(tags::NUMBER_OF_FRAMES, VR::IS, "2"));
            obj.put_element(DataElement::new(
                tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![InMemDicomObject::new_empty()]),
            ));
            obj.put_element(DataElement::new(
                tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![
                    InMemDicomObject::new_empty(),
                    InMemDicomObject::new_empty(),
                ]),
            ));
            let mut raw = Vec::new();
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::RLE_LOSSLESS)
                    .media_storage_sop_class_uid(ENHANCED_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid(sop),
            )
            .unwrap()
            .write_all(&mut raw)
            .unwrap();
            // PixelData (7FE0,0010) OB undefined length
            raw.extend_from_slice(&[0xE0, 0x7F, 0x10, 0x00, b'O', b'B', 0, 0]);
            raw.extend_from_slice(&0xFFFF_FFFF_u32.to_le_bytes());
            raw.extend_from_slice(pixel_tail);
            fs::write(bad_meta_dir.path().join(filename), &raw).unwrap();
        };
        // Two-frame RLE with odd-length (69 bytes) first fragment and empty BOT.
        {
            let mut tail = Vec::new();
            // Empty BOT (FFFE,E000) len 0
            tail.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0, 0, 0, 0, 0]);
            // Fragment 0: odd length 69
            tail.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
            tail.extend_from_slice(&69_u32.to_le_bytes());
            tail.extend_from_slice(&[0_u8; 69]);
            // Fragment 1: length 64
            tail.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
            tail.extend_from_slice(&64_u32.to_le_bytes());
            tail.extend_from_slice(&[0_u8; 64]);
            // Sequence Delimitation Item
            tail.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0, 0, 0, 0, 0]);
            write_raw_rle_emr("rle_odd_fragment.dcm", "1.2.840.10008.88.10.16", &tail);
        }
        // Two-frame RLE with final fragment declaring 68 bytes but only 4 bytes available on disk.
        {
            let mut tail = Vec::new();
            tail.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0, 0, 0, 0, 0]);
            tail.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
            tail.extend_from_slice(&64_u32.to_le_bytes());
            tail.extend_from_slice(&[0_u8; 64]);
            tail.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
            tail.extend_from_slice(&68_u32.to_le_bytes());
            tail.extend_from_slice(&[0_u8; 4]);
            write_raw_rle_emr(
                "rle_truncated_fragment.dcm",
                "1.2.840.10008.88.10.17",
                &tail,
            );
        }
        // Two-frame RLE with complete fragments but missing Sequence Delimitation Item (FFFE,E0DD).
        {
            let mut tail = Vec::new();
            tail.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0, 0, 0, 0, 0]);
            tail.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
            tail.extend_from_slice(&64_u32.to_le_bytes());
            tail.extend_from_slice(&[0_u8; 64]);
            tail.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
            tail.extend_from_slice(&64_u32.to_le_bytes());
            tail.extend_from_slice(&[0_u8; 64]);
            write_raw_rle_emr("rle_missing_delim.dcm", "1.2.840.10008.88.10.18", &tail);
        }
        // Two-frame RLE with BOTH populated Basic Offset Table and Extended Offset Table.
        {
            use dicom::core::value::PixelFragmentSequence;
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                ENHANCED_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.19",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(tags::NUMBER_OF_FRAMES, VR::IS, "2"));
            obj.put_element(DataElement::new(
                tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![InMemDicomObject::new_empty()]),
            ));
            obj.put_element(DataElement::new(
                tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![
                    InMemDicomObject::new_empty(),
                    InMemDicomObject::new_empty(),
                ]),
            ));
            obj.put_element(DataElement::new(
                tags::EXTENDED_OFFSET_TABLE,
                VR::OV,
                PrimitiveValue::U64(vec![0_u64, 99_u64].into()),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OB,
                PixelFragmentSequence::new(
                    vec![0_u32, 72_u32],
                    vec![vec![0_u8; 64], vec![0_u8; 64]],
                ),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::RLE_LOSSLESS)
                    .media_storage_sop_class_uid(ENHANCED_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.19"),
            )
            .unwrap()
            .write_to_file(bad_meta_dir.path().join("rle_conflicting_eot.dcm"))
            .unwrap();
        }
        // Classic MR with unpadded odd 1-byte NumberOfFrames ("1") on disk (violates PS3.5 §7.1.1).
        {
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.20",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(tags::NUMBER_OF_FRAMES, VR::IS, "1"));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![1_u16; 4].into()),
            ));
            let mut raw = Vec::new();
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.20"),
            )
            .unwrap()
            .write_all(&mut raw)
            .unwrap();
            // Patch (0028,0008) IS len=2 "1 " -> len=1 "1" on disk.
            let needle = [0x28, 0x00, 0x08, 0x00, b'I', b'S', 2, 0, b'1', b' '];
            let pos = raw
                .windows(needle.len())
                .position(|w| w == needle)
                .expect("NumberOfFrames element must be present");
            raw.splice(
                pos..pos + needle.len(),
                [0x28, 0x00, 0x08, 0x00, b'I', b'S', 1, 0, b'1'],
            );
            fs::write(bad_meta_dir.path().join("unpadded_num_frames.dcm"), &raw).unwrap();
        }
        // Explicit VR 16-bit native Classic MR PixelData encoded as VR::OB instead of VR::OW.
        write_part10(
            "explicit_16bit_ob_pixels.dcm",
            CLASSIC_MR_IMAGE_STORAGE,
            CLASSIC_MR_IMAGE_STORAGE,
            Some("1.2.840.10008.88.10.21"),
            "1.2.840.10008.88.10.21",
            Some((2, 2, 16)),
            DataElement::new(
                tags::PIXEL_DATA,
                VR::OB,
                PrimitiveValue::U8(vec![1_u8; 8].into()),
            ),
        );
        // Encapsulated RLE PixelData with on-disk VR::OW instead of VR::OB (PS3.5 §A.4).
        {
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                ENHANCED_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.22",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(tags::NUMBER_OF_FRAMES, VR::IS, "1"));
            obj.put_element(DataElement::new(
                tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![InMemDicomObject::new_empty()]),
            ));
            obj.put_element(DataElement::new(
                tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![InMemDicomObject::new_empty()]),
            ));
            let mut raw = Vec::new();
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::RLE_LOSSLESS)
                    .media_storage_sop_class_uid(ENHANCED_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.22"),
            )
            .unwrap()
            .write_all(&mut raw)
            .unwrap();
            // PixelData (7FE0,0010) encoded with illegal VR OW + undefined length.
            raw.extend_from_slice(&[0xE0, 0x7F, 0x10, 0x00, b'O', b'W', 0, 0]);
            raw.extend_from_slice(&0xFFFF_FFFF_u32.to_le_bytes());
            raw.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0, 0, 0, 0, 0]);
            raw.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
            raw.extend_from_slice(&64_u32.to_le_bytes());
            raw.extend_from_slice(&[0_u8; 64]);
            raw.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0, 0, 0, 0, 0]);
            fs::write(bad_meta_dir.path().join("rle_ow_pixel_data.dcm"), &raw).unwrap();
        }
        // Helper for 1-frame RLE Enhanced MR with empty BOT and custom EOT / EOT-lengths.
        let write_rle_eot =
            |filename: &str, sop: &str, eot: Option<Vec<u64>>, eot_lengths: Option<Vec<u64>>| {
                use dicom::core::value::PixelFragmentSequence;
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
                    "1.2.840.10008.88.10",
                ));
                obj.put_element(DataElement::new(
                    tags::SAMPLES_PER_PIXEL,
                    VR::US,
                    PrimitiveValue::from(1_u16),
                ));
                obj.put_element(DataElement::new(
                    tags::ROWS,
                    VR::US,
                    PrimitiveValue::from(2_u16),
                ));
                obj.put_element(DataElement::new(
                    tags::COLUMNS,
                    VR::US,
                    PrimitiveValue::from(2_u16),
                ));
                obj.put_element(DataElement::new(
                    tags::BITS_ALLOCATED,
                    VR::US,
                    PrimitiveValue::from(16_u16),
                ));
                obj.put_element(DataElement::new(
                    tags::BITS_STORED,
                    VR::US,
                    PrimitiveValue::from(16_u16),
                ));
                obj.put_element(DataElement::new(
                    tags::HIGH_BIT,
                    VR::US,
                    PrimitiveValue::from(15_u16),
                ));
                obj.put_element(DataElement::new(
                    tags::PIXEL_REPRESENTATION,
                    VR::US,
                    PrimitiveValue::from(0_u16),
                ));
                obj.put_element(DataElement::new(
                    tags::PHOTOMETRIC_INTERPRETATION,
                    VR::CS,
                    "MONOCHROME2",
                ));
                obj.put_element(DataElement::new(tags::NUMBER_OF_FRAMES, VR::IS, "1"));
                obj.put_element(DataElement::new(
                    tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
                    VR::SQ,
                    DataSetSequence::from(vec![InMemDicomObject::new_empty()]),
                ));
                obj.put_element(DataElement::new(
                    tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
                    VR::SQ,
                    DataSetSequence::from(vec![InMemDicomObject::new_empty()]),
                ));
                if let Some(offsets) = eot {
                    obj.put_element(DataElement::new(
                        tags::EXTENDED_OFFSET_TABLE,
                        VR::OV,
                        PrimitiveValue::U64(offsets.into()),
                    ));
                }
                if let Some(lengths) = eot_lengths {
                    obj.put_element(DataElement::new(
                        tags::EXTENDED_OFFSET_TABLE_LENGTHS,
                        VR::OV,
                        PrimitiveValue::U64(lengths.into()),
                    ));
                }
                obj.put_element(DataElement::new(
                    tags::PIXEL_DATA,
                    VR::OB,
                    PixelFragmentSequence::new(Vec::<u32>::new(), vec![vec![0_u8; 64]]),
                ));
                obj.with_meta(
                    FileMetaTableBuilder::new()
                        .transfer_syntax(uids::RLE_LOSSLESS)
                        .media_storage_sop_class_uid(ENHANCED_MR_IMAGE_STORAGE)
                        .media_storage_sop_instance_uid(sop),
                )
                .unwrap()
                .write_to_file(bad_meta_dir.path().join(filename))
                .unwrap();
            };
        write_rle_eot(
            "rle_bad_eot_offset.dcm",
            "1.2.840.10008.88.10.23",
            Some(vec![99]),
            Some(vec![64]),
        );
        write_rle_eot(
            "rle_missing_eot_lengths.dcm",
            "1.2.840.10008.88.10.24",
            Some(vec![0]),
            None,
        );
        write_rle_eot(
            "rle_bad_eot_lengths.dcm",
            "1.2.840.10008.88.10.25",
            Some(vec![0]),
            Some(vec![999]),
        );
        // Classic MR with 65 nested private sequence levels (exceeds advertised 64-level limit).
        {
            let mut inner = InMemDicomObject::new_empty();
            for _ in 0..65 {
                let mut wrapper = InMemDicomObject::new_empty();
                wrapper.put_element(DataElement::new(
                    Tag(0x2005, 0x1010),
                    VR::SQ,
                    DataSetSequence::from(vec![inner]),
                ));
                inner = wrapper;
            }
            inner.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            ));
            inner.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.26",
            ));
            inner.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            inner.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            inner.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            inner.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            inner.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            inner.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            inner.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            inner.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            inner.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            inner.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![1_u16; 4].into()),
            ));
            inner
                .with_meta(
                    FileMetaTableBuilder::new()
                        .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                        .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                        .media_storage_sop_instance_uid("1.2.840.10008.88.10.26"),
                )
                .unwrap()
                .write_to_file(bad_meta_dir.path().join("deep_65_level_sq.dcm"))
                .unwrap();
        }
        // Native Explicit VR LE Classic MR carrying ExtendedOffsetTable + Lengths (PS3.3 Table C.7-11a).
        {
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.27",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(
                tags::EXTENDED_OFFSET_TABLE,
                VR::OV,
                PrimitiveValue::U64(vec![0_u64].into()),
            ));
            obj.put_element(DataElement::new(
                tags::EXTENDED_OFFSET_TABLE_LENGTHS,
                VR::OV,
                PrimitiveValue::U64(vec![8_u64].into()),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![1_u16; 4].into()),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.27"),
            )
            .unwrap()
            .write_to_file(bad_meta_dir.path().join("native_with_eot.dcm"))
            .unwrap();
        }
        // Native Explicit VR LE Classic MR with an RLE-encapsulated IconImageSequence (PS3.5 §A.2).
        {
            use dicom::core::value::PixelFragmentSequence;
            let mut icon = InMemDicomObject::new_empty();
            icon.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            icon.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            icon.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            icon.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            icon.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(8_u16),
            ));
            icon.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(8_u16),
            ));
            icon.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(7_u16),
            ));
            icon.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            icon.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OB,
                PixelFragmentSequence::new(Vec::<u32>::new(), vec![vec![0_u8; 64]]),
            ));
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.28",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::ICON_IMAGE_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![icon]),
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![1_u16; 4].into()),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.28"),
            )
            .unwrap()
            .write_to_file(bad_meta_dir.path().join("native_with_rle_icon.dcm"))
            .unwrap();
        }
        // RLE Enhanced MR whose encapsulated PixelData is tagged SQ (parser fails -> must report wire diagnostic).
        {
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                ENHANCED_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.29",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(tags::NUMBER_OF_FRAMES, VR::IS, "1"));
            let mut raw = Vec::new();
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::RLE_LOSSLESS)
                    .media_storage_sop_class_uid(ENHANCED_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.29"),
            )
            .unwrap()
            .write_all(&mut raw)
            .unwrap();
            // PixelData (7FE0,0010) encoded with illegal VR SQ + undefined length.
            raw.extend_from_slice(&[0xE0, 0x7F, 0x10, 0x00, b'S', b'Q', 0, 0]);
            raw.extend_from_slice(&0xFFFF_FFFF_u32.to_le_bytes());
            raw.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0, 0, 0, 0, 0]);
            raw.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
            raw.extend_from_slice(&64_u32.to_le_bytes());
            raw.extend_from_slice(&[0_u8; 64]);
            raw.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0, 0, 0, 0, 0]);
            fs::write(bad_meta_dir.path().join("rle_sq_pixel_data.dcm"), &raw).unwrap();
        }
        // RLE Enhanced MR with a 4-byte OV ExtendedOffsetTable (parser desyncs -> must report wire diagnostic).
        {
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                ENHANCED_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.30",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(tags::NUMBER_OF_FRAMES, VR::IS, "1"));
            let mut raw = Vec::new();
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::RLE_LOSSLESS)
                    .media_storage_sop_class_uid(ENHANCED_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.30"),
            )
            .unwrap()
            .write_all(&mut raw)
            .unwrap();
            // ExtendedOffsetTable (7FE0,0001) OV len=4 (invalid non-multiple of 8)
            raw.extend_from_slice(&[0xE0, 0x7F, 0x01, 0x00, b'O', b'V', 0, 0]);
            raw.extend_from_slice(&4_u32.to_le_bytes());
            raw.extend_from_slice(&[0_u8; 4]);
            // Valid encapsulated PixelData following it
            raw.extend_from_slice(&[0xE0, 0x7F, 0x10, 0x00, b'O', b'B', 0, 0]);
            raw.extend_from_slice(&0xFFFF_FFFF_u32.to_le_bytes());
            raw.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0, 0, 0, 0, 0]);
            raw.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
            raw.extend_from_slice(&64_u32.to_le_bytes());
            raw.extend_from_slice(&[0_u8; 64]);
            raw.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0, 0, 0, 0, 0]);
            fs::write(bad_meta_dir.path().join("rle_4byte_ov_eot.dcm"), &raw).unwrap();
        }
        // Helper to build raw Implicit VR LE encapsulated PixelData bytes (for icon tests).
        let build_implicit_icon_item = || -> Vec<u8> {
            let mut item_body = Vec::new();
            // PixelData (7FE0,0010) undefined length + empty BOT + 64-byte fragment + delim
            item_body.extend_from_slice(&[0xE0, 0x7F, 0x10, 0x00]);
            item_body.extend_from_slice(&0xFFFF_FFFF_u32.to_le_bytes());
            item_body.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0, 0, 0, 0, 0]);
            item_body.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
            item_body.extend_from_slice(&64_u32.to_le_bytes());
            item_body.extend_from_slice(&[0_u8; 64]);
            item_body.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0, 0, 0, 0, 0]);
            item_body
        };
        let write_implicit_mr_with_extra_prefix =
            |filename: &str, sop: &str, extra_prefix: &[u8]| {
                let mut obj = InMemDicomObject::new_empty();
                obj.put_element(DataElement::new(
                    tags::SOP_CLASS_UID,
                    VR::UI,
                    CLASSIC_MR_IMAGE_STORAGE,
                ));
                obj.put_element(DataElement::new(tags::SOP_INSTANCE_UID, VR::UI, sop));
                obj.put_element(DataElement::new(
                    tags::SERIES_INSTANCE_UID,
                    VR::UI,
                    "1.2.840.10008.88.10",
                ));
                obj.put_element(DataElement::new(
                    tags::SAMPLES_PER_PIXEL,
                    VR::US,
                    PrimitiveValue::from(1_u16),
                ));
                obj.put_element(DataElement::new(
                    tags::ROWS,
                    VR::US,
                    PrimitiveValue::from(2_u16),
                ));
                obj.put_element(DataElement::new(
                    tags::COLUMNS,
                    VR::US,
                    PrimitiveValue::from(2_u16),
                ));
                obj.put_element(DataElement::new(
                    tags::BITS_ALLOCATED,
                    VR::US,
                    PrimitiveValue::from(16_u16),
                ));
                obj.put_element(DataElement::new(
                    tags::BITS_STORED,
                    VR::US,
                    PrimitiveValue::from(16_u16),
                ));
                obj.put_element(DataElement::new(
                    tags::HIGH_BIT,
                    VR::US,
                    PrimitiveValue::from(15_u16),
                ));
                obj.put_element(DataElement::new(
                    tags::PIXEL_REPRESENTATION,
                    VR::US,
                    PrimitiveValue::from(0_u16),
                ));
                obj.put_element(DataElement::new(
                    tags::PHOTOMETRIC_INTERPRETATION,
                    VR::CS,
                    "MONOCHROME2",
                ));
                let mut raw = Vec::new();
                obj.with_meta(
                    FileMetaTableBuilder::new()
                        .transfer_syntax(uids::IMPLICIT_VR_LITTLE_ENDIAN)
                        .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                        .media_storage_sop_instance_uid(sop),
                )
                .unwrap()
                .write_all(&mut raw)
                .unwrap();
                raw.extend_from_slice(extra_prefix);
                // Native PixelData (7FE0,0010) defined length 8 bytes (2x2x16-bit)
                raw.extend_from_slice(&[0xE0, 0x7F, 0x10, 0x00]);
                raw.extend_from_slice(&8_u32.to_le_bytes());
                raw.extend_from_slice(&[1_u8; 8]);
                fs::write(bad_meta_dir.path().join(filename), &raw).unwrap();
            };
        // Implicit VR LE Classic MR with defined-length IconImageSequence containing encapsulated PixelData.
        {
            let item_body = build_implicit_icon_item();
            let mut item = Vec::new();
            item.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
            item.extend_from_slice(&(item_body.len() as u32).to_le_bytes());
            item.extend_from_slice(&item_body);
            let mut sq = Vec::new();
            sq.extend_from_slice(&[0x88, 0x00, 0x00, 0x02]); // IconImageSequence (0088,0200)
            sq.extend_from_slice(&(item.len() as u32).to_le_bytes());
            sq.extend_from_slice(&item);
            write_implicit_mr_with_extra_prefix(
                "implicit_defined_sq_rle_icon.dcm",
                "1.2.840.10008.88.10.31",
                &sq,
            );
        }
        // Implicit VR LE Classic MR with undefined-length outer SQ -> undefined-length item ->
        // defined-length IconImageSequence containing encapsulated PixelData.
        {
            let item_body = build_implicit_icon_item();
            let mut inner_item = Vec::new();
            inner_item.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
            inner_item.extend_from_slice(&(item_body.len() as u32).to_le_bytes());
            inner_item.extend_from_slice(&item_body);
            let mut inner_sq = Vec::new();
            inner_sq.extend_from_slice(&[0x88, 0x00, 0x00, 0x02]); // IconImageSequence (0088,0200)
            inner_sq.extend_from_slice(&(inner_item.len() as u32).to_le_bytes());
            inner_sq.extend_from_slice(&inner_item);
            let mut outer = Vec::new();
            // Outer private undefined-length SQ (2005,1010)
            outer.extend_from_slice(&[0x05, 0x20, 0x10, 0x10]);
            outer.extend_from_slice(&0xFFFF_FFFF_u32.to_le_bytes());
            // Undefined-length item
            outer.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
            outer.extend_from_slice(&0xFFFF_FFFF_u32.to_le_bytes());
            outer.extend_from_slice(&inner_sq);
            // Item delim + Sequence delim
            outer.extend_from_slice(&[0xFE, 0xFF, 0x0D, 0xE0, 0, 0, 0, 0]);
            outer.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0, 0, 0, 0, 0]);
            write_implicit_mr_with_extra_prefix(
                "implicit_undef_item_defined_sq_rle_icon.dcm",
                "1.2.840.10008.88.10.32",
                &outer,
            );
        }
        // Retired Explicit VR Big Endian Classic MR with encapsulated IconImageSequence.
        {
            use dicom::core::value::PixelFragmentSequence;
            let mut icon = InMemDicomObject::new_empty();
            icon.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            icon.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            icon.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            icon.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            icon.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(8_u16),
            ));
            icon.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(8_u16),
            ));
            icon.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(7_u16),
            ));
            icon.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            icon.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OB,
                PixelFragmentSequence::new(Vec::<u32>::new(), vec![vec![0_u8; 64]]),
            ));
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.33",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::ICON_IMAGE_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![icon]),
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![1_u16; 4].into()),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax("1.2.840.10008.1.2.2")
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.33"),
            )
            .unwrap()
            .write_to_file(bad_meta_dir.path().join("big_endian_rle_icon.dcm"))
            .unwrap();
        }
        // Classic MR with conflicting top-level PixelData and FloatPixelData (PS3.5 §8.2).
        {
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.34",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(
                tags::FLOAT_PIXEL_DATA,
                VR::OF,
                PrimitiveValue::F32(vec![1.0_f32; 4].into()),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![1_u16; 4].into()),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.34"),
            )
            .unwrap()
            .write_to_file(bad_meta_dir.path().join("conflicting_float_pixel_data.dcm"))
            .unwrap();
        }
        // Classic MR with mutually exclusive PixelData and PixelDataProviderURL (PS3.5 §8.2).
        {
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.35",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA_PROVIDER_URL,
                VR::UR,
                "https://example.invalid/pixel-data",
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![1_u16; 4].into()),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.35"),
            )
            .unwrap()
            .write_to_file(bad_meta_dir.path().join("pixel_data_with_provider_url.dcm"))
            .unwrap();
        }
        // RLE Classic MR with inconsistent EncapsulatedPixelDataValueTotalLength (68 vs 72-byte fragment).
        {
            use dicom::core::value::PixelFragmentSequence;
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.36",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(
                tags::ENCAPSULATED_PIXEL_DATA_VALUE_TOTAL_LENGTH,
                VR::UV,
                PrimitiveValue::from(68_u64),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OB,
                PixelFragmentSequence::new(Vec::<u32>::new(), vec![vec![0_u8; 72]]),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::RLE_LOSSLESS)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.36"),
            )
            .unwrap()
            .write_to_file(bad_meta_dir.path().join("rle_bad_total_length.dcm"))
            .unwrap();
        }
        // Native Explicit VR LE Classic MR carrying EncapsulatedPixelDataValueTotalLength.
        {
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.37",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(
                tags::ENCAPSULATED_PIXEL_DATA_VALUE_TOTAL_LENGTH,
                VR::UV,
                PrimitiveValue::from(8_u64),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![1_u16; 4].into()),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.37"),
            )
            .unwrap()
            .write_to_file(
                bad_meta_dir
                    .path()
                    .join("native_with_encap_total_length.dcm"),
            )
            .unwrap();
        }
        // RLE Classic MR where EncapsulatedPixelDataValueTotalLength (71) contradicts ExtendedOffsetTableLengths ([72]).
        {
            use dicom::core::value::PixelFragmentSequence;
            let mut rle_frame = vec![0_u8; 72];
            rle_frame[0..4].copy_from_slice(&2_u32.to_le_bytes());
            rle_frame[4..8].copy_from_slice(&64_u32.to_le_bytes());
            rle_frame[8..12].copy_from_slice(&68_u32.to_le_bytes());
            rle_frame[64..68].copy_from_slice(&[0xFF, 0x00, 0xFF, 0x00]);
            rle_frame[68..72].copy_from_slice(&[0xFF, 0x64, 0xFF, 0x64]);
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.38",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::EXTENDED_OFFSET_TABLE,
                VR::OV,
                PrimitiveValue::U64(vec![0_u64].into()),
            ));
            obj.put_element(DataElement::new(
                tags::EXTENDED_OFFSET_TABLE_LENGTHS,
                VR::OV,
                PrimitiveValue::U64(vec![72_u64].into()),
            ));
            obj.put_element(DataElement::new(
                tags::ENCAPSULATED_PIXEL_DATA_VALUE_TOTAL_LENGTH,
                VR::UV,
                PrimitiveValue::from(71_u64),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OB,
                PixelFragmentSequence::new(Vec::<u32>::new(), vec![rle_frame]),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::RLE_LOSSLESS)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.38"),
            )
            .unwrap()
            .write_to_file(bad_meta_dir.path().join("rle_eot_total_len_mismatch.dcm"))
            .unwrap();
        }
        // Classic MR with HighBit=14 and BitsStored=16 (PS3.3 §C.8.3.1 requires HighBit = BitsStored - 1).
        {
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.39",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(14_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![1_u16; 4].into()),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.39"),
            )
            .unwrap()
            .write_to_file(bad_meta_dir.path().join("bad_high_bit.dcm"))
            .unwrap();
        }
        // Classic MR with SamplesPerPixel=1 and PhotometricInterpretation=RGB (PS3.3 §C.8.3.1).
        {
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.40",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "RGB",
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![1_u16; 4].into()),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.40"),
            )
            .unwrap()
            .write_to_file(bad_meta_dir.path().join("bad_photometric_rgb.dcm"))
            .unwrap();
        }
        // Two-frame JPEG Lossless Enhanced MR with EOT lengths [333, 332] and stored fragments
        // [334, 332] (first ending in 0x00 pad byte): expected total is 334 + 332 = 666, so 665
        // must be rejected (DICOM PS3.3 §C.7.6.6 / §C.7.6.16).
        {
            let mut frag0 = vec![0xAA_u8; 333];
            frag0.push(0x00);
            let frag1 = vec![0xBB_u8; 332];
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                ENHANCED_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.41",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(tags::NUMBER_OF_FRAMES, VR::IS, "2"));
            obj.put_element(DataElement::new(
                tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![InMemDicomObject::new_empty()]),
            ));
            obj.put_element(DataElement::new(
                tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![
                    InMemDicomObject::new_empty(),
                    InMemDicomObject::new_empty(),
                ]),
            ));
            obj.put_element(DataElement::new(
                tags::EXTENDED_OFFSET_TABLE,
                VR::OV,
                PrimitiveValue::U64(vec![0_u64, 342_u64].into()),
            ));
            obj.put_element(DataElement::new(
                tags::EXTENDED_OFFSET_TABLE_LENGTHS,
                VR::OV,
                PrimitiveValue::U64(vec![333_u64, 332_u64].into()),
            ));
            obj.put_element(DataElement::new(
                tags::ENCAPSULATED_PIXEL_DATA_VALUE_TOTAL_LENGTH,
                VR::UV,
                PrimitiveValue::from(665_u64),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OB,
                dicom::core::value::PixelFragmentSequence::new(
                    Vec::<u32>::new(),
                    vec![frag0, frag1],
                ),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::JPEG_LOSSLESS_SV1)
                    .media_storage_sop_class_uid(ENHANCED_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.41"),
            )
            .unwrap()
            .write_to_file(
                bad_meta_dir
                    .path()
                    .join("jpeg_multiframe_bad_total_len_665.dcm"),
            )
            .unwrap();
        }
        // RLE 72-byte frame ending in 0x00 data byte with no EOT and total length 71 must be
        // rejected (DICOM PS3.5 §G.3.2: RLE segments are even-padded; never 1-byte encapsulation pad).
        {
            let mut rle_zero_tail = vec![0_u8; 72];
            rle_zero_tail[0..4].copy_from_slice(&2_u32.to_le_bytes());
            rle_zero_tail[4..8].copy_from_slice(&64_u32.to_le_bytes());
            rle_zero_tail[8..12].copy_from_slice(&68_u32.to_le_bytes());
            rle_zero_tail[64..68].copy_from_slice(&[0xFF, 0x00, 0xFF, 0x00]);
            rle_zero_tail[68..72].copy_from_slice(&[0xFF, 0x00, 0xFF, 0x00]);
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.42",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::ENCAPSULATED_PIXEL_DATA_VALUE_TOTAL_LENGTH,
                VR::UV,
                PrimitiveValue::from(71_u64),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OB,
                dicom::core::value::PixelFragmentSequence::new(
                    Vec::<u32>::new(),
                    vec![rle_zero_tail],
                ),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::RLE_LOSSLESS)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.42"),
            )
            .unwrap()
            .write_to_file(
                bad_meta_dir
                    .path()
                    .join("rle_no_eot_zero_tail_total_71.dcm"),
            )
            .unwrap();
        }
        // RLE 72-byte frame ending in nonzero byte with EOT lengths [71] and total 71 must be rejected.
        {
            let mut rle_nonzero = vec![0_u8; 72];
            rle_nonzero[0..4].copy_from_slice(&2_u32.to_le_bytes());
            rle_nonzero[4..8].copy_from_slice(&64_u32.to_le_bytes());
            rle_nonzero[8..12].copy_from_slice(&68_u32.to_le_bytes());
            rle_nonzero[64..68].copy_from_slice(&[0xFF, 0x00, 0xFF, 0x00]);
            rle_nonzero[68..72].copy_from_slice(&[0xFF, 0x64, 0xFF, 0x64]);
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.43",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::EXTENDED_OFFSET_TABLE,
                VR::OV,
                PrimitiveValue::U64(vec![0_u64].into()),
            ));
            obj.put_element(DataElement::new(
                tags::EXTENDED_OFFSET_TABLE_LENGTHS,
                VR::OV,
                PrimitiveValue::U64(vec![71_u64].into()),
            ));
            obj.put_element(DataElement::new(
                tags::ENCAPSULATED_PIXEL_DATA_VALUE_TOTAL_LENGTH,
                VR::UV,
                PrimitiveValue::from(71_u64),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OB,
                dicom::core::value::PixelFragmentSequence::new(
                    Vec::<u32>::new(),
                    vec![rle_nonzero],
                ),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::RLE_LOSSLESS)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.43"),
            )
            .unwrap()
            .write_to_file(bad_meta_dir.path().join("rle_eot_nonzero_tail_71.dcm"))
            .unwrap();
        }
        // Classic MR missing ONLY Type 1 BitsStored (HighBit, PixelRepresentation, and
        // PhotometricInterpretation are all present and valid).
        {
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.44",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![1_u16; 4].into()),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.44"),
            )
            .unwrap()
            .write_to_file(bad_meta_dir.path().join("classic_missing_bits_stored.dcm"))
            .unwrap();
        }
        // Enhanced MR missing ONLY Type 1 BitsStored (HighBit, PixelRepresentation, and
        // PhotometricInterpretation are all present and valid).
        {
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                ENHANCED_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.45",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(tags::NUMBER_OF_FRAMES, VR::IS, "1"));
            obj.put_element(DataElement::new(
                tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![InMemDicomObject::new_empty()]),
            ));
            obj.put_element(DataElement::new(
                tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![InMemDicomObject::new_empty()]),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![1_u16; 4].into()),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(ENHANCED_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.45"),
            )
            .unwrap()
            .write_to_file(
                bad_meta_dir
                    .path()
                    .join("enhanced_missing_pixel_layout.dcm"),
            )
            .unwrap();
        }
        // Single-sample Enhanced MR with PhotometricInterpretation=MONOCHROME1 (PS3.3 Table C.8-82
        // requires MONOCHROME2).
        {
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                ENHANCED_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.46",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME1",
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(tags::NUMBER_OF_FRAMES, VR::IS, "1"));
            obj.put_element(DataElement::new(
                tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![InMemDicomObject::new_empty()]),
            ));
            obj.put_element(DataElement::new(
                tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![InMemDicomObject::new_empty()]),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![1_u16; 4].into()),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(ENHANCED_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.46"),
            )
            .unwrap()
            .write_to_file(bad_meta_dir.path().join("enhanced_monochrome1.dcm"))
            .unwrap();
        }
        // Enhanced MR with BitsAllocated=16 and BitsStored=11 (PS3.3 Table C.8-82 allows 12 or 16).
        {
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                ENHANCED_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.47",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(11_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(10_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(tags::NUMBER_OF_FRAMES, VR::IS, "1"));
            obj.put_element(DataElement::new(
                tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![InMemDicomObject::new_empty()]),
            ));
            obj.put_element(DataElement::new(
                tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![InMemDicomObject::new_empty()]),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![1_u16; 4].into()),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(ENHANCED_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.47"),
            )
            .unwrap()
            .write_to_file(bad_meta_dir.path().join("enhanced_bits_stored_11.dcm"))
            .unwrap();
        }
        // Classic MR with MONOCHROME2 and leading-space CS PresentationLUTShape " INVERSE".
        {
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.48",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(
                tags::PRESENTATION_LUT_SHAPE,
                VR::CS,
                " INVERSE",
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![1_u16; 4].into()),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.48"),
            )
            .unwrap()
            .write_to_file(
                bad_meta_dir
                    .path()
                    .join("classic_leading_space_inverse_lut.dcm"),
            )
            .unwrap();
        }
        // JPEG Lossless frame ending in nonzero byte (0xD9) with EOT length frag_len - 1 must be rejected.
        {
            let frag = vec![0xD9_u8; 334];
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.49",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::EXTENDED_OFFSET_TABLE,
                VR::OV,
                PrimitiveValue::U64(vec![0_u64].into()),
            ));
            obj.put_element(DataElement::new(
                tags::EXTENDED_OFFSET_TABLE_LENGTHS,
                VR::OV,
                PrimitiveValue::U64(vec![333_u64].into()),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OB,
                dicom::core::value::PixelFragmentSequence::new(Vec::<u32>::new(), vec![frag]),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::JPEG_LOSSLESS_SV1)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.49"),
            )
            .unwrap()
            .write_to_file(bad_meta_dir.path().join("jpeg_eot_nonzero_tail_pad.dcm"))
            .unwrap();
        }
        // Individual missing Type 1 pixel-layout tags (HighBit, PixelRepresentation,
        // PhotometricInterpretation) for both Classic MR and Enhanced MR.
        for (idx, (sop_class, filename, omit_tag)) in [
            (
                CLASSIC_MR_IMAGE_STORAGE,
                "classic_missing_high_bit.dcm",
                tags::HIGH_BIT,
            ),
            (
                CLASSIC_MR_IMAGE_STORAGE,
                "classic_missing_pixel_rep.dcm",
                tags::PIXEL_REPRESENTATION,
            ),
            (
                CLASSIC_MR_IMAGE_STORAGE,
                "classic_missing_photometric.dcm",
                tags::PHOTOMETRIC_INTERPRETATION,
            ),
            (
                ENHANCED_MR_IMAGE_STORAGE,
                "enhanced_missing_high_bit.dcm",
                tags::HIGH_BIT,
            ),
            (
                ENHANCED_MR_IMAGE_STORAGE,
                "enhanced_missing_pixel_rep.dcm",
                tags::PIXEL_REPRESENTATION,
            ),
            (
                ENHANCED_MR_IMAGE_STORAGE,
                "enhanced_missing_photometric.dcm",
                tags::PHOTOMETRIC_INTERPRETATION,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let sop = format!("1.2.840.10008.88.10.{}", 50 + idx);
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(tags::SOP_CLASS_UID, VR::UI, sop_class));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                sop.as_str(),
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            if omit_tag != tags::HIGH_BIT {
                obj.put_element(DataElement::new(
                    tags::HIGH_BIT,
                    VR::US,
                    PrimitiveValue::from(15_u16),
                ));
            }
            if omit_tag != tags::PIXEL_REPRESENTATION {
                obj.put_element(DataElement::new(
                    tags::PIXEL_REPRESENTATION,
                    VR::US,
                    PrimitiveValue::from(0_u16),
                ));
            }
            if omit_tag != tags::PHOTOMETRIC_INTERPRETATION {
                obj.put_element(DataElement::new(
                    tags::PHOTOMETRIC_INTERPRETATION,
                    VR::CS,
                    "MONOCHROME2",
                ));
            }
            if sop_class == ENHANCED_MR_IMAGE_STORAGE {
                obj.put_element(DataElement::new(tags::NUMBER_OF_FRAMES, VR::IS, "1"));
                obj.put_element(DataElement::new(
                    tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
                    VR::SQ,
                    DataSetSequence::from(vec![InMemDicomObject::new_empty()]),
                ));
                obj.put_element(DataElement::new(
                    tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
                    VR::SQ,
                    DataSetSequence::from(vec![InMemDicomObject::new_empty()]),
                ));
            }
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![1_u16; 4].into()),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(sop_class)
                    .media_storage_sop_instance_uid(sop),
            )
            .unwrap()
            .write_to_file(bad_meta_dir.path().join(filename))
            .unwrap();
        }
        // Classic MR with MONOCHROME1 and leading-space CS PresentationLUTShape " IDENTITY".
        {
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10.56",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.88.10",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME1",
            ));
            obj.put_element(DataElement::new(
                tags::PRESENTATION_LUT_SHAPE,
                VR::CS,
                " IDENTITY",
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![1_u16; 4].into()),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.88.10.56"),
            )
            .unwrap()
            .write_to_file(
                bad_meta_dir
                    .path()
                    .join("classic_leading_space_identity_lut.dcm"),
            )
            .unwrap();
        }

        let (bad_meta_cat, bad_meta_report) = probe_directory(bad_meta_dir.path(), false).unwrap();
        assert!(bad_meta_cat.unreadable_files.is_empty());
        assert_eq!(bad_meta_cat.malformed_mr_files.len(), 56);
        assert_eq!(bad_meta_report.malformed_mr_file_count, 56);
        assert!(bad_meta_report.series.is_empty());
        let reasons: std::collections::BTreeMap<String, String> = bad_meta_cat
            .malformed_mr_files
            .iter()
            .map(|(p, r)| {
                (
                    p.file_name().unwrap().to_string_lossy().into_owned(),
                    r.clone(),
                )
            })
            .collect();
        assert_eq!(
            reasons["meta_mr_ds_ct.dcm"],
            format!(
                "MediaStorageSOPClassUID '{CLASSIC_MR_IMAGE_STORAGE}' disagrees with dataset SOPClassUID '{ct_class}'"
            )
        );
        assert_eq!(
            reasons["meta_ct_ds_mr.dcm"],
            format!(
                "MediaStorageSOPClassUID '{ct_class}' disagrees with dataset SOPClassUID '{CLASSIC_MR_IMAGE_STORAGE}'"
            )
        );
        assert_eq!(
            reasons["missing_meta_sop.dcm"],
            "Part 10 MR file is missing MediaStorageSOPInstanceUID"
        );
        assert_eq!(reasons["empty_pixels.dcm"], "MR image has empty PixelData");
        assert_eq!(
            reasons["text_pixels.dcm"],
            "MR image PixelData has invalid VR LO (expected OB, OW, or UN)"
        );
        assert_eq!(
            reasons["truncated_pixels.dcm"],
            "MR image has truncated native PixelData (2 bytes < 8 bytes expected for 2x2x1 @ 16-bit)"
        );
        assert_eq!(
            reasons["missing_rows.dcm"],
            "MR image is missing required Rows"
        );
        assert_eq!(
            reasons["missing_bits.dcm"],
            "MR image is missing required BitsAllocated"
        );
        assert_eq!(
            reasons["multivalue_rows.dcm"],
            "MR image Rows must be single-valued (got 2 values)"
        );
        assert_eq!(
            reasons["classic_8bit.dcm"],
            "Classic MR image requires BitsAllocated=16 (got 8)"
        );
        assert_eq!(
            reasons["rle_short_fragments.dcm"],
            "RLE-encapsulated MR image requires one fragment per frame (got 1 fragment(s) for 2 declared frame(s))"
        );
        assert_eq!(
            reasons["jpeg_lossless_native.dcm"],
            format!(
                "encapsulated transfer syntax '{}' requires encapsulated PixelData",
                uids::JPEG_LOSSLESS_SV1
            )
        );
        assert_eq!(
            reasons["rle_bad_bot.dcm"],
            "encapsulated MR image Basic Offset Table entry 1 (offset 1) does not match fragment 1 boundary (72)"
        );
        assert_eq!(
            reasons["classic_two_frames.dcm"],
            "Classic MR image must be single-frame (got NumberOfFrames=2)"
        );
        assert_eq!(
            reasons["rows_lo_vr.dcm"],
            "MR image Rows has invalid VR LO (expected US)"
        );
        assert_eq!(
            reasons["rle_odd_fragment.dcm"],
            "encapsulated MR image PixelData fragment 0 has odd length 69 (DICOM requires even item lengths)"
        );
        assert_eq!(
            reasons["rle_truncated_fragment.dcm"],
            "encapsulated MR image PixelData fragment 1 is truncated (declared 68 bytes, only 4 bytes available)"
        );
        assert_eq!(
            reasons["rle_missing_delim.dcm"],
            "encapsulated MR image PixelData is missing Sequence Delimitation Item (FFFE,E0DD)"
        );
        assert_eq!(
            reasons["rle_conflicting_eot.dcm"],
            "encapsulated MR image must have an empty Basic Offset Table when Extended Offset Table is present"
        );
        assert_eq!(
            reasons["unpadded_num_frames.dcm"],
            "MR image NumberOfFrames has odd on-disk value length 1 (DICOM PS3.5 requires even value lengths)"
        );
        assert_eq!(
            reasons["explicit_16bit_ob_pixels.dcm"],
            "Explicit VR 16-bit native PixelData must use VR OW (got OB)"
        );
        assert_eq!(
            reasons["rle_ow_pixel_data.dcm"],
            "encapsulated MR image PixelData must use VR OB (got OW)"
        );
        assert_eq!(
            reasons["rle_bad_eot_offset.dcm"],
            "encapsulated MR image ExtendedOffsetTable entry 0 must be 0 (got 99)"
        );
        assert_eq!(
            reasons["rle_missing_eot_lengths.dcm"],
            "encapsulated MR image with ExtendedOffsetTable requires ExtendedOffsetTableLengths (7FE0,0002)"
        );
        assert_eq!(
            reasons["rle_bad_eot_lengths.dcm"],
            "encapsulated MR image ExtendedOffsetTableLengths entry 0 (999) does not match fragment 0 length (64)"
        );
        assert_eq!(
            reasons["deep_65_level_sq.dcm"],
            "DICOM sequence nesting exceeded maximum supported depth (64)"
        );
        assert_eq!(
            reasons["native_with_eot.dcm"],
            "uncompressed native MR image cannot contain ExtendedOffsetTable or ExtendedOffsetTableLengths"
        );
        assert_eq!(
            reasons["native_with_rle_icon.dcm"],
            format!(
                "uncompressed transfer syntax '{}' cannot contain encapsulated PixelData",
                uids::EXPLICIT_VR_LITTLE_ENDIAN
            )
        );
        assert_eq!(
            reasons["rle_sq_pixel_data.dcm"],
            "encapsulated MR image PixelData must use VR OB (got SQ)"
        );
        assert_eq!(
            reasons["rle_4byte_ov_eot.dcm"],
            "MR image ExtendedOffsetTable has byte length 4 that is not a multiple of 8"
        );
        assert_eq!(
            reasons["implicit_defined_sq_rle_icon.dcm"],
            format!(
                "uncompressed transfer syntax '{}' cannot contain encapsulated PixelData",
                uids::IMPLICIT_VR_LITTLE_ENDIAN
            )
        );
        assert_eq!(
            reasons["implicit_undef_item_defined_sq_rle_icon.dcm"],
            format!(
                "uncompressed transfer syntax '{}' cannot contain encapsulated PixelData",
                uids::IMPLICIT_VR_LITTLE_ENDIAN
            )
        );
        assert_eq!(
            reasons["big_endian_rle_icon.dcm"],
            "uncompressed transfer syntax '1.2.840.10008.1.2.2' cannot contain encapsulated PixelData"
        );
        assert_eq!(
            reasons["conflicting_float_pixel_data.dcm"],
            "MR image cannot contain both PixelData and FloatPixelData/DoubleFloatPixelData (DICOM PS3.5 §8.2)"
        );
        assert_eq!(
            reasons["pixel_data_with_provider_url.dcm"],
            "MR image cannot contain both PixelData and PixelDataProviderURL (DICOM PS3.5 §8.2)"
        );
        assert_eq!(
            reasons["rle_bad_total_length.dcm"],
            "encapsulated MR image EncapsulatedPixelDataValueTotalLength (68) does not match encapsulated fragment byte length (72)"
        );
        assert_eq!(
            reasons["native_with_encap_total_length.dcm"],
            "uncompressed native MR image cannot contain EncapsulatedPixelDataValueTotalLength"
        );
        assert_eq!(
            reasons["rle_eot_total_len_mismatch.dcm"],
            "encapsulated MR image EncapsulatedPixelDataValueTotalLength (71) does not match expected encapsulated byte length (72)"
        );
        assert_eq!(
            reasons["bad_high_bit.dcm"],
            "MR image HighBit (14) must equal BitsStored - 1 (15)"
        );
        assert_eq!(
            reasons["bad_photometric_rgb.dcm"],
            "MR image with SamplesPerPixel=1 requires PhotometricInterpretation MONOCHROME1 or MONOCHROME2 (got 'RGB')"
        );
        assert_eq!(
            reasons["jpeg_multiframe_bad_total_len_665.dcm"],
            "encapsulated MR image EncapsulatedPixelDataValueTotalLength (665) does not match expected encapsulated byte length (666)"
        );
        assert_eq!(
            reasons["rle_no_eot_zero_tail_total_71.dcm"],
            "encapsulated MR image EncapsulatedPixelDataValueTotalLength (71) does not match encapsulated fragment byte length (72)"
        );
        assert_eq!(
            reasons["rle_eot_nonzero_tail_71.dcm"],
            "encapsulated MR image ExtendedOffsetTableLengths entry 0 (71) does not match fragment 0 length (72)"
        );
        assert_eq!(
            reasons["classic_missing_bits_stored.dcm"],
            "MR image is missing required BitsStored"
        );
        assert_eq!(
            reasons["enhanced_missing_pixel_layout.dcm"],
            "MR image is missing required BitsStored"
        );
        assert_eq!(
            reasons["enhanced_monochrome1.dcm"],
            "Enhanced MR image with SamplesPerPixel=1 requires PhotometricInterpretation MONOCHROME2 (got 'MONOCHROME1')"
        );
        assert_eq!(
            reasons["enhanced_bits_stored_11.dcm"],
            "Enhanced MR image requires BitsStored=8 for BitsAllocated=8 or BitsStored=12/16 for BitsAllocated=16 (got BitsAllocated=16, BitsStored=11)"
        );
        assert_eq!(
            reasons["classic_leading_space_inverse_lut.dcm"],
            "MR image PresentationLUTShape 'INVERSE' conflicts with PhotometricInterpretation 'MONOCHROME2'"
        );
        assert_eq!(
            reasons["jpeg_eot_nonzero_tail_pad.dcm"],
            "encapsulated MR image ExtendedOffsetTableLengths entry 0 (333) does not match fragment 0 length (334)"
        );
        assert_eq!(
            reasons["classic_missing_high_bit.dcm"],
            "MR image is missing required HighBit"
        );
        assert_eq!(
            reasons["classic_missing_pixel_rep.dcm"],
            "MR image is missing required PixelRepresentation"
        );
        assert_eq!(
            reasons["classic_missing_photometric.dcm"],
            "MR image is missing required PhotometricInterpretation"
        );
        assert_eq!(
            reasons["enhanced_missing_high_bit.dcm"],
            "MR image is missing required HighBit"
        );
        assert_eq!(
            reasons["enhanced_missing_pixel_rep.dcm"],
            "MR image is missing required PixelRepresentation"
        );
        assert_eq!(
            reasons["enhanced_missing_photometric.dcm"],
            "MR image is missing required PhotometricInterpretation"
        );
        assert_eq!(
            reasons["classic_leading_space_identity_lut.dcm"],
            "MR image PresentationLUTShape 'IDENTITY' conflicts with PhotometricInterpretation 'MONOCHROME1'"
        );

        // 5. Symlinked root directory must be refused by DicomCatalog::scan (with or without
        // trailing `/` or `/.`).
        #[cfg(unix)]
        {
            let link_parent = tempfile::tempdir().unwrap();
            let link_root = link_parent.path().join("symlink_root");
            std::os::unix::fs::symlink(dup_sop_dir.path(), &link_root).unwrap();
            for variant in [
                link_root.clone(),
                std::path::PathBuf::from(format!("{}/", link_root.display())),
                link_root.join("."),
                std::path::PathBuf::from(format!("{}/./.", link_root.display())),
            ] {
                assert!(
                    matches!(
                        probe_directory(&variant, false),
                        Err(crate::DicomError::SymlinkRefused { .. })
                    ),
                    "expected SymlinkRefused for {}",
                    variant.display()
                );
            }
        }
    }

    #[test]
    fn probe_accepts_compressed_icon_deep_sq_and_valid_eot() {
        use dicom::core::value::{DataSetSequence, PixelFragmentSequence};
        use dicom::dictionary_std::{tags, uids};
        use dicom::object::FileMetaTableBuilder;

        let dir = tempfile::tempdir().unwrap();

        // 1. Classic MR with an RLE-compressed IconImageSequence (0088,0200) thumbnail.
        {
            let mut icon = InMemDicomObject::new_empty();
            icon.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            icon.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            icon.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            icon.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            icon.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(8_u16),
            ));
            icon.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(8_u16),
            ));
            icon.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(7_u16),
            ));
            icon.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            icon.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OB,
                PixelFragmentSequence::new(Vec::<u32>::new(), vec![vec![0_u8; 64]]),
            ));

            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.99.1.1",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.99.1",
            ));
            obj.put_element(DataElement::new(
                tags::ICON_IMAGE_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![icon]),
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OB,
                PixelFragmentSequence::new(Vec::<u32>::new(), vec![vec![0_u8; 64]]),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::RLE_LOSSLESS)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.99.1.1"),
            )
            .unwrap()
            .write_to_file(dir.path().join("classic_rle_icon.dcm"))
            .unwrap();
        }

        // 2. Classic MR with 33-level and 64-level nested private sequences (within 64-level cap).
        for (depth, filename, sop) in [
            (33_usize, "deep_33_level_sq.dcm", "1.2.840.10008.99.1.2"),
            (64_usize, "deep_64_level_sq.dcm", "1.2.840.10008.99.1.3"),
        ] {
            let mut inner = InMemDicomObject::new_empty();
            for _ in 0..depth {
                let mut wrapper = InMemDicomObject::new_empty();
                wrapper.put_element(DataElement::new(
                    Tag(0x2005, 0x1010),
                    VR::SQ,
                    DataSetSequence::from(vec![inner]),
                ));
                inner = wrapper;
            }
            inner.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            ));
            inner.put_element(DataElement::new(tags::SOP_INSTANCE_UID, VR::UI, sop));
            inner.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.99.1",
            ));
            inner.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            inner.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            inner.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            inner.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            inner.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            inner.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            inner.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            inner.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            inner.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![1_u16; 4].into()),
            ));
            inner
                .with_meta(
                    FileMetaTableBuilder::new()
                        .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                        .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                        .media_storage_sop_instance_uid(sop),
                )
                .unwrap()
                .write_to_file(dir.path().join(filename))
                .unwrap();
        }

        // 3. Two-frame RLE Enhanced MR with empty BOT, valid ExtendedOffsetTable, and valid
        // ExtendedOffsetTableLengths (both unpadded odd length 63 and even length 64).
        {
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                ENHANCED_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.99.2.1",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.99.2",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(tags::NUMBER_OF_FRAMES, VR::IS, "2"));
            obj.put_element(DataElement::new(
                tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![InMemDicomObject::new_empty()]),
            ));
            obj.put_element(DataElement::new(
                tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![
                    InMemDicomObject::new_empty(),
                    InMemDicomObject::new_empty(),
                ]),
            ));
            obj.put_element(DataElement::new(
                tags::EXTENDED_OFFSET_TABLE,
                VR::OV,
                PrimitiveValue::U64(vec![0_u64, 80_u64].into()),
            ));
            obj.put_element(DataElement::new(
                tags::EXTENDED_OFFSET_TABLE_LENGTHS,
                VR::OV,
                PrimitiveValue::U64(vec![72_u64, 72_u64].into()),
            ));
            obj.put_element(DataElement::new(
                tags::ENCAPSULATED_PIXEL_DATA_VALUE_TOTAL_LENGTH,
                VR::UV,
                PrimitiveValue::from(144_u64),
            ));
            let mut rle_frame = vec![0_u8; 72];
            rle_frame[0..4].copy_from_slice(&2_u32.to_le_bytes());
            rle_frame[4..8].copy_from_slice(&64_u32.to_le_bytes());
            rle_frame[8..12].copy_from_slice(&68_u32.to_le_bytes());
            rle_frame[64..68].copy_from_slice(&[0xFF, 0x00, 0xFF, 0x00]);
            rle_frame[68..72].copy_from_slice(&[0xFF, 0x64, 0xFF, 0x64]);
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OB,
                PixelFragmentSequence::new(Vec::<u32>::new(), vec![rle_frame.clone(), rle_frame]),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::RLE_LOSSLESS)
                    .media_storage_sop_class_uid(ENHANCED_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.99.2.1"),
            )
            .unwrap()
            .write_to_file(dir.path().join("rle_valid_eot.dcm"))
            .unwrap();
        }
        // 3b. Two-frame JPEG Lossless Enhanced MR with EOT lengths [333, 332], stored fragments
        // [334, 332] (first ending in 0x00 even-length pad byte), and total length 666 (excluding
        // padding only from the final fragment per DICOM PS3.3 §C.7.6.6 / §C.7.6.16).
        {
            let mut frag0 = vec![0xAA_u8; 333];
            frag0.push(0x00);
            let frag1 = vec![0xBB_u8; 332];
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                ENHANCED_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.99.2.2",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.99.2",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(tags::NUMBER_OF_FRAMES, VR::IS, "2"));
            obj.put_element(DataElement::new(
                tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![InMemDicomObject::new_empty()]),
            ));
            obj.put_element(DataElement::new(
                tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![
                    InMemDicomObject::new_empty(),
                    InMemDicomObject::new_empty(),
                ]),
            ));
            obj.put_element(DataElement::new(
                tags::EXTENDED_OFFSET_TABLE,
                VR::OV,
                PrimitiveValue::U64(vec![0_u64, 342_u64].into()),
            ));
            obj.put_element(DataElement::new(
                tags::EXTENDED_OFFSET_TABLE_LENGTHS,
                VR::OV,
                PrimitiveValue::U64(vec![333_u64, 332_u64].into()),
            ));
            obj.put_element(DataElement::new(
                tags::ENCAPSULATED_PIXEL_DATA_VALUE_TOTAL_LENGTH,
                VR::UV,
                PrimitiveValue::from(666_u64),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OB,
                dicom::core::value::PixelFragmentSequence::new(
                    Vec::<u32>::new(),
                    vec![frag0, frag1],
                ),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::JPEG_LOSSLESS_SV1)
                    .media_storage_sop_class_uid(ENHANCED_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.99.2.2"),
            )
            .unwrap()
            .write_to_file(dir.path().join("jpeg_multiframe_valid_eot.dcm"))
            .unwrap();
        }

        // 4. Retired Explicit VR Big Endian Classic MR with an undefined-length UN private
        // sequence whose value is Implicit VR Little Endian (DICOM PS3.5 §6.2.2).
        {
            let mut obj = InMemDicomObject::new_empty();
            obj.put_element(DataElement::new(
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            ));
            obj.put_element(DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.99.1.4",
            ));
            obj.put_element(DataElement::new(
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                "1.2.840.10008.99.1",
            ));
            obj.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(1_u16),
            ));
            obj.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::BITS_STORED,
                VR::US,
                PrimitiveValue::from(16_u16),
            ));
            obj.put_element(DataElement::new(
                tags::HIGH_BIT,
                VR::US,
                PrimitiveValue::from(15_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PIXEL_REPRESENTATION,
                VR::US,
                PrimitiveValue::from(0_u16),
            ));
            obj.put_element(DataElement::new(
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            ));
            let mut raw = Vec::new();
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax("1.2.840.10008.1.2.2")
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid("1.2.840.10008.99.1.4"),
            )
            .unwrap()
            .write_all(&mut raw)
            .unwrap();
            // Private tag (2005,100F) in Big Endian with VR UN + undefined length (0xFFFFFFFF),
            // containing an Implicit VR Little Endian item with a 4-byte private FL element.
            raw.extend_from_slice(&[0x20, 0x05, 0x10, 0x0F, b'U', b'N', 0, 0]);
            raw.extend_from_slice(&0xFFFF_FFFF_u32.to_be_bytes());
            // Implicit VR LE Item (FFFE,E000) defined length 12
            raw.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
            raw.extend_from_slice(&12_u32.to_le_bytes());
            // Implicit VR LE element (2005,100E) len 4, value 1.0f32 LE
            raw.extend_from_slice(&[0x05, 0x20, 0x0E, 0x10]);
            raw.extend_from_slice(&4_u32.to_le_bytes());
            raw.extend_from_slice(&1.0_f32.to_le_bytes());
            // Implicit VR LE Sequence Delimitation Item (FFFE,E0DD) len 0
            raw.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0, 0, 0, 0, 0]);
            // Big Endian OW PixelData (7FE0,0010), 8 bytes (2x2x16-bit)
            raw.extend_from_slice(&[0x7F, 0xE0, 0x00, 0x10, b'O', b'W', 0, 0]);
            raw.extend_from_slice(&8_u32.to_be_bytes());
            raw.extend_from_slice(&[0, 1, 0, 2, 0, 3, 0, 4]);
            fs::write(dir.path().join("big_endian_undef_un.dcm"), &raw).unwrap();
        }

        let (cat, report) = probe_directory(dir.path(), false).unwrap();
        assert!(
            cat.malformed_mr_files.is_empty(),
            "unexpected malformed files: {:?}",
            cat.malformed_mr_files
        );
        assert!(cat.unreadable_files.is_empty());
        assert_eq!(report.series.len(), 2);
    }
}
