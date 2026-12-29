//! Spawns and rediscovers pty/chat hosts (`HostManager.cs`). Each host is `SessionDeck.exe --host`
//! with a [`HostSpec`] on stdin; it writes `hosts/<id>.json` and stays up until its child exits,
//! whether or not the daemon is running. Records written by `.NET` hosts are read the same way.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, LazyLock, RwLock};
use std::time::{Duration, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use regex::Regex;
use sd_host::agy_disk::{AgyDisk, AgyStep};
use sd_host::chat_frames::{CHAT_KIND, SESSION_PLACEHOLDER, is_session_id};
use sd_host::chat_stream::PROTOCOL_FLAGS;
use sd_host::chat_transcript;
use sd_host::hooks;
use sd_host::{HostRecord, HostSpec, liveness};
use sd_protocol::HibernatedTranscript;

use crate::claude_profiles::{self, ClaudeWrapper, WRAPPER_FLAGS};
use crate::fresh_env::{self, EnvMap};
use crate::native::{self, CREATE_NO_WINDOW, ProcessTable};
use crate::session_launcher;
use crate::types::{ChatRestore, SessionProvider};

pub const DEFAULT_CHAT_MODEL: &str = "default";
pub const AGY_DEFAULT_FLAGS: &str = "--dangerously-skip-permissions";
pub const AGY_DEFAULT_MODEL: &str = "gemini-4-neon";
pub const AGY_DEFAULT_EFFORT: &str = "xhigh";

pub fn hosts_dir() -> PathBuf {
    crate::paths::hosts_dir()
}

fn claude_hook_args() -> String {
    format!(" --settings \"{}\"", hooks::CLAUDE_SETTINGS_PLACEHOLDER)
}

fn codex_hook_args() -> String {
    format!(" {}", hooks::codex_args(hooks::COMMAND_PLACEHOLDER))
}

fn agy_hook_args() -> String {
    format!(" --add-dir \"{}\"", hooks::AGY_HOOKS_DIR_PLACEHOLDER)
}

fn push_flags(cmd: &mut String, extra_flags: &str) {
    if !extra_flags.trim().is_empty() {
        cmd.push(' ');
        cmd.push_str(extra_flags.trim());
    }
}

fn quoted_name(name: &str) -> String {
    format!(" --name \"{}\"", name.replace('"', "\\\""))
}

fn claude_exe(launcher: &str) -> String {
    if launcher.trim().is_empty() { "claude".into() } else { launcher.trim().into() }
}

/// The claude launch for a brand-new session with a preassigned id, so the transcript is known
/// before the first byte is written.
pub fn new_claude_command(
    session_id: &str,
    name: Option<&str>,
    extra_flags: &str,
    model: &str,
    effort: &str,
    launcher: &str,
) -> String {
    let mut cmd = format!("{} --session-id {session_id}", claude_exe(launcher));
    if let Some(n) = name.filter(|n| !n.trim().is_empty()) {
        cmd.push_str(&quoted_name(n));
    }
    if !model.trim().is_empty() {
        cmd.push_str(&format!(" --model \"{}\"", model.trim()));
    }
    if !effort.trim().is_empty() {
        cmd.push_str(&format!(" --effort {}", effort.trim()));
    }
    push_flags(&mut cmd, extra_flags);
    cmd + &claude_hook_args()
}

/// A session run through a wrapper script, new or resumed, in a terminal or as a chat. A chat's
/// child must be a process, so the script runs through `cmd`; either way `cmd` re-reads the line,
/// so a name goes on it only when [`cmd_safe`], and the id must be one. No model is passed.
pub fn wrapper_command(
    wrapper: &ClaudeWrapper,
    session_id: &str,
    resume: bool,
    chat: bool,
    name: Option<&str>,
) -> Result<String, String> {
    if session_id != SESSION_PLACEHOLDER && !is_session_id(session_id) {
        return Err("not a session id".into());
    }
    let mut session = if resume { format!("--resume {session_id}") } else { format!("--session-id {session_id}") };
    if !resume && let Some(n) = name.map(str::trim).filter(|n| cmd_safe(n)) {
        session.push_str(&format!(" --name \"{n}\""));
    }
    if !chat {
        return Ok(format!("{} {session} {WRAPPER_FLAGS}{}", wrapper.shell_command(), claude_hook_args()));
    }
    let cmd = Path::new(&session_launcher::system_directory()).join("cmd.exe").to_string_lossy().into_owned();
    Ok(format!("\"{cmd}\" /d /s /c \"\"{}\" {PROTOCOL_FLAGS} {session} {WRAPPER_FLAGS}\"", wrapper.script_path))
}

/// Text `cmd` reads as written inside double quotes: letters, digits, spaces and a few marks.
pub fn cmd_safe(text: &str) -> bool {
    !text.is_empty()
        && text.chars().all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.' | ',' | ':' | '#' | '+' | '@'))
}

pub fn resume_claude_command(session_id: &str, extra_flags: &str, launcher: &str) -> String {
    let mut cmd = format!("{} --resume {session_id}", claude_exe(launcher));
    push_flags(&mut cmd, extra_flags);
    cmd + &claude_hook_args()
}

/// The name a chat started fresh under its own id is told: one renamed before anything was said
/// has no transcript to keep it in. A terminal's title is its CLI's, not a name.
pub fn name_carried(host: &HostRecord) -> Option<String> {
    let title = host.title.trim();
    (host.is_chat() && !title.is_empty()).then(|| title.to_string())
}

static NAMES_MODEL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(^|\s)--model(\s|=|$)").expect("model regex"));

/// Whether flags name a model themselves: then that is the choice, and none is added.
pub fn names_model(flags: &str) -> bool {
    NAMES_MODEL.is_match(flags)
}

pub fn new_claude_chat_command(
    session_id: &str,
    name: Option<&str>,
    extra_flags: &str,
    model: &str,
    effort: &str,
) -> Result<String, String> {
    let mut cmd = format!("{} {PROTOCOL_FLAGS} --session-id {session_id}", claude_binary_for_chat()?);
    if let Some(n) = name.filter(|n| !n.trim().is_empty()) {
        cmd.push_str(&quoted_name(n));
    }
    let model = if model.trim().is_empty() && !names_model(extra_flags) { DEFAULT_CHAT_MODEL } else { model };
    if !model.trim().is_empty() {
        cmd.push_str(&format!(" --model \"{}\"", model.trim()));
    }
    if !effort.trim().is_empty() {
        cmd.push_str(&format!(" --effort {}", effort.trim()));
    }
    push_flags(&mut cmd, extra_flags);
    Ok(cmd)
}

/// `model` goes last, because the CLI takes the last `--model` and the deck's flags may name one.
pub fn resume_claude_chat_command(session_id: &str, extra_flags: &str, model: &str) -> Result<String, String> {
    let mut cmd = format!("{} {PROTOCOL_FLAGS} --resume {session_id}", claude_binary_for_chat()?);
    push_flags(&mut cmd, extra_flags);
    if !model.trim().is_empty() {
        cmd.push_str(&format!(" --model \"{}\"", model.trim()));
    }
    Ok(cmd)
}

pub type Locator = Arc<dyn Fn() -> Option<String> + Send + Sync>;

pub struct LocatorSeam(RwLock<Option<Locator>>);

impl LocatorSeam {
    const fn new() -> Self {
        Self(RwLock::new(None))
    }

    /// Replaces where the executable is looked for; `None` restores the default search.
    pub fn set(&self, locator: Option<Locator>) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = locator;
    }

    fn find(&self, default: impl FnOnce() -> Option<String>) -> Option<String> {
        match self.0.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
            Some(l) => l(),
            None => default(),
        }
    }
}

pub static CLAUDE_EXE_LOCATOR: LocatorSeam = LocatorSeam::new();
pub static CODEX_EXE_LOCATOR: LocatorSeam = LocatorSeam::new();
pub static AGY_EXE_LOCATOR: LocatorSeam = LocatorSeam::new();
pub static OPENCODE_EXE_LOCATOR: LocatorSeam = LocatorSeam::new();
pub static AEH_EXE_LOCATOR: LocatorSeam = LocatorSeam::new();

fn env_path() -> String {
    std::env::var("PATH").unwrap_or_default()
}

fn file_exists(p: &str) -> bool {
    Path::new(p).is_file()
}

pub fn claude_exe_path() -> Option<String> {
    CLAUDE_EXE_LOCATOR.find(|| {
        find_claude_exe(&env_path(), &crate::paths::user_home().to_string_lossy(), &file_exists)
    })
}

pub fn codex_exe_path() -> Option<String> {
    CODEX_EXE_LOCATOR.find(|| {
        find_codex_exe(&env_path(), &crate::paths::local_app_data().to_string_lossy(), &file_exists)
    })
}

pub fn agy_exe_path() -> Option<String> {
    AGY_EXE_LOCATOR.find(|| {
        let own = crate::paths::local_app_data().join("agy").join("bin").to_string_lossy().into_owned();
        find_on_path("agy.exe", &env_path(), &file_exists, &[own])
    })
}

pub fn opencode_exe_path() -> Option<String> {
    OPENCODE_EXE_LOCATOR.find(|| find_opencode_exe(&env_path(), &file_exists))
}

pub fn aeh_exe_path() -> Option<String> {
    AEH_EXE_LOCATOR.find(|| {
        let own = crate::paths::user_home().join(".local").join("bin").to_string_lossy().into_owned();
        find_on_path("aeh.exe", &env_path(), &file_exists, &[own])
    })
}

/// A chat host starts the CLI with no shell to find it, so the binary is named in full; only a
/// real executable can be started on pipes, never an npm `claude.cmd` shim.
fn claude_binary_for_chat() -> Result<String, String> {
    claude_exe_path()
        .map(|exe| format!("\"{exe}\""))
        .ok_or_else(|| "chat sessions need claude.exe (the native install) on PATH".into())
}

/// A Codex chat: the app server on plain pipes.
pub fn codex_chat_command() -> Result<String, String> {
    codex_exe_path()
        .map(|exe| format!("\"{exe}\" app-server"))
        .ok_or_else(|| "Codex chat sessions need codex.exe on PATH".into())
}

/// How a new Codex chat treats commands and file changes: flags that skip approval mean full access.
pub fn codex_chat_mode(codex_flags: &str) -> &'static str {
    if codex_flags.contains("--dangerously-bypass-approvals-and-sandbox") || codex_flags.contains("--yolo") {
        sd_host::codex_chat::FULL
    } else {
        sd_host::codex_chat::ASK
    }
}

fn path_dirs(path: &str) -> impl Iterator<Item = String> + '_ {
    path.split(';').map(str::trim).filter(|d| !d.is_empty()).map(|d| d.trim_matches('"').to_string())
}

/// The first folder on the path (then any given after it) that holds `file`.
pub fn find_on_path(file: &str, path: &str, exists: &dyn Fn(&str) -> bool, also_in: &[String]) -> Option<String> {
    path_dirs(path)
        .chain(also_in.iter().cloned())
        .map(|dir| Path::new(&dir).join(file).to_string_lossy().into_owned())
        .find(|candidate| exists(candidate))
}

pub fn find_codex_exe(path: &str, local_app_data: &str, exists: &dyn Fn(&str) -> bool) -> Option<String> {
    let own = Path::new(local_app_data).join("Programs").join("OpenAI").join("Codex").join("bin");
    find_on_path("codex.exe", path, exists, &[own.to_string_lossy().into_owned()])
}

pub fn find_claude_exe(path: &str, home: &str, exists: &dyn Fn(&str) -> bool) -> Option<String> {
    let own = Path::new(home).join(".local").join("bin");
    find_on_path("claude.exe", path, exists, &[own.to_string_lossy().into_owned()])
}

/// OpenCode installs through npm: what is on the path is a `.cmd` shim, and the executable it runs
/// is found beside it.
pub fn find_opencode_exe(path: &str, exists: &dyn Fn(&str) -> bool) -> Option<String> {
    if let Some(exe) = find_on_path("opencode.exe", path, exists, &[]) {
        return Some(exe);
    }
    let shim = find_on_path("opencode.cmd", path, exists, &[])?;
    let native = Path::new(&shim)
        .parent()?
        .join("node_modules")
        .join("@opencode")
        .join("cli")
        .join("bin")
        .join("opencode.exe")
        .to_string_lossy()
        .into_owned();
    exists(&native).then_some(native)
}

pub fn new_codex_command(extra_flags: &str, model: &str, effort: &str) -> String {
    let mut cmd = "codex".to_string();
    if !model.trim().is_empty() {
        cmd.push_str(&format!(" -m \"{}\"", model.trim()));
    }
    if !effort.trim().is_empty() {
        cmd.push_str(&format!(" -c model_reasoning_effort=\"{}\"", effort.trim()));
    }
    push_flags(&mut cmd, extra_flags);
    cmd + &codex_hook_args()
}

pub fn resume_codex_command(thread_id: &str, extra_flags: &str) -> String {
    let mut cmd = format!("codex resume {thread_id}");
    push_flags(&mut cmd, extra_flags);
    cmd + &codex_hook_args()
}

pub fn agy_chat_defaults(model: &str, effort: &str) -> ChatRestore {
    ChatRestore {
        mode: String::new(),
        effort: if effort.trim().is_empty() { AGY_DEFAULT_EFFORT.into() } else { effort.trim().into() },
        model: if model.trim().is_empty() { AGY_DEFAULT_MODEL.into() } else { model.trim().into() },
    }
}

/// An Antigravity chat: its Agent Client Protocol server on plain pipes.
pub fn agy_chat_command(extra_flags: &str) -> Result<String, String> {
    let exe = agy_exe_path().ok_or("AGY chat sessions need agy.exe on PATH")?;
    let mut cmd = format!("\"{exe}\" acp");
    push_flags(&mut cmd, extra_flags);
    Ok(cmd)
}

/// An OpenCode chat: its Agent Client Protocol server on plain pipes.
pub fn opencode_chat_command() -> Result<String, String> {
    opencode_exe_path()
        .map(|exe| format!("\"{exe}\" acp"))
        .ok_or_else(|| "OpenCode chat sessions need opencode on PATH".into())
}

/// An AEH (Agentic Elemental Harness) chat: its Agent Client Protocol server on plain pipes.
pub fn aeh_chat_command() -> Result<String, String> {
    aeh_exe_path()
        .map(|exe| format!("\"{exe}\" acp"))
        .ok_or_else(|| "AEH chat sessions need aeh.exe on PATH".into())
}

/// The command that runs a chat whose agent the host translates for.
pub fn translated_chat_command(provider: SessionProvider) -> Result<String, String> {
    match provider {
        SessionProvider::Codex => codex_chat_command(),
        SessionProvider::Agy => agy_chat_command(AGY_DEFAULT_FLAGS),
        SessionProvider::OpenCode => opencode_chat_command(),
        SessionProvider::Aeh => aeh_chat_command(),
        SessionProvider::Claude => Err(format!("{provider} has no translated chat")),
    }
}

pub fn new_agy_command(extra_flags: &str) -> String {
    let mut cmd = "agy".to_string();
    push_flags(&mut cmd, extra_flags);
    cmd + &agy_hook_args()
}

pub fn resume_agy_command(conversation_id: &str, extra_flags: &str) -> String {
    let mut cmd = format!("agy --conversation {conversation_id}");
    push_flags(&mut cmd, extra_flags);
    cmd + &agy_hook_args()
}

/// The host runs the CLI under pwsh so its own PATH resolution and profile apply; `-NoExit` keeps
/// the pane readable after the CLI exits.
pub fn wrap_in_shell(cmd: &str) -> String {
    let shell = session_launcher::resolve_powershell();
    if cmd.is_empty() {
        format!("\"{shell}\" -NoLogo")
    } else {
        format!("\"{shell}\" -NoLogo -NoExit -Command \"{}\"", cmd.replace('"', "\\\""))
    }
}

/// A pane with just a shell in it: nothing launched, no hooks, no session id.
pub fn spawn_shell(cwd: &str) -> Result<HostRecord, String> {
    spawn("", "Shell", "", cwd, Some("Terminal"), "", "", "", None)
}

#[allow(clippy::too_many_arguments)]
pub fn spawn(
    session_id: &str,
    provider: &str,
    command: &str,
    cwd: &str,
    title: Option<&str>,
    initial_prompt: &str,
    profile: &str,
    kind: &str,
    restore: Option<&ChatRestore>,
) -> Result<HostRecord, String> {
    let hosts = hosts_dir();
    std::fs::create_dir_all(&hosts).map_err(|e| format!("could not create {}: {e}", hosts.display()))?;
    let spec = build_spec(session_id, provider, command, cwd, title, initial_prompt, profile, kind, restore, &hosts)?;
    let exe = host_exe()?;

    let mut env = fresh_env::fresh_child_env();
    session_launcher::strip_from_child(&mut env, &session_launcher::injected_color_kill_switches_for_child());
    let markers = inherited_session_markers(env.keys().map(String::as_str));
    session_launcher::strip_from_child(&mut env, &markers);

    let mut cmd = Command::new(&exe);
    cmd.arg("--host").current_dir(&spec.cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    fresh_env::set_command_env(&mut cmd, &env);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().map_err(|e| format!("could not start host: {e}"))?;
    let json = serde_json::to_string(&spec).map_err(|e| e.to_string())?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(json.as_bytes()).map_err(|e| format!("could not hand the host its spec: {e}"))?;
    }
    let mut ready = String::new();
    if let Some(stdout) = child.stdout.take() {
        let _ = BufReader::new(stdout).read_line(&mut ready);
    }
    if ready.trim_end_matches(['\r', '\n']) != "ready" {
        let code = child.try_wait().ok().flatten().and_then(|s| s.code()).unwrap_or(-1);
        return Err(format!("host did not start (exit {code})"));
    }
    read_record(&hosts.join(format!("{}.json", spec.id))).ok_or_else(|| "host wrote no record".into())
}

#[allow(clippy::too_many_arguments)]
fn build_spec(
    session_id: &str,
    provider: &str,
    command: &str,
    cwd: &str,
    title: Option<&str>,
    initial_prompt: &str,
    profile: &str,
    kind: &str,
    restore: Option<&ChatRestore>,
    hosts: &Path,
) -> Result<HostSpec, String> {
    let id: String = uuid::Uuid::new_v4().simple().to_string().chars().take(12).collect();
    let chat = kind == CHAT_KIND;
    let codex_chat = chat && provider != "Claude";
    let wrapper = if claude_profiles::is_wrapper(profile) { Some(claude_profiles::require(profile)?) } else { None };
    let folder = if cwd.trim().is_empty() { crate::paths::user_home().to_string_lossy().into_owned() } else { cwd.to_string() };
    let projects = wrapper
        .as_ref()
        .map(ClaudeWrapper::projects_dir)
        .unwrap_or_else(|| Path::new(&claude_profiles::default_config_dir()).join("projects").to_string_lossy().into_owned());
    let chat_resume_command = if !chat || codex_chat {
        String::new()
    } else if let Some(w) = &wrapper {
        wrapper_command(w, SESSION_PLACEHOLDER, true, true, None)?
    } else {
        let settings = crate::settings_io::peek(&crate::paths::settings_path());
        resume_claude_chat_command(SESSION_PLACEHOLDER, &settings.resume_flags, "")?
    };
    Ok(HostSpec {
        id,
        session_id: session_id.into(),
        provider: provider.into(),
        command_line: if chat { command.into() } else { wrap_in_shell(command) },
        cwd: folder.clone(),
        hosts_dir: hosts.to_string_lossy().into_owned(),
        initial_prompt: initial_prompt.into(),
        title: title.unwrap_or_default().into(),
        profile: profile.into(),
        kind: kind.into(),
        history_path: if chat && !codex_chat {
            crate::session_scanner::transcript_path_for_in(session_id, &folder, Path::new(&projects))
        } else {
            String::new()
        },
        claude_sessions_dir: wrapper.as_ref().map(ClaudeWrapper::sessions_dir).unwrap_or_default(),
        chat_model_fixed: wrapper.is_some(),
        restore_mode: if chat { restore.map(|r| r.mode.clone()).unwrap_or_default() } else { String::new() },
        restore_effort: if chat { restore.map(|r| r.effort.clone()).unwrap_or_default() } else { String::new() },
        restore_model: if codex_chat { restore.map(|r| r.model.clone()).unwrap_or_default() } else { String::new() },
        chat_resume_command,
        ..Default::default()
    })
}

/// The binary a host runs from: never the daemon's own exe, which a long-lived host would pin
/// open and so block an update from swapping it. Each build is staged once under the data folder,
/// keyed by the exe's write time; stamped folders nothing runs from any more are removed.
pub fn host_exe() -> Result<String, String> {
    let src = std::env::current_exe().map_err(|e| format!("no current exe: {e}"))?;
    let root = crate::paths::data_dir().join("host-bin");
    let exe = stage_host_exe(&src, &root)?;
    if let Some(keep) = exe.parent() {
        prune_host_bins(&root, keep, &hosts_dir());
    }
    Ok(exe.to_string_lossy().into_owned())
}

/// Copies only `src_exe` (self-contained, no companion files) to `<root>/<write ticks>/<name>`.
pub fn stage_host_exe(src_exe: &Path, root: &Path) -> Result<PathBuf, String> {
    let modified = std::fs::metadata(src_exe).and_then(|m| m.modified()).map_err(|e| format!("cannot stat exe: {e}"))?;
    let stamp = dotnet_ticks(modified).to_string();
    let file = src_exe.file_name().ok_or("exe has no file name")?;
    let dst = root.join(&stamp);
    let exe = dst.join(file);
    if exe.is_file() {
        return Ok(exe);
    }
    let tmp = root.join(format!("{stamp}.tmp"));
    if tmp.exists() {
        let _ = std::fs::remove_dir_all(&tmp);
    }
    std::fs::create_dir_all(&tmp).map_err(|e| format!("cannot create {}: {e}", tmp.display()))?;
    std::fs::copy(src_exe, tmp.join(file)).map_err(|e| format!("host binary copy failed: {e}"))?;
    if dst.exists() && !holds_locked_exe(&dst) {
        let _ = std::fs::remove_dir_all(&dst);
    }
    if let Err(e) = std::fs::rename(&tmp, &dst) {
        if !exe.is_file() {
            return Err(format!("host binary copy failed: {}: {e}", exe.display()));
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }
    if !exe.is_file() {
        return Err(format!("host binary copy failed: {}", exe.display()));
    }
    Ok(exe)
}

fn dotnet_ticks(t: std::time::SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => liveness::UNIX_EPOCH_DOTNET_TICKS + (d.as_nanos() / 100) as i64,
        Err(e) => liveness::UNIX_EPOCH_DOTNET_TICKS - (e.duration().as_nanos() / 100) as i64,
    }
}

fn normalized(p: &Path) -> String {
    let full = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    full.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase()
}

/// Drops stamped copies nothing runs from any more. A copy a live host reports (Rust or `.NET`),
/// or one holding a locked exe, stays whole: a recursive delete around a locked `.NET` exe would
/// strip the runtime files its next hook forwarder needs.
pub fn prune_host_bins(root: &Path, keep: &Path, hosts: &Path) {
    let mut in_use = vec![normalized(keep)];
    for rec in discover_in(hosts, false) {
        if !rec.host_bin.is_empty() {
            in_use.push(normalized(Path::new(&rec.host_bin)));
        }
    }
    let Ok(entries) = std::fs::read_dir(root) else { return };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() || in_use.contains(&normalized(&dir)) {
            continue;
        }
        if holds_locked_exe(&dir) {
            continue;
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

fn holds_locked_exe(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else { return true };
    entries.flatten().any(|e| {
        let p = e.path();
        p.extension().is_some_and(|x| x.eq_ignore_ascii_case("exe")) && is_locked(&p)
    })
}

/// Can the file be opened for exclusive access? A running exe cannot; neither can a missing one.
pub fn is_locked(file: &Path) -> bool {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.share_mode(0);
    }
    opts.open(file).is_err()
}

/// Variables a running Claude or Codex session stamps on its children. `ANTHROPIC_*` is not among
/// them: the CPA proxy is configured through it and must reach every session.
pub fn inherited_session_markers<'a>(names: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    names
        .into_iter()
        .filter(|n| {
            let u = n.to_ascii_uppercase();
            u == "CLAUDECODE"
                || u.starts_with("CLAUDE_CODE_")
                || u == "CLAUDE_PID"
                || u == "CLAUDE_EFFORT"
                || u == "CLAUDE_PLUGIN_DATA"
                || u == "CODEX_THREAD_ID"
        })
        .map(str::to_string)
        .collect()
}

/// Strips [`inherited_session_markers`] from `env`.
pub fn strip_session_markers(env: &mut EnvMap) {
    let markers = inherited_session_markers(env.keys().map(String::as_str));
    session_launcher::strip_from_child(env, &markers);
}

/// Every host record on disk whose process is still alive. With `prune`, dead hosts' records are
/// removed as they are found; a reader that does not own the folder passes `false`.
pub fn discover(prune: bool) -> Vec<HostRecord> {
    discover_in(&hosts_dir(), prune)
}

pub fn discover_in(hosts: &Path, prune: bool) -> Vec<HostRecord> {
    let mut list = Vec::new();
    let Ok(entries) = std::fs::read_dir(hosts) else { return list };
    let boot = liveness::boot_ticks_utc();
    let table = native::build_process_table();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.extension().is_some_and(|x| x.eq_ignore_ascii_case("json")) || !path.is_file() {
            continue;
        }
        match read_record(&path) {
            None => {
                let before_boot = std::fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .is_ok_and(|t| dotnet_ticks(t) < boot);
                if prune && before_boot {
                    let _ = std::fs::remove_file(&path);
                }
            }
            Some(rec) => {
                if rec.hibernated || is_alive_in(&rec, &table, boot) {
                    list.push(rec);
                } else if prune {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
    }
    list
}

/// Alive means the recorded pid runs and, when its start time can be read, matches the record:
/// pid reuse after a reboot must not resurrect a stale record.
pub fn is_alive(rec: &HostRecord) -> bool {
    is_alive_in(rec, &native::build_process_table(), liveness::boot_ticks_utc())
}

pub fn is_alive_in(rec: &HostRecord, table: &ProcessTable, boot: i64) -> bool {
    if rec.host_pid == 0 || !table.contains_key(&rec.host_pid) || !native::is_process_alive(rec.host_pid) {
        return false;
    }
    let start = native::process_start_ticks(rec.host_pid);
    let name = native::name_in(table, rec.host_pid);
    liveness::alive(rec.host_start_ticks, start, &name, boot)
}

/// Tells a host to end its child: one short WebSocket round trip on a thread of its own. The
/// host's job object does the killing, so this works with no viewer attached.
pub fn kill(rec: &HostRecord) {
    let url = format!("ws://127.0.0.1:{}/attach?token={}&after={}", rec.port, rec.token, i64::MAX);
    std::thread::spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return };
        rt.block_on(async move {
            use futures_util::SinkExt;
            use tokio_tungstenite::tungstenite::Message;
            let work = async {
                let (mut ws, _) = tokio_tungstenite::connect_async(url.as_str()).await.map_err(|e| e.to_string())?;
                ws.send(Message::Text(r#"{"type":"kill"}"#.into())).await.map_err(|e| e.to_string())?;
                tokio::time::sleep(Duration::from_millis(200)).await;
                Ok::<(), String>(())
            };
            match tokio::time::timeout(Duration::from_secs(5), work).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => crate::paths::log_error(&format!("host kill failed: {e}")),
                Err(_) => crate::paths::log_error("host kill timed out"),
            }
        });
    });
}

/// The record as the host last wrote it, or `None` once it is gone.
pub fn reload(rec: &HostRecord) -> Option<HostRecord> {
    read_record(&hosts_dir().join(format!("{}.json", rec.id)))
}

/// Drops an exited or hibernated host's record (and any cached hibernated transcript) so its row goes away.
pub fn forget(rec: &HostRecord) {
    let _ = std::fs::remove_file(hosts_dir().join(format!("{}.json", rec.id)));
    remove_hibernated_chat(&rec.id);
}

const HIBERNATED_CHAT_MAX_BYTES: usize = 4 * 1024 * 1024;
const HIBERNATED_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(3);

pub fn hibernated_chat_path(host_id: &str) -> PathBuf {
    hibernated_chat_path_in(&crate::paths::hibernated_chat_dir(), host_id)
}

pub fn hibernated_chat_path_in(dir: &Path, host_id: &str) -> PathBuf {
    dir.join(format!("{host_id}.jsonl"))
}

pub fn save_hibernated_chat(host_id: &str, bytes: &[u8]) -> bool {
    save_hibernated_chat_in(&crate::paths::hibernated_chat_dir(), host_id, bytes)
}

pub fn save_hibernated_chat_in(dir: &Path, host_id: &str, bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    let slice = if bytes.len() > HIBERNATED_CHAT_MAX_BYTES {
        let start = bytes.len() - HIBERNATED_CHAT_MAX_BYTES;
        match bytes[start..].iter().position(|&b| b == b'\n') {
            Some(nl) => &bytes[start + nl + 1..],
            None => &bytes[start..],
        }
    } else {
        bytes
    };
    let text = String::from_utf8_lossy(slice);
    crate::atomic_file::write(&hibernated_chat_path_in(dir, host_id), &text)
}

pub fn read_hibernated_chat(host_id: &str) -> Option<Vec<u8>> {
    read_hibernated_chat_in(&crate::paths::hibernated_chat_dir(), host_id)
}

pub fn read_hibernated_chat_in(dir: &Path, host_id: &str) -> Option<Vec<u8>> {
    std::fs::read(hibernated_chat_path_in(dir, host_id)).ok().filter(|b| !b.is_empty())
}

pub fn remove_hibernated_chat(host_id: &str) {
    remove_hibernated_chat_in(&crate::paths::hibernated_chat_dir(), host_id);
}

pub fn remove_hibernated_chat_in(dir: &Path, host_id: &str) {
    let _ = std::fs::remove_file(hibernated_chat_path_in(dir, host_id));
}

/// Converts a live (or restored) host record into its dormant on-disk representation (`Hibernated: true`,
/// no live pid/port/token/host_bin) while keeping its id, conversation id, title, model, effort, mode,
/// context usage, and last settled timestamp intact.
pub fn hibernated_record_of(host: &HostRecord, now: DateTime<Utc>) -> HostRecord {
    HostRecord {
        host_pid: 0,
        host_start_ticks: 0,
        child_pid: 0,
        port: 0,
        token: String::new(),
        exit_code: None,
        exited_at: None,
        agent_status: "hibernated".into(),
        host_bin: String::new(),
        pending: false,
        hibernated: true,
        hibernated_at: Some(now),
        ..host.clone()
    }
}

pub fn write_hibernated_record(host: &HostRecord, now: DateTime<Utc>) -> Result<HostRecord, String> {
    write_hibernated_record_in(&hosts_dir(), host, now)
}

pub fn write_hibernated_record_in(hosts: &Path, host: &HostRecord, now: DateTime<Utc>) -> Result<HostRecord, String> {
    std::fs::create_dir_all(hosts).map_err(|e| format!("could not create {}: {e}", hosts.display()))?;
    let dormant = hibernated_record_of(host, now);
    let json = serde_json::to_string_pretty(&dormant).map_err(|e| e.to_string())?;
    let path = hosts.join(format!("{}.json", dormant.id));
    if !crate::atomic_file::write(&path, &json) {
        return Err(format!("could not write {}", path.display()));
    }
    Ok(dormant)
}

/// Fetches the current chat scrollback ring from a live host over its loopback attach socket before
/// hibernating it. Works against both Rust and legacy .NET hosts; returns `None` if unreachable or empty.
pub async fn capture_chat_snapshot(rec: &HostRecord) -> Option<Vec<u8>> {
    if rec.port == 0 || rec.token.is_empty() || !rec.is_chat() {
        return None;
    }
    let url = format!("ws://127.0.0.1:{}/attach?token={}&after=0&passive=1", rec.port, rec.token);
    let work = async {
        use futures_util::StreamExt;
        use tokio_tungstenite::tungstenite::Message;
        let (mut ws, _) = tokio_tungstenite::connect_async(url.as_str()).await.ok()?;
        let mut expected: Option<usize> = None;
        let mut buf = Vec::new();
        while let Some(msg) = ws.next().await {
            match msg.ok()? {
                Message::Text(text) => {
                    if expected.is_none()
                        && let Ok(v) = serde_json::from_str::<serde_json::Value>(text.as_str())
                        && v.get("type").and_then(|t| t.as_str()) == Some("snapshot")
                    {
                        let start = v.get("start").and_then(|n| n.as_i64()).unwrap_or(0);
                        let end = v.get("end").and_then(|n| n.as_i64()).unwrap_or(start);
                        let len = (end - start).max(0) as usize;
                        if len == 0 {
                            return None;
                        }
                        expected = Some(len.min(HIBERNATED_CHAT_MAX_BYTES));
                    }
                }
                Message::Binary(bytes) => {
                    buf.extend_from_slice(&bytes);
                    if let Some(want) = expected {
                        if buf.len() >= want {
                            break;
                        }
                    } else if !buf.is_empty() {
                        break;
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        let _ = ws.close(None).await;
        (!buf.is_empty()).then_some(buf)
    };
    tokio::time::timeout(HIBERNATED_SNAPSHOT_TIMEOUT, work).await.ok().flatten()
}

/// Read-only chat transcript lines for a hibernated chat host: prefers the captured scrollback cache
/// (`hibernated-chat/<id>.jsonl`) and falls back to reading Claude's JSONL or Antigravity's `AgyDisk`.
pub fn read_hibernated_transcript(host: &HostRecord) -> HibernatedTranscript {
    read_hibernated_transcript_in(&crate::paths::hibernated_chat_dir(), host, None)
}

pub fn read_hibernated_transcript_in(cache_dir: &Path, host: &HostRecord, agy_brain: Option<&Path>) -> HibernatedTranscript {
    if let Some(raw) = read_hibernated_chat_in(cache_dir, &host.id) {
        let text = String::from_utf8_lossy(&raw);
        let lines: Vec<String> = text.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect();
        if !lines.is_empty() {
            return HibernatedTranscript { session: host.session_id.clone(), title: host.title.clone(), lines };
        }
    }
    let lines = if host.provider.eq_ignore_ascii_case("Claude") {
        let path = if !host.transcript_path.is_empty() {
            host.transcript_path.clone()
        } else {
            crate::session_scanner::transcript_path_for_config(
                &host.session_id,
                &host.cwd,
                &claude_profiles::config_dir_for(&host.profile),
            )
        };
        if !path.is_empty() {
            chat_transcript::before(Path::new(&path), i64::MAX, 2 * 1024 * 1024, 1000)
                .lines
                .into_iter()
                .filter_map(|b| String::from_utf8(b).ok())
                .collect()
        } else {
            Vec::new()
        }
    } else if host.provider.eq_ignore_ascii_case("Agy") && !host.session_id.is_empty() {
        agy_steps_to_chat_lines(&AgyDisk::new(agy_brain).steps(&host.session_id))
    } else {
        Vec::new()
    };
    HibernatedTranscript { session: host.session_id.clone(), title: host.title.clone(), lines }
}

/// Renames a hibernated chat session in place without waking it, updating both the dormant host
/// record and the provider's persistent title store so the name survives subsequent wakes.
pub fn rename_hibernated_host(host: &HostRecord, name: &str) -> Result<String, String> {
    rename_hibernated_host_in(&hosts_dir(), &crate::paths::data_dir(), host, name)
}

pub fn rename_hibernated_host_in(hosts: &Path, data_dir: &Path, host: &HostRecord, name: &str) -> Result<String, String> {
    if !host.hibernated {
        return Err("host is not hibernated".into());
    }
    let trimmed = sd_host::chat_names::clean(name);
    if trimmed.is_empty() {
        return Err("session name cannot be empty".into());
    }
    let path = hosts.join(format!("{}.json", host.id));
    let Some(mut updated) = read_record(&path).filter(|r| r.hibernated) else {
        return Err("hibernated host record no longer exists or has already woken".into());
    };
    if sd_host::acp_chat::speaks(&updated.provider) && !updated.session_id.is_empty() {
        use sd_host::chat_names::{ChatNameStore, FileChatNames};
        let mut names = FileChatNames::new(data_dir, &updated.provider);
        names.set(&updated.session_id, &trimmed);
    } else if updated.provider.eq_ignore_ascii_case("Claude") && !updated.session_id.is_empty() {
        let tx = if !updated.transcript_path.is_empty() {
            updated.transcript_path.clone()
        } else {
            crate::session_scanner::transcript_path_for_config(
                &updated.session_id,
                &updated.cwd,
                &claude_profiles::config_dir_for(&updated.profile),
            )
        };
        if !tx.is_empty() && Path::new(&tx).is_file() {
            let line = serde_json::json!({
                "type": "custom-title",
                "customTitle": trimmed,
                "sessionId": updated.session_id,
            })
            .to_string();
            if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(&tx) {
                let _ = writeln!(f, "{line}");
            }
        }
    } else if updated.provider.eq_ignore_ascii_case("Codex") && !updated.session_id.is_empty() {
        let index = crate::codex_scanner::index_file_path();
        if index.parent().is_some_and(Path::is_dir) {
            let line = serde_json::json!({
                "id": updated.session_id,
                "thread_name": trimmed,
                "updated_at": Utc::now().to_rfc3339(),
            })
            .to_string();
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&index) {
                let _ = writeln!(f, "{line}");
            }
        }
    }
    updated.title = trimmed.clone();
    let json = serde_json::to_string_pretty(&updated).map_err(|e| e.to_string())?;
    if !crate::atomic_file::write(&path, &json) {
        return Err(format!("could not update {}", path.display()));
    }
    Ok(trimmed)
}

/// Translates Antigravity `transcript.jsonl` steps into standard `ChatModel` history lines as a fallback
/// when a session was hibernated without a live WS ring capture (e.g., directly after a reboot).
pub fn agy_steps_to_chat_lines(steps: &[AgyStep]) -> Vec<String> {
    let mut out = Vec::new();
    for step in steps {
        let ts = step.at.map(crate::mini_http::utc_text);
        let stamp = |mut v: serde_json::Value| -> String {
            if let (Some(t), Some(obj)) = (&ts, v.as_object_mut()) {
                obj.insert("timestamp".into(), serde_json::Value::String(t.clone()));
            }
            v.to_string()
        };
        match step.kind.as_str() {
            AgyStep::USER_INPUT => {
                if !step.content.trim().is_empty() {
                    out.push(stamp(serde_json::json!({
                        "type": "user",
                        "history": true,
                        "message": { "role": "user", "content": [{ "type": "text", "text": step.content }] },
                    })));
                }
            }
            AgyStep::PLANNER => {
                let mut blocks = Vec::new();
                if !step.thinking.trim().is_empty() {
                    blocks.push(serde_json::json!({ "type": "thinking", "thinking": step.thinking }));
                }
                if !step.content.trim().is_empty() {
                    blocks.push(serde_json::json!({ "type": "text", "text": step.content }));
                }
                if !blocks.is_empty() {
                    out.push(stamp(serde_json::json!({
                        "type": "assistant",
                        "history": true,
                        "message": { "role": "assistant", "content": blocks },
                    })));
                }
            }
            AgyStep::ERROR_MESSAGE => {
                let msg = if !step.error.trim().is_empty() { &step.error } else { &step.content };
                if !msg.trim().is_empty() {
                    out.push(stamp(serde_json::json!({
                        "type": "result",
                        "subtype": "error",
                        "is_error": true,
                        "history": true,
                        "result": msg,
                    })));
                }
            }
            _ => {}
        }
    }
    out
}

/// Reads a record, retrying briefly past a writer mid-replace.
pub fn read_record(path: &Path) -> Option<HostRecord> {
    for _ in 0..5 {
        match crate::atomic_file::read_shared_string(path) {
            Ok(text) => return serde_json::from_str(text.trim_start_matches('\u{feff}')).ok(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    None
}

#[cfg(test)]
pub(crate) fn use_locators(claude: Option<&str>, codex: Option<&str>, agy: Option<&str>, opencode: Option<&str>) {
    fn fixed(v: Option<&str>) -> Option<Locator> {
        let v = v.map(str::to_string);
        Some(Arc::new(move || v.clone()))
    }
    CLAUDE_EXE_LOCATOR.set(fixed(claude));
    CODEX_EXE_LOCATOR.set(fixed(codex));
    AGY_EXE_LOCATOR.set(fixed(agy));
    OPENCODE_EXE_LOCATOR.set(fixed(opencode));
}

#[cfg(test)]
pub(crate) fn reset_locators() {
    CLAUDE_EXE_LOCATOR.set(None);
    CODEX_EXE_LOCATOR.set(None);
    AGY_EXE_LOCATOR.set(None);
    OPENCODE_EXE_LOCATOR.set(None);
    AEH_EXE_LOCATOR.set(None);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::seams;
    use std::collections::HashSet;

    const ID: &str = "0b6f1c1e-5a53-4e0b-9a0a-3f2f8a6f1d11";
    const HOOKS: &str = " --settings \"{SD_CLAUDE_SETTINGS}\"";
    const SKIP: &str = "--dangerously-skip-permissions";

    fn heretic() -> ClaudeWrapper {
        ClaudeWrapper::new("heretic", r"C:\Users\Some One\.local\bin\claude-heretic.cmd", r"C:\Users\Some One\.claude-heretic")
    }

    fn set_of(items: &[&str]) -> HashSet<String> {
        items.iter().map(|s| s.to_lowercase()).collect()
    }

    #[test]
    fn a_file_held_open_by_another_handle_reads_as_locked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sd-lock.exe");
        std::fs::write(&path, [1u8, 2, 3]).unwrap();
        assert!(!is_locked(&path));
        {
            let _held = std::fs::File::open(&path).unwrap();
            assert!(is_locked(&path));
        }
        assert!(!is_locked(&path));
        assert!(is_locked(&dir.path().join("missing.exe")));
    }

    #[test]
    fn a_build_is_staged_once_as_the_exe_alone_and_stale_unheld_copies_are_pruned() {
        let src_dir = tempfile::tempdir().unwrap();
        let src = src_dir.path().join("SessionDeck.exe");
        std::fs::write(&src, b"MZ build").unwrap();
        std::fs::write(src_dir.path().join("sessiondeck-desktop.exe"), b"MZ desktop").unwrap();
        let data = tempfile::tempdir().unwrap();
        let root = data.path().join("host-bin");
        let hosts = data.path().join("hosts");

        let staged = stage_host_exe(&src, &root).unwrap();
        assert_eq!(staged.file_name().unwrap(), "SessionDeck.exe");
        assert_eq!(std::fs::read(&staged).unwrap(), b"MZ build");
        let folder = staged.parent().unwrap().to_path_buf();
        let names: Vec<_> = std::fs::read_dir(&folder).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(names, ["SessionDeck.exe"]);
        assert_eq!(stage_host_exe(&src, &root).unwrap(), staged);
        assert!(!root.join(format!("{}.tmp", folder.file_name().unwrap().to_string_lossy())).exists());

        let stale = root.join("638000000000000000");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join("SessionDeck.exe"), b"old").unwrap();
        std::fs::write(stale.join("SessionDeck.dll"), b"old").unwrap();
        let locked = root.join("638000000000000001");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("SessionDeck.exe"), b"running").unwrap();
        std::fs::write(locked.join("SessionDeck.dll"), b"runtime").unwrap();
        let held = std::fs::File::open(locked.join("SessionDeck.exe")).unwrap();

        prune_host_bins(&root, &folder, &hosts);

        assert!(staged.is_file());
        assert!(!stale.exists());
        assert!(locked.join("SessionDeck.dll").is_file(), "a locked copy keeps its runtime files");
        drop(held);
    }

    #[cfg(windows)]
    #[test]
    fn a_copy_a_live_host_reports_is_kept_even_when_nothing_holds_its_exe() {
        let data = tempfile::tempdir().unwrap();
        let root = data.path().join("host-bin");
        let hosts = data.path().join("hosts");
        std::fs::create_dir_all(&hosts).unwrap();
        let live_bin = root.join("638000000000000002");
        std::fs::create_dir_all(&live_bin).unwrap();
        std::fs::write(live_bin.join("SessionDeck.exe"), b"x").unwrap();
        let keep = root.join("638000000000000003");
        std::fs::create_dir_all(&keep).unwrap();

        let me = HostRecord {
            id: "self".into(),
            host_pid: std::process::id(),
            host_start_ticks: liveness::current_process_start_ticks(),
            host_bin: live_bin.to_string_lossy().to_uppercase(),
            started_at: chrono::Utc::now(),
            ..Default::default()
        };
        std::fs::write(hosts.join("self.json"), serde_json::to_string(&me).unwrap()).unwrap();

        prune_host_bins(&root, &keep, &hosts);
        assert!(live_bin.join("SessionDeck.exe").is_file());
        assert!(keep.is_dir());
    }

    #[test]
    fn discover_without_prune_leaves_dead_records_and_with_prune_removes_them() {
        let dir = tempfile::tempdir().unwrap();
        let hosts = dir.path().join("hosts");
        std::fs::create_dir_all(&hosts).unwrap();
        let dead = hosts.join("dead.json");
        let rec = HostRecord {
            id: "dead".into(),
            host_pid: 1,
            host_start_ticks: 1,
            started_at: chrono::DateTime::parse_from_rfc3339("2020-01-01T00:00:00Z").unwrap().into(),
            ..Default::default()
        };
        std::fs::write(&dead, serde_json::to_string(&rec).unwrap()).unwrap();
        assert!(discover_in(&hosts, false).is_empty());
        assert!(dead.exists());
        assert!(discover_in(&hosts, true).is_empty());
        assert!(!dead.exists());
    }

    #[cfg(windows)]
    #[test]
    fn a_live_record_is_kept_whether_written_by_this_build_or_a_dotnet_host() {
        let dir = tempfile::tempdir().unwrap();
        let hosts = dir.path();
        let ticks = liveness::current_process_start_ticks();
        let pid = std::process::id();
        std::fs::write(
            hosts.join("dotnet.json"),
            format!(
                r#"{{"Id":"dotnet","SessionId":"s","Provider":"Claude","CommandLine":"x","Cwd":"C:\\x","HostPid":{pid},"HostStartTicks":{ticks},"ChildPid":0,"Port":1234,"Token":"t","Title":"","StartedAt":"2026-12-20T10:00:00.1234567-08:00","ExitCode":null,"ExitedAt":null,"AgentStatus":"","LastEvent":"","LastTool":"","StatusAt":null,"TranscriptPath":"","Model":"","ChildConversations":[],"HostBin":"","Profile":"","Pending":false,"Kind":"","ChatRevision":0,"RoutingEnv":null,"PermissionMode":"","Effort":"","ContextTokens":0,"ContextWindow":0,"Protocol":4}}"#
            ),
        )
        .unwrap();
        let found = discover_in(hosts, true);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, "dotnet");
        assert!(hosts.join("dotnet.json").exists());

        let wrong_start = HostRecord { host_start_ticks: ticks - 60 * liveness::TICKS_PER_SECOND, ..found[0].clone() };
        assert!(!is_alive(&wrong_start));
        assert!(is_alive(&found[0]));
    }

    #[test]
    fn inherited_session_markers_are_found_and_anthropic_routing_is_kept() {
        let names = ["CLAUDECODE", "claude_code_entrypoint", "CLAUDE_PID", "CLAUDE_EFFORT", "CLAUDE_PLUGIN_DATA", "CODEX_THREAD_ID", "ANTHROPIC_BASE_URL", "PATH", "CLAUDE_CONFIG_DIR"];
        assert_eq!(
            inherited_session_markers(names),
            ["CLAUDECODE", "claude_code_entrypoint", "CLAUDE_PID", "CLAUDE_EFFORT", "CLAUDE_PLUGIN_DATA", "CODEX_THREAD_ID"]
        );
        let mut env: EnvMap = names.iter().map(|n| (n.to_string(), "1".to_string())).collect();
        strip_session_markers(&mut env);
        assert_eq!(env.keys().map(String::as_str).collect::<Vec<_>>(), ["ANTHROPIC_BASE_URL", "CLAUDE_CONFIG_DIR", "PATH"]);
    }

    #[test]
    fn a_terminal_session_runs_the_script_in_place_of_claude_with_the_skip_flag_and_the_hooks() {
        assert_eq!(
            wrapper_command(&heretic(), ID, false, false, None).unwrap(),
            format!("& 'C:\\Users\\Some One\\.local\\bin\\claude-heretic.cmd' --session-id {ID} --dangerously-skip-permissions{HOOKS}")
        );
        assert_eq!(
            wrapper_command(&heretic(), ID, true, false, None).unwrap(),
            format!("& 'C:\\Users\\Some One\\.local\\bin\\claude-heretic.cmd' --resume {ID} --dangerously-skip-permissions{HOOKS}")
        );
    }

    #[test]
    fn a_chat_runs_the_script_through_cmd_on_the_chat_protocol_and_names_no_model() {
        let cmd = Path::new(&session_launcher::system_directory()).join("cmd.exe").to_string_lossy().into_owned();
        let fresh = wrapper_command(&heretic(), ID, false, true, None).unwrap();
        assert_eq!(
            fresh,
            format!("\"{cmd}\" /d /s /c \"\"C:\\Users\\Some One\\.local\\bin\\claude-heretic.cmd\" {PROTOCOL_FLAGS} --session-id {ID} --dangerously-skip-permissions\"")
        );
        let back = wrapper_command(&heretic(), ID, true, true, None).unwrap();
        assert!(back.contains(&format!(" --resume {ID} --dangerously-skip-permissions\"")));
        assert!(!(fresh.clone() + &back).contains("--model"));
        assert!(!(fresh + &back).contains("--settings"));

        let template = wrapper_command(&heretic(), SESSION_PLACEHOLDER, true, true, None).unwrap();
        assert_eq!(back, sd_host::chat_sessions::command(&template, ID, ""));
    }

    #[test]
    fn a_name_goes_on_the_line_only_when_cmd_reads_it_as_written() {
        let cases = [
            ("ship the thing", true),
            ("v2.1 notes, part #3: go+stop @home", true),
            ("naïve café", true),
            ("a \" & calc & \"", false),
            ("100% done", false),
            ("a^b", false),
            ("wow!", false),
            ("a|b", false),
            ("a<b>c", false),
            ("back\\slash", false),
            ("it's", false),
            ("(x)", false),
            ("", false),
        ];
        for (name, passed) in cases {
            assert_eq!(cmd_safe(name), passed, "{name}");
            for chat in [false, true] {
                let started = wrapper_command(&heretic(), ID, false, chat, Some(name)).unwrap();
                assert_eq!(started.contains(&format!(" --name \"{name}\"")), passed, "{name}");
                assert_eq!(started.contains("--name"), passed, "{name}");
                assert!(!wrapper_command(&heretic(), ID, true, chat, Some(name)).unwrap().contains("--name"));
            }
        }
    }

    #[test]
    fn what_is_not_a_session_id_never_reaches_the_line() {
        for id in ["", "not an id & calc", "../elsewhere"] {
            assert!(wrapper_command(&heretic(), id, true, true, None).is_err(), "{id}");
        }
    }

    #[test]
    fn a_new_codex_chat_asks_first_unless_the_decks_codex_flags_skip_approval() {
        use sd_host::codex_chat::{ASK, FULL};
        assert_eq!(codex_chat_mode("--dangerously-bypass-approvals-and-sandbox"), FULL);
        assert_eq!(codex_chat_mode("-m gpt-6-astra --yolo"), FULL);
        assert_eq!(codex_chat_mode(""), ASK);
        assert_eq!(codex_chat_mode("--sandbox workspace-write"), ASK);
    }

    #[test]
    fn codex_is_found_on_the_path_or_where_its_installer_puts_it_and_the_chat_command_is_its_app_server() {
        let exists = set_of(&[r"D:\tools\codex.exe", r"C:\Users\x\AppData\Local\Programs\OpenAI\Codex\bin\codex.exe"]);
        let has = |p: &str| exists.contains(&p.to_lowercase());
        assert_eq!(find_codex_exe(r#"C:\Windows;"D:\tools";C:\other"#, r"C:\Users\x\AppData\Local", &has).as_deref(), Some(r"D:\tools\codex.exe"));
        assert_eq!(
            find_codex_exe(r"C:\Windows", r"C:\Users\x\AppData\Local", &has).as_deref(),
            Some(r"C:\Users\x\AppData\Local\Programs\OpenAI\Codex\bin\codex.exe")
        );
        assert_eq!(find_codex_exe(r"C:\Windows", r"C:\nowhere", &has), None);

        let _seams = seams();
        use_locators(None, Some(r"D:\tools\codex.exe"), None, None);
        assert_eq!(codex_chat_command().unwrap(), "\"D:\\tools\\codex.exe\" app-server");
        assert_eq!(translated_chat_command(SessionProvider::Codex).unwrap(), "\"D:\\tools\\codex.exe\" app-server");
        use_locators(None, None, None, None);
        assert!(codex_chat_command().is_err());
        reset_locators();
    }

    #[test]
    fn agy_is_found_on_the_path_or_in_its_own_folder_and_opencode_through_its_npm_shim() {
        let exists = set_of(&[r"D:\tools\agy.exe", r"C:\Users\x\AppData\Local\agy\bin\agy.exe"]);
        let has = |p: &str| exists.contains(&p.to_lowercase());
        let own = [r"C:\Users\x\AppData\Local\agy\bin".to_string()];
        assert_eq!(find_on_path("agy.exe", r#"C:\Windows;"D:\tools";C:\other"#, &has, &own).as_deref(), Some(r"D:\tools\agy.exe"));
        assert_eq!(
            find_on_path("agy.exe", r"C:\Windows; ;", &has, &own).as_deref(),
            Some(r"C:\Users\x\AppData\Local\agy\bin\agy.exe")
        );
        assert_eq!(find_on_path("agy.exe", r"C:\Windows", &has, &[]), None);

        let npm = set_of(&[r"C:\nvm4w\nodejs\opencode.cmd", r"C:\nvm4w\nodejs\node_modules\@opencode\cli\bin\opencode.exe"]);
        let in_npm = |p: &str| npm.contains(&p.to_lowercase());
        assert_eq!(
            find_opencode_exe(r"C:\Windows;C:\nvm4w\nodejs", &in_npm).as_deref(),
            Some(r"C:\nvm4w\nodejs\node_modules\@opencode\cli\bin\opencode.exe")
        );
        assert_eq!(find_opencode_exe(r"C:\Windows;C:\nvm4w\nodejs", &|p: &str| p.to_lowercase().ends_with("opencode.cmd")), None);
        assert_eq!(find_opencode_exe(r"C:\Windows", &in_npm), None);
        let native = set_of(&[r"D:\bin\opencode.exe"]);
        assert_eq!(
            find_opencode_exe(r"C:\Windows;D:\bin", &|p: &str| native.contains(&p.to_lowercase())).as_deref(),
            Some(r"D:\bin\opencode.exe")
        );
    }

    #[test]
    fn claude_is_found_on_the_path_or_in_the_native_install_folder_and_only_as_an_exe() {
        let files = set_of(&[r"D:\tools\claude.exe", r"C:\Users\x\.local\bin\claude.exe", r"C:\npm\claude.cmd"]);
        let has = |p: &str| files.contains(&p.to_lowercase());
        assert_eq!(find_claude_exe(r#"C:\npm;;"D:\tools";C:\other"#, r"C:\Users\x", &has).as_deref(), Some(r"D:\tools\claude.exe"));
        assert_eq!(find_claude_exe(r"C:\npm;C:\other", r"C:\Users\x", &has).as_deref(), Some(r"C:\Users\x\.local\bin\claude.exe"));
        assert_eq!(find_claude_exe(r"C:\npm", r"C:\Users\nobody", &has), None);
    }

    #[test]
    fn a_new_chat_with_no_model_picked_starts_on_the_clis_default_unless_the_flags_name_one() {
        let _seams = seams();
        use_locators(Some(r"C:\Tools\claude.exe"), None, None, None);
        assert!(new_claude_chat_command("abc-123", None, SKIP, "", "").unwrap().ends_with(&format!(" --session-id abc-123 --model \"default\" {SKIP}")));
        assert!(new_claude_chat_command("abc-123", None, "", "", "").unwrap().ends_with(" --session-id abc-123 --model \"default\""));

        let picked = new_claude_chat_command("abc-123", None, SKIP, "claude-haiku-5-5", "").unwrap();
        assert!(picked.contains("--model \"claude-haiku-5-5\""));
        assert!(!picked.contains("default"));
        for flags in [format!("{SKIP} --model opus"), format!("--model=opus {SKIP}"), "--model sonnet".into()] {
            assert!(!new_claude_chat_command("abc-123", None, &flags, "", "").unwrap().contains("\"default\""));
        }
        assert!(new_claude_chat_command("abc-123", None, "--fallback-model sonnet --model-ish", "", "").unwrap().contains("--model \"default\""));
        assert!(names_model("--model opus") && names_model("-x --model") && names_model("--model=opus"));
        assert!(!(names_model("") || names_model("--fallback-model sonnet") || names_model("--models x")));

        assert!(!resume_claude_chat_command("abc-123", SKIP, "").unwrap().contains("--model"));
        assert!(!new_claude_command("abc-123", None, SKIP, "", "", "").contains("--model"));
        reset_locators();
    }

    #[test]
    fn a_chat_is_launched_on_the_protocol_flags_with_the_deck_flags_and_no_hook_settings() {
        let _seams = seams();
        use_locators(Some(r"C:\Tools\claude bin\claude.exe"), None, None, None);
        let fresh = new_claude_chat_command("abc-123", Some("my \"work\""), SKIP, "claude-haiku-5-5", "high").unwrap();
        assert_eq!(
            fresh,
            format!("\"C:\\Tools\\claude bin\\claude.exe\" {PROTOCOL_FLAGS} --session-id abc-123 --name \"my \\\"work\\\"\" --model \"claude-haiku-5-5\" --effort high {SKIP}")
        );
        assert!(fresh.contains("--input-format stream-json --output-format stream-json"));
        assert!(fresh.contains("--permission-prompt-tool stdio"));
        assert!(!fresh.contains("--settings"));
        assert_eq!(
            resume_claude_chat_command("abc-123", SKIP, "").unwrap(),
            format!("\"C:\\Tools\\claude bin\\claude.exe\" {PROTOCOL_FLAGS} --resume abc-123 {SKIP}")
        );
        assert!(resume_claude_chat_command("abc-123", "--model opus", "sonnet").unwrap().ends_with("--model opus --model \"sonnet\""));

        use_locators(None, None, None, None);
        assert!(new_claude_chat_command("abc", None, "", "", "").unwrap_err().contains("claude.exe"));
        reset_locators();
    }

    #[test]
    fn a_chat_started_fresh_is_told_the_name_it_was_given_and_a_terminal_is_not() {
        let rec = |kind: &str, title: &str| HostRecord { kind: kind.into(), title: title.into(), ..Default::default() };
        assert_eq!(name_carried(&rec(CHAT_KIND, " named before a word ")).as_deref(), Some("named before a word"));
        assert_eq!(name_carried(&rec(CHAT_KIND, "  ")), None);
        assert_eq!(name_carried(&rec("", "Claude Code")), None);
    }

    #[test]
    fn terminal_commands_carry_their_hook_placeholders() {
        assert!(new_codex_command("--yolo", " gpt-6 ", "high").starts_with("codex -m \"gpt-6\" -c model_reasoning_effort=\"high\" --yolo --dangerously-bypass-hook-trust"));
        assert!(resume_codex_command("t1", "").starts_with("codex resume t1 --dangerously-bypass-hook-trust"));
        assert_eq!(new_agy_command(AGY_DEFAULT_FLAGS), "agy --dangerously-skip-permissions --add-dir \"{SD_AGY_HOOKS_DIR}\"");
        assert_eq!(resume_agy_command("c1", ""), "agy --conversation c1 --add-dir \"{SD_AGY_HOOKS_DIR}\"");
        assert_eq!(agy_chat_defaults("", ""), ChatRestore { mode: String::new(), effort: AGY_DEFAULT_EFFORT.into(), model: AGY_DEFAULT_MODEL.into() });
    }

    #[test]
    fn a_shell_command_is_quoted_for_pwsh_and_an_empty_one_is_a_bare_shell() {
        let shell = session_launcher::resolve_powershell();
        assert_eq!(wrap_in_shell(""), format!("\"{shell}\" -NoLogo"));
        assert_eq!(wrap_in_shell("claude --name \"x\""), format!("\"{shell}\" -NoLogo -NoExit -Command \"claude --name \\\"x\\\"\""));
    }

    #[test]
    fn a_chat_spec_carries_its_resume_template_history_and_restore() {
        let _seams = seams();
        use_locators(Some(r"C:\Tools\claude.exe"), None, None, None);
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_string_lossy().into_owned();
        let restore = ChatRestore { mode: "plan".into(), effort: "high".into(), model: "m".into() };
        let spec = build_spec(ID, "Claude", "cmd", &cwd, Some("t"), "hi", "", CHAT_KIND, Some(&restore), dir.path()).unwrap();
        assert_eq!(spec.id.len(), 12);
        assert_eq!(spec.command_line, "cmd");
        assert!(spec.chat_resume_command.contains(&format!("--resume {SESSION_PLACEHOLDER}")));
        assert!(spec.history_path.ends_with(&format!("{ID}.jsonl")));
        assert_eq!((spec.restore_mode.as_str(), spec.restore_effort.as_str(), spec.restore_model.as_str()), ("plan", "high", ""));

        let codex = build_spec("", "Codex", "codex app", &cwd, None, "", "", CHAT_KIND, Some(&restore), dir.path()).unwrap();
        assert_eq!((codex.chat_resume_command.as_str(), codex.history_path.as_str(), codex.restore_model.as_str()), ("", "", "m"));

        let terminal = build_spec(ID, "Claude", "claude", &cwd, None, "", "", "", Some(&restore), dir.path()).unwrap();
        assert!(terminal.command_line.contains("-NoExit -Command \"claude\""));
        assert_eq!((terminal.restore_mode.as_str(), terminal.chat_resume_command.as_str()), ("", ""));
        reset_locators();
    }

    #[test]
    fn hibernated_records_survive_discover_prune_and_transcript_prefers_cache_then_agy_disk() {
        let dir = tempfile::tempdir().unwrap();
        let hosts = dir.path().join("hosts");
        let cache = dir.path().join("hibernated-chat");
        let brain = dir.path().join("brain");
        let now = chrono::Utc::now();

        let live = HostRecord {
            id: "hib1".into(),
            session_id: ID.into(),
            provider: "Agy".into(),
            kind: CHAT_KIND.into(),
            title: "Parked chat".into(),
            cwd: r"C:\work".into(),
            host_pid: 999999,
            port: 54321,
            token: "secret".into(),
            host_bin: r"C:\old\host-bin".into(),
            started_at: now,
            ..Default::default()
        };
        let dormant = write_hibernated_record_in(&hosts, &live, now).unwrap();
        assert!(dormant.hibernated);
        assert_eq!((dormant.host_pid, dormant.port, dormant.token.as_str(), dormant.host_bin.as_str()), (0, 0, "", ""));

        let found = discover_in(&hosts, true);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, "hib1");
        assert!(found[0].hibernated);

        // Fallback to AgyDisk when no ring cache exists.
        let logs = brain.join(ID).join(".system_generated").join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let agy_lines = concat!(
            r#"{"type":"USER_INPUT","created_at":"2026-12-20T10:00:00Z","content":"hello agy"}"#, "\n",
            r#"{"type":"PLANNER_RESPONSE","created_at":"2026-12-20T10:00:05Z","thinking":"hmm","content":"hi there"}"#, "\n"
        );
        std::fs::write(logs.join("transcript.jsonl"), agy_lines).unwrap();
        let from_disk = read_hibernated_transcript_in(&cache, &dormant, Some(&brain));
        assert_eq!(from_disk.session, ID);
        assert_eq!(from_disk.title, "Parked chat");
        assert_eq!(from_disk.lines.len(), 2);
        assert!(from_disk.lines[0].contains("hello agy"));
        assert!(from_disk.lines[1].contains("hi there"));
        assert!(from_disk.lines[1].contains("thinking"));

        // Ring cache takes precedence once saved.
        let cached = "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"from cache\"}}\n";
        assert!(save_hibernated_chat_in(&cache, "hib1", cached.as_bytes()));
        let from_cache = read_hibernated_transcript_in(&cache, &dormant, Some(&brain));
        assert_eq!(from_cache.lines, vec![cached.trim()]);

        remove_hibernated_chat_in(&cache, "hib1");
        assert!(read_hibernated_chat_in(&cache, "hib1").is_none());
    }
}
