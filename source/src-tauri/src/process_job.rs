//! Windows Job Object ownership for launcher-spawned local runtime processes.
//!
//! Assigning a process to this job means that closing the last job handle (on
//! normal manager drop, application exit, or process termination by Windows)
//! kills the job's processes and their descendants. We never assign or inspect
//! unrelated processes.

use std::ffi::c_void;
use std::mem::size_of;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};

#[derive(Debug)]
pub struct ProcessJob {
    handle: HANDLE,
}

// The handle is exclusively owned and only passed to thread-safe Win32 calls.
unsafe impl Send for ProcessJob {}
unsafe impl Sync for ProcessJob {}

impl ProcessJob {
    /// Create an unnamed job with kill-on-last-handle-close semantics.
    pub fn kill_on_close() -> Result<Self, std::io::Error> {
        // SAFETY: null attributes/name request an unnamed job owned by us.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: the whole structure is zeroed/initialized; Windows reads the
        // declared size. No pointers are stored in this limit structure.
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let configured = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast::<c_void>(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if configured == 0 {
            let error = std::io::Error::last_os_error();
            unsafe {
                CloseHandle(handle);
            }
            return Err(error);
        }
        Ok(Self { handle })
    }

    /// Add a freshly spawned process to this job. On failure the caller must
    /// terminate the still-unowned child; no process is signalled here.
    pub fn assign(&self, process: HANDLE) -> Result<(), std::io::Error> {
        // SAFETY: both handles are valid for the duration of the call; Windows
        // does not take ownership of the process handle.
        let assigned = unsafe { AssignProcessToJobObject(self.handle, process) };
        if assigned == 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

impl Drop for ProcessJob {
    fn drop(&mut self) {
        // SAFETY: this struct owns the handle exactly once. Closing the last
        // handle triggers the configured termination of remaining job members.
        unsafe {
            CloseHandle(self.handle);
        }
    }
}
