//! App execution engines dispatched by `pride-runner run`.

pub mod qiba_msk;
pub mod qsmxt;
pub mod webapp_nifti;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use anyhow::{bail, Context, Result};
use pride_core::args::{InvocationMode, JobInvocation};
use pride_core::manifest::{AppManifest, PinnedAsset};
use pride_core::paths::JobWorkspace;
use pride_dicom::catalog::DicomCatalog;
use pride_dicom::probe::ProbeReport;
use pride_dicom::writer::stamp_protocol_name_on_files;

/// Built-in specialized app IDs (declarative `[webapp]` manifests are supported automatically via
/// [`webapp_nifti`]).
pub const SUPPORTED_ENGINE_IDS: &[&str] = &["probe", "qsmxt", "qiba-msk"];

/// Shared validated context passed to each app engine after PRIDE export and source-integrity
/// preflight succeed.
pub struct EngineContext<'a> {
    pub manifest: &'a AppManifest,
    pub bundle_dir: &'a Path,
    pub workspace: &'a JobWorkspace,
    pub export_dir: &'a Path,
    pub catalog: &'a DicomCatalog,
    pub probe_report: &'a ProbeReport,
    pub invocation: &'a JobInvocation,
    pub resolved_options: &'a BTreeMap<String, String>,
    /// Set to `true` by the engine only when a declarative `role_override_option` actually
    /// bypassed description-hint matching at runtime (so pre-role failures never overstate it).
    pub role_override_applied: &'a AtomicBool,
}

/// Structured result returned by each app execution engine for `job-summary.json`.
#[derive(Debug, Clone, Default)]
pub struct EngineOutcome {
    /// Final published derived DICOM paths inside `output_dir` (empty for `probe`).
    pub published: Vec<PathBuf>,
    /// Freshly assigned `SeriesInstanceUID`(s) of published derived series.
    pub published_series_uids: Vec<String>,
    /// PHI-free diagnostic metrics (e.g. label coverage, valid-fit counts, mode).
    pub metrics: BTreeMap<String, serde_json::Value>,
}

/// Return `true` when `manifest` is supported by a built-in engine or the declarative `[webapp]`
/// NIfTI engine.
pub fn is_supported_engine(manifest: &AppManifest) -> bool {
    manifest.webapp.is_some() || SUPPORTED_ENGINE_IDS.contains(&manifest.id.as_str())
}

/// Prepare private staged derived DICOM files **before** pre-publish Classic MR validation.
///
/// In [`InvocationMode::LegacyRoid`], stamps `ProtocolName (0018,1030)` from
/// `SeriesDescription (0008,103E)` (truncated to 58 chars) on the private staged copies so Philips
/// R12.2.0 `PrideImportExport_win_cs.exe -t IMPDicom` displays distinct `PRIDE-<SeriesDescription>`
/// labels while guaranteeing that every byte exposed in `output_dir` was validated after stamping
/// and that `<work_dir>/derived-dicom` remains unmodified.
pub fn prepare_staged_dicoms(
    staged: &[PathBuf],
    mode: InvocationMode,
) -> std::result::Result<(), String> {
    if mode == InvocationMode::LegacyRoid {
        stamp_protocol_name_on_files(staged).map_err(|err| err.to_string())?;
    }
    Ok(())
}

/// Dispatch the app declared in `ctx.manifest` and return an [`EngineOutcome`] containing
/// published paths and PHI-free diagnostic metrics (empty `published` for Phase 0 `probe`, which
/// writes only `dicom-probe.json` under `work_dir`).
pub fn execute_engine(ctx: &EngineContext<'_>) -> Result<EngineOutcome> {
    if ctx.manifest.webapp.is_some() {
        return webapp_nifti::run(ctx);
    }
    match ctx.manifest.id.as_str() {
        "probe" => {
            let probe_path = ctx.workspace.work_dir.join("dicom-probe.json");
            let probe_json = serde_json::to_string_pretty(ctx.probe_report)?;
            fs::write(&probe_path, format!("{probe_json}\n"))
                .with_context(|| format!("writing {}", probe_path.display()))?;
            println!(
                "Verified {} requested MR series (options: {:?}); de-identified probe written to {}",
                ctx.probe_report.series.len(),
                ctx.resolved_options,
                probe_path.display()
            );
            let mut metrics = BTreeMap::new();
            metrics.insert(
                "probed_series_count".to_string(),
                serde_json::json!(ctx.probe_report.series.len()),
            );
            Ok(EngineOutcome {
                published: Vec::new(),
                published_series_uids: Vec::new(),
                metrics,
            })
        }
        "qsmxt" => qsmxt::run(ctx),
        "qiba-msk" => qiba_msk::run(ctx),
        other => bail!(
            "app engine '{other}' is not yet implemented in pride-runner (supported: {:?} or any [webapp] manifest)",
            SUPPORTED_ENGINE_IDS
        ),
    }
}

/// Resolve a declared [`PinnedAsset`] by `asset_id` inside `bundle_dir`, refusing symlinks and
/// escaping paths. On non-Windows hosts (offline tests), falls back to the `.exe`-stripped sibling
/// name when the Windows `.exe` filename is absent.
pub fn resolve_bundled_asset(
    manifest: &AppManifest,
    bundle_dir: &Path,
    asset_id: &str,
) -> Result<PathBuf> {
    let asset: &PinnedAsset = manifest
        .assets
        .iter()
        .find(|a| a.id == asset_id)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "app manifest '{}' does not declare required asset '{asset_id}'",
                manifest.id
            )
        })?;

    #[cfg(not(windows))]
    let fallback = asset
        .relative_path
        .strip_suffix(".exe")
        .map(|stripped| bundle_dir.join(stripped));
    #[cfg(windows)]
    let fallback: Option<PathBuf> = None;

    let candidates = std::iter::once(bundle_dir.join(&asset.relative_path)).chain(fallback);

    let canon_bundle = fs::canonicalize(bundle_dir).with_context(|| {
        format!(
            "canonicalizing bundle directory '{}' for asset '{asset_id}'",
            bundle_dir.display()
        )
    })?;

    for candidate in candidates {
        match fs::symlink_metadata(&candidate) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    bail!(
                        "refusing symbolic link for bundled asset '{asset_id}': {}",
                        candidate.display()
                    );
                }
                if !meta.file_type().is_file() {
                    bail!(
                        "bundled asset '{asset_id}' is not a regular file: {}",
                        candidate.display()
                    );
                }
                let canon_file = fs::canonicalize(&candidate).with_context(|| {
                    format!(
                        "canonicalizing bundled asset '{asset_id}' at {}",
                        candidate.display()
                    )
                })?;
                if !canon_file.starts_with(&canon_bundle) {
                    bail!(
                        "bundled asset '{asset_id}' escapes bundle root {}: {}",
                        bundle_dir.display(),
                        candidate.display()
                    );
                }
                return Ok(canon_file);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(err).with_context(|| {
                    format!(
                        "inspecting bundled asset '{asset_id}' at {}",
                        candidate.display()
                    )
                });
            }
        }
    }

    bail!(
        "required bundled asset '{asset_id}' ({}) not found under {}",
        asset.relative_path,
        bundle_dir.display()
    )
}
