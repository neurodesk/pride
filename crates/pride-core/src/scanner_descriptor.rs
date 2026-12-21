//! Upstream `neurodesk/webapps` `scanner.json` descriptor, Ed25519 catalog verification,
//! and safe drop-in ZIP archive installation for Philips PRIDE.
//!
//! Matches `neurodesk/webapps` `packages/desktop/schemas/scanner-descriptor.schema.json`
//! and `scripts/scanner-catalog.mjs` byte-for-byte.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zip::ZipArchive;

use crate::manifest::{
    is_bundle_confined_relative_path, is_valid_option_token, is_valid_sha256_hex, sha256_reader,
    AppManifest, BoolOptionArgs, InputRoleSpec, InputSpec, OptionSpec, OutputEncodingKind,
    OutputSeriesSpec, PackagingSpec, PinnedAsset, PridePackageSpec, RuntimeTier, SelfCheckSpec,
    TimingSource, WebappArchiveLayout, WebappExtraOutputSpec, WebappGridCheck, WebappGridMode,
    WebappOutputSpec, WebappPipelineSpec,
};
use crate::{PrideError, Result};

/// Supported `scanner.json` schema version.
pub const SCANNER_DESCRIPTOR_SCHEMA_VERSION: u32 = 1;

/// Supported `scanner-catalog.json` schema version.
pub const SCANNER_CATALOG_SCHEMA_VERSION: u32 = 1;

/// Default pinned production `neurodesk/webapps` Ed25519 signing key identifier.
pub const PINNED_SCANNER_CATALOG_KEY_ID: &str = "neurodesk-scanner-2026";

/// Default pinned production `neurodesk/webapps` Ed25519 SPKI PEM public key
/// (`registry/scanner-catalog.pub.pem`, raw key `cae27bc40722e9214075cf54ae102fac53dda290b167517a564913f510f5edd4`).
pub const PINNED_SCANNER_CATALOG_PUBKEY_PEM: &str = "\
-----BEGIN PUBLIC KEY-----\n\
MCowBQYDK2VwAyEAyuJ7xAci6SFAdc9UrhAvrFPdopCxZ1F6VkkT9RD17dQ=\n\
-----END PUBLIC KEY-----\n";

/// Maximum uncompressed bytes extracted from a single `webapps` CLI archive (4 GiB).
pub const MAX_ARCHIVE_UNCOMPRESSED_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Maximum number of file entries allowed in a single `webapps` CLI archive.
pub const MAX_ARCHIVE_FILES: usize = 50_000;

/// DER SubjectPublicKeyInfo prefix for raw 32-byte Ed25519 public keys (RFC 8410).
const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

/// Input role declaration inside `scanner.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScannerInput {
    /// Logical role identifier (e.g. `image`, `t1w`, `flair`, `bval`).
    pub role: String,
    /// Input kind (`volume` for selectable DICOM series, `sidecar` for dcm2niix-derived files).
    #[serde(default)]
    pub kind: Option<String>,
    /// Whether this input role is required.
    pub required: bool,
    /// Input type (`file` or `files`).
    #[serde(rename = "type", default)]
    pub input_type: String,
    /// Accepted input formats (e.g. `["nifti"]`).
    #[serde(default)]
    pub formats: Vec<String>,
    /// Short human-readable explanation.
    #[serde(default)]
    pub description: String,
    /// Whether Enhanced MR input is accepted.
    #[serde(default = "default_true")]
    pub allow_enhanced_mr: bool,
    /// Minimum distinct contrast groups required.
    #[serde(default = "default_one")]
    pub min_contrasts: usize,
    /// Optional modality hint (e.g. `T1w`, `FLAIR`).
    #[serde(default)]
    pub modality_hint: Option<String>,
}

/// Option parameter declaration inside `scanner.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScannerOption {
    /// Option identifier interpolated via `{opt:<name>}` or `invocation.optionArgs`.
    pub name: String,
    /// Parameter type (`string`, `number`, `integer`, `boolean`).
    #[serde(rename = "type")]
    pub opt_type: String,
    /// Short human-readable explanation.
    #[serde(default)]
    pub description: String,
    /// Allowed enum values (strings, numbers, or booleans from JSON).
    #[serde(rename = "enum", default)]
    pub enum_values: Vec<serde_json::Value>,
    /// Optional numeric minimum.
    #[serde(default)]
    pub minimum: Option<f64>,
    /// Optional numeric maximum.
    #[serde(default)]
    pub maximum: Option<f64>,
    /// Default value serialized as JSON.
    #[serde(default)]
    pub default: Option<serde_json::Value>,
}

/// Output artifact declaration inside `scanner.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScannerOutput {
    /// Logical artifact role emitted in `--report <file>`.
    pub role: String,
    /// Semantic DICOM encoding profile (`label-map`, `intensity-image`, `quantitative-map`, `dwi-4d`, `qc-report`).
    pub encoding: String,
    /// Media type (e.g. `application/gzip`, `application/json`).
    #[serde(default)]
    pub media_type: Option<String>,
    /// Output coordinate space (`input`, `subject-1mm`).
    #[serde(default)]
    pub space: Option<String>,
    /// Derived DICOM `SeriesDescription` (1..=64 chars).
    pub series_description: String,
    /// Optional derived DICOM `ImageType`.
    #[serde(default)]
    pub image_type: Option<String>,
    /// Derived DICOM `DerivationDescription`.
    pub derivation_description: String,
    /// Optional UCUM unit code (required for `quantitative-map`).
    #[serde(default)]
    pub ucum_unit: Option<String>,
    /// Output DICOM geometry mode (`source-slices`, `nifti-grid`, `none`).
    #[serde(default = "default_grid_mode")]
    pub grid_mode: String,
    /// Input-to-output NIfTI grid verification policy (`exact-input`, `none`).
    #[serde(default = "default_grid_check")]
    pub grid_check: String,
    /// Minimum physical LPS in-bounds percentage (`1..=100`).
    #[serde(default = "default_min_in_bounds")]
    pub min_in_bounds_percent: u8,
    /// Whether at least one non-zero voxel is required before publishing.
    #[serde(default = "default_true")]
    pub require_nonzero_voxels: bool,
    /// Whether an empty mask is scientifically valid (e.g. healthy lesion scan).
    #[serde(default)]
    pub allow_empty_mask: bool,
    /// Whether this output is required.
    #[serde(default = "default_true")]
    pub required: bool,
}

/// Closed-grammar CLI invocation template inside `scanner.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScannerInvocation {
    /// Argument vector with closed placeholders (`{input:<role>}`, `{output_dir}`, `{output_file}`, `{report}`, `{opt:<name>}`, `{threads}`).
    pub args: Vec<String>,
    /// Optional argument fragments appended when an optional input role is supplied.
    #[serde(default)]
    pub optional_args: BTreeMap<String, Vec<String>>,
    /// Optional per-option CLI flag templates (array or `{ "true": [...], "false": [...] }`).
    #[serde(default)]
    pub option_args: BTreeMap<String, serde_json::Value>,
    /// Wall-clock timeout in seconds (`1..=86400`).
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    /// Required scanner adapter capabilities (`input.3d-nifti`, `input.4d-dwi`, `input.bval`, `output.nifti-grid`, `output.qc-report`, ...).
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Structured report flag name (e.g. `--report`).
    #[serde(default = "default_report_flag")]
    pub report_flag: String,
}

/// Preflight self-check metadata inside `scanner.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScannerSelfCheck {
    /// Arguments passed to the entry executable during self-check (e.g. `["self-check"]`).
    pub args: Vec<String>,
    /// Minimum free host RAM (MiB) required before running.
    #[serde(rename = "minFreeRamMiB", default = "default_min_free_ram_mib")]
    pub min_free_ram_mib: u64,
}

/// Root `scanner.json` run contract stamped into every `neurodesk/webapps` CLI archive.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScannerDescriptor {
    /// Schema version (must equal `1`).
    pub schema_version: u32,
    /// Machine-safe app identifier (e.g. `n4`, `bison`, `white-matter-lesions`).
    pub app: String,
    /// Default automation operation name.
    #[serde(default)]
    pub operation: Option<String>,
    /// App version (`MAJOR.MINOR.YYYYMMDD` or `MAJOR.MINOR.PATCH`).
    pub version: String,
    /// Target platform (`windows-x64`, `linux-x64`, `macos-arm64`).
    pub target: String,
    /// Archive-confined relative path to the entry executable (e.g. `n4.exe`).
    pub executable: String,
    /// Archive extraction layout (`single-top-dir` or `flat`).
    #[serde(default = "default_archive_layout")]
    pub archive_layout: String,
    /// Human-readable display name (e.g. `N4 Bias Correction`).
    pub display_name: String,
    /// Short human-readable description.
    pub description: String,
    /// Required archive-confined notice/license relative paths.
    #[serde(default)]
    pub notices: Vec<String>,
    /// Preflight self-check settings.
    pub self_check: ScannerSelfCheck,
    /// CLI invocation specification.
    pub invocation: ScannerInvocation,
    /// Input role declarations.
    pub inputs: Vec<ScannerInput>,
    /// Runtime options.
    #[serde(default)]
    pub options: Vec<ScannerOption>,
    /// Semantic output declarations.
    pub outputs: Vec<ScannerOutput>,
}

/// Site-specific role hint entry in `site-config.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SiteRoleHints {
    /// Substrings matched against `SeriesDescription` / `ProtocolName`.
    #[serde(default)]
    pub description_hints: Vec<String>,
    /// Substrings disqualifying a series from this role.
    #[serde(default)]
    pub exclude_hints: Vec<String>,
    /// Explicit DICOM timing attribute for multi-contrast series.
    #[serde(default)]
    pub timing_source: Option<TimingSource>,
}

/// Optional per-hospital site configuration carrying vendor/protocol series naming hints.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScannerSiteConfig {
    /// Per-app (`app_id -> role_id -> hints`) overrides.
    #[serde(default)]
    pub apps: BTreeMap<String, BTreeMap<String, SiteRoleHints>>,
    /// Global fallback role hints (`role_id -> hints`).
    #[serde(default)]
    pub roles: BTreeMap<String, SiteRoleHints>,
}

/// JSON signature envelope written by `neurodesk/webapps` `scripts/scanner-catalog.mjs sign`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScannerSignatureEnvelope {
    /// Envelope schema version (`1`).
    pub schema_version: u32,
    /// Signature algorithm (`"ed25519"`).
    pub algorithm: String,
    /// Signing key identifier (must match `ScannerCatalog.key_id` when present).
    #[serde(default)]
    pub key_id: Option<String>,
    /// Base64-encoded 64-byte Ed25519 signature over the canonical `scanner-catalog.json` bytes.
    pub signature: String,
}

/// One platform archive entry in the signed external `scanner-catalog.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScannerCatalogArchive {
    /// Platform target (`windows-x64`, `linux-x64`, `macos-arm64`).
    pub target: String,
    /// App version string for this archive.
    #[serde(default)]
    pub version: Option<String>,
    /// Archive download URL.
    #[serde(default)]
    pub url: Option<String>,
    /// Expected lowercase hex SHA-256 of the archive file.
    pub sha256: String,
    /// Archive size in bytes.
    #[serde(default)]
    pub bytes: Option<u64>,
    /// Optional expected lowercase hex SHA-256 of the embedded `scanner.json`.
    #[serde(default)]
    pub descriptor_sha256: Option<String>,
}

/// Per-app entry in the signed external `scanner-catalog.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScannerCatalogApp {
    /// Optional top-level app version string (legacy; `webapps` puts `version` on each archive).
    #[serde(default)]
    pub version: Option<String>,
    /// Expected SHA-256 of the canonical `scanner.json` descriptor.
    #[serde(default)]
    pub descriptor_sha256: Option<String>,
    /// Platform archive records published for this app.
    #[serde(default)]
    pub archives: Vec<ScannerCatalogArchive>,
}

/// Signed external `scanner-catalog.json` published by `neurodesk/webapps`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScannerCatalog {
    /// Catalog schema version (`1`).
    pub schema_version: u32,
    /// Signing key identifier matching the `.sig` envelope.
    #[serde(default)]
    pub key_id: Option<String>,
    /// UTC generation timestamp.
    #[serde(default)]
    pub generated_at: Option<String>,
    /// App entries keyed by app ID.
    pub apps: BTreeMap<String, ScannerCatalogApp>,
}

/// Result returned by [`install_webapp_archive`].
#[derive(Debug, Clone, PartialEq)]
pub struct InstalledWebapp {
    /// Validated upstream `scanner.json` descriptor.
    pub descriptor: ScannerDescriptor,
    /// Directory where the untouched upstream archive contents were installed.
    pub app_dir: PathBuf,
    /// Derived [`AppManifest`] ready for PRIDE XML generation, self-check, and execution.
    pub manifest: AppManifest,
    /// Number of upstream files verified against `manifest.json`.
    pub verified_file_count: usize,
    /// Lowercase SHA-256 digest of the installed archive file.
    pub archive_sha256: String,
}

const VALID_CAPABILITIES: &[&str] = &[
    "input.3d-nifti",
    "input.4d-dwi",
    "input.bval",
    "input.bvec",
    "input.json-sidecar",
    "output.nifti-grid",
    "output.qc-report",
];

const fn default_true() -> bool {
    true
}

const fn default_one() -> usize {
    1
}

const fn default_min_free_ram_mib() -> u64 {
    1024
}

const fn default_timeout_secs() -> u64 {
    1800
}

fn default_grid_mode() -> String {
    "source-slices".to_string()
}

fn default_grid_check() -> String {
    "exact-input".to_string()
}

fn default_archive_layout() -> String {
    "single-top-dir".to_string()
}

fn default_report_flag() -> String {
    "--report".to_string()
}

const fn default_min_in_bounds() -> u8 {
    50
}

impl ScannerSiteConfig {
    /// Load a JSON site configuration file from disk.
    ///
    /// # Errors
    /// Returns [`PrideError::Io`] or [`PrideError::InvalidManifest`].
    pub fn load(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path).map_err(|source| PrideError::Io {
            action: "reading scanner site config",
            path: path.to_path_buf(),
            source,
        })?;
        serde_json::from_str(&raw).map_err(|err| PrideError::InvalidManifest {
            path: path.to_path_buf(),
            reason: format!("invalid site config JSON: {err}"),
        })
    }

    /// Look up role hints for `(app_id, role_id)`, falling back to global `roles`.
    #[must_use]
    pub fn hints_for(&self, app_id: &str, role_id: &str) -> Option<&SiteRoleHints> {
        self.apps
            .get(app_id)
            .and_then(|roles| roles.get(role_id))
            .or_else(|| self.roles.get(role_id))
    }
}

fn validate_placeholder_token(
    token: &str,
    where_ctx: &str,
    input_roles: &BTreeSet<&str>,
    option_names: &BTreeSet<&str>,
    path: &Path,
) -> Result<()> {
    let fail = |reason: String| PrideError::InvalidManifest {
        path: path.to_path_buf(),
        reason,
    };
    if token.is_empty() {
        return Err(fail(format!("{where_ctx}: argv token must not be empty")));
    }
    let mut rest = token;
    while let Some(open_idx) = rest.find('{') {
        let before = &rest[..open_idx];
        if before.contains('}') {
            return Err(fail(format!(
                "{where_ctx}: unbalanced braces in token '{token}'"
            )));
        }
        let after_open = &rest[open_idx + 1..];
        let Some(close_idx) = after_open.find('}') else {
            return Err(fail(format!(
                "{where_ctx}: unbalanced braces in token '{token}'"
            )));
        };
        let key = &after_open[..close_idx];
        if key.contains('{') {
            return Err(fail(format!(
                "{where_ctx}: nested braces in token '{token}'"
            )));
        }
        if key == "output_dir" || key == "output_file" || key == "report" || key == "threads" {
            // Valid built-in placeholder.
        } else if let Some(role) = key.strip_prefix("input:") {
            if !input_roles.contains(role) {
                return Err(fail(format!(
                    "{where_ctx}: unknown input placeholder '{{{key}}}'"
                )));
            }
        } else if let Some(opt) = key.strip_prefix("opt:") {
            if !option_names.contains(opt) {
                return Err(fail(format!(
                    "{where_ctx}: unknown option placeholder '{{{key}}}'"
                )));
            }
        } else {
            return Err(fail(format!(
                "{where_ctx}: disallowed placeholder '{{{key}}}'"
            )));
        }
        rest = &after_open[close_idx + 1..];
    }
    if rest.contains('}') {
        return Err(fail(format!(
            "{where_ctx}: unbalanced braces in token '{token}'"
        )));
    }
    Ok(())
}

impl ScannerDescriptor {
    /// Read and validate a `scanner.json` file from disk.
    ///
    /// # Errors
    /// Returns [`PrideError::Io`] or [`PrideError::InvalidManifest`].
    pub fn load(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path).map_err(|source| PrideError::Io {
            action: "reading scanner.json descriptor",
            path: path.to_path_buf(),
            source,
        })?;
        let desc: Self = serde_json::from_str(&raw).map_err(|err| PrideError::InvalidManifest {
            path: path.to_path_buf(),
            reason: format!("invalid scanner.json: {err}"),
        })?;
        desc.validate(path)?;
        Ok(desc)
    }

    /// Validate all security and semantic invariants of `scanner.json`.
    ///
    /// # Errors
    /// Returns [`PrideError::InvalidManifest`] if any rule is violated.
    pub fn validate(&self, path: &Path) -> Result<()> {
        let fail = |reason: String| PrideError::InvalidManifest {
            path: path.to_path_buf(),
            reason,
        };
        if self.schema_version != SCANNER_DESCRIPTOR_SCHEMA_VERSION {
            return Err(fail(format!(
                "unsupported scanner.json schemaVersion {} (expected {SCANNER_DESCRIPTOR_SCHEMA_VERSION})",
                self.schema_version
            )));
        }
        if self.app.is_empty()
            || !self
                .app
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            || !self.app.as_bytes()[0].is_ascii_lowercase()
        {
            return Err(fail(format!(
                "invalid scanner.json app id '{}': expected lowercase ASCII [a-z][a-z0-9-]*",
                self.app
            )));
        }
        if !is_valid_version(&self.version) {
            return Err(fail(format!(
                "invalid scanner.json version '{}': expected MAJOR.MINOR.PATCH or MAJOR.MINOR.YYYYMMDD",
                self.version
            )));
        }
        if !matches!(
            self.target.as_str(),
            "windows-x64" | "linux-x64" | "macos-arm64"
        ) {
            return Err(fail(format!(
                "unsupported scanner.json target '{}'",
                self.target
            )));
        }
        if !is_bundle_confined_relative_path(&self.executable) || self.executable.contains('\\') {
            return Err(fail(format!(
                "unsafe scanner.json executable path '{}'",
                self.executable
            )));
        }
        if !matches!(self.archive_layout.as_str(), "single-top-dir" | "flat") {
            return Err(fail(format!(
                "invalid scanner.json archiveLayout '{}'",
                self.archive_layout
            )));
        }
        if self.display_name.trim().is_empty() || self.description.trim().is_empty() {
            return Err(fail(
                "scanner.json displayName and description must not be empty".to_string(),
            ));
        }
        for notice in &self.notices {
            if !is_bundle_confined_relative_path(notice) || notice.contains('\\') {
                return Err(fail(format!(
                    "scanner.json notice path '{notice}' must be an archive-confined relative path"
                )));
            }
        }
        if self.self_check.args.is_empty() || self.self_check.args.iter().any(|a| a.is_empty()) {
            return Err(fail(
                "scanner.json selfCheck.args must be a non-empty string array".to_string(),
            ));
        }
        if self.self_check.min_free_ram_mib == 0 {
            return Err(fail(
                "scanner.json selfCheck.minFreeRamMiB must be > 0".to_string(),
            ));
        }

        if self.inputs.is_empty() {
            return Err(fail(
                "scanner.json must declare at least one input".to_string(),
            ));
        }
        let mut input_roles = BTreeSet::new();
        let mut required_roles = BTreeSet::new();
        for inp in &self.inputs {
            if !is_valid_option_token(&inp.role) {
                return Err(fail(format!(
                    "invalid scanner.json input role '{}'",
                    inp.role
                )));
            }
            if !input_roles.insert(inp.role.as_str()) {
                return Err(fail(format!(
                    "duplicate scanner.json input role '{}'",
                    inp.role
                )));
            }
            if inp.required {
                required_roles.insert(inp.role.as_str());
            }
        }
        if required_roles.is_empty() {
            return Err(fail(
                "scanner.json must declare at least one required input".to_string(),
            ));
        }

        let mut option_names = BTreeSet::new();
        for opt in &self.options {
            if !is_valid_option_token(&opt.name) {
                return Err(fail(format!(
                    "invalid scanner.json option name '{}'",
                    opt.name
                )));
            }
            if !option_names.insert(opt.name.as_str()) {
                return Err(fail(format!(
                    "duplicate scanner.json option '{}'",
                    opt.name
                )));
            }
            if !matches!(
                opt.opt_type.as_str(),
                "string" | "number" | "integer" | "boolean"
            ) {
                return Err(fail(format!(
                    "unsupported scanner.json option type '{}' for '{}'",
                    opt.opt_type, opt.name
                )));
            }
            for raw_val in &opt.enum_values {
                let val = json_scalar_to_string(raw_val);
                if val.is_empty()
                    || crate::manifest::is_flag_like_option_value(&val)
                    || val.chars().any(|c| {
                        c.is_whitespace() || c.is_control() || c == '=' || c == '"' || c == '\''
                    })
                {
                    return Err(fail(format!(
                        "unsafe enum value '{val}' in option '{}'",
                        opt.name
                    )));
                }
            }
        }

        if self.outputs.is_empty() {
            return Err(fail(
                "scanner.json must declare at least one output".to_string(),
            ));
        }
        let mut output_roles = BTreeSet::new();
        for out in &self.outputs {
            if !is_valid_option_token(&out.role) {
                return Err(fail(format!(
                    "invalid scanner.json output role '{}'",
                    out.role
                )));
            }
            if !output_roles.insert(out.role.as_str()) {
                return Err(fail(format!(
                    "duplicate scanner.json output role '{}'",
                    out.role
                )));
            }
            if !matches!(
                out.encoding.as_str(),
                "intensity-image" | "label-map" | "quantitative-map" | "dwi-4d" | "qc-report"
            ) {
                return Err(fail(format!(
                    "invalid scanner.json output encoding '{}' for '{}'",
                    out.encoding, out.role
                )));
            }
            if !matches!(
                out.grid_mode.as_str(),
                "source-slices" | "nifti-grid" | "none"
            ) {
                return Err(fail(format!(
                    "invalid scanner.json gridMode '{}' for '{}'",
                    out.grid_mode, out.role
                )));
            }
            if !matches!(out.grid_check.as_str(), "exact-input" | "none") {
                return Err(fail(format!(
                    "invalid scanner.json gridCheck '{}' for '{}'",
                    out.grid_check, out.role
                )));
            }
            if out.series_description.trim().is_empty() || out.series_description.len() > 64 {
                return Err(fail(format!(
                    "scanner.json output '{}' requires seriesDescription (1..=64 chars)",
                    out.role
                )));
            }
            if out.derivation_description.trim().is_empty() {
                return Err(fail(format!(
                    "scanner.json output '{}' requires derivationDescription",
                    out.role
                )));
            }
            if out.encoding == "quantitative-map"
                && out.ucum_unit.as_deref().unwrap_or("").trim().is_empty()
            {
                return Err(fail(format!(
                    "scanner.json quantitative output '{}' requires ucumUnit",
                    out.role
                )));
            }
            if out.grid_mode != "none" && !(1..=100).contains(&out.min_in_bounds_percent) {
                return Err(fail(format!(
                    "scanner.json output '{}' minInBoundsPercent out of bounds: {}",
                    out.role, out.min_in_bounds_percent
                )));
            }
        }

        if self.invocation.args.is_empty() {
            return Err(fail(
                "scanner.json invocation.args must not be empty".to_string(),
            ));
        }
        for tok in &self.invocation.args {
            validate_placeholder_token(tok, "invocation.args", &input_roles, &option_names, path)?;
        }
        for (role, tokens) in &self.invocation.optional_args {
            if !input_roles.contains(role.as_str()) {
                return Err(fail(format!(
                    "invocation.optionalArgs references unknown input role '{role}'"
                )));
            }
            if tokens.is_empty() {
                return Err(fail(format!(
                    "invocation.optionalArgs.{role} must not be empty"
                )));
            }
            for tok in tokens {
                validate_placeholder_token(
                    tok,
                    &format!("invocation.optionalArgs.{role}"),
                    &input_roles,
                    &option_names,
                    path,
                )?;
            }
        }
        for (opt_name, spec) in &self.invocation.option_args {
            if !option_names.contains(opt_name.as_str()) {
                return Err(fail(format!(
                    "invocation.optionArgs references unknown option '{opt_name}'"
                )));
            }
            if let Some(arr) = spec.as_array() {
                for item in arr {
                    let Some(tok) = item.as_str() else {
                        return Err(fail(format!(
                            "invocation.optionArgs.{opt_name} tokens must be strings"
                        )));
                    };
                    validate_placeholder_token(
                        tok,
                        &format!("invocation.optionArgs.{opt_name}"),
                        &input_roles,
                        &option_names,
                        path,
                    )?;
                }
            } else if let Some(obj) = spec.as_object() {
                for branch in ["true", "false"] {
                    if let Some(val) = obj.get(branch) {
                        let Some(arr) = val.as_array() else {
                            return Err(fail(format!(
                                "invocation.optionArgs.{opt_name}.{branch} must be an array"
                            )));
                        };
                        for item in arr {
                            let Some(tok) = item.as_str() else {
                                return Err(fail(format!(
                                    "invocation.optionArgs.{opt_name}.{branch} tokens must be strings"
                                )));
                            };
                            validate_placeholder_token(
                                tok,
                                &format!("invocation.optionArgs.{opt_name}.{branch}"),
                                &input_roles,
                                &option_names,
                                path,
                            )?;
                        }
                    }
                }
            } else {
                return Err(fail(format!(
                    "invocation.optionArgs.{opt_name} must be an array or boolean branch object"
                )));
            }
        }
        if self.invocation.timeout_secs == 0 || self.invocation.timeout_secs > 86_400 {
            return Err(fail(format!(
                "scanner.json invocation.timeoutSecs must be in 1..=86400, got {}",
                self.invocation.timeout_secs
            )));
        }
        for cap in &self.invocation.capabilities {
            if !VALID_CAPABILITIES.contains(&cap.as_str()) {
                return Err(fail(format!(
                    "scanner.json invalid invocation.capabilities entry '{cap}'"
                )));
            }
        }
        if !self.invocation.report_flag.starts_with("--") || self.invocation.report_flag.len() < 3 {
            return Err(fail(format!(
                "scanner.json invalid invocation.reportFlag '{}'",
                self.invocation.report_flag
            )));
        }
        Ok(())
    }

    /// Derive a validated [`AppManifest`] from this `scanner.json` descriptor, optional site
    /// config, and the bundle-relative paths to the upstream CLI subtree and host `dcm2niix`.
    ///
    /// # Errors
    /// Returns [`PrideError::InvalidManifest`] if conversion or validation fails.
    pub fn to_app_manifest(
        &self,
        descriptor_path: &Path,
        upstream_subdir: Option<&str>,
        dcm2niix_rel_path: &str,
        site_config: Option<&ScannerSiteConfig>,
    ) -> Result<AppManifest> {
        self.validate(descriptor_path)?;

        let prefix_rel = |rel: &str| -> String {
            match upstream_subdir {
                Some(sub) if !sub.is_empty() => format!("{sub}/{rel}"),
                _ => rel.to_string(),
            }
        };

        let allow_4d_dwi = self
            .invocation
            .capabilities
            .iter()
            .any(|c| c == "input.4d-dwi");

        // Filter out non-series sidecar roles (`kind == "sidecar"`, or non-volume types like
        // `neuro:gradients` / `neuro:metadata`, or legacy `bval`/`bvec`/`sidecar` names).
        let is_sidecar_input = |inp: &ScannerInput| -> bool {
            if inp.kind.as_deref() == Some("sidecar") {
                return true;
            }
            if !inp.input_type.is_empty()
                && inp.input_type != "neuro:volume"
                && inp.input_type != "file"
                && inp.input_type != "files"
            {
                return true;
            }
            matches!(inp.role.as_str(), "bval" | "bvec" | "sidecar" | "json")
        };
        let series_inputs: Vec<&ScannerInput> = self
            .inputs
            .iter()
            .filter(|i| !is_sidecar_input(i))
            .collect();
        let required_count = series_inputs.iter().filter(|i| i.required).count();
        let total_inputs = series_inputs.len();
        let allow_enhanced_mr = series_inputs.iter().all(|i| i.allow_enhanced_mr);

        let roles: Vec<InputRoleSpec> = series_inputs
            .iter()
            .map(|inp| {
                let site_hints = site_config.and_then(|cfg| cfg.hints_for(&self.app, &inp.role));
                let (default_desc, default_excl) =
                    default_modality_hints(inp.modality_hint.as_deref());
                let description_hints = match site_hints {
                    Some(h) if !h.description_hints.is_empty() => h.description_hints.clone(),
                    _ => default_desc,
                };
                let exclude_hints = match site_hints {
                    Some(h) if !h.exclude_hints.is_empty() => h.exclude_hints.clone(),
                    _ => default_excl,
                };
                InputRoleSpec {
                    id: inp.role.clone(),
                    required: inp.required,
                    description_hints,
                    exclude_hints,
                    min_contrasts: inp.min_contrasts.max(1),
                    timing_source: site_hints.and_then(|h| h.timing_source),
                }
            })
            .collect();

        // Build `webapp.args` by starting from `invocation.args` (mapping `{input:bval}` -> `{input_bval}`)
        // and wiring both array-form and boolean-branch `{ "true": [...], "false": [...] }` `optionArgs`.
        let mut args: Vec<String> = self
            .invocation
            .args
            .iter()
            .map(|t| {
                if allow_4d_dwi && t == "{input:bval}" {
                    "{input_bval}".to_string()
                } else {
                    t.clone()
                }
            })
            .collect();
        if !args.iter().any(|t| t == "{report}") {
            args.push(self.invocation.report_flag.clone());
            args.push("{report}".to_string());
        }

        let mut options: Vec<OptionSpec> = Vec::new();
        let mut option_bool_args: BTreeMap<String, BoolOptionArgs> = BTreeMap::new();
        let mut option_value_args: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for opt in &self.options {
            // Omit options with no declared default (e.g. degibbs sliceAxes, synthseg ct) so we
            // never invent a default that overrides the CLI's own sidecar-driven behavior.
            let Some(ref default_val) = opt.default else {
                continue;
            };
            let default_str = json_scalar_to_string(default_val);
            let enum_strings: Vec<String> =
                opt.enum_values.iter().map(json_scalar_to_string).collect();
            let allowed = if !enum_strings.is_empty() {
                enum_strings
            } else if opt.opt_type == "boolean" {
                vec!["false".to_string(), "true".to_string()]
            } else {
                // Free-form numeric or string protocol option (e.g. echoTimesMs, inversionTimesMs,
                // trMs, offsetsPpm): leave allowed_values empty so runtime values are validated
                // against control-character and flag-injection guards rather than pinned to default.
                Vec::new()
            };
            let expose_in_xml = !default_str.is_empty();
            options.push(OptionSpec {
                name: opt.name.clone(),
                default: default_str,
                allowed_values: allowed,
                expose_in_xml,
                description: opt.description.clone(),
            });
            if let Some(spec) = self.invocation.option_args.get(&opt.name) {
                if let Some(arr) = spec.as_array() {
                    let placeholder = format!("{{opt:{}}}", opt.name);
                    let toks: Vec<String> = arr
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect();
                    let has_placeholder = toks.iter().any(|s| s == &placeholder);
                    if has_placeholder && !args.iter().any(|a| a == &placeholder) {
                        option_value_args.insert(opt.name.clone(), toks);
                    }
                } else if let Some(obj) = spec.as_object() {
                    let true_args: Vec<String> = obj
                        .get("true")
                        .and_then(|v| v.as_array())
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default();
                    let false_args: Vec<String> = obj
                        .get("false")
                        .and_then(|v| v.as_array())
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default();
                    if !true_args.is_empty() || !false_args.is_empty() {
                        option_bool_args.insert(
                            opt.name.clone(),
                            BoolOptionArgs {
                                true_args,
                                false_args,
                            },
                        );
                    }
                }
            }
        }

        let series_role_ids: BTreeSet<&str> =
            series_inputs.iter().map(|i| i.role.as_str()).collect();
        let mut optional_role_args: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (role, toks) in &self.invocation.optional_args {
            if allow_4d_dwi && role == "bval" {
                for tok in toks {
                    args.push(if tok == "{input:bval}" {
                        "{input_bval}".to_string()
                    } else {
                        tok.clone()
                    });
                }
            } else if series_role_ids.contains(role.as_str()) {
                optional_role_args.insert(role.clone(), toks.clone());
            }
        }

        // Partition volume outputs vs trailing qc-report.
        let volume_outputs: Vec<&ScannerOutput> = self
            .outputs
            .iter()
            .filter(|o| o.encoding != "qc-report")
            .collect();
        let first_out = volume_outputs
            .first()
            .ok_or_else(|| PrideError::InvalidManifest {
                path: descriptor_path.to_path_buf(),
                reason: "scanner.json must declare at least one volume output".to_string(),
            })?;
        let emit_qc_report = self
            .invocation
            .capabilities
            .iter()
            .any(|c| c == "output.qc-report")
            && volume_outputs.iter().any(|o| o.encoding == "label-map");

        let mut outputs: Vec<OutputSeriesSpec> = volume_outputs
            .iter()
            .map(|out| OutputSeriesSpec {
                id: out.role.clone(),
                series_description: out.series_description.clone(),
                encoding: parse_output_encoding(&out.encoding),
                ucum_unit: out.ucum_unit.clone(),
                fixed_slope: None,
                required: out.required,
                expect_4d: out.encoding == "dwi-4d",
            })
            .collect();
        if emit_qc_report {
            outputs.push(OutputSeriesSpec {
                id: "qc_report".to_string(),
                series_description: format!("{} QC Report", self.display_name),
                encoding: OutputEncodingKind::BurnedInReport,
                ucum_unit: None,
                fixed_slope: None,
                required: true,
                expect_4d: false,
            });
        }

        let grid_mode = match first_out.grid_mode.as_str() {
            "nifti-grid" => WebappGridMode::NiftiGrid,
            _ => WebappGridMode::SourceSlices,
        };
        let grid_check = if grid_mode == WebappGridMode::NiftiGrid && first_out.grid_check == "none"
        {
            WebappGridCheck::Resample1mm
        } else {
            WebappGridCheck::ExactInput
        };

        let uses_output_file = args.iter().any(|a| a == "{output_file}");
        let primary_output_filename =
            uses_output_file.then(|| format!("{}.nii.gz", first_out.role));
        let extra_outputs: Vec<WebappExtraOutputSpec> = volume_outputs
            .iter()
            .skip(1)
            .map(|out| WebappExtraOutputSpec {
                output: WebappOutputSpec::ReportRole {
                    role: out.role.clone(),
                    output_filename: None,
                },
                image_type: out
                    .image_type
                    .clone()
                    .unwrap_or_else(|| "DERIVED\\PRIMARY\\OTHER".to_string()),
                derivation_description: out.derivation_description.clone(),
                require_nonzero_voxels: out.require_nonzero_voxels && !out.allow_empty_mask,
            })
            .collect();

        let cli_asset_id = format!("{}-cli", self.app);
        let cli_rel_path = prefix_rel(&self.executable);
        let mut required_notices: Vec<String> =
            self.notices.iter().map(|n| prefix_rel(n)).collect();
        if !required_notices
            .iter()
            .any(|n| n.eq_ignore_ascii_case("dcm2niix.LICENSE"))
        {
            required_notices.push("dcm2niix.LICENSE".to_string());
        }

        let allow_4d_multiframe = !allow_4d_dwi
            && (series_inputs.iter().any(|i| i.min_contrasts > 1)
                || volume_outputs
                    .iter()
                    .any(|o| o.encoding == "quantitative-map"));

        let manifest = AppManifest {
            id: self.app.clone(),
            version: self.version.clone(),
            runtime_tier: RuntimeTier::PortableOnnx,
            pride: PridePackageSpec {
                package_name: format!("Neurodesk {}", self.display_name),
                install_dir: format!("inline{}", to_pascal_case(&self.app)),
                entrypoint: "pride-launch.pl".to_string(),
                work_dir_name: format!("{}-work", self.app),
                command_arguments_visible: true,
                show_user_interface: true,
            },
            inputs: InputSpec {
                min_series: required_count.max(1),
                max_series: total_inputs.max(1),
                allow_enhanced_mr,
                roles,
            },
            self_check: SelfCheckSpec {
                command: Some(cli_rel_path.clone()),
                command_sha256: None,
                args: self.self_check.args.clone(),
                min_free_ram_mib: self.self_check.min_free_ram_mib,
            },
            options,
            outputs,
            assets: vec![
                PinnedAsset {
                    id: cli_asset_id.clone(),
                    relative_path: cli_rel_path,
                    file_sha256: None,
                    archive_sha256: None,
                    source_url: None,
                    license: None,
                },
                PinnedAsset {
                    id: "dcm2niix".to_string(),
                    relative_path: dcm2niix_rel_path.to_string(),
                    file_sha256: None,
                    archive_sha256: None,
                    source_url: None,
                    license: Some("BSD-3-Clause".to_string()),
                },
            ],
            webapp: Some(WebappPipelineSpec {
                cli_asset_id,
                dcm2niix_asset_id: "dcm2niix".to_string(),
                args,
                optional_role_args,
                option_bool_args,
                option_value_args,
                output: WebappOutputSpec::ReportRole {
                    role: first_out.role.clone(),
                    output_filename: primary_output_filename,
                },
                extra_outputs,
                grid_mode,
                image_type: first_out
                    .image_type
                    .clone()
                    .unwrap_or_else(|| "DERIVED\\PRIMARY\\OTHER".to_string()),
                derivation_description: first_out.derivation_description.clone(),
                min_in_bounds_percent: first_out.min_in_bounds_percent.clamp(1, 100),
                require_nonzero_voxels: first_out.require_nonzero_voxels
                    && !first_out.allow_empty_mask,
                grid_check,
                timeout_secs: Some(self.invocation.timeout_secs),
                max_memory_mib: None,
                archive_layout: if self.archive_layout == "flat" {
                    WebappArchiveLayout::Flat
                } else {
                    WebappArchiveLayout::SingleTopDir
                },
                role_override_option: None,
                emit_qc_report,
                allow_4d_dwi,
                allow_4d_multiframe,
            }),
            packaging: PackagingSpec {
                requires_vc_runtime: false,
                vc_extra_rel_dir: None,
                disallow_native_libs: false,
                allowed_native_subtree: upstream_subdir.map(ToString::to_string),
                required_notices,
            },
        };
        manifest.validate(descriptor_path)?;
        Ok(manifest)
    }
}

/// Decode an Ed25519 verifying key from SPKI PEM (`-----BEGIN PUBLIC KEY-----`) or raw base64.
///
/// # Errors
/// Returns [`PrideError::InvalidManifest`] if the key cannot be decoded.
pub fn parse_ed25519_public_key(pubkey_text: &str, path: &Path) -> Result<VerifyingKey> {
    let trimmed = pubkey_text.trim();
    let fail = |msg: &str| PrideError::InvalidManifest {
        path: path.to_path_buf(),
        reason: msg.to_string(),
    };
    let raw_bytes = if trimmed.contains("BEGIN PUBLIC KEY") {
        let b64: String = trimmed
            .lines()
            .filter(|line| !line.starts_with("-----"))
            .map(str::trim)
            .collect();
        let der = BASE64_STANDARD
            .decode(&b64)
            .map_err(|_| fail("invalid base64 in Ed25519 PEM public key"))?;
        if der.len() == 44 && der.starts_with(&ED25519_SPKI_PREFIX) {
            let mut key = [0u8; 32];
            key.copy_from_slice(&der[12..44]);
            key
        } else {
            return Err(fail(
                "unexpected Ed25519 SPKI DER layout (expected 44-byte RFC 8410 key)",
            ));
        }
    } else {
        let decoded = BASE64_STANDARD
            .decode(trimmed)
            .map_err(|_| fail("invalid base64 Ed25519 public key"))?;
        if decoded.len() == 32 {
            let mut key = [0u8; 32];
            key.copy_from_slice(&decoded);
            key
        } else if decoded.len() == 44 && decoded.starts_with(&ED25519_SPKI_PREFIX) {
            let mut key = [0u8; 32];
            key.copy_from_slice(&decoded[12..44]);
            key
        } else {
            return Err(fail(
                "expected 32-byte raw or 44-byte SPKI Ed25519 public key",
            ));
        }
    };
    VerifyingKey::from_bytes(&raw_bytes).map_err(|_| fail("invalid Ed25519 public key point"))
}

/// Verify an Ed25519 signature over `payload`, accepting `neurodesk/webapps` JSON signature
/// envelopes (`{ schemaVersion, algorithm: "ed25519", keyId, signature }`) as well as raw
/// base64/hex 64-byte signatures. Returns the envelope's `keyId` when present.
///
/// # Errors
/// Returns [`PrideError::InvalidManifest`] if the signature is malformed or verification fails.
pub fn verify_ed25519_signature(
    payload: &[u8],
    signature_text: &str,
    pubkey_text: &str,
    path: &Path,
) -> Result<Option<String>> {
    let fail = |msg: &str| PrideError::InvalidManifest {
        path: path.to_path_buf(),
        reason: msg.to_string(),
    };
    let key = parse_ed25519_public_key(pubkey_text, path)?;
    let sig_trimmed = signature_text.trim();
    let (raw_sig_str, sig_key_id) = if sig_trimmed.starts_with('{') {
        let env: ScannerSignatureEnvelope = serde_json::from_str(sig_trimmed)
            .map_err(|err| fail(&format!("invalid Ed25519 signature JSON envelope: {err}")))?;
        if env.schema_version != 1 {
            return Err(fail("unsupported Ed25519 signature envelope schemaVersion"));
        }
        if !env.algorithm.eq_ignore_ascii_case("ed25519") {
            return Err(fail(&format!(
                "unsupported signature algorithm '{}'",
                env.algorithm
            )));
        }
        (env.signature.trim().to_string(), env.key_id)
    } else {
        (sig_trimmed.to_string(), None)
    };
    let sig_bytes =
        if raw_sig_str.len() == 128 && raw_sig_str.bytes().all(|b| b.is_ascii_hexdigit()) {
            decode_hex_64(&raw_sig_str).ok_or_else(|| fail("invalid hex Ed25519 signature"))?
        } else {
            let decoded = BASE64_STANDARD
                .decode(&raw_sig_str)
                .map_err(|_| fail("invalid base64 Ed25519 signature"))?;
            if decoded.len() != 64 {
                return Err(fail("Ed25519 signature must be exactly 64 bytes"));
            }
            let mut arr = [0u8; 64];
            arr.copy_from_slice(&decoded);
            arr
        };
    let sig = Signature::from_bytes(&sig_bytes);
    key.verify(payload, &sig)
        .map_err(|_| fail("Ed25519 signature verification failed"))?;
    Ok(sig_key_id)
}

/// Verify an upstream `neurodesk/webapps` `manifest.json` per-file SHA-256 inventory without
/// modifying any file in `archive_root`.
///
/// # Errors
/// Returns [`PrideError::Io`] or [`PrideError::InvalidManifest`] if any file is missing,
/// a symbolic link, escapes `archive_root`, or fails SHA-256 verification.
pub fn verify_upstream_manifest(archive_root: &Path) -> Result<usize> {
    let manifest_path = archive_root.join("manifest.json");
    let raw = fs::read_to_string(&manifest_path).map_err(|source| PrideError::Io {
        action: "reading upstream manifest.json",
        path: manifest_path.clone(),
        source,
    })?;
    let val: serde_json::Value =
        serde_json::from_str(&raw).map_err(|err| PrideError::InvalidManifest {
            path: manifest_path.clone(),
            reason: format!("invalid manifest.json: {err}"),
        })?;

    let mut entries: Vec<(String, String)> = Vec::new();
    if let Some(arr) = val.get("files").and_then(|v| v.as_array()) {
        for item in arr {
            let rel = item.get("path").and_then(|v| v.as_str()).ok_or_else(|| {
                PrideError::InvalidManifest {
                    path: manifest_path.clone(),
                    reason: "manifest.json file entry missing 'path'".to_string(),
                }
            })?;
            let sha = item.get("sha256").and_then(|v| v.as_str()).ok_or_else(|| {
                PrideError::InvalidManifest {
                    path: manifest_path.clone(),
                    reason: format!("manifest.json entry '{rel}' missing 'sha256'"),
                }
            })?;
            entries.push((rel.to_string(), sha.to_ascii_lowercase()));
        }
    } else if let Some(obj) = val.get("files").and_then(|v| v.as_object()) {
        for (rel, sha_val) in obj {
            let sha = sha_val
                .as_str()
                .ok_or_else(|| PrideError::InvalidManifest {
                    path: manifest_path.clone(),
                    reason: format!("manifest.json entry '{rel}' sha256 must be a string"),
                })?;
            entries.push((rel.clone(), sha.to_ascii_lowercase()));
        }
    } else {
        return Err(PrideError::InvalidManifest {
            path: manifest_path,
            reason: "manifest.json missing 'files' array or object".to_string(),
        });
    }

    if entries.is_empty() {
        return Err(PrideError::InvalidManifest {
            path: manifest_path,
            reason: "manifest.json declares zero files".to_string(),
        });
    }

    for (rel, expected_sha) in &entries {
        if !is_bundle_confined_relative_path(rel) {
            return Err(PrideError::InvalidManifest {
                path: manifest_path.clone(),
                reason: format!("unsafe path '{rel}' in upstream manifest.json"),
            });
        }
        if !is_valid_sha256_hex(expected_sha) {
            return Err(PrideError::InvalidManifest {
                path: manifest_path.clone(),
                reason: format!("invalid sha256 '{expected_sha}' for '{rel}' in manifest.json"),
            });
        }
        let target = archive_root.join(rel);
        let meta = fs::symlink_metadata(&target).map_err(|source| PrideError::Io {
            action: "inspecting upstream manifest file",
            path: target.clone(),
            source,
        })?;
        if meta.file_type().is_symlink() {
            return Err(PrideError::SymlinkRefused { path: target });
        }
        if !meta.is_file() {
            return Err(PrideError::InvalidManifest {
                path: manifest_path.clone(),
                reason: format!("upstream manifest entry '{rel}' is not a regular file"),
            });
        }
        let mut fh = File::open(&target).map_err(|source| PrideError::Io {
            action: "opening upstream manifest file for hashing",
            path: target.clone(),
            source,
        })?;
        let actual = sha256_reader(&mut fh, &target)?;
        if actual != *expected_sha {
            return Err(PrideError::InvalidManifest {
                path: manifest_path.clone(),
                reason: format!(
                    "SHA-256 mismatch for upstream file '{rel}': expected {expected_sha}, got {actual}"
                ),
            });
        }
    }
    // Reject any unlisted extra files or symlinks inside archive_root (prevents rogue DLL planting).
    let expected_paths: BTreeSet<String> = entries
        .iter()
        .map(|(rel, _)| rel.replace('\\', "/"))
        .collect();
    let mut stack = vec![archive_root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).map_err(|source| PrideError::Io {
            action: "auditing extracted upstream tree",
            path: dir.clone(),
            source,
        })? {
            let entry = entry.map_err(|source| PrideError::Io {
                action: "reading directory entry in upstream tree",
                path: dir.clone(),
                source,
            })?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).map_err(|source| PrideError::Io {
                action: "inspecting extracted upstream entry",
                path: path.clone(),
                source,
            })?;
            if meta.file_type().is_symlink() {
                return Err(PrideError::SymlinkRefused { path });
            }
            if meta.is_dir() {
                stack.push(path);
                continue;
            }
            let rel = path
                .strip_prefix(archive_root)
                .map_err(|_| PrideError::InvalidManifest {
                    path: manifest_path.clone(),
                    reason: format!("file '{}' escaped archive root", path.display()),
                })?
                .to_string_lossy()
                .replace('\\', "/");
            if rel != "manifest.json" && !expected_paths.contains(&rel) {
                return Err(PrideError::InvalidManifest {
                    path: manifest_path.clone(),
                    reason: format!("unlisted file '{rel}' present in upstream archive tree"),
                });
            }
        }
    }
    Ok(entries.len())
}

/// Safely extract a `.zip` archive into `dest_dir`, rejecting path traversal, absolute paths,
/// symlinks, excessive entry counts, and uncompressed size bombs.
///
/// # Errors
/// Returns [`PrideError::Io`] or [`PrideError::InvalidManifest`].
pub fn safe_extract_zip(archive_path: &Path, dest_dir: &Path) -> Result<()> {
    let fh = File::open(archive_path).map_err(|source| PrideError::Io {
        action: "opening webapp archive",
        path: archive_path.to_path_buf(),
        source,
    })?;
    let mut zip = ZipArchive::new(fh).map_err(|err| PrideError::InvalidManifest {
        path: archive_path.to_path_buf(),
        reason: format!("invalid ZIP archive: {err}"),
    })?;

    if zip.len() > MAX_ARCHIVE_FILES {
        return Err(PrideError::InvalidManifest {
            path: archive_path.to_path_buf(),
            reason: format!(
                "archive contains {} entries (max {MAX_ARCHIVE_FILES})",
                zip.len()
            ),
        });
    }

    fs::create_dir_all(dest_dir).map_err(|source| PrideError::Io {
        action: "creating archive extraction directory",
        path: dest_dir.to_path_buf(),
        source,
    })?;

    let mut total_bytes: u64 = 0;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(|err| PrideError::InvalidManifest {
            path: archive_path.to_path_buf(),
            reason: format!("reading ZIP entry {i}: {err}"),
        })?;
        let raw_name = entry
            .name()
            .map_err(|err| PrideError::InvalidManifest {
                path: archive_path.to_path_buf(),
                reason: format!("invalid ZIP entry name at index {i}: {err}"),
            })?
            .into_owned();
        if raw_name.contains('\0') {
            return Err(PrideError::InvalidManifest {
                path: archive_path.to_path_buf(),
                reason: "ZIP entry contains NUL byte".to_string(),
            });
        }
        if let Some(mode) = entry.unix_mode() {
            if (mode & 0o170_000) == 0o120_000 {
                return Err(PrideError::InvalidManifest {
                    path: archive_path.to_path_buf(),
                    reason: format!("refusing symlink entry '{raw_name}' inside ZIP archive"),
                });
            }
        }
        let enclosed = entry
            .enclosed_name()
            .ok_or_else(|| PrideError::InvalidManifest {
                path: archive_path.to_path_buf(),
                reason: format!("unsafe ZIP entry path '{raw_name}'"),
            })?;
        for comp in enclosed.components() {
            if !matches!(comp, Component::Normal(_)) {
                return Err(PrideError::InvalidManifest {
                    path: archive_path.to_path_buf(),
                    reason: format!("disallowed path component in ZIP entry '{raw_name}'"),
                });
            }
        }

        let out_path = dest_dir.join(enclosed);
        if entry.is_dir() {
            fs::create_dir_all(&out_path).map_err(|source| PrideError::Io {
                action: "creating extracted directory",
                path: out_path,
                source,
            })?;
        } else {
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent).map_err(|source| PrideError::Io {
                    action: "creating parent directory for extracted file",
                    path: parent.to_path_buf(),
                    source,
                })?;
            }
            let mut out_file = File::create(&out_path).map_err(|source| PrideError::Io {
                action: "creating extracted file",
                path: out_path.clone(),
                source,
            })?;
            let mut buf = [0u8; 64 * 1024];
            loop {
                let n = entry.read(&mut buf).map_err(|source| PrideError::Io {
                    action: "reading ZIP entry bytes",
                    path: archive_path.to_path_buf(),
                    source,
                })?;
                if n == 0 {
                    break;
                }
                total_bytes = total_bytes.saturating_add(n as u64);
                if total_bytes > MAX_ARCHIVE_UNCOMPRESSED_BYTES {
                    return Err(PrideError::InvalidManifest {
                        path: archive_path.to_path_buf(),
                        reason: format!(
                            "archive exceeds maximum uncompressed size ({MAX_ARCHIVE_UNCOMPRESSED_BYTES} bytes)"
                        ),
                    });
                }
                io::Write::write_all(&mut out_file, &buf[..n]).map_err(|source| {
                    PrideError::Io {
                        action: "writing extracted file",
                        path: out_path.clone(),
                        source,
                    }
                })?;
            }
        }
    }
    Ok(())
}

/// Options controlling [`install_webapp_archive`].
#[derive(Debug, Clone)]
pub struct InstallArchiveOptions<'a> {
    /// Path to the untouched `neurodesk/webapps` `.zip` archive.
    pub archive_path: &'a Path,
    /// Root directory where installed apps live (e.g. `G:\pride`).
    pub install_root: &'a Path,
    /// Optional path to `scanner-catalog.json`.
    pub catalog_path: Option<&'a Path>,
    /// Optional path to detached Ed25519 signature for `scanner-catalog.json`.
    pub catalog_sig_path: Option<&'a Path>,
    /// Optional path to Ed25519 public key PEM/base64.
    pub pubkey_path: Option<&'a Path>,
    /// Allow installing without signed catalog verification (development/testing only).
    pub allow_unverified: bool,
    /// Relative path from the installed app root to host `dcm2niix.exe` (default `"dcm2niix.exe"`).
    pub dcm2niix_rel_path: &'a str,
    /// Optional site configuration for series naming hints.
    pub site_config: Option<&'a ScannerSiteConfig>,
    /// Overwrite an existing installation of the same app.
    pub force: bool,
}

/// Verify and install an untouched `neurodesk/webapps` portable CLI `.zip` archive into
/// `install_root` without mutating any upstream files.
///
/// # Errors
/// Returns [`PrideError`] if signature verification, archive hashing, extraction, upstream
/// `manifest.json` verification, or `scanner.json` validation fails.
pub fn install_webapp_archive(opts: &InstallArchiveOptions<'_>) -> Result<InstalledWebapp> {
    let mut fh = File::open(opts.archive_path).map_err(|source| PrideError::Io {
        action: "opening webapp archive for hashing",
        path: opts.archive_path.to_path_buf(),
        source,
    })?;
    let archive_sha256 = sha256_reader(&mut fh, opts.archive_path)?;

    let verified_catalog = if opts.allow_unverified {
        None
    } else {
        let catalog_path = opts.catalog_path.ok_or_else(|| PrideError::InvalidManifest {
            path: opts.archive_path.to_path_buf(),
            reason: "refusing unverified archive install: provide --catalog, --catalog-sig, and --pubkey (or pass --allow-unverified for dev)".to_string(),
        })?;
        let sig_path = opts
            .catalog_sig_path
            .ok_or_else(|| PrideError::InvalidManifest {
                path: catalog_path.to_path_buf(),
                reason: "missing --catalog-sig for scanner-catalog.json".to_string(),
            })?;
        let (pubkey_text, using_pinned_key) = match opts.pubkey_path {
            Some(pubkey_path) => (
                fs::read_to_string(pubkey_path).map_err(|source| PrideError::Io {
                    action: "reading Ed25519 public key",
                    path: pubkey_path.to_path_buf(),
                    source,
                })?,
                false,
            ),
            None => (PINNED_SCANNER_CATALOG_PUBKEY_PEM.to_string(), true),
        };
        let catalog_bytes = fs::read(catalog_path).map_err(|source| PrideError::Io {
            action: "reading scanner-catalog.json",
            path: catalog_path.to_path_buf(),
            source,
        })?;
        let sig_text = fs::read_to_string(sig_path).map_err(|source| PrideError::Io {
            action: "reading catalog signature",
            path: sig_path.to_path_buf(),
            source,
        })?;
        let sig_key_id =
            verify_ed25519_signature(&catalog_bytes, &sig_text, &pubkey_text, catalog_path)?;
        let catalog: ScannerCatalog =
            serde_json::from_slice(&catalog_bytes).map_err(|err| PrideError::InvalidManifest {
                path: catalog_path.to_path_buf(),
                reason: format!("invalid scanner-catalog.json: {err}"),
            })?;
        if catalog.schema_version != SCANNER_CATALOG_SCHEMA_VERSION {
            return Err(PrideError::InvalidManifest {
                path: catalog_path.to_path_buf(),
                reason: format!(
                    "unsupported scanner-catalog.json schemaVersion {}",
                    catalog.schema_version
                ),
            });
        }
        if let (Some(cat_kid), Some(env_kid)) = (catalog.key_id.as_deref(), sig_key_id.as_deref()) {
            if cat_kid != env_kid {
                return Err(PrideError::InvalidManifest {
                    path: catalog_path.to_path_buf(),
                    reason: format!(
                        "signature keyId '{env_kid}' does not match catalog keyId '{cat_kid}'"
                    ),
                });
            }
        }
        if using_pinned_key {
            if catalog.key_id.as_deref() != Some(PINNED_SCANNER_CATALOG_KEY_ID) {
                return Err(PrideError::InvalidManifest {
                    path: catalog_path.to_path_buf(),
                    reason: format!(
                        "catalog keyId '{:?}' does not match pinned keyId '{}'",
                        catalog.key_id, PINNED_SCANNER_CATALOG_KEY_ID
                    ),
                });
            }
            if sig_key_id.as_deref() != Some(PINNED_SCANNER_CATALOG_KEY_ID) {
                return Err(PrideError::InvalidManifest {
                    path: catalog_path.to_path_buf(),
                    reason: format!(
                        "signature keyId '{:?}' does not match pinned keyId '{}'",
                        sig_key_id, PINNED_SCANNER_CATALOG_KEY_ID
                    ),
                });
            }
        }
        // Authenticate the archive SHA-256 against the signed catalog BEFORE extracting any bytes.
        let mut pre_matched = false;
        for entry in catalog.apps.values() {
            if entry
                .archives
                .iter()
                .any(|a| a.sha256.eq_ignore_ascii_case(&archive_sha256))
            {
                pre_matched = true;
                break;
            }
        }
        if !pre_matched {
            return Err(PrideError::InvalidManifest {
                path: catalog_path.to_path_buf(),
                reason: format!(
                    "archive SHA-256 '{archive_sha256}' is not listed in signed scanner-catalog.json"
                ),
            });
        }
        Some((catalog_path.to_path_buf(), catalog))
    };

    fs::create_dir_all(opts.install_root).map_err(|source| PrideError::Io {
        action: "creating install root",
        path: opts.install_root.to_path_buf(),
        source,
    })?;
    let staging_dir = opts
        .install_root
        .join(format!(".staging-{}", &archive_sha256[..12]));
    if staging_dir.exists() {
        let _ = fs::remove_dir_all(&staging_dir);
    }

    let result =
        (|| -> Result<InstalledWebapp> {
            safe_extract_zip(opts.archive_path, &staging_dir)?;
            let archive_root = locate_descriptor_root(&staging_dir)?;
            let verified_file_count = verify_upstream_manifest(&archive_root)?;

            let desc_path = archive_root.join("scanner.json");
            let desc_bytes = fs::read(&desc_path).map_err(|source| PrideError::Io {
                action: "reading extracted scanner.json",
                path: desc_path.clone(),
                source,
            })?;
            let desc_sha = sha256_bytes(&desc_bytes);
            let descriptor = ScannerDescriptor::load(&desc_path)?;

            if let Some((ref cat_path, ref catalog)) = verified_catalog {
                let entry = catalog.apps.get(&descriptor.app).ok_or_else(|| {
                    PrideError::InvalidManifest {
                        path: cat_path.clone(),
                        reason: format!(
                            "app '{}' is not listed in signed scanner-catalog.json",
                            descriptor.app
                        ),
                    }
                })?;
                let plat = entry
                    .archives
                    .iter()
                    .find(|a| a.target == descriptor.target)
                    .ok_or_else(|| PrideError::InvalidManifest {
                        path: cat_path.clone(),
                        reason: format!(
                            "app '{}' has no '{}' archive in signed scanner-catalog.json",
                            descriptor.app, descriptor.target
                        ),
                    })?;
                if plat.sha256.to_ascii_lowercase() != archive_sha256 {
                    return Err(PrideError::InvalidManifest {
                        path: cat_path.clone(),
                        reason: format!(
                            "archive SHA-256 mismatch for '{}' ({}): catalog expects {}, got {}",
                            descriptor.app, descriptor.target, plat.sha256, archive_sha256
                        ),
                    });
                }
                if let Some(expected_ver) = plat.version.as_deref().or(entry.version.as_deref()) {
                    if expected_ver != descriptor.version {
                        return Err(PrideError::InvalidManifest {
                            path: cat_path.clone(),
                            reason: format!(
                                "version mismatch for '{}' ({}): catalog expects {}, got {}",
                                descriptor.app, descriptor.target, expected_ver, descriptor.version
                            ),
                        });
                    }
                }
                if let Some(expected_desc_sha) = plat
                    .descriptor_sha256
                    .as_deref()
                    .or(entry.descriptor_sha256.as_deref())
                {
                    if expected_desc_sha.to_ascii_lowercase() != desc_sha {
                        return Err(PrideError::InvalidManifest {
                            path: cat_path.clone(),
                            reason: format!(
                            "scanner.json SHA-256 mismatch for '{}': catalog expects {}, got {}",
                            descriptor.app, expected_desc_sha, desc_sha
                        ),
                        });
                    }
                }
            }

            let manifest = descriptor.to_app_manifest(
                &desc_path,
                Some("upstream"),
                opts.dcm2niix_rel_path,
                opts.site_config,
            )?;
            let target_app_dir = opts.install_root.join(&manifest.pride.install_dir);
            let backup_dir = opts
                .install_root
                .join(format!(".backup-{}", manifest.pride.install_dir));
            let had_existing = target_app_dir.exists();
            if had_existing {
                if !opts.force {
                    return Err(PrideError::DirectoryNotClean {
                        kind: "installed app directory",
                        path: target_app_dir,
                    });
                }
                if backup_dir.exists() {
                    let _ = fs::remove_dir_all(&backup_dir);
                }
                fs::rename(&target_app_dir, &backup_dir).map_err(|source| PrideError::Io {
                    action: "backing up existing app directory before reinstall",
                    path: target_app_dir.clone(),
                    source,
                })?;
            }
            let swap_res = (|| -> Result<()> {
                fs::create_dir_all(&target_app_dir).map_err(|source| PrideError::Io {
                    action: "creating target app directory",
                    path: target_app_dir.clone(),
                    source,
                })?;
                let upstream_dest = target_app_dir.join("upstream");
                fs::rename(&archive_root, &upstream_dest).map_err(|source| PrideError::Io {
                    action: "moving verified upstream archive into place",
                    path: upstream_dest.clone(),
                    source,
                })?;
                Ok(())
            })();
            if let Err(err) = swap_res {
                let _ = fs::remove_dir_all(&target_app_dir);
                if had_existing && backup_dir.exists() {
                    let _ = fs::rename(&backup_dir, &target_app_dir);
                }
                return Err(err);
            }
            if backup_dir.exists() {
                let _ = fs::remove_dir_all(&backup_dir);
            }

            Ok(InstalledWebapp {
                descriptor,
                app_dir: target_app_dir,
                manifest,
                verified_file_count,
                archive_sha256,
            })
        })();

    let _ = fs::remove_dir_all(&staging_dir);
    result
}

/// Discover all installed `scanner.json` descriptors under `install_root`.
///
/// # Errors
/// Returns [`PrideError::Io`] or [`PrideError::InvalidManifest`].
pub fn discover_installed_webapps(
    install_root: &Path,
) -> Result<Vec<(PathBuf, ScannerDescriptor)>> {
    let mut found = Vec::new();
    if !install_root.is_dir() {
        return Ok(found);
    }
    let entries = fs::read_dir(install_root).map_err(|source| PrideError::Io {
        action: "listing install root",
        path: install_root.to_path_buf(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| PrideError::Io {
            action: "reading install root entry",
            path: install_root.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        for candidate in [
            path.join("upstream").join("scanner.json"),
            path.join("scanner.json"),
        ] {
            if candidate.is_file() {
                let desc = ScannerDescriptor::load(&candidate)?;
                found.push((candidate, desc));
                break;
            }
        }
    }
    found.sort_by(|a, b| a.1.app.cmp(&b.1.app));
    Ok(found)
}

fn locate_descriptor_root(extracted_dir: &Path) -> Result<PathBuf> {
    if extracted_dir.join("scanner.json").is_file() {
        return Ok(extracted_dir.to_path_buf());
    }
    let mut subdirs = Vec::new();
    let entries = fs::read_dir(extracted_dir).map_err(|source| PrideError::Io {
        action: "scanning extracted archive root",
        path: extracted_dir.to_path_buf(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| PrideError::Io {
            action: "reading extracted entry",
            path: extracted_dir.to_path_buf(),
            source,
        })?;
        let p = entry.path();
        if p.is_dir() {
            subdirs.push(p);
        }
    }
    if subdirs.len() == 1 && subdirs[0].join("scanner.json").is_file() {
        return Ok(subdirs.remove(0));
    }
    Err(PrideError::InvalidManifest {
        path: extracted_dir.to_path_buf(),
        reason:
            "extracted archive does not contain scanner.json at root or single top-level directory"
                .to_string(),
    })
}

fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn decode_hex_64(hex_str: &str) -> Option<[u8; 64]> {
    if hex_str.len() != 128 {
        return None;
    }
    let bytes = hex_str.as_bytes();
    let mut out = [0u8; 64];
    for (idx, slot) in out.iter_mut().enumerate() {
        let hi = hex_nibble(bytes[idx * 2])?;
        let lo = hex_nibble(bytes[idx * 2 + 1])?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn is_valid_version(v: &str) -> bool {
    let parts: Vec<&str> = v.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

fn json_scalar_to_string(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Bool(b) => {
            if *b {
                "true".to_string()
            } else {
                "false".to_string()
            }
        }
        serde_json::Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn parse_output_encoding(s: &str) -> OutputEncodingKind {
    match s {
        "label-map" => OutputEncodingKind::LabelMap,
        "quantitative-map" => OutputEncodingKind::QuantitativeMap,
        "qc-report" => OutputEncodingKind::BurnedInReport,
        _ => OutputEncodingKind::IntensityImage,
    }
}

fn to_pascal_case(id: &str) -> String {
    let mut out = String::new();
    for part in id.split(['-', '_']) {
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            for up in first.to_uppercase() {
                out.push(up);
            }
            out.push_str(chars.as_str());
        }
    }
    out
}

fn default_modality_hints(modality: Option<&str>) -> (Vec<String>, Vec<String>) {
    match modality.map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("flair") => (
            vec![
                "flair".to_string(),
                "dark_fluid".to_string(),
                "dark-fluid".to_string(),
            ],
            vec![
                "stir".to_string(),
                "t1_flair".to_string(),
                "t1-flair".to_string(),
            ],
        ),
        Some("t1") | Some("t1w") => (
            vec![
                "t1".to_string(),
                "mprage".to_string(),
                "tfe".to_string(),
                "bravo".to_string(),
                "spgr".to_string(),
            ],
            vec!["flair".to_string(), "t2".to_string(), "dwi".to_string()],
        ),
        Some("t2") | Some("t2w") => (
            vec!["t2".to_string(), "tse".to_string(), "fse".to_string()],
            vec!["flair".to_string(), "t1".to_string(), "t2*".to_string()],
        ),
        Some("dwi") => (
            vec!["dwi".to_string(), "dti".to_string(), "diff".to_string()],
            vec!["adc".to_string(), "trace".to_string(), "fa".to_string()],
        ),
        Some("ap") | Some("_ap") => (
            vec!["ap".to_string(), "dir-ap".to_string(), "pe_ap".to_string()],
            vec!["pa".to_string(), "dir-pa".to_string(), "pe_pa".to_string()],
        ),
        Some("pa") | Some("_pa") => (
            vec!["pa".to_string(), "dir-pa".to_string(), "pe_pa".to_string()],
            vec!["ap".to_string(), "dir-ap".to_string(), "pe_ap".to_string()],
        ),
        Some("mtw") => (
            vec!["mtw".to_string(), "mt_on".to_string(), "mton".to_string()],
            vec!["pdw".to_string(), "t1w".to_string(), "b1".to_string()],
        ),
        Some("pdw") => (
            vec!["pdw".to_string(), "mt_off".to_string(), "mtoff".to_string()],
            vec!["mtw".to_string(), "t1w".to_string(), "b1".to_string()],
        ),
        Some("pcmri") => (
            vec![
                "phase".to_string(),
                "pcmri".to_string(),
                "flow".to_string(),
                "vel".to_string(),
            ],
            vec!["mag".to_string(), "mask".to_string()],
        ),
        Some("mag") => (
            vec!["mag".to_string(), "magnitude".to_string()],
            vec!["phase".to_string(), "mask".to_string()],
        ),
        _ => (Vec::new(), Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use std::io::Write;
    use tempfile::tempdir;
    use zip::write::SimpleFileOptions;
    use zip::ZipWriter;

    fn sample_descriptor_json() -> String {
        serde_json::json!({
            "schemaVersion": 1,
            "app": "n4",
            "operation": "correct",
            "version": "0.1.20261218",
            "target": "windows-x64",
            "executable": "n4.exe",
            "archiveLayout": "single-top-dir",
            "displayName": "N4 Bias Correction",
            "description": "N4ITK bias field correction",
            "notices": ["LICENSE", "NOTICE"],
            "selfCheck": {
                "args": ["self-check"],
                "minFreeRamMiB": 1024
            },
            "invocation": {
                "args": ["{input:image}", "{output_dir}", "--report", "{report}"],
                "optionArgs": {
                    "shrink": ["--shrink", "{opt:shrink}"]
                },
                "timeoutSecs": 900,
                "capabilities": ["input.3d-nifti"],
                "reportFlag": "--report"
            },
            "inputs": [{
                "role": "image",
                "required": true,
                "type": "file",
                "formats": ["nifti"],
                "description": "Input 3D MR volume",
                "allowEnhancedMr": true,
                "minContrasts": 1
            }],
            "options": [{
                "name": "shrink",
                "type": "string",
                "description": "Shrink factor",
                "enum": ["1", "2", "3", "4"],
                "default": "4"
            }],
            "outputs": [{
                "role": "image",
                "encoding": "intensity-image",
                "mediaType": "application/gzip",
                "space": "input",
                "seriesDescription": "N4 Bias Corrected",
                "imageType": "DERIVED\\PRIMARY\\OTHER",
                "derivationDescription": "Neurodesk N4 shrink={opt:shrink}",
                "gridMode": "source-slices",
                "gridCheck": "exact-input",
                "minInBoundsPercent": 50,
                "requireNonzeroVoxels": true,
                "allowEmptyMask": false,
                "required": true
            }]
        })
        .to_string()
    }

    fn build_spki_pem(verifying_key: &VerifyingKey) -> String {
        let mut der = Vec::with_capacity(44);
        der.extend_from_slice(&ED25519_SPKI_PREFIX);
        der.extend_from_slice(verifying_key.as_bytes());
        format!(
            "-----BEGIN PUBLIC KEY-----\n{}\n-----END PUBLIC KEY-----\n",
            BASE64_STANDARD.encode(&der)
        )
    }

    fn create_sample_zip(path: &Path, desc_json: &str) -> String {
        let fh = File::create(path).unwrap();
        let mut zip = ZipWriter::new(fh);
        let opts = SimpleFileOptions::default();

        let files: Vec<(&str, Vec<u8>)> = vec![
            ("n4.exe", b"stub-exe".to_vec()),
            ("LICENSE", b"MIT License\n".to_vec()),
            ("NOTICE", b"Neurodesk notice\n".to_vec()),
            ("scanner.json", desc_json.as_bytes().to_vec()),
        ];
        let mut manifest_entries = Vec::new();
        for (rel, bytes) in &files {
            manifest_entries.push(serde_json::json!({
                "path": rel,
                "sha256": sha256_bytes(bytes),
                "bytes": bytes.len()
            }));
            zip.start_file(format!("n4-0.1.20261218-windows-x64/{rel}"), opts)
                .unwrap();
            zip.write_all(bytes).unwrap();
        }
        let manifest_json = serde_json::json!({ "files": manifest_entries }).to_string();
        zip.start_file("n4-0.1.20261218-windows-x64/manifest.json", opts)
            .unwrap();
        zip.write_all(manifest_json.as_bytes()).unwrap();
        zip.finish().unwrap();

        let mut rf = File::open(path).unwrap();
        sha256_reader(&mut rf, path).unwrap()
    }

    #[test]
    fn validates_and_installs_signed_archive_and_generates_pride_xml() {
        let tmp = tempdir().unwrap();
        let archive_path = tmp.path().join("n4-0.1.20261218-windows-x64.zip");
        let desc_json = sample_descriptor_json();
        let archive_sha = create_sample_zip(&archive_path, &desc_json);
        let desc_sha = sha256_bytes(desc_json.as_bytes());

        let signing_key = SigningKey::from_bytes(&[7u8; 32]);
        let pub_pem = build_spki_pem(&signing_key.verifying_key());
        let catalog_json = serde_json::json!({
            "schemaVersion": 1,
            "keyId": "neurodesk-scanner-2026",
            "apps": {
                "n4": {
                    "app": "n4",
                    "displayName": "N4 Bias Correction",
                    "description": "N4ITK bias field correction",
                    "archives": [{
                        "target": "windows-x64",
                        "version": "0.1.20261218",
                        "sha256": archive_sha,
                        "descriptorSha256": desc_sha
                    }]
                }
            }
        })
        .to_string();
        let sig = signing_key.sign(catalog_json.as_bytes());
        let sig_envelope = serde_json::json!({
            "schemaVersion": 1,
            "algorithm": "ed25519",
            "keyId": "neurodesk-scanner-2026",
            "signature": BASE64_STANDARD.encode(sig.to_bytes())
        })
        .to_string();

        let catalog_path = tmp.path().join("scanner-catalog.json");
        let sig_path = tmp.path().join("scanner-catalog.json.sig");
        let pub_path = tmp.path().join("pub.pem");
        fs::write(&catalog_path, &catalog_json).unwrap();
        fs::write(&sig_path, &sig_envelope).unwrap();
        fs::write(&pub_path, &pub_pem).unwrap();

        let install_root = tmp.path().join("pride-root");
        let installed = install_webapp_archive(&InstallArchiveOptions {
            archive_path: &archive_path,
            install_root: &install_root,
            catalog_path: Some(&catalog_path),
            catalog_sig_path: Some(&sig_path),
            pubkey_path: Some(&pub_path),
            allow_unverified: false,
            dcm2niix_rel_path: "dcm2niix.exe",
            site_config: None,
            force: false,
        })
        .unwrap();

        assert_eq!(installed.descriptor.app, "n4");
        assert_eq!(installed.verified_file_count, 4);
        assert_eq!(installed.manifest.pride.install_dir, "inlineN4");
        let xml = installed.manifest.render_pride_xml();
        assert!(xml.contains("inlineN4"));
        assert!(xml.contains("shrink=4"));

        let discovered = discover_installed_webapps(&install_root).unwrap();
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].1.app, "n4");

        // Planting an unlisted rogue DLL inside upstream/ must fail verify_upstream_manifest.
        let upstream_dir = installed.app_dir.join("upstream");
        fs::write(upstream_dir.join("version.dll"), b"rogue").unwrap();
        let rogue_err = verify_upstream_manifest(&upstream_dir).unwrap_err();
        assert!(rogue_err.to_string().contains("unlisted file"));
        fs::remove_file(upstream_dir.join("version.dll")).unwrap();

        // Tampered catalog must be rejected.
        fs::write(&catalog_path, catalog_json.replace("0.1.20261218", "9.9.9")).unwrap();
        let err = install_webapp_archive(&InstallArchiveOptions {
            archive_path: &archive_path,
            install_root: &install_root,
            catalog_path: Some(&catalog_path),
            catalog_sig_path: Some(&sig_path),
            pubkey_path: Some(&pub_path),
            allow_unverified: false,
            dcm2niix_rel_path: "dcm2niix.exe",
            site_config: None,
            force: true,
        })
        .unwrap_err();
        assert!(err.to_string().contains("signature verification failed"));
    }

    #[test]
    fn rejects_path_traversal_and_unknown_placeholders() {
        let tmp = tempdir().unwrap();
        let mut bad: serde_json::Value = serde_json::from_str(&sample_descriptor_json()).unwrap();
        bad["executable"] = serde_json::json!("../escape.exe");
        let p = tmp.path().join("scanner.json");
        fs::write(&p, bad.to_string()).unwrap();
        assert!(ScannerDescriptor::load(&p).is_err());

        let mut bad2: serde_json::Value = serde_json::from_str(&sample_descriptor_json()).unwrap();
        bad2["invocation"]["args"] =
            serde_json::json!(["{shell:whoami}", "{output_dir}", "{report}"]);
        fs::write(&p, bad2.to_string()).unwrap();
        assert!(ScannerDescriptor::load(&p).is_err());
    }

    #[test]
    fn pinned_production_pubkey_decodes_and_rejects_untrusted_key() {
        let key = parse_ed25519_public_key(
            PINNED_SCANNER_CATALOG_PUBKEY_PEM,
            Path::new("pinned.pub.pem"),
        )
        .unwrap();
        let hex: String = key.as_bytes().iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "cae27bc40722e9214075cf54ae102fac53dda290b167517a564913f510f5edd4"
        );

        let tmp = tempdir().unwrap();
        let archive_path = tmp.path().join("n4.zip");
        fs::write(&archive_path, b"stub").unwrap();
        let signing_key = SigningKey::from_bytes(&[99u8; 32]);
        let catalog_json = serde_json::json!({
            "schemaVersion": 1,
            "keyId": PINNED_SCANNER_CATALOG_KEY_ID,
            "apps": {}
        })
        .to_string();
        let sig = signing_key.sign(catalog_json.as_bytes());
        let env = serde_json::json!({
            "schemaVersion": 1,
            "algorithm": "ed25519",
            "keyId": PINNED_SCANNER_CATALOG_KEY_ID,
            "signature": BASE64_STANDARD.encode(sig.to_bytes())
        })
        .to_string();
        let catalog_path = tmp.path().join("scanner-catalog.json");
        let sig_path = tmp.path().join("scanner-catalog.json.sig");
        fs::write(&catalog_path, &catalog_json).unwrap();
        fs::write(&sig_path, &env).unwrap();

        let err = install_webapp_archive(&InstallArchiveOptions {
            archive_path: &archive_path,
            install_root: &tmp.path().join("install"),
            catalog_path: Some(&catalog_path),
            catalog_sig_path: Some(&sig_path),
            pubkey_path: None,
            allow_unverified: false,
            dcm2niix_rel_path: "dcm2niix.exe",
            site_config: None,
            force: false,
        })
        .unwrap_err();
        assert!(err.to_string().contains("signature verification failed"));
    }

    #[test]
    fn ap_pa_hints_and_quantitative_optional_outputs_convert_to_valid_manifest() {
        use crate::roles::{assign_input_roles, SeriesRoleCandidate};

        let (ap_inc, ap_exc) = default_modality_hints(Some("_ap"));
        let (pa_inc, pa_exc) = default_modality_hints(Some("_pa"));
        assert!(ap_inc.contains(&"ap".to_string()));
        assert!(ap_exc.contains(&"pa".to_string()));
        assert!(pa_inc.contains(&"pa".to_string()));
        assert!(pa_exc.contains(&"ap".to_string()));

        let roles = vec![
            InputRoleSpec {
                id: "image1".to_string(),
                required: true,
                description_hints: ap_inc,
                exclude_hints: ap_exc,
                min_contrasts: 1,
                timing_source: None,
            },
            InputRoleSpec {
                id: "image2".to_string(),
                required: true,
                description_hints: pa_inc,
                exclude_hints: pa_exc,
                min_contrasts: 1,
                timing_source: None,
            },
        ];

        // Handles _PAT2 suffix and shared ProtocolName `TOPUP_AP_PA` cleanly.
        let pat2_cands = vec![
            SeriesRoleCandidate {
                series_uid: "1.1".to_string(),
                series_description: Some("ep2d_PA_PAT2".to_string()),
                protocol_name: Some("TOPUP_AP_PA".to_string()),
                contrast_count: 1,
            },
            SeriesRoleCandidate {
                series_uid: "1.2".to_string(),
                series_description: Some("ep2d_AP_PAT2".to_string()),
                protocol_name: Some("TOPUP_AP_PA".to_string()),
                contrast_count: 1,
            },
        ];
        let assigned = assign_input_roles(&roles, &pat2_cands).unwrap();
        assert_eq!(assigned.get("image1").map(String::as_str), Some("1.2"));
        assert_eq!(assigned.get("image2").map(String::as_str), Some("1.1"));

        // Rejects DTI_APT / T1 mapping / T2 SPACE false matches.
        let false_cands = vec![
            SeriesRoleCandidate {
                series_uid: "2.1".to_string(),
                series_description: Some("DTI_APT".to_string()),
                protocol_name: None,
                contrast_count: 1,
            },
            SeriesRoleCandidate {
                series_uid: "2.2".to_string(),
                series_description: Some("b0_PA".to_string()),
                protocol_name: None,
                contrast_count: 1,
            },
        ];
        assert!(assign_input_roles(&roles, &false_cands).is_err());

        let tmp = tempdir().unwrap();
        let mut doc: serde_json::Value = serde_json::from_str(&sample_descriptor_json()).unwrap();
        doc["app"] = serde_json::json!("sdc");
        doc["displayName"] = serde_json::json!("EPI Distortion Correction");
        doc["inputs"] = serde_json::json!([
            {"role": "image1", "type": "neuro:volume", "required": true, "modalityHint": "_ap"},
            {"role": "image2", "type": "neuro:volume", "required": true, "modalityHint": "_pa"}
        ]);
        doc["outputs"] = serde_json::json!([
            {
                "role": "corrected1",
                "seriesDescription": "SDC Corrected AP",
                "encoding": "intensity-image",
                "derivationDescription": "SDC AP",
                "required": true
            },
            {
                "role": "field",
                "seriesDescription": "B0 Field (Hz)",
                "encoding": "quantitative-map",
                "ucumUnit": "Hz",
                "derivationDescription": "SDC B0 field",
                "required": false
            }
        ]);
        doc["invocation"]["args"] = serde_json::json!([
            "{input:image1}",
            "{input:image2}",
            "{output_dir}",
            "--report",
            "{report}"
        ]);
        let p = tmp.path().join("scanner.json");
        fs::write(&p, doc.to_string()).unwrap();
        let desc = ScannerDescriptor::load(&p).unwrap();
        let manifest = desc
            .to_app_manifest(&p, Some("upstream"), "dcm2niix.exe", None)
            .unwrap();
        assert_eq!(manifest.outputs.len(), 2);
        assert_eq!(
            manifest.outputs[1].encoding,
            OutputEncodingKind::QuantitativeMap
        );
        assert_eq!(manifest.outputs[1].ucum_unit.as_deref(), Some("Hz"));
        assert!(!manifest.outputs[1].required);
    }

    #[test]
    fn quantitative_4d_descriptor_supports_negative_enum_freeform_options_and_empty_defaults() {
        let tmp = tempdir().unwrap();
        let mut doc: serde_json::Value = serde_json::from_str(&sample_descriptor_json()).unwrap();
        doc["app"] = serde_json::json!("dixon-fat");
        doc["displayName"] = serde_json::json!("Dixon Fat-Water");
        doc["inputs"] = serde_json::json!([
            {"role": "image", "type": "neuro:volume", "required": true, "modalityHint": "dixon", "minContrasts": 1},
            {"role": "phase", "type": "neuro:volume", "required": false, "modalityHint": "phase", "minContrasts": 4}
        ]);
        doc["options"] = serde_json::json!([
            {"name": "echoTimesMs", "type": "string", "default": "", "description": "Echo times in ms"},
            {"name": "phaseSign", "type": "string", "default": "auto", "enum": ["auto", "+1", "-1"], "description": "Phase sign"},
            {"name": "imagingFrequencyMHz", "type": "number", "default": 123.251, "description": "Larmor frequency"}
        ]);
        doc["outputs"] = serde_json::json!([
            {
                "role": "pdff",
                "seriesDescription": "Dixon PDFF",
                "encoding": "quantitative-map",
                "ucumUnit": "%",
                "derivationDescription": "Dixon PDFF",
                "required": true
            }
        ]);
        doc["invocation"]["args"] =
            serde_json::json!(["{input:image}", "{output_dir}", "--report", "{report}"]);
        doc["invocation"]["optionalArgs"] = serde_json::json!({
            "phase": ["--phase", "{input:phase}"]
        });
        doc["invocation"]["optionArgs"] = serde_json::json!({
            "echoTimesMs": ["--echo-times", "{opt:echoTimesMs}"],
            "phaseSign": ["--phase-sign", "{opt:phaseSign}"],
            "imagingFrequencyMHz": ["--imaging-frequency", "{opt:imagingFrequencyMHz}"]
        });
        let p = tmp.path().join("scanner.json");
        fs::write(&p, doc.to_string()).unwrap();
        let desc = ScannerDescriptor::load(&p).unwrap();
        let manifest = desc
            .to_app_manifest(&p, Some("upstream"), "dcm2niix.exe", None)
            .unwrap();
        let webapp = manifest.webapp.as_ref().unwrap();
        assert!(webapp.allow_4d_multiframe);
        assert!(!webapp.allow_4d_dwi);
        assert!(webapp.option_value_args.contains_key("echoTimesMs"));
        assert!(webapp.option_value_args.contains_key("phaseSign"));
        assert!(webapp.option_value_args.contains_key("imagingFrequencyMHz"));
        assert!(!webapp.args.iter().any(|a| a == "--echo-times"));

        // Empty-default free-form option is omitted from PRIDE XML, while non-empty defaults are kept.
        let xml = manifest.render_pride_xml();
        assert!(!xml.contains("echoTimesMs="));
        assert!(xml.contains("phaseSign=auto"));
        assert!(xml.contains("imagingFrequencyMHz=123.251"));

        // Runtime option overrides accept negative numbers, comma-separated lists, and "-1" enum.
        let inv = crate::args::JobInvocation::parse(
            "dixon-001",
            "2.25.1001",
            &[
                "echoTimesMs=1.2,2.4,3.6,4.8,6.0,7.2".to_string(),
                "phaseSign=-1".to_string(),
                "imagingFrequencyMHz=127.74".to_string(),
            ],
        )
        .unwrap();
        let resolved = manifest.resolve_options(&inv).unwrap();
        assert_eq!(
            resolved.get("echoTimesMs").map(String::as_str),
            Some("1.2,2.4,3.6,4.8,6.0,7.2")
        );
        assert_eq!(resolved.get("phaseSign").map(String::as_str), Some("-1"));

        // Negative comma-separated offsets like CEST offsetsPpm are accepted, while CLI flags are rejected.
        let inv_neg = crate::args::JobInvocation::parse(
            "dixon-002",
            "2.25.1001",
            &["echoTimesMs=-4.0,-3.5,3.5,4.0".to_string()],
        )
        .unwrap();
        assert!(manifest.resolve_options(&inv_neg).is_ok());

        let inv_flag = crate::args::JobInvocation::parse(
            "dixon-003",
            "2.25.1001",
            &["echoTimesMs=--malicious".to_string()],
        )
        .unwrap();
        assert!(manifest.resolve_options(&inv_flag).is_err());
    }
}
