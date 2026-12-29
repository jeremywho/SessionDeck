//! Sessions lost to a reboot or a crash (`Daemon/OrphanRestore.cs`): saved in
//! `active-sessions.json`, seen within the last week, and live nowhere now. The daemon brings them
//! back through here, so the rules that keep a live session from being started twice are written
//! once.
//!
//! Every launch command is built by a [`SessionCommands`] the caller hands in (the port of
//! `HostManager`'s builders and `ClaudeProfiles`), so this module starts nothing and reads no CLI's
//! files on its own.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::Duration;
use sd_host::HostRecord;
use sd_host::chat_frames::CHAT_KIND;
use sd_protocol::Settings;

use crate::phone_end_store::Ended;
use crate::types::{ChatRestore, SavedSession, SessionProvider, StartPlan};

/// A week, not a day: a machine can sit wedged or powered off well past 24 hours.
pub const WINDOW: Duration = Duration::days(7);

/// Set to `1` to keep the daemon from resuming anything at startup.
pub const DISABLE_VARIABLE: &str = "SD_NO_AUTO_RESUME";

/// How long a resume waits for another deck that holds the resume lock.
pub const RESUME_LOCK_WAIT_MS: u32 = 30_000;

/// The command lines a session is started or resumed with (`HostManager`'s builders and the parts
/// of `ClaudeProfiles` they need). A builder that cannot build (a CLI that is not installed, a
/// wrapper that cannot be resolved) says why.
pub trait SessionCommands: Send + Sync {
    /// `HostManager.TranslatedChatCommand`: the agent a non-Claude chat runs on.
    fn translated_chat_command(&self, provider: SessionProvider) -> Result<String, String>;
    fn resume_codex_command(&self, session_id: &str, flags: &str) -> Result<String, String>;
    fn resume_agy_command(&self, session_id: &str, flags: &str) -> Result<String, String>;
    fn new_agy_command(&self, flags: &str) -> Result<String, String>;
    /// `HostManager.AgyDefaultFlags`.
    fn agy_default_flags(&self) -> String;
    /// `HostManager.CodexChatMode`: ask first, or full access, from the deck's Codex flags.
    fn codex_chat_mode(&self, codex_flags: &str) -> String;
    fn resume_claude_command(&self, session_id: &str, flags: &str, launcher: &str) -> Result<String, String>;
    fn new_claude_command(&self, session_id: &str, name: Option<&str>, flags: &str, model: &str, effort: &str, launcher: &str) -> Result<String, String>;
    fn resume_claude_chat_command(&self, session_id: &str, flags: &str, model: &str) -> Result<String, String>;
    fn new_claude_chat_command(&self, session_id: &str, name: Option<&str>, flags: &str, model: &str) -> Result<String, String>;
    /// `HostManager.WrapperCommand(ClaudeProfiles.Require(profile), …)`.
    fn wrapper_command(&self, profile: &str, session_id: &str, resume: bool, chat: bool, name: Option<&str>) -> Result<String, String>;
    /// `ClaudeProfiles.IsWrapper`.
    fn is_wrapper(&self, profile: &str) -> bool;
    /// `ClaudeProfiles.CommandFor`: the account's launcher, or empty for the default login (or none found).
    fn command_for(&self, profile: &str, accounts_root: Option<&str>) -> String;
    /// `ClaudeProfiles.ConfigDirFor`: empty for the CLI's own folder.
    fn config_dir_for(&self, profile: &str) -> String;
    /// `HostManager.NameCarried`: the name a restart that starts fresh hands on.
    fn name_carried(&self, host: &HostRecord) -> Option<String>;
}

/// The saved sessions to resume: seen since `now_ms` less [`WINDOW`], in neither `live_ids` nor,
/// for Codex, a thread some process holds open, and not ended from a phone (`ended_at`, by session
/// id) since they were last seen. Ids compare without regard to case.
pub fn compute_orphaned(
    saved: &[SavedSession],
    live_ids: &HashSet<String>,
    codex_thread_live: &dyn Fn(&str) -> bool,
    now_ms: i64,
    ended_at: Option<&HashMap<String, i64>>,
) -> Vec<SavedSession> {
    let cutoff = now_ms - WINDOW.num_milliseconds();
    let live: HashSet<String> = live_ids.iter().map(|id| id.to_lowercase()).collect();
    let ended: Option<HashMap<String, i64>> = ended_at.map(|m| m.iter().map(|(k, v)| (k.to_lowercase(), *v)).collect());
    saved
        .iter()
        .filter(|s| !s.id.is_empty() && s.last_seen >= cutoff)
        .filter(|s| !live.contains(&s.id.to_lowercase()))
        .filter(|s| ended.as_ref().and_then(|m| m.get(&s.id.to_lowercase())).is_none_or(|&at| at < s.last_seen))
        .filter(|s| s.provider != SessionProvider::Codex || !codex_thread_live(&s.id))
        .cloned()
        .collect()
}

/// When a phone last ended each session (lower-cased id), from `phone-ended.json`.
pub fn ended_by_phone(ended: &BTreeMap<String, Ended>) -> HashMap<String, i64> {
    let mut at: HashMap<String, i64> = HashMap::new();
    for e in ended.values() {
        if e.session_id.is_empty() {
            continue;
        }
        let slot = at.entry(e.session_id.to_lowercase()).or_insert(0);
        *slot = (*slot).max(e.at_ms);
    }
    at
}

/// Every session id something running answers for (lower-cased): the scan, what each running host
/// owns, and what a pane fanned out to.
pub fn live_ids<'a>(
    scanned: impl IntoIterator<Item = &'a str>,
    hosted: impl IntoIterator<Item = &'a str>,
    children: impl IntoIterator<Item = &'a str>,
) -> HashSet<String> {
    scanned.into_iter().chain(hosted).chain(children).filter(|id| !id.is_empty()).map(str::to_lowercase).collect()
}

/// Every conversation some running pane's agy fanned out to, as the hosts recorded them.
pub fn child_conversations(running: &[HostRecord]) -> Vec<String> {
    let mut seen = HashSet::new();
    running
        .iter()
        .flat_map(|h| h.child_conversations.iter())
        .filter(|id| seen.insert(id.to_lowercase()))
        .cloned()
        .collect()
}

/// The session each running host owns: what it was told, and, for an agy pane, also what agy's own
/// log says its process opened (`agy_conversation`: `AgyScanner.AgyPidUnder` then
/// `ConversationFor`). Both, not either: a host from before the fan-out fix may be holding a child
/// agent's id at this instant, and restoring the pane's real conversation beside the live pane would
/// run two agys on one conversation.
pub fn hosted_conversations(running: &[HostRecord], agy_conversation: &dyn Fn(&HostRecord) -> Option<String>) -> Vec<String> {
    let mut ids = Vec::new();
    for h in running {
        if !h.session_id.is_empty() {
            ids.push(h.session_id.clone());
        }
        if !h.provider.eq_ignore_ascii_case("Agy") {
            continue;
        }
        if let Some(id) = agy_conversation(h)
            && !id.is_empty()
            && !id.eq_ignore_ascii_case(&h.session_id)
        {
            ids.push(id);
        }
    }
    ids
}

/// Whether an orphan chat session being brought back after a reboot/crash is already stale past the
/// configured idle hibernation threshold and should be restored directly in the hibernated state
/// (0 MB) instead of spawning an agent process on startup.
pub fn should_restore_hibernated(
    s: &SavedSession,
    settings: &Settings,
    now_ms: i64,
    can_resume: &dyn Fn(&SavedSession) -> bool,
) -> bool {
    if settings.hibernate_idle_hours <= 0 || s.kind != CHAT_KIND || s.id.is_empty() {
        return false;
    }
    let threshold_ms = i64::from(settings.hibernate_idle_hours.min(720)) * 3_600_000;
    let last_activity = if s.last_changed > 0 { s.last_changed } else { s.last_seen };
    let last_viewed = settings
        .read_at
        .as_ref()
        .and_then(|m| crate::read_ledger::get_ci(m, &s.id))
        .copied()
        .unwrap_or(0);
    let last_touched = last_activity.max(last_viewed);
    if last_touched <= 0 || now_ms - last_touched < threshold_ms {
        return false;
    }
    can_resume(s)
}

/// Builds a dormant `HostRecord` for a saved chat session restored directly into the hibernated
/// state after a reboot or crash.
pub fn hibernated_host_for(
    s: &SavedSession,
    settings: &Settings,
    home_dir: &str,
    commands: &dyn SessionCommands,
    transcript_path: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> HostRecord {
    let id: String = uuid::Uuid::new_v4().simple().to_string().chars().take(12).collect();
    let cwd = if s.cwd.trim().is_empty() { home_dir.to_string() } else { s.cwd.clone() };
    let status_at = (s.last_changed > 0)
        .then(|| chrono::DateTime::from_timestamp_millis(s.last_changed))
        .flatten()
        .or_else(|| (s.last_seen > 0).then(|| chrono::DateTime::from_timestamp_millis(s.last_seen)).flatten())
        .unwrap_or(now);
    let permission_mode = if s.provider == SessionProvider::Codex {
        commands.codex_chat_mode(&settings.codex_flags)
    } else {
        String::new()
    };
    HostRecord {
        id,
        session_id: s.id.clone(),
        provider: s.provider.to_string(),
        cwd,
        title: s.name.clone(),
        started_at: status_at,
        agent_status: "hibernated".into(),
        status_at: Some(status_at),
        transcript_path: transcript_path.to_string(),
        model: s.model.clone(),
        profile: s.profile.clone(),
        kind: CHAT_KIND.into(),
        chat_revision: sd_host::chat_stream::REVISION,
        permission_mode,
        protocol: HostRecord::CURRENT_PROTOCOL,
        hibernated: true,
        hibernated_at: Some(now),
        ..Default::default()
    }
}

/// The launch that brings a saved session back in a deck host: resumed when it has a transcript,
/// started fresh under its own id when nothing was ever said, as a chat when that is what it was,
/// and on its wrapper or not at all. `has_transcript(id, cwd, chat, config_dir)` is
/// `SessionScanner.HasTranscript`; `launcher_for(profile)` is `ClaudeProfiles.CommandFor`.
pub fn plan_resume(
    s: &SavedSession,
    settings: &Settings,
    home_dir: &str,
    commands: &dyn SessionCommands,
    has_transcript: &dyn Fn(&str, &str, bool, &str) -> bool,
    launcher_for: &dyn Fn(&str) -> String,
) -> Result<StartPlan, String> {
    let cwd = if s.cwd.trim().is_empty() { home_dir.to_string() } else { s.cwd.clone() };
    let chat = s.kind == CHAT_KIND;
    let translated = chat && s.provider != SessionProvider::Claude;
    let command = if translated {
        commands.translated_chat_command(s.provider)?
    } else {
        match s.provider {
            SessionProvider::Codex => commands.resume_codex_command(&s.id, &settings.codex_flags)?,
            SessionProvider::Agy => commands.resume_agy_command(&s.id, &commands.agy_default_flags())?,
            _ => {
                let transcript = has_transcript(&s.id, &cwd, chat, &commands.config_dir_for(&s.profile));
                claude_command(s, settings, chat, transcript, commands, launcher_for)?
            }
        }
    };
    // What a translated chat was set to is not saved with the session, only its model: a Codex chat
    // asks or not as the deck's Codex terminals do, and an ACP agent comes back in the mode it starts in.
    let restore = translated.then(|| ChatRestore {
        mode: if s.provider == SessionProvider::Codex { commands.codex_chat_mode(&settings.codex_flags) } else { String::new() },
        effort: String::new(),
        model: s.model.clone(),
    });
    Ok(StartPlan {
        session_id: s.id.clone(),
        provider: s.provider.to_string(),
        command,
        cwd,
        title: Some(s.name.clone()),
        prompt: String::new(),
        kind: if chat { CHAT_KIND.to_string() } else { String::new() },
        restore,
        profile: s.profile.clone(),
    })
}

fn claude_command(
    s: &SavedSession,
    settings: &Settings,
    chat: bool,
    has_transcript: bool,
    commands: &dyn SessionCommands,
    launcher_for: &dyn Fn(&str) -> String,
) -> Result<String, String> {
    // A wrapper's session comes back on the wrapper or not at all: plain claude would be another account and model.
    if commands.is_wrapper(&s.profile) {
        return commands.wrapper_command(&s.profile, &s.id, has_transcript, chat, Some(&s.name));
    }
    let flags = settings.resume_flags.as_str();
    if chat {
        return if has_transcript {
            commands.resume_claude_chat_command(&s.id, flags, "")
        } else {
            commands.new_claude_chat_command(&s.id, Some(&s.name), flags, "")
        };
    }
    let launcher = launcher_for(&s.profile);
    if has_transcript {
        commands.resume_claude_command(&s.id, flags, &launcher)
    } else {
        commands.new_claude_command(&s.id, Some(&s.name), flags, "", "", &launcher)
    }
}

/// Something held around each look-then-start in [`resume_all`]; dropping it lets go.
pub type Exclusive = Box<dyn std::any::Any>;

/// Start a host for each orphan, skipping any a running host has taken meanwhile (another deck
/// resuming at the same moment). The look and the start happen inside `exclusive`, which every
/// deck shares, and a host's record is on disk before its spawn returns, so two cannot both start
/// one. One that cannot be planned or started is reported to `failed` and the rest still start.
/// Returns the hosts started.
pub fn resume_all(
    orphans: &[SavedSession],
    plan: &mut dyn FnMut(&SavedSession) -> Result<StartPlan, String>,
    spawn: &mut dyn FnMut(StartPlan) -> Result<HostRecord, String>,
    hosted_now: &mut dyn FnMut(&str) -> bool,
    log: &mut dyn FnMut(String),
    failed: &mut dyn FnMut(&SavedSession, String),
    exclusive: Option<&mut dyn FnMut() -> Result<Exclusive, String>>,
) -> Vec<HostRecord> {
    let mut started = Vec::new();
    let mut exclusive = exclusive;
    for s in orphans {
        let held = match exclusive.as_mut() {
            Some(take) => match take() {
                Ok(guard) => Some(guard),
                Err(e) => {
                    failed(s, e);
                    continue;
                }
            },
            None => None,
        };
        let outcome = if hosted_now(&s.id) {
            log(format!("auto-resume skip session={}: a running host already holds it", s.id));
            Ok(None)
        } else {
            plan(s).and_then(&mut *spawn).map(Some)
        };
        drop(held);
        match outcome {
            Ok(Some(host)) => started.push(host),
            Ok(None) => {}
            Err(e) => failed(s, e),
        }
    }
    if !orphans.is_empty() {
        let ids: Vec<&str> = orphans.iter().map(|s| s.id.as_str()).collect();
        log(format!("auto-resume after reboot/crash sessions={} started={} ids={}", orphans.len(), started.len(), ids.join(",")));
    }
    started
}

/// Whether the headless daemon resumes orphans at startup: only as the daemon (the WPF window
/// resumes them itself), never with [`DISABLE_VARIABLE`] set to `1`, and never while the WPF window runs.
pub fn daemon_should_resume(daemon_mode: bool, disable: Option<&str>, wpf_deck_running: bool) -> bool {
    daemon_mode && disable != Some("1") && !wpf_deck_running
}

/// The WPF window holds its own lock while it runs. A window from before that lock is seen another
/// way: the native deck holds its own lock unless it took over the WPF one at cutover, so the two
/// locks held together mean the WPF window holds the shared one.
pub fn wpf_deck_running(exists: &dyn Fn(&str) -> bool) -> bool {
    exists(&crate::paths::wpf_deck_mutex_name())
        || (exists(&crate::paths::instance_mutex_name()) && exists(&crate::paths::native_deck_mutex_name()))
}

/// Held around each look-then-start in [`resume_all`], across every deck on the machine. A holder
/// that died leaves it abandoned, which still hands it over; one stuck past the wait is an error for
/// that session alone. Let go on the thread that took it (dropping does).
pub fn resume_lock() -> Result<ResumeLock, String> {
    resume_lock_named(&crate::paths::resume_mutex_name())
}

#[cfg(windows)]
pub use win::{ResumeLock, mutex_exists, resume_lock_named};

#[cfg(windows)]
mod win {
    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{CreateMutexW, OpenMutexW, ReleaseMutex, SYNCHRONIZATION_SYNCHRONIZE, WaitForSingleObject};
    use windows::core::PCWSTR;

    use super::RESUME_LOCK_WAIT_MS;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// The named mutex, owned by this thread until dropped. Not `Send`: a mutex is released by its owner.
    pub struct ResumeLock {
        handle: HANDLE,
    }

    impl Drop for ResumeLock {
        fn drop(&mut self) {
            // SAFETY: this thread owns the mutex behind a handle it opened.
            unsafe {
                let _ = ReleaseMutex(self.handle);
                let _ = CloseHandle(self.handle);
            }
        }
    }

    pub fn resume_lock_named(name: &str) -> Result<ResumeLock, String> {
        let name = wide(name);
        // SAFETY: name is a NUL-terminated UTF-16 string that outlives the call.
        let handle = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }.map_err(|e| format!("resume lock: {e}"))?;
        // SAFETY: handle is the mutex just opened.
        let waited = unsafe { WaitForSingleObject(handle, RESUME_LOCK_WAIT_MS) };
        if waited == WAIT_OBJECT_0 || waited == WAIT_ABANDONED {
            return Ok(ResumeLock { handle });
        }
        // SAFETY: closes the handle opened above, which this thread does not own.
        unsafe {
            let _ = CloseHandle(handle);
        }
        Err("another Session Deck has been resuming sessions for 30 s".into())
    }

    pub fn mutex_exists(name: &str) -> bool {
        let name = wide(name);
        // SAFETY: name is a NUL-terminated UTF-16 string that outlives the call.
        match unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(name.as_ptr())) } {
            Ok(handle) => {
                // SAFETY: closes the handle just opened.
                unsafe {
                    let _ = CloseHandle(handle);
                }
                true
            }
            Err(_) => false,
        }
    }
}

#[cfg(not(windows))]
pub struct ResumeLock;

#[cfg(not(windows))]
pub fn resume_lock_named(_name: &str) -> Result<ResumeLock, String> {
    Ok(ResumeLock)
}

#[cfg(not(windows))]
pub fn mutex_exists(_name: &str) -> bool {
    false
}

/// A [`SessionCommands`] that builds nothing real: each command names the builder and what it was
/// given, so a test can tell which launch was chosen without a CLI installed.
#[cfg(test)]
pub(crate) mod fake {
    use super::*;

    #[derive(Default)]
    pub struct FakeCommands {
        pub wrappers: Vec<String>,
        pub failing_translated: bool,
        pub carried_name: Option<String>,
        pub no_launcher: bool,
    }

    fn opt(name: Option<&str>) -> String {
        name.map(|n| format!("\"{n}\"")).unwrap_or_else(|| "-".into())
    }

    impl SessionCommands for FakeCommands {
        fn translated_chat_command(&self, provider: SessionProvider) -> Result<String, String> {
            if self.failing_translated {
                return Err(format!("{provider} is not installed"));
            }
            Ok(format!("translated({provider})"))
        }
        fn resume_codex_command(&self, id: &str, flags: &str) -> Result<String, String> {
            Ok(format!("resume_codex({id}|{flags})"))
        }
        fn resume_agy_command(&self, id: &str, flags: &str) -> Result<String, String> {
            Ok(format!("resume_agy({id}|{flags})"))
        }
        fn new_agy_command(&self, flags: &str) -> Result<String, String> {
            Ok(format!("new_agy({flags})"))
        }
        fn agy_default_flags(&self) -> String {
            "--agy-default".into()
        }
        fn codex_chat_mode(&self, flags: &str) -> String {
            if flags.contains("bypass") { "bypassPermissions".into() } else { "default".into() }
        }
        fn resume_claude_command(&self, id: &str, flags: &str, launcher: &str) -> Result<String, String> {
            Ok(format!("resume_claude({id}|{flags}|{launcher})"))
        }
        fn new_claude_command(&self, id: &str, name: Option<&str>, flags: &str, model: &str, effort: &str, launcher: &str) -> Result<String, String> {
            Ok(format!("new_claude({id}|{}|{flags}|{model}|{effort}|{launcher})", opt(name)))
        }
        fn resume_claude_chat_command(&self, id: &str, flags: &str, model: &str) -> Result<String, String> {
            Ok(format!("resume_claude_chat({id}|{flags}|{model})"))
        }
        fn new_claude_chat_command(&self, id: &str, name: Option<&str>, flags: &str, model: &str) -> Result<String, String> {
            Ok(format!("new_claude_chat({id}|{}|{flags}|{model})", opt(name)))
        }
        fn wrapper_command(&self, profile: &str, id: &str, resume: bool, chat: bool, name: Option<&str>) -> Result<String, String> {
            Ok(format!("wrapper({profile}|{id}|{resume}|{chat}|{})", opt(name)))
        }
        fn is_wrapper(&self, profile: &str) -> bool {
            self.wrappers.iter().any(|w| w.eq_ignore_ascii_case(profile))
        }
        fn command_for(&self, profile: &str, root: Option<&str>) -> String {
            if profile.is_empty() || self.no_launcher {
                return String::new();
            }
            match root {
                Some(r) => format!(r"{r}\{profile}\claude.cmd"),
                None => format!(r"C:\accounts\{profile}\claude.cmd"),
            }
        }
        fn config_dir_for(&self, profile: &str) -> String {
            if profile.is_empty() { String::new() } else { format!(r"C:\config\{profile}") }
        }
        fn name_carried(&self, _host: &HostRecord) -> Option<String> {
            self.carried_name.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use chrono::{TimeZone, Utc};

    use super::fake::FakeCommands;
    use super::*;

    fn now() -> i64 {
        Utc.with_ymd_and_hms(2026, 12, 20, 9, 0, 0).unwrap().timestamp_millis()
    }
    const DAY: i64 = 86_400_000;

    const CLAUDE_ID: &str = "11111111-1111-4111-8111-111111111111";
    const CODEX_ID: &str = "22222222-2222-4222-8222-222222222222";
    const AGY_ID: &str = "33333333-3333-4333-8333-333333333333";
    const CHAT_ID: &str = "44444444-4444-4444-8444-444444444444";
    const CHILD_ID: &str = "55555555-5555-4555-8555-555555555555";

    fn saved(id: &str, provider: SessionProvider) -> SavedSession {
        SavedSession { id: id.into(), provider, last_seen: now() - 60_000, cwd: r"C:\work".into(), ..Default::default() }
    }

    fn none() -> HashSet<String> {
        HashSet::new()
    }

    fn no_codex_live(_: &str) -> bool {
        false
    }

    fn ids(v: &[SavedSession]) -> Vec<&str> {
        v.iter().map(|s| s.id.as_str()).collect()
    }

    #[test]
    fn a_daemon_restarted_beside_its_running_hosts_resumes_nothing() {
        let chat = SavedSession { kind: CHAT_KIND.into(), ..saved(CHAT_ID, SessionProvider::Claude) };
        let all = [saved(CLAUDE_ID, SessionProvider::Claude), saved(AGY_ID, SessionProvider::Agy), chat, saved(CODEX_ID, SessionProvider::Codex)];
        let host = |id: &str, session: &str, provider: &str| HostRecord { id: id.into(), session_id: session.into(), provider: provider.into(), ..Default::default() };
        let running = [host("h1", CLAUDE_ID, "Claude"), host("h2", CHAT_ID, "Claude"), host("h3", CODEX_ID, "Codex"), host("h4", AGY_ID, "Codex")];
        let hosted = hosted_conversations(&running, &|_| None);
        let children = child_conversations(&running);
        let live = live_ids([], hosted.iter().map(String::as_str), children.iter().map(String::as_str));

        assert!(compute_orphaned(&all, &live, &no_codex_live, now(), None).is_empty());
        assert_eq!(compute_orphaned(&all, &none(), &no_codex_live, now(), None).len(), 4);
    }

    #[test]
    fn an_agy_pane_also_holds_the_conversation_its_agy_process_opened() {
        let pane = HostRecord { id: "p".into(), session_id: CHILD_ID.into(), provider: "agy".into(), ..Default::default() };
        let claude = HostRecord { id: "c".into(), session_id: CLAUDE_ID.into(), provider: "Claude".into(), ..Default::default() };
        let asked = RefCell::new(Vec::new());
        let hosted = hosted_conversations(&[pane, claude], &|h| {
            asked.borrow_mut().push(h.id.clone());
            Some(AGY_ID.to_string())
        });
        assert_eq!(hosted, vec![CHILD_ID, AGY_ID, CLAUDE_ID]);
        assert_eq!(*asked.borrow(), vec!["p"]);
        let same = HostRecord { id: "p".into(), session_id: AGY_ID.into(), provider: "Agy".into(), ..Default::default() };
        assert_eq!(hosted_conversations(&[same], &|_| Some(AGY_ID.to_uppercase())), vec![AGY_ID]);
    }

    #[test]
    fn a_codex_thread_under_a_running_host_is_live_even_when_no_process_is_seen_holding_its_rollout() {
        let all = [saved(CODEX_ID, SessionProvider::Codex)];
        assert!(compute_orphaned(&all, &HashSet::from([CODEX_ID.to_string()]), &no_codex_live, now(), None).is_empty());
        assert!(compute_orphaned(&all, &none(), &|id| id == CODEX_ID, now(), None).is_empty());
        assert_eq!(compute_orphaned(&all, &none(), &no_codex_live, now(), None).len(), 1);
    }

    #[test]
    fn a_conversation_a_live_pane_fanned_out_to_is_never_resumed() {
        let pane = HostRecord { id: "p".into(), provider: "Codex".into(), child_conversations: vec![CHILD_ID.to_uppercase()], ..Default::default() };
        let children = child_conversations(&[pane]);
        let live = live_ids([], [], children.iter().map(String::as_str));
        let all = [saved(CHILD_ID, SessionProvider::Agy), saved(CLAUDE_ID, SessionProvider::Claude)];
        assert_eq!(ids(&compute_orphaned(&all, &live, &no_codex_live, now(), None)), vec![CLAUDE_ID]);
    }

    #[test]
    fn sessions_last_seen_more_than_a_week_ago_are_left_alone() {
        let aged = |id: &str, p: SessionProvider, age: i64| SavedSession { last_seen: now() - age, ..saved(id, p) };
        let all = [
            aged(CLAUDE_ID, SessionProvider::Claude, 7 * DAY - 1),
            aged(CODEX_ID, SessionProvider::Codex, 7 * DAY),
            aged(AGY_ID, SessionProvider::Agy, 7 * DAY + 1),
            aged(CHAT_ID, SessionProvider::Claude, 30 * DAY),
        ];
        assert_eq!(ids(&compute_orphaned(&all, &none(), &no_codex_live, now(), None)), vec![CLAUDE_ID, CODEX_ID]);
    }

    #[test]
    fn a_scanned_session_counts_as_live_and_ids_compare_without_case() {
        let all = [saved(CLAUDE_ID, SessionProvider::Claude), saved(CHAT_ID, SessionProvider::Claude)];
        let upper = CLAUDE_ID.to_uppercase();
        let live = live_ids([upper.as_str(), ""], [], []);
        assert_eq!(ids(&compute_orphaned(&all, &live, &no_codex_live, now(), None)), vec![CHAT_ID]);
        assert!(!live.contains(""));
        assert!(compute_orphaned(&all, &HashSet::from([upper]), &no_codex_live, now(), None).len() == 1);
    }

    #[test]
    fn an_entry_without_an_id_is_never_resumed() {
        assert!(compute_orphaned(&[saved("", SessionProvider::Claude)], &none(), &no_codex_live, now(), None).is_empty());
    }

    #[test]
    fn after_a_reboot_every_session_comes_back_as_what_it_was() {
        let settings = Settings { resume_flags: "--claude-flag".into(), codex_flags: "--codex-flag".into(), ..Default::default() };
        let all = [
            SavedSession { name: "api work".into(), profile: "work".into(), ..saved(CLAUDE_ID, SessionProvider::Claude) },
            SavedSession { name: "codex thing".into(), ..saved(CODEX_ID, SessionProvider::Codex) },
            SavedSession { name: "agy pane".into(), ..saved(AGY_ID, SessionProvider::Agy) },
            SavedSession { name: "a chat".into(), kind: CHAT_KIND.into(), cwd: String::new(), ..saved(CHAT_ID, SessionProvider::Claude) },
        ];
        let orphans = compute_orphaned(&all, &none(), &no_codex_live, now(), None);
        let commands = FakeCommands::default();
        let spawned = RefCell::new(Vec::<StartPlan>::new());
        let asked = RefCell::new(Vec::<(String, String, bool, String)>::new());
        let has_transcript = |id: &str, cwd: &str, chat: bool, dir: &str| {
            asked.borrow_mut().push((id.into(), cwd.into(), chat, dir.into()));
            id == CLAUDE_ID
        };
        let launcher = |p: &str| if p == "work" { r"C:\accounts\work\claude.cmd".to_string() } else { String::new() };

        let hosts = resume_all(
            &orphans,
            &mut |s| plan_resume(s, &settings, r"C:\Users\me", &commands, &has_transcript, &launcher),
            &mut |plan| {
                let mut v = spawned.borrow_mut();
                v.push(plan.clone());
                Ok(HostRecord { id: format!("h{}", v.len()), session_id: plan.session_id, ..Default::default() })
            },
            &mut |_| false,
            &mut |_| {},
            &mut |s, e| panic!("{}: {e}", s.id),
            None,
        );

        let spawned = spawned.into_inner();
        assert_eq!(hosts.len(), 4);
        let col = |f: fn(&StartPlan) -> String| spawned.iter().map(f).collect::<Vec<_>>();
        assert_eq!(col(|p| p.session_id.clone()), vec![CLAUDE_ID, CODEX_ID, AGY_ID, CHAT_ID]);
        assert_eq!(col(|p| p.provider.clone()), vec!["Claude", "Codex", "Agy", "Claude"]);
        assert_eq!(col(|p| p.cwd.clone()), vec![r"C:\work", r"C:\work", r"C:\work", r"C:\Users\me"]);
        assert_eq!(col(|p| p.title.clone().unwrap_or_default()), vec!["api work", "codex thing", "agy pane", "a chat"]);
        assert_eq!(col(|p| p.kind.clone()), vec!["", "", "", CHAT_KIND]);
        assert_eq!(col(|p| p.profile.clone()), vec!["work", "", "", ""]);
        assert!(spawned.iter().all(|p| p.prompt.is_empty() && p.restore.is_none()));

        assert_eq!(spawned[0].command, format!(r"resume_claude({CLAUDE_ID}|--claude-flag|C:\accounts\work\claude.cmd)"));
        assert_eq!(spawned[1].command, format!("resume_codex({CODEX_ID}|--codex-flag)"));
        assert_eq!(spawned[2].command, format!("resume_agy({AGY_ID}|--agy-default)"));
        assert_eq!(spawned[3].command, format!("new_claude_chat({CHAT_ID}|\"a chat\"|--claude-flag|)"));
        assert_eq!(
            asked.into_inner(),
            vec![
                (CLAUDE_ID.to_string(), r"C:\work".to_string(), false, r"C:\config\work".to_string()),
                (CHAT_ID.to_string(), r"C:\Users\me".to_string(), true, String::new()),
            ]
        );
    }

    #[test]
    fn a_translated_chat_comes_back_on_its_agent_with_its_model() {
        let settings = Settings { codex_flags: "--dangerously-bypass-approvals-and-sandbox".into(), ..Default::default() };
        let codex_chat = SavedSession { kind: CHAT_KIND.into(), name: "codex chat".into(), model: "gpt-6".into(), ..saved(CODEX_ID, SessionProvider::Codex) };
        let open_code = SavedSession { kind: CHAT_KIND.into(), ..saved(CHAT_ID, SessionProvider::OpenCode) };
        let commands = FakeCommands::default();
        let never = |_: &str, _: &str, _: bool, _: &str| -> bool { panic!("no transcript asked for") };
        let plan = plan_resume(&codex_chat, &settings, r"C:\Users\me", &commands, &never, &|_| String::new()).unwrap();
        let other = plan_resume(&open_code, &settings, r"C:\Users\me", &commands, &never, &|_| String::new()).unwrap();

        assert_eq!((plan.provider.as_str(), plan.kind.as_str(), plan.title.as_deref()), ("Codex", CHAT_KIND, Some("codex chat")));
        assert_eq!(plan.command, "translated(Codex)");
        assert_eq!(plan.restore, Some(ChatRestore { mode: "bypassPermissions".into(), effort: String::new(), model: "gpt-6".into() }));
        assert_eq!(other.command, "translated(OpenCode)");
        assert_eq!(other.restore, Some(ChatRestore::default()));

        let broken = FakeCommands { failing_translated: true, ..Default::default() };
        assert!(plan_resume(&open_code, &settings, r"C:\Users\me", &broken, &never, &|_| String::new()).is_err());
    }

    #[test]
    fn a_claude_session_with_nothing_said_starts_fresh_under_its_own_id_and_name() {
        let s = SavedSession { name: "fresh".into(), ..saved(CLAUDE_ID, SessionProvider::Claude) };
        let settings = Settings::default();
        let plan = plan_resume(&s, &settings, r"C:\Users\me", &FakeCommands::default(), &|_, _, _, _| false, &|_| String::new()).unwrap();
        assert_eq!(plan.command, format!("new_claude({CLAUDE_ID}|\"fresh\"|{}|||)", settings.resume_flags));
    }

    #[test]
    fn a_wrapper_session_comes_back_on_its_wrapper_or_not_at_all() {
        let commands = FakeCommands { wrappers: vec!["heretic".into()], ..Default::default() };
        let s = SavedSession { name: "h".into(), profile: "heretic".into(), ..saved(CLAUDE_ID, SessionProvider::Claude) };
        let plan = plan_resume(&s, &Settings::default(), r"C:\Users\me", &commands, &|_, _, _, _| true, &|_| panic!("no launcher for a wrapper")).unwrap();
        assert_eq!(plan.command, format!("wrapper(heretic|{CLAUDE_ID}|true|false|\"h\")"));
        assert_eq!(plan.profile, "heretic");
    }

    #[test]
    fn a_session_a_host_took_meanwhile_is_skipped_and_one_that_fails_does_not_stop_the_rest() {
        let orphans = [saved(CLAUDE_ID, SessionProvider::Claude), saved(CODEX_ID, SessionProvider::Codex), saved(AGY_ID, SessionProvider::Agy)];
        let mut spawned = Vec::new();
        let mut failed = Vec::new();
        let mut log = Vec::new();
        let hosts = resume_all(
            &orphans,
            &mut |s| {
                if s.id == CODEX_ID {
                    Err("claude-heretic was not found".into())
                } else {
                    Ok(StartPlan { session_id: s.id.clone(), provider: s.provider.to_string(), command: "cmd".into(), ..Default::default() })
                }
            },
            &mut |plan| {
                spawned.push(plan.session_id.clone());
                Ok(HostRecord { session_id: plan.session_id, ..Default::default() })
            },
            &mut |id| id == CLAUDE_ID,
            &mut |l| log.push(l),
            &mut |s, _| failed.push(s.id.clone()),
            None,
        );
        assert_eq!(spawned, vec![AGY_ID]);
        assert_eq!(hosts.iter().map(|h| h.session_id.as_str()).collect::<Vec<_>>(), vec![AGY_ID]);
        assert_eq!(failed, vec![CODEX_ID]);
        assert!(log.iter().any(|l| l.contains("skip") && l.contains(CLAUDE_ID)));
        assert!(log.iter().any(|l| l.contains("sessions=3 started=1")));
    }

    #[test]
    fn nothing_to_resume_logs_nothing_and_spawns_nothing() {
        let mut log = Vec::new();
        let hosts = resume_all(
            &[],
            &mut |_| panic!("never planned"),
            &mut |_| panic!("never spawned"),
            &mut |_| false,
            &mut |l| log.push(l),
            &mut |_, _| {},
            None,
        );
        assert!(hosts.is_empty());
        assert!(log.is_empty());
    }

    #[test]
    fn only_the_daemon_resumes_and_only_when_neither_turned_off_nor_beside_the_wpf_window() {
        for (daemon, disable, wpf, expected) in [
            (true, None, false, true),
            (true, Some(""), false, true),
            (true, Some("0"), false, true),
            (true, Some("1"), false, false),
            (true, None, true, false),
            (false, None, false, false),
        ] {
            assert_eq!(daemon_should_resume(daemon, disable, wpf), expected, "{daemon} {disable:?} {wpf}");
        }
    }

    #[test]
    fn the_wpf_window_is_told_from_the_native_deck_holding_the_shared_lock_after_cutover() {
        let wpf = crate::paths::wpf_deck_mutex_name();
        let shared = crate::paths::instance_mutex_name();
        let native = crate::paths::native_deck_mutex_name();
        assert_eq!(HashSet::from([wpf.clone(), shared.clone(), native.clone(), crate::paths::resume_mutex_name()]).len(), 4);
        assert!(wpf_deck_running(&|n| n == wpf));
        assert!(wpf_deck_running(&|n| n == shared || n == native));
        assert!(!wpf_deck_running(&|n| n == shared));
        assert!(!wpf_deck_running(&|n| n == native));
        assert!(!wpf_deck_running(&|_| false));
    }

    #[test]
    fn a_session_a_phone_ended_after_it_was_last_seen_stays_ended() {
        let aged = |id: &str, p: SessionProvider, age: i64| SavedSession { last_seen: now() - age, ..saved(id, p) };
        let all = [
            aged(CLAUDE_ID, SessionProvider::Claude, 10 * 60_000),
            aged(CODEX_ID, SessionProvider::Codex, 10 * 60_000),
            saved(AGY_ID, SessionProvider::Agy),
        ];
        let ended = HashMap::from([
            (CLAUDE_ID.to_uppercase(), now() - 5 * 60_000),
            (CODEX_ID.to_string(), now() - 10 * 60_000),
            (AGY_ID.to_string(), now() - 2 * 60_000),
        ]);
        assert_eq!(ids(&compute_orphaned(&all, &none(), &no_codex_live, now(), Some(&ended))), vec![AGY_ID]);
        assert_eq!(compute_orphaned(&all, &none(), &no_codex_live, now(), None).len(), 3);
    }

    #[test]
    fn the_phone_end_file_gives_each_session_its_latest_end() {
        let ended = ended_by_phone(&BTreeMap::from([
            ("host-a".to_string(), Ended::new(CLAUDE_ID, 100)),
            ("host-b".to_string(), Ended::new(CLAUDE_ID.to_uppercase(), 300)),
            ("host-c".to_string(), Ended::new(CODEX_ID, 200)),
            ("host-d".to_string(), Ended::new("", 900)),
        ]));
        assert_eq!(ended.len(), 2);
        assert_eq!(ended[CLAUDE_ID], 300);
        assert_eq!(ended[CODEX_ID], 200);
    }

    struct Released(Rc<RefCell<Vec<String>>>);

    impl Drop for Released {
        fn drop(&mut self) {
            self.0.borrow_mut().push("unlock".into());
        }
    }

    #[test]
    fn each_look_and_start_happens_inside_the_shared_lock_and_a_lock_that_fails_skips_only_its_session() {
        let steps = Rc::new(RefCell::new(Vec::<String>::new()));
        let mut failed = Vec::new();
        let mut locks = 0;
        let orphans = [saved(CLAUDE_ID, SessionProvider::Claude), saved(CODEX_ID, SessionProvider::Codex), saved(AGY_ID, SessionProvider::Agy)];
        let first = |id: &str| id.chars().next().unwrap();
        let (s1, s2, s3) = (steps.clone(), steps.clone(), steps.clone());
        let mut exclusive = move || -> Result<Exclusive, String> {
            locks += 1;
            if locks == 2 {
                return Err("another Session Deck has been resuming sessions for 30 s".into());
            }
            s3.borrow_mut().push("lock".into());
            Ok(Box::new(Released(s3.clone())))
        };
        let hosts = resume_all(
            &orphans,
            &mut |s| Ok(StartPlan { session_id: s.id.clone(), provider: s.provider.to_string(), command: "cmd".into(), ..Default::default() }),
            &mut |plan| {
                s1.borrow_mut().push(format!("spawn {}", first(&plan.session_id)));
                Ok(HostRecord { session_id: plan.session_id, ..Default::default() })
            },
            &mut |id| {
                s2.borrow_mut().push(format!("look {}", first(id)));
                false
            },
            &mut |_| {},
            &mut |s, _| failed.push(s.id.clone()),
            Some(&mut exclusive),
        );
        assert_eq!(*steps.borrow(), vec!["lock", "look 1", "spawn 1", "unlock", "lock", "look 3", "spawn 3", "unlock"]);
        assert_eq!(hosts.iter().map(|h| h.session_id.as_str()).collect::<Vec<_>>(), vec![CLAUDE_ID, AGY_ID]);
        assert_eq!(failed, vec![CODEX_ID]);
    }

    #[test]
    fn a_session_found_held_inside_the_lock_still_lets_the_lock_go() {
        let steps = Rc::new(RefCell::new(Vec::<String>::new()));
        let s = steps.clone();
        let mut exclusive = move || -> Result<Exclusive, String> {
            s.borrow_mut().push("lock".into());
            Ok(Box::new(Released(s.clone())))
        };
        resume_all(
            &[saved(CLAUDE_ID, SessionProvider::Claude)],
            &mut |_| panic!("never planned"),
            &mut |_| panic!("never spawned"),
            &mut |_| true,
            &mut |_| {},
            &mut |s, e| panic!("{}: {e}", s.id),
            Some(&mut exclusive),
        );
        assert_eq!(*steps.borrow(), vec!["lock", "unlock"]);
    }

    #[cfg(windows)]
    #[test]
    fn the_resume_lock_waits_for_the_deck_holding_it_and_is_handed_on_when_that_deck_dies() {
        use std::sync::mpsc;
        use std::time::Duration as StdDuration;

        let name = format!("SessionDeck_OrphanRestoreTests_{}", uuid::Uuid::new_v4().simple());
        let (holding_tx, holding_rx) = mpsc::channel();
        let (let_go_tx, let_go_rx) = mpsc::channel::<()>();
        let n = name.clone();
        let holder = std::thread::spawn(move || {
            let _lock = resume_lock_named(&n).unwrap();
            holding_tx.send(()).unwrap();
            let_go_rx.recv().unwrap();
        });
        holding_rx.recv_timeout(StdDuration::from_secs(10)).unwrap();

        let (acquired_tx, acquired_rx) = mpsc::channel();
        let n = name.clone();
        let waiter = std::thread::spawn(move || {
            let _lock = resume_lock_named(&n).unwrap();
            acquired_tx.send(()).unwrap();
        });
        assert!(acquired_rx.recv_timeout(StdDuration::from_millis(300)).is_err(), "a second deck went ahead while the first held the lock");
        let_go_tx.send(()).unwrap();
        acquired_rx.recv_timeout(StdDuration::from_secs(10)).expect("the lock was not handed on once released");
        holder.join().unwrap();
        waiter.join().unwrap();

        let n = name.clone();
        let dying = std::thread::spawn(move || std::mem::forget(resume_lock_named(&n).unwrap()));
        dying.join().unwrap();
        drop(resume_lock_named(&name).expect("an abandoned lock is handed on"));
    }

    #[cfg(windows)]
    #[test]
    fn a_held_mutex_is_seen_and_a_released_one_is_not() {
        let name = format!("SessionDeck_OrphanRestoreTests_{}", uuid::Uuid::new_v4().simple());
        assert!(!mutex_exists(&name));
        {
            let _lock = resume_lock_named(&name).unwrap();
            assert!(mutex_exists(&name));
        }
        assert!(!mutex_exists(&name));
    }

    #[test]
    fn old_resumable_chats_restore_as_hibernated_while_recent_or_terminal_ones_restore_live() {
        let now_dt = Utc.with_ymd_and_hms(2026, 12, 20, 9, 0, 0).unwrap();
        let now_ms = now_dt.timestamp_millis();
        let old_chat = SavedSession {
            id: CHAT_ID.into(),
            provider: SessionProvider::Agy,
            name: "Old chat".into(),
            cwd: r"C:\work".into(),
            kind: CHAT_KIND.into(),
            last_changed: now_ms - 30 * 3_600_000,
            last_seen: now_ms - 60_000,
            ..Default::default()
        };
        let mut settings = Settings { hibernate_idle_hours: 24, ..Default::default() };
        assert!(should_restore_hibernated(&old_chat, &settings, now_ms, &|_| true));
        let disabled = Settings { hibernate_idle_hours: 0, ..Default::default() };
        assert!(!should_restore_hibernated(&old_chat, &disabled, now_ms, &|_| true), "0 disables auto-hibernation");
        assert!(!should_restore_hibernated(&old_chat, &settings, now_ms, &|_| false), "unresumable chats cannot hibernate");

        settings.read_at.get_or_insert_with(Default::default).insert(CHAT_ID.to_string(), now_ms - 2 * 3_600_000);
        assert!(!should_restore_hibernated(&old_chat, &settings, now_ms, &|_| true), "a recent view keeps it live");

        let old_terminal = SavedSession { kind: String::new(), ..old_chat.clone() };
        let clean = Settings { hibernate_idle_hours: 24, ..Default::default() };
        assert!(!should_restore_hibernated(&old_terminal, &clean, now_ms, &|_| true), "terminals are never hibernated");

        let dormant = hibernated_host_for(&old_chat, &clean, r"C:\home", &FakeCommands::default(), r"C:\tx\chat.jsonl", now_dt);
        assert!(dormant.hibernated);
        assert_eq!(dormant.hibernated_at, Some(now_dt));
        assert_eq!((dormant.host_pid, dormant.port, dormant.agent_status.as_str()), (0, 0, "hibernated"));
        assert_eq!(dormant.transcript_path, r"C:\tx\chat.jsonl");
        assert_eq!((dormant.session_id.as_str(), dormant.provider.as_str(), dormant.kind.as_str(), dormant.title.as_str()), (CHAT_ID, "Agy", CHAT_KIND, "Old chat"));

        let ask_codex = SavedSession { provider: SessionProvider::Codex, ..old_chat.clone() };
        let ask_settings = Settings { codex_flags: String::new(), hibernate_idle_hours: 24, ..Default::default() };
        let dormant_codex = hibernated_host_for(&ask_codex, &ask_settings, r"C:\home", &FakeCommands::default(), "", now_dt);
        assert_eq!(dormant_codex.permission_mode, "default", "ask-mode Codex must not escalate to bypassPermissions on wake");
    }
}
