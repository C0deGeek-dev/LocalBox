//! Keeping LocalBox's standard streams out of blanket handle inheritance.
//!
//! `CreateProcess` with handle inheritance on (as Rust's `Command` uses) passes
//! every inheritable handle the parent holds to the child, not only the ones
//! given as its standard streams. A LocalBox whose standard output is a
//! caller's pipe (`localbox serve | tee log`) therefore lends that pipe to the
//! model server and the proxy it leaves running, and the caller's read does
//! not end until they exit. Clearing the inherit flag on LocalBox's own
//! standard handles stops that. A child that is given `Stdio::inherit` still
//! gets its streams: Rust duplicates the selected standard handle as
//! inheritable for that one child.
//!
//! This is the only module in the crate that uses `unsafe`; the function it
//! exports is safe. On other platforms it does nothing.

use std::io;

/// Clear the inherit flag on this process's standard input, output and error,
/// so a model server or proxy LocalBox starts does not keep a caller's pipe
/// open. A standard handle this process does not have is skipped.
///
/// # Errors
/// Windows refused to read or change one of the handles.
pub fn keep_std_handles_from_children() -> io::Result<()> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{
            STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
        };
        for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            windows::keep_from_children(which)?;
        }
    }
    Ok(())
}

#[cfg(windows)]
mod windows {
    use std::io;

    use windows_sys::Win32::Foundation::{
        SetHandleInformation, ERROR_INVALID_HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_HANDLE};

    pub(super) fn keep_from_children(which: STD_HANDLE) -> io::Result<()> {
        // SAFETY: GetStdHandle takes one of the three documented constants and
        // returns this process's handle for it, null when there is none, or
        // INVALID_HANDLE_VALUE on failure. It takes no pointers.
        let handle = unsafe { GetStdHandle(which) };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        if handle.is_null() {
            return Ok(());
        }
        // SAFETY: `handle` is this process's current standard handle, valid
        // for the duration of the call; only its inherit flag is cleared.
        let ok = unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
        if ok != 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        // A standard handle value that no longer names an open handle (its
        // stream was closed) has nothing to pass on.
        if error.raw_os_error() == Some(ERROR_INVALID_HANDLE as i32) {
            return Ok(());
        }
        Err(error)
    }
}
