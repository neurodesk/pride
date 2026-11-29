//! Classic and Enhanced MR DICOM catalog, non-image filtering, and series grouping.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use dicom::core::Tag;
use dicom::dictionary_std::tags;
use dicom::object::{DefaultDicomObject, FileMetaTable, InMemDicomObject};
use serde::{Deserialize, Serialize};

use crate::philips::{
    decode_private_f64, find_private_creator_block, open_dicom_file, private_tag,
    validate_part10_mr_wire, PhilipsIntensityScaling, PHILIPS_IMAGING_DD_001,
    PHILIPS_IMAGING_DIFFUSION_B_FACTOR, PHILIPS_IMAGING_GROUP, PHILIPS_MR_DIFFUSION_DIR_AP,
    PHILIPS_MR_DIFFUSION_DIR_FH, PHILIPS_MR_DIFFUSION_DIR_RL, PHILIPS_MR_GROUP,
    PHILIPS_MR_IMAGING_DD_001,
};
use crate::writer::{read_raw_part10_meta, validate_mr_pixel_data};
use crate::{DicomError, Result, CLASSIC_MR_IMAGE_STORAGE, ENHANCED_MR_IMAGE_STORAGE};

/// Storage representation of an ingested MR frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MrStorageKind {
    /// Classic single-frame MR Image Storage (`1.2.840.10008.5.1.4.1.1.4`).
    ClassicMr,
    /// Enhanced multi-frame MR Image Storage (`1.2.840.10008.5.1.4.1.1.4.1`).
    EnhancedMr,
}

/// Normalized metadata for one 2D MR image frame (either one Classic file or one Enhanced frame).
#[derive(Debug, Clone, Serialize)]
pub struct FrameRecord {
    /// Source DICOM file path on disk.
    pub path: PathBuf,
    /// 0-based frame index (`0` for Classic MR, `0..NumberOfFrames` for Enhanced MR).
    pub frame_index: usize,
    /// Classic vs Enhanced storage class.
    pub storage_kind: MrStorageKind,
    /// `SOPClassUID`.
    pub sop_class_uid: String,
    /// `SOPInstanceUID`.
    pub sop_instance_uid: String,
    /// `StudyInstanceUID`.
    pub study_instance_uid: String,
    /// `SeriesInstanceUID`.
    pub series_instance_uid: String,
    /// `FrameOfReferenceUID` when present.
    pub frame_of_reference_uid: Option<String>,
    /// `SeriesNumber` when present.
    pub series_number: Option<i64>,
    /// `SeriesDescription` when present.
    pub series_description: Option<String>,
    /// `ProtocolName` when present.
    pub protocol_name: Option<String>,
    /// `ImageType` string.
    pub image_type: Option<String>,
    /// Image-level anatomical laterality (`ImageLaterality (0020,0062)` or Enhanced
    /// `FrameLaterality (0020,9072)`) when present.
    pub image_laterality: Option<String>,
    /// Series-level anatomical laterality (`Laterality (0020,0060)`) when present, preserved
    /// separately from `image_laterality` so intra-frame contradictions are never hidden.
    pub series_laterality: Option<String>,
    /// Rows and columns of the frame.
    pub rows: Option<usize>,
    pub columns: Option<usize>,
    /// Physical LPS position (`ImagePositionPatient`).
    pub position_lps: Option<[f64; 3]>,
    /// Direction cosines (`ImageOrientationPatient`).
    pub orientation_lps: Option<[f64; 6]>,
    /// `[row_spacing_mm, col_spacing_mm]`.
    pub pixel_spacing_mm: Option<[f64; 2]>,
    /// `SliceThickness` (mm).
    pub slice_thickness_mm: Option<f64>,
    /// Effective or classic `EchoTime` (ms).
    pub echo_time_ms: Option<f64>,
    /// `EchoNumbers (0018,0086)` when present (1-based echo discriminator for multi-echo DESS).
    pub echo_number: Option<i64>,
    /// `RepetitionTime` (ms).
    pub repetition_time_ms: Option<f64>,
    /// `FlipAngle` (degrees).
    pub flip_angle_deg: Option<f64>,
    /// Trigger delay / `TriggerTime` (ms) — candidate carrier for spin-lock / preparation timing.
    pub trigger_time_ms: Option<f64>,
    /// `InversionTime` / `InversionTimes[0]` (ms) — candidate carrier for preparation timing.
    pub inversion_time_ms: Option<f64>,
    /// Temporal index (`TemporalPositionIdentifier` or Enhanced `TemporalPositionIndex`).
    pub temporal_position: Option<i64>,
    /// `AcquisitionNumber (0020,0012)` when present.
    pub acquisition_number: Option<i64>,
    /// Spatial in-stack slice index (`InStackPositionNumber`), kept separate from temporal index.
    pub in_stack_position_number: Option<i64>,
    /// Diffusion b-value in `s/mm^2` (`DiffusionBValue (0018,9087)` or Philips `(2001,xx03)`).
    pub diffusion_b_value: Option<f64>,
    /// Diffusion gradient orientation unit vector (`DiffusionGradientOrientation (0018,9089)` or
    /// Philips `(2005,xxB0..xxB2)`).
    pub diffusion_gradient_orientation: Option<[f64; 3]>,
    /// Per-frame public and Philips private intensity scaling.
    pub intensity_scaling: PhilipsIntensityScaling,
}

/// All MR frames discovered under an exported `DICOM_<id>` directory, grouped by `SeriesInstanceUID`.
#[derive(Debug, Clone, Serialize)]
pub struct DicomCatalog {
    /// Root directory that was scanned.
    pub root: PathBuf,
    /// Valid DICOM objects that are intentionally skipped non-MR classes (`DICOMDIR`, spectroscopy, etc.).
    pub skipped_non_mr_files: usize,
    /// Files that could not be opened or parsed as valid DICOM (distinct from intentional skips).
    pub unreadable_files: Vec<PathBuf>,
    /// MR DICOM files missing required attributes (`PixelData`, `SeriesInstanceUID`,
    /// `SOPInstanceUID`, Enhanced functional groups) or containing invalid scaling metadata.
    pub malformed_mr_files: Vec<(PathBuf, String)>,
    /// MR frames grouped by `SeriesInstanceUID`.
    pub series: BTreeMap<String, Vec<FrameRecord>>,
}

enum ExtractedFile {
    MrFrames(Vec<FrameRecord>),
    NonMr,
    Malformed(String),
}

impl DicomCatalog {
    /// Recursively scan `root` (refusing symlinks), separate readable non-MR DICOM objects from
    /// unreadable or malformed MR files, and normalize both Classic and Enhanced MR instances into
    /// [`FrameRecord`] entries.
    ///
    /// # Errors
    /// Returns [`DicomError::SymlinkRefused`] or [`DicomError::Io`].
    pub fn scan(root: &Path) -> Result<Self> {
        // Refuse a symlink supplied as the scan root itself (`Path::components` strips trailing
        // separators and `.` segments cross-platform so `symlink_metadata` inspects the symlink
        // rather than following it).
        let check_root: PathBuf = root.components().collect();
        let root_meta = fs::symlink_metadata(&check_root).map_err(|source| DicomError::Io {
            action: "inspecting DICOM root directory",
            path: root.to_path_buf(),
            source,
        })?;
        if root_meta.file_type().is_symlink() {
            return Err(DicomError::SymlinkRefused {
                path: root.to_path_buf(),
            });
        }

        let mut skipped_non_mr_files = 0usize;
        let mut unreadable_files = Vec::new();
        let mut malformed_mr_files = Vec::new();
        let mut series: BTreeMap<String, Vec<FrameRecord>> = BTreeMap::new();
        // Track SOPInstanceUID occurrence counts across ALL readable DICOM files so duplicate
        // SOPInstanceUIDs across multiple files are caught before counting frames, while multiple
        // frames inside a single Enhanced MR file share one file count (= 1) and are preserved.
        let mut sop_file_counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut extracted_mr_files: Vec<(PathBuf, String, Vec<FrameRecord>)> = Vec::new();
        let mut pending = vec![root.to_path_buf()];

        while let Some(dir) = pending.pop() {
            let mut entries = fs::read_dir(&dir)
                .map_err(|source| DicomError::Io {
                    action: "reading DICOM directory",
                    path: dir.clone(),
                    source,
                })?
                .collect::<std::io::Result<Vec<_>>>()
                .map_err(|source| DicomError::Io {
                    action: "listing DICOM directory",
                    path: dir.clone(),
                    source,
                })?;
            entries.sort_by_key(|entry| entry.path());

            for entry in entries {
                let path = entry.path();
                let file_type = entry.file_type().map_err(|source| DicomError::Io {
                    action: "inspecting DICOM entry",
                    path: path.clone(),
                    source,
                })?;
                if file_type.is_symlink() {
                    return Err(DicomError::SymlinkRefused { path });
                }
                if file_type.is_dir() {
                    pending.push(path);
                } else if file_type.is_file() {
                    let raw_meta = match read_raw_part10_meta(&path) {
                        Ok(meta) => meta,
                        Err(_) => {
                            unreadable_files.push(path);
                            continue;
                        }
                    };
                    match open_dicom_file(&path) {
                        Ok(object) => {
                            let mut file_sops: BTreeSet<String> = BTreeSet::new();
                            if let Some(ds_sop) = read_trimmed_str(&object, tags::SOP_INSTANCE_UID)
                            {
                                file_sops.insert(ds_sop);
                            }
                            if let Some(ref meta) = raw_meta {
                                let meta_sop = meta
                                    .media_storage_sop_instance_uid()
                                    .trim_end_matches(['\0', ' ']);
                                if !meta_sop.is_empty() {
                                    file_sops.insert(meta_sop.to_string());
                                }
                            }
                            for sop in file_sops {
                                *sop_file_counts.entry(sop).or_insert(0) += 1;
                            }
                            match extract_mr_frames(&path, &object, raw_meta.as_ref()) {
                                ExtractedFile::NonMr => {
                                    skipped_non_mr_files += 1;
                                }
                                ExtractedFile::Malformed(reason) => {
                                    malformed_mr_files.push((path, reason));
                                }
                                ExtractedFile::MrFrames(frames) => {
                                    if let Some(first) = frames.first() {
                                        let sop_uid = first.sop_instance_uid.clone();
                                        extracted_mr_files.push((path, sop_uid, frames));
                                    }
                                }
                            }
                        }
                        Err(_) => {
                            let meta_is_mr = raw_meta.as_ref().is_some_and(|meta| {
                                let sop_class = meta
                                    .media_storage_sop_class_uid()
                                    .trim_end_matches(['\0', ' ']);
                                sop_class == CLASSIC_MR_IMAGE_STORAGE
                                    || sop_class == ENHANCED_MR_IMAGE_STORAGE
                            });
                            if meta_is_mr {
                                if let Err(reason) = validate_part10_mr_wire(&path) {
                                    malformed_mr_files.push((path, reason));
                                    continue;
                                }
                            }
                            unreadable_files.push(path);
                        }
                    }
                }
            }
        }

        for (path, sop_uid, frames) in extracted_mr_files {
            if sop_file_counts.get(&sop_uid).copied().unwrap_or(0) > 1 {
                malformed_mr_files.push((
                    path,
                    format!("duplicate SOPInstanceUID '{sop_uid}' across multiple source files"),
                ));
                continue;
            }
            for frame in frames {
                series
                    .entry(frame.series_instance_uid.clone())
                    .or_default()
                    .push(frame);
            }
        }

        Ok(Self {
            root: root.to_path_buf(),
            skipped_non_mr_files,
            unreadable_files,
            malformed_mr_files,
            series,
        })
    }
}

fn is_mr_sop_class(uid: &str) -> bool {
    uid == CLASSIC_MR_IMAGE_STORAGE || uid == ENHANCED_MR_IMAGE_STORAGE
}

fn extract_mr_frames(
    path: &Path,
    object: &DefaultDicomObject,
    raw_meta: Option<&FileMetaTable>,
) -> ExtractedFile {
    let inner: &InMemDicomObject = object;
    let raw_meta_class = raw_meta
        .map(|m| {
            m.media_storage_sop_class_uid()
                .trim_end_matches(['\0', ' '])
        })
        .filter(|s| !s.is_empty());
    let raw_meta_sop = raw_meta
        .map(|m| {
            m.media_storage_sop_instance_uid()
                .trim_end_matches(['\0', ' '])
        })
        .filter(|s| !s.is_empty());
    let dataset_class = read_trimmed_str(inner, tags::SOP_CLASS_UID);
    let dataset_sop = read_trimmed_str(inner, tags::SOP_INSTANCE_UID);

    let meta_claims_mr = raw_meta_class.is_some_and(is_mr_sop_class);
    let dataset_claims_mr = dataset_class.as_deref().is_some_and(is_mr_sop_class);

    // Validate raw Part 10 File Meta Information BEFORE classifying a file as MR or intentionally
    // skipping it as non-MR so MR/non-MR class mismatches or missing MediaStorageSOPInstanceUID
    // are never silently skipped or backfilled by dicom-rs.
    if raw_meta.is_some() && (meta_claims_mr || dataset_claims_mr) {
        let Some(mc) = raw_meta_class else {
            return ExtractedFile::Malformed(
                "Part 10 MR file is missing MediaStorageSOPClassUID".to_string(),
            );
        };
        let Some(ref dc) = dataset_class else {
            return ExtractedFile::Malformed(
                "Part 10 MR file is missing dataset SOPClassUID".to_string(),
            );
        };
        if mc != dc {
            return ExtractedFile::Malformed(format!(
                "MediaStorageSOPClassUID '{mc}' disagrees with dataset SOPClassUID '{dc}'"
            ));
        }
        let Some(ms) = raw_meta_sop else {
            return ExtractedFile::Malformed(
                "Part 10 MR file is missing MediaStorageSOPInstanceUID".to_string(),
            );
        };
        let Some(ref ds) = dataset_sop else {
            return ExtractedFile::Malformed(
                "Part 10 MR file is missing dataset SOPInstanceUID".to_string(),
            );
        };
        if ms != ds {
            return ExtractedFile::Malformed(format!(
                "MediaStorageSOPInstanceUID '{ms}' disagrees with dataset SOPInstanceUID '{ds}'"
            ));
        }
    }

    let sop_class_uid = match dataset_class {
        Some(uid) => uid,
        None => {
            // Non-image Part 10 files such as DICOMDIR (1.2.840.10008.1.3.10) carry their SOP Class
            // UID only in File Meta Information. Skip valid non-MR Part 10 classes intentionally.
            if raw_meta_class.is_some_and(|mc| !is_mr_sop_class(mc)) {
                return ExtractedFile::NonMr;
            }
            return ExtractedFile::Malformed("missing SOPClassUID".to_string());
        }
    };
    let storage_kind = if sop_class_uid == CLASSIC_MR_IMAGE_STORAGE {
        MrStorageKind::ClassicMr
    } else if sop_class_uid == ENHANCED_MR_IMAGE_STORAGE {
        MrStorageKind::EnhancedMr
    } else {
        return ExtractedFile::NonMr;
    };

    let transfer_syntax = raw_meta
        .unwrap_or_else(|| object.meta())
        .transfer_syntax()
        .trim_end_matches(['\0', ' ']);
    let transfer_syntax_opt = (!transfer_syntax.is_empty()).then_some(transfer_syntax);
    if let Err(reason) = validate_mr_pixel_data(path, inner, &sop_class_uid, transfer_syntax_opt) {
        return ExtractedFile::Malformed(reason);
    }
    let Some(sop_instance_uid) = dataset_sop else {
        return ExtractedFile::Malformed("MR image is missing SOPInstanceUID".to_string());
    };
    let Some(series_instance_uid) = read_trimmed_str(inner, tags::SERIES_INSTANCE_UID) else {
        return ExtractedFile::Malformed("MR image is missing SeriesInstanceUID".to_string());
    };
    let study_instance_uid = read_trimmed_str(inner, tags::STUDY_INSTANCE_UID).unwrap_or_default();
    let frame_of_reference_uid = read_trimmed_str(inner, tags::FRAME_OF_REFERENCE_UID);
    let series_number = read_i64(inner, tags::SERIES_NUMBER);
    let series_description = read_trimmed_str(inner, tags::SERIES_DESCRIPTION);
    let protocol_name = read_trimmed_str(inner, tags::PROTOCOL_NAME);
    let image_type = read_trimmed_str(inner, tags::IMAGE_TYPE);
    let top_image_laterality = read_trimmed_str(inner, tags::IMAGE_LATERALITY);
    let series_laterality = read_trimmed_str(inner, tags::LATERALITY);
    let rows = read_usize(inner, tags::ROWS);
    let columns = read_usize(inner, tags::COLUMNS);

    match storage_kind {
        MrStorageKind::ClassicMr => {
            let intensity_scaling = match PhilipsIntensityScaling::from_object(inner) {
                Ok(s) => s,
                Err(err) => return ExtractedFile::Malformed(err.to_string()),
            };
            let (diffusion_b_value, diffusion_gradient_orientation) =
                extract_classic_diffusion_metadata(inner);
            ExtractedFile::MrFrames(vec![FrameRecord {
                path: path.to_path_buf(),
                frame_index: 0,
                storage_kind,
                sop_class_uid,
                sop_instance_uid,
                study_instance_uid,
                series_instance_uid,
                frame_of_reference_uid,
                series_number,
                series_description,
                protocol_name,
                image_type,
                image_laterality: top_image_laterality,
                series_laterality,
                rows,
                columns,
                position_lps: read_fixed_floats::<3>(inner, tags::IMAGE_POSITION_PATIENT),
                orientation_lps: read_fixed_floats::<6>(inner, tags::IMAGE_ORIENTATION_PATIENT),
                pixel_spacing_mm: read_fixed_floats::<2>(inner, tags::PIXEL_SPACING),
                slice_thickness_mm: read_f64(inner, tags::SLICE_THICKNESS),
                echo_time_ms: read_f64(inner, tags::ECHO_TIME),
                echo_number: read_i64(inner, tags::ECHO_NUMBERS),
                repetition_time_ms: read_f64(inner, tags::REPETITION_TIME),
                flip_angle_deg: read_f64(inner, tags::FLIP_ANGLE),
                trigger_time_ms: read_f64(inner, tags::TRIGGER_TIME),
                inversion_time_ms: read_f64(inner, tags::INVERSION_TIME),
                temporal_position: read_i64(inner, tags::TEMPORAL_POSITION_IDENTIFIER),
                acquisition_number: read_i64(inner, tags::ACQUISITION_NUMBER),
                in_stack_position_number: read_i64(inner, tags::IN_STACK_POSITION_NUMBER),
                diffusion_b_value,
                diffusion_gradient_orientation,
                intensity_scaling,
            }])
        }
        MrStorageKind::EnhancedMr => {
            let Some(num_frames) = read_usize(inner, tags::NUMBER_OF_FRAMES).filter(|&n| n > 0)
            else {
                return ExtractedFile::Malformed(
                    "Enhanced MR image is missing positive NumberOfFrames".to_string(),
                );
            };
            let Ok(shared_el) = inner.element(tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE) else {
                return ExtractedFile::Malformed(
                    "Enhanced MR image is missing SharedFunctionalGroupsSequence".to_string(),
                );
            };
            let Some(shared_items) = shared_el.items().filter(|items| items.len() == 1) else {
                return ExtractedFile::Malformed(
                    "Enhanced MR SharedFunctionalGroupsSequence must contain exactly one item"
                        .to_string(),
                );
            };
            let shared_fg = shared_items.first();
            let Some(per_frame_fgs) = inner
                .element(tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE)
                .ok()
                .and_then(|el| el.items())
                .filter(|items| items.len() == num_frames)
            else {
                return ExtractedFile::Malformed(format!(
                    "Enhanced MR PerFrameFunctionalGroupsSequence item count must equal NumberOfFrames ({num_frames})"
                ));
            };

            let mut frames = Vec::with_capacity(num_frames);
            for frame_idx in 0..num_frames {
                let per_frame = per_frame_fgs.get(frame_idx);
                let fg = |seq_tag: Tag| {
                    per_frame
                        .and_then(|item| first_sequence_item(item, seq_tag))
                        .or_else(|| shared_fg.and_then(|item| first_sequence_item(item, seq_tag)))
                };

                let plane_pos = fg(tags::PLANE_POSITION_SEQUENCE);
                let plane_ori = fg(tags::PLANE_ORIENTATION_SEQUENCE);
                let pixel_measures = fg(tags::PIXEL_MEASURES_SEQUENCE);
                let mr_echo = fg(tags::MR_ECHO_SEQUENCE);
                let mr_timing = fg(tags::MR_TIMING_AND_RELATED_PARAMETERS_SEQUENCE);
                let mr_modifier = fg(tags::MR_MODIFIER_SEQUENCE);
                let cardiac_sync = fg(tags::CARDIAC_SYNCHRONIZATION_SEQUENCE);
                let pixel_xform = fg(tags::PIXEL_VALUE_TRANSFORMATION_SEQUENCE);
                let frame_content = fg(tags::FRAME_CONTENT_SEQUENCE);
                let frame_anatomy = fg(tags::FRAME_ANATOMY_SEQUENCE);
                let image_laterality = frame_anatomy
                    .and_then(|item| read_trimmed_str(item, tags::FRAME_LATERALITY))
                    .or_else(|| top_image_laterality.clone());

                let mut scopes: Vec<&InMemDicomObject> = Vec::with_capacity(4);
                if let Some(pf) = per_frame {
                    scopes.push(pf);
                }
                if let Some(px) = pixel_xform {
                    scopes.push(px);
                }
                if let Some(sf) = shared_fg {
                    scopes.push(sf);
                }
                scopes.push(inner);
                let scaling = match PhilipsIntensityScaling::from_scopes(scopes) {
                    Ok(s) => s,
                    Err(err) => {
                        return ExtractedFile::Malformed(format!("frame {frame_idx}: {err}"));
                    }
                };

                let trigger_time_ms = cardiac_sync
                    .and_then(|item| {
                        read_f64(item, tags::NOMINAL_CARDIAC_TRIGGER_DELAY_TIME)
                            .or_else(|| read_f64(item, tags::TRIGGER_TIME))
                    })
                    .or_else(|| read_f64(inner, tags::TRIGGER_TIME));

                let inversion_time_ms = mr_modifier
                    .and_then(|item| {
                        read_first_multi_f64(item, tags::INVERSION_TIMES)
                            .or_else(|| read_f64(item, tags::INVERSION_TIME))
                    })
                    .or_else(|| read_f64(inner, tags::INVERSION_TIME));

                let mr_diffusion = fg(tags::MR_DIFFUSION_SEQUENCE);
                let (classic_bval, classic_grad) = extract_classic_diffusion_metadata(inner);
                let diffusion_b_value = mr_diffusion
                    .and_then(|item| read_f64(item, tags::DIFFUSION_B_VALUE))
                    .or(classic_bval);
                let diffusion_gradient_orientation = mr_diffusion
                    .and_then(|item| {
                        first_sequence_item(item, tags::DIFFUSION_GRADIENT_DIRECTION_SEQUENCE)
                            .and_then(|g| {
                                read_fixed_floats::<3>(g, tags::DIFFUSION_GRADIENT_ORIENTATION)
                            })
                            .or_else(|| {
                                read_fixed_floats::<3>(item, tags::DIFFUSION_GRADIENT_ORIENTATION)
                            })
                    })
                    .or(classic_grad);

                frames.push(FrameRecord {
                    path: path.to_path_buf(),
                    frame_index: frame_idx,
                    storage_kind,
                    sop_class_uid: sop_class_uid.clone(),
                    sop_instance_uid: sop_instance_uid.clone(),
                    study_instance_uid: study_instance_uid.clone(),
                    series_instance_uid: series_instance_uid.clone(),
                    frame_of_reference_uid: frame_of_reference_uid.clone(),
                    series_number,
                    series_description: series_description.clone(),
                    protocol_name: protocol_name.clone(),
                    image_type: image_type.clone(),
                    image_laterality,
                    series_laterality: series_laterality.clone(),
                    rows,
                    columns,
                    position_lps: plane_pos.and_then(|item| {
                        read_fixed_floats::<3>(item, tags::IMAGE_POSITION_PATIENT)
                    }),
                    orientation_lps: plane_ori.and_then(|item| {
                        read_fixed_floats::<6>(item, tags::IMAGE_ORIENTATION_PATIENT)
                    }),
                    pixel_spacing_mm: pixel_measures
                        .and_then(|item| read_fixed_floats::<2>(item, tags::PIXEL_SPACING)),
                    slice_thickness_mm: pixel_measures
                        .and_then(|item| read_f64(item, tags::SLICE_THICKNESS)),
                    echo_time_ms: mr_echo
                        .and_then(|item| read_f64(item, tags::EFFECTIVE_ECHO_TIME))
                        .or_else(|| read_f64(inner, tags::ECHO_TIME)),
                    echo_number: mr_echo
                        .and_then(|item| read_i64(item, tags::ECHO_NUMBERS))
                        .or_else(|| read_i64(inner, tags::ECHO_NUMBERS)),
                    repetition_time_ms: mr_timing
                        .and_then(|item| read_f64(item, tags::REPETITION_TIME)),
                    flip_angle_deg: mr_timing.and_then(|item| read_f64(item, tags::FLIP_ANGLE)),
                    trigger_time_ms,
                    inversion_time_ms,
                    temporal_position: frame_content
                        .and_then(|item| read_i64(item, tags::TEMPORAL_POSITION_INDEX)),
                    acquisition_number: read_i64(inner, tags::ACQUISITION_NUMBER),
                    in_stack_position_number: frame_content
                        .and_then(|item| read_i64(item, tags::IN_STACK_POSITION_NUMBER)),
                    diffusion_b_value,
                    diffusion_gradient_orientation,
                    intensity_scaling: scaling,
                });
            }
            ExtractedFile::MrFrames(frames)
        }
    }
}

fn extract_classic_diffusion_metadata(
    object: &InMemDicomObject,
) -> (Option<f64>, Option<[f64; 3]>) {
    let bval = read_f64(object, tags::DIFFUSION_B_VALUE).or_else(|| {
        let block =
            find_private_creator_block(object, PHILIPS_IMAGING_GROUP, PHILIPS_IMAGING_DD_001)?;
        read_f64(
            object,
            private_tag(
                PHILIPS_IMAGING_GROUP,
                block,
                PHILIPS_IMAGING_DIFFUSION_B_FACTOR,
            ),
        )
    });
    let grad = read_fixed_floats::<3>(object, tags::DIFFUSION_GRADIENT_ORIENTATION).or_else(|| {
        let block =
            find_private_creator_block(object, PHILIPS_MR_GROUP, PHILIPS_MR_IMAGING_DD_001)?;
        let rl = read_f64(
            object,
            private_tag(PHILIPS_MR_GROUP, block, PHILIPS_MR_DIFFUSION_DIR_RL),
        )?;
        let ap = read_f64(
            object,
            private_tag(PHILIPS_MR_GROUP, block, PHILIPS_MR_DIFFUSION_DIR_AP),
        )?;
        let fh = read_f64(
            object,
            private_tag(PHILIPS_MR_GROUP, block, PHILIPS_MR_DIFFUSION_DIR_FH),
        )?;
        if rl.is_finite() && ap.is_finite() && fh.is_finite() {
            Some([rl, ap, fh])
        } else {
            None
        }
    });
    (bval.filter(|v| v.is_finite() && *v >= 0.0), grad)
}

fn first_sequence_item(object: &InMemDicomObject, tag: Tag) -> Option<&InMemDicomObject> {
    object.element(tag).ok()?.items()?.first()
}

pub(crate) fn read_trimmed_str(object: &InMemDicomObject, tag: Tag) -> Option<String> {
    let raw = object.element(tag).ok()?.to_str().ok()?;
    let trimmed = raw.trim_end_matches(['\0', ' ']);
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn read_usize(object: &InMemDicomObject, tag: Tag) -> Option<usize> {
    let element = object.element(tag).ok()?;
    if let Ok(v) = element.to_int::<u16>() {
        return Some(usize::from(v));
    }
    element
        .to_str()
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
}

fn read_i64(object: &InMemDicomObject, tag: Tag) -> Option<i64> {
    let element = object.element(tag).ok()?;
    if let Ok(v) = element.to_int::<i64>() {
        return Some(v);
    }
    element
        .to_str()
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
}

fn read_f64(object: &InMemDicomObject, tag: Tag) -> Option<f64> {
    let element = object.element(tag).ok()?;
    decode_private_f64(element)
}

fn read_first_multi_f64(object: &InMemDicomObject, tag: Tag) -> Option<f64> {
    object
        .element(tag)
        .ok()?
        .to_multi_float64()
        .ok()?
        .into_iter()
        .find(|v| v.is_finite())
}

pub(crate) fn read_fixed_floats<const N: usize>(
    object: &InMemDicomObject,
    tag: Tag,
) -> Option<[f64; N]> {
    let values = object.element(tag).ok()?.to_multi_float64().ok()?;
    if values.len() != N || values.iter().any(|v| !v.is_finite()) {
        return None;
    }
    let mut out = [0.0; N];
    out.copy_from_slice(&values);
    Some(out)
}
