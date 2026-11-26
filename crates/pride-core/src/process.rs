//! Argument-vector subprocess invocation with full stdout/stderr log capture.

use std::ffi::OsStr;
use std::fs::File;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::{PrideError, Result};

#[cfg(windows)]
mod win_no_reparse {
    use std::ffi::{c_void, OsStr};
    use std::fs::File;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
    use std::path::{Component, Path, PathBuf, Prefix};

    use crate::{PrideError, Result};

    const OBJ_CASE_INSENSITIVE: u32 = 0x0000_0040;
    const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
    const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x0000_0020;
    const FILE_NON_DIRECTORY_FILE: u32 = 0x0000_0040;
    const FILE_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    const FILE_SHARE_ALL: u32 = 0x0000_0007;
    const FILE_OPEN: u32 = 0x0000_0001;
    const FILE_OPEN_IF: u32 = 0x0000_0003;
    // FILE_TRAVERSE (0x20) | FILE_READ_ATTRIBUTES (0x80) | SYNCHRONIZE (0x0010_0000)
    const DIR_ACCESS: u32 = 0x0010_00A0;
    // FILE_WRITE_DATA (0x02) | FILE_APPEND_DATA (0x04) | FILE_WRITE_EA (0x10)
    // | FILE_READ_ATTRIBUTES (0x80) | FILE_WRITE_ATTRIBUTES (0x100)
    // | READ_CONTROL (0x0002_0000) | SYNCHRONIZE (0x0010_0000)
    const LEAF_LOG_ACCESS: u32 = 0x0012_0196;

    #[repr(C)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: *const u16,
    }

    #[repr(C)]
    struct ObjectAttributes {
        length: u32,
        root_directory: *mut c_void,
        object_name: *const UnicodeString,
        attributes: u32,
        security_descriptor: *mut c_void,
        security_quality_of_service: *mut c_void,
    }

    #[repr(C)]
    struct IoStatusBlock {
        status_or_pointer: usize,
        information: usize,
    }

    #[link(name = "ntdll")]
    extern "system" {
        fn NtCreateFile(
            file_handle: *mut *mut c_void,
            desired_access: u32,
            object_attributes: *const ObjectAttributes,
            io_status_block: *mut IoStatusBlock,
            allocation_size: *const i64,
            file_attributes: u32,
            share_access: u32,
            create_disposition: u32,
            create_options: u32,
            ea_buffer: *mut c_void,
            ea_length: u32,
        ) -> i32;
    }

    /// Open one NT object handle via `NtCreateFile` with `FILE_OPEN_REPARSE_POINT` relative to
    /// `root_directory` (or absolute NT prefix when `root_directory` is null).
    fn nt_create_single(
        root_directory: *mut c_void,
        name_utf16: &[u16],
        desired_access: u32,
        create_disposition: u32,
        create_options: u32,
        display_path: &Path,
        action: &'static str,
    ) -> Result<File> {
        let byte_len = name_utf16
            .len()
            .checked_mul(2)
            .and_then(|n| u16::try_from(n).ok())
            .ok_or_else(|| PrideError::Io {
                action,
                path: display_path.to_path_buf(),
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "Windows NT path component exceeds u16 UNICODE_STRING limit",
                ),
            })?;
        let unicode_name = UnicodeString {
            length: byte_len,
            maximum_length: byte_len,
            buffer: name_utf16.as_ptr(),
        };
        let obj_attrs = ObjectAttributes {
            length: std::mem::size_of::<ObjectAttributes>() as u32,
            root_directory,
            object_name: &unicode_name,
            attributes: OBJ_CASE_INSENSITIVE,
            security_descriptor: std::ptr::null_mut(),
            security_quality_of_service: std::ptr::null_mut(),
        };
        let mut io_status = IoStatusBlock {
            status_or_pointer: 0,
            information: 0,
        };
        let mut raw_handle: *mut c_void = std::ptr::null_mut();

        // SAFETY: All pointers (`&mut raw_handle`, `&obj_attrs`, `&unicode_name`, `name_utf16`,
        // `&mut io_status`) remain valid and aligned for the synchronous `NtCreateFile` syscall.
        // On NT_SUCCESS (`status >= 0`), `raw_handle` is a newly created kernel handle that we
        // immediately transfer into RAII `OwnedHandle` -> `File`.
        let status = unsafe {
            NtCreateFile(
                &mut raw_handle,
                desired_access,
                &obj_attrs,
                &mut io_status,
                std::ptr::null(),
                FILE_ATTRIBUTE_NORMAL,
                FILE_SHARE_ALL,
                create_disposition,
                create_options,
                std::ptr::null_mut(),
                0,
            )
        };
        if status < 0 || raw_handle.is_null() {
            return Err(PrideError::Io {
                action,
                path: display_path.to_path_buf(),
                source: std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("NtCreateFile failed with NTSTATUS 0x{:08X}", status as u32),
                ),
            });
        }
        // SAFETY: `NtCreateFile` succeeded and returned an exclusive valid Windows kernel handle.
        let owned = unsafe { OwnedHandle::from_raw_handle(raw_handle as RawHandle) };
        Ok(File::from(owned))
    }

    fn encode_wide(os: &OsStr) -> Vec<u16> {
        os.encode_wide().collect()
    }

    /// Open `log_path` on Windows by walking every ancestor directory component one handle at a
    /// time relative to the previously opened directory handle (`RootDirectory`) with
    /// `FILE_OPEN_REPARSE_POINT`, verifying via `GetFileInformationByHandle` that NO ancestor or
    /// leaf is a reparse point (symlink/junction/mount point), and only then truncating via
    /// `set_len(0)`. This eliminates ancestor-junction and leaf-symlink TOCTOU races on both
    /// creation and reopening.
    pub fn open_log_no_reparse_windows(log_path: &Path) -> Result<File> {
        let abs = if log_path.is_absolute() {
            log_path.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(|source| PrideError::Io {
                    action: "resolving current directory for child log",
                    path: log_path.to_path_buf(),
                    source,
                })?
                .join(log_path)
        };

        let mut nt_root: Option<String> = None;
        let mut normal_parts: Vec<&OsStr> = Vec::new();
        for comp in abs.components() {
            match comp {
                Component::Prefix(prefix) => match prefix.kind() {
                    Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => {
                        let letter = char::from(drive);
                        nt_root = Some(format!("\\??\\{letter}:\\"));
                    }
                    Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                        nt_root = Some(format!(
                            "\\??\\UNC\\{}\\{}\\",
                            server.to_string_lossy(),
                            share.to_string_lossy()
                        ));
                    }
                    _ => {
                        return Err(PrideError::Io {
                            action: "validating Windows path prefix for child log",
                            path: abs,
                            source: std::io::Error::new(
                                std::io::ErrorKind::InvalidInput,
                                "unsupported Windows path prefix for child log",
                            ),
                        });
                    }
                },
                Component::RootDir | Component::CurDir => {}
                Component::ParentDir => {
                    if normal_parts.pop().is_none() {
                        return Err(PrideError::Io {
                            action: "normalizing child log path",
                            path: abs,
                            source: std::io::Error::new(
                                std::io::ErrorKind::InvalidInput,
                                "child log path escapes volume root",
                            ),
                        });
                    }
                }
                Component::Normal(part) => normal_parts.push(part),
            }
        }

        let Some(root_str) = nt_root else {
            return Err(PrideError::Io {
                action: "resolving Windows volume root for child log",
                path: abs,
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "child log path has no Windows volume prefix",
                ),
            });
        };
        let Some((&leaf_name, dir_parts)) = normal_parts.split_last() else {
            return Err(PrideError::Io {
                action: "validating child log filename",
                path: abs,
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "child log path has no filename",
                ),
            });
        };

        let root_wide: Vec<u16> = root_str.encode_utf16().collect();
        let mut dir_handle = nt_create_single(
            std::ptr::null_mut(),
            &root_wide,
            DIR_ACCESS,
            FILE_OPEN,
            FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            &abs,
            "opening Windows volume root for child log",
        )?;

        let mut walked = PathBuf::from(&root_str);
        for &segment in dir_parts {
            walked.push(segment);
            let seg_wide = encode_wide(segment);
            let next_dir = nt_create_single(
                dir_handle.as_raw_handle() as *mut c_void,
                &seg_wide,
                DIR_ACCESS,
                FILE_OPEN,
                FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
                &walked,
                "traversing child log ancestor directory without reparse",
            )?;
            let meta = next_dir.metadata().map_err(|source| PrideError::Io {
                action: "verifying child log ancestor handle attributes",
                path: walked.clone(),
                source,
            })?;
            if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 || !meta.is_dir() {
                return Err(PrideError::Io {
                    action: "refusing symbolic link or junction ancestor for child log",
                    path: walked,
                    source: std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "child log ancestor directory is a reparse point",
                    ),
                });
            }
            dir_handle = next_dir;
        }

        let leaf_wide = encode_wide(leaf_name);
        let file = nt_create_single(
            dir_handle.as_raw_handle() as *mut c_void,
            &leaf_wide,
            LEAF_LOG_ACCESS,
            FILE_OPEN_IF,
            FILE_NON_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            &abs,
            "opening child log relative to verified parent handle without reparse",
        )?;
        let fstat = file.metadata().map_err(|source| PrideError::Io {
            action: "verifying opened child log handle attributes",
            path: abs.clone(),
            source,
        })?;
        if (fstat.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 || !fstat.is_file() {
            return Err(PrideError::Io {
                action: "refusing symbolic link or reparse point for child log",
                path: abs,
                source: std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "child log handle is a reparse point or non-regular file",
                ),
            });
        }
        file.set_len(0).map_err(|source| PrideError::Io {
            action: "truncating verified child log handle",
            path: abs,
            source,
        })?;
        Ok(file)
    }
}

/// Open `log_path` for writing without ever following a symbolic link or racing truncation.
fn open_log_no_symlink(log_path: &Path) -> Result<File> {
    #[cfg(windows)]
    {
        win_no_reparse::open_log_no_reparse_windows(log_path)
    }
    #[cfg(not(windows))]
    {
        use std::fs::{self, OpenOptions};
        use std::path::PathBuf;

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
    use std::fs;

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
