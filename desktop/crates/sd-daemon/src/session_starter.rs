//! What gets launched for a start request, from the desktop dialog or from a phone: the one place
//! both the deck and the gateway build it (`SessionStarter.cs`).

use std::path::Path;

use sd_host::chat_frames::CHAT_KIND;
use sd_host::spec::HostRecord;
use sd_protocol::Settings;

use crate::claude_profiles::{self, HERETIC};
use crate::host_manager;
use crate::types::{ChatRestore, StartPlan, StartRequest};

pub const PROVIDERS: [&str; 7] = ["Claude", "Heretic", "Codex", "Agy", "OpenCode", "Aeh", "Shell"];

fn home() -> String {
    crate::paths::user_home().to_string_lossy().into_owned()
}

/// The plan for a request: `Ok(None)` for an unknown provider or a folder that is not there, `Err`
/// when the provider's executable or wrapper cannot be found (never a fall back to another one).
pub fn plan(r: &StartRequest, settings: &Settings) -> Result<Option<StartPlan>, String> {
    let cwd = if r.cwd.trim().is_empty() { home() } else { r.cwd.trim().to_string() };
    if !Path::new(&cwd).is_dir() {
        return Ok(None);
    }
    let name = r.name.trim();
    let title = (!name.is_empty()).then(|| name.to_string());
    let base = StartPlan { cwd, title: title.clone(), prompt: r.prompt.clone(), ..Default::default() };

    let plan = match r.provider.trim().to_lowercase().as_str() {
        "claude" => {
            let id = uuid::Uuid::new_v4().to_string();
            let named = title.as_deref();
            if r.chat {
                StartPlan {
                    command: host_manager::new_claude_chat_command(&id, named, &settings.resume_flags, &r.model, &r.effort)?,
                    session_id: id,
                    provider: "Claude".into(),
                    kind: CHAT_KIND.into(),
                    ..base
                }
            } else {
                StartPlan {
                    command: host_manager::new_claude_command(&id, named, &settings.resume_flags, &r.model, &r.effort, ""),
                    session_id: id,
                    provider: "Claude".into(),
                    ..base
                }
            }
        }
        "heretic" => {
            // Claude through the claude-heretic wrapper, with its own model and flags. Without the
            // wrapper there is nothing to start, never plain claude instead.
            let wrapper = claude_profiles::require(HERETIC)?;
            let id = uuid::Uuid::new_v4().to_string();
            let safe_title = title.clone().filter(|t| host_manager::cmd_safe(t));
            StartPlan {
                command: host_manager::wrapper_command(&wrapper, &id, false, r.chat, safe_title.as_deref())?,
                session_id: id,
                provider: "Claude".into(),
                title: safe_title,
                kind: if r.chat { CHAT_KIND.into() } else { String::new() },
                profile: HERETIC.into(),
                ..base
            }
        }
        // A chat has no thread until its app server starts one; the model and effort go with the first turn.
        "codex" if r.chat => StartPlan {
            provider: "Codex".into(),
            command: host_manager::codex_chat_command()?,
            kind: CHAT_KIND.into(),
            restore: Some(ChatRestore {
                mode: host_manager::codex_chat_mode(&settings.codex_flags).into(),
                effort: r.effort.trim().into(),
                model: r.model.trim().into(),
            }),
            ..base
        },
        "codex" => StartPlan {
            provider: "Codex".into(),
            command: host_manager::new_codex_command(&settings.codex_flags, &r.model, &r.effort),
            ..base
        },
        "agy" if r.chat => StartPlan {
            provider: "Agy".into(),
            command: host_manager::agy_chat_command(host_manager::AGY_DEFAULT_FLAGS)?,
            kind: CHAT_KIND.into(),
            restore: Some(host_manager::agy_chat_defaults(&r.model, &r.effort)),
            ..base
        },
        "agy" => StartPlan {
            provider: "Agy".into(),
            command: host_manager::new_agy_command(host_manager::AGY_DEFAULT_FLAGS),
            title: Some(title.unwrap_or_else(|| "AGY".into())),
            ..base
        },
        // OpenCode is a chat only here: there is no terminal session of it to start.
        "opencode" => StartPlan {
            provider: "OpenCode".into(),
            command: host_manager::opencode_chat_command()?,
            kind: CHAT_KIND.into(),
            restore: Some(ChatRestore { mode: String::new(), effort: r.effort.trim().into(), model: r.model.trim().into() }),
            ..base
        },
        "aeh" => StartPlan {
            provider: "Aeh".into(),
            command: host_manager::aeh_chat_command()?,
            kind: CHAT_KIND.into(),
            restore: Some(ChatRestore { mode: String::new(), effort: r.effort.trim().into(), model: r.model.trim().into() }),
            ..base
        },
        "shell" | "terminal" => StartPlan {
            provider: "Shell".into(),
            title: Some("Terminal".into()),
            prompt: String::new(),
            ..base
        },
        _ => return Ok(None),
    };
    Ok(Some(plan))
}

pub fn start(plan: &StartPlan) -> Result<HostRecord, String> {
    host_manager::spawn(
        &plan.session_id,
        &plan.provider,
        &plan.command,
        &plan.cwd,
        plan.title.as_deref(),
        &plan.prompt,
        &plan.profile,
        &plan.kind,
        plan.restore.as_ref(),
    )
}

/// Folders a phone can pick from: the deck's recent list, home first, no duplicates.
pub fn folders(settings: &Settings) -> Vec<String> {
    let mut list = vec![home()];
    for f in &settings.recent_folders {
        if !list.iter().any(|l| l.to_lowercase() == f.to_lowercase()) {
            list.push(f.clone());
        }
    }
    list
}

#[cfg(test)]
mod tests {
    use super::*;
    use sd_host::chat_stream::PROTOCOL_FLAGS;
    use sd_host::codex_chat::{ASK, FULL};

    fn settings() -> Settings {
        Settings {
            resume_flags: "--dangerously-skip-permissions".into(),
            codex_flags: "--dangerously-bypass-approvals-and-sandbox".into(),
            recent_folders: vec![r"C:\x".into(), r"C:\y".into()],
            ..Default::default()
        }
    }

    fn req(provider: &str, cwd: &str) -> StartRequest {
        StartRequest { provider: provider.into(), cwd: cwd.into(), ..Default::default() }
    }

    fn planned(r: &StartRequest, s: &Settings) -> StartPlan {
        plan(r, s).unwrap().unwrap()
    }

    #[test]
    fn each_provider_gets_the_command_the_deck_itself_would_run() {
        let home = home();
        let claude = planned(&StartRequest { name: "my work".into(), prompt: "hello".into(), ..req("claude", &home) }, &settings());
        assert_eq!(claude.provider, "Claude");
        assert_eq!(claude.session_id.len(), 36);
        assert!(claude.command.starts_with(&format!("claude --session-id {} --name \"my work\" --dangerously-skip-permissions", claude.session_id)), "{}", claude.command);
        assert_eq!(claude.title.as_deref(), Some("my work"));
        assert_eq!(claude.prompt, "hello");

        let codex = planned(&req("Codex", &home), &settings());
        assert_eq!((codex.provider.as_str(), codex.session_id.as_str()), ("Codex", ""));
        assert!(codex.command.starts_with("codex --dangerously-bypass-approvals-and-sandbox"));

        let agy = planned(&req("agy", &home), &settings());
        assert_eq!(agy.provider, "Agy");
        assert!(agy.command.starts_with("agy --dangerously-skip-permissions --add-dir"), "{}", agy.command);
        assert_eq!(agy.title.as_deref(), Some("AGY"));

        let shell = planned(&req("shell", &home), &settings());
        assert_eq!((shell.provider.as_str(), shell.command.as_str(), shell.title.as_deref()), ("Shell", "", Some("Terminal")));
    }

    #[test]
    fn agy_and_opencode_chats_run_their_acp_servers_and_opencode_is_only_a_chat() {
        const AGY: &str = r"C:\Users\x\AppData\Local\agy\bin\agy.exe";
        const OPENCODE: &str = r"C:\nvm4w\nodejs\node_modules\@opencode\cli\bin\opencode.exe";
        let _seams = crate::native::seams();
        let home = home();
        host_manager::use_locators(None, None, Some(AGY), Some(OPENCODE));
        assert!(PROVIDERS.contains(&"OpenCode"));

        let agy_default = planned(&StartRequest { chat: true, ..req("agy", &home) }, &settings());
        assert_eq!(
            agy_default.restore,
            Some(ChatRestore { mode: String::new(), effort: host_manager::AGY_DEFAULT_EFFORT.into(), model: host_manager::AGY_DEFAULT_MODEL.into() })
        );

        let agy = planned(
            &StartRequest { prompt: "hello".into(), model: " gemini-4-argon ".into(), effort: "high ".into(), chat: true, ..req("agy", &home) },
            &settings(),
        );
        assert_eq!(
            (agy.kind.as_str(), agy.provider.as_str(), agy.session_id.as_str(), agy.command.clone(), agy.prompt.as_str(), agy.title.clone()),
            (CHAT_KIND, "Agy", "", format!("\"{AGY}\" acp --dangerously-skip-permissions"), "hello", None)
        );
        assert_eq!(agy.restore, Some(ChatRestore { mode: String::new(), effort: "high".into(), model: "gemini-4-argon".into() }));

        for chat in [false, true] {
            let open = planned(
                &StartRequest { prompt: "hi".into(), model: "opencode/big-pickle".into(), effort: "max".into(), chat, ..req("OpenCode", &home) },
                &settings(),
            );
            assert_eq!(
                (open.kind.as_str(), open.provider.as_str(), open.session_id.as_str(), open.command.clone(), open.prompt.as_str()),
                (CHAT_KIND, "OpenCode", "", format!("\"{OPENCODE}\" acp"), "hi")
            );
            assert_eq!(open.restore, Some(ChatRestore { mode: String::new(), effort: "max".into(), model: "opencode/big-pickle".into() }));
        }

        assert_eq!(host_manager::agy_chat_command("  ").unwrap(), format!("\"{AGY}\" acp"));
        assert_eq!(host_manager::agy_chat_command(" --yolo ").unwrap(), format!("\"{AGY}\" acp --yolo"));
        assert_eq!(host_manager::translated_chat_command(crate::types::SessionProvider::Agy).unwrap(), format!("\"{AGY}\" acp --dangerously-skip-permissions"));
        assert_eq!(host_manager::translated_chat_command(crate::types::SessionProvider::OpenCode).unwrap(), format!("\"{OPENCODE}\" acp"));
        assert!(host_manager::translated_chat_command(crate::types::SessionProvider::Claude).is_err());

        host_manager::use_locators(None, None, None, None);
        assert!(host_manager::agy_chat_command("").unwrap_err().contains("agy.exe"));
        assert!(host_manager::opencode_chat_command().unwrap_err().contains("opencode"));
        assert!(plan(&req("opencode", &home), &settings()).is_err());
        assert!(plan(&StartRequest { chat: true, ..req("agy", &home) }, &settings()).is_err());
        assert!(planned(&req("agy", &home), &settings()).command.starts_with("agy "));
        host_manager::reset_locators();
    }

    #[test]
    fn aeh_runs_its_acp_server_and_is_only_a_chat() {
        const AEH: &str = r"C:\Users\x\.local\bin\aeh.exe";
        let _seams = crate::native::seams();
        let home = home();
        host_manager::AEH_EXE_LOCATOR.set(Some(std::sync::Arc::new(|| Some(AEH.to_string()))));
        assert!(PROVIDERS.contains(&"Aeh"));

        for chat in [false, true] {
            let aeh = planned(
                &StartRequest { prompt: "hi".into(), model: "anthropic/claude-opus-5-6".into(), effort: "high".into(), chat, ..req("Aeh", &home) },
                &settings(),
            );
            assert_eq!(
                (aeh.kind.as_str(), aeh.provider.as_str(), aeh.session_id.as_str(), aeh.command.clone(), aeh.prompt.as_str()),
                (CHAT_KIND, "Aeh", "", format!("\"{AEH}\" acp"), "hi")
            );
            assert_eq!(aeh.restore, Some(ChatRestore { mode: String::new(), effort: "high".into(), model: "anthropic/claude-opus-5-6".into() }));
        }
        assert_eq!(host_manager::translated_chat_command(crate::types::SessionProvider::Aeh).unwrap(), format!("\"{AEH}\" acp"));

        host_manager::AEH_EXE_LOCATOR.set(Some(std::sync::Arc::new(|| None)));
        assert!(host_manager::aeh_chat_command().unwrap_err().contains("aeh.exe"));
        assert!(plan(&req("aeh", &home), &settings()).is_err());
        host_manager::reset_locators();
    }

    #[test]
    fn an_unknown_provider_or_a_missing_folder_is_refused_and_an_empty_folder_means_home() {
        let home = home();
        assert_eq!(plan(&req("vim", &home), &settings()), Ok(None));
        let missing = std::env::temp_dir().join(format!("sd-no-such-folder-{}", uuid::Uuid::new_v4().simple()));
        assert_eq!(plan(&req("claude", &missing.to_string_lossy()), &settings()), Ok(None));
        assert_eq!(planned(&req("claude", ""), &settings()).cwd, home);
    }

    #[test]
    fn folders_offered_to_a_phone_start_with_home_and_skip_duplicates() {
        let home = home();
        let s = Settings { recent_folders: vec![r"C:\x".into(), home.to_uppercase(), r"C:\x".into()], ..Default::default() };
        assert_eq!(folders(&s), vec![home, r"C:\x".to_string()]);
    }

    #[test]
    fn a_new_claude_chat_starts_on_the_default_model_unless_one_was_asked_for() {
        let _seams = crate::native::seams();
        host_manager::use_locators(Some(r"C:\Tools\claude.exe"), None, None, None);
        let home = home();
        let s = Settings { resume_flags: "--dangerously-skip-permissions".into(), ..Default::default() };
        assert!(planned(&StartRequest { chat: true, ..req("claude", &home) }, &s).command.contains("--model \"default\""));
        let asked = planned(&StartRequest { model: "sonnet".into(), chat: true, ..req("claude", &home) }, &s).command;
        assert!(asked.contains("--model \"sonnet\""));
        assert!(!asked.contains("\"default\""));
        assert!(!planned(&req("claude", &home), &s).command.contains("--model"));
        host_manager::reset_locators();
    }

    #[test]
    fn a_chat_plan_runs_the_protocol_and_a_codex_chat_carries_its_mode_to_the_host() {
        let _seams = crate::native::seams();
        host_manager::use_locators(Some(r"C:\Tools\claude bin\claude.exe"), Some(r"C:\Tools\codex.exe"), None, None);
        let home = home();
        let s = Settings { resume_flags: "--dangerously-skip-permissions".into(), ..Default::default() };

        let chat = planned(&StartRequest { name: "notes".into(), prompt: "hello".into(), chat: true, ..req("claude", &home) }, &s);
        assert_eq!((chat.kind.as_str(), chat.provider.as_str(), chat.title.as_deref(), chat.prompt.as_str()), (CHAT_KIND, "Claude", Some("notes"), "hello"));
        assert!(chat.command.contains(&format!("{PROTOCOL_FLAGS} --session-id {} --name \"notes\"", chat.session_id)), "{}", chat.command);
        assert_eq!(planned(&req("claude", &home), &s).kind, "");
        assert_eq!(planned(&req("codex", &home), &s).kind, "");

        let asks = planned(
            &StartRequest { prompt: "hello".into(), model: "gpt-6-astra".into(), effort: "high".into(), chat: true, ..req("codex", &home) },
            &Settings { codex_flags: String::new(), ..Default::default() },
        );
        assert_eq!(
            (asks.kind.as_str(), asks.provider.as_str(), asks.session_id.as_str(), asks.command.as_str(), asks.prompt.as_str()),
            (CHAT_KIND, "Codex", "", "\"C:\\Tools\\codex.exe\" app-server", "hello")
        );
        assert_eq!(asks.restore, Some(ChatRestore { mode: ASK.into(), effort: "high".into(), model: "gpt-6-astra".into() }));
        let full = planned(&StartRequest { chat: true, ..req("codex", &home) }, &settings());
        assert_eq!(full.restore, Some(ChatRestore { mode: FULL.into(), effort: String::new(), model: String::new() }));
        host_manager::reset_locators();
    }

    #[test]
    fn a_start_request_for_heretic_is_a_claude_session_of_the_heretic_profile_or_nothing() {
        let _seams = crate::native::seams();
        let dir = tempfile::tempdir().unwrap();
        let dir_s = dir.path().to_string_lossy().into_owned();
        let script = dir.path().join("claude-heretic.cmd").to_string_lossy().into_owned();
        let config = dir.path().join("cfg").to_string_lossy().into_owned();
        std::fs::write(&script, format!("set \"CLAUDE_CONFIG_DIR={config}\"\r\nclaude %*\r\n")).unwrap();
        claude_profiles::use_heretic_script(Some(script.clone()));
        let s = Settings { resume_flags: "--model opus --dangerously-skip-permissions".into(), ..Default::default() };

        let chat = planned(&StartRequest { name: "typed & unsafe".into(), model: "opus".into(), chat: true, ..req("Heretic", &dir_s) }, &s);
        assert_eq!((chat.provider.as_str(), chat.profile.as_str(), chat.kind.as_str(), chat.cwd.as_str()), ("Claude", "heretic", CHAT_KIND, dir_s.as_str()));
        assert!(uuid::Uuid::try_parse(&chat.session_id).is_ok());
        let wrapper = claude_profiles::ClaudeWrapper::new("heretic", &script, &config);
        assert_eq!(chat.command, host_manager::wrapper_command(&wrapper, &chat.session_id, false, true, None).unwrap());
        assert_eq!(chat.title, None);
        assert!(!chat.command.contains("opus"));
        assert!(!chat.command.contains("typed"));

        let named = planned(&StartRequest { name: "Auth fix".into(), chat: true, ..req("Heretic", &dir_s) }, &s);
        assert_eq!(named.title.as_deref(), Some("Auth fix"));
        assert!(named.command.contains("--name \"Auth fix\""), "{}", named.command);

        let terminal = planned(&req("heretic", &dir_s), &s);
        assert_eq!((terminal.provider.as_str(), terminal.profile.as_str(), terminal.kind.as_str()), ("Claude", "heretic", ""));
        assert!(terminal.command.starts_with(&format!("& '{script}' --session-id {} --dangerously-skip-permissions", terminal.session_id)));
        assert!(PROVIDERS.contains(&"Heretic"));

        claude_profiles::use_heretic_script(None);
        assert!(plan(&StartRequest { chat: true, ..req("Heretic", &dir_s) }, &s).is_err());
        claude_profiles::reset_heretic_script();
    }
}
