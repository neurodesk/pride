//! Atomic, size-verified multi-series DICOM publication into the PRIDE output directory.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::paths::{ensure_empty_dir, reject_if_symlink};
use crate::{PrideError, Result};

static STAGING_NONCE: AtomicU64 = AtomicU64::new(0);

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

/// Stage and publish all derived DICOM files (`S<nn>_IM_<nnnn>.dcm`) from `derived_dir` into an
/// empty `output_dir`.
///
/// Every file is first copied, flushed (`sync_all`), size-verified, and validated in a private
/// staging directory under `derived_dir`'s parent (inside `<app>-work`, never inside the PRIDE
/// output root) so partial or invalid files are never visible under final names in `output_dir`.
/// Completed files are then exposed individually via atomic non-overwriting same-volume hard links
/// (`fs::hard_link`), falling back to a kernel-enforced atomic no-replace rename
/// (`MoveFileExW(..., 0)` on Windows; `renameat2(..., RENAME_NOREPLACE)` on Linux) when the
/// same-volume filesystem does not support hard links. When `work_dir` and `output_dir` span
/// different volumes (e.g. offline `replay`), exposure falls back to an exclusive `create_new`
/// verified copy directly into `output_dir` (so a concurrent reader could observe a partial file
/// while a cross-volume copy is in flight, though Philips PRIDE always places input and output on
/// the same `G:` volume and only imports `output_dir` after `pride-runner` exits with status 0).
/// On any exposure error, best-effort rollback removes files created by this call without deleting
/// pre-existing files belonging to another writer.
///
/// Originals remain intact inside `derived_dir` for post-job inspection.
///
/// # Errors
/// Returns [`PrideError::DirectoryNotClean`], [`PrideError::NoDerivedDicoms`],
/// [`PrideError::SymlinkRefused`], [`PrideError::PublishSizeMismatch`], or [`PrideError::Io`].
pub fn publish_derived_dicoms(derived_dir: &Path, output_dir: &Path) -> Result<Vec<PathBuf>> {
    let staging_parent = derived_dir.parent().unwrap_or(derived_dir);
    publish_derived_dicoms_with_validator(derived_dir, output_dir, staging_parent, |_| Ok(()))
}

/// Stage and publish all derived DICOM files (`S<nn>_IM_<nnnn>.dcm`) from `derived_dir` into an
/// empty `output_dir`, staging private copies under `staging_parent` (typically `workspace.work_dir`,
/// keeping the PRIDE output root free of staging directories) and invoking `validate_staged` on the
/// exact private staged copies **after** copying/flushing and **immediately before** atomic exposure
/// into `output_dir`.
///
/// # Errors
/// Returns [`PrideError`] if validation, staging, or atomic exposure fails.
pub fn publish_derived_dicoms_with_validator<F>(
    derived_dir: &Path,
    output_dir: &Path,
    staging_parent: &Path,
    validate_staged: F,
) -> Result<Vec<PathBuf>>
where
    F: FnOnce(&[PathBuf]) -> std::result::Result<(), String>,
{
    reject_if_symlink(derived_dir)?;
    reject_if_symlink(output_dir)?;
    reject_if_symlink(staging_parent)?;
    ensure_empty_dir(output_dir)?;

    let mut sources = Vec::new();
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
            sources.push(path);
        }
    }
    sources.sort();

    if sources.is_empty() {
        return Err(PrideError::NoDerivedDicoms {
            dir: derived_dir.to_path_buf(),
        });
    }

    publish_verified_list_with_validator(&sources, output_dir, staging_parent, validate_staged)
}

fn publish_verified_list_with_validator<F>(
    sources: &[PathBuf],
    output_dir: &Path,
    staging_parent: &Path,
    validate_staged: F,
) -> Result<Vec<PathBuf>>
where
    F: FnOnce(&[PathBuf]) -> std::result::Result<(), String>,
{
    let nonce = STAGING_NONCE.fetch_add(1, Ordering::Relaxed);
    let staging_dir = staging_parent.join(format!(
        ".pride-publish-staging-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir(&staging_dir).map_err(|source| PrideError::Io {
        action: "creating publish staging directory",
        path: staging_dir.clone(),
        source,
    })?;

    let outcome = (|| -> Result<Vec<PathBuf>> {
        // Phase 1: copy, flush, and size-verify every file inside the private staging directory.
        let mut staged_files = Vec::with_capacity(sources.len());
        for source in sources {
            let Some(file_name) = source.file_name() else {
                continue;
            };
            let staged_path = staging_dir.join(file_name);
            copy_exclusive_verified(source, &staged_path)?;
            staged_files.push((staged_path, file_name.to_os_string()));
        }

        // Phase 1b: validate the exact private staged copies BEFORE exposing any file.
        let staged_paths: Vec<PathBuf> = staged_files.iter().map(|(p, _)| p.clone()).collect();
        validate_staged(&staged_paths)
            .map_err(|detail| PrideError::PublishValidationFailed { detail })?;

        // Phase 2: atomically expose completed files into output_dir, tracking only files created
        // by THIS call so rollback never deletes another writer's pre-existing file.
        let mut owned_published = Vec::with_capacity(staged_files.len());
        for (staged_path, file_name) in staged_files {
            let destination = output_dir.join(&file_name);
            match expose_staged_file(&staged_path, &destination) {
                Ok(()) => owned_published.push(destination),
                Err(err) => {
                    for owned in &owned_published {
                        let _ = fs::remove_file(owned);
                    }
                    return Err(err);
                }
            }
        }
        Ok(owned_published)
    })();

    let _ = fs::remove_dir_all(&staging_dir);
    outcome
}

fn is_cross_device(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::CrossesDevices {
        return true;
    }
    #[cfg(unix)]
    if let Some(code) = err.raw_os_error() {
        const EXDEV: i32 = 18;
        if code == EXDEV {
            return true;
        }
    }
    #[cfg(windows)]
    if let Some(code) = err.raw_os_error() {
        const ERROR_NOT_SAME_DEVICE: i32 = 17;
        if code == ERROR_NOT_SAME_DEVICE {
            return true;
        }
    }
    false
}

fn is_hardlink_unsupported(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::Unsupported {
        return true;
    }
    #[cfg(unix)]
    if let Some(code) = err.raw_os_error() {
        // ENOTSUP/EOPNOTSUPP, ENOSYS, EPERM (e.g. FAT/exFAT/FUSE mounts).
        if matches!(code, 1 | 38 | 45 | 95) {
            return true;
        }
    }
    #[cfg(windows)]
    if let Some(code) = err.raw_os_error() {
        // ERROR_INVALID_FUNCTION (1), ERROR_NOT_SUPPORTED (50).
        if matches!(code, 1 | 50) {
            return true;
        }
    }
    false
}

fn expose_staged_file(staged: &Path, destination: &Path) -> Result<()> {
    match fs::hard_link(staged, destination) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            Err(PrideError::DirectoryNotClean {
                kind: "output DICOM file",
                path: destination.to_path_buf(),
            })
        }
        Err(err) if is_cross_device(&err) => copy_exclusive_verified(staged, destination),
        Err(err) if is_hardlink_unsupported(&err) => {
            rename_no_replace_same_volume(staged, destination)
        }
        Err(source) => Err(PrideError::Io {
            action: "atomically linking staged DICOM into PRIDE output",
            path: destination.to_path_buf(),
            source,
        }),
    }
}

/// Atomically expose an already-completed, size-verified staged file on filesystems that do not
/// support hard links (e.g. FAT32/exFAT/SMB) via a single kernel-enforced atomic no-replace rename
/// (`MoveFileExW(..., 0)` on Windows; `renameat2(AT_FDCWD, ..., RENAME_NOREPLACE)` on Linux).
/// Fails closed if the destination already exists or the filesystem lacks atomic no-replace rename.
fn rename_no_replace_same_volume(staged: &Path, destination: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;

        #[link(name = "kernel32")]
        extern "system" {
            fn MoveFileExW(
                lp_existing_file_name: *const u16,
                lp_new_file_name: *const u16,
                dw_flags: u32,
            ) -> i32;
        }

        let src_wide: Vec<u16> = staged
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let dst_wide: Vec<u16> = destination
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // Flags = 0: same-volume atomic move WITHOUT MOVEFILE_REPLACE_EXISTING or MOVEFILE_COPY_ALLOWED.
        // SAFETY: both pointers are valid NUL-terminated UTF-16 buffers alive for the duration of the call.
        let ok = unsafe { MoveFileExW(src_wide.as_ptr(), dst_wide.as_ptr(), 0) };
        if ok != 0 {
            return Ok(());
        }
        const ERROR_FILE_EXISTS: i32 = 80;
        const ERROR_ALREADY_EXISTS: i32 = 183;

        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::AlreadyExists
            || matches!(
                err.raw_os_error(),
                Some(ERROR_FILE_EXISTS | ERROR_ALREADY_EXISTS)
            )
        {
            return Err(PrideError::DirectoryNotClean {
                kind: "output DICOM file",
                path: destination.to_path_buf(),
            });
        }
        Err(PrideError::Io {
            action: "atomically renaming staged DICOM into PRIDE output (no-replace)",
            path: destination.to_path_buf(),
            source: err,
        })
    }

    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        const AT_FDCWD: i32 = -100;
        const RENAME_NOREPLACE: u32 = 1;

        extern "C" {
            fn renameat2(
                olddirfd: i32,
                oldpath: *const std::ffi::c_char,
                newdirfd: i32,
                newpath: *const std::ffi::c_char,
                flags: u32,
            ) -> i32;
        }

        let src_c = CString::new(staged.as_os_str().as_bytes()).map_err(|_| PrideError::Io {
            action: "encoding staged DICOM path for atomic rename",
            path: staged.to_path_buf(),
            source: io::Error::new(
                io::ErrorKind::InvalidInput,
                "path contains interior NUL byte",
            ),
        })?;
        let dst_c =
            CString::new(destination.as_os_str().as_bytes()).map_err(|_| PrideError::Io {
                action: "encoding output DICOM path for atomic rename",
                path: destination.to_path_buf(),
                source: io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "path contains interior NUL byte",
                ),
            })?;
        // SAFETY: both pointers are valid NUL-terminated C strings alive for the duration of the call.
        let rc = unsafe {
            renameat2(
                AT_FDCWD,
                src_c.as_ptr(),
                AT_FDCWD,
                dst_c.as_ptr(),
                RENAME_NOREPLACE,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::AlreadyExists {
            return Err(PrideError::DirectoryNotClean {
                kind: "output DICOM file",
                path: destination.to_path_buf(),
            });
        }
        Err(PrideError::Io {
            action: "atomically renaming staged DICOM into PRIDE output (RENAME_NOREPLACE)",
            path: destination.to_path_buf(),
            source: err,
        })
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = staged;
        Err(PrideError::Io {
            action: "atomically renaming staged DICOM into PRIDE output (no-replace unsupported)",
            path: destination.to_path_buf(),
            source: io::Error::new(
                io::ErrorKind::Unsupported,
                "filesystem lacks hard links and platform lacks atomic no-replace rename",
            ),
        })
    }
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
    // Destination was newly created by THIS call; remove it if writing/flushing/verification fails.
    let copy_res: Result<()> = (|| {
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
    })();
    if let Err(err) = copy_res {
        let _ = fs::remove_file(destination);
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publishes_only_valid_derived_filenames_and_stages_inside_work_dir_not_output_root() {
        let temp = tempfile::tempdir().unwrap();
        let work_dir = temp.path().join("in").join("guid1").join("app-work");
        let derived = work_dir.join("derived-dicom");
        let output_root = temp.path().join("out");
        let output = output_root.join("guid1");
        fs::create_dir_all(&derived).unwrap();
        fs::create_dir_all(&output).unwrap();

        let f1 = derived.join(derived_filename(1, 1));
        let f2 = derived.join(derived_filename(2, 1));
        let stray = derived.join("stray.dcm");
        fs::write(&f1, b"dicom-series-1").unwrap();
        fs::write(&f2, b"dicom-series-2").unwrap();
        fs::write(&stray, b"ignore-me").unwrap();

        let copied =
            publish_derived_dicoms_with_validator(&derived, &output, &work_dir, |staged| {
                // Every staged file MUST live under work_dir, NEVER under output_root.
                for p in staged {
                    assert!(
                        p.starts_with(&work_dir),
                        "expected staged file under {}, got {}",
                        work_dir.display(),
                        p.display()
                    );
                }
                let out_root_entries: Vec<_> = fs::read_dir(&output_root)
                    .unwrap()
                    .map(|e| e.unwrap().file_name())
                    .collect();
                assert_eq!(out_root_entries, vec![std::ffi::OsString::from("guid1")]);
                Ok(())
            })
            .unwrap();
        assert_eq!(copied.len(), 2);
        assert!(f1.is_file());
        assert!(output.join("S01_IM_0001.dcm").is_file());
        assert!(output.join("S02_IM_0001.dcm").is_file());
        assert!(!output.join("stray.dcm").exists());
        // No staging directory left behind in either work_dir or output_root.
        let out_root_entries: Vec<_> = fs::read_dir(&output_root)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(out_root_entries, vec![std::ffi::OsString::from("guid1")]);
    }

    #[test]
    fn rollback_never_deletes_pre_existing_file_owned_by_another_writer() {
        let temp = tempfile::tempdir().unwrap();
        let work_dir = temp.path().join("work");
        let derived = work_dir.join("derived");
        let output = temp.path().join("output");
        fs::create_dir_all(&derived).unwrap();
        fs::create_dir_all(&output).unwrap();

        let f1 = derived.join(derived_filename(1, 1));
        let f2 = derived.join(derived_filename(2, 1));
        fs::write(&f1, b"series-1").unwrap();
        fs::write(&f2, b"series-2").unwrap();

        // Another writer already created S02_IM_0001.dcm in output_dir.
        let other_writers_file = output.join(derived_filename(2, 1));
        fs::write(&other_writers_file, b"do-not-delete").unwrap();

        let err = publish_verified_list_with_validator(&[f1, f2], &output, &work_dir, |_| Ok(()))
            .unwrap_err();
        assert!(matches!(err, PrideError::DirectoryNotClean { .. }));
        // S01 created by this call was rolled back, while the other writer's S02 remains untouched.
        assert!(!output.join(derived_filename(1, 1)).exists());
        assert_eq!(fs::read(&other_writers_file).unwrap(), b"do-not-delete");
    }

    #[test]
    fn exclusive_copy_fallback_recognizes_unsupported_hardlink_and_refuses_overwrite() {
        assert!(is_hardlink_unsupported(&io::Error::new(
            io::ErrorKind::Unsupported,
            "hard links unsupported",
        )));
        assert!(!is_hardlink_unsupported(&io::Error::new(
            io::ErrorKind::AlreadyExists,
            "file exists",
        )));

        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("staged.dcm");
        let dst = temp.path().join("S01_IM_0001.dcm");
        fs::write(&src, b"new-bytes").unwrap();
        fs::write(&dst, b"existing-bytes").unwrap();

        let err = copy_exclusive_verified(&src, &dst).unwrap_err();
        assert!(matches!(err, PrideError::DirectoryNotClean { .. }));
        assert_eq!(fs::read(&dst).unwrap(), b"existing-bytes");
        // Atomic no-replace rename must succeed on a fresh destination and fail closed
        // without overwriting an existing destination on Windows/Linux, and fail with Unsupported
        // on platforms lacking atomic no-replace rename.
        let src_rename = temp.path().join("staged_rename.dcm");
        let dst_rename = temp.path().join("out_rename.dcm");
        fs::write(&src_rename, b"new-bytes").unwrap();
        fs::write(&dst_rename, b"other-writer").unwrap();
        #[cfg(any(windows, target_os = "linux"))]
        {
            let rename_err = rename_no_replace_same_volume(&src_rename, &dst_rename).unwrap_err();
            assert!(matches!(rename_err, PrideError::DirectoryNotClean { .. }));
            assert_eq!(fs::read(&dst_rename).unwrap(), b"other-writer");
            fs::remove_file(&dst_rename).unwrap();
            rename_no_replace_same_volume(&src_rename, &dst_rename).unwrap();
            assert_eq!(fs::read(&dst_rename).unwrap(), b"new-bytes");
            assert!(!src_rename.exists());
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            let rename_err = rename_no_replace_same_volume(&src_rename, &dst_rename).unwrap_err();
            assert!(matches!(
                rename_err,
                PrideError::Io { ref source, .. } if source.kind() == io::ErrorKind::Unsupported
            ));
            assert_eq!(fs::read(&dst_rename).unwrap(), b"other-writer");
        }
    }
}
