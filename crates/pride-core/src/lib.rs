//! Core Philips PRIDE runtime contract shared across all Neurodesk PRIDE packages.
//!
//! This crate owns argument validation, declarative `app.toml` manifest loading, PRIDE XML
//! generation, isolated job workspace management, subprocess log capture, and atomic
//! multi-series DICOM publication.

pub mod args;
pub mod manifest;
pub mod paths;
pub mod process;
pub mod publish;
pub mod roles;
pub mod scanner_descriptor;

use std::path::PathBuf;

use thiserror::Error;

/// Default PRIDE input series root on Philips scanner consoles.
pub const DEFAULT_PRIDE_INPUT_ROOT: &str = r"G:\Pride\PrideInternalInputseries";
/// Default PRIDE output series root on Philips scanner consoles.
pub const DEFAULT_PRIDE_OUTPUT_ROOT: &str = r"G:\Pride\PrideInternalOutputseries";
/// Default Philips PRIDE DICOM import/export utility path (R11.1+ / R12.2.2+ Mipnet91x64).
pub const DEFAULT_PRIDE_EXPORTER: &str =
    r"C:\Program Files (x86)\PMS\Mipnet91x64\PrideImportExport_win_cs.exe";
/// Fallback standalone Philips PRIDE import/export utility paths used on R12.2.0 consoles
/// where `Mipnet91x64` ships only `pridexmlleacher_win_cs.exe`.
pub const FALLBACK_PRIDE_EXPORTERS: &[&str] = &[
    r"G:\Pride\Tools\PrideImportExport\PrideImportExport_win_cs.exe",
    r"E:\Research\Pride\Tools\PrideImportExport\PrideImportExport_win_cs.exe",
];
/// Environment variable permitting a site-level override of the Philips PRIDE exporter path
/// outside the `PACKAGE-MANIFEST.txt`-pinned installation directory.
pub const PRIDE_EXPORTER_ENV_VAR: &str = "PRIDE_EXPORTER";
/// Maximum allowed PRIDE job GUID length (matches `perl/pride-launch.pl`).
pub const MAX_GUID_LEN: usize = 64;

/// Typed error surface for `pride-core`.
#[derive(Debug, Error)]
pub enum PrideError {
    /// Invalid PRIDE job GUID.
    #[error("invalid PRIDE job GUID '{value}': expected 1..=64 ASCII alphanumeric, '_' or '-' characters")]
    InvalidGuid { value: String },

    /// Invalid DICOM SeriesInstanceUID or comma-separated UID list.
    #[error("invalid SeriesInstanceUID list '{value}': expected comma-separated numeric OIDs with no spaces")]
    InvalidSeriesUidList { value: String },

    /// Duplicate DICOM SeriesInstanceUID in comma-separated UID list.
    #[error("duplicate SeriesInstanceUID '{uid}' in PRIDE invocation")]
    DuplicateSeriesUid { uid: String },

    /// Invalid `key=value` command argument forwarded from PRIDE XML.
    #[error("invalid command argument '{raw}': expected name=value")]
    InvalidCommandOption { raw: String },

    /// Duplicate option key in command arguments.
    #[error("duplicate command option '{key}'")]
    DuplicateOption { key: String },

    /// Unknown or disallowed option key.
    #[error("unsupported command option '{key}' for app '{app}'")]
    UnknownOption { app: String, key: String },

    /// Series count does not satisfy manifest bounds.
    #[error("app '{app}' expects between {min} and {max} series, got {actual}")]
    SeriesCountOutOfBounds {
        app: String,
        min: usize,
        max: usize,
        actual: usize,
    },

    /// Exported series could not be unambiguously assigned one-to-one to declared input roles.
    #[error("input series role assignment failed: {reason}")]
    RoleAssignment { reason: String },

    /// Manifest file failed to parse or failed semantic validation.
    #[error("invalid app manifest {path}: {reason}")]
    InvalidManifest { path: PathBuf, reason: String },

    /// PRIDE XML configuration drifted from `app.toml`.
    #[error(
        "PRIDE XML {path} is out of sync with app manifest; regenerate with `pride-runner gen-xml`"
    )]
    XmlDrift { path: PathBuf },

    /// Refusing to overwrite or reuse an existing workspace or non-empty output directory.
    #[error("refusing to proceed because {kind} '{path}' already exists or is non-empty")]
    DirectoryNotClean { kind: &'static str, path: PathBuf },

    /// Refusing to follow a symbolic link inside input, work, or derived directories.
    #[error("refusing symbolic link at '{path}'")]
    SymlinkRefused { path: PathBuf },

    /// Expected exactly one `DICOM_<id>` export subdirectory after calling the exporter.
    #[error("expected exactly one DICOM_<id> export directory under '{root}', found {found}")]
    UnexpectedExportCount { root: PathBuf, found: usize },

    /// Export produced zero or more `DICOM_<id>` subdirectories than requested series in legacy mode.
    #[error("expected between 1 and {max_expected} DICOM_<id> export directories under '{root}', found {found}")]
    UnexpectedExportSet {
        root: PathBuf,
        max_expected: usize,
        found: usize,
    },

    /// No usable Philips PRIDE exporter executable was found at explicit or default paths.
    #[error("PRIDE exporter not found (searched: {searched}); set {env_var} or pass --exporter", searched = format_path_list(searched), env_var = PRIDE_EXPORTER_ENV_VAR)]
    ExporterNotFound { searched: Vec<PathBuf> },

    /// Invalid explicit `--exporter` or `PRIDE_EXPORTER` override value.
    #[error("invalid PRIDE exporter override '{value}': {reason}")]
    InvalidExporterOverride { value: String, reason: String },

    /// Required binary, model, or configuration file is missing.
    #[error("required asset not found: '{path}'")]
    MissingAsset { path: PathBuf },

    /// Child process failed to start (e.g. missing binary or `noexec` mount).
    #[error("failed to start command '{program}': {source}")]
    ProcessStart {
        program: String,
        #[source]
        source: std::io::Error,
    },

    /// Child process returned a non-zero exit status.
    #[error("command '{program}' failed: {detail}")]
    ProcessFailed { program: String, detail: String },

    /// Child process exceeded its wall-clock timeout and was terminated.
    #[error(
        "command '{program}' timed out after {timeout_secs}s and was terminated; see '{log_path}'"
    )]
    ProcessTimedOut {
        program: String,
        timeout_secs: u64,
        log_path: PathBuf,
    },

    /// No derived DICOM files were staged before publication.
    #[error("no derived DICOM files found under '{dir}'")]
    NoDerivedDicoms { dir: PathBuf },

    /// Copied derived DICOM file size did not match its staged original.
    #[error("published DICOM size mismatch for '{destination}': expected {expected} bytes, got {actual}")]
    PublishSizeMismatch {
        destination: PathBuf,
        expected: u64,
        actual: u64,
    },

    /// Pre-exposure validation of staged derived DICOM files failed.
    #[error("staged derived DICOM failed validation before publication: {detail}")]
    PublishValidationFailed { detail: String },

    /// Filesystem I/O failure with path context.
    #[error("{action} '{path}': {source}")]
    Io {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Convenience result alias for `pride-core`.
pub type Result<T> = std::result::Result<T, PrideError>;

fn format_path_list(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}
