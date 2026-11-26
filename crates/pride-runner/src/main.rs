//! Unified CLI entry point invoked by `perl/pride-launch.pl` (or directly in CI/offline tests).

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use pride_core::args::JobInvocation;
use pride_core::manifest::AppManifest;
use pride_core::paths::{discover_export_dir, JobWorkspace, PrideEnvironment};
use pride_core::process::run_captured;
use pride_dicom::probe::probe_directory;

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

    /// Run preflight checks (assets, runtime self-check command) before touching the PRIDE exporter.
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
    },

    /// Phase 0 scanner probe: inspect an exported DICOM directory (Classic & Enhanced MR)
    /// and write a de-identified JSON summary of series, timing tags, and Philips private scaling.
    Probe {
        /// Exported DICOM_<id> directory to inspect.
        dicom_dir: PathBuf,
        /// Optional path to write the JSON report (prints to stdout when omitted).
        #[arg(long)]
        output: Option<PathBuf>,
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
        /// Override PrideImportExport_win_cs.exe path (for tests/offline staging).
        #[arg(long)]
        exporter: Option<PathBuf>,
        /// PRIDE job GUID (workspace identifier).
        guid: String,
        /// Comma-separated SeriesInstanceUID list (no spaces).
        series_uids: String,
        /// Optional key=value command arguments forwarded from PRIDE XML.
        #[arg(trailing_var_arg = true)]
        options: Vec<String>,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::ValidateManifest { manifest } => {
            let loaded = AppManifest::load(&manifest)
                .with_context(|| format!("validating manifest {}", manifest.display()))?;
            println!(
                "Manifest valid: id={} version={} tier={:?}",
                loaded.id, loaded.version, loaded.runtime_tier
            );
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
        } => {
            let loaded = AppManifest::load(&manifest)?;
            let root = resolve_bundle_dir(&manifest, bundle_dir.as_deref());
            run_self_check(&loaded, &root, log.as_deref())?;
            println!("Self-check passed for {} {}", loaded.id, loaded.version);
        }
        Command::Probe { dicom_dir, output } => {
            let report = probe_directory(&dicom_dir)
                .with_context(|| format!("probing DICOM directory {}", dicom_dir.display()))?;
            let json = serde_json::to_string_pretty(&report)
                .context("serializing probe report to JSON")?;
            match output {
                Some(path) => {
                    fs::write(&path, format!("{json}\n"))
                        .with_context(|| format!("writing probe report to {}", path.display()))?;
                    println!(
                        "Probed {} MR series ({} non-MR files skipped) -> {}",
                        report.series.len(),
                        report.skipped_non_mr_files,
                        path.display()
                    );
                }
                None => println!("{json}"),
            }
        }
        Command::Run {
            manifest,
            input_root,
            output_root,
            exporter,
            guid,
            series_uids,
            options,
        } => {
            let loaded = AppManifest::load(&manifest)?;
            let invocation = JobInvocation::parse(&guid, &series_uids, &options)?;
            let resolved_options = loaded.resolve_options(&invocation)?;
            let bundle_dir = resolve_bundle_dir(&manifest, None);

            let mut env = PrideEnvironment::default();
            if let Some(root) = input_root {
                env.input_root = root;
            }
            if let Some(root) = output_root {
                env.output_root = root;
            }
            if let Some(exp) = exporter {
                env.exporter = exp;
            }
            if !env.exporter.is_file() {
                bail!("PRIDE exporter not found: {}", env.exporter.display());
            }

            let workspace =
                JobWorkspace::prepare(&env, &invocation.guid, &loaded.pride.work_dir_name)?;
            let self_check_log = workspace.work_dir.join("self-check.log");
            run_self_check(&loaded, &bundle_dir, Some(&self_check_log))?;

            let export_log = workspace.work_dir.join("pride-export.log");
            run_captured(
                &env.exporter,
                [
                    "-p",
                    &workspace.input_dir.to_string_lossy(),
                    "-t",
                    "DICOM",
                    &invocation.raw_series_uids,
                ],
                &export_log,
            )
            .context("exporting source DICOM via PrideImportExport")?;

            let export_dir = discover_export_dir(&workspace.input_dir)?;
            let probe_report = probe_directory(&export_dir)?;
            let probe_path = workspace.work_dir.join("dicom-probe.json");
            let probe_json = serde_json::to_string_pretty(&probe_report)?;
            fs::write(&probe_path, format!("{probe_json}\n"))
                .with_context(|| format!("writing {}", probe_path.display()))?;

            println!(
                "Exported {} MR series (options: {:?}); probe written to {}",
                probe_report.series.len(),
                resolved_options,
                probe_path.display()
            );

            if loaded.id == "probe" {
                println!("Probe-only package completed; no derived DICOM published.");
                return Ok(());
            }

            bail!(
                "app engine '{}' is declared in {} but not yet wired into pride-runner; \
                 complete Phase 1/2 app adapter integration before scanner deployment",
                loaded.id,
                manifest.display()
            );
        }
    }
    Ok(())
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
) -> Result<()> {
    for asset in &manifest.assets {
        let asset_path = bundle_dir.join(&asset.relative_path);
        if !asset_path.is_file() {
            bail!(
                "missing pinned asset '{}' at {} (expected sha256={})",
                asset.id,
                asset_path.display(),
                asset.sha256
            );
        }
    }

    if let Some(ref cmd_rel) = manifest.self_check.command {
        let cmd_path = bundle_dir.join(cmd_rel);
        if !cmd_path.is_file() {
            bail!("self-check command not found: {}", cmd_path.display());
        }
        let fallback_log = bundle_dir.join("self-check.log");
        let target_log = log_path.unwrap_or(&fallback_log);
        run_captured(&cmd_path, &manifest.self_check.args, target_log)
            .with_context(|| format!("running preflight self-check {}", cmd_path.display()))?;
    }
    Ok(())
}
