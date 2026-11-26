//! Argument-vector subprocess invocation with full stdout/stderr log capture.

use std::ffi::OsStr;
use std::fs::File;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::{PrideError, Result};

/// Execute `program` with `args` using direct argument-vector spawning (never a shell),
/// redirecting both stdout and stderr into `log_path`.
///
/// # Errors
/// Returns [`PrideError::Io`] if the log file cannot be created, or
/// [`PrideError::ProcessFailed`] if spawning fails or the child exits non-zero.
pub fn run_captured<P, I, S>(program: P, args: I, log_path: &Path) -> Result<()>
where
    P: AsRef<OsStr>,
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let program_ref = program.as_ref();
    let program_label = program_ref.to_string_lossy().into_owned();

    let stdout_file = File::create(log_path).map_err(|source| PrideError::Io {
        action: "creating child log",
        path: log_path.to_path_buf(),
        source,
    })?;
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
        .map_err(|err| PrideError::ProcessFailed {
            program: program_label.clone(),
            detail: format!("could not start process: {err}"),
        })?;

    if !status.success() {
        return Err(PrideError::ProcessFailed {
            program: program_label,
            detail: format!("exited with {status}; see {}", log_path.display()),
        });
    }
    Ok(())
}
