//! Claude account profiles and wrapper scripts (`ClaudeProfiles.cs`).
//!
//! A profile is a launcher pinned to another Claude.ai login
//! (`~/.claude-accounts/<name>/claude-<name>.ps1`). A wrapper (`claude-heretic`) points the CLI at
//! another endpoint and model with a config folder of its own; the deck runs it in place of
//! `claude` and reads from it only where that CLI keeps its files.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant};

use regex::Regex;

use crate::paths::user_home;

/// The profile name of a session started through `claude-heretic`.
pub const HERETIC: &str = "heretic";

/// What every launch through a wrapper carries, whatever the deck's own Claude flags are: those may
/// name a model, and the wrapper's model is the point of it.
pub const WRAPPER_FLAGS: &str = "--dangerously-skip-permissions";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeWrapper {
    pub profile: String,
    pub script_path: String,
    pub config_dir: String,
}

impl ClaudeWrapper {
    pub fn new(profile: &str, script_path: &str, config_dir: &str) -> Self {
        Self { profile: profile.into(), script_path: script_path.into(), config_dir: config_dir.into() }
    }

    /// The command that stands in for `claude` inside the host's pwsh.
    pub fn shell_command(&self) -> String {
        format!("& '{}'", self.script_path.replace('\'', "''"))
    }

    pub fn projects_dir(&self) -> String {
        join(&self.config_dir, "projects")
    }

    pub fn sessions_dir(&self) -> String {
        join(&self.config_dir, "sessions")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeProfile {
    pub name: String,
    pub script_path: String,
}

impl ClaudeProfile {
    pub fn new(name: &str, script_path: &str) -> Self {
        Self { name: name.into(), script_path: script_path.into() }
    }

    /// The command that stands in for `claude` inside the host's pwsh; the script passes every argument through.
    pub fn command(&self) -> String {
        format!("& '{}'", self.script_path.replace('\'', "''"))
    }
}

fn join(dir: &str, child: &str) -> String {
    Path::new(dir).join(child).to_string_lossy().into_owned()
}

pub fn default_root() -> PathBuf {
    user_home().join(".claude-accounts")
}

/// The account profiles under [`default_root`].
pub fn list_profiles() -> Vec<ClaudeProfile> {
    discover(&default_root())
}

/// Every account folder with its launcher script, sorted by name.
pub fn discover(root: &Path) -> Vec<ClaudeProfile> {
    let mut found = Vec::new();
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let script = entry.path().join(format!("claude-{name}.ps1"));
            if script.is_file() {
                found.push(ClaudeProfile::new(&name, &script.to_string_lossy()));
            }
        }
    }
    found.sort_by_key(|p| p.name.to_lowercase());
    found
}

/// The launcher command for a profile name, or empty (plain `claude`) when the name is empty or its
/// script is gone.
pub fn command_for_in(profile: &str, root: &Path) -> String {
    if profile.is_empty() {
        return String::new();
    }
    match discover(root).into_iter().find(|p| p.name.eq_ignore_ascii_case(profile)) {
        Some(hit) => hit.command(),
        None => {
            crate::paths::log_perf(&format!("claude-profile missing name={profile}; launching plain claude"));
            String::new()
        }
    }
}

pub fn command_for(profile: &str) -> String {
    command_for_in(profile, &default_root())
}

pub fn is_wrapper(profile: &str) -> bool {
    profile.eq_ignore_ascii_case(HERETIC)
}

/// The Claude CLI's own folder when nothing points it elsewhere.
pub fn default_config_dir() -> String {
    user_home().join(".claude").to_string_lossy().into_owned()
}

type Locator = Arc<dyn Fn() -> Option<String> + Send + Sync>;

static HERETIC_LOCATOR: RwLock<Option<Locator>> = RwLock::new(None);

/// Test seam: where the wrapper's script is. `None` restores the default (the path, then the
/// folder the Claude installer puts its own launcher in).
pub fn set_heretic_script_locator(locator: Option<Locator>) {
    *HERETIC_LOCATOR.write().unwrap_or_else(|e| e.into_inner()) = locator;
}

fn locate_heretic_script() -> Option<String> {
    if let Some(l) = HERETIC_LOCATOR.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
        return l();
    }
    let local_bin = user_home().join(".local").join("bin").to_string_lossy().into_owned();
    crate::host_manager::find_on_path(
        "claude-heretic.cmd",
        &std::env::var("PATH").unwrap_or_default(),
        &|p| Path::new(p).is_file(),
        &[local_bin],
    )
}

const WRAPPER_KEEP: Duration = Duration::from_secs(15);
static HERETIC_CACHE: Mutex<Option<(Instant, Option<ClaudeWrapper>)>> = Mutex::new(None);

pub fn forget_wrappers() {
    *HERETIC_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// The wrapper behind a profile, or `None`: not a wrapper profile, its script is not there, or the
/// script names a config folder in a way this cannot read. Kept a few seconds, as every scan asks.
pub fn wrapper(profile: &str) -> Option<ClaudeWrapper> {
    if !is_wrapper(profile) {
        return None;
    }
    let mut cache = HERETIC_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, found)) = cache.as_ref()
        && at.elapsed() < WRAPPER_KEEP
    {
        return found.clone();
    }
    let found = locate_heretic_script()
        .and_then(|script| std::fs::read_to_string(&script).ok().and_then(|text| read(HERETIC, &script, &text)));
    *cache = Some((Instant::now(), found.clone()));
    found
}

/// As [`wrapper`], for starting a session: a wrapper that cannot be found is an error, never plain
/// `claude`, which would put the conversation on another account and model.
pub fn require(profile: &str) -> Result<ClaudeWrapper, String> {
    wrapper(profile).ok_or_else(|| {
        format!(
            "claude-{} was not found on the path, or its script does not say where it keeps its files",
            profile.to_lowercase()
        )
    })
}

/// The config folders of the wrappers there are, beside the CLI's own.
pub fn wrapper_config_dirs() -> Vec<String> {
    match wrapper(HERETIC) {
        Some(w) if !same_dir(&w.config_dir, &default_config_dir()) => vec![w.config_dir],
        _ => Vec::new(),
    }
}

/// The profile of a session found in a config folder: a wrapper's when the folder is its own.
pub fn profile_of_config_dir(config_dir: &str) -> String {
    if config_dir.is_empty() {
        return String::new();
    }
    match wrapper(HERETIC) {
        Some(w) if same_dir(&w.config_dir, config_dir) => w.profile,
        _ => String::new(),
    }
}

/// The CLI's folder for a profile's sessions: the wrapper's, else the CLI's own.
pub fn config_dir_for(profile: &str) -> String {
    wrapper(profile).map(|w| w.config_dir).unwrap_or_else(default_config_dir)
}

pub fn same_dir(a: &str, b: &str) -> bool {
    a.trim_end_matches(['\\', '/']).to_lowercase() == b.trim_end_matches(['\\', '/']).to_lowercase()
}

static CONFIG_DIR_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?im)^[ \t@]*set[ \t]+"?CLAUDE_CONFIG_DIR=([^"\r\n]*)"?[ \t]*\r?$"#).expect("config dir regex")
});

/// A wrapper from its script. The config folder is the one the script sets
/// (`set "CLAUDE_CONFIG_DIR=..."`, `%NAME%` filled in), or the CLI's own when it sets none. A
/// script that names one in a way this cannot follow gives `None`, never a guess.
pub fn read(profile: &str, script_path: &str, script: &str) -> Option<ClaudeWrapper> {
    if !script.to_uppercase().contains("CLAUDE_CONFIG_DIR") {
        return Some(ClaudeWrapper::new(profile, script_path, &default_config_dir()));
    }
    let mut matches = CONFIG_DIR_LINE.captures_iter(script);
    let first = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    let dir = expand_env(first[1].trim());
    if dir.is_empty() || dir.contains('%') || dir.contains('!') || !Path::new(&dir).is_absolute() {
        return None;
    }
    Some(ClaudeWrapper::new(profile, script_path, &dir))
}

/// `Environment.ExpandEnvironmentVariables`: `%NAME%` becomes its value; an unknown name stays as written.
pub fn expand_env(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('%') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let Some(close) = after.find('%') else {
            out.push_str(&rest[open..]);
            return out;
        };
        let name = &after[..close];
        match (!name.is_empty()).then(|| std::env::var(name).ok()).flatten() {
            Some(value) => {
                out.push_str(&value);
                rest = &after[close + 1..];
            }
            None => {
                out.push('%');
                out.push_str(name);
                rest = &after[close..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
pub(crate) fn use_heretic_script(script: Option<String>) {
    set_heretic_script_locator(Some(Arc::new(move || script.clone())));
    forget_wrappers();
}

#[cfg(test)]
pub(crate) fn reset_heretic_script() {
    set_heretic_script_locator(None);
    forget_wrappers();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::seams;

    const SCRIPT: &str = r"C:\Tools\bin\claude-heretic.cmd";

    const WRAPPER: &str = "@echo off\nsetlocal\nset \"CLAUDE_CONFIG_DIR=%USERPROFILE%\\.claude-heretic\"\nset \"ANTHROPIC_BASE_URL=http://model.example:11234\"\nset /p ANTHROPIC_AUTH_TOKEN=<\"%USERPROFILE%\\.claude-heretic\\key\"\nset \"ANTHROPIC_DEFAULT_OPUS_MODEL=heretic\"\nclaude --model heretic %*\n";

    fn slot(root: &Path, name: &str, with_script: bool) -> PathBuf {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        if with_script {
            std::fs::write(dir.join(format!("claude-{name}.ps1")), "param([string[]]$ClaudeArgs) & claude @ClaudeArgs")
                .unwrap();
        }
        dir
    }

    #[test]
    fn every_account_folder_with_a_launcher_is_a_profile_sorted_by_name() {
        let root = tempfile::tempdir().unwrap();
        slot(root.path(), "shiranami", true);
        slot(root.path(), "work", true);
        slot(root.path(), "broken", false);
        let found = discover(root.path());
        assert_eq!(found.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["shiranami", "work"]);
        assert_eq!(found[0].script_path, root.path().join("shiranami").join("claude-shiranami.ps1").to_string_lossy());
    }

    #[test]
    fn a_missing_root_yields_no_profiles() {
        let root = tempfile::tempdir().unwrap();
        assert!(discover(&root.path().join("nope")).is_empty());
    }

    #[test]
    fn the_launcher_stands_in_for_claude_and_the_flags_and_hooks_follow() {
        let root = tempfile::tempdir().unwrap();
        let dir = slot(root.path(), "shiranami", true);
        let launcher = command_for_in("shiranami", root.path());
        assert_eq!(launcher, format!("& '{}'", dir.join("claude-shiranami.ps1").to_string_lossy()));

        let fresh = crate::host_manager::new_claude_command("sid-1", None, "--dangerously-skip-permissions", "", "", &launcher);
        assert!(fresh.starts_with(&format!("{launcher} --session-id sid-1 --dangerously-skip-permissions --settings \"")));
        let resumed = crate::host_manager::resume_claude_command("sid-1", "--dangerously-skip-permissions", &launcher);
        assert!(resumed.starts_with(&format!("{launcher} --resume sid-1 --dangerously-skip-permissions --settings \"")));
    }

    #[test]
    fn an_unknown_or_empty_profile_launches_plain_claude() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(command_for_in("", root.path()), "");
        assert_eq!(command_for_in("gone", root.path()), "");
        let cmd = crate::host_manager::resume_claude_command("sid-1", "", &command_for_in("gone", root.path()));
        assert!(cmd.starts_with("claude --resume sid-1 "));
    }

    #[test]
    fn a_quote_in_the_script_path_is_doubled_for_pwsh() {
        assert_eq!(ClaudeProfile::new("x", "C:\\it's\\claude-x.ps1").command(), "& 'C:\\it''s\\claude-x.ps1'");
    }

    #[test]
    fn the_config_folder_is_the_one_the_script_sets_whatever_its_line_endings() {
        let expected = user_home().join(".claude-heretic").to_string_lossy().into_owned();
        for text in [WRAPPER.to_string(), WRAPPER.replace('\n', "\r\n")] {
            let w = read("heretic", SCRIPT, &text).unwrap();
            assert_eq!((w.profile.as_str(), w.script_path.as_str(), w.config_dir.as_str()), ("heretic", SCRIPT, expected.as_str()));
            assert_eq!(w.projects_dir(), join(&expected, "projects"));
            assert_eq!(w.sessions_dir(), join(&expected, "sessions"));
        }
        assert_eq!(read("heretic", SCRIPT, "SET CLAUDE_CONFIG_DIR=D:\\cfg dir\r\nclaude %*\r\n").unwrap().config_dir, r"D:\cfg dir");
        assert_eq!(read("heretic", SCRIPT, "  @set \"claude_config_dir=D:\\cfg\"  \nclaude %*").unwrap().config_dir, r"D:\cfg");
    }

    #[test]
    fn a_script_that_sets_no_config_folder_uses_the_clis_own() {
        let w = read("heretic", SCRIPT, "@echo off\r\nset \"ANTHROPIC_BASE_URL=http://model.example\"\r\nclaude %*\r\n").unwrap();
        assert_eq!(w.config_dir, default_config_dir());
        assert_eq!(default_config_dir(), user_home().join(".claude").to_string_lossy());
    }

    #[test]
    fn a_config_folder_named_in_a_way_that_cannot_be_followed_is_no_wrapper_at_all() {
        for script in [
            "set \"CLAUDE_CONFIG_DIR=%~dp0cfg\"\r\nclaude %*",
            "set \"CLAUDE_CONFIG_DIR=%NO_SUCH_VARIABLE_HERE%\\cfg\"\r\nclaude %*",
            "set \"CLAUDE_CONFIG_DIR=C:\\cfg\\%NO_SUCH_VARIABLE_HERE%\"\r\nclaude %*",
            "set \"CLAUDE_CONFIG_DIR=relative\\cfg\"\r\nclaude %*",
            "set \"CLAUDE_CONFIG_DIR=\"\r\nclaude %*",
            "set \"CLAUDE_CONFIG_DIR=C:\\a\"\r\nset \"CLAUDE_CONFIG_DIR=C:\\b\"\r\nclaude %*",
            "if defined X (set \"CLAUDE_CONFIG_DIR=C:\\a\")\r\nclaude %*",
            "rem CLAUDE_CONFIG_DIR is set elsewhere\r\nclaude %*",
        ] {
            assert!(read("heretic", SCRIPT, script).is_none(), "{script}");
        }
    }

    #[test]
    fn an_unknown_variable_stays_as_written_and_a_known_one_is_filled_in() {
        let home = std::env::var("USERPROFILE").unwrap_or_default();
        assert_eq!(expand_env("%USERPROFILE%\\x"), format!("{home}\\x"));
        assert_eq!(expand_env("%NO_SUCH_VARIABLE_HERE%\\x"), "%NO_SUCH_VARIABLE_HERE%\\x");
        assert_eq!(expand_env("%~dp0cfg"), "%~dp0cfg");
        assert_eq!(expand_env("100%"), "100%");
        assert_eq!(expand_env("%%USERPROFILE%"), format!("%{home}"));
    }

    #[test]
    fn the_heretic_profile_is_its_script_on_the_path_and_nothing_stands_in_when_it_is_gone() {
        let _seams = seams();
        let dir = tempfile::tempdir().unwrap();
        assert!(is_wrapper("heretic") && is_wrapper("Heretic"));
        assert!(!(is_wrapper("") || is_wrapper("gmail") || is_wrapper("swift")));
        assert!(wrapper("gmail").is_none());

        let script = dir.path().join("claude-heretic.cmd").to_string_lossy().into_owned();
        let config = dir.path().join("cfg").to_string_lossy().into_owned();
        std::fs::write(&script, format!("@echo off\r\nset \"CLAUDE_CONFIG_DIR={config}\"\r\nclaude --model heretic %*\r\n")).unwrap();
        use_heretic_script(Some(script.clone()));
        let found = require("heretic").unwrap();
        assert_eq!((found.script_path.as_str(), found.config_dir.as_str()), (script.as_str(), config.as_str()));
        assert_eq!(wrapper_config_dirs(), vec![config.clone()]);
        assert_eq!((config_dir_for("heretic"), config_dir_for("")), (config.clone(), default_config_dir()));

        use_heretic_script(None);
        assert!(wrapper("heretic").is_none());
        assert!(wrapper_config_dirs().is_empty());
        assert_eq!(config_dir_for("heretic"), default_config_dir());
        assert!(require("heretic").unwrap_err().contains("claude-heretic"));

        std::fs::write(&script, "@echo off\r\nclaude --model heretic %*\r\n").unwrap();
        use_heretic_script(Some(script));
        assert!(wrapper("heretic").is_some());
        assert!(wrapper_config_dirs().is_empty());
        reset_heretic_script();
    }

    #[test]
    fn a_session_found_in_the_wrappers_folder_is_brought_in_on_the_wrapper() {
        let _seams = seams();
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("claude-heretic.cmd").to_string_lossy().into_owned();
        let config = dir.path().join("cfg").to_string_lossy().into_owned();
        std::fs::write(&script, format!("set \"CLAUDE_CONFIG_DIR={config}\"\r\nclaude %*\r\n")).unwrap();
        use_heretic_script(Some(script));

        assert_eq!(profile_of_config_dir(&config), "heretic");
        assert_eq!(profile_of_config_dir(&format!("{}\\", config.to_uppercase())), "heretic");
        assert_eq!(profile_of_config_dir(""), "");
        assert_eq!(profile_of_config_dir(&dir.path().join("elsewhere").to_string_lossy()), "");

        use_heretic_script(None);
        assert_eq!(profile_of_config_dir(&config), "");
        reset_heretic_script();
    }

    #[test]
    fn a_terminal_wrapper_runs_its_script_by_its_shell_command() {
        assert_eq!(
            ClaudeWrapper::new("heretic", r"C:\it's here\claude-heretic.cmd", r"C:\x").shell_command(),
            "& 'C:\\it''s here\\claude-heretic.cmd'"
        );
    }
}
