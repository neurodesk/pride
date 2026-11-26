//! Atomic, size-verified multi-series DICOM publication into the PRIDE output directory.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use crate::paths::{ensure_empty_dir, reject_if_symlink};
use crate::{PrideError, Result};

/// Format a non-colliding derived DICOM filename for multi-series PRIDE publication.
pub fn derived_filename(series_index: usize, slice_index: usize) -> String {
    format!("S{series_index:02}_IM_{slice_index:04}.dcm")
}

/// Return `true` when `name` matches `S{2+digits}_IM_{4+digits}.dcm` (non-colliding derived naming).
pub fn is_valid_derived_filename(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".dcm") else {
        return false;
    };
    let Some(rest) = stem.strip_prefix('S') else {
        return false;
    };
    let Some((series_part, slice_part)) = rest.split_once("_IM_") else {
        return false;
    };
    series_part.len() >= 2
        && series_part.bytes().all(|b| b.is_ascii_digit())
        && slice_part.len() >= 4
        && slice_part.bytes().all(|b| b.is_ascii_digit())
}

/// Copy all staged derived DICOM files (`S<nn>_IM_<nnnn>.dcm`) from `derived_dir` into an empty
/// `output_dir` using exclusive file creation (`create_new`), refusing symlinks, verifying byte
/// lengths, and cleaning up partial copies if an error occurs mid-publication.
///
/// Originals remain intact inside `derived_dir` for post-job inspection.
///
/// # Errors
/// Returns [`PrideError::DirectoryNotClean`], [`PrideError::NoDerivedDicoms`],
/// [`PrideError::SymlinkRefused`], [`PrideError::PublishSizeMismatch`], or [`PrideError::Io`].
pub fn publish_derived_dicoms(derived_dir: &Path, output_dir: &Path) -> Result<Vec<PathBuf>> {
    reject_if_symlink(derived_dir)?;
    reject_if_symlink(output_dir)?;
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
            && entry
                .file_name()
                .to_str()
                .is_some_and(is_valid_derived_filename)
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
        let result = copy_exclusive_verified(&source, &destination);
        match result {
            Ok(()) => published.push(destination),
            Err(err) => {
                for partial in &published {
                    let _ = fs::remove_file(partial);
                }
                let _ = fs::remove_file(&destination);
                return Err(err);
            }
        }
    }

    Ok(published)
}

fn copy_exclusive_verified(source: &Path, destination: &Path) -> Result<()> {
    let expected_len = fs::metadata(source)
        .map_err(|err| PrideError::Io {
            action: "stat staged DICOM",
            path: source.to_path_buf(),
            source: err,
        })?
        .len();
    let mut reader = File::open(source).map_err(|err| PrideError::Io {
        action: "opening staged DICOM",
        path: source.to_path_buf(),
        source: err,
    })?;
    let mut writer = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .map_err(|err| {
            if err.kind() == io::ErrorKind::AlreadyExists {
                PrideError::DirectoryNotClean {
                    kind: "output DICOM file",
                    path: destination.to_path_buf(),
                }
            } else {
                PrideError::Io {
                    action: "creating published DICOM",
                    path: destination.to_path_buf(),
                    source: err,
                }
            }
        })?;
    let written = io::copy(&mut reader, &mut writer).map_err(|err| PrideError::Io {
        action: "copying derived DICOM to PRIDE output",
        path: destination.to_path_buf(),
        source: err,
    })?;
    writer.sync_all().map_err(|err| PrideError::Io {
        action: "flushing published DICOM",
        path: destination.to_path_buf(),
        source: err,
    })?;
    if written != expected_len {
        return Err(PrideError::PublishSizeMismatch {
            destination: destination.to_path_buf(),
            expected: expected_len,
            actual: written,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publishes_only_valid_derived_filenames_and_preserves_originals() {
        let temp = tempfile::tempdir().unwrap();
        let derived = temp.path().join("derived");
        let output = temp.path().join("output");
        fs::create_dir_all(&derived).unwrap();
        fs::create_dir_all(&output).unwrap();

        let f1 = derived.join(derived_filename(1, 1));
        let f2 = derived.join(derived_filename(2, 1));
        let stray = derived.join("stray.dcm");
        fs::write(&f1, b"dicom-series-1").unwrap();
        fs::write(&f2, b"dicom-series-2").unwrap();
        fs::write(&stray, b"ignore-me").unwrap();

        let copied = publish_derived_dicoms(&derived, &output).unwrap();
        assert_eq!(copied.len(), 2);
        assert!(f1.is_file());
        assert!(output.join("S01_IM_0001.dcm").is_file());
        assert!(output.join("S02_IM_0001.dcm").is_file());
        assert!(!output.join("stray.dcm").exists());
    }
}
