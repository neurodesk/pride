//! PRIDE workspace directory discipline and `DICOM_<id>` export discovery.

use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::args::InvocationMode;
use crate::{
    PrideError, Result, DEFAULT_PRIDE_EXPORTER, DEFAULT_PRIDE_INPUT_ROOT,
    DEFAULT_PRIDE_OUTPUT_ROOT, FALLBACK_PRIDE_EXPORTERS, PRIDE_EXPORTER_ENV_VAR,
};

/// Host paths defining the PRIDE runtime environment (overridable for CI/offline tests).
#[derive(Debug, Clone)]
pub struct PrideEnvironment {
    /// Root holding GUID-named input directories (`PrideInternalInputseries`).
    pub input_root: PathBuf,
    /// Root holding GUID-named output directories (`PrideInternalOutputseries`).
    pub output_root: PathBuf,
    /// Path to `PrideImportExport_win_cs.exe` (or a test stand-in).
    pub exporter: PathBuf,
}

impl Default for PrideEnvironment {
    fn default() -> Self {
        Self {
            input_root: PathBuf::from(DEFAULT_PRIDE_INPUT_ROOT),
            output_root: PathBuf::from(DEFAULT_PRIDE_OUTPUT_ROOT),
            exporter: PathBuf::from(DEFAULT_PRIDE_EXPORTER),
        }
    }
}

/// Isolated directories for one PRIDE job GUID.
#[derive(Debug, Clone)]
pub struct JobWorkspace {
    /// `<input_root>\<guid>` where `PrideImportExport` creates `DICOM_<id>`.
    pub input_dir: PathBuf,
    /// `<output_root>\<guid>` receiving ONLY final derived DICOM files.
    pub output_dir: PathBuf,
    /// `<input_dir>\<work_dir_name>` holding intermediates, logs, and retained derived DICOM.
    pub work_dir: PathBuf,
    /// `<work_dir>\derived-dicom` where outputs are staged and retained.
    pub derived_dir: PathBuf,
}

const GUID_LOCK_DIR_NAME: &str = ".pride-job.lock";
/// Marker file placed inside `<app>-work` while a job is actively executing so `gc` never touches
/// an in-progress workspace.
pub const ACTIVE_JOB_MARKER_NAME: &str = ".pride-job-active";
/// Shared/exclusive lifecycle lock file placed under the PRIDE installation root
/// (`<PrideRoot>\.pride-lifecycle.lock`) to serialize `install-bundle.ps1`/`uninstall-bundle.ps1`
/// (exclusive lock) against `pride-runner run` jobs from before preflight through publish (shared lock).
pub const LIFECYCLE_LOCK_NAME: &str = ".pride-lifecycle.lock";

impl JobWorkspace {
    /// Prepare a fresh job workspace with an atomic GUID-level reservation (`<input_dir>/.pride-job.lock`)
    /// and exclusive `work_dir` creation, rejecting symlinked roots, concurrent apps targeting the same
    /// GUID, pre-existing `DICOM_*` exports, pre-existing work directories, and non-empty output directories.
    ///
    /// # Errors
    /// Returns [`PrideError::DirectoryNotClean`], [`PrideError::SymlinkRefused`], or [`PrideError::Io`].
    pub fn prepare(env: &PrideEnvironment, guid: &str, work_dir_name: &str) -> Result<Self> {
        // Reject symbolic links at the roots or GUID directories before creating anything.
        for path in [&env.input_root, &env.output_root] {
            reject_if_symlink(path)?;
        }
        let raw_input_dir = env.input_root.join(guid);
        let raw_output_dir = env.output_root.join(guid);
        for path in [&raw_input_dir, &raw_output_dir] {
            reject_if_symlink(path)?;
        }

        // Pre-check existing directories BEFORE mutating anything.
        if raw_output_dir.exists() {
            ensure_empty_dir(&raw_output_dir)?;
        }
        if raw_input_dir.exists() {
            ensure_no_prior_exports(&raw_input_dir)?;
        }

        for dir in [&raw_input_dir, &raw_output_dir] {
            fs::create_dir_all(dir).map_err(|source| PrideError::Io {
                action: "creating GUID directory",
                path: dir.clone(),
                source,
            })?;
            reject_if_symlink(dir)?;
        }

        let canon_input_root = canonicalize_dir(&env.input_root, "input root")?;
        let canon_output_root = canonicalize_dir(&env.output_root, "output root")?;
        let input_dir = canonicalize_dir(&raw_input_dir, "GUID input directory")?;
        let output_dir = canonicalize_dir(&raw_output_dir, "GUID output directory")?;
        if !input_dir.starts_with(&canon_input_root) {
            return Err(PrideError::SymlinkRefused {
                path: raw_input_dir,
            });
        }
        if !output_dir.starts_with(&canon_output_root) {
            return Err(PrideError::SymlinkRefused {
                path: raw_output_dir,
            });
        }

        // Atomically claim a GUID-level reservation so two apps with different work_dir_name values
        // cannot share the same GUID export/output directories.
        let guid_lock = input_dir.join(GUID_LOCK_DIR_NAME);
        match fs::create_dir(&guid_lock) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                return Err(PrideError::DirectoryNotClean {
                    kind: "GUID job reservation",
                    path: guid_lock,
                });
            }
            Err(source) => {
                return Err(PrideError::Io {
                    action: "reserving GUID workspace",
                    path: guid_lock,
                    source,
                });
            }
        }

        let work_dir = input_dir.join(work_dir_name);
        let derived_dir = work_dir.join("derived-dicom");
        let setup: Result<()> = (|| {
            ensure_empty_dir(&output_dir)?;
            ensure_no_prior_exports(&input_dir)?;
            reject_if_symlink(&work_dir)?;
            match fs::create_dir(&work_dir) {
                Ok(()) => {}
                Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                    return Err(PrideError::DirectoryNotClean {
                        kind: "work directory",
                        path: work_dir.clone(),
                    });
                }
                Err(source) => {
                    return Err(PrideError::Io {
                        action: "reserving work directory",
                        path: work_dir.clone(),
                        source,
                    });
                }
            }
            fs::create_dir(&derived_dir).map_err(|source| PrideError::Io {
                action: "creating derived staging directory",
                path: derived_dir.clone(),
                source,
            })?;
            Ok(())
        })();

        if let Err(err) = setup {
            let _ = fs::remove_dir(&guid_lock);
            return Err(err);
        }

        Ok(Self {
            input_dir,
            output_dir,
            work_dir,
            derived_dir,
        })
    }

    /// Prepare an isolated workspace for offline `pride-runner replay` (using an existing exported
    /// DICOM directory without invoking `PrideImportExport_win_cs.exe`).
    ///
    /// Preserves the same safety discipline as [`Self::prepare`]: refuses symbolic links, refuses
    /// overlapping input/work/output/bundle paths, refuses pre-existing `work_dir`, and refuses
    /// non-empty `output_dir`.
    ///
    /// # Errors
    /// Returns [`PrideError::DirectoryNotClean`], [`PrideError::SymlinkRefused`], or [`PrideError::Io`].
    pub fn prepare_replay(
        input_dir: &Path,
        work_dir: &Path,
        output_dir: &Path,
        bundle_dir: &Path,
    ) -> Result<Self> {
        for path in [input_dir, work_dir, output_dir, bundle_dir] {
            reject_if_symlink(path)?;
        }
        let canon_input = canonicalize_dir(input_dir, "replay input directory")?;
        let canon_bundle = canonicalize_dir(bundle_dir, "replay bundle directory")?;
        if !canon_input.is_dir() {
            return Err(PrideError::Io {
                action: "validating replay input directory",
                path: input_dir.to_path_buf(),
                source: std::io::Error::new(
                    ErrorKind::NotFound,
                    "replay input path is not a directory",
                ),
            });
        }
        let norm_work = normalize_candidate_path(work_dir)?;
        let norm_output = normalize_candidate_path(output_dir)?;
        if paths_overlap(&canon_input, &norm_output)
            || paths_overlap(&canon_input, &norm_work)
            || paths_overlap(&norm_output, &norm_work)
            || paths_overlap(&canon_bundle, &norm_work)
            || paths_overlap(&canon_bundle, &norm_output)
        {
            return Err(PrideError::DirectoryNotClean {
                kind: "overlapping replay input/work/output/bundle path",
                path: work_dir.to_path_buf(),
            });
        }
        if output_dir.exists() {
            ensure_empty_dir(output_dir)?;
        } else {
            fs::create_dir_all(output_dir).map_err(|source| PrideError::Io {
                action: "creating replay output directory",
                path: output_dir.to_path_buf(),
                source,
            })?;
        }
        let canon_output = canonicalize_dir(output_dir, "replay output directory")?;
        if paths_overlap(&canon_input, &canon_output) || paths_overlap(&canon_bundle, &canon_output)
        {
            return Err(PrideError::DirectoryNotClean {
                kind: "overlapping replay input/output/bundle path",
                path: canon_output,
            });
        }
        ensure_empty_dir(&canon_output)?;

        if let Some(work_parent) = work_dir.parent().filter(|p| !p.as_os_str().is_empty()) {
            reject_if_symlink(work_parent)?;
            let norm_work_parent = normalize_candidate_path(work_parent)?;
            if path_starts_with_os(&norm_work_parent, &canon_input)
                || path_starts_with_os(&norm_work_parent, &canon_output)
                || path_starts_with_os(&norm_work_parent, &canon_bundle)
            {
                return Err(PrideError::DirectoryNotClean {
                    kind: "replay work parent inside input, output, or bundle directory",
                    path: work_dir.to_path_buf(),
                });
            }
            fs::create_dir_all(work_parent).map_err(|source| PrideError::Io {
                action: "creating replay work parent directory",
                path: work_parent.to_path_buf(),
                source,
            })?;
            let canon_work_parent =
                canonicalize_dir(work_parent, "canonicalizing replay work parent")?;
            if let Some(work_name) = work_dir.file_name() {
                let candidate_work = canon_work_parent.join(work_name);
                if paths_overlap(&canon_input, &candidate_work)
                    || paths_overlap(&canon_output, &candidate_work)
                    || paths_overlap(&canon_bundle, &candidate_work)
                {
                    return Err(PrideError::DirectoryNotClean {
                        kind: "overlapping replay input/work/output/bundle path",
                        path: candidate_work,
                    });
                }
            }
        }
        match fs::create_dir(work_dir) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                return Err(PrideError::DirectoryNotClean {
                    kind: "work directory",
                    path: work_dir.to_path_buf(),
                });
            }
            Err(source) => {
                return Err(PrideError::Io {
                    action: "reserving replay work directory",
                    path: work_dir.to_path_buf(),
                    source,
                });
            }
        }
        let canon_work = canonicalize_dir(work_dir, "replay work directory")?;
        if paths_overlap(&canon_input, &canon_work)
            || paths_overlap(&canon_output, &canon_work)
            || paths_overlap(&canon_bundle, &canon_work)
        {
            let _ = fs::remove_dir(&canon_work);
            return Err(PrideError::DirectoryNotClean {
                kind: "overlapping replay input/work/output/bundle path",
                path: canon_work,
            });
        }
        let derived_dir = canon_work.join("derived-dicom");
        fs::create_dir(&derived_dir).map_err(|source| PrideError::Io {
            action: "creating replay derived staging directory",
            path: derived_dir.clone(),
            source,
        })?;

        Ok(Self {
            input_dir: canon_input,
            output_dir: canon_output,
            work_dir: canon_work,
            derived_dir,
        })
    }
}

fn canonicalize_dir(path: &Path, action: &'static str) -> Result<PathBuf> {
    reject_if_symlink(path)?;
    fs::canonicalize(path).map_err(|source| PrideError::Io {
        action,
        path: path.to_path_buf(),
        source,
    })
}

fn normalize_candidate_path(path: &Path) -> Result<PathBuf> {
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(PrideError::DirectoryNotClean {
            kind: "replay path must not contain '..' parent traversal components",
            path: path.to_path_buf(),
        });
    }
    if path.exists() {
        return canonicalize_dir(path, "canonicalizing replay directory");
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|source| PrideError::Io {
                action: "reading current directory",
                path: path.to_path_buf(),
                source,
            })?
            .join(path)
    };
    let mut existing = abs.clone();
    let mut tail = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            break;
        };
        tail.push(name.to_os_string());
        let Some(parent) = existing.parent() else {
            break;
        };
        existing = parent.to_path_buf();
    }
    let mut resolved = if existing.exists() {
        canonicalize_dir(&existing, "canonicalizing replay ancestor directory")?
    } else {
        existing
    };
    for part in tail.into_iter().rev() {
        resolved.push(part);
    }
    Ok(resolved)
}

/// Return `true` when `child` equals `parent` or resides inside `parent` using platform
/// filesystem case semantics (Windows `CompareStringOrdinal` UTF-16 ordinal case-insensitive
/// component comparison; exact byte comparison on Unix).
fn path_starts_with_os(child: &Path, parent: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;

        #[link(name = "kernel32")]
        extern "system" {
            fn CompareStringOrdinal(
                lp_string1: *const u16,
                cch_count1: i32,
                lp_string2: *const u16,
                cch_count2: i32,
                b_ignore_case: i32,
            ) -> i32;
        }
        const CSTR_EQUAL: i32 = 2;

        fn normalize_windows_components(p: &Path) -> Vec<Vec<u16>> {
            let wide: Vec<u16> = p.as_os_str().encode_wide().collect();
            let verbatim_unc: [u16; 8] = [
                b'\\' as u16,
                b'\\' as u16,
                b'?' as u16,
                b'\\' as u16,
                b'U' as u16,
                b'N' as u16,
                b'C' as u16,
                b'\\' as u16,
            ];
            let verbatim_unc_lower: [u16; 8] = [
                b'\\' as u16,
                b'\\' as u16,
                b'?' as u16,
                b'\\' as u16,
                b'u' as u16,
                b'n' as u16,
                b'c' as u16,
                b'\\' as u16,
            ];
            let verbatim_prefix: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
            let unc_prefix: [u16; 2] = [b'\\' as u16, b'\\' as u16];

            let (is_unc, slice) = if wide.len() >= 8
                && wide[..8]
                    .iter()
                    .zip(verbatim_unc.iter().zip(verbatim_unc_lower.iter()))
                    .all(|(&c, (&u, &l))| c == u || c == l)
            {
                (true, &wide[8..])
            } else if wide.starts_with(&verbatim_prefix) {
                (false, &wide[4..])
            } else if wide.starts_with(&unc_prefix) {
                (true, &wide[2..])
            } else {
                (false, &wide[..])
            };

            let mut out = Vec::new();
            if is_unc {
                out.push(vec![b'U' as u16, b'N' as u16, b'C' as u16]);
            }
            for seg in slice
                .split(|&u| u == b'\\' as u16 || u == b'/' as u16)
                .filter(|seg| !seg.is_empty())
            {
                out.push(seg.to_vec());
            }
            out
        }

        let child_comps = normalize_windows_components(child);
        let parent_comps = normalize_windows_components(parent);
        if child_comps.len() < parent_comps.len() {
            return false;
        }
        for (c, p) in child_comps.iter().zip(parent_comps.iter()) {
            let Ok(clen) = i32::try_from(c.len()) else {
                return false;
            };
            let Ok(plen) = i32::try_from(p.len()) else {
                return false;
            };
            // SAFETY: both slices have explicit lengths matching `clen` and `plen`.
            let cmp = unsafe { CompareStringOrdinal(c.as_ptr(), clen, p.as_ptr(), plen, 1) };
            if cmp != CSTR_EQUAL {
                return false;
            }
        }
        true
    }
    #[cfg(not(windows))]
    {
        child.starts_with(parent)
    }
}

/// Return `true` when two canonical/normalized paths are equal or one is an ancestor of the other
/// (using Windows `CompareStringOrdinal` UTF-16 case-insensitive comparison on Windows).
pub fn paths_overlap(a: &Path, b: &Path) -> bool {
    path_starts_with_os(a, b) || path_starts_with_os(b, a)
}

/// Refuse `path` if it exists and is a symbolic link.
///
/// # Errors
/// Returns [`PrideError::SymlinkRefused`] or [`PrideError::Io`].
pub fn reject_if_symlink(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(PrideError::SymlinkRefused {
                    path: path.to_path_buf(),
                });
            }
            Ok(())
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(source) => Err(PrideError::Io {
            action: "inspecting path metadata",
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// Fail if `dir` contains any entry.
///
/// # Errors
/// Returns [`PrideError::DirectoryNotClean`] or [`PrideError::Io`].
pub fn ensure_empty_dir(dir: &Path) -> Result<()> {
    let mut entries = fs::read_dir(dir).map_err(|source| PrideError::Io {
        action: "inspecting directory",
        path: dir.to_path_buf(),
        source,
    })?;
    if entries
        .next()
        .transpose()
        .map_err(|source| PrideError::Io {
            action: "reading directory entry",
            path: dir.to_path_buf(),
            source,
        })?
        .is_some()
    {
        return Err(PrideError::DirectoryNotClean {
            kind: "output directory",
            path: dir.to_path_buf(),
        });
    }
    Ok(())
}

/// Fail if `input_dir` already contains any `DICOM_<id>` export subdirectory.
///
/// # Errors
/// Returns [`PrideError::DirectoryNotClean`], [`PrideError::SymlinkRefused`], or [`PrideError::Io`].
pub fn ensure_no_prior_exports(input_dir: &Path) -> Result<()> {
    let exports = list_export_dirs(input_dir)?;
    if let Some(first) = exports.into_iter().next() {
        return Err(PrideError::DirectoryNotClean {
            kind: "prior DICOM export directory",
            path: first,
        });
    }
    Ok(())
}

/// Locate the single `DICOM_<id>` directory created by `PrideImportExport_win_cs.exe`.
///
/// # Errors
/// Returns [`PrideError::UnexpectedExportCount`], [`PrideError::SymlinkRefused`], or [`PrideError::Io`].
pub fn discover_export_dir(input_dir: &Path) -> Result<PathBuf> {
    let mut matches = list_export_dirs(input_dir)?;
    if matches.len() != 1 {
        return Err(PrideError::UnexpectedExportCount {
            root: input_dir.to_path_buf(),
            found: matches.len(),
        });
    }
    Ok(matches.remove(0))
}

/// Locate between `1` and `max_expected` `DICOM_<id>` directories created by standalone
/// `PrideImportExport_win_cs.exe` when exporting one or more series in legacy ROID mode.
///
/// # Errors
/// Returns [`PrideError::UnexpectedExportSet`], [`PrideError::SymlinkRefused`], or
/// [`PrideError::Io`].
pub fn discover_export_dirs(input_dir: &Path, max_expected: usize) -> Result<Vec<PathBuf>> {
    let matches = list_export_dirs(input_dir)?;
    if matches.is_empty() || matches.len() > max_expected {
        return Err(PrideError::UnexpectedExportSet {
            root: input_dir.to_path_buf(),
            max_expected,
            found: matches.len(),
        });
    }
    Ok(matches)
}

/// How the Philips PRIDE exporter executable path was selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExporterSource {
    /// Explicit `--exporter` CLI flag.
    Cli,
    /// Explicit `PRIDE_EXPORTER` environment variable.
    Env,
    /// Auto-discovered from built-in candidate locations for the detected invocation mode.
    Auto,
}

impl ExporterSource {
    /// Stable lowercase identifier serialized into logs and `job-summary.json`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Env => "env",
            Self::Auto => "auto",
        }
    }
}

/// Resolved Philips PRIDE exporter path together with its selection source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedExporter {
    /// Validated path to the exporter executable.
    pub path: PathBuf,
    /// Precedence source that selected [`Self::path`].
    pub source: ExporterSource,
}

/// Return the ordered built-in exporter auto-discovery candidates for `mode`.
pub fn exporter_candidates_for_mode(mode: InvocationMode) -> Vec<&'static str> {
    let mut candidates = Vec::with_capacity(1 + FALLBACK_PRIDE_EXPORTERS.len());
    candidates.push(DEFAULT_PRIDE_EXPORTER);
    if mode == InvocationMode::LegacyRoid {
        candidates.extend_from_slice(FALLBACK_PRIDE_EXPORTERS);
    }
    candidates
}

/// Resolve the Philips PRIDE exporter executable path and its selection source using strict
/// precedence:
/// 1. Explicit `--exporter` CLI override (must be an absolute path to a regular non-symlink file
///    with no symlink ancestors).
/// 2. Explicit `PRIDE_EXPORTER` environment variable (same validation rules).
/// 3. Ordered `candidates` list (default `Mipnet91x64`, plus standalone R12.2.0 fallback paths in
///    [`InvocationMode::LegacyRoid`]).
///
/// Explicit overrides fail closed without falling back if missing or invalid. Symbolic links are
/// refused at every ancestor and leaf component.
///
/// # Errors
/// Returns [`PrideError::InvalidExporterOverride`], [`PrideError::ExporterNotFound`],
/// [`PrideError::SymlinkRefused`], or [`PrideError::Io`].
pub fn resolve_exporter_with_source(
    cli_override: Option<&Path>,
    env_override: Option<&OsStr>,
    candidates: &[&str],
) -> Result<ResolvedExporter> {
    if let Some(path) = cli_override {
        return Ok(ResolvedExporter {
            path: validate_explicit_exporter(path)?,
            source: ExporterSource::Cli,
        });
    }
    if let Some(raw) = env_override {
        if !raw.is_empty() {
            return Ok(ResolvedExporter {
                path: validate_explicit_exporter(Path::new(raw))?,
                source: ExporterSource::Env,
            });
        }
    }

    let mut searched = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        let path = Path::new(candidate);
        searched.push(path.to_path_buf());
        match inspect_candidate_exporter(path)? {
            Some(found) => {
                return Ok(ResolvedExporter {
                    path: found,
                    source: ExporterSource::Auto,
                });
            }
            None => continue,
        }
    }

    Err(PrideError::ExporterNotFound { searched })
}

/// Resolve the Philips PRIDE exporter executable path using strict precedence.
///
/// Convenience wrapper around [`resolve_exporter_with_source`].
///
/// # Errors
/// Returns [`PrideError::InvalidExporterOverride`], [`PrideError::ExporterNotFound`],
/// [`PrideError::SymlinkRefused`], or [`PrideError::Io`].
pub fn resolve_exporter_path(
    cli_override: Option<&Path>,
    env_override: Option<&OsStr>,
    candidates: &[&str],
) -> Result<PathBuf> {
    resolve_exporter_with_source(cli_override, env_override, candidates).map(|r| r.path)
}

/// Resolve the Philips PRIDE exporter path and source for the given [`InvocationMode`].
///
/// In [`InvocationMode::Guid`], auto-discovery searches only [`DEFAULT_PRIDE_EXPORTER`]
/// (`Mipnet91x64`) so multi-series comma-separated GUID jobs never silently bind to the standalone
/// R12.2.0 exporter (which does not split on commas). In [`InvocationMode::LegacyRoid`],
/// auto-discovery also searches [`FALLBACK_PRIDE_EXPORTERS`]. Explicit `--exporter` and
/// [`PRIDE_EXPORTER_ENV_VAR`] overrides work in both modes.
///
/// # Errors
/// Returns [`PrideError::InvalidExporterOverride`], [`PrideError::ExporterNotFound`],
/// [`PrideError::SymlinkRefused`], or [`PrideError::Io`].
pub fn resolve_default_exporter_with_source(
    cli_override: Option<&Path>,
    mode: InvocationMode,
) -> Result<ResolvedExporter> {
    let env_val = std::env::var_os(PRIDE_EXPORTER_ENV_VAR);
    let candidates = exporter_candidates_for_mode(mode);
    resolve_exporter_with_source(cli_override, env_val.as_deref(), &candidates)
}

/// Resolve the Philips PRIDE exporter path for the given [`InvocationMode`].
///
/// Convenience wrapper around [`resolve_default_exporter_with_source`].
///
/// # Errors
/// Returns [`PrideError::InvalidExporterOverride`], [`PrideError::ExporterNotFound`],
/// [`PrideError::SymlinkRefused`], or [`PrideError::Io`].
pub fn resolve_default_exporter(
    cli_override: Option<&Path>,
    mode: InvocationMode,
) -> Result<PathBuf> {
    resolve_default_exporter_with_source(cli_override, mode).map(|r| r.path)
}

fn has_dot_or_dotdot_segment(path: &Path) -> bool {
    path.to_string_lossy()
        .split(['/', '\\'])
        .any(|seg| seg == "." || seg == "..")
}

fn inspect_candidate_exporter(path: &Path) -> Result<Option<PathBuf>> {
    if has_dot_or_dotdot_segment(path) {
        return Err(PrideError::InvalidExporterOverride {
            value: path.to_string_lossy().into_owned(),
            reason: "exporter path must not contain '.' or '..' traversal components".to_string(),
        });
    }
    let mut prefix = PathBuf::new();
    for component in path.components() {
        prefix.push(component.as_os_str());
        match component {
            std::path::Component::Prefix(_) | std::path::Component::RootDir => continue,
            std::path::Component::CurDir | std::path::Component::ParentDir => {
                return Err(PrideError::InvalidExporterOverride {
                    value: path.to_string_lossy().into_owned(),
                    reason: "exporter path must not contain '.' or '..' traversal components"
                        .to_string(),
                });
            }
            std::path::Component::Normal(_) => {}
        }
        match fs::symlink_metadata(&prefix) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(PrideError::SymlinkRefused { path: prefix });
                }
            }
            Err(err) if is_exporter_candidate_absent(&err) => return Ok(None),
            Err(source) => {
                return Err(PrideError::Io {
                    action: "inspecting PRIDE exporter candidate",
                    path: prefix,
                    source,
                });
            }
        }
    }

    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(PrideError::SymlinkRefused {
                    path: path.to_path_buf(),
                });
            }
            if meta.file_type().is_file() {
                Ok(Some(path.to_path_buf()))
            } else {
                Ok(None)
            }
        }
        Err(err) if is_exporter_candidate_absent(&err) => Ok(None),
        Err(source) => Err(PrideError::Io {
            action: "inspecting PRIDE exporter candidate",
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn is_exporter_candidate_absent(err: &std::io::Error) -> bool {
    if err.kind() == ErrorKind::NotFound {
        return true;
    }
    #[cfg(windows)]
    if let Some(code) = err.raw_os_error() {
        // ERROR_NOT_READY (21, e.g. unmounted optical/removable G: drive),
        // ERROR_BAD_NETPATH (53), ERROR_DEV_NOT_EXIST (55),
        // ERROR_NETNAME_DELETED (64), ERROR_BAD_NET_NAME (67),
        // ERROR_NETWORK_UNREACHABLE (1231).
        if matches!(code, 21 | 53 | 55 | 64 | 67 | 1231) {
            return true;
        }
    }
    false
}

fn validate_explicit_exporter(path: &Path) -> Result<PathBuf> {
    let display = path.to_string_lossy();
    if display.trim().is_empty() {
        return Err(PrideError::InvalidExporterOverride {
            value: display.into_owned(),
            reason: "exporter path must not be empty or whitespace".to_string(),
        });
    }
    if display.bytes().any(|b| b == 0 || b == b'\r' || b == b'\n') {
        return Err(PrideError::InvalidExporterOverride {
            value: display.into_owned(),
            reason: "exporter path must not contain NUL or newline control characters".to_string(),
        });
    }
    if !path.is_absolute() {
        return Err(PrideError::InvalidExporterOverride {
            value: display.into_owned(),
            reason: "exporter path must be an absolute path".to_string(),
        });
    }
    if has_dot_or_dotdot_segment(path) {
        return Err(PrideError::InvalidExporterOverride {
            value: display.into_owned(),
            reason: "exporter path must not contain '.' or '..' traversal components".to_string(),
        });
    }
    // Check every ancestor component (and reject `.` / `..`) so an ancestor symlink or junction
    // cannot redirect execution to a different binary than inspected.
    let mut prefix = PathBuf::new();
    for component in path.components() {
        prefix.push(component.as_os_str());
        match component {
            std::path::Component::Prefix(_) | std::path::Component::RootDir => continue,
            std::path::Component::CurDir | std::path::Component::ParentDir => {
                return Err(PrideError::InvalidExporterOverride {
                    value: display.into_owned(),
                    reason: "exporter path must not contain '.' or '..' traversal components"
                        .to_string(),
                });
            }
            std::path::Component::Normal(_) => {}
        }
        match fs::symlink_metadata(&prefix) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(PrideError::SymlinkRefused { path: prefix });
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return Err(PrideError::ExporterNotFound {
                    searched: vec![path.to_path_buf()],
                });
            }
            Err(source) => {
                return Err(PrideError::Io {
                    action: "inspecting explicit PRIDE exporter override",
                    path: prefix,
                    source,
                });
            }
        }
    }
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(PrideError::SymlinkRefused {
                    path: path.to_path_buf(),
                });
            }
            if !meta.file_type().is_file() {
                return Err(PrideError::ExporterNotFound {
                    searched: vec![path.to_path_buf()],
                });
            }
            #[cfg(windows)]
            {
                let is_exe = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
                if !is_exe {
                    let mut shadowed = path.as_os_str().to_os_string();
                    shadowed.push(".exe");
                    if fs::symlink_metadata(Path::new(&shadowed)).is_ok() {
                        return Err(PrideError::InvalidExporterOverride {
                            value: display.into_owned(),
                            reason: "non-.exe exporter override is shadowed by a sibling .exe"
                                .to_string(),
                        });
                    }
                }
            }
            Ok(path.to_path_buf())
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Err(PrideError::ExporterNotFound {
            searched: vec![path.to_path_buf()],
        }),
        Err(source) => Err(PrideError::Io {
            action: "inspecting explicit PRIDE exporter override",
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn list_export_dirs(input_dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = fs::read_dir(input_dir).map_err(|source| PrideError::Io {
        action: "inspecting input directory",
        path: input_dir.to_path_buf(),
        source,
    })?;

    let mut matches = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| PrideError::Io {
            action: "reading input entry",
            path: input_dir.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|source| PrideError::Io {
            action: "inspecting input entry type",
            path: path.clone(),
            source,
        })?;
        if file_type.is_symlink() {
            return Err(PrideError::SymlinkRefused { path });
        }
        if file_type.is_dir() {
            let name = entry.file_name();
            if name.to_str().is_some_and(is_valid_dicom_export_dir_name) {
                matches.push(path);
            }
        }
    }
    matches.sort();
    Ok(matches)
}

fn is_valid_dicom_export_dir_name(name: &str) -> bool {
    let Some(suffix) = name.strip_prefix("DICOM_") else {
        return false;
    };
    !suffix.is_empty()
        && suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Maximum conservative path length for simplifying Windows verbatim (`\\?\`) paths so legacy
/// Win32 / .NET Framework tools (`PrideImportExport_win_cs.exe`, `dcm2niix`, etc.) stay safely
/// below `MAX_PATH` (260).
const WINDOWS_SAFE_LEGACY_PATH_LEN: usize = 248;

fn is_windows_reserved_device_name(component: &str) -> bool {
    let stem = component.split('.').next().unwrap_or(component);
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Strip a Windows verbatim path prefix (`\\?\C:\...` -> `C:\...`, `\\?\UNC\server\share\...` ->
/// `\\server\share\...`) when the resulting path is safe for legacy Win32 and .NET Framework APIs.
///
/// Paths that cannot be safely simplified (e.g. `\\?\Volume{...}`, paths `>= 248` UTF-16 code
/// units, or components with trailing spaces/dots or reserved DOS device names) are returned
/// unchanged. Canonical paths should still be used internally for symlink/containment checks; call
/// this helper immediately before passing paths to external child tools.
pub fn strip_windows_verbatim(path: &Path) -> PathBuf {
    let Some(s) = path.to_str() else {
        return path.to_path_buf();
    };
    let Some(rest) = s.strip_prefix(r"\\?\") else {
        return path.to_path_buf();
    };

    let (candidate, check_slice) =
        if rest.len() >= 4 && rest.as_bytes()[..4].eq_ignore_ascii_case(br"UNC\") {
            let unc_body = &rest[4..];
            if unc_body.is_empty() {
                return path.to_path_buf();
            }
            (format!(r"\\{unc_body}"), unc_body)
        } else if rest.len() >= 3
            && rest.as_bytes()[0].is_ascii_alphabetic()
            && rest.as_bytes()[1] == b':'
            && rest.as_bytes()[2] == b'\\'
        {
            (rest.to_string(), &rest[3..])
        } else {
            return path.to_path_buf();
        };

    if candidate.encode_utf16().count() >= WINDOWS_SAFE_LEGACY_PATH_LEN || candidate.contains('/') {
        return path.to_path_buf();
    }

    for comp in check_slice.split('\\') {
        if comp.is_empty() {
            continue;
        }
        if comp == "."
            || comp == ".."
            || comp.ends_with('.')
            || comp.ends_with(' ')
            || is_windows_reserved_device_name(comp)
        {
            return path.to_path_buf();
        }
    }

    PathBuf::from(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_existing_work_dir_prior_exports_and_non_empty_output() {
        let temp = tempfile::tempdir().unwrap();
        let env = PrideEnvironment {
            input_root: temp.path().join("in"),
            output_root: temp.path().join("out"),
            exporter: temp.path().join("exporter.exe"),
        };

        let ws = JobWorkspace::prepare(&env, "job1", "app-work").unwrap();
        assert!(ws.work_dir.is_dir());
        assert!(JobWorkspace::prepare(&env, "job1", "app-work").is_err());
        // A second app with a DIFFERENT work_dir_name must also be blocked on the same GUID.
        assert!(JobWorkspace::prepare(&env, "job1", "other-app-work").is_err());
        assert!(!env.input_root.join("job1").join("other-app-work").exists());

        // Non-empty output directory must fail BEFORE creating work directory.
        fs::create_dir_all(env.output_root.join("job2")).unwrap();
        fs::write(env.output_root.join("job2").join("stale.dcm"), b"x").unwrap();
        assert!(JobWorkspace::prepare(&env, "job2", "app-work").is_err());
        assert!(!env.input_root.join("job2").join("app-work").exists());

        // Pre-existing DICOM_<id> export must fail before creating work directory.
        fs::create_dir_all(env.input_root.join("job3").join("DICOM_99")).unwrap();
        assert!(JobWorkspace::prepare(&env, "job3", "app-work").is_err());
        assert!(!env.input_root.join("job3").join("app-work").exists());
    }

    #[test]
    fn discovers_single_dicom_export_directory() {
        let temp = tempfile::tempdir().unwrap();
        assert!(discover_export_dir(temp.path()).is_err());
        fs::create_dir_all(temp.path().join("DICOM_1234")).unwrap();
        fs::create_dir_all(temp.path().join("qsmxt-work")).unwrap();
        let found = discover_export_dir(temp.path()).unwrap();
        assert_eq!(found, temp.path().join("DICOM_1234"));
        fs::create_dir_all(temp.path().join("DICOM_5678")).unwrap();
        assert!(discover_export_dir(temp.path()).is_err());

        // Multi-series discovery succeeds when within max_expected and fails closed above it.
        let found_multi = discover_export_dirs(temp.path(), 2).unwrap();
        assert_eq!(
            found_multi,
            vec![
                temp.path().join("DICOM_1234"),
                temp.path().join("DICOM_5678")
            ]
        );
        assert!(matches!(
            discover_export_dirs(temp.path(), 1),
            Err(PrideError::UnexpectedExportSet {
                max_expected: 1,
                found: 2,
                ..
            })
        ));
    }

    #[test]
    fn resolve_exporter_path_respects_precedence_fallbacks_and_rejects_bad_overrides() {
        let temp = tempfile::tempdir().unwrap();
        let cli_exp = temp.path().join("cli_exporter.exe");
        let env_exp = temp.path().join("env_exporter.exe");
        let fallback_exp = temp.path().join("fallback_exporter.exe");
        fs::write(&cli_exp, b"cli").unwrap();
        fs::write(&env_exp, b"env").unwrap();
        fs::write(&fallback_exp, b"fallback").unwrap();

        let missing_primary = temp.path().join("missing_mipnet.exe");
        let candidates = [
            missing_primary.to_str().unwrap(),
            fallback_exp.to_str().unwrap(),
        ];

        // 1. CLI override takes priority over env and candidates.
        assert_eq!(
            resolve_exporter_path(Some(&cli_exp), Some(env_exp.as_os_str()), &candidates).unwrap(),
            cli_exp
        );
        // 2. Env override takes priority over candidates.
        assert_eq!(
            resolve_exporter_path(None, Some(env_exp.as_os_str()), &candidates).unwrap(),
            env_exp
        );
        // 3. Falls back to second candidate when primary Mipnet91x64 path is absent.
        assert_eq!(
            resolve_exporter_path(None, None, &candidates).unwrap(),
            fallback_exp
        );
        // 4. Empty env string falls through to candidate discovery.
        assert_eq!(
            resolve_exporter_path(None, Some(OsStr::new("")), &candidates).unwrap(),
            fallback_exp
        );
        // 5. Missing explicit CLI or env override fails closed without falling back.
        let missing_explicit = temp.path().join("nope.exe");
        assert!(matches!(
            resolve_exporter_path(Some(&missing_explicit), None, &candidates),
            Err(PrideError::ExporterNotFound { .. })
        ));
        assert!(matches!(
            resolve_exporter_path(None, Some(missing_explicit.as_os_str()), &candidates),
            Err(PrideError::ExporterNotFound { .. })
        ));
        // 6. Whitespace-only, control-char, or relative explicit override fails closed.
        assert!(matches!(
            resolve_exporter_path(None, Some(OsStr::new("   ")), &candidates),
            Err(PrideError::InvalidExporterOverride { .. })
        ));
        assert!(matches!(
            resolve_exporter_path(Some(Path::new("bad\npath.exe")), None, &candidates),
            Err(PrideError::InvalidExporterOverride { .. })
        ));
        assert!(matches!(
            resolve_exporter_path(Some(Path::new("relative_exporter.exe")), None, &candidates),
            Err(PrideError::InvalidExporterOverride { .. })
        ));
        assert!(matches!(
            resolve_exporter_path(None, Some(OsStr::new("./exp.sh")), &candidates),
            Err(PrideError::InvalidExporterOverride { .. })
        ));
        // 7. Missing all candidates lists searched paths.
        let missing_only = [missing_primary.to_str().unwrap()];
        assert!(matches!(
            resolve_exporter_path(None, None, &missing_only),
            Err(PrideError::ExporterNotFound { searched }) if searched == vec![missing_primary.clone()]
        ));
        // 8. discover_export_dirs returns UnexpectedExportSet when zero directories exist.
        let empty_in = temp.path().join("empty_in");
        fs::create_dir_all(&empty_in).unwrap();
        assert!(matches!(
            discover_export_dirs(&empty_in, 2),
            Err(PrideError::UnexpectedExportSet {
                max_expected: 2,
                found: 0,
                ..
            })
        ));
        // 9. Mode-scoped auto-discovery candidates isolate Guid from LegacyRoid fallbacks.
        assert_eq!(
            exporter_candidates_for_mode(InvocationMode::Guid),
            vec![DEFAULT_PRIDE_EXPORTER]
        );
        let legacy_cands = exporter_candidates_for_mode(InvocationMode::LegacyRoid);
        assert_eq!(legacy_cands[0], DEFAULT_PRIDE_EXPORTER);
        assert_eq!(&legacy_cands[1..], FALLBACK_PRIDE_EXPORTERS);

        // 10. Source reporting distinguishes cli, env, and auto.
        let resolved_cli =
            resolve_exporter_with_source(Some(&cli_exp), Some(env_exp.as_os_str()), &candidates)
                .unwrap();
        assert_eq!(resolved_cli.source, ExporterSource::Cli);
        let resolved_env =
            resolve_exporter_with_source(None, Some(env_exp.as_os_str()), &candidates).unwrap();
        assert_eq!(resolved_env.source, ExporterSource::Env);
        let resolved_auto = resolve_exporter_with_source(None, None, &candidates).unwrap();
        assert_eq!(resolved_auto.source, ExporterSource::Auto);

        // 11. Ancestor symlinks and `.` / `..` traversal components (including interior `.`) are refused.
        let traversal = temp.path().join("..").join("cli_exporter.exe");
        assert!(matches!(
            resolve_exporter_path(Some(&traversal), None, &candidates),
            Err(PrideError::InvalidExporterOverride { .. })
        ));
        let interior_dot = PathBuf::from(format!("{}/./cli_exporter.exe", temp.path().display()));
        assert!(matches!(
            resolve_exporter_path(Some(&interior_dot), None, &candidates),
            Err(PrideError::InvalidExporterOverride { .. })
        ));
        assert!(is_exporter_candidate_absent(&std::io::Error::new(
            ErrorKind::NotFound,
            "missing"
        )));
        assert!(!is_exporter_candidate_absent(&std::io::Error::new(
            ErrorKind::PermissionDenied,
            "denied"
        )));

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let real_dir = temp.path().join("real_bin");
            fs::create_dir_all(&real_dir).unwrap();
            let real_exe = real_dir.join("exporter.exe");
            fs::write(&real_exe, b"exe").unwrap();
            let link_dir = temp.path().join("link_bin");
            symlink(&real_dir, &link_dir).unwrap();
            let via_link = link_dir.join("exporter.exe");
            assert!(matches!(
                resolve_exporter_path(Some(&via_link), None, &candidates),
                Err(PrideError::SymlinkRefused { .. })
            ));
            let via_link_str = via_link.to_str().unwrap();
            assert!(matches!(
                resolve_exporter_path(None, None, &[via_link_str]),
                Err(PrideError::SymlinkRefused { .. })
            ));
        }
    }

    #[test]
    fn prepare_replay_rejects_overlapping_or_dirty_directories_and_creates_clean_workspace() {
        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("dicom_in");
        let bundle = temp.path().join("bundle");
        let output = temp.path().join("dicom_out");
        let work = temp.path().join("work_dir");
        fs::create_dir_all(&input).unwrap();
        fs::create_dir_all(&bundle).unwrap();

        // Overlapping output inside input must be rejected.
        assert!(JobWorkspace::prepare_replay(&input, &work, &input.join("out"), &bundle).is_err());
        // Overlapping work inside bundle must be rejected.
        assert!(
            JobWorkspace::prepare_replay(&input, &bundle.join("work"), &output, &bundle).is_err()
        );
        // Unresolved `..` traversal trying to escape into input (`missing/../dicom_in/work`)
        // must be rejected BEFORE creating any directory inside `dicom_in`.
        let traversal_work = temp
            .path()
            .join("missing")
            .join("..")
            .join("dicom_in")
            .join("work");
        assert!(JobWorkspace::prepare_replay(&input, &traversal_work, &output, &bundle).is_err());
        assert!(!input.join("work").exists());
        // Clean disjoint directories succeed.
        let ws = JobWorkspace::prepare_replay(&input, &work, &output, &bundle).unwrap();
        assert!(ws.derived_dir.is_dir());
        assert!(ws.output_dir.is_dir());
        // Re-running against an existing work directory must fail closed.
        assert!(JobWorkspace::prepare_replay(&input, &work, &output, &bundle).is_err());

        #[cfg(windows)]
        {
            assert!(paths_overlap(
                Path::new(r"\\server\share\study"),
                Path::new(r"\\?\UNC\SERVER\Share\study\work")
            ));
            assert!(paths_overlap(
                Path::new(r"C:\replay\É"),
                Path::new(r"\\?\c:\replay\é\out")
            ));
        }
    }

    #[test]
    fn strip_windows_verbatim_simplifies_safe_drive_and_unc_paths_and_preserves_unsafe_ones() {
        assert_eq!(
            strip_windows_verbatim(Path::new(r"\\?\G:\Pride\PrideInternalInputseries\job_1")),
            PathBuf::from(r"G:\Pride\PrideInternalInputseries\job_1")
        );
        assert_eq!(
            strip_windows_verbatim(Path::new(r"\\?\UNC\fileserver\pride\job_1")),
            PathBuf::from(r"\\fileserver\pride\job_1")
        );
        assert_eq!(
            strip_windows_verbatim(Path::new(r"\\?\unc\fileserver\pride\job_1")),
            PathBuf::from(r"\\fileserver\pride\job_1")
        );
        // Non-verbatim paths pass through unchanged.
        assert_eq!(
            strip_windows_verbatim(Path::new("/tmp/pride/job_1")),
            PathBuf::from("/tmp/pride/job_1")
        );
        // Volume GUID paths, trailing spaces/dots, reserved DOS device names, and long paths stay verbatim.
        let vol = Path::new(r"\\?\Volume{12345678-1234-1234-1234-1234567890ab}\job");
        assert_eq!(strip_windows_verbatim(vol), vol);
        let trailing_space = Path::new(r"\\?\C:\pride\bad ");
        assert_eq!(strip_windows_verbatim(trailing_space), trailing_space);
        let reserved = Path::new(r"\\?\C:\pride\CON\job");
        assert_eq!(strip_windows_verbatim(reserved), reserved);
        let long_path = format!(r"\\?\C:\pride\{}", "a".repeat(250));
        assert_eq!(
            strip_windows_verbatim(Path::new(&long_path)),
            PathBuf::from(&long_path)
        );
    }
}
