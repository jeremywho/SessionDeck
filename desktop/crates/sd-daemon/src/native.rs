//! Win32 process, window, path and named-mutex helpers (`Native.cs`).
//!
//! Everything here is read-only towards other processes except [`kill_process_tree`], which only
//! ever ends the tree it is handed.

use std::collections::{HashMap, HashSet};

/// Every process: its parent pid and executable file name (`claude.exe`), from one snapshot.
pub type ProcessTable = HashMap<u32, (u32, String)>;

/// Child pid -> parent pid.
pub type ParentMap = HashMap<u32, u32>;

pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;
pub const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;

/// Serialises tests that swap process-wide seams (locators, the process environment).
#[cfg(test)]
pub(crate) static TEST_SEAMS: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(crate) fn seams() -> std::sync::MutexGuard<'static, ()> {
    TEST_SEAMS.lock().unwrap_or_else(|e| e.into_inner())
}

const SHELL_NAMES: [&str; 5] = ["bash.exe", "sh.exe", "pwsh.exe", "powershell.exe", "cmd.exe"];

/// An executable's name the way .NET's `Process.ProcessName` gives it: without `.exe`.
pub fn exe_stem(name: &str) -> &str {
    if name.len() > 4 && name[name.len() - 4..].eq_ignore_ascii_case(".exe") {
        &name[..name.len() - 4]
    } else {
        name
    }
}

pub fn build_parent_map() -> ParentMap {
    build_process_table().into_iter().map(|(pid, (parent, _))| (pid, parent)).collect()
}

pub fn parent_map_of(table: &ProcessTable) -> ParentMap {
    table.iter().map(|(pid, (parent, _))| (*pid, *parent)).collect()
}

/// The `.NET`-style process name (no extension) of `pid` in `table`, or empty.
pub fn name_in(table: &ProcessTable, pid: u32) -> String {
    table.get(&pid).map(|(_, n)| exe_stem(n).to_string()).unwrap_or_default()
}

/// Shells running under `pid`, counted once per chain: a Claude background shell is
/// bash -> bash -> conhost, and only the top of that chain counts.
pub fn top_level_shells(pid: u32, table: &ProcessTable) -> i32 {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (child, (parent, _)) in table {
        children.entry(*parent).or_default().push(*child);
    }
    let mut count = 0;
    let mut stack = vec![(pid, false)];
    let mut seen: HashSet<u32> = HashSet::from([pid]);
    while let Some((cur, under_shell)) = stack.pop() {
        let Some(kids) = children.get(&cur) else { continue };
        for &kid in kids {
            if !seen.insert(kid) {
                continue;
            }
            let is_shell = table
                .get(&kid)
                .is_some_and(|(_, n)| SHELL_NAMES.iter().any(|s| s.eq_ignore_ascii_case(n)));
            if is_shell && !under_shell {
                count += 1;
            }
            stack.push((kid, under_shell || is_shell));
        }
    }
    count
}

/// The start of the process at `pid`, .NET UTC ticks; `None` when it could not be read.
pub fn process_start_ticks(pid: u32) -> Option<i64> {
    sd_host::liveness::process_start_ticks(pid)
}

#[cfg(windows)]
mod win {
    use super::*;
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM, WAIT_ABANDONED,
        WAIT_OBJECT_0,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_NAME_NORMALIZED, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, GetFinalPathNameByHandleW, OPEN_EXISTING,
    };
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Threading::{
        CreateMutexW, GetExitCodeProcess, OpenMutexW, OpenProcess, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, QueryFullProcessImageNameW, ReleaseMutex,
        SYNCHRONIZATION_SYNCHRONIZE, TerminateProcess, WaitForSingleObject,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
    };
    use windows::core::{BOOL, HSTRING, PWSTR};

    const STILL_ACTIVE: u32 = 259;

    pub(super) struct Owned(pub HANDLE);

    impl Drop for Owned {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                let _ = unsafe { CloseHandle(self.0) };
            }
        }
    }

    pub fn build_process_table() -> ProcessTable {
        let mut map = ProcessTable::new();
        let Ok(snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
            return map;
        };
        let snap = Owned(snap);
        let mut pe = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        if unsafe { Process32FirstW(snap.0, &mut pe) }.is_ok() {
            loop {
                let end = pe.szExeFile.iter().position(|c| *c == 0).unwrap_or(pe.szExeFile.len());
                let name = String::from_utf16_lossy(&pe.szExeFile[..end]);
                map.insert(pe.th32ProcessID, (pe.th32ParentProcessID, name));
                if unsafe { Process32NextW(snap.0, &mut pe) }.is_err() {
                    break;
                }
            }
        }
        map
    }

    pub fn is_process_alive(pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
            Ok(h) => {
                let h = Owned(h);
                let mut code = 0u32;
                if unsafe { GetExitCodeProcess(h.0, &mut code) }.is_err() {
                    return true;
                }
                code == STILL_ACTIVE
            }
            Err(e) => e.code() == ERROR_ACCESS_DENIED.to_hresult(),
        }
    }

    pub fn process_image_path(pid: u32) -> Option<String> {
        let h = Owned(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?);
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        unsafe { QueryFullProcessImageNameW(h.0, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len) }.ok()?;
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }

    pub fn terminate(pid: u32) -> bool {
        let Ok(h) = (unsafe { OpenProcess(PROCESS_TERMINATE, false, pid) }) else {
            return false;
        };
        let h = Owned(h);
        unsafe { TerminateProcess(h.0, 1) }.is_ok()
    }

    unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let map = unsafe { &mut *(lparam.0 as *mut HashMap<u32, Vec<(isize, String)>>) };
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return BOOL(1);
        }
        let len = unsafe { GetWindowTextLengthW(hwnd) };
        if len <= 0 {
            return BOOL(1);
        }
        let mut buf = vec![0u16; len as usize + 1];
        let n = unsafe { GetWindowTextW(hwnd, &mut buf) }.max(0) as usize;
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        map.entry(pid).or_default().push((hwnd.0 as isize, String::from_utf16_lossy(&buf[..n])));
        BOOL(1)
    }

    pub fn top_windows_by_pid() -> HashMap<u32, Vec<(isize, String)>> {
        let mut map: HashMap<u32, Vec<(isize, String)>> = HashMap::new();
        let _ = unsafe { EnumWindows(Some(collect), LPARAM(&mut map as *mut _ as isize)) };
        map
    }

    pub fn final_path(path: &str) -> Option<String> {
        let h = unsafe {
            CreateFileW(
                &HSTRING::from(path),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                None,
            )
        }
        .ok()?;
        let h = Owned(h);
        let mut buf = vec![0u16; 1024];
        let n = unsafe { GetFinalPathNameByHandleW(h.0, &mut buf, FILE_NAME_NORMALIZED) } as usize;
        if n == 0 || n >= buf.len() {
            return None;
        }
        let s = String::from_utf16_lossy(&buf[..n]);
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return Some(format!(r"\\{rest}"));
        }
        Some(s.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(s))
    }

    /// A named kernel mutex (`Local\`-less names are session-local, as .NET's `new Mutex(..., name)`).
    pub struct NamedMutex {
        handle: Owned,
        held: bool,
    }

    // SAFETY: a kernel mutex handle may be used from any thread; ownership is tracked per thread by
    // the kernel, which is why `release` must run on the thread that acquired it.
    unsafe impl Send for NamedMutex {}

    impl NamedMutex {
        /// Creates or opens `name`. With `initial_owner`, the returned flag says whether this call
        /// created it (and so holds it), as `new Mutex(true, name, out createdNew)` does.
        pub fn create(name: &str, initial_owner: bool) -> Option<(Self, bool)> {
            let h = unsafe { CreateMutexW(None, initial_owner, &HSTRING::from(name)) }.ok()?;
            let existed = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
            let created = !existed;
            Some((Self { handle: Owned(h), held: initial_owner && created }, created))
        }

        /// Waits up to `timeout_ms` for ownership; an abandoned mutex counts as acquired.
        pub fn acquire(&mut self, timeout_ms: u32) -> bool {
            if self.held {
                return true;
            }
            let r = unsafe { WaitForSingleObject(self.handle.0, timeout_ms) };
            self.held = r == WAIT_OBJECT_0 || r == WAIT_ABANDONED;
            self.held
        }

        pub fn held(&self) -> bool {
            self.held
        }

        pub fn release(&mut self) {
            if self.held {
                let _ = unsafe { ReleaseMutex(self.handle.0) };
                self.held = false;
            }
        }
    }

    impl Drop for NamedMutex {
        fn drop(&mut self) {
            self.release();
        }
    }

    /// Whether a mutex of that name exists in this session (someone holds the single instance).
    pub fn named_mutex_exists(name: &str) -> bool {
        match unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, &HSTRING::from(name)) } {
            Ok(h) => {
                drop(Owned(h));
                true
            }
            Err(e) => e.code() == ERROR_ACCESS_DENIED.to_hresult(),
        }
    }
}

#[cfg(windows)]
pub use win::{NamedMutex, build_process_table, final_path, is_process_alive, named_mutex_exists, top_windows_by_pid};

#[cfg(not(windows))]
pub fn build_process_table() -> ProcessTable {
    ProcessTable::new()
}

#[cfg(not(windows))]
pub fn is_process_alive(_pid: u32) -> bool {
    false
}

#[cfg(not(windows))]
pub fn top_windows_by_pid() -> HashMap<u32, Vec<(isize, String)>> {
    HashMap::new()
}

#[cfg(not(windows))]
pub fn final_path(_path: &str) -> Option<String> {
    None
}

/// The full image path of `pid`, or `None` when it cannot be opened.
pub fn process_image_path(pid: u32) -> Option<String> {
    #[cfg(windows)]
    {
        win::process_image_path(pid)
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
        None
    }
}

/// The `.NET`-style process name of `pid` (`claude`, `SessionDeck`): from its image when it can be
/// opened, else from a fresh process snapshot. Empty when the pid is not running.
pub fn process_name(pid: u32) -> String {
    if let Some(path) = process_image_path(pid) {
        let file = path.rsplit(['\\', '/']).next().unwrap_or(&path);
        return exe_stem(file).to_string();
    }
    name_in(&build_process_table(), pid)
}

/// Ends `pid` and every process descended from it (children first). A "child" that started before
/// its recorded parent is a reused pid, not a descendant, and is left alone.
pub fn kill_process_tree(pid: u32) -> bool {
    let me = std::process::id();
    if pid == 0 || pid == 4 || pid == me {
        return false;
    }
    let table = build_process_table();
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (child, (parent, _)) in &table {
        children.entry(*parent).or_default().push(*child);
    }
    let mut order = Vec::new();
    let mut seen: HashSet<u32> = HashSet::from([pid]);
    let mut stack = vec![pid];
    while let Some(cur) = stack.pop() {
        order.push(cur);
        let cur_start = process_start_ticks(cur);
        for &kid in children.get(&cur).map(Vec::as_slice).unwrap_or(&[]) {
            if kid == 0 || kid == 4 || kid == me || !seen.insert(kid) {
                continue;
            }
            if let (Some(parent_start), Some(kid_start)) = (cur_start, process_start_ticks(kid))
                && kid_start < parent_start
            {
                continue;
            }
            stack.push(kid);
        }
    }
    let mut root_ended = false;
    for p in order.into_iter().rev() {
        #[cfg(windows)]
        {
            let ended = win::terminate(p);
            if p == pid {
                root_ended = ended;
            }
        }
        #[cfg(not(windows))]
        {
            let _ = p;
        }
    }
    root_ended
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(rows: &[(u32, u32, &str)]) -> ProcessTable {
        rows.iter().map(|(p, parent, n)| (*p, (*parent, n.to_string()))).collect()
    }

    #[test]
    fn counts_each_shell_chain_once_and_ignores_non_shells() {
        let t = table(&[
            (100, 1, "claude.exe"),
            (200, 100, "bash.exe"),
            (201, 200, "bash.exe"),
            (202, 201, "conhost.exe"),
            (300, 100, "pwsh.exe"),
            (301, 300, "cmd.exe"),
            (400, 100, "node.exe"),
            (500, 2, "bash.exe"),
        ]);
        assert_eq!(top_level_shells(100, &t), 2);
        assert_eq!(top_level_shells(400, &t), 0);
        assert_eq!(top_level_shells(999, &t), 0);
    }

    #[test]
    fn an_exe_name_loses_its_extension_like_dotnet_process_name() {
        assert_eq!(exe_stem("SessionDeck.exe"), "SessionDeck");
        assert_eq!(exe_stem("claude.EXE"), "claude");
        assert_eq!(exe_stem("claude.exe.old.123"), "claude.exe.old.123");
        assert_eq!(exe_stem(".exe"), ".exe");
    }

    #[cfg(windows)]
    #[test]
    fn this_process_is_in_the_table_alive_and_named() {
        let t = build_process_table();
        let me = std::process::id();
        assert!(t.contains_key(&me));
        assert!(is_process_alive(me));
        assert!(!is_process_alive(0));
        assert!(!process_name(me).is_empty());
        assert!(!process_name(me).to_ascii_lowercase().ends_with(".exe"));
        assert_eq!(build_parent_map().get(&me), t.get(&me).map(|(p, _)| p));
    }

    #[cfg(windows)]
    #[test]
    fn a_final_path_resolves_an_existing_folder_and_not_a_missing_one() {
        let dir = tempfile::tempdir().unwrap();
        let resolved = final_path(&dir.path().to_string_lossy()).unwrap();
        assert!(!resolved.starts_with(r"\\?\"));
        assert!(std::path::Path::new(&resolved).is_dir());
        assert!(final_path(&dir.path().join("missing").to_string_lossy()).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn a_named_mutex_is_created_once_and_seen_by_name() {
        let name = format!("SessionDeckTest_{}", uuid::Uuid::new_v4().simple());
        assert!(!named_mutex_exists(&name));
        let (mut first, created) = NamedMutex::create(&name, true).unwrap();
        assert!(created && first.held());
        assert!(named_mutex_exists(&name));
        let (_second, created_again) = NamedMutex::create(&name, false).unwrap();
        assert!(!created_again);
        first.release();
        assert!(!first.held());
        assert!(first.acquire(0));
    }

    #[test]
    fn the_tree_of_nothing_is_never_killed() {
        assert!(!kill_process_tree(0));
        assert!(!kill_process_tree(4));
        assert!(!kill_process_tree(std::process::id()));
    }
}
