//! Argument-vector subprocess invocation with full stdout/stderr log capture.

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::{PrideError, Result};

/// Open `log_path` for writing without ever following a symbolic link or racing truncation.
fn open_log_no_symlink(log_path: &Path) -> Result<File> {
    let cleaned: PathBuf = log_path.components().collect();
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

    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

        // Open WITHOUT following reparse points (symlinks/junctions) and WITHOUT truncating,
        // validate handle attributes via GetFileInformationByHandle, then truncate atomically.
        let file = OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&cleaned)
            .map_err(|source| PrideError::Io {
                action: "opening existing child log without following reparse points",
                path: cleaned.clone(),
                source,
            })?;
        let fstat = file.metadata().map_err(|source| PrideError::Io {
            action: "verifying opened child log attributes",
            path: cleaned.clone(),
            source,
        })?;
        if (fstat.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 || !fstat.is_file() {
            return Err(PrideError::Io {
                action: "refusing to follow symlink or reparse point for child log",
                path: cleaned,
                source: std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "child log path must be a regular file, not a reparse point",
                ),
            });
        }
        file.set_len(0).map_err(|source| PrideError::Io {
            action: "truncating child log",
            path: cleaned,
            source,
        })?;
        Ok(file)
    }
    #[cfg(not(windows))]
    {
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
