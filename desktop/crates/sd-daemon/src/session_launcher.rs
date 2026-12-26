//! Opens sessions in Windows Terminal, resumed or brand-new (`SessionLauncher.cs`).

use std::path::Path;
use std::process::Command;

use crate::fresh_env::{self, EnvMap, Scope};
use crate::native::{CREATE_NEW_CONSOLE, CREATE_NO_WINDOW};
use crate::types::{SavedSession, SessionProvider};

/// Where a launched session's terminal should land.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchTarget {
    /// Its own new Windows Terminal window.
    NewWindow,
    /// A new tab in the terminal window used last.
    LastWindow,
}

/// Variables that switch coloured output off in the CLIs we launch. A child inherits our
/// environment, so an agent harness that injected `NO_COLOR=1` into this process would otherwise
/// strip the colour out of every session it opens.
const COLOR_KILL_SWITCHES: [&str; 1] = ["NO_COLOR"];

/// A process launch, built without starting anything so its shape can be asserted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub env: EnvMap,
    pub creation_flags: u32,
}

impl LaunchSpec {
    pub fn command(&self) -> Command {
        let mut cmd = Command::new(&self.program);
        cmd.args(&self.args);
        if let Some(cwd) = &self.cwd {
            cmd.current_dir(cwd);
        }
        fresh_env::set_command_env(&mut cmd, &self.env);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(self.creation_flags);
        }
        cmd
    }
}

/// Reopen a saved session with its own CLI in a new window. `extra_flags` must already be the set
/// for that provider: the CLIs share no flag spelling.
pub fn resume(s: &SavedSession, extra_flags: &str) -> bool {
    let cwd = if s.cwd.trim().is_empty() { home() } else { s.cwd.clone() };
    start(&cwd, &resume_command(s, extra_flags), LaunchTarget::NewWindow)
}

/// The shell command that reopens a saved session.
pub fn resume_command(s: &SavedSession, extra_flags: &str) -> String {
    let mut cmd = match s.provider {
        SessionProvider::Codex => format!("codex resume {}", s.id),
        SessionProvider::Agy => format!("agy --conversation {}", s.id),
        SessionProvider::OpenCode => format!("opencode --session {}", s.id),
        SessionProvider::Aeh => format!("aeh run -s {}", s.id),
        SessionProvider::Claude => claude_resume_command(s),
    };
    if !extra_flags.trim().is_empty() {
        cmd.push(' ');
        cmd.push_str(extra_flags.trim());
    }
    cmd
}

fn claude_resume_command(s: &SavedSession) -> String {
    let mut cmd = format!("claude --resume {}", s.id);
    if !s.name.trim().is_empty() && !is_short_id(s) {
        cmd.push_str(&format!(" --name '{}'", s.name.replace('\'', "''")));
    }
    cmd
}

fn is_short_id(s: &SavedSession) -> bool {
    s.name.chars().count() == 8 && s.id.to_lowercase().starts_with(&s.name.to_lowercase())
}

/// Start a brand-new claude session (optionally named) in the user's home folder.
pub fn launch_new(name: Option<&str>, extra_flags: &str, target: LaunchTarget) -> bool {
    start(&home(), &new_command(name, extra_flags), target)
}

pub fn launch_new_codex(extra_flags: &str, target: LaunchTarget) -> bool {
    start(&home(), &new_codex_command(extra_flags), target)
}

pub fn new_command(name: Option<&str>, extra_flags: &str) -> String {
    let mut cmd = "claude".to_string();
    if let Some(n) = name.filter(|n| !n.trim().is_empty()) {
        cmd.push_str(&format!(" --name '{}'", n.replace('\'', "''")));
    }
    if !extra_flags.trim().is_empty() {
        cmd.push(' ');
        cmd.push_str(extra_flags.trim());
    }
    cmd
}

/// `codex` has no `--name`: a Codex thread is named from inside the TUI after it starts.
pub fn new_codex_command(extra_flags: &str) -> String {
    let mut cmd = "codex".to_string();
    if !extra_flags.trim().is_empty() {
        cmd.push(' ');
        cmd.push_str(extra_flags.trim());
    }
    cmd
}

fn home() -> String {
    crate::paths::user_home().to_string_lossy().into_owned()
}

/// Set on this process but persisted for neither the user nor the machine: whatever launched us
/// injected it, and it is not a preference anyone chose.
pub fn was_injected_into_this_process(process: Option<&str>, user: Option<&str>, machine: Option<&str>) -> bool {
    process.is_some_and(|v| !v.is_empty()) && user.is_none_or(str::is_empty) && machine.is_none_or(str::is_empty)
}

/// Which colour kill-switches our own process picked up from whatever launched it.
pub fn injected_color_kill_switches_for_child() -> Vec<String> {
    COLOR_KILL_SWITCHES
        .iter()
        .filter(|name| {
            let process = std::env::var(name).ok();
            if process.as_deref().is_none_or(str::is_empty) {
                return false;
            }
            let user = fresh_env::read_scope_var(Scope::User, name);
            let machine = fresh_env::read_scope_var(Scope::Machine, name);
            was_injected_into_this_process(process.as_deref(), user.as_deref(), machine.as_deref())
        })
        .map(|s| s.to_string())
        .collect()
}

/// Remove variables from the child's copy of the environment.
pub fn strip_from_child(env: &mut EnvMap, names: &[String]) {
    fresh_env::remove_ignore_case(env, names);
}

/// A shell by absolute path rather than the inherited PATH: PowerShell 7, then Windows' built-in
/// PowerShell, and the bare name only as a last resort.
pub fn resolve_powershell_with(exists: &dyn Fn(&str) -> bool, program_files: &str, system_directory: &str) -> String {
    let pwsh = Path::new(program_files).join("PowerShell").join("7").join("pwsh.exe").to_string_lossy().into_owned();
    if exists(&pwsh) {
        return pwsh;
    }
    let windows_powershell = Path::new(system_directory)
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe")
        .to_string_lossy()
        .into_owned();
    if exists(&windows_powershell) { windows_powershell } else { "pwsh.exe".into() }
}

pub fn resolve_powershell() -> String {
    resolve_powershell_with(&|p| Path::new(p).is_file(), &program_files(), &system_directory())
}

fn program_files() -> String {
    std::env::var("ProgramFiles").unwrap_or_else(|_| r"C:\Program Files".into())
}

/// `Environment.SystemDirectory`.
pub fn system_directory() -> String {
    #[cfg(windows)]
    {
        use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
        let mut buf = [0u16; 512];
        let n = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
        if n > 0 && n < buf.len() {
            return String::from_utf16_lossy(&buf[..n]);
        }
    }
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    Path::new(&root).join("System32").to_string_lossy().into_owned()
}

/// `wt -w <window> new-tab -d <cwd> <pwsh> -NoExit -Command <cmd>`: `-w -1` forces a new window,
/// `-w 0` its most recently used one. The pwsh wrapper keeps the tab open after the CLI exits.
pub fn build_terminal_start(
    cwd: &str,
    cmd: &str,
    target: LaunchTarget,
    strip: Option<&[String]>,
    shell_executable: Option<&str>,
) -> LaunchSpec {
    let window = if target == LaunchTarget::NewWindow { "-1" } else { "0" };
    let shell = shell_executable.map(str::to_string).unwrap_or_else(resolve_powershell);
    let args = ["-w", window, "new-tab", "-d", cwd, &shell, "-NoExit", "-Command", cmd]
        .iter()
        .map(|s| s.to_string())
        .collect();
    LaunchSpec { program: "wt.exe".into(), args, cwd: None, env: child_env(strip), creation_flags: CREATE_NO_WINDOW }
}

/// Fallback for machines without Windows Terminal: a bare pwsh window, which is the terminal the
/// person asked for and so is given a console of its own.
pub fn build_fallback_start(cwd: &str, cmd: &str, strip: Option<&[String]>, shell_executable: Option<&str>) -> LaunchSpec {
    let shell = shell_executable.map(str::to_string).unwrap_or_else(resolve_powershell);
    LaunchSpec {
        program: shell,
        args: vec!["-NoExit".into(), "-Command".into(), cmd.into()],
        cwd: Some(cwd.into()),
        env: child_env(strip),
        creation_flags: CREATE_NEW_CONSOLE,
    }
}

fn child_env(strip: Option<&[String]>) -> EnvMap {
    let mut env = fresh_env::fresh_child_env();
    match strip {
        Some(names) => strip_from_child(&mut env, names),
        None => strip_from_child(&mut env, &injected_color_kill_switches_for_child()),
    }
    env
}

fn start(cwd: &str, cmd: &str, target: LaunchTarget) -> bool {
    if build_terminal_start(cwd, cmd, target, None, None).command().spawn().is_ok() {
        return true;
    }
    build_fallback_start(cwd, cmd, None, None).command().spawn().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NO_COLOR: &str = "NO_COLOR";

    fn strip() -> Vec<String> {
        vec![NO_COLOR.to_string()]
    }

    fn build(target: LaunchTarget) -> LaunchSpec {
        build_terminal_start(r"C:\x", "claude", target, Some(&strip()), Some(r"C:\PowerShell\pwsh.exe"))
    }

    fn with_no_color<T>(f: impl FnOnce() -> T) -> T {
        let _seams = crate::native::seams();
        let prior = std::env::var(NO_COLOR).ok();
        // SAFETY: tests that touch the process environment hold the seams lock.
        unsafe { std::env::set_var(NO_COLOR, "1") };
        let out = f();
        match prior {
            // SAFETY: as above.
            Some(v) => unsafe { std::env::set_var(NO_COLOR, v) },
            // SAFETY: as above.
            None => unsafe { std::env::remove_var(NO_COLOR) },
        }
        out
    }

    #[test]
    fn a_launched_terminal_does_not_inherit_no_color() {
        let spec = with_no_color(|| build(LaunchTarget::NewWindow));
        assert!(fresh_env::get_ignore_case(&spec.env, NO_COLOR).is_none());
    }

    #[test]
    fn the_fallback_terminal_scrubs_the_environment_too_and_gets_a_console() {
        let spec = with_no_color(|| build_fallback_start(r"C:\x", "claude", Some(&strip()), None));
        assert!(fresh_env::get_ignore_case(&spec.env, NO_COLOR).is_none());
        assert_eq!(spec.creation_flags, CREATE_NEW_CONSOLE);
        assert_eq!(spec.cwd.as_deref(), Some(r"C:\x"));
    }

    #[test]
    fn scrubbing_leaves_the_rest_of_the_environment_alone() {
        let spec = build(LaunchTarget::NewWindow);
        assert!(spec.env.len() > 5);
        assert!(fresh_env::get_ignore_case(&spec.env, "PATH").is_some());
        assert_eq!(spec.creation_flags, CREATE_NO_WINDOW);
    }

    #[test]
    fn only_an_injected_variable_is_dropped() {
        assert!(was_injected_into_this_process(Some("1"), None, None));
        assert!(!was_injected_into_this_process(Some("1"), Some("1"), None));
        assert!(!was_injected_into_this_process(Some("1"), None, Some("1")));
        assert!(!was_injected_into_this_process(None, None, None));
        assert!(!was_injected_into_this_process(Some(""), None, None));
    }

    #[test]
    fn a_new_window_is_requested_with_w_minus_one() {
        assert_eq!(
            build(LaunchTarget::NewWindow).args,
            ["-w", "-1", "new-tab", "-d", r"C:\x", r"C:\PowerShell\pwsh.exe", "-NoExit", "-Command", "claude"]
        );
    }

    #[test]
    fn a_new_tab_targets_the_last_used_window_with_w_zero() {
        let args = build(LaunchTarget::LastWindow).args;
        assert_eq!(args[1], "0");
        assert_eq!(args[2], "new-tab");
    }

    #[test]
    fn the_command_is_passed_as_one_argument_so_the_shell_cannot_resplit_it() {
        let spec = build_terminal_start(r"C:\x", "claude --name 'a b'", LaunchTarget::NewWindow, Some(&[]), None);
        assert_eq!(spec.args.last().map(String::as_str), Some("claude --name 'a b'"));
    }

    #[test]
    fn powershell_7_is_preferred_without_using_path() {
        let expected = r"C:\Program Files\PowerShell\7\pwsh.exe";
        assert_eq!(resolve_powershell_with(&|p| p == expected, r"C:\Program Files", r"C:\Windows\System32"), expected);
    }

    #[test]
    fn built_in_windows_powershell_is_the_fallback() {
        let expected = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe";
        assert_eq!(resolve_powershell_with(&|p| p == expected, r"C:\Program Files", r"C:\Windows\System32"), expected);
        assert_eq!(resolve_powershell_with(&|_| false, r"C:\Program Files", r"C:\Windows\System32"), "pwsh.exe");
    }

    fn claude(name: &str) -> SavedSession {
        SavedSession {
            id: "ce7cc3e4-8133-48ce-ab17-6f49db935eb1".into(),
            cwd: r"C:\x".into(),
            name: name.into(),
            provider: SessionProvider::Claude,
            ..Default::default()
        }
    }

    fn codex(name: &str) -> SavedSession {
        SavedSession {
            id: "019fcf26-6918-7ff3-8bc4-b7e817722df5".into(),
            cwd: r"C:\x".into(),
            name: name.into(),
            provider: SessionProvider::Codex,
            ..Default::default()
        }
    }

    #[test]
    fn claude_resumes_by_id_and_carries_its_name_across() {
        assert_eq!(
            resume_command(&claude("pr quality pipeline"), ""),
            "claude --resume ce7cc3e4-8133-48ce-ab17-6f49db935eb1 --name 'pr quality pipeline'"
        );
    }

    #[test]
    fn codex_resumes_by_id_alone_with_no_name_flag() {
        let cmd = resume_command(&codex("sweep"), "");
        assert_eq!(cmd, "codex resume 019fcf26-6918-7ff3-8bc4-b7e817722df5");
        assert!(!cmd.contains("--name") && !cmd.contains("--resume"));
    }

    #[test]
    fn each_cli_gets_its_own_flags_appended() {
        assert!(resume_command(&claude("x y"), "--dangerously-skip-permissions").ends_with("--dangerously-skip-permissions"));
        assert!(
            resume_command(&codex("sweep"), "  --dangerously-bypass-approvals-and-sandbox  ")
                .ends_with("--dangerously-bypass-approvals-and-sandbox")
        );
    }

    #[test]
    fn a_short_id_placeholder_name_is_not_passed_back_as_a_name() {
        assert!(!resume_command(&claude("ce7cc3e4"), "").contains("--name"));
    }

    #[test]
    fn a_quote_in_a_session_name_is_escaped_for_pwsh() {
        assert!(resume_command(&claude("jeremy's run"), "").contains("--name 'jeremy''s run'"));
    }

    #[test]
    fn agy_and_opencode_resume_by_their_own_flags() {
        let mut s = codex("x");
        s.provider = SessionProvider::Agy;
        assert_eq!(resume_command(&s, ""), format!("agy --conversation {}", s.id));
        s.provider = SessionProvider::OpenCode;
        assert_eq!(resume_command(&s, ""), format!("opencode --session {}", s.id));
    }

    #[test]
    fn a_registry_entry_written_before_codex_support_reads_back_as_claude() {
        let legacy = r#"[{"Id":"ce7cc3e4-8133-48ce-ab17-6f49db935eb1","Cwd":"C:\\x","Name":"old","Model":"claude-opus-4-8","LastSeen":1785898168671}]"#;
        let list: Vec<SavedSession> = serde_json::from_str(legacy).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].provider, SessionProvider::Claude);
        assert!(resume_command(&list[0], "").starts_with("claude --resume"));
    }

    #[test]
    fn a_new_claude_session_can_be_named_at_launch() {
        assert_eq!(new_command(None, ""), "claude");
        assert_eq!(new_command(Some("sweep"), ""), "claude --name 'sweep'");
        assert_eq!(new_command(Some("sweep"), "--dangerously-skip-permissions"), "claude --name 'sweep' --dangerously-skip-permissions");
    }

    #[test]
    fn a_new_codex_session_takes_flags_but_no_name() {
        assert_eq!(new_codex_command(""), "codex");
        assert_eq!(
            new_codex_command("  --dangerously-bypass-approvals-and-sandbox  "),
            "codex --dangerously-bypass-approvals-and-sandbox"
        );
        assert!(!new_codex_command("--some-flag").contains("--name"));
    }

    #[test]
    fn a_fresh_install_launches_codex_with_the_bypass_flag_and_resumes_with_it() {
        let s = sd_protocol::Settings::default();
        assert_eq!(new_codex_command(&s.codex_flags), "codex --dangerously-bypass-approvals-and-sandbox");
        let saved = SavedSession { id: "019f".into(), provider: SessionProvider::Codex, ..Default::default() };
        assert_eq!(resume_command(&saved, &s.codex_flags), "codex resume 019f --dangerously-bypass-approvals-and-sandbox");
    }
}
