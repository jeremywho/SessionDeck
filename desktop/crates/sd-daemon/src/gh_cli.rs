//! Runs `gh` (and the other CLIs this wave probes) hidden, with a timeout and both pipes drained at
//! once (`GhCli.cs`). Also holds the registry `Path`/environment reads those probes need.

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

/// `CREATE_NO_WINDOW`: a child of a windowless daemon must never flash a console.
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GhResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub not_found: bool,
    pub timed_out: bool,
}

impl GhResult {
    pub fn ok(stdout: impl Into<String>) -> Self {
        Self { stdout: stdout.into(), ..Self::default() }
    }

    pub fn missing() -> Self {
        Self { exit_code: -1, not_found: true, ..Self::default() }
    }
}

/// One hidden child run to completion (or to its deadline, when its whole tree is killed).
pub fn run_hidden(program: &str, args: &[String], cwd: Option<&str>, env: &[(&str, &str)], timeout: Option<Duration>) -> GhResult {
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return GhResult::missing(),
        Err(_) => return GhResult::missing(),
    };
    #[cfg(windows)]
    let job = {
        use std::os::windows::io::AsRawHandle;
        let job = sd_host::child_job::ChildJob::create_kill_on_close();
        if let Some(j) = &job {
            j.assign_process(windows::Win32::Foundation::HANDLE(child.as_raw_handle()));
        }
        job
    };
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let out = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(p) = out_pipe.as_mut() {
            let _ = p.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });
    let err = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(p) = err_pipe.as_mut() {
            let _ = p.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    let finished = wait_for(&mut child, timeout);
    if !finished {
        #[cfg(windows)]
        if let Some(j) = &job {
            j.terminate();
        }
        let _ = child.kill();
        let _ = child.wait();
        let _ = out.join();
        let _ = err.join();
        return GhResult { exit_code: -1, timed_out: true, ..GhResult::default() };
    }
    let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
    #[cfg(windows)]
    drop(job);
    GhResult { exit_code: code, stdout: out.join().unwrap_or_default(), stderr: err.join().unwrap_or_default(), not_found: false, timed_out: false }
}

#[cfg(windows)]
fn wait_for(child: &mut std::process::Child, timeout: Option<Duration>) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{INFINITE, WaitForSingleObject};
    let ms = timeout.map(|t| t.as_millis().min(u32::MAX as u128 - 1) as u32).unwrap_or(INFINITE);
    unsafe { WaitForSingleObject(HANDLE(child.as_raw_handle()), ms) == WAIT_OBJECT_0 }
}

#[cfg(not(windows))]
fn wait_for(child: &mut std::process::Child, timeout: Option<Duration>) -> bool {
    let deadline = timeout.map(|t| std::time::Instant::now() + t);
    loop {
        if let Ok(Some(_)) = child.try_wait() {
            return true;
        }
        if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

static EXE: Mutex<String> = Mutex::new(String::new());

fn current_exe() -> String {
    let exe = EXE.lock().unwrap_or_else(|e| e.into_inner());
    if exe.is_empty() { "gh".to_string() } else { exe.clone() }
}

/// `gh.exe` in the first directory of a `Path` value that holds one.
pub fn find_on_path(path_value: Option<&str>, exists: impl Fn(&str) -> bool) -> Option<String> {
    for dir in path_value.unwrap_or("").split(';').map(str::trim).filter(|d| !d.is_empty()) {
        let expanded = expand_env_vars(dir);
        let candidate = if expanded.ends_with('\\') || expanded.ends_with('/') {
            format!("{expanded}gh.exe")
        } else {
            format!("{expanded}\\gh.exe")
        };
        if exists(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// `%NAME%` references replaced from this process's environment; unknown ones are left as typed.
pub fn expand_env_vars(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(end) => {
                let name = &after[..end];
                match std::env::var(name) {
                    Ok(v) if !name.is_empty() => out.push_str(&v),
                    _ => {
                        out.push('%');
                        out.push_str(name);
                        out.push('%');
                    }
                }
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// The process PATH is fixed at launch, so gh installed since then is only found through the registry's PATH.
fn from_registry_path() -> Option<String> {
    let machine = registry_env(false, "Path").unwrap_or_default();
    let user = registry_env(true, "Path").unwrap_or_default();
    find_on_path(Some(&format!("{machine};{user}")), |p| std::path::Path::new(p).is_file())
}

/// Runs `gh` hidden; a `gh` missing from this process's PATH is looked for again on the registry's.
pub fn run(args: &[String], timeout: Option<Duration>) -> GhResult {
    let exe = current_exe();
    let result = run_hidden(&exe, args, None, &[], timeout);
    if !result.not_found {
        return result;
    }
    match from_registry_path() {
        Some(full) if !full.eq_ignore_ascii_case(&exe) => {
            *EXE.lock().unwrap_or_else(|e| e.into_inner()) = full.clone();
            run_hidden(&full, args, None, &[], timeout)
        }
        _ => result,
    }
}

/// [`run`] on a blocking thread, for the async services.
pub async fn run_async(args: Vec<String>, timeout: Option<Duration>) -> GhResult {
    tokio::task::spawn_blocking(move || run(&args, timeout)).await.unwrap_or_else(|_| GhResult::missing())
}

/// A string value under `HKCU\Environment` (`user`) or the machine's `Session Manager\Environment`, unexpanded.
#[cfg(windows)]
pub fn registry_env(user: bool, name: &str) -> Option<String> {
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{
        HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ, RegGetValueW,
    };
    use windows::core::HSTRING;
    let (root, sub) = if user {
        (HKEY_CURRENT_USER, "Environment")
    } else {
        (HKEY_LOCAL_MACHINE, "SYSTEM\\CurrentControlSet\\Control\\Session Manager\\Environment")
    };
    let sub = HSTRING::from(sub);
    let value = HSTRING::from(name);
    let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND;
    let mut bytes = 0u32;
    let rc = unsafe { RegGetValueW(root, &sub, &value, flags, None, None, Some(&mut bytes)) };
    if rc != ERROR_SUCCESS || bytes == 0 {
        return None;
    }
    let mut buf = vec![0u16; (bytes as usize).div_ceil(2) + 1];
    let mut size = (buf.len() * 2) as u32;
    let rc = unsafe { RegGetValueW(root, &sub, &value, flags, None, Some(buf.as_mut_ptr().cast()), Some(&mut size)) };
    if rc != ERROR_SUCCESS {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

#[cfg(not(windows))]
pub fn registry_env(_user: bool, _name: &str) -> Option<String> {
    None
}

/// The current User-over-Machine registry value of an environment variable (`FreshEnvironment.ReadCurrent`).
pub fn registry_env_current(name: &str) -> Option<String> {
    registry_env(true, name).or_else(|| registry_env(false, name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gh_is_found_in_a_path_value_read_after_launch() {
        let path = r"C:\a;;%SystemRoot%\x; C:\Program Files\GitHub CLI\ ";
        let found = find_on_path(Some(path), |p| p.eq_ignore_ascii_case(r"C:\Program Files\GitHub CLI\gh.exe"));
        assert_eq!(Some(r"C:\Program Files\GitHub CLI\gh.exe".to_string()), found);
    }

    #[test]
    fn a_path_without_gh_finds_nothing() {
        assert_eq!(None, find_on_path(Some(r"C:\a;C:\b"), |_| false));
    }

    #[test]
    fn unknown_variables_stay_as_typed() {
        assert_eq!("%SD_SURELY_NOT_SET_42%\\x", expand_env_vars("%SD_SURELY_NOT_SET_42%\\x"));
        assert_eq!("50% off", expand_env_vars("50% off"));
    }

    #[test]
    fn a_missing_program_is_reported_as_not_found() {
        let r = run_hidden("sd-no-such-program-4242", &[], None, &[], Some(Duration::from_secs(5)));
        assert!(r.not_found);
    }

    #[cfg(windows)]
    #[test]
    fn both_pipes_are_drained_and_a_slow_child_is_killed_at_its_deadline() {
        let args: Vec<String> = ["/d", "/c", "echo out& echo err 1>&2& exit 3"].iter().map(|s| s.to_string()).collect();
        let r = run_hidden("cmd.exe", &args, None, &[], Some(Duration::from_secs(20)));
        assert_eq!((3, "out", "err"), (r.exit_code, r.stdout.trim(), r.stderr.trim()));

        let slow: Vec<String> = ["/d", "/c", "ping -n 30 127.0.0.1 >NUL"].iter().map(|s| s.to_string()).collect();
        let started = std::time::Instant::now();
        let r = run_hidden("cmd.exe", &slow, None, &[], Some(Duration::from_millis(300)));
        assert!(r.timed_out);
        assert!(started.elapsed() < Duration::from_secs(15));
    }
}
