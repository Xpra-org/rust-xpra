// src/net/job.rs
// A Windows job object holding one child process and everything that child starts: they all end
// when the job is closed, which Windows does by itself when this process goes away, however it
// does - the Task Manager and TerminateProcess included. Without it, an ssh waiting for an answer
// that nobody can give (and the ProxyCommand's process) outlives the client for good.
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::process::Child;

use windows::core::PCWSTR;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};

pub struct Job(OwnedHandle);

impl Job {
    // To be called right after the child is spawned: what it starts from then on is in the job too.
    pub fn new(child: &Child) -> windows::core::Result<Job> {
        unsafe {
            let handle = CreateJobObjectW(None, PCWSTR::null())?;
            let job = Job(OwnedHandle::from_raw_handle(handle.0));
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(handle, JobObjectExtendedLimitInformation,
                                    std::ptr::from_ref(&limits).cast(), size_of_val(&limits) as u32)?;
            AssignProcessToJobObject(handle, HANDLE(child.as_raw_handle()))?;
            Ok(job)
        }
    }

    pub fn kill(&self) {
        let _ = unsafe { TerminateJobObject(HANDLE(self.0.as_raw_handle()), 1) };
    }
}
