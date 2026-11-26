//! PRIDE workspace directory discipline and `DICOM_<id>` export discovery.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::{
    PrideError, Result, DEFAULT_PRIDE_EXPORTER, DEFAULT_PRIDE_INPUT_ROOT, DEFAULT_PRIDE_OUTPUT_ROOT,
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
}

fn canonicalize_dir(path: &Path, action: &'static str) -> Result<PathBuf> {
    reject_if_symlink(path)?;
    fs::canonicalize(path).map_err(|source| PrideError::Io {
        action,
        path: path.to_path_buf(),
        source,
    })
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
    }
}
