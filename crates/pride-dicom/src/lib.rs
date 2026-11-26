//! Unified DICOM engine for Neurodesk applications running under Philips PRIDE.
//!
//! Combines per-slice physical LPS resampling (from `pride_synthseg`), quantitative `u16` +
//! Real World Value Mapping + Philips private scaling (from `qsmxtpride`), Enhanced MR frame
//! normalization, Philips floating-point signal decoding, and a Phase 0 scanner tag probe.

pub mod catalog;
pub mod encode;
pub mod grid;
pub mod philips;
pub mod probe;
pub mod writer;

use std::path::PathBuf;

use thiserror::Error;

/// DICOM Classic MR Image Storage SOP Class UID.
pub const CLASSIC_MR_IMAGE_STORAGE: &str = "1.2.840.10008.5.1.4.1.1.4";
/// DICOM Enhanced MR Image Storage SOP Class UID.
pub const ENHANCED_MR_IMAGE_STORAGE: &str = "1.2.840.10008.5.1.4.1.1.4.1";
/// UUID-derived DICOM UID root (`2.25.<u128>`).
pub const DICOM_UID_ROOT: &str = "2.25";

/// Typed error surface for `pride-dicom`.
#[derive(Debug, Error)]
pub enum DicomError {
    /// Symbolic link refused inside a DICOM directory.
    #[error("refusing symbolic link in DICOM directory: '{path}'")]
    SymlinkRefused { path: PathBuf },

    /// Failed to read or parse a DICOM file.
    #[error("reading DICOM file '{path}': {detail}")]
    DicomRead { path: PathBuf, detail: String },

    /// Failed to write a derived DICOM file.
    #[error("writing DICOM file '{path}': {detail}")]
    DicomWrite { path: PathBuf, detail: String },

    /// Required DICOM attribute is missing, empty, or malformed.
    #[error("invalid or missing DICOM attribute {attribute} in '{path}': {detail}")]
    InvalidAttribute {
        path: PathBuf,
        attribute: &'static str,
        detail: String,
    },

    /// Unsupported SOP Class UID.
    #[error("unsupported SOP Class UID '{sop_class}' in '{path}'")]
    UnsupportedSopClass { path: PathBuf, sop_class: String },

    /// Source series geometry failed consistency checks.
    #[error("inconsistent source series geometry: {reason}")]
    InvalidGeometry { reason: String },

    /// Failed to read or decode a NIfTI volume.
    #[error("reading NIfTI volume '{path}': {detail}")]
    Nifti { path: PathBuf, detail: String },

    /// Quantitative rescaling error (non-finite or non-positive scale).
    #[error("quantitative scaling error: {reason}")]
    Scaling { reason: String },

    /// Refusing to write into a non-empty output directory or overwrite existing files.
    #[error("refusing to write into non-empty output directory '{path}'")]
    OutputNotEmpty { path: PathBuf },

    /// Filesystem I/O failure.
    #[error("{action} '{path}': {source}")]
    Io {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Convenience result alias for `pride-dicom`.
pub type Result<T> = std::result::Result<T, DicomError>;
