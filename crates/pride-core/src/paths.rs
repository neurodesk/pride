//! PRIDE workspace directory discipline and `DICOM_<id>` export discovery.

use std::fs;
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

impl JobWorkspace {
    /// Prepare a fresh job workspace, refusing any pre-existing work directory or non-empty output directory.
    ///
    /// # Errors
    /// Returns [`PrideError::DirectoryNotClean`] or [`PrideError::Io`].
    pub fn prepare(env: &PrideEnvironment, guid: &str, work_dir_name: &str) -> Result<Self> {
        let input_dir = env.input_root.join(guid);
        let output_dir = env.output_root.join(guid);
        let work_dir = input_dir.join(work_dir_name);
        let derived_dir = work_dir.join("derived-dicom");

        if work_dir.exists() {
            return Err(PrideError::DirectoryNotClean {
                kind: "work directory",
                path: work_dir,
            });
        }

        for dir in [&input_dir, &output_dir, &work_dir, &derived_dir] {
            fs::create_dir_all(dir).map_err(|source| PrideError::Io {
                action: "creating directory",
                path: dir.clone(),
                source,
            })?;
        }

        ensure_empty_dir(&output_dir)?;

        Ok(Self {
            input_dir,
            output_dir,
            work_dir,
            derived_dir,
        })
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

/// Locate the single `DICOM_<id>` directory created by `PrideImportExport_win_cs.exe`.
///
/// # Errors
/// Returns [`PrideError::UnexpectedExportCount`], [`PrideError::SymlinkRefused`], or [`PrideError::Io`].
pub fn discover_export_dir(input_dir: &Path) -> Result<PathBuf> {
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

    if matches.len() != 1 {
        return Err(PrideError::UnexpectedExportCount {
            root: input_dir.to_path_buf(),
            found: matches.len(),
        });
    }
    Ok(matches.remove(0))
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
    fn refuses_existing_work_dir_and_non_empty_output() {
        let temp = tempfile::tempdir().unwrap();
        let env = PrideEnvironment {
            input_root: temp.path().join("in"),
            output_root: temp.path().join("out"),
            exporter: temp.path().join("exporter.exe"),
        };

        let ws = JobWorkspace::prepare(&env, "job1", "app-work").unwrap();
        assert!(ws.work_dir.is_dir());
        assert!(JobWorkspace::prepare(&env, "job1", "app-work").is_err());

        fs::create_dir_all(env.output_root.join("job2")).unwrap();
        fs::write(env.output_root.join("job2").join("stale.dcm"), b"x").unwrap();
        assert!(JobWorkspace::prepare(&env, "job2", "app-work").is_err());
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
