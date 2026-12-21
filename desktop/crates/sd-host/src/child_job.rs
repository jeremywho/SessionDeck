//! A job object marked kill-on-close (`Host/ChildJob.cs`): a child assigned to it dies with the
//! handle, so a parent that exits for any reason (crash, update, kill) never leaves it behind.

#![cfg(windows)]

use std::ffi::c_void;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};
use windows::Win32::System::Pipes::CreatePipe;
use windows::Win32::System::Threading::{
    CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION, ResumeThread,
    STARTUPINFOEXW, STARTUPINFOW, TerminateProcess, UpdateProcThreadAttribute,
    WaitForSingleObject,
};
use windows::Win32::Security::SECURITY_ATTRIBUTES;
use windows::core::{PCWSTR, PWSTR};

pub struct ChildJob {
    handle: OwnedHandle,
}

impl ChildJob {
    /// A new kill-on-close job, or `None` when the system refused one.
    pub fn create_kill_on_close() -> Option<Self> {
        let raw = unsafe { CreateJobObjectW(None, PCWSTR::null()) }.ok()?;
        let job = Self {
            handle: unsafe { OwnedHandle::from_raw_handle(raw.0) },
        };
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        unsafe {
            SetInformationJobObject(
                job.raw(),
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        }
        .ok()?;
        Some(job)
    }

    pub fn raw(&self) -> HANDLE {
        HANDLE(self.handle.as_raw_handle())
    }

    pub fn assign_process(&self, process_handle: HANDLE) -> bool {
        unsafe { AssignProcessToJobObject(self.raw(), process_handle) }.is_ok()
    }

    pub fn terminate(&self) {
        let _ = unsafe { TerminateJobObject(self.raw(), 1) };
    }
}

pub(crate) fn io_err(e: windows::core::Error) -> io::Error {
    let hr = e.code().0 as u32;
    if hr & 0xFFFF_0000 == 0x8007_0000 {
        io::Error::from_raw_os_error((hr & 0xFFFF) as i32)
    } else {
        io::Error::other(e)
    }
}

pub(crate) fn owned(handle: HANDLE) -> OwnedHandle {
    unsafe { OwnedHandle::from_raw_handle(handle.0) }
}

pub(crate) fn raw(handle: &OwnedHandle) -> HANDLE {
    HANDLE(handle.as_raw_handle())
}

/// An anonymous pipe as (read, write). Both ends are inheritable only when `inheritable` is set.
pub(crate) fn pipe(inheritable: bool) -> io::Result<(OwnedHandle, OwnedHandle)> {
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: inheritable.into(),
    };
    let (mut read, mut write) = (HANDLE::default(), HANDLE::default());
    unsafe { CreatePipe(&mut read, &mut write, Some(&sa), 0) }.map_err(io_err)?;
    Ok((owned(read), owned(write)))
}

pub(crate) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// A `PROC_THREAD_ATTRIBUTE_LIST`, deleted on drop. The values handed to `update` must outlive
/// the `CreateProcessW` call that reads the list.
pub(crate) struct AttributeList {
    buf: Vec<usize>,
}

impl AttributeList {
    pub(crate) fn new(count: u32) -> io::Result<Self> {
        let mut size = 0usize;
        let _ = unsafe { InitializeProcThreadAttributeList(None, count, None, &mut size) };
        let mut list = Self {
            buf: vec![0; size.div_ceil(size_of::<usize>()).max(1)],
        };
        unsafe { InitializeProcThreadAttributeList(Some(list.ptr()), count, None, &mut size) }
            .map_err(|e| {
                list.buf.clear();
                io_err(e)
            })?;
        Ok(list)
    }

    pub(crate) fn ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        LPPROC_THREAD_ATTRIBUTE_LIST(self.buf.as_mut_ptr().cast())
    }

    /// # Safety
    /// `value` must point at `size` bytes that stay valid until the process is created.
    pub(crate) unsafe fn update(
        &mut self,
        attribute: u32,
        value: *const c_void,
        size: usize,
    ) -> io::Result<()> {
        unsafe {
            UpdateProcThreadAttribute(self.ptr(), 0, attribute as usize, Some(value), size, None, None)
        }
        .map_err(io_err)
    }
}

impl Drop for AttributeList {
    fn drop(&mut self) {
        if !self.buf.is_empty() {
            unsafe { DeleteProcThreadAttributeList(self.ptr()) };
        }
    }
}

/// A child created suspended, placed in a kill-on-close job (when the system gives one), then
/// resumed: nothing it starts can escape the job, and it dies with this process.
pub(crate) struct JobbedChild {
    pub(crate) process: OwnedHandle,
    pub(crate) pid: u32,
    pub(crate) job: Option<ChildJob>,
}

impl JobbedChild {
    pub(crate) fn create(
        command_line: &str,
        cwd: &str,
        inherit_handles: bool,
        flags: PROCESS_CREATION_FLAGS,
        si: &mut STARTUPINFOEXW,
    ) -> io::Result<Self> {
        let mut command = wide(command_line);
        let cwd_wide = (!cwd.is_empty()).then(|| wide(cwd));
        let cwd_ptr = cwd_wide.as_ref().map_or(PCWSTR::null(), |w| PCWSTR(w.as_ptr()));
        si.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        let mut pi = PROCESS_INFORMATION::default();
        unsafe {
            CreateProcessW(
                PCWSTR::null(),
                Some(PWSTR(command.as_mut_ptr())),
                None,
                None,
                inherit_handles,
                flags | EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED,
                None,
                cwd_ptr,
                (si as *const STARTUPINFOEXW).cast::<STARTUPINFOW>(),
                &mut pi,
            )
        }
        .map_err(io_err)?;
        let process = owned(pi.hProcess);
        let thread = owned(pi.hThread);
        let job = ChildJob::create_kill_on_close().filter(|job| job.assign_process(pi.hProcess));
        unsafe { ResumeThread(raw(&thread)) };
        Ok(Self {
            process,
            pid: pi.dwProcessId,
            job,
        })
    }

    pub(crate) fn wait_for_exit(&self) -> u32 {
        self.wait_ms(INFINITE).unwrap_or(u32::MAX)
    }

    /// The exit code once the child has exited within `ms`, `None` while it still runs.
    pub(crate) fn wait_ms(&self, ms: u32) -> Option<u32> {
        if unsafe { WaitForSingleObject(raw(&self.process), ms) } != WAIT_OBJECT_0 {
            return None;
        }
        let mut code = 0u32;
        Some(match unsafe { GetExitCodeProcess(raw(&self.process), &mut code) } {
            Ok(()) => code,
            Err(_) => u32::MAX,
        })
    }

    pub(crate) fn kill_tree(&self) {
        match &self.job {
            Some(job) => job.terminate(),
            None => {
                let _ = unsafe { TerminateProcess(raw(&self.process), 1) };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn a_job_can_be_shared_across_threads() {
        assert_send_sync::<ChildJob>();
    }

    #[test]
    fn a_kill_on_close_job_is_made_and_terminating_an_empty_one_is_harmless() {
        let job = ChildJob::create_kill_on_close().expect("job");
        assert!(!job.raw().is_invalid());
        job.terminate();
    }

    #[test]
    fn closing_the_job_kills_the_process_assigned_to_it() {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let mut child = std::process::Command::new("cmd.exe")
            .args(["/d", "/q", "/k"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .unwrap();
        let job = ChildJob::create_kill_on_close().expect("job");
        let assigned = job.assign_process(HANDLE(child.as_raw_handle()));
        if !assigned {
            let _ = child.kill();
        }
        assert!(assigned);
        drop(job);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            if std::time::Instant::now() > deadline {
                let _ = child.kill();
                break None;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        assert!(status.is_some(), "the job's process outlived the job");
    }
}
