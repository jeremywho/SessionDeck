//! Keeps child processes and routing-env checks aligned with the Windows User/Machine registry
//! environment (`FreshEnvironment.cs`), even when the daemon was started from an older process
//! with a stale environment block.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::process::Command;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use sd_host::HostRecord;

/// An environment block; keys keep their own case and are matched case-insensitively.
pub type EnvMap = BTreeMap<String, String>;

const TRACKED_ROUTING_VARIABLES: [&str; 7] = [
    "CLOUD_CODE_URL",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_AUTH_TOKEN",
    "OPENAI_BASE_URL",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
];

const CACHE_TTL: Duration = Duration::from_secs(10);

struct State {
    known_registry_keys: HashSet<String>,
    cached_at: Option<Instant>,
    cached_registry: HashMap<String, String>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| {
    Mutex::new(State { known_registry_keys: HashSet::new(), cached_at: None, cached_registry: HashMap::new() })
});

type LegacyKey = (u32, i64, String);
static LEGACY_ENV_CACHE: LazyLock<Mutex<HashMap<LegacyKey, Option<String>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The non-secret proxy/endpoint variable that routes a provider's CLI, or empty if none is tracked.
pub fn routing_var_for(provider: &str) -> &'static str {
    match provider {
        "Agy" => "CLOUD_CODE_URL",
        "Claude" => "ANTHROPIC_BASE_URL",
        "Codex" => "OPENAI_BASE_URL",
        _ => "",
    }
}

/// Stable non-secret fingerprint of a provider's routing variable (`NAME=VALUE`, or empty when unset).
pub fn routing_env_for(provider: &str, read: impl Fn(&str) -> Option<String>) -> String {
    let name = routing_var_for(provider);
    if name.is_empty() {
        return String::new();
    }
    let value = read(name).unwrap_or_default();
    let value = value.trim();
    if value.is_empty() { String::new() } else { format!("{name}={value}") }
}

/// The current User-over-Machine registry value of `name` (cached for ten seconds; [`invalidate`]
/// drops the cache on `WM_SETTINGCHANGE`).
pub fn read_current(name: &str) -> Option<String> {
    let mut st = state();
    if st.cached_at.is_none_or(|at| at.elapsed() >= CACHE_TTL) {
        st.cached_registry = build_merged_registry(&read_scope(Scope::Machine), &read_scope(Scope::User));
        st.cached_at = Some(Instant::now());
    }
    st.cached_registry.get(&name.to_uppercase()).cloned()
}

pub fn invalidate() {
    state().cached_at = None;
}

/// Refreshes this process's own environment from the Machine + User registry scopes.
pub fn refresh_process() {
    let machine = read_scope(Scope::Machine);
    let user = read_scope(Scope::User);
    if machine.is_empty() && user.is_empty() {
        return;
    }
    let before = process_env();
    let mut current = before.clone();
    let previous_known = remember(&machine, &user);
    apply(&mut current, &machine, &user, &previous_known);

    for (k, v) in &current {
        if before.get(k) != Some(v) {
            // SAFETY: the daemon refreshes its environment from its own control thread at startup
            // and on WM_SETTINGCHANGE; no other thread enumerates the block concurrently.
            unsafe { std::env::set_var(k, v) };
        }
    }
    for k in before.keys() {
        if !current.contains_key(k) {
            // SAFETY: as above.
            unsafe { std::env::remove_var(k) };
        }
    }
}

/// The environment a child should start with: this process's block with fresh Machine + User
/// registry values overlaid.
pub fn fresh_child_env() -> EnvMap {
    let mut target = process_env();
    let machine = read_scope(Scope::Machine);
    let user = read_scope(Scope::User);
    if machine.is_empty() && user.is_empty() {
        return target;
    }
    let previous_known = remember(&machine, &user);
    apply(&mut target, &machine, &user, &previous_known);
    target
}

/// Gives `cmd` exactly `env` as its environment.
pub fn set_command_env(cmd: &mut Command, env: &EnvMap) {
    cmd.env_clear();
    cmd.envs(env);
}

/// Overlays fresh Machine + User registry variables onto a child process before launch.
pub fn apply_to(cmd: &mut Command) {
    set_command_env(cmd, &fresh_child_env());
}

pub fn process_env() -> EnvMap {
    std::env::vars_os()
        .map(|(k, v)| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned()))
        .collect()
}

fn remember(machine: &EnvMap, user: &EnvMap) -> Vec<String> {
    let mut st = state();
    let previous: Vec<String> = st.known_registry_keys.iter().cloned().collect();
    st.cached_registry = build_merged_registry(machine, user);
    st.cached_at = Some(Instant::now());
    for k in machine.keys().chain(user.keys()) {
        if !is_path(k) {
            st.known_registry_keys.insert(k.to_uppercase());
        }
    }
    previous
}

/// Pure merge of Machine and User registry scopes onto `target`: User overrides Machine, `PATH`
/// concatenates Machine then User, process-level `SD_*` overrides are preserved, and routing or
/// previously known registry variables that are gone from the registry are removed.
pub fn apply(target: &mut EnvMap, machine: &EnvMap, user: &EnvMap, previously_known: &[String]) {
    let merged_path = merge_path(get_ignore_case(machine, "PATH"), get_ignore_case(user, "PATH"));
    if !merged_path.is_empty() {
        set_ignore_case(target, "PATH", merged_path);
    }
    for (k, v) in machine.iter().chain(user.iter()) {
        if is_path(k) || is_protected_override(target, k) {
            continue;
        }
        set_ignore_case(target, k, v.clone());
    }
    let mut to_check: Vec<String> = TRACKED_ROUTING_VARIABLES.iter().map(|s| s.to_string()).collect();
    to_check.extend(previously_known.iter().cloned());
    for k in to_check {
        if is_path(&k) || is_protected_override(target, &k) {
            continue;
        }
        if get_ignore_case(user, &k).is_none() && get_ignore_case(machine, &k).is_none() {
            target.retain(|key, _| !key.eq_ignore_ascii_case(&k));
        }
    }
}

pub fn merge_path(machine_path: Option<&str>, user_path: Option<&str>) -> String {
    let mut parts = Vec::new();
    for raw in [machine_path, user_path].into_iter().flatten() {
        for segment in raw.split(';') {
            let trimmed = segment.trim();
            if !trimmed.is_empty() {
                parts.push(trimmed);
            }
        }
    }
    parts.join(";")
}

fn build_merged_registry(machine: &EnvMap, user: &EnvMap) -> HashMap<String, String> {
    let mut merged = HashMap::new();
    for (k, v) in machine.iter().chain(user.iter()) {
        merged.insert(k.to_uppercase(), v.clone());
    }
    let path = merge_path(get_ignore_case(machine, "PATH"), get_ignore_case(user, "PATH"));
    if !path.is_empty() {
        merged.insert("PATH".into(), path);
    }
    merged
}

fn is_path(key: &str) -> bool {
    key.eq_ignore_ascii_case("PATH")
}

fn is_protected_override(target: &EnvMap, key: &str) -> bool {
    key.len() >= 3 && key[..3].eq_ignore_ascii_case("SD_") && get_ignore_case(target, key).is_some()
}

pub fn get_ignore_case<'a>(map: &'a EnvMap, key: &str) -> Option<&'a str> {
    map.get(key)
        .or_else(|| map.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v))
        .map(String::as_str)
}

fn set_ignore_case(map: &mut EnvMap, key: &str, value: String) {
    let existing = map.keys().find(|k| k.eq_ignore_ascii_case(key)).cloned();
    map.insert(existing.unwrap_or_else(|| key.to_string()), value);
}

/// Removes every key matching one of `names`, case-insensitively.
pub fn remove_ignore_case(map: &mut EnvMap, names: &[String]) {
    map.retain(|k, _| !names.iter().any(|n| n.eq_ignore_ascii_case(k)));
}

#[derive(Clone, Copy)]
pub enum Scope {
    Machine,
    User,
}

/// One registry scope's environment, `REG_EXPAND_SZ` values expanded as .NET reads them.
pub fn read_scope(scope: Scope) -> EnvMap {
    #[cfg(windows)]
    {
        registry::read(scope)
    }
    #[cfg(not(windows))]
    {
        let _ = scope;
        EnvMap::new()
    }
}

/// One variable from the registry scope (`None` when unset).
pub fn read_scope_var(scope: Scope, name: &str) -> Option<String> {
    let map = read_scope(scope);
    get_ignore_case(&map, name).map(str::to_string)
}

#[cfg(windows)]
mod registry {
    use super::{EnvMap, Scope};
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, RRF_RT_REG_SZ, RegCloseKey, RegEnumValueW,
        RegGetValueW, RegOpenKeyExW, RegQueryInfoKeyW,
    };
    use windows::core::{HSTRING, PCWSTR, PWSTR};

    pub fn read(scope: Scope) -> EnvMap {
        let (root, sub) = match scope {
            Scope::Machine => (HKEY_LOCAL_MACHINE, r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment"),
            Scope::User => (HKEY_CURRENT_USER, "Environment"),
        };
        let mut map = EnvMap::new();
        let mut key = HKEY::default();
        if unsafe { RegOpenKeyExW(root, &HSTRING::from(sub), None, KEY_READ, &mut key) }.0 != 0 {
            return map;
        }
        let mut max_name = 0u32;
        let _ = unsafe {
            RegQueryInfoKeyW(key, None, None, None, None, None, None, None, Some(&mut max_name), None, None, None)
        };
        let mut index = 0u32;
        loop {
            let mut name = vec![0u16; max_name as usize + 2];
            let mut len = name.len() as u32;
            let r = unsafe { RegEnumValueW(key, index, Some(PWSTR(name.as_mut_ptr())), &mut len, None, None, None, None) };
            if r.0 != 0 {
                break;
            }
            index += 1;
            let name_w: Vec<u16> = name[..len as usize].iter().copied().chain(std::iter::once(0)).collect();
            if let Some(value) = get_string(key, &name_w) {
                map.insert(String::from_utf16_lossy(&name[..len as usize]), value);
            }
        }
        let _ = unsafe { RegCloseKey(key) };
        map
    }

    fn get_string(key: HKEY, name: &[u16]) -> Option<String> {
        for _ in 0..3 {
            let mut bytes = 0u32;
            let r = unsafe {
                RegGetValueW(key, PCWSTR::null(), PCWSTR(name.as_ptr()), RRF_RT_REG_SZ, None, None, Some(&mut bytes))
            };
            if r.0 != 0 {
                return None;
            }
            let mut buf = vec![0u16; bytes as usize / 2 + 2];
            let mut size = (buf.len() * 2) as u32;
            let r = unsafe {
                RegGetValueW(
                    key,
                    PCWSTR::null(),
                    PCWSTR(name.as_ptr()),
                    RRF_RT_REG_SZ,
                    None,
                    Some(buf.as_mut_ptr().cast()),
                    Some(&mut size),
                )
            };
            if r.0 == 234 {
                continue;
            }
            if r.0 != 0 {
                return None;
            }
            let chars = (size as usize / 2).min(buf.len());
            let end = buf[..chars].iter().position(|c| *c == 0).unwrap_or(chars);
            return Some(String::from_utf16_lossy(&buf[..end]));
        }
        None
    }
}

/// One variable from a live host process's environment block, cached by `(pid, start, name)`:
/// the value when present, `""` when the block was read and the variable is absent, `None` when
/// the process could not be inspected. Only for hosts started before `RoutingEnv` was recorded.
pub fn read_host_process_env_var(pid: u32, start_ticks: i64, name: &str) -> Option<String> {
    if pid == 0 || name.is_empty() {
        return None;
    }
    let key = (pid, start_ticks, name.to_uppercase());
    if let Some(hit) = LEGACY_ENV_CACHE.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return hit.clone();
    }
    let value = read_process_env_var(pid, name);
    LEGACY_ENV_CACHE.lock().unwrap_or_else(|e| e.into_inner()).insert(key, value.clone());
    value
}

#[cfg(all(windows, target_pointer_width = "64"))]
fn read_process_env_var(pid: u32, name: &str) -> Option<String> {
    use std::ffi::c_void;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ};

    #[repr(C)]
    #[derive(Default)]
    struct ProcessBasicInformation {
        reserved1: usize,
        peb_base_address: usize,
        reserved2: [usize; 2],
        unique_process_id: usize,
        reserved3: usize,
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQueryInformationProcess(
            process: HANDLE,
            class: u32,
            info: *mut c_void,
            length: u32,
            returned: *mut u32,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn ReadProcessMemory(
            process: HANDLE,
            base: *const c_void,
            buffer: *mut c_void,
            size: usize,
            read: *mut usize,
        ) -> i32;
    }

    let handle = unsafe { OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, false, pid) }.ok()?;
    struct Guard(HANDLE);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
    let guard = Guard(handle);

    let read = |addr: usize, buf: &mut [u8]| -> Option<usize> {
        let mut got = 0usize;
        let ok = unsafe { ReadProcessMemory(guard.0, addr as *const c_void, buf.as_mut_ptr().cast(), buf.len(), &mut got) };
        (ok != 0).then_some(got)
    };
    let u64_at = |buf: &[u8], at: usize| u64::from_le_bytes(buf[at..at + 8].try_into().unwrap_or([0; 8])) as usize;

    let mut pbi = ProcessBasicInformation::default();
    let status = unsafe {
        NtQueryInformationProcess(
            guard.0,
            0,
            (&mut pbi as *mut ProcessBasicInformation).cast(),
            std::mem::size_of::<ProcessBasicInformation>() as u32,
            std::ptr::null_mut(),
        )
    };
    if status != 0 || pbi.peb_base_address == 0 {
        return None;
    }

    let mut peb = [0u8; 0x30];
    if read(pbi.peb_base_address, &mut peb)? < 0x28 {
        return None;
    }
    let params = u64_at(&peb, 0x20);
    if params == 0 {
        return None;
    }

    let mut prm = vec![0u8; 0x400];
    let got = read(params, &mut prm)?;
    if got < 0x88 {
        return None;
    }
    let env_addr = u64_at(&prm, 0x80);
    if env_addr == 0 {
        return None;
    }
    let mut env_size = if got >= 0x3F8 { u64_at(&prm, 0x3F0) } else { 0 };
    if env_size == 0 || env_size > 256 * 1024 {
        env_size = 64 * 1024;
    }

    let mut buf = vec![0u8; env_size];
    let got = read(env_addr, &mut buf)?;
    if got < 4 {
        return None;
    }
    let units: Vec<u16> = buf[..got - got % 2].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    let block = String::from_utf16_lossy(&units);
    let mut rest = block.as_str();
    while let Some(end) = rest.find('\0') {
        if end == 0 {
            break;
        }
        let entry = &rest[..end];
        rest = &rest[end + 1..];
        let Some(eq) = entry.find('=') else { continue };
        if eq == 0 {
            continue;
        }
        if entry[..eq].eq_ignore_ascii_case(name) {
            return Some(entry[eq + 1..].to_string());
        }
    }
    Some(String::new())
}

#[cfg(not(all(windows, target_pointer_width = "64")))]
fn read_process_env_var(_pid: u32, _name: &str) -> Option<String> {
    None
}

/// Whether the host started with a routing variable other than the registry's current value
/// (`SessionRow.IsEnvBehind`). Profile/wrapper sessions own their endpoint and are excluded; a
/// legacy host (no `RoutingEnv`) is inspected once, and an unreadable one is never called behind.
pub fn env_behind(
    host: &HostRecord,
    desired_reader: impl Fn(&str) -> Option<String>,
    legacy_reader: impl Fn(&HostRecord) -> Option<String>,
) -> bool {
    if !host.profile.is_empty() {
        return false;
    }
    let name = routing_var_for(&host.provider);
    if name.is_empty() {
        return false;
    }
    let desired = routing_env_for(&host.provider, desired_reader);
    let actual = match &host.routing_env {
        Some(a) => a.clone(),
        None => {
            if host.host_pid == 0 {
                return false;
            }
            let Some(raw) = legacy_reader(host) else { return false };
            let trimmed = raw.trim();
            if trimmed.is_empty() { String::new() } else { format!("{name}={trimmed}") }
        }
    };
    actual != desired
}

/// [`env_behind`] against the live registry and the host's own environment block.
pub fn host_env_behind(host: &HostRecord) -> bool {
    env_behind(host, read_current, |h| {
        read_host_process_env_var(h.host_pid, h.host_start_ticks, routing_var_for(&h.provider))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(rows: &[(&str, &str)]) -> EnvMap {
        rows.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn apply_adds_registry_vars_lets_user_override_machine_and_merges_path() {
        let mut target = map(&[
            ("USERNAME", "Jeremy"),
            ("PATH", r"C:\stale"),
            ("SD_DATA_DIR", r"C:\custom-test-dir"),
            ("SHARED", "old"),
        ]);
        let machine = map(&[
            ("PATH", r"C:\Windows\System32;C:\Program Files\Git\cmd;"),
            ("SHARED", "from-machine"),
            ("MACHINE_ONLY", "m1"),
            ("SD_DATA_DIR", r"C:\should-not-overwrite"),
        ]);
        let user = map(&[
            ("PATH", r"C:\Users\Jeremy\.local\bin;;C:\Tools\bin"),
            ("SHARED", "from-user"),
            ("CLOUD_CODE_URL", "http://127.0.0.1:8330"),
        ]);

        apply(&mut target, &machine, &user, &[]);

        assert_eq!(target["USERNAME"], "Jeremy");
        assert_eq!(target["SD_DATA_DIR"], r"C:\custom-test-dir");
        assert_eq!(target["SHARED"], "from-user");
        assert_eq!(target["MACHINE_ONLY"], "m1");
        assert_eq!(target["CLOUD_CODE_URL"], "http://127.0.0.1:8330");
        assert_eq!(
            target["PATH"],
            r"C:\Windows\System32;C:\Program Files\Git\cmd;C:\Users\Jeremy\.local\bin;C:\Tools\bin"
        );
    }

    #[test]
    fn apply_keeps_the_targets_own_spelling_of_a_key() {
        let mut target = map(&[("Path", r"C:\old"), ("Shared", "x")]);
        apply(&mut target, &map(&[("PATH", r"C:\m")]), &map(&[("SHARED", "y")]), &[]);
        assert_eq!(target.get("Path").map(String::as_str), Some(r"C:\m"));
        assert_eq!(target.get("Shared").map(String::as_str), Some("y"));
        assert!(!target.contains_key("PATH") && !target.contains_key("SHARED"));
    }

    #[test]
    fn apply_removes_routing_and_previously_known_registry_vars_when_deleted_from_registry() {
        let mut target = map(&[
            ("USERNAME", "Jeremy"),
            ("PATH", r"C:\existing"),
            ("CLOUD_CODE_URL", "http://127.0.0.1:8330"),
            ("ANTHROPIC_BASE_URL", "http://127.0.0.1:8317"),
            ("CUSTOM_USER_VAR", "was-set"),
        ]);
        let machine = EnvMap::new();
        let user = map(&[("ANTHROPIC_BASE_URL", "http://127.0.0.1:8317")]);

        apply(&mut target, &machine, &user, &["CUSTOM_USER_VAR".to_string()]);

        assert!(!target.contains_key("CLOUD_CODE_URL"));
        assert!(!target.contains_key("CUSTOM_USER_VAR"));
        assert_eq!(target["ANTHROPIC_BASE_URL"], "http://127.0.0.1:8317");
        assert_eq!(target["USERNAME"], "Jeremy");
        assert_eq!(target["PATH"], r"C:\existing");
    }

    #[test]
    fn routing_env_for_tracks_only_each_providers_own_endpoint_variable() {
        let cases = [
            ("Agy", "CLOUD_CODE_URL", "http://127.0.0.1:8330", "CLOUD_CODE_URL=http://127.0.0.1:8330"),
            ("Agy", "CLOUD_CODE_URL", "  ", ""),
            ("Claude", "ANTHROPIC_BASE_URL", "http://127.0.0.1:8317", "ANTHROPIC_BASE_URL=http://127.0.0.1:8317"),
            ("Codex", "OPENAI_BASE_URL", "http://127.0.0.1:9000", "OPENAI_BASE_URL=http://127.0.0.1:9000"),
            ("OpenCode", "CLOUD_CODE_URL", "http://127.0.0.1:8330", ""),
            ("Shell", "CLOUD_CODE_URL", "http://127.0.0.1:8330", ""),
        ];
        for (provider, var, val, expected) in cases {
            let actual = routing_env_for(provider, |n| (n == var).then(|| val.to_string()));
            assert_eq!(actual, expected, "{provider}");
        }
    }

    #[cfg(all(windows, target_pointer_width = "64"))]
    #[test]
    fn read_host_process_env_var_reads_present_and_absent_vars_from_live_process_peb() {
        let _seams = crate::native::seams();
        const PRESENT: &str = "SD_TEST_PEB_PRESENT_VAR";
        const ABSENT: &str = "SD_TEST_PEB_ABSENT_VAR_9F3A";
        // SAFETY: tests that touch the process environment hold the seams lock.
        unsafe { std::env::set_var(PRESENT, "http://127.0.0.1:8330") };
        let me = std::process::id();
        let ticks = sd_host::liveness::current_process_start_ticks();

        assert_eq!(read_host_process_env_var(me, ticks, PRESENT).as_deref(), Some("http://127.0.0.1:8330"));
        assert_eq!(read_host_process_env_var(me, ticks, ABSENT).as_deref(), Some(""));
        assert_eq!(read_host_process_env_var(0, 0, PRESENT), None);
        // SAFETY: as above.
        unsafe { std::env::remove_var(PRESENT) };
    }

    #[test]
    fn env_behind_detects_drift_for_recorded_and_legacy_hosts_without_touching_profiles() {
        let reg = |n: &str| match n {
            "CLOUD_CODE_URL" => Some("http://127.0.0.1:8330".to_string()),
            "ANTHROPIC_BASE_URL" => Some("http://127.0.0.1:8317".to_string()),
            _ => None,
        };
        let never = |_: &HostRecord| -> Option<String> { panic!("a recorded host is not inspected") };
        let host = |id: &str, provider: &str, pid: u32, routing: Option<&str>| HostRecord {
            id: id.into(),
            provider: provider.into(),
            host_pid: pid,
            routing_env: routing.map(str::to_string),
            ..Default::default()
        };

        let agy_stale = host("h1", "Agy", 0, Some(""));
        let agy_ok = host("h2", "Agy", 0, Some("CLOUD_CODE_URL=http://127.0.0.1:8330"));
        assert!(env_behind(&agy_stale, reg, never));
        assert!(!env_behind(&agy_ok, reg, never));
        assert!(env_behind(&agy_ok, |_| None, never));

        let legacy_agy_missing = host("h3", "Agy", 42, None);
        assert!(env_behind(&legacy_agy_missing, reg, |_| Some(String::new())));
        let legacy_claude_ok = host("h4", "Claude", 43, None);
        assert!(!env_behind(&legacy_claude_ok, reg, |_| Some("http://127.0.0.1:8317".into())));

        assert!(!env_behind(&legacy_agy_missing, reg, |_| None));
        assert!(!env_behind(&host("h5", "Agy", 0, None), reg, |_| Some(String::new())));

        let heretic = HostRecord { profile: "heretic".into(), ..host("h6", "Claude", 0, Some("")) };
        assert!(!env_behind(&heretic, reg, never));
    }

    #[cfg(windows)]
    #[test]
    fn the_machine_path_comes_back_expanded() {
        let machine = read_scope(Scope::Machine);
        let path = get_ignore_case(&machine, "PATH").unwrap_or_default();
        assert!(!path.is_empty());
        assert!(!path.contains("%SystemRoot%"), "{path}");
        assert!(path.to_ascii_lowercase().contains(r"\system32"));
    }
}
