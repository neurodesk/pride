//! Declarative per-app manifest (`app.toml`) and PRIDE XML configuration generator.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::args::JobInvocation;
use crate::{PrideError, Result};

/// Supported Neurodesk execution tiers on Philips PRIDE hosts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RuntimeTier {
    /// Native compiled Windows executable (e.g. `qsmxt.exe`, native Rust pipelines).
    NativeCli,
    /// Portable CPU ONNX inference (in-process `ort` or portable `neurodesk/webapps` CLI).
    PortableOnnx,
    /// Relocatable offline Windows Python bundle (escape hatch only).
    EmbeddedPython,
    /// Optional approved LAN offload to a Linux Neurocontainer server.
    LinuxSidecar,
}

/// Output DICOM encoding profile declared by an app manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OutputEncodingKind {
    /// Discrete unsigned 16-bit segmentation label map (identity scaling + label window).
    LabelMap,
    /// Continuous quantitative map with RWVM + UCUM units + Philips private scaling.
    QuantitativeMap,
    /// Burned-in QC / metrics report rendered as Classic MR frames.
    BurnedInReport,
}

/// PRIDE package configuration metadata used to generate `packageconfiguration/<App>.xml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PridePackageSpec {
    /// Human-readable package name displayed in PRIDE (`<PackageName>`).
    pub package_name: String,
    /// Deployment folder name under `G:\pride\<install_dir>\`.
    pub install_dir: String,
    /// Entry-point script inside `install_dir` (default `pride-launch.pl`).
    #[serde(default = "default_entrypoint")]
    pub entrypoint: String,
    /// Subdirectory under `<PrideInternalInputseries>\<guid>` holding intermediates & logs.
    pub work_dir_name: String,
    /// Whether PRIDE displays command arguments in its UI.
    #[serde(default = "default_true")]
    pub command_arguments_visible: bool,
    /// Whether PRIDE displays the package UI.
    #[serde(default = "default_true")]
    pub show_user_interface: bool,
}

fn default_entrypoint() -> String {
    "pride-launch.pl".to_string()
}

const fn default_true() -> bool {
    true
}

/// Input series bounds and role selectors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputSpec {
    /// Minimum number of `SeriesInstanceUID`s accepted in one PRIDE job.
    pub min_series: usize,
    /// Maximum number of `SeriesInstanceUID`s accepted in one PRIDE job.
    pub max_series: usize,
    /// Whether Enhanced MR (`1.2.840.10008.5.1.4.1.1.4.1`) input is accepted.
    #[serde(default)]
    pub allow_enhanced_mr: bool,
    /// Named acquisition roles expected by the app (e.g. `dess`, `mapss_t1rho`, `mapss_t2`).
    #[serde(default)]
    pub roles: Vec<InputRoleSpec>,
}

/// Explicit DICOM attribute carrying per-contrast acquisition timing (ms) for multi-contrast
/// quantitative fitting. Configured per input role rather than guessed by a fallback chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimingSource {
    /// `TriggerTime (0018,1060)` (or Enhanced `NominalCardiacTriggerDelayTime`).
    TriggerTime,
    /// `EchoTime (0018,0081)` (or Enhanced `EffectiveEchoTime`).
    EchoTime,
    /// `InversionTime (0018,0082)` (or Enhanced `InversionTimes[0]`).
    InversionTime,
}

/// Declarative selector for one logical input role inside a multi-series PRIDE export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputRoleSpec {
    /// Logical role identifier (e.g. `dess`, `mapss_t1rho`, `t1w`).
    pub id: String,
    /// Whether the job fails when no series matches this role.
    #[serde(default = "default_true")]
    pub required: bool,
    /// Optional case-insensitive substrings matched against `SeriesDescription` / `ProtocolName`.
    #[serde(default)]
    pub description_hints: Vec<String>,
    /// Minimum distinct echo/contrast groups required for this role.
    #[serde(default = "default_one")]
    pub min_contrasts: usize,
    /// Explicit DICOM timing tag carrying spin-lock / preparation / echo times (ms) for this role.
    #[serde(default)]
    pub timing_source: Option<TimingSource>,
}

const fn default_one() -> usize {
    1
}

/// Typed `name=value` command option exposed in PRIDE XML and validated by `pride-runner`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionSpec {
    /// Option name used in `name=value` command arguments.
    pub name: String,
    /// Default value serialized into `<CommandArguments>` when `expose_in_xml = true`.
    pub default: String,
    /// Optional whitelist of permitted values.
    #[serde(default)]
    pub allowed_values: Vec<String>,
    /// Whether this option is emitted into `<CommandArguments>` in the PRIDE XML.
    #[serde(default)]
    pub expose_in_xml: bool,
    /// Short human-readable explanation.
    #[serde(default)]
    pub description: String,
}

/// Declared output series contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputSeriesSpec {
    /// Logical output identifier (e.g. `cartilage_labels`, `t1rho_map`, `qc_report`).
    pub id: String,
    /// DICOM `SeriesDescription` written to the derived series.
    pub series_description: String,
    /// Encoding strategy for `pride-dicom`.
    pub encoding: OutputEncodingKind,
    /// UCUM unit code (required for `QuantitativeMap`, e.g. `"ms"`, `"10*-6"`).
    #[serde(default)]
    pub ucum_unit: Option<String>,
    /// Optional fixed linear slope (e.g. `"0.01"` for `0.01 ms/step`); omitted means dynamic min/max.
    #[serde(default)]
    pub fixed_slope: Option<String>,
}

/// Pinned external tool or model weight verified by `self-check` and `build-bundle.ps1`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedAsset {
    /// Logical asset identifier.
    pub id: String,
    /// Bundle-confined relative path inside the deployed PRIDE package folder.
    pub relative_path: String,
    /// Expected lowercase hex SHA-256 checksum of the **installed file** verified by `self-check`.
    #[serde(default)]
    pub file_sha256: Option<String>,
    /// Expected lowercase hex SHA-256 checksum of the upstream download archive for `build-bundle.ps1`.
    #[serde(default)]
    pub archive_sha256: Option<String>,
    /// Upstream download URL for `build-bundle.ps1`.
    #[serde(default)]
    pub source_url: Option<String>,
    /// License identifier or notice path required alongside the asset.
    #[serde(default)]
    pub license: Option<String>,
}

/// Preflight self-check command executed before `PrideImportExport_win_cs.exe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfCheckSpec {
    /// Bundle-confined relative path inside the deployed bundle to invoke.
    #[serde(default)]
    pub command: Option<String>,
    /// Expected lowercase hex SHA-256 of `command` (or matching an asset entry).
    #[serde(default)]
    pub command_sha256: Option<String>,
    /// Arguments passed to `command` during preflight.
    #[serde(default)]
    pub args: Vec<String>,
    /// Minimum free RAM (MiB) required before running.
    #[serde(default = "default_min_ram_mib")]
    pub min_free_ram_mib: u64,
}

const fn default_min_ram_mib() -> u64 {
    512
}

impl Default for SelfCheckSpec {
    fn default() -> Self {
        Self {
            command: None,
            command_sha256: None,
            args: Vec::new(),
            min_free_ram_mib: default_min_ram_mib(),
        }
    }
}

/// Top-level declarative app manifest (`apps/<app>/app.toml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppManifest {
    /// Short machine-safe app identifier (e.g. `probe`, `qsmxt`, `synthseg`, `qiba-msk`).
    pub id: String,
    /// Semantic version of this PRIDE package definition.
    pub version: String,
    /// Runtime execution tier.
    pub runtime_tier: RuntimeTier,
    /// PRIDE package installation and XML metadata.
    pub pride: PridePackageSpec,
    /// Input series constraints and role selectors.
    pub inputs: InputSpec,
    /// Preflight self-check settings.
    #[serde(default)]
    pub self_check: SelfCheckSpec,
    /// Accepted `name=value` runtime options.
    #[serde(default)]
    pub options: Vec<OptionSpec>,
    /// Declared derived DICOM outputs.
    #[serde(default)]
    pub outputs: Vec<OutputSeriesSpec>,
    /// Pinned external binaries, models, and config files.
    #[serde(default)]
    pub assets: Vec<PinnedAsset>,
}

impl AppManifest {
    /// Read and validate an `app.toml` manifest from disk.
    ///
    /// # Errors
    /// Returns [`PrideError::Io`] or [`PrideError::InvalidManifest`].
    pub fn load(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path).map_err(|source| PrideError::Io {
            action: "reading app manifest",
            path: path.to_path_buf(),
            source,
        })?;
        let manifest: Self = toml::from_str(&raw).map_err(|err| PrideError::InvalidManifest {
            path: path.to_path_buf(),
            reason: err.to_string(),
        })?;
        manifest.validate(path)?;
        Ok(manifest)
    }

    /// Perform semantic and path-confinement checks on the manifest fields.
    ///
    /// # Errors
    /// Returns [`PrideError::InvalidManifest`] if any invariant is violated.
    pub fn validate(&self, path: &Path) -> Result<()> {
        let fail = |reason: &str| PrideError::InvalidManifest {
            path: path.to_path_buf(),
            reason: reason.to_string(),
        };
        if self.id.is_empty()
            || !self
                .id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(fail("id must be lowercase ASCII alphanumeric or '-'"));
        }
        if self.inputs.min_series == 0 || self.inputs.min_series > self.inputs.max_series {
            return Err(fail("inputs.min_series must be >= 1 and <= max_series"));
        }
        let mut role_ids = BTreeSet::new();
        for role in &self.inputs.roles {
            if !is_valid_option_token(&role.id) {
                return Err(fail(&format!(
                    "input role id '{}' must be non-empty ASCII alphanumeric, '_' or '-'",
                    role.id
                )));
            }
            if !role_ids.insert(role.id.as_str()) {
                return Err(fail(&format!("duplicate input role id '{}'", role.id)));
            }
            if role.min_contrasts == 0 {
                return Err(fail(&format!(
                    "input role '{}' min_contrasts must be >= 1",
                    role.id
                )));
            }
        }
        if !is_safe_single_component(&self.pride.install_dir)
            || !is_safe_single_component(&self.pride.work_dir_name)
        {
            return Err(fail(
                "pride.install_dir and pride.work_dir_name must be safe single path components",
            ));
        }
        if self.pride.entrypoint != "pride-launch.pl" {
            return Err(fail(
                "pride.entrypoint must be 'pride-launch.pl' to match the packaged trampoline",
            ));
        }

        if let Some(ref cmd) = self.self_check.command {
            if !is_bundle_confined_relative_path(cmd) {
                return Err(fail(&format!(
                    "self_check.command '{cmd}' must be a bundle-confined relative path"
                )));
            }
            if let Some(ref hash) = self.self_check.command_sha256 {
                if !is_valid_sha256_hex(hash) {
                    return Err(fail("self_check.command_sha256 must be 64 hex characters"));
                }
            }
        }

        let mut asset_ids = BTreeSet::new();
        for asset in &self.assets {
            if !asset_ids.insert(asset.id.as_str()) {
                return Err(fail(&format!("duplicate asset id '{}'", asset.id)));
            }
            if !is_bundle_confined_relative_path(&asset.relative_path) {
                return Err(fail(&format!(
                    "asset '{}' relative_path '{}' must be a bundle-confined relative path",
                    asset.id, asset.relative_path
                )));
            }
            if let Some(ref hash) = asset.file_sha256 {
                if !is_valid_sha256_hex(hash) {
                    return Err(fail(&format!(
                        "asset '{}' file_sha256 must be 64 hex characters",
                        asset.id
                    )));
                }
            }
            if let Some(ref hash) = asset.archive_sha256 {
                if !is_valid_sha256_hex(hash) {
                    return Err(fail(&format!(
                        "asset '{}' archive_sha256 must be 64 hex characters",
                        asset.id
                    )));
                }
            }
        }

        for output in &self.outputs {
            if output.encoding == OutputEncodingKind::QuantitativeMap
                && output.ucum_unit.as_deref().unwrap_or("").is_empty()
            {
                return Err(fail(&format!(
                    "quantitative output '{}' must specify ucum_unit",
                    output.id
                )));
            }
            if let Some(ref raw_slope) = output.fixed_slope {
                let parsed: std::result::Result<f64, _> = raw_slope.parse();
                if !parsed.is_ok_and(|v| v.is_finite() && v > 0.0) {
                    return Err(fail(&format!(
                        "output '{}' fixed_slope '{raw_slope}' must be a finite positive number",
                        output.id
                    )));
                }
            }
        }

        let mut option_names = BTreeSet::new();
        for option in &self.options {
            if !is_valid_option_token(&option.name) {
                return Err(fail(&format!(
                    "option name '{}' must be non-empty ASCII alphanumeric, '_' or '-'",
                    option.name
                )));
            }
            if !option_names.insert(option.name.as_str()) {
                return Err(fail(&format!("duplicate option name '{}'", option.name)));
            }
            if option.default.is_empty()
                || option
                    .default
                    .chars()
                    .any(|c| c.is_whitespace() || c == '=' || c == '"' || c == '\'')
            {
                return Err(fail(&format!(
                    "option '{}' default '{}' must be a non-empty unquoted token without whitespace or '='",
                    option.name, option.default
                )));
            }
            for val in &option.allowed_values {
                if val.is_empty()
                    || val
                        .chars()
                        .any(|c| c.is_whitespace() || c == '=' || c == '"' || c == '\'')
                {
                    return Err(fail(&format!(
                        "option '{}' allowed value '{}' contains disallowed whitespace/quotes",
                        option.name, val
                    )));
                }
            }
            if !option.allowed_values.is_empty()
                && !option.allowed_values.iter().any(|v| v == &option.default)
            {
                return Err(fail(&format!(
                    "option '{}' default '{}' is not in allowed_values",
                    option.name, option.default
                )));
            }
        }
        Ok(())
    }

    /// Validate that `bundle_dir` is an existing real directory (not a symbolic link, even when
    /// passed with a trailing path separator) and return its canonical path.
    ///
    /// # Errors
    /// Returns [`PrideError::SymlinkRefused`] or [`PrideError::Io`].
    pub fn validate_bundle_root(bundle_dir: &Path) -> Result<PathBuf> {
        // Strip trailing path separators via Path::components() so Unix symlink_metadata inspects
        // the directory entry itself rather than following a symlinked directory.
        let normalized: PathBuf = bundle_dir.components().collect();
        let target = if normalized.as_os_str().is_empty() {
            bundle_dir
        } else {
            normalized.as_path()
        };
        let root_meta = fs::symlink_metadata(target).map_err(|source| PrideError::Io {
            action: "inspecting bundle root",
            path: bundle_dir.to_path_buf(),
            source,
        })?;
        if root_meta.file_type().is_symlink() {
            return Err(PrideError::SymlinkRefused {
                path: bundle_dir.to_path_buf(),
            });
        }
        if !root_meta.file_type().is_dir() {
            return Err(PrideError::Io {
                action: "validating bundle root directory",
                path: bundle_dir.to_path_buf(),
                source: std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "bundle root is not a directory",
                ),
            });
        }
        fs::canonicalize(target).map_err(|source| PrideError::Io {
            action: "canonicalizing bundle root",
            path: bundle_dir.to_path_buf(),
            source,
        })
    }

    /// Open a bundle-confined regular file inside `bundle_dir`, refusing symlinks at `bundle_dir`
    /// or any relative path segment, verifying canonical confinement, and returning both the
    /// canonical path and the already-opened [`fs::File`] handle so callers hash the verified descriptor.
    ///
    /// On Windows, opens with `FILE_SHARE_READ` only (denying concurrent write/delete/rename) so
    /// the verified file cannot be substituted while the handle remains open.
    ///
    /// # Errors
    /// Returns [`PrideError::InvalidManifest`], [`PrideError::SymlinkRefused`],
    /// [`PrideError::MissingAsset`], or [`PrideError::Io`].
    pub fn open_confined_file(
        &self,
        bundle_dir: &Path,
        relative_path: &str,
    ) -> Result<(PathBuf, fs::File)> {
        if !is_bundle_confined_relative_path(relative_path) {
            return Err(PrideError::InvalidManifest {
                path: bundle_dir.join("app.toml"),
                reason: format!("unconfined bundle path '{relative_path}'"),
            });
        }
        let canon_root = Self::validate_bundle_root(bundle_dir)?;

        let mut current = canon_root.clone();
        for comp in Path::new(relative_path).components() {
            let Component::Normal(seg) = comp else {
                return Err(PrideError::InvalidManifest {
                    path: bundle_dir.join("app.toml"),
                    reason: format!("unconfined bundle path '{relative_path}'"),
                });
            };
            current.push(seg);
            let meta = fs::symlink_metadata(&current).map_err(|err| {
                if err.kind() == std::io::ErrorKind::NotFound {
                    PrideError::MissingAsset {
                        path: current.clone(),
                    }
                } else {
                    PrideError::Io {
                        action: "inspecting bundle asset",
                        path: current.clone(),
                        source: err,
                    }
                }
            })?;
            if meta.file_type().is_symlink() {
                return Err(PrideError::SymlinkRefused { path: current });
            }
        }
        let pre_meta = fs::symlink_metadata(&current).map_err(|source| PrideError::Io {
            action: "inspecting bundle asset",
            path: current.clone(),
            source,
        })?;
        if !pre_meta.file_type().is_file() {
            return Err(PrideError::MissingAsset { path: current });
        }
        let file = open_read_locked(&current).map_err(|source| PrideError::Io {
            action: "opening bundle asset",
            path: current.clone(),
            source,
        })?;
        let opened_meta = file.metadata().map_err(|source| PrideError::Io {
            action: "inspecting opened bundle asset",
            path: current.clone(),
            source,
        })?;
        if !opened_meta.is_file() {
            return Err(PrideError::MissingAsset { path: current });
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if opened_meta.dev() != pre_meta.dev() || opened_meta.ino() != pre_meta.ino() {
                return Err(PrideError::SymlinkRefused { path: current });
            }
        }
        let canon_file = fs::canonicalize(&current).map_err(|source| PrideError::Io {
            action: "canonicalizing bundle asset",
            path: current.clone(),
            source,
        })?;
        if !canon_file.starts_with(&canon_root) {
            return Err(PrideError::SymlinkRefused { path: current });
        }
        Ok((canon_file, file))
    }

    /// Resolve a bundle-confined relative path inside `bundle_dir`, refusing symlinks and path escape.
    ///
    /// # Errors
    /// Returns [`PrideError::InvalidManifest`], [`PrideError::SymlinkRefused`],
    /// [`PrideError::MissingAsset`], or [`PrideError::Io`].
    pub fn resolve_confined_file(&self, bundle_dir: &Path, relative_path: &str) -> Result<PathBuf> {
        let (path, _) = self.open_confined_file(bundle_dir, relative_path)?;
        Ok(path)
    }

    /// Validate a parsed [`JobInvocation`] against this manifest and return effective option values.
    ///
    /// # Errors
    /// Returns [`PrideError::SeriesCountOutOfBounds`], [`PrideError::UnknownOption`], or
    /// [`PrideError::InvalidCommandOption`].
    pub fn resolve_options(&self, invocation: &JobInvocation) -> Result<BTreeMap<String, String>> {
        let count = invocation.series_uids.len();
        if count < self.inputs.min_series || count > self.inputs.max_series {
            return Err(PrideError::SeriesCountOutOfBounds {
                app: self.id.clone(),
                min: self.inputs.min_series,
                max: self.inputs.max_series,
                actual: count,
            });
        }

        let mut resolved = BTreeMap::new();
        for spec in &self.options {
            resolved.insert(spec.name.clone(), spec.default.clone());
        }
        for (key, value) in &invocation.options {
            let Some(spec) = self.options.iter().find(|opt| &opt.name == key) else {
                return Err(PrideError::UnknownOption {
                    app: self.id.clone(),
                    key: key.clone(),
                });
            };
            if !spec.allowed_values.is_empty()
                && !spec.allowed_values.iter().any(|allowed| allowed == value)
            {
                return Err(PrideError::InvalidCommandOption {
                    raw: format!("{key}={value}"),
                });
            }
            resolved.insert(key.clone(), value.clone());
        }
        Ok(resolved)
    }

    /// Render the canonical Philips PRIDE package configuration XML for this app.
    pub fn render_pride_xml(&self) -> String {
        let command_args = self
            .options
            .iter()
            .filter(|opt| opt.expose_in_xml)
            .map(|opt| format!("{}={}", opt.name, opt.default))
            .collect::<Vec<_>>()
            .join(" ");
        let command_line = format!(
            "\"g:\\pride\\{}\\{}\"",
            self.pride.install_dir, self.pride.entrypoint
        );
        format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
             <PrideConfiguration xmlns:xsd=\"http://www.w3.org/2001/XMLSchema\" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\">\n\
             <PackageName>{}</PackageName>\n\
             <CommandLine>{}</CommandLine>\n\
             <CommandArguments>{}</CommandArguments>\n\
             <CommandArgumentsVisible>{}</CommandArgumentsVisible>\n\
             <ShowUserInterface>{}</ShowUserInterface>\n\
             </PrideConfiguration>\n",
            xml_escape(&self.pride.package_name),
            xml_escape(&command_line),
            xml_escape(&command_args),
            self.pride.command_arguments_visible,
            self.pride.show_user_interface,
        )
    }

    /// Verify that an existing XML file matches [`Self::render_pride_xml`].
    ///
    /// # Errors
    /// Returns [`PrideError::Io`] or [`PrideError::XmlDrift`].
    pub fn verify_pride_xml(&self, xml_path: &Path) -> Result<()> {
        let actual = fs::read_to_string(xml_path).map_err(|source| PrideError::Io {
            action: "reading PRIDE XML",
            path: xml_path.to_path_buf(),
            source,
        })?;
        let normalize = |text: &str| text.replace("\r\n", "\n");
        if normalize(&actual) != normalize(&self.render_pride_xml()) {
            return Err(PrideError::XmlDrift {
                path: xml_path.to_path_buf(),
            });
        }
        Ok(())
    }
}

/// Compute lowercase hex SHA-256 from an already-opened [`Read`] handle.
///
/// # Errors
/// Returns [`PrideError::Io`] on read failure.
pub fn sha256_reader(reader: &mut impl Read, path: &Path) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = [0_u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf).map_err(|source| PrideError::Io {
            action: "reading file for SHA-256",
            path: path.to_path_buf(),
            source,
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

/// Compute lowercase hex SHA-256 of a file on disk.
///
/// # Errors
/// Returns [`PrideError::Io`] on read failure.
pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file = File::open(path).map_err(|source| PrideError::Io {
        action: "opening file for SHA-256",
        path: path.to_path_buf(),
        source,
    })?;
    sha256_reader(&mut file, path)
}

/// Return `true` when `raw` is a safe relative path with only normal components (no `..`, root, or drive prefix).
pub fn is_bundle_confined_relative_path(raw: &str) -> bool {
    if raw.is_empty() || raw.contains('\\') || raw.contains(':') {
        return false;
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        return false;
    }
    let mut count = 0usize;
    for comp in path.components() {
        match comp {
            Component::Normal(_) => count += 1,
            _ => return false,
        }
    }
    count > 0
}

fn open_read_locked(path: &Path) -> std::io::Result<File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_SHARE_READ (0x1) only: blocks concurrent write, rename, and delete while open.
        const FILE_SHARE_READ: u32 = 0x0000_0001;
        fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(path)
    }
    #[cfg(not(windows))]
    {
        File::open(path)
    }
}

fn is_safe_single_component(raw: &str) -> bool {
    !raw.is_empty()
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_valid_option_token(raw: &str) -> bool {
    !raw.is_empty()
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_valid_sha256_hex(raw: &str) -> bool {
    raw.len() == 64 && raw.bytes().all(|b| b.is_ascii_hexdigit())
}

fn xml_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_manifest() -> AppManifest {
        toml::from_str(
            r#"
id = "qiba-msk"
version = "0.1.0"
runtime_tier = "portable-onnx"

[pride]
package_name = "Inline QIBA MSK Pride"
install_dir = "inlineQibaMskPride"
work_dir_name = "qiba-msk-work"

[inputs]
min_series = 2
max_series = 4
allow_enhanced_mr = true

[[options]]
name = "seg_model"
default = "goyal_sagittal"
allowed_values = ["goyal_sagittal"]
expose_in_xml = true

[[outputs]]
id = "t1rho_map"
series_description = "MAPSS T1rho (ms)"
encoding = "quantitative-map"
ucum_unit = "ms"
fixed_slope = "0.01"
"#,
        )
        .unwrap()
    }

    #[test]
    fn renders_expected_pride_xml_and_validates_options() {
        let manifest = sample_manifest();
        manifest.validate(Path::new("app.toml")).unwrap();
        let xml = manifest.render_pride_xml();
        assert!(xml.contains("<PackageName>Inline QIBA MSK Pride</PackageName>"));
        assert!(xml.contains(
            r#"<CommandLine>"g:\pride\inlineQibaMskPride\pride-launch.pl"</CommandLine>"#
        ));
        assert!(xml.contains("<CommandArguments>seg_model=goyal_sagittal</CommandArguments>"));

        let inv = JobInvocation::parse("job1", "1.2.3,1.2.4", &[]).unwrap();
        let opts = manifest.resolve_options(&inv).unwrap();
        assert_eq!(
            opts.get("seg_model").map(String::as_str),
            Some("goyal_sagittal")
        );

        let bad_count = JobInvocation::parse("job1", "1.2.3", &[]).unwrap();
        assert!(manifest.resolve_options(&bad_count).is_err());

        let unknown_opt =
            JobInvocation::parse("job1", "1.2.3,1.2.4", &["bogus=1".to_string()]).unwrap();
        assert!(manifest.resolve_options(&unknown_opt).is_err());
    }

    #[test]
    fn rejects_unconfined_paths_duplicate_options_and_whitespace_defaults() {
        assert!(!is_bundle_confined_relative_path("../escape.exe"));
        assert!(!is_bundle_confined_relative_path("/abs/path"));
        assert!(!is_bundle_confined_relative_path("C:/win/path"));
        assert!(is_bundle_confined_relative_path(
            "models/goyal_sagittal.onnx"
        ));

        let mut bad = sample_manifest();
        bad.options[0].default = "has space".to_string();
        assert!(bad.validate(Path::new("app.toml")).is_err());

        let mut dup = sample_manifest();
        dup.options.push(dup.options[0].clone());
        assert!(dup.validate(Path::new("app.toml")).is_err());

        let mut bad_entry = sample_manifest();
        bad_entry.pride.entrypoint = "other.pl".to_string();
        assert!(bad_entry.validate(Path::new("app.toml")).is_err());
    }
}
