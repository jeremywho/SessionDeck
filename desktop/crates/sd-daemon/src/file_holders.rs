//! "Which process currently has this file open?", via the Restart Manager API (`FileHolders.cs`).
//!
//! Codex has no live-session registry, and `codex resume` appends to the original rollout, so the
//! one reliable liveness signal is that a running Codex holds its rollout open. Restart Manager is
//! the documented, non-admin way to ask; this only ever asks, never restarts anything. A call costs
//! ~50 ms, which is why the Codex scanner calls it from a background thread with a budget.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileOwnerState {
    Owned,
    Unowned,
    Indeterminate,
}

/// A Restart Manager ownership query that never conflates "unowned" with "query failed".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileOwnerResult {
    pub state: FileOwnerState,
    pub pid: u32,
    pub error_code: i32,
    pub error_stage: String,
}

impl FileOwnerResult {
    pub fn owned(pid: u32) -> Self {
        Self { state: FileOwnerState::Owned, pid, error_code: 0, error_stage: String::new() }
    }

    pub fn unowned() -> Self {
        Self { state: FileOwnerState::Unowned, pid: 0, error_code: 0, error_stage: String::new() }
    }

    pub fn indeterminate(stage: &str, error_code: i32) -> Self {
        Self { state: FileOwnerState::Indeterminate, pid: 0, error_code, error_stage: stage.to_string() }
    }
}

/// Whether a process named `process_name`* holds `path` open.
pub fn query_owner(path: &str, process_name: &str) -> FileOwnerResult {
    query_paths(&[path.to_string()], process_name)
}

/// Whether any process named `process_name`* holds at least one of `paths` open: eliminates a
/// batch of unowned rollouts in one Restart Manager session before bisecting.
pub fn query_any_owned(paths: &[String], process_name: &str) -> FileOwnerResult {
    if paths.is_empty() {
        return FileOwnerResult::unowned();
    }
    query_paths(paths, process_name)
}

#[cfg(windows)]
fn query_paths(paths: &[String], process_name: &str) -> FileOwnerResult {
    use std::sync::atomic::{AtomicU64, Ordering};
    use windows::Win32::System::RestartManager::{
        RM_PROCESS_INFO, RmEndSession, RmGetList, RmRegisterResources, RmStartSession,
    };
    use windows::core::{PCWSTR, PWSTR};

    const MAX_PROCS: usize = 12;
    const ERROR_MORE_DATA: u32 = 234;
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);

    struct Session(u32);
    impl Drop for Session {
        fn drop(&mut self) {
            let _ = unsafe { RmEndSession(self.0) };
        }
    }

    let ticks = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let key = format!("{:016x}{:016x}", ticks, SEQUENCE.fetch_add(1, Ordering::Relaxed));
    let mut key_w: Vec<u16> = key.encode_utf16().chain(std::iter::once(0)).collect();
    let mut handle = 0u32;
    let error = unsafe { RmStartSession(&mut handle, None, PWSTR(key_w.as_mut_ptr())) };
    if error.0 != 0 {
        return FileOwnerResult::indeterminate("start", error.0 as i32);
    }
    let session = Session(handle);

    let wide: Vec<Vec<u16>> =
        paths.iter().map(|p| p.encode_utf16().chain(std::iter::once(0)).collect()).collect();
    let names: Vec<PCWSTR> = wide.iter().map(|w| PCWSTR(w.as_ptr())).collect();
    let error = unsafe { RmRegisterResources(session.0, Some(&names), None, None) };
    if error.0 != 0 {
        return FileOwnerResult::indeterminate("register", error.0 as i32);
    }

    let mut procs = vec![RM_PROCESS_INFO::default(); MAX_PROCS];
    let mut count = procs.len() as u32;
    let mut needed = 0u32;
    let mut reasons = 0u32;
    let mut error =
        unsafe { RmGetList(session.0, &mut needed, &mut count, Some(procs.as_mut_ptr()), &mut reasons) }.0;
    let mut attempt = 0;
    while attempt < 2 && error == ERROR_MORE_DATA && needed > 0 && needed < 4096 {
        procs = vec![RM_PROCESS_INFO::default(); needed as usize + 8];
        count = procs.len() as u32;
        reasons = 0;
        error = unsafe { RmGetList(session.0, &mut needed, &mut count, Some(procs.as_mut_ptr()), &mut reasons) }.0;
        attempt += 1;
    }
    if error != 0 {
        return FileOwnerResult::indeterminate("list", error as i32);
    }

    let prefix = process_name.to_lowercase();
    for p in procs.iter().take((count as usize).min(procs.len())) {
        let end = p.strAppName.iter().position(|c| *c == 0).unwrap_or(p.strAppName.len());
        let app = String::from_utf16_lossy(&p.strAppName[..end]).to_lowercase();
        if app.starts_with(&prefix) {
            return FileOwnerResult::owned(p.Process.dwProcessId);
        }
    }
    FileOwnerResult::unowned()
}

#[cfg(not(windows))]
fn query_paths(_paths: &[String], _process_name: &str) -> FileOwnerResult {
    FileOwnerResult::indeterminate("unsupported", 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indeterminate_owner_result_preserves_restart_manager_diagnostics() {
        let r = FileOwnerResult::indeterminate("list", 234);
        assert_eq!(r.state, FileOwnerState::Indeterminate);
        assert_eq!(r.error_stage, "list");
        assert_eq!(r.error_code, 234);
        assert_eq!(r.pid, 0);
    }

    #[test]
    fn no_paths_is_unowned_without_a_query() {
        assert_eq!(query_any_owned(&[], "codex").state, FileOwnerState::Unowned);
    }

    #[cfg(windows)]
    #[test]
    fn a_file_this_process_holds_is_owned_by_this_process_and_a_closed_one_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("held.jsonl");
        std::fs::write(&path, b"{}\n").unwrap();
        let p = path.to_string_lossy().into_owned();
        let me = crate::native::process_name(std::process::id());

        let held = std::fs::File::open(&path).unwrap();
        let r = query_owner(&p, &me);
        assert_eq!(r.state, FileOwnerState::Owned, "{r:?}");
        assert_eq!(r.pid, std::process::id());
        assert_eq!(query_owner(&p, "no-such-process-name").state, FileOwnerState::Unowned);
        assert_eq!(query_any_owned(&[p.clone(), p.clone() + ".other"], &me).state, FileOwnerState::Owned);
        drop(held);

        assert_eq!(query_owner(&p, &me).state, FileOwnerState::Unowned);
    }
}
