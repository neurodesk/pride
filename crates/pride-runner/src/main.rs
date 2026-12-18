//! Unified CLI entry point invoked by `perl/pride-launch.pl` (or directly in CI/offline tests).

mod engines;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand};
use pride_core::args::{InvocationMode, JobInvocation};
use pride_core::manifest::{sha256_reader, AppManifest};
use pride_core::paths::{
    discover_export_dir, discover_export_dirs, reject_if_symlink,
    resolve_default_exporter_with_source, strip_windows_verbatim, JobWorkspace, PrideEnvironment,
    ACTIVE_JOB_MARKER_NAME, LIFECYCLE_LOCK_NAME,
};
use pride_core::process::{
    run_captured_status_with_env_and_timeout, run_captured_with_timeout, CHILD_ENV_SCRUB_LIST,
    DEFAULT_EXPORT_TIMEOUT, DEFAULT_IMPORT_TIMEOUT, DEFAULT_SELF_CHECK_TIMEOUT,
};
use pride_core::{PrideError, DEFAULT_PRIDE_INPUT_ROOT};
use pride_dicom::catalog::DicomCatalog;
use pride_dicom::commission::{analyze_probe_report, render_commissioning_summary};
use pride_dicom::grid::{open_dir_nofollow, open_regular_file_nofollow};
use pride_dicom::probe::{probe_directory, ProbeReport};
use pride_dicom::provenance::check_source_directory;
use sysinfo::{MemoryRefreshKind, RefreshKind, System};

use crate::engines::{execute_engine, is_supported_engine, EngineContext};

const PACKAGE_MANIFEST_FILENAME: &str = "PACKAGE-MANIFEST.txt";
const JOB_SUMMARY_FILENAME: &str = "job-summary.json";
const JOB_SUMMARY_SCHEMA_VERSION: u32 = 1;
/// Substrings emitted by Philips R12.2.0 `PrideImportExport_win_cs.exe` when an export or import
/// fails despite returning exit code 0 (`Main` returns `void`).
const LEGACY_EXPORTER_ERROR_MARKERS: &[&str] = &[
    "command parameters not provided",
    "pride export file information missing",
    "invalid export path specified",
    "invalid export/import file type",
    "series instance uid not specified",
    "not exist in database",
    "unhandled exception",
    "failed to export",
    "failed to import",
];
/// Positive completion markers emitted by Philips R12.2.0 `PrideImportExport_win_cs.exe -t IMPDicom`
/// when database import finishes. Requiring one of these alongside an empty output directory
/// prevents an empty log or unrecognized silent exit-0 error from being reported as a confirmed
/// import.
const LEGACY_IMPORT_SUCCESS_MARKERS: &[&str] = &["pride import-store completed"];
const LEGACY_GUID_PREFIX: &str = "legacy-";
const LEGACY_LAUNCH_LOG_PREFIX: &str = "pride-launch-legacy-";
const LEGACY_WORKSPACE_MARKER_NAME: &str = ".pride-legacy-workspace";

/// Return `true` only for exact synthetic R12.2.0 workspace GUIDs (`legacy-<32 lowercase hex>`).
fn is_synthetic_legacy_guid(name: &str) -> bool {
    let Some(hex) = name.strip_prefix(LEGACY_GUID_PREFIX) else {
        return false;
    };
    hex.len() == 32 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LegacyImportStatus {
    Succeeded,
    Failed,
    Ambiguous,
    TimedOut,
}

impl LegacyImportStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Ambiguous => "ambiguous",
            Self::TimedOut => "timed_out",
        }
    }
}

#[derive(Debug)]
struct LegacyImportVerifyError {
    status: LegacyImportStatus,
    remaining: Option<usize>,
    error: anyhow::Error,
}

#[derive(Debug, Parser)]
#[command(
    name = "pride-runner",
    about = "Generalized Philips PRIDE runner, DICOM probe, and package validator for Neurodesk apps"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Validate an app.toml manifest file.
    ValidateManifest {
        /// Path to app.toml.
        #[arg(long)]
        manifest: PathBuf,
        /// Emit the validated manifest as single-line JSON for packaging scripts.
        #[arg(long, default_value_t = false)]
        json: bool,
    },

    /// Surgically pin `file_sha256` (and optionally strip remote provenance) for one `[[assets]]`
    /// entry in a staged `app.toml` using a format-preserving TOML 1.0 parser.
    PinAsset {
        /// Path to the staged app.toml to update in place.
        #[arg(long)]
        manifest: PathBuf,
        /// Asset `id` inside `[[assets]]`.
        #[arg(long)]
        asset_id: String,
        /// 64-character hex SHA-256 digest to pin on `file_sha256`.
        #[arg(long)]
        file_sha256: String,
        /// Remove `source_url` and `archive_sha256` from the target asset (for local overrides).
        #[arg(long, default_value_t = false)]
        clear_remote_provenance: bool,
    },

    /// Render or write the PRIDE XML configuration derived from app.toml.
    GenXml {
        /// Path to app.toml.
        #[arg(long)]
        manifest: PathBuf,
        /// Optional path to write the XML; prints to stdout when omitted.
        #[arg(long)]
        output: Option<PathBuf>,
    },

    /// Verify that an existing PRIDE XML matches app.toml exactly (used in CI).
    CheckXml {
        /// Path to app.toml.
        #[arg(long)]
        manifest: PathBuf,
        /// Path to the checked-in PRIDE XML file.
        #[arg(long)]
        xml: PathBuf,
    },

    /// Run preflight checks (bundle-confined assets, SHA-256 verification, RAM budget, runtime self-check)
    /// before touching the PRIDE exporter.
    SelfCheck {
        /// Path to app.toml.
        #[arg(long)]
        manifest: PathBuf,
        /// Directory containing deployed bundle files (defaults to manifest parent directory).
        #[arg(long)]
        bundle_dir: Option<PathBuf>,
        /// Optional log file path for external self-check output.
        #[arg(long)]
        log: Option<PathBuf>,
        /// Skip available RAM budget check (intended ONLY for constrained CI containers, never production PRIDE runs).
        #[arg(long, default_value_t = false)]
        skip_ram_check: bool,
        /// Allow missing PACKAGE-MANIFEST.txt (intended ONLY for local development against unbundled source checkouts; ignored when synthseg/app is present and never available in `run`).
        #[arg(long, default_value_t = false)]
        allow_missing_package_manifest: bool,
    },

    /// Validate an exported DICOM directory for single-patient, single-study, and Enhanced MR
    /// integrity before running any processing engine.
    CheckSource {
        /// Exported DICOM_<id> directory to validate.
        dicom_dir: PathBuf,
        /// Allow Enhanced MR Image Storage files (defaults to false, matching Classic MR apps).
        #[arg(long, default_value_t = false)]
        allow_enhanced_mr: bool,
    },

    /// Phase 0 scanner probe: inspect an exported DICOM directory (Classic & Enhanced MR)
    /// and write a de-identified JSON summary of series, timing-to-scaling groups, and Philips private scaling.
    Probe {
        /// Exported DICOM_<id> directory to inspect.
        dicom_dir: PathBuf,
        /// Optional path to write the JSON report (prints to stdout when omitted).
        #[arg(long)]
        output: Option<PathBuf>,
        /// Include verbatim SeriesDescription and ProtocolName free text (OFF by default to prevent PHI leakage).
        #[arg(long, default_value_t = false)]
        include_free_text: bool,
    },

    /// Analyze a saved Phase 0 dicom-probe.json file OR a live exported DICOM directory and emit
    /// an actionable scanner commissioning report (Classic vs Enhanced MR, Philips ScaleSlope,
    /// qiba-msk timing/registration recommendations, 4D DWI readiness, and per-app matrix).
    Commission {
        /// Path to either a saved dicom-probe.json file or an exported DICOM_<id> directory.
        input: PathBuf,
        /// Optional path to write the structured JSON commissioning report.
        #[arg(long)]
        output: Option<PathBuf>,
        /// When inspecting a live DICOM directory, include free-text SeriesDescription/ProtocolName
        /// during internal role inference (OFF by default to prevent PHI leakage).
        #[arg(long, default_value_t = false)]
        include_free_text: bool,
    },

    /// Execute one Philips PRIDE job using the shared export/work/publish contract.
    Run {
        /// Path to app.toml.
        #[arg(long)]
        manifest: PathBuf,
        /// Override PRIDE input root (for tests/offline staging).
        #[arg(long)]
        input_root: Option<PathBuf>,
        /// Override PRIDE output root (for tests/offline staging).
        #[arg(long)]
        output_root: Option<PathBuf>,
        /// Override PrideImportExport_win_cs.exe path (for tests/offline staging or custom R12 installs).
        #[arg(long)]
        exporter: Option<PathBuf>,
        /// PRIDE positional arguments: `<job-guid> <comma-separated-SeriesInstanceUIDs> [key=value ...]`
        /// (modern PRIDE) or `<SeriesInstanceUID[:StudyUID]> [key=value ...]` (legacy R12.2.0 PRIDE).
        #[arg(required = true)]
        pride_args: Vec<String>,
    },

    /// Replay a pre-exported DICOM directory offline on a workstation without PrideImportExport.
    Replay {
        /// Path to app.toml.
        #[arg(long)]
        manifest: PathBuf,
        /// Directory containing deployed bundle files (defaults to manifest parent directory).
        #[arg(long)]
        bundle_dir: Option<PathBuf>,
        /// Existing directory containing pre-exported DICOM files.
        #[arg(long)]
        input_dir: PathBuf,
        /// Empty or non-existent directory where derived DICOMs will be published.
        #[arg(long)]
        output_dir: PathBuf,
        /// Optional non-existent work directory (defaults to `<output_dir>.work`).
        #[arg(long)]
        work_dir: Option<PathBuf>,
        /// Optional comma-separated SeriesInstanceUID list (defaults to all MR series discovered in input_dir).
        #[arg(long)]
        series_uids: Option<String>,
        /// Skip available RAM budget check (for constrained test environments).
        #[arg(long, default_value_t = false)]
        skip_ram_check: bool,
        /// Allow missing PACKAGE-MANIFEST.txt (intended ONLY for local development against unbundled source checkouts; ignored when synthseg/app is present).
        #[arg(long, default_value_t = false)]
        allow_missing_package_manifest: bool,
        /// Optional key=value command arguments matching app.toml options.
        #[arg(trailing_var_arg = true)]
        options: Vec<String>,
    },

    /// Safely prune aged completed `<guid>/<app>-work` and `DICOM_*` export directories (plus
    /// aged R12.2.0 `legacy-*` workspaces and `pride-launch-legacy-*.log` files) under
    /// `PrideInternalInputseries` while keeping modern `.pride-job.lock` reservations and never
    /// touching active jobs or symbolic links. Pass `--output-root` to also prune aged leftover
    /// `legacy-*` output directories under `PrideInternalOutputseries`.
    Gc {
        /// PRIDE input series root (defaults to `G:\Pride\PrideInternalInputseries`).
        #[arg(long)]
        input_root: Option<PathBuf>,
        /// Optional PRIDE output series root for pruning aged failed `legacy-*` output directories.
        #[arg(long)]
        output_root: Option<PathBuf>,
        /// Minimum age in whole days (must be >= 1) before a completed job directory is pruned.
        #[arg(long, default_value_t = 30)]
        older_than_days: u64,
        /// Print candidate directories without deleting anything.
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::ValidateManifest { manifest, json } => {
            let loaded = AppManifest::load(&manifest)
                .with_context(|| format!("validating manifest {}", manifest.display()))?;
            if json {
                let encoded = serde_json::to_string(&loaded)
                    .context("serializing validated manifest JSON")?;
                println!("{encoded}");
            } else {
                println!(
                    "Manifest valid: id={} version={} tier={:?}",
                    loaded.id, loaded.version, loaded.runtime_tier
                );
            }
        }
        Command::PinAsset {
            manifest,
            asset_id,
            file_sha256,
            clear_remote_provenance,
        } => {
            let raw = fs::read_to_string(&manifest)
                .with_context(|| format!("reading manifest {}", manifest.display()))?;
            let updated = pride_core::manifest::rewrite_manifest_asset_pin(
                &raw,
                &manifest,
                &asset_id,
                &file_sha256,
                clear_remote_provenance,
            )
            .with_context(|| format!("pinning asset '{asset_id}' in {}", manifest.display()))?;
            if updated != raw {
                fs::write(&manifest, updated)
                    .with_context(|| format!("writing updated manifest {}", manifest.display()))?;
            }
        }
        Command::GenXml { manifest, output } => {
            let loaded = AppManifest::load(&manifest)?;
            let xml = loaded.render_pride_xml();
            match output {
                Some(path) => {
                    if let Some(parent) = path.parent() {
                        fs::create_dir_all(parent).with_context(|| {
                            format!("creating parent directory for {}", path.display())
                        })?;
                    }
                    fs::write(&path, &xml)
                        .with_context(|| format!("writing PRIDE XML to {}", path.display()))?;
                    println!("Wrote PRIDE XML to {}", path.display());
                }
                None => print!("{xml}"),
            }
        }
        Command::CheckXml { manifest, xml } => {
            let loaded = AppManifest::load(&manifest)?;
            loaded
                .verify_pride_xml(&xml)
                .with_context(|| format!("checking XML sync for {}", xml.display()))?;
            println!("XML matches manifest: {}", xml.display());
        }
        Command::SelfCheck {
            manifest,
            bundle_dir,
            log,
            skip_ram_check,
            allow_missing_package_manifest,
        } => {
            let loaded = AppManifest::load(&manifest)?;
            let root = resolve_bundle_dir(&manifest, bundle_dir.as_deref());
            run_self_check(
                &loaded,
                &root,
                log.as_deref(),
                skip_ram_check,
                !allow_missing_package_manifest,
            )?;
            println!("Self-check passed for {} {}", loaded.id, loaded.version);
        }
        Command::CheckSource {
            dicom_dir,
            allow_enhanced_mr,
        } => {
            let summary = check_source_directory(&dicom_dir, allow_enhanced_mr)
                .with_context(|| format!("checking source DICOM export {}", dicom_dir.display()))?;
            println!(
                "Verified source DICOM export {} (StudyInstanceUID={}, classic MR={}, enhanced MR={})",
                dicom_dir.display(),
                summary.study_uid,
                summary.classic_mr_count,
                summary.enhanced_mr_count
            );
        }
        Command::Probe {
            dicom_dir,
            output,
            include_free_text,
        } => {
            let (catalog, report) = probe_directory(&dicom_dir, include_free_text)
                .with_context(|| format!("probing DICOM directory {}", dicom_dir.display()))?;
            if !catalog.unreadable_files.is_empty() {
                bail!(
                    "probe encountered {} unreadable file(s) under {} (first: {})",
                    catalog.unreadable_files.len(),
                    dicom_dir.display(),
                    catalog.unreadable_files[0].display()
                );
            }
            if !catalog.malformed_mr_files.is_empty() {
                let (path, reason) = &catalog.malformed_mr_files[0];
                bail!(
                    "probe encountered {} malformed MR file(s) under {} (first: {}: {})",
                    catalog.malformed_mr_files.len(),
                    dicom_dir.display(),
                    path.display(),
                    reason
                );
            }
            if catalog.series.is_empty() {
                bail!(
                    "no readable MR DICOM series found under {}",
                    dicom_dir.display()
                );
            }
            let json = serde_json::to_string_pretty(&report)
                .context("serializing probe report to JSON")?;
            match output {
                Some(path) => {
                    fs::write(&path, format!("{json}\n"))
                        .with_context(|| format!("writing probe report to {}", path.display()))?;
                    println!(
                        "Probed {} MR series ({} non-MR DICOM files skipped) -> {}",
                        report.series.len(),
                        report.skipped_non_mr_files,
                        path.display()
                    );
                }
                None => println!("{json}"),
            }
        }
        Command::Commission {
            input,
            output,
            include_free_text,
        } => {
            let norm_input: PathBuf = input.components().collect();
            let check_target = if norm_input.as_os_str().is_empty() {
                input.as_path()
            } else {
                norm_input.as_path()
            };
            let meta = fs::symlink_metadata(check_target)
                .with_context(|| format!("inspecting commissioning input {}", input.display()))?;
            if meta.file_type().is_symlink() {
                bail!(
                    "refusing symbolic link commissioning input: {}",
                    input.display()
                );
            }
            let probe_report = if meta.is_dir() {
                let (_, report) =
                    probe_directory(&input, include_free_text).with_context(|| {
                        format!(
                            "probing DICOM directory {} for commissioning",
                            input.display()
                        )
                    })?;
                report
            } else if meta.is_file() {
                let raw = fs::read_to_string(&input)
                    .with_context(|| format!("reading probe JSON report {}", input.display()))?;
                serde_json::from_str::<ProbeReport>(&raw)
                    .with_context(|| format!("parsing ProbeReport JSON from {}", input.display()))?
            } else {
                bail!(
                    "commissioning input {} must be a regular JSON file or DICOM directory",
                    input.display()
                );
            };
            let commissioning = analyze_probe_report(&probe_report);
            print!("{}", render_commissioning_summary(&commissioning));
            if let Some(out_path) = output {
                let json = serde_json::to_string_pretty(&commissioning)
                    .context("serializing commissioning report to JSON")?;
                write_new_file_no_overwrite(&out_path, format!("{json}\n").as_bytes())
                    .with_context(|| {
                        format!("writing commissioning report to {}", out_path.display())
                    })?;
                println!("Wrote commissioning report JSON -> {}", out_path.display());
            }
        }
        Command::Run {
            manifest,
            input_root,
            output_root,
            exporter,
            pride_args,
        } => {
            let abs_manifest = if manifest.is_absolute() {
                manifest.clone()
            } else {
                std::env::current_dir()
                    .context("determining current working directory for relative --manifest")?
                    .join(&manifest)
            };
            let raw_bundle_dir = resolve_bundle_dir(&abs_manifest, None);
            // Acquire the shared lifecycle lock on `<PrideRoot>\.pride-lifecycle.lock` BEFORE
            // reading `app.toml` or running preflight so an upgrade/uninstall cannot swap the
            // package between manifest load and execution.
            let _lifecycle_guard = LifecycleReadGuard::acquire(&raw_bundle_dir)?;
            let bundle_dir = AppManifest::validate_bundle_root(&raw_bundle_dir)?;
            let manifest_name = abs_manifest
                .file_name()
                .ok_or_else(|| anyhow!("manifest path '{}' has no filename", manifest.display()))?;
            let canonical_manifest = bundle_dir.join(manifest_name);
            let loaded = AppManifest::load(&canonical_manifest)?;
            // Fail fast BEFORE exporting if the requested app adapter is not yet implemented.
            if !is_supported_engine(&loaded) {
                bail!(
                    "app engine '{}' declared in {} is not yet implemented in pride-runner; \
                     aborting before PRIDE export",
                    loaded.id,
                    canonical_manifest.display()
                );
            }

            let invocation = JobInvocation::parse_cli_args(&pride_args)?;
            let resolved_options = loaded.resolve_options(&invocation)?;

            let mut env = PrideEnvironment::default();
            if let Some(root) = input_root {
                env.input_root = root;
            }
            if let Some(root) = output_root {
                env.output_root = root;
            }
            let resolved_exporter =
                resolve_default_exporter_with_source(exporter.as_deref(), invocation.mode)?;
            env.exporter = resolved_exporter.path.clone();
            println!(
                "PRIDE exporter: path={} source={}",
                resolved_exporter.path.display(),
                resolved_exporter.source.as_str()
            );

            let job_start = Instant::now();
            let mut stage_timings_ms: BTreeMap<String, u64> = BTreeMap::new();

            // Run preflight self-check into a temporary log BEFORE creating `<app>-work` or
            // `.pride-job.lock` so a failed preflight (e.g. RAM or hash error) leaves the GUID
            // workspace untouched and cleanly retryable once fixed.
            let t_sc = Instant::now();
            let temp_sc_dir = tempfile::Builder::new()
                .prefix(".pride-run-selfcheck-")
                .tempdir()
                .context("creating temporary self-check log directory")?;
            let temp_sc_log = temp_sc_dir.path().join("self-check.log");
            let pkg_manifest_sha =
                run_self_check(&loaded, &bundle_dir, Some(&temp_sc_log), false, true)
                    .map_err(|err| append_log_tail_to_error(err, &temp_sc_log))?;
            stage_timings_ms.insert("self_check".to_string(), elapsed_ms(t_sc));

            let workspace =
                JobWorkspace::prepare(&env, &invocation.guid, &loaded.pride.work_dir_name)?;
            // Ensure an empty synthetic `legacy-*` output folder is always removed on exit (even if
            // `ActiveJobGuard::create` or pre-import stages fail). Non-empty output folders from a
            // failed import are preserved untouched for operator inspection.
            let _legacy_output_cleanup = (invocation.mode == InvocationMode::LegacyRoid)
                .then(|| EmptyLegacyOutputGuard(workspace.output_dir.clone()));
            if invocation.mode == InvocationMode::LegacyRoid {
                // Record explicit runner ownership inside the synthetic legacy input workspace so
                // `gc` never mistakes a modern GUID starting with `legacy-` for a synthetic job.
                let marker = workspace.input_dir.join(LEGACY_WORKSPACE_MARKER_NAME);
                fs::write(&marker, b"legacy_roid\n").with_context(|| {
                    format!("writing legacy workspace marker {}", marker.display())
                })?;
            }
            println!(
                "PRIDE job workspace: guid={} mode={} work_dir={}",
                invocation.guid,
                invocation.mode.as_str(),
                workspace.work_dir.display()
            );
            let _active_guard = ActiveJobGuard::create(&workspace.work_dir)?;
            if temp_sc_log.is_file() {
                let _ = fs::copy(&temp_sc_log, workspace.work_dir.join("self-check.log"));
            }

            let role_override_applied = AtomicBool::new(false);
            let mut published_outcome: Option<crate::engines::EngineOutcome> = None;
            let mut import_status: Option<LegacyImportStatus> = None;
            let mut import_remaining_entries: Option<usize> = None;
            let job_result: Result<crate::engines::EngineOutcome> = (|| {
                let t_exp = Instant::now();
                let export_log = workspace.work_dir.join("pride-export.log");
                let exporter_cli = strip_windows_verbatim(&env.exporter);
                let input_dir_cli = strip_windows_verbatim(&workspace.input_dir);
                let mut export_args: Vec<String> = vec![
                    "-p".to_string(),
                    input_dir_cli.to_string_lossy().into_owned(),
                    "-t".to_string(),
                    "DICOM".to_string(),
                ];
                match invocation.mode {
                    InvocationMode::Guid => export_args.push(invocation.raw_series_uids.clone()),
                    InvocationMode::LegacyRoid => {
                        export_args.extend(invocation.export_identifiers.iter().cloned());
                    }
                }
                run_captured_with_timeout(
                    &exporter_cli,
                    &export_args,
                    &export_log,
                    Some(DEFAULT_EXPORT_TIMEOUT),
                )
                .context("exporting source DICOM via PrideImportExport")?;
                if invocation.mode == InvocationMode::LegacyRoid {
                    verify_legacy_dicom_export(&export_log)?;
                }
                stage_timings_ms.insert("export".to_string(), elapsed_ms(t_exp));

                let t_probe = Instant::now();
                let export_dir = match invocation.mode {
                    InvocationMode::Guid => discover_export_dir(&workspace.input_dir)?,
                    InvocationMode::LegacyRoid => {
                        let dirs = discover_export_dirs(
                            &workspace.input_dir,
                            invocation.series_uids.len(),
                        )?;
                        materialize_legacy_export_dirs(&dirs, &workspace.work_dir)?
                    }
                };
                let (catalog, probe_report) =
                    validate_and_probe_export(&loaded, &invocation, &export_dir)?;
                stage_timings_ms.insert("probe_and_validate".to_string(), elapsed_ms(t_probe));

                let t_eng = Instant::now();
                let ctx = EngineContext {
                    manifest: &loaded,
                    bundle_dir: &bundle_dir,
                    workspace: &workspace,
                    export_dir: &export_dir,
                    catalog: &catalog,
                    probe_report: &probe_report,
                    invocation: &invocation,
                    resolved_options: &resolved_options,
                    role_override_applied: &role_override_applied,
                };
                let outcome = execute_engine(&ctx)?;
                stage_timings_ms.insert("engine".to_string(), elapsed_ms(t_eng));

                if invocation.mode == InvocationMode::LegacyRoid && !outcome.published.is_empty() {
                    // Retain publication evidence even if `-t IMPDicom` fails or is ambiguous so
                    // `job-summary.json` still reports the exact published count and Series UIDs.
                    published_outcome = Some(outcome.clone());
                    let t_imp = Instant::now();
                    let import_log = workspace.work_dir.join("pride-import.log");
                    let output_dir_cli = strip_windows_verbatim(&workspace.output_dir);
                    let mut import_args: Vec<String> = vec![
                        "-p".to_string(),
                        output_dir_cli.to_string_lossy().into_owned(),
                        "-t".to_string(),
                        "IMPDicom".to_string(),
                    ];
                    import_args.extend(invocation.export_identifiers.iter().cloned());
                    let imp_exec = run_captured_with_timeout(
                        &exporter_cli,
                        &import_args,
                        &import_log,
                        Some(DEFAULT_IMPORT_TIMEOUT),
                    )
                    .context(
                        "importing derived DICOM via PrideImportExport \
                         (check the Philips scanner database before rerunning to avoid duplicates)",
                    );
                    if let Err(err) = imp_exec {
                        stage_timings_ms.insert("import".to_string(), elapsed_ms(t_imp));
                        let is_timeout = err.chain().any(|c| {
                            matches!(
                                c.downcast_ref::<PrideError>(),
                                Some(PrideError::ProcessTimedOut { .. })
                            )
                        });
                        import_status = Some(if is_timeout {
                            LegacyImportStatus::TimedOut
                        } else {
                            LegacyImportStatus::Ambiguous
                        });
                        import_remaining_entries =
                            count_remaining_output_entries(&workspace.output_dir).ok();
                        return Err(err);
                    }
                    let verify_res = verify_legacy_dicom_import(
                        &import_log,
                        &workspace.output_dir,
                        &workspace.derived_dir,
                    );
                    stage_timings_ms.insert("import".to_string(), elapsed_ms(t_imp));
                    match verify_res {
                        Ok(()) => {
                            import_status = Some(LegacyImportStatus::Succeeded);
                            import_remaining_entries = Some(0);
                        }
                        Err(verr) => {
                            import_status = Some(verr.status);
                            import_remaining_entries = verr.remaining;
                            return Err(verr.error);
                        }
                    }
                }

                Ok(outcome)
            })();

            drop(_legacy_output_cleanup);

            stage_timings_ms.insert("total".to_string(), elapsed_ms(job_start));
            write_job_summary(
                &workspace.work_dir,
                "run",
                Some(invocation.mode.as_str()),
                Some((&resolved_exporter.path, resolved_exporter.source.as_str())),
                &loaded,
                invocation.series_uids.len(),
                pkg_manifest_sha,
                stage_timings_ms,
                Some(&resolved_options),
                &[],
                role_override_applied.load(Ordering::Relaxed),
                published_outcome.as_ref(),
                import_status.map(LegacyImportStatus::as_str),
                import_remaining_entries,
                &job_result,
            );
            let outcome = job_result?;
            if loaded.id == "probe" {
                println!("Probe-only package completed; no derived DICOM published.");
            } else if invocation.mode == InvocationMode::LegacyRoid {
                println!(
                    "App '{}' completed (legacy R12 mode); imported {} derived DICOM file(s) via IMPDicom.",
                    loaded.id,
                    outcome.published.len()
                );
            } else {
                println!(
                    "App '{}' completed; published {} derived DICOM file(s).",
                    loaded.id,
                    outcome.published.len()
                );
            }
        }
        Command::Replay {
            manifest,
            bundle_dir,
            input_dir,
            output_dir,
            work_dir,
            series_uids,
            skip_ram_check,
            allow_missing_package_manifest,
            options,
        } => {
            let loaded = AppManifest::load(&manifest)?;
            if !is_supported_engine(&loaded) {
                bail!(
                    "app engine '{}' declared in {} is not yet implemented in pride-runner",
                    loaded.id,
                    manifest.display()
                );
            }
            let resolved_bundle = resolve_bundle_dir(&manifest, bundle_dir.as_deref());
            let canon_bundle_dir = AppManifest::validate_bundle_root(&resolved_bundle)
                .with_context(|| format!("validating bundle root {}", resolved_bundle.display()))?;

            let job_start = Instant::now();
            let mut stage_timings_ms: BTreeMap<String, u64> = BTreeMap::new();

            // Run preflight self-check BEFORE creating work/output directories so a failed
            // self-check never leaves a stale `.work` directory blocking the next attempt.
            let t_sc = Instant::now();
            let pkg_manifest_sha = run_self_check(
                &loaded,
                &canon_bundle_dir,
                None,
                skip_ram_check,
                !allow_missing_package_manifest,
            )?;
            stage_timings_ms.insert("self_check".to_string(), elapsed_ms(t_sc));

            let resolved_work_dir = match work_dir {
                Some(path) => path,
                None => {
                    let mut os = output_dir.as_os_str().to_os_string();
                    os.push(".work");
                    PathBuf::from(os)
                }
            };
            let workspace = JobWorkspace::prepare_replay(
                &input_dir,
                &resolved_work_dir,
                &output_dir,
                &canon_bundle_dir,
            )?;
            let _active_guard = ActiveJobGuard::create(&workspace.work_dir)?;

            let mut series_count = 0usize;
            let mut resolved_options_for_summary: Option<BTreeMap<String, String>> = None;
            let role_override_applied = AtomicBool::new(false);
            let job_result: Result<crate::engines::EngineOutcome> = (|| {
                let t_probe = Instant::now();
                let (initial_catalog, _) = probe_directory(&workspace.input_dir, false)?;
                reject_unreadable_or_malformed(&workspace.input_dir, &initial_catalog)?;
                let raw_series_uids = match series_uids {
                    Some(raw) => raw,
                    None => {
                        if initial_catalog.series.is_empty() {
                            bail!(
                                "replay input {} contains zero readable MR series",
                                workspace.input_dir.display()
                            );
                        }
                        initial_catalog
                            .series
                            .keys()
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(",")
                    }
                };
                let invocation = JobInvocation::parse("replay_job", &raw_series_uids, &options)?;
                series_count = invocation.series_uids.len();
                let resolved_options = loaded.resolve_options(&invocation)?;
                resolved_options_for_summary = Some(resolved_options.clone());

                let effective_export_dir = materialize_replay_input_if_subset(
                    &workspace.input_dir,
                    &workspace.work_dir,
                    &initial_catalog,
                    &invocation,
                )?;
                let (catalog, probe_report) =
                    validate_and_probe_export(&loaded, &invocation, &effective_export_dir)?;
                stage_timings_ms.insert("probe_and_validate".to_string(), elapsed_ms(t_probe));

                let t_eng = Instant::now();
                let ctx = EngineContext {
                    manifest: &loaded,
                    bundle_dir: &canon_bundle_dir,
                    workspace: &workspace,
                    export_dir: &effective_export_dir,
                    catalog: &catalog,
                    probe_report: &probe_report,
                    invocation: &invocation,
                    resolved_options: &resolved_options,
                    role_override_applied: &role_override_applied,
                };
                let outcome = execute_engine(&ctx)?;
                stage_timings_ms.insert("engine".to_string(), elapsed_ms(t_eng));
                Ok(outcome)
            })();

            stage_timings_ms.insert("total".to_string(), elapsed_ms(job_start));
            write_job_summary(
                &workspace.work_dir,
                "replay",
                None,
                None,
                &loaded,
                series_count,
                pkg_manifest_sha,
                stage_timings_ms,
                resolved_options_for_summary.as_ref(),
                &options,
                role_override_applied.load(Ordering::Relaxed),
                None,
                None,
                None,
                &job_result,
            );
            let outcome = job_result?;
            if loaded.id == "probe" {
                println!("Replay probe completed; no derived DICOM published.");
            } else {
                println!(
                    "Replay '{}' completed; published {} derived DICOM file(s).",
                    loaded.id,
                    outcome.published.len()
                );
            }
        }
        Command::Gc {
            input_root,
            output_root,
            older_than_days,
            dry_run,
        } => {
            let root = input_root.unwrap_or_else(|| PathBuf::from(DEFAULT_PRIDE_INPUT_ROOT));
            let report = run_gc(&root, output_root.as_deref(), older_than_days, dry_run)?;
            println!(
                "GC {} under {}: pruned {} entry(s), skipped {} active/recent/non-matching entry(s).",
                if dry_run { "dry-run" } else { "completed" },
                root.display(),
                report.pruned.len(),
                report.skipped
            );
        }
    }
    Ok(())
}

fn reject_unreadable_or_malformed(dir: &Path, catalog: &DicomCatalog) -> Result<()> {
    if !catalog.unreadable_files.is_empty() {
        bail!(
            "directory {} contains {} unreadable file(s) (first: {})",
            dir.display(),
            catalog.unreadable_files.len(),
            catalog.unreadable_files[0].display()
        );
    }
    if !catalog.malformed_mr_files.is_empty() {
        let (path, reason) = &catalog.malformed_mr_files[0];
        bail!(
            "directory {} contains {} malformed MR file(s) (first: {}: {})",
            dir.display(),
            catalog.malformed_mr_files.len(),
            path.display(),
            reason
        );
    }
    Ok(())
}

fn materialize_legacy_export_dirs(dirs: &[PathBuf], work_dir: &Path) -> Result<PathBuf> {
    if dirs.is_empty() {
        bail!("legacy PRIDE export produced zero DICOM_<id> directories");
    }
    if dirs.len() == 1 {
        return Ok(dirs[0].clone());
    }
    let merged = work_dir.join("merged-export");
    fs::create_dir(&merged).with_context(|| {
        format!(
            "creating legacy merged export directory {}",
            merged.display()
        )
    })?;
    for dir in dirs {
        reject_if_symlink(dir)?;
        let name = dir.file_name().ok_or_else(|| {
            anyhow!(
                "exported DICOM directory '{}' has no leaf name",
                dir.display()
            )
        })?;
        let dest = merged.join(name);
        fs::create_dir(&dest)
            .with_context(|| format!("creating merged export subdir {}", dest.display()))?;
        copy_tree_no_symlinks(dir, &dest)?;
    }
    Ok(merged)
}

struct EmptyLegacyOutputGuard(PathBuf);

impl Drop for EmptyLegacyOutputGuard {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir(&self.0) {
            if !matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
            ) {
                eprintln!(
                    "WARNING: failed to remove empty synthetic legacy output directory {}: {err}",
                    self.0.display()
                );
            }
        }
    }
}

fn copy_tree_no_symlinks(src: &Path, dst: &Path) -> Result<()> {
    // Pin the source directory handle with O_DIRECTORY|O_NOFOLLOW (Unix) /
    // FILE_FLAG_OPEN_REPARSE_POINT (Windows) before listing entries, and re-verify handle
    // identity after listing so an ancestor/directory swap fails closed.
    let dir_handle = match open_dir_nofollow(src) {
        Ok(h) => h,
        Err(pride_dicom::DicomError::SymlinkRefused { path }) => {
            return Err(PrideError::SymlinkRefused { path }.into());
        }
        Err(err) => {
            return Err(err).with_context(|| {
                format!(
                    "opening exported directory {} without following symlinks",
                    src.display()
                )
            });
        }
    };
    let entries = fs::read_dir(src)
        .with_context(|| format!("reading exported directory {}", src.display()))?;
    let mut children = Vec::new();
    for entry in entries {
        let entry = entry
            .with_context(|| format!("reading entry in exported directory {}", src.display()))?;
        children.push(entry.path());
    }
    children.sort();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let handle_meta = dir_handle
            .metadata()
            .with_context(|| format!("inspecting pinned exported directory {}", src.display()))?;
        let cur_meta = fs::symlink_metadata(src)
            .with_context(|| format!("re-verifying exported directory {}", src.display()))?;
        if cur_meta.file_type().is_symlink()
            || cur_meta.dev() != handle_meta.dev()
            || cur_meta.ino() != handle_meta.ino()
        {
            return Err(PrideError::SymlinkRefused {
                path: src.to_path_buf(),
            }
            .into());
        }
    }
    let _ = &dir_handle;

    for path in children {
        let meta = fs::symlink_metadata(&path)
            .with_context(|| format!("inspecting exported entry {}", path.display()))?;
        if meta.file_type().is_symlink() {
            return Err(PrideError::SymlinkRefused { path }.into());
        }
        let name = path
            .file_name()
            .ok_or_else(|| anyhow!("exported entry '{}' has no filename", path.display()))?;
        let target = dst.join(name);
        if meta.file_type().is_dir() {
            fs::create_dir(&target)
                .with_context(|| format!("creating merged subdirectory {}", target.display()))?;
            copy_tree_no_symlinks(&path, &target)?;
        } else if meta.file_type().is_file() {
            let mut reader = match open_regular_file_nofollow(&path) {
                Ok(file) => file,
                Err(pride_dicom::DicomError::SymlinkRefused { path }) => {
                    return Err(PrideError::SymlinkRefused { path }.into());
                }
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!(
                            "opening exported file {} without following symlinks",
                            path.display()
                        )
                    });
                }
            };
            let mut writer = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&target)
                .with_context(|| format!("creating merged copy {}", target.display()))?;
            std::io::copy(&mut reader, &mut writer)
                .with_context(|| format!("copying {} -> {}", path.display(), target.display()))?;
        } else {
            bail!(
                "refusing non-regular entry in exported DICOM directory: {}",
                path.display()
            );
        }
    }
    Ok(())
}

/// Decode a Windows/Philips console log file that may be UTF-8, UTF-16LE, or UTF-16BE (with or
/// without BOM) so marker detection is never bypassed by UTF-16 output.
fn decode_legacy_log_text(raw: &[u8]) -> String {
    if raw.len() >= 2 && raw[0] == 0xFF && raw[1] == 0xFE {
        let units: Vec<u16> = raw[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if raw.len() >= 2 && raw[0] == 0xFE && raw[1] == 0xFF {
        let units: Vec<u16> = raw[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_be_bytes(c))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    // Heuristic for BOM-less UTF-16 ASCII console logs (even length >= 4 with alternating NULs).
    if raw.len() >= 4 && raw.len().is_multiple_of(2) {
        let chunks = raw.as_chunks::<2>().0;
        let pairs = chunks.len();
        let odd_nuls = chunks.iter().filter(|&&c| c[1] == 0 && c[0] != 0).count();
        let even_nuls = chunks.iter().filter(|&&c| c[0] == 0 && c[1] != 0).count();
        if odd_nuls * 4 >= pairs * 3 {
            let units: Vec<u16> = chunks.iter().map(|&c| u16::from_le_bytes(c)).collect();
            return String::from_utf16_lossy(&units);
        }
        if even_nuls * 4 >= pairs * 3 {
            let units: Vec<u16> = chunks.iter().map(|&c| u16::from_be_bytes(c)).collect();
            return String::from_utf16_lossy(&units);
        }
    }
    String::from_utf8_lossy(raw).into_owned()
}

fn read_legacy_log_lower(log_path: &Path) -> Result<String> {
    let raw_log = fs::read(log_path)
        .with_context(|| format!("reading legacy PRIDE log {}", log_path.display()))?;
    Ok(decode_legacy_log_text(&raw_log).to_ascii_lowercase())
}

fn find_legacy_exporter_error_marker_in_text(log_lower: &str) -> Option<&'static str> {
    LEGACY_EXPORTER_ERROR_MARKERS
        .iter()
        .copied()
        .find(|marker| log_lower.contains(marker))
}

fn has_legacy_import_success_marker(log_lower: &str) -> bool {
    LEGACY_IMPORT_SUCCESS_MARKERS
        .iter()
        .any(|marker| log_lower.contains(marker))
}

fn verify_legacy_dicom_export(export_log: &Path) -> Result<()> {
    let log_lower = read_legacy_log_lower(export_log)?;
    if let Some(marker) = find_legacy_exporter_error_marker_in_text(&log_lower) {
        bail!(
            "exporting source DICOM via PrideImportExport reported '{marker}' (see {})",
            export_log.display()
        );
    }
    Ok(())
}

fn count_remaining_output_entries(output_dir: &Path) -> Result<usize> {
    let mut remaining = 0usize;
    match fs::read_dir(output_dir) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry.with_context(|| {
                    format!(
                        "inspecting output directory {} after legacy import",
                        output_dir.display()
                    )
                })?;
                let path = entry.path();
                let ft = entry.file_type().with_context(|| {
                    format!(
                        "inspecting remaining entry {} after legacy import",
                        path.display()
                    )
                })?;
                if ft.is_symlink() {
                    return Err(PrideError::SymlinkRefused { path }.into());
                }
                remaining += 1;
            }
            Ok(remaining)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(err) => Err(err).with_context(|| {
            format!(
                "inspecting output directory {} after legacy import",
                output_dir.display()
            )
        }),
    }
}

fn verify_legacy_dicom_import(
    import_log: &Path,
    output_dir: &Path,
    derived_dir: &Path,
) -> std::result::Result<(), LegacyImportVerifyError> {
    let log_lower = match read_legacy_log_lower(import_log) {
        Ok(text) => text,
        Err(err) => {
            let remaining = count_remaining_output_entries(output_dir).ok();
            return Err(LegacyImportVerifyError {
                status: LegacyImportStatus::Ambiguous,
                remaining,
                error: err.context(format!(
                    "importing derived DICOM via PrideImportExport: import status ambiguous \
                     (could not read {}); check the Philips scanner database before rerunning \
                     to avoid duplicate imports (retained copies remain in {})",
                    import_log.display(),
                    derived_dir.display()
                )),
            });
        }
    };
    let matched_marker = find_legacy_exporter_error_marker_in_text(&log_lower);
    let confirmed_success = has_legacy_import_success_marker(&log_lower);

    let remaining = match count_remaining_output_entries(output_dir) {
        Ok(n) => n,
        Err(err) => {
            return Err(LegacyImportVerifyError {
                status: LegacyImportStatus::Ambiguous,
                remaining: None,
                error: err.context(format!(
                    "importing derived DICOM via PrideImportExport: import status ambiguous \
                     (could not inspect {}); check the Philips scanner database before rerunning \
                     to avoid duplicate imports (see {}; retained copies remain in {})",
                    output_dir.display(),
                    import_log.display(),
                    derived_dir.display()
                )),
            });
        }
    };

    match (matched_marker, remaining, confirmed_success) {
        (Some(marker), 0, _) => Err(LegacyImportVerifyError {
            status: LegacyImportStatus::Ambiguous,
            remaining: Some(0),
            error: anyhow!(
                "importing derived DICOM via PrideImportExport: import status ambiguous \
                 (log matched '{marker}' but {} was cleared); check the Philips scanner database \
                 before rerunning to avoid duplicate imports (see {}; retained copies remain in {})",
                output_dir.display(),
                import_log.display(),
                derived_dir.display()
            ),
        }),
        (Some(marker), n, _) => Err(LegacyImportVerifyError {
            status: LegacyImportStatus::Failed,
            remaining: Some(n),
            error: anyhow!(
                "importing derived DICOM via PrideImportExport reported '{marker}' and left {n} \
                 unimported entry/entries in {}; check the Philips scanner database before rerunning \
                 to avoid duplicate imports (see {}; retained derived DICOMs remain in {})",
                output_dir.display(),
                import_log.display(),
                derived_dir.display()
            ),
        }),
        (None, 0, true) => Ok(()),
        (None, 0, false) => Err(LegacyImportVerifyError {
            status: LegacyImportStatus::Ambiguous,
            remaining: Some(0),
            error: anyhow!(
                "importing derived DICOM via PrideImportExport: import status ambiguous \
                 ({} was cleared but {} contained no completion confirmation); check the Philips \
                 scanner database before rerunning to avoid duplicate imports (retained copies remain in {})",
                output_dir.display(),
                import_log.display(),
                derived_dir.display()
            ),
        }),
        (None, n, _) => Err(LegacyImportVerifyError {
            status: LegacyImportStatus::Failed,
            remaining: Some(n),
            error: anyhow!(
                "importing derived DICOM via PrideImportExport exited 0 but left {n} \
                 unimported entry/entries in {}; check the Philips scanner database before rerunning \
                 to avoid duplicate imports (see {}; retained derived DICOMs remain in {})",
                output_dir.display(),
                import_log.display(),
                derived_dir.display()
            ),
        }),
    }
}

fn materialize_replay_input_if_subset(
    input_dir: &Path,
    work_dir: &Path,
    initial_catalog: &DicomCatalog,
    invocation: &JobInvocation,
) -> Result<PathBuf> {
    reject_unreadable_or_malformed(input_dir, initial_catalog)?;
    let requested_set: BTreeSet<&str> = invocation.series_uids.iter().map(String::as_str).collect();
    let needs_subset_materialization = initial_catalog
        .series
        .keys()
        .any(|uid| !requested_set.contains(uid.as_str()));
    if !needs_subset_materialization {
        return Ok(input_dir.to_path_buf());
    }
    let subset_dir = work_dir.join("replay-input");
    fs::create_dir(&subset_dir)
        .with_context(|| format!("creating replay subset input {}", subset_dir.display()))?;
    let mut copied_paths: BTreeSet<PathBuf> = BTreeSet::new();
    let mut idx = 0usize;
    for uid in &invocation.series_uids {
        let frames = initial_catalog.series.get(uid).with_context(|| {
            format!(
                "requested replay SeriesInstanceUID '{}' not found under {}",
                uid,
                input_dir.display()
            )
        })?;
        for frame in frames {
            if copied_paths.insert(frame.path.clone()) {
                idx += 1;
                let dst = subset_dir.join(format!("R_{idx:06}.dcm"));
                fs::copy(&frame.path, &dst).with_context(|| {
                    format!(
                        "copying selected replay DICOM {} -> {}",
                        frame.path.display(),
                        dst.display()
                    )
                })?;
            }
        }
    }
    Ok(subset_dir)
}

fn validate_and_probe_export(
    loaded: &AppManifest,
    invocation: &JobInvocation,
    export_dir: &Path,
) -> Result<(DicomCatalog, pride_dicom::probe::ProbeReport)> {
    check_source_directory(export_dir, loaded.inputs.allow_enhanced_mr).with_context(|| {
        format!(
            "source integrity preflight failed for exported directory {}",
            export_dir.display()
        )
    })?;
    let (catalog, probe_report) = probe_directory(export_dir, false)?;
    if !catalog.unreadable_files.is_empty() {
        bail!(
            "exported directory {} contains {} unreadable file(s) (first: {})",
            export_dir.display(),
            catalog.unreadable_files.len(),
            catalog.unreadable_files[0].display()
        );
    }
    if !catalog.malformed_mr_files.is_empty() {
        let (path, reason) = &catalog.malformed_mr_files[0];
        bail!(
            "exported directory {} contains {} malformed MR file(s) (first: {}: {})",
            export_dir.display(),
            catalog.malformed_mr_files.len(),
            path.display(),
            reason
        );
    }
    if catalog.series.is_empty() {
        bail!(
            "PRIDE export {} produced zero readable MR series",
            export_dir.display()
        );
    }
    let requested_set: BTreeSet<&str> = invocation.series_uids.iter().map(String::as_str).collect();
    for requested_uid in &requested_set {
        if !catalog.series.contains_key(*requested_uid) {
            bail!(
                "requested SeriesInstanceUID '{}' was not found among exported MR series in {}",
                requested_uid,
                export_dir.display()
            );
        }
    }
    for exported_uid in catalog.series.keys() {
        if !requested_set.contains(exported_uid.as_str()) {
            bail!(
                "PRIDE export {} contained unrequested MR SeriesInstanceUID '{}'",
                export_dir.display(),
                exported_uid
            );
        }
    }
    Ok((catalog, probe_report))
}

fn resolve_bundle_dir(manifest: &Path, explicit: Option<&Path>) -> PathBuf {
    if let Some(dir) = explicit {
        return dir.to_path_buf();
    }
    manifest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf()
}

fn run_self_check(
    manifest: &AppManifest,
    bundle_dir: &Path,
    log_path: Option<&Path>,
    skip_ram_check: bool,
    require_package_manifest: bool,
) -> Result<Option<String>> {
    // Always validate bundle_dir itself (not a symlink, existing directory), even for manifests
    // with no external assets or self-check commands such as `probe`.
    let canon_bundle_dir = AppManifest::validate_bundle_root(bundle_dir)
        .with_context(|| format!("validating bundle root {}", bundle_dir.display()))?;
    if !skip_ram_check {
        check_available_memory(manifest.self_check.min_free_ram_mib)?;
    }

    let pkg_manifest_sha =
        verify_package_manifest(manifest, &canon_bundle_dir, require_package_manifest)?;

    for asset in &manifest.assets {
        let (asset_path, mut asset_file) = manifest
            .open_confined_file(&canon_bundle_dir, &asset.relative_path)
            .with_context(|| format!("resolving pinned asset '{}'", asset.id))?;
        let Some(expected_sha) = asset.file_sha256.as_deref() else {
            bail!(
                "pinned asset '{}' has no file_sha256 configured; cannot verify deployed file {}",
                asset.id,
                asset_path.display()
            );
        };
        let is_onnx = Path::new(&asset.relative_path)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("onnx"));
        if is_onnx {
            let mut model_bytes = Vec::new();
            asset_file
                .read_to_end(&mut model_bytes)
                .with_context(|| format!("reading ONNX model {}", asset_path.display()))?;
            let actual_sha = sha256_reader(&mut std::io::Cursor::new(&model_bytes), &asset_path)?;
            if !actual_sha.eq_ignore_ascii_case(expected_sha) {
                bail!(
                    "SHA-256 mismatch for asset '{}' ({}): expected {}, got {}",
                    asset.id,
                    asset_path.display(),
                    expected_sha,
                    actual_sha
                );
            }
            pride_qiba::onnx::validate_onnx_model(&model_bytes).with_context(|| {
                format!(
                    "validating pinned ONNX model '{}' ({})",
                    asset.id,
                    asset_path.display()
                )
            })?;
        } else {
            let actual_sha = sha256_reader(&mut asset_file, &asset_path)?;
            if !actual_sha.eq_ignore_ascii_case(expected_sha) {
                bail!(
                    "SHA-256 mismatch for asset '{}' ({}): expected {}, got {}",
                    asset.id,
                    asset_path.display(),
                    expected_sha,
                    actual_sha
                );
            }
        }
    }

    if let Some(ref cmd_rel) = manifest.self_check.command {
        let (cmd_path, mut cmd_file) = manifest
            .open_confined_file(&canon_bundle_dir, cmd_rel)
            .context("resolving preflight self-check command")?;
        let expected_cmd_sha = manifest
            .self_check
            .command_sha256
            .as_deref()
            .or_else(|| {
                manifest
                    .assets
                    .iter()
                    .find(|a| a.relative_path == *cmd_rel)
                    .and_then(|a| a.file_sha256.as_deref())
            })
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "refusing to execute self-check command '{}' without a pinned file_sha256 or command_sha256",
                    cmd_rel
                )
            })?;
        #[cfg(unix)]
        {
            use std::io::{Cursor, Read};

            let mut verified_bytes = Vec::new();
            cmd_file
                .read_to_end(&mut verified_bytes)
                .with_context(|| format!("reading self-check command {}", cmd_path.display()))?;
            let actual_cmd_sha = sha256_reader(&mut Cursor::new(&verified_bytes), &cmd_path)?;
            if !actual_cmd_sha.eq_ignore_ascii_case(expected_cmd_sha) {
                bail!(
                    "SHA-256 mismatch for self-check command {}: expected {}, got {}",
                    cmd_path.display(),
                    expected_cmd_sha,
                    actual_cmd_sha
                );
            }
            let exec_name = cmd_path
                .file_name()
                .unwrap_or_else(|| std::ffi::OsStr::new("self-check-cmd"));
            let mut candidate_parents: Vec<PathBuf> = vec![std::env::temp_dir()];
            if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR") {
                if !runtime_dir.is_empty() {
                    candidate_parents.push(PathBuf::from(runtime_dir));
                }
            }
            if let Some(log_parent) = log_path.and_then(|p| p.parent()) {
                if !log_parent.as_os_str().is_empty() {
                    candidate_parents.push(log_parent.to_path_buf());
                }
            }
            candidate_parents.push(canon_bundle_dir.clone());

            let scrub_webapp = manifest.webapp.is_some();
            let private_tmp = if scrub_webapp {
                Some(
                    tempfile::Builder::new()
                        .prefix(".pride-selfcheck-tmp-")
                        .tempdir()
                        .context("creating private self-check temp directory")?,
                )
            } else {
                None
            };
            stage_and_run_unix_candidates(
                &verified_bytes,
                exec_name,
                &manifest.self_check.args,
                log_path,
                &candidate_parents,
                |exec_path, args, log_file| {
                    if let Some(ref tmp_dir) = private_tmp {
                        let tmp_cli = strip_windows_verbatim(tmp_dir.path());
                        let envs = [
                            (OsStr::new("ORT_DISABLE_TELEMETRY"), OsStr::new("1")),
                            (OsStr::new("TEMP"), tmp_cli.as_os_str()),
                            (OsStr::new("TMP"), tmp_cli.as_os_str()),
                            (OsStr::new("TMPDIR"), tmp_cli.as_os_str()),
                        ];
                        let status = run_captured_status_with_env_and_timeout(
                            exec_path,
                            args,
                            &envs,
                            CHILD_ENV_SCRUB_LIST,
                            log_file,
                            Some(DEFAULT_SELF_CHECK_TIMEOUT),
                        )?;
                        if !status.success() {
                            return Err(pride_core::PrideError::ProcessFailed {
                                program: exec_path.display().to_string(),
                                detail: format!("exited with {status}; see {}", log_file.display()),
                            });
                        }
                        Ok(())
                    } else {
                        run_captured_with_timeout(
                            exec_path,
                            args,
                            log_file,
                            Some(DEFAULT_SELF_CHECK_TIMEOUT),
                        )
                    }
                },
            )
            .with_context(|| format!("running preflight self-check {}", cmd_path.display()))?;
        }
        #[cfg(not(unix))]
        {
            let actual_cmd_sha = sha256_reader(&mut cmd_file, &cmd_path)?;
            if !actual_cmd_sha.eq_ignore_ascii_case(expected_cmd_sha) {
                bail!(
                    "SHA-256 mismatch for self-check command {}: expected {}, got {}",
                    cmd_path.display(),
                    expected_cmd_sha,
                    actual_cmd_sha
                );
            }
            // Never default to a predictable filename inside the bundle directory; use an
            // exclusive private temporary directory when --log is omitted.
            let _temp_log_dir;
            let resolved_log = match log_path {
                Some(path) => path.to_path_buf(),
                None => {
                    _temp_log_dir = tempfile::Builder::new()
                        .prefix(".pride-selfcheck-log-")
                        .tempdir()
                        .context("creating temporary self-check log directory")?;
                    _temp_log_dir.path().join("self-check.log")
                }
            };
            // On Windows, open_confined_file holds FILE_SHARE_READ only, preventing concurrent
            // modification, rename, or deletion while cmd_file remains open during execution.
            let cmd_path_cli = strip_windows_verbatim(&cmd_path);
            let run_result = if manifest.webapp.is_some() {
                let private_tmp = tempfile::Builder::new()
                    .prefix(".pride-selfcheck-tmp-")
                    .tempdir()
                    .context("creating private self-check temp directory")?;
                let tmp_cli = strip_windows_verbatim(private_tmp.path());
                let envs = [
                    (OsStr::new("ORT_DISABLE_TELEMETRY"), OsStr::new("1")),
                    (OsStr::new("TEMP"), tmp_cli.as_os_str()),
                    (OsStr::new("TMP"), tmp_cli.as_os_str()),
                    (OsStr::new("TMPDIR"), tmp_cli.as_os_str()),
                ];
                match run_captured_status_with_env_and_timeout(
                    &cmd_path_cli,
                    &manifest.self_check.args,
                    &envs,
                    CHILD_ENV_SCRUB_LIST,
                    &resolved_log,
                    Some(DEFAULT_SELF_CHECK_TIMEOUT),
                ) {
                    Ok(status) if status.success() => Ok(()),
                    Ok(status) => Err(pride_core::PrideError::ProcessFailed {
                        program: cmd_path_cli.display().to_string(),
                        detail: format!("exited with {status}; see {}", resolved_log.display()),
                    }),
                    Err(err) => Err(err),
                }
            } else {
                run_captured_with_timeout(
                    &cmd_path_cli,
                    &manifest.self_check.args,
                    &resolved_log,
                    Some(DEFAULT_SELF_CHECK_TIMEOUT),
                )
            };
            drop(cmd_file);
            match run_result {
                Ok(()) => {}
                Err(err) if log_path.is_none() => {
                    return Err(enrich_private_log_error(err, &resolved_log)).with_context(|| {
                        format!("running preflight self-check {}", cmd_path.display())
                    });
                }
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!("running preflight self-check {}", cmd_path.display())
                    });
                }
            }
        }
    }
    Ok(pkg_manifest_sha)
}

fn push_decoded_snippet(
    text: &str,
    max_chars: usize,
    snippet: &mut String,
    snippet_chars: &mut usize,
    found_non_ws: &mut bool,
) {
    let slice = if *found_non_ws {
        text
    } else {
        let trimmed_start = text.trim_start();
        if trimmed_start.is_empty() {
            return;
        }
        *found_non_ws = true;
        trimmed_start
    };
    for ch in slice.chars() {
        if *snippet_chars >= max_chars {
            break;
        }
        snippet.push(ch);
        *snippet_chars += 1;
    }
}

fn enrich_private_log_error(
    err: pride_core::PrideError,
    private_log_path: &Path,
) -> pride_core::PrideError {
    use std::io::Read;

    const MAX_INLINE_LOG_CHARS: usize = 1024;
    const MAX_SCAN_LOG_BYTES: usize = 1024 * 1024;

    match err {
        pride_core::PrideError::ProcessFailed { program, detail } => {
            let mut snippet = String::new();
            let mut snippet_chars = 0usize;
            if let Ok(mut file) = fs::File::open(private_log_path) {
                let mut buf = [0_u8; 4096];
                let mut pending = Vec::<u8>::new();
                let mut total_read = 0usize;
                let mut found_non_ws = false;
                while total_read < MAX_SCAN_LOG_BYTES && snippet_chars < MAX_INLINE_LOG_CHARS {
                    let Ok(n) = file.read(&mut buf) else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    total_read += n;
                    pending.extend_from_slice(&buf[..n]);
                    let mut consumed = 0usize;
                    while consumed < pending.len() && snippet_chars < MAX_INLINE_LOG_CHARS {
                        match std::str::from_utf8(&pending[consumed..]) {
                            Ok(valid) => {
                                push_decoded_snippet(
                                    valid,
                                    MAX_INLINE_LOG_CHARS,
                                    &mut snippet,
                                    &mut snippet_chars,
                                    &mut found_non_ws,
                                );
                                consumed = pending.len();
                            }
                            Err(err) => {
                                let valid_len = err.valid_up_to();
                                if valid_len > 0 {
                                    if let Ok(valid) = std::str::from_utf8(
                                        &pending[consumed..consumed + valid_len],
                                    ) {
                                        push_decoded_snippet(
                                            valid,
                                            MAX_INLINE_LOG_CHARS,
                                            &mut snippet,
                                            &mut snippet_chars,
                                            &mut found_non_ws,
                                        );
                                    }
                                    consumed += valid_len;
                                }
                                if let Some(invalid_len) = err.error_len() {
                                    push_decoded_snippet(
                                        "\u{FFFD}",
                                        MAX_INLINE_LOG_CHARS,
                                        &mut snippet,
                                        &mut snippet_chars,
                                        &mut found_non_ws,
                                    );
                                    consumed += invalid_len;
                                } else {
                                    // Incomplete multi-byte UTF-8 sequence at chunk boundary.
                                    break;
                                }
                            }
                        }
                    }
                    pending.drain(..consumed);
                }
                if !pending.is_empty() && snippet_chars < MAX_INLINE_LOG_CHARS {
                    let tail = String::from_utf8_lossy(&pending);
                    push_decoded_snippet(
                        &tail,
                        MAX_INLINE_LOG_CHARS,
                        &mut snippet,
                        &mut snippet_chars,
                        &mut found_non_ws,
                    );
                }
            }
            let trimmed = snippet.trim();
            let full_detail = if trimmed.is_empty() {
                detail
            } else {
                format!("{detail}; output: {trimmed}")
            };
            pride_core::PrideError::ProcessFailed {
                program,
                detail: full_detail,
            }
        }
        other => other,
    }
}

#[cfg(unix)]
fn current_unix_uid() -> std::io::Result<u32> {
    use std::os::unix::fs::MetadataExt;

    if let Ok(meta) = fs::metadata("/proc/self") {
        return Ok(meta.uid());
    }
    let probe = tempfile::NamedTempFile::new()?;
    Ok(probe.as_file().metadata()?.uid())
}

/// Known immutable or sticky top-level system directories that appear under the unmapped
/// overflow UID (`65534`) inside a rootless Linux user namespace. Any arbitrary subdirectory
/// underneath these paths owned by an unmapped UID is NOT trusted because another host user
/// could control that directory.
#[cfg(unix)]
const ROOTLESS_SYSTEM_ANCESTOR_PATHS: &[&str] = &[
    "/",
    "/tmp",
    "/var",
    "/var/tmp",
    "/var/run",
    "/var/run/user",
    "/home",
    "/run",
    "/run/user",
    "/private",
    "/private/tmp",
    "/private/var",
    "/storage",
    "/storage/home",
];

#[cfg(unix)]
fn is_trusted_ancestor_owner(ancestor: &Path, uid: u32, root_uid: u32, owner_uid: u32) -> bool {
    if uid == 0 || uid == owner_uid {
        return true;
    }
    // In a rootless Linux user namespace, host root and other unmapped host users share the same
    // overflow UID (`root_uid`, typically 65534). Only accept `root_uid` on known top-level
    // system mount prefixes, never on arbitrary user-controlled subdirectories.
    uid == root_uid
        && ancestor
            .to_str()
            .is_some_and(|s| ROOTLESS_SYSTEM_ANCESTOR_PATHS.contains(&s))
}

/// Return `Ok(canonical_parent)` if `parent` and every ancestor directory up to `/` are owned
/// by a trusted owner (`uid == 0`, `owner_uid`, or in a rootless user namespace `root_uid` on
/// known top-level system mount prefixes only) and protect their directory entries against
/// untrusted `rename(2)` / `unlink(2)` (either `(mode & 0o022) == 0` or sticky `(mode & 0o1000) != 0`).
#[cfg(unix)]
fn trusted_unix_staging_parent(
    parent: &Path,
    owner_uid: u32,
) -> std::result::Result<PathBuf, String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let root_uid = fs::symlink_metadata("/").map(|m| m.uid()).unwrap_or(0);
    let cleaned: PathBuf = parent.components().collect();
    let raw_meta = fs::symlink_metadata(&cleaned)
        .map_err(|err| format!("cannot stat staging parent {}: {err}", cleaned.display()))?;
    if raw_meta.file_type().is_symlink() {
        // Permit only top-level system root symlinks (e.g. macOS `/tmp -> /private/tmp`).
        let is_top_level_system_symlink = cleaned.parent() == Some(Path::new("/"))
            && (raw_meta.uid() == 0 || raw_meta.uid() == root_uid);
        if !is_top_level_system_symlink {
            return Err(format!(
                "staging parent {} is a symbolic link",
                cleaned.display()
            ));
        }
    }
    let canon = fs::canonicalize(&cleaned).map_err(|err| {
        format!(
            "cannot canonicalize staging parent {}: {err}",
            cleaned.display()
        )
    })?;
    for ancestor in canon.ancestors() {
        let meta = fs::symlink_metadata(ancestor)
            .map_err(|err| format!("cannot stat ancestor {}: {err}", ancestor.display()))?;
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return Err(format!(
                "ancestor {} is not a real directory",
                ancestor.display()
            ));
        }
        let uid = meta.uid();
        let mode = meta.permissions().mode();
        if !is_trusted_ancestor_owner(ancestor, uid, root_uid, owner_uid) {
            return Err(format!(
                "ancestor {} is owned by untrusted UID {uid} (caller UID {owner_uid})",
                ancestor.display()
            ));
        }
        let entries_protected = (mode & 0o022) == 0 || (mode & 0o1000) != 0;
        if !entries_protected {
            return Err(format!(
                "ancestor {} has unsafe permissions {:o} (group/world-writable without sticky bit)",
                ancestor.display(),
                mode & 0o7777
            ));
        }
    }
    Ok(canon)
}

#[cfg(unix)]
fn stage_and_run_unix_candidates<F>(
    verified_bytes: &[u8],
    exec_name: &std::ffi::OsStr,
    args: &[String],
    explicit_log: Option<&Path>,
    candidate_parents: &[PathBuf],
    mut runner: F,
) -> std::result::Result<(), pride_core::PrideError>
where
    F: FnMut(&Path, &[String], &Path) -> std::result::Result<(), pride_core::PrideError>,
{
    use std::collections::HashSet;
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let owner_uid = current_unix_uid().map_err(|source| pride_core::PrideError::Io {
        action: "determining effective Unix UID for staging validation",
        path: PathBuf::from("/proc/self"),
        source,
    })?;

    let mut seen_parents = HashSet::new();
    let mut last_pre_exec_err: Option<pride_core::PrideError> = None;

    for candidate in candidate_parents {
        let trusted_parent = match trusted_unix_staging_parent(candidate, owner_uid) {
            Ok(canon) => canon,
            Err(reason) => {
                last_pre_exec_err = Some(pride_core::PrideError::Io {
                    action: "rejecting untrusted self-check staging parent",
                    path: candidate.clone(),
                    source: std::io::Error::new(std::io::ErrorKind::PermissionDenied, reason),
                });
                continue;
            }
        };
        if !seen_parents.insert(trusted_parent.clone()) {
            continue;
        }

        let mut builder = tempfile::Builder::new();
        builder
            .prefix(".pride-selfcheck-")
            .permissions(fs::Permissions::from_mode(0o700));
        let exec_dir = match builder.tempdir_in(&trusted_parent) {
            Ok(dir) => dir,
            Err(source)
                if matches!(
                    source.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
                ) =>
            {
                last_pre_exec_err = Some(pride_core::PrideError::Io {
                    action: "creating private 0700 self-check directory",
                    path: trusted_parent,
                    source,
                });
                continue;
            }
            Err(source) => {
                return Err(pride_core::PrideError::Io {
                    action: "creating private 0700 self-check directory",
                    path: trusted_parent,
                    source,
                });
            }
        };
        // Explicitly apply 0700 post-create as well so permissive umask never leaves group/other bits.
        fs::set_permissions(exec_dir.path(), fs::Permissions::from_mode(0o700)).map_err(
            |source| pride_core::PrideError::Io {
                action: "enforcing 0700 permissions on self-check directory",
                path: exec_dir.path().to_path_buf(),
                source,
            },
        )?;
        // Place the staged executable in its own `bin/` subdirectory so its basename can never
        // collide with the private default `self-check.log` file.
        let bin_dir = exec_dir.path().join("bin");
        fs::create_dir(&bin_dir).map_err(|source| pride_core::PrideError::Io {
            action: "creating private 0700 self-check bin directory",
            path: bin_dir.clone(),
            source,
        })?;
        fs::set_permissions(&bin_dir, fs::Permissions::from_mode(0o700)).map_err(|source| {
            pride_core::PrideError::Io {
                action: "enforcing 0700 permissions on self-check bin directory",
                path: bin_dir.clone(),
                source,
            }
        })?;
        let immutable_copy = bin_dir.join(exec_name);
        {
            let mut out = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o500)
                .open(&immutable_copy)
                .map_err(|source| pride_core::PrideError::Io {
                    action: "staging immutable self-check binary",
                    path: immutable_copy.clone(),
                    source,
                })?;
            out.write_all(verified_bytes)
                .map_err(|source| pride_core::PrideError::Io {
                    action: "writing immutable self-check binary",
                    path: immutable_copy.clone(),
                    source,
                })?;
            out.sync_all()
                .map_err(|source| pride_core::PrideError::Io {
                    action: "flushing immutable self-check binary",
                    path: immutable_copy.clone(),
                    source,
                })?;
        }

        // When no explicit --log path was provided, write the log inside our private 0700 staging
        // directory rather than a predictable filename in the bundle directory.
        let private_log_path = exec_dir.path().join("self-check.log");
        let target_log = explicit_log.unwrap_or(private_log_path.as_path());

        // On multi-threaded Linux processes, a concurrent sibling thread's fork/exec can briefly
        // hold an inherited O_CLOEXEC write fd to our just-written executable, causing transient
        // ETXTBSY before the sibling completes execve. Retry ETXTBSY briefly on the same path.
        const ETXTBSY_RETRY_DELAYS_MS: &[u64] = &[5, 10, 20, 40, 80];
        let mut etxtbsy_attempt = 0usize;
        let run_outcome = loop {
            match runner(&immutable_copy, args, target_log) {
                Err(pride_core::PrideError::ProcessStart { ref source, .. })
                    if source.kind() == std::io::ErrorKind::ExecutableFileBusy
                        && etxtbsy_attempt < ETXTBSY_RETRY_DELAYS_MS.len() =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(
                        ETXTBSY_RETRY_DELAYS_MS[etxtbsy_attempt],
                    ));
                    etxtbsy_attempt += 1;
                }
                outcome => break outcome,
            }
        };

        match run_outcome {
            Ok(()) => return Ok(()),
            // Only retry another trusted staging parent when exec itself was rejected with EACCES
            // (e.g. a `noexec` temporary mount). Once a child starts (ProcessFailed) or any other
            // error occurs, preserve its exit status and log immediately.
            Err(pride_core::PrideError::ProcessStart { program, source })
                if source.kind() == std::io::ErrorKind::PermissionDenied =>
            {
                last_pre_exec_err = Some(pride_core::PrideError::ProcessStart { program, source });
            }
            Err(err) if explicit_log.is_none() => {
                return Err(enrich_private_log_error(err, &private_log_path));
            }
            Err(err) => return Err(err),
        }
    }

    Err(
        last_pre_exec_err.unwrap_or_else(|| pride_core::PrideError::Io {
            action: "selecting trusted self-check staging parent",
            path: std::env::temp_dir(),
            source: std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "no trusted executable staging directory available for self-check",
            ),
        }),
    )
}

fn check_available_memory(min_free_ram_mib: u64) -> Result<()> {
    if min_free_ram_mib == 0 {
        return Ok(());
    }
    let sys = System::new_with_specifics(
        RefreshKind::nothing().with_memory(MemoryRefreshKind::everything()),
    );
    let avail_mib = sys.available_memory() / (1024 * 1024);
    if avail_mib < min_free_ram_mib {
        bail!(
            "insufficient available memory: {avail_mib} MiB available, manifest requires at least {min_free_ram_mib} MiB"
        );
    }
    Ok(())
}

/// Verify the package-local `PACKAGE-MANIFEST.txt` covering every deployed file in
/// `canon_bundle_dir` (including nested runtime trees such as `synthseg/` DLLs, `.node` bindings,
/// `.onnx` weights, and app-local VC++ DLLs).
fn verify_package_manifest(
    manifest: &AppManifest,
    canon_bundle_dir: &Path,
    require_package_manifest: bool,
) -> Result<Option<String>> {
    let manifest_path = canon_bundle_dir.join(PACKAGE_MANIFEST_FILENAME);
    let manifest_exists = match fs::symlink_metadata(&manifest_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                bail!(
                    "{PACKAGE_MANIFEST_FILENAME} must be a regular non-symlink file: {}",
                    manifest_path.display()
                );
            }
            true
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => {
            return Err(err).with_context(|| {
                format!("inspecting package manifest {}", manifest_path.display())
            });
        }
    };

    if !manifest_exists {
        if require_package_manifest
            || manifest.webapp.is_some()
            || canon_bundle_dir.join("synthseg").join("app").is_dir()
        {
            bail!(
                "deployed bundle at {} requires {PACKAGE_MANIFEST_FILENAME} for full-tree \
                 runtime integrity verification",
                canon_bundle_dir.display()
            );
        }
        return Ok(None);
    }

    let (_, mut manifest_file) = manifest
        .open_confined_file(canon_bundle_dir, PACKAGE_MANIFEST_FILENAME)
        .context("opening PACKAGE-MANIFEST.txt")?;
    let mut text = String::new();
    manifest_file
        .read_to_string(&mut text)
        .with_context(|| format!("reading {}", manifest_path.display()))?;
    let manifest_sha = sha256_reader(&mut std::io::Cursor::new(text.as_bytes()), &manifest_path)?;

    let mut entries: BTreeMap<String, String> = BTreeMap::new();
    let mut in_table = false;
    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line == "SHA-256  path" {
            in_table = true;
            continue;
        }
        if !in_table || line.trim().is_empty() {
            continue;
        }
        let Some((hash, rel_raw)) = line.split_once("  ") else {
            bail!("malformed entry in {PACKAGE_MANIFEST_FILENAME}: {line}");
        };
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("invalid SHA-256 digest in {PACKAGE_MANIFEST_FILENAME}: {hash}");
        }
        let rel = rel_raw.replace('\\', "/");
        if rel.is_empty()
            || rel.starts_with('/')
            || rel.contains(':')
            || rel
                .split('/')
                .any(|s| s.is_empty() || s == "." || s == "..")
        {
            bail!("unsafe relative path in {PACKAGE_MANIFEST_FILENAME}: {rel_raw}");
        }
        if rel.eq_ignore_ascii_case(PACKAGE_MANIFEST_FILENAME) {
            bail!("{PACKAGE_MANIFEST_FILENAME} must not list itself");
        }
        let key = if cfg!(windows) {
            rel.to_ascii_lowercase()
        } else {
            rel.clone()
        };
        if entries.insert(key, hash.to_ascii_lowercase()).is_some() {
            bail!("duplicate entry in {PACKAGE_MANIFEST_FILENAME}: {rel_raw}");
        }

        let (file_path, mut file) = manifest
            .open_confined_file(canon_bundle_dir, &rel)
            .with_context(|| {
                format!("opening file '{rel}' listed in {PACKAGE_MANIFEST_FILENAME}")
            })?;
        let actual_sha = sha256_reader(&mut file, &file_path)?;
        if !actual_sha.eq_ignore_ascii_case(hash) {
            bail!(
                "SHA-256 mismatch for '{rel}' listed in {PACKAGE_MANIFEST_FILENAME}: \
                 expected {hash}, got {actual_sha}"
            );
        }
    }

    if entries.is_empty() {
        bail!("{PACKAGE_MANIFEST_FILENAME} contains zero file entries");
    }

    let mut actual_files = Vec::new();
    collect_files_no_symlinks(canon_bundle_dir, &mut actual_files)?;
    let mut observed_keys: BTreeSet<String> = BTreeSet::new();
    for path in actual_files {
        let rel_path = path.strip_prefix(canon_bundle_dir).with_context(|| {
            format!(
                "computing relative path for {} under {}",
                path.display(),
                canon_bundle_dir.display()
            )
        })?;
        let rel_str = rel_path
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        if rel_str.eq_ignore_ascii_case(PACKAGE_MANIFEST_FILENAME) {
            continue;
        }
        let key = if cfg!(windows) {
            rel_str.to_ascii_lowercase()
        } else {
            rel_str.clone()
        };
        if !entries.contains_key(&key) {
            bail!(
                "unexpected file '{rel_str}' present in bundle directory but not listed in \
                 {PACKAGE_MANIFEST_FILENAME}"
            );
        }
        observed_keys.insert(key);
    }

    if observed_keys.len() != entries.len() {
        bail!(
            "{PACKAGE_MANIFEST_FILENAME} listed {} file(s), but bundle tree contained {}",
            entries.len(),
            observed_keys.len()
        );
    }
    Ok(Some(manifest_sha))
}

fn elapsed_ms(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn write_new_file_no_overwrite(path: &Path, content: &[u8]) -> Result<()> {
    reject_if_symlink(path)?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating parent directory for {}", path.display()))?;
        }
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|err| {
            if err.kind() == std::io::ErrorKind::AlreadyExists {
                anyhow!(
                    "refusing to overwrite existing output file {}",
                    path.display()
                )
            } else {
                anyhow!("creating output file {}: {err}", path.display())
            }
        })?;
    std::io::Write::write_all(&mut file, content)
        .with_context(|| format!("writing output file {}", path.display()))?;
    Ok(())
}

fn append_log_tail_to_error(err: anyhow::Error, log_path: &Path) -> anyhow::Error {
    if let Ok(text) = fs::read_to_string(log_path) {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            let tail: String = trimmed.chars().take(1024).collect();
            return err.context(format!("self-check output: {tail}"));
        }
    }
    err
}

/// RAII marker file placed inside `<app>-work` while a job is running so `pride-runner gc` never
/// prunes an active workspace.
struct ActiveJobGuard {
    marker_path: PathBuf,
}

impl ActiveJobGuard {
    fn create(work_dir: &Path) -> Result<Self> {
        let marker_path = work_dir.join(ACTIVE_JOB_MARKER_NAME);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&marker_path)
            .with_context(|| format!("creating active-job marker {}", marker_path.display()))?;
        let _ = std::io::Write::write_all(
            &mut file,
            format!("pid={}\n", std::process::id()).as_bytes(),
        );
        Ok(Self { marker_path })
    }
}

impl Drop for ActiveJobGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.marker_path);
    }
}

/// RAII shared OS lock on `<PrideRoot>\.pride-lifecycle.lock` held from before preflight through
/// job completion so `install-bundle.ps1` / `uninstall-bundle.ps1` (which acquire an exclusive
/// lock via `[IO.File]::Open(..., FileShare.None)`) serialize cleanly with running jobs while
/// allowing multiple concurrent jobs to execute in parallel.
struct LifecycleReadGuard {
    _file: Option<File>,
}

impl LifecycleReadGuard {
    fn acquire(bundle_dir: &Path) -> Result<Self> {
        // Resolve the absolute canonical bundle directory FIRST so relative paths like `.`
        // (from `--manifest app.toml` inside the package directory) always place the lifecycle
        // lock in `<PrideRoot>` (the bundle's parent) and NEVER inside the bundle itself.
        let canonical_bundle = AppManifest::validate_bundle_root(bundle_dir)?;
        let Some(pride_root) = canonical_bundle.parent() else {
            return Ok(Self { _file: None });
        };
        let lock_path = pride_root.join(LIFECYCLE_LOCK_NAME);
        reject_if_symlink(&lock_path).with_context(|| {
            format!(
                "refusing symbolic link for PRIDE lifecycle lock {}",
                lock_path.display()
            )
        })?;

        if !lock_path.exists() {
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock_path)
            {
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::PermissionDenied
                            | std::io::ErrorKind::ReadOnlyFilesystem
                    ) =>
                {
                    // Read-only parent directory without a pre-existing lifecycle lock (e.g.
                    // isolated read-only test fixture where no install/uninstall can modify files).
                    return Ok(Self { _file: None });
                }
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!("initializing PRIDE lifecycle lock {}", lock_path.display())
                    });
                }
            }
        }

        let lstat = fs::symlink_metadata(&lock_path)
            .with_context(|| format!("inspecting PRIDE lifecycle lock {}", lock_path.display()))?;
        if lstat.file_type().is_symlink() || !lstat.is_file() {
            bail!(
                "refusing non-regular or symlinked PRIDE lifecycle lock {}",
                lock_path.display()
            );
        }

        let mut opts = OpenOptions::new();
        opts.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // FILE_SHARE_READ (0x1): permits concurrent shared readers (other PRIDE jobs) while
            // conflicting with install/uninstall's exclusive FileShare.None open.
            const FILE_SHARE_READ: u32 = 0x0000_0001;
            opts.share_mode(FILE_SHARE_READ);
        }

        let file = opts.open(&lock_path).map_err(|err| {
            anyhow!(
                "cannot acquire shared PRIDE lifecycle lock {} (an install/uninstall operation may be in progress): {err}",
                lock_path.display()
            )
        })?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let fstat = file.metadata().with_context(|| {
                format!(
                    "verifying opened PRIDE lifecycle lock {}",
                    lock_path.display()
                )
            })?;
            if !fstat.is_file() || fstat.dev() != lstat.dev() || fstat.ino() != lstat.ino() {
                bail!(
                    "refusing PRIDE lifecycle lock replaced during open: {}",
                    lock_path.display()
                );
            }
        }

        file.try_lock_shared().map_err(|err| {
            anyhow!(
                "PRIDE package install/uninstall is currently in progress (shared lock denied on {}): {err}",
                lock_path.display()
            )
        })?;

        Ok(Self { _file: Some(file) })
    }
}

fn classify_failure_code(err: &anyhow::Error) -> &'static str {
    let msg = format!("{err:#}").to_ascii_lowercase();
    for cause in err.chain() {
        if let Some(pe) = cause.downcast_ref::<PrideError>() {
            return match pe {
                PrideError::ProcessTimedOut { .. } => {
                    if msg.contains("importing derived dicom") {
                        "import_timed_out"
                    } else {
                        "process_timed_out"
                    }
                }
                PrideError::ProcessStart { .. } => "process_start_failed",
                PrideError::ProcessFailed { .. } => {
                    if msg.contains("importing derived dicom") {
                        "import_failed"
                    } else {
                        "process_failed"
                    }
                }
                PrideError::DirectoryNotClean { .. } => "workspace_not_clean",
                PrideError::SymlinkRefused { .. } => "symlink_refused",
                PrideError::UnexpectedExportCount { .. }
                | PrideError::UnexpectedExportSet { .. } => "export_dir_mismatch",
                PrideError::ExporterNotFound { .. }
                | PrideError::InvalidExporterOverride { .. } => "exporter_not_found",
                PrideError::PublishValidationFailed { .. } => "publish_validation_failed",
                PrideError::NoDerivedDicoms { .. } => "no_derived_dicoms",
                PrideError::RoleAssignment { .. } => "role_assignment_failed",
                _ => "pride_core_error",
            };
        }
    }
    if msg.contains("exporting source dicom") {
        "export_failed"
    } else if msg.contains("importing derived dicom") {
        "import_failed"
    } else if msg.contains("source integrity preflight") {
        "source_preflight_failed"
    } else if msg.contains("refusing to publish") {
        "empty_or_misaligned_output"
    } else {
        "engine_failed"
    }
}

fn detect_role_override_requested(
    manifest: &AppManifest,
    resolved_options: Option<&BTreeMap<String, String>>,
    raw_options: &[String],
) -> Option<bool> {
    let override_opt = manifest
        .webapp
        .as_ref()
        .and_then(|w| w.role_override_option.as_deref())?;
    if let Some(opts) = resolved_options {
        return Some(opts.get(override_opt).is_some_and(|v| v == "true"));
    }
    let expected_pair = format!("{override_opt}=true");
    Some(raw_options.iter().any(|raw| raw == &expected_pair))
}

#[allow(clippy::too_many_arguments)]
fn write_job_summary(
    work_dir: &Path,
    mode: &str,
    invocation_mode: Option<&str>,
    exporter: Option<(&Path, &str)>,
    manifest: &AppManifest,
    input_series_count: usize,
    package_manifest_sha256: Option<String>,
    stage_timings_ms: BTreeMap<String, u64>,
    resolved_options: Option<&BTreeMap<String, String>>,
    raw_options: &[String],
    role_override_applied: bool,
    published_before_failure: Option<&crate::engines::EngineOutcome>,
    import_status: Option<&str>,
    import_remaining_entries: Option<usize>,
    outcome: &Result<crate::engines::EngineOutcome>,
) {
    let exporter_path = exporter.map(|(p, _)| p.display().to_string());
    let exporter_source = exporter.map(|(_, s)| s);
    let summary = match outcome {
        Ok(ok) => serde_json::json!({
            "schema_version": JOB_SUMMARY_SCHEMA_VERSION,
            "mode": mode,
            "invocation_mode": invocation_mode,
            "exporter_path": exporter_path,
            "exporter_source": exporter_source,
            "import_status": import_status,
            "import_remaining_entries": import_remaining_entries,
            "app_id": manifest.id,
            "app_version": manifest.version,
            "status": "succeeded",
            "failure_code": serde_json::Value::Null,
            "error_message": serde_json::Value::Null,
            "input_series_count": input_series_count,
            "package_manifest_sha256": package_manifest_sha256,
            "stage_timings_ms": stage_timings_ms,
            "published_file_count": ok.published.len(),
            "published_series_uids": ok.published_series_uids,
            "metrics": ok.metrics,
        }),
        Err(err) => {
            let mut failure_metrics = published_before_failure
                .map(|p| p.metrics.clone())
                .unwrap_or_default();
            if let Some(requested) =
                detect_role_override_requested(manifest, resolved_options, raw_options)
            {
                failure_metrics.insert(
                    "role_override_requested".to_string(),
                    serde_json::json!(requested),
                );
                failure_metrics.insert(
                    "role_check_overridden".to_string(),
                    serde_json::json!(role_override_applied),
                );
            }
            if let Some(opts) = resolved_options {
                for (k, v) in opts {
                    failure_metrics.insert(format!("option_{k}"), serde_json::json!(v));
                }
            }
            let published_file_count = published_before_failure
                .map(|p| p.published.len())
                .unwrap_or(0);
            let published_series_uids = published_before_failure
                .map(|p| p.published_series_uids.clone())
                .unwrap_or_default();
            serde_json::json!({
                "schema_version": JOB_SUMMARY_SCHEMA_VERSION,
                "mode": mode,
                "invocation_mode": invocation_mode,
                "exporter_path": exporter_path,
                "exporter_source": exporter_source,
                "import_status": import_status,
                "import_remaining_entries": import_remaining_entries,
                "app_id": manifest.id,
                "app_version": manifest.version,
                "status": "failed",
                "failure_code": classify_failure_code(err),
                "error_message": format!("{err:#}"),
                "input_series_count": input_series_count,
                "package_manifest_sha256": package_manifest_sha256,
                "stage_timings_ms": stage_timings_ms,
                "published_file_count": published_file_count,
                "published_series_uids": published_series_uids,
                "metrics": failure_metrics,
            })
        }
    };
    let summary_path = work_dir.join(JOB_SUMMARY_FILENAME);
    match serde_json::to_string_pretty(&summary) {
        Ok(json) => {
            if let Err(err) = fs::write(&summary_path, format!("{json}\n")) {
                eprintln!(
                    "WARNING: failed to write job summary {}: {err}",
                    summary_path.display()
                );
            }
        }
        Err(err) => {
            eprintln!(
                "WARNING: failed to serialize job summary {}: {err}",
                summary_path.display()
            );
        }
    }
}

#[derive(Debug, Default)]
struct GcReport {
    pruned: Vec<PathBuf>,
    skipped: usize,
}

fn newest_mtime_no_symlinks(dir: &Path) -> Result<Option<SystemTime>> {
    let meta =
        fs::symlink_metadata(dir).with_context(|| format!("inspecting {}", dir.display()))?;
    if meta.file_type().is_symlink() {
        return Ok(None);
    }
    let mut newest = meta.modified().ok();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let entries = fs::read_dir(&cur).with_context(|| format!("reading {}", cur.display()))?;
        for entry in entries {
            let entry = entry.with_context(|| format!("listing {}", cur.display()))?;
            let path = entry.path();
            let emeta = fs::symlink_metadata(&path)
                .with_context(|| format!("inspecting {}", path.display()))?;
            if emeta.file_type().is_symlink() {
                return Ok(None);
            }
            if let Ok(mt) = emeta.modified() {
                newest = Some(match newest {
                    Some(prev) if prev >= mt => prev,
                    _ => mt,
                });
            }
            if emeta.is_dir() {
                stack.push(path);
            }
        }
    }
    Ok(newest)
}

fn run_gc(
    input_root: &Path,
    output_root: Option<&Path>,
    older_than_days: u64,
    dry_run: bool,
) -> Result<GcReport> {
    if older_than_days == 0 {
        bail!("--older-than-days must be at least 1 to protect active jobs");
    }
    let cutoff = SystemTime::now()
        .checked_sub(Duration::from_secs(older_than_days.saturating_mul(86_400)))
        .ok_or_else(|| anyhow::anyhow!("invalid --older-than-days value: {older_than_days}"))?;
    run_gc_with_cutoff(input_root, output_root, cutoff, dry_run)
}

fn has_legacy_workspace_marker(guid_path: &Path) -> bool {
    let marker = guid_path.join(LEGACY_WORKSPACE_MARKER_NAME);
    fs::symlink_metadata(&marker)
        .map(|m| !m.file_type().is_symlink() && m.is_file())
        .unwrap_or(false)
}

fn run_gc_with_cutoff(
    input_root: &Path,
    output_root: Option<&Path>,
    cutoff: SystemTime,
    dry_run: bool,
) -> Result<GcReport> {
    let root_meta = fs::symlink_metadata(input_root)
        .with_context(|| format!("inspecting input root {}", input_root.display()))?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        bail!(
            "refusing GC on non-directory or symlinked input root: {}",
            input_root.display()
        );
    }

    let mut report = GcReport::default();
    let mut active_legacy_guids = std::collections::BTreeSet::new();
    let mut owned_legacy_guids = std::collections::BTreeSet::new();
    for guid_entry in fs::read_dir(input_root)
        .with_context(|| format!("reading input root {}", input_root.display()))?
    {
        let guid_entry = guid_entry?;
        let guid_path = guid_entry.path();
        let guid_meta = fs::symlink_metadata(&guid_path)?;
        let entry_name = guid_entry.file_name();
        let entry_name_str = entry_name.to_str();
        if guid_meta.file_type().is_symlink() {
            report.skipped += 1;
            continue;
        }
        if guid_meta.is_file() {
            // Prune aged legacy R12.2.0 per-launch trampoline logs (`pride-launch-legacy-*.log`).
            if entry_name_str
                .is_some_and(|n| n.starts_with(LEGACY_LAUNCH_LOG_PREFIX) && n.ends_with(".log"))
            {
                match guid_meta.modified() {
                    Ok(mt) if mt < cutoff => {
                        if dry_run {
                            println!("DRY-RUN prune: {}", guid_path.display());
                        } else {
                            fs::remove_file(&guid_path)
                                .with_context(|| format!("pruning {}", guid_path.display()))?;
                        }
                        report.pruned.push(guid_path);
                    }
                    _ => {
                        report.skipped += 1;
                    }
                }
            } else {
                report.skipped += 1;
            }
            continue;
        }
        if !guid_meta.is_dir() {
            report.skipped += 1;
            continue;
        }
        // Only treat a workspace as runner-owned synthetic legacy when BOTH its name matches the
        // exact `legacy-<32 lowercase hex>` format AND the runner's `.pride-legacy-workspace`
        // ownership marker is present (never deleting modern jobs whose GUID happens to start with
        // `legacy-`).
        let is_owned_legacy = entry_name_str.is_some_and(is_synthetic_legacy_guid)
            && has_legacy_workspace_marker(&guid_path);
        if is_owned_legacy {
            if let Some(name) = entry_name_str {
                owned_legacy_guids.insert(name.to_string());
            }
        }
        // Scan children inside `<input_root>/<guid>` and skip the entire GUID if ANY work dir
        // holds an active-job marker.
        let mut candidates = Vec::new();
        let mut guid_has_active = false;
        for child in fs::read_dir(&guid_path)? {
            let child = child?;
            let child_path = child.path();
            let child_meta = fs::symlink_metadata(&child_path)?;
            if child_meta.file_type().is_symlink() || !child_meta.is_dir() {
                continue;
            }
            let name = child.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if name_str.ends_with("-work") {
                if child_path.join(ACTIVE_JOB_MARKER_NAME).exists() {
                    guid_has_active = true;
                    break;
                }
                candidates.push(child_path);
            } else if name_str.starts_with("DICOM_") {
                candidates.push(child_path);
            }
        }
        if guid_has_active {
            if is_owned_legacy {
                if let Some(name) = entry_name_str {
                    active_legacy_guids.insert(name.to_string());
                }
            }
            report.skipped += 1;
            continue;
        }
        // Runner-owned synthetic legacy containers have no PRIDE framework owner, so prune the
        // whole container once aged (provided it contains no symlinks and no active-job marker).
        if is_owned_legacy {
            match newest_mtime_no_symlinks(&guid_path)? {
                Some(newest) if newest < cutoff => {
                    if dry_run {
                        println!("DRY-RUN prune: {}", guid_path.display());
                    } else {
                        fs::remove_dir_all(&guid_path)
                            .with_context(|| format!("pruning {}", guid_path.display()))?;
                    }
                    report.pruned.push(guid_path);
                }
                _ => {
                    report.skipped += 1;
                }
            }
            continue;
        }
        for cand in candidates {
            match newest_mtime_no_symlinks(&cand)? {
                Some(newest) if newest < cutoff => {
                    if dry_run {
                        println!("DRY-RUN prune: {}", cand.display());
                    } else {
                        fs::remove_dir_all(&cand)
                            .with_context(|| format!("pruning {}", cand.display()))?;
                    }
                    report.pruned.push(cand);
                }
                _ => {
                    report.skipped += 1;
                }
            }
        }
    }

    if let Some(out_root) = output_root {
        let out_meta = fs::symlink_metadata(out_root)
            .with_context(|| format!("inspecting output root {}", out_root.display()))?;
        if out_meta.file_type().is_symlink() || !out_meta.is_dir() {
            bail!(
                "refusing GC on non-directory or symlinked output root: {}",
                out_root.display()
            );
        }
        for out_entry in fs::read_dir(out_root)
            .with_context(|| format!("reading output root {}", out_root.display()))?
        {
            let out_entry = out_entry?;
            let out_path = out_entry.path();
            let entry_meta = fs::symlink_metadata(&out_path)?;
            if entry_meta.file_type().is_symlink() || !entry_meta.is_dir() {
                report.skipped += 1;
                continue;
            }
            let name = out_entry.file_name();
            let Some(name_str) = name.to_str() else {
                report.skipped += 1;
                continue;
            };
            // Only prune output directories proven to belong to a runner-owned legacy workspace
            // (exact synthetic GUID format + matching `.pride-legacy-workspace` marker seen in
            // `input_root`), never touching modern jobs whose GUID happens to start with `legacy-`.
            if !is_synthetic_legacy_guid(name_str)
                || !owned_legacy_guids.contains(name_str)
                || active_legacy_guids.contains(name_str)
            {
                report.skipped += 1;
                continue;
            }
            match newest_mtime_no_symlinks(&out_path)? {
                Some(newest) if newest < cutoff => {
                    if dry_run {
                        println!("DRY-RUN prune: {}", out_path.display());
                    } else {
                        fs::remove_dir_all(&out_path)
                            .with_context(|| format!("pruning {}", out_path.display()))?;
                    }
                    report.pruned.push(out_path);
                }
                _ => {
                    report.skipped += 1;
                }
            }
        }
    }
    Ok(report)
}

fn collect_files_no_symlinks(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in fs::read_dir(&current)
            .with_context(|| format!("reading directory {}", current.display()))?
            .collect::<std::io::Result<Vec<_>>>()
            .with_context(|| format!("listing directory {}", current.display()))?
        {
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)
                .with_context(|| format!("inspecting {}", path.display()))?;
            if meta.file_type().is_symlink() {
                bail!(
                    "refusing symbolic link in bundle directory: {}",
                    path.display()
                );
            }
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                out.push(path);
            }
        }
    }
    out.sort();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn self_check_rejects_symlinked_bundle_root_even_without_assets() {
        let temp = tempfile::tempdir().unwrap();
        let real_dir = temp.path().join("real_bundle");
        fs::create_dir_all(&real_dir).unwrap();
        let link_dir = temp.path().join("link_bundle");
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();

        let manifest = AppManifest::load(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../apps/probe/app.toml"
        )))
        .unwrap();
        assert!(run_self_check(&manifest, &real_dir, None, false, false).is_ok());
        assert!(run_self_check(&manifest, &real_dir, None, false, true).is_err());
        assert!(run_self_check(&manifest, &link_dir, None, false, false).is_err());
        // Trailing separator must NOT bypass symlink detection on Unix.
        let link_with_slash = PathBuf::from(format!("{}/", link_dir.display()));
        assert!(run_self_check(&manifest, &link_with_slash, None, false, false).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn self_check_executes_verified_binary_and_script_from_immutable_copy() {
        let temp = tempfile::tempdir().unwrap();
        let bundle = temp.path().join("bundle");
        fs::create_dir_all(&bundle).unwrap();
        let bin_copy = bundle.join("true_bin");
        fs::copy("/bin/true", &bin_copy).unwrap();
        let sha_bin = pride_core::manifest::sha256_file(&bin_copy).unwrap();
        let manifest_path = bundle.join("app.toml");
        fs::write(
            &manifest_path,
            format!(
                "id = \"test\"\n\
                 version = \"0.1.0\"\n\
                 runtime_tier = \"native-cli\"\n\
                 [pride]\n\
                 package_name = \"Test\"\n\
                 install_dir = \"inlineTest\"\n\
                 entrypoint = \"pride-launch.pl\"\n\
                 work_dir_name = \"test-work\"\n\
                 [inputs]\n\
                 min_series = 1\n\
                 max_series = 1\n\
                 [self_check]\n\
                 command = \"true_bin\"\n\
                 command_sha256 = \"{sha_bin}\"\n\
                 min_free_ram_mib = 1\n\
                 [packaging]\n"
            ),
        )
        .unwrap();
        let manifest = AppManifest::load(&manifest_path).unwrap();
        let log_path = temp.path().join("sc_bin.log");
        run_self_check(&manifest, &bundle, Some(&log_path), false, false).unwrap();

        // Executable #!/bin/sh scripts must also succeed through the immutable 0700 staging path.
        let script_path = bundle.join("check.sh");
        fs::write(
            &script_path,
            "#!/bin/sh\necho ok\nstat -c '%a' \"$(dirname \"$0\")\"\n",
        )
        .unwrap();
        let sha_script = pride_core::manifest::sha256_file(&script_path).unwrap();
        fs::write(
            &manifest_path,
            format!(
                "id = \"test\"\n\
                 version = \"0.1.0\"\n\
                 runtime_tier = \"native-cli\"\n\
                 [pride]\n\
                 package_name = \"Test\"\n\
                 install_dir = \"inlineTest\"\n\
                 entrypoint = \"pride-launch.pl\"\n\
                 work_dir_name = \"test-work\"\n\
                 [inputs]\n\
                 min_series = 1\n\
                 max_series = 1\n\
                 [self_check]\n\
                 command = \"check.sh\"\n\
                 command_sha256 = \"{sha_script}\"\n\
                 min_free_ram_mib = 1\n\
                 [packaging]\n"
            ),
        )
        .unwrap();
        let script_manifest = AppManifest::load(&manifest_path).unwrap();
        let script_log = temp.path().join("sc_script.log");
        run_self_check(&script_manifest, &bundle, Some(&script_log), false, false).unwrap();
        let log_body = fs::read_to_string(&script_log).unwrap();
        assert!(log_body.contains("ok"));
        assert!(log_body.contains("700"));
    }

    #[cfg(unix)]
    #[test]
    fn unix_staging_rejects_non_sticky_group_or_world_writable_parents_and_symlinks() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let owner_uid = current_unix_uid().unwrap();

        let private_dir = temp.path().join("private");
        fs::create_dir(&private_dir).unwrap();
        fs::set_permissions(&private_dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(trusted_unix_staging_parent(&private_dir, owner_uid).is_ok());

        let group_writable = temp.path().join("group_writable");
        fs::create_dir(&group_writable).unwrap();
        fs::set_permissions(&group_writable, fs::Permissions::from_mode(0o775)).unwrap();
        assert!(trusted_unix_staging_parent(&group_writable, owner_uid).is_err());

        let world_writable = temp.path().join("world_writable");
        fs::create_dir(&world_writable).unwrap();
        fs::set_permissions(&world_writable, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(trusted_unix_staging_parent(&world_writable, owner_uid).is_err());

        // Child under an untrusted non-sticky parent must also be rejected even if child is 0700.
        let nested_private = world_writable.join("nested");
        fs::create_dir(&nested_private).unwrap();
        fs::set_permissions(&nested_private, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(trusted_unix_staging_parent(&nested_private, owner_uid).is_err());

        // Sticky world-writable directory (like /tmp) is protected by S_ISVTX.
        let sticky_dir = temp.path().join("sticky");
        fs::create_dir(&sticky_dir).unwrap();
        fs::set_permissions(&sticky_dir, fs::Permissions::from_mode(0o1777)).unwrap();
        assert!(trusted_unix_staging_parent(&sticky_dir, owner_uid).is_ok());

        // Any non-top-level symlink is rejected regardless of whether the test runs as UID 0.
        let link_dir = temp.path().join("link_private");
        std::os::unix::fs::symlink(&private_dir, &link_dir).unwrap();
        assert!(trusted_unix_staging_parent(&link_dir, owner_uid).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn self_check_default_log_never_follows_or_truncates_bundle_symlink() {
        let temp = tempfile::tempdir().unwrap();
        let bundle = temp.path().join("bundle");
        fs::create_dir_all(&bundle).unwrap();
        let bin_copy = bundle.join("true_bin");
        fs::copy("/bin/true", &bin_copy).unwrap();
        let sha_bin = pride_core::manifest::sha256_file(&bin_copy).unwrap();

        let victim = temp.path().join("victim.txt");
        fs::write(&victim, "do-not-truncate").unwrap();
        std::os::unix::fs::symlink(&victim, bundle.join("self-check.log")).unwrap();

        let manifest_path = bundle.join("app.toml");
        fs::write(
            &manifest_path,
            format!(
                "id = \"test\"\n\
                 version = \"0.1.0\"\n\
                 runtime_tier = \"native-cli\"\n\
                 [pride]\n\
                 package_name = \"Test\"\n\
                 install_dir = \"inlineTest\"\n\
                 entrypoint = \"pride-launch.pl\"\n\
                 work_dir_name = \"test-work\"\n\
                 [inputs]\n\
                 min_series = 1\n\
                 max_series = 1\n\
                 [self_check]\n\
                 command = \"true_bin\"\n\
                 command_sha256 = \"{sha_bin}\"\n\
                 min_free_ram_mib = 1\n\
                 [packaging]\n"
            ),
        )
        .unwrap();
        let manifest = AppManifest::load(&manifest_path).unwrap();
        run_self_check(&manifest, &bundle, None, false, false).unwrap();
        assert_eq!(fs::read_to_string(&victim).unwrap(), "do-not-truncate");
    }

    #[cfg(unix)]
    #[test]
    fn unix_staging_fallback_preserves_child_exit_failure_and_log_without_retrying() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let noexec_sim = temp.path().join("noexec_sim");
        let fallback_fail = temp.path().join("fallback_fail");
        let fallback_never = temp.path().join("fallback_never");
        for dir in [&noexec_sim, &fallback_fail, &fallback_never] {
            fs::create_dir(dir).unwrap();
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let log_path = temp.path().join("self-check.log");
        let mut attempts = 0usize;

        let err = stage_and_run_unix_candidates(
            b"#!/bin/sh\nexit 17\n",
            std::ffi::OsStr::new("check.sh"),
            &[],
            Some(&log_path),
            &[noexec_sim, fallback_fail, fallback_never],
            |exec_path, _args, log_file| {
                attempts += 1;
                if attempts == 1 {
                    return Err(pride_core::PrideError::ProcessStart {
                        program: exec_path.display().to_string(),
                        source: std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "simulated noexec mount",
                        ),
                    });
                }
                if attempts == 2 {
                    fs::write(log_file, "first child failed with code 17\n").unwrap();
                    return Err(pride_core::PrideError::ProcessFailed {
                        program: exec_path.display().to_string(),
                        detail: "exited with exit status: 17".to_string(),
                    });
                }
                fs::write(log_file, "should never overwrite\n").unwrap();
                Ok(())
            },
        )
        .unwrap_err();

        assert_eq!(attempts, 2);
        assert!(matches!(err, pride_core::PrideError::ProcessFailed { .. }));
        assert_eq!(
            fs::read_to_string(&log_path).unwrap(),
            "first child failed with code 17\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rootless_overflow_uid_is_trusted_only_for_system_prefixes_and_basename_never_collides() {
        // Overflow UID 65534 is accepted on `/` and `/tmp` when `/` reports 65534,
        // but MUST be rejected on arbitrary subdirectories like `/tmp/other_host_user`.
        assert!(is_trusted_ancestor_owner(
            Path::new("/"),
            65534,
            65534,
            1000
        ));
        assert!(is_trusted_ancestor_owner(
            Path::new("/tmp"),
            65534,
            65534,
            1000
        ));
        assert!(is_trusted_ancestor_owner(
            Path::new("/run/user"),
            65534,
            65534,
            1000
        ));
        assert!(is_trusted_ancestor_owner(
            Path::new("/run/user/1000"),
            1000,
            65534,
            1000
        ));
        assert!(!is_trusted_ancestor_owner(
            Path::new("/run/user/1001"),
            65534,
            65534,
            1000
        ));
        assert!(!is_trusted_ancestor_owner(
            Path::new("/tmp/other_host_user"),
            65534,
            65534,
            1000
        ));
        assert!(is_trusted_ancestor_owner(
            Path::new("/tmp/my_dir"),
            1000,
            65534,
            1000
        ));

        // An executable named `self-check.log` must never collide with the default private log.
        let temp = tempfile::tempdir().unwrap();
        let bundle = temp.path().join("bundle");
        fs::create_dir_all(bundle.join("bin")).unwrap();
        let bin_path = bundle.join("bin/self-check.log");
        fs::copy("/bin/true", &bin_path).unwrap();
        let sha = pride_core::manifest::sha256_file(&bin_path).unwrap();
        let manifest_path = bundle.join("app.toml");
        fs::write(
            &manifest_path,
            format!(
                "id = \"test\"\n\
                 version = \"0.1.0\"\n\
                 runtime_tier = \"native-cli\"\n\
                 [pride]\n\
                 package_name = \"Test\"\n\
                 install_dir = \"inlineTest\"\n\
                 entrypoint = \"pride-launch.pl\"\n\
                 work_dir_name = \"test-work\"\n\
                 [inputs]\n\
                 min_series = 1\n\
                 max_series = 1\n\
                 [self_check]\n\
                 command = \"bin/self-check.log\"\n\
                 command_sha256 = \"{sha}\"\n\
                 min_free_ram_mib = 1\n\
                 [packaging]\n"
            ),
        )
        .unwrap();
        let manifest = AppManifest::load(&manifest_path).unwrap();
        run_self_check(&manifest, &bundle, None, false, false).unwrap();
    }

    #[test]
    fn enrich_private_log_error_skips_split_unicode_whitespace_and_invalid_utf8() {
        let log_temp = tempfile::tempdir().unwrap();

        // 1 ASCII space + 2,600 two-byte NBSPs (5,201 bytes total): splits a 2-byte UTF-8 NBSP
        // right across the 4,096-byte read boundary (byte 4095 = 0xC2, byte 4096 = 0xA0).
        let split_nbsp_log = log_temp.path().join("split_nbsp.log");
        let mut padded_2 = vec![b' '];
        padded_2.extend_from_slice("\u{00A0}".repeat(2600).as_bytes());
        padded_2.extend_from_slice(b"fatal error \xFF\xFE occurred\n");
        fs::write(&split_nbsp_log, padded_2).unwrap();
        let enriched = enrich_private_log_error(
            pride_core::PrideError::ProcessFailed {
                program: "check".to_string(),
                detail: "exited with 1".to_string(),
            },
            &split_nbsp_log,
        );
        let msg = enriched.to_string();
        assert!(
            msg.ends_with("; output: fatal error \u{FFFD}\u{FFFD} occurred"),
            "unexpected 2-byte NBSP enriched error: {msg:?}"
        );
        assert!(!msg.contains('\u{00A0}'));

        // 2 ASCII spaces + 1,400 three-byte EM SPACEs (4,202 bytes): splits a 3-byte UTF-8
        // whitespace character across the 4,096-byte read boundary as well.
        let split_em_log = log_temp.path().join("split_em.log");
        let mut padded_3 = vec![b' ', b' '];
        padded_3.extend_from_slice("\u{2003}".repeat(1400).as_bytes());
        padded_3.extend_from_slice(b"split-3byte-ok\n");
        fs::write(&split_em_log, padded_3).unwrap();
        let enriched_3 = enrich_private_log_error(
            pride_core::PrideError::ProcessFailed {
                program: "check".to_string(),
                detail: "exited with 2".to_string(),
            },
            &split_em_log,
        );
        let msg_3 = enriched_3.to_string();
        assert!(
            msg_3.ends_with("; output: split-3byte-ok"),
            "unexpected 3-byte EM SPACE enriched error: {msg_3:?}"
        );
        assert!(!msg_3.contains('\u{FFFD}'));
        assert!(!msg_3.contains('\u{2003}'));
    }

    #[test]
    fn self_check_verifies_package_manifest_and_onnx_preflight() {
        let temp = tempfile::tempdir().unwrap();
        let bundle = temp.path().join("bundle");
        fs::create_dir_all(bundle.join("models")).unwrap();

        let model_bytes = pride_qiba::onnx::build_synthetic_test_onnx_model();
        let model_path = bundle.join("models").join("test.onnx");
        fs::write(&model_path, &model_bytes).unwrap();
        let model_sha = pride_core::manifest::sha256_file(&model_path).unwrap();

        let manifest_path = bundle.join("app.toml");
        fs::write(
            &manifest_path,
            format!(
                "id = \"qiba-msk\"\n\
                 version = \"0.1.0\"\n\
                 runtime_tier = \"portable-onnx\"\n\
                 [pride]\n\
                 package_name = \"Test QIBA\"\n\
                 install_dir = \"inlineTestQiba\"\n\
                 entrypoint = \"pride-launch.pl\"\n\
                 work_dir_name = \"qiba-work\"\n\
                 [inputs]\n\
                 min_series = 1\n\
                 max_series = 2\n\
                 [self_check]\n\
                 min_free_ram_mib = 1\n\
                 [packaging]\n\
                 [[assets]]\n\
                 id = \"dosma-goyal-sagittal-onnx\"\n\
                 relative_path = \"models/test.onnx\"\n\
                 file_sha256 = \"{model_sha}\"\n"
            ),
        )
        .unwrap();
        let app_sha = pride_core::manifest::sha256_file(&manifest_path).unwrap();

        let pkg_manifest = bundle.join(PACKAGE_MANIFEST_FILENAME);
        fs::write(
            &pkg_manifest,
            format!(
                "Package: Test QIBA\n\nSHA-256  path\n{app_sha}  app.toml\n{model_sha}  models/test.onnx\n"
            ),
        )
        .unwrap();

        let manifest = AppManifest::load(&manifest_path).unwrap();
        // Valid PACKAGE-MANIFEST.txt + valid ONNX model passes self-check.
        run_self_check(&manifest, &bundle, None, true, true).unwrap();

        // Extra unlisted file in bundle must fail closed.
        let extra = bundle.join("unlisted.dll");
        fs::write(&extra, b"extra").unwrap();
        assert!(run_self_check(&manifest, &bundle, None, true, true).is_err());
        fs::remove_file(&extra).unwrap();

        // Tampered file listed in PACKAGE-MANIFEST.txt must fail closed.
        fs::write(&model_path, b"corrupted-onnx").unwrap();
        assert!(run_self_check(&manifest, &bundle, None, true, true).is_err());
        fs::write(&model_path, &model_bytes).unwrap();

        // Missing PACKAGE-MANIFEST.txt fails when required (deployed Run/SelfCheck default),
        // and STILL fails even with allow_missing when synthseg/app/ is present.
        fs::remove_file(&pkg_manifest).unwrap();
        assert!(run_self_check(&manifest, &bundle, None, true, true).is_err());
        fs::create_dir_all(bundle.join("synthseg").join("app")).unwrap();
        assert!(run_self_check(&manifest, &bundle, None, true, false).is_err());
    }

    #[test]
    fn replay_subset_materialization_isolates_only_selected_series() {
        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("in");
        let work = temp.path().join("work");
        fs::create_dir_all(&input).unwrap();
        fs::create_dir_all(&work).unwrap();

        let s1_path = input.join("s1.dcm");
        let s2_path = input.join("s2.dcm");
        fs::write(&s1_path, b"dummy-s1").unwrap();
        fs::write(&s2_path, b"dummy-s2").unwrap();

        let make_frame = |path: PathBuf, uid: &str| pride_dicom::catalog::FrameRecord {
            path,
            frame_index: 0,
            storage_kind: pride_dicom::catalog::MrStorageKind::ClassicMr,
            sop_class_uid: pride_dicom::CLASSIC_MR_IMAGE_STORAGE.to_string(),
            sop_instance_uid: format!("{uid}.1"),
            study_instance_uid: "2.25.1".to_string(),
            series_instance_uid: uid.to_string(),
            frame_of_reference_uid: Some("2.25.9".to_string()),
            series_number: Some(1),
            series_description: None,
            protocol_name: None,
            image_type: None,
            image_laterality: None,
            series_laterality: None,
            rows: Some(2),
            columns: Some(2),
            position_lps: Some([0.0, 0.0, 0.0]),
            orientation_lps: Some([1.0, 0.0, 0.0, 0.0, 1.0, 0.0]),
            pixel_spacing_mm: Some([1.0, 1.0]),
            slice_thickness_mm: Some(1.0),
            echo_time_ms: Some(5.0),
            echo_number: Some(1),
            repetition_time_ms: None,
            flip_angle_deg: None,
            trigger_time_ms: None,
            inversion_time_ms: None,
            temporal_position: None,
            acquisition_number: None,
            in_stack_position_number: None,
            diffusion_b_value: None,
            diffusion_gradient_orientation: None,
            intensity_scaling: pride_dicom::philips::PhilipsIntensityScaling {
                rescale_slope: 1.0,
                rescale_intercept: 0.0,
                scale_slope: None,
                scale_intercept: None,
            },
        };

        let mut catalog = DicomCatalog {
            root: input.clone(),
            skipped_non_mr_files: 0,
            unreadable_files: Vec::new(),
            malformed_mr_files: Vec::new(),
            series: BTreeMap::new(),
        };
        catalog.series.insert(
            "2.25.100".to_string(),
            vec![make_frame(s1_path, "2.25.100")],
        );
        catalog.series.insert(
            "2.25.200".to_string(),
            vec![make_frame(s2_path, "2.25.200")],
        );

        // Selecting all series reuses input_dir directly.
        let inv_all = JobInvocation::parse("replay_job", "2.25.100,2.25.200", &[]).unwrap();
        let all_dir =
            materialize_replay_input_if_subset(&input, &work, &catalog, &inv_all).unwrap();
        assert_eq!(all_dir, input);

        // Selecting a strict subset materializes ONLY the chosen series files into work/replay-input.
        let inv_sub = JobInvocation::parse("replay_job", "2.25.100", &[]).unwrap();
        let sub_dir =
            materialize_replay_input_if_subset(&input, &work, &catalog, &inv_sub).unwrap();
        assert_eq!(sub_dir, work.join("replay-input"));
        let copied: Vec<PathBuf> = fs::read_dir(&sub_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(copied.len(), 1);
        assert_eq!(fs::read(&copied[0]).unwrap(), b"dummy-s1");

        // Any malformed or unreadable file in the source directory MUST fail closed before subset
        // materialization so an incomplete selected series can never silently pass as truncated.
        let mut malformed_catalog = catalog.clone();
        malformed_catalog.malformed_mr_files.push((
            input.join("corrupt.dcm"),
            "truncated pixel data".to_string(),
        ));
        assert!(
            materialize_replay_input_if_subset(&input, &work, &malformed_catalog, &inv_sub)
                .is_err()
        );
    }

    #[test]
    fn lifecycle_read_guard_allows_concurrent_jobs_and_blocks_exclusive_lifecycle_lock() {
        let temp = tempfile::tempdir().unwrap();
        let pride_root = temp.path();
        let bundle_dir = pride_root.join("inlineNeurodeskProbe");
        fs::create_dir_all(&bundle_dir).unwrap();
        let lock_path = pride_root.join(LIFECYCLE_LOCK_NAME);

        // Mirrors install-bundle.ps1 / uninstall-bundle.ps1 opening with FileShare.None (Windows)
        // and exclusive flock (Unix).
        let try_acquire_exclusive = || -> Option<File> {
            let mut opts = OpenOptions::new();
            opts.read(true).write(true);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                opts.share_mode(0);
            }
            let f = opts.open(&lock_path).ok()?;
            f.try_lock().ok()?;
            Some(f)
        };

        // Two concurrent PRIDE jobs can hold shared lifecycle locks simultaneously, including when
        // given a trailing-dot path form (`<bundle>/.`) so the lock is always placed in
        // `<PrideRoot>` and never inside the bundle directory itself.
        let g1 = LifecycleReadGuard::acquire(&bundle_dir.join(".")).unwrap();
        let g2 = LifecycleReadGuard::acquire(&bundle_dir).unwrap();
        assert!(
            !bundle_dir.join(LIFECYCLE_LOCK_NAME).exists(),
            "lifecycle lock must live in PRIDE root, never inside the bundle directory"
        );
        assert!(lock_path.is_file());

        // While any job holds the shared guard, an exclusive install/uninstall lock must fail.
        assert!(
            try_acquire_exclusive().is_none(),
            "exclusive lifecycle lock must be blocked while a job holds LifecycleReadGuard"
        );
        drop(g1);
        assert!(
            try_acquire_exclusive().is_none(),
            "exclusive lifecycle lock must remain blocked while second job holds LifecycleReadGuard"
        );
        drop(g2);

        // Once all jobs release, exclusive lifecycle lock succeeds and blocks new job launches.
        let excl_guard = try_acquire_exclusive()
            .expect("exclusive lifecycle lock must succeed after all shared guards drop");
        let blocked = LifecycleReadGuard::acquire(&bundle_dir);
        assert!(
            blocked.is_err(),
            "new job launch must fail before preflight while exclusive lifecycle lock is held"
        );
        drop(excl_guard);

        // Once exclusive lock is released, job launches succeed again.
        let _g3 = LifecycleReadGuard::acquire(&bundle_dir).unwrap();
    }

    #[test]
    fn commission_analyzes_probe_json_and_live_dicom_dir_identically() {
        use dicom::core::{DataElement, PrimitiveValue, VR};
        use dicom::dictionary_std::{tags, uids};
        use dicom::object::{FileMetaTableBuilder, InMemDicomObject};
        use pride_dicom::CLASSIC_MR_IMAGE_STORAGE;

        let temp = tempfile::tempdir().unwrap();
        let dcm_dir = temp.path().join("DICOM_COMM");
        fs::create_dir_all(&dcm_dir).unwrap();
        for (idx, z) in [0.0_f64, 2.0].iter().enumerate() {
            let sop = format!("2.25.8801.{}", idx + 1);
            let mut obj = InMemDicomObject::new_empty();
            for (tag, vr, val) in [
                (tags::SOP_CLASS_UID, VR::UI, CLASSIC_MR_IMAGE_STORAGE),
                (tags::SOP_INSTANCE_UID, VR::UI, sop.as_str()),
                (tags::STUDY_INSTANCE_UID, VR::UI, "2.25.8800"),
                (tags::SERIES_INSTANCE_UID, VR::UI, "2.25.8801"),
                (tags::FRAME_OF_REFERENCE_UID, VR::UI, "2.25.8802"),
                (tags::MODALITY, VR::CS, "MR"),
                (tags::PATIENT_ID, VR::LO, "COMM_01"),
                (tags::PATIENT_NAME, VR::PN, "COMM^TEST"),
                (tags::SERIES_DESCRIPTION, VR::LO, "3D_T1_TFE"),
                (tags::IMAGE_TYPE, VR::CS, "ORIGINAL\\PRIMARY\\M_FFE"),
                (tags::SCANNING_SEQUENCE, VR::CS, "GR"),
                (tags::SEQUENCE_VARIANT, VR::CS, "SP"),
                (tags::SCAN_OPTIONS, VR::CS, ""),
                (tags::MR_ACQUISITION_TYPE, VR::CS, "3D"),
                (tags::REPETITION_TIME, VR::DS, "8.0"),
                (tags::ECHO_TIME, VR::DS, "3.5"),
                (tags::ECHO_TRAIN_LENGTH, VR::IS, "1"),
                (tags::IMAGE_ORIENTATION_PATIENT, VR::DS, "1\\0\\0\\0\\1\\0"),
                (tags::PIXEL_SPACING, VR::DS, "1.0\\1.0"),
                (tags::SLICE_THICKNESS, VR::DS, "2.0"),
                (tags::PHOTOMETRIC_INTERPRETATION, VR::CS, "MONOCHROME2"),
                (tags::RESCALE_SLOPE, VR::DS, "1"),
                (tags::RESCALE_INTERCEPT, VR::DS, "0"),
                (tags::RESCALE_TYPE, VR::LO, "US"),
            ] {
                obj.put_element(DataElement::new(tag, vr, PrimitiveValue::from(val)));
            }
            obj.put_element(DataElement::new(
                tags::IMAGE_POSITION_PATIENT,
                VR::DS,
                PrimitiveValue::from(format!("0\\0\\{z}")),
            ));
            for (tag, val) in [
                (tags::ROWS, 4_u16),
                (tags::COLUMNS, 4_u16),
                (tags::SAMPLES_PER_PIXEL, 1_u16),
                (tags::BITS_ALLOCATED, 16_u16),
                (tags::BITS_STORED, 16_u16),
                (tags::HIGH_BIT, 15_u16),
                (tags::PIXEL_REPRESENTATION, 0_u16),
            ] {
                obj.put_element(DataElement::new(tag, VR::US, PrimitiveValue::from(val)));
            }
            obj.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(vec![400_u16; 16].into()),
            ));
            obj.with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(CLASSIC_MR_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid(&sop),
            )
            .unwrap()
            .write_to_file(dcm_dir.join(format!("IM_{:04}.dcm", idx + 1)))
            .unwrap();
        }

        let (_, probe_report) = probe_directory(&dcm_dir, false).unwrap();
        let probe_json = temp.path().join("dicom-probe.json");
        fs::write(
            &probe_json,
            serde_json::to_string_pretty(&probe_report).unwrap(),
        )
        .unwrap();

        let from_dir = analyze_probe_report(&probe_report);
        let reparsed: ProbeReport =
            serde_json::from_str(&fs::read_to_string(&probe_json).unwrap()).unwrap();
        let from_json = analyze_probe_report(&reparsed);
        assert_eq!(from_dir, from_json);
        assert_eq!(from_json.schema_version, 1);
        assert!(from_json.shared_frame_of_reference);
        assert_eq!(from_json.recommended_qiba_registration, "for-identity");
        let summary = render_commissioning_summary(&from_json);
        assert!(summary.contains("[READY  ] bison"));

        // Verify commissioning JSON output refuses to overwrite an existing file.
        let comm_out = temp.path().join("commissioning.json");
        write_new_file_no_overwrite(&comm_out, b"{}\n").unwrap();
        let err = write_new_file_no_overwrite(&comm_out, b"{}\n").unwrap_err();
        assert!(
            format!("{err:#}").contains("refusing to overwrite"),
            "expected overwrite refusal, got: {err:#}"
        );
    }

    #[test]
    fn materialize_legacy_export_dirs_merges_multiple_series_without_collision() {
        let temp = tempfile::tempdir().unwrap();
        let work_dir = temp.path().join("work");
        fs::create_dir_all(&work_dir).unwrap();
        let d1 = temp.path().join("DICOM_1001");
        let d2 = temp.path().join("DICOM_1002");
        fs::create_dir_all(d1.join("DICOM").join("00001")).unwrap();
        fs::create_dir_all(d2.join("DICOM").join("00001")).unwrap();
        fs::write(d1.join("DICOM").join("00001").join("IM_0001"), b"s1").unwrap();
        fs::write(d2.join("DICOM").join("00001").join("IM_0001"), b"s2").unwrap();

        // Single directory is returned directly with no copy.
        let single = materialize_legacy_export_dirs(std::slice::from_ref(&d1), &work_dir).unwrap();
        assert_eq!(single, d1);
        assert!(!work_dir.join("merged-export").exists());

        // Multiple directories are merged into distinct subtrees under work_dir/merged-export.
        let merged = materialize_legacy_export_dirs(&[d1, d2], &work_dir).unwrap();
        assert_eq!(merged, work_dir.join("merged-export"));
        assert_eq!(
            fs::read(
                merged
                    .join("DICOM_1001")
                    .join("DICOM")
                    .join("00001")
                    .join("IM_0001")
            )
            .unwrap(),
            b"s1"
        );
        assert_eq!(
            fs::read(
                merged
                    .join("DICOM_1002")
                    .join("DICOM")
                    .join("00001")
                    .join("IM_0001")
            )
            .unwrap(),
            b"s2"
        );
    }

    #[test]
    fn verify_legacy_dicom_import_catches_silent_exit_zero_failures() {
        let temp = tempfile::tempdir().unwrap();
        let out_dir = temp.path().join("out");
        let derived_dir = temp.path().join("derived");
        let log_path = temp.path().join("pride-import.log");
        fs::create_dir_all(&out_dir).unwrap();
        fs::create_dir_all(&derived_dir).unwrap();

        // Clean log + empty output dir (cleared by UpdateImportedStatus) succeeds.
        fs::write(&log_path, b"Pride Import-Store Completed\n").unwrap();
        verify_legacy_dicom_import(&log_path, &out_dir, &derived_dir).unwrap();

        // Marker matched while output dir is empty reports typed Ambiguous status (warn against dupes).
        fs::write(
            &log_path,
            b"Invalid export/import file type is specified.\n",
        )
        .unwrap();
        let err = verify_legacy_dicom_import(&log_path, &out_dir, &derived_dir).unwrap_err();
        assert_eq!(err.status, LegacyImportStatus::Ambiguous);
        assert_eq!(err.remaining, Some(0));
        assert_eq!(classify_failure_code(&err.error), "import_failed");
        assert!(format!("{:#}", err.error).contains("import status ambiguous"));

        // Marker matched while files remain reports definite Failed status with remaining count.
        fs::write(out_dir.join("S01_IM_0001.dcm"), b"dcm").unwrap();
        let err_both = verify_legacy_dicom_import(&log_path, &out_dir, &derived_dir).unwrap_err();
        assert_eq!(err_both.status, LegacyImportStatus::Failed);
        assert_eq!(err_both.remaining, Some(1));
        assert_eq!(classify_failure_code(&err_both.error), "import_failed");
        assert!(format!("{:#}", err_both.error).contains("left 1 unimported"));

        // Clean log + unimported files left in output_dir fails closed.
        fs::write(&log_path, b"").unwrap();
        let err2 = verify_legacy_dicom_import(&log_path, &out_dir, &derived_dir).unwrap_err();
        assert_eq!(err2.status, LegacyImportStatus::Failed);
        assert_eq!(err2.remaining, Some(1));
        assert_eq!(classify_failure_code(&err2.error), "import_failed");
        assert!(format!("{:#}", err2.error).contains("left 1 unimported"));
        assert!(format!("{:#}", err2.error).contains("avoid duplicate imports"));

        // Empty log + cleared output_dir fails closed as Ambiguous (never falsely reports success).
        fs::remove_file(out_dir.join("S01_IM_0001.dcm")).unwrap();
        let err_empty = verify_legacy_dicom_import(&log_path, &out_dir, &derived_dir).unwrap_err();
        assert_eq!(err_empty.status, LegacyImportStatus::Ambiguous);
        assert_eq!(err_empty.remaining, Some(0));
        assert_eq!(classify_failure_code(&err_empty.error), "import_failed");
        assert!(format!("{:#}", err_empty.error).contains("import status ambiguous"));

        // Unreadable/missing import log reports typed Ambiguous + import_failed + duplicate warning.
        let missing_log = temp.path().join("does-not-exist-import.log");
        let err_io = verify_legacy_dicom_import(&missing_log, &out_dir, &derived_dir).unwrap_err();
        assert_eq!(err_io.status, LegacyImportStatus::Ambiguous);
        assert_eq!(classify_failure_code(&err_io.error), "import_failed");
        assert!(format!("{:#}", err_io.error).contains("avoid duplicate imports"));

        // UTF-16LE (BOM and BOM-less) error logs must still be detected.
        let utf16_msg = "Specified series instance uid not exist in database.\r\n";
        let mut utf16_bom = vec![0xFFu8, 0xFEu8];
        let mut utf16_nobom = Vec::new();
        for unit in utf16_msg.encode_utf16() {
            utf16_bom.extend_from_slice(&unit.to_le_bytes());
            utf16_nobom.extend_from_slice(&unit.to_le_bytes());
        }
        let exp_log = temp.path().join("pride-export.log");
        fs::write(&exp_log, &utf16_bom).unwrap();
        let exp_err_bom = verify_legacy_dicom_export(&exp_log).unwrap_err();
        assert_eq!(classify_failure_code(&exp_err_bom), "export_failed");
        fs::write(&exp_log, &utf16_nobom).unwrap();
        let exp_err_nobom = verify_legacy_dicom_export(&exp_log).unwrap_err();
        assert_eq!(classify_failure_code(&exp_err_nobom), "export_failed");

        // Import timeout and non-zero exit classify as import_timed_out / import_failed.
        let imp_timeout: anyhow::Error = Err::<(), _>(PrideError::ProcessTimedOut {
            program: "exporter.exe".to_string(),
            timeout_secs: 1200,
            log_path: PathBuf::from("pride-import.log"),
        })
        .context("importing derived DICOM via PrideImportExport")
        .unwrap_err();
        assert_eq!(classify_failure_code(&imp_timeout), "import_timed_out");
        let imp_exit: anyhow::Error = Err::<(), _>(PrideError::ProcessFailed {
            program: "exporter.exe".to_string(),
            detail: "exit status 1".to_string(),
        })
        .context("importing derived DICOM via PrideImportExport")
        .unwrap_err();
        assert_eq!(classify_failure_code(&imp_exit), "import_failed");

        // Direct CLI parsing still accepts --exporter after GUID/series positionals and -- before
        // legacy ROIDs with blank placeholder.
        let cli_after = Cli::try_parse_from([
            "pride-runner",
            "run",
            "--manifest",
            "app.toml",
            "my-guid",
            "1.2.3",
            "--exporter",
            "/abs/exporter.exe",
        ])
        .unwrap();
        match cli_after.command {
            Command::Run {
                exporter,
                pride_args,
                ..
            } => {
                assert_eq!(exporter, Some(PathBuf::from("/abs/exporter.exe")));
                assert_eq!(pride_args, vec!["my-guid", "1.2.3"]);
            }
            _ => panic!("expected Run command"),
        }
        let cli_legacy = Cli::try_parse_from([
            "pride-runner",
            "run",
            "--manifest",
            "app.toml",
            "--",
            "1.3.46.1:1.3.46.2",
            " ",
        ])
        .unwrap();
        match cli_legacy.command {
            Command::Run { pride_args, .. } => {
                assert_eq!(pride_args, vec!["1.3.46.1:1.3.46.2", " "]);
            }
            _ => panic!("expected Run command"),
        }

        // Silent exit-0 export error marker (UTF-8) is caught cleanly before export dir discovery.
        fs::write(
            &exp_log,
            b"Specified series instance uid not exist in database.\n",
        )
        .unwrap();
        let exp_err = verify_legacy_dicom_export(&exp_log).unwrap_err();
        assert_eq!(classify_failure_code(&exp_err), "export_failed");
        assert!(format!("{exp_err:#}").contains("not exist in database"));

        // GC skips recent legacy artifacts (older_than_days >= 1 protects freshly created items).
        let gc_in = temp.path().join("gc_in");
        let gc_out = temp.path().join("gc_out");
        let synth_id = "legacy-0123456789abcdef0123456789abcdef";
        let gc_legacy_in = gc_in.join(synth_id);
        let gc_legacy_out = gc_out.join(synth_id);
        fs::create_dir_all(gc_legacy_in.join("probe-work")).unwrap();
        fs::write(
            gc_legacy_in.join(LEGACY_WORKSPACE_MARKER_NAME),
            b"legacy_roid\n",
        )
        .unwrap();
        fs::create_dir_all(&gc_legacy_out).unwrap();
        fs::write(gc_legacy_out.join("S01_IM_0001.dcm"), b"dcm").unwrap();
        // A modern GUID that happens to start with `legacy-` (no ownership marker) must NEVER
        // have its `.pride-job.lock` reservation or output directory deleted by GC.
        let modern_legacy_in = gc_in.join("legacy-modern");
        let modern_legacy_out = gc_out.join("legacy-modern");
        fs::create_dir_all(modern_legacy_in.join("probe-work")).unwrap();
        fs::write(modern_legacy_in.join(".pride-job.lock"), b"lock").unwrap();
        fs::create_dir_all(&modern_legacy_out).unwrap();
        fs::write(modern_legacy_out.join("S01_IM_0001.dcm"), b"modern-out").unwrap();
        let launch_log = gc_in.join("pride-launch-legacy-20261218T000000Z-1.log");
        fs::write(&launch_log, b"log").unwrap();

        let gc_recent = run_gc(&gc_in, Some(&gc_out), 1, false).unwrap();
        assert!(gc_recent.pruned.is_empty());
        assert!(gc_legacy_in.is_dir());
        assert!(gc_legacy_out.is_dir());

        // When aged past cutoff: runner-owned synthetic legacy input/output + launch log are
        // pruned, while modern `legacy-modern` keeps `.pride-job.lock` and its output intact.
        let future_cutoff = SystemTime::now() + Duration::from_secs(60);
        let gc_aged = run_gc_with_cutoff(&gc_in, Some(&gc_out), future_cutoff, false).unwrap();
        assert!(
            !gc_legacy_in.exists(),
            "aged owned legacy input must be pruned"
        );
        assert!(
            !gc_legacy_out.exists(),
            "aged owned legacy output must be pruned"
        );
        assert!(
            !launch_log.exists(),
            "aged legacy launch log must be pruned"
        );
        assert!(
            modern_legacy_in.join(".pride-job.lock").is_file(),
            "modern GUID starting with legacy- must preserve .pride-job.lock"
        );
        assert!(
            !modern_legacy_in.join("probe-work").exists(),
            "modern GUID work dir should still be pruned normally"
        );
        assert!(
            modern_legacy_out.join("S01_IM_0001.dcm").is_file(),
            "modern GUID output starting with legacy- must NEVER be pruned"
        );
        assert_eq!(gc_aged.pruned.len(), 4);

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            // Symlink inside merged-export source must be refused.
            let bad_src = temp.path().join("DICOM_9001");
            let bad_src2 = temp.path().join("DICOM_9002");
            let bad_work = temp.path().join("sym_work");
            fs::create_dir_all(&bad_src).unwrap();
            fs::create_dir_all(&bad_src2).unwrap();
            fs::create_dir_all(&bad_work).unwrap();
            symlink(&log_path, bad_src.join("evil.dcm")).unwrap();
            let sym_err =
                materialize_legacy_export_dirs(&[bad_src, bad_src2], &bad_work).unwrap_err();
            assert_eq!(classify_failure_code(&sym_err), "symlink_refused");

            // Symlink left inside output_dir after import must be refused.
            let sym_out = temp.path().join("sym_out");
            fs::create_dir_all(&sym_out).unwrap();
            symlink(&log_path, sym_out.join("link.dcm")).unwrap();
            let imp_sym_err =
                verify_legacy_dicom_import(&log_path, &sym_out, &derived_dir).unwrap_err();
            assert_eq!(classify_failure_code(&imp_sym_err.error), "symlink_refused");
        }
    }
}
