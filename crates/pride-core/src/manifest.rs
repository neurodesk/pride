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
    /// Continuous anatomical MR intensity image (linear scaling + percentile window, no RWVM).
    IntensityImage,
    /// Continuous quantitative map with RWVM + UCUM units + Philips private scaling.
    QuantitativeMap,
    /// Burned-in QC / metrics report rendered as Classic MR frames.
    BurnedInReport,
}

/// Geometry strategy used when writing a webapp NIfTI output back to Classic MR DICOM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WebappGridMode {
    /// Resample the NIfTI volume onto each source Classic MR slice in physical LPS coordinates.
    SourceSlices,
    /// Export the NIfTI volume on its own orthogonal slice grid (e.g. SynthSR 1 mm isotropic).
    NiftiGrid,
}

/// Resampling contract verified between the `dcm2niix` input NIfTI and the webapp output NIfTI
/// before DICOM conversion and publication.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WebappGridCheck {
    /// Output shape and affine must match the `dcm2niix` input NIfTI within `1e-3 mm` (e.g. N4).
    ExactInput,
    /// Output shape and affine must match the exact 1 mm isotropic `resample_1mm` transform (e.g. SynthSR).
    #[serde(rename = "resample-1mm")]
    Resample1mm,
    /// Output must match either the exact `dcm2niix` input grid or the 1 mm `resample_1mm` grid (e.g. SynthSeg).
    #[serde(rename = "resample-1mm-or-input")]
    Resample1mmOrInput,
    /// Output must match either the exact input grid or an edge-aligned downsampled grid (e.g. FLAMeS).
    EdgeAligned,
    /// Output lives in an independent NIfTI coordinate grid (e.g. MNI152 template space such as SYNcro).
    /// Validates non-zero dimensions and finite positive voxel spacing without requiring native FOV overlap.
    None,
}

/// Packaging layout of an upstream `neurodesk/webapps` release ZIP archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WebappArchiveLayout {
    /// Archive contains a single versioned top-level directory stripped during staging (default).
    #[default]
    SingleTopDir,
    /// Archive places the entry executable and sibling files directly at archive root (e.g. SynthSR).
    Flat,
}

/// Deterministic output contract for a declarative `[webapp]` NIfTI CLI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum WebappOutputSpec {
    /// CLI writes into an empty output directory at a fixed filename (e.g. `defaced.nii`).
    DirectoryExact {
        /// Exact output NIfTI filename inside the empty output directory.
        filename: String,
    },
    /// CLI writes into an empty output directory at `<input_stem><suffix>` (e.g. `_synthseg.nii.gz`).
    DirectoryStemSuffix {
        /// Suffix appended to the input NIfTI stem (including `.nii` or `.nii.gz`).
        suffix: String,
    },
    /// CLI writes into an empty output directory at `<input_stem>_<resolved_option><suffix><extension>`
    /// (e.g. Brainchop `<stem>_mindmap.nii`, Brain Extraction `<stem>_synthstrip_brain.nii`).
    DirectoryStemOptionSuffix {
        /// Declared `[[options]]` name whose resolved value is appended after `_`.
        option: String,
        /// Optional static suffix inserted between `<resolved_option>` and `extension`
        /// (e.g. `"_brain"` or `"_mask"`; empty by default).
        #[serde(default)]
        suffix: String,
        /// NIfTI file extension (strictly `".nii"` or `".nii.gz"`).
        extension: String,
    },
    /// CLI writes into an empty output directory using BIDS derivative naming (`<stem>_desc-<desc>[_<suffix>].nii.gz`, matching `@neurodesk/webapp-components`).
    DirectoryBidsDerivative {
        /// BIDS `desc-<desc>` entity label (e.g. `"n4"`).
        desc: String,
    },
    /// CLI writes directly to an explicit output file path (`{output_file}` placeholder).
    File {
        /// Output filename created inside the private webapp output directory.
        filename: String,
    },
    /// CLI emits a structured `--report <file>` JSON manifest; select the artifact matching `role`.
    ReportRole {
        /// Artifact role declared in `scanner.json` outputs and `--report` JSON.
        role: String,
        /// Optional explicit output filename when the CLI also uses `{output_file}`.
        #[serde(default)]
        output_filename: Option<String>,
    },
}

/// Additional derived output produced by the same `[webapp]` CLI invocation (mapped in order
/// to `[[outputs]]` entries `1..`, published as `S02_IM_*.dcm`, `S03_IM_*.dcm`, etc.).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebappExtraOutputSpec {
    /// Deterministic output filename selector inside `{output_dir}` (must be a directory output kind).
    pub output: WebappOutputSpec,
    /// DICOM `ImageType (0008,0008)` value written to derived frames for this output.
    pub image_type: String,
    /// DICOM `DerivationDescription (0008,2111)` value written to derived frames for this output.
    pub derivation_description: String,
    /// Whether publishing requires at least one non-zero voxel in this output (`true` by default).
    #[serde(default = "default_true")]
    pub require_nonzero_voxels: bool,
}

/// Boolean option CLI argument branches (`{ "true": [...], "false": [...] }`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoolOptionArgs {
    /// Arguments appended when the boolean option resolves to `"true"`.
    #[serde(default)]
    pub true_args: Vec<String>,
    /// Arguments appended when the boolean option resolves to `"false"`.
    #[serde(default)]
    pub false_args: Vec<String>,
}

/// Declarative `dcm2niix` -> NIfTI CLI -> Classic MR DICOM pipeline (`[webapp]`).
///
/// Supports single-series 3D inputs, multi-series/multi-contrast 3D inputs via `[[inputs.roles]]`
/// + `optional_role_args`, and 4D diffusion MRI inputs via `allow_4d_dwi = true`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebappPipelineSpec {
    /// Declared `[[assets]].id` for the bundled webapp executable.
    pub cli_asset_id: String,
    /// Declared `[[assets]].id` for bundled `dcm2niix` (default `"dcm2niix"`).
    #[serde(default = "default_dcm2niix_asset_id")]
    pub dcm2niix_asset_id: String,
    /// Direct argument vector template; placeholders MUST be whole arguments (`{input}`,
    /// `{input:<role_id>}`, `{input_bval}` when `allow_4d_dwi = true`, `{output_dir}`,
    /// `{output_file}`, or `{opt:<option_name>}`).
    pub args: Vec<String>,
    /// Optional argument templates appended in declared `[[inputs.roles]]` order whenever a
    /// matching `required = false` role is present in a multi-series export
    /// (e.g., `flair = ["--flair", "{input:flair}"]`).
    #[serde(default)]
    pub optional_role_args: BTreeMap<String, Vec<String>>,
    /// Boolean option CLI flag branches appended when a boolean option resolves to `"true"` or `"false"`.
    #[serde(default)]
    pub option_bool_args: BTreeMap<String, BoolOptionArgs>,
    /// Value-bearing option CLI argument templates appended only when the resolved option value is
    /// non-empty (e.g. `echoTimesMs = ["--echo-times", "{opt:echoTimesMs}"]`).
    #[serde(default)]
    pub option_value_args: BTreeMap<String, Vec<String>>,
    /// Deterministic primary output target and filename selector (mapped to `[[outputs]][0]` / `S01`).
    pub output: WebappOutputSpec,
    /// Optional additional outputs produced in `{output_dir}` by the same CLI invocation
    /// (mapped in order to `[[outputs]][1..]` / `S02`, `S03`, ...).
    #[serde(default)]
    pub extra_outputs: Vec<WebappExtraOutputSpec>,
    /// DICOM output geometry mode (`source-slices` or `nifti-grid`).
    #[serde(default = "default_webapp_grid_mode")]
    pub grid_mode: WebappGridMode,
    /// DICOM `ImageType (0008,0008)` value written to derived frames.
    pub image_type: String,
    /// DICOM `DerivationDescription (0008,2111)` value written to derived frames.
    pub derivation_description: String,
    /// Minimum percentage (`1..=100`, default `50`) of source slice pixel centers whose physical
    /// LPS coordinates must fall inside the output NIfTI volume before publishing.
    #[serde(default = "default_min_in_bounds_percent")]
    pub min_in_bounds_percent: u8,
    /// Whether publishing requires at least one non-zero voxel in the output (`true` by default;
    /// set `false` for lesion detectors like FLAMeS where healthy scans legitimately have 0 lesions).
    #[serde(default = "default_true")]
    pub require_nonzero_voxels: bool,
    /// Resampling contract validated between `dcm2niix` input NIfTI and webapp output NIfTI.
    #[serde(default = "default_webapp_grid_check")]
    pub grid_check: WebappGridCheck,
    /// Optional per-app wall-clock timeout in seconds (`1..=86400`; defaults to `DEFAULT_ENGINE_TIMEOUT`).
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// Optional hard Windows Job Object memory ceiling in MiB (`256..=1048576`) enforced on
    /// scanner consoles so runaway inference jobs cannot starve the host OS.
    #[serde(default)]
    pub max_memory_mib: Option<u64>,
    /// Packaging layout of the upstream webapp release archive (`single-top-dir` default, or `flat`).
    #[serde(default)]
    pub archive_layout: WebappArchiveLayout,
    /// Optional declared boolean `[[options]]` entry (`default = "false"`,
    /// `allowed_values = ["false", "true"]`, not interpolated in `args`) that permits an operator
    /// to explicitly bypass `[[inputs.roles]]` description-hint matching for non-standard site
    /// protocol names while recording the override in DICOM metadata and `job-summary.json`.
    #[serde(default)]
    pub role_override_option: Option<String>,
    /// Whether to emit an additional derived-pixels-only 512x512 burned-in segmentation QC report
    /// frame (`DerivedOutputMode::BurnedInReport`, zero source MR pixels with patient-linked DICOM
    /// header) summarized from the first `LabelMap` output. When `true`, `[[outputs]]` must include
    /// one trailing `encoding = "burned-in-report"` entry.
    #[serde(default)]
    pub emit_qc_report: bool,
    /// Opt-in flag enabling 4D diffusion MRI (`(nx, ny, nz, nt)` NIfTI + `.bval` sidecar) input
    /// and multi-volume derived Classic MR output (e.g., Patch2Self `dwidenoise`).
    #[serde(default)]
    pub allow_4d_dwi: bool,
    /// Opt-in flag enabling general 4D multi-frame / multi-echo / multi-TI / dynamic / cine / CEST
    /// non-DWI MR input stacks whose CLI emits 3D derived maps written onto the deduplicated unique
    /// spatial slice stack (also accepts ordinary 3D stacks with `nt == 1`).
    #[serde(default)]
    pub allow_4d_multiframe: bool,
}

/// Declarative offline Windows bundle packaging and verification policy (`[packaging]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackagingSpec {
    /// Whether the offline Windows bundle requires app-local pinned Visual C++ 14.40+ DLLs.
    #[serde(default)]
    pub requires_vc_runtime: bool,
    /// Optional extra bundle-confined directory inside `<install_dir>` where app-local VC++
    /// runtime DLLs must also be staged (e.g. `synthseg/app/node_modules/onnxruntime-node/bin/napi-v6/win32/x64`).
    #[serde(default)]
    pub vc_extra_rel_dir: Option<String>,
    /// Whether ALL `.dll` and `.node` native libraries are forbidden inside the bundle
    /// (enforced for pure-WASM zero-DLL bundles such as `n4`, `brainchop`, `degibbs`).
    #[serde(default)]
    pub disallow_native_libs: bool,
    /// Optional bundle-confined directory inside `<install_dir>` where upstream native `.dll`
    /// and `.node` binaries are permitted (e.g. `synthseg`, `totalsegmentator`).
    #[serde(default)]
    pub allowed_native_subtree: Option<String>,
    /// Bundle-confined relative paths inside `<install_dir>` to required non-empty upstream
    /// license/notice files verified by `verify-bundle.ps1` and `scripts/sync_webapps.py`.
    #[serde(default)]
    pub required_notices: Vec<String>,
}

fn default_dcm2niix_asset_id() -> String {
    "dcm2niix".to_string()
}

const fn default_webapp_grid_mode() -> WebappGridMode {
    WebappGridMode::SourceSlices
}

const fn default_webapp_grid_check() -> WebappGridCheck {
    WebappGridCheck::ExactInput
}

const fn default_min_in_bounds_percent() -> u8 {
    50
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
    /// Optional case-insensitive substrings that disqualify a candidate series from this role
    /// (e.g. `["t1", "t1w"]` on a T2-FLAIR role so `T1W_FLAIR` is rejected).
    #[serde(default)]
    pub exclude_hints: Vec<String>,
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
    /// Whether this output series is required; when `false`, a CLI `--report` omitting the role is skipped.
    #[serde(default = "default_true")]
    pub required: bool,
    /// Whether this output series must remain 4D (`dwi-4d` encoding); rejects truncated 3D outputs.
    #[serde(default)]
    pub expect_4d: bool,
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
    /// Optional declarative single-series `neurodesk/webapps` NIfTI pipeline (`[webapp]`).
    #[serde(default)]
    pub webapp: Option<WebappPipelineSpec>,
    /// Declarative offline Windows bundle packaging and verification policy (`[packaging]`).
    pub packaging: PackagingSpec,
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
            if let Some(ref url) = asset.source_url {
                if !is_allowed_asset_source_url(url) {
                    return Err(fail(&format!(
                        "asset '{}' source_url '{url}' must be an https:// URL on an allowed upstream host (github.com, raw.githubusercontent.com, or commit-pinned huggingface.co/resolve/<40-hex-sha>/...) with no whitespace",
                        asset.id
                    )));
                }
                if asset.archive_sha256.is_none() {
                    return Err(fail(&format!(
                        "asset '{}' defines source_url without a pinned archive_sha256",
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
            if option.default.is_empty() {
                if !option.allowed_values.is_empty() || option.expose_in_xml {
                    return Err(fail(&format!(
                        "option '{}' default '{}' must be a non-empty unquoted token without whitespace or '='",
                        option.name, option.default
                    )));
                }
            } else if option
                .default
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || c == '=' || c == '"' || c == '\'')
            {
                return Err(fail(&format!(
                    "option '{}' default '{}' must be a non-empty unquoted token without whitespace or '='",
                    option.name, option.default
                )));
            }
            for val in &option.allowed_values {
                if val.is_empty()
                    || val.chars().any(|c| {
                        c.is_whitespace() || c.is_control() || c == '=' || c == '"' || c == '\''
                    })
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
        if let Some(ref webapp) = self.webapp {
            self.validate_webapp_spec(webapp, path)?;
        }
        self.validate_packaging_spec(path)?;
        Ok(())
    }

    fn validate_packaging_spec(&self, path: &Path) -> Result<()> {
        let fail = |reason: String| PrideError::InvalidManifest {
            path: path.to_path_buf(),
            reason,
        };
        let pkg = &self.packaging;
        if let Some(ref extra) = pkg.vc_extra_rel_dir {
            if !is_safe_packaging_rel_path(extra) {
                return Err(fail(format!(
                    "packaging.vc_extra_rel_dir '{extra}' must be a confined forward-slash relative path"
                )));
            }
            if !pkg.requires_vc_runtime {
                return Err(fail(
                    "packaging.vc_extra_rel_dir requires packaging.requires_vc_runtime = true"
                        .to_string(),
                ));
            }
        }
        if let Some(ref sub) = pkg.allowed_native_subtree {
            if !is_safe_packaging_rel_path(sub) {
                return Err(fail(format!(
                    "packaging.allowed_native_subtree '{sub}' must be a confined forward-slash relative path"
                )));
            }
        }
        if pkg.disallow_native_libs
            && (pkg.requires_vc_runtime
                || pkg.vc_extra_rel_dir.is_some()
                || pkg.allowed_native_subtree.is_some())
        {
            return Err(fail(
                "packaging.disallow_native_libs = true forbids requires_vc_runtime, vc_extra_rel_dir, and allowed_native_subtree"
                    .to_string(),
            ));
        }
        if let (Some(ref sub), Some(ref extra)) =
            (&pkg.allowed_native_subtree, &pkg.vc_extra_rel_dir)
        {
            let sub_prefix = format!("{sub}/");
            if extra != sub && !extra.starts_with(&sub_prefix) {
                return Err(fail(format!(
                    "packaging.vc_extra_rel_dir '{extra}' must lie inside packaging.allowed_native_subtree '{sub}'"
                )));
            }
        }
        const BUILTIN_ROOT_NOTICES: &[&str] = &[
            "notice",
            "neurodesk-pride.license",
            "third_party_notices.txt",
            "package-manifest.txt",
        ];
        let mut seen_notices = BTreeSet::new();
        for notice in &pkg.required_notices {
            if !is_safe_packaging_rel_path(notice) {
                return Err(fail(format!(
                    "packaging.required_notices entry '{notice}' must be a confined forward-slash relative path"
                )));
            }
            let lowered = notice.to_lowercase();
            if BUILTIN_ROOT_NOTICES.contains(&lowered.as_str()) {
                return Err(fail(format!(
                    "packaging.required_notices entry '{notice}' is a built-in neurodesk-pride root file and cannot stand in for an upstream license/notice"
                )));
            }
            if !seen_notices.insert(lowered) {
                return Err(fail(format!(
                    "duplicate packaging.required_notices entry '{notice}'"
                )));
            }
        }
        if let Some(ref webapp) = self.webapp {
            if !pkg.required_notices.iter().any(|n| n == "dcm2niix.LICENSE") {
                return Err(fail(
                    "webapp manifests must include 'dcm2niix.LICENSE' in packaging.required_notices"
                        .to_string(),
                ));
            }
            let cli_dir_prefix = self
                .assets
                .iter()
                .find(|a| a.id == webapp.cli_asset_id)
                .and_then(|a| a.relative_path.rsplit_once('/').map(|(dir, _)| dir))
                .map(|dir| format!("{dir}/"));
            let has_upstream_notice = match cli_dir_prefix {
                Some(ref prefix) => pkg.required_notices.iter().any(|n| n.starts_with(prefix)),
                None => pkg.required_notices.iter().any(|n| n != "dcm2niix.LICENSE"),
            };
            if !has_upstream_notice {
                let expected_hint = cli_dir_prefix
                    .as_deref()
                    .map_or("upstream", |p| p.trim_end_matches('/'));
                return Err(fail(format!(
                    "webapp manifests must declare at least one upstream license/notice file under '{expected_hint}/' in packaging.required_notices"
                )));
            }
        }
        if let Some(ref sub) = pkg.allowed_native_subtree {
            let sub_prefix = format!("{sub}/");
            if !pkg
                .required_notices
                .iter()
                .any(|n| n.starts_with(&sub_prefix))
            {
                return Err(fail(format!(
                    "manifests with packaging.allowed_native_subtree = '{sub}' must declare at least one upstream license/notice file under '{sub}/' in packaging.required_notices"
                )));
            }
        }
        Ok(())
    }

    fn validate_webapp_output_spec(
        &self,
        webapp: &WebappPipelineSpec,
        spec: &WebappOutputSpec,
        allow_file: bool,
        path: &Path,
    ) -> Result<bool> {
        let fail = |reason: String| PrideError::InvalidManifest {
            path: path.to_path_buf(),
            reason,
        };
        match spec {
            WebappOutputSpec::File { filename } => {
                if !allow_file {
                    return Err(fail(
                        "webapp.extra_outputs cannot use output kind 'file'; use a directory output kind"
                            .to_string(),
                    ));
                }
                if !is_safe_nifti_filename(filename) {
                    return Err(fail(format!(
                        "unsafe webapp output filename '{filename}': expected a single Windows-safe .nii or .nii.gz filename"
                    )));
                }
                Ok(true)
            }
            WebappOutputSpec::DirectoryExact { filename } => {
                if !is_safe_nifti_filename(filename) {
                    return Err(fail(format!(
                        "unsafe webapp output filename '{filename}': expected a single Windows-safe .nii or .nii.gz filename"
                    )));
                }
                Ok(false)
            }
            WebappOutputSpec::DirectoryStemSuffix { suffix } => {
                if !is_safe_nifti_suffix(suffix) {
                    return Err(fail(format!(
                        "unsafe webapp output suffix '{suffix}': expected a Windows-safe suffix ending in .nii or .nii.gz"
                    )));
                }
                Ok(false)
            }
            WebappOutputSpec::DirectoryStemOptionSuffix {
                option,
                suffix,
                extension,
            } => {
                if extension != ".nii" && extension != ".nii.gz" {
                    return Err(fail(format!(
                        "invalid webapp directory-stem-option-suffix extension '{extension}': expected '.nii' or '.nii.gz'"
                    )));
                }
                if !suffix.is_empty() && !is_valid_option_token(suffix) {
                    return Err(fail(format!(
                        "invalid webapp directory-stem-option-suffix suffix '{suffix}': expected empty or ASCII [A-Za-z0-9_-]+"
                    )));
                }
                let Some(opt) = self.options.iter().find(|o| o.name == *option) else {
                    return Err(fail(format!(
                        "webapp output option '{option}' does not match any declared [[options]] entry"
                    )));
                };
                if opt.allowed_values.is_empty() {
                    return Err(fail(format!(
                        "webapp output option '{option}' must define a non-empty allowed_values whitelist"
                    )));
                }
                for val in &opt.allowed_values {
                    if !is_valid_option_token(val) || val.starts_with('-') {
                        return Err(fail(format!(
                            "webapp output option '{option}' allowed value '{val}' must be ASCII [A-Za-z0-9_-]+ and not start with '-'"
                        )));
                    }
                    let expanded = format!("input_{val}{suffix}{extension}");
                    if !is_safe_nifti_filename(&expanded) {
                        return Err(fail(format!(
                            "webapp output option '{option}' produces unsafe NIfTI filename '{expanded}'"
                        )));
                    }
                }
                let expected_arg = format!("{{opt:{option}}}");
                if !webapp.args.iter().any(|arg| arg == &expected_arg) {
                    return Err(fail(format!(
                        "webapp output option '{option}' must also be interpolated in webapp.args as '{expected_arg}' so output naming cannot drift from CLI arguments"
                    )));
                }
                Ok(false)
            }
            WebappOutputSpec::DirectoryBidsDerivative { desc } => {
                if desc.is_empty() || !desc.bytes().all(|b| b.is_ascii_alphanumeric()) {
                    return Err(fail(format!(
                        "invalid webapp BIDS derivative desc '{desc}': expected non-empty ASCII alphanumeric"
                    )));
                }
                Ok(false)
            }
            WebappOutputSpec::ReportRole {
                role,
                output_filename,
            } => {
                if !is_valid_option_token(role) {
                    return Err(fail(format!(
                        "invalid webapp report-role '{role}': expected ASCII [A-Za-z0-9_-]+"
                    )));
                }
                if !webapp.args.iter().any(|arg| arg == "{report}") {
                    return Err(fail(format!(
                        "webapp output kind 'report-role' ('{role}') requires '{{report}}' in webapp.args"
                    )));
                }
                if let Some(filename) = output_filename {
                    if !allow_file {
                        return Err(fail(
                            "webapp.extra_outputs cannot specify output_filename on report-role"
                                .to_string(),
                        ));
                    }
                    if !is_safe_nifti_filename(filename) {
                        return Err(fail(format!(
                            "unsafe webapp output filename '{filename}': expected a single Windows-safe .nii or .nii.gz filename"
                        )));
                    }
                    return Ok(true);
                }
                Ok(false)
            }
        }
    }

    fn expand_webapp_output_candidates(&self, spec: &WebappOutputSpec) -> Vec<String> {
        const SAMPLE_STEM: &str = "input";
        match spec {
            WebappOutputSpec::DirectoryExact { filename } | WebappOutputSpec::File { filename } => {
                vec![filename.to_lowercase()]
            }
            WebappOutputSpec::DirectoryStemSuffix { suffix } => {
                vec![format!("{SAMPLE_STEM}{suffix}").to_lowercase()]
            }
            WebappOutputSpec::DirectoryStemOptionSuffix {
                option,
                suffix,
                extension,
            } => self
                .options
                .iter()
                .find(|opt| opt.name == *option)
                .map(|opt| {
                    opt.allowed_values
                        .iter()
                        .map(|val| format!("{SAMPLE_STEM}_{val}{suffix}{extension}").to_lowercase())
                        .collect()
                })
                .unwrap_or_default(),
            WebappOutputSpec::DirectoryBidsDerivative { desc } => {
                vec![format!("{SAMPLE_STEM}_desc-{desc}.nii.gz").to_lowercase()]
            }
            WebappOutputSpec::ReportRole { role, .. } => {
                vec![format!("report-role:{}", role.to_lowercase())]
            }
        }
    }

    fn validate_webapp_spec(&self, webapp: &WebappPipelineSpec, path: &Path) -> Result<()> {
        let fail = |reason: String| PrideError::InvalidManifest {
            path: path.to_path_buf(),
            reason,
        };

        let required_roles: Vec<&InputRoleSpec> =
            self.inputs.roles.iter().filter(|r| r.required).collect();
        let optional_roles: BTreeSet<&str> = self
            .inputs
            .roles
            .iter()
            .filter(|r| !r.required)
            .map(|r| r.id.as_str())
            .collect();
        let required_role_ids: BTreeSet<&str> =
            required_roles.iter().map(|r| r.id.as_str()).collect();

        if self.inputs.max_series > 1 {
            if self.inputs.roles.is_empty() {
                return Err(fail(
                    "multi-series webapp pipeline (inputs.max_series > 1) requires declared [[inputs.roles]]"
                        .to_string(),
                ));
            }
            if required_roles.is_empty() {
                return Err(fail(
                    "multi-series webapp pipeline requires at least one required [[inputs.roles]] entry"
                        .to_string(),
                ));
            }
            if self.inputs.min_series < required_roles.len() {
                return Err(fail(format!(
                    "inputs.min_series ({}) must be >= required [[inputs.roles]] count ({})",
                    self.inputs.min_series,
                    required_roles.len()
                )));
            }
            if self.inputs.max_series > self.inputs.roles.len() {
                return Err(fail(format!(
                    "inputs.max_series ({}) must be <= total declared [[inputs.roles]] count ({})",
                    self.inputs.max_series,
                    self.inputs.roles.len()
                )));
            }
        }
        if webapp.allow_4d_dwi {
            if webapp.allow_4d_multiframe {
                return Err(fail(
                    "webapp.allow_4d_dwi and webapp.allow_4d_multiframe are mutually exclusive"
                        .to_string(),
                ));
            }
            if self.inputs.min_series != 1 || self.inputs.max_series != 1 {
                return Err(fail(
                    "webapp.allow_4d_dwi = true requires inputs.min_series == 1 and inputs.max_series == 1"
                        .to_string(),
                ));
            }
            if webapp.grid_mode != WebappGridMode::SourceSlices
                || webapp.grid_check != WebappGridCheck::ExactInput
            {
                return Err(fail(
                    "webapp.allow_4d_dwi = true requires grid_mode = \"source-slices\" and grid_check = \"exact-input\""
                        .to_string(),
                ));
            }
            if webapp.emit_qc_report {
                return Err(fail(
                    "webapp.allow_4d_dwi = true does not support webapp.emit_qc_report = true"
                        .to_string(),
                ));
            }
        }
        let volume_output_count = 1 + webapp.extra_outputs.len();
        let expected_outputs = volume_output_count + usize::from(webapp.emit_qc_report);
        if self.outputs.len() != expected_outputs {
            return Err(fail(format!(
                "webapp pipeline requires exactly {expected_outputs} declared [[outputs]] entries (1 primary + {} extra_outputs{}); found {}",
                webapp.extra_outputs.len(),
                if webapp.emit_qc_report {
                    " + 1 trailing burned-in-report"
                } else {
                    ""
                },
                self.outputs.len()
            )));
        }
        let mut has_label_map_output = false;
        for output in &self.outputs[..volume_output_count] {
            match output.encoding {
                OutputEncodingKind::LabelMap => {
                    if webapp.allow_4d_dwi {
                        return Err(fail(format!(
                            "webapp.allow_4d_dwi = true supports only intensity-image or quantitative-map outputs, got label-map for '{}'",
                            output.id
                        )));
                    }
                    has_label_map_output = true;
                }
                OutputEncodingKind::IntensityImage | OutputEncodingKind::QuantitativeMap => {}
                other => {
                    return Err(fail(format!(
                        "webapp pipeline volume outputs support only label-map, intensity-image, or quantitative-map, got {other:?} for '{}'",
                        output.id
                    )));
                }
            }
        }
        if webapp.emit_qc_report {
            if !has_label_map_output {
                return Err(fail(
                    "webapp.emit_qc_report = true requires at least one label-map volume output"
                        .to_string(),
                ));
            }
            if let Some(qc_out) = self.outputs.get(volume_output_count) {
                if qc_out.encoding != OutputEncodingKind::BurnedInReport {
                    return Err(fail(format!(
                        "webapp.emit_qc_report = true requires trailing [[outputs]] entry '{}' to have encoding = \"burned-in-report\", got {:?}",
                        qc_out.id, qc_out.encoding
                    )));
                }
            }
        }
        if webapp.cli_asset_id == webapp.dcm2niix_asset_id {
            return Err(fail(
                "webapp.cli_asset_id and webapp.dcm2niix_asset_id must be distinct".to_string(),
            ));
        }
        for (label, id) in [
            ("cli_asset_id", &webapp.cli_asset_id),
            ("dcm2niix_asset_id", &webapp.dcm2niix_asset_id),
        ] {
            if !self.assets.iter().any(|a| &a.id == id) {
                return Err(fail(format!(
                    "webapp.{label} '{id}' does not match any declared [[assets]] entry"
                )));
            }
        }
        if webapp.image_type.trim().is_empty() || webapp.derivation_description.trim().is_empty() {
            return Err(fail(
                "webapp.image_type and webapp.derivation_description must not be empty".to_string(),
            ));
        }
        if !(1..=100).contains(&webapp.min_in_bounds_percent) {
            return Err(fail(format!(
                "webapp.min_in_bounds_percent must be in 1..=100, got {}",
                webapp.min_in_bounds_percent
            )));
        }
        if let Some(secs) = webapp.timeout_secs {
            if !(1..=MAX_WEBAPP_TIMEOUT_SECS).contains(&secs) {
                return Err(fail(format!(
                    "webapp.timeout_secs must be in 1..={MAX_WEBAPP_TIMEOUT_SECS}, got {secs}"
                )));
            }
        }
        if let Some(mem_mib) = webapp.max_memory_mib {
            if !(MIN_WEBAPP_MEMORY_MIB..=MAX_WEBAPP_MEMORY_MIB).contains(&mem_mib) {
                return Err(fail(format!(
                    "webapp.max_memory_mib must be in {MIN_WEBAPP_MEMORY_MIB}..={MAX_WEBAPP_MEMORY_MIB}, got {mem_mib}"
                )));
            }
        }
        if webapp.grid_mode == WebappGridMode::NiftiGrid
            && !matches!(
                webapp.grid_check,
                WebappGridCheck::ExactInput | WebappGridCheck::Resample1mm | WebappGridCheck::None
            )
        {
            return Err(fail(format!(
                "webapp.grid_mode = \"nifti-grid\" requires grid_check = \"exact-input\", \"resample-1mm\", or \"none\", got {:?}",
                webapp.grid_check
            )));
        }
        if webapp.grid_mode == WebappGridMode::SourceSlices
            && webapp.grid_check == WebappGridCheck::None
        {
            return Err(fail(
                "webapp.grid_check = \"none\" requires grid_mode = \"nifti-grid\"".to_string(),
            ));
        }

        let expects_file = self.validate_webapp_output_spec(webapp, &webapp.output, true, path)?;
        if expects_file && !webapp.extra_outputs.is_empty() {
            return Err(fail(
                "webapp.extra_outputs requires a directory output kind (cannot combine with kind = \"file\")"
                    .to_string(),
            ));
        }
        let mut seen_specs: Vec<&WebappOutputSpec> = vec![&webapp.output];
        let mut seen_resolved_names: BTreeSet<String> = self
            .expand_webapp_output_candidates(&webapp.output)
            .into_iter()
            .collect();
        for (idx, extra) in webapp.extra_outputs.iter().enumerate() {
            if extra.image_type.trim().is_empty() || extra.derivation_description.trim().is_empty()
            {
                return Err(fail(format!(
                    "webapp.extra_outputs[{idx}] image_type and derivation_description must not be empty"
                )));
            }
            self.validate_webapp_output_spec(webapp, &extra.output, false, path)?;
            if seen_specs.iter().any(|prev| **prev == extra.output) {
                return Err(fail(format!(
                    "webapp.extra_outputs[{idx}] duplicates an existing output selector"
                )));
            }
            let candidates = self.expand_webapp_output_candidates(&extra.output);
            for cand in &candidates {
                if seen_resolved_names.contains(cand) {
                    return Err(fail(format!(
                        "webapp.extra_outputs[{idx}] can resolve to the same output filename '{cand}' (case-insensitive) as an earlier output selector"
                    )));
                }
            }
            seen_resolved_names.extend(candidates);
            seen_specs.push(&extra.output);
            validate_derivation_description_template(
                &extra.derivation_description,
                &self.options,
                path,
            )?;
        }

        let validate_opt_placeholder = |arg: &str, context: &str| -> Result<()> {
            let Some(opt_name) = arg
                .strip_prefix("{opt:")
                .and_then(|rest| rest.strip_suffix('}'))
            else {
                return Err(fail(format!(
                    "malformed option placeholder '{arg}' in {context}"
                )));
            };
            let Some(opt) = self.options.iter().find(|o| o.name == opt_name) else {
                return Err(fail(format!(
                    "{context} references undeclared option '{opt_name}'"
                )));
            };
            if opt.allowed_values.is_empty() {
                return Err(fail(format!(
                    "option '{opt_name}' interpolated in {context} must define a non-empty allowed_values whitelist"
                )));
            }
            for val in &opt.allowed_values {
                if is_flag_like_option_value(val) {
                    return Err(fail(format!(
                        "option '{opt_name}' interpolated in {context} must not allow flag-like value '{val}'"
                    )));
                }
            }
            Ok(())
        };

        let mut saw_generic_input = false;
        let mut saw_input_roles: BTreeSet<&str> = BTreeSet::new();
        let mut saw_output_dir = false;
        let mut saw_output_file = false;
        for arg in &webapp.args {
            if arg.is_empty() {
                return Err(fail(
                    "webapp.args must not contain empty strings".to_string(),
                ));
            }
            if arg == "{input}" {
                saw_generic_input = true;
            } else if arg == "{input_bval}" {
                if !webapp.allow_4d_dwi {
                    return Err(fail(
                        "{input_bval} placeholder requires webapp.allow_4d_dwi = true".to_string(),
                    ));
                }
            } else if let Some(rest) = arg.strip_prefix("{input:") {
                let Some(role_id) = rest.strip_suffix('}') else {
                    return Err(fail(format!(
                        "malformed input role placeholder '{arg}' in webapp.args"
                    )));
                };
                if !required_role_ids.contains(role_id) {
                    return Err(fail(format!(
                        "webapp.args placeholder '{arg}' must reference a declared required [[inputs.roles]] entry"
                    )));
                }
                saw_input_roles.insert(role_id);
            } else if arg == "{output_dir}" {
                saw_output_dir = true;
            } else if arg == "{output_file}" {
                saw_output_file = true;
            } else if arg == "{report}" || arg == "{threads}" {
                // Allowed structured report and thread-count placeholders.
            } else if arg.starts_with("{opt:") {
                validate_opt_placeholder(arg, "webapp.args")?;
            } else if arg.contains('{') || arg.contains('}') {
                return Err(fail(format!(
                    "unsupported or partial placeholder '{arg}' in webapp.args (only whole-argument {{input}}, {{input:<role>}}, {{input_bval}}, {{output_dir}}, {{output_file}}, {{report}}, {{threads}}, {{opt:<name>}} are permitted)"
                )));
            }
        }
        if !saw_generic_input && saw_input_roles.is_empty() {
            return Err(fail(
                "webapp.args must contain {input} or {input:<role>} placeholder(s)".to_string(),
            ));
        }
        if self.inputs.max_series > 1 {
            if required_roles.len() > 1 && saw_generic_input {
                return Err(fail(
                    "multi-series webapp manifests with multiple required roles must use explicit {input:<role>} placeholders rather than {input}"
                        .to_string(),
                ));
            }
            for req in &required_roles {
                let covered_by_generic = required_roles.len() == 1 && saw_generic_input;
                if !covered_by_generic && !saw_input_roles.contains(req.id.as_str()) {
                    return Err(fail(format!(
                        "required input role '{}' is not referenced by {{input:{}}} in webapp.args",
                        req.id, req.id
                    )));
                }
            }
        }
        for (opt_role_id, role_args) in &webapp.optional_role_args {
            if !optional_roles.contains(opt_role_id.as_str()) {
                return Err(fail(format!(
                    "webapp.optional_role_args key '{opt_role_id}' must match a declared optional (required = false) [[inputs.roles]] entry"
                )));
            }
            if role_args.is_empty() {
                return Err(fail(format!(
                    "webapp.optional_role_args['{opt_role_id}'] must not be empty"
                )));
            }
            let expected_placeholder = format!("{{input:{opt_role_id}}}");
            let mut saw_role_input = false;
            let ctx_name = format!("webapp.optional_role_args['{opt_role_id}']");
            for arg in role_args {
                if arg.is_empty() {
                    return Err(fail(format!("{ctx_name} must not contain empty strings")));
                }
                if arg == &expected_placeholder {
                    saw_role_input = true;
                } else if arg.starts_with("{opt:") {
                    validate_opt_placeholder(arg, &ctx_name)?;
                } else if arg.contains('{') || arg.contains('}') {
                    return Err(fail(format!(
                        "unsupported placeholder '{arg}' in {ctx_name} (only '{expected_placeholder}' and {{opt:<name>}} are permitted)"
                    )));
                }
            }
            if !saw_role_input {
                return Err(fail(format!(
                    "{ctx_name} must include the '{expected_placeholder}' placeholder"
                )));
            }
        }
        if self.inputs.max_series > 1 {
            for opt_role in &optional_roles {
                if !webapp.optional_role_args.contains_key(*opt_role) {
                    return Err(fail(format!(
                        "optional input role '{opt_role}' in multi-series webapp manifest must declare webapp.optional_role_args.{opt_role}"
                    )));
                }
            }
        }
        let uses_report_role = matches!(webapp.output, WebappOutputSpec::ReportRole { .. });
        if expects_file {
            if !saw_output_file || saw_output_dir {
                return Err(fail(
                    "webapp output kind 'file' requires {output_file} and forbids {output_dir} in webapp.args"
                        .to_string(),
                ));
            }
        } else if !uses_report_role && (!saw_output_dir || saw_output_file) {
            return Err(fail(
                "webapp directory output requires {output_dir} and forbids {output_file} in webapp.args"
                    .to_string(),
            ));
        } else if uses_report_role && !saw_output_dir && !saw_output_file {
            return Err(fail(
                "webapp report-role output requires {output_dir} or {output_file} in webapp.args"
                    .to_string(),
            ));
        }

        for (opt_name, opt_args) in &webapp.option_value_args {
            if !self.options.iter().any(|o| o.name == *opt_name) {
                return Err(fail(format!(
                    "webapp.option_value_args key '{opt_name}' does not match any declared [[options]] entry"
                )));
            }
            if opt_args.is_empty() {
                return Err(fail(format!(
                    "webapp.option_value_args['{opt_name}'] must not be empty"
                )));
            }
            let expected_placeholder = format!("{{opt:{opt_name}}}");
            let mut saw_own_placeholder = false;
            let ctx_name = format!("webapp.option_value_args['{opt_name}']");
            for arg in opt_args {
                if arg.is_empty() {
                    return Err(fail(format!("{ctx_name} must not contain empty strings")));
                }
                if arg == &expected_placeholder {
                    saw_own_placeholder = true;
                }
                if let Some(ref_name) = arg
                    .strip_prefix("{opt:")
                    .and_then(|rest| rest.strip_suffix('}'))
                {
                    let Some(ref_opt) = self.options.iter().find(|o| o.name == ref_name) else {
                        return Err(fail(format!(
                            "{ctx_name} references undeclared option '{ref_name}'"
                        )));
                    };
                    for val in &ref_opt.allowed_values {
                        if is_flag_like_option_value(val) {
                            return Err(fail(format!(
                                "option '{ref_name}' interpolated in {ctx_name} must not allow flag-like value '{val}'"
                            )));
                        }
                    }
                    if !ref_opt.default.is_empty() && is_flag_like_option_value(&ref_opt.default) {
                        return Err(fail(format!(
                            "option '{ref_name}' interpolated in {ctx_name} must not have flag-like default '{}'",
                            ref_opt.default
                        )));
                    }
                } else if arg.contains('{') || arg.contains('}') {
                    return Err(fail(format!(
                        "unsupported placeholder '{arg}' in {ctx_name} (only {{opt:<name>}} is permitted)"
                    )));
                }
            }
            if !saw_own_placeholder {
                return Err(fail(format!(
                    "{ctx_name} must include the '{expected_placeholder}' placeholder"
                )));
            }
        }

        if let Some(ref override_opt) = webapp.role_override_option {
            if self.inputs.roles.is_empty() {
                return Err(fail(format!(
                    "webapp.role_override_option '{override_opt}' requires at least one declared [[inputs.roles]] entry"
                )));
            }
            let Some(opt) = self.options.iter().find(|o| o.name == *override_opt) else {
                return Err(fail(format!(
                    "webapp.role_override_option '{override_opt}' does not match any declared [[options]] entry"
                )));
            };
            if opt.default != "false" {
                return Err(fail(format!(
                    "webapp.role_override_option '{override_opt}' must have default = \"false\", got '{}'",
                    opt.default
                )));
            }
            let allowed_set: BTreeSet<&str> =
                opt.allowed_values.iter().map(String::as_str).collect();
            let expected_bool: BTreeSet<&str> = ["false", "true"].into_iter().collect();
            if opt.allowed_values.len() != 2 || allowed_set != expected_bool {
                return Err(fail(format!(
                    "webapp.role_override_option '{override_opt}' must define allowed_values = [\"false\", \"true\"]"
                )));
            }
            let forbidden_arg = format!("{{opt:{override_opt}}}");
            if webapp.args.iter().any(|arg| arg == &forbidden_arg)
                || webapp
                    .optional_role_args
                    .values()
                    .any(|args| args.iter().any(|arg| arg == &forbidden_arg))
                || webapp.option_value_args.contains_key(override_opt)
                || webapp
                    .option_value_args
                    .values()
                    .any(|args| args.iter().any(|arg| arg == &forbidden_arg))
            {
                return Err(fail(format!(
                    "webapp.role_override_option '{override_opt}' must not be interpolated into webapp.args or webapp.optional_role_args"
                )));
            }
        }

        validate_derivation_description_template(
            &webapp.derivation_description,
            &self.options,
            path,
        )?;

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
            if value.chars().any(char::is_control) || is_flag_like_option_value(value) {
                return Err(PrideError::InvalidCommandOption {
                    raw: format!("{key}={value}"),
                });
            }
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
            .filter(|opt| opt.expose_in_xml && !opt.default.is_empty())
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

/// Return `true` when `val` looks like a CLI flag (starts with `'-'` and is NOT a negative
/// numeric literal such as `"-1"`, `"-0.5"`, or `"-4.0,-3.5"`).
pub fn is_flag_like_option_value(val: &str) -> bool {
    val.starts_with('-')
        && !val
            .as_bytes()
            .get(1)
            .is_some_and(|b| b.is_ascii_digit() || *b == b'.')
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

const MAX_WEBAPP_TIMEOUT_SECS: u64 = 86_400;

fn is_windows_reserved_stem(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM0"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "COM¹"
            | "COM²"
            | "COM³"
            | "LPT0"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
            | "LPT¹"
            | "LPT²"
            | "LPT³"
    )
}

/// Strip a `.nii.gz` or `.nii` extension case-insensitively and return the remaining stem.
pub fn strip_nifti_extension_ci(raw: &str) -> Option<&str> {
    let lower = raw.to_ascii_lowercase();
    if lower.ends_with(".nii.gz") {
        Some(&raw[..raw.len() - 7])
    } else if lower.ends_with(".nii") {
        Some(&raw[..raw.len() - 4])
    } else {
        None
    }
}

fn has_windows_unsafe_filename_chars(raw: &str) -> bool {
    raw.contains('/')
        || raw.contains('\\')
        || raw.contains(':')
        || raw.contains("..")
        || raw.ends_with('.')
        || raw.ends_with(' ')
        || raw.chars().any(|c| {
            c.is_control() || c.is_whitespace() || matches!(c, '<' | '>' | '"' | '|' | '?' | '*')
        })
}

/// Return `true` when `raw` is a single Windows-safe `.nii` or `.nii.gz` filename with no path
/// separators, traversal segments, wildcards, ADS colons, or reserved DOS device stems.
pub fn is_safe_nifti_filename(raw: &str) -> bool {
    if raw.is_empty()
        || raw.starts_with('.')
        || has_windows_unsafe_filename_chars(raw)
        || is_windows_reserved_stem(raw)
    {
        return false;
    }
    matches!(strip_nifti_extension_ci(raw), Some(stem) if !stem.is_empty())
}

fn validate_derivation_description_template(
    template: &str,
    options: &[OptionSpec],
    path: &Path,
) -> Result<()> {
    let fail = |reason: String| PrideError::InvalidManifest {
        path: path.to_path_buf(),
        reason,
    };
    let mut rest = template;
    while let Some(open_idx) = rest.find('{') {
        if rest[..open_idx].contains('}') {
            return Err(fail(format!(
                "unmatched '}}' in webapp.derivation_description '{template}'"
            )));
        }
        let after_open = &rest[open_idx + 1..];
        let Some(close_idx) = after_open.find('}') else {
            return Err(fail(format!(
                "unclosed '{{' in webapp.derivation_description '{template}'"
            )));
        };
        let placeholder = &after_open[..close_idx];
        let Some(opt_name) = placeholder.strip_prefix("opt:") else {
            return Err(fail(format!(
                "unsupported placeholder '{{{placeholder}}}' in webapp.derivation_description (only {{opt:<name>}} is supported)"
            )));
        };
        let Some(opt) = options.iter().find(|o| o.name == opt_name) else {
            return Err(fail(format!(
                "webapp.derivation_description references undeclared option '{opt_name}'"
            )));
        };
        if !opt.default.is_ascii() || opt.default.chars().any(char::is_control) {
            return Err(fail(format!(
                "option '{opt_name}' interpolated in webapp.derivation_description must have printable ASCII default"
            )));
        }
        for val in &opt.allowed_values {
            if !val.is_ascii() || val.chars().any(char::is_control) {
                return Err(fail(format!(
                    "option '{opt_name}' interpolated in webapp.derivation_description must allow only printable ASCII values"
                )));
            }
        }
        rest = &after_open[close_idx + 1..];
    }
    if rest.contains('}') {
        return Err(fail(format!(
            "unmatched '}}' in webapp.derivation_description '{template}'"
        )));
    }
    Ok(())
}

/// Expand any `{opt:<name>}` placeholders inside `template` using `resolved_options`.
///
/// # Errors
/// Returns [`PrideError::InvalidManifest`] if a placeholder is malformed or references an option
/// absent from `resolved_options`.
pub fn expand_derivation_description(
    template: &str,
    resolved_options: &BTreeMap<String, String>,
    path: &Path,
) -> Result<String> {
    let fail = |reason: String| PrideError::InvalidManifest {
        path: path.to_path_buf(),
        reason,
    };
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open_idx) = rest.find('{') {
        if rest[..open_idx].contains('}') {
            return Err(fail(format!(
                "unmatched '}}' in webapp.derivation_description '{template}'"
            )));
        }
        out.push_str(&rest[..open_idx]);
        let after_open = &rest[open_idx + 1..];
        let Some(close_idx) = after_open.find('}') else {
            return Err(fail(format!(
                "unclosed '{{' in webapp.derivation_description '{template}'"
            )));
        };
        let placeholder = &after_open[..close_idx];
        let Some(opt_name) = placeholder.strip_prefix("opt:") else {
            return Err(fail(format!(
                "unsupported placeholder '{{{placeholder}}}' in webapp.derivation_description"
            )));
        };
        let Some(value) = resolved_options.get(opt_name) else {
            return Err(fail(format!(
                "resolved options missing '{opt_name}' required by webapp.derivation_description"
            )));
        };
        if !value.is_ascii() || value.chars().any(char::is_control) {
            return Err(fail(format!(
                "option '{opt_name}' interpolated in webapp.derivation_description must be printable ASCII"
            )));
        }
        out.push_str(value);
        rest = &after_open[close_idx + 1..];
    }
    if rest.contains('}') {
        return Err(fail(format!(
            "unmatched '}}' in webapp.derivation_description '{template}'"
        )));
    }
    out.push_str(rest);
    Ok(out)
}

fn is_safe_nifti_suffix(raw: &str) -> bool {
    !raw.is_empty()
        && !has_windows_unsafe_filename_chars(raw)
        && strip_nifti_extension_ci(raw).is_some()
}

pub(crate) fn is_valid_option_token(raw: &str) -> bool {
    !raw.is_empty()
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub(crate) fn is_valid_sha256_hex(raw: &str) -> bool {
    raw.len() == 64 && raw.bytes().all(|b| b.is_ascii_hexdigit())
}

const ALLOWED_ASSET_SOURCE_HOSTS: &[&str] =
    &["github.com", "raw.githubusercontent.com", "huggingface.co"];
const MIN_WEBAPP_MEMORY_MIB: u64 = 256;
const MAX_WEBAPP_MEMORY_MIB: u64 = 1_048_576;

fn is_safe_packaging_rel_path(raw: &str) -> bool {
    if raw.is_empty()
        || raw.starts_with('/')
        || raw.ends_with('/')
        || raw.contains('\\')
        || raw.contains(':')
        || raw.chars().any(char::is_control)
    {
        return false;
    }
    raw.split('/').all(|seg| {
        !seg.is_empty()
            && seg != "."
            && seg != ".."
            && !seg.ends_with('.')
            && !seg.ends_with(' ')
            && !has_windows_unsafe_filename_chars(seg)
    })
}

fn is_valid_git_commit_sha(raw: &str) -> bool {
    raw.len() == 40 && raw.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_pinned_huggingface_resolve_path(path: &str) -> bool {
    if path.contains('?') || path.contains('#') || path.contains('\\') || path.contains('%') {
        return false;
    }
    let segs: Vec<&str> = path.split('/').collect();
    if segs.iter().any(|s| {
        s.is_empty()
            || *s == "."
            || *s == ".."
            || !s
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
    }) {
        return false;
    }
    // Accept `<owner>/<repo>/resolve/<40-hex-sha>/<file...>` or
    // `datasets/<owner>/<repo>/resolve/<40-hex-sha>/<file...>`.
    let offset = if segs.first() == Some(&"datasets") {
        1
    } else {
        0
    };
    segs.len() >= offset + 5
        && segs[offset + 2] == "resolve"
        && is_valid_git_commit_sha(segs[offset + 3])
}

fn is_allowed_asset_source_url(raw: &str) -> bool {
    if raw.is_empty() || raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let Some(rest) = raw.strip_prefix("https://") else {
        return false;
    };
    let Some((authority, path)) = rest.split_once('/') else {
        return false;
    };
    if authority.is_empty() || authority.contains('@') || path.is_empty() {
        return false;
    }
    let host = authority.to_ascii_lowercase();
    if !ALLOWED_ASSET_SOURCE_HOSTS.contains(&host.as_str()) {
        return false;
    }
    if host == "huggingface.co" {
        return is_pinned_huggingface_resolve_path(path);
    }
    true
}

/// Expand a `toml_edit` key..value byte span to the full line range (from the start of the
/// key's line through the trailing comment and newline on the value's closing line) so removing a
/// key-value entry leaves no stray whitespace or orphaned `# comment`.
fn full_toml_entry_line_span(
    raw: &str,
    key_span: std::ops::Range<usize>,
    val_span: std::ops::Range<usize>,
) -> std::ops::Range<usize> {
    let bytes = raw.as_bytes();
    let mut start = key_span.start;
    while start > 0 && bytes[start - 1] != b'\n' {
        start -= 1;
    }
    let mut end = val_span.end;
    while end < bytes.len() && bytes[end] != b'\n' {
        end += 1;
    }
    if end < bytes.len() && bytes[end] == b'\n' {
        end += 1;
    }
    start..end
}

/// Surgically update `file_sha256` (and optionally remove stale `source_url` / `archive_sha256`)
/// on a single `[[assets]]` entry using a TOML 1.0 parser (`toml_edit`).
///
/// Splices only the parser-identified byte spans inside the target `[[assets]]` table so every
/// surrounding byte (including CRLF line endings, comments on the `file_sha256` line, preceding
/// `[[assets]]` entries, and multiline string contents) is preserved verbatim. When the target
/// asset's existing `file_sha256` already matches `file_sha256` (case-insensitively) and
/// `!clear_remote_provenance`, returns `raw_toml` byte-for-byte unchanged.
///
/// # Errors
/// Returns [`PrideError::InvalidManifest`] if `file_sha256` is not 64 hex characters, `raw_toml`
/// cannot be parsed, `asset_id` is missing or duplicated, or the rewritten manifest fails
/// [`AppManifest::validate`].
pub fn rewrite_manifest_asset_pin(
    raw_toml: &str,
    path: &Path,
    asset_id: &str,
    file_sha256: &str,
    clear_remote_provenance: bool,
) -> Result<String> {
    let fail = |reason: String| PrideError::InvalidManifest {
        path: path.to_path_buf(),
        reason,
    };
    if !is_valid_sha256_hex(file_sha256) {
        return Err(fail(format!(
            "asset '{asset_id}' file_sha256 '{file_sha256}' must be 64 hex characters"
        )));
    }
    let sha_lower = file_sha256.to_ascii_lowercase();
    let line_ending = if raw_toml.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    // Use `ImDocument::parse` so `toml_edit` preserves exact original byte spans into `raw_toml`
    // (`DocumentMut` clears spans via `despan`).
    let im_doc = toml_edit::ImDocument::parse(raw_toml)
        .map_err(|err| fail(format!("parsing TOML manifest: {err}")))?;

    let assets_item = im_doc
        .get("assets")
        .ok_or_else(|| fail(format!("manifest has no 'assets' entries for '{asset_id}'")))?;

    let mut matched = 0usize;
    let mut unchanged = false;
    let mut byte_edits: Option<Vec<(std::ops::Range<usize>, String)>> = None;

    if let Some(aot) = assets_item.as_array_of_tables() {
        let mut edits: Vec<(std::ops::Range<usize>, String)> = Vec::new();
        for table in aot.iter() {
            if table.get("id").and_then(|v| v.as_str()) == Some(asset_id) {
                matched += 1;
                let same_sha = table
                    .get("file_sha256")
                    .and_then(|v| v.as_str())
                    .is_some_and(|existing| existing.eq_ignore_ascii_case(&sha_lower));
                if same_sha && !clear_remote_provenance {
                    unchanged = true;
                    continue;
                }
                if let Some(val_span) = table
                    .get("file_sha256")
                    .and_then(|item| item.as_value())
                    .and_then(|val| val.span())
                {
                    edits.push((val_span, format!("\"{sha_lower}\"")));
                } else if let Some((id_key, id_item)) = table.get_key_value("id") {
                    let (Some(id_ks), Some(id_vs)) = (id_key.span(), id_item.span()) else {
                        return Err(fail(format!(
                            "could not determine byte span for 'id' in [[assets]] '{asset_id}'"
                        )));
                    };
                    // Insert immediately after the `id = ...` line (which is always present and
                    // strictly disjoint from any removed `source_url`/`archive_sha256` lines).
                    let id_line_end = full_toml_entry_line_span(raw_toml, id_ks, id_vs).end;
                    let needs_leading_nl = id_line_end > 0
                        && !matches!(raw_toml.as_bytes()[id_line_end - 1], b'\n' | b'\r');
                    let prefix = if needs_leading_nl { line_ending } else { "" };
                    edits.push((
                        id_line_end..id_line_end,
                        format!("{prefix}file_sha256 = \"{sha_lower}\"{line_ending}"),
                    ));
                } else {
                    return Err(fail(format!(
                        "could not determine byte span for [[assets]] '{asset_id}'"
                    )));
                }
                if clear_remote_provenance {
                    for key_name in ["source_url", "archive_sha256"] {
                        if let Some((key, item)) = table.get_key_value(key_name) {
                            let (Some(ks), Some(vs)) = (key.span(), item.span()) else {
                                return Err(fail(format!(
                                    "could not determine byte span for '{key_name}' in '{asset_id}'"
                                )));
                            };
                            edits
                                .push((full_toml_entry_line_span(raw_toml, ks, vs), String::new()));
                        }
                    }
                }
            }
        }
        byte_edits = Some(edits);
    } else if let Some(arr) = assets_item.as_array() {
        for val in arr.iter() {
            if let Some(inline) = val.as_inline_table() {
                if inline.get("id").and_then(|v| v.as_str()) == Some(asset_id) {
                    matched += 1;
                    let same_sha = inline
                        .get("file_sha256")
                        .and_then(|v| v.as_str())
                        .is_some_and(|existing| existing.eq_ignore_ascii_case(&sha_lower));
                    if same_sha && !clear_remote_provenance {
                        unchanged = true;
                    }
                }
            }
        }
    } else {
        return Err(fail(
            "manifest 'assets' key must be an array of tables".to_string(),
        ));
    }

    if matched != 1 {
        return Err(fail(format!(
            "expected exactly one [[assets]] entry with id='{asset_id}'; found {matched}"
        )));
    }

    let out = if unchanged {
        raw_toml.to_string()
    } else if let Some(mut edits) = byte_edits {
        // Sort descending and verify spans are strictly non-overlapping before splicing.
        edits.sort_by(|a, b| {
            b.0.start
                .cmp(&a.0.start)
                .then_with(|| b.0.end.cmp(&a.0.end))
        });
        let mut prev_start = raw_toml.len();
        for (range, _) in &edits {
            if range.start > range.end || range.end > prev_start {
                return Err(fail(format!(
                    "overlapping or out-of-bounds TOML edit span {range:?} while pinning '{asset_id}'"
                )));
            }
            prev_start = range.start;
        }
        let mut buf = raw_toml.to_string();
        for (range, replacement) in edits {
            buf.replace_range(range, &replacement);
        }
        buf
    } else {
        let mut mut_doc = im_doc.into_mut();
        if let Some(arr) = mut_doc.get_mut("assets").and_then(|i| i.as_array_mut()) {
            for val in arr.iter_mut() {
                if let Some(inline) = val.as_inline_table_mut() {
                    if inline.get("id").and_then(|v| v.as_str()) == Some(asset_id) {
                        let mut replacement = toml_edit::Value::from(sha_lower.as_str());
                        if let Some(old_val) = inline.get("file_sha256") {
                            *replacement.decor_mut() = old_val.decor().clone();
                        }
                        inline.insert("file_sha256", replacement);
                        if clear_remote_provenance {
                            inline.remove("source_url");
                            inline.remove("archive_sha256");
                        }
                    }
                }
            }
        }
        mut_doc.to_string()
    };

    // Validate the resulting manifest and verify the postcondition on the parsed target asset.
    let parsed: AppManifest = toml::from_str(&out).map_err(|err| fail(err.to_string()))?;
    parsed.validate(path)?;
    let post_asset = parsed
        .assets
        .iter()
        .find(|a| a.id == asset_id)
        .ok_or_else(|| fail(format!("asset '{asset_id}' missing after rewrite")))?;
    if !post_asset
        .file_sha256
        .as_deref()
        .is_some_and(|h| h.eq_ignore_ascii_case(&sha_lower))
    {
        return Err(fail(format!(
            "rewritten asset '{asset_id}' file_sha256 does not match expected '{sha_lower}'"
        )));
    }
    if clear_remote_provenance
        && (post_asset.source_url.is_some() || post_asset.archive_sha256.is_some())
    {
        return Err(fail(format!(
            "rewritten asset '{asset_id}' retained remote provenance after clear_remote_provenance"
        )));
    }
    Ok(out)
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

[packaging]
requires_vc_runtime = false
disallow_native_libs = false
required_notices = []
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

    #[test]
    fn validates_declarative_webapp_pipeline_and_rejects_injection_or_unsafe_outputs() {
        let valid_toml = r#"
id = "demo-webapp"
version = "0.1.0"
runtime_tier = "portable-onnx"

[pride]
package_name = "Demo Webapp"
install_dir = "inlineDemoPride"
work_dir_name = "demo-work"

[inputs]
min_series = 1
max_series = 1
allow_enhanced_mr = false

[[options]]
name = "mode"
default = "fast"
allowed_values = ["fast", "default"]
expose_in_xml = true

[[outputs]]
id = "labels"
series_description = "Demo labels"
encoding = "label-map"

[[assets]]
id = "demo-cli"
relative_path = "demo/demo.exe"

[[assets]]
id = "dcm2niix"
relative_path = "dcm2niix.exe"

[webapp]
cli_asset_id = "demo-cli"
args = ["{input}", "{output_dir}", "--offline", "--mode", "{opt:mode}"]
grid_mode = "source-slices"
image_type = "DERIVED\\PRIMARY\\OTHER\\SEGMENTATION"
derivation_description = "Demo"
min_in_bounds_percent = 50
require_nonzero_voxels = true

[webapp.output]
kind = "directory-stem-suffix"
suffix = "_demo.nii.gz"

[packaging]
requires_vc_runtime = false
disallow_native_libs = true
required_notices = ["dcm2niix.LICENSE", "demo/LICENSE"]
"#;
        let parsed: AppManifest = toml::from_str(valid_toml).unwrap();
        parsed.validate(Path::new("app.toml")).unwrap();

        // Reject option without allowed_values whitelist.
        let mut no_whitelist = parsed.clone();
        no_whitelist.options[0].allowed_values.clear();
        assert!(no_whitelist.validate(Path::new("app.toml")).is_err());

        // Reject flag-like allowed value (`--cache-dir`).
        let mut flag_val = parsed.clone();
        flag_val.options[0].allowed_values.push("--bad".to_string());
        assert!(flag_val.validate(Path::new("app.toml")).is_err());

        // Reject partial placeholder interpolation.
        let mut partial = parsed.clone();
        partial.webapp.as_mut().unwrap().args[0] = "--in={input}".to_string();
        assert!(partial.validate(Path::new("app.toml")).is_err());

        // Reject mismatched output kind vs placeholder (`File` with `{output_dir}`).
        let mut mismatch = parsed.clone();
        mismatch.webapp.as_mut().unwrap().output = WebappOutputSpec::File {
            filename: "out.nii.gz".to_string(),
        };
        assert!(mismatch.validate(Path::new("app.toml")).is_err());

        // Reject absurd timeout (> 86400s) and incompatible edge-aligned + nifti-grid.
        let mut huge_timeout = parsed.clone();
        huge_timeout.webapp.as_mut().unwrap().timeout_secs = Some(i64::MAX as u64);
        assert!(huge_timeout.validate(Path::new("app.toml")).is_err());

        let mut bad_grid = parsed.clone();
        bad_grid.webapp.as_mut().unwrap().grid_mode = WebappGridMode::NiftiGrid;
        bad_grid.webapp.as_mut().unwrap().grid_check = WebappGridCheck::EdgeAligned;
        assert!(bad_grid.validate(Path::new("app.toml")).is_err());

        // Accept template-space `grid_check = "none"` with `nifti-grid`, reject with `source-slices`.
        let mut template_grid = parsed.clone();
        template_grid.webapp.as_mut().unwrap().grid_mode = WebappGridMode::NiftiGrid;
        template_grid.webapp.as_mut().unwrap().grid_check = WebappGridCheck::None;
        assert!(template_grid.validate(Path::new("app.toml")).is_ok());

        let mut bad_none = parsed.clone();
        bad_none.webapp.as_mut().unwrap().grid_mode = WebappGridMode::SourceSlices;
        bad_none.webapp.as_mut().unwrap().grid_check = WebappGridCheck::None;
        assert!(bad_none.validate(Path::new("app.toml")).is_err());

        // Reject unsafe Windows filenames (ADS `:`, wildcards `?*`, reserved DOS/superscript names, traversal).
        for bad_name in [
            "../x.nii",
            "a:b.nii",
            "CON.nii.gz",
            "COM0.nii",
            "COM¹.nii",
            "bad?.nii",
            "bad*.nii.gz",
            "bad.nii ",
            "bad.txt",
        ] {
            assert!(
                !is_safe_nifti_filename(bad_name),
                "should reject {bad_name}"
            );
        }
        assert!(is_safe_nifti_filename("input_synthsr.nii.gz"));
        assert!(is_safe_nifti_filename("defaced.nii"));
        assert!(is_safe_nifti_filename("CASE.NII.GZ"));
    }

    #[test]
    fn validates_option_suffix_role_override_and_derivation_description_templates() {
        let brainchop_like = r#"
id = "demo-brainchop"
version = "0.1.0"
runtime_tier = "portable-onnx"

[pride]
package_name = "Demo Brainchop"
install_dir = "inlineDemoBrainchopPride"
work_dir_name = "demo-brainchop-work"

[inputs]
min_series = 1
max_series = 1
allow_enhanced_mr = false

[[inputs.roles]]
id = "flair"
required = true
description_hints = ["flair"]

[[options]]
name = "model"
default = "mindmap"
allowed_values = ["mindmap", "mindmap-fast", "mindsnap"]
expose_in_xml = true

[[options]]
name = "allow_any_series"
default = "false"
allowed_values = ["false", "true"]
expose_in_xml = false

[[outputs]]
id = "labels"
series_description = "Demo Brainchop labels"
encoding = "label-map"

[[assets]]
id = "bc-cli"
relative_path = "brainchop/brainchop.exe"

[[assets]]
id = "dcm2niix"
relative_path = "dcm2niix.exe"

[webapp]
cli_asset_id = "bc-cli"
args = ["{input}", "{output_dir}", "--model", "{opt:model}", "--offline"]
grid_mode = "source-slices"
grid_check = "exact-input"
image_type = "DERIVED\\PRIMARY\\OTHER\\SEGMENTATION"
derivation_description = "Derived from Demo Brainchop (model={opt:model}); unsigned 16-bit label map"
role_override_option = "allow_any_series"

[webapp.output]
kind = "directory-stem-option-suffix"
option = "model"
extension = ".nii"

[packaging]
requires_vc_runtime = false
disallow_native_libs = true
required_notices = ["dcm2niix.LICENSE", "brainchop/LICENSE"]
"#;
        let parsed: AppManifest = toml::from_str(brainchop_like).unwrap();
        parsed.validate(Path::new("app.toml")).unwrap();

        let mut opts = BTreeMap::new();
        opts.insert("model".to_string(), "mindmap-fast".to_string());
        let expanded = expand_derivation_description(
            &parsed.webapp.as_ref().unwrap().derivation_description,
            &opts,
            Path::new("app.toml"),
        )
        .unwrap();
        assert_eq!(
            expanded,
            "Derived from Demo Brainchop (model=mindmap-fast); unsigned 16-bit label map"
        );

        // Reject unsupported extension on DirectoryStemOptionSuffix.
        let mut bad_ext = parsed.clone();
        bad_ext.webapp.as_mut().unwrap().output = WebappOutputSpec::DirectoryStemOptionSuffix {
            option: "model".to_string(),
            suffix: String::new(),
            extension: ".mgz".to_string(),
        };
        assert!(bad_ext.validate(Path::new("app.toml")).is_err());

        // Reject DirectoryStemOptionSuffix when webapp.args does not interpolate {opt:<option>}.
        let mut drifted_args = parsed.clone();
        drifted_args.webapp.as_mut().unwrap().args =
            vec!["{input}".to_string(), "{output_dir}".to_string()];
        assert!(drifted_args.validate(Path::new("app.toml")).is_err());

        // Reject role_override_option when default is "true".
        let mut bad_override_default = parsed.clone();
        bad_override_default.options[1].default = "true".to_string();
        assert!(bad_override_default
            .validate(Path::new("app.toml"))
            .is_err());

        // Reject role_override_option when interpolated into webapp.args.
        let mut override_in_args = parsed.clone();
        override_in_args
            .webapp
            .as_mut()
            .unwrap()
            .args
            .push("{opt:allow_any_series}".to_string());
        assert!(override_in_args.validate(Path::new("app.toml")).is_err());

        // Reject role_override_option when no [[inputs.roles]] are declared.
        let mut override_no_roles = parsed.clone();
        override_no_roles.inputs.roles.clear();
        assert!(override_no_roles.validate(Path::new("app.toml")).is_err());

        // Reject malformed or undeclared placeholder in derivation_description.
        for bad_desc in [
            "Derived from {opt:nonexistent}",
            "Derived from {input}",
            "Derived from {opt:model",
            "Derived from model}",
        ] {
            let mut bad = parsed.clone();
            bad.webapp.as_mut().unwrap().derivation_description = bad_desc.to_string();
            assert!(
                bad.validate(Path::new("app.toml")).is_err(),
                "should reject derivation_description '{bad_desc}'"
            );
        }

        // Validate source_url allow-list and required archive_sha256 pairing.
        let mut valid_url = parsed.clone();
        valid_url.assets[0].source_url = Some(
            "https://github.com/neurodesk/webapps/releases/download/brainchop-v0.1.20261124/brainchop-0.1.20261124-windows-x64.zip"
                .to_string(),
        );
        valid_url.assets[0].archive_sha256 =
            Some("ce1157a4fc7cbd2657aad4773aa359e5b12ff3215d95a1717ef002809f009795".to_string());
        valid_url.validate(Path::new("app.toml")).unwrap();

        // source_url without archive_sha256 must fail closed.
        let mut missing_sha = valid_url.clone();
        missing_sha.assets[0].archive_sha256 = None;
        assert!(missing_sha.validate(Path::new("app.toml")).is_err());

        // Non-HTTPS or untrusted host must fail closed.
        for bad_url in [
            "http://github.com/neurodesk/webapps/releases/download/a/b.zip",
            "https://evil.example.com/a/b.zip",
            "https://user@github.com/a/b.zip",
            "https://github.com/a/b.zip with-space",
        ] {
            let mut bad = valid_url.clone();
            bad.assets[0].source_url = Some(bad_url.to_string());
            assert!(
                bad.validate(Path::new("app.toml")).is_err(),
                "should reject asset source_url '{bad_url}'"
            );
        }
    }

    #[test]
    fn validates_packaging_policy_max_memory_and_extra_outputs() {
        let mut m: AppManifest = toml::from_str(
            r#"
id = "brain-extraction"
version = "0.1.0"
runtime_tier = "portable-onnx"

[pride]
package_name = "Inline Brain Extraction Pride"
install_dir = "inlineBrainExtractionPride"
work_dir_name = "brain-extraction-work"

[inputs]
min_series = 1
max_series = 1
allow_enhanced_mr = false

[[options]]
name = "method"
default = "synthstrip"
allowed_values = ["synthstrip", "bet", "mindgrab"]
expose_in_xml = true

[[outputs]]
id = "brain"
series_description = "Brain Extraction - Brain"
encoding = "intensity-image"

[[outputs]]
id = "mask"
series_description = "Brain Extraction - Mask"
encoding = "label-map"

[webapp]
cli_asset_id = "be-cli"
args = ["{input}", "{output_dir}", "--method", "{opt:method}", "--offline"]
image_type = "DERIVED\\PRIMARY\\OTHER\\BRAIN_EXTRACTED"
derivation_description = "Brain extracted ({opt:method})"
max_memory_mib = 12288

[webapp.output]
kind = "directory-stem-option-suffix"
option = "method"
suffix = "_brain"
extension = ".nii"

[[webapp.extra_outputs]]
image_type = "DERIVED\\PRIMARY\\OTHER\\SEGMENTATION"
derivation_description = "Brain mask ({opt:method})"
require_nonzero_voxels = true

[webapp.extra_outputs.output]
kind = "directory-stem-option-suffix"
option = "method"
suffix = "_mask"
extension = ".nii"

[packaging]
requires_vc_runtime = true
vc_extra_rel_dir = "brain-extraction/app/node_modules/onnxruntime-node/bin/napi-v6/win32/x64"
allowed_native_subtree = "brain-extraction"
required_notices = ["dcm2niix.LICENSE", "brain-extraction/LICENSE", "brain-extraction/NOTICE"]

[[assets]]
id = "be-cli"
relative_path = "brain-extraction/brain-extraction.exe"

[[assets]]
id = "dcm2niix"
relative_path = "dcm2niix.exe"
"#,
        )
        .unwrap();
        m.validate(Path::new("app.toml")).unwrap();

        // Contradictory disallow_native_libs + requires_vc_runtime must fail.
        let mut bad_pkg = m.clone();
        bad_pkg.packaging.disallow_native_libs = true;
        assert!(bad_pkg.validate(Path::new("app.toml")).is_err());

        // Path escape in required_notices must fail.
        let mut bad_notice = m.clone();
        bad_notice
            .packaging
            .required_notices
            .push("../LICENSE".to_string());
        assert!(bad_notice.validate(Path::new("app.toml")).is_err());

        // vc_extra_rel_dir outside allowed_native_subtree must fail.
        let mut bad_vc = m.clone();
        bad_vc.packaging.vc_extra_rel_dir = Some("other/dir".to_string());
        assert!(bad_vc.validate(Path::new("app.toml")).is_err());

        // Duplicate extra_outputs selector must fail.
        let mut dup_out = m.clone();
        dup_out.webapp.as_mut().unwrap().extra_outputs[0].output =
            dup_out.webapp.as_ref().unwrap().output.clone();
        assert!(dup_out.validate(Path::new("app.toml")).is_err());

        // Cross-selector filename collision (`_bet_brain.nii` vs option=method + `_brain`) must fail.
        let mut cross_collide = m.clone();
        cross_collide.webapp.as_mut().unwrap().extra_outputs[0].output =
            WebappOutputSpec::DirectoryStemSuffix {
                suffix: "_bet_brain.nii".to_string(),
            };
        assert!(cross_collide.validate(Path::new("app.toml")).is_err());

        // Case-insensitive filename collision (`_BRAIN` vs `_brain` on NTFS) must fail.
        let mut case_collide = m.clone();
        case_collide.webapp.as_mut().unwrap().extra_outputs[0].output =
            WebappOutputSpec::DirectoryStemOptionSuffix {
                option: "method".to_string(),
                suffix: "_BRAIN".to_string(),
                extension: ".nii".to_string(),
            };
        assert!(case_collide.validate(Path::new("app.toml")).is_err());

        // Unicode case-insensitive filename collision (`Ä.nii` vs `ä.nii` on NTFS) must fail.
        let mut unicode_collide = m.clone();
        unicode_collide.webapp.as_mut().unwrap().output = WebappOutputSpec::DirectoryExact {
            filename: "Ä.nii".to_string(),
        };
        unicode_collide.webapp.as_mut().unwrap().extra_outputs[0].output =
            WebappOutputSpec::DirectoryExact {
                filename: "ä.nii".to_string(),
            };
        assert!(unicode_collide.validate(Path::new("app.toml")).is_err());

        // Built-in repo root NOTICE cannot stand in for an upstream webapp notice.
        let mut builtin_notice = m.clone();
        builtin_notice.packaging.required_notices =
            vec!["dcm2niix.LICENSE".to_string(), "NOTICE".to_string()];
        assert!(builtin_notice.validate(Path::new("app.toml")).is_err());

        // Webapp manifest missing dcm2niix.LICENSE or upstream notice must fail.
        let mut no_dcm_notice = m.clone();
        no_dcm_notice.packaging.required_notices = vec![
            "brain-extraction/LICENSE".to_string(),
            "brain-extraction/NOTICE".to_string(),
        ];
        assert!(no_dcm_notice.validate(Path::new("app.toml")).is_err());

        let mut only_dcm_notice = m.clone();
        only_dcm_notice.packaging.required_notices = vec!["dcm2niix.LICENSE".to_string()];
        assert!(only_dcm_notice.validate(Path::new("app.toml")).is_err());

        // Missing [packaging] section altogether must fail deserialization.
        let missing_pkg_err = toml::from_str::<AppManifest>(
            r#"
id = "no-pkg"
version = "0.1.0"
runtime_tier = "native-cli"
[pride]
package_name = "No Pkg"
install_dir = "noPkg"
work_dir_name = "no-pkg-work"
[inputs]
min_series = 1
max_series = 1
"#,
        );
        assert!(missing_pkg_err.is_err());

        // Too-small max_memory_mib must fail.
        m.webapp.as_mut().unwrap().max_memory_mib = Some(64);
        assert!(m.validate(Path::new("app.toml")).is_err());
    }

    #[test]
    fn validates_webapp_emit_qc_report_and_allow_enhanced_mr() {
        let mut m: AppManifest = toml::from_str(
            r#"
id = "tumour-report"
version = "0.1.0"
runtime_tier = "portable-onnx"

[pride]
package_name = "Inline Tumour Report Pride"
install_dir = "inlineTumourReportPride"
work_dir_name = "tumour-report-work"

[inputs]
min_series = 1
max_series = 1
allow_enhanced_mr = true

[[outputs]]
id = "tumour_mask"
series_description = "Tumour Mask"
encoding = "label-map"

[[outputs]]
id = "qc_report"
series_description = "Tumour QC Report"
encoding = "burned-in-report"

[webapp]
cli_asset_id = "tumour-cli"
args = ["{input}", "{output_dir}", "--offline"]
image_type = "DERIVED\\PRIMARY\\OTHER\\SEGMENTATION"
derivation_description = "Tumour segmentation"
emit_qc_report = true

[webapp.output]
kind = "directory-stem-suffix"
suffix = "_tumour_mask.nii"

[packaging]
requires_vc_runtime = true
allowed_native_subtree = "tumour-report"
required_notices = ["dcm2niix.LICENSE", "tumour-report/LICENSE"]

[[assets]]
id = "tumour-cli"
relative_path = "tumour-report/tumour-report.exe"

[[assets]]
id = "dcm2niix"
relative_path = "dcm2niix.exe"
"#,
        )
        .unwrap();
        m.validate(Path::new("app.toml")).unwrap();

        // Missing trailing burned-in-report entry must fail when emit_qc_report = true.
        let mut missing_qc = m.clone();
        missing_qc.outputs.pop();
        assert!(missing_qc.validate(Path::new("app.toml")).is_err());

        // Trailing entry with wrong encoding must fail.
        let mut wrong_qc_enc = m.clone();
        wrong_qc_enc.outputs[1].encoding = OutputEncodingKind::LabelMap;
        assert!(wrong_qc_enc.validate(Path::new("app.toml")).is_err());

        // emit_qc_report = true with only IntensityImage volume outputs (no LabelMap) must fail.
        let mut no_label = m.clone();
        no_label.outputs[0].encoding = OutputEncodingKind::IntensityImage;
        assert!(no_label.validate(Path::new("app.toml")).is_err());

        // BurnedInReport output without emit_qc_report = true must fail.
        m.webapp.as_mut().unwrap().emit_qc_report = false;
        assert!(m.validate(Path::new("app.toml")).is_err());
    }

    #[test]
    fn validates_multi_series_and_4d_dwi_webapp_manifests() {
        let multi: AppManifest = toml::from_str(
            r#"
id = "bison"
version = "0.1.0"
runtime_tier = "portable-onnx"

[pride]
package_name = "Inline BISON Pride"
install_dir = "inlineBisonPride"
work_dir_name = "bison-work"

[inputs]
min_series = 1
max_series = 2
allow_enhanced_mr = true

[[inputs.roles]]
id = "t1"
required = true
exclude_hints = ["flair"]

[[inputs.roles]]
id = "flair"
required = false
description_hints = ["flair"]
exclude_hints = ["t1"]

[[outputs]]
id = "tissue_labels"
series_description = "BISON Tissue Labels"
encoding = "label-map"

[webapp]
cli_asset_id = "bison-cli"
args = ["--t1", "{input:t1}", "--output", "{output_dir}", "--offline"]
image_type = "DERIVED\\PRIMARY\\OTHER\\SEGMENTATION"
derivation_description = "BISON segmentation"

[webapp.optional_role_args]
flair = ["--flair", "{input:flair}"]

[webapp.output]
kind = "directory-stem-suffix"
suffix = "_bison-labels.nii.gz"

[packaging]
requires_vc_runtime = true
allowed_native_subtree = "bison"
required_notices = ["dcm2niix.LICENSE", "bison/LICENSE"]

[[assets]]
id = "bison-cli"
relative_path = "bison/bison.exe"

[[assets]]
id = "dcm2niix"
relative_path = "dcm2niix.exe"
"#,
        )
        .unwrap();
        multi.validate(Path::new("app.toml")).unwrap();

        // Optional role referenced directly in webapp.args must fail.
        let mut opt_in_args = multi.clone();
        opt_in_args
            .webapp
            .as_mut()
            .unwrap()
            .args
            .push("{input:flair}".to_string());
        assert!(opt_in_args.validate(Path::new("app.toml")).is_err());

        // Missing optional_role_args entry for declared optional role must fail.
        let mut missing_opt_args = multi.clone();
        missing_opt_args
            .webapp
            .as_mut()
            .unwrap()
            .optional_role_args
            .clear();
        assert!(missing_opt_args.validate(Path::new("app.toml")).is_err());

        // Multi-series manifest without roles must fail.
        let mut no_roles = multi.clone();
        no_roles.inputs.roles.clear();
        assert!(no_roles.validate(Path::new("app.toml")).is_err());

        // Valid 4D DWI manifest.
        let dwi: AppManifest = toml::from_str(
            r#"
id = "dwidenoise"
version = "0.1.0"
runtime_tier = "portable-onnx"

[pride]
package_name = "Inline DWI Denoise Pride"
install_dir = "inlineDwiDenoisePride"
work_dir_name = "dwidenoise-work"

[inputs]
min_series = 1
max_series = 1
allow_enhanced_mr = true

[[outputs]]
id = "dwi_denoised"
series_description = "DWI Patch2Self Denoised"
encoding = "intensity-image"

[webapp]
cli_asset_id = "dwidenoise-cli"
args = ["{input}", "{output_dir}", "--bval", "{input_bval}"]
grid_mode = "source-slices"
grid_check = "exact-input"
image_type = "DERIVED\\PRIMARY\\DIFFUSION\\DENOISED"
derivation_description = "Patch2Self DWI denoising"
allow_4d_dwi = true

[webapp.output]
kind = "directory-bids-derivative"
desc = "denoised"

[packaging]
requires_vc_runtime = false
disallow_native_libs = true
required_notices = ["dcm2niix.LICENSE", "dwidenoise/LICENSE"]

[[assets]]
id = "dwidenoise-cli"
relative_path = "dwidenoise/dwidenoise.exe"

[[assets]]
id = "dcm2niix"
relative_path = "dcm2niix.exe"
"#,
        )
        .unwrap();
        dwi.validate(Path::new("app.toml")).unwrap();

        // {input_bval} without allow_4d_dwi = true must fail.
        let mut bval_without_flag = dwi.clone();
        bval_without_flag.webapp.as_mut().unwrap().allow_4d_dwi = false;
        assert!(bval_without_flag.validate(Path::new("app.toml")).is_err());

        // allow_4d_dwi = true with label-map output must fail.
        let mut dwi_label = dwi.clone();
        dwi_label.outputs[0].encoding = OutputEncodingKind::LabelMap;
        assert!(dwi_label.validate(Path::new("app.toml")).is_err());

        // allow_4d_dwi = true with nifti-grid must fail.
        let mut dwi_nifti_grid = dwi;
        dwi_nifti_grid.webapp.as_mut().unwrap().grid_mode = WebappGridMode::NiftiGrid;
        assert!(dwi_nifti_grid.validate(Path::new("app.toml")).is_err());
    }

    #[test]
    fn huggingface_asset_source_url_requires_immutable_commit_sha() {
        assert!(is_allowed_asset_source_url(
            "https://huggingface.co/neurodeskorg/qiba-msk-dosma/resolve/0123456789abcdef0123456789abcdef01234567/goyal_sagittal.onnx"
        ));
        assert!(is_allowed_asset_source_url(
            "https://huggingface.co/datasets/neurodeskorg/webapps/resolve/0123456789abcdef0123456789abcdef01234567/sub/file.onnx"
        ));
        // Unpinned moving branches, short SHAs, traversal, query params, and non-resolve paths must fail.
        for bad in [
            "https://huggingface.co/neurodeskorg/qiba-msk-dosma/resolve/main/goyal_sagittal.onnx",
            "https://huggingface.co/neurodeskorg/qiba-msk-dosma/blob/0123456789abcdef0123456789abcdef01234567/goyal_sagittal.onnx",
            "https://huggingface.co/neurodeskorg/qiba-msk-dosma/resolve/0123456789abcdef/goyal_sagittal.onnx",
            "https://huggingface.co/neurodeskorg/qiba-msk-dosma/resolve/0123456789abcdef0123456789abcdef01234567/../goyal_sagittal.onnx",
            "https://huggingface.co/neurodeskorg/qiba-msk-dosma/resolve/0123456789abcdef0123456789abcdef01234567/%2e%2e/main/goyal_sagittal.onnx",
            "https://huggingface.co/neurodeskorg/qiba-msk-dosma/resolve/0123456789abcdef0123456789abcdef01234567/goyal_sagittal.onnx?download=true",
        ] {
            assert!(
                !is_allowed_asset_source_url(bad),
                "expected Hugging Face URL '{bad}' to be rejected"
            );
        }
    }

    #[test]
    fn rewrite_manifest_asset_pin_handles_multiline_strings_comments_and_preceding_assets() {
        let lic_sha = "1111111111111111111111111111111111111111111111111111111111111111";
        let old_sha = "2222222222222222222222222222222222222222222222222222222222222222";
        let new_sha = "3333333333333333333333333333333333333333333333333333333333333333";
        let raw = format!(
            r#"id = "qiba-msk"
version = "0.1.0"
runtime_tier = "portable-onnx"

[pride]
package_name = "Inline QIBA MSK Pride"
install_dir = "inlineQibaMskPride"
entrypoint = "pride-launch.pl"
work_dir_name = "qiba-msk-work"

[inputs]
min_series = 2
max_series = 3

[packaging]
requires_vc_runtime = false
disallow_native_libs = true
required_notices = ["models/DOSMA.LICENSE"]

[[assets]]
id = "dosma-license"
relative_path = "models/DOSMA.LICENSE"
file_sha256 = '{lic_sha}' # [license pin]
license = """
GPL-3.0-only
id = "dosma-goyal-sagittal-onnx"
"""

[[assets]]
id = 'dosma-goyal-sagittal-onnx' # [model]
relative_path = "models/goyal_sagittal.onnx"
file_sha256 = '{old_sha}' # [upstream pin]
archive_sha256 = '{old_sha}' # [archive]
source_url = 'https://huggingface.co/neurodeskorg/qiba-msk-dosma/resolve/0123456789abcdef0123456789abcdef01234567/goyal_sagittal.onnx' # [hf]
license = """
GPL-3.0-only
source_url = "keep-this-literal-line"
"""
"#
        );

        // Matching pin (even uppercase) with clear_remote_provenance = false stays byte-identical.
        let same = rewrite_manifest_asset_pin(
            &raw,
            Path::new("app.toml"),
            "dosma-goyal-sagittal-onnx",
            &old_sha.to_ascii_uppercase(),
            false,
        )
        .unwrap();
        assert_eq!(same, raw);

        // Local override updates only the target asset's file_sha256, strips only its real
        // source_url/archive_sha256 keys, and preserves preceding assets & multiline license text.
        let rewritten = rewrite_manifest_asset_pin(
            &raw,
            Path::new("app.toml"),
            "dosma-goyal-sagittal-onnx",
            new_sha,
            true,
        )
        .unwrap();
        let parsed: AppManifest = toml::from_str(&rewritten).unwrap();
        parsed.validate(Path::new("app.toml")).unwrap();
        assert_eq!(parsed.assets.len(), 2);
        assert_eq!(parsed.assets[0].id, "dosma-license");
        assert_eq!(parsed.assets[0].file_sha256.as_deref(), Some(lic_sha));
        assert!(parsed.assets[0]
            .license
            .as_deref()
            .unwrap()
            .contains("id = \"dosma-goyal-sagittal-onnx\""));
        assert_eq!(parsed.assets[1].id, "dosma-goyal-sagittal-onnx");
        assert_eq!(parsed.assets[1].file_sha256.as_deref(), Some(new_sha));
        assert_eq!(parsed.assets[1].source_url, None);
        assert_eq!(parsed.assets[1].archive_sha256, None);
        assert!(parsed.assets[1]
            .license
            .as_deref()
            .unwrap()
            .contains("source_url = \"keep-this-literal-line\""));
        // Trailing comment on the rewritten file_sha256 line must survive verbatim.
        assert!(
            rewritten.contains(&format!("file_sha256 = \"{new_sha}\" # [upstream pin]")),
            "expected hash-line comment preserved, got:\n{rewritten}"
        );

        // CRLF manifest: rewriting a digest must preserve all CRLF line endings and surrounding bytes.
        let raw_crlf = raw.replace('\n', "\r\n");
        let target_header_pos = raw_crlf
            .find("[[assets]]\r\nid = 'dosma-goyal-sagittal-onnx'")
            .unwrap();
        let rewritten_crlf = rewrite_manifest_asset_pin(
            &raw_crlf,
            Path::new("app.toml"),
            "dosma-goyal-sagittal-onnx",
            new_sha,
            true,
        )
        .unwrap();
        assert_eq!(
            &rewritten_crlf[..target_header_pos],
            &raw_crlf[..target_header_pos],
            "bytes before target [[assets]] table must remain byte-for-byte identical"
        );
        assert!(
            !rewritten_crlf.replace("\r\n", "").contains('\n'),
            "CRLF manifest must not gain bare LF line endings after rewrite"
        );
        assert!(
            rewritten_crlf.contains(&format!("file_sha256 = \"{new_sha}\" # [upstream pin]\r\n"))
        );

        // Missing file_sha256 + clear_remote_provenance + final `source_url` line ending in ` #x`
        // with no trailing newline (both LF and CRLF) must insert `file_sha256` outside deletion
        // spans and preserve surrounding bytes.
        let unpinned_raw = concat!(
            "id = \"qiba-msk\"\n",
            "version = \"0.1.0\"\n",
            "runtime_tier = \"portable-onnx\"\n\n",
            "[pride]\n",
            "package_name = \"Inline QIBA MSK Pride\"\n",
            "install_dir = \"inlineQibaMskPride\"\n",
            "entrypoint = \"pride-launch.pl\"\n",
            "work_dir_name = \"qiba-msk-work\"\n\n",
            "[inputs]\n",
            "min_series = 2\n",
            "max_series = 3\n\n",
            "[packaging]\n",
            "requires_vc_runtime = false\n",
            "disallow_native_libs = true\n\n",
            "[[assets]]\n",
            "id = \"dosma-goyal-sagittal-onnx\"\n",
            "relative_path = \"models/goyal_sagittal.onnx\"\n",
            "source_url = 'https://huggingface.co/neurodeskorg/qiba-msk-dosma/resolve/0123456789abcdef0123456789abcdef01234567/goyal_sagittal.onnx' #x",
        );
        for candidate in [unpinned_raw.to_string(), unpinned_raw.replace('\n', "\r\n")] {
            let rewritten_unpinned = rewrite_manifest_asset_pin(
                &candidate,
                Path::new("app.toml"),
                "dosma-goyal-sagittal-onnx",
                new_sha,
                true,
            )
            .unwrap();
            let parsed_unpinned: AppManifest = toml::from_str(&rewritten_unpinned).unwrap();
            parsed_unpinned.validate(Path::new("app.toml")).unwrap();
            assert_eq!(parsed_unpinned.assets.len(), 1);
            assert_eq!(
                parsed_unpinned.assets[0].file_sha256.as_deref(),
                Some(new_sha)
            );
            assert_eq!(parsed_unpinned.assets[0].source_url, None);
            assert_eq!(parsed_unpinned.assets[0].archive_sha256, None);
            assert!(
                rewritten_unpinned.contains(&format!("file_sha256 = \"{new_sha}\"")),
                "expected clean file_sha256 line in:\n{rewritten_unpinned}"
            );
            assert!(
                !rewritten_unpinned.contains("#x"),
                "removed source_url comment should not linger in:\n{rewritten_unpinned}"
            );
            if candidate.contains("\r\n") {
                assert!(
                    !rewritten_unpinned.replace("\r\n", "").contains('\n'),
                    "CRLF unpinned manifest must not gain bare LF line endings"
                );
            }
        }
    }

    #[test]
    fn flag_like_option_value_allows_negative_numbers_and_rejects_cli_flags() {
        assert!(!is_flag_like_option_value("-1"));
        assert!(!is_flag_like_option_value("-0.5"));
        assert!(!is_flag_like_option_value("-.5"));
        assert!(!is_flag_like_option_value("-4.0,-3.5,3.5,4.0"));
        assert!(!is_flag_like_option_value("+1"));
        assert!(!is_flag_like_option_value("auto"));
        assert!(!is_flag_like_option_value(""));
        assert!(is_flag_like_option_value("-"));
        assert!(is_flag_like_option_value("-v"));
        assert!(is_flag_like_option_value("--flag"));
        assert!(is_flag_like_option_value("--output=/tmp/x"));
    }

    #[test]
    fn derivation_description_allows_freeform_ascii_options_and_rejects_control_chars() {
        let options = vec![OptionSpec {
            name: "targetOffsetPpm".to_string(),
            default: "3.5".to_string(),
            allowed_values: Vec::new(),
            expose_in_xml: true,
            description: "Target offset in ppm".to_string(),
        }];
        validate_derivation_description_template(
            "CEST MTRasym at {opt:targetOffsetPpm} ppm",
            &options,
            Path::new("scanner.json"),
        )
        .unwrap();

        let mut resolved = BTreeMap::new();
        resolved.insert("targetOffsetPpm".to_string(), "3.5".to_string());
        let expanded = expand_derivation_description(
            "CEST MTRasym at {opt:targetOffsetPpm} ppm",
            &resolved,
            Path::new("scanner.json"),
        )
        .unwrap();
        assert_eq!(expanded, "CEST MTRasym at 3.5 ppm");

        resolved.insert("targetOffsetPpm".to_string(), "3.5\nINJECT".to_string());
        assert!(expand_derivation_description(
            "CEST MTRasym at {opt:targetOffsetPpm} ppm",
            &resolved,
            Path::new("scanner.json"),
        )
        .is_err());
    }
}
