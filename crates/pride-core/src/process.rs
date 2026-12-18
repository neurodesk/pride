//! Argument-vector subprocess invocation with full stdout/stderr log capture.

use std::ffi::OsStr;
use std::fs::File;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::{PrideError, Result};

/// Default wall-clock timeout for preflight `self-check` commands (2 minutes).
pub const DEFAULT_SELF_CHECK_TIMEOUT: Duration = Duration::from_secs(120);
/// Default wall-clock timeout for `PrideImportExport_win_cs.exe` DICOM export (10 minutes).
pub const DEFAULT_EXPORT_TIMEOUT: Duration = Duration::from_secs(600);
/// Default wall-clock timeout for legacy R12.2.0 `PrideImportExport_win_cs.exe -t IMPDicom`
/// database import (20 minutes, longer than export to avoid interrupting scanner DB commits).
pub const DEFAULT_IMPORT_TIMEOUT: Duration = Duration::from_secs(1200);
/// Default wall-clock timeout for per-tool inference/conversion steps (`dcm2niix`, `qsmxt`, `synthseg`: 30 minutes).
pub const DEFAULT_ENGINE_TIMEOUT: Duration = Duration::from_secs(1800);
/// Environment variables stripped from untrusted/host inheritance before launching bundled webapps
/// so inherited Node/Electron/Python/linker/proxy settings cannot inject code or redirect network/TLS.
pub const CHILD_ENV_SCRUB_LIST: &[&str] = &[
    "NODE_OPTIONS",
    "NODE_PATH",
    "NODE_EXTRA_CA_CERTS",
    "NODE_REPL_EXTERNAL_MODULE",
    "NODE_TLS_REJECT_UNAUTHORIZED",
    "ELECTRON_RUN_AS_NODE",
    "PYTHONPATH",
    "PYTHONHOME",
    "LD_PRELOAD",
    "DYLD_INSERT_LIBRARIES",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "CURL_CA_BUNDLE",
    "REQUESTS_CA_BUNDLE",
];

/// Case-insensitive environment variable prefixes stripped from inherited child environments so
/// app-specific model-directory overrides (e.g. `NEURODESK_TOTALSEGMENTATOR_MODEL_DIR`,
/// `NEURODESK_BRAIN_EXTRACTION_MODEL_DIR`, `NEURODESK_MUSCLEMAP_MODEL_DIR`) can never redirect
/// bundled offline weights.
pub const CHILD_ENV_SCRUB_PREFIXES: &[&str] = &["NEURODESK_"];

const CHILD_WAIT_POLL_INTERVAL: Duration = Duration::from_millis(50);

#[cfg(windows)]
mod win_job {
    use std::ffi::c_void;
    use std::io;
    use std::mem::size_of;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;
    use std::ptr::{null, null_mut};

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
    const JOB_OBJECT_LIMIT_JOB_MEMORY: u32 = 0x0000_0200;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    pub(super) const CREATE_SUSPENDED: u32 = 0x0000_0004;
    const TH32CS_SNAPTHREAD: u32 = 0x0000_0004;
    const THREAD_SUSPEND_RESUME: u32 = 0x0002;
    const INVALID_HANDLE_VALUE: *mut c_void = -1isize as *mut c_void;

    #[repr(C)]
    struct ThreadEntry32 {
        dw_size: u32,
        cnt_usage: u32,
        th32_thread_id: u32,
        th32_owner_process_id: u32,
        tp_base_prio: i32,
        tp_delta_prio: i32,
        dw_flags: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    pub(super) struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(job_attributes: *mut c_void, name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(
            job: *mut c_void,
            info_class: u32,
            info: *const c_void,
            info_len: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        fn TerminateJobObject(job: *mut c_void, exit_code: u32) -> i32;
        fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> *mut c_void;
        fn Thread32First(snapshot: *mut c_void, entry: *mut ThreadEntry32) -> i32;
        fn Thread32Next(snapshot: *mut c_void, entry: *mut ThreadEntry32) -> i32;
        fn OpenThread(desired_access: u32, inherit_handle: i32, thread_id: u32) -> *mut c_void;
        fn ResumeThread(thread: *mut c_void) -> u32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    /// Resume the initial thread of a child process spawned with `CREATE_SUSPENDED` using the
    /// documented Win32 Toolhelp snapshot API.
    pub(super) fn resume_suspended_process(child: &Child) -> io::Result<()> {
        let pid = child.id();
        // SAFETY: TH32CS_SNAPTHREAD with process_id 0 is valid per Win32 CreateToolhelp32Snapshot docs.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snapshot.is_null() || snapshot == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }

        let mut entry = ThreadEntry32 {
            dw_size: size_of::<ThreadEntry32>() as u32,
            cnt_usage: 0,
            th32_thread_id: 0,
            th32_owner_process_id: 0,
            tp_base_prio: 0,
            tp_delta_prio: 0,
            dw_flags: 0,
        };
        let mut resumed = 0usize;
        let mut first_err: Option<io::Error> = None;

        // SAFETY: `snapshot` is valid and `entry.dw_size` is initialized to `size_of::<ThreadEntry32>()`.
        let mut has_entry = unsafe { Thread32First(snapshot, &mut entry) } != 0;
        while has_entry {
            if entry.th32_owner_process_id == pid {
                // SAFETY: `entry.th32_thread_id` came from the snapshot for `pid`.
                let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32_thread_id) };
                if thread.is_null() {
                    if first_err.is_none() {
                        first_err = Some(io::Error::last_os_error());
                    }
                } else {
                    // SAFETY: `thread` is a valid handle with THREAD_SUSPEND_RESUME access.
                    let prev_count = unsafe { ResumeThread(thread) };
                    let resume_err = if prev_count == u32::MAX {
                        Some(io::Error::last_os_error())
                    } else {
                        resumed += 1;
                        None
                    };
                    // SAFETY: `thread` was opened above and is closed once here.
                    unsafe {
                        let _ = CloseHandle(thread);
                    }
                    if first_err.is_none() {
                        first_err = resume_err;
                    }
                }
            }
            entry.dw_size = size_of::<ThreadEntry32>() as u32;
            // SAFETY: `snapshot` is valid and `entry.dw_size` is reset before `Thread32Next`.
            has_entry = unsafe { Thread32Next(snapshot, &mut entry) } != 0;
        }
        // SAFETY: `snapshot` was created above and is closed once here.
        unsafe {
            let _ = CloseHandle(snapshot);
        }

        if let Some(err) = first_err {
            return Err(err);
        }
        if resumed == 0 {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no suspended primary thread found for child pid {pid}"),
            ));
        }
        Ok(())
    }

    /// RAII wrapper around a Windows Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`
    /// so every child and grandchild process is terminated if `pride-runner` exits, crashes, or times out.
    pub(super) struct ChildJobGuard {
        handle: *mut c_void,
    }

    impl ChildJobGuard {
        pub(super) fn create_and_assign(
            child: &Child,
            max_memory_mib: Option<u64>,
        ) -> io::Result<Self> {
            // SAFETY: null security attributes and unnamed job object are valid per Win32 API.
            let handle = unsafe { CreateJobObjectW(null_mut(), null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let guard = Self { handle };

            let mut info = JobObjectExtendedLimitInformation::default();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if let Some(mib) = max_memory_mib {
                let bytes = mib
                    .checked_mul(1024 * 1024)
                    .and_then(|b| usize::try_from(b).ok())
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!("max_memory_mib ({mib}) exceeds platform address space"),
                        )
                    })?;
                info.basic_limit_information.limit_flags |= JOB_OBJECT_LIMIT_JOB_MEMORY;
                info.job_memory_limit = bytes;
            }
            // SAFETY: `info` is a valid, properly sized `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`.
            let set_ok = unsafe {
                SetInformationJobObject(
                    guard.handle,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    std::ptr::from_ref(&info).cast::<c_void>(),
                    size_of::<JobObjectExtendedLimitInformation>() as u32,
                )
            };
            if set_ok == 0 {
                return Err(io::Error::last_os_error());
            }

            // SAFETY: `child.as_raw_handle()` is a valid process handle alive during this call.
            let assign_ok =
                unsafe { AssignProcessToJobObject(guard.handle, child.as_raw_handle()) };
            if assign_ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(guard)
        }

        pub(super) fn terminate(&self) {
            // SAFETY: `self.handle` is a valid Job Object handle owned by `self`.
            unsafe {
                let _ = TerminateJobObject(self.handle, 1);
            }
        }
    }

    impl Drop for ChildJobGuard {
        fn drop(&mut self) {
            // SAFETY: `self.handle` is owned exclusively by `self` and closed once on Drop.
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

#[cfg(windows)]
mod win_no_reparse {
    use std::ffi::{c_void, OsStr};
    use std::fs::File;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::{Component, Path, PathBuf, Prefix};

    use crate::{PrideError, Result};

    const OBJ_CASE_INSENSITIVE: u32 = 0x0000_0040;
    const OBJ_DONT_REPARSE: u32 = 0x0000_1000;
    const STATUS_INVALID_PARAMETER: i32 = 0xC000_000D_u32 as i32;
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

    #[link(name = "kernel32")]
    extern "system" {
        fn QueryDosDeviceW(device_name: *const u16, target_path: *mut u16, max_chars: u32) -> u32;
    }

    /// Query the underlying NT device target for a Windows drive letter (e.g. `"C:"`) so `subst`
    /// drives (`\??\D:\subdir`) are rejected instead of bypassing per-component reparse checks.
    fn query_dos_device_target(drive_letter: char, display_path: &Path) -> Result<String> {
        let device: Vec<u16> = format!("{drive_letter}:\0").encode_utf16().collect();
        let mut buf = vec![0_u16; 1024];
        // SAFETY: `device` is NUL-terminated UTF-16 and `buf` has capacity `buf.len()` `u16`s.
        let written =
            unsafe { QueryDosDeviceW(device.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
        if written == 0 {
            return Err(PrideError::Io {
                action: "querying Windows drive device mapping for child log",
                path: display_path.to_path_buf(),
                source: std::io::Error::last_os_error(),
            });
        }
        let len = (written as usize).min(buf.len());
        let end = buf[..len].iter().position(|&c| c == 0).unwrap_or(len);
        Ok(String::from_utf16_lossy(&buf[..end]))
    }

    struct NtOpenParams<'a> {
        root_directory: *mut c_void,
        name_utf16: &'a [u16],
        desired_access: u32,
        create_disposition: u32,
        create_options: u32,
        dont_reparse: bool,
        display_path: &'a Path,
        action: &'static str,
    }

    /// Open one NT object handle via `NtCreateFile` with `FILE_OPEN_REPARSE_POINT` (and
    /// `OBJ_DONT_REPARSE` when `params.dont_reparse` is true, falling back only if pre-1809
    /// Windows returns `STATUS_INVALID_PARAMETER`).
    fn nt_create_single(params: &NtOpenParams<'_>) -> Result<File> {
        let byte_len = params
            .name_utf16
            .len()
            .checked_mul(2)
            .and_then(|n| u16::try_from(n).ok())
            .ok_or_else(|| PrideError::Io {
                action: params.action,
                path: params.display_path.to_path_buf(),
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "Windows NT path component exceeds u16 UNICODE_STRING limit",
                ),
            })?;
        let unicode_name = UnicodeString {
            length: byte_len,
            maximum_length: byte_len,
            buffer: params.name_utf16.as_ptr(),
        };
        let call_once = |attrs: u32| -> (i32, *mut c_void) {
            let obj_attrs = ObjectAttributes {
                length: std::mem::size_of::<ObjectAttributes>() as u32,
                root_directory: params.root_directory,
                object_name: &unicode_name,
                attributes: attrs,
                security_descriptor: std::ptr::null_mut(),
                security_quality_of_service: std::ptr::null_mut(),
            };
            let mut io_status = IoStatusBlock {
                status_or_pointer: 0,
                information: 0,
            };
            let mut raw_handle: *mut c_void = std::ptr::null_mut();

            // SAFETY: All pointers remain valid and aligned for the synchronous `NtCreateFile`
            // syscall. On NT_SUCCESS (`status >= 0`), `raw_handle` is immediately wrapped in RAII
            // `OwnedHandle` -> `File`.
            let status = unsafe {
                NtCreateFile(
                    &mut raw_handle,
                    params.desired_access,
                    &obj_attrs,
                    &mut io_status,
                    std::ptr::null(),
                    FILE_ATTRIBUTE_NORMAL,
                    FILE_SHARE_ALL,
                    params.create_disposition,
                    params.create_options,
                    std::ptr::null_mut(),
                    0,
                )
            };
            (status, raw_handle)
        };

        let first_attrs = if params.dont_reparse {
            OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE
        } else {
            OBJ_CASE_INSENSITIVE
        };
        let (mut status, mut raw_handle) = call_once(first_attrs);
        if params.dont_reparse && status == STATUS_INVALID_PARAMETER {
            (status, raw_handle) = call_once(OBJ_CASE_INSENSITIVE);
        }
        if status < 0 || raw_handle.is_null() {
            return Err(PrideError::Io {
                action: params.action,
                path: params.display_path.to_path_buf(),
                source: std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("NtCreateFile failed with NTSTATUS 0x{:08X}", status as u32),
                ),
            });
        }
        // SAFETY: `NtCreateFile` succeeded and returned an exclusive valid Windows kernel handle.
        let owned = unsafe { OwnedHandle::from_raw_handle(raw_handle) };
        Ok(File::from(owned))
    }

    fn encode_wide(os: &OsStr) -> Vec<u16> {
        os.encode_wide().collect()
    }

    /// Open `log_path` on Windows by validating the supplied leaf filename before normalizing,
    /// rejecting substituted (`subst`) drive roots, opening the verified volume root handle, and
    /// walking every ancestor directory component one live kernel handle at a time (`RootDirectory`
    /// + `FILE_OPEN_REPARSE_POINT` + `OBJ_DONT_REPARSE`) before opening the leaf and truncating.
    pub fn open_log_no_reparse_windows(log_path: &Path) -> Result<File> {
        // Validate that the caller-supplied path itself ends in a normal filename BEFORE any `..`
        // normalization so paths like `dir\existing_file\..`, `dir\existing_file\.`, or
        // `dir\existing_file\` can never truncate `existing_file`.
        let raw_wide = encode_wide(log_path.as_os_str());
        let ends_with_sep_or_dot = raw_wide
            .last()
            .is_some_and(|&c| c == u16::from(b'\\') || c == u16::from(b'/'))
            || raw_wide.ends_with(&[u16::from(b'\\'), u16::from(b'.')])
            || raw_wide.ends_with(&[u16::from(b'/'), u16::from(b'.')]);
        if ends_with_sep_or_dot
            || !matches!(
                log_path.components().next_back(),
                Some(Component::Normal(_))
            )
        {
            return Err(PrideError::Io {
                action: "validating child log filename",
                path: log_path.to_path_buf(),
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "child log path must end in a regular filename, not a directory or '..'",
                ),
            });
        }

        // Reject drive-relative Windows paths (e.g. `C:child.log`, which have a Prefix without a
        // RootDir): `Path::join` leaves them drive-relative rather than rooted, and silently
        // re-rooting them at `C:\` would open/truncate the wrong file.
        if log_path
            .components()
            .any(|c| matches!(c, Component::Prefix(_)))
            && !log_path.is_absolute()
        {
            return Err(PrideError::Io {
                action: "validating Windows drive-relative child log path",
                path: log_path.to_path_buf(),
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "drive-relative Windows child log paths (e.g. C:file.log) are not supported",
                ),
            });
        }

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
        if !abs.is_absolute() {
            return Err(PrideError::Io {
                action: "verifying resolved Windows child log path",
                path: abs,
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "resolved Windows child log path must be fully rooted",
                ),
            });
        }

        let mut nt_root: Option<String> = None;
        let mut normal_parts: Vec<&OsStr> = Vec::new();
        for comp in abs.components() {
            match comp {
                Component::Prefix(prefix) => match prefix.kind() {
                    Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => {
                        let letter = char::from(drive);
                        let target = query_dos_device_target(letter, &abs)?;
                        // Reject `subst` (`\??\...`) and directory-subtree DOS devices
                        // (`\Device\HarddiskVolume3\subdir`), requiring a direct volume device
                        // object (`\Device\<VolumeName>`) as the traversal anchor.
                        let Some(device_name) = target.strip_prefix("\\Device\\") else {
                            return Err(PrideError::Io {
                                action: "refusing substituted drive root for child log",
                                path: abs,
                                source: std::io::Error::new(
                                    std::io::ErrorKind::PermissionDenied,
                                    format!(
                                        "drive {letter}: resolves to non-device target '{target}'"
                                    ),
                                ),
                            });
                        };
                        if device_name.is_empty() || device_name.contains('\\') {
                            return Err(PrideError::Io {
                                action: "refusing subtree-mapped drive root for child log",
                                path: abs,
                                source: std::io::Error::new(
                                    std::io::ErrorKind::PermissionDenied,
                                    format!(
                                        "drive {letter}: resolves to subtree device target '{target}'"
                                    ),
                                ),
                            });
                        }
                        nt_root = Some(format!("\\Device\\{device_name}\\"));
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
        let root_dont_reparse = root_str.starts_with("\\Device\\");
        let mut dir_handle = nt_create_single(&NtOpenParams {
            root_directory: std::ptr::null_mut(),
            name_utf16: &root_wide,
            desired_access: DIR_ACCESS,
            create_disposition: FILE_OPEN,
            create_options: FILE_DIRECTORY_FILE
                | FILE_OPEN_REPARSE_POINT
                | FILE_SYNCHRONOUS_IO_NONALERT,
            dont_reparse: root_dont_reparse,
            display_path: &abs,
            action: "opening Windows volume root for child log",
        })?;
        let root_meta = dir_handle.metadata().map_err(|source| PrideError::Io {
            action: "verifying Windows volume root attributes",
            path: abs.clone(),
            source,
        })?;
        if (root_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 || !root_meta.is_dir()
        {
            return Err(PrideError::Io {
                action: "refusing reparse point volume root for child log",
                path: abs,
                source: std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "volume root is a reparse point or non-directory",
                ),
            });
        }

        let mut walked = PathBuf::from(&root_str);
        for &segment in dir_parts {
            walked.push(segment);
            let seg_wide = encode_wide(segment);
            let next_dir = nt_create_single(&NtOpenParams {
                root_directory: dir_handle.as_raw_handle(),
                name_utf16: &seg_wide,
                desired_access: DIR_ACCESS,
                create_disposition: FILE_OPEN,
                create_options: FILE_DIRECTORY_FILE
                    | FILE_OPEN_REPARSE_POINT
                    | FILE_SYNCHRONOUS_IO_NONALERT,
                dont_reparse: true,
                display_path: &walked,
                action: "traversing child log ancestor directory without reparse",
            })?;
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
        let file = nt_create_single(&NtOpenParams {
            root_directory: dir_handle.as_raw_handle(),
            name_utf16: &leaf_wide,
            desired_access: LEAF_LOG_ACCESS,
            create_disposition: FILE_OPEN_IF,
            create_options: FILE_NON_DIRECTORY_FILE
                | FILE_OPEN_REPARSE_POINT
                | FILE_SYNCHRONOUS_IO_NONALERT,
            dont_reparse: true,
            display_path: &abs,
            action: "opening child log relative to verified parent handle without reparse",
        })?;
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
        use std::path::Component;

        // Validate that the caller-supplied path itself ends in a regular filename BEFORE any
        // path handling so directory-form paths (`existing_file/`, `existing_file/.`,
        // `existing_file/..`) can never open or truncate an existing regular file.
        #[cfg(unix)]
        let ends_with_sep_or_dot = {
            use std::os::unix::ffi::OsStrExt;
            let raw = log_path.as_os_str().as_bytes();
            raw.ends_with(b"/") || raw.ends_with(b"/.")
        };
        #[cfg(not(unix))]
        let ends_with_sep_or_dot = false;
        if ends_with_sep_or_dot
            || !matches!(
                log_path.components().next_back(),
                Some(Component::Normal(_))
            )
        {
            return Err(PrideError::Io {
                action: "validating child log filename",
                path: log_path.to_path_buf(),
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "child log path must end in a regular filename, not a directory or '..'",
                ),
            });
        }

        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(log_path)
        {
            Ok(file) => return Ok(file),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(source) => {
                return Err(PrideError::Io {
                    action: "creating child log",
                    path: log_path.to_path_buf(),
                    source,
                });
            }
        }

        let lstat = fs::symlink_metadata(log_path).map_err(|source| PrideError::Io {
            action: "inspecting existing child log",
            path: log_path.to_path_buf(),
            source,
        })?;
        if lstat.file_type().is_symlink() || !lstat.is_file() {
            return Err(PrideError::Io {
                action: "refusing to follow symlink or non-regular file for child log",
                path: log_path.to_path_buf(),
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
            .open(log_path)
            .map_err(|source| PrideError::Io {
                action: "opening existing child log",
                path: log_path.to_path_buf(),
                source,
            })?;
        let fstat = file.metadata().map_err(|source| PrideError::Io {
            action: "verifying opened child log identity",
            path: log_path.to_path_buf(),
            source,
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if fstat.dev() != lstat.dev() || fstat.ino() != lstat.ino() || !fstat.is_file() {
                return Err(PrideError::Io {
                    action: "refusing child log whose path changed during open",
                    path: log_path.to_path_buf(),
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
                    path: log_path.to_path_buf(),
                    source: std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "child log path is not a regular file",
                    ),
                });
            }
        }
        file.set_len(0).map_err(|source| PrideError::Io {
            action: "truncating child log",
            path: log_path.to_path_buf(),
            source,
        })?;
        Ok(file)
    }
}

/// Execute `program` with `args` and optional extra environment variables `envs` using direct
/// argument-vector spawning (never a shell), redirecting both stdout and stderr into `log_path`,
/// and returning the child's [`ExitStatus`].
///
/// # Errors
/// Returns [`PrideError::Io`] if the log file cannot be created (or is a symbolic link), or
/// [`PrideError::ProcessStart`] if spawning fails.
pub fn run_captured_status<P, I, S>(
    program: P,
    args: I,
    envs: &[(&OsStr, &OsStr)],
    log_path: &Path,
) -> Result<ExitStatus>
where
    P: AsRef<OsStr>,
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    run_captured_status_with_timeout(program, args, envs, log_path, None)
}

/// Execute `program` with `args`, optional `envs`, and an optional wall-clock `timeout` using
/// direct argument-vector spawning (never a shell), redirecting both stdout and stderr into
/// `log_path`. On Windows, the child is placed inside a Job Object with
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` so timeouts or runner termination also terminate all
/// grandchild processes.
///
/// # Errors
/// Returns [`PrideError::Io`], [`PrideError::ProcessStart`], or [`PrideError::ProcessTimedOut`].
pub fn run_captured_status_with_timeout<P, I, S>(
    program: P,
    args: I,
    envs: &[(&OsStr, &OsStr)],
    log_path: &Path,
    timeout: Option<Duration>,
) -> Result<ExitStatus>
where
    P: AsRef<OsStr>,
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    run_captured_status_with_env_and_timeout(program, args, envs, &[], log_path, timeout)
}

/// Collect inherited environment variable keys matching any case-insensitive prefix in `prefixes`.
fn collect_prefixed_env_keys(
    keys: impl IntoIterator<Item = std::ffi::OsString>,
    prefixes: &[&str],
) -> Vec<std::ffi::OsString> {
    if prefixes.is_empty() {
        return Vec::new();
    }
    let upper_prefixes: Vec<String> = prefixes
        .iter()
        .filter(|p| !p.is_empty())
        .map(|p| p.to_ascii_uppercase())
        .collect();
    if upper_prefixes.is_empty() {
        return Vec::new();
    }
    keys.into_iter()
        .filter(|key| {
            let upper = key.to_string_lossy().to_ascii_uppercase();
            upper_prefixes
                .iter()
                .any(|prefix| upper.starts_with(prefix))
        })
        .collect()
}

/// Execute `program` with `args`, explicit `envs_set`, explicit `envs_remove` (scrubbed from the
/// inherited environment along with [`CHILD_ENV_SCRUB_PREFIXES`] before applying `envs_set`), and
/// an optional wall-clock `timeout`.
///
/// # Errors
/// Returns [`PrideError::Io`], [`PrideError::ProcessStart`], or [`PrideError::ProcessTimedOut`].
pub fn run_captured_status_with_env_and_timeout<P, I, S>(
    program: P,
    args: I,
    envs_set: &[(&OsStr, &OsStr)],
    envs_remove: &[&str],
    log_path: &Path,
    timeout: Option<Duration>,
) -> Result<ExitStatus>
where
    P: AsRef<OsStr>,
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    run_captured_status_with_limits(
        program,
        args,
        envs_set,
        envs_remove,
        CHILD_ENV_SCRUB_PREFIXES,
        log_path,
        timeout,
        None,
    )
}

/// Execute `program` with `args`, explicit `envs_set`, exact `envs_remove`, case-insensitive
/// `envs_remove_prefixes`, an optional wall-clock `timeout`, and an optional Windows Job Object
/// memory ceiling `max_memory_mib`.
///
/// # Errors
/// Returns [`PrideError::Io`], [`PrideError::ProcessStart`], or [`PrideError::ProcessTimedOut`].
#[allow(clippy::too_many_arguments)]
pub fn run_captured_status_with_limits<P, I, S>(
    program: P,
    args: I,
    envs_set: &[(&OsStr, &OsStr)],
    envs_remove: &[&str],
    envs_remove_prefixes: &[&str],
    log_path: &Path,
    timeout: Option<Duration>,
    max_memory_mib: Option<u64>,
) -> Result<ExitStatus>
where
    P: AsRef<OsStr>,
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    #[cfg(not(windows))]
    let _ = max_memory_mib;

    let program_ref = program.as_ref();
    let program_label = program_ref.to_string_lossy().into_owned();

    let stdout_file = open_log_no_symlink(log_path)?;
    let stderr_file = stdout_file.try_clone().map_err(|source| PrideError::Io {
        action: "duplicating child log handle",
        path: log_path.to_path_buf(),
        source,
    })?;

    let mut command = Command::new(program_ref);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));
    for key in envs_remove {
        command.env_remove(key);
    }
    for key in collect_prefixed_env_keys(std::env::vars_os().map(|(k, _)| k), envs_remove_prefixes)
    {
        command.env_remove(&key);
    }
    for &(key, val) in envs_set {
        command.env(key, val);
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Start suspended so Job Object assignment (KILL_ON_JOB_CLOSE + optional JOB_MEMORY)
        // takes effect before the child executes its first instruction or spawns grandchildren.
        command.creation_flags(win_job::CREATE_SUSPENDED);
    }

    let mut child = command.spawn().map_err(|source| PrideError::ProcessStart {
        program: program_label.clone(),
        source,
    })?;

    #[cfg(windows)]
    let job_guard = match win_job::ChildJobGuard::create_and_assign(&child, max_memory_mib) {
        Ok(guard) => {
            if let Err(err) = win_job::resume_suspended_process(&child) {
                guard.terminate();
                let _ = child.kill();
                let _ = child.wait();
                return Err(PrideError::ProcessStart {
                    program: program_label,
                    source: err,
                });
            }
            Some(guard)
        }
        Err(err) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(PrideError::ProcessStart {
                program: program_label,
                source: err,
            });
        }
    };

    let Some(limit) = timeout else {
        return child.wait().map_err(|source| PrideError::ProcessStart {
            program: program_label,
            source,
        });
    };

    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {
                let elapsed = started.elapsed();
                if elapsed >= limit {
                    #[cfg(windows)]
                    if let Some(ref guard) = job_guard {
                        guard.terminate();
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(PrideError::ProcessTimedOut {
                        program: program_label,
                        timeout_secs: limit.as_secs().max(1),
                        log_path: log_path.to_path_buf(),
                    });
                }
                let remaining = limit.saturating_sub(elapsed);
                thread::sleep(remaining.min(CHILD_WAIT_POLL_INTERVAL));
            }
            Err(source) => {
                #[cfg(windows)]
                if let Some(ref guard) = job_guard {
                    guard.terminate();
                }
                let _ = child.kill();
                let _ = child.wait();
                return Err(PrideError::ProcessStart {
                    program: program_label,
                    source,
                });
            }
        }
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
    run_captured_with_timeout(program, args, log_path, None)
}

/// Execute `program` with `args` and an optional wall-clock `timeout` using direct
/// argument-vector spawning (never a shell), redirecting both stdout and stderr into `log_path`.
///
/// # Errors
/// Returns [`PrideError::Io`], [`PrideError::ProcessStart`], [`PrideError::ProcessTimedOut`], or
/// [`PrideError::ProcessFailed`].
pub fn run_captured_with_timeout<P, I, S>(
    program: P,
    args: I,
    log_path: &Path,
    timeout: Option<Duration>,
) -> Result<()>
where
    P: AsRef<OsStr>,
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let program_label = program.as_ref().to_string_lossy().into_owned();
    let status = run_captured_status_with_timeout(program, args, &[], log_path, timeout)?;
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

        // Directory-form paths (`victim/`, `victim/.`, `victim/..`) must never truncate `victim`.
        for bad in [
            std::path::PathBuf::from(format!("{}/", victim.display())),
            victim.join("."),
            victim.join(".."),
        ] {
            let err = open_log_no_symlink(&bad).unwrap_err();
            assert!(matches!(err, PrideError::Io { .. }));
            assert_eq!(fs::read_to_string(&victim).unwrap(), "keep-me-intact");
        }
    }

    #[test]
    fn run_captured_with_timeout_terminates_hung_child() {
        let temp = tempfile::tempdir().unwrap();
        let log = temp.path().join("timeout.log");
        let err = run_captured_with_timeout(
            "/bin/sh",
            ["-c", "sleep 10"],
            &log,
            Some(Duration::from_millis(150)),
        )
        .unwrap_err();
        assert!(matches!(err, PrideError::ProcessTimedOut { .. }));
    }

    #[test]
    fn prefix_env_scrubbing_matches_case_insensitively_and_strips_inherited_vars() {
        let matched = collect_prefixed_env_keys(
            [
                "NEURODESK_TOTALSEGMENTATOR_MODEL_DIR",
                "neurodesk_brain_extraction_model_dir",
                "NEURODESK_MUSCLEMAP_MODEL_DIR",
                "SAFE_VAR",
            ]
            .into_iter()
            .map(std::ffi::OsString::from),
            CHILD_ENV_SCRUB_PREFIXES,
        );
        assert_eq!(matched.len(), 3);
        assert!(CHILD_ENV_SCRUB_LIST.contains(&"HTTPS_PROXY"));
        assert!(CHILD_ENV_SCRUB_LIST.contains(&"SSL_CERT_FILE"));

        let temp = tempfile::tempdir().unwrap();
        let log = temp.path().join("env.log");
        let status = run_captured_status_with_limits(
            "/bin/sh",
            [
                "-c",
                "printf 'HOME=%s|EXPLICIT=%s' \"$HOME\" \"$NEURODESK_EXPLICIT\"",
            ],
            &[(OsStr::new("NEURODESK_EXPLICIT"), OsStr::new("kept"))],
            &[],
            &["HOM"],
            &log,
            Some(Duration::from_secs(5)),
            Some(512),
        )
        .unwrap();
        assert!(status.success());
        assert_eq!(fs::read_to_string(&log).unwrap(), "HOME=|EXPLICIT=kept");
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use std::fs;
    use std::mem::size_of;

    use super::*;

    #[test]
    fn windows_job_object_struct_size_and_timeout_enforcement() {
        #[cfg(target_pointer_width = "64")]
        assert_eq!(size_of::<win_job::JobObjectExtendedLimitInformation>(), 144);

        let temp = tempfile::tempdir().unwrap();
        let mem_log = temp.path().join("mem_cap.log");
        let status = run_captured_status_with_limits(
            "cmd.exe",
            ["/C", "echo", "job-mem-ok"],
            &[],
            &[],
            CHILD_ENV_SCRUB_PREFIXES,
            &mem_log,
            Some(Duration::from_secs(10)),
            Some(512),
        )
        .unwrap();
        assert!(status.success());
        assert!(fs::read_to_string(&mem_log).unwrap().contains("job-mem-ok"));

        let log = temp.path().join("timeout.log");
        let err = run_captured_with_timeout(
            "cmd.exe",
            ["/C", "ping -n 10 127.0.0.1 > NUL"],
            &log,
            Some(Duration::from_millis(250)),
        )
        .unwrap_err();
        assert!(matches!(err, PrideError::ProcessTimedOut { .. }));
    }

    #[test]
    fn windows_log_opener_creates_log_and_rejects_parent_dir_and_drive_relative_paths() {
        let temp = tempfile::tempdir().unwrap();
        let ok_log = temp.path().join("child.log");
        run_captured("cmd.exe", ["/C", "echo", "hello-pride"], &ok_log).unwrap();
        assert!(fs::read_to_string(&ok_log).unwrap().contains("hello-pride"));

        let victim = temp.path().join("existing.txt");
        fs::write(&victim, "keep-me-intact").unwrap();
        let dotdot_path = victim.join("..");
        let err = open_log_no_symlink(&dotdot_path).unwrap_err();
        assert!(matches!(
            err,
            PrideError::Io { action, ref source, .. }
                if action == "validating child log filename"
                    && source.kind() == std::io::ErrorKind::InvalidInput
        ));
        let dot_path = victim.join(".");
        let err = open_log_no_symlink(&dot_path).unwrap_err();
        assert!(matches!(
            err,
            PrideError::Io { action, ref source, .. }
                if action == "validating child log filename"
                    && source.kind() == std::io::ErrorKind::InvalidInput
        ));
        let drive_rel = Path::new("C:existing.txt");
        let err = open_log_no_symlink(drive_rel).unwrap_err();
        assert!(matches!(
            err,
            PrideError::Io { action, ref source, .. }
                if action == "validating Windows drive-relative child log path"
                    && source.kind() == std::io::ErrorKind::InvalidInput
        ));
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep-me-intact");
    }
}
