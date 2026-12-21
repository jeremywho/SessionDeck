//! One pseudoconsole and the child process attached to it (`Host/ConPty.cs`). The child is placed
//! in a kill-on-close job, so if this process dies for any reason the child (and everything it
//! started) dies with it rather than lingering unreachable.

#![cfg(windows)]

use std::fs::File;
use std::io::{self, Write};
use std::sync::atomic::{AtomicI16, Ordering};
use std::sync::{Arc, Mutex};

use windows::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::System::Console::{
    COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, ResizePseudoConsole, STD_ERROR_HANDLE,
    STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
};
use windows::Win32::System::Threading::{
    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_CREATION_FLAGS, STARTF_USESTDHANDLES,
    STARTUPINFOEXW,
};

use crate::child_job::{AttributeList, JobbedChild, io_err, pipe, raw};

const MIN_SIZE: i16 = 2;

pub struct ConPty {
    pc: Mutex<Option<isize>>,
    child: JobbedChild,
    cols: AtomicI16,
    rows: AtomicI16,
    input: Arc<Mutex<File>>,
    output: Option<File>,
}

impl ConPty {
    pub fn spawn(command_line: &str, cwd: &str, cols: i16, rows: i16) -> io::Result<Self> {
        let cols = cols.max(MIN_SIZE);
        let rows = rows.max(MIN_SIZE);
        let (in_read, pty_in) = pipe(false)?;
        let (pty_out, out_write) = pipe(false)?;
        let size = COORD { X: cols, Y: rows };
        let hpc = unsafe { CreatePseudoConsole(size, raw(&in_read), raw(&out_write), 0) }
            .map_err(io_err)?;
        drop(in_read);
        drop(out_write);
        let pc = ClosesOnFailure(Some(hpc));

        let mut attrs = AttributeList::new(1)?;
        unsafe {
            attrs.update(
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
                hpc.0 as *const std::ffi::c_void,
                size_of::<HPCON>(),
            )?;
        }
        let mut si = STARTUPINFOEXW::default();
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
        si.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
        si.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
        si.lpAttributeList = attrs.ptr();
        let child = JobbedChild::create(
            command_line,
            cwd,
            false,
            PROCESS_CREATION_FLAGS(0),
            &mut si,
        )?;
        drop(attrs);

        Ok(Self {
            pc: Mutex::new(pc.release().map(|h| h.0)),
            child,
            cols: AtomicI16::new(cols),
            rows: AtomicI16::new(rows),
            input: Arc::new(Mutex::new(File::from(pty_in))),
            output: Some(File::from(pty_out)),
        })
    }

    pub fn pid(&self) -> u32 {
        self.child.pid
    }

    pub fn cols(&self) -> i16 {
        self.cols.load(Ordering::Relaxed)
    }

    pub fn rows(&self) -> i16 {
        self.rows.load(Ordering::Relaxed)
    }

    pub fn resize(&self, cols: i16, rows: i16) {
        let pc = self.pc.lock().unwrap_or_else(|p| p.into_inner());
        let Some(hpc) = *pc else { return };
        let cols = cols.max(MIN_SIZE);
        let rows = rows.max(MIN_SIZE);
        self.cols.store(cols, Ordering::Relaxed);
        self.rows.store(rows, Ordering::Relaxed);
        let _ = unsafe { ResizePseudoConsole(HPCON(hpc), COORD { X: cols, Y: rows }) };
    }

    /// The child's terminal output. Taken once, by the thread that reads it.
    pub fn take_output(&mut self) -> Option<File> {
        self.output.take()
    }

    pub fn input_writer(&self) -> Arc<Mutex<File>> {
        self.input.clone()
    }

    pub fn write_input(&self, data: &[u8]) -> io::Result<()> {
        let mut input = self.input.lock().unwrap_or_else(|p| p.into_inner());
        input.write_all(data)?;
        input.flush()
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

    /// Closes the pseudoconsole. Must happen AFTER the child exits and BEFORE the output pipe is
    /// drained to EOF: ConPTY keeps the write end of that pipe open until it is closed.
    pub fn close_pseudo_console(&self) {
        let mut pc = self.pc.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(hpc) = pc.take() {
            unsafe { ClosePseudoConsole(HPCON(hpc)) };
        }
    }
}

impl Drop for ConPty {
    fn drop(&mut self) {
        self.output = None;
        self.close_pseudo_console();
    }
}

struct ClosesOnFailure(Option<HPCON>);

impl ClosesOnFailure {
    fn release(mut self) -> Option<HPCON> {
        self.0.take()
    }
}

impl Drop for ClosesOnFailure {
    fn drop(&mut self) {
        if let Some(hpc) = self.0.take() {
            unsafe { ClosePseudoConsole(hpc) };
        }
    }
}

/// Clears this process's standard handles. A ConPTY child inherits its parent's standard-handle
/// values when they are redirected, and those values mean nothing in the child, so it reads EOF
/// and exits at once. `spawn` also hands the child invalid std handles, which covers the same case.
pub fn detach_std_handles() {
    for slot in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        let _ = unsafe { SetStdHandle(slot, HANDLE::default()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    fn assert_send_sync<T: Send + Sync>() {}

    fn read_in_background(mut output: File) -> (Arc<Mutex<Vec<u8>>>, mpsc::Receiver<()>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (done, eof) = mpsc::channel();
        let sink = seen.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match output.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => sink.lock().unwrap().extend_from_slice(&buf[..n]),
                }
            }
            let _ = done.send(());
        });
        (seen, eof)
    }

    /// Terminal output with escape sequences and whitespace taken out: ConPTY draws runs of
    /// spaces as cursor moves, so text is compared without either.
    fn plain(bytes: &[u8]) -> String {
        let text = String::from_utf8_lossy(bytes);
        let mut out = String::new();
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                match chars.next() {
                    Some('[') => {
                        for c in chars.by_ref() {
                            if ('\x40'..='\x7e').contains(&c) {
                                break;
                            }
                        }
                    }
                    Some(']') => {
                        while let Some(c) = chars.next() {
                            if c == '\x07' || (c == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                                break;
                            }
                        }
                    }
                    _ => {}
                }
            } else if !c.is_whitespace() {
                out.push(c);
            }
        }
        out
    }

    fn wait_until_seen(seen: &Mutex<Vec<u8>>, needle: &str, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            if plain(&seen.lock().unwrap()).contains(needle) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        false
    }

    fn finish(pty: &ConPty, eof: &mpsc::Receiver<()>) -> Option<u32> {
        let code = pty.wait_for_exit_timeout(10_000);
        if code.is_none() {
            pty.kill_tree();
            let _ = pty.wait_for_exit_timeout(5_000);
        }
        pty.close_pseudo_console();
        assert!(eof.recv_timeout(Duration::from_secs(10)).is_ok(), "the output never reached EOF");
        code
    }

    #[test]
    fn a_pty_can_be_shared_with_the_waiter_thread() {
        assert_send_sync::<ConPty>();
    }

    #[test]
    fn the_childs_output_arrives_through_the_pseudoconsole_and_its_exit_code_is_read() {
        let mut pty = ConPty::spawn("cmd.exe /d /c echo hello-conpty", "", 80, 25).unwrap();
        assert!(pty.pid() > 0);
        let (seen, eof) = read_in_background(pty.take_output().unwrap());
        assert!(pty.take_output().is_none());
        let code = finish(&pty, &eof);
        assert_eq!(code, Some(0));
        assert!(plain(&seen.lock().unwrap()).contains("hello-conpty"));
    }

    #[test]
    fn a_resize_reaches_the_child_and_killing_the_tree_ends_it() {
        let mut pty = ConPty::spawn("cmd.exe /d /q /k", "", 1, 0).unwrap();
        assert_eq!((pty.cols(), pty.rows()), (2, 2));
        let (seen, eof) = read_in_background(pty.take_output().unwrap());
        pty.resize(100, 40);
        assert_eq!((pty.cols(), pty.rows()), (100, 40));
        pty.write_input(b"mode con\r\n").unwrap();
        let resized = wait_until_seen(&seen, "Columns:100", Duration::from_secs(15))
            && wait_until_seen(&seen, "Lines:40", Duration::from_secs(5));
        assert_eq!(pty.wait_for_exit_timeout(0), None);
        pty.kill_tree();
        let code = finish(&pty, &eof);
        assert!(resized, "mode con never reported 100x40: {}", plain(&seen.lock().unwrap()));
        assert_eq!(code, Some(1));
    }

    #[test]
    fn input_written_from_another_thread_reaches_the_child() {
        let mut pty = ConPty::spawn("cmd.exe /d /q /k", "", 80, 25).unwrap();
        let (seen, eof) = read_in_background(pty.take_output().unwrap());
        let writer = pty.input_writer();
        std::thread::spawn(move || {
            writer.lock().unwrap().write_all(b"echo typed-in-pty\r\nexit 7\r\n").unwrap();
        })
        .join()
        .unwrap();
        let code = finish(&pty, &eof);
        assert!(plain(&seen.lock().unwrap()).contains("typed-in-pty"));
        assert_eq!(code, Some(7));
    }

    #[test]
    fn closing_twice_and_resizing_after_close_are_harmless() {
        let mut pty = ConPty::spawn("cmd.exe /d /c exit 3", "", 80, 25).unwrap();
        let (_seen, eof) = read_in_background(pty.take_output().unwrap());
        let code = finish(&pty, &eof);
        assert_eq!(code, Some(3));
        pty.close_pseudo_console();
        pty.resize(50, 10);
        assert_eq!((pty.cols(), pty.rows()), (80, 25));
    }

    #[test]
    fn a_command_that_cannot_start_is_an_error() {
        assert!(ConPty::spawn("Z:\\no\\such\\program.exe", "", 80, 25).is_err());
    }
}
