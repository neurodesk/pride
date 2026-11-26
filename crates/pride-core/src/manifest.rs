//! Declarative per-app manifest (`app.toml`) and PRIDE XML configuration generator.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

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
    /// Entry-point script or executable inside `install_dir` (default `pride-launch.pl`).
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
    /// Relative path inside the deployed PRIDE package folder.
    pub relative_path: String,
    /// Expected lowercase hex SHA-256 checksum (or `"TBD_PIN_BEFORE_RELEASE"` in draft manifests).
    pub sha256: String,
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
    /// Relative path inside the deployed bundle to invoke (optional for pure Rust built-ins).
    #[serde(default)]
    pub command: Option<String>,
    /// Arguments passed to `command` during preflight.
    #[serde(default)]
    pub args: Vec<String>,
    /// Minimum free RAM (MiB) logged as a warning/guardrail before running.
    #[serde(default = "default_min_ram_mib")]
    pub min_free_ram_mib: u64,
}

const fn default_min_ram_mib() -> u64 {
    2048
}

impl Default for SelfCheckSpec {
    fn default() -> Self {
        Self {
            command: None,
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

    /// Perform semantic checks on the manifest fields.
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
        if self.pride.install_dir.is_empty() || self.pride.work_dir_name.is_empty() {
            return Err(fail(
                "pride.install_dir and pride.work_dir_name must be non-empty",
            ));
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
        }
        for option in &self.options {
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
}
