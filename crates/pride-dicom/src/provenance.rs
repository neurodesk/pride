//! Source DICOM integrity gates and QSMxT / BIDS provenance verification helpers.
//!
//! Provides:
//! - [`check_source_directory`]: upfront single-patient, single-study, and Enhanced MR preflight
//!   validation before invoking any app engine.
//! - [`verify_bids_provenance`]: binds BIDS `sub-` labels to DICOM `PatientID`/`PatientName` and
//!   verifies paired magnitude/phase NIfTI + JSON sidecars against Classic MR series in the export
//!   (including QSMxT v9.22.0's `SeriesDescription` phase fallback).
//! - [`find_primary_chimaps`]: locates primary `*_Chimap.nii(.gz)` outputs while ignoring
//!   supplementary `desc-*_Chimap` files (such as `desc-singlepass_Chimap.nii`).
//! - [`diagnose_dicom_convert_log`]: detects case-insensitive duplicate/overwritten BIDS filenames
//!   and checks whether status-1 `dicom-convert` failures are strictly non-image `[Extra]` groups.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use dicom::dictionary_std::tags;
use dicom::object::{open_file, DefaultDicomObject, InMemDicomObject};
use nifti::NiftiHeader;

use crate::catalog::read_trimmed_str;
use crate::grid::{dot, extract_validated_nifti_affine_mm, norm};
use crate::{
    DicomError, Result, CLASSIC_MR_IMAGE_STORAGE, ENHANCED_MR_COLOR_IMAGE_STORAGE,
    ENHANCED_MR_IMAGE_STORAGE, LEGACY_CONVERTED_ENHANCED_MR_IMAGE_STORAGE,
    MEDIA_STORAGE_DIRECTORY_STORAGE,
};

const BIDS_ECHO_TIME_TOLERANCE_MS: f64 = 0.1;
const GRID_POSITION_TOLERANCE_MM: f64 = 0.05;
const GRID_SPACING_TOLERANCE_MM: f64 = 1e-3;
const GRID_COSINE_MIN: f64 = 0.999;

/// Summary returned by [`check_source_directory`] for a validated single-patient, single-study
/// DICOM export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceIntegritySummary {
    /// Common `StudyInstanceUID` shared across all composite DICOM files in the export.
    pub study_uid: String,
    /// Common `PatientID`, if present.
    pub patient_id: Option<String>,
    /// Common `PatientName`, if present.
    pub patient_name: Option<String>,
    /// Number of Classic MR Image Storage files with `PixelData`.
    pub classic_mr_count: usize,
    /// Number of Enhanced MR Image Storage files with `PixelData`.
    pub enhanced_mr_count: usize,
}

/// Verified BIDS run matched against an exported Classic MR directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedBidsRun {
    /// Verified BIDS subject label (without the `sub-` prefix).
    pub subject: String,
    /// `SeriesInstanceUID`s of matched Classic MR magnitude series.
    pub matched_magnitude_series_uids: BTreeSet<String>,
    /// `SeriesInstanceUID`s of matched Classic MR phase series.
    pub matched_phase_series_uids: BTreeSet<String>,
}

/// Diagnostic result from inspecting a QSMxT `dicom-convert` log file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DicomConvertLogStatus {
    /// Repeated BIDS output filenames detected (case-insensitive for Windows NTFS safety).
    pub overwritten_outputs: Vec<String>,
    /// Number of failed `Converting:` blocks.
    pub failed_blocks: usize,
    /// Number of `[Extra]` groups reported in the summary block.
    pub extra_groups: usize,
    /// `true` only when every failure is a no-image `[Extra]` block that emitted zero NIfTIs,
    /// all same-description primary series succeeded, and no BIDS output filename was overwritten.
    pub is_only_nonimage_extra_failure: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PatientIdentity {
    patient_id: Option<String>,
    patient_name: Option<String>,
    birth_date: Option<String>,
    sex: Option<String>,
    issuer: Option<String>,
}

impl PatientIdentity {
    fn from_object(object: &InMemDicomObject) -> Self {
        Self {
            patient_id: read_trimmed_str(object, tags::PATIENT_ID),
            patient_name: read_trimmed_str(object, tags::PATIENT_NAME),
            birth_date: read_trimmed_str(object, tags::PATIENT_BIRTH_DATE),
            sex: read_trimmed_str(object, tags::PATIENT_SEX),
            issuer: read_trimmed_str(object, tags::ISSUER_OF_PATIENT_ID),
        }
    }

    fn is_compatible_with(&self, other: &Self) -> bool {
        fn opt_eq(a: &Option<String>, b: &Option<String>) -> bool {
            match (a, b) {
                (Some(x), Some(y)) => x == y,
                _ => true,
            }
        }
        opt_eq(&self.patient_id, &other.patient_id)
            && opt_eq(&self.patient_name, &other.patient_name)
            && opt_eq(&self.birth_date, &other.birth_date)
            && opt_eq(&self.sex, &other.sex)
            && opt_eq(&self.issuer, &other.issuer)
    }
}

/// Compute the BIDS subject label that QSMxT v9.22.0 derives from DICOM `PatientID` / `PatientName`
/// (`alphanumeric` characters of `PatientID`, falling back to `PatientName` or `"unknown"`).
pub fn qsmxt_subject_label(patient_id: Option<&str>, patient_name: Option<&str>) -> String {
    let clean = |s: &str| -> String { s.chars().filter(|c| c.is_alphanumeric()).collect() };
    if let Some(id) = patient_id {
        let cleaned = clean(id);
        if !cleaned.is_empty() {
            return cleaned;
        }
    }
    if let Some(name) = patient_name {
        let cleaned = clean(name);
        if !cleaned.is_empty() {
            return cleaned;
        }
    }
    "unknown".to_string()
}

/// Normalize DICOM `ImageType` (`(0008,0008)`) tokens to uppercase backslash-separated form.
pub fn normalize_image_type(object: &InMemDicomObject) -> Option<String> {
    let raw = read_trimmed_str(object, tags::IMAGE_TYPE)?;
    let parts: Vec<String> = raw
        .split('\\')
        .map(|part| part.trim().to_ascii_uppercase())
        .collect();
    Some(parts.join("\\"))
}

/// Return `true` if `image_type` marks a Classic MR magnitude image.
pub fn is_magnitude_image_type(image_type: Option<&str>) -> bool {
    image_type.is_some_and(|raw| {
        raw.split('\\')
            .any(|component| matches!(component, "M" | "MAG" | "MAGNITUDE"))
    })
}

/// Return `true` if a Classic MR instance represents a phase image, supporting both DICOM
/// `ImageType` markers (`P` / `PHASE` / `PHASE MAP`) and QSMxT v9.22.0's `SeriesDescription`
/// fallback (`phase` / `_ph`) when `ImageType` does not explicitly mark magnitude/real/imaginary.
pub fn is_phase_candidate(image_type: Option<&str>, series_description: Option<&str>) -> bool {
    let mut has_explicit_other_component = false;
    if let Some(raw) = image_type {
        let mut has_phase = false;
        for component in raw.split('\\') {
            if matches!(
                component,
                "M" | "MAG" | "MAGNITUDE" | "R" | "REAL" | "I" | "IMAGINARY"
            ) {
                has_explicit_other_component = true;
            }
            if matches!(component, "P" | "PHASE" | "PHASE MAP") {
                has_phase = true;
            }
        }
        if has_phase && !has_explicit_other_component {
            return true;
        }
    }
    if has_explicit_other_component {
        return false;
    }
    series_description.is_some_and(|desc| {
        let lower = desc.to_ascii_lowercase();
        lower.contains("phase") || lower.ends_with("_ph")
    })
}

fn is_enhanced_mr_sop_class(uid: &str) -> bool {
    matches!(
        uid,
        ENHANCED_MR_IMAGE_STORAGE
            | ENHANCED_MR_COLOR_IMAGE_STORAGE
            | LEGACY_CONVERTED_ENHANCED_MR_IMAGE_STORAGE
    )
}

fn is_genuine_dicomdir(object: &DefaultDicomObject) -> bool {
    let meta_class = object
        .meta()
        .media_storage_sop_class_uid
        .trim_end_matches(['\0', ' ']);
    let sop_class = read_trimmed_str(object, tags::SOP_CLASS_UID);
    meta_class == MEDIA_STORAGE_DIRECTORY_STORAGE
        && (sop_class.is_none() || sop_class.as_deref() == Some(MEDIA_STORAGE_DIRECTORY_STORAGE))
        && read_trimmed_str(object, tags::STUDY_INSTANCE_UID).is_none()
        && read_trimmed_str(object, tags::SERIES_INSTANCE_UID).is_none()
        && object.element(tags::PIXEL_DATA).is_err()
}

/// Validate an exported DICOM directory upfront before invoking any processing engine.
///
/// Refuses symlinks, skips genuine `DICOMDIR` directory objects, rejects Enhanced MR when
/// `allow_enhanced_mr` is `false`, and verifies that all composite DICOM objects share a single
/// `StudyInstanceUID` and mutually consistent patient identity.
///
/// # Errors
/// Returns [`DicomError::SymlinkRefused`], [`DicomError::SourceIntegrity`], or [`DicomError::Io`].
pub fn check_source_directory(
    directory: &Path,
    allow_enhanced_mr: bool,
) -> Result<SourceIntegritySummary> {
    let meta = fs::symlink_metadata(directory).map_err(|source| DicomError::Io {
        action: "inspecting source DICOM directory",
        path: directory.to_path_buf(),
        source,
    })?;
    if meta.file_type().is_symlink() {
        return Err(DicomError::SymlinkRefused {
            path: directory.to_path_buf(),
        });
    }
    if !meta.file_type().is_dir() {
        return Err(DicomError::SourceIntegrity {
            reason: format!(
                "source DICOM path '{}' is not a directory",
                directory.display()
            ),
        });
    }

    let mut pending = vec![directory.to_path_buf()];
    let mut studies: BTreeSet<String> = BTreeSet::new();
    let mut identities: Vec<PatientIdentity> = Vec::new();
    let mut classic_mr_count = 0usize;
    let mut enhanced_mr_count = 0usize;

    while let Some(dir) = pending.pop() {
        let mut entries = fs::read_dir(&dir)
            .map_err(|source| DicomError::Io {
                action: "reading source DICOM directory",
                path: dir.clone(),
                source,
            })?
            .collect::<std::io::Result<Vec<_>>>()
            .map_err(|source| DicomError::Io {
                action: "listing source DICOM directory",
                path: dir.clone(),
                source,
            })?;
        entries.sort_by_key(|entry| entry.path());

        for entry in entries {
            let path = entry.path();
            let file_type = entry.file_type().map_err(|source| DicomError::Io {
                action: "inspecting source DICOM entry",
                path: path.clone(),
                source,
            })?;
            if file_type.is_symlink() {
                return Err(DicomError::SymlinkRefused { path });
            }
            if file_type.is_dir() {
                pending.push(path);
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            let Ok(obj) = open_file(&path) else {
                continue;
            };
            if is_genuine_dicomdir(&obj) {
                continue;
            }

            let sop_class = read_trimmed_str(&obj, tags::SOP_CLASS_UID);
            let is_enhanced = sop_class.as_deref().is_some_and(is_enhanced_mr_sop_class);
            if is_enhanced && !allow_enhanced_mr {
                return Err(DicomError::SourceIntegrity {
                    reason: format!(
                        "source directory '{}' contains Enhanced MR Image Storage ('{}'), which is disabled by app manifest (allow_enhanced_mr = false)",
                        directory.display(),
                        path.display()
                    ),
                });
            }

            if let Some(study_uid) = read_trimmed_str(&obj, tags::STUDY_INSTANCE_UID) {
                studies.insert(study_uid);
            }
            let identity = PatientIdentity::from_object(&obj);
            if identities
                .iter()
                .any(|existing| !existing.is_compatible_with(&identity))
            {
                return Err(DicomError::SourceIntegrity {
                    reason: format!(
                        "source directory '{}' contains conflicting patient identities (detected at '{}'); refusing mixed-patient export",
                        directory.display(),
                        path.display()
                    ),
                });
            }
            identities.push(identity);

            if obj.element(tags::PIXEL_DATA).is_ok() {
                if sop_class.as_deref() == Some(CLASSIC_MR_IMAGE_STORAGE) {
                    classic_mr_count += 1;
                } else if is_enhanced {
                    enhanced_mr_count += 1;
                }
            }
        }
    }

    if studies.len() > 1 {
        return Err(DicomError::SourceIntegrity {
            reason: format!(
                "source directory '{}' contains {} distinct StudyInstanceUID values; refusing mixed-study export",
                directory.display(),
                studies.len()
            ),
        });
    }
    let Some(study_uid) = studies.into_iter().next() else {
        return Err(DicomError::SourceIntegrity {
            reason: format!(
                "no DICOM StudyInstanceUID found under '{}'",
                directory.display()
            ),
        });
    };
    if classic_mr_count == 0 && enhanced_mr_count == 0 {
        return Err(DicomError::SourceIntegrity {
            reason: format!(
                "no MR Image Storage files with PixelData found under '{}'",
                directory.display()
            ),
        });
    }

    let patient_id = identities.iter().find_map(|i| i.patient_id.clone());
    let patient_name = identities.iter().find_map(|i| i.patient_name.clone());

    Ok(SourceIntegritySummary {
        study_uid,
        patient_id,
        patient_name,
        classic_mr_count,
        enhanced_mr_count,
    })
}

/// Find primary `*_Chimap.nii(.gz)` derivatives under `derivatives_dir` (`anat/`), ignoring
/// supplementary `desc-*_Chimap` files (such as QSMxT's `desc-singlepass_Chimap.nii`).
///
/// # Errors
/// Returns [`DicomError::SymlinkRefused`] or [`DicomError::Io`].
pub fn find_primary_chimaps(derivatives_dir: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut pending = vec![derivatives_dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let mut entries = fs::read_dir(&dir)
            .map_err(|source| DicomError::Io {
                action: "reading derivatives directory",
                path: dir.clone(),
                source,
            })?
            .collect::<std::io::Result<Vec<_>>>()
            .map_err(|source| DicomError::Io {
                action: "listing derivatives directory",
                path: dir.clone(),
                source,
            })?;
        entries.sort_by_key(|entry| entry.path());
        for entry in entries {
            let path = entry.path();
            let ft = entry.file_type().map_err(|source| DicomError::Io {
                action: "inspecting derivatives entry",
                path: path.clone(),
                source,
            })?;
            if ft.is_symlink() {
                return Err(DicomError::SymlinkRefused { path });
            }
            if ft.is_dir() {
                pending.push(path);
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            let in_anat = path
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                == Some("anat");
            if !in_anat {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(stem) = name
                .strip_suffix(".nii.gz")
                .or_else(|| name.strip_suffix(".nii"))
            else {
                continue;
            };
            if !stem.ends_with("_Chimap") {
                continue;
            }
            let has_desc = stem.split('_').any(|tok| tok.starts_with("desc-"));
            if !has_desc {
                found.push(path);
            }
        }
    }
    found.sort();
    Ok(found)
}

/// Inspect a QSMxT `dicom-convert` log file for overwritten BIDS filenames and verify whether
/// conversion errors are strictly limited to non-image `[Extra]` groups that emitted no NIfTIs.
///
/// # Errors
/// Returns [`DicomError::Io`] if `log_path` cannot be read.
pub fn diagnose_dicom_convert_log(log_path: &Path) -> Result<DicomConvertLogStatus> {
    let text = fs::read_to_string(log_path).map_err(|source| DicomError::Io {
        action: "reading dicom-convert log",
        path: log_path.to_path_buf(),
        source,
    })?;

    let mut seen_outputs: BTreeSet<String> = BTreeSet::new();
    let mut overwritten_outputs: Vec<String> = Vec::new();
    let mut extra_by_desc: BTreeMap<String, usize> = BTreeMap::new();
    let mut primary_by_desc: BTreeMap<String, usize> = BTreeMap::new();
    let mut extra_groups = 0usize;
    let mut unexpected_errors = false;

    struct ConvertBlock {
        desc: String,
        no_images: bool,
        emitted: usize,
        failed: bool,
    }
    let mut blocks: Vec<ConvertBlock> = Vec::new();
    let mut current: Option<usize> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches('\r');
        if let Some(rest) = line.trim_start().strip_prefix("-> ") {
            let trimmed = rest.trim();
            if trimmed.ends_with(".nii") || trimmed.ends_with(".nii.gz") {
                if let Some(idx) = current {
                    blocks[idx].emitted += 1;
                }
                let lower = trimmed.to_ascii_lowercase();
                if !seen_outputs.insert(lower) {
                    overwritten_outputs.push(trimmed.to_string());
                }
                continue;
            }
        }

        let trimmed = line.trim();
        if let Some(after_acq) = trimmed.strip_prefix("acq-") {
            if let Some((before_bracket, bracket)) = after_acq.rsplit_once('[') {
                if let Some(kind) = bracket.strip_suffix(']') {
                    let is_known_kind = matches!(
                        kind,
                        "Extra" | "Magnitude" | "Phase" | "Real" | "Imaginary" | "T1w"
                    );
                    if is_known_kind {
                        let mut desc = before_bracket
                            .split_once(char::is_whitespace)
                            .map(|(_, rest)| rest.trim())
                            .unwrap_or("")
                            .to_string();
                        if let Some(pos) = desc.rfind(" (TE") {
                            if desc.ends_with(')') {
                                desc.truncate(pos);
                            }
                        }
                        let desc = desc.trim().to_string();
                        if kind == "Extra" {
                            extra_groups += 1;
                            *extra_by_desc.entry(desc).or_insert(0) += 1;
                        } else {
                            *primary_by_desc.entry(desc).or_insert(0) += 1;
                        }
                        continue;
                    }
                }
            }
        }

        if let Some(after_conv) = line.strip_prefix("Converting:") {
            if let Some((desc_part, _count_part)) = after_conv.rsplit_once('(') {
                let desc = desc_part.trim().to_string();
                blocks.push(ConvertBlock {
                    desc,
                    no_images: false,
                    emitted: 0,
                    failed: false,
                });
                current = Some(blocks.len() - 1);
                continue;
            }
        }

        if let Some(idx) = current {
            if line.contains("dcm2niix: No valid DICOM images were found") {
                blocks[idx].no_images = true;
                continue;
            }
            if line.starts_with("ERROR: dcm2niix failed for ") {
                blocks[idx].failed = true;
                current = None;
                continue;
            }
        }

        if (line.starts_with("ERROR:") || line.starts_with("[ERROR qsmxt]"))
            && !line.starts_with(
                "[ERROR qsmxt] DICOM conversion error: one or more series failed to convert",
            )
        {
            unexpected_errors = true;
        }
    }

    let failed_blocks = blocks.iter().filter(|b| b.failed).count();
    let mut is_only_nonimage_extra_failure = overwritten_outputs.is_empty()
        && failed_blocks > 0
        && failed_blocks <= extra_groups
        && !unexpected_errors;

    if is_only_nonimage_extra_failure {
        let mut failed_by_desc: BTreeMap<&str, usize> = BTreeMap::new();
        let mut succeeded_by_desc: BTreeMap<&str, usize> = BTreeMap::new();
        for block in &blocks {
            if block.failed {
                if !block.no_images || block.emitted > 0 {
                    is_only_nonimage_extra_failure = false;
                    break;
                }
                *failed_by_desc.entry(block.desc.as_str()).or_insert(0) += 1;
            } else if block.emitted > 0 {
                *succeeded_by_desc.entry(block.desc.as_str()).or_insert(0) += 1;
            }
        }
        if is_only_nonimage_extra_failure {
            for (desc, fail_count) in failed_by_desc {
                let allowed_extra = extra_by_desc.get(desc).copied().unwrap_or(0);
                let required_primary = primary_by_desc.get(desc).copied().unwrap_or(0);
                let succeeded = succeeded_by_desc.get(desc).copied().unwrap_or(0);
                if fail_count > allowed_extra || succeeded < required_primary {
                    is_only_nonimage_extra_failure = false;
                    break;
                }
            }
        }
    }

    Ok(DicomConvertLogStatus {
        overwritten_outputs,
        failed_blocks,
        extra_groups,
        is_only_nonimage_extra_failure,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BidsFilenameParts {
    sub: String,
    ses: Option<String>,
    acq: Option<String>,
    run: Option<String>,
    rec: Option<String>,
    part: Option<String>,
    suffix: String,
    stem: String,
}

impl BidsFilenameParts {
    fn parse(file_name: &str) -> Option<Self> {
        let stem = file_name
            .strip_suffix(".nii.gz")
            .or_else(|| file_name.strip_suffix(".nii"))
            .or_else(|| file_name.strip_suffix(".json"))?;
        let tokens: Vec<&str> = stem.split('_').collect();
        if tokens.len() < 2 {
            return None;
        }
        let suffix = (*tokens.last()?).to_string();
        let mut sub = None;
        let mut ses = None;
        let mut acq = None;
        let mut run = None;
        let mut rec = None;
        let mut part = None;
        for token in &tokens[..tokens.len() - 1] {
            if let Some((key, val)) = token.split_once('-') {
                if val.is_empty() {
                    return None;
                }
                match key {
                    "sub" => sub = Some(val.to_string()),
                    "ses" => ses = Some(val.to_string()),
                    "acq" => acq = Some(val.to_string()),
                    "run" => run = Some(val.to_string()),
                    "rec" => rec = Some(val.to_string()),
                    "part" => part = Some(val.to_string()),
                    _ => {}
                }
            }
        }
        Some(Self {
            sub: sub?,
            ses,
            acq,
            run,
            rec,
            part,
            suffix,
            stem: stem.to_string(),
        })
    }

    fn matches_run(&self, map: &Self) -> bool {
        self.sub == map.sub
            && self.ses == map.ses
            && self.acq == map.acq
            && self.run == map.run
            && self.rec == map.rec
    }
}

#[derive(Debug, Clone)]
struct NiftiGridSpec {
    dims: [usize; 3],
    affine: [[f64; 4]; 4],
}

fn read_nifti_grid_spec(path: &Path) -> Result<NiftiGridSpec> {
    let header = NiftiHeader::from_file(path).map_err(|err| DicomError::Nifti {
        path: path.to_path_buf(),
        detail: err.to_string(),
    })?;
    let dim = header.dim;
    if dim[0] != 3 || dim[1] == 0 || dim[2] == 0 || dim[3] == 0 {
        return Err(DicomError::Nifti {
            path: path.to_path_buf(),
            detail: format!(
                "BIDS source NIfTI must be 3D (got ndim={}, dims={:?})",
                dim[0],
                &dim[1..=3]
            ),
        });
    }
    let affine = extract_validated_nifti_affine_mm(&header, path)?;
    Ok(NiftiGridSpec {
        dims: [dim[1] as usize, dim[2] as usize, dim[3] as usize],
        affine,
    })
}

fn nifti_grids_match(a: &NiftiGridSpec, b: &NiftiGridSpec) -> bool {
    if a.dims != b.dims {
        return false;
    }
    for col in 0..3 {
        let va = [a.affine[0][col], a.affine[1][col], a.affine[2][col]];
        let vb = [b.affine[0][col], b.affine[1][col], b.affine[2][col]];
        let na = norm(va);
        let nb = norm(vb);
        if na <= 0.0 || nb <= 0.0 || (na - nb).abs() > GRID_SPACING_TOLERANCE_MM {
            return false;
        }
        let cos = dot(va, vb) / (na * nb);
        if cos < GRID_COSINE_MIN {
            return false;
        }
    }
    let dist = ((a.affine[0][3] - b.affine[0][3]).powi(2)
        + (a.affine[1][3] - b.affine[1][3]).powi(2)
        + (a.affine[2][3] - b.affine[2][3]).powi(2))
    .sqrt();
    dist <= GRID_POSITION_TOLERANCE_MM
}

#[derive(Debug, Clone)]
struct SidecarMeta {
    json_path: PathBuf,
    study_uid: Option<String>,
    series_uid: Option<String>,
    series_number: Option<i64>,
    series_description: Option<String>,
    protocol_name: Option<String>,
    echo_time_ms: Option<f64>,
    dims: [usize; 3],
}

fn parse_sidecar_json(
    json_path: &Path,
    dims: [usize; 3],
    require_qsm_physics: bool,
) -> Result<SidecarMeta> {
    let text = fs::read_to_string(json_path).map_err(|source| DicomError::Io {
        action: "reading BIDS JSON sidecar",
        path: json_path.to_path_buf(),
        source,
    })?;
    let parsed: serde_json::Value =
        serde_json::from_str(&text).map_err(|err| DicomError::Provenance {
            reason: format!("parsing BIDS JSON sidecar '{}': {err}", json_path.display()),
        })?;
    let Some(obj) = parsed.as_object() else {
        return Err(DicomError::Provenance {
            reason: format!(
                "BIDS JSON sidecar '{}' must contain a JSON object",
                json_path.display()
            ),
        });
    };

    let read_str = |key: &str| -> Result<Option<String>> {
        match obj.get(key) {
            None => Ok(None),
            Some(serde_json::Value::String(s)) => {
                let trimmed = s.trim();
                Ok((!trimmed.is_empty()).then(|| trimmed.to_string()))
            }
            Some(_) => Err(DicomError::Provenance {
                reason: format!("invalid non-string '{key}' in '{}'", json_path.display()),
            }),
        }
    };
    let read_i64 = |key: &str| -> Result<Option<i64>> {
        match obj.get(key) {
            None => Ok(None),
            Some(serde_json::Value::Number(n)) => {
                if let Some(i) = n.as_i64() {
                    Ok(Some(i))
                } else if let Some(f) = n.as_f64().filter(|v| v.is_finite() && v.fract() == 0.0) {
                    Ok(Some(f as i64))
                } else {
                    Err(DicomError::Provenance {
                        reason: format!("invalid integer '{key}' in '{}'", json_path.display()),
                    })
                }
            }
            Some(serde_json::Value::String(s)) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    Ok(None)
                } else {
                    trimmed
                        .parse::<i64>()
                        .map(Some)
                        .map_err(|_| DicomError::Provenance {
                            reason: format!("invalid integer '{key}' in '{}'", json_path.display()),
                        })
                }
            }
            Some(_) => Err(DicomError::Provenance {
                reason: format!("invalid integer '{key}' in '{}'", json_path.display()),
            }),
        }
    };
    let read_pos_f64 = |key: &str| -> Result<Option<f64>> {
        match obj.get(key) {
            None => Ok(None),
            Some(serde_json::Value::Number(n)) => {
                let Some(v) = n.as_f64().filter(|v| v.is_finite() && *v > 0.0) else {
                    return Err(DicomError::Provenance {
                        reason: format!(
                            "invalid non-positive '{key}' in '{}'",
                            json_path.display()
                        ),
                    });
                };
                Ok(Some(v))
            }
            Some(_) => Err(DicomError::Provenance {
                reason: format!("invalid numeric '{key}' in '{}'", json_path.display()),
            }),
        }
    };

    let echo_time_s = read_pos_f64("EchoTime")?;
    let b0_tesla = read_pos_f64("MagneticFieldStrength")?;
    if require_qsm_physics {
        if echo_time_s.is_none() {
            return Err(DicomError::Provenance {
                reason: format!(
                    "BIDS phase sidecar '{}' is missing required numeric EchoTime",
                    json_path.display()
                ),
            });
        }
        if b0_tesla.is_none() {
            return Err(DicomError::Provenance {
                reason: format!(
                    "BIDS phase sidecar '{}' is missing required numeric MagneticFieldStrength",
                    json_path.display()
                ),
            });
        }
    }

    Ok(SidecarMeta {
        json_path: json_path.to_path_buf(),
        study_uid: read_str("StudyInstanceUID")?,
        series_uid: read_str("SeriesInstanceUID")?,
        series_number: read_i64("SeriesNumber")?,
        series_description: read_str("SeriesDescription")?,
        protocol_name: read_str("ProtocolName")?,
        echo_time_ms: echo_time_s.map(|te| te * 1000.0),
        dims,
    })
}

struct ExportMrSummary {
    study_uid: Option<String>,
    series_uid: Option<String>,
    series_number: Option<i64>,
    series_description: Option<String>,
    protocol_name: Option<String>,
    frame_of_reference_uid: Option<String>,
    echo_time_ms: Option<f64>,
    rows: Option<usize>,
    columns: Option<usize>,
}

fn sidecar_matches_export(sidecar: &SidecarMeta, cand: &ExportMrSummary) -> bool {
    if let Some(ref req) = sidecar.study_uid {
        if cand.study_uid.as_deref() != Some(req.as_str()) {
            return false;
        }
    }
    if let Some(ref req) = sidecar.series_uid {
        if cand.series_uid.as_deref() != Some(req.as_str()) {
            return false;
        }
    }
    if let Some(req) = sidecar.series_number {
        if cand.series_number != Some(req) {
            return false;
        }
    }
    if let Some(ref req) = sidecar.series_description {
        if cand.series_description.as_deref() != Some(req.as_str()) {
            return false;
        }
    }
    if let (Some(ref req), Some(ref got)) = (&sidecar.protocol_name, &cand.protocol_name) {
        if req != got {
            return false;
        }
    }
    if let Some(req_te) = sidecar.echo_time_ms {
        let Some(got_te) = cand.echo_time_ms else {
            return false;
        };
        if (got_te - req_te).abs() > BIDS_ECHO_TIME_TOLERANCE_MS {
            return false;
        }
    }
    if let (Some(r), Some(c)) = (cand.rows, cand.columns) {
        let same_inplane = (r == sidecar.dims[1] && c == sidecar.dims[0])
            || (r == sidecar.dims[0] && c == sidecar.dims[1]);
        if !same_inplane {
            return false;
        }
    }
    true
}

/// Verify BIDS magnitude/phase provenance for a derived `*_Chimap.nii(.gz)` map against an
/// exported Classic MR directory, enforcing:
/// 1. Single-patient, single-study Classic MR export integrity ([`check_source_directory`]).
/// 2. Exact `sub-` label agreement with DICOM `PatientID`/`PatientName` (preventing cross-patient
///    attachment even when `dcm2niix` omits UIDs).
/// 3. Paired BIDS magnitude/phase NIfTIs with matching 3D grids, valid `EchoTime` &
///    `MagneticFieldStrength`, and verified Classic MR magnitude + phase series in the same
///    `FrameOfReferenceUID` (recognizing both `ImageType` phase markers and QSMxT v9.22.0's
///    `SeriesDescription` phase fallback).
///
/// # Errors
/// Returns [`DicomError::SourceIntegrity`], [`DicomError::Provenance`], [`DicomError::Nifti`],
/// [`DicomError::SymlinkRefused`], or [`DicomError::Io`].
pub fn verify_bids_provenance(
    map_path: &Path,
    bids_dir: &Path,
    export_dir: &Path,
    requested_series_uids: &[String],
) -> Result<VerifiedBidsRun> {
    let integrity = check_source_directory(export_dir, false)?;

    let map_name = map_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| DicomError::Provenance {
            reason: format!("invalid NIfTI map filename '{}'", map_path.display()),
        })?;
    let map_parts = BidsFilenameParts::parse(map_name).ok_or_else(|| DicomError::Provenance {
        reason: format!(
            "map filename '{map_name}' is not a valid BIDS derivative name (expected sub-..._Chimap.nii[.gz])"
        ),
    })?;
    if map_parts.suffix != "Chimap" {
        return Err(DicomError::Provenance {
            reason: format!(
                "BIDS provenance verification requires a *_Chimap.nii[.gz] derivative, got '{map_name}'"
            ),
        });
    }

    let export_sub = qsmxt_subject_label(
        integrity.patient_id.as_deref(),
        integrity.patient_name.as_deref(),
    );
    if export_sub != map_parts.sub {
        return Err(DicomError::Provenance {
            reason: format!(
                "BIDS subject sub-{} does not match DICOM export subject sub-{export_sub} under '{}'; refusing cross-patient conversion",
                map_parts.sub,
                export_dir.display()
            ),
        });
    }

    let mut anat_dir = bids_dir.join(format!("sub-{}", map_parts.sub));
    if let Some(ref ses) = map_parts.ses {
        anat_dir = anat_dir.join(format!("ses-{ses}"));
    }
    anat_dir = anat_dir.join("anat");
    if !anat_dir.is_dir() {
        return Err(DicomError::Provenance {
            reason: format!(
                "expected BIDS anat directory '{}' for '{}'",
                anat_dir.display(),
                map_path.display()
            ),
        });
    }

    let mut entries = fs::read_dir(&anat_dir)
        .map_err(|source| DicomError::Io {
            action: "reading BIDS anat directory",
            path: anat_dir.clone(),
            source,
        })?
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(|source| DicomError::Io {
            action: "listing BIDS anat directory",
            path: anat_dir.clone(),
            source,
        })?;
    entries.sort_by_key(|e| e.path());

    let mut mag_jsons: BTreeMap<String, PathBuf> = BTreeMap::new();
    for entry in entries {
        let path = entry.path();
        if entry
            .file_type()
            .map_err(|source| DicomError::Io {
                action: "inspecting BIDS entry",
                path: path.clone(),
                source,
            })?
            .is_symlink()
        {
            return Err(DicomError::SymlinkRefused { path });
        }
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with(".json") {
            continue;
        }
        let Some(parts) = BidsFilenameParts::parse(name) else {
            continue;
        };
        if parts.matches_run(&map_parts) && parts.part.as_deref() == Some("mag") {
            mag_jsons.insert(parts.stem, path);
        }
    }

    let mut pairs: Vec<(SidecarMeta, SidecarMeta)> = Vec::new();
    for (mag_stem, mag_json) in mag_jsons {
        let phase_stem = mag_stem.replacen("_part-mag_", "_part-phase_", 1);
        if phase_stem == mag_stem {
            continue;
        }
        let mut phase_niftis = Vec::new();
        for ext in [".nii.gz", ".nii"] {
            let p = anat_dir.join(format!("{phase_stem}{ext}"));
            if p.is_file() {
                phase_niftis.push((p, ext));
            }
        }
        if phase_niftis.len() > 1 {
            return Err(DicomError::Provenance {
                reason: format!(
                    "ambiguous paired BIDS phase NIfTI for '{phase_stem}' under '{}' (both .nii and .nii.gz exist)",
                    anat_dir.display()
                ),
            });
        }
        let Some((phase_nii, ext)) = phase_niftis.into_iter().next() else {
            continue;
        };
        let mag_nii = anat_dir.join(format!("{mag_stem}{ext}"));
        if !mag_nii.is_file() {
            return Err(DicomError::Provenance {
                reason: format!(
                    "missing companion BIDS magnitude NIfTI '{}' for '{}'",
                    mag_nii.display(),
                    phase_nii.display()
                ),
            });
        }
        let mag_grid = read_nifti_grid_spec(&mag_nii)?;
        let phase_grid = read_nifti_grid_spec(&phase_nii)?;
        if !nifti_grids_match(&mag_grid, &phase_grid) {
            return Err(DicomError::Provenance {
                reason: format!(
                    "BIDS phase NIfTI '{}' voxel grid disagrees with '{}'",
                    phase_nii.display(),
                    mag_nii.display()
                ),
            });
        }
        let phase_json = anat_dir.join(format!("{phase_stem}.json"));
        let mut mag_meta = parse_sidecar_json(&mag_json, mag_grid.dims, false)?;
        let phase_meta = parse_sidecar_json(&phase_json, phase_grid.dims, true)?;
        if let (Some(ms), Some(ps)) = (
            mag_meta.study_uid.as_deref(),
            phase_meta.study_uid.as_deref(),
        ) {
            if ms != ps {
                return Err(DicomError::Provenance {
                    reason: format!(
                        "conflicting StudyInstanceUID between '{}' ({ms}) and '{}' ({ps})",
                        mag_json.display(),
                        phase_json.display()
                    ),
                });
            }
        }
        match (mag_meta.echo_time_ms, phase_meta.echo_time_ms) {
            (Some(m_te), Some(p_te)) if (m_te - p_te).abs() > BIDS_ECHO_TIME_TOLERANCE_MS => {
                return Err(DicomError::Provenance {
                    reason: format!(
                        "conflicting EchoTime between '{}' ({m_te} ms) and '{}' ({p_te} ms)",
                        mag_json.display(),
                        phase_json.display()
                    ),
                });
            }
            (None, Some(p_te)) => mag_meta.echo_time_ms = Some(p_te),
            _ => {}
        }
        pairs.push((mag_meta, phase_meta));
    }

    if pairs.is_empty() {
        return Err(DicomError::Provenance {
            reason: format!(
                "no paired BIDS magnitude/phase source files found under '{}' for '{}'",
                anat_dir.display(),
                map_path.display()
            ),
        });
    }

    // Collect Classic MR magnitude & phase candidates from export_dir.
    let mut mag_cands = Vec::new();
    let mut phase_cands = Vec::new();
    let mut pending = vec![export_dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir)
            .map_err(|source| DicomError::Io {
                action: "reading export directory",
                path: dir.clone(),
                source,
            })?
            .collect::<std::io::Result<Vec<_>>>()
            .map_err(|source| DicomError::Io {
                action: "listing export directory",
                path: dir.clone(),
                source,
            })?
        {
            let path = entry.path();
            let ft = entry.file_type().map_err(|source| DicomError::Io {
                action: "inspecting export entry",
                path: path.clone(),
                source,
            })?;
            if ft.is_symlink() {
                return Err(DicomError::SymlinkRefused { path });
            }
            if ft.is_dir() {
                pending.push(path);
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            let Ok(obj) = open_file(&path) else {
                continue;
            };
            if read_trimmed_str(&obj, tags::SOP_CLASS_UID).as_deref()
                != Some(CLASSIC_MR_IMAGE_STORAGE)
                || obj.element(tags::PIXEL_DATA).is_err()
            {
                continue;
            }
            let image_type = normalize_image_type(&obj);
            let series_description = read_trimmed_str(&obj, tags::SERIES_DESCRIPTION);
            let is_mag = is_magnitude_image_type(image_type.as_deref());
            let is_phase =
                !is_mag && is_phase_candidate(image_type.as_deref(), series_description.as_deref());
            if !is_mag && !is_phase {
                continue;
            }
            let summary = ExportMrSummary {
                study_uid: read_trimmed_str(&obj, tags::STUDY_INSTANCE_UID),
                series_uid: read_trimmed_str(&obj, tags::SERIES_INSTANCE_UID),
                series_number: read_trimmed_str(&obj, tags::SERIES_NUMBER)
                    .and_then(|s| s.parse::<i64>().ok()),
                series_description,
                protocol_name: read_trimmed_str(&obj, tags::PROTOCOL_NAME),
                frame_of_reference_uid: read_trimmed_str(&obj, tags::FRAME_OF_REFERENCE_UID),
                echo_time_ms: read_trimmed_str(&obj, tags::ECHO_TIME)
                    .and_then(|s| s.parse::<f64>().ok())
                    .filter(|v| v.is_finite()),
                rows: obj
                    .element(tags::ROWS)
                    .ok()
                    .and_then(|e| e.to_int::<u16>().ok())
                    .map(usize::from),
                columns: obj
                    .element(tags::COLUMNS)
                    .ok()
                    .and_then(|e| e.to_int::<u16>().ok())
                    .map(usize::from),
            };
            if is_mag {
                mag_cands.push(summary);
            } else {
                phase_cands.push(summary);
            }
        }
    }

    let allowlist: BTreeSet<&str> = requested_series_uids
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let allowlist_has_phase = !allowlist.is_empty()
        && phase_cands.iter().any(|p| {
            p.series_uid
                .as_deref()
                .is_some_and(|u| allowlist.contains(u))
        });

    let mut matched_magnitude_series_uids = BTreeSet::new();
    let mut matched_phase_series_uids = BTreeSet::new();

    for (mag_meta, phase_meta) in &pairs {
        let matched_mags: Vec<&ExportMrSummary> = mag_cands
            .iter()
            .filter(|c| {
                (allowlist.is_empty()
                    || c.series_uid
                        .as_deref()
                        .is_some_and(|u| allowlist.contains(u)))
                    && sidecar_matches_export(mag_meta, c)
            })
            .collect();
        if matched_mags.is_empty() {
            return Err(DicomError::Provenance {
                reason: format!(
                    "no Classic MR magnitude series under '{}' matches BIDS sidecar '{}'",
                    export_dir.display(),
                    mag_meta.json_path.display()
                ),
            });
        }
        let mag_frames: BTreeSet<Option<&str>> = matched_mags
            .iter()
            .map(|c| c.frame_of_reference_uid.as_deref())
            .collect();

        let matched_phases: Vec<&ExportMrSummary> = phase_cands
            .iter()
            .filter(|p| {
                (!allowlist_has_phase
                    || p.series_uid
                        .as_deref()
                        .is_some_and(|u| allowlist.contains(u)))
                    && sidecar_matches_export(phase_meta, p)
                    && mag_frames.contains(&p.frame_of_reference_uid.as_deref())
            })
            .collect();
        if matched_phases.is_empty() {
            return Err(DicomError::Provenance {
                reason: format!(
                    "no Classic MR phase series under '{}' matches paired BIDS phase sidecar '{}' in the same FrameOfReferenceUID",
                    export_dir.display(),
                    phase_meta.json_path.display()
                ),
            });
        }
        for c in matched_mags {
            if let Some(ref uid) = c.series_uid {
                matched_magnitude_series_uids.insert(uid.clone());
            }
        }
        for p in matched_phases {
            if let Some(ref uid) = p.series_uid {
                matched_phase_series_uids.insert(uid.clone());
            }
        }
    }

    Ok(VerifiedBidsRun {
        subject: map_parts.sub,
        matched_magnitude_series_uids,
        matched_phase_series_uids,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use dicom::core::{DataElement, PrimitiveValue, Tag, VR};
    use dicom::dictionary_std::uids;
    use dicom::object::FileMetaTableBuilder;

    fn put_str(obj: &mut InMemDicomObject, tag: Tag, vr: VR, value: &str) {
        obj.put_element(DataElement::new(tag, vr, PrimitiveValue::from(value)));
    }

    struct SliceSpec<'a> {
        study_uid: &'a str,
        series_uid: &'a str,
        frame_uid: &'a str,
        sop_uid: &'a str,
        patient_id: &'a str,
        patient_name: &'a str,
        image_type: &'a str,
        series_number: &'a str,
        series_description: &'a str,
        echo_time_ms: &'a str,
    }

    fn write_mr_file(path: &Path, spec: &SliceSpec<'_>) {
        let mut obj = InMemDicomObject::new_empty();
        put_str(
            &mut obj,
            tags::SOP_CLASS_UID,
            VR::UI,
            CLASSIC_MR_IMAGE_STORAGE,
        );
        put_str(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, spec.sop_uid);
        put_str(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, spec.study_uid);
        put_str(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, spec.series_uid);
        put_str(
            &mut obj,
            tags::FRAME_OF_REFERENCE_UID,
            VR::UI,
            spec.frame_uid,
        );
        put_str(&mut obj, tags::PATIENT_ID, VR::LO, spec.patient_id);
        put_str(&mut obj, tags::PATIENT_NAME, VR::PN, spec.patient_name);
        put_str(&mut obj, tags::IMAGE_TYPE, VR::CS, spec.image_type);
        put_str(&mut obj, tags::SERIES_NUMBER, VR::IS, spec.series_number);
        put_str(
            &mut obj,
            tags::SERIES_DESCRIPTION,
            VR::LO,
            spec.series_description,
        );
        put_str(&mut obj, tags::ECHO_TIME, VR::DS, spec.echo_time_ms);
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
            PrimitiveValue::U16(vec![1, 2, 3, 4].into()),
        ));
        obj.with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                .media_storage_sop_instance_uid(spec.sop_uid),
        )
        .unwrap()
        .write_to_file(path)
        .unwrap();
    }

    fn write_test_nifti(path: &Path) {
        let header = nifti::NiftiHeader {
            sform_code: 1,
            srow_x: [-1.0, 0.0, 0.0, 0.0],
            srow_y: [0.0, -1.0, 0.0, 0.0],
            srow_z: [0.0, 0.0, 2.0, 0.0],
            ..Default::default()
        };
        nifti::writer::WriterOptions::new(path)
            .reference_header(&header)
            .write_nifti(&ndarray::Array3::from_elem((2, 2, 2), 0.01_f32))
            .unwrap();
    }

    #[test]
    fn check_source_directory_accepts_single_patient_with_dicomdir_and_rejects_mixed_or_enhanced() {
        let temp = tempfile::tempdir().unwrap();
        let good = temp.path().join("good");
        fs::create_dir_all(&good).unwrap();
        write_mr_file(
            &good.join("im1.dcm"),
            &SliceSpec {
                study_uid: "2.25.100",
                series_uid: "2.25.101",
                frame_uid: "2.25.102",
                sop_uid: "2.25.103",
                patient_id: "PAT-01",
                patient_name: "DOE^JANE",
                image_type: "ORIGINAL\\PRIMARY\\M_FFE\\M\\FFE",
                series_number: "501",
                series_description: "cs_mffe",
                echo_time_ms: "4.5",
            },
        );
        InMemDicomObject::new_empty()
            .with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(MEDIA_STORAGE_DIRECTORY_STORAGE)
                    .media_storage_sop_instance_uid("2.25.199"),
            )
            .unwrap()
            .write_to_file(good.join("DICOMDIR"))
            .unwrap();

        let summary = check_source_directory(&good, false).unwrap();
        assert_eq!(summary.study_uid, "2.25.100");
        assert_eq!(summary.classic_mr_count, 1);

        // Mixed patient must be rejected.
        write_mr_file(
            &good.join("im2_other_pat.dcm"),
            &SliceSpec {
                study_uid: "2.25.100",
                series_uid: "2.25.101",
                frame_uid: "2.25.102",
                sop_uid: "2.25.104",
                patient_id: "PAT-02",
                patient_name: "OTHER^PAT",
                image_type: "ORIGINAL\\PRIMARY\\M_FFE\\M\\FFE",
                series_number: "501",
                series_description: "cs_mffe",
                echo_time_ms: "4.5",
            },
        );
        assert!(check_source_directory(&good, false)
            .unwrap_err()
            .to_string()
            .contains("conflicting patient identities"));
        fs::remove_file(good.join("im2_other_pat.dcm")).unwrap();

        // Enhanced MR is rejected when allow_enhanced_mr = false, allowed when true.
        let mut enh = InMemDicomObject::new_empty();
        put_str(
            &mut enh,
            tags::SOP_CLASS_UID,
            VR::UI,
            ENHANCED_MR_IMAGE_STORAGE,
        );
        put_str(&mut enh, tags::SOP_INSTANCE_UID, VR::UI, "2.25.105");
        put_str(&mut enh, tags::STUDY_INSTANCE_UID, VR::UI, "2.25.100");
        put_str(&mut enh, tags::SERIES_INSTANCE_UID, VR::UI, "2.25.106");
        put_str(&mut enh, tags::PATIENT_ID, VR::LO, "PAT-01");
        put_str(&mut enh, tags::PATIENT_NAME, VR::PN, "DOE^JANE");
        enh.put_element(DataElement::new(
            tags::PIXEL_DATA,
            VR::OW,
            PrimitiveValue::U16(vec![1, 2, 3, 4].into()),
        ));
        enh.with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                .media_storage_sop_class_uid(ENHANCED_MR_IMAGE_STORAGE)
                .media_storage_sop_instance_uid("2.25.105"),
        )
        .unwrap()
        .write_to_file(good.join("enh.dcm"))
        .unwrap();
        assert!(check_source_directory(&good, false).is_err());
        let with_enh = check_source_directory(&good, true).unwrap();
        assert_eq!(with_enh.enhanced_mr_count, 1);
    }

    #[test]
    fn verify_bids_provenance_enforces_subject_binding_and_supports_description_phase_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let export = temp.path().join("export");
        let bids_anat = temp.path().join("bids").join("sub-PAT01").join("anat");
        fs::create_dir_all(&export).unwrap();
        fs::create_dir_all(&bids_anat).unwrap();

        write_mr_file(
            &export.join("mag.dcm"),
            &SliceSpec {
                study_uid: "2.25.200",
                series_uid: "2.25.201",
                frame_uid: "2.25.202",
                sop_uid: "2.25.203",
                patient_id: "PAT-01",
                patient_name: "DOE^JANE",
                image_type: "ORIGINAL\\PRIMARY\\M_FFE\\M\\FFE",
                series_number: "501",
                series_description: "gre_qsm_mag",
                echo_time_ms: "5.0",
            },
        );
        // Phase DICOM relying on QSMxT v9.22.0 SeriesDescription fallback.
        write_mr_file(
            &export.join("phase.dcm"),
            &SliceSpec {
                study_uid: "2.25.200",
                series_uid: "2.25.204",
                frame_uid: "2.25.202",
                sop_uid: "2.25.205",
                patient_id: "PAT-01",
                patient_name: "DOE^JANE",
                image_type: "ORIGINAL\\PRIMARY\\OTHER",
                series_number: "502",
                series_description: "gre_qsm_phase",
                echo_time_ms: "5.0",
            },
        );
        write_test_nifti(&bids_anat.join("sub-PAT01_acq-gre_echo-1_part-mag_MEGRE.nii"));
        write_test_nifti(&bids_anat.join("sub-PAT01_acq-gre_echo-1_part-phase_MEGRE.nii"));
        fs::write(
            bids_anat.join("sub-PAT01_acq-gre_echo-1_part-mag_MEGRE.json"),
            r#"{"SeriesNumber": 501, "SeriesDescription": "gre_qsm_mag", "EchoTime": 0.005}"#,
        )
        .unwrap();
        fs::write(
            bids_anat.join("sub-PAT01_acq-gre_echo-1_part-phase_MEGRE.json"),
            r#"{"SeriesNumber": 502, "SeriesDescription": "gre_qsm_phase", "EchoTime": 0.005, "MagneticFieldStrength": 3.0}"#,
        )
        .unwrap();

        let map = temp.path().join("sub-PAT01_acq-gre_Chimap.nii");
        write_test_nifti(&map);
        let verified = verify_bids_provenance(
            &map,
            &temp.path().join("bids"),
            &export,
            &["2.25.201".to_string(), "2.25.204".to_string()],
        )
        .unwrap();
        assert_eq!(verified.subject, "PAT01");
        assert!(verified.matched_magnitude_series_uids.contains("2.25.201"));
        assert!(verified.matched_phase_series_uids.contains("2.25.204"));

        // Mismatched BIDS subject MUST be rejected (cross-patient guard).
        let other_map = temp.path().join("sub-OTHERPAT_acq-gre_Chimap.nii");
        write_test_nifti(&other_map);
        assert!(
            verify_bids_provenance(&other_map, &temp.path().join("bids"), &export, &[])
                .unwrap_err()
                .to_string()
                .contains("does not match DICOM export subject")
        );
    }

    #[test]
    fn find_primary_chimaps_ignores_supplementary_desc_outputs() {
        let temp = tempfile::tempdir().unwrap();
        let anat = temp.path().join("sub-01").join("anat");
        fs::create_dir_all(&anat).unwrap();
        let primary = anat.join("sub-01_acq-gre_Chimap.nii");
        let singlepass = anat.join("sub-01_acq-gre_desc-singlepass_Chimap.nii");
        fs::write(&primary, b"a").unwrap();
        fs::write(&singlepass, b"b").unwrap();

        let maps = find_primary_chimaps(temp.path()).unwrap();
        assert_eq!(maps, vec![primary]);
    }

    #[test]
    fn diagnose_dicom_convert_log_detects_overwrites_and_primary_failures() {
        let temp = tempfile::tempdir().unwrap();
        let log = temp.path().join("dicom-convert.log");

        // Valid scanner-style waiver: only Extra blocks failed with no valid DICOM images.
        fs::write(
            &log,
            "  acq-unknown [Extra]\n  acq-csmffe cs_mffe [Magnitude]\n  acq-csmffe cs_mffe [Extra]\n\
             Converting: cs_mffe (200 files)\n  -> sub-01_acq-csmffe_echo-1_part-mag_MEGRE.nii.gz\n\
             Converting:  (2 files)\n  dcm2niix: No valid DICOM images were found\nERROR: dcm2niix failed for : exit code Some(2)\n\
             Converting: cs_mffe (1 files)\n  dcm2niix: No valid DICOM images were found\nERROR: dcm2niix failed for cs_mffe: exit code Some(2)\n",
        )
        .unwrap();
        let ok = diagnose_dicom_convert_log(&log).unwrap();
        assert!(ok.overwritten_outputs.is_empty());
        assert!(ok.is_only_nonimage_extra_failure);

        // Overwritten duplicate BIDS filename (case-insensitive) must reject waiver.
        fs::write(
            &log,
            "  acq-unknown [Extra]\n\
             Converting: cs_mffe (200 files)\n  -> sub-01_acq-csmffe_echo-1_part-mag_MEGRE.nii.gz\n\
             Converting: cs_mffe (200 files)\n  -> SUB-01_acq-csmffe_echo-1_part-mag_MEGRE.nii.gz\n\
             Converting:  (2 files)\n  dcm2niix: No valid DICOM images were found\nERROR: dcm2niix failed for : exit code Some(2)\n",
        )
        .unwrap();
        let dup = diagnose_dicom_convert_log(&log).unwrap();
        assert_eq!(dup.overwritten_outputs.len(), 1);
        assert!(!dup.is_only_nonimage_extra_failure);
    }
}
