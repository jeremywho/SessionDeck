//! Slash commands: what is being typed, what is offered (the agent's own plus the ones the pane answers), how
//! they rank, and what each pane-handled command asks for.

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SlashCommand {
    pub name: String,
    pub description: String,
    pub hint: String,
    /// What follows the name is optional, so Enter on it in the menu runs it as it stands.
    pub bare: bool,
}

impl SlashCommand {
    fn own(name: &str, description: &str, hint: &str, bare: bool) -> Self {
        Self { name: name.into(), description: description.into(), hint: hint.into(), bare }
    }
}

/// What the host and pane can do beyond the agent's own commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CommandCaps {
    pub reload: bool,
    pub swarm_board: bool,
    pub mcp: bool,
    pub fork: bool,
    pub cd: bool,
    pub btw: bool,
}

/// What follows a leading `/` while the message is still that one word; `None` when it is not a command being typed.
pub fn command_query(message: &str) -> Option<&str> {
    let rest = message.strip_prefix('/')?;
    (!rest.chars().any(char::is_whitespace)).then_some(rest)
}

/// The commands whose name holds `query`: the exact name, then those that start with it, then the rest, each in
/// the order given.
pub fn match_commands<'a>(commands: &'a [SlashCommand], query: &str) -> Vec<&'a SlashCommand> {
    let q = query.to_lowercase();
    let mut hits: Vec<(u8, usize, &SlashCommand)> = commands
        .iter()
        .enumerate()
        .filter_map(|(i, c)| {
            let n = c.name.to_lowercase();
            if !n.contains(&q) {
                return None;
            }
            Some((if n == q { 0 } else if n.starts_with(&q) { 1 } else { 2 }, i, c))
        })
        .collect();
    hits.sort_by_key(|&(rank, i, _)| (rank, i));
    hits.into_iter().map(|(_, _, c)| c).collect()
}

/// The agent's commands with the ones the pane answers itself, gated by host revision and capability.
pub fn offered_commands(commands: &[SlashCommand], host_revision: u32, caps: CommandCaps) -> Vec<SlashCommand> {
    let mut extras = Vec::new();
    if caps.swarm_board {
        extras.push(SlashCommand::own("swarm board", "Open the live swarm board (Alt+S)", "[--channel <name>]", true));
    }
    if caps.mcp {
        extras.push(SlashCommand::own("mcp", "Manage MCP servers", "[list|enable|disable|add|remove]", true));
    }
    if caps.fork {
        extras.push(SlashCommand::own("fork", "Fork this conversation into a new branch", "", true));
    }
    if caps.cd {
        extras.push(SlashCommand::own("cd", "Change working directory", "<path>", true));
    }
    if caps.btw {
        extras.push(SlashCommand::own("btw", "Ask a quick side question without interrupting the turn", "<question>", true));
    }
    let own = if host_revision < 4 {
        if extras.is_empty() {
            return commands.to_vec();
        }
        extras
    } else {
        let mut own = vec![SlashCommand::own("resume", "Resume a conversation from this folder", "", false)];
        if host_revision >= 5 {
            own.push(SlashCommand::own("rename", "Name this session", "<name>", false));
        }
        if caps.reload {
            own.push(SlashCommand::own("skills", "List skills and commands, or reload them", "[reload]", true));
        }
        own.extend(extras);
        own
    };
    let rest = commands.iter().filter(|c| !own.iter().any(|o| o.name == c.name)).cloned();
    own.iter().cloned().chain(rest).collect()
}

/// `/^\/name(?:\s+([\s\S]*))?$/` on the trimmed message; the remainder, untrimmed.
fn command_rest<'a>(message: &'a str, name: &str, ignore_case: bool) -> Option<&'a str> {
    let m = message.trim();
    let head = m.get(..name.len() + 1)?;
    let matches = if ignore_case { head.eq_ignore_ascii_case(&format!("/{name}")) } else { head == format!("/{name}") };
    if !matches {
        return None;
    }
    let rest = &m[name.len() + 1..];
    if rest.is_empty() {
        return Some("");
    }
    rest.starts_with(char::is_whitespace).then(|| rest.trim_start())
}

/// The name `/rename …` asks for, on one line; `None` for any other message.
pub fn rename_asked(message: &str) -> Option<String> {
    command_rest(message, "rename", false).map(|r| crate::js::collapse_ws(r).trim().to_string())
}

/// The side question `/btw …` asks; `None` for any other message.
pub fn btw_asked(message: &str) -> Option<String> {
    command_rest(message, "btw", true).map(|r| r.trim().to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillsAsk {
    List,
    Reload,
    Usage,
}

pub fn skills_asked(message: &str) -> Option<SkillsAsk> {
    let rest = command_rest(message, "skills", false)?.trim().to_lowercase();
    Some(match rest.as_str() {
        "" | "list" => SkillsAsk::List,
        "reload" => SkillsAsk::Reload,
        _ => SkillsAsk::Usage,
    })
}

/// Splits arguments as a shell would: quotes group, and `\"` / `\\` escape inside double quotes.
pub fn parse_shell_args(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let (mut cur, mut quote, mut had) = (String::new(), None::<char>, false);
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else if ch == '\\' && q == '"' && matches!(chars.get(i + 1), Some('"' | '\\')) {
                i += 1;
                cur.push(chars[i]);
            } else {
                cur.push(ch);
            }
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
            had = true;
        } else if ch.is_whitespace() {
            if had {
                out.push(std::mem::take(&mut cur));
                had = false;
            }
        } else {
            cur.push(ch);
            had = true;
        }
        i += 1;
    }
    if had {
        out.push(cur);
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpAsk {
    Open,
    List,
    Toggle { name: String, disabled: bool },
    Remove { name: String },
    AddHttp { scope: String, name: String, url: String },
    AddStdio { scope: String, name: String, command: String, args: Vec<String> },
    Usage,
}

/// What `/mcp` asks for; `None` when the message is not that command (`/mcp-app-development` is not).
pub fn mcp_asked(message: &str) -> Option<McpAsk> {
    let rest = command_rest(message, "mcp", true)?.trim();
    if rest.is_empty() {
        return Some(McpAsk::Open);
    }
    let parts = parse_shell_args(rest);
    let Some(first) = parts.first() else { return Some(McpAsk::Open) };
    let sub = first.to_lowercase();
    Some(match (sub.as_str(), parts.len()) {
        ("open", 1) => McpAsk::Open,
        ("list" | "ls", 1) => McpAsk::List,
        ("enable" | "disable", 2) => McpAsk::Toggle { name: parts[1].clone(), disabled: sub == "disable" },
        ("remove" | "rm" | "delete", 2) => McpAsk::Remove { name: parts[1].clone() },
        ("add", _) => {
            let mut scope = "global";
            let mut idx = 1;
            while idx < parts.len() && parts[idx].starts_with("--") {
                match parts[idx].as_str() {
                    "--workspace" => scope = "workspace",
                    "--global" => scope = "global",
                    _ => return Some(McpAsk::Usage),
                }
                idx += 1;
            }
            if parts.len() - idx < 2 {
                return Some(McpAsk::Usage);
            }
            let (name, target, args) = (parts[idx].clone(), parts[idx + 1].clone(), parts[idx + 2..].to_vec());
            let lower = target.to_lowercase();
            if lower.starts_with("http://") || lower.starts_with("https://") {
                if !args.is_empty() {
                    return Some(McpAsk::Usage);
                }
                McpAsk::AddHttp { scope: scope.into(), name, url: target }
            } else {
                McpAsk::AddStdio { scope: scope.into(), name, command: target, args }
            }
        }
        _ => McpAsk::Usage,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwarmBoardAsk {
    /// Empty for every channel.
    Channel(String),
    Usage,
}

fn is_channel(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// What `/swarm board` asks for; ordinary `/swarm …` prompts are left alone.
pub fn swarm_board_asked(message: &str) -> Option<SwarmBoardAsk> {
    let m = message.trim();
    let after = m.get(..6).filter(|h| h.eq_ignore_ascii_case("/swarm")).map(|_| &m[6..])?;
    let spaced = after.trim_start();
    if spaced.len() == after.len() {
        return None;
    }
    let tail = spaced.get(..5).filter(|h| h.eq_ignore_ascii_case("board")).map(|_| &spaced[5..])?;
    if !tail.is_empty() && !tail.starts_with(char::is_whitespace) {
        return None;
    }
    let parts: Vec<&str> = tail.split_whitespace().collect();
    Some(match parts.as_slice() {
        [] => SwarmBoardAsk::Channel(String::new()),
        [one] => match one.strip_prefix("--channel=") {
            Some(c) if is_channel(c) => SwarmBoardAsk::Channel(c.into()),
            Some(_) => SwarmBoardAsk::Usage,
            None if is_channel(one) => SwarmBoardAsk::Channel((*one).into()),
            None => SwarmBoardAsk::Usage,
        },
        [flag, c] if (*flag == "--channel" || *flag == "-c") && is_channel(c) => SwarmBoardAsk::Channel((*c).into()),
        _ => SwarmBoardAsk::Usage,
    })
}

/// The coordinator's `open_board` hint, which the pane answers with its own board.
pub fn is_open_board_hint(text: &str) -> bool {
    let lower = text.trim().to_lowercase();
    let mut rest = lower.as_str();
    for (i, part) in ["run", "/swarm", "board", "(default shortcut alt+s)", "to open the live board"].iter().enumerate() {
        if i > 0 {
            let spaced = rest.trim_start();
            if spaced.len() == rest.len() {
                return false;
            }
            rest = spaced;
        }
        match rest.strip_prefix(part) {
            Some(r) => rest = r,
            None => return false,
        }
    }
    rest.is_empty() || rest == "."
}

/// A conversation offered by `/resume`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SessionEntry {
    pub id: String,
    pub title: String,
    pub at: i64,
    pub live: bool,
}

/// The conversations whose name holds every word typed, in the order given.
pub fn filter_sessions<'a>(sessions: &'a [SessionEntry], typed: &str) -> Vec<&'a SessionEntry> {
    let words: Vec<String> = typed.to_lowercase().split_whitespace().map(String::from).collect();
    sessions
        .iter()
        .filter(|s| {
            let t = s.title.to_lowercase();
            words.iter().all(|w| t.contains(w.as_str()))
        })
        .collect()
}

/// The commands and skills an agent offers, as one line.
pub fn skills_note(agent: &str, commands: &[SlashCommand]) -> String {
    if commands.is_empty() {
        return format!("{agent} has said no commands or skills. /skills reload reads them from disk.");
    }
    let names: Vec<String> = commands.iter().map(|c| format!("/{}", c.name)).collect();
    format!("{agent} offers {} commands and skills: {}. /skills reload reads them again from disk.", names.len(), names.join(", "))
}

/// What a `/skills reload` found, as one line.
pub fn reload_note(count: u64, added: &[String], removed: &[String], changed: &[String]) -> String {
    let parts: Vec<String> = [("Added", added), ("Removed", removed), ("Updated", changed)]
        .iter()
        .filter(|(_, names)| !names.is_empty())
        .map(|(what, names)| format!("{what}: {}.", names.iter().map(|n| format!("/{n}")).collect::<Vec<_>>().join(", ")))
        .collect();
    if parts.is_empty() {
        format!("Skills reloaded: the same {count} commands and skills.")
    } else {
        format!("Skills reloaded. {}", parts.join(" "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmds(names: &[&str]) -> Vec<SlashCommand> {
        names.iter().map(|n| SlashCommand { name: (*n).into(), ..Default::default() }).collect()
    }

    fn names(list: &[SlashCommand]) -> Vec<&str> {
        list.iter().map(|c| c.name.as_str()).collect()
    }

    fn caps() -> CommandCaps {
        CommandCaps::default()
    }

    #[test]
    fn typing_a_slash_lists_the_commands_exact_first_then_prefix_then_substring() {
        assert_eq!(command_query("/"), Some(""));
        assert_eq!(command_query("/comp"), Some("comp"));
        assert_eq!(command_query("/compact now"), None);
        assert_eq!(command_query("see /compact"), None);
        assert_eq!(command_query(" /compact"), None);
        assert_eq!(command_query(""), None);
        let commands = cmds(&["recompact", "compact", "model", "compact-all", "Context"]);
        let hit = |q: &str| match_commands(&commands, q).iter().map(|c| c.name.clone()).collect::<Vec<_>>();
        assert_eq!(hit(""), ["recompact", "compact", "model", "compact-all", "Context"]);
        assert_eq!(hit("compact"), ["compact", "compact-all", "recompact"]);
        assert_eq!(hit("CO"), ["compact", "compact-all", "Context", "recompact"]);
        assert!(hit("zzz").is_empty());
    }

    #[test]
    fn resume_is_offered_first_to_a_host_that_can_move_between_conversations() {
        let cli = cmds(&["compact", "context"]);
        assert_eq!(names(&offered_commands(&cli, 3, caps())), ["compact", "context"]);
        let four = offered_commands(&cli, 4, caps());
        assert_eq!(names(&four), ["resume", "compact", "context"]);
        assert_eq!(four[0].hint, "");
        let mut both = cli.clone();
        both.push(SlashCommand { name: "resume".into(), description: "the CLI one".into(), ..Default::default() });
        let both = offered_commands(&both, 4, caps());
        assert_eq!(names(&both), ["resume", "compact", "context"]);
        assert_ne!(both[0].description, "the CLI one");
        assert_eq!(match_commands(&offered_commands(&cli, 4, caps()), "res").len(), 1);
    }

    #[test]
    fn rename_is_the_panes_from_revision_5_and_the_clis_before() {
        let mut cli = cmds(&["compact"]);
        cli.push(SlashCommand { name: "rename".into(), description: "the CLI one".into(), ..Default::default() });
        let four: Vec<String> = offered_commands(&cli, 4, caps()).iter().map(|c| format!("{}:{}", c.name, c.description)).collect();
        assert_eq!(four, ["resume:Resume a conversation from this folder", "compact:", "rename:the CLI one"]);
        let five = offered_commands(&cli, 5, caps());
        assert_eq!(names(&five), ["resume", "rename", "compact"]);
        assert_eq!((five[1].description.as_str(), five[1].hint.as_str()), ("Name this session", "<name>"));
        assert_eq!(names(&offered_commands(&cmds(&["goal"]), 5, caps())), ["resume", "rename", "goal"]);
    }

    #[test]
    fn host_handled_commands_are_gated_by_capability() {
        let base = cmds(&["swarm"]);
        let board = |rev, swarm_board| offered_commands(&base, rev, CommandCaps { reload: true, swarm_board, ..caps() }).iter().any(|c| c.name == "swarm board");
        assert!(!board(7, false));
        assert!(board(7, true));
        assert!(board(3, true));
        assert!(!board(3, false));
        let skills = |reload| offered_commands(&base, 6, CommandCaps { reload, ..caps() }).iter().any(|c| c.name == "skills");
        assert!(skills(true) && !skills(false));

        let agent = cmds(&["goal", "mcp-app-development"]);
        let mcp = |rev, on| offered_commands(&agent, rev, CommandCaps { mcp: on, ..caps() });
        assert!(!mcp(6, false).iter().any(|c| c.name == "mcp"));
        assert!(mcp(6, true).iter().any(|c| c.name == "mcp"));
        assert!(mcp(2, true).iter().any(|c| c.name == "mcp"));
        let with = mcp(6, true);
        let hit = match_commands(&with, "mcp");
        assert_eq!((hit[0].name.as_str(), hit[1].name.as_str()), ("mcp", "mcp-app-development"));
        for (flag, name) in [("fork", "fork"), ("cd", "cd"), ("btw", "btw")] {
            let c = CommandCaps { fork: flag == "fork", cd: flag == "cd", btw: flag == "btw", ..caps() };
            assert!(offered_commands(&[], 11, c).iter().any(|x| x.name == name));
            assert!(!offered_commands(&[], 11, caps()).iter().any(|x| x.name == name));
        }
    }

    #[test]
    fn rename_asks_for_the_name_on_one_line_and_only_rename_asks() {
        assert_eq!(rename_asked("/rename ship the thing").as_deref(), Some("ship the thing"));
        assert_eq!(rename_asked("  /rename   ship \n  the\tthing  ").as_deref(), Some("ship the thing"));
        assert_eq!(rename_asked("/rename").as_deref(), Some(""));
        assert_eq!(rename_asked("/rename   ").as_deref(), Some(""));
        assert_eq!(rename_asked("/rename /resume").as_deref(), Some("/resume"));
        for other in ["/renamed it", "/renameship", "please /rename this", "/resume", "rename this", "/Rename x", ""] {
            assert_eq!(rename_asked(other), None, "{other}");
        }
    }

    #[test]
    fn skills_and_btw_parse_their_forms() {
        assert_eq!(skills_asked("/skills"), Some(SkillsAsk::List));
        assert_eq!(skills_asked("/skills list"), Some(SkillsAsk::List));
        assert_eq!(skills_asked(" /skills RELOAD "), Some(SkillsAsk::Reload));
        assert_eq!(skills_asked("/skills nonsense"), Some(SkillsAsk::Usage));
        assert_eq!(skills_asked("/skillsx"), None);
        assert_eq!(btw_asked("/btw what is the default port?").as_deref(), Some("what is the default port?"));
        assert_eq!(btw_asked("/BTW  x ").as_deref(), Some("x"));
        assert_eq!(btw_asked("/btw").as_deref(), Some(""));
        assert_eq!(btw_asked("/btwx foo"), None);
        assert_eq!(btw_asked("regular message"), None);
    }

    #[test]
    fn mcp_parses_its_subcommands_without_hijacking_longer_names() {
        assert_eq!(parse_shell_args(r#"-y "@mcp/fs" "path with \"quote\"""#), ["-y", "@mcp/fs", "path with \"quote\""]);
        assert_eq!(parse_shell_args("a '' b"), ["a", "", "b"]);
        assert_eq!(mcp_asked("/mcp"), Some(McpAsk::Open));
        assert_eq!(mcp_asked("/MCP open"), Some(McpAsk::Open));
        assert_eq!(mcp_asked("/mcp list"), Some(McpAsk::List));
        assert_eq!(mcp_asked("/mcp ls"), Some(McpAsk::List));
        assert_eq!(mcp_asked("/mcp enable suno"), Some(McpAsk::Toggle { name: "suno".into(), disabled: false }));
        assert_eq!(mcp_asked("/mcp disable suno"), Some(McpAsk::Toggle { name: "suno".into(), disabled: true }));
        assert_eq!(mcp_asked("/mcp remove suno"), Some(McpAsk::Remove { name: "suno".into() }));
        assert_eq!(
            mcp_asked("/mcp add suno https://api.suno.com/mcp"),
            Some(McpAsk::AddHttp { scope: "global".into(), name: "suno".into(), url: "https://api.suno.com/mcp".into() })
        );
        assert_eq!(
            mcp_asked(r#"/mcp add --workspace fs npx -y "@modelcontextprotocol/server-filesystem" ."#),
            Some(McpAsk::AddStdio {
                scope: "workspace".into(),
                name: "fs".into(),
                command: "npx".into(),
                args: vec!["-y".into(), "@modelcontextprotocol/server-filesystem".into(), ".".into()],
            })
        );
        assert_eq!(mcp_asked("/mcp bogus"), Some(McpAsk::Usage));
        assert_eq!(mcp_asked("/mcp add onlyname"), Some(McpAsk::Usage));
        assert_eq!(mcp_asked("/mcp add suno https://api.suno.com/mcp extra"), Some(McpAsk::Usage));
        assert_eq!(mcp_asked("/mcp-app-development"), None);
        assert_eq!(mcp_asked("tell me about /mcp"), None);
    }

    #[test]
    fn swarm_board_parses_its_channel_and_leaves_plain_swarm_prompts_alone() {
        let ch = |c: &str| Some(SwarmBoardAsk::Channel(c.into()));
        assert_eq!(swarm_board_asked("/swarm board"), ch(""));
        assert_eq!(swarm_board_asked("  /SWARM   BOARD  "), ch(""));
        assert_eq!(swarm_board_asked("/swarm board --channel parser"), ch("parser"));
        assert_eq!(swarm_board_asked("/swarm board --channel=ui-2"), ch("ui-2"));
        assert_eq!(swarm_board_asked("/swarm board -c main"), ch("main"));
        assert_eq!(swarm_board_asked("/swarm board parser"), ch("parser"));
        assert_eq!(swarm_board_asked("/swarm board --unknown flag"), Some(SwarmBoardAsk::Usage));
        assert_eq!(swarm_board_asked("/swarm"), None);
        assert_eq!(swarm_board_asked("/swarm refactor the lexer"), None);
        assert_eq!(swarm_board_asked("/swarm boards"), None);
        assert_eq!(swarm_board_asked("run /swarm board"), None);
        assert!(is_open_board_hint("Run /swarm board (default shortcut alt+s) to open the live board."));
        assert!(is_open_board_hint("  run /swarm board (default shortcut Alt+S) to open the live board  "));
        assert!(!is_open_board_hint("Run /swarm board to open the live board."));
    }

    #[test]
    fn sessions_narrow_by_every_word_typed() {
        let list: Vec<SessionEntry> = [("a", "Fix the login bug"), ("b", "Bees and wasps"), ("c", ""), ("d", "login page copy")]
            .iter()
            .map(|(id, title)| SessionEntry { id: (*id).into(), title: (*title).into(), ..Default::default() })
            .collect();
        let ids = |t: &str| filter_sessions(&list, t).iter().map(|s| s.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(""), ["a", "b", "c", "d"]);
        assert_eq!(ids("   "), ["a", "b", "c", "d"]);
        assert_eq!(ids("LOGIN"), ["a", "d"]);
        assert_eq!(ids("bug login"), ["a"]);
        assert!(ids("zebra").is_empty());
    }

    #[test]
    fn skills_and_reload_notes_say_what_there_is() {
        assert_eq!(skills_note("Antigravity", &cmds(&["a", "b"])), "Antigravity offers 2 commands and skills: /a, /b. /skills reload reads them again from disk.");
        assert_eq!(skills_note("OpenCode", &[]), "OpenCode has said no commands or skills. /skills reload reads them from disk.");
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        assert_eq!(reload_note(16, &s(&["rigprobe-two"]), &[], &[]), "Skills reloaded. Added: /rigprobe-two.");
        assert_eq!(reload_note(15, &s(&["a", "b"]), &s(&["c"]), &s(&["d"])), "Skills reloaded. Added: /a, /b. Removed: /c. Updated: /d.");
        assert_eq!(reload_note(0, &[], &[], &[]), "Skills reloaded: the same 0 commands and skills.");
    }
}
