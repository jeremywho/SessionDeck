//! A view's reading of the model: one block per row, each with what it needs to be drawn and a `rev` that moves
//! whenever it should be drawn again.

use serde_json::Value;

use crate::diff::{DiffResult, UnifiedDiffSummary, edit_diff, parse_unified_diff};
use crate::gist::{plan_exits, post_folds, thought_gist};
use crate::js::{clip, collapse_ws, ellipsize, str_of, utf16_len};
use crate::model::{
    ChatItem, ChatModel, Decision, Guardian, ItemBody, ItemKey, Note, ReqIdx, RequestKind, SUB_SHOWN, SubEntry, SwarmPost, SwarmRoster, TextBlock, ToolCall, ToolIdx,
    UserMessage, outlives_turn,
};

/// How a call stands, as its row says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolState {
    /// It, or a call its subagent made, waits on the person.
    Asking,
    Running,
    /// A timer that has been set and waits to fire.
    Waiting,
    Done,
    Error,
    Denied,
    Stopped,
}

impl ToolState {
    pub fn word(self) -> Option<&'static str> {
        match self {
            ToolState::Asking => Some("answer required"),
            ToolState::Running => Some("running"),
            ToolState::Waiting => Some("waiting"),
            ToolState::Error => Some("failed"),
            ToolState::Denied => Some("declined"),
            ToolState::Stopped => Some("stopped"),
            ToolState::Done => None,
        }
    }
}

/// What the call was asked to do, in the shape easiest to read.
#[derive(Debug, Clone, PartialEq)]
pub enum ToolDetail {
    None,
    EditDiff(DiffResult),
    UnifiedDiff(UnifiedDiffSummary),
    WriteFile(String),
    ShellCommand(String),
    SubagentPrompt(String),
    Json(String),
}

/// What the call came back with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolOutput {
    None,
    /// A line that only says it worked.
    Verdict(String),
    Block { text: String, error: bool },
    /// A command's output while it runs.
    Live(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlwaysOffer {
    pub label: String,
    pub detail: String,
}

/// What a call asks of the person, beside its detail.
#[derive(Debug, Clone, PartialEq)]
pub enum Interaction {
    None,
    /// An open permission request, with what the CLI offers to remember when there is one it can put in words.
    Permission { request: ReqIdx, always: Option<AlwaysOffer> },
    /// `AskUserQuestion`, or an MCP elicitation drawn as one.
    Question { request: Option<ReqIdx>, elicitation: bool },
    /// `ExitPlanMode`: the plan and the modes it can be approved into.
    Plan { request: Option<ReqIdx>, text: String, exits: Vec<String> },
}

#[derive(Debug, Clone, PartialEq)]
pub enum SubView {
    Tool(Box<ToolView>),
    Said(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolView {
    pub idx: ToolIdx,
    pub id: String,
    pub name: String,
    pub rev: u64,
    pub state: ToolState,
    pub brief: String,
    pub brief_is_prose: bool,
    pub detail: ToolDetail,
    pub output: ToolOutput,
    pub live_step: String,
    pub interaction: Interaction,
    pub guardian: Option<Guardian>,
    /// Open by itself: it asks the person, or a call under it does.
    pub opens: bool,
    pub is_server_tool: bool,
    /// The latest [`SUB_SHOWN`] steps of its subagent, and how many earlier ones are not shown.
    pub subagents: Vec<SubView>,
    pub subagent_earlier: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunState {
    Asking,
    Running,
    Failed,
    Done,
}

/// A run of calls in a line: how many, of which tools, and how it stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOverview {
    /// The call to name while the run is at work: the latest still going, else the last.
    pub going: ToolIdx,
    pub words: String,
    pub breakdown: String,
    /// What its commands are for, where they say.
    pub about: String,
    pub failed: usize,
    pub asking: bool,
    pub running: bool,
    pub state: RunState,
}

#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum DisplayBlock<'a> {
    TimeDivider { key: ItemKey, at_ms: i64 },
    User { key: ItemKey, rev: u64, message: &'a UserMessage, can_fork: bool, can_rewind: bool, armed_rewind: Option<&'a str> },
    AssistantText { key: ItemKey, rev: u64, block: &'a TextBlock },
    Thinking { key: ItemKey, rev: u64, block: &'a TextBlock, gist: String },
    Note { key: ItemKey, rev: u64, note: &'a Note },
    /// A run's `key` is its stable group id: a run cut by a page boundary keeps the key of the half already shown.
    ToolRun { key: ItemKey, rev: u64, tools: Vec<ToolView>, overview: RunOverview },
    Tool { key: ItemKey, rev: u64, tool: ToolView },
    SwarmRoster { key: ItemKey, rev: u64, roster: &'a SwarmRoster },
    SwarmPost { key: ItemKey, rev: u64, post: &'a SwarmPost, folds: bool, gist: String },
}

impl DisplayBlock<'_> {
    pub fn key(&self) -> ItemKey {
        match self {
            DisplayBlock::TimeDivider { key, .. }
            | DisplayBlock::User { key, .. }
            | DisplayBlock::AssistantText { key, .. }
            | DisplayBlock::Thinking { key, .. }
            | DisplayBlock::Note { key, .. }
            | DisplayBlock::ToolRun { key, .. }
            | DisplayBlock::Tool { key, .. }
            | DisplayBlock::SwarmRoster { key, .. }
            | DisplayBlock::SwarmPost { key, .. } => *key,
        }
    }
}

/// A command the host gives a `summary` of is shown by that: a reader follows a sentence where a long command
/// says nothing at a glance.
pub fn brief_is_prose(input: &Value) -> bool {
    str_of(input, "command").is_some_and(|c| !c.is_empty()) && str_of(input, "summary").is_some_and(|s| !s.trim().is_empty())
}

/// The one-line description beside a tool's name.
pub fn tool_brief(input: &Value) -> String {
    const KEYS: [&str; 9] = ["command", "file_path", "path", "pattern", "description", "prompt", "query", "url", "skill"];
    let prose = if brief_is_prose(input) { str_of(input, "summary").filter(|s| !s.is_empty()) } else { None };
    let mut s = match prose {
        Some(p) => p.to_string(),
        None => KEYS.iter().find_map(|k| input.get(*k).filter(|v| crate::js::truthy(Some(v)))).and_then(Value::as_str).unwrap_or("").to_string(),
    };
    if s.is_empty()
        && let Some(q) = input.get("questions").and_then(Value::as_array).and_then(|q| q.first()).filter(|q| crate::js::truthy(Some(q)))
    {
        s = crate::js::js_text(q.get("question"));
    }
    if s.is_empty()
        && let Some(obj) = input.as_object()
    {
        s = obj.values().find_map(|v| v.as_str().filter(|x| !x.is_empty())).unwrap_or("").to_string();
    }
    ellipsize(collapse_ws(&s).trim(), 140, 139)
}

/// What the CLI offers to remember with an allow, in words; `None` when it offers nothing or something this cannot
/// describe (a button whose effect is not stated is not offered).
pub fn always_offer(suggestions: &[Value]) -> Option<AlwaysOffer> {
    if suggestions.is_empty() {
        return None;
    }
    let place = |d: &str| match d {
        "session" => Some("this session"),
        "localSettings" => Some("in this folder"),
        "projectSettings" => Some("in this project"),
        "userSettings" => Some("everywhere"),
        _ => None,
    };
    if suggestions.iter().all(|x| str_of(x, "type") == Some("setMode") && str_of(x, "mode") == Some("acceptEdits") && str_of(x, "destination") == Some("session")) {
        return Some(AlwaysOffer { label: "Allow all edits this session".into(), detail: String::new() });
    }
    let rules_ok = suggestions.iter().all(|x| {
        str_of(x, "type") == Some("addRules")
            && str_of(x, "behavior") == Some("allow")
            && str_of(x, "destination").and_then(place).is_some()
            && x.get("rules").and_then(Value::as_array).is_some_and(|r| !r.is_empty())
    });
    if !rules_ok {
        return None;
    }
    let mut places: Vec<&str> = Vec::new();
    for x in suggestions {
        let p = str_of(x, "destination").and_then(place).unwrap_or("");
        if !places.contains(&p) {
            places.push(p);
        }
    }
    if places.len() != 1 {
        return None;
    }
    let rules: Vec<String> = suggestions
        .iter()
        .flat_map(|x| x.get("rules").and_then(Value::as_array).cloned().unwrap_or_default())
        .map(|r| {
            let tool = crate::js::js_text(r.get("toolName"));
            let content = crate::js::js_text(r.get("ruleContent"));
            if content.is_empty() { tool } else { format!("{tool}: {content}") }
        })
        .collect();
    Some(AlwaysOffer { label: format!("Always allow {}", places[0]), detail: rules.join("\n") })
}

const APPROVED_PLAN: &str = "## Approved Plan:";

/// The text of a plan: from the request for approval, else the call, else what the approval said back.
pub fn plan_text(model: &ChatModel, idx: ToolIdx) -> String {
    let tool = model.tool(idx);
    if let Some(asked) = model.request_of(idx).and_then(|r| str_of(&r.input, "plan")).filter(|p| !p.is_empty()) {
        return asked.into();
    }
    if let Some(own) = str_of(&tool.input, "plan").filter(|p| !p.is_empty()) {
        return own.into();
    }
    match &tool.result {
        Some(r) if !r.error => r.text.find(APPROVED_PLAN).map(|at| r.text[at + APPROVED_PLAN.len()..].trim().to_string()).unwrap_or_default(),
        _ => String::new(),
    }
}

fn tool_detail(tool: &ToolCall) -> ToolDetail {
    let input = &tool.input;
    if let (Some(old), Some(new)) = (str_of(input, "old_string"), str_of(input, "new_string")) {
        return ToolDetail::EditDiff(edit_diff(old, new));
    }
    if let Some(diff) = str_of(input, "diff").filter(|d| !d.is_empty()) {
        return ToolDetail::UnifiedDiff(parse_unified_diff(diff));
    }
    if let Some(content) = str_of(input, "content")
        && (crate::js::truthy(input.get("file_path")) || crate::js::truthy(input.get("path")))
    {
        return ToolDetail::WriteFile(clip(content, 6000));
    }
    if let Some(command) = str_of(input, "command") {
        return if tool_brief(input) == command.trim() { ToolDetail::None } else { ToolDetail::ShellCommand(clip(command, 6000)) };
    }
    if let Some(prompt) = str_of(input, "prompt").filter(|p| !p.is_empty()) {
        return ToolDetail::SubagentPrompt(clip(prompt, 6000));
    }
    match input.as_object() {
        Some(o) if o.is_empty() => ToolDetail::None,
        None => ToolDetail::None,
        Some(_) => ToolDetail::Json(clip(&serde_json::to_string_pretty(input).unwrap_or_default(), 6000)),
    }
}

fn tool_output(tool: &ToolCall) -> ToolOutput {
    if let Some(r) = &tool.result {
        let text = r.text.trim();
        if !r.error && utf16_len(text) <= 160 && !text.contains('\n') {
            return if text.is_empty() { ToolOutput::None } else { ToolOutput::Verdict(text.into()) };
        }
        return ToolOutput::Block { text: clip(&r.text, 12_000), error: r.error };
    }
    if !tool.live_output.is_empty() {
        return ToolOutput::Live(clip(&tool.live_output, 12_000));
    }
    ToolOutput::None
}

/// How a call stands, with the precedence the pane draws it by.
pub fn tool_state(model: &ChatModel, idx: ToolIdx) -> ToolState {
    let tool = model.tool(idx);
    let req = model.request_of(idx);
    let asking = req.is_some_and(|r| r.open);
    let within = !asking && model.asks(idx);
    let over = tool.stopped || tool.parent.is_some_and(|p| model.tool(p).task.is_some() && !model.task_running(p));
    let denied = req.is_some_and(|r| r.decision == Decision::Deny);
    let running = if outlives_turn(&tool.name) { ToolState::Waiting } else { ToolState::Running };
    if asking || within {
        ToolState::Asking
    } else if model.task_running(idx) {
        running
    } else if let Some(r) = &tool.result {
        if !r.error {
            ToolState::Done
        } else if denied {
            ToolState::Denied
        } else {
            ToolState::Error
        }
    } else if denied {
        ToolState::Denied
    } else if over {
        ToolState::Stopped
    } else {
        running
    }
}

pub fn tool_view(model: &ChatModel, idx: ToolIdx) -> ToolView {
    let tool = model.tool(idx);
    let req = model.request_of(idx);
    let asking = req.is_some_and(|r| r.open);
    let interaction = if tool.name == "ExitPlanMode" {
        Interaction::Plan { request: tool.request, text: plan_text(model, idx), exits: plan_exits(&model.settings.resume) }
    } else if tool.name == "AskUserQuestion" {
        Interaction::Question { request: tool.request, elicitation: req.is_some_and(|r| r.kind == RequestKind::Elicitation) }
    } else if let (true, Some(r)) = (asking, tool.request) {
        Interaction::Permission { request: r, always: always_offer(&model.request(r).suggestions) }
    } else {
        Interaction::None
    };
    let shown = &tool.children[tool.children.len().saturating_sub(SUB_SHOWN)..];
    ToolView {
        idx,
        id: tool.id.clone(),
        name: tool.name.clone(),
        rev: tool.rev,
        state: tool_state(model, idx),
        brief: tool_brief(&tool.input),
        brief_is_prose: brief_is_prose(&tool.input),
        detail: if tool.name == "AskUserQuestion" || tool.name == "ExitPlanMode" { ToolDetail::None } else { tool_detail(tool) },
        output: tool_output(tool),
        live_step: model.live_step(idx),
        interaction,
        guardian: tool.guardian.clone(),
        opens: asking || model.asks(idx),
        is_server_tool: tool.is_server_tool,
        subagents: shown
            .iter()
            .map(|c| match c {
                SubEntry::Tool(i) => SubView::Tool(Box::new(tool_view(model, *i))),
                SubEntry::Said(text) => SubView::Said(clip(text, 600)),
            })
            .collect(),
        subagent_earlier: tool.children.len() - shown.len(),
    }
}

pub fn run_overview(model: &ChatModel, tools: &[ToolIdx]) -> RunOverview {
    let mut counts: Vec<(String, usize)> = Vec::new();
    for &i in tools {
        let name = &model.tool(i).name;
        match counts.iter_mut().find(|(n, _)| n == name) {
            Some((_, c)) => *c += 1,
            None => counts.push((name.clone(), 1)),
        }
    }
    let failed = tools.iter().filter(|&&i| model.tool(i).result.as_ref().is_some_and(|r| r.error)).count();
    let asking = tools.iter().any(|&i| model.asks(i));
    let unfinished = |i: ToolIdx| {
        let t = model.tool(i);
        t.result.is_none() && !t.stopped
    };
    let running = tools.iter().any(|&i| model.task_running(i) || (unfinished(i) && model.request_of(i).is_none_or(|r| r.decision != Decision::Deny)));
    let going = tools.iter().rev().copied().find(|&i| model.task_running(i) || unfinished(i)).or_else(|| tools.last().copied()).unwrap_or_default();
    let about = tools
        .iter()
        .map(|&i| &model.tool(i).input)
        .filter(|input| brief_is_prose(input))
        .map(|input| collapse_ws(str_of(input, "summary").unwrap_or("")).trim().to_string())
        .collect::<Vec<_>>()
        .join(" · ");
    let state = if asking {
        RunState::Asking
    } else if running {
        RunState::Running
    } else if failed > 0 {
        RunState::Failed
    } else {
        RunState::Done
    };
    RunOverview {
        going,
        words: format!("{} tool calls", tools.len()),
        breakdown: counts.iter().map(|(n, c)| if *c > 1 { format!("{n} {c}") } else { n.clone() }).collect::<Vec<_>>().join(", "),
        about,
        failed,
        asking,
        running,
        state,
    }
}

impl ChatModel {
    /// One block per row, in order.
    pub fn display_blocks(&self) -> Vec<DisplayBlock<'_>> {
        self.items().iter().map(|item| self.display_block(item)).collect()
    }

    pub fn display_block<'a>(&'a self, item: &'a ChatItem) -> DisplayBlock<'a> {
        let (key, rev) = (item.key, item.rev);
        match &item.body {
            ItemBody::Time { at_ms } => DisplayBlock::TimeDivider { key, at_ms: *at_ms },
            ItemBody::User(message) => {
                let can_fork = !message.pending && self.catalog.fork;
                let can_rewind = !message.pending && self.catalog.rewind && (!message.uuid.is_empty() || !message.turn_id.is_empty());
                let armed_rewind = self.armed_rewind().filter(|a| a.item == key).map(|a| a.label.as_str());
                DisplayBlock::User { key, rev, message, can_fork, can_rewind, armed_rewind }
            }
            ItemBody::AssistantText(block) => DisplayBlock::AssistantText { key, rev, block },
            ItemBody::Thinking(block) => DisplayBlock::Thinking { key, rev, block, gist: thought_gist(&block.text) },
            ItemBody::Note(note) => DisplayBlock::Note { key, rev, note },
            ItemBody::ToolRun(list) if list.len() == 1 => DisplayBlock::Tool { key, rev: rev + self.tool(list[0]).rev, tool: tool_view(self, list[0]) },
            ItemBody::ToolRun(list) => DisplayBlock::ToolRun {
                key,
                rev: rev + list.iter().map(|&i| self.tool(i).rev).sum::<u64>(),
                tools: list.iter().map(|&i| tool_view(self, i)).collect(),
                overview: run_overview(self, list),
            },
            ItemBody::Tool(i) => DisplayBlock::Tool { key, rev: rev + self.tool(*i).rev, tool: tool_view(self, *i) },
            ItemBody::SwarmRoster(roster) => DisplayBlock::SwarmRoster { key, rev, roster },
            ItemBody::SwarmPost(post) => {
                let folds = post_folds(&post.text);
                DisplayBlock::SwarmPost { key, rev, post, folds, gist: if folds { thought_gist(&post.text) } else { String::new() } }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::wire::HostFrame;

    fn used(id: &str, name: &str, input: Value) -> Value {
        json!({ "type": "assistant", "message": { "role": "assistant", "content": [{ "type": "tool_use", "id": id, "name": name, "input": input }] }, "parent_tool_use_id": null })
    }

    fn returned(id: &str, text: &str) -> Value {
        json!({ "type": "user", "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": id, "content": text, "is_error": false }] }, "parent_tool_use_id": null })
    }

    #[test]
    fn a_run_of_one_call_is_drawn_as_that_call_and_a_second_call_makes_it_a_run() {
        let mut m = ChatModel::new();
        m.ingest_durable_line(&used("t1", "Bash", json!({ "command": "ls" })));
        let key = m.items()[0].key;
        let DisplayBlock::Tool { key: drawn, rev, tool } = &m.display_blocks()[0] else { panic!("{:?}", m.display_blocks()[0]) };
        assert_eq!((*drawn, tool.id.as_str(), tool.state), (key, "t1", ToolState::Running));
        let before = *rev;
        m.ingest_durable_line(&returned("t1", "a.txt"));
        let DisplayBlock::Tool { rev, tool, .. } = &m.display_blocks()[0] else { panic!("still one call") };
        assert!(*rev > before, "a result moves the rev of the call drawn alone");
        assert_eq!(tool.state, ToolState::Done);

        m.ingest_durable_line(&used("t2", "Read", json!({ "file_path": "a.txt" })));
        let DisplayBlock::ToolRun { key: run, tools, overview, .. } = &m.display_blocks()[0] else { panic!("two calls are a run") };
        assert_eq!(*run, key, "the run keeps the key the call was drawn under");
        assert_eq!(tools.len(), 2);
        assert_eq!(overview.words, "2 tool calls");
    }

    #[test]
    fn earlier_pages_and_images_follow_what_the_host_has_said() {
        let mut m = ChatModel::new();
        assert!(!m.host_takes_images(), "before the host says what is in force");
        m.apply_frame(HostFrame::Settings(Default::default()));
        assert!(m.host_takes_images());
        assert!(!m.has_earlier() && !m.loading_earlier());

        m.set_earlier(true);
        assert!(!m.has_earlier(), "more is said to be there, but nothing shown names where to ask from");
        m.ingest_durable_line(&json!({ "type": "assistant", "uuid": "a-1", "message": { "role": "assistant", "content": [{ "type": "text", "text": "hi" }] }, "parent_tool_use_id": null }));
        assert!(m.has_earlier());
        assert!(m.ask_earlier().is_some());
        assert!(m.loading_earlier(), "a page is asked for");
        assert!(m.ask_earlier().is_none(), "and not asked for twice");
        m.disconnected();
        assert!(!m.loading_earlier(), "a page asked for on a socket that closed will not come");
    }
}
