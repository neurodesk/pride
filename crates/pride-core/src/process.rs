//! Argument-vector subprocess invocation with full stdout/stderr log capture.

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::{PrideError, Result};

/// Reject any Windows reparse point (symbolic link, directory junction, or mount point) along
/// `parent`'s existing ancestor chain so neither exclusive creation nor reopening can be
/// redirected through an ancestor junction.
#[cfg(windows)]
fn verify_windows_ancestors_no_reparse(parent: &Path) -> Result<()> {
    use std::os::windows::fs::MetadataExt;

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

    for ancestor in parent.ancestors() {
        if ancestor.as_os_str().is_empty() || ancestor.parent().is_none() {
            continue;
        }
        let meta = fs::symlink_metadata(ancestor).map_err(|source| PrideError::Io {
            action: "inspecting child log ancestor directory",
            path: ancestor.to_path_buf(),
            source,
        })?;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
            || meta.file_type().is_symlink()
            || !meta.is_dir()
        {
            return Err(PrideError::Io {
                action: "refusing child log under symbolic link or reparse point ancestor",
                path: ancestor.to_path_buf(),
                source: std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "child log ancestor directory must not be a symlink or reparse point",
                ),
            });
        }
    }
    Ok(())
}

/// Open `log_path` for writing without ever following a symbolic link or racing truncation.
fn open_log_no_symlink(log_path: &Path) -> Result<File> {
    let cleaned: PathBuf = log_path.components().collect();

    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

        let parent = cleaned
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        verify_windows_ancestors_no_reparse(parent)?;
        let expected_parent = fs::canonicalize(parent).map_err(|source| PrideError::Io {
            action: "canonicalizing child log parent directory",
            path: parent.to_path_buf(),
            source,
        })?;
        verify_windows_ancestors_no_reparse(&expected_parent)?;
        let file_name = cleaned.file_name().ok_or_else(|| PrideError::Io {
            action: "validating child log filename",
            path: cleaned.clone(),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "child log path has no filename",
            ),
        })?;
        let anchored_path = expected_parent.join(file_name);

        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&anchored_path)
        {
            Ok(file) => {
                // Re-verify ancestor chain post-open in case a junction raced in before create.
                verify_windows_ancestors_no_reparse(&expected_parent)?;
                let fstat = file.metadata().map_err(|source| PrideError::Io {
                    action: "verifying newly created child log attributes",
                    path: anchored_path.clone(),
                    source,
                })?;
                if (fstat.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 || !fstat.is_file()
                {
                    return Err(PrideError::Io {
                        action: "refusing reparse point created for child log",
                        path: anchored_path,
                        source: std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "child log handle is a reparse point or non-regular file",
                        ),
                    });
                }
                return Ok(file);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(source) => {
                return Err(PrideError::Io {
                    action: "creating child log",
                    path: anchored_path,
                    source,
                });
            }
        }

        // Open WITHOUT following reparse points and WITHOUT truncating, validate both ancestor
        // chain and opened handle attributes via GetFileInformationByHandle, then truncate.
        let file = OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&anchored_path)
            .map_err(|source| PrideError::Io {
                action: "opening existing child log without following reparse points",
                path: anchored_path.clone(),
                source,
            })?;
        verify_windows_ancestors_no_reparse(&expected_parent)?;
        let fstat = file.metadata().map_err(|source| PrideError::Io {
            action: "verifying opened child log attributes",
            path: anchored_path.clone(),
            source,
        })?;
        if (fstat.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 || !fstat.is_file() {
            return Err(PrideError::Io {
                action: "refusing to follow symlink or reparse point for child log",
                path: anchored_path,
                source: std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "child log path must be a regular file, not a reparse point",
                ),
            });
        }
        let post_parent = fs::canonicalize(parent).map_err(|source| PrideError::Io {
            action: "re-verifying child log parent directory",
            path: parent.to_path_buf(),
            source,
        })?;
        if post_parent != expected_parent {
            return Err(PrideError::Io {
                action: "refusing child log whose ancestor directory changed during open",
                path: anchored_path,
                source: std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "child log parent directory redirected during open",
                ),
            });
        }
        file.set_len(0).map_err(|source| PrideError::Io {
            action: "truncating child log",
            path: anchored_path,
            source,
        })?;
        Ok(file)
    }
    #[cfg(not(windows))]
    {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&cleaned)
        {
            Ok(file) => return Ok(file),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(source) => {
                return Err(PrideError::Io {
                    action: "creating child log",
                    path: cleaned,
                    source,
                });
            }
        }

        let lstat = fs::symlink_metadata(&cleaned).map_err(|source| PrideError::Io {
            action: "inspecting existing child log",
            path: cleaned.clone(),
            source,
        })?;
        if lstat.file_type().is_symlink() || !lstat.is_file() {
            return Err(PrideError::Io {
                action: "refusing to follow symlink or non-regular file for child log",
                path: cleaned,
                source: std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "child log path must be a regular file, not a symbolic link",
                ),
            });
        }

        // Open WITHOUT `.truncate(true)` first, verify inode/device identity against `lstat`, and
        // only then truncate via `set_len(0)` so a racing symlink swap can never truncate a victim.
        let file = OpenOptions::new()
            .write(true)
            .open(&cleaned)
            .map_err(|source| PrideError::Io {
                action: "opening existing child log",
                path: cleaned.clone(),
                source,
            })?;
        let fstat = file.metadata().map_err(|source| PrideError::Io {
            action: "verifying opened child log identity",
            path: cleaned.clone(),
            source,
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if fstat.dev() != lstat.dev() || fstat.ino() != lstat.ino() || !fstat.is_file() {
                return Err(PrideError::Io {
                    action: "refusing child log whose path changed during open",
                    path: cleaned,
                    source: std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "child log file identity changed between lstat and open",
                    ),
                });
            }
        }
        #[cfg(not(unix))]
        {
            if !fstat.is_file() {
                return Err(PrideError::Io {
                    action: "refusing non-regular child log",
                    path: cleaned,
                    source: std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "child log path is not a regular file",
                    ),
                });
            }
        }
        file.set_len(0).map_err(|source| PrideError::Io {
            action: "truncating child log",
            path: cleaned,
            source,
        })?;
        Ok(file)
    }
}

/// Execute `program` with `args` using direct argument-vector spawning (never a shell),
/// redirecting both stdout and stderr into `log_path`.
///
/// # Errors
/// Returns [`PrideError::Io`] if the log file cannot be created (or is a symbolic link),
/// [`PrideError::ProcessStart`] if spawning fails, or
/// [`PrideError::ProcessFailed`] if the child exits non-zero.
pub fn run_captured<P, I, S>(program: P, args: I, log_path: &Path) -> Result<()>
where
    P: AsRef<OsStr>,
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let program_ref = program.as_ref();
    let program_label = program_ref.to_string_lossy().into_owned();

    let stdout_file = open_log_no_symlink(log_path)?;
    let stderr_file = stdout_file.try_clone().map_err(|source| PrideError::Io {
        action: "duplicating child log handle",
        path: log_path.to_path_buf(),
        source,
    })?;

    let status = Command::new(program_ref)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file))
        .status()
        .map_err(|source| PrideError::ProcessStart {
            program: program_label.clone(),
            source,
        })?;

    if !status.success() {
        return Err(PrideError::ProcessFailed {
            program: program_label,
            detail: format!("exited with {status}; see {}", log_path.display()),
        });
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn run_captured_refuses_to_truncate_symlinked_log_target() {
        let temp = tempfile::tempdir().unwrap();
        let victim = temp.path().join("victim.txt");
        fs::write(&victim, "keep-me-intact").unwrap();
        let symlink_log = temp.path().join("self-check.log");
        std::os::unix::fs::symlink(&victim, &symlink_log).unwrap();

        let err = run_captured("/bin/true", std::iter::empty::<&str>(), &symlink_log).unwrap_err();
        assert!(matches!(err, PrideError::Io { .. }));
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep-me-intact");
    }
}
