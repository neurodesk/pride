//! Unified CLI entry point invoked by `perl/pride-launch.pl` (or directly in CI/offline tests).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use pride_core::args::JobInvocation;
use pride_core::manifest::{sha256_reader, AppManifest};
use pride_core::paths::{discover_export_dir, JobWorkspace, PrideEnvironment};
use pride_core::process::run_captured;
use pride_dicom::probe::probe_directory;
use sysinfo::{MemoryRefreshKind, RefreshKind, System};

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
            // Fail fast BEFORE exporting if the requested app adapter is not yet implemented.
            if loaded.id != "probe" {
                bail!(
                    "app engine '{}' declared in {} is not yet implemented in pride-runner; \
                     aborting before PRIDE export",
                    loaded.id,
                    manifest.display()
                );
            }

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
            let (catalog, probe_report) = probe_directory(&export_dir, false)?;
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
            let requested_set: BTreeSet<&str> =
                invocation.series_uids.iter().map(String::as_str).collect();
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

            let probe_path = workspace.work_dir.join("dicom-probe.json");
            let probe_json = serde_json::to_string_pretty(&probe_report)?;
            fs::write(&probe_path, format!("{probe_json}\n"))
                .with_context(|| format!("writing {}", probe_path.display()))?;

            println!(
                "Verified {} requested MR series (options: {:?}); de-identified probe written to {}",
                probe_report.series.len(),
                resolved_options,
                probe_path.display()
            );
            println!("Probe-only package completed; no derived DICOM published.");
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
    // Always validate bundle_dir itself (not a symlink, existing directory), even for manifests
    // with no external assets or self-check commands such as `probe`.
    let canon_bundle_dir = AppManifest::validate_bundle_root(bundle_dir)
        .with_context(|| format!("validating bundle root {}", bundle_dir.display()))?;
    check_available_memory(manifest.self_check.min_free_ram_mib)?;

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
        let fallback_log = canon_bundle_dir.join("self-check.log");
        let target_log = log_path.unwrap_or(&fallback_log);

        #[cfg(unix)]
        {
            use std::io::{Cursor, Read, Write};
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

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
            // Stage the verified bytes into an explicit owner-only (0700) directory with mode 0500
            // (read+exec only) so neither concurrent bundle writers nor group members can swap the
            // entry. Try std::env::temp_dir() first; if that mount is `noexec` (PermissionDenied on
            // spawn), fall back to an owner-only staging directory beside the bundle or log dir.
            let exec_name = cmd_path
                .file_name()
                .unwrap_or_else(|| std::ffi::OsStr::new("self-check-cmd"));
            let stage_and_run =
                |parent_opt: Option<&Path>| -> std::result::Result<(), pride_core::PrideError> {
                    let mut builder = tempfile::Builder::new();
                    builder
                        .prefix(".pride-selfcheck-")
                        .permissions(fs::Permissions::from_mode(0o700));
                    let exec_dir = match parent_opt {
                        Some(parent) => builder.tempdir_in(parent),
                        None => builder.tempdir(),
                    }
                    .map_err(|source| pride_core::PrideError::Io {
                        action: "creating private 0700 self-check directory",
                        path: parent_opt
                            .map(Path::to_path_buf)
                            .unwrap_or_else(std::env::temp_dir),
                        source,
                    })?;
                    // Explicitly apply 0700 post-create as well so restrictive/permissive umask never
                    // leaves group/other bits set.
                    fs::set_permissions(exec_dir.path(), fs::Permissions::from_mode(0o700))
                        .map_err(|source| pride_core::PrideError::Io {
                            action: "enforcing 0700 permissions on self-check directory",
                            path: exec_dir.path().to_path_buf(),
                            source,
                        })?;
                    let immutable_copy = exec_dir.path().join(exec_name);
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
                        out.write_all(&verified_bytes).map_err(|source| {
                            pride_core::PrideError::Io {
                                action: "writing immutable self-check binary",
                                path: immutable_copy.clone(),
                                source,
                            }
                        })?;
                        out.sync_all()
                            .map_err(|source| pride_core::PrideError::Io {
                                action: "flushing immutable self-check binary",
                                path: immutable_copy.clone(),
                                source,
                            })?;
                    }
                    run_captured(&immutable_copy, &manifest.self_check.args, target_log)
                };

            match stage_and_run(None) {
                Ok(()) => {}
                Err(pride_core::PrideError::ProcessStart { source, .. })
                    if source.kind() == std::io::ErrorKind::PermissionDenied =>
                {
                    // Temporary mount may be `noexec`; retry in writable log parent or bundle dir.
                    let mut fallback_err = None;
                    let mut succeeded = false;
                    for alt in [
                        log_path.and_then(|p| p.parent()),
                        Some(canon_bundle_dir.as_path()),
                    ]
                    .into_iter()
                    .flatten()
                    {
                        match stage_and_run(Some(alt)) {
                            Ok(()) => {
                                succeeded = true;
                                break;
                            }
                            Err(err) => fallback_err = Some(err),
                        }
                    }
                    if !succeeded {
                        if let Some(err) = fallback_err {
                            return Err(err).with_context(|| {
                                format!(
                                    "running preflight self-check {} after noexec fallback",
                                    cmd_path.display()
                                )
                            });
                        }
                    }
                }
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!("running preflight self-check {}", cmd_path.display())
                    });
                }
            }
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
            // On Windows, open_confined_file holds FILE_SHARE_READ only, preventing concurrent
            // modification, rename, or deletion while cmd_file remains open during execution.
            run_captured(&cmd_path, &manifest.self_check.args, target_log)
                .with_context(|| format!("running preflight self-check {}", cmd_path.display()))?;
            drop(cmd_file);
        }
    }
    Ok(())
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
        assert!(run_self_check(&manifest, &real_dir, None).is_ok());
        assert!(run_self_check(&manifest, &link_dir, None).is_err());
        // Trailing separator must NOT bypass symlink detection on Unix.
        let link_with_slash = PathBuf::from(format!("{}/", link_dir.display()));
        assert!(run_self_check(&manifest, &link_with_slash, None).is_err());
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
                 min_free_ram_mib = 1\n"
            ),
        )
        .unwrap();
        let manifest = AppManifest::load(&manifest_path).unwrap();
        let log_path = temp.path().join("sc_bin.log");
        run_self_check(&manifest, &bundle, Some(&log_path)).unwrap();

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
                 min_free_ram_mib = 1\n"
            ),
        )
        .unwrap();
        let script_manifest = AppManifest::load(&manifest_path).unwrap();
        let script_log = temp.path().join("sc_script.log");
        run_self_check(&script_manifest, &bundle, Some(&script_log)).unwrap();
        let log_body = fs::read_to_string(&script_log).unwrap();
        assert!(log_body.contains("ok"));
        assert!(log_body.contains("700"));
    }
}
