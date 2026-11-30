//! Run an explicitly configured codec executable with bounded diagnostic output.

use std::ffi::OsStr;
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::{CodecError, Result};

/// An absolute executable path supplied in the process environment.
pub fn configured(key: &str) -> Option<PathBuf> {
    let path = PathBuf::from(std::env::var_os(key)?);
    (path.is_absolute() && path.is_file()).then_some(path)
}

/// A private directory for intermediates belonging to this conversion.
pub fn scratch(prefix: &str) -> Result<tempfile::TempDir> {
    tempfile::Builder::new().prefix(prefix).tempdir().map_err(|e| CodecError::Container(e.to_string()))
}

/// Invoke a codec without a shell. The child uses private files and is reaped on cancellation.
pub fn run(program: &Path, dir: &Path, args: &[&OsStr], cancelled: impl Fn() -> bool) -> Result<()> {
    let log_error = |e: std::io::Error| CodecError::Decode(format!("{}: {e}", program.display()));
    let mut log = tempfile::tempfile().map_err(log_error)?;
    let mut cmd = Command::new(program);
    cmd.current_dir(dir).args(args).stdin(Stdio::null()).stdout(log.try_clone().map_err(log_error)?).stderr(log.try_clone().map_err(log_error)?);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().map_err(log_error)?;
    let status = loop {
        if cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(CodecError::Cancelled);
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(log_error(e));
            }
        }
    };
    if status.success() {
        return Ok(());
    }
    let mut diagnostic = Vec::new();
    log.rewind().and_then(|()| log.take(4096).read_to_end(&mut diagnostic)).map_err(log_error)?;
    Err(CodecError::Decode(format!("{} ({status}): {}", program.display(), String::from_utf8_lossy(&diagnostic).trim())))
}
