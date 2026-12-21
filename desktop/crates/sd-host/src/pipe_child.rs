//! A child process on three plain pipes instead of a pseudoconsole (`Host/PipeChild.cs`): what a
//! CLI needs when it is spoken to in a line protocol rather than drawn. Same job object rule as
//! [`crate::conpty::ConPty`]: the child and everything it starts die with this process.

#![cfg(windows)]

use std::fs::File;
use std::io::{self, Write};
use std::os::windows::io::OwnedHandle;
use std::sync::{Arc, Mutex};

use windows::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT, HANDLE_FLAGS, SetHandleInformation};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, STARTF_USESTDHANDLES, STARTUPINFOEXW,
};

use crate::child_job::{AttributeList, JobbedChild, io_err, pipe, raw};

pub struct PipeChild {
    child: JobbedChild,
    input: Arc<Mutex<File>>,
    output: Option<File>,
    error: Option<File>,
}

impl PipeChild {
    pub fn spawn(command_line: &str, cwd: &str) -> io::Result<Self> {
        let (child_in, our_in) = pipe_kept_here(KeptEnd::Write)?;
        let (our_out, child_out) = pipe_kept_here(KeptEnd::Read)?;
        let (our_err, child_err) = pipe_kept_here(KeptEnd::Read)?;

        let inherited: [HANDLE; 3] = [raw(&child_in), raw(&child_out), raw(&child_err)];
        let mut attrs = AttributeList::new(1)?;
        unsafe {
            attrs.update(
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                inherited.as_ptr().cast(),
                size_of_val(&inherited),
            )?;
        }
        let mut si = STARTUPINFOEXW::default();
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdInput = inherited[0];
        si.StartupInfo.hStdOutput = inherited[1];
        si.StartupInfo.hStdError = inherited[2];
        si.lpAttributeList = attrs.ptr();
        let child = JobbedChild::create(command_line, cwd, true, CREATE_NO_WINDOW, &mut si)?;
        drop(attrs);
        drop((child_in, child_out, child_err));

        Ok(Self {
            child,
            input: Arc::new(Mutex::new(File::from(our_in))),
            output: Some(File::from(our_out)),
            error: Some(File::from(our_err)),
        })
    }

    pub fn pid(&self) -> u32 {
        self.child.pid
    }

    pub fn input_writer(&self) -> Arc<Mutex<File>> {
        self.input.clone()
    }

    pub fn write_input(&self, data: &[u8]) -> io::Result<()> {
        let mut input = self.input.lock().unwrap_or_else(|p| p.into_inner());
        input.write_all(data)?;
        input.flush()
    }

    /// The child's stdout. Taken once, by the thread that reads it.
    pub fn take_output(&mut self) -> Option<File> {
        self.output.take()
    }

    /// The child's stderr. Taken once, by the thread that reads it.
    pub fn take_error(&mut self) -> Option<File> {
        self.error.take()
    }

    /// Blocks until the child exits; returns its exit code.
    pub fn wait_for_exit(&self) -> u32 {
        self.child.wait_for_exit()
    }

    /// The exit code once the child has exited within `ms`, `None` while it still runs.
    pub fn wait_for_exit_timeout(&self, ms: u32) -> Option<u32> {
        self.child.wait_ms(ms)
    }

    pub fn kill_tree(&self) {
        self.child.kill_tree();
    }
}

enum KeptEnd {
    Read,
    Write,
}

/// One pipe as (read, write) whose child end is inheritable and whose end kept here is not.
fn pipe_kept_here(kept: KeptEnd) -> io::Result<(OwnedHandle, OwnedHandle)> {
    let (read, write) = pipe(true)?;
    let ours = match kept {
        KeptEnd::Read => &read,
        KeptEnd::Write => &write,
    };
    unsafe { SetHandleInformation(raw(ours), HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0)) }
        .map_err(io_err)?;
    Ok((read, write))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::sync::mpsc;
    use std::time::Duration;

    fn assert_send_sync<T: Send + Sync>() {}

    fn read_all_in_background(mut stream: File) -> mpsc::Receiver<Vec<u8>> {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut all = Vec::new();
            let _ = stream.read_to_end(&mut all);
            let _ = tx.send(all);
        });
        rx
    }

    fn exit_within(child: &PipeChild, ms: u32) -> Option<u32> {
        let code = child.wait_for_exit_timeout(ms);
        if code.is_none() {
            child.kill_tree();
            let _ = child.wait_for_exit_timeout(5_000);
        }
        code
    }

    fn text(rx: &mpsc::Receiver<Vec<u8>>) -> String {
        let bytes = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the stream never reached EOF");
        String::from_utf8_lossy(&bytes).into_owned()
    }

    #[test]
    fn a_child_can_be_shared_across_threads() {
        assert_send_sync::<PipeChild>();
    }

    #[test]
    fn stdout_and_stderr_arrive_apart_and_the_exit_code_is_read() {
        let mut child =
            PipeChild::spawn("cmd.exe /d /c \"echo out-line & echo err-line 1>&2\"", "").unwrap();
        assert!(child.pid() > 0);
        let out = read_all_in_background(child.take_output().unwrap());
        let err = read_all_in_background(child.take_error().unwrap());
        assert!(child.take_output().is_none() && child.take_error().is_none());
        let code = exit_within(&child, 10_000);
        let (out, err) = (text(&out), text(&err));
        assert_eq!(code, Some(0));
        assert!(out.contains("out-line"), "{out:?}");
        assert!(!out.contains("err-line"), "{out:?}");
        assert!(err.contains("err-line"), "{err:?}");
        assert!(!err.contains("out-line"), "{err:?}");
    }

    #[test]
    fn input_reaches_the_child_line_by_line() {
        let mut child = PipeChild::spawn("cmd.exe /d /q /k", "").unwrap();
        let out = read_all_in_background(child.take_output().unwrap());
        let writer = child.input_writer();
        std::thread::spawn(move || {
            writer.lock().unwrap().write_all(b"echo typed-in\r\n").unwrap();
        })
        .join()
        .unwrap();
        child.write_input(b"exit 7\r\n").unwrap();
        let code = exit_within(&child, 10_000);
        let out = text(&out);
        assert_eq!(code, Some(7));
        assert!(out.contains("typed-in"), "{out:?}");
    }

    #[test]
    fn killing_the_tree_ends_a_child_waiting_on_its_input() {
        let mut child = PipeChild::spawn("cmd.exe /d /q /k", "").unwrap();
        let out = read_all_in_background(child.take_output().unwrap());
        let err = read_all_in_background(child.take_error().unwrap());
        assert_eq!(child.wait_for_exit_timeout(200), None);
        child.kill_tree();
        assert_eq!(exit_within(&child, 10_000), Some(1));
        text(&out);
        text(&err);
    }

    #[test]
    fn the_child_starts_in_the_folder_it_is_given() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = PipeChild::spawn("cmd.exe /d /c cd", dir.path().to_str().unwrap()).unwrap();
        let out = read_all_in_background(child.take_output().unwrap());
        assert_eq!(exit_within(&child, 10_000), Some(0));
        let out = text(&out);
        let given = dir.path().to_str().unwrap().to_string();
        let canonical = dir.path().canonicalize().unwrap();
        let canonical = canonical.to_str().unwrap().trim_start_matches(r"\\?\");
        let shown = out.trim();
        assert!(
            shown.eq_ignore_ascii_case(&given) || shown.eq_ignore_ascii_case(canonical),
            "{shown:?} vs {given:?}"
        );
    }

    #[test]
    fn a_command_that_cannot_start_is_an_error() {
        assert!(PipeChild::spawn("Z:\\no\\such\\program.exe", "").is_err());
    }
}
