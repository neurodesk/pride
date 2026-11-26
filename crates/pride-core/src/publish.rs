//! Atomic, size-verified multi-series DICOM publication into the PRIDE output directory.

use std::fs;
use std::path::{Path, PathBuf};

use crate::paths::ensure_empty_dir;
use crate::{PrideError, Result};

/// Format a non-colliding derived DICOM filename for multi-series PRIDE publication.
pub fn derived_filename(series_index: usize, slice_index: usize) -> String {
    format!("S{series_index:02}_IM_{slice_index:04}.dcm")
}

/// Copy all staged `*.dcm` files from `derived_dir` into an empty `output_dir`, refusing symlinks
/// and verifying every copied file's byte length.
///
/// Originals remain intact inside `derived_dir` for post-job inspection.
///
/// # Errors
/// Returns [`PrideError::DirectoryNotClean`], [`PrideError::NoDerivedDicoms`],
/// [`PrideError::SymlinkRefused`], [`PrideError::PublishSizeMismatch`], or [`PrideError::Io`].
pub fn publish_derived_dicoms(derived_dir: &Path, output_dir: &Path) -> Result<Vec<PathBuf>> {
    ensure_empty_dir(output_dir)?;

    let mut staged = Vec::new();
    let entries = fs::read_dir(derived_dir).map_err(|source| PrideError::Io {
        action: "listing derived DICOM directory",
        path: derived_dir.to_path_buf(),
        source,
    })?;

    for entry in entries {
        let entry = entry.map_err(|source| PrideError::Io {
            action: "reading derived DICOM entry",
            path: derived_dir.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|source| PrideError::Io {
            action: "inspecting derived DICOM entry",
            path: path.clone(),
            source,
        })?;
        if file_type.is_symlink() {
            return Err(PrideError::SymlinkRefused { path });
        }
        if file_type.is_file()
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("dcm"))
        {
            staged.push(path);
        }
    }
    staged.sort();

    if staged.is_empty() {
        return Err(PrideError::NoDerivedDicoms {
            dir: derived_dir.to_path_buf(),
        });
    }

    let mut published = Vec::with_capacity(staged.len());
    for source in staged {
        let Some(file_name) = source.file_name() else {
            continue;
        };
        let destination = output_dir.join(file_name);
        if destination.exists() {
            return Err(PrideError::DirectoryNotClean {
                kind: "output DICOM file",
                path: destination,
            });
        }
        let expected_len = fs::metadata(&source)
            .map_err(|err| PrideError::Io {
                action: "stat staged DICOM",
                path: source.clone(),
                source: err,
            })?
            .len();
        fs::copy(&source, &destination).map_err(|err| PrideError::Io {
            action: "copying derived DICOM to PRIDE output",
            path: destination.clone(),
            source: err,
        })?;
        let actual_len = fs::metadata(&destination)
            .map_err(|err| PrideError::Io {
                action: "verifying copied DICOM size",
                path: destination.clone(),
                source: err,
            })?
            .len();
        if actual_len != expected_len {
            return Err(PrideError::PublishSizeMismatch {
                destination,
                expected: expected_len,
                actual: actual_len,
            });
        }
        published.push(destination);
    }

    Ok(published)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publishes_multi_series_dicoms_and_preserves_originals() {
        let temp = tempfile::tempdir().unwrap();
        let derived = temp.path().join("derived");
        let output = temp.path().join("output");
        fs::create_dir_all(&derived).unwrap();
        fs::create_dir_all(&output).unwrap();

        let f1 = derived.join(derived_filename(1, 1));
        let f2 = derived.join(derived_filename(2, 1));
        fs::write(&f1, b"dicom-series-1").unwrap();
        fs::write(&f2, b"dicom-series-2").unwrap();

        let copied = publish_derived_dicoms(&derived, &output).unwrap();
        assert_eq!(copied.len(), 2);
        assert!(f1.is_file());
        assert!(output.join("S01_IM_0001.dcm").is_file());
        assert!(output.join("S02_IM_0001.dcm").is_file());
    }
}
