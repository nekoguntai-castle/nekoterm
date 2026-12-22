//! Windows only: an owned kernel handle and a `KILL_ON_JOB_CLOSE` job object, shared by
//! the ConPTY backend (`pty/windows.rs`, a job holding the shell only) and the ProxyCommand child
//! (`platform/windows.rs`, so that `cmd /C proxy` does not leave `proxy` running when the
//! connection is dropped).
//!
//! UNTESTED on Windows: compiles only.

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};

pub(crate) fn last_error(what: &str) -> String {
    format!("{what} failed: {}", std::io::Error::last_os_error())
}

/// A Win32 handle closed on drop. A null or `INVALID_HANDLE_VALUE` handle is "empty".
pub(crate) struct OwnedHandle(HANDLE);

// SAFETY: a kernel handle is just an identifier; the Win32 calls we make with it are thread-safe.
unsafe impl Send for OwnedHandle {}
// SAFETY: as above (we only pass the value to thread-safe calls).
unsafe impl Sync for OwnedHandle {}

impl OwnedHandle {
    pub(crate) fn new(h: HANDLE) -> OwnedHandle {
        OwnedHandle(h)
    }
    pub(crate) fn is_valid(&self) -> bool {
        !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE
    }
    pub(crate) fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if self.is_valid() {
            // SAFETY: we own this handle and close it exactly once.
            unsafe { CloseHandle(self.0) };
        }
    }
}

/// A new anonymous job whose processes are all killed when its last handle closes.
/// Used by ProxyCommand (`ssh`) and external stdio MCP servers (`mcp`).
#[cfg_attr(not(any(feature = "ssh", feature = "mcp")), allow(dead_code))]
pub(crate) fn new_kill_on_close_job() -> Result<OwnedHandle, String> {
    new_job(0)
}

/// Like [`new_kill_on_close_job`] with extra limit flags (`JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK`: what a
/// member starts is not put in the job, the terminal tab uses it so that detached programs outlive the tab).
pub(crate) fn new_job(extra_flags: u32) -> Result<OwnedHandle, String> {
    // SAFETY: null attributes and name create an anonymous job.
    let job = OwnedHandle::new(unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) });
    if !job.is_valid() {
        return Err(last_error("CreateJobObjectW"));
    }
    // SAFETY: a zeroed JOBOBJECT_EXTENDED_LIMIT_INFORMATION is valid (all fields plain integers).
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | extra_flags;
    // SAFETY: valid job handle, a correctly sized struct for the information class.
    let ok = unsafe {
        SetInformationJobObject(
            job.raw(),
            JobObjectExtendedLimitInformation,
            (&raw const info).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if ok == 0 {
        return Err(last_error("SetInformationJobObject"));
    }
    Ok(job)
}

/// Put an open process handle into `job`.
pub(crate) fn assign(job: &OwnedHandle, process: HANDLE) -> Result<(), String> {
    // SAFETY: both handles are open (the caller's contract for `process`).
    if unsafe { AssignProcessToJobObject(job.raw(), process) } == 0 {
        return Err(last_error("AssignProcessToJobObject"));
    }
    Ok(())
}
