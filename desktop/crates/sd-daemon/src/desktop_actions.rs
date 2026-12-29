//! The desktop's commands that start, end or replace processes, without a window
//! (`Daemon/DesktopActionService.cs`): the same launches the deck window, its browser and its
//! settings make, for the loopback admin API. Every side effect goes through a hook in
//! [`ActionHooks`], so tests run none of them; the daemon wires the real ones.

use std::collections::HashSet;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use base64::Engine;
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use regex::Regex;
use sd_host::HostRecord;
use sd_host::chat_frames::CHAT_KIND;
use sd_protocol::{
    AdoptRequest, ClaudeProfileDto, DesktopStartRequest, FirewallResult, HibernatedTranscript, HostLaunchResult, HostRestartResult, OpenLinkResult,
    ProfilesResult, Settings,
};

use crate::orphan_restore::SessionCommands;
use crate::types::{ChatRestore, SessionInfo, SessionProvider, StartPlan, StartRequest};

const KILL_POLLS: usize = 60;
const KILL_POLL: Duration = Duration::from_millis(250);

/// Why an action was refused: `Invalid` is a request that cannot be right (the C# `ArgumentException`),
/// `Refused` one that cannot be done now or here (`InvalidOperationException`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActionError {
    Invalid(String),
    Refused(String),
}

impl ActionError {
    pub fn message(&self) -> &str {
        match self {
            Self::Invalid(m) | Self::Refused(m) => m,
        }
    }
}

impl std::fmt::Display for ActionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for ActionError {}

fn refused(message: impl Into<String>) -> ActionError {
    ActionError::Refused(message.into())
}

/// What `OutsideLink.Decide` makes of a link a chat pane was clicked on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkKind {
    None,
    Web,
    Open,
    Show,
    Folder,
}

impl LinkKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Web => "web",
            Self::Open => "open",
            Self::Show => "show",
            Self::Folder => "folder",
        }
    }
}

/// A process to start, as `ProcessStartInfo` describes one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchSpec {
    pub file_name: String,
    pub arguments: String,
    pub use_shell_execute: bool,
    pub verb: String,
}

/// A launcher script `ClaudeProfiles.Discover` found under the accounts folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileScript {
    pub name: String,
    pub script_path: String,
}

type Hook<F> = Arc<F>;
pub type DecideLink = dyn Fn(&str, &dyn Fn(&str) -> bool, &dyn Fn(&str) -> bool) -> (LinkKind, String) + Send + Sync;
pub type PlanStartFn = dyn Fn(&StartRequest, &Settings) -> Result<Option<StartPlan>, String> + Send + Sync;
pub type ReloadHostFn = dyn Fn(&HostRecord) -> Option<HostRecord> + Send + Sync;
pub type CanResumeFn = dyn Fn(&str, bool) -> bool + Send + Sync;
pub type HasTranscriptFn = dyn Fn(&str, &str, bool, &str) -> bool + Send + Sync;
pub type DiscoverProfilesFn = dyn Fn(&str) -> Vec<ProfileScript> + Send + Sync;
pub type ReadScriptFn = dyn Fn(&str) -> std::io::Result<String> + Send + Sync;
pub type LaunchFn = dyn Fn(&LaunchSpec) -> Result<(), String> + Send + Sync;
pub type ActivateFn = dyn Fn(&SessionInfo) -> Result<bool, String> + Send + Sync;
pub type SpawnOverrideFn = dyn Fn(&str) -> Option<HostRecord> + Send + Sync;

/// Every side effect and every outside rule [`DesktopActions`] uses. The defaults do nothing and
/// start nothing: a hook left unwired answers as if what it asks about is not there.
#[derive(Clone)]
pub struct ActionHooks {
    pub commands: Arc<dyn SessionCommands>,
    /// `SessionStarter.Plan`: `Ok(None)` when the folder is not there or the provider is unknown.
    pub plan_start: Hook<PlanStartFn>,
    /// `SessionStarter.Start`: a host's record is on disk before this returns.
    pub spawn: Hook<dyn Fn(StartPlan) -> Result<HostRecord, String> + Send + Sync>,
    pub kill_host: Hook<dyn Fn(&HostRecord) + Send + Sync>,
    pub forget_host: Hook<dyn Fn(&HostRecord) + Send + Sync>,
    pub reload_host: Hook<ReloadHostFn>,
    pub host_alive: Hook<dyn Fn(&HostRecord) -> bool + Send + Sync>,
    /// `SessionRegistry.Forget`.
    pub forget_session: Hook<dyn Fn(&str) + Send + Sync>,
    /// `CodexUpdater.EnsureCurrentAsync`: whether Codex is the newest release now.
    pub ensure_codex_current: Hook<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>,
    /// `SessionScanner.CanResume(transcript, chat)`.
    pub can_resume: Hook<CanResumeFn>,
    /// `SessionScanner.HasTranscript(id, cwd, chat, config_dir)`.
    pub has_transcript: Hook<HasTranscriptFn>,
    pub wrapper_config_dirs: Hook<dyn Fn() -> Vec<String> + Send + Sync>,
    pub profile_of_config_dir: Hook<dyn Fn(&str) -> String + Send + Sync>,
    pub config_dir_for: Hook<dyn Fn(&str) -> String + Send + Sync>,
    pub heretic_available: Hook<dyn Fn() -> bool + Send + Sync>,
    /// `ClaudeProfiles.DefaultRoot`.
    pub accounts_root: String,
    /// `ClaudeProfiles.Discover(root)`.
    pub discover_profiles: Hook<DiscoverProfilesFn>,
    pub read_script: Hook<ReadScriptFn>,
    pub kill_process_tree: Hook<dyn Fn(i32) -> Result<(), String> + Send + Sync>,
    pub file_exists: Hook<dyn Fn(&str) -> bool + Send + Sync>,
    pub folder_exists: Hook<dyn Fn(&str) -> bool + Send + Sync>,
    /// `OutsideLink.Decide(uri, file_exists, folder_exists)`.
    pub decide_link: Hook<DecideLink>,
    pub launch: Hook<LaunchFn>,
    /// `WindowActivator.Activate`.
    pub activate: Hook<ActivateFn>,
    pub delay: Hook<dyn Fn(Duration) -> BoxFuture<'static, ()> + Send + Sync>,
    pub capture_chat_snapshot: Hook<dyn Fn(&HostRecord) -> BoxFuture<'static, Option<Vec<u8>>> + Send + Sync>,
    pub save_hibernated_chat: Hook<dyn Fn(&str, &[u8]) -> bool + Send + Sync>,
    pub remove_hibernated_chat: Hook<dyn Fn(&str) + Send + Sync>,
    pub write_hibernated_host: Hook<dyn Fn(&HostRecord, DateTime<Utc>) -> Result<HostRecord, String> + Send + Sync>,
    pub read_hibernated_transcript: Hook<dyn Fn(&HostRecord) -> HibernatedTranscript + Send + Sync>,
    pub rename_hibernated_host: Hook<dyn Fn(&HostRecord, &str) -> Result<String, String> + Send + Sync>,
    pub utc_now: Hook<dyn Fn() -> DateTime<Utc> + Send + Sync>,
    pub log: Hook<dyn Fn(&str) + Send + Sync>,
    pub log_error: Hook<dyn Fn(&str) + Send + Sync>,
    pub home_dir: String,
}

/// The commands a daemon has before Wave 3B-5 wires the real builders: every one says so.
struct Unwired;

impl SessionCommands for Unwired {
    fn translated_chat_command(&self, _: SessionProvider) -> Result<String, String> {
        Err("session commands are not wired".into())
    }
    fn resume_codex_command(&self, _: &str, _: &str) -> Result<String, String> {
        Err("session commands are not wired".into())
    }
    fn resume_agy_command(&self, _: &str, _: &str) -> Result<String, String> {
        Err("session commands are not wired".into())
    }
    fn new_agy_command(&self, _: &str) -> Result<String, String> {
        Err("session commands are not wired".into())
    }
    fn agy_default_flags(&self) -> String {
        String::new()
    }
    fn codex_chat_mode(&self, _: &str) -> String {
        String::new()
    }
    fn resume_claude_command(&self, _: &str, _: &str, _: &str) -> Result<String, String> {
        Err("session commands are not wired".into())
    }
    fn new_claude_command(&self, _: &str, _: Option<&str>, _: &str, _: &str, _: &str, _: &str) -> Result<String, String> {
        Err("session commands are not wired".into())
    }
    fn resume_claude_chat_command(&self, _: &str, _: &str, _: &str) -> Result<String, String> {
        Err("session commands are not wired".into())
    }
    fn new_claude_chat_command(&self, _: &str, _: Option<&str>, _: &str, _: &str) -> Result<String, String> {
        Err("session commands are not wired".into())
    }
    fn wrapper_command(&self, _: &str, _: &str, _: bool, _: bool, _: Option<&str>) -> Result<String, String> {
        Err("session commands are not wired".into())
    }
    fn is_wrapper(&self, _: &str) -> bool {
        false
    }
    fn command_for(&self, _: &str, _: Option<&str>) -> String {
        String::new()
    }
    fn config_dir_for(&self, _: &str) -> String {
        String::new()
    }
    fn name_carried(&self, _: &HostRecord) -> Option<String> {
        None
    }
}

impl Default for ActionHooks {
    fn default() -> Self {
        Self {
            commands: Arc::new(Unwired),
            plan_start: Arc::new(|_, _| Ok(None)),
            spawn: Arc::new(|_| Err("spawning hosts is not wired".into())),
            kill_host: Arc::new(|_| {}),
            forget_host: Arc::new(|_| {}),
            reload_host: Arc::new(|_| None),
            host_alive: Arc::new(|_| false),
            forget_session: Arc::new(|_| {}),
            ensure_codex_current: Arc::new(|| Box::pin(async { true })),
            can_resume: Arc::new(|_, _| false),
            has_transcript: Arc::new(|_, _, _, _| false),
            wrapper_config_dirs: Arc::new(Vec::new),
            profile_of_config_dir: Arc::new(|_| String::new()),
            config_dir_for: Arc::new(|_| String::new()),
            heretic_available: Arc::new(|| false),
            accounts_root: String::new(),
            discover_profiles: Arc::new(|_| Vec::new()),
            read_script: Arc::new(|path| std::fs::read_to_string(path)),
            kill_process_tree: Arc::new(|pid| Err(format!("killing process {pid} is not wired"))),
            file_exists: Arc::new(|p| std::path::Path::new(p).is_file()),
            folder_exists: Arc::new(|p| std::path::Path::new(p).is_dir()),
            decide_link: Arc::new(|_, _, _| (LinkKind::None, String::new())),
            launch: Arc::new(|_| Err("launching is not wired".into())),
            activate: Arc::new(|_| Ok(false)),
            delay: Arc::new(|d| Box::pin(tokio::time::sleep(d))),
            capture_chat_snapshot: Arc::new(|_| Box::pin(async { None })),
            save_hibernated_chat: Arc::new(|_, _| false),
            remove_hibernated_chat: Arc::new(|_| {}),
            write_hibernated_host: Arc::new(|_, _| Err("hibernating hosts is not wired".into())),
            read_hibernated_transcript: Arc::new(|h| HibernatedTranscript {
                session: h.session_id.clone(),
                title: h.title.clone(),
                lines: Vec::new(),
            }),
            rename_hibernated_host: Arc::new(|_, _| Err("renaming hibernated sessions is not wired".into())),
            utc_now: Arc::new(Utc::now),
            log: Arc::new(crate::paths::log_perf),
            log_error: Arc::new(crate::paths::log_error),
            home_dir: crate::paths::user_home().to_string_lossy().into_owned(),
        }
    }
}

pub fn launch_result(host: &HostRecord) -> HostLaunchResult {
    HostLaunchResult { host_id: host.id.clone(), port: host.port, token: host.token.clone(), kind: host.kind.clone(), provider: host.provider.clone() }
}

static SESSION_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$").expect("valid pattern"));

static ACCOUNT_CONFIG_DIR_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?im)^[ \t]*\$env:CLAUDE_CONFIG_DIR[ \t]*=[ \t]*(?:'([^'\r\n]*)'|"([^"$`\r\n]*)")[ \t]*;?[ \t]*\r?$"#).expect("valid pattern")
});

/// `Path.IsPathFullyQualified` on Windows: a drive and a separator, or a UNC or device path.
fn is_fully_qualified(path: &str) -> bool {
    let b = path.as_bytes();
    let sep = |c: u8| c == b'\\' || c == b'/';
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && sep(b[2])) || (b.len() >= 2 && sep(b[0]) && sep(b[1]))
}

fn parse_provider(provider: &str) -> Result<SessionProvider, ActionError> {
    SessionProvider::parse_ci(provider).ok_or_else(|| refused(format!("Unknown provider \"{provider}\".")))
}

/// Takes the host out of the restarting set when the restart ends, however it ends.
struct Restarting<'a> {
    set: &'a Mutex<HashSet<String>>,
    host_id: String,
}

impl Drop for Restarting<'_> {
    fn drop(&mut self) {
        self.set.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.host_id);
    }
}

pub struct DesktopActions {
    hooks: ActionHooks,
    restarting: Mutex<HashSet<String>>,
}

impl DesktopActions {
    pub fn new(hooks: ActionHooks) -> Self {
        Self { hooks, restarting: Mutex::new(HashSet::new()) }
    }

    pub fn hooks(&self) -> &ActionHooks {
        &self.hooks
    }

    pub fn is_restarting(&self, host_id: &str) -> bool {
        self.restarting.lock().unwrap_or_else(|e| e.into_inner()).contains(host_id)
    }

    // ---------------- start ----------------

    /// Plan and spawn; `Ok(None)` when there is nothing to start (no such folder, unknown provider).
    /// A folder named in the request is remembered once the host is up.
    pub fn start_session(
        &self,
        request: &DesktopStartRequest,
        settings: &Settings,
        remember_folder: Option<&dyn Fn(&str)>,
    ) -> Result<Option<HostLaunchResult>, ActionError> {
        let Some(plan) = self.plan_start(request, settings)? else {
            return Ok(None);
        };
        let cwd = plan.cwd.clone();
        let host = (self.hooks.spawn)(plan).map_err(refused)?;
        if !request.cwd.trim().is_empty()
            && let Some(remember) = remember_folder
        {
            remember(&cwd);
        }
        Ok(Some(launch_result(&host)))
    }

    /// `SessionStarter.Plan`, plus a named Claude account. An account whose launcher is gone, or
    /// asked for as a chat (a chat runs `claude.exe` itself, with no launcher), is an error rather
    /// than a session on the default login.
    pub fn plan_start(&self, r: &DesktopStartRequest, settings: &Settings) -> Result<Option<StartPlan>, ActionError> {
        let provider = r.provider.trim();
        let profile = r.profile.trim();
        let mut start = StartRequest {
            provider: provider.to_string(),
            cwd: r.cwd.clone(),
            name: r.name.clone(),
            prompt: r.prompt.clone(),
            model: r.model.clone(),
            effort: r.effort.clone(),
            chat: r.chat,
        };
        if profile.is_empty() {
            return (self.hooks.plan_start)(&start, settings).map_err(refused);
        }
        let claude = provider.is_empty() || provider.eq_ignore_ascii_case("claude");
        if self.hooks.commands.is_wrapper(profile) {
            if !claude && !provider.eq_ignore_ascii_case("heretic") {
                return Err(refused(format!("The {profile} profile is for Claude sessions only.")));
            }
            start.provider = "Heretic".into();
            return (self.hooks.plan_start)(&start, settings).map_err(refused);
        }
        if !claude {
            return Err(refused(format!("The account \"{profile}\" is for Claude sessions only.")));
        }
        if r.chat {
            return Err(refused(format!("The account \"{profile}\" runs in a terminal only.")));
        }

        let cwd = if start.cwd.trim().is_empty() { self.hooks.home_dir.clone() } else { start.cwd.trim().to_string() };
        if !std::path::Path::new(&cwd).is_dir() {
            return Ok(None);
        }
        let root = &self.hooks.accounts_root;
        let launcher = self.hooks.commands.command_for(profile, Some(root));
        if launcher.is_empty() {
            return Err(refused(format!("No launcher for account \"{profile}\" under {root}")));
        }
        let id = uuid::Uuid::new_v4().to_string();
        let name = start.name.trim();
        let name = (!name.is_empty()).then(|| name.to_string());
        let command = self
            .hooks
            .commands
            .new_claude_command(&id, name.as_deref(), &settings.resume_flags, &start.model, &start.effort, &launcher)
            .map_err(refused)?;
        Ok(Some(StartPlan {
            session_id: id,
            provider: "Claude".into(),
            command,
            cwd,
            title: name,
            prompt: start.prompt,
            profile: profile.to_string(),
            ..Default::default()
        }))
    }

    // ---------------- restart / hibernate / wake ----------------

    async fn build_resume_plan(
        &self,
        host: &HostRecord,
        info: Option<&SessionInfo>,
        settings: &Settings,
        prompt: &str,
    ) -> Result<(String, StartPlan), ActionError> {
        let shell = host.provider.eq_ignore_ascii_case("Shell");
        let session_id = match info {
            Some(i) if !i.session_id.is_empty() => i.session_id.clone(),
            _ => host.session_id.clone(),
        };
        if !shell && session_id.is_empty() {
            return Err(refused("The session has no id yet, so there is nothing to resume."));
        }
        let provider = if shell {
            SessionProvider::Claude
        } else {
            match info {
                Some(i) => i.provider,
                None => parse_provider(&host.provider)?,
            }
        };

        let plan = if shell {
            StartPlan {
                provider: "Shell".into(),
                cwd: host.cwd.clone(),
                title: Some(if host.title.is_empty() { "Terminal".into() } else { host.title.clone() }),
                prompt: prompt.to_string(),
                ..Default::default()
            }
        } else {
            // A Codex session resumed on a binary older than the newest release boots into the
            // update prompt, and taking it there exits the TUI.
            if provider == SessionProvider::Codex && !(self.hooks.ensure_codex_current)().await {
                (self.hooks.log)(&format!("restart host={}: codex update did not complete; resuming on the installed version", host.id));
            }
            let transcript = match info {
                Some(i) if !i.transcript_path.is_empty() => i.transcript_path.clone(),
                _ => host.transcript_path.clone(),
            };
            let has_transcript = if !transcript.is_empty() {
                (self.hooks.can_resume)(&transcript, host.is_chat())
            } else if provider == SessionProvider::Claude {
                let config_dir = (self.hooks.config_dir_for)(&host.profile);
                (self.hooks.has_transcript)(&session_id, &host.cwd, host.is_chat(), &config_dir)
            } else {
                false
            };
            let commands = &self.hooks.commands;
            let command = if host.is_chat() && provider != SessionProvider::Claude {
                commands.translated_chat_command(provider)
            } else {
                match provider {
                    SessionProvider::Codex => commands.resume_codex_command(&session_id, &settings.codex_flags),
                    SessionProvider::Agy => commands.resume_agy_command(&session_id, &commands.agy_default_flags()),
                    _ => {
                        let name = commands.name_carried(host);
                        let model = if host.is_chat() { host.model.as_str() } else { "" };
                        self.claude_command_for(&session_id, name.as_deref(), has_transcript, &host.profile, host.is_chat(), settings, model)
                    }
                }
            }
            .map_err(refused)?;
            StartPlan {
                session_id: session_id.clone(),
                provider: provider.to_string(),
                command,
                cwd: host.cwd.clone(),
                title: Some(host.title.clone()),
                prompt: prompt.to_string(),
                kind: host.kind.clone(),
                restore: ChatRestore::of(host),
                profile: host.profile.clone(),
            }
        };
        Ok((session_id, plan))
    }

    /// End the host's child and start the same session in a new host, which is spawned before the
    /// old record is forgotten. Where the new host's tab and row go is the caller's. `spawn_override`,
    /// when given, is handed the built command and starts the replacement instead of `spawn`.
    pub async fn restart_session_async(
        &self,
        host: &HostRecord,
        info: Option<&SessionInfo>,
        settings: &Settings,
        spawn_override: Option<&SpawnOverrideFn>,
    ) -> Result<HostRestartResult, ActionError> {
        let shell = host.provider.eq_ignore_ascii_case("Shell");
        let check_id = match info {
            Some(i) if !i.session_id.is_empty() => i.session_id.as_str(),
            _ => host.session_id.as_str(),
        };
        if !shell && check_id.is_empty() {
            return Err(refused("The session has no id yet, so there is nothing to resume."));
        }
        if !self.restarting.lock().unwrap_or_else(|e| e.into_inner()).insert(host.id.clone()) {
            return Err(refused("That session is already restarting."));
        }
        let _restarting = Restarting { set: &self.restarting, host_id: host.id.clone() };

        let (session_id, plan) = self.build_resume_plan(host, info, settings, "").await?;

        if !host.has_exited() && !host.hibernated {
            (self.hooks.kill_host)(host);
            for _ in 0..KILL_POLLS {
                (self.hooks.delay)(KILL_POLL).await;
                match (self.hooks.reload_host)(host) {
                    Some(fresh) if !fresh.has_exited() && (self.hooks.host_alive)(&fresh) => {}
                    _ => break,
                }
            }
        }

        let next = match spawn_override {
            None => (self.hooks.spawn)(plan).map_err(refused)?,
            Some(start) => start(&plan.command).ok_or_else(|| refused("The replacement host did not start."))?,
        };
        (self.hooks.forget_host)(host);
        (self.hooks.log)(&format!("restart host={} -> {} session={session_id}", host.id, next.id));
        Ok(HostRestartResult {
            old_host_id: host.id.clone(),
            new_host_id: next.id,
            port: next.port,
            token: next.token,
            kind: next.kind,
            provider: next.provider,
        })
    }

    /// Captures the chat scrollback ring, stops the host and agent process to release memory, and
    /// leaves a dormant `Hibernated: true` host record in place under the same host id so the tab
    /// stays open at 0 MB until woken.
    pub async fn hibernate_session_async(&self, host: &HostRecord, info: Option<&SessionInfo>) -> Result<(), ActionError> {
        let fresh = (self.hooks.reload_host)(host);
        let current = fresh.as_ref().unwrap_or(host);
        if !current.is_chat() {
            return Err(refused("Only chat sessions can be hibernated."));
        }
        if current.has_exited() {
            return Err(refused("An ended session cannot be hibernated."));
        }
        if current.hibernated {
            return Ok(());
        }
        if current.pending {
            return Err(refused("A session that is still starting cannot be hibernated."));
        }
        let status = current.agent_status.trim().to_ascii_lowercase();
        if matches!(status.as_str(), "busy" | "waiting" | "scheduled") {
            return Err(refused("A busy or scheduled session cannot be hibernated."));
        }
        if let Some(i) = info {
            let info_status = i.status.trim().to_ascii_lowercase();
            if matches!(info_status.as_str(), "busy" | "waiting" | "scheduled")
                || i.subagents_active > 0
                || i.background_tasks > 0
                || i.background_work > 0
            {
                return Err(refused("A session with active work cannot be hibernated."));
            }
        }
        let session_id = match info {
            Some(i) if !i.session_id.is_empty() => i.session_id.clone(),
            _ => current.session_id.clone(),
        };
        if session_id.is_empty() {
            return Err(refused("The session has no id yet, so it cannot be hibernated."));
        }

        if !self.restarting.lock().unwrap_or_else(|e| e.into_inner()).insert(current.id.clone()) {
            return Err(refused("That session is already restarting or hibernating."));
        }
        let _restarting = Restarting { set: &self.restarting, host_id: current.id.clone() };

        // Capture the live chat scrollback before killing the host so the tab stays readable at 0 MB.
        if let Some(bytes) = (self.hooks.capture_chat_snapshot)(current).await {
            let _ = (self.hooks.save_hibernated_chat)(&current.id, &bytes);
        }

        let mut snapshot = current.clone();
        snapshot.session_id = session_id.clone();
        if let Some(i) = info {
            let preferred_title = if !i.name.trim().is_empty() {
                Some(i.name.trim().to_string())
            } else if !i.title.trim().is_empty() && !crate::session_row::looks_like_id(&i.title) {
                let cleaned = sd_host::title_marks::strip(&i.title);
                (!cleaned.is_empty()).then_some(cleaned)
            } else {
                None
            };
            if let Some(t) = preferred_title {
                snapshot.title = t;
            }
            if snapshot.model.is_empty() && !i.model.is_empty() {
                snapshot.model = i.model.clone();
            }
            if snapshot.effort.is_empty() && !i.effort.is_empty() {
                snapshot.effort = i.effort.clone();
            }
            if snapshot.transcript_path.is_empty() && !i.transcript_path.is_empty() {
                snapshot.transcript_path = i.transcript_path.clone();
            }
            if snapshot.context_tokens == 0 && i.context_tokens > 0 {
                snapshot.context_tokens = i.context_tokens;
                if i.context_window > 0 {
                    snapshot.context_window = i.context_window;
                }
            }
            if let Some(at) = i.status_updated_at.or(i.updated_at) {
                snapshot.status_at = Some(match snapshot.status_at {
                    Some(prev) if prev > at => prev,
                    _ => at,
                });
            }
        }

        let is_still_alive = || match (self.hooks.reload_host)(host) {
            Some(fresh) => (self.hooks.host_alive)(&fresh),
            None => (self.hooks.host_alive)(host),
        };
        (self.hooks.kill_host)(host);
        let mut still_alive = is_still_alive();
        if still_alive {
            for _ in 0..KILL_POLLS {
                (self.hooks.delay)(KILL_POLL).await;
                still_alive = is_still_alive();
                if !still_alive {
                    break;
                }
            }
        }
        if still_alive && host.host_pid > 0 {
            let _ = (self.hooks.kill_process_tree)(host.host_pid as i32);
            for _ in 0..10 {
                (self.hooks.delay)(KILL_POLL).await;
                still_alive = is_still_alive();
                if !still_alive {
                    break;
                }
            }
        }
        if still_alive {
            (self.hooks.remove_hibernated_chat)(&host.id);
            return Err(refused("The host process did not exit in time; left it running."));
        }

        if let Err(err) = (self.hooks.write_hibernated_host)(&snapshot, (self.hooks.utc_now)()) {
            (self.hooks.remove_hibernated_chat)(&host.id);
            return Err(refused(err));
        }
        (self.hooks.log)(&format!("hibernate host={} session={session_id}", host.id));
        Ok(())
    }

    pub fn rename_hibernated_session(&self, host: &HostRecord, name: &str) -> Result<String, ActionError> {
        if !host.hibernated {
            return Err(refused("Only hibernated sessions can be renamed through this endpoint."));
        }
        (self.hooks.rename_hibernated_host)(host, name).map_err(refused)
    }

    /// Wakes a hibernated session into a fresh live host, optionally queuing `prompt` to send as
    /// soon as the conversation finishes loading.
    pub async fn wake_session_async(
        &self,
        host: &HostRecord,
        info: Option<&SessionInfo>,
        settings: &Settings,
        prompt: &str,
    ) -> Result<HostRestartResult, ActionError> {
        if host.has_exited() {
            return Err(refused("An ended session cannot be woken; restart it instead."));
        }
        if !host.hibernated {
            return Ok(HostRestartResult {
                old_host_id: host.id.clone(),
                new_host_id: host.id.clone(),
                port: host.port,
                token: host.token.clone(),
                kind: host.kind.clone(),
                provider: host.provider.clone(),
            });
        }
        if !self.restarting.lock().unwrap_or_else(|e| e.into_inner()).insert(host.id.clone()) {
            return Err(refused("That session is already waking."));
        }
        let _restarting = Restarting { set: &self.restarting, host_id: host.id.clone() };

        let (session_id, plan) = self.build_resume_plan(host, info, settings, prompt).await?;

        let next = (self.hooks.spawn)(plan).map_err(refused)?;
        (self.hooks.forget_host)(host);
        (self.hooks.log)(&format!("wake host={} -> {} session={session_id}", host.id, next.id));
        Ok(HostRestartResult {
            old_host_id: host.id.clone(),
            new_host_id: next.id,
            port: next.port,
            token: next.token,
            kind: next.kind,
            provider: next.provider,
        })
    }

    pub fn read_hibernated_transcript(&self, host: &HostRecord) -> HibernatedTranscript {
        (self.hooks.read_hibernated_transcript)(host)
    }

    /// Resumed when there is a transcript, started fresh under its own id when nothing was ever
    /// said, as a chat when that is what it was. A wrapper's session comes back on the wrapper or
    /// not at all.
    #[allow(clippy::too_many_arguments)]
    fn claude_command_for(
        &self,
        session_id: &str,
        name: Option<&str>,
        has_transcript: bool,
        profile: &str,
        chat: bool,
        settings: &Settings,
        model: &str,
    ) -> Result<String, String> {
        let commands = &self.hooks.commands;
        if commands.is_wrapper(profile) {
            return commands.wrapper_command(profile, session_id, has_transcript, chat, name);
        }
        let launcher = commands.command_for(profile, Some(&self.hooks.accounts_root));
        let flags = settings.resume_flags.as_str();
        match (chat, has_transcript) {
            (true, true) => commands.resume_claude_chat_command(session_id, flags, model),
            (true, false) => commands.new_claude_chat_command(session_id, name, flags, model),
            (false, true) => commands.resume_claude_command(session_id, flags, &launcher),
            (false, false) => commands.new_claude_command(session_id, name, flags, "", "", &launcher),
        }
    }

    // ---------------- end / remove ----------------

    pub fn end_session(&self, host: &HostRecord, live_session_id: Option<&str>) {
        (self.hooks.forget_session)(live_session_id.filter(|s| !s.is_empty()).unwrap_or(&host.session_id));
        if host.has_exited() || host.hibernated {
            (self.hooks.forget_host)(host);
        } else {
            (self.hooks.kill_host)(host);
        }
    }

    pub fn forget_exited_host(&self, host: &HostRecord, live_session_id: Option<&str>) {
        (self.hooks.forget_session)(live_session_id.filter(|s| !s.is_empty()).unwrap_or(&host.session_id));
        (self.hooks.forget_host)(host);
    }

    // ---------------- adopt ----------------

    /// End the external process tree, then resume the conversation in a deck host. Everything that
    /// can refuse is checked before anything is killed.
    pub fn adopt_external(&self, req: &AdoptRequest, settings: &Settings) -> Result<HostLaunchResult, ActionError> {
        if req.pid <= 0 {
            return Err(ActionError::Invalid("An external session needs its process id.".into()));
        }
        let session_id = req.session_id.trim();
        // The id goes onto a command line: only an id, never text.
        if !SESSION_ID.is_match(session_id) {
            return Err(ActionError::Invalid("Not a session id.".into()));
        }
        let provider = parse_provider(&req.provider)?;
        let chat = req.chat;
        let translated = chat && provider != SessionProvider::Claude;
        if matches!(provider, SessionProvider::OpenCode | SessionProvider::Aeh) && !chat {
            return Err(refused(&format!("{provider} is a chat only.")));
        }
        let cwd = if req.cwd.trim().is_empty() { self.hooks.home_dir.clone() } else { req.cwd.trim().to_string() };
        let name = req.name.trim().to_string();
        let mut profile = req.profile.trim().to_string();

        let mut has_transcript = false;
        if provider == SessionProvider::Claude {
            let mut config_dir = (!profile.is_empty()).then(|| (self.hooks.config_dir_for)(&profile));
            if config_dir.is_none() {
                config_dir = self.transcript_config_dir(session_id, &cwd);
                if let Some(dir) = config_dir.as_deref()
                    && !dir.is_empty()
                {
                    profile = (self.hooks.profile_of_config_dir)(dir);
                }
            }
            let Some(dir) = config_dir.filter(|dir| (self.hooks.has_transcript)(session_id, &cwd, true, dir)) else {
                let shown = if name.is_empty() { session_id } else { name.as_str() };
                return Err(refused(format!(
                    "\"{shown}\" has no conversation on disk yet, so there is nothing to resume. Send it one message first, then adopt it."
                )));
            };
            has_transcript = (self.hooks.has_transcript)(session_id, &cwd, chat, &dir);
        }

        let commands = &self.hooks.commands;
        let command = if translated {
            commands.translated_chat_command(provider)
        } else {
            match provider {
                SessionProvider::Codex => commands.resume_codex_command(session_id, &settings.codex_flags),
                SessionProvider::Agy => commands.resume_agy_command(session_id, &commands.agy_default_flags()),
                _ => self.claude_command_for(session_id, Some(&name), has_transcript, &profile, chat, settings, ""),
            }
        }
        .map_err(refused)?;
        let restore = translated.then(|| ChatRestore {
            mode: if provider == SessionProvider::Codex { commands.codex_chat_mode(&settings.codex_flags) } else { String::new() },
            effort: String::new(),
            model: String::new(),
        });
        let plan = StartPlan {
            session_id: session_id.to_string(),
            provider: provider.to_string(),
            command,
            cwd,
            title: Some(name),
            prompt: String::new(),
            kind: if chat { CHAT_KIND.into() } else { String::new() },
            restore,
            profile,
        };

        if let Err(e) = (self.hooks.kill_process_tree)(req.pid) {
            (self.hooks.log_error)(&e);
            return Err(refused(format!("Could not stop the external session: {e}")));
        }
        let host = (self.hooks.spawn)(plan).map_err(refused)?;
        Ok(launch_result(&host))
    }

    /// The folder (empty for the CLI's own) whose projects hold this session's transcript, the
    /// CLI's own first, or `None`.
    fn transcript_config_dir(&self, session_id: &str, cwd: &str) -> Option<String> {
        if (self.hooks.has_transcript)(session_id, cwd, true, "") {
            return Some(String::new());
        }
        (self.hooks.wrapper_config_dirs)().into_iter().find(|dir| (self.hooks.has_transcript)(session_id, cwd, true, dir))
    }

    // ---------------- AGY /mcp ----------------

    /// An AGY terminal in the chat's folder that opens `/mcp`, where its OAuth login runs.
    pub fn spawn_mcp_auth(&self, agy_host: &HostRecord, server: &str) -> Result<HostLaunchResult, ActionError> {
        let cwd = if agy_host.cwd.trim().is_empty() { self.hooks.home_dir.clone() } else { agy_host.cwd.clone() };
        let named = server.trim();
        let title = if named.is_empty() { "AGY /mcp".to_string() } else { format!("AGY /mcp ({named})") };
        let commands = &self.hooks.commands;
        let command = commands.new_agy_command(&commands.agy_default_flags()).map_err(refused)?;
        let plan = StartPlan { provider: "Agy".into(), command, cwd, title: Some(title), prompt: "/mcp".into(), ..Default::default() };
        let host = (self.hooks.spawn)(plan).map_err(refused)?;
        Ok(launch_result(&host))
    }

    // ---------------- links ----------------

    /// A link clicked in a pane: `OutsideLink.Decide`, then exactly the launch the deck makes for that kind.
    pub fn open_link(&self, uri: &str) -> OpenLinkResult {
        let file_exists = |p: &str| (self.hooks.file_exists)(p);
        let folder_exists = |p: &str| (self.hooks.folder_exists)(p);
        let (kind, target) = (self.hooks.decide_link)(uri, &file_exists, &folder_exists);
        let spec = match kind {
            LinkKind::Web | LinkKind::Open => {
                Some(LaunchSpec { file_name: target.clone(), arguments: String::new(), use_shell_execute: true, verb: String::new() })
            }
            LinkKind::Show => Some(LaunchSpec {
                file_name: "explorer.exe".into(),
                arguments: format!("/select,\"{target}\""),
                use_shell_execute: false,
                verb: String::new(),
            }),
            LinkKind::Folder => {
                Some(LaunchSpec { file_name: "explorer.exe".into(), arguments: format!("\"{target}\""), use_shell_execute: false, verb: String::new() })
            }
            LinkKind::None => None,
        };
        let action = kind.as_str().to_string();
        let Some(spec) = spec else {
            return OpenLinkResult { action, target, opened: false };
        };
        let opened = match (self.hooks.launch)(&spec) {
            Ok(()) => true,
            Err(e) => {
                (self.hooks.log_error)(&e);
                false
            }
        };
        OpenLinkResult { action, target, opened }
    }

    // ---------------- focus ----------------

    pub fn focus_external(&self, pid: u32, session_id: &str, cwd: &str) -> bool {
        self.focus_session(&SessionInfo { pid, session_id: session_id.into(), cwd: cwd.into(), ..Default::default() })
    }

    /// Only for a session outside the deck: the window activator reads other windows through UI Automation.
    pub fn focus_session(&self, session: &SessionInfo) -> bool {
        if session.pid == 0 {
            return false;
        }
        match (self.hooks.activate)(session) {
            Ok(done) => done,
            Err(e) => {
                (self.hooks.log_error)(&e);
                false
            }
        }
    }

    // ---------------- profiles ----------------

    pub fn list_profiles(&self) -> ProfilesResult {
        let accounts = (self.hooks.discover_profiles)(&self.hooks.accounts_root)
            .into_iter()
            .map(|p| ClaudeProfileDto { config_dir: self.account_config_dir(&p.script_path), label: p.name.clone(), name: p.name })
            .collect();
        ProfilesResult { heretic_available: (self.hooks.heretic_available)(), accounts }
    }

    /// The config folder an account's launcher pins, when it says so in exactly one literal
    /// `$env:CLAUDE_CONFIG_DIR = '…'`; empty when it does not, rather than a guess.
    fn account_config_dir(&self, script_path: &str) -> String {
        let Ok(script) = (self.hooks.read_script)(script_path) else {
            return String::new();
        };
        let set: Vec<_> = ACCOUNT_CONFIG_DIR_LINE.captures_iter(&script).collect();
        if set.len() != 1 {
            return String::new();
        }
        let dir = set[0].get(1).or_else(|| set[0].get(2)).map(|m| m.as_str().trim()).unwrap_or("");
        if !dir.is_empty() && is_fully_qualified(dir) { dir.to_string() } else { String::new() }
    }

    // ---------------- firewall ----------------

    /// `Ok` means the elevated command was started (the UAC prompt was accepted), not that the rule was read back.
    pub fn allow_firewall(&self, port: i32) -> FirewallResult {
        let spec = match build_firewall_command(port) {
            Ok(spec) => spec,
            Err(e) => return FirewallResult { ok: false, error: e },
        };
        match (self.hooks.launch)(&spec) {
            Ok(()) => FirewallResult { ok: true, error: String::new() },
            Err(e) => FirewallResult { ok: false, error: format!("Firewall rule not added: {e}") },
        }
    }
}

/// The settings window's elevated launch. Encoded, not quoted: nested quotes inside `-Command`
/// split the rule name into two arguments.
pub fn build_firewall_command(port: i32) -> Result<LaunchSpec, String> {
    if !(1..=65535).contains(&port) {
        return Err(format!("A TCP port is 1 to 65535. (Parameter 'port')\nActual value was {port}."));
    }
    let script = format!(
        "netsh advfirewall firewall delete rule name=\"SessionDeck gateway\" ; netsh advfirewall firewall add rule name=\"SessionDeck gateway\" dir=in action=allow protocol=TCP localport={port} profile=private"
    );
    let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
    Ok(LaunchSpec {
        file_name: "powershell.exe".into(),
        arguments: format!("-NoProfile -WindowStyle Hidden -EncodedCommand {encoded}"),
        use_shell_execute: true,
        verb: "runas".into(),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::future::Future;
    use std::task::Poll;

    use super::*;
    use crate::orphan_restore::fake::FakeCommands;

    const ID: &str = "0b6f1c1e-5a53-4e0b-9a0a-3f2f8a6f1d11";

    #[derive(Default)]
    struct Recorder {
        calls: Mutex<Vec<String>>,
        spawned: Mutex<Vec<StartPlan>>,
        launched: Mutex<Vec<LaunchSpec>>,
    }

    impl Recorder {
        fn call(&self, c: impl Into<String>) {
            self.calls.lock().unwrap().push(c.into());
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
        fn spawned(&self) -> Vec<StartPlan> {
            self.spawned.lock().unwrap().clone()
        }
        fn only_plan(&self) -> StartPlan {
            let s = self.spawned();
            assert_eq!(s.len(), 1, "{s:?}");
            s[0].clone()
        }
    }

    struct Rig {
        rec: Arc<Recorder>,
        dir: tempfile::TempDir,
        work: String,
    }

    fn flags() -> Settings {
        Settings { resume_flags: "--claude-flag".into(), codex_flags: "--codex-flag".into(), ..Default::default() }
    }

    fn rig() -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        Rig { rec: Arc::new(Recorder::default()), work: work.to_string_lossy().into_owned(), dir }
    }

    impl Rig {
        /// Hooks whose every side effect is recorded, in order, and none is real.
        fn hooks(&self) -> ActionHooks {
            let rec = self.rec.clone();
            let (r1, r2, r3, r4, r5, r6, r7) = (rec.clone(), rec.clone(), rec.clone(), rec.clone(), rec.clone(), rec.clone(), rec.clone());
            ActionHooks {
                commands: Arc::new(FakeCommands { wrappers: vec!["heretic".into()], ..Default::default() }),
                plan_start: Arc::new(|r, s| {
                    Ok(Some(StartPlan {
                        session_id: "planned".into(),
                        provider: r.provider.clone(),
                        command: format!("plan({}|{}|{}|{})", r.provider, r.chat, r.name, s.resume_flags),
                        cwd: r.cwd.clone(),
                        title: Some(r.name.clone()),
                        ..Default::default()
                    }))
                }),
                spawn: Arc::new(move |plan| {
                    let mut v = r1.spawned.lock().unwrap();
                    v.push(plan.clone());
                    r1.call("spawn");
                    Ok(HostRecord {
                        id: format!("new{}", v.len()),
                        port: 40000 + v.len() as u16,
                        token: "TOK".into(),
                        kind: plan.kind,
                        provider: plan.provider,
                        session_id: plan.session_id,
                        cwd: plan.cwd,
                        ..Default::default()
                    })
                }),
                kill_host: Arc::new(move |h| r2.call(format!("kill:{}", h.id))),
                forget_host: Arc::new(move |h| r3.call(format!("forget-host:{}", h.id))),
                forget_session: Arc::new(move |id| r4.call(format!("forget-session:{id}"))),
                ensure_codex_current: Arc::new(move || {
                    r5.call("codex-update");
                    Box::pin(async { true })
                }),
                can_resume: Arc::new(|_, _| true),
                has_transcript: Arc::new(|_, _, _, _| true),
                config_dir_for: Arc::new(|p| if p.is_empty() { String::new() } else { format!(r"C:\cfg\{p}") }),
                accounts_root: r"C:\accounts".into(),
                kill_process_tree: Arc::new(move |pid| {
                    r6.call(format!("kill-tree:{pid}"));
                    Ok(())
                }),
                file_exists: Arc::new(|_| false),
                folder_exists: Arc::new(|_| false),
                launch: Arc::new(move |spec| {
                    r7.launched.lock().unwrap().push(spec.clone());
                    r7.call("launch");
                    Ok(())
                }),
                activate: Arc::new(|_| Ok(true)),
                delay: Arc::new(|_| Box::pin(async {})),
                log: Arc::new(|_| {}),
                log_error: Arc::new(|_| {}),
                home_dir: self.work.clone(),
                ..Default::default()
            }
        }

        fn service(&self) -> DesktopActions {
            DesktopActions::new(self.hooks())
        }

        fn live_host(&self, provider: &str, kind: &str, session_id: &str) -> HostRecord {
            HostRecord {
                id: "old".into(),
                session_id: session_id.into(),
                provider: provider.into(),
                cwd: self.work.clone(),
                title: "named".into(),
                kind: kind.into(),
                port: 1,
                token: "OLD".into(),
                transcript_path: format!(r"C:\t\{ID}.jsonl"),
                ..Default::default()
            }
        }
    }

    // ---------------- open_link ----------------

    fn decide_as(kind: LinkKind) -> Hook<DecideLink> {
        Arc::new(move |uri: &str, _: &dyn Fn(&str) -> bool, _: &dyn Fn(&str) -> bool| {
            (kind, if kind == LinkKind::None { String::new() } else { uri.to_string() })
        })
    }

    #[test]
    fn a_web_address_goes_to_the_browser() {
        let r = rig();
        let svc = DesktopActions::new(ActionHooks { decide_link: decide_as(LinkKind::Web), ..r.hooks() });
        let res = svc.open_link("https://example.com/a?b=1");
        assert_eq!(res, OpenLinkResult { action: "web".into(), target: "https://example.com/a?b=1".into(), opened: true });
        let launched = r.rec.launched.lock().unwrap().clone();
        assert_eq!(launched.len(), 1);
        assert_eq!(launched[0].file_name, "https://example.com/a?b=1");
        assert!(launched[0].use_shell_execute);
    }

    #[test]
    fn a_file_that_is_looked_at_opens_with_its_default_program() {
        let r = rig();
        let svc = DesktopActions::new(ActionHooks { decide_link: decide_as(LinkKind::Open), ..r.hooks() });
        let res = svc.open_link(r"C:\work\notes.md");
        assert_eq!((res.action.as_str(), res.opened), ("open", true));
        let launched = r.rec.launched.lock().unwrap().clone();
        assert_eq!((launched[0].file_name.as_str(), launched[0].use_shell_execute), (r"C:\work\notes.md", true));
    }

    #[test]
    fn a_file_that_could_run_is_only_shown_in_its_folder() {
        let r = rig();
        let svc = DesktopActions::new(ActionHooks { decide_link: decide_as(LinkKind::Show), ..r.hooks() });
        let link = r"C:\work\run.ps1";
        assert_eq!(svc.open_link(link), OpenLinkResult { action: "show".into(), target: link.into(), opened: true });
        let launched = r.rec.launched.lock().unwrap().clone();
        assert_eq!(launched[0], LaunchSpec { file_name: "explorer.exe".into(), arguments: format!("/select,\"{link}\""), use_shell_execute: false, verb: String::new() });
    }

    #[test]
    fn a_folder_opens_in_explorer() {
        let r = rig();
        let svc = DesktopActions::new(ActionHooks { decide_link: decide_as(LinkKind::Folder), ..r.hooks() });
        assert_eq!(svc.open_link(r"C:\work"), OpenLinkResult { action: "folder".into(), target: r"C:\work".into(), opened: true });
        let launched = r.rec.launched.lock().unwrap().clone();
        assert_eq!((launched[0].file_name.as_str(), launched[0].arguments.as_str(), launched[0].use_shell_execute), ("explorer.exe", "\"C:\\work\"", false));
    }

    #[test]
    fn the_decision_is_asked_with_the_services_own_file_and_folder_checks() {
        let r = rig();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let a = asked.clone();
        let svc = DesktopActions::new(ActionHooks {
            file_exists: Arc::new(|p| p.ends_with(".md")),
            folder_exists: Arc::new(|p| p == r"C:\work"),
            decide_link: Arc::new(move |uri: &str, file: &dyn Fn(&str) -> bool, folder: &dyn Fn(&str) -> bool| {
                a.lock().unwrap().push((file(uri), folder(uri)));
                (LinkKind::None, String::new())
            }),
            ..r.hooks()
        });
        assert_eq!(svc.open_link(r"C:\work\a.md"), OpenLinkResult { action: "none".into(), target: String::new(), opened: false });
        svc.open_link(r"C:\work");
        assert_eq!(*asked.lock().unwrap(), vec![(true, false), (false, true)]);
        assert!(r.rec.launched.lock().unwrap().is_empty());
    }

    #[test]
    fn a_launch_that_fails_is_reported_as_not_opened() {
        let r = rig();
        let svc = DesktopActions::new(ActionHooks { decide_link: decide_as(LinkKind::Web), launch: Arc::new(|_| Err("file not found".into())), ..r.hooks() });
        assert_eq!(svc.open_link("https://example.com"), OpenLinkResult { action: "web".into(), target: "https://example.com".into(), opened: false });
    }

    // ---------------- start_session ----------------

    fn request(provider: &str, cwd: &str) -> DesktopStartRequest {
        DesktopStartRequest { provider: provider.into(), cwd: cwd.into(), ..Default::default() }
    }

    #[test]
    fn a_session_is_planned_by_the_starter_spawned_and_its_folder_remembered() {
        let r = rig();
        let remembered = RefCellVec::default();
        let res = r
            .service()
            .start_session(&DesktopStartRequest { name: "fix it".into(), ..request(" Claude ", &r.work) }, &flags(), Some(&|f| remembered.push(f)))
            .unwrap()
            .unwrap();
        let plan = r.rec.only_plan();
        assert_eq!(plan.command, "plan(Claude|false|fix it|--claude-flag)");
        assert_eq!(remembered.take(), vec![r.work.clone()]);
        assert_eq!(res, HostLaunchResult { host_id: "new1".into(), port: 40001, token: "TOK".into(), kind: String::new(), provider: "Claude".into() });
    }

    #[test]
    fn a_blank_folder_is_not_remembered_and_nothing_planned_starts_nothing() {
        let r = rig();
        let remembered = RefCellVec::default();
        r.service().start_session(&request("Shell", ""), &flags(), Some(&|f| remembered.push(f))).unwrap();
        assert!(remembered.take().is_empty());
        let none = DesktopActions::new(ActionHooks { plan_start: Arc::new(|_, _| Ok(None)), ..r.hooks() });
        assert_eq!(none.start_session(&request("Gemini", &r.work), &flags(), Some(&|f| remembered.push(f))).unwrap(), None);
        assert_eq!(r.rec.spawned().len(), 1);
        assert!(remembered.take().is_empty());
    }

    #[test]
    fn a_missing_cli_is_an_error_not_a_session() {
        let r = rig();
        let svc = DesktopActions::new(ActionHooks { plan_start: Arc::new(|_, _| Err("claude.exe was not found".into())), ..r.hooks() });
        let err = svc.start_session(&request("Claude", &r.work), &flags(), None).unwrap_err();
        assert!(err.message().contains("claude.exe"));
        assert!(r.rec.spawned().is_empty());
    }

    #[test]
    fn a_named_account_runs_its_launcher_with_the_same_flags_and_records_the_profile() {
        let r = rig();
        let req = DesktopStartRequest { profile: "work".into(), model: "m".into(), ..request("Claude", &r.work) };
        r.service().start_session(&req, &flags(), None).unwrap().unwrap();
        let plan = r.rec.only_plan();
        assert_eq!((plan.profile.as_str(), plan.provider.as_str(), plan.title.as_deref()), ("work", "Claude", None));
        assert!(SESSION_ID.is_match(&plan.session_id));
        assert_eq!(plan.command, format!(r"new_claude({}|-|--claude-flag|m||C:\accounts\work\claude.cmd)", plan.session_id));
    }

    #[test]
    fn a_named_account_that_is_gone_or_asked_for_as_a_chat_never_falls_back_to_the_default_login() {
        let r = rig();
        let svc = DesktopActions::new(ActionHooks { accounts_root: String::new(), ..r.hooks() });
        let gone = DesktopActions::new(ActionHooks { commands: Arc::new(FakeCommands { no_launcher: true, ..Default::default() }), ..r.hooks() });
        assert!(gone.start_session(&DesktopStartRequest { profile: "gone".into(), ..request("Claude", &r.work) }, &flags(), None).unwrap_err().message().contains("No launcher"));
        assert!(svc.start_session(&DesktopStartRequest { profile: "work".into(), chat: true, ..request("Claude", &r.work) }, &flags(), None).is_err());
        assert!(svc.start_session(&DesktopStartRequest { profile: "work".into(), ..request("Codex", &r.work) }, &flags(), None).is_err());
        let missing = r.dir.path().join("missing").to_string_lossy().into_owned();
        assert_eq!(svc.start_session(&DesktopStartRequest { profile: "work".into(), ..request("Claude", &missing) }, &flags(), None).unwrap(), None);
        assert!(r.rec.spawned().is_empty());
    }

    #[test]
    fn the_heretic_profile_starts_through_the_starter_as_heretic_and_only_for_claude() {
        let r = rig();
        let svc = r.service();
        svc.start_session(&DesktopStartRequest { profile: "heretic".into(), chat: true, ..request("Claude", &r.work) }, &flags(), None).unwrap();
        assert_eq!(r.rec.only_plan().command, "plan(Heretic|true||--claude-flag)");
        assert!(svc.start_session(&DesktopStartRequest { profile: "heretic".into(), ..request("Codex", &r.work) }, &flags(), None).unwrap_err().message().contains("for Claude sessions only"));
        svc.start_session(&DesktopStartRequest { profile: "heretic".into(), ..request("heretic", &r.work) }, &flags(), None).unwrap();
        assert_eq!(r.rec.spawned().len(), 2);
    }

    #[derive(Default)]
    struct RefCellVec(Mutex<Vec<String>>);

    impl RefCellVec {
        fn push(&self, s: &str) {
            self.0.lock().unwrap().push(s.to_string());
        }
        fn take(&self) -> Vec<String> {
            std::mem::take(&mut *self.0.lock().unwrap())
        }
    }

    // ---------------- restart_session_async ----------------

    #[tokio::test]
    async fn a_restart_kills_waits_spawns_the_resumed_session_then_forgets_the_old_host() {
        let r = rig();
        let reloads = Arc::new(Mutex::new(0));
        let rl = reloads.clone();
        let svc = DesktopActions::new(ActionHooks {
            reload_host: Arc::new(move |h| {
                let mut n = rl.lock().unwrap();
                *n += 1;
                (*n < 3).then(|| HostRecord { id: h.id.clone(), host_pid: 1, ..Default::default() })
            }),
            host_alive: Arc::new(|_| true),
            ..r.hooks()
        });
        let res = svc.restart_session_async(&r.live_host("Claude", "", ID), None, &flags(), None).await.unwrap();
        assert_eq!(r.rec.calls(), vec!["kill:old", "spawn", "forget-host:old"]);
        assert_eq!(*reloads.lock().unwrap(), 3);
        let plan = r.rec.only_plan();
        assert_eq!(plan.session_id, ID);
        assert_eq!(plan.command, format!("resume_claude({ID}|--claude-flag|)"));
        assert_eq!((plan.cwd.as_str(), plan.title.as_deref()), (r.work.as_str(), Some("named")));
        assert_eq!(
            res,
            HostRestartResult { old_host_id: "old".into(), new_host_id: "new1".into(), port: 40001, token: "TOK".into(), kind: String::new(), provider: "Claude".into() }
        );
        assert!(!svc.is_restarting("old"));
    }

    #[tokio::test]
    async fn the_live_session_id_and_transcript_win_over_the_host_record() {
        let r = rig();
        let moved = "1c9f0d2e-6b64-4f1c-8b1b-4a3a9b7a2e22";
        let asked = Arc::new(Mutex::new(String::new()));
        let a = asked.clone();
        let svc = DesktopActions::new(ActionHooks {
            can_resume: Arc::new(move |path, _| {
                *a.lock().unwrap() = path.to_string();
                false
            }),
            commands: Arc::new(FakeCommands { carried_name: Some("carried".into()), ..Default::default() }),
            ..r.hooks()
        });
        let info = SessionInfo { session_id: moved.into(), transcript_path: r"C:\t\moved.jsonl".into(), ..Default::default() };
        svc.restart_session_async(&r.live_host("Claude", "", ID), Some(&info), &flags(), None).await.unwrap();
        assert_eq!(*asked.lock().unwrap(), r"C:\t\moved.jsonl");
        let plan = r.rec.only_plan();
        assert_eq!(plan.session_id, moved);
        assert_eq!(plan.command, format!("new_claude({moved}|\"carried\"|--claude-flag|||)"));
    }

    #[tokio::test]
    async fn an_exited_host_is_not_killed_again() {
        let r = rig();
        let host = HostRecord { exit_code: Some(0), ..r.live_host("Claude", "", ID) };
        r.service().restart_session_async(&host, None, &flags(), None).await.unwrap();
        assert_eq!(r.rec.calls(), vec!["spawn", "forget-host:old"]);
    }

    #[tokio::test]
    async fn a_codex_restart_updates_codex_first_and_goes_on_when_the_update_fails() {
        let r = rig();
        let rec = r.rec.clone();
        let svc = DesktopActions::new(ActionHooks {
            ensure_codex_current: Arc::new(move || {
                rec.call("codex-update");
                Box::pin(async { false })
            }),
            ..r.hooks()
        });
        let res = svc.restart_session_async(&r.live_host("Codex", "", ID), None, &flags(), None).await.unwrap();
        assert_eq!(r.rec.calls(), vec!["codex-update", "kill:old", "spawn", "forget-host:old"]);
        assert_eq!(r.rec.only_plan().command, format!("resume_codex({ID}|--codex-flag)"));
        assert_eq!(res.provider, "Codex");
    }

    #[tokio::test]
    async fn a_chat_comes_back_as_a_chat_on_its_model_mode_and_effort() {
        let r = rig();
        let host = HostRecord {
            model: "claude-opus-5".into(),
            permission_mode: "plan".into(),
            effort: "high".into(),
            ..r.live_host("Claude", CHAT_KIND, ID)
        };
        r.service().restart_session_async(&host, None, &flags(), None).await.unwrap();
        let plan = r.rec.only_plan();
        assert_eq!(plan.kind, CHAT_KIND);
        assert_eq!(plan.command, format!("resume_claude_chat({ID}|--claude-flag|claude-opus-5)"));
        assert_eq!(plan.restore, Some(ChatRestore { mode: "plan".into(), effort: "high".into(), model: "claude-opus-5".into() }));
    }

    #[tokio::test]
    async fn a_translated_chat_restarts_its_agent_server_under_the_same_session() {
        for provider in ["Agy", "Codex", "OpenCode"] {
            let r = rig();
            r.service().restart_session_async(&r.live_host(provider, CHAT_KIND, ID), None, &flags(), None).await.unwrap();
            let plan = r.rec.only_plan();
            assert_eq!(plan.command, format!("translated({provider})"));
            assert_eq!((plan.session_id.as_str(), plan.provider.as_str()), (ID, provider));
        }
    }

    #[tokio::test]
    async fn an_agy_terminal_resumes_its_conversation() {
        let r = rig();
        r.service().restart_session_async(&r.live_host("Agy", "", ID), None, &flags(), None).await.unwrap();
        assert_eq!(r.rec.only_plan().command, format!("resume_agy({ID}|--agy-default)"));
    }

    #[tokio::test]
    async fn a_wrapper_session_restarts_on_its_wrapper() {
        let r = rig();
        let host = HostRecord { profile: "heretic".into(), ..r.live_host("Claude", "", ID) };
        r.service().restart_session_async(&host, None, &flags(), None).await.unwrap();
        assert_eq!(r.rec.only_plan().command, format!("wrapper(heretic|{ID}|true|false|-)"));
    }

    #[tokio::test]
    async fn a_shell_restarts_as_a_fresh_shell_in_its_folder() {
        let r = rig();
        let host = HostRecord { title: "Terminal".into(), ..r.live_host("Shell", "", "") };
        let res = r.service().restart_session_async(&host, None, &flags(), None).await.unwrap();
        let plan = r.rec.only_plan();
        assert_eq!((plan.provider.as_str(), plan.command.as_str(), plan.session_id.as_str(), plan.cwd.as_str()), ("Shell", "", "", r.work.as_str()));
        assert_eq!(res.old_host_id, "old");
        let untitled = HostRecord { title: String::new(), ..r.live_host("Shell", "", "") };
        r.service().restart_session_async(&untitled, None, &flags(), None).await.unwrap();
        assert_eq!(r.rec.spawned()[1].title.as_deref(), Some("Terminal"));
    }

    #[tokio::test]
    async fn a_session_with_no_id_or_an_unknown_provider_is_refused_before_anything_is_killed() {
        let r = rig();
        assert!(r.service().restart_session_async(&r.live_host("Agy", CHAT_KIND, ""), None, &flags(), None).await.is_err());
        assert!(r.service().restart_session_async(&r.live_host("Gemini", "", ID), None, &flags(), None).await.is_err());
        assert!(r.rec.calls().is_empty());
    }

    #[tokio::test]
    async fn a_failed_spawn_leaves_the_old_record_in_place() {
        let r = rig();
        let svc = DesktopActions::new(ActionHooks { spawn: Arc::new(|_| Err("host did not start".into())), ..r.hooks() });
        assert!(svc.restart_session_async(&r.live_host("Claude", "", ID), None, &flags(), None).await.is_err());
        assert!(!r.rec.calls().iter().any(|c| c.starts_with("forget-host")));
        assert!(!svc.is_restarting("old"));
    }

    #[tokio::test]
    async fn a_spawn_override_gets_the_built_command_and_replaces_the_default_spawn() {
        let r = rig();
        let given = Arc::new(Mutex::new(String::new()));
        let (g, rec) = (given.clone(), r.rec.clone());
        let start = move |cmd: &str| {
            *g.lock().unwrap() = cmd.to_string();
            rec.call("override");
            Some(HostRecord { id: "ovr".into(), port: 9, token: "T".into(), provider: "Codex".into(), ..Default::default() })
        };
        let res = r.service().restart_session_async(&r.live_host("Codex", "", ID), None, &flags(), Some(&start)).await.unwrap();
        assert_eq!(*given.lock().unwrap(), format!("resume_codex({ID}|--codex-flag)"));
        assert!(r.rec.spawned().is_empty());
        assert_eq!(r.rec.calls(), vec!["codex-update", "kill:old", "override", "forget-host:old"]);
        assert_eq!(res, HostRestartResult { old_host_id: "old".into(), new_host_id: "ovr".into(), port: 9, token: "T".into(), kind: String::new(), provider: "Codex".into() });
    }

    #[tokio::test]
    async fn a_spawn_override_that_starts_nothing_leaves_the_old_record_in_place() {
        let r = rig();
        let err = r.service().restart_session_async(&r.live_host("Claude", "", ID), None, &flags(), Some(&|_: &str| None)).await.unwrap_err();
        assert_eq!(err.message(), "The replacement host did not start.");
        assert!(!r.rec.calls().iter().any(|c| c.starts_with("forget-host")));
    }

    #[tokio::test]
    async fn a_second_restart_of_the_same_host_is_refused_while_the_first_runs() {
        let r = rig();
        let (tx, rx) = tokio::sync::oneshot::channel::<bool>();
        let gate = Arc::new(Mutex::new(Some(rx)));
        let svc = DesktopActions::new(ActionHooks {
            ensure_codex_current: Arc::new(move || {
                let rx = gate.lock().unwrap().take();
                Box::pin(async move {
                    match rx {
                        Some(rx) => rx.await.unwrap_or(false),
                        None => true,
                    }
                })
            }),
            ..r.hooks()
        });
        let host = r.live_host("Codex", "", ID);
        let settings = flags();
        let mut first = Box::pin(svc.restart_session_async(&host, None, &settings, None));
        let pending = std::future::poll_fn(|cx| Poll::Ready(first.as_mut().poll(cx).is_pending())).await;
        assert!(pending);
        assert!(svc.is_restarting("old"));
        assert_eq!(svc.restart_session_async(&host, None, &settings, None).await.unwrap_err().message(), "That session is already restarting.");
        tx.send(true).unwrap();
        first.await.unwrap();
        assert_eq!(r.rec.spawned().len(), 1);
        svc.restart_session_async(&host, None, &settings, None).await.unwrap();
        assert_eq!(r.rec.spawned().len(), 2);
    }

    // ---------------- end / remove ----------------

    #[test]
    fn ending_a_session_forgets_its_live_id_and_kills_its_host() {
        let r = rig();
        r.service().end_session(&r.live_host("Claude", "", ID), Some("live-id"));
        assert_eq!(r.rec.calls(), vec!["forget-session:live-id", "kill:old"]);
    }

    #[test]
    fn ending_an_exited_host_forgets_the_session_and_its_record() {
        let r = rig();
        let host = HostRecord { exit_code: Some(1), ..r.live_host("Claude", "", ID) };
        r.service().end_session(&host, None);
        assert_eq!(r.rec.calls(), vec![format!("forget-session:{ID}"), "forget-host:old".into()]);
    }

    #[test]
    fn forgetting_an_exited_host_drops_its_session_and_its_record() {
        let r = rig();
        r.service().forget_exited_host(&r.live_host("Claude", "", ID), Some(""));
        assert_eq!(r.rec.calls(), vec![format!("forget-session:{ID}"), "forget-host:old".into()]);
    }

    // ---------------- adopt_external ----------------

    fn adopt(session_id: &str, pid: i32, provider: &str, cwd: &str, name: &str) -> AdoptRequest {
        AdoptRequest { session_id: session_id.into(), pid, provider: provider.into(), cwd: cwd.into(), name: name.into(), ..Default::default() }
    }

    #[test]
    fn adopting_kills_the_external_tree_before_resuming_it_in_a_host() {
        let r = rig();
        let res = r.service().adopt_external(&adopt(ID, 4242, "Claude", &r.work, "outside"), &flags()).unwrap();
        assert_eq!(r.rec.calls(), vec!["kill-tree:4242", "spawn"]);
        let plan = r.rec.only_plan();
        assert_eq!(plan.command, format!("resume_claude({ID}|--claude-flag|)"));
        assert_eq!((plan.provider.as_str(), plan.cwd.as_str(), plan.title.as_deref(), plan.kind.as_str()), ("Claude", r.work.as_str(), Some("outside"), ""));
        assert_eq!(res.host_id, "new1");
    }

    #[test]
    fn adopting_a_claude_session_with_no_conversation_on_disk_kills_nothing() {
        let r = rig();
        let svc = DesktopActions::new(ActionHooks { has_transcript: Arc::new(|_, _, _, _| false), ..r.hooks() });
        let err = svc.adopt_external(&adopt(ID, 4242, "Claude", &r.work, ""), &flags()).unwrap_err();
        assert!(err.message().contains("nothing to resume"));
        assert!(err.message().contains(ID));
        assert!(r.rec.calls().is_empty());
    }

    #[test]
    fn adopting_a_codex_thread_resumes_it_with_the_codex_flags() {
        let r = rig();
        let svc = DesktopActions::new(ActionHooks { has_transcript: Arc::new(|_, _, _, _| false), ..r.hooks() });
        svc.adopt_external(&adopt(ID, 7, "Codex", &r.work, ""), &flags()).unwrap();
        assert_eq!(r.rec.calls(), vec!["kill-tree:7", "spawn"]);
        assert_eq!(r.rec.only_plan().command, format!("resume_codex({ID}|--codex-flag)"));
    }

    #[test]
    fn adopting_a_translated_chat_restores_codex_by_the_deck_flags() {
        let r = rig();
        let req = AdoptRequest { chat: true, ..adopt(ID, 7, "Codex", "", "") };
        r.service().adopt_external(&req, &flags()).unwrap();
        let plan = r.rec.only_plan();
        assert_eq!((plan.command.as_str(), plan.kind.as_str(), plan.cwd.as_str()), ("translated(Codex)", CHAT_KIND, r.work.as_str()));
        assert_eq!(plan.restore, Some(ChatRestore { mode: "default".into(), ..Default::default() }));
    }

    #[test]
    fn a_session_found_in_a_wrappers_folder_comes_back_on_that_wrapper() {
        let r = rig();
        let svc = DesktopActions::new(ActionHooks {
            has_transcript: Arc::new(|_, _, _, dir| dir == r"D:\heretic"),
            wrapper_config_dirs: Arc::new(|| vec![r"D:\other".into(), r"D:\heretic".into()]),
            profile_of_config_dir: Arc::new(|dir| if dir == r"D:\heretic" { "heretic".into() } else { String::new() }),
            ..r.hooks()
        });
        svc.adopt_external(&adopt(ID, 9, "Claude", &r.work, ""), &flags()).unwrap();
        let plan = r.rec.only_plan();
        assert_eq!(plan.profile, "heretic");
        assert_eq!(plan.command, format!("wrapper(heretic|{ID}|true|false|\"\")"));
    }

    #[test]
    fn a_kill_that_fails_starts_nothing() {
        let r = rig();
        let svc = DesktopActions::new(ActionHooks { kill_process_tree: Arc::new(|_| Err("no such process".into())), ..r.hooks() });
        let err = svc.adopt_external(&adopt(ID, 5, "Codex", &r.work, ""), &flags()).unwrap_err();
        assert!(err.message().contains("Could not stop the external session"));
        assert!(r.rec.spawned().is_empty());
    }

    #[test]
    fn an_adopt_request_that_cannot_be_right_kills_nothing() {
        let braced = format!("{{{ID}}}");
        let parens = format!("({ID})");
        for (session_id, pid, provider) in [
            ("not-an-id; calc", 5, "Codex"),
            (braced.as_str(), 5, "Codex"),
            (parens.as_str(), 5, "Codex"),
            ("0b6f1c1e5a534e0b9a0a3f2f8a6f1d11", 5, "Codex"),
            (ID, 0, "Codex"),
            (ID, 5, "Gemini"),
            (ID, 5, "OpenCode"),
        ] {
            let r = rig();
            assert!(r.service().adopt_external(&adopt(session_id, pid, provider, &r.work, ""), &flags()).is_err(), "{session_id} {pid} {provider}");
            assert!(r.rec.calls().is_empty());
        }
    }

    // ---------------- spawn_mcp_auth ----------------

    #[test]
    fn the_mcp_login_is_an_agy_terminal_in_the_chats_folder_that_opens_mcp() {
        let r = rig();
        let res = r.service().spawn_mcp_auth(&r.live_host("Agy", CHAT_KIND, ID), " github ").unwrap();
        let plan = r.rec.only_plan();
        assert_eq!(
            (plan.provider.as_str(), plan.session_id.as_str(), plan.cwd.as_str(), plan.title.as_deref(), plan.prompt.as_str(), plan.kind.as_str()),
            ("Agy", "", r.work.as_str(), Some("AGY /mcp (github)"), "/mcp", "")
        );
        assert_eq!(plan.command, "new_agy(--agy-default)");
        assert_eq!(res, HostLaunchResult { host_id: "new1".into(), port: 40001, token: "TOK".into(), kind: String::new(), provider: "Agy".into() });
    }

    #[test]
    fn the_mcp_login_with_no_server_or_folder_is_plain_and_at_home() {
        let r = rig();
        let host = HostRecord { cwd: String::new(), ..r.live_host("Agy", CHAT_KIND, ID) };
        r.service().spawn_mcp_auth(&host, "").unwrap();
        let plan = r.rec.only_plan();
        assert_eq!((plan.title.as_deref(), plan.cwd.as_str()), (Some("AGY /mcp"), r.work.as_str()));
    }

    // ---------------- focus ----------------

    #[test]
    fn focusing_hands_the_session_to_the_window_activator() {
        let r = rig();
        let seen = Arc::new(Mutex::new(None));
        let s = seen.clone();
        let svc = DesktopActions::new(ActionHooks {
            activate: Arc::new(move |info| {
                *s.lock().unwrap() = Some((info.pid, info.session_id.clone(), info.cwd.clone()));
                Ok(true)
            }),
            ..r.hooks()
        });
        assert!(svc.focus_external(321, ID, &r.work));
        assert_eq!(seen.lock().unwrap().clone(), Some((321, ID.to_string(), r.work.clone())));
        assert!(!svc.focus_external(0, ID, &r.work));
        let failing = DesktopActions::new(ActionHooks { activate: Arc::new(|_| Err("boom".into())), ..r.hooks() });
        assert!(!failing.focus_external(1, ID, &r.work));
    }

    // ---------------- profiles ----------------

    #[test]
    fn profiles_list_the_accounts_and_say_whether_heretic_is_there() {
        let r = rig();
        let scripts: Vec<(&str, Option<&str>)> = vec![
            ("alpha", Some("& claude @args\r\n")),
            ("double", Some("$env:CLAUDE_CONFIG_DIR = \"C:\\accounts\\double\\home\" ;\r\n")),
            ("relative", Some("$env:CLAUDE_CONFIG_DIR = 'home'\r\n")),
            ("twice", Some("$env:CLAUDE_CONFIG_DIR = 'C:\\a'\r\n$env:CLAUDE_CONFIG_DIR = 'C:\\b'\r\n")),
            ("unreadable", None),
            ("work", Some("$env:CLAUDE_CONFIG_DIR = 'C:\\accounts\\work\\home'\r\n& claude @args\r\n")),
        ];
        let listed: Vec<ProfileScript> = scripts.iter().map(|(n, _)| ProfileScript { name: (*n).into(), script_path: format!("{n}.ps1") }).collect();
        let bodies: HashMap<String, Option<String>> = scripts.iter().map(|(n, b)| (format!("{n}.ps1"), b.map(str::to_string))).collect();
        let svc = DesktopActions::new(ActionHooks {
            heretic_available: Arc::new(|| true),
            discover_profiles: Arc::new(move |root| {
                assert_eq!(root, r"C:\accounts");
                listed.clone()
            }),
            read_script: Arc::new(move |p| bodies.get(p).cloned().flatten().ok_or_else(|| std::io::Error::other("denied"))),
            ..r.hooks()
        });
        let res = svc.list_profiles();
        assert!(res.heretic_available);
        let dto = |n: &str, d: &str| ClaudeProfileDto { name: n.into(), config_dir: d.into(), label: n.into() };
        assert_eq!(
            res.accounts,
            vec![
                dto("alpha", ""),
                dto("double", r"C:\accounts\double\home"),
                dto("relative", ""),
                dto("twice", ""),
                dto("unreadable", ""),
                dto("work", r"C:\accounts\work\home"),
            ]
        );
        assert!(!r.service().list_profiles().heretic_available);
    }

    // ---------------- firewall ----------------

    #[test]
    fn the_firewall_command_is_the_settings_windows_elevated_rule() {
        for port in [1, 7420, 65535] {
            let spec = build_firewall_command(port).unwrap();
            assert_eq!((spec.file_name.as_str(), spec.use_shell_execute, spec.verb.as_str()), ("powershell.exe", true, "runas"));
            let prefix = "-NoProfile -WindowStyle Hidden -EncodedCommand ";
            assert!(spec.arguments.starts_with(prefix));
            let bytes = base64::engine::general_purpose::STANDARD.decode(&spec.arguments[prefix.len()..]).unwrap();
            let units: Vec<u16> = bytes.chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
            assert_eq!(
                String::from_utf16(&units).unwrap(),
                format!("netsh advfirewall firewall delete rule name=\"SessionDeck gateway\" ; netsh advfirewall firewall add rule name=\"SessionDeck gateway\" dir=in action=allow protocol=TCP localport={port} profile=private")
            );
        }
    }

    #[test]
    fn a_port_out_of_range_is_refused_and_nothing_is_launched() {
        for port in [0, -1, 65536] {
            let r = rig();
            assert!(build_firewall_command(port).is_err());
            let res = r.service().allow_firewall(port);
            assert!(!res.ok);
            assert!(!res.error.is_empty());
            assert!(r.rec.launched.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn allowing_the_firewall_launches_it_and_a_declined_prompt_is_not_ok() {
        let r = rig();
        assert_eq!(r.service().allow_firewall(7420), FirewallResult { ok: true, error: String::new() });
        assert_eq!(r.rec.launched.lock().unwrap()[0].verb, "runas");
        let declined = DesktopActions::new(ActionHooks { launch: Arc::new(|_| Err("The operation was canceled by the user.".into())), ..r.hooks() });
        let res = declined.allow_firewall(7420);
        assert!(!res.ok);
        assert!(res.error.starts_with("Firewall rule not added: "));
    }

    // ---------------- hibernate / wake ----------------

    #[tokio::test]
    async fn hibernating_captures_scrollback_kills_the_live_host_and_writes_a_dormant_record() {
        let r = rig();
        let saved_chat: Arc<Mutex<Vec<(String, Vec<u8>)>>> = Arc::default();
        let written: Arc<Mutex<Vec<HostRecord>>> = Arc::default();
        let (sc, wr) = (saved_chat.clone(), written.clone());
        let svc = DesktopActions::new(ActionHooks {
            capture_chat_snapshot: Arc::new(|_| Box::pin(async { Some(b"{\"type\":\"user\"}\n".to_vec()) })),
            save_hibernated_chat: Arc::new(move |id, bytes| {
                sc.lock().unwrap().push((id.to_string(), bytes.to_vec()));
                true
            }),
            write_hibernated_host: Arc::new(move |host, _| {
                wr.lock().unwrap().push(host.clone());
                Ok(host.clone())
            }),
            ..r.hooks()
        });

        let host = r.live_host("Agy", CHAT_KIND, ID);
        let info = SessionInfo { session_id: ID.into(), model: "gemini-4-neon".into(), effort: "high".into(), ..Default::default() };
        svc.hibernate_session_async(&host, Some(&info)).await.unwrap();

        assert_eq!(r.rec.calls(), vec!["kill:old"]);
        assert_eq!(saved_chat.lock().unwrap().len(), 1);
        assert_eq!(saved_chat.lock().unwrap()[0].0, "old");
        let persisted = written.lock().unwrap();
        assert_eq!(persisted.len(), 1);
        assert_eq!((persisted[0].id.as_str(), persisted[0].model.as_str(), persisted[0].effort.as_str()), ("old", "gemini-4-neon", "high"));

        // Non-chat and exited hosts are refused.
        let term = r.live_host("Claude", "", ID);
        assert!(svc.hibernate_session_async(&term, None).await.is_err());
        let exited = HostRecord { exit_code: Some(0), ..host.clone() };
        assert!(svc.hibernate_session_async(&exited, None).await.is_err());
        // Already hibernated is a no-op.
        let asleep = HostRecord { hibernated: true, ..host };
        svc.hibernate_session_async(&asleep, None).await.unwrap();
        assert_eq!(r.rec.calls(), vec!["kill:old"]);
    }

    #[tokio::test]
    async fn waking_a_hibernated_chat_spawns_with_the_queued_prompt_and_forgets_the_dormant_record() {
        let r = rig();
        let asleep = HostRecord { hibernated: true, port: 0, token: String::new(), host_pid: 0, ..r.live_host("Agy", CHAT_KIND, ID) };
        let res = r.service().wake_session_async(&asleep, None, &flags(), "continue please").await.unwrap();
        assert_eq!(res.old_host_id, "old");
        assert_eq!(res.new_host_id, "new1");
        assert_eq!(r.rec.calls(), vec!["spawn", "forget-host:old"]);
        let plan = r.rec.only_plan();
        assert_eq!((plan.provider.as_str(), plan.session_id.as_str(), plan.kind.as_str(), plan.prompt.as_str()), ("Agy", ID, CHAT_KIND, "continue please"));

        // Ending a hibernated host forgets without killing a live process.
        let r2 = rig();
        r2.service().end_session(&asleep, None);
        assert_eq!(r2.rec.calls(), vec![format!("forget-session:{ID}"), "forget-host:old".into()]);
    }

    #[tokio::test]
    async fn waking_a_reboot_restored_claude_chat_without_transcript_path_still_resumes_from_disk() {
        let r = rig();
        let asleep = HostRecord {
            hibernated: true,
            port: 0,
            token: String::new(),
            host_pid: 0,
            transcript_path: String::new(),
            ..r.live_host("Claude", CHAT_KIND, ID)
        };
        let svc = DesktopActions::new(ActionHooks {
            can_resume: Arc::new(|p, _| !p.is_empty()),
            has_transcript: Arc::new(|sid, _, chat, _| sid == ID && chat),
            ..r.hooks()
        });
        svc.wake_session_async(&asleep, None, &flags(), "").await.unwrap();
        assert!(
            r.rec.only_plan().command.starts_with("resume_claude_chat("),
            "must use --resume even when reboot-restored HostRecord.transcript_path was empty: {}",
            r.rec.only_plan().command
        );
    }

    #[tokio::test]
    async fn hibernating_refuses_busy_or_unkillable_hosts_and_never_clobbers_a_live_record() {
        let r = rig();
        let mut busy = r.live_host("Agy", CHAT_KIND, ID);
        busy.agent_status = "busy".into();
        assert!(r.service().hibernate_session_async(&busy, None).await.is_err());

        let mut pending = r.live_host("Agy", CHAT_KIND, ID);
        pending.pending = true;
        assert!(r.service().hibernate_session_async(&pending, None).await.is_err());

        let idle = r.live_host("Agy", CHAT_KIND, ID);
        let sub_info = SessionInfo { session_id: ID.into(), subagents_active: 1, ..Default::default() };
        assert!(r.service().hibernate_session_async(&idle, Some(&sub_info)).await.is_err());

        // If host_alive stays true even after fallback tree kill, refuse and remove cached snapshot without writing dormant record.
        let removed: Arc<Mutex<Vec<String>>> = Arc::default();
        let written: Arc<Mutex<Vec<HostRecord>>> = Arc::default();
        let (rm, wr) = (removed.clone(), written.clone());
        let mut stubborn = r.live_host("Agy", CHAT_KIND, ID);
        stubborn.host_pid = 4242;
        let svc = DesktopActions::new(ActionHooks {
            host_alive: Arc::new(|_| true),
            capture_chat_snapshot: Arc::new(|_| Box::pin(async { Some(b"{}\n".to_vec()) })),
            save_hibernated_chat: Arc::new(|_, _| true),
            remove_hibernated_chat: Arc::new(move |id| rm.lock().unwrap().push(id.to_string())),
            write_hibernated_host: Arc::new(move |h, _| {
                wr.lock().unwrap().push(h.clone());
                Ok(h.clone())
            }),
            ..r.hooks()
        });
        assert!(svc.hibernate_session_async(&stubborn, None).await.is_err());
        assert!(r.rec.calls().contains(&"kill-tree:4242".to_string()), "falls back to process-tree kill");
        assert!(written.lock().unwrap().is_empty(), "must never overwrite live host record while process is still alive");
        assert_eq!(*removed.lock().unwrap(), vec!["old"]);
    }
}
