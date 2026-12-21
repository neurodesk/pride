//! Per-slice source-cloning Classic MR derived DICOM writer.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, FixedOffset, Local, NaiveDate, Utc};
use dicom::core::header::Header;
use dicom::core::value::DataSetSequence;
use dicom::core::{DataElement, DicomValue, PrimitiveValue, Tag, VR};
use dicom::dictionary_std::{tags, uids};
use dicom::object::mem::InMemElement;
use dicom::object::{
    open_file, DefaultDicomObject, FileMetaTable, FileMetaTableBuilder, InMemDicomObject,
};
use ndarray::Array3;

use pride_core::publish::derived_filename;

use crate::catalog::{read_fixed_floats, read_trimmed_str};
use crate::encode::{format_ds, label_window, QuantitativeRescale};
use crate::grid::{cross, dot, norm, NiftiVolume, NiftiVolume4d, PlaneGeometry};
use crate::philips::{
    decode_private_f64, find_private_creator_block, inspect_philips_identity_tags, open_dicom_file,
    private_tag, update_philips_derived_metadata, validate_part10_mr_wire, PhilipsIntensityScaling,
    PHILIPS_IMAGING_DD_001, PHILIPS_IMAGING_DIFFUSION_B_FACTOR, PHILIPS_IMAGING_GROUP,
    PHILIPS_IMAGING_SLICE_ORIENTATION, PHILIPS_MR_DIFFUSION_DIR_AP, PHILIPS_MR_DIFFUSION_DIR_FH,
    PHILIPS_MR_DIFFUSION_DIR_RL, PHILIPS_MR_GROUP, PHILIPS_MR_IMAGING_DD_001,
    PHILIPS_MR_SCALE_INTERCEPT, PHILIPS_MR_SCALE_SLOPE, PHILIPS_MR_WINDOW_CENTER,
    PHILIPS_MR_WINDOW_WIDTH,
};
use crate::{
    DicomError, Result, CLASSIC_MR_IMAGE_STORAGE, DICOM_UID_ROOT, ENHANCED_MR_IMAGE_STORAGE,
};

const ORIENTATION_TOLERANCE: f64 = 1e-4;
const PIXEL_SPACING_TOLERANCE_MM: f64 = 1e-3;
const SLICE_SPACING_TOLERANCE_MM: f64 = 0.02;
const SOURCE_SPACING_REUSE_TOLERANCE_MM: f64 = 1e-4;
const PLANE_COINCIDENCE_TOLERANCE_MM: f64 = 0.05;
const PLANE_COSINE_MIN: f64 = 0.999;
const ORTHOGONALITY_TOLERANCE: f64 = 1e-4;
const DICOM_DATE_LEN: usize = 8;
const DICOM_TIME_HMS_LEN: usize = 6;
const DICOM_TIME_MAX_FRAC_LEN: usize = 6;
const DICOM_TIMEZONE_OFFSET_LEN: usize = 5;
const SUMMARY_NONE: &str = "none";
const SUMMARY_TZ_LOCAL: &str = "local";
const SUMMARY_TZ_EXPLICIT: &str = "explicit";

/// Metadata describing one derived output series to write onto a reference Classic MR stack.
#[derive(Debug, Clone)]
pub enum DerivedOutputMode {
    /// Discrete unsigned 16-bit segmentation label map (`nearest-neighbor` LPS sampling).
    LabelMap {
        series_description: String,
        image_type: String,
        derivation_description: String,
        /// When `true`, overwrite `ImageComments (0020,4000)` on every derived slice with a
        /// pure-ASCII series-wide non-zero label voxel count summary (used when all-zero masks are
        /// clinically valid, e.g. FLAMeS white-matter lesion segmentation).
        emit_voxel_count_comment: bool,
    },
    /// Continuous quantitative map (`trilinear` LPS sampling, RWVM + UCUM + Philips scaling,
    /// `PixelPaddingValue = 0` reserved for missing/outside-ROI pixels).
    QuantitativeMap {
        series_description: String,
        image_type: String,
        derivation_description: String,
        rescale_type: String,
        lut_label: String,
        lut_explanation: String,
        ucum_code: String,
        ucum_meaning: String,
        /// Optional fixed `(slope, intercept)`; `None` uses dynamic min/max mapped to `1..=65535`.
        fixed_rescale: Option<(f64, f64)>,
        /// Optional `(window_center, window_width)` in rescaled units.
        window: Option<(String, String)>,
    },
    /// Continuous anatomical MR intensity image (series-wide linear scaling into `1..=65535` with
    /// unsigned `PixelPaddingValue = 0`, 2nd–98th percentile display window with `WindowWidth >= 1`,
    /// consistent Philips private scaling, and no `RealWorldValueMappingSequence`).
    IntensityImage {
        series_description: String,
        image_type: String,
        derivation_description: String,
    },
    /// Monochrome 12-bit burned-in QC summary frame rendered as a Classic MR Standard Extended
    /// image with a synthetic coordinate frame and reset Philips private scaling.
    BurnedInReport {
        series_description: String,
        image_type: String,
        derivation_description: String,
    },
}

/// Format the pure-ASCII series-wide `ImageComments (0020,4000)` summary written onto `LabelMap`
/// slices when `emit_voxel_count_comment` is enabled.
pub fn format_label_map_voxel_count_comment(nonzero_voxels: usize) -> String {
    if nonzero_voxels == 0 {
        "Series-wide: 0 nonzero label voxels in derived mask (all-zero mask)".to_string()
    } else {
        format!("Series-wide: {nonzero_voxels} nonzero label voxels in derived mask")
    }
}

/// Compute a legal DICOM display window `(WindowCenter, WindowWidth)` from finite rescaled
/// anatomical intensities using the 2nd–98th percentile of non-zero finite values (falling back to
/// all finite values if the volume is all-zero/constant), always enforcing `WindowWidth >= 1.0`.
fn intensity_window_from_finite(finite_values: &[f32]) -> (String, String) {
    let mut non_zero: Vec<f64> = finite_values
        .iter()
        .copied()
        .filter(|v| v.is_finite() && *v != 0.0)
        .map(f64::from)
        .collect();
    if non_zero.is_empty() {
        non_zero = finite_values
            .iter()
            .copied()
            .filter(|v| v.is_finite())
            .map(f64::from)
            .collect();
    }
    if non_zero.is_empty() {
        return ("1".to_string(), "2".to_string());
    }
    non_zero.sort_by(f64::total_cmp);
    let n = non_zero.len();
    let p2_idx = ((n.saturating_sub(1)) * 2) / 100;
    let p98_idx = ((n.saturating_sub(1)) * 98) / 100;
    let lo = non_zero[p2_idx];
    let hi = non_zero[p98_idx];
    let center = (lo + hi) * 0.5;
    let width = (hi - lo).max(1.0);
    (format_ds(center), format_ds(width))
}

/// Validate one discrete label sample (`v` must be finite, non-negative, integer-valued within
/// `1e-5` to absorb float32 representation noise without accepting fractional outputs like `0.0005`,
/// and `<= u16::MAX`). Returns `Some(label)` on valid samples and `None` on invalid ones.
fn decode_valid_label_sample(v: f32) -> Option<u16> {
    if !v.is_finite() || v < 0.0 || v > f32::from(u16::MAX) {
        return None;
    }
    let rounded = v.round();
    if (v - rounded).abs() > 1e-5 {
        return None;
    }
    Some(rounded as u16)
}

/// Validated DICOM creation date (`DA`, `YYYYMMDD`) and time (`TM`, `HHMMSS` or `HHMMSS.ffffff`)
/// stamped uniformly across all slices of a derived series (`SeriesDate`/`SeriesTime`,
/// `ContentDate`/`ContentTime`, and `InstanceCreationDate`/`InstanceCreationTime`).
///
/// When passed explicitly to `*_and_timestamp` writer helpers, the timestamp is interpreted as
/// local time in the source series' `TimezoneOffsetFromUTC` (`(0008,0201)`) when present, or local
/// wall-clock time when absent. Validation checks DICOM PS3.5 `DA`/`TM` syntactic ranges (including
/// leap-second `SS = 60`) without verifying historical IERS leap-second tables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DerivedTimestamp {
    date: String,
    time: String,
}

impl DerivedTimestamp {
    /// Construct a validated DICOM creation timestamp from a `DA` date (`YYYYMMDD`) and `TM` time
    /// (`HHMMSS` or `HHMMSS.ffffff`).
    ///
    /// # Errors
    /// Returns [`DicomError::InvalidTimestamp`] if `date` is not a valid 8-digit calendar date or
    /// `time` is not a valid DICOM `TM` string with at least second precision and at most 6
    /// fractional digits.
    pub fn new(date: &str, time: &str) -> Result<Self> {
        let date = date.trim();
        let time = time.trim();
        if date.len() != DICOM_DATE_LEN || !date.bytes().all(|b| b.is_ascii_digit()) {
            return Err(DicomError::InvalidTimestamp {
                reason: format!(
                    "invalid DICOM DA date '{date}': expected 8 ASCII digits (YYYYMMDD)"
                ),
            });
        }
        NaiveDate::parse_from_str(date, "%Y%m%d").map_err(|err| DicomError::InvalidTimestamp {
            reason: format!("invalid calendar date '{date}': {err}"),
        })?;

        validate_dicom_time(time)?;
        Ok(Self {
            date: date.to_string(),
            time: time.to_string(),
        })
    }

    /// Return the DICOM `DA` date (`YYYYMMDD`).
    pub fn date(&self) -> &str {
        &self.date
    }

    /// Return the DICOM `TM` time (`HHMMSS` or `HHMMSS.ffffff`).
    pub fn time(&self) -> &str {
        &self.time
    }
}

fn validate_dicom_time(time: &str) -> Result<()> {
    let (hms, frac) = match time.split_once('.') {
        Some((hms, frac)) => (hms, Some(frac)),
        None => (time, None),
    };
    if hms.len() != DICOM_TIME_HMS_LEN || !hms.bytes().all(|b| b.is_ascii_digit()) {
        return Err(DicomError::InvalidTimestamp {
            reason: format!("invalid DICOM TM time '{time}': expected 6-digit HHMMSS prefix"),
        });
    }
    if let Some(frac) = frac {
        if frac.is_empty()
            || frac.len() > DICOM_TIME_MAX_FRAC_LEN
            || !frac.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(DicomError::InvalidTimestamp {
                reason: format!(
                    "invalid DICOM TM fractional seconds in '{time}': expected 1 to {DICOM_TIME_MAX_FRAC_LEN} digits"
                ),
            });
        }
    }
    let hour = hms[0..2]
        .parse::<u8>()
        .map_err(|err| DicomError::InvalidTimestamp {
            reason: format!("parsing hour in DICOM TM '{time}': {err}"),
        })?;
    let minute = hms[2..4]
        .parse::<u8>()
        .map_err(|err| DicomError::InvalidTimestamp {
            reason: format!("parsing minute in DICOM TM '{time}': {err}"),
        })?;
    let second = hms[4..6]
        .parse::<u8>()
        .map_err(|err| DicomError::InvalidTimestamp {
            reason: format!("parsing second in DICOM TM '{time}': {err}"),
        })?;
    if hour > 23 || minute > 59 || second > 60 {
        return Err(DicomError::InvalidTimestamp {
            reason: format!("out-of-range DICOM TM time '{time}'"),
        });
    }
    Ok(())
}

/// Parse DICOM `TimezoneOffsetFromUTC` (`(0008,0201)`, PS3.3 §C.12.1.1.8): `&HHMM` in
/// `-1200..=+1400`, permitting only trailing DICOM space/NUL padding and explicitly rejecting
/// leading spaces, prohibited `-0000`, and malformed values.
fn parse_dicom_timezone_offset(raw: &str) -> Option<FixedOffset> {
    let trimmed = raw.trim_end_matches(['\0', ' ']);
    let bytes = trimmed.as_bytes();
    if bytes.len() != DICOM_TIMEZONE_OFFSET_LEN {
        return None;
    }
    let sign = match bytes[0] {
        b'+' => 1_i32,
        b'-' => -1_i32,
        _ => return None,
    };
    if !bytes[1..].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let hours = trimmed[1..3].parse::<i32>().ok()?;
    let minutes = trimmed[3..5].parse::<i32>().ok()?;
    if minutes >= 60 {
        return None;
    }
    let total_seconds = (hours * 3600) + (minutes * 60);
    if sign < 0 && total_seconds == 0 {
        return None;
    }
    let max_seconds = if sign > 0 { 14 * 3600 } else { 12 * 3600 };
    if total_seconds > max_seconds {
        return None;
    }
    FixedOffset::east_opt(sign * total_seconds)
}

fn parse_validated_timezone_offset(
    object: &InMemDicomObject,
    path: &Path,
) -> Result<Option<(String, FixedOffset)>> {
    let Ok(element) = object.element(tags::TIMEZONE_OFFSET_FROM_UTC) else {
        return Ok(None);
    };
    if !matches!(element.vr(), VR::SH | VR::UN) {
        return Err(DicomError::InvalidAttribute {
            path: path.to_path_buf(),
            attribute: "TimezoneOffsetFromUTC",
            detail: format!(
                "invalid TimezoneOffsetFromUTC VR {:?} (expected SH)",
                element.vr()
            ),
        });
    }
    if element.vr() != VR::UN && element.value().multiplicity() > 1 {
        return Err(DicomError::InvalidAttribute {
            path: path.to_path_buf(),
            attribute: "TimezoneOffsetFromUTC",
            detail: "invalid TimezoneOffsetFromUTC: expected single value (VM=1)".to_string(),
        });
    }
    let raw_untrimmed = if element.vr() == VR::UN {
        let bytes = element
            .to_bytes()
            .map_err(|err| DicomError::InvalidAttribute {
                path: path.to_path_buf(),
                attribute: "TimezoneOffsetFromUTC",
                detail: format!("invalid TimezoneOffsetFromUTC: {err}"),
            })?;
        std::str::from_utf8(bytes.as_ref())
            .map_err(|err| DicomError::InvalidAttribute {
                path: path.to_path_buf(),
                attribute: "TimezoneOffsetFromUTC",
                detail: format!("invalid TimezoneOffsetFromUTC: {err}"),
            })?
            .to_string()
    } else {
        element
            .to_str()
            .map_err(|err| DicomError::InvalidAttribute {
                path: path.to_path_buf(),
                attribute: "TimezoneOffsetFromUTC",
                detail: format!("invalid TimezoneOffsetFromUTC: {err}"),
            })?
            .into_owned()
    };
    // Only trailing DICOM SH space/NUL padding is permitted; leading spaces are prohibited by
    // DICOM PS3.3 §C.12.1.1.8 and must fail validation.
    let raw = raw_untrimmed.trim_end_matches(['\0', ' ']).to_string();
    if raw.is_empty() {
        return Ok(None);
    }
    if raw.contains('\\') {
        return Err(DicomError::InvalidAttribute {
            path: path.to_path_buf(),
            attribute: "TimezoneOffsetFromUTC",
            detail: format!("invalid TimezoneOffsetFromUTC '{raw}': expected single value (VM=1)"),
        });
    }
    let Some(offset) = parse_dicom_timezone_offset(&raw) else {
        return Err(DicomError::InvalidAttribute {
            path: path.to_path_buf(),
            attribute: "TimezoneOffsetFromUTC",
            detail: format!("invalid TimezoneOffsetFromUTC '{raw}'"),
        });
    };
    Ok(Some((raw, offset)))
}

fn resolve_source_timezone_offset<'a>(
    slices: impl IntoIterator<Item = &'a ValidatedSourceSlice>,
) -> Result<Option<(String, FixedOffset)>> {
    let mut expected: Option<Option<(String, FixedOffset)>> = None;
    for slice in slices {
        let current = parse_validated_timezone_offset(&slice.object, &slice.source_path)?;
        match &expected {
            None => expected = Some(current),
            Some(prev) if prev == &current => {}
            Some(prev) => {
                let prev_label = prev.as_ref().map_or(SUMMARY_NONE, |(raw, _)| raw.as_str());
                let current_label = current
                    .as_ref()
                    .map_or(SUMMARY_NONE, |(raw, _)| raw.as_str());
                return Err(DicomError::InvalidAttribute {
                    path: slice.source_path.clone(),
                    attribute: "TimezoneOffsetFromUTC",
                    detail: format!(
                        "matched source slices have conflicting TimezoneOffsetFromUTC ({prev_label} vs {current_label})"
                    ),
                });
            }
        }
    }
    Ok(expected.flatten())
}

fn format_utc_with_offset(instant: DateTime<Utc>, offset: FixedOffset) -> DerivedTimestamp {
    let adjusted = instant.with_timezone(&offset);
    DerivedTimestamp {
        date: adjusted.format("%Y%m%d").to_string(),
        time: adjusted.format("%H%M%S%.6f").to_string(),
    }
}

fn derived_timestamp_from_utc(
    instant: DateTime<Utc>,
    source_offset: Option<FixedOffset>,
) -> DerivedTimestamp {
    let offset = source_offset.unwrap_or_else(|| *instant.with_timezone(&Local).offset());
    format_utc_with_offset(instant, offset)
}

fn resolve_derived_timestamp(
    source_timezone: Option<&(String, FixedOffset)>,
    explicit_timestamp: Option<&DerivedTimestamp>,
) -> (DerivedTimestamp, String) {
    match explicit_timestamp {
        Some(timestamp) => (timestamp.clone(), SUMMARY_TZ_EXPLICIT.to_string()),
        None => {
            let (offset, basis) = match source_timezone {
                Some((raw, offset)) => (Some(*offset), format!("source:{raw}")),
                None => (None, SUMMARY_TZ_LOCAL.to_string()),
            };
            (derived_timestamp_from_utc(Utc::now(), offset), basis)
        }
    }
}

fn apply_validated_timezone_offset(object: &mut InMemDicomObject, validated_tz: Option<&str>) {
    match validated_tz {
        Some(raw) => put_str(object, tags::TIMEZONE_OFFSET_FROM_UTC, VR::SH, raw),
        None => {
            object.remove_element(tags::TIMEZONE_OFFSET_FROM_UTC);
        }
    }
}

fn stamp_derived_timestamp(
    object: &mut InMemDicomObject,
    timestamp: &DerivedTimestamp,
    validated_tz: Option<&str>,
) {
    apply_validated_timezone_offset(object, validated_tz);
    put_str(object, tags::SERIES_DATE, VR::DA, timestamp.date());
    put_str(object, tags::SERIES_TIME, VR::TM, timestamp.time());
    put_str(object, tags::CONTENT_DATE, VR::DA, timestamp.date());
    put_str(object, tags::CONTENT_TIME, VR::TM, timestamp.time());
    put_str(
        object,
        tags::INSTANCE_CREATION_DATE,
        VR::DA,
        timestamp.date(),
    );
    put_str(
        object,
        tags::INSTANCE_CREATION_TIME,
        VR::TM,
        timestamp.time(),
    );
}

fn emit_series_identity_summary(summary: &str) {
    let mut stderr = io::stderr().lock();
    let _ = writeln!(stderr, "{summary}");
}

fn sanitize_single_line_token(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Format a one-line source-to-derived series-identity diagnostic summary for PRIDE logs.
pub fn format_series_identity_summary(
    reference: &InMemDicomObject,
    derived_series_uid: &str,
    derived_timestamp: &DerivedTimestamp,
    tz_basis: &str,
) -> String {
    let read_summary_field = |tag| {
        read_trimmed_str(reference, tag)
            .and_then(|s| sanitize_single_line_token(&s))
            .unwrap_or_else(|| SUMMARY_NONE.to_string())
    };
    let source_series_uid = read_summary_field(tags::SERIES_INSTANCE_UID);
    let series_number = read_summary_field(tags::SERIES_NUMBER);
    let acquisition_number = read_summary_field(tags::ACQUISITION_NUMBER);

    let private_entries = inspect_philips_identity_tags(reference);
    let private_summary = if private_entries.is_empty() {
        SUMMARY_NONE.to_string()
    } else {
        private_entries.join(", ")
    };

    format!(
        "Series identity summary: source_series_uid={source_series_uid} derived_series_uid={derived_series_uid} series_number={series_number} acquisition_number={acquisition_number} derived_datetime={}T{} tz_basis={tz_basis} philips_private=[{private_summary}]",
        derived_timestamp.date(),
        derived_timestamp.time(),
    )
}

struct ValidatedSourceSlice {
    input_index: usize,
    source_path: PathBuf,
    object: InMemDicomObject,
    source_sop_class_uid: String,
    sop_instance_uid: String,
    referenced_frame_number: Option<usize>,
    plane: PlaneGeometry,
    position_lps: [f64; 3],
    projection: f64,
}

fn build_source_image_sequence_item(slice: &ValidatedSourceSlice) -> InMemDicomObject {
    let mut elements = Vec::with_capacity(3);
    elements.push(DataElement::new(
        Tag(0x0008, 0x1150),
        VR::UI,
        slice.source_sop_class_uid.as_str(),
    ));
    elements.push(DataElement::new(
        Tag(0x0008, 0x1155),
        VR::UI,
        slice.sop_instance_uid.as_str(),
    ));
    if let Some(frame_number) = slice.referenced_frame_number {
        elements.push(DataElement::new(
            tags::REFERENCED_FRAME_NUMBER,
            VR::IS,
            frame_number.to_string(),
        ));
    }
    InMemDicomObject::from_element_iter(elements)
}

const STALE_STANDARD_TAGS: &[Tag] = &[
    tags::INSTANCE_CREATOR_UID,
    tags::ECHO_TIME,
    tags::ECHO_NUMBERS,
    tags::IMAGE_COMMENTS,
    tags::PIXEL_PADDING_VALUE,
    tags::PIXEL_PADDING_RANGE_LIMIT,
    tags::PLANAR_CONFIGURATION,
    tags::WINDOW_CENTER,
    tags::WINDOW_WIDTH,
    tags::WINDOW_CENTER_WIDTH_EXPLANATION,
    tags::VOILUT_SEQUENCE,
    tags::MODALITY_LUT_SEQUENCE,
    tags::PRESENTATION_LUT_SHAPE,
    tags::REAL_WORLD_VALUE_MAPPING_SEQUENCE,
    tags::SMALLEST_IMAGE_PIXEL_VALUE,
    tags::LARGEST_IMAGE_PIXEL_VALUE,
    tags::ICON_IMAGE_SEQUENCE,
    tags::LOSSY_IMAGE_COMPRESSION,
    tags::LOSSY_IMAGE_COMPRESSION_RATIO,
    tags::LOSSY_IMAGE_COMPRESSION_METHOD,
    tags::NUMBER_OF_FRAMES,
    tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
    tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
    tags::DIMENSION_ORGANIZATION_SEQUENCE,
    tags::DIMENSION_INDEX_SEQUENCE,
    tags::DIMENSION_ORGANIZATION_TYPE,
    tags::FRAME_INCREMENT_POINTER,
    tags::CONCATENATION_UID,
    tags::IN_CONCATENATION_NUMBER,
    tags::IN_CONCATENATION_TOTAL_NUMBER,
    tags::SOP_INSTANCE_UID_OF_CONCATENATION_SOURCE,
    tags::CONCATENATION_FRAME_OFFSET_NUMBER,
    Tag(0x0008, 0x9205), // PixelPresentation (Enhanced MR only)
    Tag(0x0008, 0x9206), // VolumetricProperties (Enhanced MR only)
    Tag(0x0008, 0x9207), // VolumeBasedCalculationTechnique (Enhanced MR only)
    Tag(0x0008, 0x9208), // ComplexImageComponent (Enhanced MR only)
    Tag(0x0008, 0x9209), // AcquisitionContrast (Enhanced MR only)
    tags::EXTENDED_OFFSET_TABLE,
    tags::EXTENDED_OFFSET_TABLE_LENGTHS,
    tags::ENCAPSULATED_PIXEL_DATA_VALUE_TOTAL_LENGTH,
    tags::FLOAT_PIXEL_DATA,
    tags::DOUBLE_FLOAT_PIXEL_DATA,
    tags::PIXEL_DATA_PROVIDER_URL,
];

fn strip_stale_source_tags(object: &mut InMemDicomObject) {
    for &tag in STALE_STANDARD_TAGS {
        object.remove_element(tag);
    }
    let overlay_tags: Vec<Tag> = object
        .tags()
        .filter(|tag| (0x6000..=0x601E).contains(&tag.0) && tag.0 % 2 == 0)
        .collect();
    for tag in overlay_tags {
        object.remove_element(tag);
    }
}

/// Sampling coverage and series metadata returned by [`write_derived_classic_series_with_report`]
/// and [`write_nifti_grid_classic_series_with_report`].
#[derive(Debug, Clone)]
pub struct DerivedSeriesReport {
    /// Written derived DICOM file paths in slice order.
    pub files: Vec<PathBuf>,
    /// Freshly generated `SeriesInstanceUID` assigned to the derived series.
    pub series_instance_uid: String,
    /// Total source slice pixels evaluated against the output NIfTI volume in physical LPS space.
    pub total_voxels: usize,
    /// Number of source slice pixels whose physical LPS coordinate fell inside the NIfTI volume.
    pub in_bounds_voxels: usize,
    /// Number of valid decoded voxels written (valid finite labels for `LabelMap`; finite values
    /// for `IntensityImage` / `QuantitativeMap`).
    pub valid_voxels: usize,
    /// Number of in-bounds output voxels that were invalid (`NaN`/Inf, negative/non-integer label,
    /// or out-of-range label). Callers enforcing strict integrity fail closed when `> 0`.
    pub invalid_in_bounds_voxels: usize,
    /// Number of valid written voxels with strictly non-zero decoded value (`label > 0` or `val != 0.0`).
    pub nonzero_voxels: usize,
}

impl DerivedSeriesReport {
    /// Fraction of source pixels sampled inside the NIfTI volume (`0.0..=1.0`).
    pub fn in_bounds_fraction(&self) -> f64 {
        if self.total_voxels == 0 {
            0.0
        } else {
            (self.in_bounds_voxels as f64) / (self.total_voxels as f64)
        }
    }
}

/// Write a 3D NIfTI volume as a derived Classic MR series by cloning every validated slice in
/// `reference_slice_paths` and sampling `volume` at each pixel's exact physical LPS coordinate.
///
/// Output files are created exclusively (`create_new`) with non-colliding
/// `S{series_index:02}_IM_{slice:04}.dcm` names so multiple derived series can safely coexist
/// without overwriting earlier outputs.
///
/// # Errors
/// Returns [`DicomError`] if any source slice fails upfront validation, geometry is inconsistent,
/// output files already exist, or writing fails.
pub fn write_derived_classic_series(
    volume: &NiftiVolume,
    reference_slice_paths: &[PathBuf],
    output_dir: &Path,
    series_index: usize,
    mode: &DerivedOutputMode,
) -> Result<Vec<PathBuf>> {
    let report = write_derived_classic_series_with_report(
        volume,
        reference_slice_paths,
        output_dir,
        series_index,
        mode,
    )?;
    Ok(report.files)
}

/// Write a 3D NIfTI volume as a derived Classic MR series and return a [`DerivedSeriesReport`]
/// containing physical sampling coverage, non-zero voxel count, and assigned `SeriesInstanceUID`.
///
/// # Errors
/// Returns [`DicomError`] if any source slice fails upfront validation, geometry is inconsistent,
/// output files already exist, or writing fails.
pub fn write_derived_classic_series_with_report(
    volume: &NiftiVolume,
    reference_slice_paths: &[PathBuf],
    output_dir: &Path,
    series_index: usize,
    mode: &DerivedOutputMode,
) -> Result<DerivedSeriesReport> {
    write_derived_classic_series_with_report_opts(
        volume,
        reference_slice_paths,
        output_dir,
        series_index,
        mode,
        false,
    )
}

/// Write a 3D NIfTI volume as a derived Classic MR series from either a Classic MR slice stack or
/// (when `allow_enhanced_mr` is `true`) a validated single-stack 3D Enhanced MR reference, and
/// return a [`DerivedSeriesReport`].
///
/// # Errors
/// Returns [`DicomError`] if any source slice or Enhanced MR frame fails upfront validation,
/// geometry is inconsistent, output files already exist, or writing fails.
pub fn write_derived_classic_series_with_report_opts(
    volume: &NiftiVolume,
    reference_slice_paths: &[PathBuf],
    output_dir: &Path,
    series_index: usize,
    mode: &DerivedOutputMode,
    allow_enhanced_mr: bool,
) -> Result<DerivedSeriesReport> {
    write_derived_classic_series_with_report_inner(
        volume,
        reference_slice_paths,
        output_dir,
        series_index,
        mode,
        allow_enhanced_mr,
        None,
    )
}

/// Write a 3D NIfTI volume as a derived Classic MR series with an explicit [`DerivedTimestamp`]
/// (interpreted in the source series' `TimezoneOffsetFromUTC` when present, or local time when
/// absent) stamped across every written slice, returning a [`DerivedSeriesReport`].
///
/// # Errors
/// Returns [`DicomError`] if any source slice or Enhanced MR frame fails upfront validation
/// (including `TimezoneOffsetFromUTC` consistency), geometry is inconsistent, output files already
/// exist, or writing fails.
pub fn write_derived_classic_series_with_report_opts_and_timestamp(
    volume: &NiftiVolume,
    reference_slice_paths: &[PathBuf],
    output_dir: &Path,
    series_index: usize,
    mode: &DerivedOutputMode,
    allow_enhanced_mr: bool,
    timestamp: &DerivedTimestamp,
) -> Result<DerivedSeriesReport> {
    write_derived_classic_series_with_report_inner(
        volume,
        reference_slice_paths,
        output_dir,
        series_index,
        mode,
        allow_enhanced_mr,
        Some(timestamp),
    )
}

fn write_derived_classic_series_with_report_inner(
    volume: &NiftiVolume,
    reference_slice_paths: &[PathBuf],
    output_dir: &Path,
    series_index: usize,
    mode: &DerivedOutputMode,
    allow_enhanced_mr: bool,
    explicit_timestamp: Option<&DerivedTimestamp>,
) -> Result<DerivedSeriesReport> {
    if reference_slice_paths.is_empty() {
        return Err(DicomError::InvalidGeometry {
            reason: "reference slice list is empty".to_string(),
        });
    }

    let slices = load_and_validate_stack_with_options(reference_slice_paths, allow_enhanced_mr)?;
    write_derived_classic_series_from_slices(
        volume,
        slices,
        output_dir,
        series_index,
        mode,
        explicit_timestamp,
    )
}

fn write_derived_classic_series_from_slices(
    volume: &NiftiVolume,
    slices: Vec<ValidatedSourceSlice>,
    output_dir: &Path,
    series_index: usize,
    mode: &DerivedOutputMode,
    explicit_timestamp: Option<&DerivedTimestamp>,
) -> Result<DerivedSeriesReport> {
    let source_timezone = resolve_source_timezone_offset(&slices)?;
    let (derived_timestamp, tz_basis) =
        resolve_derived_timestamp(source_timezone.as_ref(), explicit_timestamp);
    let validated_tz = source_timezone.as_ref().map(|(raw, _)| raw.as_str());

    // Sample each slice using its own validated header geometry (`slice.plane`) before creating
    // output_dir or writing anything to disk so derived pixels always agree with their header.
    let mut total_voxels = 0usize;
    let mut in_bounds_voxels = 0usize;
    let mut valid_voxels = 0usize;
    let mut invalid_in_bounds_voxels = 0usize;
    let mut nonzero_voxels = 0usize;
    let (pixel_slices, slope, intercept, rescale_type, rwvm, window, has_padding) = match mode {
        DerivedOutputMode::LabelMap { .. } => {
            let mut max_label = 0_u16;
            let mut sampled = Vec::with_capacity(slices.len());
            for slice in &slices {
                let mut buf = Vec::with_capacity(slice.plane.rows * slice.plane.columns);
                for row in 0..slice.plane.rows {
                    for col in 0..slice.plane.columns {
                        total_voxels += 1;
                        let lps = slice.plane.pixel_position_lps(slice.position_lps, row, col);
                        let label = match volume.sample_nearest_lps(lps) {
                            Some(raw) => {
                                in_bounds_voxels += 1;
                                match decode_valid_label_sample(raw) {
                                    Some(lbl) => {
                                        valid_voxels += 1;
                                        if lbl > 0 {
                                            nonzero_voxels += 1;
                                        }
                                        lbl
                                    }
                                    None => {
                                        invalid_in_bounds_voxels += 1;
                                        0
                                    }
                                }
                            }
                            None => 0,
                        };
                        max_label = max_label.max(label);
                        buf.push(label);
                    }
                }
                sampled.push(buf);
            }
            let win = label_window(max_label);
            (sampled, 1.0, 0.0, "US".to_string(), None, Some(win), false)
        }
        DerivedOutputMode::IntensityImage { .. } => {
            let mut raw_slices: Vec<Vec<Option<f32>>> = Vec::with_capacity(slices.len());
            let mut finite_vals = Vec::new();
            for slice in &slices {
                let mut buf = Vec::with_capacity(slice.plane.rows * slice.plane.columns);
                for row in 0..slice.plane.rows {
                    for col in 0..slice.plane.columns {
                        total_voxels += 1;
                        let lps = slice.plane.pixel_position_lps(slice.position_lps, row, col);
                        let in_grid = volume.sample_nearest_lps(lps);
                        if in_grid.is_some() {
                            in_bounds_voxels += 1;
                        }
                        let val = volume.sample_trilinear_lps(lps);
                        match val {
                            Some(v) if v.is_finite() => {
                                valid_voxels += 1;
                                if v != 0.0 {
                                    nonzero_voxels += 1;
                                }
                                finite_vals.push(v);
                                buf.push(Some(v));
                            }
                            _ => {
                                if in_grid.is_some() {
                                    invalid_in_bounds_voxels += 1;
                                }
                                buf.push(None);
                            }
                        }
                    }
                }
                raw_slices.push(buf);
            }
            let rescale = QuantitativeRescale::dynamic_from_finite(finite_vals.iter().copied())?;
            let encoded = raw_slices
                .into_iter()
                .map(|row_vals| {
                    row_vals
                        .into_iter()
                        .map(|v| rescale.encode(v))
                        .collect::<Result<Vec<u16>>>()
                })
                .collect::<Result<Vec<Vec<u16>>>>()?;
            let win = intensity_window_from_finite(&finite_vals);
            (
                encoded,
                rescale.slope,
                rescale.intercept,
                "US".to_string(),
                None,
                Some(win),
                true,
            )
        }
        DerivedOutputMode::QuantitativeMap {
            rescale_type,
            lut_label,
            lut_explanation,
            ucum_code,
            ucum_meaning,
            fixed_rescale,
            window,
            ..
        } => {
            let mut raw_slices: Vec<Vec<Option<f32>>> = Vec::with_capacity(slices.len());
            for slice in &slices {
                let mut buf = Vec::with_capacity(slice.plane.rows * slice.plane.columns);
                for row in 0..slice.plane.rows {
                    for col in 0..slice.plane.columns {
                        total_voxels += 1;
                        let lps = slice.plane.pixel_position_lps(slice.position_lps, row, col);
                        let in_grid = volume.sample_nearest_lps(lps);
                        if let Some(raw) = in_grid {
                            in_bounds_voxels += 1;
                            if raw.is_infinite() {
                                invalid_in_bounds_voxels += 1;
                                buf.push(None);
                                continue;
                            }
                        }
                        let val = volume.sample_trilinear_lps(lps);
                        if let Some(v) = val.filter(|v| v.is_finite()) {
                            valid_voxels += 1;
                            if v != 0.0 {
                                nonzero_voxels += 1;
                            }
                            buf.push(Some(v));
                        } else {
                            buf.push(None);
                        }
                    }
                }
                raw_slices.push(buf);
            }

            let rescale = match fixed_rescale {
                Some((s, i)) => QuantitativeRescale::fixed(*s, *i)?,
                None => QuantitativeRescale::dynamic_from_finite(
                    raw_slices.iter().flatten().copied().flatten(),
                )?,
            };
            let encoded = raw_slices
                .into_iter()
                .map(|row_vals| {
                    row_vals
                        .into_iter()
                        .map(|v| rescale.encode(v))
                        .collect::<Result<Vec<u16>>>()
                })
                .collect::<Result<Vec<Vec<u16>>>>()?;
            let rwvm = rescale.build_rwvm_item(lut_label, lut_explanation, ucum_code, ucum_meaning);
            (
                encoded,
                rescale.slope,
                rescale.intercept,
                rescale_type.clone(),
                Some(rwvm),
                window.clone(),
                true,
            )
        }
        DerivedOutputMode::BurnedInReport { .. } => {
            return Err(DicomError::InvalidGeometry {
                reason: "DerivedOutputMode::BurnedInReport must be written via write_burned_in_classic_report".to_string(),
            });
        }
    };

    // Validate Philips private f32 scaling representability before creating output_dir or writing
    // any files so extreme dynamic ranges like [-f32::MAX, f32::MAX] never emit infinite FL tags.
    if slices.iter().any(|s| {
        find_private_creator_block(&s.object, PHILIPS_MR_GROUP, PHILIPS_MR_IMAGING_DD_001).is_some()
    }) {
        let philips_scale = (1.0 / slope) as f32;
        let philips_intercept = intercept as f32;
        if !philips_scale.is_finite() || philips_scale <= 0.0 || !philips_intercept.is_finite() {
            return Err(DicomError::Scaling {
                reason: format!(
                    "rescale (slope={slope}, intercept={intercept}) cannot be represented as finite f32 Philips private scaling"
                ),
            });
        }
    }

    fs::create_dir_all(output_dir).map_err(|source| DicomError::Io {
        action: "creating derived DICOM directory",
        path: output_dir.to_path_buf(),
        source,
    })?;

    let new_series_uid = new_uid();
    let identity_summary = format_series_identity_summary(
        &slices[0].object,
        &new_series_uid,
        &derived_timestamp,
        &tz_basis,
    );
    let total_slices = slices.len();
    let mut created_files: Vec<PathBuf> = Vec::with_capacity(total_slices);

    let write_result: Result<()> = (|| {
        for (idx, (slice, pixels)) in slices.into_iter().zip(pixel_slices).enumerate() {
            let source_item = build_source_image_sequence_item(&slice);
            let mut object = slice.object;
            strip_stale_source_tags(&mut object);

            let new_sop_uid = new_uid();
            let (series_description, image_type, derivation_description, label_comment) = match mode
            {
                DerivedOutputMode::LabelMap {
                    series_description,
                    image_type,
                    derivation_description,
                    emit_voxel_count_comment,
                } => (
                    series_description,
                    image_type,
                    derivation_description,
                    emit_voxel_count_comment
                        .then(|| format_label_map_voxel_count_comment(nonzero_voxels)),
                ),
                DerivedOutputMode::IntensityImage {
                    series_description,
                    image_type,
                    derivation_description,
                }
                | DerivedOutputMode::QuantitativeMap {
                    series_description,
                    image_type,
                    derivation_description,
                    ..
                }
                | DerivedOutputMode::BurnedInReport {
                    series_description,
                    image_type,
                    derivation_description,
                } => (series_description, image_type, derivation_description, None),
            };

            put_str(
                &mut object,
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            );
            put_str(&mut object, tags::SOP_INSTANCE_UID, VR::UI, &new_sop_uid);
            put_str(
                &mut object,
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                &new_series_uid,
            );
            put_str(&mut object, tags::IMAGE_TYPE, VR::CS, image_type);
            stamp_derived_timestamp(&mut object, &derived_timestamp, validated_tz);
            put_str(
                &mut object,
                tags::SERIES_DESCRIPTION,
                VR::LO,
                series_description,
            );
            put_str(
                &mut object,
                tags::DERIVATION_DESCRIPTION,
                VR::ST,
                derivation_description,
            );
            if let Some(comment) = label_comment {
                put_str(&mut object, tags::IMAGE_COMMENTS, VR::LT, comment);
            }
            put_str(
                &mut object,
                tags::INSTANCE_NUMBER,
                VR::IS,
                (idx + 1).to_string(),
            );
            put_str(
                &mut object,
                tags::SLICE_LOCATION,
                VR::DS,
                format_ds(slice.projection),
            );
            put_str(&mut object, tags::ECHO_TIME, VR::DS, "");
            ensure_classic_mr_required_tags(&mut object);

            object.put_element(DataElement::new(
                tags::SOURCE_IMAGE_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![source_item]),
            ));

            if let Some(ref rwvm_item) = rwvm {
                object.put_element(DataElement::new(
                    tags::REAL_WORLD_VALUE_MAPPING_SEQUENCE,
                    VR::SQ,
                    DataSetSequence::from(vec![rwvm_item.clone()]),
                ));
            }
            if has_padding {
                put_u16(&mut object, tags::PIXEL_PADDING_VALUE, 0);
            }

            put_u16(&mut object, tags::BITS_ALLOCATED, 16);
            put_u16(&mut object, tags::BITS_STORED, 16);
            put_u16(&mut object, tags::HIGH_BIT, 15);
            put_u16(&mut object, tags::PIXEL_REPRESENTATION, 0);
            put_u16(&mut object, tags::SAMPLES_PER_PIXEL, 1);
            put_str(
                &mut object,
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            );
            put_str(&mut object, tags::RESCALE_SLOPE, VR::DS, format_ds(slope));
            put_str(
                &mut object,
                tags::RESCALE_INTERCEPT,
                VR::DS,
                format_ds(intercept),
            );
            put_str(&mut object, tags::RESCALE_TYPE, VR::LO, &rescale_type);

            if let Some((ref wc, ref ww)) = window {
                put_str(&mut object, tags::WINDOW_CENTER, VR::DS, wc);
                put_str(&mut object, tags::WINDOW_WIDTH, VR::DS, ww);
            }

            let win_pair = window.as_ref().map(|(c, w)| (c.as_str(), w.as_str()));
            update_philips_derived_metadata(
                &mut object,
                idx + 1,
                total_slices,
                slope,
                intercept,
                win_pair,
            )?;

            object.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(pixels.into()),
            ));

            let file = object
                .with_meta(
                    FileMetaTableBuilder::new()
                        .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                        .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                        .media_storage_sop_instance_uid(&new_sop_uid),
                )
                .map_err(|err| DicomError::DicomWrite {
                    path: output_dir.to_path_buf(),
                    detail: err.to_string(),
                })?;

            let out_path = output_dir.join(derived_filename(series_index, idx + 1));
            let out_file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&out_path)
                .map_err(|err| {
                    if err.kind() == io::ErrorKind::AlreadyExists {
                        DicomError::OutputNotEmpty {
                            path: out_path.clone(),
                        }
                    } else {
                        DicomError::Io {
                            action: "creating derived DICOM file",
                            path: out_path.clone(),
                            source: err,
                        }
                    }
                })?;
            // Record ownership immediately after create_new succeeds so any subsequent error
            // rolls back only files created by this call.
            created_files.push(out_path.clone());
            file.write_all(BufWriter::new(out_file))
                .map_err(|err| DicomError::DicomWrite {
                    path: out_path,
                    detail: err.to_string(),
                })?;
        }
        Ok(())
    })();

    if let Err(err) = write_result {
        for owned in &created_files {
            let _ = fs::remove_file(owned);
        }
        return Err(err);
    }

    emit_series_identity_summary(&identity_summary);

    Ok(DerivedSeriesReport {
        files: created_files,
        series_instance_uid: new_series_uid,
        total_voxels,
        in_bounds_voxels,
        valid_voxels,
        invalid_in_bounds_voxels,
        nonzero_voxels,
    })
}

/// Reuse a clean source DICOM `DS` string when a matched source slice already carries the same
/// physical spacing (within `1e-4 mm`), avoiding float32 NIfTI affine rounding noise such as
/// `1.09999994200553` for a `1.1` mm source.
pub fn source_ds_if_close(object: &InMemDicomObject, tag: Tag, expected: &[f64]) -> Option<String> {
    let raw = object.element(tag).ok()?.to_str().ok()?;
    let parts: Vec<&str> = raw
        .trim_end_matches(['\0', ' '])
        .split('\\')
        .map(str::trim)
        .collect();
    if parts.len() != expected.len() {
        return None;
    }
    for (part, &target) in parts.iter().zip(expected.iter()) {
        if part.is_empty() || part.len() > 16 {
            return None;
        }
        let parsed: f64 = part.parse().ok()?;
        if !parsed.is_finite()
            || parsed <= 0.0
            || (parsed - target).abs() > SOURCE_SPACING_REUSE_TOLERANCE_MM
        {
            return None;
        }
    }
    Some(parts.join("\\"))
}

/// Write a 3D NIfTI volume directly on its own orthogonal physical LPS voxel grid (without
/// resampling back onto the source stack), cloning matched source slices per plane when they
/// coincide within `0.05 mm`.
///
/// Useful for apps that produce cropped or axial-working-grid NIfTI maps (for example, oblique
/// QSMxT Chimaps):
/// - Preserves exact LPS physical coordinates via `diag(-1, -1, +1)`.
/// - Reuses clean source `PixelSpacing` / `SliceThickness` / `SpacingBetweenSlices` DS strings on
///   matched slices when within `1e-4 mm`.
/// - Emits `SourceImageSequence` only on planes coinciding with a validated source slice, and
///   mints a fresh `FrameOfReferenceUID` when no output slice coincides with the source stack.
///
/// # Errors
/// Returns [`DicomError`] if the source stack is invalid, the NIfTI grid is non-orthogonal or has
/// invalid dimensions, output files already exist, or writing fails.
pub fn write_nifti_grid_classic_series(
    volume: &NiftiVolume,
    reference_slice_paths: &[PathBuf],
    output_dir: &Path,
    series_index: usize,
    mode: &DerivedOutputMode,
) -> Result<Vec<PathBuf>> {
    let report = write_nifti_grid_classic_series_with_report(
        volume,
        reference_slice_paths,
        output_dir,
        series_index,
        mode,
    )?;
    Ok(report.files)
}

/// Write a 3D NIfTI volume directly on its own orthogonal physical LPS voxel grid and return a
/// [`DerivedSeriesReport`] whose `in_bounds_voxels` / `total_voxels` measure physical coverage of
/// the **source** reference stack against `volume` (so displaced outputs fail closed cleanly).
///
/// Preserves the source `FrameOfReferenceUID` only when at least one output plane directly matches
/// a source plane. Callers that have independently verified the NIfTI resampling transform against
/// the converter input (e.g., SynthSR 1 mm super-resolution, which may preserve a `dcm2niix`
/// row-order flip while maintaining exact patient coordinates) should use
/// [`write_nifti_grid_classic_series_aligned`].
///
/// # Errors
/// Returns [`DicomError`] if the source stack is invalid, the NIfTI grid is non-orthogonal or has
/// invalid dimensions, output files already exist, or writing fails.
pub fn write_nifti_grid_classic_series_with_report(
    volume: &NiftiVolume,
    reference_slice_paths: &[PathBuf],
    output_dir: &Path,
    series_index: usize,
    mode: &DerivedOutputMode,
) -> Result<DerivedSeriesReport> {
    write_nifti_grid_classic_series_aligned(
        volume,
        reference_slice_paths,
        output_dir,
        series_index,
        mode,
        false,
    )
}

/// Write a 3D NIfTI volume directly on its own orthogonal physical LPS voxel grid, optionally
/// retaining the source `FrameOfReferenceUID` when `preserve_source_for_if_overlapping` is `true`
/// (only after the caller has validated the NIfTI output grid against the converter input) and
/// physical source-stack coverage is `>= 50%`.
///
/// # Errors
/// Returns [`DicomError`] if the source stack is invalid, the NIfTI grid is non-orthogonal or has
/// invalid dimensions, output files already exist, or writing fails.
pub fn write_nifti_grid_classic_series_aligned(
    volume: &NiftiVolume,
    reference_slice_paths: &[PathBuf],
    output_dir: &Path,
    series_index: usize,
    mode: &DerivedOutputMode,
    preserve_source_for_if_overlapping: bool,
) -> Result<DerivedSeriesReport> {
    write_nifti_grid_classic_series_aligned_opts(
        volume,
        reference_slice_paths,
        output_dir,
        series_index,
        mode,
        preserve_source_for_if_overlapping,
        false,
    )
}

/// Write a 3D NIfTI volume directly on its own orthogonal physical LPS voxel grid from either a
/// Classic MR slice stack or (when `allow_enhanced_mr` is `true`) a validated single-stack 3D
/// Enhanced MR reference.
///
/// # Errors
/// Returns [`DicomError`] if the source stack is invalid, the NIfTI grid is non-orthogonal or has
/// invalid dimensions, output files already exist, or writing fails.
pub fn write_nifti_grid_classic_series_aligned_opts(
    volume: &NiftiVolume,
    reference_slice_paths: &[PathBuf],
    output_dir: &Path,
    series_index: usize,
    mode: &DerivedOutputMode,
    preserve_source_for_if_overlapping: bool,
    allow_enhanced_mr: bool,
) -> Result<DerivedSeriesReport> {
    write_nifti_grid_classic_series_aligned_inner(
        volume,
        reference_slice_paths,
        output_dir,
        series_index,
        mode,
        preserve_source_for_if_overlapping,
        allow_enhanced_mr,
        None,
    )
}

/// Write a 3D NIfTI volume directly on its own orthogonal physical LPS voxel grid with an explicit
/// [`DerivedTimestamp`] (interpreted in the source series' `TimezoneOffsetFromUTC` when present,
/// or local time when absent) stamped across every written slice.
///
/// # Errors
/// Returns [`DicomError`] if the source stack fails validation (including `TimezoneOffsetFromUTC`
/// consistency across cloned templates), the NIfTI grid is non-orthogonal or has invalid
/// dimensions, output files already exist, or writing fails.
#[allow(clippy::too_many_arguments)]
pub fn write_nifti_grid_classic_series_aligned_opts_and_timestamp(
    volume: &NiftiVolume,
    reference_slice_paths: &[PathBuf],
    output_dir: &Path,
    series_index: usize,
    mode: &DerivedOutputMode,
    preserve_source_for_if_overlapping: bool,
    allow_enhanced_mr: bool,
    timestamp: &DerivedTimestamp,
) -> Result<DerivedSeriesReport> {
    write_nifti_grid_classic_series_aligned_inner(
        volume,
        reference_slice_paths,
        output_dir,
        series_index,
        mode,
        preserve_source_for_if_overlapping,
        allow_enhanced_mr,
        Some(timestamp),
    )
}

#[allow(clippy::too_many_arguments)]
fn write_nifti_grid_classic_series_aligned_inner(
    volume: &NiftiVolume,
    reference_slice_paths: &[PathBuf],
    output_dir: &Path,
    series_index: usize,
    mode: &DerivedOutputMode,
    preserve_source_for_if_overlapping: bool,
    allow_enhanced_mr: bool,
    explicit_timestamp: Option<&DerivedTimestamp>,
) -> Result<DerivedSeriesReport> {
    if reference_slice_paths.is_empty() {
        return Err(DicomError::InvalidGeometry {
            reason: "reference slice list is empty".to_string(),
        });
    }
    let slices = load_and_validate_stack_with_options(reference_slice_paths, allow_enhanced_mr)?;
    let (nx, ny, nz) = volume.shape();
    if nx == 0 || ny == 0 || nz == 0 {
        return Err(DicomError::InvalidGeometry {
            reason: format!("NIfTI volume has empty dimension ({nx}, {ny}, {nz})"),
        });
    }

    let affine = volume.affine_ras_mm();
    let ras_to_lps = |v: [f64; 3]| [-v[0], -v[1], v[2]];
    let col_step = ras_to_lps([affine[0][0], affine[1][0], affine[2][0]]);
    let row_step = ras_to_lps([affine[0][1], affine[1][1], affine[2][1]]);
    let slice_step = ras_to_lps([affine[0][2], affine[1][2], affine[2][2]]);
    let origin_lps = ras_to_lps([affine[0][3], affine[1][3], affine[2][3]]);

    let col_spacing = norm(col_step);
    let row_spacing = norm(row_step);
    let slice_spacing = norm(slice_step);
    if ![col_spacing, row_spacing, slice_spacing]
        .iter()
        .all(|s| s.is_finite() && *s > 0.0)
    {
        return Err(DicomError::InvalidGeometry {
            reason: "NIfTI affine has non-positive voxel spacing".to_string(),
        });
    }
    if dot(col_step, row_step).abs() > col_spacing * row_spacing * ORTHOGONALITY_TOLERANCE
        || dot(col_step, slice_step).abs() > col_spacing * slice_spacing * ORTHOGONALITY_TOLERANCE
        || dot(row_step, slice_step).abs() > row_spacing * slice_spacing * ORTHOGONALITY_TOLERANCE
    {
        return Err(DicomError::InvalidGeometry {
            reason: "NIfTI affine axes are not orthogonal; resample onto the source stack instead"
                .to_string(),
        });
    }

    let row_dir = [
        col_step[0] / col_spacing,
        col_step[1] / col_spacing,
        col_step[2] / col_spacing,
    ];
    let col_dir = [
        row_step[0] / row_spacing,
        row_step[1] / row_spacing,
        row_step[2] / row_spacing,
    ];
    let slice_normal = cross(row_dir, col_dir);

    let rows_u16 = u16::try_from(ny).map_err(|_| DicomError::InvalidGeometry {
        reason: format!("NIfTI row count {ny} exceeds DICOM u16 limit"),
    })?;
    let cols_u16 = u16::try_from(nx).map_err(|_| DicomError::InvalidGeometry {
        reason: format!("NIfTI column count {nx} exceeds DICOM u16 limit"),
    })?;

    let mut matched_source: Vec<Option<usize>> = Vec::with_capacity(nz);
    for k in 0..nz {
        let ipp = [
            origin_lps[0] + k as f64 * slice_step[0],
            origin_lps[1] + k as f64 * slice_step[1],
            origin_lps[2] + k as f64 * slice_step[2],
        ];
        let found = slices.iter().position(|src| {
            src.plane.rows == ny
                && src.plane.columns == nx
                && dot(src.plane.row_direction, row_dir) >= PLANE_COSINE_MIN
                && dot(src.plane.column_direction, col_dir) >= PLANE_COSINE_MIN
                && (src.plane.row_spacing_mm - row_spacing).abs() <= PIXEL_SPACING_TOLERANCE_MM
                && (src.plane.column_spacing_mm - col_spacing).abs() <= PIXEL_SPACING_TOLERANCE_MM
                && norm([
                    src.position_lps[0] - ipp[0],
                    src.position_lps[1] - ipp[1],
                    src.position_lps[2] - ipp[2],
                ]) <= PLANE_COINCIDENCE_TOLERANCE_MM
        });
        matched_source.push(found);
    }
    // Validate TimezoneOffsetFromUTC across only the actual template slices that will be cloned
    // into the derived series (including slice 0 only when an unmatched plane falls back to it),
    // before encoding or creating output_dir.
    let used_template_indices: BTreeSet<usize> = matched_source
        .iter()
        .map(|matched_idx| matched_idx.unwrap_or(0))
        .collect();
    let source_timezone =
        resolve_source_timezone_offset(used_template_indices.iter().map(|&idx| &slices[idx]))?;
    let (derived_timestamp, tz_basis) =
        resolve_derived_timestamp(source_timezone.as_ref(), explicit_timestamp);
    let validated_tz = source_timezone.as_ref().map(|(raw, _)| raw.as_str());
    let summary_ref_idx = matched_source.first().copied().flatten().unwrap_or(0);

    // Measure physical coverage of the SOURCE slice pixel centers against `volume` in LPS space so
    // a displaced NIfTI output cannot report a vacuous 100% self-coverage.
    let mut total_voxels = 0usize;
    let mut in_bounds_voxels = 0usize;
    for slice in &slices {
        for row in 0..slice.plane.rows {
            for col in 0..slice.plane.columns {
                total_voxels += 1;
                let lps = slice.plane.pixel_position_lps(slice.position_lps, row, col);
                if volume.sample_nearest_lps(lps).is_some() {
                    in_bounds_voxels += 1;
                }
            }
        }
    }
    let source_overlap_fraction = if total_voxels == 0 {
        0.0
    } else {
        (in_bounds_voxels as f64) / (total_voxels as f64)
    };

    let any_plane_matched = matched_source.iter().any(Option::is_some);
    let all_planes_matched = nz == slices.len() && matched_source.iter().all(Option::is_some);
    // Preserve source FrameOfReferenceUID when planes match directly OR when the caller explicitly
    // verified the NIfTI resampling transform against the converter input AND source coverage is
    // >= 50%. Never guess alignment from voxel handedness (which legitimately differs when
    // dcm2niix flips row order while preserving patient coordinates).
    let preserve_source_for =
        any_plane_matched || (preserve_source_for_if_overlapping && source_overlap_fraction >= 0.5);
    let derived_frame_uid = if preserve_source_for {
        read_trimmed_str(&slices[0].object, tags::FRAME_OF_REFERENCE_UID).unwrap_or_else(new_uid)
    } else {
        new_uid()
    };

    // Encode pixels directly from NIfTI voxels `(x = col, y = row, z = slice)`.
    let mut valid_voxels = 0usize;
    let mut invalid_in_bounds_voxels = 0usize;
    let mut nonzero_voxels = 0usize;
    let (pixel_slices, slope, intercept, rescale_type, rwvm, window, has_padding) = match mode {
        DerivedOutputMode::LabelMap { .. } => {
            let mut max_label = 0_u16;
            let mut encoded = Vec::with_capacity(nz);
            for k in 0..nz {
                let mut buf = Vec::with_capacity(nx * ny);
                for r in 0..ny {
                    for c in 0..nx {
                        let v = volume.voxel(c, r, k);
                        let code = match decode_valid_label_sample(v) {
                            Some(lbl) => {
                                valid_voxels += 1;
                                if lbl > 0 {
                                    nonzero_voxels += 1;
                                }
                                lbl
                            }
                            None => {
                                invalid_in_bounds_voxels += 1;
                                0
                            }
                        };
                        max_label = max_label.max(code);
                        buf.push(code);
                    }
                }
                encoded.push(buf);
            }
            let (wc, ww) = label_window(max_label);
            (
                encoded,
                1.0,
                0.0,
                "US".to_string(),
                None,
                Some((wc, ww)),
                false,
            )
        }
        DerivedOutputMode::IntensityImage { .. } => {
            let mut finite = Vec::with_capacity(nx * ny * nz);
            for k in 0..nz {
                for r in 0..ny {
                    for c in 0..nx {
                        let v = volume.voxel(c, r, k);
                        if v.is_finite() {
                            valid_voxels += 1;
                            if v != 0.0 {
                                nonzero_voxels += 1;
                            }
                            finite.push(v);
                        } else {
                            invalid_in_bounds_voxels += 1;
                        }
                    }
                }
            }
            let scale = QuantitativeRescale::dynamic_from_finite(finite.iter().copied())?;
            let mut encoded = Vec::with_capacity(nz);
            for k in 0..nz {
                let mut buf = Vec::with_capacity(nx * ny);
                for r in 0..ny {
                    for c in 0..nx {
                        let v = volume.voxel(c, r, k);
                        buf.push(scale.encode(v.is_finite().then_some(v))?);
                    }
                }
                encoded.push(buf);
            }
            let win = intensity_window_from_finite(&finite);
            (
                encoded,
                scale.slope,
                scale.intercept,
                "US".to_string(),
                None,
                Some(win),
                true,
            )
        }
        DerivedOutputMode::QuantitativeMap {
            rescale_type,
            lut_label,
            lut_explanation,
            ucum_code,
            ucum_meaning,
            fixed_rescale,
            window,
            ..
        } => {
            let scale = match fixed_rescale {
                Some((s, i)) => QuantitativeRescale::fixed(*s, *i)?,
                None => {
                    let mut finite = Vec::with_capacity(nx * ny * nz);
                    for k in 0..nz {
                        for r in 0..ny {
                            for c in 0..nx {
                                let v = volume.voxel(c, r, k);
                                if v.is_finite() {
                                    finite.push(v);
                                }
                            }
                        }
                    }
                    QuantitativeRescale::dynamic_from_finite(finite)?
                }
            };
            let mut encoded = Vec::with_capacity(nz);
            for k in 0..nz {
                let mut buf = Vec::with_capacity(nx * ny);
                for r in 0..ny {
                    for c in 0..nx {
                        let v = volume.voxel(c, r, k);
                        if v.is_finite() {
                            valid_voxels += 1;
                            if v != 0.0 {
                                nonzero_voxels += 1;
                            }
                        } else {
                            invalid_in_bounds_voxels += 1;
                        }
                        let opt = v.is_finite().then_some(v);
                        buf.push(scale.encode(opt)?);
                    }
                }
                encoded.push(buf);
            }
            let rwvm_item =
                scale.build_rwvm_item(lut_label, lut_explanation, ucum_code, ucum_meaning);
            (
                encoded,
                scale.slope,
                scale.intercept,
                rescale_type.clone(),
                Some(rwvm_item),
                window.clone(),
                true,
            )
        }
        DerivedOutputMode::BurnedInReport { .. } => {
            return Err(DicomError::InvalidGeometry {
                reason: "DerivedOutputMode::BurnedInReport must be written via write_burned_in_classic_report".to_string(),
            });
        }
    };

    if slices.iter().any(|s| {
        find_private_creator_block(&s.object, PHILIPS_MR_GROUP, PHILIPS_MR_IMAGING_DD_001).is_some()
    }) {
        let philips_scale = (1.0 / slope) as f32;
        let philips_intercept = intercept as f32;
        if !philips_scale.is_finite() || philips_scale <= 0.0 || !philips_intercept.is_finite() {
            return Err(DicomError::Scaling {
                reason: format!(
                    "rescale (slope={slope}, intercept={intercept}) cannot be represented as finite f32 Philips private scaling"
                ),
            });
        }
    }

    fs::create_dir_all(output_dir).map_err(|source| DicomError::Io {
        action: "creating derived DICOM directory",
        path: output_dir.to_path_buf(),
        source,
    })?;
    let new_series_uid = new_uid();
    let identity_summary = format_series_identity_summary(
        &slices[summary_ref_idx].object,
        &new_series_uid,
        &derived_timestamp,
        &tz_basis,
    );
    let mut created_files = Vec::with_capacity(nz);

    let write_result: Result<()> = (|| {
        for (k, pixels) in pixel_slices.into_iter().enumerate() {
            let matched_idx = matched_source[k];
            let template = &slices[matched_idx.unwrap_or(0)];
            let mut object = template.object.clone();
            strip_stale_source_tags(&mut object);

            let new_sop_uid = new_uid();
            let (series_description, image_type, derivation_description, label_comment) = match mode
            {
                DerivedOutputMode::LabelMap {
                    series_description,
                    image_type,
                    derivation_description,
                    emit_voxel_count_comment,
                } => (
                    series_description,
                    image_type,
                    derivation_description,
                    emit_voxel_count_comment
                        .then(|| format_label_map_voxel_count_comment(nonzero_voxels)),
                ),
                DerivedOutputMode::IntensityImage {
                    series_description,
                    image_type,
                    derivation_description,
                }
                | DerivedOutputMode::QuantitativeMap {
                    series_description,
                    image_type,
                    derivation_description,
                    ..
                }
                | DerivedOutputMode::BurnedInReport {
                    series_description,
                    image_type,
                    derivation_description,
                } => (series_description, image_type, derivation_description, None),
            };

            let ipp = [
                origin_lps[0] + k as f64 * slice_step[0],
                origin_lps[1] + k as f64 * slice_step[1],
                origin_lps[2] + k as f64 * slice_step[2],
            ];
            let slice_location = dot(ipp, slice_normal);

            let pixel_spacing_ds = matched_idx
                .and_then(|_| {
                    source_ds_if_close(&object, tags::PIXEL_SPACING, &[row_spacing, col_spacing])
                })
                .unwrap_or_else(|| {
                    format!("{}\\{}", format_ds(row_spacing), format_ds(col_spacing))
                });
            let slice_thickness_ds = matched_idx
                .and_then(|_| source_ds_if_close(&object, tags::SLICE_THICKNESS, &[slice_spacing]))
                .unwrap_or_else(|| format_ds(slice_spacing));
            let spacing_between_slices_ds = matched_idx
                .and_then(|_| {
                    source_ds_if_close(&object, tags::SPACING_BETWEEN_SLICES, &[slice_spacing])
                })
                .unwrap_or_else(|| format_ds(slice_spacing));

            put_str(
                &mut object,
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            );
            put_str(&mut object, tags::SOP_INSTANCE_UID, VR::UI, &new_sop_uid);
            put_str(
                &mut object,
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                &new_series_uid,
            );
            put_str(
                &mut object,
                tags::FRAME_OF_REFERENCE_UID,
                VR::UI,
                &derived_frame_uid,
            );
            put_str(&mut object, tags::IMAGE_TYPE, VR::CS, image_type);
            stamp_derived_timestamp(&mut object, &derived_timestamp, validated_tz);
            put_str(
                &mut object,
                tags::SERIES_DESCRIPTION,
                VR::LO,
                series_description,
            );
            put_str(
                &mut object,
                tags::DERIVATION_DESCRIPTION,
                VR::ST,
                derivation_description,
            );
            if let Some(comment) = label_comment {
                put_str(&mut object, tags::IMAGE_COMMENTS, VR::LT, comment);
            }
            put_str(
                &mut object,
                tags::INSTANCE_NUMBER,
                VR::IS,
                (k + 1).to_string(),
            );
            put_str(
                &mut object,
                tags::IMAGE_POSITION_PATIENT,
                VR::DS,
                ipp.iter()
                    .map(|v| format_ds(*v))
                    .collect::<Vec<_>>()
                    .join("\\"),
            );
            put_str(
                &mut object,
                tags::IMAGE_ORIENTATION_PATIENT,
                VR::DS,
                [
                    row_dir[0], row_dir[1], row_dir[2], col_dir[0], col_dir[1], col_dir[2],
                ]
                .iter()
                .map(|v| format_ds(*v))
                .collect::<Vec<_>>()
                .join("\\"),
            );
            put_str(
                &mut object,
                tags::SLICE_LOCATION,
                VR::DS,
                format_ds(slice_location),
            );
            put_str(&mut object, tags::PIXEL_SPACING, VR::DS, pixel_spacing_ds);
            put_str(
                &mut object,
                tags::SLICE_THICKNESS,
                VR::DS,
                slice_thickness_ds,
            );
            put_str(
                &mut object,
                tags::SPACING_BETWEEN_SLICES,
                VR::DS,
                spacing_between_slices_ds,
            );
            put_str(&mut object, tags::ECHO_TIME, VR::DS, "");
            if !all_planes_matched {
                // Regridded output slice count/orientation no longer matches the source stack;
                // drop stale source ImagesInAcquisition (0020,1002) and Philips private Slice
                // Orientation (2001,xx0B) across the whole series so they cannot contradict the
                // rewritten IOP/count or vary inconsistently between slices.
                object.remove_element(tags::IMAGES_IN_ACQUISITION);
                if let Some(imaging_block) = find_private_creator_block(
                    &object,
                    PHILIPS_IMAGING_GROUP,
                    PHILIPS_IMAGING_DD_001,
                ) {
                    object.remove_element(private_tag(
                        PHILIPS_IMAGING_GROUP,
                        imaging_block,
                        PHILIPS_IMAGING_SLICE_ORIENTATION,
                    ));
                }
            }
            if matches!(mode, DerivedOutputMode::IntensityImage { .. })
                && image_type
                    .split('\\')
                    .any(|part| part.eq_ignore_ascii_case("SYNTHETIC"))
            {
                // Synthetic contrast (e.g. SynthSR synthetic T1w): do not carry over misleading
                // source acquisition parameters (FLAIR/TSE/EPI TR, TI, flip angle, sequence name).
                put_str(&mut object, tags::SCANNING_SEQUENCE, VR::CS, "RM");
                put_str(&mut object, tags::SEQUENCE_VARIANT, VR::CS, "NONE");
                put_str(&mut object, tags::SCAN_OPTIONS, VR::CS, "");
                put_str(&mut object, tags::MR_ACQUISITION_TYPE, VR::CS, "3D");
                put_str(&mut object, tags::REPETITION_TIME, VR::DS, "");
                put_str(&mut object, tags::ECHO_TRAIN_LENGTH, VR::IS, "");
                object.remove_element(tags::INVERSION_TIME);
                object.remove_element(tags::FLIP_ANGLE);
                object.remove_element(tags::SEQUENCE_NAME);
            }
            ensure_classic_mr_required_tags(&mut object);

            if let Some(src_idx) = matched_idx {
                let source_item = build_source_image_sequence_item(&slices[src_idx]);
                object.put_element(DataElement::new(
                    tags::SOURCE_IMAGE_SEQUENCE,
                    VR::SQ,
                    DataSetSequence::from(vec![source_item]),
                ));
            } else {
                object.remove_element(tags::SOURCE_IMAGE_SEQUENCE);
            }

            if let Some(ref rwvm_item) = rwvm {
                object.put_element(DataElement::new(
                    tags::REAL_WORLD_VALUE_MAPPING_SEQUENCE,
                    VR::SQ,
                    DataSetSequence::from(vec![rwvm_item.clone()]),
                ));
            }
            if has_padding {
                put_u16(&mut object, tags::PIXEL_PADDING_VALUE, 0);
            }

            put_u16(&mut object, tags::ROWS, rows_u16);
            put_u16(&mut object, tags::COLUMNS, cols_u16);
            put_u16(&mut object, tags::BITS_ALLOCATED, 16);
            put_u16(&mut object, tags::BITS_STORED, 16);
            put_u16(&mut object, tags::HIGH_BIT, 15);
            put_u16(&mut object, tags::PIXEL_REPRESENTATION, 0);
            put_u16(&mut object, tags::SAMPLES_PER_PIXEL, 1);
            put_str(
                &mut object,
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            );
            put_str(&mut object, tags::RESCALE_SLOPE, VR::DS, format_ds(slope));
            put_str(
                &mut object,
                tags::RESCALE_INTERCEPT,
                VR::DS,
                format_ds(intercept),
            );
            put_str(&mut object, tags::RESCALE_TYPE, VR::LO, &rescale_type);

            if let Some((ref wc, ref ww)) = window {
                put_str(&mut object, tags::WINDOW_CENTER, VR::DS, wc);
                put_str(&mut object, tags::WINDOW_WIDTH, VR::DS, ww);
            }

            let win_pair = window.as_ref().map(|(c, w)| (c.as_str(), w.as_str()));
            update_philips_derived_metadata(&mut object, k + 1, nz, slope, intercept, win_pair)?;

            object.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(pixels.into()),
            ));

            let file = object
                .with_meta(
                    FileMetaTableBuilder::new()
                        .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                        .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                        .media_storage_sop_instance_uid(&new_sop_uid),
                )
                .map_err(|err| DicomError::DicomWrite {
                    path: output_dir.to_path_buf(),
                    detail: err.to_string(),
                })?;

            let out_path = output_dir.join(derived_filename(series_index, k + 1));
            let out_file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&out_path)
                .map_err(|err| {
                    if err.kind() == io::ErrorKind::AlreadyExists {
                        DicomError::OutputNotEmpty {
                            path: out_path.clone(),
                        }
                    } else {
                        DicomError::Io {
                            action: "creating derived DICOM file",
                            path: out_path.clone(),
                            source: err,
                        }
                    }
                })?;
            created_files.push(out_path.clone());
            file.write_all(BufWriter::new(out_file))
                .map_err(|err| DicomError::DicomWrite {
                    path: out_path,
                    detail: err.to_string(),
                })?;
        }
        Ok(())
    })();

    if let Err(err) = write_result {
        for owned in &created_files {
            let _ = fs::remove_file(owned);
        }
        return Err(err);
    }

    emit_series_identity_summary(&identity_summary);

    Ok(DerivedSeriesReport {
        files: created_files,
        series_instance_uid: new_series_uid,
        total_voxels,
        in_bounds_voxels,
        valid_voxels,
        invalid_in_bounds_voxels,
        nonzero_voxels,
    })
}

/// Write a 3D `Array3<f32>` volume (`(columns, rows, slices)`) that is already aligned cell-for-cell
/// with `reference_slice_paths` directly onto those Classic MR slices without trilinear or
/// nearest-neighbor re-interpolation.
///
/// Essential for quantitative parametric maps (such as MAPSS T1rho/T2) computed directly on the
/// reference stack where voxels outside the ROI are `NaN`: avoids eroding boundary cartilage pixels
/// via trilinear interpolation with `NaN` neighbors while preserving exact per-slice DICOM geometry,
/// RWVM/UCUM units, and Philips private scaling.
///
/// # Errors
/// Returns [`DicomError`] if `volume` dimensions do not match the validated reference stack, if
/// `mode` is [`DerivedOutputMode::BurnedInReport`], if files already exist, or on I/O failure.
pub fn write_cell_exact_classic_series(
    volume: &Array3<f32>,
    reference_slice_paths: &[PathBuf],
    output_dir: &Path,
    series_index: usize,
    mode: &DerivedOutputMode,
) -> Result<Vec<PathBuf>> {
    let selectors: Vec<(PathBuf, Option<usize>)> = reference_slice_paths
        .iter()
        .cloned()
        .map(|p| (p, None))
        .collect();
    write_cell_exact_classic_series_from_frames(
        volume,
        &selectors,
        output_dir,
        series_index,
        mode,
        false,
    )
}

/// Write a 3D `Array3<f32>` volume (`(columns, rows, slices)`) cell-for-cell onto either Classic
/// MR slices (`frame_index == None`) or (when `allow_enhanced_mr` is `true`) specific 0-based
/// Enhanced MR frames (`frame_index == Some(idx)`), emitting Classic MR DICOMs with exact
/// per-slice geometry and 1-based `ReferencedFrameNumber (0008,1160)` for Enhanced MR sources.
///
/// # Errors
/// Returns [`DicomError`] if `volume` dimensions do not match the validated reference frames, if
/// `mode` is [`DerivedOutputMode::BurnedInReport`], if files already exist, or on I/O failure.
pub fn write_cell_exact_classic_series_from_frames(
    volume: &Array3<f32>,
    reference_frames: &[(PathBuf, Option<usize>)],
    output_dir: &Path,
    series_index: usize,
    mode: &DerivedOutputMode,
    allow_enhanced_mr: bool,
) -> Result<Vec<PathBuf>> {
    write_cell_exact_classic_series_from_frames_inner(
        volume,
        reference_frames,
        output_dir,
        series_index,
        mode,
        allow_enhanced_mr,
        None,
    )
}

/// Write a 3D `Array3<f32>` volume cell-for-cell onto Classic MR slices or Enhanced MR frames
/// with an explicit [`DerivedTimestamp`] (interpreted in the source series'
/// `TimezoneOffsetFromUTC` when present, or local time when absent) stamped across every written
/// slice.
///
/// # Errors
/// Returns [`DicomError`] if `volume` dimensions do not match the validated reference frames,
/// if `TimezoneOffsetFromUTC` is malformed or conflicting, if `mode` is
/// [`DerivedOutputMode::BurnedInReport`], if files already exist, or on I/O failure.
#[allow(clippy::too_many_arguments)]
pub fn write_cell_exact_classic_series_from_frames_and_timestamp(
    volume: &Array3<f32>,
    reference_frames: &[(PathBuf, Option<usize>)],
    output_dir: &Path,
    series_index: usize,
    mode: &DerivedOutputMode,
    allow_enhanced_mr: bool,
    timestamp: &DerivedTimestamp,
) -> Result<Vec<PathBuf>> {
    write_cell_exact_classic_series_from_frames_inner(
        volume,
        reference_frames,
        output_dir,
        series_index,
        mode,
        allow_enhanced_mr,
        Some(timestamp),
    )
}

fn write_cell_exact_classic_series_from_frames_inner(
    volume: &Array3<f32>,
    reference_frames: &[(PathBuf, Option<usize>)],
    output_dir: &Path,
    series_index: usize,
    mode: &DerivedOutputMode,
    allow_enhanced_mr: bool,
    explicit_timestamp: Option<&DerivedTimestamp>,
) -> Result<Vec<PathBuf>> {
    if reference_frames.is_empty() {
        return Err(DicomError::InvalidGeometry {
            reason: "reference slice list is empty".to_string(),
        });
    }

    let slices = load_selected_frames_as_stack(reference_frames, allow_enhanced_mr)?;
    let source_timezone = resolve_source_timezone_offset(&slices)?;
    let (derived_timestamp, tz_basis) =
        resolve_derived_timestamp(source_timezone.as_ref(), explicit_timestamp);
    let validated_tz = source_timezone.as_ref().map(|(raw, _)| raw.as_str());
    if slices
        .iter()
        .enumerate()
        .any(|(sorted_idx, s)| s.input_index != sorted_idx)
    {
        return Err(DicomError::InvalidGeometry {
            reason: "reference_frames must be ordered strictly ascending along the slice normal for cell-exact writing".to_string(),
        });
    }
    let (nx, ny, nz) = volume.dim();
    let expected_cols = slices[0].plane.columns;
    let expected_rows = slices[0].plane.rows;
    if nx != expected_cols || ny != expected_rows || nz != slices.len() {
        return Err(DicomError::InvalidGeometry {
            reason: format!(
                "cell-exact volume shape ({nx}, {ny}, {nz}) does not match reference stack ({expected_cols}, {expected_rows}, {})",
                slices.len()
            ),
        });
    }

    let mut nonzero_voxels = 0usize;
    let (pixel_slices, slope, intercept, rescale_type, rwvm, window, has_padding) = match mode {
        DerivedOutputMode::LabelMap { .. } => {
            let mut max_label = 0_u16;
            let mut encoded = Vec::with_capacity(nz);
            for k in 0..nz {
                let mut buf = Vec::with_capacity(nx * ny);
                for r in 0..ny {
                    for c in 0..nx {
                        let v = volume[[c, r, k]];
                        let code = if v.is_finite() && v > 0.0 {
                            v.round().clamp(0.0, f32::from(u16::MAX)) as u16
                        } else {
                            0
                        };
                        if code > 0 {
                            nonzero_voxels += 1;
                        }
                        max_label = max_label.max(code);
                        buf.push(code);
                    }
                }
                encoded.push(buf);
            }
            let win = label_window(max_label);
            (encoded, 1.0, 0.0, "US".to_string(), None, Some(win), false)
        }
        DerivedOutputMode::IntensityImage { .. } => {
            let finite: Vec<f32> = volume.iter().copied().filter(|v| v.is_finite()).collect();
            let rescale = QuantitativeRescale::dynamic_from_finite(finite.iter().copied())?;
            let mut encoded = Vec::with_capacity(nz);
            for k in 0..nz {
                let mut buf = Vec::with_capacity(nx * ny);
                for r in 0..ny {
                    for c in 0..nx {
                        let v = volume[[c, r, k]];
                        buf.push(rescale.encode(v.is_finite().then_some(v))?);
                    }
                }
                encoded.push(buf);
            }
            let win = intensity_window_from_finite(&finite);
            (
                encoded,
                rescale.slope,
                rescale.intercept,
                "US".to_string(),
                None,
                Some(win),
                true,
            )
        }
        DerivedOutputMode::QuantitativeMap {
            rescale_type,
            lut_label,
            lut_explanation,
            ucum_code,
            ucum_meaning,
            fixed_rescale,
            window,
            ..
        } => {
            let rescale = match fixed_rescale {
                Some((s, i)) => QuantitativeRescale::fixed(*s, *i)?,
                None => QuantitativeRescale::dynamic_from_finite(
                    volume.iter().copied().filter(|v| v.is_finite()),
                )?,
            };
            let mut encoded = Vec::with_capacity(nz);
            for k in 0..nz {
                let mut buf = Vec::with_capacity(nx * ny);
                for r in 0..ny {
                    for c in 0..nx {
                        let v = volume[[c, r, k]];
                        buf.push(rescale.encode(v.is_finite().then_some(v))?);
                    }
                }
                encoded.push(buf);
            }
            let rwvm_item =
                rescale.build_rwvm_item(lut_label, lut_explanation, ucum_code, ucum_meaning);
            (
                encoded,
                rescale.slope,
                rescale.intercept,
                rescale_type.clone(),
                Some(rwvm_item),
                window.clone(),
                true,
            )
        }
        DerivedOutputMode::BurnedInReport { .. } => {
            return Err(DicomError::InvalidGeometry {
                reason: "DerivedOutputMode::BurnedInReport must be written via write_burned_in_classic_report".to_string(),
            });
        }
    };

    if slices.iter().any(|s| {
        find_private_creator_block(&s.object, PHILIPS_MR_GROUP, PHILIPS_MR_IMAGING_DD_001).is_some()
    }) {
        let philips_scale = (1.0 / slope) as f32;
        let philips_intercept = intercept as f32;
        if !philips_scale.is_finite() || philips_scale <= 0.0 || !philips_intercept.is_finite() {
            return Err(DicomError::Scaling {
                reason: format!(
                    "rescale (slope={slope}, intercept={intercept}) cannot be represented as finite f32 Philips private scaling"
                ),
            });
        }
    }

    fs::create_dir_all(output_dir).map_err(|source| DicomError::Io {
        action: "creating derived DICOM directory",
        path: output_dir.to_path_buf(),
        source,
    })?;

    let new_series_uid = new_uid();
    let identity_summary = format_series_identity_summary(
        &slices[0].object,
        &new_series_uid,
        &derived_timestamp,
        &tz_basis,
    );
    let total_slices = slices.len();
    let mut created_files = Vec::with_capacity(total_slices);

    let write_result: Result<()> = (|| {
        for (idx, (slice, pixels)) in slices.into_iter().zip(pixel_slices).enumerate() {
            let source_item = build_source_image_sequence_item(&slice);
            let mut object = slice.object;
            strip_stale_source_tags(&mut object);

            let new_sop_uid = new_uid();
            let (series_description, image_type, derivation_description, label_comment) = match mode
            {
                DerivedOutputMode::LabelMap {
                    series_description,
                    image_type,
                    derivation_description,
                    emit_voxel_count_comment,
                } => (
                    series_description,
                    image_type,
                    derivation_description,
                    emit_voxel_count_comment
                        .then(|| format_label_map_voxel_count_comment(nonzero_voxels)),
                ),
                DerivedOutputMode::IntensityImage {
                    series_description,
                    image_type,
                    derivation_description,
                }
                | DerivedOutputMode::QuantitativeMap {
                    series_description,
                    image_type,
                    derivation_description,
                    ..
                }
                | DerivedOutputMode::BurnedInReport {
                    series_description,
                    image_type,
                    derivation_description,
                } => (series_description, image_type, derivation_description, None),
            };

            put_str(
                &mut object,
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            );
            put_str(&mut object, tags::SOP_INSTANCE_UID, VR::UI, &new_sop_uid);
            put_str(
                &mut object,
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                &new_series_uid,
            );
            put_str(&mut object, tags::IMAGE_TYPE, VR::CS, image_type);
            stamp_derived_timestamp(&mut object, &derived_timestamp, validated_tz);
            put_str(
                &mut object,
                tags::SERIES_DESCRIPTION,
                VR::LO,
                series_description,
            );
            put_str(
                &mut object,
                tags::DERIVATION_DESCRIPTION,
                VR::ST,
                derivation_description,
            );
            if let Some(comment) = label_comment {
                put_str(&mut object, tags::IMAGE_COMMENTS, VR::LT, comment);
            }
            put_str(
                &mut object,
                tags::INSTANCE_NUMBER,
                VR::IS,
                (idx + 1).to_string(),
            );
            put_str(
                &mut object,
                tags::SLICE_LOCATION,
                VR::DS,
                format_ds(slice.projection),
            );
            put_str(&mut object, tags::ECHO_TIME, VR::DS, "");
            ensure_classic_mr_required_tags(&mut object);

            object.put_element(DataElement::new(
                tags::SOURCE_IMAGE_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![source_item]),
            ));

            if let Some(ref rwvm_item) = rwvm {
                object.put_element(DataElement::new(
                    tags::REAL_WORLD_VALUE_MAPPING_SEQUENCE,
                    VR::SQ,
                    DataSetSequence::from(vec![rwvm_item.clone()]),
                ));
            }
            if has_padding {
                put_u16(&mut object, tags::PIXEL_PADDING_VALUE, 0);
            }

            put_u16(&mut object, tags::BITS_ALLOCATED, 16);
            put_u16(&mut object, tags::BITS_STORED, 16);
            put_u16(&mut object, tags::HIGH_BIT, 15);
            put_u16(&mut object, tags::PIXEL_REPRESENTATION, 0);
            put_u16(&mut object, tags::SAMPLES_PER_PIXEL, 1);
            put_str(
                &mut object,
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            );
            put_str(&mut object, tags::RESCALE_SLOPE, VR::DS, format_ds(slope));
            put_str(
                &mut object,
                tags::RESCALE_INTERCEPT,
                VR::DS,
                format_ds(intercept),
            );
            put_str(&mut object, tags::RESCALE_TYPE, VR::LO, &rescale_type);

            if let Some((ref wc, ref ww)) = window {
                put_str(&mut object, tags::WINDOW_CENTER, VR::DS, wc);
                put_str(&mut object, tags::WINDOW_WIDTH, VR::DS, ww);
            }

            let win_pair = window.as_ref().map(|(c, w)| (c.as_str(), w.as_str()));
            update_philips_derived_metadata(
                &mut object,
                idx + 1,
                total_slices,
                slope,
                intercept,
                win_pair,
            )?;

            object.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(pixels.into()),
            ));

            let file = object
                .with_meta(
                    FileMetaTableBuilder::new()
                        .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                        .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                        .media_storage_sop_instance_uid(&new_sop_uid),
                )
                .map_err(|err| DicomError::DicomWrite {
                    path: output_dir.to_path_buf(),
                    detail: err.to_string(),
                })?;

            let out_path = output_dir.join(derived_filename(series_index, idx + 1));
            let out_file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&out_path)
                .map_err(|err| {
                    if err.kind() == io::ErrorKind::AlreadyExists {
                        DicomError::OutputNotEmpty {
                            path: out_path.clone(),
                        }
                    } else {
                        DicomError::Io {
                            action: "creating derived DICOM file",
                            path: out_path.clone(),
                            source: err,
                        }
                    }
                })?;
            created_files.push(out_path.clone());
            file.write_all(BufWriter::new(out_file))
                .map_err(|err| DicomError::DicomWrite {
                    path: out_path,
                    detail: err.to_string(),
                })?;
        }
        Ok(())
    })();

    if let Err(err) = write_result {
        for owned in &created_files {
            let _ = fs::remove_file(owned);
        }
        return Err(err);
    }

    emit_series_identity_summary(&identity_summary);

    Ok(created_files)
}

/// Write a single burned-in monochrome QC summary frame as a Classic MR Standard Extended image
/// (`S{series_index:02}_IM_0001.dcm`) routed through the same stale-tag stripping and Philips
/// private metadata normalization as derived image stacks.
///
/// Resets Philips private `ScaleSlope`/`ScaleIntercept` and windows to identity (`1.0`/`0.0`,
/// window `2048`/`4096`), mints a fresh `FrameOfReferenceUID`, sets synthetic unit Image Plane
/// geometry (`IOP = 1\0\0\0\1\0`, `IPP = 0\0\0`, `PixelSpacing = 1\1`, `SliceThickness = 1`),
/// and marks `BurnedInAnnotation = YES`.
///
/// # Errors
/// Returns [`DicomError`] if `mode` is not [`DerivedOutputMode::BurnedInReport`], if `pixels.len()`
/// does not equal `rows * columns`, if the reference slice is invalid, or if output already exists.
pub fn write_burned_in_classic_report(
    pixels: &[u16],
    rows: u16,
    columns: u16,
    reference_slice_path: &Path,
    output_dir: &Path,
    series_index: usize,
    mode: &DerivedOutputMode,
) -> Result<PathBuf> {
    let (out_path, _) = write_burned_in_classic_report_with_uid(
        pixels,
        rows,
        columns,
        reference_slice_path,
        output_dir,
        series_index,
        mode,
        false,
    )?;
    Ok(out_path)
}

/// Write a single burned-in monochrome QC summary frame as a Classic MR Standard Extended image
/// from either a Classic MR slice or (when `allow_enhanced_mr` is `true`) a validated Enhanced MR
/// reference file, returning `(written_path, new_series_instance_uid)`.
///
/// # Errors
/// Returns [`DicomError`] if `mode` is not [`DerivedOutputMode::BurnedInReport`], if `pixels.len()`
/// does not equal `rows * columns`, if the reference file is invalid, or if output already exists.
#[allow(clippy::too_many_arguments)]
pub fn write_burned_in_classic_report_with_uid(
    pixels: &[u16],
    rows: u16,
    columns: u16,
    reference_slice_path: &Path,
    output_dir: &Path,
    series_index: usize,
    mode: &DerivedOutputMode,
    allow_enhanced_mr: bool,
) -> Result<(PathBuf, String)> {
    let mut slices = load_and_validate_stack_with_options(
        &[reference_slice_path.to_path_buf()],
        allow_enhanced_mr,
    )?;
    write_burned_in_classic_report_from_template(
        pixels,
        rows,
        columns,
        slices.remove(0),
        output_dir,
        series_index,
        mode,
        None,
    )
}

/// Write a single burned-in monochrome QC summary frame from a Classic MR slice or (when
/// `allow_enhanced_mr` is `true`) a validated Enhanced MR reference file with an explicit
/// [`DerivedTimestamp`] (interpreted in the source file's `TimezoneOffsetFromUTC` when present, or
/// local time when absent), returning `(written_path, new_series_instance_uid)`.
///
/// # Errors
/// Returns [`DicomError`] if `mode` is not [`DerivedOutputMode::BurnedInReport`], if `pixels.len()`
/// does not equal `rows * columns`, if the reference file or its `TimezoneOffsetFromUTC` is
/// invalid, or if output already exists.
#[allow(clippy::too_many_arguments)]
pub fn write_burned_in_classic_report_with_uid_and_timestamp(
    pixels: &[u16],
    rows: u16,
    columns: u16,
    reference_slice_path: &Path,
    output_dir: &Path,
    series_index: usize,
    mode: &DerivedOutputMode,
    allow_enhanced_mr: bool,
    timestamp: &DerivedTimestamp,
) -> Result<(PathBuf, String)> {
    let mut slices = load_and_validate_stack_with_options(
        &[reference_slice_path.to_path_buf()],
        allow_enhanced_mr,
    )?;
    write_burned_in_classic_report_from_template(
        pixels,
        rows,
        columns,
        slices.remove(0),
        output_dir,
        series_index,
        mode,
        Some(timestamp),
    )
}

/// Write a single burned-in monochrome QC summary frame from a specific Classic MR slice
/// (`frame_index == None`) or a specific 0-based Enhanced MR frame (`frame_index == Some(idx)`),
/// supporting multi-contrast Enhanced MR series (such as MAPSS T1rho/T2) without requiring the
/// source file to be a single-echo 3D stack.
///
/// # Errors
/// Returns [`DicomError`] if `mode` is not [`DerivedOutputMode::BurnedInReport`], if `pixels.len()`
/// does not equal `rows * columns`, if the reference frame is invalid, or if output already exists.
#[allow(clippy::too_many_arguments)]
pub fn write_burned_in_classic_report_from_frame(
    pixels: &[u16],
    rows: u16,
    columns: u16,
    reference_frame: (&Path, Option<usize>),
    output_dir: &Path,
    series_index: usize,
    mode: &DerivedOutputMode,
    allow_enhanced_mr: bool,
) -> Result<(PathBuf, String)> {
    let (path, frame_idx) = reference_frame;
    let mut slices =
        load_selected_frames_as_stack(&[(path.to_path_buf(), frame_idx)], allow_enhanced_mr)?;
    write_burned_in_classic_report_from_template(
        pixels,
        rows,
        columns,
        slices.remove(0),
        output_dir,
        series_index,
        mode,
        None,
    )
}

/// Write a single burned-in monochrome QC summary frame from a specific Classic MR slice or
/// Enhanced MR frame with an explicit [`DerivedTimestamp`] (interpreted in the source frame's
/// `TimezoneOffsetFromUTC` when present, or local time when absent).
///
/// # Errors
/// Returns [`DicomError`] if `mode` is not [`DerivedOutputMode::BurnedInReport`], if `pixels.len()`
/// does not equal `rows * columns`, if the reference frame or its `TimezoneOffsetFromUTC` is
/// invalid, or if output already exists.
#[allow(clippy::too_many_arguments)]
pub fn write_burned_in_classic_report_from_frame_and_timestamp(
    pixels: &[u16],
    rows: u16,
    columns: u16,
    reference_frame: (&Path, Option<usize>),
    output_dir: &Path,
    series_index: usize,
    mode: &DerivedOutputMode,
    allow_enhanced_mr: bool,
    timestamp: &DerivedTimestamp,
) -> Result<(PathBuf, String)> {
    let (path, frame_idx) = reference_frame;
    let mut slices =
        load_selected_frames_as_stack(&[(path.to_path_buf(), frame_idx)], allow_enhanced_mr)?;
    write_burned_in_classic_report_from_template(
        pixels,
        rows,
        columns,
        slices.remove(0),
        output_dir,
        series_index,
        mode,
        Some(timestamp),
    )
}

#[allow(clippy::too_many_arguments)]
fn write_burned_in_classic_report_from_template(
    pixels: &[u16],
    rows: u16,
    columns: u16,
    template: ValidatedSourceSlice,
    output_dir: &Path,
    series_index: usize,
    mode: &DerivedOutputMode,
    explicit_timestamp: Option<&DerivedTimestamp>,
) -> Result<(PathBuf, String)> {
    let DerivedOutputMode::BurnedInReport {
        series_description,
        image_type,
        derivation_description,
    } = mode
    else {
        return Err(DicomError::InvalidGeometry {
            reason: "write_burned_in_classic_report requires DerivedOutputMode::BurnedInReport"
                .to_string(),
        });
    };

    let expected_pixels = usize::from(rows) * usize::from(columns);
    if rows == 0 || columns == 0 || pixels.len() != expected_pixels {
        return Err(DicomError::InvalidGeometry {
            reason: format!(
                "burned-in report pixel buffer length {} does not match {}x{}",
                pixels.len(),
                rows,
                columns
            ),
        });
    }

    let source_timezone = resolve_source_timezone_offset(std::iter::once(&template))?;
    let (derived_timestamp, tz_basis) =
        resolve_derived_timestamp(source_timezone.as_ref(), explicit_timestamp);
    let validated_tz = source_timezone.as_ref().map(|(raw, _)| raw.as_str());

    let new_series_uid = new_uid();
    let new_sop_uid = new_uid();
    let fresh_for_uid = new_uid();
    let identity_summary = format_series_identity_summary(
        &template.object,
        &new_series_uid,
        &derived_timestamp,
        &tz_basis,
    );

    let mut object = template.object;
    strip_stale_source_tags(&mut object);
    object.remove_element(tags::SOURCE_IMAGE_SEQUENCE);
    object.remove_element(tags::SPACING_BETWEEN_SLICES);

    put_str(
        &mut object,
        tags::SOP_CLASS_UID,
        VR::UI,
        CLASSIC_MR_IMAGE_STORAGE,
    );
    put_str(&mut object, tags::SOP_INSTANCE_UID, VR::UI, &new_sop_uid);
    put_str(
        &mut object,
        tags::SERIES_INSTANCE_UID,
        VR::UI,
        &new_series_uid,
    );
    put_str(
        &mut object,
        tags::FRAME_OF_REFERENCE_UID,
        VR::UI,
        &fresh_for_uid,
    );
    put_str(&mut object, tags::IMAGE_TYPE, VR::CS, image_type);
    stamp_derived_timestamp(&mut object, &derived_timestamp, validated_tz);
    put_str(
        &mut object,
        tags::SERIES_DESCRIPTION,
        VR::LO,
        series_description,
    );
    put_str(
        &mut object,
        tags::DERIVATION_DESCRIPTION,
        VR::ST,
        derivation_description,
    );
    put_str(&mut object, tags::BURNED_IN_ANNOTATION, VR::CS, "YES");
    put_str(&mut object, tags::QUALITY_CONTROL_IMAGE, VR::CS, "YES");
    put_str(&mut object, tags::INSTANCE_NUMBER, VR::IS, "1");
    put_str(
        &mut object,
        tags::IMAGE_ORIENTATION_PATIENT,
        VR::DS,
        "1\\0\\0\\0\\1\\0",
    );
    put_str(&mut object, tags::IMAGE_POSITION_PATIENT, VR::DS, "0\\0\\0");
    put_str(&mut object, tags::PIXEL_SPACING, VR::DS, "1\\1");
    put_str(&mut object, tags::SLICE_THICKNESS, VR::DS, "1");
    put_str(&mut object, tags::SLICE_LOCATION, VR::DS, "0");
    put_str(&mut object, tags::ECHO_TIME, VR::DS, "");
    ensure_classic_mr_required_tags(&mut object);

    put_u16(&mut object, tags::ROWS, rows);
    put_u16(&mut object, tags::COLUMNS, columns);
    put_u16(&mut object, tags::BITS_ALLOCATED, 16);
    put_u16(&mut object, tags::BITS_STORED, 16);
    put_u16(&mut object, tags::HIGH_BIT, 15);
    put_u16(&mut object, tags::PIXEL_REPRESENTATION, 0);
    put_u16(&mut object, tags::SAMPLES_PER_PIXEL, 1);
    put_str(
        &mut object,
        tags::PHOTOMETRIC_INTERPRETATION,
        VR::CS,
        "MONOCHROME2",
    );
    put_str(&mut object, tags::RESCALE_SLOPE, VR::DS, "1");
    put_str(&mut object, tags::RESCALE_INTERCEPT, VR::DS, "0");
    put_str(&mut object, tags::RESCALE_TYPE, VR::LO, "US");
    put_str(&mut object, tags::WINDOW_CENTER, VR::DS, "2048");
    put_str(&mut object, tags::WINDOW_WIDTH, VR::DS, "4096");

    update_philips_derived_metadata(&mut object, 1, 1, 1.0, 0.0, Some(("2048", "4096")))?;
    // Remove source Philips private Slice Orientation (2001,xx0B) so it cannot contradict the
    // synthetic axial Image Plane (IOP = 1\0\0\0\1\0) written for the burned-in QC report.
    if let Some(imaging_block) =
        find_private_creator_block(&object, PHILIPS_IMAGING_GROUP, PHILIPS_IMAGING_DD_001)
    {
        object.remove_element(private_tag(
            PHILIPS_IMAGING_GROUP,
            imaging_block,
            PHILIPS_IMAGING_SLICE_ORIENTATION,
        ));
    }

    object.put_element(DataElement::new(
        tags::PIXEL_DATA,
        VR::OW,
        PrimitiveValue::U16(pixels.to_vec().into()),
    ));

    fs::create_dir_all(output_dir).map_err(|source| DicomError::Io {
        action: "creating derived DICOM directory",
        path: output_dir.to_path_buf(),
        source,
    })?;

    let file = object
        .with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                .media_storage_sop_instance_uid(&new_sop_uid),
        )
        .map_err(|err| DicomError::DicomWrite {
            path: output_dir.to_path_buf(),
            detail: err.to_string(),
        })?;

    let out_path = output_dir.join(derived_filename(series_index, 1));
    let out_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&out_path)
        .map_err(|err| {
            if err.kind() == io::ErrorKind::AlreadyExists {
                DicomError::OutputNotEmpty {
                    path: out_path.clone(),
                }
            } else {
                DicomError::Io {
                    action: "creating derived DICOM report file",
                    path: out_path.clone(),
                    source: err,
                }
            }
        })?;
    if let Err(err) = file.write_all(BufWriter::new(out_file)) {
        let _ = fs::remove_file(&out_path);
        return Err(DicomError::DicomWrite {
            path: out_path,
            detail: err.to_string(),
        });
    }
    emit_series_identity_summary(&identity_summary);
    Ok((out_path, new_series_uid))
}

/// Ensure mandatory Classic MR Image Module Type 1/2/2C attributes and Type 2 `SliceThickness` are
/// present on a derived Classic MR dataset without clobbering existing valid source values or
/// fabricating unknown acquisition parameters.
fn ensure_classic_mr_required_tags(object: &mut InMemDicomObject) {
    if read_trimmed_str(object, tags::MODALITY).is_none() {
        put_str(object, tags::MODALITY, VR::CS, "MR");
    }
    let scanning_seq = read_trimmed_str(object, tags::SCANNING_SEQUENCE)
        .filter(|s| is_valid_scanning_sequence(s))
        .unwrap_or_else(|| {
            put_str(object, tags::SCANNING_SEQUENCE, VR::CS, "RM");
            "RM".to_string()
        });
    if read_trimmed_str(object, tags::SEQUENCE_VARIANT)
        .filter(|s| is_valid_sequence_variant(s))
        .is_none()
    {
        put_str(object, tags::SEQUENCE_VARIANT, VR::CS, "NONE");
    }
    if object.element(tags::SCAN_OPTIONS).is_err() {
        put_str(object, tags::SCAN_OPTIONS, VR::CS, "");
    }
    // MRAcquisitionType (0018,0023) is Type 2: preserve valid source values ("2D"/"3D"),
    // otherwise emit empty Type 2 rather than fabricating an acquisition dimensionality.
    match read_trimmed_str(object, tags::MR_ACQUISITION_TYPE).as_deref() {
        Some("2D" | "3D") => {}
        _ => put_str(object, tags::MR_ACQUISITION_TYPE, VR::CS, ""),
    }
    if object.element(tags::ECHO_TIME).is_err() {
        put_str(object, tags::ECHO_TIME, VR::DS, "");
    }
    if object.element(tags::ECHO_TRAIN_LENGTH).is_err() {
        put_str(object, tags::ECHO_TRAIN_LENGTH, VR::IS, "");
    }
    if object.element(tags::REPETITION_TIME).is_err() {
        put_str(object, tags::REPETITION_TIME, VR::DS, "");
    }
    if scanning_sequence_contains(&scanning_seq, "IR")
        && object.element(tags::INVERSION_TIME).is_err()
    {
        put_str(object, tags::INVERSION_TIME, VR::DS, "");
    }
    if let Some(opts) = read_trimmed_str(object, tags::SCAN_OPTIONS) {
        if scan_options_requires_trigger_time(&opts) && object.element(tags::TRIGGER_TIME).is_err()
        {
            put_str(object, tags::TRIGGER_TIME, VR::DS, "");
        }
    }
    if object.element(tags::SLICE_THICKNESS).is_err() {
        put_str(object, tags::SLICE_THICKNESS, VR::DS, "");
    }
}

fn is_valid_scanning_sequence(raw: &str) -> bool {
    let mut count = 0usize;
    for part in raw.split('\\') {
        let trimmed = part.trim();
        if !matches!(trimmed, "SE" | "IR" | "GR" | "EP" | "RM") {
            return false;
        }
        count += 1;
    }
    count > 0
}

fn scanning_sequence_contains(raw: &str, token: &str) -> bool {
    raw.split('\\').any(|part| part.trim() == token)
}

fn is_valid_sequence_variant(raw: &str) -> bool {
    let mut count = 0usize;
    for part in raw.split('\\') {
        let trimmed = part.trim();
        if !matches!(
            trimmed,
            "SK" | "MTC" | "SS" | "TRSS" | "SP" | "MP" | "OSP" | "NONE"
        ) {
            return false;
        }
        count += 1;
    }
    count > 0
}

fn scan_options_requires_trigger_time(raw: &str) -> bool {
    raw.split('\\')
        .any(|part| matches!(part.trim(), "CG" | "PPG"))
}

/// Strict Part 10 File Meta Information reader requiring the 128-byte preamble followed by `"DICM"`
/// at byte offset 128 (never accepting `"DICM"` at offset 0 for generated outputs).
fn read_strict_part10_meta(path: &Path) -> Result<Option<FileMetaTable>> {
    let mut file = File::open(path).map_err(|source| DicomError::Io {
        action: "opening DICOM for strict Part 10 meta check",
        path: path.to_path_buf(),
        source,
    })?;
    let mut header = [0_u8; 132];
    let mut total = 0usize;
    while total < header.len() {
        let n = file
            .read(&mut header[total..])
            .map_err(|source| DicomError::Io {
                action: "reading DICOM Part 10 preamble",
                path: path.to_path_buf(),
                source,
            })?;
        if n == 0 {
            break;
        }
        total += n;
    }
    if total != 132 || &header[128..132] != b"DICM" {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(128))
        .map_err(|source| DicomError::Io {
            action: "seeking strict Part 10 meta",
            path: path.to_path_buf(),
            source,
        })?;
    let meta =
        FileMetaTable::from_reader(BufReader::new(file)).map_err(|err| DicomError::DicomRead {
            path: path.to_path_buf(),
            detail: err.to_string(),
        })?;
    Ok(Some(meta))
}

/// Validate DICOM PS3.5 Chapter 9 UID syntax (`1..=64` ASCII digits and dots, non-empty components,
/// no leading zeros on multi-digit components).
fn is_valid_dicom_uid(uid: &str) -> bool {
    if uid.is_empty() || uid.len() > 64 {
        return false;
    }
    uid.split('.').all(|comp| {
        !comp.is_empty()
            && comp.bytes().all(|b| b.is_ascii_digit())
            && (comp.len() == 1 || !comp.starts_with('0'))
    })
}

/// Validate a batch of staged derived Classic MR DICOM files immediately prior to atomic PRIDE
/// publication.
///
/// Enforces strict Part 10 preamble + `"DICM"` at byte 128, PS3.5 UID syntax, unique
/// `SOPInstanceUID`s, matching `StudyInstanceUID`, mandatory Type 1/2 Classic MR & Image Plane
/// attributes, consistent `PixelData` length, and absence of Enhanced-only functional groups.
///
/// # Errors
/// Returns [`DicomError`] if any file fails structural, identity, or Classic MR IOD validation.
pub fn validate_derived_classic_mr_files(
    paths: &[PathBuf],
    expected_study_uid: &str,
) -> Result<()> {
    if paths.is_empty() {
        return Err(DicomError::InvalidGeometry {
            reason: "derived DICOM batch is empty".to_string(),
        });
    }
    if expected_study_uid.trim().is_empty() {
        return Err(DicomError::InvalidGeometry {
            reason: "expected StudyInstanceUID for derived DICOM validation is empty".to_string(),
        });
    }

    let mut seen_sops: BTreeSet<String> = BTreeSet::new();
    for path in paths {
        let meta_fs = fs::symlink_metadata(path).map_err(|source| DicomError::Io {
            action: "inspecting derived DICOM before publication",
            path: path.clone(),
            source,
        })?;
        if meta_fs.file_type().is_symlink() || !meta_fs.is_file() {
            return Err(DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "File",
                detail: "derived DICOM must be a regular non-symlink file".to_string(),
            });
        }
        let raw_meta =
            read_strict_part10_meta(path)?.ok_or_else(|| DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "FileMetaInformation",
                detail: "derived DICOM is missing a strict Part 10 128-byte preamble + DICM header"
                    .to_string(),
            })?;
        let obj = open_file(path).map_err(|err| DicomError::DicomRead {
            path: path.clone(),
            detail: err.to_string(),
        })?;
        let inner: &InMemDicomObject = &obj;

        let sop_class = read_trimmed_str(inner, tags::SOP_CLASS_UID).ok_or_else(|| {
            DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "SOPClassUID",
                detail: "missing or empty".to_string(),
            }
        })?;
        if sop_class != CLASSIC_MR_IMAGE_STORAGE {
            return Err(DicomError::UnsupportedSopClass {
                path: path.clone(),
                sop_class,
            });
        }
        let meta_class = raw_meta
            .media_storage_sop_class_uid()
            .trim_end_matches(['\0', ' ']);
        if meta_class != CLASSIC_MR_IMAGE_STORAGE {
            return Err(DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "MediaStorageSOPClassUID",
                detail: format!("expected {CLASSIC_MR_IMAGE_STORAGE}, found '{meta_class}'"),
            });
        }

        let sop_uid = read_trimmed_str(inner, tags::SOP_INSTANCE_UID).ok_or_else(|| {
            DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "SOPInstanceUID",
                detail: "missing or empty".to_string(),
            }
        })?;
        if !is_valid_dicom_uid(&sop_uid) {
            return Err(DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "SOPInstanceUID",
                detail: format!("invalid DICOM UID syntax '{sop_uid}'"),
            });
        }
        let meta_sop = raw_meta
            .media_storage_sop_instance_uid()
            .trim_end_matches(['\0', ' ']);
        if meta_sop != sop_uid {
            return Err(DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "MediaStorageSOPInstanceUID",
                detail: format!("file meta '{meta_sop}' disagrees with dataset '{sop_uid}'"),
            });
        }
        if !seen_sops.insert(sop_uid.clone()) {
            return Err(DicomError::InvalidGeometry {
                reason: format!(
                    "duplicate derived SOPInstanceUID '{sop_uid}' in publication batch"
                ),
            });
        }

        let study_uid = read_trimmed_str(inner, tags::STUDY_INSTANCE_UID).ok_or_else(|| {
            DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "StudyInstanceUID",
                detail: "missing or empty".to_string(),
            }
        })?;
        if !is_valid_dicom_uid(&study_uid) {
            return Err(DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "StudyInstanceUID",
                detail: format!("invalid DICOM UID syntax '{study_uid}'"),
            });
        }
        if study_uid != expected_study_uid {
            return Err(DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "StudyInstanceUID",
                detail: format!(
                    "derived StudyInstanceUID '{study_uid}' disagrees with source '{expected_study_uid}'"
                ),
            });
        }
        for (tag, attr_name) in [
            (tags::SERIES_INSTANCE_UID, "SeriesInstanceUID"),
            (tags::FRAME_OF_REFERENCE_UID, "FrameOfReferenceUID"),
        ] {
            let uid = read_trimmed_str(inner, tag).ok_or_else(|| DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: attr_name,
                detail: "missing or empty".to_string(),
            })?;
            if !is_valid_dicom_uid(&uid) {
                return Err(DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: attr_name,
                    detail: format!("invalid DICOM UID syntax '{uid}'"),
                });
            }
        }
        if read_trimmed_str(inner, tags::MODALITY).as_deref() != Some("MR") {
            return Err(DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "Modality",
                detail: "derived Classic MR file must have Modality = MR".to_string(),
            });
        }

        for (tag, attr_name) in [
            (tags::IMAGE_TYPE, "ImageType"),
            (tags::SCANNING_SEQUENCE, "ScanningSequence"),
            (tags::SEQUENCE_VARIANT, "SequenceVariant"),
            (
                tags::PHOTOMETRIC_INTERPRETATION,
                "PhotometricInterpretation",
            ),
        ] {
            if read_trimmed_str(inner, tag).is_none() {
                return Err(DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: attr_name,
                    detail: "missing or empty Type 1 Classic MR attribute".to_string(),
                });
            }
        }
        let scanning_seq = read_trimmed_str(inner, tags::SCANNING_SEQUENCE).unwrap_or_default();
        if !is_valid_scanning_sequence(&scanning_seq) {
            return Err(DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "ScanningSequence",
                detail: format!(
                    "invalid DICOM PS3.3 C.8.3 ScanningSequence value '{scanning_seq}'"
                ),
            });
        }
        let seq_variant = read_trimmed_str(inner, tags::SEQUENCE_VARIANT).unwrap_or_default();
        if !is_valid_sequence_variant(&seq_variant) {
            return Err(DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "SequenceVariant",
                detail: format!("invalid DICOM PS3.3 C.8.3 SequenceVariant value '{seq_variant}'"),
            });
        }
        if let Some(acq_type) = read_trimmed_str(inner, tags::MR_ACQUISITION_TYPE) {
            if !matches!(acq_type.as_str(), "2D" | "3D") {
                return Err(DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "MRAcquisitionType",
                    detail: format!("invalid MRAcquisitionType '{acq_type}' (expected 2D or 3D)"),
                });
            }
        }

        let ipp = read_fixed_floats::<3>(inner, tags::IMAGE_POSITION_PATIENT).ok_or_else(|| {
            DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "ImagePositionPatient",
                detail: "missing or invalid 3-element DS".to_string(),
            }
        })?;
        if ipp.iter().any(|v| !v.is_finite()) {
            return Err(DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "ImagePositionPatient",
                detail: "contains non-finite coordinate".to_string(),
            });
        }
        let iop =
            read_fixed_floats::<6>(inner, tags::IMAGE_ORIENTATION_PATIENT).ok_or_else(|| {
                DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "ImageOrientationPatient",
                    detail: "missing or invalid 6-element DS".to_string(),
                }
            })?;
        let rdir = [iop[0], iop[1], iop[2]];
        let cdir = [iop[3], iop[4], iop[5]];
        if (norm(rdir) - 1.0).abs() > ORIENTATION_TOLERANCE
            || (norm(cdir) - 1.0).abs() > ORIENTATION_TOLERANCE
            || dot(rdir, cdir).abs() > ORIENTATION_TOLERANCE
        {
            return Err(DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "ImageOrientationPatient",
                detail: "direction cosines are not orthonormal".to_string(),
            });
        }
        let ps = read_fixed_floats::<2>(inner, tags::PIXEL_SPACING).ok_or_else(|| {
            DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "PixelSpacing",
                detail: "missing or invalid 2-element DS".to_string(),
            }
        })?;
        if !ps[0].is_finite() || !ps[1].is_finite() || ps[0] <= 0.0 || ps[1] <= 0.0 {
            return Err(DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "PixelSpacing",
                detail: "spacing values must be positive".to_string(),
            });
        }

        for (tag, attr_name) in [
            (tags::SCAN_OPTIONS, "ScanOptions"),
            (tags::MR_ACQUISITION_TYPE, "MRAcquisitionType"),
            (tags::ECHO_TIME, "EchoTime"),
            (tags::ECHO_TRAIN_LENGTH, "EchoTrainLength"),
            (tags::SLICE_THICKNESS, "SliceThickness"),
        ] {
            if inner.element(tag).is_err() {
                return Err(DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: attr_name,
                    detail: "missing mandatory Type 2 Classic MR attribute".to_string(),
                });
            }
        }
        // Type 2C conditions per DICOM PS3.3 Table C.8-4:
        // - RepetitionTime required unless ScanningSequence is EP and SequenceVariant is not SK.
        let is_ep = scanning_sequence_contains(&scanning_seq, "EP");
        let is_sk = seq_variant.split('\\').any(|p| p.trim() == "SK");
        let tr_exempt = is_ep && !is_sk;
        if !tr_exempt && inner.element(tags::REPETITION_TIME).is_err() {
            return Err(DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "RepetitionTime",
                detail: "missing conditional Type 2C RepetitionTime".to_string(),
            });
        }
        // - InversionTime required if ScanningSequence contains IR.
        if scanning_sequence_contains(&scanning_seq, "IR")
            && inner.element(tags::INVERSION_TIME).is_err()
        {
            return Err(DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "InversionTime",
                detail: "missing conditional Type 2C InversionTime for IR ScanningSequence"
                    .to_string(),
            });
        }
        // - TriggerTime required if ScanOptions contains cardiac/peripheral gating (CG or PG).
        if let Some(scan_opts) = read_trimmed_str(inner, tags::SCAN_OPTIONS) {
            if scan_options_requires_trigger_time(&scan_opts)
                && inner.element(tags::TRIGGER_TIME).is_err()
            {
                return Err(DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "TriggerTime",
                    detail: "missing conditional Type 2C TriggerTime for gated ScanOptions"
                        .to_string(),
                });
            }
        }

        for (tag, attr_name) in [
            (
                tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
                "SharedFunctionalGroupsSequence",
            ),
            (
                tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
                "PerFrameFunctionalGroupsSequence",
            ),
            (tags::NUMBER_OF_FRAMES, "NumberOfFrames"),
            (
                tags::DIMENSION_ORGANIZATION_SEQUENCE,
                "DimensionOrganizationSequence",
            ),
            (tags::DIMENSION_INDEX_SEQUENCE, "DimensionIndexSequence"),
            (
                tags::DIMENSION_ORGANIZATION_TYPE,
                "DimensionOrganizationType",
            ),
            (tags::FRAME_INCREMENT_POINTER, "FrameIncrementPointer"),
            (tags::CONCATENATION_UID, "ConcatenationUID"),
            (tags::IN_CONCATENATION_NUMBER, "InConcatenationNumber"),
            (
                tags::IN_CONCATENATION_TOTAL_NUMBER,
                "InConcatenationTotalNumber",
            ),
            (
                tags::SOP_INSTANCE_UID_OF_CONCATENATION_SOURCE,
                "SOPInstanceUIDOfConcatenationSource",
            ),
            (
                tags::CONCATENATION_FRAME_OFFSET_NUMBER,
                "ConcatenationFrameOffsetNumber",
            ),
        ] {
            if inner.element(tag).is_ok() {
                return Err(DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: attr_name,
                    detail: "Enhanced MR attribute must not be present in Classic MR output"
                        .to_string(),
                });
            }
        }
        for elem in 0x9205_u16..=0x9209 {
            if inner.element(Tag(0x0008, elem)).is_ok() {
                return Err(DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "EnhancedMRImageTypeAttribute",
                    detail: format!(
                        "Enhanced-only tag (0008,{elem:04X}) must not be present in Classic MR output"
                    ),
                });
            }
        }
        if let Ok(src_seq) = inner.element(tags::SOURCE_IMAGE_SEQUENCE) {
            let items = src_seq
                .items()
                .filter(|items| !items.is_empty())
                .ok_or_else(|| DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "SourceImageSequence",
                    detail: "SourceImageSequence must be a non-empty DICOM Sequence (VR=SQ)"
                        .to_string(),
                })?;
            for item in items {
                let ref_class = read_trimmed_str(item, Tag(0x0008, 0x1150)).ok_or_else(|| {
                    DicomError::InvalidAttribute {
                        path: path.clone(),
                        attribute: "ReferencedSOPClassUID",
                        detail: "SourceImageSequence item missing ReferencedSOPClassUID"
                            .to_string(),
                    }
                })?;
                let ref_sop = read_trimmed_str(item, Tag(0x0008, 0x1155)).ok_or_else(|| {
                    DicomError::InvalidAttribute {
                        path: path.clone(),
                        attribute: "ReferencedSOPInstanceUID",
                        detail: "SourceImageSequence item missing ReferencedSOPInstanceUID"
                            .to_string(),
                    }
                })?;
                if !is_valid_dicom_uid(&ref_class) || !is_valid_dicom_uid(&ref_sop) {
                    return Err(DicomError::InvalidAttribute {
                        path: path.clone(),
                        attribute: "SourceImageSequence",
                        detail: format!(
                            "invalid UID in SourceImageSequence (class='{ref_class}', sop='{ref_sop}')"
                        ),
                    });
                }
                if ref_class == ENHANCED_MR_IMAGE_STORAGE {
                    let valid_frame = read_trimmed_str(item, tags::REFERENCED_FRAME_NUMBER)
                        .and_then(|s| s.parse::<usize>().ok())
                        .is_some_and(|n| n >= 1);
                    if !valid_frame {
                        return Err(DicomError::InvalidAttribute {
                            path: path.clone(),
                            attribute: "ReferencedFrameNumber",
                            detail: "SourceImageSequence referencing Enhanced MR requires a positive 1-based ReferencedFrameNumber (0008,1160)".to_string(),
                        });
                    }
                }
            }
        }

        // Verify public RescaleSlope/RescaleIntercept, WindowCenter/WindowWidth, and Philips
        // private scaling/window consistency across all derived Classic MR outputs.
        let mut parsed_slope: Option<f64> = None;
        if let Some(rs_raw) = read_trimmed_str(inner, tags::RESCALE_SLOPE) {
            let rs: f64 = rs_raw.parse().map_err(|_| DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "RescaleSlope",
                detail: format!("unparseable DS value '{rs_raw}'"),
            })?;
            if !rs.is_finite() || rs <= 0.0 {
                return Err(DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "RescaleSlope",
                    detail: format!("must be finite and > 0, got {rs}"),
                });
            }
            parsed_slope = Some(rs);
        }
        let mut parsed_intercept: Option<f64> = None;
        if let Some(ri_raw) = read_trimmed_str(inner, tags::RESCALE_INTERCEPT) {
            let ri: f64 = ri_raw.parse().map_err(|_| DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "RescaleIntercept",
                detail: format!("unparseable DS value '{ri_raw}'"),
            })?;
            if !ri.is_finite() {
                return Err(DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "RescaleIntercept",
                    detail: format!("must be finite, got {ri}"),
                });
            }
            parsed_intercept = Some(ri);
        }
        let mut parsed_wc: Option<f64> = None;
        if let Some(wc_raw) = read_trimmed_str(inner, tags::WINDOW_CENTER) {
            let wc: f64 = wc_raw.parse().map_err(|_| DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "WindowCenter",
                detail: format!("unparseable DS value '{wc_raw}'"),
            })?;
            if !wc.is_finite() {
                return Err(DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "WindowCenter",
                    detail: format!("must be finite, got {wc}"),
                });
            }
            parsed_wc = Some(wc);
        }
        let mut parsed_ww: Option<f64> = None;
        if let Some(ww_raw) = read_trimmed_str(inner, tags::WINDOW_WIDTH) {
            let ww: f64 = ww_raw.parse().map_err(|_| DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "WindowWidth",
                detail: format!("unparseable DS value '{ww_raw}'"),
            })?;
            if !ww.is_finite() || ww < 1.0 {
                return Err(DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "WindowWidth",
                    detail: format!("must be finite and >= 1.0 per DICOM PS3.3, got {ww}"),
                });
            }
            parsed_ww = Some(ww);
        }
        if let Some(block) =
            find_private_creator_block(inner, PHILIPS_MR_GROUP, PHILIPS_MR_IMAGING_DD_001)
        {
            let read_philips_f64 = |offset: u8, attr: &'static str| -> Result<Option<f64>> {
                let tag = private_tag(PHILIPS_MR_GROUP, block, offset);
                match inner.element(tag) {
                    Ok(elem) => {
                        let val = elem
                            .to_float64()
                            .or_else(|_| {
                                elem.to_str()
                                    .ok()
                                    .and_then(|s| s.trim().parse::<f64>().ok())
                                    .ok_or(())
                            })
                            .map_err(|_| DicomError::InvalidAttribute {
                                path: path.clone(),
                                attribute: attr,
                                detail: format!(
                                    "unparseable Philips private value ({PHILIPS_MR_GROUP:04X},{:04X})",
                                    (u16::from(block) << 8) | u16::from(offset)
                                ),
                            })?;
                        if !val.is_finite() {
                            return Err(DicomError::InvalidAttribute {
                                path: path.clone(),
                                attribute: attr,
                                detail: format!("non-finite Philips private value {val}"),
                            });
                        }
                        Ok(Some(val))
                    }
                    Err(_) => Ok(None),
                }
            };

            if let (Some(rs), Some(ss)) = (
                parsed_slope,
                read_philips_f64(PHILIPS_MR_SCALE_SLOPE, "PhilipsScaleSlope")?,
            ) {
                let expected_ss = 1.0 / rs;
                let rel_err = (ss - expected_ss).abs() / expected_ss.abs().max(1e-12);
                if ss <= 0.0 || rel_err > 1e-3 {
                    return Err(DicomError::InvalidAttribute {
                        path: path.clone(),
                        attribute: "PhilipsScaleSlope",
                        detail: format!(
                            "Philips ScaleSlope ({ss}) disagrees with 1/RescaleSlope ({expected_ss})"
                        ),
                    });
                }
            }
            if let (Some(ri), Some(si)) = (
                parsed_intercept,
                read_philips_f64(PHILIPS_MR_SCALE_INTERCEPT, "PhilipsScaleIntercept")?,
            ) {
                let expected_si = ri;
                let tol = expected_si.abs().max(1.0) * 1e-3;
                if (si - expected_si).abs() > tol {
                    return Err(DicomError::InvalidAttribute {
                        path: path.clone(),
                        attribute: "PhilipsScaleIntercept",
                        detail: format!(
                            "Philips ScaleIntercept ({si}) disagrees with RescaleIntercept ({expected_si})"
                        ),
                    });
                }
            }
            if let (Some(wc), Some(pwc)) = (
                parsed_wc,
                read_philips_f64(PHILIPS_MR_WINDOW_CENTER, "PhilipsWindowCenter")?,
            ) {
                let tol = wc.abs().max(1.0) * 1e-3;
                if (pwc - wc).abs() > tol {
                    return Err(DicomError::InvalidAttribute {
                        path: path.clone(),
                        attribute: "PhilipsWindowCenter",
                        detail: format!(
                            "Philips WindowCenter ({pwc}) disagrees with public WindowCenter ({wc})"
                        ),
                    });
                }
            }
            if let (Some(ww), Some(pww)) = (
                parsed_ww,
                read_philips_f64(PHILIPS_MR_WINDOW_WIDTH, "PhilipsWindowWidth")?,
            ) {
                let tol = ww.abs().max(1.0) * 1e-3;
                if (pww - ww).abs() > tol {
                    return Err(DicomError::InvalidAttribute {
                        path: path.clone(),
                        attribute: "PhilipsWindowWidth",
                        detail: format!(
                            "Philips WindowWidth ({pww}) disagrees with public WindowWidth ({ww})"
                        ),
                    });
                }
            }
        }

        let meta_ts = raw_meta.transfer_syntax().trim_end_matches(['\0', ' ']);
        if let Err(detail) = validate_mr_pixel_data(path, inner, &sop_class, Some(meta_ts)) {
            return Err(DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "PixelData",
                detail,
            });
        }
    }
    Ok(())
}

/// Validate staged derived Classic MR files against both the base Classic MR IOD rules and the
/// mode-specific scaling, padding, window, and RWVM invariants for `mode`.
pub fn validate_derived_classic_mr_files_for_mode(
    files: &[PathBuf],
    expected_study_uid: &str,
    mode: &DerivedOutputMode,
) -> Result<()> {
    validate_derived_classic_mr_files(files, expected_study_uid)?;
    let mut recounted_label_nonzero: usize = 0;
    let mut observed_label_comments: Vec<(PathBuf, String)> = Vec::new();
    for path in files {
        let obj = open_file(path).map_err(|source| DicomError::DicomRead {
            path: path.clone(),
            detail: source.to_string(),
        })?;
        match mode {
            DerivedOutputMode::IntensityImage { .. } => {
                let pad = obj
                    .element(tags::PIXEL_PADDING_VALUE)
                    .ok()
                    .and_then(|e| e.to_int::<u16>().ok());
                if pad != Some(0) {
                    return Err(DicomError::InvalidAttribute {
                        path: path.clone(),
                        attribute: "PixelPaddingValue",
                        detail: format!(
                            "IntensityImage output requires PixelPaddingValue = 0, got {pad:?}"
                        ),
                    });
                }
                if obj.element(tags::REAL_WORLD_VALUE_MAPPING_SEQUENCE).is_ok() {
                    return Err(DicomError::InvalidAttribute {
                        path: path.clone(),
                        attribute: "RealWorldValueMappingSequence",
                        detail:
                            "IntensityImage output must not include RealWorldValueMappingSequence"
                                .to_string(),
                    });
                }
                for (tag, name) in [
                    (tags::RESCALE_SLOPE, "RescaleSlope"),
                    (tags::RESCALE_INTERCEPT, "RescaleIntercept"),
                    (tags::WINDOW_CENTER, "WindowCenter"),
                    (tags::WINDOW_WIDTH, "WindowWidth"),
                ] {
                    if read_trimmed_str(&obj, tag).is_none() {
                        return Err(DicomError::InvalidAttribute {
                            path: path.clone(),
                            attribute: name,
                            detail: "missing required IntensityImage display/scaling attribute"
                                .to_string(),
                        });
                    }
                }
            }
            DerivedOutputMode::LabelMap {
                emit_voxel_count_comment,
                ..
            } => {
                let rs: Option<f64> =
                    read_trimmed_str(&obj, tags::RESCALE_SLOPE).and_then(|s| s.parse().ok());
                let ri: Option<f64> =
                    read_trimmed_str(&obj, tags::RESCALE_INTERCEPT).and_then(|s| s.parse().ok());
                if rs.map(|v| (v - 1.0).abs() > 1e-6).unwrap_or(true)
                    || ri.map(|v| v.abs() > 1e-6).unwrap_or(true)
                {
                    return Err(DicomError::InvalidAttribute {
                        path: path.clone(),
                        attribute: "RescaleSlope",
                        detail: format!(
                            "LabelMap output requires identity scaling (1/0), got slope={rs:?} intercept={ri:?}"
                        ),
                    });
                }
                if obj.element(tags::REAL_WORLD_VALUE_MAPPING_SEQUENCE).is_ok() {
                    return Err(DicomError::InvalidAttribute {
                        path: path.clone(),
                        attribute: "RealWorldValueMappingSequence",
                        detail: "LabelMap output must not include RealWorldValueMappingSequence"
                            .to_string(),
                    });
                }
                if read_trimmed_str(&obj, tags::WINDOW_CENTER).is_none()
                    || read_trimmed_str(&obj, tags::WINDOW_WIDTH).is_none()
                {
                    return Err(DicomError::InvalidAttribute {
                        path: path.clone(),
                        attribute: "WindowWidth",
                        detail: "LabelMap output requires WindowCenter and WindowWidth".to_string(),
                    });
                }
                if *emit_voxel_count_comment {
                    let comment =
                        read_trimmed_str(&obj, tags::IMAGE_COMMENTS).ok_or_else(|| {
                            DicomError::InvalidAttribute {
                                path: path.clone(),
                                attribute: "ImageComments",
                                detail: "missing required series-wide voxel count ImageComments"
                                    .to_string(),
                            }
                        })?;
                    if !comment.is_ascii() {
                        return Err(DicomError::InvalidAttribute {
                            path: path.clone(),
                            attribute: "ImageComments",
                            detail: "LabelMap ImageComments must be pure ASCII".to_string(),
                        });
                    }
                    let pixel_elem = obj.element(tags::PIXEL_DATA).map_err(|err| {
                        DicomError::InvalidAttribute {
                            path: path.clone(),
                            attribute: "PixelData",
                            detail: format!("missing PixelData for voxel recount: {err}"),
                        }
                    })?;
                    let pixel_bytes =
                        pixel_elem
                            .to_bytes()
                            .map_err(|err| DicomError::InvalidAttribute {
                                path: path.clone(),
                                attribute: "PixelData",
                                detail: format!(
                                    "failed reading PixelData for voxel recount: {err}"
                                ),
                            })?;
                    let (chunks, remainder) = pixel_bytes.as_chunks::<2>();
                    if !remainder.is_empty() {
                        return Err(DicomError::InvalidAttribute {
                            path: path.clone(),
                            attribute: "PixelData",
                            detail: format!(
                                "odd PixelData byte length {} cannot hold 16-bit labels",
                                pixel_bytes.len()
                            ),
                        });
                    }
                    for &[lo, hi] in chunks {
                        if u16::from_le_bytes([lo, hi]) > 0 {
                            recounted_label_nonzero += 1;
                        }
                    }
                    observed_label_comments.push((path.clone(), comment));
                }
            }
            DerivedOutputMode::QuantitativeMap { .. } => {
                if obj
                    .element(tags::REAL_WORLD_VALUE_MAPPING_SEQUENCE)
                    .is_err()
                {
                    return Err(DicomError::InvalidAttribute {
                        path: path.clone(),
                        attribute: "RealWorldValueMappingSequence",
                        detail: "QuantitativeMap output requires RealWorldValueMappingSequence"
                            .to_string(),
                    });
                }
            }
            DerivedOutputMode::BurnedInReport { .. } => {
                if read_trimmed_str(&obj, tags::BURNED_IN_ANNOTATION).as_deref() != Some("YES") {
                    return Err(DicomError::InvalidAttribute {
                        path: path.clone(),
                        attribute: "BurnedInAnnotation",
                        detail: "BurnedInReport output requires BurnedInAnnotation = YES"
                            .to_string(),
                    });
                }
                if read_trimmed_str(&obj, tags::QUALITY_CONTROL_IMAGE).as_deref() != Some("YES") {
                    return Err(DicomError::InvalidAttribute {
                        path: path.clone(),
                        attribute: "QualityControlImage",
                        detail: "BurnedInReport output requires QualityControlImage = YES"
                            .to_string(),
                    });
                }
                let rs: Option<f64> =
                    read_trimmed_str(&obj, tags::RESCALE_SLOPE).and_then(|s| s.parse().ok());
                let ri: Option<f64> =
                    read_trimmed_str(&obj, tags::RESCALE_INTERCEPT).and_then(|s| s.parse().ok());
                if rs.map(|v| (v - 1.0).abs() > 1e-6).unwrap_or(true)
                    || ri.map(|v| v.abs() > 1e-6).unwrap_or(true)
                {
                    return Err(DicomError::InvalidAttribute {
                        path: path.clone(),
                        attribute: "RescaleSlope",
                        detail: format!(
                            "BurnedInReport output requires identity scaling (1/0), got slope={rs:?} intercept={ri:?}"
                        ),
                    });
                }
                if obj.element(tags::REAL_WORLD_VALUE_MAPPING_SEQUENCE).is_ok() {
                    return Err(DicomError::InvalidAttribute {
                        path: path.clone(),
                        attribute: "RealWorldValueMappingSequence",
                        detail:
                            "BurnedInReport output must not include RealWorldValueMappingSequence"
                                .to_string(),
                    });
                }
            }
        }
    }
    if matches!(
        mode,
        DerivedOutputMode::LabelMap {
            emit_voxel_count_comment: true,
            ..
        }
    ) {
        let expected_comment = format_label_map_voxel_count_comment(recounted_label_nonzero);
        for (path, comment) in observed_label_comments {
            if comment != expected_comment {
                return Err(DicomError::InvalidAttribute {
                    path,
                    attribute: "ImageComments",
                    detail: format!(
                        "ImageComments '{comment}' disagrees with recounted series-wide summary '{expected_comment}'"
                    ),
                });
            }
        }
    }
    Ok(())
}

fn first_seq_item(object: &InMemDicomObject, tag: Tag) -> Option<&InMemDicomObject> {
    object.element(tag).ok()?.items()?.first()
}

fn format_ds_array(values: &[f64]) -> String {
    values
        .iter()
        .map(|v| format_ds(*v))
        .collect::<Vec<_>>()
        .join("\\")
}

fn read_finite_f64(object: &InMemDicomObject, tag: Tag) -> Option<f64> {
    let elem = object.element(tag).ok()?;
    let val = elem
        .to_float64()
        .ok()
        .or_else(|| read_trimmed_str(object, tag).and_then(|s| s.parse::<f64>().ok()))?;
    val.is_finite().then_some(val)
}

fn read_usize_attr(object: &InMemDicomObject, tag: Tag) -> Option<usize> {
    let elem = object.element(tag).ok()?;
    elem.to_int::<u32>()
        .ok()
        .and_then(|v| usize::try_from(v).ok())
        .or_else(|| read_trimmed_str(object, tag).and_then(|s| s.parse::<usize>().ok()))
}

fn read_clean_ds_or_format(object: &InMemDicomObject, tag: Tag, fallback: &[f64]) -> String {
    if let Some(raw) = read_trimmed_str(object, tag) {
        let parts: Vec<&str> = raw.split('\\').map(str::trim).collect();
        if parts.len() == fallback.len() && parts.iter().all(|p| !p.is_empty() && p.len() <= 16) {
            return parts.join("\\");
        }
    }
    format_ds_array(fallback)
}

/// Validate a Classic MR slice stack or (when `allow_enhanced_mr` is `true`) a single-stack 3D
/// Enhanced MR reference before invoking downstream converters or inference CLIs.
///
/// Rejects mixed SOP classes, multi-stack, multi-dynamic, mixed-echo-time, mixed-frame-type,
/// incomplete concatenation, duplicate-position, and uneven-spacing stacks fail-closed, returning
/// the validated slice/frame count on success.
///
/// # Errors
/// Returns [`DicomError`] if any file or frame fails integrity or geometry checks.
pub fn validate_reference_stack(paths: &[PathBuf], allow_enhanced_mr: bool) -> Result<usize> {
    if paths.is_empty() {
        return Err(DicomError::InvalidGeometry {
            reason: "reference slice list is empty".to_string(),
        });
    }
    let slices = load_and_validate_stack_with_options(paths, allow_enhanced_mr)?;
    Ok(slices.len())
}

/// Validate a multi-volume 4D diffusion MRI reference series (Classic MR or, when
/// `allow_enhanced_mr` is `true`, Enhanced MR), returning `(slices_per_volume, volume_count)`.
///
/// Rejects single-volume stacks (`nt < 2`), uneven/incomplete slice clusters across volumes,
/// mixed storage classes, or inconsistent intra-volume diffusion metadata fail-closed.
///
/// # Errors
/// Returns [`DicomError`] if the series is not a valid multi-volume 4D DWI stack.
pub fn validate_reference_4d_dwi_stack(
    paths: &[PathBuf],
    allow_enhanced_mr: bool,
) -> Result<(usize, usize)> {
    let volumes = load_and_validate_4d_dwi_volumes(paths, allow_enhanced_mr, None)?;
    let nt = volumes.len();
    let nz = volumes.first().map_or(0, |v| v.slices.len());
    Ok((nz, nt))
}

/// Validate a general 3D or 4D multi-frame / multi-echo / multi-TI / dynamic / cine / CEST MR
/// reference series (Classic MR or, when `allow_enhanced_mr` is `true`, Enhanced MR), returning
/// `(unique_spatial_slices, frames_per_slice)`.
///
/// Rejects mixed storage classes, conflicting study/series/patient/FoR identity, incomplete
/// multi-frame stacks where spatial planes have mismatched frame counts, and uneven slice spacing
/// fail-closed. Accepts single-slice (`nz == 1`) 2D+t stacks as well as ordinary 3D (`nt == 1`)
/// stacks.
///
/// # Errors
/// Returns [`DicomError`] if any file or frame fails integrity or geometry checks.
pub fn validate_reference_4d_multiframe_stack(
    paths: &[PathBuf],
    allow_enhanced_mr: bool,
) -> Result<(usize, usize)> {
    if paths.is_empty() {
        return Err(DicomError::InvalidGeometry {
            reason: "reference slice list is empty".to_string(),
        });
    }
    let (slices, nt) = load_and_validate_stack_inner(paths, allow_enhanced_mr, true)?;
    Ok((slices.len(), nt))
}

/// Source NIfTI and diffusion sidecar metadata used to verify exact 1-to-1 alignment between
/// 4D NIfTI volumes and source DICOM DWI frames before publishing derived Classic MR outputs.
#[derive(Debug, Clone, Copy)]
pub struct DwiVolumeMatchSpec<'a> {
    /// Original pre-processing 4D NIfTI volume produced by `dcm2niix` from the source DICOM stack.
    /// Used to verify exact pixel-content correspondence against source DICOM slices and to detect
    /// accidental volume permutations by the downstream denoising binary.
    pub input_4d: &'a NiftiVolume4d,
    /// Per-volume diffusion b-values (s/mm²) parsed from `dcm2niix`'s `.bval` sidecar.
    pub bvals: &'a [f64],
    /// Optional per-volume diffusion gradient directions in FSL image space parsed from
    /// `dcm2niix`'s `.bvec` sidecar (`3 x nt`, transposed to `[nt][3]`).
    pub bvecs: Option<&'a [[f64; 3]]>,
}

/// Strip per-volume diffusion and temporal-position tags from a source DWI slice before writing a
/// derived 3D scalar/parametric map (e.g. DTI FA/MD, NODDI ICVF/ODI) so the 3D map is not tagged
/// as a b=0 diffusion volume.
fn strip_stale_dwi_tags_for_3d_derived(object: &mut InMemDicomObject) {
    for tag in [
        tags::DIFFUSION_DIRECTIONALITY,
        tags::DIFFUSION_GRADIENT_DIRECTION_SEQUENCE,
        tags::DIFFUSION_B_VALUE,
        tags::DIFFUSION_GRADIENT_ORIENTATION,
        tags::DIFFUSION_B_MATRIX_SEQUENCE,
        tags::TEMPORAL_POSITION_IDENTIFIER,
        tags::NUMBER_OF_TEMPORAL_POSITIONS,
        tags::IMAGES_IN_ACQUISITION,
    ] {
        object.remove_element(tag);
    }
    if let Some(block) =
        find_private_creator_block(object, PHILIPS_IMAGING_GROUP, PHILIPS_IMAGING_DD_001)
    {
        object.remove_element(private_tag(
            PHILIPS_IMAGING_GROUP,
            block,
            PHILIPS_IMAGING_DIFFUSION_B_FACTOR,
        ));
    }
    if let Some(block) =
        find_private_creator_block(object, PHILIPS_MR_GROUP, PHILIPS_MR_IMAGING_DD_001)
    {
        for offset in [
            PHILIPS_MR_DIFFUSION_DIR_RL,
            PHILIPS_MR_DIFFUSION_DIR_AP,
            PHILIPS_MR_DIFFUSION_DIR_FH,
        ] {
            object.remove_element(private_tag(PHILIPS_MR_GROUP, block, offset));
        }
    }
}

/// Strip per-frame timing, echo, inversion, cardiac, acquisition, and diffusion tags from a
/// representative slice of a 4D multi-frame / multi-echo / multi-TI / dynamic / cine / CEST stack
/// before writing a derived 3D parametric map.
fn strip_stale_4d_multiframe_tags_for_3d_derived(object: &mut InMemDicomObject) {
    strip_stale_dwi_tags_for_3d_derived(object);
    for tag in [
        tags::INVERSION_TIME,
        tags::TRIGGER_TIME,
        tags::NOMINAL_INTERVAL,
        tags::CARDIAC_NUMBER_OF_IMAGES,
        tags::ACQUISITION_TIME,
        tags::ACQUISITION_NUMBER,
        tags::FRAME_REFERENCE_TIME,
    ] {
        object.remove_element(tag);
    }
}

/// Write a 3D derived volume (e.g. T1, MWF, rCBV, T1rho, R2*, PDFF, velocity, CEST MTRasym)
/// produced from a 4D multi-frame / multi-echo / multi-TI / dynamic / cine / CEST acquisition onto
/// the deduplicated unique spatial slice stack of `reference_paths`.
///
/// Strips stale per-frame timing, inversion, trigger, temporal-position, and diffusion tags so the
/// derived 3D parametric map is cleanly annotated as a single 3D spatial series. Supports both
/// Classic MR and Enhanced MR inputs, single-slice (`nz == 1`) 2D+t stacks, and all 3D
/// `DerivedOutputMode` variants.
///
/// # Errors
/// Returns [`DicomError`] if the reference stack is invalid or incomplete, `mode` is
/// `BurnedInReport`, files already exist, or on I/O failure.
pub fn write_derived_3d_from_4d_multiframe_classic_series_with_report(
    volume: &NiftiVolume,
    reference_paths: &[PathBuf],
    output_dir: &Path,
    series_index: usize,
    mode: &DerivedOutputMode,
    allow_enhanced_mr: bool,
) -> Result<DerivedSeriesReport> {
    if reference_paths.is_empty() {
        return Err(DicomError::InvalidGeometry {
            reason: "reference slice list is empty".to_string(),
        });
    }
    let (mut slices, _nt) =
        load_and_validate_stack_inner(reference_paths, allow_enhanced_mr, true)?;
    for slice in &mut slices {
        strip_stale_4d_multiframe_tags_for_3d_derived(&mut slice.object);
    }
    write_derived_classic_series_from_slices(volume, slices, output_dir, series_index, mode, None)
}

/// Write a 3D derived volume (e.g. DTI FA/MD/AD or NODDI ICVF/ODI/ISOVF) produced from a 4D DWI
/// acquisition onto the unique spatial slice stack of the first validated 4D DWI volume.
///
/// Strips per-volume diffusion and temporal-position tags so the derived 3D parametric map is not
/// mislabeled as a b=0 DWI volume. Supports both Classic MR and Enhanced MR 4D DWI inputs and all
/// 3D `DerivedOutputMode` variants (`IntensityImage`, `QuantitativeMap`, `LabelMap`).
///
/// # Errors
/// Returns [`DicomError`] if the reference 4D DWI stack is invalid, `mode` is `BurnedInReport`,
/// files already exist, or on I/O failure.
#[allow(clippy::too_many_arguments)]
pub fn write_derived_3d_from_4d_dwi_classic_series_with_report(
    volume: &NiftiVolume,
    reference_paths: &[PathBuf],
    match_spec: &DwiVolumeMatchSpec<'_>,
    output_dir: &Path,
    series_index: usize,
    mode: &DerivedOutputMode,
    allow_enhanced_mr: bool,
) -> Result<DerivedSeriesReport> {
    let mut dwi_volumes =
        load_and_validate_4d_dwi_volumes(reference_paths, allow_enhanced_mr, Some(match_spec))?;
    let first_vol = dwi_volumes
        .drain(..)
        .next()
        .ok_or_else(|| DicomError::InvalidGeometry {
            reason: "4D DWI reference stack contained no volumes".to_string(),
        })?;
    let slices: Vec<ValidatedSourceSlice> = first_vol
        .slices
        .into_iter()
        .map(|mut e| {
            strip_stale_dwi_tags_for_3d_derived(&mut e.slice.object);
            e.slice
        })
        .collect();
    write_derived_classic_series_from_slices(volume, slices, output_dir, series_index, mode, None)
}

/// Write a 4D diffusion MRI NIfTI volume `(nx, ny, nz, nt)` back onto its validated multi-volume
/// Classic MR or Enhanced MR DWI reference stack as `nt * nz` derived Classic MR slices
/// (`S{series_index:02}_IM_0001.dcm ..`), using one series-wide linear rescale and display window
/// while preserving per-volume diffusion metadata (`DiffusionBValue`, `DiffusionDirectionality`,
/// `DiffusionGradientOrientation`, `AcquisitionNumber`) and sequential `TemporalPositionIdentifier`.
///
/// Uses `match_spec` (the pre-processing 4D NIfTI plus `.bval` and optional `.bvec` sidecars) to:
/// 1. Filter Philips derived `ISOTROPIC` trace volumes when `dcm2niix` stripped them.
/// 2. Match each NIfTI volume to its unique source DICOM volume using b-value, `.bvec` direction
///    (when present), and uncompressed pixel-content correlation — failing closed on missing
///    b-values, mismatches, or ambiguous ties across distinct gradient directions.
/// 3. Verify that the denoised `volume` preserves `match_spec.input_4d` volume ordering (catching
///    swapped volumes at equal b-value).
/// 4. Reject any volume containing in-bounds non-finite (`NaN`/`Inf`) voxels or `< 50%` spatial
///    coverage.
///
/// # Errors
/// Returns [`DicomError`] if `mode` is not [`DerivedOutputMode::IntensityImage`], the reference
/// stack or 4D NIfTI geometry is invalid, volume-to-gradient matching fails, any volume contains
/// non-finite in-bounds voxels, or output files already exist.
#[allow(clippy::too_many_arguments)]
pub fn write_derived_4d_dwi_classic_series_with_report(
    volume: &NiftiVolume4d,
    reference_paths: &[PathBuf],
    match_spec: &DwiVolumeMatchSpec<'_>,
    output_dir: &Path,
    series_index: usize,
    mode: &DerivedOutputMode,
    allow_enhanced_mr: bool,
) -> Result<DerivedSeriesReport> {
    write_derived_4d_dwi_classic_series_with_report_inner(
        volume,
        reference_paths,
        match_spec,
        output_dir,
        series_index,
        mode,
        allow_enhanced_mr,
        None,
    )
}

/// Write a 4D diffusion MRI NIfTI volume back onto its validated multi-volume reference stack with
/// an explicit [`DerivedTimestamp`] (interpreted in the source series' `TimezoneOffsetFromUTC`
/// when present, or local time when absent) stamped across every written slice.
///
/// # Errors
/// Returns [`DicomError`] if `mode` is not [`DerivedOutputMode::IntensityImage`], the reference
/// stack or 4D NIfTI geometry is invalid, `TimezoneOffsetFromUTC` is malformed or conflicting,
/// volume-to-gradient matching fails, any volume contains non-finite in-bounds voxels, or output
/// files already exist.
#[allow(clippy::too_many_arguments)]
pub fn write_derived_4d_dwi_classic_series_with_report_and_timestamp(
    volume: &NiftiVolume4d,
    reference_paths: &[PathBuf],
    match_spec: &DwiVolumeMatchSpec<'_>,
    output_dir: &Path,
    series_index: usize,
    mode: &DerivedOutputMode,
    allow_enhanced_mr: bool,
    timestamp: &DerivedTimestamp,
) -> Result<DerivedSeriesReport> {
    write_derived_4d_dwi_classic_series_with_report_inner(
        volume,
        reference_paths,
        match_spec,
        output_dir,
        series_index,
        mode,
        allow_enhanced_mr,
        Some(timestamp),
    )
}

#[allow(clippy::too_many_arguments)]
fn write_derived_4d_dwi_classic_series_with_report_inner(
    volume: &NiftiVolume4d,
    reference_paths: &[PathBuf],
    match_spec: &DwiVolumeMatchSpec<'_>,
    output_dir: &Path,
    series_index: usize,
    mode: &DerivedOutputMode,
    allow_enhanced_mr: bool,
    explicit_timestamp: Option<&DerivedTimestamp>,
) -> Result<DerivedSeriesReport> {
    let DerivedOutputMode::IntensityImage {
        series_description,
        image_type,
        derivation_description,
    } = mode
    else {
        return Err(DicomError::InvalidGeometry {
            reason: "write_derived_4d_dwi_classic_series_with_report requires DerivedOutputMode::IntensityImage"
                .to_string(),
        });
    };

    let (nx_out, ny_out, nz_out, nt_nifti) = volume.shape();
    let (nx_in, ny_in, nz_in, nt_in) = match_spec.input_4d.shape();
    if nt_in != nt_nifti || (nx_out, ny_out, nz_out) != (nx_in, ny_in, nz_in) {
        return Err(DicomError::InvalidGeometry {
            reason: format!(
                "4D DWI output shape ({nx_out}, {ny_out}, {nz_out}, {nt_nifti}) disagrees with pre-processing input 4D NIfTI shape ({nx_in}, {ny_in}, {nz_in}, {nt_in})"
            ),
        });
    }
    if match_spec.bvals.len() != nt_nifti {
        return Err(DicomError::InvalidGeometry {
            reason: format!(
                "bval count ({}) disagrees with 4D DWI NIfTI volume count ({nt_nifti})",
                match_spec.bvals.len()
            ),
        });
    }
    if let Some(bvecs) = match_spec.bvecs {
        if bvecs.len() != nt_nifti {
            return Err(DicomError::InvalidGeometry {
                reason: format!(
                    "bvec count ({}) disagrees with 4D DWI NIfTI volume count ({nt_nifti})",
                    bvecs.len()
                ),
            });
        }
    }

    let dwi_volumes =
        load_and_validate_4d_dwi_volumes(reference_paths, allow_enhanced_mr, Some(match_spec))?;
    if dwi_volumes.len() != nt_nifti {
        return Err(DicomError::InvalidGeometry {
            reason: format!(
                "4D DWI NIfTI volume count ({nt_nifti}) disagrees with source DICOM volume count ({})",
                dwi_volumes.len()
            ),
        });
    }

    verify_denoised_dwi_output_matches_input_order(volume, match_spec.input_4d, &dwi_volumes)?;

    let source_timezone = resolve_source_timezone_offset(
        dwi_volumes
            .iter()
            .flat_map(|v| v.slices.iter())
            .map(|e| &e.slice),
    )?;
    let (derived_timestamp, tz_basis) =
        resolve_derived_timestamp(source_timezone.as_ref(), explicit_timestamp);
    let validated_tz = source_timezone.as_ref().map(|(raw, _)| raw.as_str());

    let nz = dwi_volumes[0].slices.len();
    let total_slices = nt_nifti
        .checked_mul(nz)
        .ok_or_else(|| DicomError::InvalidGeometry {
            reason: "4D DWI output slice count overflow".to_string(),
        })?;

    let mut total_voxels = 0usize;
    let mut in_bounds_voxels = 0usize;
    let mut valid_voxels = 0usize;
    let mut invalid_in_bounds_voxels = 0usize;
    let mut nonzero_voxels = 0usize;
    let mut raw_slices: Vec<Vec<Option<f32>>> = Vec::with_capacity(total_slices);
    let mut all_finite: Vec<f32> = Vec::new();

    for (t, dwi_vol) in dwi_volumes.iter().enumerate() {
        let vol3 = volume.volume(t)?;
        let mut vol_total = 0usize;
        let mut vol_in_bounds = 0usize;
        let mut vol_valid = 0usize;
        let mut vol_invalid_in_bounds = 0usize;
        for entry in &dwi_vol.slices {
            let slice = &entry.slice;
            let mut buf = Vec::with_capacity(slice.plane.rows * slice.plane.columns);
            for row in 0..slice.plane.rows {
                for col in 0..slice.plane.columns {
                    total_voxels += 1;
                    vol_total += 1;
                    let lps = slice.plane.pixel_position_lps(slice.position_lps, row, col);
                    let in_grid = vol3.sample_nearest_lps(lps);
                    if in_grid.is_some() {
                        in_bounds_voxels += 1;
                        vol_in_bounds += 1;
                    }
                    let val = vol3.sample_trilinear_lps(lps);
                    match val {
                        Some(v) if v.is_finite() => {
                            valid_voxels += 1;
                            vol_valid += 1;
                            if v != 0.0 {
                                nonzero_voxels += 1;
                            }
                            all_finite.push(v);
                            buf.push(Some(v));
                        }
                        _ => {
                            if in_grid.is_some() {
                                invalid_in_bounds_voxels += 1;
                                vol_invalid_in_bounds += 1;
                            }
                            buf.push(None);
                        }
                    }
                }
            }
            raw_slices.push(buf);
        }
        if vol_invalid_in_bounds > 0 {
            return Err(DicomError::InvalidGeometry {
                reason: format!(
                    "4D DWI volume {t} contains {vol_invalid_in_bounds} non-finite (NaN/Inf) in-bounds voxel(s); refusing to publish corrupted volume as padding"
                ),
            });
        }
        if vol_valid == 0 || vol_in_bounds.saturating_mul(2) < vol_total {
            return Err(DicomError::InvalidGeometry {
                reason: format!(
                    "4D DWI volume {t} has insufficient in-bounds finite coverage ({vol_valid}/{vol_total} valid, {vol_in_bounds}/{vol_total} in-bounds)"
                ),
            });
        }
    }

    let rescale = QuantitativeRescale::dynamic_from_finite(all_finite.iter().copied())?;
    let window = intensity_window_from_finite(&all_finite);
    let pixel_slices = raw_slices
        .into_iter()
        .map(|row_vals| {
            row_vals
                .into_iter()
                .map(|v| rescale.encode(v))
                .collect::<Result<Vec<u16>>>()
        })
        .collect::<Result<Vec<Vec<u16>>>>()?;
    let slope = rescale.slope;
    let intercept = rescale.intercept;

    if dwi_volumes.iter().flat_map(|v| &v.slices).any(|s| {
        find_private_creator_block(&s.slice.object, PHILIPS_MR_GROUP, PHILIPS_MR_IMAGING_DD_001)
            .is_some()
    }) {
        let philips_scale = (1.0 / slope) as f32;
        let philips_intercept = intercept as f32;
        if !philips_scale.is_finite() || philips_scale <= 0.0 || !philips_intercept.is_finite() {
            return Err(DicomError::Scaling {
                reason: format!(
                    "rescale (slope={slope}, intercept={intercept}) cannot be represented as finite f32 Philips private scaling"
                ),
            });
        }
    }

    fs::create_dir_all(output_dir).map_err(|source| DicomError::Io {
        action: "creating derived DICOM directory",
        path: output_dir.to_path_buf(),
        source,
    })?;

    let new_series_uid = new_uid();
    let identity_summary = format_series_identity_summary(
        &dwi_volumes[0].slices[0].slice.object,
        &new_series_uid,
        &derived_timestamp,
        &tz_basis,
    );
    let mut created_files: Vec<PathBuf> = Vec::with_capacity(total_slices);
    let mut flat_entries: Vec<(usize, usize, DwiSliceEntry)> = Vec::with_capacity(total_slices);
    for (t, dwi_vol) in dwi_volumes.into_iter().enumerate() {
        for (k, entry) in dwi_vol.slices.into_iter().enumerate() {
            flat_entries.push((t, k, entry));
        }
    }

    let write_result: Result<()> = (|| {
        for (flat_idx, ((t, k, entry), pixels)) in
            flat_entries.into_iter().zip(pixel_slices).enumerate()
        {
            let source_item = build_source_image_sequence_item(&entry.slice);
            let mut object = entry.slice.object;
            strip_stale_source_tags(&mut object);

            let new_sop_uid = new_uid();
            put_str(
                &mut object,
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            );
            put_str(&mut object, tags::SOP_INSTANCE_UID, VR::UI, &new_sop_uid);
            put_str(
                &mut object,
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                &new_series_uid,
            );
            put_str(&mut object, tags::IMAGE_TYPE, VR::CS, image_type);
            stamp_derived_timestamp(&mut object, &derived_timestamp, validated_tz);
            put_str(
                &mut object,
                tags::SERIES_DESCRIPTION,
                VR::LO,
                series_description,
            );
            put_str(
                &mut object,
                tags::DERIVATION_DESCRIPTION,
                VR::ST,
                derivation_description,
            );
            put_str(
                &mut object,
                tags::INSTANCE_NUMBER,
                VR::IS,
                (flat_idx + 1).to_string(),
            );
            put_str(
                &mut object,
                tags::SLICE_LOCATION,
                VR::DS,
                format_ds(entry.slice.projection),
            );
            put_str(
                &mut object,
                tags::TEMPORAL_POSITION_IDENTIFIER,
                VR::IS,
                (t + 1).to_string(),
            );
            put_str(
                &mut object,
                tags::NUMBER_OF_TEMPORAL_POSITIONS,
                VR::IS,
                nt_nifti.to_string(),
            );
            if let Some(acq) = entry.acquisition_number {
                put_str(
                    &mut object,
                    tags::ACQUISITION_NUMBER,
                    VR::IS,
                    acq.to_string(),
                );
            }
            if let Some(bval) = entry.b_value {
                object.put_element(DataElement::new(
                    tags::DIFFUSION_B_VALUE,
                    VR::FD,
                    PrimitiveValue::from(bval),
                ));
            }
            if let Some(ref dir_code) = entry.directionality {
                put_str(
                    &mut object,
                    tags::DIFFUSION_DIRECTIONALITY,
                    VR::CS,
                    dir_code,
                );
            }
            if let Some(grad) = entry.grad_ori {
                object.put_element(DataElement::new(
                    tags::DIFFUSION_GRADIENT_ORIENTATION,
                    VR::FD,
                    PrimitiveValue::F64(grad.to_vec().into()),
                ));
            }
            if object.element(tags::ECHO_TIME).is_err() {
                put_str(&mut object, tags::ECHO_TIME, VR::DS, "");
            }
            ensure_classic_mr_required_tags(&mut object);

            object.put_element(DataElement::new(
                tags::SOURCE_IMAGE_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![source_item]),
            ));
            put_u16(&mut object, tags::PIXEL_PADDING_VALUE, 0);
            put_u16(&mut object, tags::BITS_ALLOCATED, 16);
            put_u16(&mut object, tags::BITS_STORED, 16);
            put_u16(&mut object, tags::HIGH_BIT, 15);
            put_u16(&mut object, tags::PIXEL_REPRESENTATION, 0);
            put_u16(&mut object, tags::SAMPLES_PER_PIXEL, 1);
            put_str(
                &mut object,
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            );
            put_str(&mut object, tags::RESCALE_SLOPE, VR::DS, format_ds(slope));
            put_str(
                &mut object,
                tags::RESCALE_INTERCEPT,
                VR::DS,
                format_ds(intercept),
            );
            put_str(&mut object, tags::RESCALE_TYPE, VR::LO, "US");
            put_str(&mut object, tags::WINDOW_CENTER, VR::DS, &window.0);
            put_str(&mut object, tags::WINDOW_WIDTH, VR::DS, &window.1);

            update_philips_derived_metadata(
                &mut object,
                k + 1,
                nz,
                slope,
                intercept,
                Some((window.0.as_str(), window.1.as_str())),
            )?;

            object.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(pixels.into()),
            ));

            let file = object
                .with_meta(
                    FileMetaTableBuilder::new()
                        .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                        .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                        .media_storage_sop_instance_uid(&new_sop_uid),
                )
                .map_err(|err| DicomError::DicomWrite {
                    path: output_dir.to_path_buf(),
                    detail: err.to_string(),
                })?;

            let out_path = output_dir.join(derived_filename(series_index, flat_idx + 1));
            let out_file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&out_path)
                .map_err(|err| {
                    if err.kind() == io::ErrorKind::AlreadyExists {
                        DicomError::OutputNotEmpty {
                            path: out_path.clone(),
                        }
                    } else {
                        DicomError::Io {
                            action: "creating derived 4D DWI DICOM file",
                            path: out_path.clone(),
                            source: err,
                        }
                    }
                })?;
            created_files.push(out_path.clone());
            file.write_all(BufWriter::new(out_file))
                .map_err(|err| DicomError::DicomWrite {
                    path: out_path,
                    detail: err.to_string(),
                })?;
        }
        Ok(())
    })();

    if let Err(err) = write_result {
        for owned in &created_files {
            let _ = fs::remove_file(owned);
        }
        return Err(err);
    }

    emit_series_identity_summary(&identity_summary);

    Ok(DerivedSeriesReport {
        files: created_files,
        series_instance_uid: new_series_uid,
        total_voxels,
        in_bounds_voxels,
        valid_voxels,
        invalid_in_bounds_voxels,
        nonzero_voxels,
    })
}

struct StackGeometryTracker {
    expected_dims: Option<(usize, usize)>,
    min_row_dir: Option<[f64; 3]>,
    max_row_dir: Option<[f64; 3]>,
    min_col_dir: Option<[f64; 3]>,
    max_col_dir: Option<[f64; 3]>,
    min_row_sp: Option<f64>,
    max_row_sp: Option<f64>,
    min_col_sp: Option<f64>,
    max_col_sp: Option<f64>,
}

impl StackGeometryTracker {
    fn new() -> Self {
        Self {
            expected_dims: None,
            min_row_dir: None,
            max_row_dir: None,
            min_col_dir: None,
            max_col_dir: None,
            min_row_sp: None,
            max_row_sp: None,
            min_col_sp: None,
            max_col_sp: None,
        }
    }

    fn record(
        &mut self,
        path: &Path,
        rows: usize,
        columns: usize,
        row_dir: [f64; 3],
        col_dir: [f64; 3],
        spacing: [f64; 2],
    ) -> Result<()> {
        match self.expected_dims {
            Some(prev) if prev != (rows, columns) => {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "slice '{}' dimensions ({rows}x{columns}) differ from series ({}x{})",
                        path.display(),
                        prev.0,
                        prev.1
                    ),
                });
            }
            None => self.expected_dims = Some((rows, columns)),
            _ => {}
        }
        let mut lo_r = self.min_row_dir.unwrap_or(row_dir);
        let mut hi_r = self.max_row_dir.unwrap_or(row_dir);
        let mut lo_c = self.min_col_dir.unwrap_or(col_dir);
        let mut hi_c = self.max_col_dir.unwrap_or(col_dir);
        for axis in 0..3 {
            lo_r[axis] = lo_r[axis].min(row_dir[axis]);
            hi_r[axis] = hi_r[axis].max(row_dir[axis]);
            lo_c[axis] = lo_c[axis].min(col_dir[axis]);
            hi_c[axis] = hi_c[axis].max(col_dir[axis]);
        }
        self.min_row_dir = Some(lo_r);
        self.max_row_dir = Some(hi_r);
        self.min_col_dir = Some(lo_c);
        self.max_col_dir = Some(hi_c);
        let lo_rs = self.min_row_sp.map_or(spacing[0], |v| v.min(spacing[0]));
        let hi_rs = self.max_row_sp.map_or(spacing[0], |v| v.max(spacing[0]));
        let lo_cs = self.min_col_sp.map_or(spacing[1], |v| v.min(spacing[1]));
        let hi_cs = self.max_col_sp.map_or(spacing[1], |v| v.max(spacing[1]));
        self.min_row_sp = Some(lo_rs);
        self.max_row_sp = Some(hi_rs);
        self.min_col_sp = Some(lo_cs);
        self.max_col_sp = Some(hi_cs);
        let ori_spread = (0..3)
            .map(|i| (hi_r[i] - lo_r[i]).max(hi_c[i] - lo_c[i]))
            .fold(0.0_f64, f64::max);
        if ori_spread > ORIENTATION_TOLERANCE
            || (hi_rs - lo_rs) > PIXEL_SPACING_TOLERANCE_MM
            || (hi_cs - lo_cs) > PIXEL_SPACING_TOLERANCE_MM
        {
            return Err(DicomError::InvalidGeometry {
                reason: format!(
                    "slice '{}' plane geometry differs from series",
                    path.display()
                ),
            });
        }
        Ok(())
    }
}

fn load_and_validate_stack_with_options(
    paths: &[PathBuf],
    allow_enhanced_mr: bool,
) -> Result<Vec<ValidatedSourceSlice>> {
    let (slices, _nt) = load_and_validate_stack_inner(paths, allow_enhanced_mr, false)?;
    Ok(slices)
}

fn load_and_validate_stack_inner(
    paths: &[PathBuf],
    allow_enhanced_mr: bool,
    deduplicate_4d_frames: bool,
) -> Result<(Vec<ValidatedSourceSlice>, usize)> {
    let mut loaded = Vec::with_capacity(paths.len());
    let mut seen_sops: BTreeSet<String> = BTreeSet::new();
    let mut geom = StackGeometryTracker::new();
    let mut expected_sop_class: Option<String> = None;
    let mut expected_series: Option<String> = None;
    let mut expected_study: Option<String> = None;
    let mut expected_for: Option<String> = None;
    let mut expected_patient: Option<PatientIdentity> = None;
    let mut expected_stack_id: Option<Option<String>> = None;
    let mut expected_temporal_pos: Option<Option<String>> = None;
    let mut expected_effective_te: Option<Option<f64>> = None;
    let mut expected_echo_number: Option<Option<String>> = None;
    let mut expected_frame_type: Option<Option<String>> = None;
    let mut expected_concat_uid: Option<String> = None;
    let mut expected_concat_source_sop: Option<Option<String>> = None;
    let mut expected_concat_total: Option<usize> = None;
    // Map InConcatenationNumber -> (ConcatenationFrameOffsetNumber, NumberOfFrames)
    let mut seen_concat_parts: BTreeMap<usize, (usize, usize)> = BTreeMap::new();
    let mut saw_non_concat_enhanced = false;

    for (input_index, path) in paths.iter().enumerate() {
        let raw_meta = read_raw_part10_meta(path)?.ok_or_else(|| DicomError::InvalidAttribute {
            path: path.clone(),
            attribute: "FileMetaInformation",
            detail: "source DICOM is missing a valid Part 10 DICM file meta header".to_string(),
        })?;
        let obj = open_file(path).map_err(|err| DicomError::DicomRead {
            path: path.clone(),
            detail: err.to_string(),
        })?;
        let inner: &InMemDicomObject = &obj;
        let sop_class = read_trimmed_str(inner, tags::SOP_CLASS_UID).ok_or_else(|| {
            DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "SOPClassUID",
                detail: "missing or empty".to_string(),
            }
        })?;
        let is_enhanced = if sop_class == CLASSIC_MR_IMAGE_STORAGE {
            false
        } else if allow_enhanced_mr && sop_class == ENHANCED_MR_IMAGE_STORAGE {
            true
        } else {
            return Err(DicomError::UnsupportedSopClass {
                path: path.clone(),
                sop_class,
            });
        };
        match &expected_sop_class {
            Some(prev) if prev != &sop_class => {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "cannot mix SOP Class UIDs within reference stack: {prev} vs {sop_class}"
                    ),
                });
            }
            None => expected_sop_class = Some(sop_class.clone()),
            _ => {}
        }
        let meta_ts = raw_meta.transfer_syntax().trim_end_matches(['\0', ' ']);
        if let Err(detail) = validate_mr_pixel_data(path, inner, &sop_class, Some(meta_ts)) {
            return Err(DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "PixelData",
                detail,
            });
        }
        let meta_class = raw_meta
            .media_storage_sop_class_uid()
            .trim_end_matches(['\0', ' ']);
        if meta_class != sop_class {
            return Err(DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "MediaStorageSOPClassUID",
                detail: format!("file meta '{meta_class}' disagrees with dataset '{sop_class}'"),
            });
        }
        let sop_uid = read_trimmed_str(inner, tags::SOP_INSTANCE_UID).ok_or_else(|| {
            DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "SOPInstanceUID",
                detail: "missing or empty".to_string(),
            }
        })?;
        let meta_sop = raw_meta
            .media_storage_sop_instance_uid()
            .trim_end_matches(['\0', ' ']);
        if meta_sop != sop_uid {
            return Err(DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "MediaStorageSOPInstanceUID",
                detail: format!("file meta '{meta_sop}' disagrees with dataset '{sop_uid}'"),
            });
        }
        if !seen_sops.insert(sop_uid.clone()) {
            return Err(DicomError::InvalidGeometry {
                reason: format!("duplicate source SOPInstanceUID '{sop_uid}' in reference stack"),
            });
        }
        let series_uid = read_trimmed_str(inner, tags::SERIES_INSTANCE_UID).ok_or_else(|| {
            DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "SeriesInstanceUID",
                detail: "missing or empty".to_string(),
            }
        })?;
        let study_uid = read_trimmed_str(inner, tags::STUDY_INSTANCE_UID).ok_or_else(|| {
            DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "StudyInstanceUID",
                detail: "missing or empty".to_string(),
            }
        })?;
        let for_uid = read_trimmed_str(inner, tags::FRAME_OF_REFERENCE_UID).ok_or_else(|| {
            DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "FrameOfReferenceUID",
                detail: "missing or empty".to_string(),
            }
        })?;

        match &expected_series {
            Some(prev) if prev != &series_uid => {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "multiple SeriesInstanceUIDs in reference stack: {prev} vs {series_uid}"
                    ),
                });
            }
            None => expected_series = Some(series_uid),
            _ => {}
        }
        match &expected_study {
            Some(prev) if prev != &study_uid => {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "multiple StudyInstanceUIDs in reference stack: {prev} vs {study_uid}"
                    ),
                });
            }
            None => expected_study = Some(study_uid),
            _ => {}
        }
        match &expected_for {
            Some(prev) if prev != &for_uid => {
                return Err(DicomError::InvalidGeometry {
                    reason: "mixed FrameOfReferenceUID values within reference stack".to_string(),
                });
            }
            None => expected_for = Some(for_uid),
            _ => {}
        }
        let patient_identity = extract_patient_identity(inner);
        match &expected_patient {
            Some(prev) if prev != &patient_identity => {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "conflicting patient identity within reference stack ({:?}/{:?} vs {:?}/{:?})",
                        prev.patient_id,
                        prev.issuer_of_patient_id,
                        patient_identity.patient_id,
                        patient_identity.issuer_of_patient_id
                    ),
                });
            }
            None => expected_patient = Some(patient_identity),
            _ => {}
        }

        let rows = inner
            .element(tags::ROWS)
            .ok()
            .and_then(|el| el.to_int::<u16>().ok())
            .map(usize::from)
            .filter(|&v| v > 0)
            .ok_or_else(|| DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "Rows",
                detail: "missing or zero".to_string(),
            })?;
        let columns = inner
            .element(tags::COLUMNS)
            .ok()
            .and_then(|el| el.to_int::<u16>().ok())
            .map(usize::from)
            .filter(|&v| v > 0)
            .ok_or_else(|| DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "Columns",
                detail: "missing or zero".to_string(),
            })?;

        if !is_enhanced {
            let iop = read_fixed_floats::<6>(inner, tags::IMAGE_ORIENTATION_PATIENT).ok_or_else(
                || DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "ImageOrientationPatient",
                    detail: "missing or invalid".to_string(),
                },
            )?;
            let row_dir = [iop[0], iop[1], iop[2]];
            let col_dir = [iop[3], iop[4], iop[5]];
            if (norm(row_dir) - 1.0).abs() > ORIENTATION_TOLERANCE
                || (norm(col_dir) - 1.0).abs() > ORIENTATION_TOLERANCE
                || dot(row_dir, col_dir).abs() > ORIENTATION_TOLERANCE
            {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "non-orthonormal ImageOrientationPatient in '{}'",
                        path.display()
                    ),
                });
            }

            let spacing = read_fixed_floats::<2>(inner, tags::PIXEL_SPACING)
                .filter(|s| s[0] > 0.0 && s[1] > 0.0)
                .ok_or_else(|| DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "PixelSpacing",
                    detail: "missing or non-positive".to_string(),
                })?;
            let pos =
                read_fixed_floats::<3>(inner, tags::IMAGE_POSITION_PATIENT).ok_or_else(|| {
                    DicomError::InvalidAttribute {
                        path: path.clone(),
                        attribute: "ImagePositionPatient",
                        detail: "missing or invalid".to_string(),
                    }
                })?;

            let plane = PlaneGeometry {
                rows,
                columns,
                row_direction: row_dir,
                column_direction: col_dir,
                row_spacing_mm: spacing[0],
                column_spacing_mm: spacing[1],
            };
            geom.record(path, rows, columns, row_dir, col_dir, spacing)?;

            let mut template = obj.into_inner();
            template.remove_element(tags::PIXEL_DATA);
            loaded.push(ValidatedSourceSlice {
                input_index,
                source_path: path.clone(),
                object: template,
                source_sop_class_uid: sop_class,
                sop_instance_uid: sop_uid,
                referenced_frame_number: None,
                plane,
                position_lps: pos,
                projection: 0.0,
            });
            continue;
        }

        // Enhanced MR Image Storage: unpack validated single-stack 3D frames into clean Classic MR
        // per-frame templates carrying exact per-frame geometry and 1-based ReferencedFrameNumber.
        let has_concat_attrs = inner.element(tags::CONCATENATION_UID).is_ok()
            || inner.element(tags::IN_CONCATENATION_NUMBER).is_ok()
            || inner.element(tags::IN_CONCATENATION_TOTAL_NUMBER).is_ok()
            || inner
                .element(tags::SOP_INSTANCE_UID_OF_CONCATENATION_SOURCE)
                .is_ok()
            || inner
                .element(tags::CONCATENATION_FRAME_OFFSET_NUMBER)
                .is_ok();
        let num_frames = read_trimmed_str(inner, tags::NUMBER_OF_FRAMES)
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|&n| n > 0)
            .ok_or_else(|| DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "NumberOfFrames",
                detail: "missing or non-positive".to_string(),
            })?;

        if has_concat_attrs {
            if saw_non_concat_enhanced {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "Enhanced MR '{}' mixes concatenated and non-concatenated instances in one reference stack",
                        path.display()
                    ),
                });
            }
            let concat_uid = read_trimmed_str(inner, tags::CONCATENATION_UID).ok_or_else(|| {
                DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "ConcatenationUID",
                    detail: "concatenated Enhanced MR instance is missing ConcatenationUID"
                        .to_string(),
                }
            })?;
            let concat_total = read_usize_attr(inner, tags::IN_CONCATENATION_TOTAL_NUMBER)
                .filter(|&n| n >= 1)
                .ok_or_else(|| DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "InConcatenationTotalNumber",
                    detail: "concatenated Enhanced MR instance is missing positive InConcatenationTotalNumber"
                        .to_string(),
                })?;
            let concat_num = read_usize_attr(inner, tags::IN_CONCATENATION_NUMBER)
                .filter(|&n| n >= 1 && n <= concat_total)
                .ok_or_else(|| DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "InConcatenationNumber",
                    detail: format!(
                        "concatenated Enhanced MR instance InConcatenationNumber must be in 1..={concat_total}"
                    ),
                })?;
            let frame_offset = read_usize_attr(inner, tags::CONCATENATION_FRAME_OFFSET_NUMBER)
                .ok_or_else(|| DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "ConcatenationFrameOffsetNumber",
                    detail: "concatenated Enhanced MR instance is missing ConcatenationFrameOffsetNumber"
                        .to_string(),
                })?;
            let concat_source_sop =
                read_trimmed_str(inner, tags::SOP_INSTANCE_UID_OF_CONCATENATION_SOURCE);
            match &expected_concat_uid {
                Some(prev) if prev != &concat_uid => {
                    return Err(DicomError::InvalidGeometry {
                        reason: format!(
                            "Enhanced MR '{}' has conflicting ConcatenationUID '{concat_uid}' (expected '{prev}')",
                            path.display()
                        ),
                    });
                }
                None => expected_concat_uid = Some(concat_uid),
                _ => {}
            }
            match &expected_concat_source_sop {
                Some(prev) if prev != &concat_source_sop => {
                    return Err(DicomError::InvalidGeometry {
                        reason: format!(
                            "Enhanced MR '{}' has conflicting SOPInstanceUIDOfConcatenationSource ({prev:?} vs {concat_source_sop:?})",
                            path.display()
                        ),
                    });
                }
                None => expected_concat_source_sop = Some(concat_source_sop),
                _ => {}
            }
            match expected_concat_total {
                Some(prev) if prev != concat_total => {
                    return Err(DicomError::InvalidGeometry {
                        reason: format!(
                            "Enhanced MR '{}' has conflicting InConcatenationTotalNumber {concat_total} (expected {prev})",
                            path.display()
                        ),
                    });
                }
                None => expected_concat_total = Some(concat_total),
                _ => {}
            }
            if seen_concat_parts
                .insert(concat_num, (frame_offset, num_frames))
                .is_some()
            {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "duplicate Enhanced MR concatenation part {concat_num} in reference stack"
                    ),
                });
            }
        } else {
            if expected_concat_uid.is_some() {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "Enhanced MR '{}' mixes concatenated and non-concatenated instances in one reference stack",
                        path.display()
                    ),
                });
            }
            saw_non_concat_enhanced = true;
        }
        let shared_items = inner
            .element(tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE)
            .ok()
            .and_then(|el| el.items())
            .filter(|items| items.len() == 1)
            .ok_or_else(|| DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "SharedFunctionalGroupsSequence",
                detail: "missing or does not contain exactly one item".to_string(),
            })?;
        let shared_fg = &shared_items[0];
        let per_frame_fgs = inner
            .element(tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE)
            .ok()
            .and_then(|el| el.items())
            .filter(|items| items.len() == num_frames)
            .ok_or_else(|| DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "PerFrameFunctionalGroupsSequence",
                detail: format!(
                    "missing or item count does not equal NumberOfFrames ({num_frames})"
                ),
            })?;

        struct EnhancedFrameMeta {
            frame_number: usize,
            plane: PlaneGeometry,
            position_lps: [f64; 3],
            iop_ds: String,
            ipp_ds: String,
            pixel_spacing_ds: String,
            slice_thickness_ds: Option<String>,
            spacing_between_slices_ds: Option<String>,
            repetition_time_ds: Option<String>,
            flip_angle_ds: Option<String>,
            echo_train_length_is: Option<String>,
        }

        let mut frame_metas: Vec<EnhancedFrameMeta> = Vec::with_capacity(num_frames);
        for (frame_idx, per_frame) in per_frame_fgs.iter().enumerate() {
            let fg = |seq_tag: Tag| {
                first_seq_item(per_frame, seq_tag).or_else(|| first_seq_item(shared_fg, seq_tag))
            };

            let frame_content = fg(tags::FRAME_CONTENT_SEQUENCE);
            let stack_id = frame_content.and_then(|fc| read_trimmed_str(fc, tags::STACK_ID));
            match &expected_stack_id {
                Some(prev) if prev != &stack_id => {
                    return Err(DicomError::InvalidGeometry {
                        reason: format!(
                            "Enhanced MR '{}' contains multiple StackID values ({prev:?} vs {stack_id:?}); multi-stack Enhanced MR is not supported",
                            path.display()
                        ),
                    });
                }
                None => expected_stack_id = Some(stack_id),
                _ => {}
            }
            let temporal_pos =
                frame_content.and_then(|fc| read_trimmed_str(fc, tags::TEMPORAL_POSITION_INDEX));
            if !deduplicate_4d_frames {
                match &expected_temporal_pos {
                    Some(prev) if prev != &temporal_pos => {
                        return Err(DicomError::InvalidGeometry {
                            reason: format!(
                                "Enhanced MR '{}' contains multiple TemporalPositionIndex values ({prev:?} vs {temporal_pos:?}); multi-dynamic Enhanced MR is not supported",
                                path.display()
                            ),
                        });
                    }
                    None => expected_temporal_pos = Some(temporal_pos),
                    _ => {}
                }
            }

            let mr_echo = fg(tags::MR_ECHO_SEQUENCE);
            let effective_te =
                mr_echo.and_then(|me| read_finite_f64(me, tags::EFFECTIVE_ECHO_TIME));
            if !deduplicate_4d_frames {
                match expected_effective_te {
                    Some(Some(prev)) => match effective_te {
                        Some(curr) if (curr - prev).abs() <= 1e-3 => {}
                        other => {
                            return Err(DicomError::InvalidGeometry {
                                reason: format!(
                                    "Enhanced MR '{}' contains multiple EffectiveEchoTime values ({prev} ms vs {other:?} ms); multi-echo Enhanced MR is not supported",
                                    path.display()
                                ),
                            });
                        }
                    },
                    Some(None) if effective_te.is_some() => {
                        return Err(DicomError::InvalidGeometry {
                            reason: format!(
                                "Enhanced MR '{}' inconsistently specifies EffectiveEchoTime across frames ({effective_te:?} ms)",
                                path.display()
                            ),
                        });
                    }
                    None => expected_effective_te = Some(effective_te),
                    _ => {}
                }
            }
            let echo_num = mr_echo
                .and_then(|me| read_trimmed_str(me, tags::ECHO_NUMBERS))
                .or_else(|| frame_content.and_then(|fc| read_trimmed_str(fc, tags::ECHO_NUMBERS)));
            if !deduplicate_4d_frames {
                match &expected_echo_number {
                    Some(prev) if prev != &echo_num => {
                        return Err(DicomError::InvalidGeometry {
                            reason: format!(
                                "Enhanced MR '{}' contains multiple EchoNumbers ({prev:?} vs {echo_num:?}); multi-echo Enhanced MR is not supported",
                                path.display()
                            ),
                        });
                    }
                    None => expected_echo_number = Some(echo_num),
                    _ => {}
                }
            }
            let frame_type = fg(tags::MR_IMAGE_FRAME_TYPE_SEQUENCE)
                .and_then(|ft| read_trimmed_str(ft, tags::FRAME_TYPE));
            match &expected_frame_type {
                Some(prev) if prev != &frame_type => {
                    return Err(DicomError::InvalidGeometry {
                        reason: format!(
                            "Enhanced MR '{}' contains mixed MRImageFrameTypeSequence FrameType values ({prev:?} vs {frame_type:?})",
                            path.display()
                        ),
                    });
                }
                None => expected_frame_type = Some(frame_type),
                _ => {}
            }

            let plane_ori = fg(tags::PLANE_ORIENTATION_SEQUENCE).ok_or_else(|| {
                DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "PlaneOrientationSequence",
                    detail: format!("missing for Enhanced MR frame {}", frame_idx + 1),
                }
            })?;
            let iop = read_fixed_floats::<6>(plane_ori, tags::IMAGE_ORIENTATION_PATIENT)
                .ok_or_else(|| DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "ImageOrientationPatient",
                    detail: format!("missing or invalid in Enhanced MR frame {}", frame_idx + 1),
                })?;
            let row_dir = [iop[0], iop[1], iop[2]];
            let col_dir = [iop[3], iop[4], iop[5]];
            if (norm(row_dir) - 1.0).abs() > ORIENTATION_TOLERANCE
                || (norm(col_dir) - 1.0).abs() > ORIENTATION_TOLERANCE
                || dot(row_dir, col_dir).abs() > ORIENTATION_TOLERANCE
            {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "non-orthonormal ImageOrientationPatient in Enhanced MR '{}' frame {}",
                        path.display(),
                        frame_idx + 1
                    ),
                });
            }

            let plane_pos =
                fg(tags::PLANE_POSITION_SEQUENCE).ok_or_else(|| DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "PlanePositionSequence",
                    detail: format!("missing for Enhanced MR frame {}", frame_idx + 1),
                })?;
            let pos = read_fixed_floats::<3>(plane_pos, tags::IMAGE_POSITION_PATIENT).ok_or_else(
                || DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "ImagePositionPatient",
                    detail: format!("missing or invalid in Enhanced MR frame {}", frame_idx + 1),
                },
            )?;

            let pixel_measures =
                fg(tags::PIXEL_MEASURES_SEQUENCE).ok_or_else(|| DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "PixelMeasuresSequence",
                    detail: format!("missing for Enhanced MR frame {}", frame_idx + 1),
                })?;
            let spacing = read_fixed_floats::<2>(pixel_measures, tags::PIXEL_SPACING)
                .filter(|s| s[0] > 0.0 && s[1] > 0.0)
                .ok_or_else(|| DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "PixelSpacing",
                    detail: format!(
                        "missing or non-positive in Enhanced MR frame {}",
                        frame_idx + 1
                    ),
                })?;

            geom.record(path, rows, columns, row_dir, col_dir, spacing)?;

            let mr_timing = fg(tags::MR_TIMING_AND_RELATED_PARAMETERS_SEQUENCE);
            frame_metas.push(EnhancedFrameMeta {
                frame_number: frame_idx + 1,
                plane: PlaneGeometry {
                    rows,
                    columns,
                    row_direction: row_dir,
                    column_direction: col_dir,
                    row_spacing_mm: spacing[0],
                    column_spacing_mm: spacing[1],
                },
                position_lps: pos,
                iop_ds: read_clean_ds_or_format(plane_ori, tags::IMAGE_ORIENTATION_PATIENT, &iop),
                ipp_ds: read_clean_ds_or_format(plane_pos, tags::IMAGE_POSITION_PATIENT, &pos),
                pixel_spacing_ds: read_clean_ds_or_format(
                    pixel_measures,
                    tags::PIXEL_SPACING,
                    &spacing,
                ),
                slice_thickness_ds: read_finite_f64(pixel_measures, tags::SLICE_THICKNESS)
                    .map(|v| read_clean_ds_or_format(pixel_measures, tags::SLICE_THICKNESS, &[v])),
                spacing_between_slices_ds: read_finite_f64(
                    pixel_measures,
                    tags::SPACING_BETWEEN_SLICES,
                )
                .map(|v| {
                    read_clean_ds_or_format(pixel_measures, tags::SPACING_BETWEEN_SLICES, &[v])
                }),
                repetition_time_ds: mr_timing
                    .and_then(|t| read_finite_f64(t, tags::REPETITION_TIME))
                    .map(format_ds),
                flip_angle_ds: mr_timing
                    .and_then(|t| read_finite_f64(t, tags::FLIP_ANGLE))
                    .map(format_ds),
                echo_train_length_is: mr_timing
                    .and_then(|t| read_usize_attr(t, tags::ECHO_TRAIN_LENGTH))
                    .map(|v| v.to_string()),
            });
        }

        // Strip pixel data and multi-frame functional group sequences once before cloning per-frame
        // Classic MR templates so memory stays O(N) rather than O(N^2).
        let mut base_template = obj.into_inner();
        base_template.remove_element(tags::PIXEL_DATA);
        strip_stale_source_tags(&mut base_template);

        for fm in frame_metas {
            let mut template = base_template.clone();
            put_str(
                &mut template,
                tags::IMAGE_ORIENTATION_PATIENT,
                VR::DS,
                fm.iop_ds,
            );
            put_str(
                &mut template,
                tags::IMAGE_POSITION_PATIENT,
                VR::DS,
                fm.ipp_ds,
            );
            put_str(
                &mut template,
                tags::PIXEL_SPACING,
                VR::DS,
                fm.pixel_spacing_ds,
            );
            if let Some(st) = fm.slice_thickness_ds {
                put_str(&mut template, tags::SLICE_THICKNESS, VR::DS, st);
            }
            if let Some(sbs) = fm.spacing_between_slices_ds {
                put_str(&mut template, tags::SPACING_BETWEEN_SLICES, VR::DS, sbs);
            }
            if template.element(tags::REPETITION_TIME).is_err() {
                if let Some(tr) = fm.repetition_time_ds {
                    put_str(&mut template, tags::REPETITION_TIME, VR::DS, tr);
                }
            }
            if template.element(tags::FLIP_ANGLE).is_err() {
                if let Some(fa) = fm.flip_angle_ds {
                    put_str(&mut template, tags::FLIP_ANGLE, VR::DS, fa);
                }
            }
            if template.element(tags::ECHO_TRAIN_LENGTH).is_err() {
                if let Some(etl) = fm.echo_train_length_is {
                    put_str(&mut template, tags::ECHO_TRAIN_LENGTH, VR::IS, etl);
                }
            }
            loaded.push(ValidatedSourceSlice {
                input_index,
                source_path: path.clone(),
                object: template,
                source_sop_class_uid: sop_class.clone(),
                sop_instance_uid: sop_uid.clone(),
                referenced_frame_number: Some(fm.frame_number),
                plane: fm.plane,
                position_lps: fm.position_lps,
                projection: 0.0,
            });
        }
    }

    if let Some(total_parts) = expected_concat_total {
        if seen_concat_parts.len() != total_parts {
            return Err(DicomError::InvalidGeometry {
                reason: format!(
                    "incomplete Enhanced MR concatenation: received {} of {total_parts} part(s) ({:?})",
                    seen_concat_parts.len(),
                    seen_concat_parts.keys().collect::<Vec<_>>()
                ),
            });
        }
        let mut expected_offset = 0usize;
        for part_num in 1..=total_parts {
            let Some(&(offset, count)) = seen_concat_parts.get(&part_num) else {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "incomplete Enhanced MR concatenation: missing part {part_num} of {total_parts}"
                    ),
                });
            };
            if offset != expected_offset {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "invalid Enhanced MR concatenation frame offset for part {part_num}: got {offset}, expected {expected_offset} (missing or overlapping logical frames)"
                    ),
                });
            }
            expected_offset =
                expected_offset
                    .checked_add(count)
                    .ok_or_else(|| DicomError::InvalidGeometry {
                        reason: "Enhanced MR concatenation total frame count overflow".to_string(),
                    })?;
        }
    }

    if loaded.is_empty() {
        return Err(DicomError::InvalidGeometry {
            reason: "no valid slices".to_string(),
        });
    }

    // Compute one deterministic, input-order-independent normalized stack normal from the
    // bounding-box midpoints of the validated row and column directions so sorting and slice
    // spacing validation never distort origins by projecting onto per-slice differing normals.
    let (Some(lo_r), Some(hi_r), Some(lo_c), Some(hi_c)) = (
        geom.min_row_dir,
        geom.max_row_dir,
        geom.min_col_dir,
        geom.max_col_dir,
    ) else {
        return Err(DicomError::InvalidGeometry {
            reason: "no valid slice orientation".to_string(),
        });
    };
    let mean_row = [
        0.5 * (lo_r[0] + hi_r[0]),
        0.5 * (lo_r[1] + hi_r[1]),
        0.5 * (lo_r[2] + hi_r[2]),
    ];
    let mean_col = [
        0.5 * (lo_c[0] + hi_c[0]),
        0.5 * (lo_c[1] + hi_c[1]),
        0.5 * (lo_c[2] + hi_c[2]),
    ];
    let raw_normal = cross(mean_row, mean_col);
    let normal_len = norm(raw_normal);
    if !normal_len.is_finite() || normal_len <= 1e-6 {
        return Err(DicomError::InvalidGeometry {
            reason: "degenerate stack slice normal".to_string(),
        });
    }
    let stack_normal = [
        raw_normal[0] / normal_len,
        raw_normal[1] / normal_len,
        raw_normal[2] / normal_len,
    ];
    for slice in &mut loaded {
        slice.projection = dot(slice.position_lps, stack_normal);
    }

    loaded.sort_by(|a, b| {
        a.projection
            .total_cmp(&b.projection)
            .then_with(|| a.input_index.cmp(&b.input_index))
    });

    let (unique_slices, frames_per_slice) = if deduplicate_4d_frames {
        let mut clusters: Vec<Vec<ValidatedSourceSlice>> = Vec::new();
        for slice in loaded {
            if let Some(last_cluster) = clusters.last_mut() {
                if (slice.projection - last_cluster[0].projection).abs()
                    <= SLICE_SPACING_TOLERANCE_MM
                {
                    last_cluster.push(slice);
                    continue;
                }
            }
            clusters.push(vec![slice]);
        }
        let expected_nt = clusters.first().map_or(0, Vec::len);
        for (plane_idx, cluster) in clusters.iter().enumerate() {
            if cluster.len() != expected_nt {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "incomplete 4D multi-frame reference stack: spatial plane {plane_idx} has {} frame(s), expected {expected_nt}",
                        cluster.len()
                    ),
                });
            }
        }
        let mut deduped = Vec::with_capacity(clusters.len());
        for mut cluster in clusters {
            cluster.sort_by_key(|s| (s.input_index, s.referenced_frame_number.unwrap_or(0)));
            deduped.push(cluster.remove(0));
        }
        (deduped, expected_nt)
    } else {
        (loaded, 1)
    };

    // Verify distinct, evenly spaced slices along the shared stack normal.
    if unique_slices.len() >= 2 {
        let first_step = unique_slices[1].projection - unique_slices[0].projection;
        if !first_step.is_finite() || first_step <= SLICE_SPACING_TOLERANCE_MM {
            return Err(DicomError::InvalidGeometry {
                reason: "reference stack contains duplicate or zero-spaced slice positions"
                    .to_string(),
            });
        }
        for pair in unique_slices.windows(2) {
            let step = pair[1].projection - pair[0].projection;
            if (step - first_step).abs() > SLICE_SPACING_TOLERANCE_MM {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "uneven slice spacing in reference stack: {step:.4} mm vs {first_step:.4} mm"
                    ),
                });
            }
        }
    }

    Ok((unique_slices, frames_per_slice))
}

struct CachedEnhancedFile {
    sop_class: String,
    sop_uid: String,
    rows: usize,
    columns: usize,
    num_frames: usize,
    object: DefaultDicomObject,
    base_template: InMemDicomObject,
}

fn load_selected_frames_as_stack(
    reference_frames: &[(PathBuf, Option<usize>)],
    allow_enhanced_mr: bool,
) -> Result<Vec<ValidatedSourceSlice>> {
    if reference_frames.is_empty() {
        return Err(DicomError::InvalidGeometry {
            reason: "reference frame list is empty".to_string(),
        });
    }
    if reference_frames.iter().all(|(_, idx)| idx.is_none()) {
        let paths: Vec<PathBuf> = reference_frames.iter().map(|(p, _)| p.clone()).collect();
        return load_and_validate_stack_with_options(&paths, allow_enhanced_mr);
    }
    if !allow_enhanced_mr {
        return Err(DicomError::UnsupportedSopClass {
            path: reference_frames[0].0.clone(),
            sop_class: ENHANCED_MR_IMAGE_STORAGE.to_string(),
        });
    }

    let mut file_cache: BTreeMap<PathBuf, CachedEnhancedFile> = BTreeMap::new();
    let mut seen_frame_keys: BTreeSet<(String, Option<usize>)> = BTreeSet::new();
    let mut geom = StackGeometryTracker::new();
    let mut expected_sop_class: Option<String> = None;
    let mut expected_series: Option<String> = None;
    let mut expected_study: Option<String> = None;
    let mut expected_for: Option<String> = None;
    let mut expected_patient: Option<PatientIdentity> = None;
    let mut loaded = Vec::with_capacity(reference_frames.len());

    for (input_index, (path, maybe_frame_idx)) in reference_frames.iter().enumerate() {
        let Some(frame_idx) = *maybe_frame_idx else {
            return Err(DicomError::InvalidGeometry {
                reason: format!(
                    "cannot mix Classic MR and Enhanced MR frame selectors in reference stack ('{}')",
                    path.display()
                ),
            });
        };
        if !file_cache.contains_key(path) {
            let raw_meta =
                read_raw_part10_meta(path)?.ok_or_else(|| DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "FileMetaInformation",
                    detail: "source DICOM is missing a valid Part 10 DICM file meta header"
                        .to_string(),
                })?;
            let obj = open_dicom_file(path)?;
            let inner: &InMemDicomObject = &obj;
            let sop_class = read_trimmed_str(inner, tags::SOP_CLASS_UID).ok_or_else(|| {
                DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "SOPClassUID",
                    detail: "missing or empty".to_string(),
                }
            })?;
            if sop_class != ENHANCED_MR_IMAGE_STORAGE {
                return Err(DicomError::UnsupportedSopClass {
                    path: path.clone(),
                    sop_class,
                });
            }
            let meta_ts = raw_meta.transfer_syntax().trim_end_matches(['\0', ' ']);
            if let Err(detail) = validate_mr_pixel_data(path, inner, &sop_class, Some(meta_ts)) {
                return Err(DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "PixelData",
                    detail,
                });
            }
            let meta_class = raw_meta
                .media_storage_sop_class_uid()
                .trim_end_matches(['\0', ' ']);
            if meta_class != sop_class {
                return Err(DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "MediaStorageSOPClassUID",
                    detail: format!(
                        "file meta '{meta_class}' disagrees with dataset '{sop_class}'"
                    ),
                });
            }
            let sop_uid = read_trimmed_str(inner, tags::SOP_INSTANCE_UID).ok_or_else(|| {
                DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "SOPInstanceUID",
                    detail: "missing or empty".to_string(),
                }
            })?;
            let meta_sop = raw_meta
                .media_storage_sop_instance_uid()
                .trim_end_matches(['\0', ' ']);
            if meta_sop != sop_uid {
                return Err(DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "MediaStorageSOPInstanceUID",
                    detail: format!("file meta '{meta_sop}' disagrees with dataset '{sop_uid}'"),
                });
            }
            let series_uid =
                read_trimmed_str(inner, tags::SERIES_INSTANCE_UID).ok_or_else(|| {
                    DicomError::InvalidAttribute {
                        path: path.clone(),
                        attribute: "SeriesInstanceUID",
                        detail: "missing or empty".to_string(),
                    }
                })?;
            let study_uid = read_trimmed_str(inner, tags::STUDY_INSTANCE_UID).ok_or_else(|| {
                DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "StudyInstanceUID",
                    detail: "missing or empty".to_string(),
                }
            })?;
            let for_uid =
                read_trimmed_str(inner, tags::FRAME_OF_REFERENCE_UID).ok_or_else(|| {
                    DicomError::InvalidAttribute {
                        path: path.clone(),
                        attribute: "FrameOfReferenceUID",
                        detail: "missing or empty".to_string(),
                    }
                })?;

            match &expected_sop_class {
                Some(prev) if prev != &sop_class => {
                    return Err(DicomError::InvalidGeometry {
                        reason: format!(
                            "cannot mix SOP Class UIDs within reference stack: {prev} vs {sop_class}"
                        ),
                    });
                }
                None => expected_sop_class = Some(sop_class.clone()),
                _ => {}
            }
            match &expected_series {
                Some(prev) if prev != &series_uid => {
                    return Err(DicomError::InvalidGeometry {
                        reason: format!(
                            "multiple SeriesInstanceUIDs in reference stack: {prev} vs {series_uid}"
                        ),
                    });
                }
                None => expected_series = Some(series_uid),
                _ => {}
            }
            match &expected_study {
                Some(prev) if prev != &study_uid => {
                    return Err(DicomError::InvalidGeometry {
                        reason: format!(
                            "multiple StudyInstanceUIDs in reference stack: {prev} vs {study_uid}"
                        ),
                    });
                }
                None => expected_study = Some(study_uid),
                _ => {}
            }
            match &expected_for {
                Some(prev) if prev != &for_uid => {
                    return Err(DicomError::InvalidGeometry {
                        reason: "mixed FrameOfReferenceUID values within reference stack"
                            .to_string(),
                    });
                }
                None => expected_for = Some(for_uid),
                _ => {}
            }
            let patient_identity = extract_patient_identity(inner);
            match &expected_patient {
                Some(prev) if prev != &patient_identity => {
                    return Err(DicomError::InvalidGeometry {
                        reason: "conflicting patient identity within reference stack".to_string(),
                    });
                }
                None => expected_patient = Some(patient_identity),
                _ => {}
            }

            let rows = inner
                .element(tags::ROWS)
                .ok()
                .and_then(|el| el.to_int::<u16>().ok())
                .map(usize::from)
                .filter(|&v| v > 0)
                .ok_or_else(|| DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "Rows",
                    detail: "missing or zero".to_string(),
                })?;
            let columns = inner
                .element(tags::COLUMNS)
                .ok()
                .and_then(|el| el.to_int::<u16>().ok())
                .map(usize::from)
                .filter(|&v| v > 0)
                .ok_or_else(|| DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "Columns",
                    detail: "missing or zero".to_string(),
                })?;
            let num_frames = read_trimmed_str(inner, tags::NUMBER_OF_FRAMES)
                .and_then(|s| s.parse::<usize>().ok())
                .filter(|&n| n > 0)
                .ok_or_else(|| DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "NumberOfFrames",
                    detail: "missing or non-positive".to_string(),
                })?;

            let mut base_template = inner.clone();
            base_template.remove_element(tags::PIXEL_DATA);
            strip_stale_source_tags(&mut base_template);

            file_cache.insert(
                path.clone(),
                CachedEnhancedFile {
                    sop_class,
                    sop_uid,
                    rows,
                    columns,
                    num_frames,
                    object: obj,
                    base_template,
                },
            );
        }

        let cached = file_cache
            .get(path)
            .ok_or_else(|| DicomError::InvalidGeometry {
                reason: format!("missing cached Enhanced MR '{}'", path.display()),
            })?;
        if frame_idx >= cached.num_frames {
            return Err(DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "NumberOfFrames",
                detail: format!(
                    "selected frame index {frame_idx} out of bounds for NumberOfFrames={}",
                    cached.num_frames
                ),
            });
        }
        if !seen_frame_keys.insert((cached.sop_uid.clone(), Some(frame_idx))) {
            return Err(DicomError::InvalidGeometry {
                reason: format!(
                    "duplicate Enhanced MR frame ({}, frame {}) in reference stack",
                    cached.sop_uid,
                    frame_idx + 1
                ),
            });
        }

        let inner: &InMemDicomObject = &cached.object;
        let shared_items = inner
            .element(tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE)
            .ok()
            .and_then(|el| el.items())
            .filter(|items| items.len() == 1)
            .ok_or_else(|| DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "SharedFunctionalGroupsSequence",
                detail: "missing or does not contain exactly one item".to_string(),
            })?;
        let shared_fg = &shared_items[0];
        let per_frame_fgs = inner
            .element(tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE)
            .ok()
            .and_then(|el| el.items())
            .filter(|items| items.len() == cached.num_frames)
            .ok_or_else(|| DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "PerFrameFunctionalGroupsSequence",
                detail: format!(
                    "missing or item count does not equal NumberOfFrames ({})",
                    cached.num_frames
                ),
            })?;
        let per_frame = &per_frame_fgs[frame_idx];
        let slice = build_validated_slice_from_enhanced_frame(
            path,
            input_index,
            &cached.sop_class,
            &cached.sop_uid,
            cached.rows,
            cached.columns,
            frame_idx,
            shared_fg,
            per_frame,
            &cached.base_template,
            &mut geom,
        )?;
        loaded.push(slice);
    }

    finalize_stack_projections_and_spacing(loaded, &geom)
}

#[allow(clippy::too_many_arguments)]
fn build_validated_slice_from_enhanced_frame(
    path: &Path,
    input_index: usize,
    sop_class: &str,
    sop_uid: &str,
    rows: usize,
    columns: usize,
    frame_idx: usize,
    shared_fg: &InMemDicomObject,
    per_frame: &InMemDicomObject,
    base_template: &InMemDicomObject,
    geom: &mut StackGeometryTracker,
) -> Result<ValidatedSourceSlice> {
    let fg = |seq_tag: Tag| {
        first_seq_item(per_frame, seq_tag).or_else(|| first_seq_item(shared_fg, seq_tag))
    };

    let plane_ori =
        fg(tags::PLANE_ORIENTATION_SEQUENCE).ok_or_else(|| DicomError::InvalidAttribute {
            path: path.to_path_buf(),
            attribute: "PlaneOrientationSequence",
            detail: format!("missing for Enhanced MR frame {}", frame_idx + 1),
        })?;
    let iop =
        read_fixed_floats::<6>(plane_ori, tags::IMAGE_ORIENTATION_PATIENT).ok_or_else(|| {
            DicomError::InvalidAttribute {
                path: path.to_path_buf(),
                attribute: "ImageOrientationPatient",
                detail: format!("missing or invalid in Enhanced MR frame {}", frame_idx + 1),
            }
        })?;
    let row_dir = [iop[0], iop[1], iop[2]];
    let col_dir = [iop[3], iop[4], iop[5]];
    if (norm(row_dir) - 1.0).abs() > ORIENTATION_TOLERANCE
        || (norm(col_dir) - 1.0).abs() > ORIENTATION_TOLERANCE
        || dot(row_dir, col_dir).abs() > ORIENTATION_TOLERANCE
    {
        return Err(DicomError::InvalidGeometry {
            reason: format!(
                "non-orthonormal ImageOrientationPatient in Enhanced MR '{}' frame {}",
                path.display(),
                frame_idx + 1
            ),
        });
    }

    let plane_pos =
        fg(tags::PLANE_POSITION_SEQUENCE).ok_or_else(|| DicomError::InvalidAttribute {
            path: path.to_path_buf(),
            attribute: "PlanePositionSequence",
            detail: format!("missing for Enhanced MR frame {}", frame_idx + 1),
        })?;
    let pos = read_fixed_floats::<3>(plane_pos, tags::IMAGE_POSITION_PATIENT).ok_or_else(|| {
        DicomError::InvalidAttribute {
            path: path.to_path_buf(),
            attribute: "ImagePositionPatient",
            detail: format!("missing or invalid in Enhanced MR frame {}", frame_idx + 1),
        }
    })?;

    let pixel_measures =
        fg(tags::PIXEL_MEASURES_SEQUENCE).ok_or_else(|| DicomError::InvalidAttribute {
            path: path.to_path_buf(),
            attribute: "PixelMeasuresSequence",
            detail: format!("missing for Enhanced MR frame {}", frame_idx + 1),
        })?;
    let spacing = read_fixed_floats::<2>(pixel_measures, tags::PIXEL_SPACING)
        .filter(|s| s[0] > 0.0 && s[1] > 0.0)
        .ok_or_else(|| DicomError::InvalidAttribute {
            path: path.to_path_buf(),
            attribute: "PixelSpacing",
            detail: format!(
                "missing or non-positive in Enhanced MR frame {}",
                frame_idx + 1
            ),
        })?;

    geom.record(path, rows, columns, row_dir, col_dir, spacing)?;

    let mut template = base_template.clone();
    put_str(
        &mut template,
        tags::IMAGE_ORIENTATION_PATIENT,
        VR::DS,
        read_clean_ds_or_format(plane_ori, tags::IMAGE_ORIENTATION_PATIENT, &iop),
    );
    put_str(
        &mut template,
        tags::IMAGE_POSITION_PATIENT,
        VR::DS,
        read_clean_ds_or_format(plane_pos, tags::IMAGE_POSITION_PATIENT, &pos),
    );
    put_str(
        &mut template,
        tags::PIXEL_SPACING,
        VR::DS,
        read_clean_ds_or_format(pixel_measures, tags::PIXEL_SPACING, &spacing),
    );
    if let Some(v) = read_finite_f64(pixel_measures, tags::SLICE_THICKNESS) {
        put_str(
            &mut template,
            tags::SLICE_THICKNESS,
            VR::DS,
            read_clean_ds_or_format(pixel_measures, tags::SLICE_THICKNESS, &[v]),
        );
    }
    if let Some(v) = read_finite_f64(pixel_measures, tags::SPACING_BETWEEN_SLICES) {
        put_str(
            &mut template,
            tags::SPACING_BETWEEN_SLICES,
            VR::DS,
            read_clean_ds_or_format(pixel_measures, tags::SPACING_BETWEEN_SLICES, &[v]),
        );
    }
    let mr_timing = fg(tags::MR_TIMING_AND_RELATED_PARAMETERS_SEQUENCE);
    if template.element(tags::REPETITION_TIME).is_err() {
        if let Some(tr) = mr_timing.and_then(|t| read_finite_f64(t, tags::REPETITION_TIME)) {
            put_str(&mut template, tags::REPETITION_TIME, VR::DS, format_ds(tr));
        }
    }
    if template.element(tags::FLIP_ANGLE).is_err() {
        if let Some(fa) = mr_timing.and_then(|t| read_finite_f64(t, tags::FLIP_ANGLE)) {
            put_str(&mut template, tags::FLIP_ANGLE, VR::DS, format_ds(fa));
        }
    }
    if template.element(tags::ECHO_TRAIN_LENGTH).is_err() {
        if let Some(etl) = mr_timing.and_then(|t| read_usize_attr(t, tags::ECHO_TRAIN_LENGTH)) {
            put_str(
                &mut template,
                tags::ECHO_TRAIN_LENGTH,
                VR::IS,
                etl.to_string(),
            );
        }
    }

    Ok(ValidatedSourceSlice {
        input_index,
        source_path: path.to_path_buf(),
        object: template,
        source_sop_class_uid: sop_class.to_string(),
        sop_instance_uid: sop_uid.to_string(),
        referenced_frame_number: Some(frame_idx + 1),
        plane: PlaneGeometry {
            rows,
            columns,
            row_direction: row_dir,
            column_direction: col_dir,
            row_spacing_mm: spacing[0],
            column_spacing_mm: spacing[1],
        },
        position_lps: pos,
        projection: 0.0,
    })
}

fn finalize_stack_projections_and_spacing(
    mut loaded: Vec<ValidatedSourceSlice>,
    geom: &StackGeometryTracker,
) -> Result<Vec<ValidatedSourceSlice>> {
    let (Some(lo_r), Some(hi_r), Some(lo_c), Some(hi_c)) = (
        geom.min_row_dir,
        geom.max_row_dir,
        geom.min_col_dir,
        geom.max_col_dir,
    ) else {
        return Err(DicomError::InvalidGeometry {
            reason: "no valid slice orientation".to_string(),
        });
    };
    let mean_row = [
        0.5 * (lo_r[0] + hi_r[0]),
        0.5 * (lo_r[1] + hi_r[1]),
        0.5 * (lo_r[2] + hi_r[2]),
    ];
    let mean_col = [
        0.5 * (lo_c[0] + hi_c[0]),
        0.5 * (lo_c[1] + hi_c[1]),
        0.5 * (lo_c[2] + hi_c[2]),
    ];
    let raw_normal = cross(mean_row, mean_col);
    let normal_len = norm(raw_normal);
    if !normal_len.is_finite() || normal_len <= 1e-6 {
        return Err(DicomError::InvalidGeometry {
            reason: "degenerate stack slice normal".to_string(),
        });
    }
    let stack_normal = [
        raw_normal[0] / normal_len,
        raw_normal[1] / normal_len,
        raw_normal[2] / normal_len,
    ];
    for slice in &mut loaded {
        slice.projection = dot(slice.position_lps, stack_normal);
    }
    loaded.sort_by(|a, b| a.projection.total_cmp(&b.projection));

    if loaded.len() >= 2 {
        let first_step = loaded[1].projection - loaded[0].projection;
        if !first_step.is_finite() || first_step <= SLICE_SPACING_TOLERANCE_MM {
            return Err(DicomError::InvalidGeometry {
                reason: "reference stack contains duplicate or zero-spaced slice positions"
                    .to_string(),
            });
        }
        let first_delta = [
            loaded[1].position_lps[0] - loaded[0].position_lps[0],
            loaded[1].position_lps[1] - loaded[0].position_lps[1],
            loaded[1].position_lps[2] - loaded[0].position_lps[2],
        ];
        for pair in loaded.windows(2) {
            let step = pair[1].projection - pair[0].projection;
            if (step - first_step).abs() > SLICE_SPACING_TOLERANCE_MM {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "uneven slice spacing in reference stack: {step:.4} mm vs {first_step:.4} mm"
                    ),
                });
            }
            let delta = [
                pair[1].position_lps[0] - pair[0].position_lps[0],
                pair[1].position_lps[1] - pair[0].position_lps[1],
                pair[1].position_lps[2] - pair[0].position_lps[2],
            ];
            let err_3d = norm([
                delta[0] - first_delta[0],
                delta[1] - first_delta[1],
                delta[2] - first_delta[2],
            ]);
            if err_3d > PLANE_COINCIDENCE_TOLERANCE_MM {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "non-collinear 3D slice origin step in reference stack (deviation {err_3d:.4} mm)"
                    ),
                });
            }
        }
    }
    Ok(loaded)
}

struct DwiSliceEntry {
    slice: ValidatedSourceSlice,
    b_value: Option<f64>,
    grad_ori: Option<[f64; 3]>,
    directionality: Option<String>,
    temporal_pos: Option<i64>,
    acquisition_number: Option<i64>,
    instance_number: Option<i64>,
    load_order: usize,
    /// Optional compact stride-sampled `(row, col, fp_signal)` pairs captured from uncompressed
    /// source pixel data before stripping `PixelData`, used for exact 4D NIfTI volume matching.
    pixel_samples: Option<Vec<(usize, usize, f64)>>,
}

struct DwiVolumeGroup {
    slices: Vec<DwiSliceEntry>,
    b_value: Option<f64>,
    grad_ori: Option<[f64; 3]>,
}

fn read_i64_attr(object: &InMemDicomObject, tag: Tag) -> Option<i64> {
    let elem = object.element(tag).ok()?;
    elem.to_int::<i64>()
        .ok()
        .or_else(|| read_trimmed_str(object, tag).and_then(|s| s.parse::<i64>().ok()))
}

fn sample_uncompressed_frame_pixels(
    object: &InMemDicomObject,
    meta_ts: &str,
    rows: usize,
    columns: usize,
    frame_index: usize,
    num_frames: usize,
    scaling: &PhilipsIntensityScaling,
) -> Option<Vec<(usize, usize, f64)>> {
    if !meta_ts.is_empty() && !is_uncompressed_transfer_syntax(meta_ts) {
        return None;
    }
    let big_endian = meta_ts == EXPLICIT_VR_BIG_ENDIAN_RETIRED;
    let spp = object
        .element(tags::SAMPLES_PER_PIXEL)
        .ok()?
        .to_int::<u16>()
        .ok()?;
    if spp != 1 {
        return None;
    }
    let bits_allocated = object
        .element(tags::BITS_ALLOCATED)
        .ok()?
        .to_int::<u16>()
        .ok()?;
    let bits_stored = object
        .element(tags::BITS_STORED)
        .ok()?
        .to_int::<u16>()
        .ok()?;
    let high_bit = object.element(tags::HIGH_BIT).ok()?.to_int::<u16>().ok()?;
    let pixel_rep = object
        .element(tags::PIXEL_REPRESENTATION)
        .ok()?
        .to_int::<u16>()
        .ok()?;
    if !matches!(bits_allocated, 8 | 16)
        || bits_stored == 0
        || bits_stored > bits_allocated
        || high_bit >= bits_allocated
        || (high_bit + 1) < bits_stored
        || pixel_rep > 1
        || frame_index >= num_frames
    {
        return None;
    }
    let pixel_count = rows.checked_mul(columns)?;
    let total_pixels = pixel_count.checked_mul(num_frames)?;
    let bytes_per_sample = usize::from(bits_allocated / 8);
    let expected_total_bytes = total_pixels.checked_mul(bytes_per_sample)?;
    let pixel_el = object.element(tags::PIXEL_DATA).ok()?;

    let shift = u32::from((high_bit + 1) - bits_stored);
    let mask = (1_u32 << u32::from(bits_stored)) - 1;
    let sign_bit = 1_u32 << u32::from(bits_stored - 1);
    let sign_sub = 1_i32 << u32::from(bits_stored);

    let decode_word = |raw_word: u32| -> Option<f64> {
        let masked = (raw_word >> shift) & mask;
        let stored_f64 = if pixel_rep == 1 && (masked & sign_bit) != 0 {
            f64::from((masked as i32) - sign_sub)
        } else {
            f64::from(masked)
        };
        let fp = scaling.decode_floating_point(stored_f64).ok()?;
        fp.is_finite().then_some(fp)
    };

    let step_r = (rows / 16).max(1);
    let step_c = (columns / 16).max(1);
    let word_base = frame_index.checked_mul(pixel_count)?;
    let mut samples = Vec::new();

    if bits_allocated == 16 {
        match pixel_el.value().primitive() {
            Some(PrimitiveValue::U16(words)) if words.len() == total_pixels => {
                for row in (0..rows).step_by(step_r) {
                    for col in (0..columns).step_by(step_c) {
                        let idx = word_base + row * columns + col;
                        let val = decode_word(u32::from(*words.get(idx)?))?;
                        samples.push((row, col, val));
                    }
                }
            }
            Some(PrimitiveValue::U8(raw_bytes))
                if raw_bytes.len() >= expected_total_bytes
                    && raw_bytes.len() <= expected_total_bytes + 1 =>
            {
                for row in (0..rows).step_by(step_r) {
                    for col in (0..columns).step_by(step_c) {
                        let byte_idx = (word_base + row * columns + col) * 2;
                        let b0 = *raw_bytes.get(byte_idx)?;
                        let b1 = *raw_bytes.get(byte_idx + 1)?;
                        let raw_u16 = if big_endian {
                            u16::from_be_bytes([b0, b1])
                        } else {
                            u16::from_le_bytes([b0, b1])
                        };
                        let val = decode_word(u32::from(raw_u16))?;
                        samples.push((row, col, val));
                    }
                }
            }
            _ => return None,
        }
    } else {
        let raw_bytes = pixel_el.to_bytes().ok()?;
        if raw_bytes.len() < expected_total_bytes || raw_bytes.len() > expected_total_bytes + 1 {
            return None;
        }
        for row in (0..rows).step_by(step_r) {
            for col in (0..columns).step_by(step_c) {
                let idx = word_base + row * columns + col;
                let val = decode_word(u32::from(*raw_bytes.get(idx)?))?;
                samples.push((row, col, val));
            }
        }
    }

    (!samples.is_empty()).then_some(samples)
}

fn dicom_lps_grad_to_fsl_bvec(grad_lps: [f64; 3], affine_ras: [[f64; 4]; 4]) -> Option<[f64; 3]> {
    let g_len = norm(grad_lps);
    if !g_len.is_finite() || g_len <= 1e-6 {
        return None;
    }
    let g_ras = [
        -grad_lps[0] / g_len,
        -grad_lps[1] / g_len,
        grad_lps[2] / g_len,
    ];
    let c0 = [affine_ras[0][0], affine_ras[1][0], affine_ras[2][0]];
    let c1 = [affine_ras[0][1], affine_ras[1][1], affine_ras[2][1]];
    let c2 = [affine_ras[0][2], affine_ras[1][2], affine_ras[2][2]];
    let (n0, n1, n2) = (norm(c0), norm(c1), norm(c2));
    if !n0.is_finite()
        || !n1.is_finite()
        || !n2.is_finite()
        || n0 <= 1e-9
        || n1 <= 1e-9
        || n2 <= 1e-9
    {
        return None;
    }
    let u0 = [c0[0] / n0, c0[1] / n0, c0[2] / n0];
    let u1 = [c1[0] / n1, c1[1] / n1, c1[2] / n1];
    let u2 = [c2[0] / n2, c2[1] / n2, c2[2] / n2];
    let det = dot(u0, cross(u1, u2));
    if !det.is_finite() || det.abs() <= 1e-6 {
        return None;
    }
    let mut g_img = [
        dot(g_ras, cross(u1, u2)) / det,
        dot(u0, cross(g_ras, u2)) / det,
        dot(u0, cross(u1, g_ras)) / det,
    ];
    let img_len = norm(g_img);
    if !img_len.is_finite() || img_len <= 1e-6 {
        return None;
    }
    for comp in &mut g_img {
        *comp /= img_len;
    }
    if det > 0.0 {
        g_img[0] = -g_img[0];
    }
    Some(g_img)
}

#[derive(Clone, Copy)]
enum SampleStats {
    Constant { mean: f64 },
    Varying { mean: f64, std: f64 },
}

fn summarize_samples(xs: &[f64]) -> Option<SampleStats> {
    if xs.is_empty() || xs.iter().any(|v| !v.is_finite()) {
        return None;
    }
    let n = xs.len() as f64;
    let mean = xs.iter().sum::<f64>() / n;
    let var = xs.iter().map(|&v| (v - mean) * (v - mean)).sum::<f64>() / n;
    let std = var.sqrt();
    if std <= 1e-6 {
        Some(SampleStats::Constant { mean })
    } else {
        Some(SampleStats::Varying { mean, std })
    }
}

fn pearson_ncc_precomputed(
    xs: &[f64],
    mean_x: f64,
    std_x: f64,
    ys: &[f64],
    mean_y: f64,
    std_y: f64,
) -> Option<f64> {
    if xs.len() != ys.len() || xs.is_empty() || std_x <= 1e-6 || std_y <= 1e-6 {
        return None;
    }
    let cov = xs
        .iter()
        .zip(ys.iter())
        .map(|(&x, &y)| (x - mean_x) * (y - mean_y))
        .sum::<f64>()
        / (xs.len() as f64);
    let r = cov / (std_x * std_y);
    r.is_finite().then_some(r.clamp(-1.0, 1.0))
}

fn diffusion_meta_differs(a: &DwiVolumeGroup, b: &DwiVolumeGroup) -> bool {
    const BVAL_TOL: f64 = 5.0;
    const B0_THRESHOLD: f64 = 50.0;
    // Directions must agree within ~1.8 deg (cos(1.8 deg) ~= 0.9995) to be treated as equivalent.
    const GRAD_DOT_MIN: f64 = 0.9995;
    match (a.b_value, b.b_value) {
        (Some(ba), Some(bb)) => {
            if (ba - bb).abs() > BVAL_TOL {
                return true;
            }
            if ba < B0_THRESHOLD && bb < B0_THRESHOLD {
                return false;
            }
        }
        _ => return true,
    }
    match (a.grad_ori, b.grad_ori) {
        (Some(ga), Some(gb)) => {
            let na = norm(ga);
            let nb = norm(gb);
            if na <= 1e-6 || nb <= 1e-6 {
                return (na - nb).abs() > 1e-3;
            }
            let ua = [ga[0] / na, ga[1] / na, ga[2] / na];
            let ub = [gb[0] / nb, gb[1] / nb, gb[2] / nb];
            dot(ua, ub) < GRAD_DOT_MIN
        }
        (None, None) => false,
        _ => true,
    }
}

fn solve_max_weight_perfect_matching(scores: &[Vec<Option<f64>>]) -> Option<Vec<usize>> {
    let n = scores.len();
    if n == 0 {
        return Some(Vec::new());
    }
    if scores.iter().any(|row| row.len() != n) {
        return None;
    }
    let mut max_s = f64::NEG_INFINITY;
    let mut min_s = f64::INFINITY;
    for row in scores {
        for &cell in row {
            if let Some(v) = cell {
                if !v.is_finite() {
                    return None;
                }
                max_s = max_s.max(v);
                min_s = min_s.min(v);
            }
        }
    }
    if !max_s.is_finite() {
        return None;
    }
    let big_cost = (max_s - min_s + 10.0) * (n as f64 + 1.0);
    let mut u = vec![0.0_f64; n + 1];
    let mut v = vec![0.0_f64; n + 1];
    let mut p = vec![0usize; n + 1];
    let mut way = vec![0usize; n + 1];

    for i in 1..=n {
        p[0] = i;
        let mut j0 = 0usize;
        let mut minv = vec![f64::INFINITY; n + 1];
        let mut used = vec![false; n + 1];
        loop {
            used[j0] = true;
            let i0 = p[j0];
            let mut delta = f64::INFINITY;
            let mut j1 = 0usize;
            for j in 1..=n {
                if !used[j] {
                    let c = scores[i0 - 1][j - 1].map_or(big_cost, |s| max_s - s);
                    let cur = c - u[i0] - v[j];
                    if cur < minv[j] {
                        minv[j] = cur;
                        way[j] = j0;
                    }
                    if minv[j] < delta {
                        delta = minv[j];
                        j1 = j;
                    }
                }
            }
            if !delta.is_finite() || j1 == 0 {
                return None;
            }
            for j in 0..=n {
                if used[j] {
                    u[p[j]] += delta;
                    v[j] -= delta;
                } else {
                    minv[j] -= delta;
                }
            }
            j0 = j1;
            if p[j0] == 0 {
                break;
            }
        }
        loop {
            let j1 = way[j0];
            p[j0] = p[j1];
            j0 = j1;
            if j0 == 0 {
                break;
            }
        }
    }

    let mut perm = vec![0usize; n];
    for (j, &i) in p.iter().enumerate().skip(1) {
        if i == 0 || i > n {
            return None;
        }
        perm[i - 1] = j - 1;
    }
    for (t, &s) in perm.iter().enumerate() {
        scores[t][s]?;
    }
    Some(perm)
}

fn match_dwi_volumes_to_nifti(
    volumes: Vec<DwiVolumeGroup>,
    spec: &DwiVolumeMatchSpec<'_>,
) -> Result<Vec<DwiVolumeGroup>> {
    const BVAL_TOL: f64 = 5.0;
    const B0_THRESHOLD: f64 = 50.0;
    // Enforce tight ~3.6 deg (.bvec vs DICOM LPS->RAS->FSL) angular agreement so close directions
    // (e.g. 8 deg apart) can never cross-match even when pixel intensities are identical.
    const BVEC_ABS_DOT_MIN: f64 = 0.998;
    const INPUT_PIXEL_NCC_MIN: f64 = 0.90;
    const AMBIGUITY_MARGIN: f64 = 0.02;

    let nt = volumes.len();
    if spec.bvals.len() != nt {
        return Err(DicomError::InvalidGeometry {
            reason: format!(
                "bval count ({}) disagrees with source DICOM 4D volume count ({nt})",
                spec.bvals.len()
            ),
        });
    }
    if let Some(bvecs) = spec.bvecs {
        if bvecs.len() != nt {
            return Err(DicomError::InvalidGeometry {
                reason: format!(
                    "bvec count ({}) disagrees with source DICOM 4D volume count ({nt})",
                    bvecs.len()
                ),
            });
        }
    }
    for (s, vol) in volumes.iter().enumerate() {
        if vol.b_value.is_none() {
            return Err(DicomError::InvalidGeometry {
                reason: format!(
                    "source DICOM 4D DWI volume {s} is missing DiffusionBValue (and Philips private b-factor); refusing unverified volume-to-gradient matching"
                ),
            });
        }
    }

    let input_affine = spec.input_4d.affine_ras_mm();
    let mut scores: Vec<Vec<Option<f64>>> = vec![vec![None; nt]; nt];
    for t in 0..nt {
        let input_vol = spec.input_4d.volume(t)?;
        let exp_b = spec.bvals[t];
        if !exp_b.is_finite() || exp_b < 0.0 {
            return Err(DicomError::InvalidGeometry {
                reason: format!("invalid non-finite or negative b-value at volume {t}: {exp_b}"),
            });
        }
        let exp_bvec_unit = if let Some(bvecs) = spec.bvecs {
            if exp_b >= B0_THRESHOLD {
                let bv = bvecs[t];
                let bv_norm = norm(bv);
                if !bv_norm.is_finite() || bv_norm <= 0.1 {
                    return Err(DicomError::InvalidGeometry {
                        reason: format!(
                            "weighted DWI volume {t} (b={exp_b}) has zero or invalid .bvec vector"
                        ),
                    });
                }
                Some([bv[0] / bv_norm, bv[1] / bv_norm, bv[2] / bv_norm])
            } else {
                None
            }
        } else {
            None
        };

        for (s, src_vol) in volumes.iter().enumerate() {
            let Some(src_b) = src_vol.b_value else {
                continue;
            };
            if (src_b - exp_b).abs() > BVAL_TOL {
                continue;
            }
            let bvec_abs_dot = if let Some(bv_unit) = exp_bvec_unit {
                let Some(src_grad) = src_vol.grad_ori else {
                    continue;
                };
                let Some(fsl_grad) = dicom_lps_grad_to_fsl_bvec(src_grad, input_affine) else {
                    continue;
                };
                let adot = dot(fsl_grad, bv_unit).abs();
                if adot < BVEC_ABS_DOT_MIN {
                    continue;
                }
                Some(adot)
            } else {
                None
            };

            // Compare source uncompressed pixel samples against pre-processing input_4d[t].
            let mut total_src_pts = 0usize;
            let mut src_vals = Vec::new();
            let mut nii_vals = Vec::new();
            let mut all_slices_have_samples = true;
            for entry in &src_vol.slices {
                let Some(ref pts) = entry.pixel_samples else {
                    all_slices_have_samples = false;
                    break;
                };
                total_src_pts += pts.len();
                for &(row, col, fp_val) in pts {
                    let lps =
                        entry
                            .slice
                            .plane
                            .pixel_position_lps(entry.slice.position_lps, row, col);
                    if let Some(v) = input_vol.sample_trilinear_lps(lps) {
                        if v.is_finite() {
                            src_vals.push(fp_val);
                            nii_vals.push(f64::from(v));
                        }
                    }
                }
            }

            let pixel_score = if all_slices_have_samples && total_src_pts > 0 {
                let min_pairs = 16usize.min(total_src_pts);
                if src_vals.len() < min_pairs || src_vals.len().saturating_mul(2) < total_src_pts {
                    continue;
                }
                match (summarize_samples(&src_vals), summarize_samples(&nii_vals)) {
                    (
                        Some(SampleStats::Varying { mean: mx, std: sx }),
                        Some(SampleStats::Varying { mean: my, std: sy }),
                    ) => {
                        let Some(r) = pearson_ncc_precomputed(&src_vals, mx, sx, &nii_vals, my, sy)
                        else {
                            continue;
                        };
                        if r < INPUT_PIXEL_NCC_MIN {
                            continue;
                        }
                        r
                    }
                    (
                        Some(SampleStats::Constant { mean: mx }),
                        Some(SampleStats::Constant { mean: my }),
                    ) => {
                        let rel_diff = (mx - my).abs() / (mx.abs() + my.abs() + 1.0);
                        1.0 / (1.0 + rel_diff)
                    }
                    _ => continue,
                }
            } else {
                // Compressed transfer syntax without raw uncompressed pixel samples: rely on
                // strict b-value + bvec matching, and fail closed below if distinct gradients tie.
                1.0
            };

            let score = match bvec_abs_dot {
                Some(adot) => 0.5 * pixel_score + 0.5 * adot,
                None => pixel_score,
            };

            scores[t][s] = Some(score);
        }
    }

    let Some(perm) = solve_max_weight_perfect_matching(&scores) else {
        return Err(DicomError::InvalidGeometry {
            reason: "source DICOM 4D DWI volumes do not uniquely match pre-processing 4D NIfTI / .bval / .bvec metadata; refusing to misalign diffusion gradients".to_string(),
        });
    };

    for (t, &s_best) in perm.iter().enumerate() {
        let Some(best_score) = scores[t][s_best] else {
            return Err(DicomError::InvalidGeometry {
                reason: format!("internal 4D DWI volume matching error for volume {t}"),
            });
        };
        for s_alt in 0..nt {
            if s_alt == s_best {
                continue;
            }
            if let Some(alt_score) = scores[t][s_alt] {
                if (best_score - alt_score) <= AMBIGUITY_MARGIN
                    && diffusion_meta_differs(&volumes[s_best], &volumes[s_alt])
                {
                    return Err(DicomError::InvalidGeometry {
                        reason: format!(
                            "ambiguous 4D DWI volume-to-gradient matching for NIfTI volume {t} between source DICOM volumes {s_best} (score={best_score:.4}) and {s_alt} (score={alt_score:.4}) with distinct diffusion metadata"
                        ),
                    });
                }
            }
        }
    }

    let mut slots: Vec<Option<DwiVolumeGroup>> = volumes.into_iter().map(Some).collect();
    let mut matched = Vec::with_capacity(nt);
    for (t, &s) in perm.iter().enumerate() {
        let vol =
            slots
                .get_mut(s)
                .and_then(Option::take)
                .ok_or_else(|| DicomError::InvalidGeometry {
                    reason: format!(
                        "duplicate source DICOM volume assignment for NIfTI volume {t}"
                    ),
                })?;
        matched.push(vol);
    }
    Ok(matched)
}

fn verify_denoised_dwi_output_matches_input_order(
    output_4d: &NiftiVolume4d,
    input_4d: &NiftiVolume4d,
    matched_volumes: &[DwiVolumeGroup],
) -> Result<()> {
    const MIN_SELF_NCC: f64 = 0.50;
    // Two distinct b=1000 volumes of the same anatomy can have inter-volume NCC > 0.999; reject
    // any permutation where another distinct-gradient input volume correlates strictly better
    // (above f32 roundoff noise) or has a dramatically smaller L1 distance at near-unit NCC.
    const SWAP_NCC_MARGIN: f64 = 1e-5;

    let (nx, ny, nz, nt) = output_4d.shape();
    let step_x = (nx / 24).max(1);
    let step_y = (ny / 24).max(1);
    let step_z = (nz / 24).max(1);

    let mut in_vecs: Vec<Vec<f64>> = Vec::with_capacity(nt);
    let mut out_vecs: Vec<Vec<f64>> = Vec::with_capacity(nt);
    let mut in_stats: Vec<SampleStats> = Vec::with_capacity(nt);
    let mut out_stats: Vec<SampleStats> = Vec::with_capacity(nt);

    for t in 0..nt {
        let mut iv = Vec::new();
        let mut ov = Vec::new();
        for i in (0..nx).step_by(step_x) {
            for j in (0..ny).step_by(step_y) {
                for k in (0..nz).step_by(step_z) {
                    let Some(in_val) = input_4d.voxel(i, j, k, t) else {
                        return Err(DicomError::InvalidGeometry {
                            reason: format!(
                                "input 4D DWI voxel ({i}, {j}, {k}, {t}) out of bounds"
                            ),
                        });
                    };
                    let Some(out_val) = output_4d.voxel(i, j, k, t) else {
                        return Err(DicomError::InvalidGeometry {
                            reason: format!(
                                "output 4D DWI voxel ({i}, {j}, {k}, {t}) out of bounds"
                            ),
                        });
                    };
                    if !out_val.is_finite() {
                        return Err(DicomError::InvalidGeometry {
                            reason: format!(
                                "4D DWI output volume {t} contains non-finite voxel at ({i}, {j}, {k})"
                            ),
                        });
                    }
                    if in_val.is_finite() {
                        iv.push(f64::from(in_val));
                        ov.push(f64::from(out_val));
                    }
                }
            }
        }
        let is = summarize_samples(&iv).ok_or_else(|| DicomError::InvalidGeometry {
            reason: format!("input 4D DWI volume {t} has no finite samples"),
        })?;
        let os = summarize_samples(&ov).ok_or_else(|| DicomError::InvalidGeometry {
            reason: format!("output 4D DWI volume {t} has no finite samples"),
        })?;
        in_vecs.push(iv);
        out_vecs.push(ov);
        in_stats.push(is);
        out_stats.push(os);
    }

    let mut varying_indices: Vec<usize> = Vec::new();
    for t in 0..nt {
        match (&in_stats[t], &out_stats[t]) {
            (SampleStats::Varying { .. }, SampleStats::Varying { .. }) => {
                varying_indices.push(t);
            }
            (SampleStats::Varying { .. }, SampleStats::Constant { .. }) => {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "4D DWI output volume {t} collapsed to constant intensity while input volume {t} was non-constant"
                    ),
                });
            }
            (SampleStats::Constant { mean: mi }, SampleStats::Constant { mean: mo }) => {
                let self_diff = (mo - mi).abs();
                for t_alt in 0..nt {
                    if t_alt == t
                        || !diffusion_meta_differs(&matched_volumes[t], &matched_volumes[t_alt])
                    {
                        continue;
                    }
                    if let SampleStats::Constant { mean: ma } = in_stats[t_alt] {
                        let alt_diff = (mo - ma).abs();
                        if alt_diff + 1e-3 < self_diff {
                            return Err(DicomError::InvalidGeometry {
                                reason: format!(
                                    "4D DWI output volume {t} intensity ({mo:.4}) matches input volume {t_alt} ({ma:.4}) closer than input volume {t} ({mi:.4}); refusing to publish swapped diffusion gradients"
                                ),
                            });
                        }
                    }
                }
            }
            (SampleStats::Constant { .. }, SampleStats::Varying { .. }) => {}
        }
    }

    let m = varying_indices.len();
    if m > 0 {
        let mut ncc_matrix: Vec<Vec<Option<f64>>> = vec![vec![None; m]; m];
        for (a, &ta) in varying_indices.iter().enumerate() {
            let SampleStats::Varying { mean: mo, std: so } = out_stats[ta] else {
                continue;
            };
            for (b, &tb) in varying_indices.iter().enumerate() {
                let SampleStats::Varying { mean: mi, std: si } = in_stats[tb] else {
                    continue;
                };
                ncc_matrix[a][b] =
                    pearson_ncc_precomputed(&out_vecs[ta], mo, so, &in_vecs[tb], mi, si);
            }
            if ncc_matrix[a][a].is_none() {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "failed to compute self-correlation for 4D DWI output volume {ta}"
                    ),
                });
            }
        }

        // Global per-cycle permutation swap guard: decompose the optimal bijection into disjoint
        // cycles and evaluate each cycle independently. Unequal noise on equal-signal isotropic
        // volumes cancels identically within its own cycle (`sum_{a in cycle} (C[a][p[a]] - C[a][a]) == 0`),
        // while an unrelated low-gain/high-margin cycle can never dilute or mask a real swap cycle.
        let perm = solve_max_weight_perfect_matching(&ncc_matrix).ok_or_else(|| {
            DicomError::InvalidGeometry {
                reason: "failed to solve 4D DWI output-to-input correlation matching".to_string(),
            }
        })?;
        let mut visited = vec![false; m];
        for start in 0..m {
            if visited[start] {
                continue;
            }
            let mut cycle = Vec::new();
            let mut cur = start;
            while !visited[cur] {
                visited[cur] = true;
                cycle.push(cur);
                cur = perm[cur];
            }
            if cycle.len() < 2 {
                continue;
            }
            let mut cycle_distinct = Vec::new();
            let mut cycle_gain = 0.0_f64;
            for &a in &cycle {
                let b = perm[a];
                if let (Some(opt_c), Some(self_c)) = (ncc_matrix[a][b], ncc_matrix[a][a]) {
                    cycle_gain += opt_c - self_c;
                }
                let ta = varying_indices[a];
                let tb = varying_indices[b];
                if diffusion_meta_differs(&matched_volumes[ta], &matched_volumes[tb]) {
                    cycle_distinct.push((ta, tb));
                }
            }
            if !cycle_distinct.is_empty() {
                let mut cycle_margin = 0.0_f64;
                for &(ta, tb) in &cycle_distinct {
                    let in_pair_ncc = match (in_stats[ta], in_stats[tb]) {
                        (
                            SampleStats::Varying {
                                mean: mi_a,
                                std: si_a,
                            },
                            SampleStats::Varying {
                                mean: mi_b,
                                std: si_b,
                            },
                        ) => pearson_ncc_precomputed(
                            &in_vecs[ta],
                            mi_a,
                            si_a,
                            &in_vecs[tb],
                            mi_b,
                            si_b,
                        )
                        .unwrap_or(0.0),
                        _ => 0.0,
                    };
                    cycle_margin += SWAP_NCC_MARGIN.max(0.5 * (1.0 - in_pair_ncc).max(0.0));
                }
                if cycle_gain > cycle_margin {
                    return Err(DicomError::InvalidGeometry {
                        reason: format!(
                            "4D DWI output cycle correlates better under a non-identity permutation across distinct diffusion gradients (cycle NCC gain={cycle_gain:.6} > margin={cycle_margin:.6}, cycle={cycle_distinct:?}); refusing to publish swapped diffusion gradients"
                        ),
                    });
                }
            }
        }

        // Symmetric pairwise MAD guard catches swapped positive scalar multiples where NCC ~= 1.0
        // everywhere, while also canceling unequal-noise asymmetry identically.
        let mean_abs_diff = |xs: &[f64], ys: &[f64]| -> f64 {
            xs.iter()
                .zip(ys.iter())
                .map(|(&x, &y)| (x - y).abs())
                .sum::<f64>()
                / (xs.len().max(1) as f64)
        };
        for a in 0..m {
            let ta = varying_indices[a];
            let Some(c_aa) = ncc_matrix[a][a] else {
                continue;
            };
            for b in (a + 1)..m {
                let tb = varying_indices[b];
                if !diffusion_meta_differs(&matched_volumes[ta], &matched_volumes[tb]) {
                    continue;
                }
                if let (Some(c_bb), Some(c_ab), Some(c_ba)) =
                    (ncc_matrix[b][b], ncc_matrix[a][b], ncc_matrix[b][a])
                {
                    if c_aa >= 0.999 && c_bb >= 0.999 && c_ab >= 0.999 && c_ba >= 0.999 {
                        let self_mad_pair = mean_abs_diff(&out_vecs[ta], &in_vecs[ta])
                            + mean_abs_diff(&out_vecs[tb], &in_vecs[tb]);
                        let swap_mad_pair = mean_abs_diff(&out_vecs[ta], &in_vecs[tb])
                            + mean_abs_diff(&out_vecs[tb], &in_vecs[ta]);
                        if swap_mad_pair + 1e-3 < self_mad_pair * 0.5 {
                            return Err(DicomError::InvalidGeometry {
                                reason: format!(
                                    "4D DWI output volumes ({ta}, {tb}) match swapped input intensities much closer (swap MAD={swap_mad_pair:.4} vs self MAD={self_mad_pair:.4}); refusing to publish swapped diffusion gradients"
                                ),
                            });
                        }
                    }
                }
            }
        }

        for (a, &ta) in varying_indices.iter().enumerate() {
            if let Some(self_ncc) = ncc_matrix[a][a] {
                if self_ncc < MIN_SELF_NCC {
                    return Err(DicomError::InvalidGeometry {
                        reason: format!(
                            "4D DWI output volume {ta} has low correlation with input volume {ta} (NCC={self_ncc:.4} < {MIN_SELF_NCC}); refusing to publish corrupted or permuted DWI volume"
                        ),
                    });
                }
            }
        }
    }
    Ok(())
}

fn read_diffusion_meta_classic(
    object: &InMemDicomObject,
) -> (Option<f64>, Option<[f64; 3]>, Option<String>) {
    let bval = read_finite_f64(object, tags::DIFFUSION_B_VALUE)
        .or_else(|| {
            let block =
                find_private_creator_block(object, PHILIPS_IMAGING_GROUP, PHILIPS_IMAGING_DD_001)?;
            object
                .element(private_tag(
                    PHILIPS_IMAGING_GROUP,
                    block,
                    PHILIPS_IMAGING_DIFFUSION_B_FACTOR,
                ))
                .ok()
                .and_then(decode_private_f64)
        })
        .filter(|v| v.is_finite() && *v >= 0.0);
    let grad = read_fixed_floats::<3>(object, tags::DIFFUSION_GRADIENT_ORIENTATION).or_else(|| {
        let block =
            find_private_creator_block(object, PHILIPS_MR_GROUP, PHILIPS_MR_IMAGING_DD_001)?;
        let rl = object
            .element(private_tag(
                PHILIPS_MR_GROUP,
                block,
                PHILIPS_MR_DIFFUSION_DIR_RL,
            ))
            .ok()
            .and_then(decode_private_f64)?;
        let ap = object
            .element(private_tag(
                PHILIPS_MR_GROUP,
                block,
                PHILIPS_MR_DIFFUSION_DIR_AP,
            ))
            .ok()
            .and_then(decode_private_f64)?;
        let fh = object
            .element(private_tag(
                PHILIPS_MR_GROUP,
                block,
                PHILIPS_MR_DIFFUSION_DIR_FH,
            ))
            .ok()
            .and_then(decode_private_f64)?;
        (rl.is_finite() && ap.is_finite() && fh.is_finite()).then_some([rl, ap, fh])
    });
    let dir_code = read_trimmed_str(object, tags::DIFFUSION_DIRECTIONALITY);
    (bval, grad, dir_code)
}

fn load_and_validate_4d_dwi_volumes(
    paths: &[PathBuf],
    allow_enhanced_mr: bool,
    match_spec: Option<&DwiVolumeMatchSpec<'_>>,
) -> Result<Vec<DwiVolumeGroup>> {
    if paths.is_empty() {
        return Err(DicomError::InvalidGeometry {
            reason: "4D DWI reference slice list is empty".to_string(),
        });
    }

    let mut entries: Vec<DwiSliceEntry> = Vec::new();
    let mut seen_sops: BTreeSet<String> = BTreeSet::new();
    let mut geom = StackGeometryTracker::new();
    let mut expected_sop_class: Option<String> = None;
    let mut expected_series: Option<String> = None;
    let mut expected_study: Option<String> = None;
    let mut expected_for: Option<String> = None;
    let mut expected_patient: Option<PatientIdentity> = None;
    let mut expected_concat_uid: Option<String> = None;
    let mut expected_concat_source_sop: Option<Option<String>> = None;
    let mut expected_concat_total: Option<usize> = None;
    let mut seen_concat_parts: BTreeMap<usize, (usize, usize)> = BTreeMap::new();
    let mut saw_non_concat_enhanced = false;
    let mut load_order = 0usize;

    for (input_index, path) in paths.iter().enumerate() {
        let raw_meta = read_raw_part10_meta(path)?.ok_or_else(|| DicomError::InvalidAttribute {
            path: path.clone(),
            attribute: "FileMetaInformation",
            detail: "source DICOM is missing a valid Part 10 DICM file meta header".to_string(),
        })?;
        let obj = open_dicom_file(path)?;
        let inner: &InMemDicomObject = &obj;
        let sop_class = read_trimmed_str(inner, tags::SOP_CLASS_UID).ok_or_else(|| {
            DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "SOPClassUID",
                detail: "missing or empty".to_string(),
            }
        })?;
        let is_enhanced = if sop_class == CLASSIC_MR_IMAGE_STORAGE {
            false
        } else if allow_enhanced_mr && sop_class == ENHANCED_MR_IMAGE_STORAGE {
            true
        } else {
            return Err(DicomError::UnsupportedSopClass {
                path: path.clone(),
                sop_class,
            });
        };
        match &expected_sop_class {
            Some(prev) if prev != &sop_class => {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "cannot mix SOP Class UIDs within 4D DWI stack: {prev} vs {sop_class}"
                    ),
                });
            }
            None => expected_sop_class = Some(sop_class.clone()),
            _ => {}
        }
        let meta_ts = raw_meta.transfer_syntax().trim_end_matches(['\0', ' ']);
        if let Err(detail) = validate_mr_pixel_data(path, inner, &sop_class, Some(meta_ts)) {
            return Err(DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "PixelData",
                detail,
            });
        }
        let meta_class = raw_meta
            .media_storage_sop_class_uid()
            .trim_end_matches(['\0', ' ']);
        if meta_class != sop_class {
            return Err(DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "MediaStorageSOPClassUID",
                detail: format!("file meta '{meta_class}' disagrees with dataset '{sop_class}'"),
            });
        }
        let sop_uid = read_trimmed_str(inner, tags::SOP_INSTANCE_UID).ok_or_else(|| {
            DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "SOPInstanceUID",
                detail: "missing or empty".to_string(),
            }
        })?;
        let meta_sop = raw_meta
            .media_storage_sop_instance_uid()
            .trim_end_matches(['\0', ' ']);
        if meta_sop != sop_uid {
            return Err(DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "MediaStorageSOPInstanceUID",
                detail: format!("file meta '{meta_sop}' disagrees with dataset '{sop_uid}'"),
            });
        }
        if !seen_sops.insert(sop_uid.clone()) {
            return Err(DicomError::InvalidGeometry {
                reason: format!("duplicate source SOPInstanceUID '{sop_uid}' in 4D DWI stack"),
            });
        }
        let series_uid = read_trimmed_str(inner, tags::SERIES_INSTANCE_UID).ok_or_else(|| {
            DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "SeriesInstanceUID",
                detail: "missing or empty".to_string(),
            }
        })?;
        let study_uid = read_trimmed_str(inner, tags::STUDY_INSTANCE_UID).ok_or_else(|| {
            DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "StudyInstanceUID",
                detail: "missing or empty".to_string(),
            }
        })?;
        let for_uid = read_trimmed_str(inner, tags::FRAME_OF_REFERENCE_UID).ok_or_else(|| {
            DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "FrameOfReferenceUID",
                detail: "missing or empty".to_string(),
            }
        })?;

        match &expected_series {
            Some(prev) if prev != &series_uid => {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "multiple SeriesInstanceUIDs in 4D DWI stack: {prev} vs {series_uid}"
                    ),
                });
            }
            None => expected_series = Some(series_uid),
            _ => {}
        }
        match &expected_study {
            Some(prev) if prev != &study_uid => {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "multiple StudyInstanceUIDs in 4D DWI stack: {prev} vs {study_uid}"
                    ),
                });
            }
            None => expected_study = Some(study_uid),
            _ => {}
        }
        match &expected_for {
            Some(prev) if prev != &for_uid => {
                return Err(DicomError::InvalidGeometry {
                    reason: "mixed FrameOfReferenceUID values within 4D DWI stack".to_string(),
                });
            }
            None => expected_for = Some(for_uid),
            _ => {}
        }
        let patient_identity = extract_patient_identity(inner);
        match &expected_patient {
            Some(prev) if prev != &patient_identity => {
                return Err(DicomError::InvalidGeometry {
                    reason: "conflicting patient identity within 4D DWI stack".to_string(),
                });
            }
            None => expected_patient = Some(patient_identity),
            _ => {}
        }

        let rows = inner
            .element(tags::ROWS)
            .ok()
            .and_then(|el| el.to_int::<u16>().ok())
            .map(usize::from)
            .filter(|&v| v > 0)
            .ok_or_else(|| DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "Rows",
                detail: "missing or zero".to_string(),
            })?;
        let columns = inner
            .element(tags::COLUMNS)
            .ok()
            .and_then(|el| el.to_int::<u16>().ok())
            .map(usize::from)
            .filter(|&v| v > 0)
            .ok_or_else(|| DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "Columns",
                detail: "missing or zero".to_string(),
            })?;

        if !is_enhanced {
            let iop = read_fixed_floats::<6>(inner, tags::IMAGE_ORIENTATION_PATIENT).ok_or_else(
                || DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "ImageOrientationPatient",
                    detail: "missing or invalid".to_string(),
                },
            )?;
            let row_dir = [iop[0], iop[1], iop[2]];
            let col_dir = [iop[3], iop[4], iop[5]];
            if (norm(row_dir) - 1.0).abs() > ORIENTATION_TOLERANCE
                || (norm(col_dir) - 1.0).abs() > ORIENTATION_TOLERANCE
                || dot(row_dir, col_dir).abs() > ORIENTATION_TOLERANCE
            {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "non-orthonormal ImageOrientationPatient in '{}'",
                        path.display()
                    ),
                });
            }
            let spacing = read_fixed_floats::<2>(inner, tags::PIXEL_SPACING)
                .filter(|s| s[0] > 0.0 && s[1] > 0.0)
                .ok_or_else(|| DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "PixelSpacing",
                    detail: "missing or non-positive".to_string(),
                })?;
            let pos =
                read_fixed_floats::<3>(inner, tags::IMAGE_POSITION_PATIENT).ok_or_else(|| {
                    DicomError::InvalidAttribute {
                        path: path.clone(),
                        attribute: "ImagePositionPatient",
                        detail: "missing or invalid".to_string(),
                    }
                })?;
            geom.record(path, rows, columns, row_dir, col_dir, spacing)?;

            let (b_value, grad_ori, directionality) = read_diffusion_meta_classic(inner);
            let temporal_pos = read_i64_attr(inner, tags::TEMPORAL_POSITION_IDENTIFIER);
            let acquisition_number = read_i64_attr(inner, tags::ACQUISITION_NUMBER);
            let instance_number = read_i64_attr(inner, tags::INSTANCE_NUMBER);
            let pixel_samples = if match_spec.is_some() {
                let scaling = PhilipsIntensityScaling::from_object(inner)?;
                sample_uncompressed_frame_pixels(inner, meta_ts, rows, columns, 0, 1, &scaling)
            } else {
                None
            };
            let mut template = obj.into_inner();
            template.remove_element(tags::PIXEL_DATA);
            entries.push(DwiSliceEntry {
                slice: ValidatedSourceSlice {
                    input_index,
                    source_path: path.clone(),
                    object: template,
                    source_sop_class_uid: sop_class,
                    sop_instance_uid: sop_uid,
                    referenced_frame_number: None,
                    plane: PlaneGeometry {
                        rows,
                        columns,
                        row_direction: row_dir,
                        column_direction: col_dir,
                        row_spacing_mm: spacing[0],
                        column_spacing_mm: spacing[1],
                    },
                    position_lps: pos,
                    projection: 0.0,
                },
                b_value,
                grad_ori,
                directionality,
                temporal_pos,
                acquisition_number,
                instance_number,
                load_order,
                pixel_samples,
            });
            load_order += 1;
        } else {
            let has_concat_attrs = inner.element(tags::CONCATENATION_UID).is_ok()
                || inner.element(tags::IN_CONCATENATION_NUMBER).is_ok()
                || inner.element(tags::IN_CONCATENATION_TOTAL_NUMBER).is_ok()
                || inner
                    .element(tags::SOP_INSTANCE_UID_OF_CONCATENATION_SOURCE)
                    .is_ok()
                || inner
                    .element(tags::CONCATENATION_FRAME_OFFSET_NUMBER)
                    .is_ok();
            let num_frames = read_trimmed_str(inner, tags::NUMBER_OF_FRAMES)
                .and_then(|s| s.parse::<usize>().ok())
                .filter(|&n| n > 0)
                .ok_or_else(|| DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "NumberOfFrames",
                    detail: "missing or non-positive".to_string(),
                })?;
            if has_concat_attrs {
                if saw_non_concat_enhanced {
                    return Err(DicomError::InvalidGeometry {
                        reason: format!(
                            "Enhanced MR '{}' mixes concatenated and non-concatenated instances in one 4D DWI stack",
                            path.display()
                        ),
                    });
                }
                let concat_uid =
                    read_trimmed_str(inner, tags::CONCATENATION_UID).ok_or_else(|| {
                        DicomError::InvalidAttribute {
                            path: path.clone(),
                            attribute: "ConcatenationUID",
                            detail: "concatenated Enhanced MR instance is missing ConcatenationUID"
                                .to_string(),
                        }
                    })?;
                let concat_total = read_usize_attr(inner, tags::IN_CONCATENATION_TOTAL_NUMBER)
                    .filter(|&n| n >= 1)
                    .ok_or_else(|| DicomError::InvalidAttribute {
                        path: path.clone(),
                        attribute: "InConcatenationTotalNumber",
                        detail: "concatenated Enhanced MR instance is missing positive InConcatenationTotalNumber".to_string(),
                    })?;
                let concat_num = read_usize_attr(inner, tags::IN_CONCATENATION_NUMBER)
                    .filter(|&n| n >= 1 && n <= concat_total)
                    .ok_or_else(|| DicomError::InvalidAttribute {
                        path: path.clone(),
                        attribute: "InConcatenationNumber",
                        detail: format!(
                            "concatenated Enhanced MR instance InConcatenationNumber must be in 1..={concat_total}"
                        ),
                    })?;
                let frame_offset = read_usize_attr(inner, tags::CONCATENATION_FRAME_OFFSET_NUMBER)
                    .ok_or_else(|| DicomError::InvalidAttribute {
                        path: path.clone(),
                        attribute: "ConcatenationFrameOffsetNumber",
                        detail: "concatenated Enhanced MR instance is missing ConcatenationFrameOffsetNumber".to_string(),
                    })?;
                let concat_source_sop =
                    read_trimmed_str(inner, tags::SOP_INSTANCE_UID_OF_CONCATENATION_SOURCE);
                match &expected_concat_uid {
                    Some(prev) if prev != &concat_uid => {
                        return Err(DicomError::InvalidGeometry {
                            reason: format!(
                                "Enhanced MR '{}' has conflicting ConcatenationUID '{concat_uid}' (expected '{prev}')",
                                path.display()
                            ),
                        });
                    }
                    None => expected_concat_uid = Some(concat_uid),
                    _ => {}
                }
                match &expected_concat_source_sop {
                    Some(prev) if prev != &concat_source_sop => {
                        return Err(DicomError::InvalidGeometry {
                            reason: format!(
                                "Enhanced MR '{}' has conflicting SOPInstanceUIDOfConcatenationSource ({prev:?} vs {concat_source_sop:?})",
                                path.display()
                            ),
                        });
                    }
                    None => expected_concat_source_sop = Some(concat_source_sop),
                    _ => {}
                }
                match expected_concat_total {
                    Some(prev) if prev != concat_total => {
                        return Err(DicomError::InvalidGeometry {
                            reason: format!(
                                "Enhanced MR '{}' has conflicting InConcatenationTotalNumber {concat_total} (expected {prev})",
                                path.display()
                            ),
                        });
                    }
                    None => expected_concat_total = Some(concat_total),
                    _ => {}
                }
                if seen_concat_parts
                    .insert(concat_num, (frame_offset, num_frames))
                    .is_some()
                {
                    return Err(DicomError::InvalidGeometry {
                        reason: format!(
                            "duplicate Enhanced MR concatenation part {concat_num} in 4D DWI stack"
                        ),
                    });
                }
            } else {
                if expected_concat_uid.is_some() {
                    return Err(DicomError::InvalidGeometry {
                        reason: format!(
                            "Enhanced MR '{}' mixes concatenated and non-concatenated instances in one 4D DWI stack",
                            path.display()
                        ),
                    });
                }
                saw_non_concat_enhanced = true;
            }
            let shared_items = inner
                .element(tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE)
                .ok()
                .and_then(|el| el.items())
                .filter(|items| items.len() == 1)
                .ok_or_else(|| DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "SharedFunctionalGroupsSequence",
                    detail: "missing or does not contain exactly one item".to_string(),
                })?;
            let shared_fg = &shared_items[0];
            let per_frame_fgs = inner
                .element(tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE)
                .ok()
                .and_then(|el| el.items())
                .filter(|items| items.len() == num_frames)
                .ok_or_else(|| DicomError::InvalidAttribute {
                    path: path.clone(),
                    attribute: "PerFrameFunctionalGroupsSequence",
                    detail: format!(
                        "missing or item count does not equal NumberOfFrames ({num_frames})"
                    ),
                })?;
            let mut base_template = inner.clone();
            base_template.remove_element(tags::PIXEL_DATA);
            strip_stale_source_tags(&mut base_template);
            let (top_bval, top_grad, top_dir) = read_diffusion_meta_classic(inner);
            let top_acq = read_i64_attr(inner, tags::ACQUISITION_NUMBER);

            for (frame_idx, per_frame) in per_frame_fgs.iter().enumerate() {
                let slice = build_validated_slice_from_enhanced_frame(
                    path,
                    input_index,
                    &sop_class,
                    &sop_uid,
                    rows,
                    columns,
                    frame_idx,
                    shared_fg,
                    per_frame,
                    &base_template,
                    &mut geom,
                )?;
                let fg = |seq_tag: Tag| {
                    first_seq_item(per_frame, seq_tag)
                        .or_else(|| first_seq_item(shared_fg, seq_tag))
                };
                let mr_diff = fg(tags::MR_DIFFUSION_SEQUENCE);
                let b_value = mr_diff
                    .and_then(|d| read_finite_f64(d, tags::DIFFUSION_B_VALUE))
                    .or(top_bval)
                    .filter(|v| v.is_finite() && *v >= 0.0);
                let grad_ori = mr_diff
                    .and_then(|d| {
                        first_seq_item(d, tags::DIFFUSION_GRADIENT_DIRECTION_SEQUENCE)
                            .and_then(|g| {
                                read_fixed_floats::<3>(g, tags::DIFFUSION_GRADIENT_ORIENTATION)
                            })
                            .or_else(|| {
                                read_fixed_floats::<3>(d, tags::DIFFUSION_GRADIENT_ORIENTATION)
                            })
                    })
                    .or(top_grad);
                let directionality = mr_diff
                    .and_then(|d| read_trimmed_str(d, tags::DIFFUSION_DIRECTIONALITY))
                    .or_else(|| top_dir.clone());
                let temporal_pos = fg(tags::FRAME_CONTENT_SEQUENCE)
                    .and_then(|fc| read_i64_attr(fc, tags::TEMPORAL_POSITION_INDEX));
                let pixel_samples = if match_spec.is_some() {
                    let pixel_xform = fg(tags::PIXEL_VALUE_TRANSFORMATION_SEQUENCE);
                    let mut scopes: Vec<&InMemDicomObject> = Vec::with_capacity(4);
                    scopes.push(per_frame);
                    if let Some(px) = pixel_xform {
                        scopes.push(px);
                    }
                    scopes.push(shared_fg);
                    scopes.push(inner);
                    let scaling = PhilipsIntensityScaling::from_scopes(scopes)?;
                    sample_uncompressed_frame_pixels(
                        inner, meta_ts, rows, columns, frame_idx, num_frames, &scaling,
                    )
                } else {
                    None
                };
                entries.push(DwiSliceEntry {
                    slice,
                    b_value,
                    grad_ori,
                    directionality,
                    temporal_pos,
                    acquisition_number: top_acq,
                    instance_number: Some((frame_idx + 1) as i64),
                    load_order,
                    pixel_samples,
                });
                load_order += 1;
            }
        }
    }

    if let Some(total_parts) = expected_concat_total {
        if seen_concat_parts.len() != total_parts {
            return Err(DicomError::InvalidGeometry {
                reason: format!(
                    "incomplete Enhanced MR concatenation in 4D DWI stack: received {} of {total_parts} part(s) ({:?})",
                    seen_concat_parts.len(),
                    seen_concat_parts.keys().collect::<Vec<_>>()
                ),
            });
        }
        let mut expected_offset = 0usize;
        for part_num in 1..=total_parts {
            let Some(&(offset, count)) = seen_concat_parts.get(&part_num) else {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "incomplete Enhanced MR concatenation in 4D DWI stack: missing part {part_num} of {total_parts}"
                    ),
                });
            };
            if offset != expected_offset {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "invalid Enhanced MR concatenation frame offset for part {part_num} in 4D DWI stack: got {offset}, expected {expected_offset} (missing or overlapping logical frames)"
                    ),
                });
            }
            expected_offset =
                expected_offset
                    .checked_add(count)
                    .ok_or_else(|| DicomError::InvalidGeometry {
                        reason: "Enhanced MR concatenation total frame count overflow".to_string(),
                    })?;
        }
    }

    if entries.is_empty() {
        return Err(DicomError::InvalidGeometry {
            reason: "4D DWI series contains no frames".to_string(),
        });
    }

    let (Some(lo_r), Some(hi_r), Some(lo_c), Some(hi_c)) = (
        geom.min_row_dir,
        geom.max_row_dir,
        geom.min_col_dir,
        geom.max_col_dir,
    ) else {
        return Err(DicomError::InvalidGeometry {
            reason: "4D DWI stack has no valid slice orientation".to_string(),
        });
    };
    let mean_row = [
        0.5 * (lo_r[0] + hi_r[0]),
        0.5 * (lo_r[1] + hi_r[1]),
        0.5 * (lo_r[2] + hi_r[2]),
    ];
    let mean_col = [
        0.5 * (lo_c[0] + hi_c[0]),
        0.5 * (lo_c[1] + hi_c[1]),
        0.5 * (lo_c[2] + hi_c[2]),
    ];
    let raw_normal = cross(mean_row, mean_col);
    let normal_len = norm(raw_normal);
    if !normal_len.is_finite() || normal_len <= 1e-6 {
        return Err(DicomError::InvalidGeometry {
            reason: "degenerate 4D DWI slice normal".to_string(),
        });
    }
    let stack_normal = [
        raw_normal[0] / normal_len,
        raw_normal[1] / normal_len,
        raw_normal[2] / normal_len,
    ];
    for entry in &mut entries {
        entry.slice.projection = dot(entry.slice.position_lps, stack_normal);
    }

    // Cluster frames into physical 3D slice positions (within 0.05 mm Euclidean tolerance).
    let mut clusters: Vec<([f64; 3], f64, Vec<DwiSliceEntry>)> = Vec::new();
    for entry in entries {
        let pos = entry.slice.position_lps;
        let proj = entry.slice.projection;
        if let Some((_, _, bucket)) = clusters.iter_mut().find(|(rep_pos, _, _)| {
            norm([
                rep_pos[0] - pos[0],
                rep_pos[1] - pos[1],
                rep_pos[2] - pos[2],
            ]) <= PLANE_COINCIDENCE_TOLERANCE_MM
        }) {
            bucket.push(entry);
        } else {
            clusters.push((pos, proj, vec![entry]));
        }
    }
    clusters.sort_by(|a, b| a.1.total_cmp(&b.1));

    let nz = clusters.len();
    let mut nt = clusters[0].2.len();
    if nt < 2 {
        return Err(DicomError::InvalidGeometry {
            reason: format!(
                "4D DWI stack requires at least 2 volumes per slice position, found {nt}"
            ),
        });
    }
    for (k, (_, _, bucket)) in clusters.iter().enumerate() {
        if bucket.len() != nt {
            return Err(DicomError::InvalidGeometry {
                reason: format!(
                    "4D DWI slice position {k} has {} frame(s), expected {nt} volumes across all {nz} slice positions",
                    bucket.len()
                ),
            });
        }
    }
    if nz >= 2 {
        let first_step = clusters[1].1 - clusters[0].1;
        if !first_step.is_finite() || first_step <= SLICE_SPACING_TOLERANCE_MM {
            return Err(DicomError::InvalidGeometry {
                reason: "4D DWI reference stack has zero or invalid inter-slice spacing"
                    .to_string(),
            });
        }
        let first_delta = [
            clusters[1].0[0] - clusters[0].0[0],
            clusters[1].0[1] - clusters[0].0[1],
            clusters[1].0[2] - clusters[0].0[2],
        ];
        for pair in clusters.windows(2) {
            let step = pair[1].1 - pair[0].1;
            if (step - first_step).abs() > SLICE_SPACING_TOLERANCE_MM {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "uneven 4D DWI slice spacing: {step:.4} mm vs {first_step:.4} mm"
                    ),
                });
            }
            let delta = [
                pair[1].0[0] - pair[0].0[0],
                pair[1].0[1] - pair[0].0[1],
                pair[1].0[2] - pair[0].0[2],
            ];
            let err_3d = norm([
                delta[0] - first_delta[0],
                delta[1] - first_delta[1],
                delta[2] - first_delta[2],
            ]);
            if err_3d > PLANE_COINCIDENCE_TOLERANCE_MM {
                return Err(DicomError::InvalidGeometry {
                    reason: format!(
                        "non-collinear 3D slice origin step in 4D DWI stack (deviation {err_3d:.4} mm)"
                    ),
                });
            }
        }
    }

    // Philips DWI exports frequently append a derived `ISOTROPIC` trace volume to the same series
    // that `dcm2niix` strips from the 4D NIfTI + `.bval`. Drop `ISOTROPIC` frames only when doing
    // so produces an exact per-slice count match with `.bval`.
    if let Some(spec) = match_spec {
        if nt > spec.bvals.len() {
            let is_iso = |e: &DwiSliceEntry| {
                e.directionality
                    .as_deref()
                    .is_some_and(|d| d.eq_ignore_ascii_case("ISOTROPIC"))
            };
            let non_iso_matches = clusters.iter().all(|(_, _, bucket)| {
                bucket.iter().filter(|e| !is_iso(e)).count() == spec.bvals.len()
            });
            if non_iso_matches {
                for (_, _, bucket) in &mut clusters {
                    bucket.retain(|e| !is_iso(e));
                }
                nt = spec.bvals.len();
            }
        }
        if spec.bvals.len() != nt {
            return Err(DicomError::InvalidGeometry {
                reason: format!(
                    "bval count ({}) disagrees with source DICOM 4D volume count ({nt})",
                    spec.bvals.len()
                ),
            });
        }
    }

    let order_clusters = |clusters: &mut [([f64; 3], f64, Vec<DwiSliceEntry>)],
                          by_instance: bool| {
        for (_, _, bucket) in clusters.iter_mut() {
            if by_instance {
                bucket.sort_by_key(|e| {
                    (
                        e.instance_number.unwrap_or(i64::MAX),
                        e.temporal_pos.unwrap_or(i64::MAX),
                        e.acquisition_number.unwrap_or(i64::MAX),
                        e.load_order,
                    )
                });
            } else {
                bucket.sort_by_key(|e| {
                    (
                        e.temporal_pos.unwrap_or(i64::MAX),
                        e.acquisition_number.unwrap_or(i64::MAX),
                        e.instance_number.unwrap_or(i64::MAX),
                        e.load_order,
                    )
                });
            }
        }
    };

    type DwiVolumeMeta = (Option<f64>, Option<[f64; 3]>);
    let check_intra_volume_consistency =
        |clusters: &[([f64; 3], f64, Vec<DwiSliceEntry>)]| -> Result<Vec<DwiVolumeMeta>> {
            let mut meta = Vec::with_capacity(nt);
            for t in 0..nt {
                let mut vol_bval: Option<f64> = None;
                let mut vol_grad: Option<[f64; 3]> = None;
                for (_, _, bucket) in clusters {
                    let s = &bucket[t];
                    if let Some(b) = s.b_value {
                        if let Some(prev) = vol_bval {
                            if (b - prev).abs() > 1.0 {
                                return Err(DicomError::InvalidGeometry {
                                    reason: format!(
                                        "inconsistent DiffusionBValue within 4D DWI volume {t}: {prev} vs {b}"
                                    ),
                                });
                            }
                        } else {
                            vol_bval = Some(b);
                        }
                    }
                    if let Some(g) = s.grad_ori {
                        if let Some(prev) = vol_grad {
                            if norm([g[0] - prev[0], g[1] - prev[1], g[2] - prev[2]]) > 1e-3 {
                                return Err(DicomError::InvalidGeometry {
                                    reason: format!(
                                        "inconsistent DiffusionGradientOrientation within 4D DWI volume {t}"
                                    ),
                                });
                            }
                        } else {
                            vol_grad = Some(g);
                        }
                    }
                }
                meta.push((vol_bval, vol_grad));
            }
            Ok(meta)
        };

    order_clusters(&mut clusters, false);
    let volume_meta = match check_intra_volume_consistency(&clusters) {
        Ok(meta) => meta,
        Err(_) => {
            order_clusters(&mut clusters, true);
            check_intra_volume_consistency(&clusters)?
        }
    };

    let mut per_volume_slices: Vec<Vec<DwiSliceEntry>> =
        (0..nt).map(|_| Vec::with_capacity(nz)).collect();
    for (_, _, bucket) in clusters {
        for (t, entry) in bucket.into_iter().enumerate() {
            per_volume_slices[t].push(entry);
        }
    }

    let volumes: Vec<DwiVolumeGroup> = per_volume_slices
        .into_iter()
        .zip(volume_meta)
        .map(|(slices, (b_value, grad_ori))| DwiVolumeGroup {
            slices,
            b_value,
            grad_ori,
        })
        .collect();

    if let Some(spec) = match_spec {
        match_dwi_volumes_to_nifti(volumes, spec)
    } else {
        Ok(volumes)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum CanonicalDicomValue {
    Text(String),
    Bytes(Vec<u8>),
    Sequence(Vec<BTreeMap<Tag, CanonicalDicomValue>>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PatientIdentity {
    patient_id: Option<String>,
    issuer_of_patient_id: Option<String>,
    patient_module_attrs: BTreeMap<Tag, CanonicalDicomValue>,
}

fn normalize_person_name(raw: &str) -> Option<String> {
    let mut groups: Vec<String> = raw
        .split('=')
        .map(|group| {
            let mut comps: Vec<&str> = group
                .split('^')
                .map(|c| c.trim_matches(['\0', ' ']))
                .collect();
            while comps.last().is_some_and(|c| c.is_empty()) {
                comps.pop();
            }
            comps.join("^")
        })
        .collect();
    while groups.last().is_some_and(|g| g.is_empty()) {
        groups.pop();
    }
    let normalized = groups.join("=");
    if normalized.is_empty() {
        None
    } else {
        Some(normalized)
    }
}

fn canonicalize_dicom_object_map(object: &InMemDicomObject) -> BTreeMap<Tag, CanonicalDicomValue> {
    let mut map = BTreeMap::new();
    for element in object.iter() {
        if let Some(val) = canonicalize_dicom_element(element) {
            map.insert(element.tag(), val);
        }
    }
    map
}

fn canonicalize_dicom_element(element: &InMemElement) -> Option<CanonicalDicomValue> {
    if let Some(items) = element.items() {
        let mut norm_items: Vec<BTreeMap<Tag, CanonicalDicomValue>> = items
            .iter()
            .map(canonicalize_dicom_object_map)
            .filter(|m| !m.is_empty())
            .collect();
        if norm_items.is_empty() {
            return None;
        }
        norm_items.sort();
        norm_items.dedup();
        return Some(CanonicalDicomValue::Sequence(norm_items));
    }
    if matches!(
        element.vr(),
        VR::UN | VR::OB | VR::OW | VR::OF | VR::OD | VR::OL | VR::OV
    ) {
        let bytes = element.to_bytes().ok()?;
        return (!bytes.is_empty()).then(|| CanonicalDicomValue::Bytes(bytes.into_owned()));
    }
    if element.vr() == VR::PN {
        let raw = element.to_str().ok()?;
        let mut names: Vec<String> = raw.split('\\').filter_map(normalize_person_name).collect();
        if element.tag() == tags::OTHER_PATIENT_NAMES {
            names.sort();
            names.dedup();
        }
        let normalized = names.join("\\");
        return (!normalized.is_empty()).then_some(CanonicalDicomValue::Text(normalized));
    }
    if let Ok(text) = element.to_str() {
        if element.tag() == OTHER_PATIENT_IDS_TAG {
            let mut ids: Vec<&str> = text
                .split('\\')
                .map(|c| c.trim_matches(['\0', ' ']))
                .filter(|c| !c.is_empty())
                .collect();
            ids.sort_unstable();
            ids.dedup();
            let normalized = ids.join("\\");
            return (!normalized.is_empty()).then_some(CanonicalDicomValue::Text(normalized));
        }
        let normalized = text
            .split('\\')
            .map(|c| c.trim_matches(['\0', ' ']))
            .collect::<Vec<_>>()
            .join("\\");
        let trimmed = normalized.trim_matches('\\');
        return (!trimmed.is_empty()).then(|| CanonicalDicomValue::Text(trimmed.to_string()));
    }
    if let Ok(bytes) = element.to_bytes() {
        return (!bytes.is_empty()).then(|| CanonicalDicomValue::Bytes(bytes.into_owned()));
    }
    None
}

/// Retired DICOM Patient Module tags kept as explicit `Tag` constants to avoid deprecated
/// dictionary constant warnings under `-D warnings`.
const OTHER_PATIENT_IDS_TAG: Tag = Tag(0x0010, 0x1000);
const MEDICAL_RECORD_LOCATOR_TAG: Tag = Tag(0x0010, 0x1090);
const ETHNIC_GROUP_RETIRED_TAG: Tag = Tag(0x0010, 0x2160);

/// Authoritative DICOM PS3.3 Patient Module (Table C.7-1, including Issuer of Patient ID Macro
/// Table 10-18 and Patient Group Macro Table C.7.1.4-1), Patient Identification/Demographic
/// attributes (Tables C.2-2 / C.2-3), and Clinical Trial Subject Module (Table C.7-2b).
///
/// Explicitly excludes Study/Series/Context attributes such as Patient Study Module (Table C.7-4a:
/// `PatientAge`, `PatientSize`, `PatientWeight`, `Occupation`, `AdditionalPatientHistory`,
/// `PatientSexNeutered`, etc.), Clinical Trial Study Module (Table C.7-4b: time-point tags and
/// `ConsentForClinicalTrialUseSequence` `0012,0083..=0085`), Clinical Trial Series Module
/// (`0012,0060`, `0012,0071..=0073`), and Clinical Trial Context Module (`0012,0086..=0087`).
const PATIENT_IDENTITY_TAGS: &[Tag] = &[
    // Patient Module (PS3.3 Table C.7-1) & Patient Identification/Demographic Modules
    tags::REFERENCED_PATIENT_SEQUENCE,
    tags::PATIENT_NAME,
    tags::PATIENT_ID,
    tags::ISSUER_OF_PATIENT_ID,
    tags::TYPE_OF_PATIENT_ID,
    tags::ISSUER_OF_PATIENT_ID_QUALIFIERS_SEQUENCE,
    tags::SOURCE_PATIENT_GROUP_IDENTIFICATION_SEQUENCE,
    tags::GROUP_OF_PATIENTS_IDENTIFICATION_SEQUENCE,
    tags::PATIENT_BIRTH_DATE,
    tags::PATIENT_BIRTH_TIME,
    tags::PATIENT_BIRTH_DATE_IN_ALTERNATIVE_CALENDAR,
    tags::PATIENT_DEATH_DATE_IN_ALTERNATIVE_CALENDAR,
    tags::PATIENT_ALTERNATIVE_CALENDAR,
    tags::PATIENT_SEX,
    tags::PATIENT_INSURANCE_PLAN_CODE_SEQUENCE,
    tags::PATIENT_PRIMARY_LANGUAGE_CODE_SEQUENCE,
    tags::PATIENT_PRIMARY_LANGUAGE_MODIFIER_CODE_SEQUENCE,
    tags::QUALITY_CONTROL_SUBJECT,
    tags::QUALITY_CONTROL_SUBJECT_TYPE_CODE_SEQUENCE,
    tags::STRAIN_DESCRIPTION,
    tags::STRAIN_NOMENCLATURE,
    tags::STRAIN_STOCK_SEQUENCE,
    tags::STRAIN_ADDITIONAL_INFORMATION,
    tags::STRAIN_CODE_SEQUENCE,
    tags::GENETIC_MODIFICATIONS_SEQUENCE,
    OTHER_PATIENT_IDS_TAG,
    tags::OTHER_PATIENT_NAMES,
    tags::OTHER_PATIENT_I_DS_SEQUENCE,
    tags::PATIENT_BIRTH_NAME,
    tags::PATIENT_ADDRESS,
    tags::PATIENT_MOTHER_BIRTH_NAME,
    tags::MILITARY_RANK,
    tags::BRANCH_OF_SERVICE,
    MEDICAL_RECORD_LOCATOR_TAG,
    tags::REFERENCED_PATIENT_PHOTO_SEQUENCE,
    tags::COUNTRY_OF_RESIDENCE,
    tags::REGION_OF_RESIDENCE,
    tags::PATIENT_TELEPHONE_NUMBERS,
    tags::PATIENT_TELECOM_INFORMATION,
    ETHNIC_GROUP_RETIRED_TAG,
    tags::ETHNIC_GROUP_CODE_SEQUENCE,
    tags::ETHNIC_GROUPS,
    tags::PATIENT_RELIGIOUS_PREFERENCE,
    tags::PATIENT_SPECIES_DESCRIPTION,
    tags::PATIENT_SPECIES_CODE_SEQUENCE,
    tags::PATIENT_BREED_DESCRIPTION,
    tags::PATIENT_BREED_CODE_SEQUENCE,
    tags::BREED_REGISTRATION_SEQUENCE,
    tags::RESPONSIBLE_PERSON,
    tags::RESPONSIBLE_PERSON_ROLE,
    tags::RESPONSIBLE_ORGANIZATION,
    tags::PATIENT_COMMENTS,
    tags::PATIENT_IDENTITY_REMOVED,
    tags::DEIDENTIFICATION_METHOD,
    tags::DEIDENTIFICATION_METHOD_CODE_SEQUENCE,
    // Clinical Trial Subject Module (PS3.3 Table C.7-2b)
    tags::CLINICAL_TRIAL_SPONSOR_NAME,
    tags::CLINICAL_TRIAL_PROTOCOL_ID,
    tags::CLINICAL_TRIAL_PROTOCOL_NAME,
    tags::ISSUER_OF_CLINICAL_TRIAL_PROTOCOL_ID,
    tags::OTHER_CLINICAL_TRIAL_PROTOCOL_I_DS_SEQUENCE,
    tags::CLINICAL_TRIAL_SITE_ID,
    tags::CLINICAL_TRIAL_SITE_NAME,
    tags::ISSUER_OF_CLINICAL_TRIAL_SITE_ID,
    tags::CLINICAL_TRIAL_SUBJECT_ID,
    tags::ISSUER_OF_CLINICAL_TRIAL_SUBJECT_ID,
    tags::CLINICAL_TRIAL_SUBJECT_READING_ID,
    tags::ISSUER_OF_CLINICAL_TRIAL_SUBJECT_READING_ID,
    tags::CLINICAL_TRIAL_PROTOCOL_ETHICS_COMMITTEE_NAME,
    tags::CLINICAL_TRIAL_PROTOCOL_ETHICS_COMMITTEE_APPROVAL_NUMBER,
];

/// Extract a canonical fingerprint of DICOM Patient Module (Table C.7-1) and Clinical Trial
/// Subject Module (Table C.7-2b) attributes, excluding Study/Series/Context attributes.
fn extract_patient_identity(object: &InMemDicomObject) -> PatientIdentity {
    let mut patient_module_attrs = BTreeMap::new();
    for element in object.iter() {
        let tag = element.tag();
        if PATIENT_IDENTITY_TAGS.contains(&tag) {
            if let Some(val) = canonicalize_dicom_element(element) {
                patient_module_attrs.insert(tag, val);
            }
        }
    }
    PatientIdentity {
        patient_id: read_trimmed_str(object, tags::PATIENT_ID),
        issuer_of_patient_id: read_trimmed_str(object, tags::ISSUER_OF_PATIENT_ID),
        patient_module_attrs,
    }
}

pub(crate) const EXPLICIT_VR_BIG_ENDIAN_RETIRED: &str = "1.2.840.10008.1.2.2";

pub(crate) fn is_uncompressed_transfer_syntax(ts: &str) -> bool {
    matches!(
        ts,
        uids::IMPLICIT_VR_LITTLE_ENDIAN
            | uids::EXPLICIT_VR_LITTLE_ENDIAN
            | EXPLICIT_VR_BIG_ENDIAN_RETIRED
            | uids::DEFLATED_EXPLICIT_VR_LITTLE_ENDIAN
    )
}

const DICOM_IS_MAX_LEN: usize = 12;

fn read_single_positive_u64(
    object: &InMemDicomObject,
    tag: Tag,
    name: &'static str,
    expected_vr: VR,
) -> std::result::Result<u64, String> {
    let elem = object
        .element(tag)
        .map_err(|_| format!("MR image is missing required {name}"))?;
    if elem.vr() != expected_vr {
        return Err(format!(
            "MR image {name} has invalid VR {} (expected {expected_vr})",
            elem.vr()
        ));
    }
    let val = match expected_vr {
        VR::US => match elem.value() {
            DicomValue::Primitive(PrimitiveValue::U16(values)) => match values.as_slice() {
                [only] => u64::from(*only),
                _ => {
                    return Err(format!(
                        "MR image {name} must be single-valued (got {} values)",
                        values.len()
                    ));
                }
            },
            _ => {
                return Err(format!("MR image {name} has unsupported value encoding"));
            }
        },
        VR::IS => {
            let raw = match elem.value() {
                DicomValue::Primitive(PrimitiveValue::Str(s)) => s.as_str(),
                DicomValue::Primitive(PrimitiveValue::Strs(values)) => match values.as_slice() {
                    [only] => only.as_str(),
                    _ => {
                        return Err(format!(
                            "MR image {name} must be single-valued (got {} values)",
                            values.len()
                        ));
                    }
                },
                _ => {
                    return Err(format!("MR image {name} has unsupported value encoding"));
                }
            };
            if raw.len() > DICOM_IS_MAX_LEN
                || !raw
                    .bytes()
                    .all(|b| b == b' ' || b == b'+' || b == b'-' || b.is_ascii_digit())
            {
                return Err(format!("MR image {name} is not a valid DICOM IS integer"));
            }
            let trimmed = raw.trim_matches(' ');
            let parsed = trimmed
                .parse::<i32>()
                .map_err(|_| format!("MR image {name} is not a valid DICOM IS integer"))?;
            if parsed <= 0 {
                return Err(format!("MR image {name} must be positive (got {parsed})"));
            }
            parsed as u64
        }
        VR::UV => match elem.value() {
            DicomValue::Primitive(PrimitiveValue::U64(values)) => match values.as_slice() {
                [only] => *only,
                _ => {
                    return Err(format!(
                        "MR image {name} must be single-valued (got {} values)",
                        values.len()
                    ));
                }
            },
            DicomValue::Primitive(PrimitiveValue::U8(bytes)) => match bytes.as_slice() {
                [b0, b1, b2, b3, b4, b5, b6, b7] => {
                    u64::from_le_bytes([*b0, *b1, *b2, *b3, *b4, *b5, *b6, *b7])
                }
                _ => {
                    return Err(format!(
                        "MR image {name} must be a single 8-byte UV value (got {} bytes)",
                        bytes.len()
                    ));
                }
            },
            _ => {
                return Err(format!("MR image {name} has unsupported value encoding"));
            }
        },
        _ => {
            return Err(format!("MR image {name} has unsupported value encoding"));
        }
    };
    if val == 0 {
        return Err(format!("MR image {name} must be positive (got 0)"));
    }
    Ok(val)
}

/// Validate `PixelData` `(7FE0,0010)`, raw on-disk Part 10 wire framing, and required MR pixel
/// layout attributes per DICOM PS3.3 §C.8.3.1 (Classic MR), §C.8.13.1 (Enhanced MR), §C.7.6.3
/// (Extended Offset Table), and PS3.5 §7.1.1 / §A.2 / §A.4 / §A.4.2. Returns a specific
/// diagnostic message on failure.
pub(crate) fn validate_mr_pixel_data(
    path: &Path,
    object: &InMemDicomObject,
    sop_class_uid: &str,
    transfer_syntax_uid: Option<&str>,
) -> std::result::Result<(), String> {
    let elem = object
        .element(tags::PIXEL_DATA)
        .map_err(|_| "MR image is missing PixelData".to_string())?;
    if object.element(tags::FLOAT_PIXEL_DATA).is_ok()
        || object.element(tags::DOUBLE_FLOAT_PIXEL_DATA).is_ok()
    {
        return Err(
            "MR image cannot contain both PixelData and FloatPixelData/DoubleFloatPixelData (DICOM PS3.5 §8.2)"
                .to_string(),
        );
    }
    if object.element(tags::PIXEL_DATA_PROVIDER_URL).is_ok() {
        return Err(
            "MR image cannot contain both PixelData and PixelDataProviderURL (DICOM PS3.5 §8.2)"
                .to_string(),
        );
    }
    if !matches!(elem.vr(), VR::OB | VR::OW | VR::UN) {
        return Err(format!(
            "MR image PixelData has invalid VR {} (expected OB, OW, or UN)",
            elem.vr()
        ));
    }

    let rows = read_single_positive_u64(object, tags::ROWS, "Rows", VR::US)?;
    let cols = read_single_positive_u64(object, tags::COLUMNS, "Columns", VR::US)?;
    let samples =
        read_single_positive_u64(object, tags::SAMPLES_PER_PIXEL, "SamplesPerPixel", VR::US)?;
    if samples != 1 {
        return Err(format!(
            "MR image requires SamplesPerPixel=1 (got {samples})"
        ));
    }
    let bits_allocated =
        read_single_positive_u64(object, tags::BITS_ALLOCATED, "BitsAllocated", VR::US)?;
    if sop_class_uid == CLASSIC_MR_IMAGE_STORAGE && bits_allocated != 16 {
        return Err(format!(
            "Classic MR image requires BitsAllocated=16 (got {bits_allocated})"
        ));
    }
    if sop_class_uid == ENHANCED_MR_IMAGE_STORAGE && !matches!(bits_allocated, 8 | 16) {
        return Err(format!(
            "Enhanced MR image requires BitsAllocated=8 or 16 (got {bits_allocated})"
        ));
    }
    let bits_stored = read_single_positive_u64(object, tags::BITS_STORED, "BitsStored", VR::US)?;
    if bits_stored > bits_allocated {
        return Err(format!(
            "MR image BitsStored ({bits_stored}) exceeds BitsAllocated ({bits_allocated})"
        ));
    }
    if sop_class_uid == ENHANCED_MR_IMAGE_STORAGE {
        let valid_combo = matches!((bits_allocated, bits_stored), (8, 8) | (16, 12) | (16, 16));
        if !valid_combo {
            return Err(format!(
                "Enhanced MR image requires BitsStored=8 for BitsAllocated=8 or BitsStored=12/16 for BitsAllocated=16 (got BitsAllocated={bits_allocated}, BitsStored={bits_stored})"
            ));
        }
    }
    let high_bit_elem = object
        .element(tags::HIGH_BIT)
        .map_err(|_| "MR image is missing required HighBit".to_string())?;
    if high_bit_elem.vr() != VR::US {
        return Err(format!(
            "MR image HighBit has invalid VR {} (expected US)",
            high_bit_elem.vr()
        ));
    }
    let high_bit = match high_bit_elem.value() {
        DicomValue::Primitive(PrimitiveValue::U16(values)) => match values.as_slice() {
            [only] => u64::from(*only),
            _ => {
                return Err(format!(
                    "MR image HighBit must be single-valued (got {} values)",
                    values.len()
                ));
            }
        },
        _ => return Err("MR image HighBit has unsupported value encoding".to_string()),
    };
    if high_bit >= bits_allocated {
        return Err(format!(
            "MR image HighBit ({high_bit}) must be less than BitsAllocated ({bits_allocated})"
        ));
    }
    if high_bit != bits_stored - 1 {
        return Err(format!(
            "MR image HighBit ({high_bit}) must equal BitsStored - 1 ({})",
            bits_stored - 1
        ));
    }
    let pr_elem = object
        .element(tags::PIXEL_REPRESENTATION)
        .map_err(|_| "MR image is missing required PixelRepresentation".to_string())?;
    if pr_elem.vr() != VR::US {
        return Err(format!(
            "MR image PixelRepresentation has invalid VR {} (expected US)",
            pr_elem.vr()
        ));
    }
    let pr = match pr_elem.value() {
        DicomValue::Primitive(PrimitiveValue::U16(values)) => match values.as_slice() {
            [only] => *only,
            _ => {
                return Err(format!(
                    "MR image PixelRepresentation must be single-valued (got {} values)",
                    values.len()
                ));
            }
        },
        _ => {
            return Err("MR image PixelRepresentation has unsupported value encoding".to_string());
        }
    };
    if pr > 1 {
        return Err(format!(
            "MR image PixelRepresentation must be 0 or 1 (got {pr})"
        ));
    }
    let pi_elem = object
        .element(tags::PHOTOMETRIC_INTERPRETATION)
        .map_err(|_| "MR image is missing required PhotometricInterpretation".to_string())?;
    if pi_elem.vr() != VR::CS {
        return Err(format!(
            "MR image PhotometricInterpretation has invalid VR {} (expected CS)",
            pi_elem.vr()
        ));
    }
    let pi = match pi_elem.value() {
        DicomValue::Primitive(PrimitiveValue::Str(s)) => s.trim_matches(['\0', ' ']),
        DicomValue::Primitive(PrimitiveValue::Strs(values)) => match values.as_slice() {
            [only] => only.trim_matches(['\0', ' ']),
            _ => {
                return Err(format!(
                    "MR image PhotometricInterpretation must be single-valued (got {} values)",
                    values.len()
                ));
            }
        },
        _ => {
            return Err(
                "MR image PhotometricInterpretation has unsupported value encoding".to_string(),
            );
        }
    };
    if sop_class_uid == ENHANCED_MR_IMAGE_STORAGE {
        if pi != "MONOCHROME2" {
            return Err(format!(
                "Enhanced MR image with SamplesPerPixel=1 requires PhotometricInterpretation MONOCHROME2 (got '{pi}')"
            ));
        }
    } else if !matches!(pi, "MONOCHROME1" | "MONOCHROME2") {
        return Err(format!(
            "MR image with SamplesPerPixel=1 requires PhotometricInterpretation MONOCHROME1 or MONOCHROME2 (got '{pi}')"
        ));
    }
    if let Some(raw_lut_shape) = read_trimmed_str(object, tags::PRESENTATION_LUT_SHAPE) {
        let lut_shape = raw_lut_shape.trim_matches(['\0', ' ']);
        if (pi == "MONOCHROME2" && lut_shape == "INVERSE")
            || (pi == "MONOCHROME1" && lut_shape == "IDENTITY")
        {
            return Err(format!(
                "MR image PresentationLUTShape '{lut_shape}' conflicts with PhotometricInterpretation '{pi}'"
            ));
        }
    }
    let frames = if sop_class_uid == ENHANCED_MR_IMAGE_STORAGE
        || object.element(tags::NUMBER_OF_FRAMES).is_ok()
    {
        read_single_positive_u64(object, tags::NUMBER_OF_FRAMES, "NumberOfFrames", VR::IS)?
    } else {
        1
    };
    if sop_class_uid == CLASSIC_MR_IMAGE_STORAGE && frames != 1 {
        return Err(format!(
            "Classic MR image must be single-frame (got NumberOfFrames={frames})"
        ));
    }

    validate_part10_mr_wire(path)?;
    if let Some(ts) = transfer_syntax_uid {
        if is_uncompressed_transfer_syntax(ts) {
            validate_no_nested_encapsulated_pixel_data(object, ts, 0)?;
        }
    }

    let layout = NativePixelLayout {
        rows,
        cols,
        samples,
        frames,
        bits_allocated,
    };

    match elem.value() {
        DicomValue::Primitive(PrimitiveValue::U8(bytes)) => {
            if object.element(tags::EXTENDED_OFFSET_TABLE).is_ok()
                || object.element(tags::EXTENDED_OFFSET_TABLE_LENGTHS).is_ok()
            {
                return Err(
                    "uncompressed native MR image cannot contain ExtendedOffsetTable or ExtendedOffsetTableLengths"
                        .to_string(),
                );
            }
            if object
                .element(tags::ENCAPSULATED_PIXEL_DATA_VALUE_TOTAL_LENGTH)
                .is_ok()
            {
                return Err(
                    "uncompressed native MR image cannot contain EncapsulatedPixelDataValueTotalLength"
                        .to_string(),
                );
            }
            validate_native_pixel_bytes(bytes.len() as u64, elem.vr(), layout, transfer_syntax_uid)
        }
        DicomValue::Primitive(PrimitiveValue::U16(words)) => {
            if object.element(tags::EXTENDED_OFFSET_TABLE).is_ok()
                || object.element(tags::EXTENDED_OFFSET_TABLE_LENGTHS).is_ok()
            {
                return Err(
                    "uncompressed native MR image cannot contain ExtendedOffsetTable or ExtendedOffsetTableLengths"
                        .to_string(),
                );
            }
            if object
                .element(tags::ENCAPSULATED_PIXEL_DATA_VALUE_TOTAL_LENGTH)
                .is_ok()
            {
                return Err(
                    "uncompressed native MR image cannot contain EncapsulatedPixelDataValueTotalLength"
                        .to_string(),
                );
            }
            validate_native_pixel_bytes(
                (words.len() as u64).saturating_mul(2),
                elem.vr(),
                layout,
                transfer_syntax_uid,
            )
        }
        DicomValue::PixelSequence(seq) => {
            if let Some(ts) = transfer_syntax_uid {
                if is_uncompressed_transfer_syntax(ts) {
                    return Err(format!(
                        "uncompressed transfer syntax '{ts}' cannot contain encapsulated PixelData"
                    ));
                }
            }
            if elem.vr() != VR::OB {
                return Err(format!(
                    "encapsulated MR image PixelData must use VR OB (got {})",
                    elem.vr()
                ));
            }
            let fragments = seq.fragments();
            if fragments.is_empty() {
                return Err("MR image has empty encapsulated PixelData".to_string());
            }
            let mut fragment_starts: Vec<u64> = Vec::with_capacity(fragments.len());
            let mut cursor: u64 = 0;
            for (idx, frag) in fragments.iter().enumerate() {
                if frag.is_empty() {
                    return Err("MR image has empty encapsulated PixelData fragment".to_string());
                }
                if frag.len() % 2 != 0 {
                    return Err(format!(
                        "encapsulated MR image PixelData fragment {idx} has odd length {} (DICOM requires even item lengths)",
                        frag.len()
                    ));
                }
                fragment_starts.push(cursor);
                cursor = cursor
                    .checked_add(8)
                    .and_then(|v| v.checked_add(frag.len() as u64))
                    .ok_or_else(|| {
                        "encapsulated MR image PixelData fragment offsets overflow".to_string()
                    })?;
            }
            if transfer_syntax_uid == Some(uids::RLE_LOSSLESS) {
                if fragments.len() as u64 != frames {
                    return Err(format!(
                        "RLE-encapsulated MR image requires one fragment per frame (got {} fragment(s) for {frames} declared frame(s))",
                        fragments.len()
                    ));
                }
            } else if (fragments.len() as u64) < frames {
                return Err(format!(
                    "encapsulated MR image has fewer PixelData fragments ({}) than declared frames ({frames})",
                    fragments.len()
                ));
            }
            let is_rle = transfer_syntax_uid == Some(uids::RLE_LOSSLESS);
            let offset_table = seq.offset_table();
            if !offset_table.is_empty() {
                if object.element(tags::EXTENDED_OFFSET_TABLE).is_ok()
                    || object.element(tags::EXTENDED_OFFSET_TABLE_LENGTHS).is_ok()
                {
                    return Err(
                        "encapsulated MR image must have an empty Basic Offset Table when Extended Offset Table is present"
                            .to_string(),
                    );
                }
                if offset_table.len() as u64 != frames {
                    return Err(format!(
                        "encapsulated MR image Basic Offset Table has {} entries for {frames} declared frames",
                        offset_table.len()
                    ));
                }
                let valid_starts: BTreeSet<u64> = fragment_starts.iter().copied().collect();
                let mut prev_offset: Option<u64> = None;
                for (idx, &raw_offset) in offset_table.iter().enumerate() {
                    let offset = u64::from(raw_offset);
                    if idx == 0 && offset != 0 {
                        return Err(format!(
                            "encapsulated MR image Basic Offset Table entry 0 must be 0 (got {offset})"
                        ));
                    }
                    if let Some(prev) = prev_offset {
                        if offset <= prev {
                            return Err(format!(
                                "encapsulated MR image Basic Offset Table entry {idx} (offset {offset}) is not strictly increasing after {prev}"
                            ));
                        }
                    }
                    if is_rle {
                        if fragment_starts.get(idx).copied() != Some(offset) {
                            return Err(format!(
                                "encapsulated MR image Basic Offset Table entry {idx} (offset {offset}) does not match fragment {idx} boundary ({})",
                                fragment_starts.get(idx).copied().unwrap_or(0)
                            ));
                        }
                    } else if !valid_starts.contains(&offset) {
                        return Err(format!(
                            "encapsulated MR image Basic Offset Table entry {idx} (offset {offset}) does not match a PixelData fragment boundary"
                        ));
                    }
                    prev_offset = Some(offset);
                }
            } else {
                validate_extended_offset_table(
                    object,
                    fragments,
                    &fragment_starts,
                    frames,
                    is_rle,
                )?;
            }
            if object
                .element(tags::ENCAPSULATED_PIXEL_DATA_VALUE_TOTAL_LENGTH)
                .is_ok()
            {
                let total_len = read_single_positive_u64(
                    object,
                    tags::ENCAPSULATED_PIXEL_DATA_VALUE_TOTAL_LENGTH,
                    "EncapsulatedPixelDataValueTotalLength",
                    VR::UV,
                )?;
                let frag_sum: u64 = fragments
                    .iter()
                    .try_fold(0_u64, |acc, frag| acc.checked_add(frag.len() as u64))
                    .ok_or_else(|| {
                        "encapsulated MR image PixelData total fragment length overflows"
                            .to_string()
                    })?;
                // Per DICOM PS3.3 §C.7.6.6 / §C.7.6.16, EncapsulatedPixelDataValueTotalLength
                // equals the combined length of all fragments excluding trailing even-length
                // padding ONLY from the final fragment.
                let eot_expected_total: Option<u64> = object
                    .element(tags::EXTENDED_OFFSET_TABLE_LENGTHS)
                    .ok()
                    .and_then(|el| read_ov_u64_values(el, "ExtendedOffsetTableLengths").ok())
                    .and_then(|vals| {
                        let last_len = *vals.last()?;
                        let prefix_sum = fragments
                            .get(..fragments.len().saturating_sub(1))?
                            .iter()
                            .try_fold(0_u64, |acc, frag| acc.checked_add(frag.len() as u64))?;
                        prefix_sum.checked_add(last_len)
                    });
                if let Some(expected_total) = eot_expected_total {
                    if total_len != expected_total {
                        return Err(format!(
                            "encapsulated MR image EncapsulatedPixelDataValueTotalLength ({total_len}) does not match expected encapsulated byte length ({expected_total})"
                        ));
                    }
                } else {
                    // Per DICOM PS3.5 §G.3.2 / §G.5, RLE segments are individually padded to even
                    // length with a 64-byte header, so RLE fragments never have a 1-byte trailing
                    // encapsulation pad.
                    let allow_final_pad =
                        !is_rle && fragments.last().and_then(|f| f.last().copied()) == Some(0);
                    let matches_total = total_len == frag_sum
                        || (allow_final_pad && total_len.saturating_add(1) == frag_sum);
                    if !matches_total {
                        return Err(format!(
                            "encapsulated MR image EncapsulatedPixelDataValueTotalLength ({total_len}) does not match encapsulated fragment byte length ({frag_sum})"
                        ));
                    }
                }
            }
            Ok(())
        }
        DicomValue::Primitive(PrimitiveValue::Empty) => {
            Err("MR image has empty PixelData".to_string())
        }
        _ => Err("MR image has unsupported PixelData value encoding".to_string()),
    }
}

fn read_ov_u64_values(
    elem: &DataElement<InMemDicomObject>,
    name: &str,
) -> std::result::Result<Vec<u64>, String> {
    if elem.vr() != VR::OV {
        return Err(format!(
            "MR image {name} must use VR OV (got {})",
            elem.vr()
        ));
    }
    match elem.value() {
        DicomValue::Primitive(PrimitiveValue::U64(vals)) => Ok(vals.iter().copied().collect()),
        DicomValue::Primitive(PrimitiveValue::U8(bytes)) => {
            let (chunks, remainder) = bytes.as_chunks::<8>();
            if !remainder.is_empty() {
                return Err(format!(
                    "MR image {name} has byte length {} that is not a multiple of 8",
                    bytes.len()
                ));
            }
            Ok(chunks.iter().copied().map(u64::from_le_bytes).collect())
        }
        DicomValue::Primitive(PrimitiveValue::Empty) => Ok(Vec::new()),
        _ => Err(format!("MR image {name} has unsupported value encoding")),
    }
}

fn validate_extended_offset_table(
    object: &InMemDicomObject,
    fragments: &[Vec<u8>],
    fragment_starts: &[u64],
    frames: u64,
    is_rle: bool,
) -> std::result::Result<(), String> {
    let eot_elem = object.element(tags::EXTENDED_OFFSET_TABLE).ok();
    let eot_lengths_elem = object.element(tags::EXTENDED_OFFSET_TABLE_LENGTHS).ok();
    let Some(eot_elem) = eot_elem else {
        return if eot_lengths_elem.is_some() {
            Err(
                "encapsulated MR image has ExtendedOffsetTableLengths without ExtendedOffsetTable"
                    .to_string(),
            )
        } else {
            Ok(())
        };
    };

    if fragments.len() as u64 != frames {
        return Err(format!(
            "encapsulated MR image with ExtendedOffsetTable requires one fragment per frame (got {} fragment(s) for {frames} declared frame(s))",
            fragments.len()
        ));
    }
    let offsets = read_ov_u64_values(eot_elem, "ExtendedOffsetTable")?;
    if offsets.is_empty() {
        return Err("encapsulated MR image ExtendedOffsetTable cannot be empty".to_string());
    }
    if offsets.len() as u64 != frames {
        return Err(format!(
            "encapsulated MR image ExtendedOffsetTable has {} entries for {frames} declared frames",
            offsets.len()
        ));
    }
    for (idx, &offset) in offsets.iter().enumerate() {
        if idx == 0 && offset != 0 {
            return Err(format!(
                "encapsulated MR image ExtendedOffsetTable entry 0 must be 0 (got {offset})"
            ));
        }
        let expected = fragment_starts.get(idx).copied().unwrap_or(0);
        if offset != expected {
            return Err(format!(
                "encapsulated MR image ExtendedOffsetTable entry {idx} (offset {offset}) does not match fragment {idx} boundary ({expected})"
            ));
        }
    }

    let Some(eot_lengths_elem) = eot_lengths_elem else {
        return Err(
            "encapsulated MR image with ExtendedOffsetTable requires ExtendedOffsetTableLengths (7FE0,0002)"
                .to_string(),
        );
    };
    let lengths = read_ov_u64_values(eot_lengths_elem, "ExtendedOffsetTableLengths")?;
    if lengths.len() as u64 != frames {
        return Err(format!(
            "encapsulated MR image ExtendedOffsetTableLengths has {} entries for {frames} declared frames",
            lengths.len()
        ));
    }
    for (idx, &frame_len) in lengths.iter().enumerate() {
        let frag = fragments.get(idx);
        let frag_len = frag.map_or(0, |f| f.len() as u64);
        let allow_pad = !is_rle && frag.and_then(|f| f.last().copied()) == Some(0);
        let matches = frame_len > 0
            && (frame_len == frag_len || (allow_pad && frame_len.saturating_add(1) == frag_len));
        if !matches {
            return Err(format!(
                "encapsulated MR image ExtendedOffsetTableLengths entry {idx} ({frame_len}) does not match fragment {idx} length ({frag_len})"
            ));
        }
    }
    Ok(())
}

fn validate_no_nested_encapsulated_pixel_data(
    object: &InMemDicomObject,
    ts_uid: &str,
    depth: usize,
) -> std::result::Result<(), String> {
    if depth > 64 {
        return Err("DICOM sequence nesting exceeded maximum supported depth (64)".to_string());
    }
    for elem in object {
        match elem.value() {
            DicomValue::PixelSequence(_) if depth > 0 => {
                return Err(format!(
                    "uncompressed transfer syntax '{ts_uid}' cannot contain encapsulated PixelData"
                ));
            }
            DicomValue::Sequence(seq) => {
                for item in seq.items() {
                    validate_no_nested_encapsulated_pixel_data(item, ts_uid, depth + 1)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy)]
struct NativePixelLayout {
    rows: u64,
    cols: u64,
    samples: u64,
    frames: u64,
    bits_allocated: u64,
}

fn validate_native_pixel_bytes(
    actual_bytes: u64,
    vr: VR,
    layout: NativePixelLayout,
    transfer_syntax_uid: Option<&str>,
) -> std::result::Result<(), String> {
    if let Some(ts) = transfer_syntax_uid {
        if !is_uncompressed_transfer_syntax(ts) {
            return Err(format!(
                "encapsulated transfer syntax '{ts}' requires encapsulated PixelData"
            ));
        }
        if ts != uids::IMPLICIT_VR_LITTLE_ENDIAN && layout.bits_allocated > 8 && vr != VR::OW {
            return Err(format!(
                "Explicit VR {}-bit native PixelData must use VR OW (got {vr})",
                layout.bits_allocated
            ));
        }
    }
    if actual_bytes == 0 {
        return Err("MR image has empty PixelData".to_string());
    }
    let expected_bits = layout
        .rows
        .checked_mul(layout.cols)
        .and_then(|v| v.checked_mul(layout.samples))
        .and_then(|v| v.checked_mul(layout.frames))
        .and_then(|v| v.checked_mul(layout.bits_allocated))
        .ok_or_else(|| "MR image pixel dimensions overflow expected byte count".to_string())?;
    let expected_bytes = expected_bits.div_ceil(8);
    if actual_bytes < expected_bytes {
        return Err(format!(
            "MR image has truncated native PixelData ({actual_bytes} bytes < {expected_bytes} bytes expected for {}x{}x{} @ {}-bit)",
            layout.rows, layout.cols, layout.frames, layout.bits_allocated
        ));
    }
    Ok(())
}

pub(crate) fn read_raw_part10_meta(path: &Path) -> Result<Option<FileMetaTable>> {
    let mut file = File::open(path).map_err(|source| DicomError::Io {
        action: "opening DICOM file for Part 10 meta",
        path: path.to_path_buf(),
        source,
    })?;
    let mut header = [0_u8; 132];
    let mut total = 0usize;
    while total < header.len() {
        let n = file
            .read(&mut header[total..])
            .map_err(|source| DicomError::Io {
                action: "reading DICOM header",
                path: path.to_path_buf(),
                source,
            })?;
        if n == 0 {
            break;
        }
        total += n;
    }
    let dicm_offset = if total == 132 && &header[128..132] == b"DICM" {
        128_u64
    } else if total >= 4 && &header[0..4] == b"DICM" {
        0_u64
    } else {
        return Ok(None);
    };
    file.seek(SeekFrom::Start(dicm_offset))
        .map_err(|source| DicomError::Io {
            action: "seeking Part 10 meta",
            path: path.to_path_buf(),
            source,
        })?;
    let meta =
        FileMetaTable::from_reader(BufReader::new(file)).map_err(|err| DicomError::DicomRead {
            path: path.to_path_buf(),
            detail: err.to_string(),
        })?;
    Ok(Some(meta))
}

/// Maximum characters preserved in `ProtocolName (0018,1030)` before Philips R12.2.0
/// `PrideImportExport_win_cs.exe -t IMPDicom` prepends `"PRIDE-"` (6 chars + 58 = 64 LO limit).
const PRIDE_IMPORT_PROTOCOL_MAX_CHARS: usize = 58;

/// Update `ProtocolName (0018,1030)` on each private staged derived `.dcm` file in `paths` to
/// match its `SeriesDescription (0008,103E)` (truncated to 58 characters).
///
/// Philips R12.2.0 `PrideImportExport_win_cs.exe -t IMPDicom` (`ImportDicom::SetUpImages`)
/// overwrites both `ProtocolName` and `SeriesDescription` with `"PRIDE-" + ProtocolName`.
/// Stamping `ProtocolName` on the private staging copies **before** pre-publish Classic MR
/// validation ensures every byte atomically exposed in `PrideInternalOutputseries` is the exact
/// stamped, flushed (`sync_all`), validated DICOM while leaving `<work_dir>\derived-dicom`
/// untouched.
///
/// # Errors
/// Returns [`DicomError::Io`], [`DicomError::InvalidAttribute`], [`DicomError::DicomRead`], or
/// [`DicomError::DicomWrite`].
pub fn stamp_protocol_name_on_files(paths: &[PathBuf]) -> Result<usize> {
    let mut updated = 0usize;
    for path in paths {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let parent_meta = fs::symlink_metadata(parent).map_err(|source| DicomError::Io {
                action: "inspecting staged DICOM directory before ProtocolName stamping",
                path: parent.to_path_buf(),
                source,
            })?;
            if parent_meta.file_type().is_symlink() {
                return Err(DicomError::Io {
                    action: "refusing symbolic link for staged DICOM directory",
                    path: parent.to_path_buf(),
                    source: io::Error::new(io::ErrorKind::InvalidInput, "symbolic link refused"),
                });
            }
        }
        let file_meta = fs::symlink_metadata(path).map_err(|source| DicomError::Io {
            action: "inspecting staged DICOM file before ProtocolName stamping",
            path: path.clone(),
            source,
        })?;
        if file_meta.file_type().is_symlink() {
            return Err(DicomError::Io {
                action: "refusing symbolic link for staged DICOM file",
                path: path.clone(),
                source: io::Error::new(io::ErrorKind::InvalidInput, "symbolic link refused"),
            });
        }
        if !file_meta.file_type().is_file() {
            return Err(DicomError::Io {
                action: "staged DICOM path is not a regular file",
                path: path.clone(),
                source: io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"),
            });
        }

        let mut obj = open_dicom_file(path)?;
        let Some(desc) = read_trimmed_str(&obj, tags::SERIES_DESCRIPTION) else {
            return Err(DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "SeriesDescription",
                detail: "derived DICOM is missing SeriesDescription required for legacy ProtocolName stamping"
                    .to_string(),
            });
        };
        let proto: String = desc
            .chars()
            .take(PRIDE_IMPORT_PROTOCOL_MAX_CHARS)
            .collect::<String>()
            .trim_end()
            .to_string();
        if proto.is_empty() {
            return Err(DicomError::InvalidAttribute {
                path: path.clone(),
                attribute: "SeriesDescription",
                detail: "derived DICOM has empty SeriesDescription required for legacy ProtocolName stamping"
                    .to_string(),
            });
        }
        obj.put_element(DataElement::new(
            tags::PROTOCOL_NAME,
            VR::LO,
            PrimitiveValue::from(proto),
        ));

        let tmp_path = path.with_extension("dcm.tmp");
        let write_result = (|| -> Result<()> {
            let tmp_file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)
                .map_err(|source| DicomError::Io {
                    action: "creating temporary staged DICOM during ProtocolName update",
                    path: tmp_path.clone(),
                    source,
                })?;
            let mut writer = BufWriter::new(tmp_file);
            obj.write_all(&mut writer)
                .map_err(|err| DicomError::DicomWrite {
                    path: tmp_path.clone(),
                    detail: err.to_string(),
                })?;
            writer.flush().map_err(|source| DicomError::Io {
                action: "flushing temporary staged DICOM",
                path: tmp_path.clone(),
                source,
            })?;
            let inner = writer.into_inner().map_err(|err| DicomError::Io {
                action: "finishing buffered temporary staged DICOM",
                path: tmp_path.clone(),
                source: err.into_error(),
            })?;
            inner.sync_all().map_err(|source| DicomError::Io {
                action: "syncing temporary staged DICOM",
                path: tmp_path.clone(),
                source,
            })?;
            Ok(())
        })();
        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        if let Err(source) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(DicomError::Io {
                action: "replacing staged DICOM after ProtocolName update",
                path: path.clone(),
                source,
            });
        }
        updated += 1;
    }

    Ok(updated)
}

fn new_uid() -> String {
    format!("{DICOM_UID_ROOT}.{}", uuid::Uuid::new_v4().as_u128())
}

fn put_str(object: &mut InMemDicomObject, tag: Tag, vr: VR, value: impl Into<String>) {
    object.put_element(DataElement::new(
        tag,
        vr,
        PrimitiveValue::from(value.into()),
    ));
}

fn put_u16(object: &mut InMemDicomObject, tag: Tag, value: u16) {
    object.put_element(DataElement::new(tag, VR::US, PrimitiveValue::from(value)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use ndarray::Array3;

    #[test]
    fn writes_quantitative_ms_series_and_roundtrips_metadata_and_pixels() {
        let temp = tempfile::tempdir().unwrap();
        let series_uid = new_uid();
        let study_uid = new_uid();
        let for_uid = new_uid();
        let mut src_paths = Vec::new();
        let mut src_sops = Vec::new();

        for (i, z) in [0.0_f64, 3.0_f64].into_iter().enumerate() {
            let sop = new_uid();
            src_sops.push(sop.clone());
            let mut obj = InMemDicomObject::new_empty();
            put_str(
                &mut obj,
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            );
            put_str(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, &sop);
            put_str(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, &series_uid);
            put_str(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, &study_uid);
            put_str(&mut obj, tags::FRAME_OF_REFERENCE_UID, VR::UI, &for_uid);
            put_u16(&mut obj, tags::SAMPLES_PER_PIXEL, 1);
            put_str(
                &mut obj,
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            );
            put_u16(&mut obj, tags::ROWS, 2);
            put_u16(&mut obj, tags::COLUMNS, 2);
            put_u16(&mut obj, tags::BITS_ALLOCATED, 16);
            put_u16(&mut obj, tags::BITS_STORED, 16);
            put_u16(&mut obj, tags::HIGH_BIT, 15);
            put_u16(&mut obj, tags::PIXEL_REPRESENTATION, 0);
            put_u16(&mut obj, tags::SMALLEST_IMAGE_PIXEL_VALUE, 10);
            put_u16(&mut obj, tags::LARGEST_IMAGE_PIXEL_VALUE, 999);
            use dicom::core::value::PixelFragmentSequence;
            // Valid DICOM PS3.5 Annex G (§G.3.1) RLE Lossless 2x2 16-bit frame (all 4 pixels =
            // 100 = 0x0064) with separate per-row runs (never crossing row boundaries):
            // 64-byte header (2 segments at offsets 64 and 68)
            // + Segment 1 (high bytes): row 0 [0xFF, 0x00] + row 1 [0xFF, 0x00]
            // + Segment 2 (low bytes):  row 0 [0xFF, 0x64] + row 1 [0xFF, 0x64] = 72 bytes.
            let mut rle_frame = vec![0_u8; 72];
            rle_frame[0..4].copy_from_slice(&2_u32.to_le_bytes());
            rle_frame[4..8].copy_from_slice(&64_u32.to_le_bytes());
            rle_frame[8..12].copy_from_slice(&68_u32.to_le_bytes());
            rle_frame[64..68].copy_from_slice(&[0xFF, 0x00, 0xFF, 0x00]);
            rle_frame[68..72].copy_from_slice(&[0xFF, 0x64, 0xFF, 0x64]);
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
                PrimitiveValue::from(72_u64),
            ));
            put_str(&mut obj, tags::PRESENTATION_LUT_SHAPE, VR::CS, "IDENTITY");
            obj.put_element(DataElement::new(
                Tag(0x6000, 0x0010),
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(
                Tag(0x6000, 0x0011),
                VR::US,
                PrimitiveValue::from(2_u16),
            ));
            obj.put_element(DataElement::new(Tag(0x6000, 0x0040), VR::CS, "G"));
            obj.put_element(DataElement::new(
                Tag(0x6000, 0x0050),
                VR::SS,
                PrimitiveValue::I16(vec![1_i16, 1_i16].into()),
            ));
            obj.put_element(DataElement::new(
                Tag(0x6000, 0x3000),
                VR::OB,
                PrimitiveValue::U8(vec![0xFF_u8, 0x00_u8].into()),
            ));
            put_str(&mut obj, tags::PIXEL_SPACING, VR::DS, "1\\1");
            put_str(
                &mut obj,
                tags::IMAGE_ORIENTATION_PATIENT,
                VR::DS,
                "1\\0\\0\\0\\1\\0",
            );
            put_str(
                &mut obj,
                tags::IMAGE_POSITION_PATIENT,
                VR::DS,
                format!("0\\0\\{z}"),
            );
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OB,
                PixelFragmentSequence::new(Vec::<u32>::new(), vec![rle_frame]),
            ));
            let path = temp.path().join(format!("src_{i}.dcm"));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::RLE_LOSSLESS)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid(&sop),
            )
            .unwrap()
            .write_to_file(&path)
            .unwrap();
            src_paths.push(path);
        }

        let mut data = Array3::from_elem((2, 2, 2), 50.0_f32);
        data[[0, 0, 0]] = 40.0;
        data[[1, 0, 0]] = 42.0;
        data[[0, 1, 0]] = f32::NAN;
        data[[1, 1, 0]] = 46.0;
        data[[0, 0, 1]] = 50.0;
        data[[1, 0, 1]] = 52.0;
        data[[0, 1, 1]] = 54.0;
        data[[1, 1, 1]] = 56.0;
        let affine = [
            [-1.0, 0.0, 0.0, 0.0],
            [0.0, -1.0, 0.0, 0.0],
            [0.0, 0.0, 3.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        let vol = NiftiVolume::from_array(data, affine).unwrap();
        let out_dir = temp.path().join("derived");
        let mode = DerivedOutputMode::QuantitativeMap {
            series_description: "MAPSS T1rho (ms)".to_string(),
            image_type: "DERIVED\\PRIMARY\\OTHER\\QUANTITATIVE".to_string(),
            derivation_description: "QIBA MSK MAPSS T1rho map".to_string(),
            rescale_type: "MS".to_string(),
            lut_label: "T1RHO_MS".to_string(),
            lut_explanation: "Cartilage T1rho relaxation time in milliseconds".to_string(),
            ucum_code: "ms".to_string(),
            ucum_meaning: "millisecond".to_string(),
            fixed_rescale: Some((0.01, 0.0)),
            window: Some(("45".to_string(), "90".to_string())),
        };
        let written = write_derived_classic_series(&vol, &src_paths, &out_dir, 2, &mode).unwrap();

        assert_eq!(written.len(), 2);
        // Repeated series_index must refuse to overwrite existing files.
        assert!(write_derived_classic_series(&vol, &src_paths, &out_dir, 2, &mode).is_err());

        for (slice_idx, out_path) in written.iter().enumerate() {
            let out_obj = open_file(out_path).unwrap();
            let raw_meta = read_raw_part10_meta(out_path).unwrap().unwrap();
            let out_sop = read_trimmed_str(&out_obj, tags::SOP_INSTANCE_UID).unwrap();
            assert_eq!(raw_meta.media_storage_sop_instance_uid(), out_sop);
            assert_eq!(
                raw_meta.media_storage_sop_class_uid(),
                CLASSIC_MR_IMAGE_STORAGE
            );
            assert_eq!(
                out_obj
                    .element(tags::PIXEL_PADDING_VALUE)
                    .unwrap()
                    .to_int::<u16>()
                    .unwrap(),
                0
            );
            assert!(out_obj.element(tags::SMALLEST_IMAGE_PIXEL_VALUE).is_err());
            assert!(out_obj.element(tags::LARGEST_IMAGE_PIXEL_VALUE).is_err());
            assert!(out_obj.element(tags::EXTENDED_OFFSET_TABLE).is_err());
            assert!(out_obj
                .element(tags::EXTENDED_OFFSET_TABLE_LENGTHS)
                .is_err());
            assert!(out_obj
                .element(tags::ENCAPSULATED_PIXEL_DATA_VALUE_TOTAL_LENGTH)
                .is_err());
            assert!(out_obj.element(tags::FLOAT_PIXEL_DATA).is_err());
            assert!(out_obj.element(tags::DOUBLE_FLOAT_PIXEL_DATA).is_err());
            assert!(out_obj.element(tags::PIXEL_DATA_PROVIDER_URL).is_err());
            assert!(out_obj.element(tags::PRESENTATION_LUT_SHAPE).is_err());
            assert!(out_obj.element(Tag(0x6000, 0x0010)).is_err());
            assert!(out_obj.element(Tag(0x6000, 0x0011)).is_err());
            assert!(out_obj.element(Tag(0x6000, 0x0040)).is_err());
            assert!(out_obj.element(Tag(0x6000, 0x0050)).is_err());
            assert!(out_obj.element(Tag(0x6000, 0x3000)).is_err());
            let src_seq = out_obj
                .element(tags::SOURCE_IMAGE_SEQUENCE)
                .unwrap()
                .items()
                .unwrap();
            assert_eq!(
                src_seq[0]
                    .element(Tag(0x0008, 0x1155))
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .trim_end_matches(['\0', ' ']),
                src_sops[slice_idx]
            );
        }

        let first = open_file(&written[0]).unwrap();
        let pixels = first
            .element(tags::PIXEL_DATA)
            .unwrap()
            .to_multi_int::<u16>()
            .unwrap();
        assert_eq!(pixels[0], 4000); // 40.00 ms
        assert_eq!(pixels[2], 0); // NaN at voxel (0, 1, 0) -> row=1, col=0 -> reserved padding 0
    }

    #[test]
    fn strip_stale_source_tags_removes_pixel_data_provider_url_lut_shape_and_overlays() {
        let mut obj = InMemDicomObject::new_empty();
        put_str(
            &mut obj,
            tags::PIXEL_DATA_PROVIDER_URL,
            VR::UR,
            "https://example.invalid/pixels",
        );
        put_str(&mut obj, tags::PRESENTATION_LUT_SHAPE, VR::CS, "IDENTITY");
        for group in (0x6000_u16..=0x601E_u16).step_by(2) {
            put_u16(&mut obj, Tag(group, 0x0010), 2);
            put_u16(&mut obj, Tag(group, 0x0011), 2);
            put_str(&mut obj, Tag(group, 0x0040), VR::CS, "G");
            obj.put_element(DataElement::new(
                Tag(group, 0x0050),
                VR::SS,
                PrimitiveValue::I16(vec![1_i16, 1].into()),
            ));
            obj.put_element(DataElement::new(
                Tag(group, 0x3000),
                VR::OB,
                PrimitiveValue::U8(vec![0xFF, 0x00].into()),
            ));
        }
        // Odd private group 0x6001 and standard PatientID must be preserved.
        put_str(&mut obj, Tag(0x6001, 0x0010), VR::LO, "ODD_PRIVATE_CREATOR");
        put_str(&mut obj, tags::PATIENT_ID, VR::LO, "KEEP_ME");

        strip_stale_source_tags(&mut obj);

        assert!(obj.element(tags::PIXEL_DATA_PROVIDER_URL).is_err());
        assert!(obj.element(tags::PRESENTATION_LUT_SHAPE).is_err());
        for group in (0x6000_u16..=0x601E_u16).step_by(2) {
            assert!(
                obj.element(Tag(group, 0x0010)).is_err(),
                "overlay group {group:#06X} (0010) must be stripped"
            );
            assert!(
                obj.element(Tag(group, 0x0011)).is_err(),
                "overlay group {group:#06X} (0011) must be stripped"
            );
            assert!(
                obj.element(Tag(group, 0x0040)).is_err(),
                "overlay group {group:#06X} (0040) must be stripped"
            );
            assert!(
                obj.element(Tag(group, 0x0050)).is_err(),
                "overlay group {group:#06X} (0050) must be stripped"
            );
            assert!(
                obj.element(Tag(group, 0x3000)).is_err(),
                "overlay group {group:#06X} (3000) must be stripped"
            );
        }
        assert_eq!(
            read_trimmed_str(&obj, Tag(0x6001, 0x0010)).as_deref(),
            Some("ODD_PRIVATE_CREATOR")
        );
        assert_eq!(
            read_trimmed_str(&obj, tags::PATIENT_ID).as_deref(),
            Some("KEEP_ME")
        );
    }

    #[test]
    fn rejects_missing_for_or_pixel_data_and_rolls_back_on_slice_collision() {
        let temp = tempfile::tempdir().unwrap();
        let series_uid = new_uid();
        let study_uid = new_uid();
        let for_uid = new_uid();

        let make_slice = |name: &str, z: f64, with_for: bool, with_pixels: bool| {
            let sop = new_uid();
            let mut obj = InMemDicomObject::new_empty();
            put_str(
                &mut obj,
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            );
            put_str(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, &sop);
            put_str(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, &series_uid);
            put_str(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, &study_uid);
            if with_for {
                put_str(&mut obj, tags::FRAME_OF_REFERENCE_UID, VR::UI, &for_uid);
            }
            put_u16(&mut obj, tags::SAMPLES_PER_PIXEL, 1);
            put_str(
                &mut obj,
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            );
            put_u16(&mut obj, tags::ROWS, 2);
            put_u16(&mut obj, tags::COLUMNS, 2);
            put_u16(&mut obj, tags::BITS_ALLOCATED, 16);
            put_u16(&mut obj, tags::BITS_STORED, 16);
            put_u16(&mut obj, tags::HIGH_BIT, 15);
            put_u16(&mut obj, tags::PIXEL_REPRESENTATION, 0);
            put_str(&mut obj, tags::PIXEL_SPACING, VR::DS, "1\\1");
            put_str(
                &mut obj,
                tags::IMAGE_ORIENTATION_PATIENT,
                VR::DS,
                "1\\0\\0\\0\\1\\0",
            );
            put_str(
                &mut obj,
                tags::IMAGE_POSITION_PATIENT,
                VR::DS,
                format!("0\\0\\{z}"),
            );
            if with_pixels {
                obj.put_element(DataElement::new(
                    tags::PIXEL_DATA,
                    VR::OW,
                    PrimitiveValue::U16(vec![100_u16; 4].into()),
                ));
            }
            let path = temp.path().join(name);
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid(&sop),
            )
            .unwrap()
            .write_to_file(&path)
            .unwrap();
            path
        };

        let no_for = make_slice("no_for.dcm", 0.0, false, true);
        let no_pix = make_slice("no_pix.dcm", 0.0, true, false);
        let valid_0 = make_slice("valid_0.dcm", 0.0, true, true);
        let valid_1 = make_slice("valid_1.dcm", 3.0, true, true);

        let vol = NiftiVolume::from_array(
            Array3::from_elem((2, 2, 2), 1.0_f32),
            [
                [-1.0, 0.0, 0.0, 0.0],
                [0.0, -1.0, 0.0, 0.0],
                [0.0, 0.0, 3.0, 0.0],
                [0.0, 0.0, 0.0, 1.0],
            ],
        )
        .unwrap();
        let mode = DerivedOutputMode::LabelMap {
            series_description: "Labels".to_string(),
            image_type: "DERIVED\\PRIMARY\\OTHER\\SEGMENTATION".to_string(),
            derivation_description: "test".to_string(),
            emit_voxel_count_comment: false,
        };

        assert!(write_derived_classic_series(
            &vol,
            &[no_for],
            &temp.path().join("out_no_for"),
            1,
            &mode
        )
        .is_err());
        assert!(write_derived_classic_series(
            &vol,
            &[no_pix],
            &temp.path().join("out_no_pix"),
            1,
            &mode
        )
        .is_err());

        // Pre-create slice 2 to simulate a collision; slice 1 must roll back while pre-existing slice 2 stays intact.
        let collide_dir = temp.path().join("collide_out");
        fs::create_dir_all(&collide_dir).unwrap();
        let pre_existing = collide_dir.join(derived_filename(1, 2));
        fs::write(&pre_existing, b"other-writer").unwrap();

        assert!(
            write_derived_classic_series(&vol, &[valid_0, valid_1], &collide_dir, 1, &mode)
                .is_err()
        );
        assert!(!collide_dir.join(derived_filename(1, 1)).exists());
        assert_eq!(fs::read(&pre_existing).unwrap(), b"other-writer");
    }

    #[test]
    fn rejects_conflicting_patient_id_or_issuer_within_reference_stack() {
        let temp = tempfile::tempdir().unwrap();
        let study_uid = new_uid();
        let series_uid = new_uid();
        let for_uid = new_uid();
        let make_patient_slice = |name: &str, z: f64, pid: &str, issuer: &str| {
            let sop = new_uid();
            let mut obj = InMemDicomObject::new_empty();
            put_str(
                &mut obj,
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            );
            put_str(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, &sop);
            put_str(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, &series_uid);
            put_str(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, &study_uid);
            put_str(&mut obj, tags::FRAME_OF_REFERENCE_UID, VR::UI, &for_uid);
            put_str(&mut obj, tags::PATIENT_ID, VR::LO, pid);
            put_str(&mut obj, tags::ISSUER_OF_PATIENT_ID, VR::LO, issuer);
            put_str(&mut obj, tags::PATIENT_NAME, VR::PN, "DOE^JANE");
            put_u16(&mut obj, tags::SAMPLES_PER_PIXEL, 1);
            put_str(
                &mut obj,
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            );
            put_u16(&mut obj, tags::ROWS, 2);
            put_u16(&mut obj, tags::COLUMNS, 2);
            put_u16(&mut obj, tags::BITS_ALLOCATED, 16);
            put_u16(&mut obj, tags::BITS_STORED, 16);
            put_u16(&mut obj, tags::HIGH_BIT, 15);
            put_u16(&mut obj, tags::PIXEL_REPRESENTATION, 0);
            put_str(&mut obj, tags::PIXEL_SPACING, VR::DS, "1\\1");
            put_str(
                &mut obj,
                tags::IMAGE_ORIENTATION_PATIENT,
                VR::DS,
                "1\\0\\0\\0\\1\\0",
            );
            put_str(
                &mut obj,
                tags::IMAGE_POSITION_PATIENT,
                VR::DS,
                format!("0\\0\\{z}"),
            );
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![100_u16; 4].into()),
            ));
            let path = temp.path().join(name);
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid(&sop),
            )
            .unwrap()
            .write_to_file(&path)
            .unwrap();
            path
        };

        let vol = NiftiVolume::from_array(
            Array3::from_elem((2, 2, 2), 1.0_f32),
            [
                [-1.0, 0.0, 0.0, 0.0],
                [0.0, -1.0, 0.0, 0.0],
                [0.0, 0.0, 3.0, 0.0],
                [0.0, 0.0, 0.0, 1.0],
            ],
        )
        .unwrap();
        let mode = DerivedOutputMode::LabelMap {
            series_description: "Labels".to_string(),
            image_type: "DERIVED\\PRIMARY\\OTHER\\SEGMENTATION".to_string(),
            derivation_description: "test".to_string(),
            emit_voxel_count_comment: false,
        };

        // Mixed PatientID within the same Study/Series/FrameOfReference must fail before writing.
        let s_p1 = make_patient_slice("p1.dcm", 0.0, "P1", "HOSP_A");
        let s_p2 = make_patient_slice("p2.dcm", 3.0, "P2", "HOSP_A");
        let out_pid = temp.path().join("out_mixed_pid");
        let err_pid = write_derived_classic_series(&vol, &[s_p1.clone(), s_p2], &out_pid, 1, &mode)
            .unwrap_err();
        assert!(err_pid.to_string().contains("conflicting patient identity"));
        assert!(!out_pid.exists());

        // Mixed IssuerOfPatientID with identical PatientID must also fail before writing.
        let s_iss_b = make_patient_slice("iss_b.dcm", 3.0, "P1", "HOSP_B");
        let out_iss = temp.path().join("out_mixed_issuer");
        let err_iss =
            write_derived_classic_series(&vol, &[s_p1, s_iss_b], &out_iss, 1, &mode).unwrap_err();
        assert!(err_iss.to_string().contains("conflicting patient identity"));
        assert!(!out_iss.exists());

        // Blank primary IDs with conflicting OtherPatientIDsSequence items must also fail before writing.
        let make_other_id_slice = |name: &str, z: f64, alt_id: &str| {
            let p = make_patient_slice(name, z, "", "");
            let mut obj = open_file(&p).unwrap();
            obj.remove_element(tags::PATIENT_ID);
            obj.remove_element(tags::ISSUER_OF_PATIENT_ID);
            let mut item = InMemDicomObject::new_empty();
            put_str(&mut item, tags::PATIENT_ID, VR::LO, alt_id);
            put_str(&mut item, tags::ISSUER_OF_PATIENT_ID, VR::LO, "HOSP_A");
            obj.put_element(DataElement::new(
                tags::OTHER_PATIENT_I_DS_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![item]),
            ));
            obj.write_to_file(&p).unwrap();
            p
        };
        let alt_1 = make_other_id_slice("alt1.dcm", 0.0, "ALT_1");
        let alt_2 = make_other_id_slice("alt2.dcm", 3.0, "ALT_2");
        let out_alt = temp.path().join("out_mixed_alt");
        let err_alt =
            write_derived_classic_series(&vol, &[alt_1, alt_2], &out_alt, 1, &mode).unwrap_err();
        assert!(err_alt.to_string().contains("conflicting patient identity"));
        assert!(!out_alt.exists());

        // Blank primary IDs with conflicting ReferencedPatientSequence SOP Instance UIDs must also fail.
        let make_ref_patient_slice = |name: &str, z: f64, ref_sop: &str| {
            let p = make_patient_slice(name, z, "", "");
            let mut obj = open_file(&p).unwrap();
            obj.remove_element(tags::PATIENT_ID);
            obj.remove_element(tags::ISSUER_OF_PATIENT_ID);
            let mut item = InMemDicomObject::new_empty();
            put_str(
                &mut item,
                tags::REFERENCED_SOP_CLASS_UID,
                VR::UI,
                "1.2.840.10008.3.1.2.1.1",
            );
            put_str(
                &mut item,
                tags::REFERENCED_SOP_INSTANCE_UID,
                VR::UI,
                ref_sop,
            );
            obj.put_element(DataElement::new(
                tags::REFERENCED_PATIENT_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![item]),
            ));
            obj.write_to_file(&p).unwrap();
            p
        };
        let ref_1 = make_ref_patient_slice("ref1.dcm", 0.0, &new_uid());
        let ref_2 = make_ref_patient_slice("ref2.dcm", 3.0, &new_uid());
        let out_ref = temp.path().join("out_mixed_ref_patient");
        let err_ref =
            write_derived_classic_series(&vol, &[ref_1, ref_2], &out_ref, 1, &mode).unwrap_err();
        assert!(err_ref.to_string().contains("conflicting patient identity"));
        assert!(!out_ref.exists());

        // Blank primary IDs with conflicting ReferencedPatientPhotoSequence (0010,1100) using
        // standard nested ReferencedSOPSequence (0008,1199) must fail before writing output.
        let make_photo_slice = |name: &str, z: f64, photo_sop: &str| {
            let p = make_patient_slice(name, z, "", "");
            let mut obj = open_file(&p).unwrap();
            obj.remove_element(tags::PATIENT_ID);
            obj.remove_element(tags::ISSUER_OF_PATIENT_ID);
            let mut sop_item = InMemDicomObject::new_empty();
            put_str(
                &mut sop_item,
                tags::REFERENCED_SOP_CLASS_UID,
                VR::UI,
                "1.2.840.10008.5.1.4.1.1.77.1.4",
            );
            put_str(
                &mut sop_item,
                tags::REFERENCED_SOP_INSTANCE_UID,
                VR::UI,
                photo_sop,
            );
            let mut photo_item = InMemDicomObject::new_empty();
            photo_item.put_element(DataElement::new(
                tags::REFERENCED_SOP_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![sop_item]),
            ));
            obj.put_element(DataElement::new(
                tags::REFERENCED_PATIENT_PHOTO_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![photo_item]),
            ));
            obj.write_to_file(&p).unwrap();
            p
        };
        let photo_1 = make_photo_slice("photo1.dcm", 0.0, &new_uid());
        let photo_2 = make_photo_slice("photo2.dcm", 3.0, &new_uid());
        let out_photo = temp.path().join("out_mixed_photo");
        let err_photo =
            write_derived_classic_series(&vol, &[photo_1, photo_2], &out_photo, 1, &mode)
                .unwrap_err();
        assert!(err_photo
            .to_string()
            .contains("conflicting patient identity"));
        assert!(!out_photo.exists());

        // Conflicting IssuerOfClinicalTrialSubjectID (0012,0041) with matching subject ID must fail.
        let make_ct_slice = |name: &str, z: f64, issuer: &str| {
            let p = make_patient_slice(name, z, "", "");
            let mut obj = open_file(&p).unwrap();
            obj.remove_element(tags::PATIENT_ID);
            obj.remove_element(tags::ISSUER_OF_PATIENT_ID);
            put_str(&mut obj, tags::CLINICAL_TRIAL_SUBJECT_ID, VR::LO, "SUBJ-1");
            put_str(&mut obj, Tag(0x0012, 0x0041), VR::LO, issuer);
            obj.write_to_file(&p).unwrap();
            p
        };
        let ct_1 = make_ct_slice("ct1.dcm", 0.0, "TRIAL_ISS_A");
        let ct_2 = make_ct_slice("ct2.dcm", 3.0, "TRIAL_ISS_B");
        let out_ct = temp.path().join("out_mixed_ct_issuer");
        let err_ct =
            write_derived_classic_series(&vol, &[ct_1, ct_2], &out_ct, 1, &mode).unwrap_err();
        assert!(err_ct.to_string().contains("conflicting patient identity"));
        assert!(!out_ct.exists());

        // Reordered OtherPatientNames and legacy OtherPatientIDs are equivalent sets and must succeed.
        let make_alias_slice = |name: &str, z: f64, other_names: &str, other_ids: &str| {
            let p = make_patient_slice(name, z, "P1", "HOSP_A");
            let mut obj = open_file(&p).unwrap();
            put_str(&mut obj, tags::OTHER_PATIENT_NAMES, VR::PN, other_names);
            put_str(&mut obj, Tag(0x0010, 0x1000), VR::LO, other_ids);
            obj.write_to_file(&p).unwrap();
            p
        };
        let alias_1 = make_alias_slice("al1.dcm", 0.0, "ALPHA^ONE\\BETA^TWO", "ID1\\ID2\\ID1");
        let alias_2 = make_alias_slice("al2.dcm", 3.0, "BETA^TWO^\\ALPHA^ONE", "ID2\\ID1");
        let out_alias = temp.path().join("out_reordered_aliases");
        let alias_written =
            write_derived_classic_series(&vol, &[alias_1, alias_2], &out_alias, 1, &mode).unwrap();
        assert_eq!(alias_written.len(), 2);

        // Patient Study Module tags in group 0x0010 (e.g. PatientWeight "70" vs "70.0") and
        // Clinical Trial Study Module tags (e.g. ConsentForClinicalTrialUseSequence 0012,0083)
        // must not trigger false patient identity conflicts.
        let wt_1 = make_patient_slice("wt1.dcm", 0.0, "P1", "HOSP_A");
        let wt_2 = make_patient_slice("wt2.dcm", 3.0, "P1", "HOSP_A");
        {
            let mut obj1 = open_file(&wt_1).unwrap();
            put_str(&mut obj1, tags::PATIENT_WEIGHT, VR::DS, "70");
            let mut consent_item = InMemDicomObject::new_empty();
            put_str(&mut consent_item, tags::DISTRIBUTION_TYPE, VR::CS, "PUBLIC");
            put_str(
                &mut consent_item,
                tags::CONSENT_FOR_DISTRIBUTION_FLAG,
                VR::CS,
                "YES",
            );
            obj1.put_element(DataElement::new(
                tags::CONSENT_FOR_CLINICAL_TRIAL_USE_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![consent_item]),
            ));
            obj1.write_to_file(&wt_1).unwrap();
            let mut obj2 = open_file(&wt_2).unwrap();
            put_str(&mut obj2, tags::PATIENT_WEIGHT, VR::DS, "70.0");
            obj2.write_to_file(&wt_2).unwrap();
        }
        let out_wt = temp.path().join("out_patient_weight_and_consent");
        let wt_written =
            write_derived_classic_series(&vol, &[wt_1, wt_2], &out_wt, 1, &mode).unwrap();
        assert_eq!(wt_written.len(), 2);

        // Conflicting Clinical Trial Protocol/Site issuers (0012,0022 / 0012,0032) and Patient
        // Module sequences such as GeneticModificationsSequence (0010,0221) must be rejected.
        for (label, tag, val_a, val_b) in [
            (
                "protocol_issuer",
                tags::ISSUER_OF_CLINICAL_TRIAL_PROTOCOL_ID,
                "PROTO_ISS_A",
                "PROTO_ISS_B",
            ),
            (
                "site_issuer",
                tags::ISSUER_OF_CLINICAL_TRIAL_SITE_ID,
                "SITE_ISS_A",
                "SITE_ISS_B",
            ),
        ] {
            let s1 = make_patient_slice(&format!("{label}_1.dcm"), 0.0, "P1", "HOSP_A");
            let s2 = make_patient_slice(&format!("{label}_2.dcm"), 3.0, "P1", "HOSP_A");
            for (p, val) in [(&s1, val_a), (&s2, val_b)] {
                let mut obj = open_file(p).unwrap();
                put_str(
                    &mut obj,
                    tags::CLINICAL_TRIAL_PROTOCOL_ID,
                    VR::LO,
                    "PROTO-1",
                );
                put_str(&mut obj, tags::CLINICAL_TRIAL_SITE_ID, VR::LO, "SITE-1");
                put_str(&mut obj, tag, VR::LO, val);
                obj.write_to_file(p).unwrap();
            }
            let out_conflict = temp.path().join(format!("out_{label}_conflict"));
            assert!(
                write_derived_classic_series(&vol, &[s1, s2], &out_conflict, 1, &mode).is_err()
            );
            assert!(!out_conflict.exists());
        }

        let gm_1 = make_patient_slice("gm1.dcm", 0.0, "P1", "HOSP_A");
        let gm_2 = make_patient_slice("gm2.dcm", 3.0, "P1", "HOSP_A");
        for (p, desc) in [(&gm_1, "MOD_ALPHA"), (&gm_2, "MOD_BETA")] {
            let mut obj = open_file(p).unwrap();
            let mut item = InMemDicomObject::new_empty();
            put_str(
                &mut item,
                tags::GENETIC_MODIFICATIONS_DESCRIPTION,
                VR::UC,
                desc,
            );
            obj.put_element(DataElement::new(
                tags::GENETIC_MODIFICATIONS_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![item]),
            ));
            obj.write_to_file(p).unwrap();
        }
        let out_gm = temp.path().join("out_genetic_mod_conflict");
        assert!(write_derived_classic_series(&vol, &[gm_1, gm_2], &out_gm, 1, &mode).is_err());
        assert!(!out_gm.exists());

        // Quantitative range [-f32::MAX, f32::MAX] whose intercept overflows finite f32 must be
        // rejected before writing infinite Philips private ScaleIntercept tags.
        let philips_slice = make_patient_slice("philips_ext.dcm", 0.0, "P1", "HOSP_A");
        {
            let mut obj = open_file(&philips_slice).unwrap();
            put_str(
                &mut obj,
                Tag(PHILIPS_MR_GROUP, 0x0010),
                VR::LO,
                PHILIPS_MR_IMAGING_DD_001,
            );
            obj.write_to_file(&philips_slice).unwrap();
        }
        let mut extreme_arr = Array3::from_elem((2, 2, 1), f32::MAX);
        extreme_arr[[0, 0, 0]] = -f32::MAX;
        let extreme_vol = NiftiVolume::from_array(
            extreme_arr,
            [
                [-1.0, 0.0, 0.0, 0.0],
                [0.0, -1.0, 0.0, 0.0],
                [0.0, 0.0, 3.0, 0.0],
                [0.0, 0.0, 0.0, 1.0],
            ],
        )
        .unwrap();
        let quant_mode = DerivedOutputMode::QuantitativeMap {
            series_description: "Extreme".to_string(),
            image_type: "DERIVED\\PRIMARY\\T2 MAP".to_string(),
            derivation_description: "test".to_string(),
            rescale_type: "ms".to_string(),
            lut_label: "T2".to_string(),
            lut_explanation: "T2".to_string(),
            ucum_code: "ms".to_string(),
            ucum_meaning: "millisecond".to_string(),
            fixed_rescale: None,
            window: None,
        };
        let out_extreme = temp.path().join("out_extreme_philips");
        assert!(write_derived_classic_series(
            &extreme_vol,
            &[philips_slice],
            &out_extreme,
            1,
            &quant_mode
        )
        .is_err());
        assert!(!out_extreme.exists());
    }

    #[test]
    fn samples_each_slice_using_its_own_header_geometry_and_rejects_duplicate_source_sops() {
        let temp = tempfile::tempdir().unwrap();
        let series_uid = new_uid();
        let study_uid = new_uid();
        let for_uid = new_uid();

        let make_slice = |name: &str, sop: &str, z: f64, col_spacing: &str| {
            let mut obj = InMemDicomObject::new_empty();
            put_str(
                &mut obj,
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            );
            put_str(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, sop);
            put_str(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, &series_uid);
            put_str(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, &study_uid);
            put_str(&mut obj, tags::FRAME_OF_REFERENCE_UID, VR::UI, &for_uid);
            put_str(&mut obj, tags::PATIENT_ID, VR::LO, "P1");
            put_u16(&mut obj, tags::SAMPLES_PER_PIXEL, 1);
            put_str(
                &mut obj,
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            );
            put_u16(&mut obj, tags::ROWS, 2);
            put_u16(&mut obj, tags::COLUMNS, 2);
            put_u16(&mut obj, tags::BITS_ALLOCATED, 16);
            put_u16(&mut obj, tags::BITS_STORED, 16);
            put_u16(&mut obj, tags::HIGH_BIT, 15);
            put_u16(&mut obj, tags::PIXEL_REPRESENTATION, 0);
            put_str(
                &mut obj,
                tags::PIXEL_SPACING,
                VR::DS,
                format!("1.0000\\{col_spacing}"),
            );
            put_str(
                &mut obj,
                tags::IMAGE_ORIENTATION_PATIENT,
                VR::DS,
                "1\\0\\0\\0\\1\\0",
            );
            put_str(
                &mut obj,
                tags::IMAGE_POSITION_PATIENT,
                VR::DS,
                format!("0\\0\\{z}"),
            );
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![100_u16; 4].into()),
            ));
            let path = temp.path().join(name);
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid(sop),
            )
            .unwrap()
            .write_to_file(&path)
            .unwrap();
            path
        };

        // Voxel i=0 sits at LPS x = 0.50045 (covers [0.00045, 1.00045) -> label 3);
        // voxel i=1 sits at LPS x = 1.50045 (covers [1.00045, 2.00045) -> label 7).
        // Therefore col=1 with spacing 1.0000 (LPS x=1.0000) maps to label 3, whereas
        // col=1 with spacing 1.0009 (LPS x=1.0009) maps to label 7, regardless of input order.
        let mut arr = Array3::from_elem((2, 2, 2), 3.0_f32);
        for j in 0..2 {
            for k in 0..2 {
                arr[[1, j, k]] = 7.0_f32;
            }
        }
        let vol = NiftiVolume::from_array(
            arr,
            [
                [-1.0, 0.0, 0.0, -0.50045],
                [0.0, -1.0, 0.0, 0.0],
                [0.0, 0.0, 3.0, 0.0],
                [0.0, 0.0, 0.0, 1.0],
            ],
        )
        .unwrap();
        let mode = DerivedOutputMode::LabelMap {
            series_description: "Labels".to_string(),
            image_type: "DERIVED\\PRIMARY\\LABEL".to_string(),
            derivation_description: "test".to_string(),
            emit_voxel_count_comment: false,
        };

        let sop_a = new_uid();
        let sop_b = new_uid();
        let slice_a = make_slice("sp_a.dcm", &sop_a, 0.0, "1.0000");
        let slice_b = make_slice("sp_b.dcm", &sop_b, 3.0, "1.0009");

        for (label, order) in [
            ("forward", vec![slice_a.clone(), slice_b.clone()]),
            ("reversed", vec![slice_b.clone(), slice_a.clone()]),
        ] {
            let out_dir = temp.path().join(format!("out_geom_{label}"));
            let written = write_derived_classic_series(&vol, &order, &out_dir, 1, &mode).unwrap();
            assert_eq!(written.len(), 2);
            let px0: Vec<u16> = open_file(&written[0])
                .unwrap()
                .element(tags::PIXEL_DATA)
                .unwrap()
                .to_multi_int()
                .unwrap();
            let px1: Vec<u16> = open_file(&written[1])
                .unwrap()
                .element(tags::PIXEL_DATA)
                .unwrap()
                .to_multi_int()
                .unwrap();
            // Slice 0 (z=0, col spacing 1.0000): (row=0, col=1) -> index 1 => label 3.
            assert_eq!(px0[1], 3, "{label}: z=0 col=1 must match 1.0000 spacing");
            // Slice 1 (z=3, col spacing 1.0009): (row=0, col=1) -> index 1 => label 7.
            assert_eq!(px1[1], 7, "{label}: z=3 col=1 must match 1.0009 spacing");
        }

        // Duplicate source SOPInstanceUID across two positions must be rejected before writing.
        let shared_sop = new_uid();
        let dup_1 = make_slice("dup_sop_1.dcm", &shared_sop, 0.0, "1.0000");
        let dup_2 = make_slice("dup_sop_2.dcm", &shared_sop, 3.0, "1.0000");
        let out_dup = temp.path().join("out_dup_sop");
        assert!(matches!(
            write_derived_classic_series(&vol, &[dup_1, dup_2], &out_dup, 1, &mode),
            Err(DicomError::InvalidGeometry { .. })
        ));
        assert!(!out_dup.exists());

        // Stack-wide pixel spacing spread [1.0009, 1.0000, 1.0018] exceeds PIXEL_SPACING_TOLERANCE_MM
        // (0.0018 > 0.001) even though both extremes are within 0.001 of the first slice (1.0009).
        let sp_mid = make_slice("spread_mid.dcm", &new_uid(), 0.0, "1.0009");
        let sp_lo = make_slice("spread_lo.dcm", &new_uid(), 3.0, "1.0000");
        let sp_hi = make_slice("spread_hi.dcm", &new_uid(), 6.0, "1.0018");
        let out_spread = temp.path().join("out_spacing_spread");
        assert!(matches!(
            write_derived_classic_series(&vol, &[sp_mid, sp_lo, sp_hi], &out_spread, 1, &mode),
            Err(DicomError::InvalidGeometry { .. })
        ));
        assert!(!out_spread.exists());

        // Shared stack normal: 3 slices at large offset (x=300) with exact 3 mm z-steps and an
        // in-tolerance orientation jitter (~9e-5 rad) must be accepted (not distorted by per-slice
        // normals), whereas 2 slices at the EXACT SAME origin (x=300, z=0) with distinct SOP UIDs
        // and the same orientation jitter must be rejected as zero-spaced.
        let make_jittered = |name: &str, sop: &str, x: f64, z: f64, theta: f64| {
            let p = make_slice(name, sop, z, "1.0000");
            let mut obj = open_file(&p).unwrap();
            put_str(
                &mut obj,
                tags::IMAGE_POSITION_PATIENT,
                VR::DS,
                format!("{x}\\0\\{z}"),
            );
            put_str(
                &mut obj,
                tags::IMAGE_ORIENTATION_PATIENT,
                VR::DS,
                format!("{:.10}\\0\\{:.10}\\0\\1\\0", theta.cos(), theta.sin()),
            );
            obj.write_to_file(&p).unwrap();
            p
        };
        let j0 = make_jittered("jit_0.dcm", &new_uid(), 300.0, 0.0, 0.0);
        let j1 = make_jittered("jit_1.dcm", &new_uid(), 300.0, 3.0, 9.0e-5);
        let j2 = make_jittered("jit_2.dcm", &new_uid(), 300.0, 6.0, 0.0);
        let out_jit_ok = temp.path().join("out_jit_ok");
        let jit_written =
            write_derived_classic_series(&vol, &[j0, j1, j2], &out_jit_ok, 1, &mode).unwrap();
        assert_eq!(jit_written.len(), 3);

        let dup_pos_a = make_jittered("same_orig_a.dcm", &new_uid(), 300.0, 0.0, 0.0);
        let dup_pos_b = make_jittered("same_orig_b.dcm", &new_uid(), 300.0, 0.0, 9.0e-5);
        let out_same_orig = temp.path().join("out_same_orig");
        assert!(matches!(
            write_derived_classic_series(&vol, &[dup_pos_a, dup_pos_b], &out_same_orig, 1, &mode),
            Err(DicomError::InvalidGeometry { .. })
        ));
        assert!(!out_same_orig.exists());
    }

    #[test]
    fn nifti_grid_writer_reuses_clean_source_spacing_and_handles_off_plane_frame_uid() {
        let temp = tempfile::tempdir().unwrap();
        let study_uid = new_uid();
        let series_uid = new_uid();
        let source_for = new_uid();
        let sop0 = new_uid();
        let sop1 = new_uid();

        let make_slice = |name: &str, sop: &str, z: f64| -> PathBuf {
            let path = temp.path().join(name);
            let mut obj = InMemDicomObject::new_empty();
            put_str(
                &mut obj,
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            );
            put_str(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, sop);
            put_str(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, &study_uid);
            put_str(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, &series_uid);
            put_str(&mut obj, tags::FRAME_OF_REFERENCE_UID, VR::UI, &source_for);
            put_str(&mut obj, tags::PATIENT_ID, VR::LO, "PAT-GRID");
            put_str(
                &mut obj,
                tags::IMAGE_TYPE,
                VR::CS,
                "ORIGINAL\\PRIMARY\\M\\FFE",
            );
            put_str(
                &mut obj,
                tags::IMAGE_ORIENTATION_PATIENT,
                VR::DS,
                "1\\0\\0\\0\\1\\0",
            );
            put_str(
                &mut obj,
                tags::IMAGE_POSITION_PATIENT,
                VR::DS,
                format!("0\\0\\{z}"),
            );
            put_str(&mut obj, tags::PIXEL_SPACING, VR::DS, "1.1\\1.1");
            put_str(&mut obj, tags::SLICE_THICKNESS, VR::DS, "2.0");
            put_str(&mut obj, tags::SPACING_BETWEEN_SLICES, VR::DS, "2.0");
            put_u16(&mut obj, tags::ROWS, 2);
            put_u16(&mut obj, tags::COLUMNS, 2);
            put_u16(&mut obj, tags::BITS_ALLOCATED, 16);
            put_u16(&mut obj, tags::BITS_STORED, 16);
            put_u16(&mut obj, tags::HIGH_BIT, 15);
            put_u16(&mut obj, tags::PIXEL_REPRESENTATION, 0);
            put_u16(&mut obj, tags::SAMPLES_PER_PIXEL, 1);
            put_str(
                &mut obj,
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            );
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![10, 20, 30, 40].into()),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid(sop),
            )
            .unwrap()
            .write_to_file(&path)
            .unwrap();
            path
        };

        let s0 = make_slice("src0.dcm", &sop0, 0.0);
        let s1 = make_slice("src1.dcm", &sop1, 2.0);
        let mode = DerivedOutputMode::QuantitativeMap {
            series_description: "QSM susceptibility map".to_string(),
            image_type: "DERIVED\\PRIMARY\\OTHER\\QUANTITATIVE".to_string(),
            derivation_description: "Direct NIfTI grid export".to_string(),
            rescale_type: "PPM".to_string(),
            lut_label: "QSM_PPM".to_string(),
            lut_explanation: "Susceptibility in ppm".to_string(),
            ucum_code: "10*-6".to_string(),
            ucum_meaning: "parts per million".to_string(),
            fixed_rescale: None,
            window: None,
        };

        // 1. Matched grid with float32-noisy spacings: preserves source FrameOfReferenceUID,
        // per-slice SourceImageSequence, and clean source spacing DS strings.
        let matched_affine = [
            [-1.10000002384186, 0.0, 0.0, 0.0],
            [0.0, -1.09999994200553, 0.0, 0.0],
            [0.0, 0.0, 1.99999967850243, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        let matched_vol = NiftiVolume::from_array(
            ndarray::Array3::from_elem((2, 2, 2), 0.05_f32),
            matched_affine,
        )
        .unwrap();
        let out_matched = temp.path().join("out_matched");
        let written = write_nifti_grid_classic_series(
            &matched_vol,
            &[s0.clone(), s1.clone()],
            &out_matched,
            1,
            &mode,
        )
        .unwrap();
        assert_eq!(written.len(), 2);
        for (idx, expected_sop) in [&sop0, &sop1].into_iter().enumerate() {
            let obj = open_file(&written[idx]).unwrap();
            assert_eq!(
                read_trimmed_str(&obj, tags::FRAME_OF_REFERENCE_UID).as_deref(),
                Some(source_for.as_str())
            );
            assert_eq!(
                read_trimmed_str(&obj, tags::PIXEL_SPACING).as_deref(),
                Some("1.1\\1.1")
            );
            assert_eq!(
                read_trimmed_str(&obj, tags::SLICE_THICKNESS).as_deref(),
                Some("2.0")
            );
            let ref_sop = read_trimmed_str(
                &obj.element(tags::SOURCE_IMAGE_SEQUENCE)
                    .unwrap()
                    .items()
                    .unwrap()[0],
                Tag(0x0008, 0x1155),
            );
            assert_eq!(ref_sop.as_deref(), Some(expected_sop.as_str()));
        }

        // 2. Off-plane grid (shifted by 10 mm): mints fresh FrameOfReferenceUID and omits
        // SourceImageSequence rather than citing an unrelated slice.
        let shifted_affine = [
            [-1.1, 0.0, 0.0, -10.0],
            [0.0, -1.1, 0.0, 0.0],
            [0.0, 0.0, 2.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        let shifted_vol = NiftiVolume::from_array(
            ndarray::Array3::from_elem((2, 2, 2), 0.05_f32),
            shifted_affine,
        )
        .unwrap();
        let out_shifted = temp.path().join("out_shifted");
        let shifted_written =
            write_nifti_grid_classic_series(&shifted_vol, &[s0, s1], &out_shifted, 1, &mode)
                .unwrap();
        assert_eq!(shifted_written.len(), 2);
        for path in &shifted_written {
            let obj = open_file(path).unwrap();
            assert_ne!(
                read_trimmed_str(&obj, tags::FRAME_OF_REFERENCE_UID).as_deref(),
                Some(source_for.as_str())
            );
            assert!(obj.element(tags::SOURCE_IMAGE_SEQUENCE).is_err());
        }
    }

    fn write_philips_source_slice(
        dir: &Path,
        name: &str,
        sop_uid: &str,
        z: f64,
        scale_slope: f32,
    ) -> PathBuf {
        use crate::philips::{
            private_tag, PHILIPS_MR_GROUP, PHILIPS_MR_IMAGING_DD_001, PHILIPS_MR_SCALE_INTERCEPT,
            PHILIPS_MR_SCALE_SLOPE,
        };
        let mut obj = InMemDicomObject::new_empty();
        put_str(
            &mut obj,
            tags::SOP_CLASS_UID,
            VR::UI,
            CLASSIC_MR_IMAGE_STORAGE,
        );
        put_str(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, sop_uid);
        put_str(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, "2.25.9100");
        put_str(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, "2.25.9101");
        put_str(&mut obj, tags::FRAME_OF_REFERENCE_UID, VR::UI, "2.25.9102");
        put_str(&mut obj, tags::PATIENT_ID, VR::LO, "PAT-CE");
        put_str(&mut obj, tags::PATIENT_NAME, VR::PN, "CELL^EXACT");
        put_str(
            &mut obj,
            tags::IMAGE_ORIENTATION_PATIENT,
            VR::DS,
            "1\\0\\0\\0\\1\\0",
        );
        put_str(
            &mut obj,
            tags::IMAGE_POSITION_PATIENT,
            VR::DS,
            format!("0\\0\\{z}"),
        );
        put_str(&mut obj, tags::PIXEL_SPACING, VR::DS, "1.0\\1.0");
        put_str(&mut obj, tags::SLICE_THICKNESS, VR::DS, "3.0");
        put_str(&mut obj, tags::RESCALE_SLOPE, VR::DS, "1");
        put_str(&mut obj, tags::RESCALE_INTERCEPT, VR::DS, "0");
        put_str(
            &mut obj,
            Tag(PHILIPS_MR_GROUP, 0x0010),
            VR::LO,
            PHILIPS_MR_IMAGING_DD_001,
        );
        obj.put_element(DataElement::new(
            private_tag(PHILIPS_MR_GROUP, 0x10, PHILIPS_MR_SCALE_INTERCEPT),
            VR::FL,
            PrimitiveValue::from(0.0_f32),
        ));
        obj.put_element(DataElement::new(
            private_tag(PHILIPS_MR_GROUP, 0x10, PHILIPS_MR_SCALE_SLOPE),
            VR::FL,
            PrimitiveValue::from(scale_slope),
        ));
        put_str(
            &mut obj,
            Tag(PHILIPS_IMAGING_GROUP, 0x0010),
            VR::LO,
            PHILIPS_IMAGING_DD_001,
        );
        put_str(
            &mut obj,
            private_tag(
                PHILIPS_IMAGING_GROUP,
                0x10,
                PHILIPS_IMAGING_SLICE_ORIENTATION,
            ),
            VR::CS,
            "SAGITTAL",
        );
        put_u16(&mut obj, tags::ROWS, 2);
        put_u16(&mut obj, tags::COLUMNS, 2);
        put_u16(&mut obj, tags::BITS_ALLOCATED, 16);
        put_u16(&mut obj, tags::BITS_STORED, 16);
        put_u16(&mut obj, tags::HIGH_BIT, 15);
        put_u16(&mut obj, tags::PIXEL_REPRESENTATION, 0);
        put_u16(&mut obj, tags::SAMPLES_PER_PIXEL, 1);
        put_str(
            &mut obj,
            tags::PHOTOMETRIC_INTERPRETATION,
            VR::CS,
            "MONOCHROME2",
        );
        obj.put_element(DataElement::new(
            tags::PIXEL_DATA,
            VR::OW,
            PrimitiveValue::U16(vec![100, 110, 120, 130].into()),
        ));
        let path = dir.join(name);
        obj.with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                .media_storage_sop_instance_uid(sop_uid),
        )
        .unwrap()
        .write_to_file(&path)
        .unwrap();
        path
    }

    #[test]
    fn cell_exact_writer_preserves_nan_adjacent_cartilage_values_without_trilinear_erosion() {
        let temp = tempfile::tempdir().unwrap();
        let src_dir = temp.path().join("src");
        fs::create_dir_all(&src_dir).unwrap();
        let s0 = write_philips_source_slice(&src_dir, "s0.dcm", "2.25.9101", 0.0, 2.5);
        let s1 = write_philips_source_slice(&src_dir, "s1.dcm", "2.25.9102", 3.0, 2.5);

        let mut map = Array3::from_elem((2, 2, 2), f32::NAN);
        map[[0, 0, 0]] = 42.35;
        map[[1, 1, 1]] = 38.10;

        let mode = DerivedOutputMode::QuantitativeMap {
            series_description: "MAPSS T1rho (ms)".to_string(),
            image_type: "DERIVED\\PRIMARY\\OTHER\\T1RHO".to_string(),
            derivation_description: "Cell-exact MAPSS T1rho fit".to_string(),
            rescale_type: "MS".to_string(),
            lut_label: "T1RHO_MS".to_string(),
            lut_explanation: "T1rho relaxation time in ms".to_string(),
            ucum_code: "ms".to_string(),
            ucum_meaning: "millisecond".to_string(),
            fixed_rescale: Some((0.01, 0.0)),
            window: Some(("50".to_string(), "100".to_string())),
        };
        let out_dir = temp.path().join("out");
        // Reversed paths must be rejected rather than silently swapping volume planes and provenance.
        assert!(write_cell_exact_classic_series(
            &map,
            &[s1.clone(), s0.clone()],
            &temp.path().join("out_reversed"),
            2,
            &mode
        )
        .is_err());

        let written = write_cell_exact_classic_series(&map, &[s0, s1], &out_dir, 2, &mode).unwrap();
        assert_eq!(written.len(), 2);

        let obj0 = open_file(&written[0]).unwrap();
        let bytes0 = obj0.element(tags::PIXEL_DATA).unwrap().to_bytes().unwrap();
        let px0: Vec<u16> = bytes0
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&[lo, hi]| u16::from_le_bytes([lo, hi]))
            .collect();
        // (col=0, row=0) -> 42.35 / 0.01 = 4235; neighbors were NaN -> PixelPaddingValue 0!
        assert_eq!(px0, vec![4235, 0, 0, 0]);
        assert_eq!(
            obj0.element(tags::PIXEL_PADDING_VALUE)
                .unwrap()
                .to_int::<u16>()
                .unwrap(),
            0
        );
        // Philips private ScaleSlope must be updated to 1/0.01 = 100.0 (not inherited 2.5).
        let scaling = crate::philips::PhilipsIntensityScaling::from_object(&obj0).unwrap();
        assert!((scaling.scale_slope.unwrap() - 100.0).abs() < 1e-3);
    }

    #[test]
    fn burned_in_report_resets_philips_scaling_and_sets_synthetic_frame() {
        let temp = tempfile::tempdir().unwrap();
        let src_dir = temp.path().join("src");
        fs::create_dir_all(&src_dir).unwrap();
        let s0 = write_philips_source_slice(&src_dir, "s0.dcm", "2.25.9201", 0.0, 7.5);
        let src_obj = open_file(&s0).unwrap();
        let src_for = read_trimmed_str(&src_obj, tags::FRAME_OF_REFERENCE_UID).unwrap();

        let pixels = vec![1024_u16; 16 * 16];
        let mode = DerivedOutputMode::BurnedInReport {
            series_description: "QIBA MSK QC Report".to_string(),
            image_type: "DERIVED\\SECONDARY\\OTHER".to_string(),
            derivation_description: "Burned-in QIBA MSK cartilage QC summary".to_string(),
        };
        let out_dir = temp.path().join("out");
        let report_path =
            write_burned_in_classic_report(&pixels, 16, 16, &s0, &out_dir, 4, &mode).unwrap();
        assert!(report_path
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("S04_IM_0001"));

        let rep = open_file(&report_path).unwrap();
        assert_eq!(
            read_trimmed_str(&rep, tags::BURNED_IN_ANNOTATION).as_deref(),
            Some("YES")
        );
        assert_ne!(
            read_trimmed_str(&rep, tags::FRAME_OF_REFERENCE_UID).as_deref(),
            Some(src_for.as_str())
        );
        assert_eq!(
            read_trimmed_str(&rep, tags::IMAGE_POSITION_PATIENT).as_deref(),
            Some("0\\0\\0")
        );
        assert_eq!(
            read_trimmed_str(&rep, tags::IMAGE_ORIENTATION_PATIENT).as_deref(),
            Some("1\\0\\0\\0\\1\\0")
        );
        assert!(rep.element(tags::SOURCE_IMAGE_SEQUENCE).is_err());
        let scaling = crate::philips::PhilipsIntensityScaling::from_object(&rep).unwrap();
        assert!((scaling.rescale_slope - 1.0).abs() < 1e-6);
        assert!((scaling.scale_slope.unwrap() - 1.0).abs() < 1e-6);
        // Conflicting source Philips private Slice Orientation (SAGITTAL) must be stripped.
        assert!(rep
            .element(private_tag(
                PHILIPS_IMAGING_GROUP,
                0x10,
                PHILIPS_IMAGING_SLICE_ORIENTATION
            ))
            .is_err());
    }

    #[test]
    fn writer_strips_enhanced_920x_tags_does_not_fabricate_3d_and_validator_enforces_mr_iod() {
        let dir = tempfile::tempdir().unwrap();
        let src_path = dir.path().join("src_with_920x.dcm");
        let out_dir = dir.path().join("derived");
        fs::create_dir_all(&out_dir).unwrap();

        let study_uid = "2.25.77001";
        let mut src = InMemDicomObject::new_empty();
        put_str(
            &mut src,
            tags::SOP_CLASS_UID,
            VR::UI,
            CLASSIC_MR_IMAGE_STORAGE,
        );
        put_str(&mut src, tags::SOP_INSTANCE_UID, VR::UI, "2.25.77001.1");
        put_str(&mut src, tags::STUDY_INSTANCE_UID, VR::UI, study_uid);
        put_str(&mut src, tags::SERIES_INSTANCE_UID, VR::UI, "2.25.77001.2");
        put_str(
            &mut src,
            tags::FRAME_OF_REFERENCE_UID,
            VR::UI,
            "2.25.77001.3",
        );
        put_str(&mut src, tags::PATIENT_ID, VR::LO, "PAT-920X");
        put_str(
            &mut src,
            tags::IMAGE_ORIENTATION_PATIENT,
            VR::DS,
            "1\\0\\0\\0\\1\\0",
        );
        put_str(&mut src, tags::IMAGE_POSITION_PATIENT, VR::DS, "0\\0\\0");
        put_str(&mut src, tags::PIXEL_SPACING, VR::DS, "1\\1");
        put_str(&mut src, tags::SLICE_THICKNESS, VR::DS, "2");
        // Philips Classic MR source carrying Enhanced-MR image type attributes (0008,9208/9209):
        put_str(&mut src, Tag(0x0008, 0x9208), VR::CS, "MAGNITUDE");
        put_str(&mut src, Tag(0x0008, 0x9209), VR::CS, "T1");
        src.put_element(DataElement::new(
            tags::ROWS,
            VR::US,
            PrimitiveValue::from(2_u16),
        ));
        src.put_element(DataElement::new(
            tags::COLUMNS,
            VR::US,
            PrimitiveValue::from(2_u16),
        ));
        src.put_element(DataElement::new(
            tags::BITS_ALLOCATED,
            VR::US,
            PrimitiveValue::from(16_u16),
        ));
        src.put_element(DataElement::new(
            tags::BITS_STORED,
            VR::US,
            PrimitiveValue::from(16_u16),
        ));
        src.put_element(DataElement::new(
            tags::HIGH_BIT,
            VR::US,
            PrimitiveValue::from(15_u16),
        ));
        src.put_element(DataElement::new(
            tags::PIXEL_REPRESENTATION,
            VR::US,
            PrimitiveValue::from(0_u16),
        ));
        src.put_element(DataElement::new(
            tags::SAMPLES_PER_PIXEL,
            VR::US,
            PrimitiveValue::from(1_u16),
        ));
        put_str(
            &mut src,
            tags::PHOTOMETRIC_INTERPRETATION,
            VR::CS,
            "MONOCHROME2",
        );
        src.put_element(DataElement::new(
            tags::PIXEL_DATA,
            VR::OW,
            PrimitiveValue::U16(vec![10, 20, 30, 40].into()),
        ));
        src.with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                .media_storage_sop_instance_uid("2.25.77001.1"),
        )
        .unwrap()
        .write_to_file(&src_path)
        .unwrap();

        let arr = ndarray::Array3::<f32>::from_elem((2, 2, 1), 3.0);
        let mode = DerivedOutputMode::LabelMap {
            series_description: "Test Labels".to_string(),
            image_type: "DERIVED\\PRIMARY\\OTHER\\SEGMENTATION".to_string(),
            derivation_description: "Test".to_string(),
            emit_voxel_count_comment: false,
        };
        let written =
            write_cell_exact_classic_series(&arr, &[src_path], &out_dir, 1, &mode).unwrap();
        assert_eq!(written.len(), 1);
        validate_derived_classic_mr_files(&written, study_uid).unwrap();

        let derived = open_file(&written[0]).unwrap();
        assert!(derived.element(Tag(0x0008, 0x9208)).is_err());
        assert!(derived.element(Tag(0x0008, 0x9209)).is_err());
        // MRAcquisitionType must be present as empty Type 2 (never fabricated as "3D").
        assert!(derived.element(tags::MR_ACQUISITION_TYPE).is_ok());
        assert_eq!(read_trimmed_str(&derived, tags::MR_ACQUISITION_TYPE), None);

        // Removing mandatory Type 2 EchoTime must fail validation.
        let mut no_echo = derived.clone();
        no_echo.remove_element(tags::ECHO_TIME);
        let no_echo_path = dir.path().join("no_echo.dcm");
        no_echo.write_to_file(&no_echo_path).unwrap();
        assert!(validate_derived_classic_mr_files(&[no_echo_path], study_uid).is_err());

        // Invalid ScanningSequence value must fail validation.
        let mut bad_seq = derived.clone();
        put_str(&mut bad_seq, tags::SCANNING_SEQUENCE, VR::CS, "INVALID_SEQ");
        let bad_seq_path = dir.path().join("bad_seq.dcm");
        bad_seq.write_to_file(&bad_seq_path).unwrap();
        assert!(validate_derived_classic_mr_files(&[bad_seq_path], study_uid).is_err());

        // Type 2C RepetitionTime is mandatory for EP + SK (only EP without SK is exempt).
        let mut ep_sk_no_tr = derived.clone();
        put_str(&mut ep_sk_no_tr, tags::SCANNING_SEQUENCE, VR::CS, "EP");
        put_str(&mut ep_sk_no_tr, tags::SEQUENCE_VARIANT, VR::CS, "SK");
        ep_sk_no_tr.remove_element(tags::REPETITION_TIME);
        let ep_sk_path = dir.path().join("ep_sk_no_tr.dcm");
        ep_sk_no_tr.write_to_file(&ep_sk_path).unwrap();
        assert!(validate_derived_classic_mr_files(&[ep_sk_path], study_uid).is_err());

        // Type 2C TriggerTime is mandatory when ScanOptions contains PPG (peripheral pulse gating).
        let mut ppg_no_tt = derived.clone();
        put_str(&mut ppg_no_tt, tags::SCAN_OPTIONS, VR::CS, "PPG");
        ppg_no_tt.remove_element(tags::TRIGGER_TIME);
        let ppg_path = dir.path().join("ppg_no_tt.dcm");
        ppg_no_tt.write_to_file(&ppg_path).unwrap();
        assert!(validate_derived_classic_mr_files(&[ppg_path], study_uid).is_err());
    }

    #[test]
    fn intensity_image_encodes_padding_philips_scaling_window_and_nifti_grid_source_overlap() {
        let dir = tempfile::tempdir().unwrap();
        let study_uid = "2.25.9100";
        let source_for = "2.25.9102";
        // Two thick (2 mm) axial source slices at z = 0.0 and z = 2.0 (2x2, 1 mm in-plane)
        // with Philips private ScaleSlope so we verify private scaling rewrite too.
        let src0 = write_philips_source_slice(dir.path(), "src0.dcm", "2.25.5010", 0.0, 0.25);
        let src1 = write_philips_source_slice(dir.path(), "src1.dcm", "2.25.5011", 2.0, 0.25);
        for p in [&src0, &src1] {
            let mut obj = open_file(p).unwrap();
            put_str(&mut obj, tags::SCANNING_SEQUENCE, VR::CS, "GR");
            put_str(&mut obj, tags::SEQUENCE_VARIANT, VR::CS, "SP");
            put_str(&mut obj, tags::SCAN_OPTIONS, VR::CS, "");
            put_str(&mut obj, tags::MR_ACQUISITION_TYPE, VR::CS, "3D");
            put_str(&mut obj, tags::REPETITION_TIME, VR::DS, "10.0");
            put_str(&mut obj, tags::ECHO_TRAIN_LENGTH, VR::IS, "1");
            put_str(&mut obj, tags::SLICE_THICKNESS, VR::DS, "2.0");
            obj.write_to_file(p).unwrap();
        }

        // 1. SourceSlices IntensityImage on a tiny-range float volume [0.0, 0.4] (like N4 output):
        //    must encode finite physical 0.0 into 1..=65535, emit PixelPaddingValue=0, omit RWVM,
        //    enforce WindowWidth >= 1.0, and round-trip via Philips private ScaleSlope.
        let nii_small = dir.path().join("small.nii.gz");
        let hdr_match = nifti::NiftiHeader {
            sform_code: 1,
            srow_x: [-1.0, 0.0, 0.0, 0.0],
            srow_y: [0.0, -1.0, 0.0, 0.0],
            srow_z: [0.0, 0.0, 2.0, 0.0],
            ..Default::default()
        };
        let mut small_arr = ndarray::Array3::<f32>::zeros((2, 2, 2));
        small_arr[[0, 0, 0]] = 0.0;
        small_arr[[1, 0, 0]] = 0.4;
        small_arr[[0, 1, 1]] = 0.2;
        nifti::writer::WriterOptions::new(&nii_small)
            .reference_header(&hdr_match)
            .write_nifti(&small_arr)
            .unwrap();
        let vol_small = NiftiVolume::read(&nii_small).unwrap();
        let out_src = dir.path().join("out_src");
        let intensity_mode = DerivedOutputMode::IntensityImage {
            series_description: "N4 Corrected".to_string(),
            image_type: "DERIVED\\PRIMARY\\OTHER\\PROCESSED".to_string(),
            derivation_description: "Bias-corrected MR".to_string(),
        };
        let rep_src = write_derived_classic_series_with_report(
            &vol_small,
            &[src0.clone(), src1.clone()],
            &out_src,
            1,
            &intensity_mode,
        )
        .unwrap();
        assert_eq!(rep_src.in_bounds_voxels, 8);
        assert_eq!(rep_src.valid_voxels, 8);
        assert_eq!(rep_src.invalid_in_bounds_voxels, 0);
        assert_eq!(rep_src.nonzero_voxels, 2);
        validate_derived_classic_mr_files(&rep_src.files, study_uid).unwrap();

        let d0 = open_file(&rep_src.files[0]).unwrap();
        assert_eq!(
            d0.element(tags::PIXEL_PADDING_VALUE)
                .unwrap()
                .to_int::<u16>()
                .unwrap(),
            0
        );
        assert!(d0.element(tags::REAL_WORLD_VALUE_MAPPING_SEQUENCE).is_err());
        let ww: f64 = read_trimmed_str(&d0, tags::WINDOW_WIDTH)
            .unwrap()
            .parse()
            .unwrap();
        assert!(ww >= 1.0, "WindowWidth must be >= 1.0, got {ww}");
        let px_bytes = d0.element(tags::PIXEL_DATA).unwrap().to_bytes().unwrap();
        let sv0 = u16::from_le_bytes([px_bytes[0], px_bytes[1]]);
        assert!(
            sv0 >= 1,
            "finite physical 0.0 must not collide with padding SV=0"
        );
        let rs: f64 = read_trimmed_str(&d0, tags::RESCALE_SLOPE)
            .unwrap()
            .parse()
            .unwrap();
        let ri: f64 = read_trimmed_str(&d0, tags::RESCALE_INTERCEPT)
            .unwrap()
            .parse()
            .unwrap();
        assert!((f64::from(sv0) * rs + ri - 0.0).abs() < 1e-4);

        // Corrupting WindowWidth < 1.0, malformed WindowCenter, missing PixelPaddingValue, or
        // discordant Philips private scaling/window must fail mode-aware validation.
        validate_derived_classic_mr_files_for_mode(&rep_src.files, study_uid, &intensity_mode)
            .unwrap();
        let mut bad_ww = d0.clone();
        put_str(&mut bad_ww, tags::WINDOW_WIDTH, VR::DS, "0.5");
        let bad_ww_path = dir.path().join("bad_ww.dcm");
        bad_ww.write_to_file(&bad_ww_path).unwrap();
        assert!(validate_derived_classic_mr_files(&[bad_ww_path], study_uid).is_err());

        let mut bad_wc = d0.clone();
        put_str(&mut bad_wc, tags::WINDOW_CENTER, VR::DS, "not-a-number");
        let bad_wc_path = dir.path().join("bad_wc.dcm");
        bad_wc.write_to_file(&bad_wc_path).unwrap();
        assert!(validate_derived_classic_mr_files(&[bad_wc_path], study_uid).is_err());

        let mut no_pad = d0.clone();
        no_pad.remove_element(tags::PIXEL_PADDING_VALUE);
        let no_pad_path = dir.path().join("no_pad.dcm");
        no_pad.write_to_file(&no_pad_path).unwrap();
        assert!(validate_derived_classic_mr_files_for_mode(
            &[no_pad_path],
            study_uid,
            &intensity_mode
        )
        .is_err());

        let mut bad_si = d0.clone();
        bad_si.put_element(DataElement::new(
            private_tag(PHILIPS_MR_GROUP, 0x10, PHILIPS_MR_SCALE_INTERCEPT),
            VR::FL,
            PrimitiveValue::from(999.0_f32),
        ));
        let bad_si_path = dir.path().join("bad_si.dcm");
        bad_si.write_to_file(&bad_si_path).unwrap();
        assert!(validate_derived_classic_mr_files(&[bad_si_path], study_uid).is_err());

        // 2. NiftiGrid synthetic IntensityImage (1 mm isotropic SynthSR covering z = 0..=2 mm):
        //    preserves 1 mm slices (3 slices), reports 100% source overlap, keeps source FoR,
        //    strips contradictory Philips private Slice Orientation (2001,xx0B) and stale
        //    ImagesInAcquisition (0020,1002), and resets synthetic acquisition tags.
        let mut src0_sag = open_file(&src0).unwrap();
        put_str(&mut src0_sag, tags::IMAGES_IN_ACQUISITION, VR::IS, "2");
        put_str(&mut src0_sag, tags::INVERSION_TIME, VR::DS, "1800");
        src0_sag.write_to_file(&src0).unwrap();
        let synthetic_mode = DerivedOutputMode::IntensityImage {
            series_description: "SynthSR 1mm synthetic T1w".to_string(),
            image_type: "DERIVED\\PRIMARY\\OTHER\\SYNTHETIC".to_string(),
            derivation_description: "Synthetic T1w".to_string(),
        };
        let nii_sr = dir.path().join("sr_1mm.nii.gz");
        let hdr_1mm = nifti::NiftiHeader {
            sform_code: 1,
            srow_x: [-1.0, 0.0, 0.0, 0.0],
            srow_y: [0.0, -1.0, 0.0, 0.0],
            srow_z: [0.0, 0.0, 1.0, 0.0],
            ..Default::default()
        };
        nifti::writer::WriterOptions::new(&nii_sr)
            .reference_header(&hdr_1mm)
            .write_nifti(&ndarray::Array3::<f32>::from_elem((2, 2, 3), 120.0))
            .unwrap();
        let vol_sr = NiftiVolume::read(&nii_sr).unwrap();
        let out_sr = dir.path().join("out_sr");
        let rep_sr = write_nifti_grid_classic_series_aligned(
            &vol_sr,
            &[src0.clone(), src1.clone()],
            &out_sr,
            1,
            &synthetic_mode,
            true,
        )
        .unwrap();
        assert_eq!(rep_sr.files.len(), 3);
        assert!((rep_sr.in_bounds_fraction() - 1.0).abs() < 1e-9);
        validate_derived_classic_mr_files_for_mode(&rep_sr.files, study_uid, &synthetic_mode)
            .unwrap();
        let sr0 = open_file(&rep_sr.files[0]).unwrap();
        assert_eq!(
            read_trimmed_str(&sr0, tags::FRAME_OF_REFERENCE_UID).as_deref(),
            Some(source_for)
        );
        // A valid dcm2niix row-flipped volume (srow_y = [0, +1, 0, -1], preserving patient
        // coordinates) MUST STILL retain source FoR when caller-authorized!
        let nii_row_flip = dir.path().join("sr_row_flip.nii.gz");
        let hdr_row_flip = nifti::NiftiHeader {
            sform_code: 1,
            srow_x: [-1.0, 0.0, 0.0, 0.0],
            srow_y: [0.0, 1.0, 0.0, -1.0],
            srow_z: [0.0, 0.0, 1.0, 0.0],
            ..Default::default()
        };
        nifti::writer::WriterOptions::new(&nii_row_flip)
            .reference_header(&hdr_row_flip)
            .write_nifti(&ndarray::Array3::<f32>::from_elem((2, 2, 3), 120.0))
            .unwrap();
        let vol_row_flip = NiftiVolume::read(&nii_row_flip).unwrap();
        let rep_row_flip = write_nifti_grid_classic_series_aligned(
            &vol_row_flip,
            &[src0.clone(), src1.clone()],
            &dir.path().join("out_row_flip"),
            1,
            &synthetic_mode,
            true,
        )
        .unwrap();
        let rf0 = open_file(&rep_row_flip.files[0]).unwrap();
        assert_eq!(
            read_trimmed_str(&rf0, tags::FRAME_OF_REFERENCE_UID).as_deref(),
            Some(source_for)
        );
        // Contradictory source Philips Slice Orientation (2001,100B = "SAGITTAL") and stale
        // ImagesInAcquisition must be stripped on regridded slices!
        assert!(sr0
            .element(private_tag(
                PHILIPS_IMAGING_GROUP,
                0x10,
                PHILIPS_IMAGING_SLICE_ORIENTATION,
            ))
            .is_err());
        assert!(sr0.element(tags::IMAGES_IN_ACQUISITION).is_err());
        assert_eq!(
            read_trimmed_str(&sr0, tags::SCANNING_SEQUENCE).as_deref(),
            Some("RM")
        );
        assert!(sr0.element(tags::INVERSION_TIME).is_err());

        // 3. Unverified non-coincident OR displaced NiftiGrid IntensityImage must mint a fresh FoR.
        for (tag, shape, srow_x, allow_for) in [
            (
                "sr_unverified_partial",
                (4, 2, 3),
                [-1.0_f32, 0.0, 0.0, 2.0],
                false,
            ),
            ("sr_shifted", (2, 2, 3), [-1.0_f32, 0.0, 0.0, 500.0], true),
            (
                "sr_unverified_mirrored",
                (2, 2, 3),
                [1.0_f32, 0.0, 0.0, -1.0],
                false,
            ),
        ] {
            let nii_shifted = dir.path().join(format!("{tag}.nii.gz"));
            let hdr_shifted = nifti::NiftiHeader {
                sform_code: 1,
                srow_x,
                srow_y: [0.0, -1.0, 0.0, 0.0],
                srow_z: [0.0, 0.0, 1.0, 0.0],
                ..Default::default()
            };
            nifti::writer::WriterOptions::new(&nii_shifted)
                .reference_header(&hdr_shifted)
                .write_nifti(&ndarray::Array3::<f32>::from_elem(shape, 120.0))
                .unwrap();
            let vol_shifted = NiftiVolume::read(&nii_shifted).unwrap();
            let out_shifted = dir.path().join(format!("out_{tag}"));
            let rep_shifted = write_nifti_grid_classic_series_aligned(
                &vol_shifted,
                &[src0.clone(), src1.clone()],
                &out_shifted,
                1,
                &intensity_mode,
                allow_for,
            )
            .unwrap();
            let sh0 = open_file(&rep_shifted.files[0]).unwrap();
            assert_ne!(
                read_trimmed_str(&sh0, tags::FRAME_OF_REFERENCE_UID).as_deref(),
                Some(source_for),
                "{tag} must mint a fresh FrameOfReferenceUID"
            );
        }

        // 4. LabelMap distinguishes valid all-zero labels from invalid NaN/non-integer/0.0005 labels.
        let nii_bad_lbl = dir.path().join("bad_lbl.nii.gz");
        let mut bad_lbl = ndarray::Array3::<f32>::zeros((2, 2, 2));
        bad_lbl[[0, 0, 0]] = f32::NAN;
        bad_lbl[[1, 0, 0]] = 1.5;
        bad_lbl[[0, 1, 0]] = 0.0005;
        nifti::writer::WriterOptions::new(&nii_bad_lbl)
            .reference_header(&hdr_match)
            .write_nifti(&bad_lbl)
            .unwrap();
        let vol_bad_lbl = NiftiVolume::read(&nii_bad_lbl).unwrap();
        let lbl_mode = DerivedOutputMode::LabelMap {
            series_description: "Labels".to_string(),
            image_type: "DERIVED\\PRIMARY\\OTHER\\SEGMENTATION".to_string(),
            derivation_description: "Test".to_string(),
            emit_voxel_count_comment: false,
        };
        let rep_bad = write_derived_classic_series_with_report(
            &vol_bad_lbl,
            &[src0, src1],
            &dir.path().join("out_bad_lbl"),
            1,
            &lbl_mode,
        )
        .unwrap();
        assert_eq!(rep_bad.in_bounds_voxels, 8);
        assert_eq!(rep_bad.invalid_in_bounds_voxels, 3);
        assert_eq!(rep_bad.valid_voxels, 5);
        assert_eq!(rep_bad.nonzero_voxels, 0);
    }

    #[test]
    fn label_map_voxel_count_image_comments_overwrite_source_and_validate_against_pixel_recount() {
        let dir = tempfile::tempdir().unwrap();
        let study_uid = "2.25.99990001";
        let series_uid = "2.25.99990002";
        let frame_uid = "2.25.99990003";

        let write_src_with_comment = |name: &str, sop: &str, z: f64| -> PathBuf {
            let p = dir.path().join(name);
            let mut obj = InMemDicomObject::new_empty();
            put_str(
                &mut obj,
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            );
            put_str(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, sop);
            put_str(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, study_uid);
            put_str(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, series_uid);
            put_str(&mut obj, tags::FRAME_OF_REFERENCE_UID, VR::UI, frame_uid);
            put_str(&mut obj, tags::MODALITY, VR::CS, "MR");
            put_str(&mut obj, tags::PATIENT_ID, VR::LO, "CMT_PAT");
            put_str(&mut obj, tags::PATIENT_NAME, VR::PN, "CMT^TEST");
            put_str(&mut obj, tags::IMAGE_TYPE, VR::CS, "ORIGINAL\\PRIMARY");
            put_str(&mut obj, tags::SERIES_DESCRIPTION, VR::LO, "3D_FLAIR");
            put_str(
                &mut obj,
                tags::IMAGE_COMMENTS,
                VR::LT,
                "INHERITED SOURCE COMMENT",
            );
            put_str(&mut obj, tags::INSTANCE_NUMBER, VR::IS, "1");
            put_str(
                &mut obj,
                tags::IMAGE_POSITION_PATIENT,
                VR::DS,
                format!("0\\0\\{z}"),
            );
            put_str(
                &mut obj,
                tags::IMAGE_ORIENTATION_PATIENT,
                VR::DS,
                "1\\0\\0\\0\\1\\0",
            );
            put_str(&mut obj, tags::PIXEL_SPACING, VR::DS, "1\\1");
            put_str(&mut obj, tags::SLICE_THICKNESS, VR::DS, "1");
            put_str(
                &mut obj,
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            );
            put_u16(&mut obj, tags::ROWS, 2);
            put_u16(&mut obj, tags::COLUMNS, 2);
            put_u16(&mut obj, tags::SAMPLES_PER_PIXEL, 1);
            put_u16(&mut obj, tags::BITS_ALLOCATED, 16);
            put_u16(&mut obj, tags::BITS_STORED, 16);
            put_u16(&mut obj, tags::HIGH_BIT, 15);
            put_u16(&mut obj, tags::PIXEL_REPRESENTATION, 0);
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![100; 4].into()),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid(sop),
            )
            .unwrap()
            .write_to_file(&p)
            .unwrap();
            p
        };

        let src0 = write_src_with_comment("s0.dcm", "2.25.99990010", 0.0);
        let src1 = write_src_with_comment("s1.dcm", "2.25.99990011", 1.0);

        let mut hdr = nifti::NiftiHeader {
            dim: [3, 2, 2, 2, 1, 1, 1, 1],
            datatype: 16,
            bitpix: 32,
            pixdim: [1.0, 1.0, 1.0, 1.0, 0.0, 0.0, 0.0, 0.0],
            sform_code: 1,
            srow_x: [-1.0, 0.0, 0.0, 0.0],
            srow_y: [0.0, -1.0, 0.0, 0.0],
            srow_z: [0.0, 0.0, 1.0, 0.0],
            ..nifti::NiftiHeader::default()
        };
        hdr.scl_slope = 1.0;

        let mode = DerivedOutputMode::LabelMap {
            series_description: "FLAMeS WM lesion mask".to_string(),
            image_type: "DERIVED\\PRIMARY\\OTHER\\SEGMENTATION".to_string(),
            derivation_description: "FLAMeS".to_string(),
            emit_voxel_count_comment: true,
        };

        // 1. All-zero mask: every slice overwrites inherited comment with explicit 0-voxel summary.
        let nii_zero = dir.path().join("zero.nii");
        let arr_zero = ndarray::Array3::<f32>::zeros((2, 2, 2));
        nifti::writer::WriterOptions::new(&nii_zero)
            .reference_header(&hdr)
            .write_nifti(&arr_zero)
            .unwrap();
        let vol_zero = NiftiVolume::read(&nii_zero).unwrap();
        let rep_zero = write_derived_classic_series_with_report(
            &vol_zero,
            &[src0.clone(), src1.clone()],
            &dir.path().join("out_zero"),
            1,
            &mode,
        )
        .unwrap();
        validate_derived_classic_mr_files_for_mode(&rep_zero.files, study_uid, &mode).unwrap();
        for f in &rep_zero.files {
            let obj = open_file(f).unwrap();
            assert_eq!(
                read_trimmed_str(&obj, tags::IMAGE_COMMENTS).as_deref(),
                Some("Series-wide: 0 nonzero label voxels in derived mask (all-zero mask)")
            );
        }

        // 2. Positive mask (3 nonzero voxels across 2 slices): every slice reports series total 3.
        let nii_pos = dir.path().join("pos.nii");
        let mut arr_pos = ndarray::Array3::<f32>::zeros((2, 2, 2));
        arr_pos[[0, 0, 0]] = 1.0;
        arr_pos[[1, 0, 1]] = 1.0;
        arr_pos[[1, 1, 1]] = 2.0;
        nifti::writer::WriterOptions::new(&nii_pos)
            .reference_header(&hdr)
            .write_nifti(&arr_pos)
            .unwrap();
        let vol_pos = NiftiVolume::read(&nii_pos).unwrap();
        let rep_pos = write_derived_classic_series_with_report(
            &vol_pos,
            &[src0.clone(), src1.clone()],
            &dir.path().join("out_pos"),
            1,
            &mode,
        )
        .unwrap();
        validate_derived_classic_mr_files_for_mode(&rep_pos.files, study_uid, &mode).unwrap();
        for f in &rep_pos.files {
            let obj = open_file(f).unwrap();
            assert_eq!(
                read_trimmed_str(&obj, tags::IMAGE_COMMENTS).as_deref(),
                Some("Series-wide: 3 nonzero label voxels in derived mask")
            );
        }

        // 3. Cell-exact path honors emit_voxel_count_comment identically.
        let ce_files = write_cell_exact_classic_series(
            &arr_pos,
            &[src0.clone(), src1.clone()],
            &dir.path().join("out_ce"),
            1,
            &mode,
        )
        .unwrap();
        validate_derived_classic_mr_files_for_mode(&ce_files, study_uid, &mode).unwrap();

        // 3b. When emit_voxel_count_comment is false, stale source ImageComments must be stripped.
        let no_comment_mode = DerivedOutputMode::LabelMap {
            series_description: "Labels".to_string(),
            image_type: "DERIVED\\PRIMARY\\OTHER\\SEGMENTATION".to_string(),
            derivation_description: "Labels".to_string(),
            emit_voxel_count_comment: false,
        };
        let rep_nc = write_derived_classic_series_with_report(
            &vol_pos,
            &[src0, src1],
            &dir.path().join("out_no_comment"),
            1,
            &no_comment_mode,
        )
        .unwrap();
        for f in &rep_nc.files {
            let obj = open_file(f).unwrap();
            assert!(
                obj.element(tags::IMAGE_COMMENTS).is_err(),
                "stale source ImageComments must be stripped when emit_voxel_count_comment is false"
            );
        }

        // 4. Tampering ImageComments on one slice so it disagrees with PixelData must fail validation.
        let mut tampered = open_file(&rep_pos.files[0]).unwrap();
        put_str(
            &mut tampered,
            tags::IMAGE_COMMENTS,
            VR::LT,
            "Series-wide: 999 nonzero label voxels in derived mask",
        );
        let tampered_path = dir.path().join("tampered_s0.dcm");
        tampered.write_to_file(&tampered_path).unwrap();
        let err = validate_derived_classic_mr_files_for_mode(
            &[tampered_path, rep_pos.files[1].clone()],
            study_uid,
            &mode,
        )
        .unwrap_err();
        assert!(err.to_string().contains("ImageComments"), "got {err}");
    }

    #[allow(clippy::too_many_arguments)]
    fn write_synthetic_enhanced_mr_file(
        path: &Path,
        study_uid: &str,
        series_uid: &str,
        for_uid: &str,
        sop_uid: &str,
        frame_z: &[f64],
        stack_ids: Option<&[&str]>,
        temporal_positions: Option<&[u32]>,
    ) {
        let num_frames = frame_z.len();
        let rows = 2_u16;
        let cols = 2_u16;
        let mut obj = InMemDicomObject::new_empty();
        put_str(
            &mut obj,
            tags::SOP_CLASS_UID,
            VR::UI,
            ENHANCED_MR_IMAGE_STORAGE,
        );
        put_str(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, sop_uid);
        put_str(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, study_uid);
        put_str(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, series_uid);
        put_str(&mut obj, tags::FRAME_OF_REFERENCE_UID, VR::UI, for_uid);
        put_str(&mut obj, tags::PATIENT_ID, VR::LO, "ENH-PAT-01");
        put_str(&mut obj, tags::MODALITY, VR::CS, "MR");
        put_str(
            &mut obj,
            tags::IMAGE_TYPE,
            VR::CS,
            "ORIGINAL\\PRIMARY\\M_FFE\\M\\FFE",
        );
        put_str(
            &mut obj,
            tags::NUMBER_OF_FRAMES,
            VR::IS,
            num_frames.to_string(),
        );
        put_str(&mut obj, Tag(0x0008, 0x9205), VR::CS, "MONOCHROME");
        put_str(&mut obj, tags::DIMENSION_ORGANIZATION_TYPE, VR::CS, "3D");
        put_u16(&mut obj, tags::ROWS, rows);
        put_u16(&mut obj, tags::COLUMNS, cols);
        put_u16(&mut obj, tags::BITS_ALLOCATED, 16);
        put_u16(&mut obj, tags::BITS_STORED, 16);
        put_u16(&mut obj, tags::HIGH_BIT, 15);
        put_u16(&mut obj, tags::PIXEL_REPRESENTATION, 0);
        put_u16(&mut obj, tags::SAMPLES_PER_PIXEL, 1);
        put_str(
            &mut obj,
            tags::PHOTOMETRIC_INTERPRETATION,
            VR::CS,
            "MONOCHROME2",
        );

        let shared_ori = InMemDicomObject::from_element_iter([DataElement::new(
            tags::IMAGE_ORIENTATION_PATIENT,
            VR::DS,
            "1\\0\\0\\0\\1\\0",
        )]);
        let shared_pm = InMemDicomObject::from_element_iter([
            DataElement::new(tags::PIXEL_SPACING, VR::DS, "1\\1"),
            DataElement::new(tags::SLICE_THICKNESS, VR::DS, "2"),
            DataElement::new(tags::SPACING_BETWEEN_SLICES, VR::DS, "2"),
        ]);
        let shared_timing = InMemDicomObject::from_element_iter([
            DataElement::new(tags::REPETITION_TIME, VR::FD, PrimitiveValue::from(8.5_f64)),
            DataElement::new(tags::FLIP_ANGLE, VR::FD, PrimitiveValue::from(8.0_f64)),
        ]);
        let shared_fg = InMemDicomObject::from_element_iter([
            DataElement::new(
                tags::PLANE_ORIENTATION_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![shared_ori]),
            ),
            DataElement::new(
                tags::PIXEL_MEASURES_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![shared_pm]),
            ),
            DataElement::new(
                tags::MR_TIMING_AND_RELATED_PARAMETERS_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![shared_timing]),
            ),
        ]);
        obj.put_element(DataElement::new(
            tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
            VR::SQ,
            DataSetSequence::from(vec![shared_fg]),
        ));

        let mut per_frames = Vec::with_capacity(num_frames);
        for (i, &z) in frame_z.iter().enumerate() {
            let pos_item = InMemDicomObject::from_element_iter([DataElement::new(
                tags::IMAGE_POSITION_PATIENT,
                VR::DS,
                format!("0\\0\\{z}"),
            )]);
            let mut fc_elems = vec![DataElement::new(
                tags::IN_STACK_POSITION_NUMBER,
                VR::UL,
                PrimitiveValue::from((i + 1) as u32),
            )];
            if let Some(sids) = stack_ids {
                fc_elems.push(DataElement::new(tags::STACK_ID, VR::SH, sids[i]));
            }
            if let Some(tpos) = temporal_positions {
                fc_elems.push(DataElement::new(
                    tags::TEMPORAL_POSITION_INDEX,
                    VR::UL,
                    PrimitiveValue::from(tpos[i]),
                ));
            }
            let fc_item = InMemDicomObject::from_element_iter(fc_elems);
            per_frames.push(InMemDicomObject::from_element_iter([
                DataElement::new(
                    tags::PLANE_POSITION_SEQUENCE,
                    VR::SQ,
                    DataSetSequence::from(vec![pos_item]),
                ),
                DataElement::new(
                    tags::FRAME_CONTENT_SEQUENCE,
                    VR::SQ,
                    DataSetSequence::from(vec![fc_item]),
                ),
            ]));
        }
        obj.put_element(DataElement::new(
            tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
            VR::SQ,
            DataSetSequence::from(per_frames),
        ));

        let pixels = vec![100_u16; num_frames * usize::from(rows) * usize::from(cols)];
        obj.put_element(DataElement::new(
            tags::PIXEL_DATA,
            VR::OW,
            PrimitiveValue::U16(pixels.into()),
        ));

        let file = obj
            .with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(ENHANCED_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid(sop_uid),
            )
            .unwrap();
        file.write_to_file(path).unwrap();
    }

    #[test]
    fn enhanced_mr_single_stack_writes_clean_classic_mr_with_referenced_frame_number_and_rejects_multistack(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let study_uid = "1.2.826.0.1.3680043.10.54321.1";
        let series_uid = "1.2.826.0.1.3680043.10.54321.2";
        let for_uid = "1.2.826.0.1.3680043.10.54321.3";
        let enh_sop = "1.2.826.0.1.3680043.10.54321.4";
        let enh_path = dir.path().join("enhanced_3d.dcm");
        // Deliberately write frames in reverse Z order so we verify ReferencedFrameNumber follows
        // the original 1-based Enhanced MR frame index after geometric sorting!
        write_synthetic_enhanced_mr_file(
            &enh_path,
            study_uid,
            series_uid,
            for_uid,
            enh_sop,
            &[4.0, 2.0, 0.0],
            Some(&["1", "1", "1"]),
            Some(&[1, 1, 1]),
        );

        let nii_path = dir.path().join("labels.nii.gz");
        let hdr = nifti::NiftiHeader {
            sform_code: 1,
            srow_x: [-1.0, 0.0, 0.0, 0.0],
            srow_y: [0.0, -1.0, 0.0, 0.0],
            srow_z: [0.0, 0.0, 2.0, 0.0],
            ..Default::default()
        };
        let mut lbl = ndarray::Array3::<f32>::zeros((2, 2, 3));
        lbl[[0, 0, 0]] = 1.0;
        lbl[[1, 1, 1]] = 2.0;
        lbl[[0, 1, 2]] = 3.0;
        nifti::writer::WriterOptions::new(&nii_path)
            .reference_header(&hdr)
            .write_nifti(&lbl)
            .unwrap();
        let vol = NiftiVolume::read(&nii_path).unwrap();

        let mode = DerivedOutputMode::LabelMap {
            series_description: "Enhanced Derived Labels".to_string(),
            image_type: "DERIVED\\PRIMARY\\OTHER\\SEGMENTATION".to_string(),
            derivation_description: "From Enhanced MR".to_string(),
            emit_voxel_count_comment: false,
        };

        // 1. Default allow_enhanced_mr = false must reject Enhanced MR fail-closed.
        let err_disabled = write_derived_classic_series_with_report(
            &vol,
            std::slice::from_ref(&enh_path),
            &dir.path().join("out_disabled"),
            1,
            &mode,
        )
        .unwrap_err();
        assert!(
            matches!(err_disabled, DicomError::UnsupportedSopClass { .. }),
            "expected UnsupportedSopClass, got {err_disabled}"
        );

        // 2. allow_enhanced_mr = true writes 3 clean Classic MR slices with 1-based ReferencedFrameNumber.
        let out_dir = dir.path().join("out_source_slices");
        let rep = write_derived_classic_series_with_report_opts(
            &vol,
            std::slice::from_ref(&enh_path),
            &out_dir,
            1,
            &mode,
            true,
        )
        .unwrap();
        assert_eq!(rep.files.len(), 3);
        assert_eq!(rep.nonzero_voxels, 3);
        validate_derived_classic_mr_files_for_mode(&rep.files, study_uid, &mode).unwrap();

        // Sorted Z order is [0.0, 2.0, 4.0], which were Enhanced MR frames [3, 2, 1].
        let expected_frames = ["3", "2", "1"];
        for (idx, path) in rep.files.iter().enumerate() {
            let obj = open_file(path).unwrap();
            assert_eq!(
                read_trimmed_str(&obj, tags::SOP_CLASS_UID).as_deref(),
                Some(CLASSIC_MR_IMAGE_STORAGE)
            );
            assert_eq!(
                read_trimmed_str(&obj, tags::FRAME_OF_REFERENCE_UID).as_deref(),
                Some(for_uid)
            );
            assert!(obj.element(tags::NUMBER_OF_FRAMES).is_err());
            assert!(obj
                .element(tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE)
                .is_err());
            assert!(obj
                .element(tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE)
                .is_err());
            assert!(obj.element(tags::DIMENSION_ORGANIZATION_TYPE).is_err());
            let src_item = obj
                .element(tags::SOURCE_IMAGE_SEQUENCE)
                .unwrap()
                .items()
                .unwrap()
                .first()
                .unwrap();
            assert_eq!(
                read_trimmed_str(src_item, Tag(0x0008, 0x1150)).as_deref(),
                Some(ENHANCED_MR_IMAGE_STORAGE)
            );
            assert_eq!(
                read_trimmed_str(src_item, Tag(0x0008, 0x1155)).as_deref(),
                Some(enh_sop)
            );
            assert_eq!(
                read_trimmed_str(src_item, tags::REFERENCED_FRAME_NUMBER).as_deref(),
                Some(expected_frames[idx])
            );
        }

        // 3. BurnedInReport from Enhanced MR succeeds and passes strict mode validation.
        let qc_mode = DerivedOutputMode::BurnedInReport {
            series_description: "Enhanced QC".to_string(),
            image_type: "DERIVED\\SECONDARY\\QC".to_string(),
            derivation_description: "QC from Enhanced MR".to_string(),
        };
        let (qc_path, qc_uid) = write_burned_in_classic_report_with_uid(
            &vec![1024_u16; 16 * 16],
            16,
            16,
            &enh_path,
            &out_dir,
            2,
            &qc_mode,
            true,
        )
        .unwrap();
        assert!(!qc_uid.is_empty());
        validate_derived_classic_mr_files_for_mode(&[qc_path], study_uid, &qc_mode).unwrap();

        // 4. Validator rejects Enhanced MR SourceImageSequence missing ReferencedFrameNumber.
        let mut missing_frame = open_file(&rep.files[0]).unwrap();
        let bad_src = InMemDicomObject::from_element_iter([
            DataElement::new(Tag(0x0008, 0x1150), VR::UI, ENHANCED_MR_IMAGE_STORAGE),
            DataElement::new(Tag(0x0008, 0x1155), VR::UI, enh_sop),
        ]);
        missing_frame.put_element(DataElement::new(
            tags::SOURCE_IMAGE_SEQUENCE,
            VR::SQ,
            DataSetSequence::from(vec![bad_src]),
        ));
        let bad_src_path = dir.path().join("bad_src_frame.dcm");
        missing_frame.write_to_file(&bad_src_path).unwrap();
        let err_missing_frame =
            validate_derived_classic_mr_files_for_mode(&[bad_src_path], study_uid, &mode)
                .unwrap_err();
        assert!(
            err_missing_frame
                .to_string()
                .contains("ReferencedFrameNumber"),
            "got {err_missing_frame}"
        );

        // 5. Multi-stack, multi-dynamic, and duplicate-position (multi-echo) Enhanced MR fail closed.
        let multi_stack = dir.path().join("enh_multistack.dcm");
        write_synthetic_enhanced_mr_file(
            &multi_stack,
            study_uid,
            series_uid,
            for_uid,
            "1.2.826.0.1.3680043.10.54321.5",
            &[0.0, 2.0],
            Some(&["1", "2"]),
            None,
        );
        let err_stack = write_derived_classic_series_with_report_opts(
            &vol,
            &[multi_stack],
            &dir.path().join("out_ms"),
            1,
            &mode,
            true,
        )
        .unwrap_err();
        assert!(err_stack.to_string().contains("StackID"), "got {err_stack}");

        let multi_dyn = dir.path().join("enh_multidyn.dcm");
        write_synthetic_enhanced_mr_file(
            &multi_dyn,
            study_uid,
            series_uid,
            for_uid,
            "1.2.826.0.1.3680043.10.54321.6",
            &[0.0, 2.0],
            Some(&["1", "1"]),
            Some(&[1, 2]),
        );
        let err_dyn = write_derived_classic_series_with_report_opts(
            &vol,
            &[multi_dyn],
            &dir.path().join("out_md"),
            1,
            &mode,
            true,
        )
        .unwrap_err();
        assert!(
            err_dyn.to_string().contains("TemporalPositionIndex"),
            "got {err_dyn}"
        );

        let multi_echo = dir.path().join("enh_multiecho.dcm");
        write_synthetic_enhanced_mr_file(
            &multi_echo,
            study_uid,
            series_uid,
            for_uid,
            "1.2.826.0.1.3680043.10.54321.7",
            &[0.0, 0.0, 2.0, 2.0],
            Some(&["1", "1", "1", "1"]),
            None,
        );
        let err_echo = write_derived_classic_series_with_report_opts(
            &vol,
            &[multi_echo],
            &dir.path().join("out_me"),
            1,
            &mode,
            true,
        )
        .unwrap_err();
        assert!(
            err_echo.to_string().contains("duplicate or zero-spaced"),
            "got {err_echo}"
        );
    }

    #[test]
    fn enhanced_mr_rejects_mixed_echo_times_incomplete_concatenation_formats_ds_and_rejects_malformed_source_seq(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let study_uid = "1.2.826.0.1.3680043.10.65432.1";
        let series_uid = "1.2.826.0.1.3680043.10.65432.2";
        let for_uid = "1.2.826.0.1.3680043.10.65432.3";

        let nii_path = dir.path().join("labels.nii.gz");
        let hdr = nifti::NiftiHeader {
            sform_code: 1,
            srow_x: [-1.0, 0.0, 0.0, 0.0],
            srow_y: [0.0, -1.0, 0.0, 0.0],
            srow_z: [0.0, 0.0, 2.0, 0.0],
            ..Default::default()
        };
        let lbl = ndarray::Array3::<f32>::from_elem((2, 2, 3), 1.0);
        nifti::writer::WriterOptions::new(&nii_path)
            .reference_header(&hdr)
            .write_nifti(&lbl)
            .unwrap();
        let vol = NiftiVolume::read(&nii_path).unwrap();
        let mode = DerivedOutputMode::LabelMap {
            series_description: "Labels".to_string(),
            image_type: "DERIVED\\PRIMARY\\OTHER\\SEGMENTATION".to_string(),
            derivation_description: "Test".to_string(),
            emit_voxel_count_comment: false,
        };

        // 1. Mixed EffectiveEchoTime (5, 10, 5 ms) across evenly spaced frames must fail closed.
        let mixed_te_path = dir.path().join("mixed_te.dcm");
        write_synthetic_enhanced_mr_file(
            &mixed_te_path,
            study_uid,
            series_uid,
            for_uid,
            "1.2.826.0.1.3680043.10.65432.10",
            &[0.0, 2.0, 4.0],
            Some(&["1", "1", "1"]),
            None,
        );
        {
            let mut obj = open_file(&mixed_te_path).unwrap();
            let pf_items = obj
                .element(tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE)
                .unwrap()
                .items()
                .unwrap()
                .to_vec();
            let mut updated_pf = Vec::new();
            for (mut item, te) in pf_items.into_iter().zip([5.0_f64, 10.0, 5.0]) {
                let echo_item = InMemDicomObject::from_element_iter([DataElement::new(
                    tags::EFFECTIVE_ECHO_TIME,
                    VR::FD,
                    PrimitiveValue::from(te),
                )]);
                item.put_element(DataElement::new(
                    tags::MR_ECHO_SEQUENCE,
                    VR::SQ,
                    DataSetSequence::from(vec![echo_item]),
                ));
                updated_pf.push(item);
            }
            obj.put_element(DataElement::new(
                tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(updated_pf),
            ));
            obj.write_to_file(&mixed_te_path).unwrap();
        }
        let err_te =
            validate_reference_stack(std::slice::from_ref(&mixed_te_path), true).unwrap_err();
        assert!(
            err_te.to_string().contains("EffectiveEchoTime"),
            "expected EffectiveEchoTime rejection, got {err_te}"
        );

        // 2. Incomplete Enhanced MR concatenation (part 1 of 2) must fail closed; complete 2-part
        //    concatenation succeeds and strips all concatenation tags (including source UID & offset).
        let concat_uid = "1.2.826.0.1.3680043.10.65432.99";
        let part1_path = dir.path().join("concat_p1.dcm");
        let part2_path = dir.path().join("concat_p2.dcm");
        write_synthetic_enhanced_mr_file(
            &part1_path,
            study_uid,
            series_uid,
            for_uid,
            "1.2.826.0.1.3680043.10.65432.21",
            &[0.0, 2.0],
            Some(&["1", "1"]),
            None,
        );
        write_synthetic_enhanced_mr_file(
            &part2_path,
            study_uid,
            series_uid,
            for_uid,
            "1.2.826.0.1.3680043.10.65432.22",
            &[4.0],
            Some(&["1"]),
            None,
        );
        for (p, part_num, offset) in [(&part1_path, 1_u16, 0_u32), (&part2_path, 2_u16, 2_u32)] {
            let mut obj = open_file(p).unwrap();
            put_str(&mut obj, tags::CONCATENATION_UID, VR::UI, concat_uid);
            put_u16(&mut obj, tags::IN_CONCATENATION_NUMBER, part_num);
            put_u16(&mut obj, tags::IN_CONCATENATION_TOTAL_NUMBER, 2);
            put_str(
                &mut obj,
                tags::SOP_INSTANCE_UID_OF_CONCATENATION_SOURCE,
                VR::UI,
                "1.2.826.0.1.3680043.10.65432.20",
            );
            obj.put_element(DataElement::new(
                tags::CONCATENATION_FRAME_OFFSET_NUMBER,
                VR::UL,
                PrimitiveValue::from(offset),
            ));
            // Also inject a float32-derived FD RepetitionTime (8.1_f32 as f64 -> 17 chars in Display)
            // so we verify format_ds enforces the 16-byte VR DS limit!
            let mut shared = obj
                .element(tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE)
                .unwrap()
                .items()
                .unwrap()[0]
                .clone();
            let timing = InMemDicomObject::from_element_iter([
                DataElement::new(
                    tags::REPETITION_TIME,
                    VR::FD,
                    PrimitiveValue::from(f64::from(8.1_f32)),
                ),
                DataElement::new(
                    tags::FLIP_ANGLE,
                    VR::FD,
                    PrimitiveValue::from(f64::from(12.3_f32)),
                ),
            ]);
            shared.put_element(DataElement::new(
                tags::MR_TIMING_AND_RELATED_PARAMETERS_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![timing]),
            ));
            obj.put_element(DataElement::new(
                tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![shared]),
            ));
            obj.write_to_file(p).unwrap();
        }

        let err_partial =
            validate_reference_stack(std::slice::from_ref(&part1_path), true).unwrap_err();
        assert!(
            err_partial
                .to_string()
                .contains("incomplete Enhanced MR concatenation"),
            "expected incomplete concatenation rejection, got {err_partial}"
        );

        // 2b. Concatenation parts with gapped (0, 9) or overlapping (0, 0) frame offsets must fail.
        for bad_offset in [9_u32, 0_u32] {
            let bad_p2 = dir.path().join(format!("concat_p2_off_{bad_offset}.dcm"));
            fs::copy(&part2_path, &bad_p2).unwrap();
            let mut obj = open_file(&bad_p2).unwrap();
            obj.put_element(DataElement::new(
                tags::CONCATENATION_FRAME_OFFSET_NUMBER,
                VR::UL,
                PrimitiveValue::from(bad_offset),
            ));
            obj.write_to_file(&bad_p2).unwrap();
            let err_off =
                validate_reference_stack(&[part1_path.clone(), bad_p2], true).unwrap_err();
            assert!(
                err_off
                    .to_string()
                    .contains("invalid Enhanced MR concatenation frame offset"),
                "expected frame offset rejection for offset={bad_offset}, got {err_off}"
            );
        }

        let out_concat = dir.path().join("out_concat");
        let rep = write_derived_classic_series_with_report_opts(
            &vol,
            &[part1_path, part2_path],
            &out_concat,
            1,
            &mode,
            true,
        )
        .unwrap();
        assert_eq!(rep.files.len(), 3);
        validate_derived_classic_mr_files_for_mode(&rep.files, study_uid, &mode).unwrap();
        for f in &rep.files {
            let obj = open_file(f).unwrap();
            assert!(obj.element(tags::CONCATENATION_UID).is_err());
            assert!(obj
                .element(tags::SOP_INSTANCE_UID_OF_CONCATENATION_SOURCE)
                .is_err());
            assert!(obj
                .element(tags::CONCATENATION_FRAME_OFFSET_NUMBER)
                .is_err());
            let tr = read_trimmed_str(&obj, tags::REPETITION_TIME).unwrap();
            let fa = read_trimmed_str(&obj, tags::FLIP_ANGLE).unwrap();
            assert!(
                tr.len() <= 16 && fa.len() <= 16,
                "RepetitionTime '{tr}' / FlipAngle '{fa}' must fit DICOM 16-byte VR DS"
            );
        }

        // 3. Malformed non-SQ (LO) and empty SQ SourceImageSequence must both fail validation.
        let mut malformed = open_file(&rep.files[0]).unwrap();
        put_str(&mut malformed, tags::SOURCE_IMAGE_SEQUENCE, VR::LO, "BOGUS");
        let bad_seq_path = dir.path().join("bad_source_seq_lo.dcm");
        malformed.write_to_file(&bad_seq_path).unwrap();
        let err_lo = validate_derived_classic_mr_files_for_mode(&[bad_seq_path], study_uid, &mode)
            .unwrap_err();
        assert!(
            err_lo.to_string().contains("SourceImageSequence"),
            "expected SourceImageSequence VR=SQ rejection, got {err_lo}"
        );

        let mut empty_sq = open_file(&rep.files[0]).unwrap();
        empty_sq.put_element(DataElement::new(
            tags::SOURCE_IMAGE_SEQUENCE,
            VR::SQ,
            DataSetSequence::from(Vec::<InMemDicomObject>::new()),
        ));
        let empty_sq_path = dir.path().join("bad_source_seq_empty.dcm");
        empty_sq.write_to_file(&empty_sq_path).unwrap();
        let err_empty =
            validate_derived_classic_mr_files_for_mode(&[empty_sq_path], study_uid, &mode)
                .unwrap_err();
        assert!(
            err_empty.to_string().contains("SourceImageSequence"),
            "expected empty SourceImageSequence rejection, got {err_empty}"
        );
    }

    #[test]
    fn dwi_4d_writer_enforces_gradient_matching_nan_rejection_isotropic_filter_and_concat_integrity(
    ) {
        use ndarray::Array4;

        let dir = tempfile::tempdir().unwrap();
        let study_uid = "1.2.826.0.1.3680043.10.77777.1";
        let series_uid = "1.2.826.0.1.3680043.10.77777.2";
        let for_uid = "1.2.826.0.1.3680043.10.77777.3";

        let voxel_intensity = |c: usize, r: usize, k: usize, v: usize| -> u16 {
            let base = match v {
                0 => 1000 + c * 50 + r * 35 + k * 70,
                1 => 500 + (3 - c) * 90 + r * 20 + k * 40,
                2 => 500 + c * 20 + (3 - r) * 95 + k * 45,
                3 => 500 + c * 30 + r * 30 + (1 - k) * 150,
                _ => 600 + c * 15 + r * 15 + k * 15, // ISOTROPIC trace
            };
            base as u16
        };

        let write_dwi_slice = |out_path: &Path,
                               sop: &str,
                               inst: usize,
                               k: usize,
                               v: usize,
                               bval: Option<f64>,
                               grad: Option<[f64; 3]>,
                               dir_code: &str,
                               bad_meta_sop: Option<&str>| {
            let mut obj = InMemDicomObject::new_empty();
            for (tag, vr, val) in [
                (tags::SOP_CLASS_UID, VR::UI, CLASSIC_MR_IMAGE_STORAGE),
                (tags::SOP_INSTANCE_UID, VR::UI, sop),
                (tags::STUDY_INSTANCE_UID, VR::UI, study_uid),
                (tags::SERIES_INSTANCE_UID, VR::UI, series_uid),
                (tags::FRAME_OF_REFERENCE_UID, VR::UI, for_uid),
                (tags::MODALITY, VR::CS, "MR"),
                (tags::PATIENT_ID, VR::LO, "DWI_UNIT"),
                (tags::PATIENT_NAME, VR::PN, "DWI^UNIT"),
                (tags::SERIES_DESCRIPTION, VR::LO, "DWI_4D"),
                (tags::IMAGE_TYPE, VR::CS, "ORIGINAL\\PRIMARY\\DIFFUSION"),
                (tags::SCANNING_SEQUENCE, VR::CS, "EP"),
                (tags::SEQUENCE_VARIANT, VR::CS, "SK"),
                (tags::SCAN_OPTIONS, VR::CS, ""),
                (tags::MR_ACQUISITION_TYPE, VR::CS, "2D"),
                (tags::REPETITION_TIME, VR::DS, "4000"),
                (tags::ECHO_TIME, VR::DS, "80"),
                (tags::ECHO_TRAIN_LENGTH, VR::IS, "1"),
                (tags::IMAGE_ORIENTATION_PATIENT, VR::DS, "1\\0\\0\\0\\1\\0"),
                (tags::PIXEL_SPACING, VR::DS, "2.0\\2.0"),
                (tags::SLICE_THICKNESS, VR::DS, "2.0"),
                (tags::PHOTOMETRIC_INTERPRETATION, VR::CS, "MONOCHROME2"),
                (tags::RESCALE_SLOPE, VR::DS, "1"),
                (tags::RESCALE_INTERCEPT, VR::DS, "0"),
                (tags::RESCALE_TYPE, VR::LO, "US"),
            ] {
                put_str(&mut obj, tag, vr, val);
            }
            put_str(
                &mut obj,
                tags::IMAGE_POSITION_PATIENT,
                VR::DS,
                format!("0\\0\\{}", (k as f64) * 2.0),
            );
            put_str(&mut obj, tags::INSTANCE_NUMBER, VR::IS, inst.to_string());
            put_str(&mut obj, tags::TEMPORAL_POSITION_IDENTIFIER, VR::IS, "1");
            if let Some(b) = bval {
                obj.put_element(DataElement::new(
                    tags::DIFFUSION_B_VALUE,
                    VR::FD,
                    PrimitiveValue::from(b),
                ));
            }
            put_str(&mut obj, tags::DIFFUSION_DIRECTIONALITY, VR::CS, dir_code);
            if let Some(g) = grad {
                obj.put_element(DataElement::new(
                    tags::DIFFUSION_GRADIENT_ORIENTATION,
                    VR::FD,
                    PrimitiveValue::F64(g.to_vec().into()),
                ));
            }
            for (tag, val) in [
                (tags::ROWS, 4_u16),
                (tags::COLUMNS, 4_u16),
                (tags::SAMPLES_PER_PIXEL, 1_u16),
                (tags::BITS_ALLOCATED, 16_u16),
                (tags::BITS_STORED, 16_u16),
                (tags::HIGH_BIT, 15_u16),
                (tags::PIXEL_REPRESENTATION, 0_u16),
            ] {
                put_u16(&mut obj, tag, val);
            }
            let mut pixels = Vec::with_capacity(16);
            for r in 0..4 {
                for c in 0..4 {
                    pixels.push(voxel_intensity(c, r, k, v));
                }
            }
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(pixels.into()),
            ));
            let mut file = obj
                .with_meta(
                    FileMetaTableBuilder::new()
                        .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                        .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                        .media_storage_sop_instance_uid(sop),
                )
                .unwrap();
            if let Some(bad) = bad_meta_sop {
                file.meta_mut().media_storage_sop_instance_uid = bad.to_string();
                file.meta_mut().update_information_group_length();
            }
            file.write_to_file(out_path).unwrap();
        };

        let affine_ras = [
            [-2.0, 0.0, 0.0, 0.0],
            [0.0, -2.0, 0.0, 0.0],
            [0.0, 0.0, 2.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        let mode = DerivedOutputMode::IntensityImage {
            series_description: "DWI Denoised".to_string(),
            image_type: "DERIVED\\PRIMARY\\DIFFUSION\\DENOISED".to_string(),
            derivation_description: "Unit test DWI".to_string(),
        };

        // Build 5-volume Philips-like source stack: volumes 0..4 plus a 5th ISOTROPIC trace volume.
        let src_specs: [(f64, [f64; 3], &str); 5] = [
            (0.0, [0.0, 0.0, 0.0], "NONE"),
            (1000.0, [1.0, 0.0, 0.0], "DIRECTIONAL"),
            (1000.0, [0.0, 1.0, 0.0], "DIRECTIONAL"),
            (1000.0, [0.0, 0.0, 1.0], "DIRECTIONAL"),
            (1000.0, [0.0, 0.0, 0.0], "ISOTROPIC"),
        ];
        let mut paths_with_iso = Vec::new();
        let mut inst = 1usize;
        for (v, &(bval, grad, dcode)) in src_specs.iter().enumerate() {
            for k in 0..2 {
                let p = dir.path().join(format!("iso_v{v}_k{k}.dcm"));
                let sop = format!("{series_uid}.{v}.{k}");
                write_dwi_slice(&p, &sop, inst, k, v, Some(bval), Some(grad), dcode, None);
                paths_with_iso.push(p);
                inst += 1;
            }
        }

        // Case 1: Reordered dcm2niix 4D NIfTI (order [0, 2, 1, 3], with ISOTROPIC volume stripped)
        // must match each NIfTI volume to its TRUE source gradient direction and emit sequential TPI.
        let perm_order = [0usize, 2, 1, 3];
        let input_reordered = NiftiVolume4d::from_array(
            Array4::from_shape_fn((4, 4, 2, 4), |(c, r, k, t)| {
                f32::from(voxel_intensity(c, r, k, perm_order[t]))
            }),
            affine_ras,
        )
        .unwrap();
        let denoised_reordered = NiftiVolume4d::from_array(
            Array4::from_shape_fn((4, 4, 2, 4), |(c, r, k, t)| {
                f32::from(voxel_intensity(c, r, k, perm_order[t])) * 0.99 + 2.0
            }),
            affine_ras,
        )
        .unwrap();
        let bvals_reordered = [0.0_f64, 1000.0, 1000.0, 1000.0];
        // FSL bvecs for det(affine_ras) > 0: [0,0,0], [0,1,0], [-1,0,0], [0,0,1].
        let bvecs_reordered = [
            [0.0_f64, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [-1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0],
        ];
        let out_reordered = dir.path().join("out_reordered");
        let rep = write_derived_4d_dwi_classic_series_with_report(
            &denoised_reordered,
            &paths_with_iso,
            &DwiVolumeMatchSpec {
                input_4d: &input_reordered,
                bvals: &bvals_reordered,
                bvecs: Some(&bvecs_reordered),
            },
            &out_reordered,
            1,
            &mode,
            false,
        )
        .unwrap();
        assert_eq!(rep.files.len(), 8);
        assert_eq!(rep.invalid_in_bounds_voxels, 0);
        // Volume t=1 (IM_0003) corresponds to perm_order[1] = 2 -> grad [0, 1, 0], TPI=2!
        let im3 = open_file(out_reordered.join("S01_IM_0003.dcm")).unwrap();
        assert_eq!(
            im3.element(tags::DIFFUSION_GRADIENT_ORIENTATION)
                .unwrap()
                .to_multi_float64()
                .unwrap(),
            vec![0.0, 1.0, 0.0]
        );
        assert_eq!(
            read_trimmed_str(&im3, tags::TEMPORAL_POSITION_IDENTIFIER).as_deref(),
            Some("2")
        );
        // Volume t=2 (IM_0005) corresponds to perm_order[2] = 1 -> grad [1, 0, 0], TPI=3!
        let im5 = open_file(out_reordered.join("S01_IM_0005.dcm")).unwrap();
        assert_eq!(
            im5.element(tags::DIFFUSION_GRADIENT_ORIENTATION)
                .unwrap()
                .to_multi_float64()
                .unwrap(),
            vec![1.0, 0.0, 0.0]
        );
        assert_eq!(
            read_trimmed_str(&im5, tags::TEMPORAL_POSITION_IDENTIFIER).as_deref(),
            Some("3")
        );

        // Case 2: Swapped b=1000 volumes in denoised output must fail closed.
        let swapped_out = NiftiVolume4d::from_array(
            Array4::from_shape_fn((4, 4, 2, 4), |(c, r, k, t)| {
                let mapped = match t {
                    1 => perm_order[2],
                    2 => perm_order[1],
                    other => perm_order[other],
                };
                f32::from(voxel_intensity(c, r, k, mapped))
            }),
            affine_ras,
        )
        .unwrap();
        let err_swap = write_derived_4d_dwi_classic_series_with_report(
            &swapped_out,
            &paths_with_iso,
            &DwiVolumeMatchSpec {
                input_4d: &input_reordered,
                bvals: &bvals_reordered,
                bvecs: Some(&bvecs_reordered),
            },
            &dir.path().join("out_swap"),
            1,
            &mode,
            false,
        )
        .unwrap_err();
        assert!(
            err_swap.to_string().contains("swapped"),
            "expected swapped gradient error, got {err_swap}"
        );

        // Case 3: Single all-NaN volume paired with valid volumes must fail closed.
        let nan_out = NiftiVolume4d::from_array(
            Array4::from_shape_fn((4, 4, 2, 4), |(c, r, k, t)| {
                if t == 3 {
                    f32::NAN
                } else {
                    f32::from(voxel_intensity(c, r, k, perm_order[t]))
                }
            }),
            affine_ras,
        )
        .unwrap();
        let err_nan = write_derived_4d_dwi_classic_series_with_report(
            &nan_out,
            &paths_with_iso,
            &DwiVolumeMatchSpec {
                input_4d: &input_reordered,
                bvals: &bvals_reordered,
                bvecs: Some(&bvecs_reordered),
            },
            &dir.path().join("out_nan"),
            1,
            &mode,
            false,
        )
        .unwrap_err();
        assert!(
            err_nan.to_string().contains("non-finite"),
            "expected non-finite error, got {err_nan}"
        );

        // Case 4: Source DICOM missing DiffusionBValue must fail closed (never vacuous).
        let mut paths_no_bval = Vec::new();
        for (v, &(_, grad, dcode)) in src_specs.iter().enumerate().take(4) {
            for k in 0..2 {
                let p = dir.path().join(format!("nob_v{v}_k{k}.dcm"));
                let sop = format!("{series_uid}.90.{v}.{k}");
                write_dwi_slice(&p, &sop, v * 2 + k + 1, k, v, None, Some(grad), dcode, None);
                paths_no_bval.push(p);
            }
        }
        let err_nob = write_derived_4d_dwi_classic_series_with_report(
            &denoised_reordered,
            &paths_no_bval,
            &DwiVolumeMatchSpec {
                input_4d: &input_reordered,
                bvals: &bvals_reordered,
                bvecs: Some(&bvecs_reordered),
            },
            &dir.path().join("out_nob"),
            1,
            &mode,
            false,
        )
        .unwrap_err();
        assert!(
            err_nob.to_string().contains("missing DiffusionBValue"),
            "expected missing DiffusionBValue rejection, got {err_nob}"
        );

        // Case 5: File Meta MediaStorageSOPInstanceUID mismatch must fail closed.
        let mut paths_bad_meta = paths_with_iso[..8].to_vec();
        let bad_meta_path = dir.path().join("bad_meta_slice.dcm");
        write_dwi_slice(
            &bad_meta_path,
            &format!("{series_uid}.0.0"),
            1,
            0,
            0,
            Some(0.0),
            Some([0.0, 0.0, 0.0]),
            "NONE",
            Some("1.2.826.0.1.3680043.10.99999.999"),
        );
        paths_bad_meta[0] = bad_meta_path;
        let err_meta = validate_reference_4d_dwi_stack(&paths_bad_meta, false).unwrap_err();
        assert!(
            err_meta.to_string().contains("MediaStorageSOPInstanceUID"),
            "expected MediaStorageSOPInstanceUID rejection, got {err_meta}"
        );

        // Case 6: Incomplete Enhanced MR concatenation in 4D DWI must fail closed.
        let concat_dwi_path = dir.path().join("enh_dwi_part1_of_2.dcm");
        write_synthetic_enhanced_mr_file(
            &concat_dwi_path,
            study_uid,
            "1.2.826.0.1.3680043.10.77777.88",
            for_uid,
            "1.2.826.0.1.3680043.10.77777.89",
            &[0.0, 0.0, 2.0, 2.0],
            Some(&["1", "1", "1", "1"]),
            None,
        );
        {
            let mut obj = open_file(&concat_dwi_path).unwrap();
            put_str(
                &mut obj,
                tags::CONCATENATION_UID,
                VR::UI,
                "1.2.826.0.1.3680043.10.77777.99",
            );
            put_u16(&mut obj, tags::IN_CONCATENATION_NUMBER, 1);
            put_u16(&mut obj, tags::IN_CONCATENATION_TOTAL_NUMBER, 2);
            obj.put_element(DataElement::new(
                tags::CONCATENATION_FRAME_OFFSET_NUMBER,
                VR::UL,
                PrimitiveValue::from(0_u32),
            ));
            obj.write_to_file(&concat_dwi_path).unwrap();
        }
        let err_concat = validate_reference_4d_dwi_stack(&[concat_dwi_path], true).unwrap_err();
        assert!(
            err_concat
                .to_string()
                .contains("incomplete Enhanced MR concatenation"),
            "expected incomplete Enhanced MR concatenation rejection, got {err_concat}"
        );
    }

    #[test]
    fn dwi_4d_writer_rejects_high_ncc_swap_off_stride_nan_and_disambiguates_8deg_bvec() {
        use ndarray::Array4;

        let dir = tempfile::tempdir().unwrap();
        let study_uid = "1.2.826.0.1.3680043.10.77778.1";
        let for_uid = "1.2.826.0.1.3680043.10.77778.3";
        let mode = DerivedOutputMode::IntensityImage {
            series_description: "DWI Denoised".to_string(),
            image_type: "DERIVED\\PRIMARY\\DIFFUSION\\DENOISED".to_string(),
            derivation_description: "Unit test DWI".to_string(),
        };

        let write_slice = |out_path: &Path,
                           series_uid: &str,
                           sop: &str,
                           inst: usize,
                           k: usize,
                           nx: usize,
                           ny: usize,
                           bval: f64,
                           grad: [f64; 3],
                           pixels: Vec<u16>| {
            let mut obj = InMemDicomObject::new_empty();
            for (tag, vr, val) in [
                (tags::SOP_CLASS_UID, VR::UI, CLASSIC_MR_IMAGE_STORAGE),
                (tags::SOP_INSTANCE_UID, VR::UI, sop),
                (tags::STUDY_INSTANCE_UID, VR::UI, study_uid),
                (tags::SERIES_INSTANCE_UID, VR::UI, series_uid),
                (tags::FRAME_OF_REFERENCE_UID, VR::UI, for_uid),
                (tags::MODALITY, VR::CS, "MR"),
                (tags::PATIENT_ID, VR::LO, "DWI_EDGE"),
                (tags::PATIENT_NAME, VR::PN, "DWI^EDGE"),
                (tags::SERIES_DESCRIPTION, VR::LO, "DWI_EDGE"),
                (tags::IMAGE_TYPE, VR::CS, "ORIGINAL\\PRIMARY\\DIFFUSION"),
                (tags::SCANNING_SEQUENCE, VR::CS, "EP"),
                (tags::SEQUENCE_VARIANT, VR::CS, "SK"),
                (tags::SCAN_OPTIONS, VR::CS, ""),
                (tags::MR_ACQUISITION_TYPE, VR::CS, "2D"),
                (tags::REPETITION_TIME, VR::DS, "4000"),
                (tags::ECHO_TIME, VR::DS, "80"),
                (tags::ECHO_TRAIN_LENGTH, VR::IS, "1"),
                (tags::IMAGE_ORIENTATION_PATIENT, VR::DS, "1\\0\\0\\0\\1\\0"),
                (tags::PIXEL_SPACING, VR::DS, "2.0\\2.0"),
                (tags::SLICE_THICKNESS, VR::DS, "2.0"),
                (tags::PHOTOMETRIC_INTERPRETATION, VR::CS, "MONOCHROME2"),
                (tags::RESCALE_SLOPE, VR::DS, "1"),
                (tags::RESCALE_INTERCEPT, VR::DS, "0"),
                (tags::RESCALE_TYPE, VR::LO, "US"),
            ] {
                put_str(&mut obj, tag, vr, val);
            }
            put_str(
                &mut obj,
                tags::IMAGE_POSITION_PATIENT,
                VR::DS,
                format!("0\\0\\{}", (k as f64) * 2.0),
            );
            put_str(&mut obj, tags::INSTANCE_NUMBER, VR::IS, inst.to_string());
            put_str(&mut obj, tags::TEMPORAL_POSITION_IDENTIFIER, VR::IS, "1");
            obj.put_element(DataElement::new(
                tags::DIFFUSION_B_VALUE,
                VR::FD,
                PrimitiveValue::from(bval),
            ));
            put_str(
                &mut obj,
                tags::DIFFUSION_DIRECTIONALITY,
                VR::CS,
                if bval == 0.0 { "NONE" } else { "DIRECTIONAL" },
            );
            obj.put_element(DataElement::new(
                tags::DIFFUSION_GRADIENT_ORIENTATION,
                VR::FD,
                PrimitiveValue::F64(grad.to_vec().into()),
            ));
            for (tag, val) in [
                (tags::ROWS, ny as u16),
                (tags::COLUMNS, nx as u16),
                (tags::SAMPLES_PER_PIXEL, 1_u16),
                (tags::BITS_ALLOCATED, 16_u16),
                (tags::BITS_STORED, 16_u16),
                (tags::HIGH_BIT, 15_u16),
                (tags::PIXEL_REPRESENTATION, 0_u16),
            ] {
                put_u16(&mut obj, tag, val);
            }
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(pixels.into()),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid(sop),
            )
            .unwrap()
            .write_to_file(out_path)
            .unwrap();
        };

        let affine_ras = [
            [-2.0, 0.0, 0.0, 0.0],
            [0.0, -2.0, 0.0, 0.0],
            [0.0, 0.0, 2.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ];

        // 1. Two b=1000 volumes with orthogonal gradients and inter-volume NCC ~= 0.9992 swapped
        //    must STILL fail closed (cannot slip past a coarse NCC margin).
        let ser1 = "1.2.826.0.1.3680043.10.77778.10";
        let hi_ncc_val = |c: usize, r: usize, k: usize, v: usize| -> u16 {
            let base = 200 + c * 100 + r * 60 + k * 80;
            let delta = match v {
                0 => 0,
                1 => (c + r) * 2,
                _ => (3 - c + r) * 2,
            };
            (base + delta) as u16
        };
        let specs1 = [
            (0.0, [0.0, 0.0, 0.0]),
            (1000.0, [1.0, 0.0, 0.0]),
            (1000.0, [0.0, 1.0, 0.0]),
        ];
        let mut paths1 = Vec::new();
        for (v, &(bval, grad)) in specs1.iter().enumerate() {
            for k in 0..2 {
                let mut pix = Vec::with_capacity(16);
                for r in 0..4 {
                    for c in 0..4 {
                        pix.push(hi_ncc_val(c, r, k, v));
                    }
                }
                let p = dir.path().join(format!("hincc_v{v}_k{k}.dcm"));
                write_slice(
                    &p,
                    ser1,
                    &format!("{ser1}.{v}.{k}"),
                    v * 2 + k + 1,
                    k,
                    4,
                    4,
                    bval,
                    grad,
                    pix,
                );
                paths1.push(p);
            }
        }
        let in1 = NiftiVolume4d::from_array(
            Array4::from_shape_fn((4, 4, 2, 3), |(c, r, k, t)| {
                f32::from(hi_ncc_val(c, r, k, t))
            }),
            affine_ras,
        )
        .unwrap();
        let swapped1 = NiftiVolume4d::from_array(
            Array4::from_shape_fn((4, 4, 2, 3), |(c, r, k, t)| {
                let src_t = match t {
                    1 => 2,
                    2 => 1,
                    o => o,
                };
                f32::from(hi_ncc_val(c, r, k, src_t))
            }),
            affine_ras,
        )
        .unwrap();
        let bvals1 = [0.0, 1000.0, 1000.0];
        let bvecs1 = [[0.0, 0.0, 0.0], [-1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
        let err_hi = write_derived_4d_dwi_classic_series_with_report(
            &swapped1,
            &paths1,
            &DwiVolumeMatchSpec {
                input_4d: &in1,
                bvals: &bvals1,
                bvecs: Some(&bvecs1),
            },
            &dir.path().join("out_hincc"),
            1,
            &mode,
            false,
        )
        .unwrap_err();
        assert!(
            err_hi.to_string().contains("swapped"),
            "expected high-NCC swap rejection, got {err_hi}"
        );

        // 2. Identical pixels with two directions 8 degrees apart and reversed .bvec order must
        //    publish the true reversed gradient order (not silently keep the original order).
        let ser2 = "1.2.826.0.1.3680043.10.77778.20";
        let deg8 = 8.0_f64.to_radians();
        let g_a = [1.0, 0.0, 0.0];
        let g_b = [deg8.cos(), deg8.sin(), 0.0];
        let specs2 = [(0.0, [0.0, 0.0, 0.0]), (1000.0, g_a), (1000.0, g_b)];
        let mut paths2 = Vec::new();
        for (v, &(bval, grad)) in specs2.iter().enumerate() {
            for k in 0..2 {
                let mut pix = Vec::with_capacity(16);
                for r in 0..4 {
                    for c in 0..4 {
                        pix.push((300 + c * 50 + r * 30 + k * 40) as u16);
                    }
                }
                let p = dir.path().join(format!("deg8_v{v}_k{k}.dcm"));
                write_slice(
                    &p,
                    ser2,
                    &format!("{ser2}.{v}.{k}"),
                    v * 2 + k + 1,
                    k,
                    4,
                    4,
                    bval,
                    grad,
                    pix,
                );
                paths2.push(p);
            }
        }
        let in2 = NiftiVolume4d::from_array(
            Array4::from_shape_fn((4, 4, 2, 3), |(c, r, k, _)| {
                (300 + c * 50 + r * 30 + k * 40) as f32
            }),
            affine_ras,
        )
        .unwrap();
        // Reverse .bvec order for the two 8-deg-apart b=1000 volumes (FSL x-flipped for det > 0).
        let bvecs2_rev = [
            [0.0, 0.0, 0.0],
            [-deg8.cos(), deg8.sin(), 0.0],
            [-1.0, 0.0, 0.0],
        ];
        let out_deg8 = dir.path().join("out_deg8");
        write_derived_4d_dwi_classic_series_with_report(
            &in2,
            &paths2,
            &DwiVolumeMatchSpec {
                input_4d: &in2,
                bvals: &bvals1,
                bvecs: Some(&bvecs2_rev),
            },
            &out_deg8,
            1,
            &mode,
            false,
        )
        .unwrap();
        let im_v1 = open_file(out_deg8.join("S01_IM_0003.dcm")).unwrap();
        let got_g1 = im_v1
            .element(tags::DIFFUSION_GRADIENT_ORIENTATION)
            .unwrap()
            .to_multi_float64()
            .unwrap();
        assert!(
            (got_g1[0] - g_b[0]).abs() < 1e-6 && (got_g1[1] - g_b[1]).abs() < 1e-6,
            "expected reversed 8-deg gradient {g_b:?} on volume 1, got {got_g1:?}"
        );

        // 3. Off-stride single NaN on a 48x48x2 grid (stride=2 -> voxel (1,1,0) skipped by stride
        //    sampler) must still be caught by the per-volume resampling NaN check.
        let ser3 = "1.2.826.0.1.3680043.10.77778.30";
        let mut paths3 = Vec::new();
        for (v, &(bval, grad)) in [(0.0, [0.0, 0.0, 0.0]), (1000.0, [1.0, 0.0, 0.0])]
            .iter()
            .enumerate()
        {
            for k in 0..2 {
                let mut pix = Vec::with_capacity(48 * 48);
                for r in 0..48 {
                    for c in 0..48 {
                        pix.push((400 + c * 5 + r * 3 + k * 20 + v * 50) as u16);
                    }
                }
                let p = dir.path().join(format!("stride_v{v}_k{k}.dcm"));
                write_slice(
                    &p,
                    ser3,
                    &format!("{ser3}.{v}.{k}"),
                    v * 2 + k + 1,
                    k,
                    48,
                    48,
                    bval,
                    grad,
                    pix,
                );
                paths3.push(p);
            }
        }
        let in3 = NiftiVolume4d::from_array(
            Array4::from_shape_fn((48, 48, 2, 2), |(c, r, k, t)| {
                (400 + c * 5 + r * 3 + k * 20 + t * 50) as f32
            }),
            affine_ras,
        )
        .unwrap();
        let mut out3_arr = Array4::from_shape_fn((48, 48, 2, 2), |(c, r, k, t)| {
            (400 + c * 5 + r * 3 + k * 20 + t * 50) as f32
        });
        out3_arr[[1, 1, 0, 1]] = f32::NAN;
        let out3 = NiftiVolume4d::from_array(out3_arr, affine_ras).unwrap();
        let err_off_stride = write_derived_4d_dwi_classic_series_with_report(
            &out3,
            &paths3,
            &DwiVolumeMatchSpec {
                input_4d: &in3,
                bvals: &[0.0, 1000.0],
                bvecs: Some(&[[0.0, 0.0, 0.0], [-1.0, 0.0, 0.0]]),
            },
            &dir.path().join("out_off_stride_nan"),
            1,
            &mode,
            false,
        )
        .unwrap_err();
        assert!(
            err_off_stride
                .to_string()
                .contains("non-finite (NaN/Inf) in-bounds voxel"),
            "expected resampling NaN check rejection, got {err_off_stride}"
        );

        // 4. Isotropic equal-signal b=1000 volumes with independent noise and denoised output set
        //    to their average must NOT trigger a false swap rejection.
        let ser4 = "1.2.826.0.1.3680043.10.77778.40";
        let iso_signal = |c: usize, r: usize, k: usize| -> f64 {
            200.0 + (c as f64) * 30.0 + (r as f64) * 20.0 + (k as f64) * 40.0
        };
        let iso_noise = |c: usize, r: usize, k: usize, v: usize| -> f64 {
            let h = ((c as u64).wrapping_mul(73856093)
                ^ (r as u64).wrapping_mul(19349663)
                ^ (k as u64).wrapping_mul(83492791)
                ^ ((v + 7) as u64).wrapping_mul(2654435761))
                % 41;
            (h as f64) - 20.0
        };
        let mut paths4 = Vec::new();
        for (v, &(bval, grad)) in specs1.iter().enumerate() {
            for k in 0..2 {
                let mut pix = Vec::with_capacity(64);
                for r in 0..8 {
                    for c in 0..8 {
                        let base = if v == 0 {
                            iso_signal(c, r, k) * 1.4
                        } else {
                            iso_signal(c, r, k)
                        };
                        pix.push((base + iso_noise(c, r, k, v)).round() as u16);
                    }
                }
                let p = dir.path().join(format!("iso_noisy_v{v}_k{k}.dcm"));
                write_slice(
                    &p,
                    ser4,
                    &format!("{ser4}.{v}.{k}"),
                    v * 2 + k + 1,
                    k,
                    8,
                    8,
                    bval,
                    grad,
                    pix,
                );
                paths4.push(p);
            }
        }
        let in4 = NiftiVolume4d::from_array(
            Array4::from_shape_fn((8, 8, 2, 3), |(c, r, k, t)| {
                let base = if t == 0 {
                    iso_signal(c, r, k) * 1.4
                } else {
                    iso_signal(c, r, k)
                };
                (base + iso_noise(c, r, k, t)).round() as f32
            }),
            affine_ras,
        )
        .unwrap();
        // Denoised output equals the noiseless average of the two noisy isotropic b=1000 volumes.
        let denoised4 = NiftiVolume4d::from_array(
            Array4::from_shape_fn((8, 8, 2, 3), |(c, r, k, t)| {
                if t == 0 {
                    (iso_signal(c, r, k) * 1.4) as f32
                } else {
                    let avg = 0.5
                        * ((iso_signal(c, r, k) + iso_noise(c, r, k, 1)).round()
                            + (iso_signal(c, r, k) + iso_noise(c, r, k, 2)).round());
                    avg as f32
                }
            }),
            affine_ras,
        )
        .unwrap();
        let rep4 = write_derived_4d_dwi_classic_series_with_report(
            &denoised4,
            &paths4,
            &DwiVolumeMatchSpec {
                input_4d: &in4,
                bvals: &bvals1,
                bvecs: Some(&bvecs1),
            },
            &dir.path().join("out_iso_noisy"),
            1,
            &mode,
            false,
        )
        .unwrap();
        assert_eq!(rep4.files.len(), 6);

        // 5. Unequal noise on equal-signal isotropic b=1000 volumes (volume 1 noisy, volume 2
        //    clean, both denoised to exact true signal S) must also pass without false rejection.
        let ser5 = "1.2.826.0.1.3680043.10.77778.50";
        let mut paths5 = Vec::new();
        for (v, &(bval, grad)) in specs1.iter().enumerate() {
            for k in 0..2 {
                let mut pix = Vec::with_capacity(64);
                for r in 0..8 {
                    for c in 0..8 {
                        let val = match v {
                            0 => (iso_signal(c, r, k) * 1.4).round() as u16,
                            1 => (iso_signal(c, r, k) + iso_noise(c, r, k, 1)).round() as u16,
                            _ => iso_signal(c, r, k).round() as u16,
                        };
                        pix.push(val);
                    }
                }
                let p = dir.path().join(format!("iso_unequal_v{v}_k{k}.dcm"));
                write_slice(
                    &p,
                    ser5,
                    &format!("{ser5}.{v}.{k}"),
                    v * 2 + k + 1,
                    k,
                    8,
                    8,
                    bval,
                    grad,
                    pix,
                );
                paths5.push(p);
            }
        }
        let in5 = NiftiVolume4d::from_array(
            Array4::from_shape_fn((8, 8, 2, 3), |(c, r, k, t)| match t {
                0 => (iso_signal(c, r, k) * 1.4).round() as f32,
                1 => (iso_signal(c, r, k) + iso_noise(c, r, k, 1)).round() as f32,
                _ => iso_signal(c, r, k).round() as f32,
            }),
            affine_ras,
        )
        .unwrap();
        let denoised5 = NiftiVolume4d::from_array(
            Array4::from_shape_fn((8, 8, 2, 3), |(c, r, k, t)| {
                if t == 0 {
                    (iso_signal(c, r, k) * 1.4).round() as f32
                } else {
                    iso_signal(c, r, k).round() as f32
                }
            }),
            affine_ras,
        )
        .unwrap();
        let rep5 = write_derived_4d_dwi_classic_series_with_report(
            &denoised5,
            &paths5,
            &DwiVolumeMatchSpec {
                input_4d: &in5,
                bvals: &bvals1,
                bvecs: Some(&bvecs1),
            },
            &dir.path().join("out_iso_unequal"),
            1,
            &mode,
            false,
        )
        .unwrap();
        assert_eq!(rep5.files.len(), 6);

        // 6. An unrelated low-gain/high-margin pair (C/D) must NOT mask a real swap (A/B).
        let ser6 = "1.2.826.0.1.3680043.10.77778.60";
        let s_half = std::f64::consts::FRAC_1_SQRT_2;
        let specs6 = [
            (0.0, [0.0, 0.0, 0.0]),
            (1000.0, [1.0, 0.0, 0.0]),       // A
            (1000.0, [0.0, 1.0, 0.0]),       // B (swapped with A)
            (1000.0, [0.0, 0.0, 1.0]),       // C (unrelated noisy isotropic pair)
            (1000.0, [s_half, s_half, 0.0]), // D
        ];
        let bvals6 = [0.0, 1000.0, 1000.0, 1000.0, 1000.0];
        let bvecs6 = [
            [0.0, 0.0, 0.0],
            [-1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.0, 0.0, 1.0],
            [-s_half, s_half, 0.0],
        ];
        let mask_voxel = |c: usize, r: usize, k: usize, v: usize| -> u16 {
            let base = 200.0 + (c as f64) * 35.0 + (r as f64) * 25.0 + (k as f64) * 40.0;
            let val = match v {
                0 => base * 1.4,
                1 => base + (c as f64) * 4.0,
                2 => base + ((7 - c) as f64) * 4.0,
                3 => base + iso_noise(c, r, k, 3) * 3.0,
                _ => base + iso_noise(c, r, k, 4) * 3.0,
            };
            val.clamp(20.0, 4000.0).round() as u16
        };
        let mut paths6 = Vec::new();
        for (v, &(bval, grad)) in specs6.iter().enumerate() {
            for k in 0..2 {
                let mut pix = Vec::with_capacity(64);
                for r in 0..8 {
                    for c in 0..8 {
                        pix.push(mask_voxel(c, r, k, v));
                    }
                }
                let p = dir.path().join(format!("mask_v{v}_k{k}.dcm"));
                write_slice(
                    &p,
                    ser6,
                    &format!("{ser6}.{v}.{k}"),
                    v * 2 + k + 1,
                    k,
                    8,
                    8,
                    bval,
                    grad,
                    pix,
                );
                paths6.push(p);
            }
        }
        let in6 = NiftiVolume4d::from_array(
            Array4::from_shape_fn((8, 8, 2, 5), |(c, r, k, t)| {
                f32::from(mask_voxel(c, r, k, t))
            }),
            affine_ras,
        )
        .unwrap();
        // Swap A (1) <-> B (2) while leaving C (3) and D (4) averaged (slightly favoring C<->D).
        let out6_masked = NiftiVolume4d::from_array(
            Array4::from_shape_fn((8, 8, 2, 5), |(c, r, k, t)| match t {
                0 => f32::from(mask_voxel(c, r, k, 0)),
                1 => f32::from(mask_voxel(c, r, k, 2)),
                2 => f32::from(mask_voxel(c, r, k, 1)),
                3 => {
                    0.48 * f32::from(mask_voxel(c, r, k, 3))
                        + 0.52 * f32::from(mask_voxel(c, r, k, 4))
                }
                _ => {
                    0.52 * f32::from(mask_voxel(c, r, k, 3))
                        + 0.48 * f32::from(mask_voxel(c, r, k, 4))
                }
            }),
            affine_ras,
        )
        .unwrap();
        let err_masked = write_derived_4d_dwi_classic_series_with_report(
            &out6_masked,
            &paths6,
            &DwiVolumeMatchSpec {
                input_4d: &in6,
                bvals: &bvals6,
                bvecs: Some(&bvecs6),
            },
            &dir.path().join("out_masked_swap"),
            1,
            &mode,
            false,
        )
        .unwrap_err();
        assert!(
            err_masked
                .to_string()
                .contains("swapped diffusion gradients"),
            "unrelated C/D cycle must never mask A/B swap, got: {err_masked}"
        );
    }

    #[test]
    fn derived_timestamp_validates_dicom_da_and_tm_formats() {
        let exact = DerivedTimestamp::new("20261201", "143512.123456").unwrap();
        assert_eq!(exact.date(), "20261201");
        assert_eq!(exact.time(), "143512.123456");

        let whole_seconds = DerivedTimestamp::new("20261201", "090500").unwrap();
        assert_eq!(whole_seconds.time(), "090500");

        let leap_second = DerivedTimestamp::new("20161231", "235960.5").unwrap();
        assert_eq!(leap_second.time(), "235960.5");

        for (date, time) in [
            ("20260229", "120000"),
            ("2026-12-01", "120000"),
            ("20261201", "240000"),
            ("20261201", "126000"),
            ("20261201", "120061"),
            ("20261201", "120000."),
            ("20261201", "120000.1234567"),
            ("20261201", "1200"),
        ] {
            let err = DerivedTimestamp::new(date, time).unwrap_err();
            assert!(
                matches!(err, DicomError::InvalidTimestamp { .. }),
                "expected InvalidTimestamp for ({date}, {time}), got {err:?}"
            );
        }
    }

    #[test]
    fn derived_timestamp_honors_source_timezone_offset_from_utc() {
        let instant = DateTime::<Utc>::from_timestamp(1_796_088_912, 654_321_000).unwrap();

        let plus_ten = parse_dicom_timezone_offset("+1000");
        let ts_brisbane = derived_timestamp_from_utc(instant, plus_ten);
        assert_eq!(ts_brisbane.date(), "20261201");
        assert_eq!(ts_brisbane.time(), "113512.654321");

        let minus_five = parse_dicom_timezone_offset("-0500");
        let ts_est = derived_timestamp_from_utc(instant, minus_five);
        assert_eq!(ts_est.date(), "20261130");
        assert_eq!(ts_est.time(), "203512.654321");

        let ts_local = derived_timestamp_from_utc(instant, None);
        assert!(DerivedTimestamp::new(ts_local.date(), ts_local.time()).is_ok());

        assert!(parse_dicom_timezone_offset("+0000").is_some());
        assert!(parse_dicom_timezone_offset("+1000 ").is_some());
        assert!(parse_dicom_timezone_offset("+1400").is_some());
        assert!(parse_dicom_timezone_offset("-1200").is_some());
        // DICOM PS3.3 §C.12.1.1.8 prohibits -0000 and leading spaces.
        assert_eq!(parse_dicom_timezone_offset("-0000"), None);
        assert_eq!(parse_dicom_timezone_offset(" +1000"), None);
        assert_eq!(parse_dicom_timezone_offset("+1430"), None);
        assert_eq!(parse_dicom_timezone_offset("-1300"), None);
        assert_eq!(parse_dicom_timezone_offset("+0160"), None);
        assert_eq!(parse_dicom_timezone_offset("UTC"), None);
    }

    #[test]
    fn derived_writers_stamp_timestamps_strip_instance_creator_uid_and_validate_timezones() {
        let temp = tempfile::tempdir().unwrap();
        let study_uid = new_uid();
        let series_uid = new_uid();
        let for_uid = new_uid();

        let write_source_slice = |dir: &Path,
                                  name: &str,
                                  z: f64,
                                  inst: usize,
                                  acq_time: &str,
                                  tz: Option<&str>|
         -> PathBuf {
            let sop_uid = new_uid();
            let mut obj = InMemDicomObject::new_empty();
            put_str(
                &mut obj,
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            );
            put_str(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, &sop_uid);
            put_str(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, &series_uid);
            put_str(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, &study_uid);
            put_str(&mut obj, tags::FRAME_OF_REFERENCE_UID, VR::UI, &for_uid);
            put_str(
                &mut obj,
                tags::INSTANCE_CREATOR_UID,
                VR::UI,
                "1.3.46.670589.11.0.0.51.4.57.1",
            );
            put_str(&mut obj, tags::MODALITY, VR::CS, "MR");
            put_str(&mut obj, tags::SERIES_NUMBER, VR::IS, "606");
            put_str(&mut obj, tags::ACQUISITION_NUMBER, VR::IS, "6");
            put_str(&mut obj, tags::STUDY_DATE, VR::DA, "20261124");
            put_str(&mut obj, tags::STUDY_TIME, VR::TM, "081500.000000");
            put_str(&mut obj, tags::ACQUISITION_DATE, VR::DA, "20261124");
            put_str(&mut obj, tags::ACQUISITION_TIME, VR::TM, acq_time);
            put_str(&mut obj, tags::SERIES_DATE, VR::DA, "20261124");
            put_str(&mut obj, tags::SERIES_TIME, VR::TM, "082005.000000");
            put_str(&mut obj, tags::CONTENT_DATE, VR::DA, "20261124");
            put_str(&mut obj, tags::CONTENT_TIME, VR::TM, "082005.000000");
            put_str(&mut obj, tags::INSTANCE_CREATION_DATE, VR::DA, "20261124");
            put_str(
                &mut obj,
                tags::INSTANCE_CREATION_TIME,
                VR::TM,
                "082005.000000",
            );
            if let Some(tz_val) = tz {
                put_str(&mut obj, tags::TIMEZONE_OFFSET_FROM_UTC, VR::SH, tz_val);
            }
            put_str(
                &mut obj,
                tags::IMAGE_TYPE,
                VR::CS,
                "ORIGINAL\\PRIMARY\\M_FFE\\M\\FFE",
            );
            put_str(&mut obj, tags::ECHO_TIME, VR::DS, "4.5");
            put_u16(&mut obj, tags::ROWS, 4);
            put_u16(&mut obj, tags::COLUMNS, 4);
            put_u16(&mut obj, tags::BITS_ALLOCATED, 16);
            put_u16(&mut obj, tags::BITS_STORED, 16);
            put_u16(&mut obj, tags::HIGH_BIT, 15);
            put_u16(&mut obj, tags::PIXEL_REPRESENTATION, 0);
            put_u16(&mut obj, tags::SAMPLES_PER_PIXEL, 1);
            put_str(
                &mut obj,
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            );
            put_str(&mut obj, tags::PIXEL_SPACING, VR::DS, "1\\1");
            put_str(&mut obj, tags::SLICE_THICKNESS, VR::DS, "2");
            put_str(
                &mut obj,
                tags::IMAGE_ORIENTATION_PATIENT,
                VR::DS,
                "1\\0\\0\\0\\1\\0",
            );
            put_str(
                &mut obj,
                tags::IMAGE_POSITION_PATIENT,
                VR::DS,
                format!("0\\0\\{z}"),
            );
            put_str(&mut obj, tags::INSTANCE_NUMBER, VR::IS, inst.to_string());
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![100_u16; 16].into()),
            ));
            let path = dir.join(name);
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid(&sop_uid),
            )
            .unwrap()
            .write_to_file(&path)
            .unwrap();
            path
        };

        let affine_ras = [
            [-1.0, 0.0, 0.0, 0.0],
            [0.0, -1.0, 0.0, 0.0],
            [0.0, 0.0, 2.0, 2.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        let vol = NiftiVolume::from_array(
            Array3::from_shape_vec((4, 4, 2), vec![0.25_f32; 32]).unwrap(),
            affine_ras,
        )
        .unwrap();
        let quant_mode = DerivedOutputMode::QuantitativeMap {
            series_description: "QSM susceptibility map".to_string(),
            image_type: "DERIVED\\PRIMARY\\OTHER\\QUANTITATIVE".to_string(),
            derivation_description: "Derived QSM test".to_string(),
            rescale_type: "PPM".to_string(),
            lut_label: "QSM_PPM".to_string(),
            lut_explanation: "Susceptibility in ppm".to_string(),
            ucum_code: "10*-6".to_string(),
            ucum_meaning: "parts per million".to_string(),
            fixed_rescale: Some((0.001, -1.0)),
            window: Some(("0".to_string(), "1".to_string())),
        };

        // 1. Consistent multi-slice stack across slice-matched, NIfTI-grid, cell-exact, and report writers.
        let consistent_dir = temp.path().join("consistent");
        fs::create_dir_all(&consistent_dir).unwrap();
        let s1 = write_source_slice(
            &consistent_dir,
            "s1.dcm",
            2.0,
            1,
            "082001.000000",
            Some("+1000"),
        );
        let s2 = write_source_slice(
            &consistent_dir,
            "s2.dcm",
            4.0,
            2,
            "082002.000000",
            Some("+1000"),
        );
        let src_stack = vec![s1.clone(), s2.clone()];

        let ts1 = DerivedTimestamp::new("20261201", "113512.100000").unwrap();
        let ts2 = DerivedTimestamp::new("20261201", "114000.200000").unwrap();

        let assert_derived_tags =
            |paths: &[PathBuf], expected_date: &str, expected_time: &str, check_acq: bool| {
                let expected_acqs = ["082001.000000", "082002.000000"];
                for (idx, path) in paths.iter().enumerate() {
                    let obj = open_file(path).unwrap().into_inner();
                    assert!(
                        obj.element(tags::INSTANCE_CREATOR_UID).is_err(),
                        "InstanceCreatorUID must be stripped in {}",
                        path.display()
                    );
                    assert_eq!(
                        read_trimmed_str(&obj, tags::SERIES_DATE).as_deref(),
                        Some(expected_date)
                    );
                    assert_eq!(
                        read_trimmed_str(&obj, tags::SERIES_TIME).as_deref(),
                        Some(expected_time)
                    );
                    assert_eq!(
                        read_trimmed_str(&obj, tags::CONTENT_DATE).as_deref(),
                        Some(expected_date)
                    );
                    assert_eq!(
                        read_trimmed_str(&obj, tags::CONTENT_TIME).as_deref(),
                        Some(expected_time)
                    );
                    assert_eq!(
                        read_trimmed_str(&obj, tags::INSTANCE_CREATION_DATE).as_deref(),
                        Some(expected_date)
                    );
                    assert_eq!(
                        read_trimmed_str(&obj, tags::INSTANCE_CREATION_TIME).as_deref(),
                        Some(expected_time)
                    );
                    assert_eq!(
                        read_trimmed_str(&obj, tags::STUDY_DATE).as_deref(),
                        Some("20261124")
                    );
                    assert_eq!(
                        read_trimmed_str(&obj, tags::STUDY_TIME).as_deref(),
                        Some("081500.000000")
                    );
                    assert_eq!(
                        read_trimmed_str(&obj, tags::ACQUISITION_DATE).as_deref(),
                        Some("20261124")
                    );
                    if check_acq {
                        assert_eq!(
                            read_trimmed_str(&obj, tags::ACQUISITION_TIME).as_deref(),
                            Some(expected_acqs[idx])
                        );
                    }
                    assert_eq!(
                        read_trimmed_str(&obj, tags::TIMEZONE_OFFSET_FROM_UTC).as_deref(),
                        Some("+1000")
                    );
                    assert_eq!(
                        read_trimmed_str(&obj, tags::SERIES_NUMBER).as_deref(),
                        Some("606")
                    );
                    assert_eq!(
                        read_trimmed_str(&obj, tags::ACQUISITION_NUMBER).as_deref(),
                        Some("6")
                    );
                }
            };

        // Slice-matched writer with deterministic timestamps (two distinct runs).
        let rep_run1 = write_derived_classic_series_with_report_opts_and_timestamp(
            &vol,
            &src_stack,
            &temp.path().join("matched_run1"),
            1,
            &quant_mode,
            false,
            &ts1,
        )
        .unwrap();
        let rep_run2 = write_derived_classic_series_with_report_opts_and_timestamp(
            &vol,
            &src_stack,
            &temp.path().join("matched_run2"),
            1,
            &quant_mode,
            false,
            &ts2,
        )
        .unwrap();
        assert_eq!(rep_run1.files.len(), 2);
        assert_ne!(rep_run1.series_instance_uid, rep_run2.series_instance_uid);
        assert_derived_tags(&rep_run1.files, "20261201", "113512.100000", true);
        assert_derived_tags(&rep_run2.files, "20261201", "114000.200000", true);

        // Default clock path stamps one uniform valid timestamp across all slices.
        let rep_clock = write_derived_classic_series_with_report(
            &vol,
            &src_stack,
            &temp.path().join("matched_clock"),
            1,
            &quant_mode,
        )
        .unwrap();
        let first_clock = open_file(&rep_clock.files[0]).unwrap().into_inner();
        let clock_date = read_trimmed_str(&first_clock, tags::SERIES_DATE).unwrap();
        let clock_time = read_trimmed_str(&first_clock, tags::SERIES_TIME).unwrap();
        assert!(DerivedTimestamp::new(&clock_date, &clock_time).is_ok());
        assert_derived_tags(&rep_clock.files, &clock_date, &clock_time, true);

        // NIfTI-grid writer path.
        let rep_grid = write_nifti_grid_classic_series_aligned_opts_and_timestamp(
            &vol,
            &src_stack,
            &temp.path().join("nifti_grid_run"),
            1,
            &quant_mode,
            false,
            false,
            &ts1,
        )
        .unwrap();
        assert_eq!(rep_grid.files.len(), 2);
        assert_derived_tags(&rep_grid.files, "20261201", "113512.100000", true);

        // Cell-exact writer path.
        let exact_arr = Array3::from_shape_vec((4, 4, 2), vec![0.25_f32; 32]).unwrap();
        let exact_frames = vec![(s1.clone(), None), (s2.clone(), None)];
        let exact_files = write_cell_exact_classic_series_from_frames_and_timestamp(
            &exact_arr,
            &exact_frames,
            &temp.path().join("cell_exact_run"),
            1,
            &quant_mode,
            false,
            &ts1,
        )
        .unwrap();
        assert_eq!(exact_files.len(), 2);
        assert_derived_tags(&exact_files, "20261201", "113512.100000", true);

        // Burned-in QC report writer path.
        let report_mode = DerivedOutputMode::BurnedInReport {
            series_description: "QC Report".to_string(),
            image_type: "DERIVED\\SECONDARY\\OTHER\\QC".to_string(),
            derivation_description: "Derived QC test".to_string(),
        };
        let (report_path, _) = write_burned_in_classic_report_from_frame_and_timestamp(
            &[100_u16; 16],
            4,
            4,
            (&s1, None),
            &temp.path().join("qc_report_run"),
            1,
            &report_mode,
            false,
            &ts1,
        )
        .unwrap();
        assert_derived_tags(&[report_path], "20261201", "113512.100000", true);

        // 2. Conflicting TimezoneOffsetFromUTC (+1000 vs +1100) must fail before creating output_dir.
        let conflict_dir = temp.path().join("conflict");
        fs::create_dir_all(&conflict_dir).unwrap();
        let c1 = write_source_slice(
            &conflict_dir,
            "s1.dcm",
            2.0,
            1,
            "082001.000000",
            Some("+1000"),
        );
        let c2 = write_source_slice(
            &conflict_dir,
            "s2.dcm",
            4.0,
            2,
            "082002.000000",
            Some("+1100"),
        );
        let conflict_out_matched = temp.path().join("conflict_out_matched");
        let err = write_derived_classic_series(
            &vol,
            &[c1.clone(), c2.clone()],
            &conflict_out_matched,
            1,
            &quant_mode,
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("conflicting TimezoneOffsetFromUTC"),
            "unexpected error: {err}"
        );
        assert!(!conflict_out_matched.exists());

        let conflict_out_grid = temp.path().join("conflict_out_grid");
        let err =
            write_nifti_grid_classic_series(&vol, &[c1, c2], &conflict_out_grid, 1, &quant_mode)
                .unwrap_err();
        assert!(
            err.to_string()
                .contains("conflicting TimezoneOffsetFromUTC"),
            "unexpected error: {err}"
        );
        assert!(!conflict_out_grid.exists());

        // 3. Present vs absent TimezoneOffsetFromUTC (+1000 vs None) must fail before writing.
        let mixed_dir = temp.path().join("mixed_presence");
        fs::create_dir_all(&mixed_dir).unwrap();
        let m1 = write_source_slice(&mixed_dir, "s1.dcm", 2.0, 1, "082001.000000", Some("+1000"));
        let m2 = write_source_slice(&mixed_dir, "s2.dcm", 4.0, 2, "082002.000000", None);
        let mixed_out = temp.path().join("mixed_out");
        let err =
            write_derived_classic_series(&vol, &[m1, m2], &mixed_out, 1, &quant_mode).unwrap_err();
        assert!(
            err.to_string()
                .contains("conflicting TimezoneOffsetFromUTC"),
            "unexpected error: {err}"
        );
        assert!(!mixed_out.exists());

        // 4. Prohibited -0000, leading-space " +1000", multi-valued "+1000\\+1000", and malformed
        //    "UTC" must fail explicitly before creating output_dir.
        for (label, bad_tz) in [
            ("neg_zero", "-0000"),
            ("leading_space", " +1000"),
            ("multi_value", "+1000\\+1000"),
            ("utc_text", "UTC"),
        ] {
            let bad_dir = temp.path().join(format!("bad_tz_{label}"));
            fs::create_dir_all(&bad_dir).unwrap();
            let b1 = write_source_slice(&bad_dir, "s1.dcm", 2.0, 1, "082001.000000", Some(bad_tz));
            let b2 = write_source_slice(&bad_dir, "s2.dcm", 4.0, 2, "082002.000000", Some(bad_tz));
            let bad_out = temp.path().join(format!("bad_out_{label}"));
            let err =
                write_derived_classic_series(&vol, &[b1.clone(), b2], &bad_out, 1, &quant_mode)
                    .unwrap_err();
            assert!(
                err.to_string().contains("invalid TimezoneOffsetFromUTC"),
                "unexpected error for '{bad_tz}': {err}"
            );
            assert!(!bad_out.exists());

            let bad_report_out = temp.path().join(format!("bad_report_out_{label}"));
            let err = write_burned_in_classic_report(
                &[100_u16; 16],
                4,
                4,
                &b1,
                &bad_report_out,
                1,
                &report_mode,
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("invalid TimezoneOffsetFromUTC"),
                "unexpected report error for '{bad_tz}': {err}"
            );
            assert!(!bad_report_out.exists());
        }

        // 5. Blank present TimezoneOffsetFromUTC mixed with absent is normalized to absent across
        //    all derived slices, while blank mixed with +1000 is rejected as conflicting.
        let blank_dir = temp.path().join("blank_tz");
        fs::create_dir_all(&blank_dir).unwrap();
        let bl1 = write_source_slice(&blank_dir, "s1.dcm", 2.0, 1, "082001.000000", Some("  "));
        let bl2 = write_source_slice(&blank_dir, "s2.dcm", 4.0, 2, "082002.000000", None);
        let rep_blank = write_derived_classic_series_with_report_opts_and_timestamp(
            &vol,
            &[bl1.clone(), bl2],
            &temp.path().join("blank_out"),
            1,
            &quant_mode,
            false,
            &ts1,
        )
        .unwrap();
        for p in &rep_blank.files {
            let obj = open_file(p).unwrap().into_inner();
            assert!(
                obj.element(tags::TIMEZONE_OFFSET_FROM_UTC).is_err(),
                "blank TimezoneOffsetFromUTC must be normalized away in {}",
                p.display()
            );
        }
        let bl_pos = write_source_slice(
            &blank_dir,
            "s2_pos.dcm",
            4.0,
            2,
            "082002.000000",
            Some("+1000"),
        );
        let bl_conflict_out = temp.path().join("blank_conflict_out");
        let err =
            write_derived_classic_series(&vol, &[bl1, bl_pos], &bl_conflict_out, 1, &quant_mode)
                .unwrap_err();
        assert!(err
            .to_string()
            .contains("conflicting TimezoneOffsetFromUTC"));
        assert!(!bl_conflict_out.exists());

        // 6. Cropped NIfTI grid uses only matched slices [1, 2] (+1000) and ignores unused slice 0
        //    (+1100); an unmatched fallback plane uses slice 0 and stamps timestamps uniformly.
        let crop_dir = temp.path().join("crop_grid");
        fs::create_dir_all(&crop_dir).unwrap();
        let cs0 = write_source_slice(&crop_dir, "s0.dcm", 0.0, 1, "082000.000000", Some("+1100"));
        let cs1 = write_source_slice(&crop_dir, "s1.dcm", 2.0, 2, "082001.000000", Some("+1000"));
        let cs2 = write_source_slice(&crop_dir, "s2.dcm", 4.0, 3, "082002.000000", Some("+1000"));
        let rep_crop = write_nifti_grid_classic_series_aligned_opts_and_timestamp(
            &vol,
            &[cs0.clone(), cs1.clone(), cs2.clone()],
            &temp.path().join("crop_grid_out"),
            1,
            &quant_mode,
            false,
            false,
            &ts1,
        )
        .unwrap();
        assert_eq!(rep_crop.files.len(), 2);
        assert_derived_tags(&rep_crop.files, "20261201", "113512.100000", true);

        // Fallback plane at z=3.0 (unmatched) falls back to slice 0 (+1100), conflicting with
        // matched slice at z=2.0 (+1000) -> rejected before creating output_dir.
        let fallback_vol = NiftiVolume::from_array(
            Array3::from_shape_vec((4, 4, 2), vec![0.25_f32; 32]).unwrap(),
            [
                [-1.0, 0.0, 0.0, 0.0],
                [0.0, -1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, 2.0],
                [0.0, 0.0, 0.0, 1.0],
            ],
        )
        .unwrap();
        let fallback_conflict_out = temp.path().join("fallback_conflict_out");
        let err = write_nifti_grid_classic_series(
            &fallback_vol,
            &[cs0, cs1, cs2],
            &fallback_conflict_out,
            1,
            &quant_mode,
        )
        .unwrap_err();
        assert!(err
            .to_string()
            .contains("conflicting TimezoneOffsetFromUTC"));
        assert!(!fallback_conflict_out.exists());

        // Same fallback plane succeeds when slice 0 shares +1000 and stamps both matched and
        // unmatched slices uniformly.
        let rep_fallback = write_nifti_grid_classic_series_aligned_opts_and_timestamp(
            &fallback_vol,
            &[s1, s2],
            &temp.path().join("fallback_ok_out"),
            1,
            &quant_mode,
            false,
            false,
            &ts1,
        )
        .unwrap();
        assert_eq!(rep_fallback.files.len(), 2);
        assert_derived_tags(&rep_fallback.files, "20261201", "113512.100000", false);

        // 7. Enhanced MR (allow_enhanced_mr = true) through slice-matched and burned-in report paths.
        let enh_path = temp.path().join("source_enh.dcm");
        let enh_study = new_uid();
        let enh_series = new_uid();
        let enh_for = new_uid();
        let enh_sop = new_uid();
        write_synthetic_enhanced_mr_file(
            &enh_path,
            &enh_study,
            &enh_series,
            &enh_for,
            &enh_sop,
            &[0.0, 2.0],
            Some(&["1", "1"]),
            None,
        );
        let mut enh_obj = open_file(&enh_path).unwrap().into_inner();
        put_str(
            &mut enh_obj,
            tags::INSTANCE_CREATOR_UID,
            VR::UI,
            "1.3.46.670589.11.0.0.51.4.57.1",
        );
        put_str(&mut enh_obj, tags::STUDY_DATE, VR::DA, "20261124");
        put_str(&mut enh_obj, tags::STUDY_TIME, VR::TM, "081500.000000");
        put_str(&mut enh_obj, tags::SERIES_DATE, VR::DA, "20261124");
        put_str(&mut enh_obj, tags::SERIES_TIME, VR::TM, "082005.000000");
        put_str(
            &mut enh_obj,
            tags::TIMEZONE_OFFSET_FROM_UTC,
            VR::SH,
            "+1000",
        );
        enh_obj
            .with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(ENHANCED_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid(&enh_sop),
            )
            .unwrap()
            .write_to_file(&enh_path)
            .unwrap();

        let enh_vol = NiftiVolume::from_array(
            Array3::from_shape_vec((2, 2, 2), vec![0.25_f32; 8]).unwrap(),
            [
                [-1.0, 0.0, 0.0, 0.0],
                [0.0, -1.0, 0.0, 0.0],
                [0.0, 0.0, 2.0, 0.0],
                [0.0, 0.0, 0.0, 1.0],
            ],
        )
        .unwrap();
        let rep_enh = write_derived_classic_series_with_report_opts_and_timestamp(
            &enh_vol,
            std::slice::from_ref(&enh_path),
            &temp.path().join("enh_matched_out"),
            1,
            &quant_mode,
            true,
            &ts1,
        )
        .unwrap();
        assert_eq!(rep_enh.files.len(), 2);
        let (enh_report_path, _) = write_burned_in_classic_report_with_uid_and_timestamp(
            &[100_u16; 16],
            4,
            4,
            &enh_path,
            &temp.path().join("enh_report_out"),
            2,
            &report_mode,
            true,
            &ts1,
        )
        .unwrap();
        for p in rep_enh
            .files
            .iter()
            .chain(std::iter::once(&enh_report_path))
        {
            let obj = open_file(p).unwrap().into_inner();
            assert!(obj.element(tags::INSTANCE_CREATOR_UID).is_err());
            assert_eq!(
                read_trimmed_str(&obj, tags::SERIES_DATE).as_deref(),
                Some("20261201")
            );
            assert_eq!(
                read_trimmed_str(&obj, tags::SERIES_TIME).as_deref(),
                Some("113512.100000")
            );
            assert_eq!(
                read_trimmed_str(&obj, tags::CONTENT_DATE).as_deref(),
                Some("20261201")
            );
            assert_eq!(
                read_trimmed_str(&obj, tags::CONTENT_TIME).as_deref(),
                Some("113512.100000")
            );
            assert_eq!(
                read_trimmed_str(&obj, tags::INSTANCE_CREATION_DATE).as_deref(),
                Some("20261201")
            );
            assert_eq!(
                read_trimmed_str(&obj, tags::INSTANCE_CREATION_TIME).as_deref(),
                Some("113512.100000")
            );
            assert_eq!(
                read_trimmed_str(&obj, tags::STUDY_DATE).as_deref(),
                Some("20261124")
            );
            assert_eq!(
                read_trimmed_str(&obj, tags::TIMEZONE_OFFSET_FROM_UTC).as_deref(),
                Some("+1000")
            );
        }
        // 8. Explicit-VR file roundtrip with TimezoneOffsetFromUTC encoded as VR::UN:
        //    valid padded b"+1000 " must be accepted and normalized to VR::SH "+1000", while
        //    multi-valued UN b"+1000\\+1000" must be rejected before creating output_dir.
        let un_dir = temp.path().join("un_tz");
        fs::create_dir_all(&un_dir).unwrap();
        let make_un_tz_slice = |name: &str, z: f64, inst: usize, raw_tz: &[u8]| -> PathBuf {
            let p = write_source_slice(&un_dir, name, z, inst, "082001.000000", None);
            let mut obj = open_file(&p).unwrap().into_inner();
            let sop = read_trimmed_str(&obj, tags::SOP_INSTANCE_UID).unwrap();
            obj.put_element(DataElement::new(
                tags::TIMEZONE_OFFSET_FROM_UTC,
                VR::UN,
                PrimitiveValue::from(raw_tz.to_vec()),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid(&sop),
            )
            .unwrap()
            .write_to_file(&p)
            .unwrap();
            p
        };
        let un_s1 = make_un_tz_slice("un1.dcm", 2.0, 1, b"+1000 ");
        let un_s2 = make_un_tz_slice("un2.dcm", 4.0, 2, b"+1000 ");
        let rep_un = write_derived_classic_series_with_report_opts_and_timestamp(
            &vol,
            &[un_s1, un_s2],
            &temp.path().join("un_tz_ok_out"),
            1,
            &quant_mode,
            false,
            &ts1,
        )
        .unwrap();
        assert_eq!(rep_un.files.len(), 2);
        for p in &rep_un.files {
            let obj = open_file(p).unwrap().into_inner();
            let tz_elem = obj.element(tags::TIMEZONE_OFFSET_FROM_UTC).unwrap();
            assert_eq!(tz_elem.vr(), VR::SH);
            assert_eq!(
                read_trimmed_str(&obj, tags::TIMEZONE_OFFSET_FROM_UTC).as_deref(),
                Some("+1000")
            );
        }
        let un_multi1 = make_un_tz_slice("un_m1.dcm", 2.0, 1, b"+1000\\+1000");
        let un_multi2 = make_un_tz_slice("un_m2.dcm", 4.0, 2, b"+1000\\+1000");
        let un_multi_out = temp.path().join("un_tz_multi_out");
        let err = write_derived_classic_series(
            &vol,
            &[un_multi1, un_multi2],
            &un_multi_out,
            1,
            &quant_mode,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("invalid TimezoneOffsetFromUTC"),
            "unexpected multi-value UN error: {err}"
        );
        assert!(!un_multi_out.exists());
    }

    #[test]
    fn series_identity_summary_reports_uids_numbers_and_relocated_philips_private_tags() {
        use crate::philips::{
            PHILIPS_IMAGING_ACQUISITION_NUMBER, PHILIPS_IMAGING_NUMBER_OF_ECHOES,
            PHILIPS_IMAGING_RECONSTRUCTION_NUMBER, PHILIPS_PART_RECONSTRUCTION_NUMBER,
            PHILIPS_PART_SLICE_GROUP,
        };

        let temp = tempfile::tempdir().unwrap();
        let implicit_path = temp.path().join("implicit_philips.dcm");
        let sop_uid = new_uid();

        let mut reference = InMemDicomObject::new_empty();
        put_str(
            &mut reference,
            tags::SOP_CLASS_UID,
            VR::UI,
            CLASSIC_MR_IMAGE_STORAGE,
        );
        put_str(&mut reference, tags::SOP_INSTANCE_UID, VR::UI, &sop_uid);
        put_str(
            &mut reference,
            tags::SERIES_INSTANCE_UID,
            VR::UI,
            "2.25.111",
        );
        put_str(&mut reference, tags::SERIES_NUMBER, VR::IS, "606");
        put_str(&mut reference, tags::ACQUISITION_NUMBER, VR::IS, "6");

        let imaging_block = 0x11_u8;
        put_str(
            &mut reference,
            Tag(PHILIPS_IMAGING_GROUP, u16::from(imaging_block)),
            VR::LO,
            PHILIPS_IMAGING_DD_001,
        );
        put_str(
            &mut reference,
            private_tag(
                PHILIPS_IMAGING_GROUP,
                imaging_block,
                PHILIPS_IMAGING_RECONSTRUCTION_NUMBER,
            ),
            VR::IS,
            "6",
        );
        put_str(
            &mut reference,
            private_tag(
                PHILIPS_IMAGING_GROUP,
                imaging_block,
                PHILIPS_IMAGING_ACQUISITION_NUMBER,
            ),
            VR::IS,
            "6",
        );
        // SL = 54 (0x36 = ASCII '6') would mis-decode as "6" if treated as ASCII under Implicit VR.
        reference.put_element(DataElement::new(
            private_tag(
                PHILIPS_IMAGING_GROUP,
                imaging_block,
                PHILIPS_IMAGING_NUMBER_OF_ECHOES,
            ),
            VR::SL,
            PrimitiveValue::from(54_i32),
        ));

        // Uppercase legacy PHILIPS MR/PART creator in a non-default slot (IS per DCMTK).
        let part_block = 0x12_u8;
        put_str(
            &mut reference,
            Tag(PHILIPS_PART_SLICE_GROUP, u16::from(part_block)),
            VR::LO,
            "PHILIPS MR/PART",
        );
        put_str(
            &mut reference,
            private_tag(
                PHILIPS_PART_SLICE_GROUP,
                part_block,
                PHILIPS_PART_RECONSTRUCTION_NUMBER,
            ),
            VR::IS,
            "6",
        );

        reference
            .with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::IMPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid(&sop_uid),
            )
            .unwrap()
            .write_to_file(&implicit_path)
            .unwrap();

        let reloaded = open_file(&implicit_path).unwrap().into_inner();
        let ts = DerivedTimestamp::new("20261201", "113512.000000").unwrap();
        let summary = format_series_identity_summary(&reloaded, "2.25.222", &ts, "source:+1000");
        assert!(summary.contains("source_series_uid=2.25.111"), "{summary}");
        assert!(summary.contains("derived_series_uid=2.25.222"), "{summary}");
        assert!(summary.contains("series_number=606"), "{summary}");
        assert!(summary.contains("acquisition_number=6"), "{summary}");
        assert!(
            summary.contains("derived_datetime=20261201T113512.000000"),
            "{summary}"
        );
        assert!(summary.contains("tz_basis=source:+1000"), "{summary}");
        assert!(
            summary.contains("Philips Imaging DD 001(2001,111D)=6"),
            "{summary}"
        );
        assert!(
            summary.contains("Philips Imaging DD 001(2001,117B)=6"),
            "{summary}"
        );
        assert!(
            summary.contains("Philips Imaging DD 001(2001,1114)=54"),
            "{summary}"
        );
        assert!(
            summary.contains("PHILIPS MR/PART(0021,1200)=6"),
            "{summary}"
        );
        assert!(
            !summary.contains('\n') && !summary.contains('\r'),
            "series identity summary must stay strictly one line: {summary:?}"
        );
    }

    #[test]
    fn derived_4d_dwi_stamps_uniform_timestamp_strips_instance_creator_uid_and_rejects_bad_timezone(
    ) {
        use ndarray::Array4;

        let dir = tempfile::tempdir().unwrap();
        let study_uid = new_uid();
        let for_uid = new_uid();
        let affine_ras = [
            [-1.0, 0.0, 0.0, 0.0],
            [0.0, -1.0, 0.0, 0.0],
            [0.0, 0.0, 2.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        let write_dwi = |path: &Path,
                         series_uid: &str,
                         sop_uid: &str,
                         inst: usize,
                         z_idx: usize,
                         bval: f64,
                         grad: [f64; 3],
                         dir_override: Option<&str>,
                         tz: Option<&str>| {
            let mut obj = InMemDicomObject::new_empty();
            put_str(
                &mut obj,
                tags::SOP_CLASS_UID,
                VR::UI,
                CLASSIC_MR_IMAGE_STORAGE,
            );
            put_str(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, sop_uid);
            put_str(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, series_uid);
            put_str(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, &study_uid);
            put_str(&mut obj, tags::FRAME_OF_REFERENCE_UID, VR::UI, &for_uid);
            put_str(
                &mut obj,
                tags::INSTANCE_CREATOR_UID,
                VR::UI,
                "1.3.46.670589.11.0.0.51.4.57.1",
            );
            put_str(&mut obj, tags::MODALITY, VR::CS, "MR");
            put_str(&mut obj, tags::SERIES_NUMBER, VR::IS, "701");
            put_str(&mut obj, tags::ACQUISITION_NUMBER, VR::IS, "7");
            put_str(&mut obj, tags::STUDY_DATE, VR::DA, "20261124");
            put_str(&mut obj, tags::STUDY_TIME, VR::TM, "081500.000000");
            put_str(&mut obj, tags::ACQUISITION_DATE, VR::DA, "20261124");
            put_str(&mut obj, tags::ACQUISITION_TIME, VR::TM, "082500.000000");
            put_str(&mut obj, tags::SERIES_DATE, VR::DA, "20261124");
            put_str(&mut obj, tags::SERIES_TIME, VR::TM, "082505.000000");
            if let Some(tz_val) = tz {
                put_str(&mut obj, tags::TIMEZONE_OFFSET_FROM_UTC, VR::SH, tz_val);
            }
            put_str(
                &mut obj,
                tags::IMAGE_TYPE,
                VR::CS,
                "ORIGINAL\\PRIMARY\\M_SE",
            );
            put_str(&mut obj, tags::ECHO_TIME, VR::DS, "75");
            put_u16(&mut obj, tags::ROWS, 4);
            put_u16(&mut obj, tags::COLUMNS, 4);
            put_u16(&mut obj, tags::BITS_ALLOCATED, 16);
            put_u16(&mut obj, tags::BITS_STORED, 16);
            put_u16(&mut obj, tags::HIGH_BIT, 15);
            put_u16(&mut obj, tags::PIXEL_REPRESENTATION, 0);
            put_u16(&mut obj, tags::SAMPLES_PER_PIXEL, 1);
            put_str(
                &mut obj,
                tags::PHOTOMETRIC_INTERPRETATION,
                VR::CS,
                "MONOCHROME2",
            );
            put_str(&mut obj, tags::PIXEL_SPACING, VR::DS, "1\\1");
            put_str(&mut obj, tags::SLICE_THICKNESS, VR::DS, "2");
            put_str(
                &mut obj,
                tags::IMAGE_ORIENTATION_PATIENT,
                VR::DS,
                "1\\0\\0\\0\\1\\0",
            );
            put_str(
                &mut obj,
                tags::IMAGE_POSITION_PATIENT,
                VR::DS,
                format!("0\\0\\{}", (z_idx as f64) * 2.0),
            );
            put_str(&mut obj, tags::INSTANCE_NUMBER, VR::IS, inst.to_string());
            obj.put_element(DataElement::new(
                tags::DIFFUSION_B_VALUE,
                VR::FD,
                PrimitiveValue::from(bval),
            ));
            let dir_code = dir_override.unwrap_or(if bval > 0.0 { "DIRECTIONAL" } else { "NONE" });
            put_str(&mut obj, tags::DIFFUSION_DIRECTIONALITY, VR::CS, dir_code);
            if dir_code == "DIRECTIONAL" {
                obj.put_element(DataElement::new(
                    tags::DIFFUSION_GRADIENT_ORIENTATION,
                    VR::FD,
                    PrimitiveValue::F64(grad.to_vec().into()),
                ));
            }
            let pix: Vec<u16> = (0..16)
                .map(|i| (400 + i * 20 + z_idx * 40 + usize::from(bval > 0.0) * 100) as u16)
                .collect();
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(pix.into()),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid(sop_uid),
            )
            .unwrap()
            .write_to_file(path)
            .unwrap();
        };

        let mode = DerivedOutputMode::IntensityImage {
            series_description: "Denoised DWI".to_string(),
            image_type: "DERIVED\\PRIMARY\\DIFFUSION\\NONE".to_string(),
            derivation_description: "4D DWI timestamp test".to_string(),
        };
        let specs = [(0.0, [0.0, 0.0, 0.0]), (1000.0, [1.0, 0.0, 0.0])];
        let bvals = [0.0, 1000.0];
        let bvecs = [[0.0, 0.0, 0.0], [-1.0, 0.0, 0.0]];
        let vol4 = NiftiVolume4d::from_array(
            Array4::from_shape_fn((4, 4, 2, 2), |(c, r, k, t)| {
                (400 + (r * 4 + c) * 20 + k * 40 + t * 100) as f32
            }),
            affine_ras,
        )
        .unwrap();

        let ser_ok = new_uid();
        let mut ok_paths = Vec::new();
        for (v, &(bval, grad)) in specs.iter().enumerate() {
            for k in 0..2 {
                let p = dir.path().join(format!("dwi_ok_v{v}_k{k}.dcm"));
                write_dwi(
                    &p,
                    &ser_ok,
                    &format!("{ser_ok}.{v}.{k}"),
                    v * 2 + k + 1,
                    k,
                    bval,
                    grad,
                    None,
                    Some("+1000"),
                );
                ok_paths.push(p);
            }
        }
        // Include an ISOTROPIC trace volume with a conflicting timezone (+1100); because it is
        // filtered out and never cloned, writing the retained +1000 volumes must succeed.
        for k in 0..2 {
            let p = dir.path().join(format!("dwi_ok_iso_k{k}.dcm"));
            write_dwi(
                &p,
                &ser_ok,
                &format!("{ser_ok}.iso.{k}"),
                10 + k + 1,
                k,
                1000.0,
                [0.0, 0.0, 0.0],
                Some("ISOTROPIC"),
                Some("+1100"),
            );
            ok_paths.push(p);
        }
        let ts = DerivedTimestamp::new("20261201", "113512.100000").unwrap();
        let rep = write_derived_4d_dwi_classic_series_with_report_and_timestamp(
            &vol4,
            &ok_paths,
            &DwiVolumeMatchSpec {
                input_4d: &vol4,
                bvals: &bvals,
                bvecs: Some(&bvecs),
            },
            &dir.path().join("dwi_ok_out"),
            1,
            &mode,
            false,
            &ts,
        )
        .unwrap();
        assert_eq!(rep.files.len(), 4);
        for p in &rep.files {
            let obj = open_file(p).unwrap().into_inner();
            assert!(obj.element(tags::INSTANCE_CREATOR_UID).is_err());
            assert_eq!(
                read_trimmed_str(&obj, tags::SERIES_DATE).as_deref(),
                Some("20261201")
            );
            assert_eq!(
                read_trimmed_str(&obj, tags::SERIES_TIME).as_deref(),
                Some("113512.100000")
            );
            assert_eq!(
                read_trimmed_str(&obj, tags::INSTANCE_CREATION_DATE).as_deref(),
                Some("20261201")
            );
            assert_eq!(
                read_trimmed_str(&obj, tags::INSTANCE_CREATION_TIME).as_deref(),
                Some("113512.100000")
            );
            assert_eq!(
                read_trimmed_str(&obj, tags::TIMEZONE_OFFSET_FROM_UTC).as_deref(),
                Some("+1000")
            );
        }

        // Conflicting timezone across 4D volumes must be rejected before creating output_dir.
        let ser_bad = new_uid();
        let mut bad_paths = Vec::new();
        for (v, &(bval, grad)) in specs.iter().enumerate() {
            let tz = if v == 0 { Some("+1000") } else { Some("+1100") };
            for k in 0..2 {
                let p = dir.path().join(format!("dwi_bad_v{v}_k{k}.dcm"));
                write_dwi(
                    &p,
                    &ser_bad,
                    &format!("{ser_bad}.{v}.{k}"),
                    v * 2 + k + 1,
                    k,
                    bval,
                    grad,
                    None,
                    tz,
                );
                bad_paths.push(p);
            }
        }
        let bad_out = dir.path().join("dwi_bad_out");
        let err = write_derived_4d_dwi_classic_series_with_report(
            &vol4,
            &bad_paths,
            &DwiVolumeMatchSpec {
                input_4d: &vol4,
                bvals: &bvals,
                bvecs: Some(&bvecs),
            },
            &bad_out,
            1,
            &mode,
            false,
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("conflicting TimezoneOffsetFromUTC"),
            "unexpected 4D DWI error: {err}"
        );
        assert!(!bad_out.exists());
    }

    #[test]
    fn stamps_protocol_name_from_series_description_with_58_char_limit() {
        let dir = tempfile::tempdir().unwrap();
        let dcm_path = dir.path().join("S01_IM_0001.dcm");
        let long_desc = "Neurodesk SynthSeg 2.0 Brain Parcellation Label Map Extended Name";
        let mut obj = InMemDicomObject::new_empty();
        put_str(
            &mut obj,
            tags::SOP_CLASS_UID,
            VR::UI,
            CLASSIC_MR_IMAGE_STORAGE,
        );
        put_str(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, "2.25.5001");
        put_str(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, "2.25.5000");
        put_str(&mut obj, tags::SERIES_DESCRIPTION, VR::LO, long_desc);
        put_str(&mut obj, tags::PROTOCOL_NAME, VR::LO, "OLD_SOURCE_PROTO");
        obj.with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                .media_storage_sop_instance_uid("2.25.5001"),
        )
        .unwrap()
        .write_to_file(&dcm_path)
        .unwrap();

        let count = stamp_protocol_name_on_files(std::slice::from_ref(&dcm_path)).unwrap();
        assert_eq!(count, 1);

        let reloaded = open_dicom_file(&dcm_path).unwrap();
        let stamped = read_trimmed_str(&reloaded, tags::PROTOCOL_NAME).unwrap();
        assert!(stamped.chars().count() <= PRIDE_IMPORT_PROTOCOL_MAX_CHARS);
        assert_eq!(
            stamped,
            long_desc
                .chars()
                .take(PRIDE_IMPORT_PROTOCOL_MAX_CHARS)
                .collect::<String>()
                .trim_end()
        );
        assert_eq!(
            read_trimmed_str(&reloaded, tags::SERIES_DESCRIPTION).as_deref(),
            Some(long_desc)
        );
        assert!(!dir.path().join("S01_IM_0001.dcm.tmp").exists());

        // Missing SeriesDescription must fail closed rather than silently skipping.
        let missing_desc_path = dir.path().join("S02_IM_0001.dcm");
        let mut obj2 = InMemDicomObject::new_empty();
        put_str(
            &mut obj2,
            tags::SOP_CLASS_UID,
            VR::UI,
            CLASSIC_MR_IMAGE_STORAGE,
        );
        put_str(&mut obj2, tags::SOP_INSTANCE_UID, VR::UI, "2.25.5002");
        put_str(&mut obj2, tags::SERIES_INSTANCE_UID, VR::UI, "2.25.5000");
        obj2.with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                .media_storage_sop_instance_uid("2.25.5002"),
        )
        .unwrap()
        .write_to_file(&missing_desc_path)
        .unwrap();
        assert!(matches!(
            stamp_protocol_name_on_files(std::slice::from_ref(&missing_desc_path)),
            Err(DicomError::InvalidAttribute {
                attribute: "SeriesDescription",
                ..
            })
        ));

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let link_file = dir.path().join("link.dcm");
            symlink(&dcm_path, &link_file).unwrap();
            assert!(stamp_protocol_name_on_files(&[link_file]).is_err());

            let link_dir = dir.path().join("link_dir");
            symlink(dir.path(), &link_dir).unwrap();
            assert!(stamp_protocol_name_on_files(&[link_dir.join("S01_IM_0001.dcm")]).is_err());
        }
    }

    #[test]
    fn write_derived_3d_from_4d_multiframe_deduplicates_strips_per_frame_tags_and_supports_single_slice(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let study_uid = "2.25.9100";

        // Build a 4D multi-TI stack with nz = 1 (single-slice 2D+t like cartilage-t1rho/cest/pc-flow), nt = 4.
        let mut single_slice_paths = Vec::new();
        for t in 0..4usize {
            let p = write_philips_source_slice(
                dir.path(),
                &format!("single_t{t}.dcm"),
                &format!("2.25.88100.{t}"),
                10.0,
                1.0,
            );
            let mut obj = open_dicom_file(&p).unwrap().into_inner();
            put_str(
                &mut obj,
                tags::INVERSION_TIME,
                VR::DS,
                format!("{}", 100 * (t + 1)),
            );
            put_str(&mut obj, tags::TRIGGER_TIME, VR::DS, format!("{}", 50 * t));
            put_str(
                &mut obj,
                tags::TEMPORAL_POSITION_IDENTIFIER,
                VR::IS,
                (t + 1).to_string(),
            );
            put_str(&mut obj, tags::NUMBER_OF_TEMPORAL_POSITIONS, VR::IS, "4");
            put_str(
                &mut obj,
                tags::ACQUISITION_NUMBER,
                VR::IS,
                (t + 1).to_string(),
            );
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid(format!("2.25.88100.{t}")),
            )
            .unwrap()
            .write_to_file(&p)
            .unwrap();
            single_slice_paths.push(p);
        }

        // Strict 3D validator must reject duplicate slice positions; 4D multiframe validator accepts (1, 4).
        assert!(validate_reference_stack(&single_slice_paths, true).is_err());
        assert_eq!(
            validate_reference_4d_multiframe_stack(&single_slice_paths, true).unwrap(),
            (1, 4)
        );

        // LPS-to-RAS affine for 2x2x1 volume at LPS (0, 0, 10) with 1mm spacing.
        let affine_ras = [
            [-1.0, 0.0, 0.0, 0.0],
            [0.0, -1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 10.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        let mut arr = ndarray::Array3::<f32>::zeros((2, 2, 1));
        for x in 0..2 {
            for y in 0..2 {
                arr[[x, y, 0]] = 800.0 + (x * 10 + y) as f32;
            }
        }
        let vol = NiftiVolume::from_array(arr, affine_ras).unwrap();
        let mode = DerivedOutputMode::QuantitativeMap {
            series_description: "T1 Map (ms)".to_string(),
            image_type: "DERIVED\\PRIMARY\\T1 MAP".to_string(),
            derivation_description: "MOLLI T1 map".to_string(),
            rescale_type: "MS".to_string(),
            lut_label: "T1_MS".to_string(),
            lut_explanation: "T1 Map (ms)".to_string(),
            ucum_code: "ms".to_string(),
            ucum_meaning: "millisecond".to_string(),
            fixed_rescale: None,
            window: None,
        };
        let out_dir = dir.path().join("derived-single");
        let rep = write_derived_3d_from_4d_multiframe_classic_series_with_report(
            &vol,
            &single_slice_paths,
            &out_dir,
            1,
            &mode,
            true,
        )
        .unwrap();
        assert_eq!(rep.files.len(), 1);
        validate_derived_classic_mr_files_for_mode(&rep.files, study_uid, &mode).unwrap();
        let dcm = open_dicom_file(&rep.files[0]).unwrap();
        assert!(dcm.element(tags::INVERSION_TIME).is_err());
        assert!(dcm.element(tags::TRIGGER_TIME).is_err());
        assert!(dcm.element(tags::TEMPORAL_POSITION_IDENTIFIER).is_err());
        assert!(dcm.element(tags::NUMBER_OF_TEMPORAL_POSITIONS).is_err());
        assert!(dcm.element(tags::ACQUISITION_NUMBER).is_err());

        // Incomplete multi-frame stack (plane 0 has 3 frames, plane 1 has 2 frames) must fail closed.
        let bad_dir = dir.path().join("incomplete");
        fs::create_dir_all(&bad_dir).unwrap();
        let mut bad_paths = Vec::new();
        for (idx, z) in [0.0, 0.0, 0.0, 2.0, 2.0].iter().enumerate() {
            bad_paths.push(write_philips_source_slice(
                &bad_dir,
                &format!("incomplete_{idx}.dcm"),
                &format!("2.25.88200.{idx}"),
                *z,
                1.0,
            ));
        }
        let err = validate_reference_4d_multiframe_stack(&bad_paths, true).unwrap_err();
        assert!(
            err.to_string().contains("incomplete 4D multi-frame"),
            "expected incomplete 4D multi-frame error, got: {err}"
        );
    }
}
