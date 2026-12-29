//! `ChatModel`: a port of the model in `wwwroot/chat.js`. It turns the host's lines into an ordered list of items
//! and knows nothing of drawing; [`crate::display`] projects it for a view.
//!
//! Items keep the shape `chat.js` gives them: consecutive tool calls are gathered into one run when they arrive,
//! and the time is put ahead of whatever is shown next after a pause. Every change to an item moves its `rev`, and
//! every change to a call moves the `rev` of its root call and of the row that holds it, so a view can redraw only
//! what moved.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde_json::{Value, json};

use crate::gist::{Step, StepStatus};
use crate::js::{clip, ellipsize, is_obj, js_string, js_text, num_of, stamp_of, str_of, string_of, truthy, utf16_len, utf16_prefix, utf16_suffix};
use crate::wire::{
    BgTask, BtwTurn, Catalog, ClientMessage, Goal, HOST_REPLAYS, HistoryAsk, HostFrame, LineBuffer, RateLimits, SET_PREFIX, Settings, Snapshot, Usage,
    object_or_empty, starts_over,
};

pub type ItemKey = u64;
pub type ToolIdx = usize;
pub type ReqIdx = usize;
/// The viewer's clock, in ms since the epoch.
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;
/// The local time zone's offset from UTC, in ms, at a given instant: it decides where a day ends.
pub type LocalOffset = Arc<dyn Fn(i64) -> i64 + Send + Sync>;

/// How long a conversation has to have been quiet for the time to be said where it picks up again.
pub const PAUSE_MS: i64 = 60 * 60_000;
/// How long a conversation has to have been quiet for the age of its last message to be said under it.
pub const QUIET_MS: i64 = 60_000;
/// A subagent can make hundreds of calls; the latest of them are drawn.
pub const SUB_SHOWN: usize = 200;
/// The tail of a running command's output that is kept while it streams.
pub const LIVE_OUTPUT_MOST: usize = 16_000;
/// How long a rewind stays armed for its confirming click.
pub const ARMED_REWIND_MS: i64 = 8_000;
/// How many `/btw` answers the drawer keeps and sends back as context.
pub const BTW_KEPT: usize = 6;

const INTERRUPTED: &str = "[Request interrupted by user";
const SOLO_TOOLS: [&str; 5] = ["AskUserQuestion", "ExitPlanMode", "Agent", "Task", "Advisor"];
const OUTLIVES_TURN: [&str; 1] = ["Schedule"];

/// A question, a plan and a subagent stand alone; every other call joins the run it is part of.
pub fn is_solo_tool(name: &str) -> bool {
    SOLO_TOOLS.contains(&name)
}

/// Calls that are meant to be still running when the turn that made them ends (a timer).
pub fn outlives_turn(name: &str) -> bool {
    OUTLIVES_TURN.contains(&name)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolResult {
    pub text: String,
    pub error: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubEntry {
    Tool(ToolIdx),
    Said(String),
}

/// What a subagent (or a command left running) reports, as a task of the call that started it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TaskState {
    pub description: String,
    pub last: String,
    pub uses: u64,
    pub status: String,
    pub background: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Guardian {
    pub review_id: String,
    pub status: String,
    pub risk_level: String,
    pub rationale: String,
    pub approved: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub input: Value,
    pub result: Option<ToolResult>,
    pub request: Option<ReqIdx>,
    /// Cut off: its turn or its session ended without its result, or it was read back from a gone process.
    pub stopped: bool,
    pub parent: Option<ToolIdx>,
    /// A subagent's work, in order.
    pub children: Vec<SubEntry>,
    pub task: Option<TaskState>,
    pub live_output: String,
    pub live_progress: String,
    pub guardian: Option<Guardian>,
    pub is_server_tool: bool,
    /// Drawn on a row of its own rather than in a run.
    pub is_solo: bool,
    /// The row that draws it; `None` for a subagent's call, which is drawn under its parent.
    pub holder: Option<ItemKey>,
    /// Moves with every change to the call or to anything under it.
    pub rev: u64,
}

impl ToolCall {
    fn new(id: String, name: String, input: Value) -> Self {
        Self {
            id,
            name,
            input,
            result: None,
            request: None,
            stopped: false,
            parent: None,
            children: Vec::new(),
            task: None,
            live_output: String::new(),
            live_progress: String::new(),
            guardian: None,
            is_server_tool: false,
            is_solo: false,
            holder: None,
            rev: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestKind {
    Permission,
    Elicitation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Pending,
    Allow,
    Deny,
    Cancelled,
    Other(String),
}

impl Decision {
    fn parse(s: &str) -> Self {
        match s {
            "" => Decision::Pending,
            "allow" => Decision::Allow,
            "deny" => Decision::Deny,
            "cancelled" => Decision::Cancelled,
            other => Decision::Other(other.into()),
        }
    }
}

/// A permission request (`can_use_tool`) or an MCP elicitation, attached to the call it is about.
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub id: String,
    pub kind: RequestKind,
    pub elicitation_id: String,
    pub input: Value,
    pub description: String,
    pub open: bool,
    pub decision: Decision,
    pub answers: Option<Value>,
    /// What the CLI offers to remember with an allow.
    pub suggestions: Vec<Value>,
    pub granted: Vec<Value>,
    pub tool: ToolIdx,
}

impl Request {
    pub fn permission(id: &str, input: Value) -> Self {
        Self {
            id: id.into(),
            kind: RequestKind::Permission,
            elicitation_id: String::new(),
            input,
            description: String::new(),
            open: true,
            decision: Decision::Pending,
            answers: None,
            suggestions: Vec::new(),
            granted: Vec::new(),
            tool: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UserMessage {
    pub text: String,
    /// This viewer's own previews of what it attached.
    pub images: Vec<String>,
    pub docs: Vec<String>,
    pub audios: Vec<String>,
    pub image_count: usize,
    pub doc_count: usize,
    pub audio_count: usize,
    /// Sent from here and not yet matched with the session's own copy.
    pub pending: bool,
    pub confirmed: bool,
    pub settled: bool,
    pub uuid: String,
    pub turn_id: String,
    pub history: bool,
    pub at_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TextBlock {
    pub text: String,
    /// Still arriving as token deltas.
    pub draft: bool,
    /// Kept only because its turn was cut off.
    pub partial: bool,
    pub uuid: String,
    pub at_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Plain,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteKind {
    /// A line the host added (`host` lines); `Stderr` when it is the CLI's error output.
    Host,
    Stderr,
    Interrupted,
    CompactBoundary,
    /// The earlier conversation was summarized; the summary is the note's detail.
    CompactSummary,
    LocalStdout,
    /// Said by the CLI on the person's behalf (a finished background task).
    TaskNotification,
    ApiRetry,
    Scheduled,
    TurnError,
    SettingRefused,
    TaskResult,
    Cwd,
    Fork,
    Rewind,
    Pane,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    pub tone: Tone,
    pub text: String,
    /// The tooltip for a compact summary.
    pub detail: Option<String>,
    pub kind: NoteKind,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SwarmMember {
    pub name: String,
    pub role: String,
    pub state: String,
    pub activity: String,
    pub steps: f64,
    pub failed: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SwarmRoster {
    pub title: String,
    pub members: Vec<SwarmMember>,
    pub ended: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwarmPost {
    pub seq: i64,
    pub agent: String,
    pub text: String,
    pub at_ms: Option<i64>,
}

/// What a member's row says it is doing; once the session has ended none is at work.
pub fn swarm_word(member: &SwarmMember, ended: bool) -> &'static str {
    if ended || member.state == "killed" {
        "stopped"
    } else if member.state == "waiting" {
        "waiting"
    } else {
        "working"
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ItemBody {
    /// The time, said ahead of what follows it.
    Time { at_ms: i64 },
    User(UserMessage),
    AssistantText(TextBlock),
    Thinking(TextBlock),
    Note(Note),
    /// Consecutive calls, drawn as one line to look past.
    ToolRun(Vec<ToolIdx>),
    /// A call on a row of its own.
    Tool(ToolIdx),
    SwarmRoster(SwarmRoster),
    SwarmPost(SwarmPost),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChatItem {
    /// Stable for the item's life.
    pub key: ItemKey,
    /// Moves with every change.
    pub rev: u64,
    pub body: ItemBody,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepsSource {
    List,
    Tasks,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Steps {
    pub explanation: String,
    pub items: Vec<Step>,
    pub source: StepsSource,
}

/// `chat.js` `normalizeSteps`.
pub fn normalize_steps(raw: &Value) -> Vec<Step> {
    let Some(list) = raw.as_array() else { return Vec::new() };
    list.iter()
        .filter(|s| s.is_object())
        .filter_map(|s| {
            let title = ["title", "content", "step", "subject"]
                .iter()
                .find_map(|k| s.get(*k).filter(|v| !v.is_null()))
                .map(js_string)
                .unwrap_or_default()
                .trim()
                .to_string();
            if title.is_empty() {
                return None;
            }
            Some(Step {
                id: String::new(),
                title,
                active_form: str_of(s, "activeForm").map(|a| a.trim().to_string()).unwrap_or_default(),
                status: StepStatus::parse(&js_text(s.get("status"))),
            })
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatState {
    Idle,
    Busy,
    Waiting,
    Ended,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Oldest {
    pub at: Option<i64>,
    pub uuid: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BtwEntry {
    pub question: String,
    pub response: String,
    pub error: String,
}

/// The `/btw` drawer: side questions and their answers, never part of the conversation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BtwDrawer {
    pub pending: Option<String>,
    pub entries: Vec<BtwEntry>,
}

impl BtwDrawer {
    /// The answered questions sent along with a new one as its context.
    pub fn history(&self) -> Vec<BtwTurn> {
        let answered: Vec<&BtwEntry> = self.entries.iter().filter(|e| !e.response.is_empty() && e.error.is_empty()).collect();
        answered[answered.len().saturating_sub(BTW_KEPT)..].iter().map(|e| BtwTurn { question: e.question.clone(), response: e.response.clone() }).collect()
    }

    pub fn answered(&mut self, question: String, ok: bool, response: String, error: String) {
        self.pending = None;
        let entry = if ok {
            BtwEntry { question, response, error: String::new() }
        } else {
            BtwEntry { question, response: String::new(), error: if error.is_empty() { "Side question failed.".into() } else { error } }
        };
        self.entries.push(entry);
        if self.entries.len() > BTW_KEPT {
            self.entries.remove(0);
        }
    }

    pub fn dismiss(&mut self) {
        self.pending = None;
        self.entries.clear();
    }

    pub fn visible(&self) -> bool {
        self.pending.is_some() || !self.entries.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArmedRewind {
    pub item: ItemKey,
    pub label: String,
}

/// Where this viewer is in the host's byte stream.
#[derive(Debug, Clone, Default)]
pub struct StreamState {
    pub seq: u64,
    pub epoch: u64,
    pub host_revision: u32,
    pub session: String,
    /// An earlier page has been put in; a snapshot then no longer says whether there is more.
    pub paged: bool,
    reader: LineBuffer,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotOutcome {
    pub started_over: bool,
    pub title: String,
    pub session: String,
}

/// What applying a host frame came to. Frames the model has no part in are handed back.
#[derive(Debug, Clone, PartialEq)]
pub enum FrameOutcome {
    Consumed,
    Snapshot(SnapshotOutcome),
    Passthrough(HostFrame),
}

/// Changed and removed item keys since the last [`ChatModel::take_dirty`], in the order they changed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Dirty {
    pub changed: Vec<ItemKey>,
    pub removed: Vec<ItemKey>,
}

pub struct ChatModel {
    now: Option<Clock>,
    local_offset: Option<LocalOffset>,
    pub catalog: Catalog,
    pub settings: Settings,
    pub goal: Option<Goal>,
    pub usage: Option<Usage>,
    pub rate_limits: Option<RateLimits>,
    pub turn_diff: String,
    pub queue_count: u32,
    pub bg_tasks: Vec<BgTask>,
    pub btw: BtwDrawer,
    pub stream: StreamState,
    items: Vec<ChatItem>,
    next_key: ItemKey,
    dirty: Vec<ItemKey>,
    dirty_set: HashSet<ItemKey>,
    removed: Vec<ItemKey>,
    tools: Vec<ToolCall>,
    tool_ids: HashMap<String, ToolIdx>,
    requests: Vec<Request>,
    request_ids: HashMap<String, ReqIdx>,
    guardian_reviews: HashMap<String, ToolIdx>,
    pending: Vec<ItemKey>,
    drafts: Vec<ItemKey>,
    current: Option<ItemKey>,
    busy: bool,
    model: String,
    ended: bool,
    exit_code: Option<i64>,
    oldest: Option<Oldest>,
    earlier: bool,
    orphans: HashMap<String, ToolResult>,
    last_at: Option<i64>,
    mark_at: Option<i64>,
    last_activity_ms: Option<i64>,
    swarm: Option<ItemKey>,
    posted: HashSet<i64>,
    steps: Option<Steps>,
    steps_rev: u64,
    task_seq: u64,
    next_ask: u64,
    history_request: Option<String>,
    takes_images: bool,
    rewind_waiters: HashMap<String, (ItemKey, bool)>,
    armed_rewind: Option<ArmedRewind>,
}

impl Default for ChatModel {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for ChatModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatModel").field("items", &self.items.len()).field("tools", &self.tools.len()).field("busy", &self.busy).finish()
    }
}

impl ChatModel {
    pub fn new() -> Self {
        Self {
            now: None,
            local_offset: None,
            catalog: Catalog::default(),
            settings: Settings::default(),
            goal: None,
            usage: None,
            rate_limits: None,
            turn_diff: String::new(),
            queue_count: 0,
            bg_tasks: Vec::new(),
            btw: BtwDrawer::default(),
            stream: StreamState::default(),
            items: Vec::new(),
            next_key: 1,
            dirty: Vec::new(),
            dirty_set: HashSet::new(),
            removed: Vec::new(),
            tools: Vec::new(),
            tool_ids: HashMap::new(),
            requests: Vec::new(),
            request_ids: HashMap::new(),
            guardian_reviews: HashMap::new(),
            pending: Vec::new(),
            drafts: Vec::new(),
            current: None,
            busy: false,
            model: String::new(),
            ended: false,
            exit_code: None,
            oldest: None,
            earlier: false,
            orphans: HashMap::new(),
            last_at: None,
            mark_at: None,
            last_activity_ms: None,
            swarm: None,
            posted: HashSet::new(),
            steps: None,
            steps_rev: 0,
            task_seq: 0,
            next_ask: 1,
            history_request: None,
            takes_images: false,
            rewind_waiters: HashMap::new(),
            armed_rewind: None,
        }
    }

    /// What is sent or streamed from here is timed by this clock until the session's own line says when.
    pub fn with_clock(mut self, now: Clock) -> Self {
        self.now = Some(now);
        self
    }

    /// Where a local day ends; without it days are UTC days.
    pub fn with_local_offset(mut self, offset: LocalOffset) -> Self {
        self.local_offset = Some(offset);
        self
    }

    /// Forgets the conversation (a host that moved, or a scrollback that does not go on from the last byte). What
    /// the agent offers and is set to, its goal and rate limits are about the session, and stay.
    pub fn reset(&mut self) {
        for item in std::mem::take(&mut self.items) {
            self.removed.push(item.key);
        }
        self.dirty.clear();
        self.dirty_set.clear();
        self.tools.clear();
        self.tool_ids.clear();
        self.requests.clear();
        self.request_ids.clear();
        self.guardian_reviews.clear();
        self.pending.clear();
        self.drafts.clear();
        self.current = None;
        self.busy = false;
        self.model.clear();
        self.ended = false;
        self.exit_code = None;
        self.oldest = None;
        self.earlier = false;
        self.orphans.clear();
        self.last_at = None;
        self.mark_at = None;
        self.swarm = None;
        self.posted.clear();
        self.steps = None;
        self.steps_rev = 0;
        self.task_seq = 0;
        self.usage = None;
        self.turn_diff.clear();
        self.queue_count = 0;
        self.bg_tasks.clear();
        self.rewind_waiters.clear();
        self.armed_rewind = None;
    }

    // ---- reading ----

    pub fn items(&self) -> &[ChatItem] {
        &self.items
    }

    pub fn item(&self, key: ItemKey) -> Option<&ChatItem> {
        self.items.iter().rev().find(|i| i.key == key)
    }

    pub fn tool(&self, idx: ToolIdx) -> &ToolCall {
        &self.tools[idx]
    }

    pub fn tool_by_id(&self, id: &str) -> Option<&ToolCall> {
        self.tool_ids.get(id).map(|&i| &self.tools[i])
    }

    pub fn tool_index(&self, id: &str) -> Option<ToolIdx> {
        self.tool_ids.get(id).copied()
    }

    pub fn request(&self, idx: ReqIdx) -> &Request {
        &self.requests[idx]
    }

    /// The request by its id; `None` once the conversation has started over without it.
    pub fn request_by_id(&self, id: &str) -> Option<&Request> {
        self.request_ids.get(id).and_then(|&r| self.requests.get(r))
    }

    pub fn request_of(&self, tool: ToolIdx) -> Option<&Request> {
        self.tools[tool].request.map(|r| &self.requests[r])
    }

    pub fn busy(&self) -> bool {
        self.busy
    }

    /// The model the session reports, by full id.
    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn exit_code(&self) -> Option<i64> {
        self.exit_code
    }

    pub fn earlier(&self) -> bool {
        self.earlier
    }

    pub fn set_earlier(&mut self, earlier: bool) {
        self.earlier = earlier;
    }

    /// There is conversation before what is shown, and somewhere to ask for it from.
    pub fn has_earlier(&self) -> bool {
        self.earlier && self.history_ask().is_some()
    }

    /// A page of earlier conversation has been asked for and has not come.
    pub fn loading_earlier(&self) -> bool {
        self.history_request.is_some()
    }

    /// `chat.js` `hostTakesImages`: a host that says what is in force also takes attachments.
    pub fn host_takes_images(&self) -> bool {
        self.takes_images
    }

    pub fn oldest(&self) -> Option<&Oldest> {
        self.oldest.as_ref()
    }

    /// When the conversation was last heard from, by its own lines' times.
    pub fn last_at(&self) -> Option<i64> {
        self.last_at
    }

    /// A time waiting to be said ahead of whatever is shown next.
    pub fn mark_at(&self) -> Option<i64> {
        self.mark_at
    }

    /// When anything last arrived, by the viewer's clock.
    pub fn last_activity_ms(&self) -> Option<i64> {
        self.last_activity_ms
    }

    pub fn swarm(&self) -> Option<ItemKey> {
        self.swarm
    }

    pub fn steps(&self) -> Option<&Steps> {
        self.steps.as_ref()
    }

    pub fn steps_rev(&self) -> u64 {
        self.steps_rev
    }

    pub fn armed_rewind(&self) -> Option<&ArmedRewind> {
        self.armed_rewind.as_ref()
    }

    pub fn waiting(&self) -> bool {
        self.request_ids.values().any(|&r| self.requests[r].open)
    }

    pub fn state(&self) -> ChatState {
        if self.ended {
            ChatState::Ended
        } else if self.waiting() {
            ChatState::Waiting
        } else if self.busy {
            ChatState::Busy
        } else {
            ChatState::Idle
        }
    }

    /// What has changed since this was last asked.
    pub fn take_dirty(&mut self) -> Dirty {
        self.dirty_set.clear();
        Dirty { changed: std::mem::take(&mut self.dirty), removed: std::mem::take(&mut self.removed) }
    }

    pub fn is_dirty(&self, key: ItemKey) -> bool {
        self.dirty_set.contains(&key)
    }

    /// What Up brings back: the conversation's messages, oldest first.
    pub fn user_texts(&self) -> Vec<String> {
        self.items
            .iter()
            .filter_map(|i| match &i.body {
                ItemBody::User(u) if !u.pending => Some(u.text.clone()),
                _ => None,
            })
            .collect()
    }

    /// Whether the task a call started is still at work. One in the foreground is over when its call has its result
    /// or was stopped; one sent to the background goes on until it reports.
    pub fn task_running(&self, idx: ToolIdx) -> bool {
        let tool = &self.tools[idx];
        match &tool.task {
            Some(task) if task.status == "running" && !tool.stopped => task.background || tool.result.is_none(),
            _ => false,
        }
    }

    /// Whether the call, or one a subagent of it made, waits on the person.
    pub fn asks(&self, idx: ToolIdx) -> bool {
        let tool = &self.tools[idx];
        tool.request.is_some_and(|r| self.requests[r].open) || tool.children.iter().any(|c| matches!(c, SubEntry::Tool(t) if self.asks(*t)))
    }

    /// What the subagent a call started is doing now; empty when it is not at work or has not said.
    pub fn live_step(&self, idx: ToolIdx) -> String {
        let tool = &self.tools[idx];
        if self.task_running(idx)
            && let Some(task) = tool.task.as_ref().filter(|t| !t.last.is_empty())
        {
            return if task.uses > 1 { format!("{}, {} tool uses", task.last, task.uses) } else { task.last.clone() };
        }
        if tool.result.is_none() && !tool.stopped && !tool.live_progress.is_empty() {
            return tool.live_progress.clone();
        }
        String::new()
    }

    /// What to ask the host for to get the conversation before the oldest message shown.
    pub fn history_ask(&self) -> Option<HistoryAsk> {
        let oldest = self.oldest.as_ref()?;
        let uuid = (!oldest.uuid.is_empty()).then(|| oldest.uuid.clone());
        match oldest.at {
            Some(at) => Some(HistoryAsk { before: Some(at), uuid }),
            None => uuid.map(|u| HistoryAsk { before: None, uuid: Some(u) }),
        }
    }

    // ---- bookkeeping ----

    fn now_ms(&self) -> Option<i64> {
        self.now.as_ref().map(|f| f())
    }

    fn day_of(&self, at: i64) -> i64 {
        let offset = self.local_offset.as_ref().map_or(0, |f| f(at));
        (at + offset).div_euclid(86_400_000)
    }

    /// Whether the time is worth saying before something said at `at`: at the start, after an hour, on a new day.
    pub fn pause_before(&self, prev: Option<i64>, at: i64) -> bool {
        match prev {
            None => true,
            Some(p) => at - p >= PAUSE_MS || self.day_of(p) != self.day_of(at),
        }
    }

    fn clock(&mut self, at: Option<i64>) {
        let Some(at) = at else { return };
        if self.last_at.is_some_and(|last| at <= last) {
            return;
        }
        if self.pause_before(self.last_at, at) {
            self.mark_at = Some(at);
        }
        self.last_at = Some(at);
    }

    fn mark_dirty(&mut self, key: ItemKey) {
        if self.dirty_set.insert(key) {
            self.dirty.push(key);
        }
    }

    fn new_key(&mut self) -> ItemKey {
        let key = self.next_key;
        self.next_key += 1;
        key
    }

    fn add(&mut self, body: ItemBody) -> ItemKey {
        if let Some(at) = self.mark_at.take() {
            let key = self.new_key();
            self.items.push(ChatItem { key, rev: 0, body: ItemBody::Time { at_ms: at } });
            self.mark_dirty(key);
        }
        let key = self.new_key();
        self.items.push(ChatItem { key, rev: 0, body });
        self.mark_dirty(key);
        key
    }

    fn index_of(&self, key: ItemKey) -> Option<usize> {
        self.items.iter().rposition(|i| i.key == key)
    }

    fn item_mut(&mut self, key: ItemKey) -> Option<&mut ChatItem> {
        self.items.iter_mut().rev().find(|i| i.key == key)
    }

    fn touch_item(&mut self, key: ItemKey) {
        if let Some(item) = self.item_mut(key) {
            item.rev += 1;
        }
        self.mark_dirty(key);
    }

    /// A call is drawn inside its run, and a subagent's call inside the call that started it: what is redrawn is the
    /// row that holds it.
    fn touch_tool(&mut self, idx: ToolIdx) {
        let mut root = idx;
        while let Some(p) = self.tools[root].parent {
            root = p;
        }
        self.tools[root].rev += 1;
        if let Some(holder) = self.tools[root].holder {
            self.touch_item(holder);
        }
    }

    fn remove(&mut self, key: ItemKey) {
        if let Some(i) = self.index_of(key) {
            self.items.remove(i);
        }
        self.removed.push(key);
        self.mark_dirty(key);
    }

    fn set_tool(&mut self, id: &str, idx: ToolIdx) {
        self.tool_ids.insert(id.to_string(), idx);
    }

    /// The tools the id map points at, in the order they were made.
    fn mapped_tools(&self) -> Vec<ToolIdx> {
        let mut v: Vec<ToolIdx> = self.tool_ids.values().copied().collect();
        v.sort_unstable();
        v
    }

    fn mapped_requests(&self) -> Vec<(String, ReqIdx)> {
        let mut v: Vec<(String, ReqIdx)> = self.request_ids.iter().map(|(k, &r)| (k.clone(), r)).collect();
        v.sort_by_key(|&(_, r)| r);
        v
    }

    fn note(&mut self, tone: Tone, kind: NoteKind, text: String) -> ItemKey {
        self.add(ItemBody::Note(Note { tone, text, detail: None, kind }))
    }

    /// A note from the pane itself (a refused action, a reply from the host).
    pub fn add_note(&mut self, tone: Tone, text: impl Into<String>) -> ItemKey {
        self.note(tone, NoteKind::Pane, text.into())
    }

    fn user_mut(&mut self, key: ItemKey) -> Option<&mut UserMessage> {
        match self.item_mut(key).map(|i| &mut i.body) {
            Some(ItemBody::User(u)) => Some(u),
            _ => None,
        }
    }

    fn text_mut(&mut self, key: ItemKey) -> Option<&mut TextBlock> {
        match self.item_mut(key).map(|i| &mut i.body) {
            Some(ItemBody::AssistantText(t) | ItemBody::Thinking(t)) => Some(t),
            _ => None,
        }
    }

    // ---- what is sent from here ----

    /// A message typed here, shown at once and matched with the session's own copy when that arrives. `images` are
    /// this viewer's previews of what was attached; `docs` and `audios` the names of attached files.
    pub fn add_pending_user(&mut self, text: &str, images: Vec<String>, docs: Vec<String>, audios: Vec<String>) -> ItemKey {
        let at = self.now_ms();
        self.clock(at);
        let msg = UserMessage {
            text: text.into(),
            images,
            docs,
            audios,
            pending: true,
            at_ms: at,
            ..Default::default()
        };
        let key = self.add(ItemBody::User(msg));
        self.pending.push(key);
        key
    }

    /// Removes a pending user message whose send/wake failed before the host accepted it.
    pub fn cancel_pending_user(&mut self, key: ItemKey) -> bool {
        self.pending.retain(|&k| k != key);
        let Some(pos) = self.items.iter().position(|i| i.key == key) else {
            return false;
        };
        self.items.remove(pos);
        self.removed.push(key);
        self.dirty.retain(|&k| k != key);
        self.dirty_set.remove(&key);
        true
    }

    // ---- lines from the host ----

    /// A line kept in the host's scrollback: the conversation itself.
    pub fn ingest_durable_line(&mut self, line: &Value) {
        if !line.is_object() {
            return;
        }
        self.last_activity_ms = self.now_ms().or(self.last_activity_ms);
        let ty = str_of(line, "type").unwrap_or("");
        let message = ty == "user" || ty == "assistant";
        let sub = truthy(line.get("parent_tool_use_id"));
        if self.oldest.is_none() && message && !sub && !truthy(line.get("partial")) {
            self.oldest = Some(Oldest { at: num_of(line, "at").map(|n| n as i64), uuid: string_of(line, "uuid") });
        }
        if message && !sub {
            self.clock(stamp_of(line));
        }
        match ty {
            "user" => self.user(line),
            "assistant" => self.assistant(line),
            "control_request" => self.control_request(line),
            "control_response" => self.answered(line),
            "control_cancel_request" => {
                let id = js_text(line.get("request_id"));
                self.close(&id, Decision::Cancelled);
            }
            "result" => self.result(line),
            "system" => self.system(line),
            "host" => {
                let stderr = str_of(line, "subtype") == Some("stderr");
                let (tone, kind) = if stderr { (Tone::Error, NoteKind::Stderr) } else { (Tone::Plain, NoteKind::Host) };
                self.note(tone, kind, js_text(line.get("text")));
            }
            _ => {}
        }
    }

    /// A line only viewers attached at the time get: token deltas and turn bookkeeping.
    pub fn ingest_live_line(&mut self, line: &Value) {
        if !line.is_object() {
            return;
        }
        self.last_activity_ms = self.now_ms().or(self.last_activity_ms);
        let ty = str_of(line, "type").unwrap_or("");
        let subtype = str_of(line, "subtype").unwrap_or("");
        if ty == "system" && subtype == "init" {
            if truthy(line.get("model")) {
                self.model = js_text(line.get("model"));
            }
            self.busy = true;
            return;
        }
        if ty == "system" && (subtype == "tool_output_delta" || subtype == "tool_progress") {
            self.system(line);
            return;
        }
        if ty == "control_response" {
            let r = object_or_empty(line.get("response"));
            if str_of(&r, "subtype") == Some("error") && js_text(r.get("request_id")).starts_with(SET_PREFIX) {
                let why = js_text(r.get("error"));
                let text = if why.is_empty() { "The setting was not changed".to_string() } else { why };
                self.note(Tone::Error, NoteKind::SettingRefused, text);
            }
            return;
        }
        if ty != "stream_event" || truthy(line.get("parent_tool_use_id")) {
            return;
        }
        let ev = object_or_empty(line.get("event"));
        match str_of(&ev, "type").unwrap_or("") {
            "message_start" => self.settle_drafts(),
            "content_block_start" => {
                let kind = ev.get("content_block").and_then(|b| str_of(b, "type")).unwrap_or("").to_string();
                self.current = None;
                if kind == "text" || kind == "thinking" {
                    let at = self.now_ms();
                    self.clock(at);
                    let block = TextBlock { draft: true, ..Default::default() };
                    let key = self.add(if kind == "text" { ItemBody::AssistantText(block) } else { ItemBody::Thinking(block) });
                    self.current = Some(key);
                    self.drafts.push(key);
                }
            }
            "content_block_delta" => {
                let Some(key) = self.current else { return };
                let d = object_or_empty(ev.get("delta"));
                let more = match str_of(&d, "type") {
                    Some("text_delta") => js_text(d.get("text")),
                    Some("thinking_delta") => js_text(d.get("thinking")),
                    _ => String::new(),
                };
                if !more.is_empty() {
                    if let Some(t) = self.text_mut(key) {
                        t.text.push_str(&more);
                    }
                    self.touch_item(key);
                }
            }
            _ => {}
        }
    }

    fn user(&mut self, line: &Value) {
        let content = line.get("message").filter(|m| truthy(Some(m))).and_then(|m| m.get("content")).cloned().unwrap_or(Value::String(String::new()));
        let sub = truthy(line.get("parent_tool_use_id"));
        if let Some(blocks) = content.as_array() {
            let mut handled = false;
            for b in blocks.iter().filter(|b| str_of(b, "type") == Some("tool_result")) {
                handled = true;
                let id = js_text(b.get("tool_use_id"));
                let result = ToolResult { text: result_text(b.get("content")), error: truthy(b.get("is_error")) };
                match self.tool_index(&id) {
                    Some(idx) => {
                        self.tools[idx].result = Some(result);
                        self.touch_tool(idx);
                    }
                    None if !sub => {
                        self.orphans.insert(id, result);
                    }
                    None => {}
                }
            }
            if handled {
                return;
            }
        }
        if sub {
            return;
        }
        let text = text_of(&content);
        let blocks: &[Value] = content.as_array().map_or(&[], Vec::as_slice);
        let of_type = |t: &'static str| blocks.iter().filter(move |b| str_of(b, "type") == Some(t));
        let titles = |t: &'static str| of_type(t).filter_map(|b| str_of(b, "title").map(str::trim).filter(|s| !s.is_empty()).map(String::from)).collect::<Vec<_>>();
        let image_count = of_type("image").count();
        let doc_count = of_type("document").count();
        let audio_count = of_type("audio").count();
        let (docs, audios) = (titles("document"), titles("audio"));
        if text.is_empty() && image_count == 0 && doc_count == 0 && audio_count == 0 {
            return;
        }
        let lead = text.trim();
        if lead.starts_with(INTERRUPTED) {
            self.settle_drafts();
            self.note(Tone::Plain, NoteKind::Interrupted, "Interrupted".into());
            return;
        }
        if truthy(line.get("compactSummary")) {
            self.add(ItemBody::Note(Note { tone: Tone::Plain, text: "Earlier conversation was summarized".into(), detail: Some(text.clone()), kind: NoteKind::CompactSummary }));
            return;
        }
        const OPEN: &str = "<local-command-stdout>";
        const CLOSE: &str = "</local-command-stdout>";
        if lead.starts_with(OPEN) && lead.ends_with(CLOSE) && lead.len() >= OPEN.len() + CLOSE.len() {
            let printed = lead[OPEN.len()..lead.len() - CLOSE.len()].trim();
            if !printed.is_empty() {
                self.note(Tone::Plain, NoteKind::LocalStdout, printed.into());
            }
            return;
        }
        if lead.starts_with('<') {
            return;
        }
        let history = truthy(line.get("history"));
        if !truthy(line.get("isReplay")) && !history {
            self.note(Tone::Plain, NoteKind::TaskNotification, ellipsize(&text, 300, 300));
            return;
        }
        if !history {
            self.busy = true;
        }
        let uuid = string_of(line, "uuid");
        let turn_id = string_of(line, "turn_id");
        let at = stamp_of(line);
        let matched = self.pending.iter().position(|&k| {
            matches!(self.item(k).map(|i| &i.body), Some(ItemBody::User(p))
                if p.text == text && p.images.len() == image_count && p.docs.len() == doc_count && p.audios.len() == audio_count)
        });
        if let Some(i) = matched {
            let key = self.pending.remove(i);
            if let Some(u) = self.user_mut(key) {
                u.pending = false;
                u.confirmed = true;
                if !uuid.is_empty() {
                    u.uuid = uuid;
                }
                if !turn_id.is_empty() {
                    u.turn_id = turn_id;
                }
                u.at_ms = at.or(u.at_ms);
            }
            self.touch_item(key);
            return;
        }
        self.add(ItemBody::User(UserMessage { text, image_count, doc_count, docs, audio_count, audios, uuid, turn_id, history, at_ms: at, ..Default::default() }));
    }

    /// What a subagent does while it runs, kept under the call that started it.
    fn sub(&mut self, line: &Value) {
        let Some(parent) = self.tool_index(&js_text(line.get("parent_tool_use_id"))) else { return };
        let blocks = line.get("message").and_then(|m| m.get("content")).and_then(Value::as_array).cloned().unwrap_or_default();
        for b in blocks.iter().filter(|b| truthy(Some(b))) {
            match str_of(b, "type") {
                Some("tool_use") => {
                    let id = js_text(b.get("id"));
                    let name = js_text(b.get("name"));
                    let mut child = ToolCall::new(id.clone(), if name.is_empty() { "tool".into() } else { name }, input_of(b));
                    child.parent = Some(parent);
                    let idx = self.tools.len();
                    self.tools.push(child);
                    self.tools[parent].children.push(SubEntry::Tool(idx));
                    self.set_tool(&id, idx);
                }
                Some("text") if truthy(b.get("text")) => self.tools[parent].children.push(SubEntry::Said(js_text(b.get("text")))),
                _ => {}
            }
        }
        self.touch_tool(parent);
    }

    fn assistant(&mut self, line: &Value) {
        if truthy(line.get("parent_tool_use_id")) {
            self.sub(line);
            return;
        }
        let history = truthy(line.get("history"));
        if !history {
            self.busy = true;
        }
        let uuid = string_of(line, "uuid");
        let at = stamp_of(line);
        let partial = truthy(line.get("partial"));
        let blocks = line.get("message").and_then(|m| m.get("content")).and_then(Value::as_array).cloned().unwrap_or_default();
        for b in blocks.iter().filter(|b| truthy(Some(b))) {
            let ty = str_of(b, "type").unwrap_or("");
            if ty == "text" || ty == "thinking" {
                let text = js_text(b.get(if ty == "text" { "text" } else { "thinking" }));
                let thinking = ty == "thinking";
                let found = self.drafts.iter().position(|&k| matches!(self.item(k).map(|i| &i.body), Some(ItemBody::Thinking(_))) == thinking);
                if let Some(at_draft) = found {
                    let key = self.drafts.remove(at_draft);
                    if self.current == Some(key) {
                        self.current = None;
                    }
                    if let Some(t) = self.text_mut(key) {
                        if !text.is_empty() {
                            t.text = text;
                        }
                        t.uuid = uuid.clone();
                        t.partial = partial;
                        t.at_ms = at.or(t.at_ms);
                    }
                    self.settle(key);
                } else if !text.trim().is_empty() {
                    if thinking
                        && self.mark_at.is_none()
                        && let Some(ChatItem { key, body: ItemBody::Thinking(prev), .. }) = self.items.last_mut()
                        && !prev.draft
                    {
                        let prev_key = *key;
                        append_thinking(prev, &text, &uuid, partial, at);
                        self.touch_item(prev_key);
                        continue;
                    }
                    let block = TextBlock { text, draft: false, partial, uuid: uuid.clone(), at_ms: at };
                    self.add(if thinking { ItemBody::Thinking(block) } else { ItemBody::AssistantText(block) });
                }
            } else if ty.ends_with("_tool_result") && truthy(b.get("tool_use_id")) {
                if let Some(idx) = self.tool_index(&js_text(b.get("tool_use_id"))) {
                    self.tools[idx].result = Some(server_result(b));
                    self.touch_tool(idx);
                }
            } else if ty == "tool_use" || ty == "server_tool_use" {
                let server = ty == "server_tool_use";
                let raw = js_text(b.get("name"));
                let named = if server && raw == "advisor" { "Advisor".to_string() } else { raw };
                let id = js_text(b.get("id"));
                let mut tool = ToolCall::new(id.clone(), if named.is_empty() { "tool".into() } else { named }, input_of(b));
                tool.is_server_tool = server;
                tool.stopped = history;
                tool.is_solo = is_solo_tool(&tool.name);
                let (name, input) = (tool.name.clone(), tool.input.clone());
                let idx = self.tools.len();
                self.tools.push(tool);
                self.set_tool(&id, idx);
                let last_run = match self.items.last() {
                    Some(ChatItem { key, body: ItemBody::ToolRun(_), .. }) => Some(*key),
                    _ => None,
                };
                if self.tools[idx].is_solo {
                    let key = self.add(ItemBody::Tool(idx));
                    self.tools[idx].holder = Some(key);
                } else if let Some(run) = last_run {
                    if let Some(ChatItem { body: ItemBody::ToolRun(list), .. }) = self.item_mut(run) {
                        list.push(idx);
                    }
                    self.tools[idx].holder = Some(run);
                    self.touch_item(run);
                } else {
                    let key = self.add(ItemBody::ToolRun(vec![idx]));
                    self.tools[idx].holder = Some(key);
                }
                self.note_steps_from_tool(&name, &input);
            }
        }
    }

    fn note_steps_from_tool(&mut self, name: &str, input: &Value) {
        if !input.is_object() {
            return;
        }
        match name {
            "update_steps" if input.get("steps").is_some_and(Value::is_array) => self.set_steps(&input["steps"], ""),
            "TodoWrite" if input.get("todos").is_some_and(Value::is_array) => self.set_steps(&input["todos"], ""),
            "TaskCreate" => {
                let Some(subject) = str_of(input, "subject").map(str::trim).filter(|s| !s.is_empty()) else { return };
                self.task_seq += 1;
                let mut items = match &self.steps {
                    Some(s) if s.source == StepsSource::Tasks => s.items.clone(),
                    _ => Vec::new(),
                };
                items.push(Step {
                    id: self.task_seq.to_string(),
                    title: subject.into(),
                    active_form: str_of(input, "activeForm").map(|a| a.trim().to_string()).unwrap_or_default(),
                    status: StepStatus::Pending,
                });
                self.steps = Some(Steps { explanation: String::new(), items, source: StepsSource::Tasks });
                self.steps_rev += 1;
            }
            "TaskUpdate" => {
                let Some(task_id) = input.get("taskId").filter(|v| !v.is_null()) else { return };
                let Some(steps) = self.steps.as_ref().filter(|s| s.source == StepsSource::Tasks) else { return };
                let id = js_string(task_id);
                let mut items = steps.items.clone();
                let Some(at) = items.iter().position(|s| s.id == id) else { return };
                if str_of(input, "status") == Some("deleted") {
                    items.remove(at);
                } else {
                    let step = &mut items[at];
                    if let Some(subject) = str_of(input, "subject").map(str::trim).filter(|s| !s.is_empty()) {
                        step.title = subject.into();
                    }
                    if let Some(form) = str_of(input, "activeForm") {
                        step.active_form = form.trim().into();
                    }
                    if truthy(input.get("status")) {
                        step.status = StepStatus::parse(&js_text(input.get("status")));
                    }
                }
                self.steps = (!items.is_empty()).then(|| Steps { explanation: String::new(), items, source: StepsSource::Tasks });
                self.steps_rev += 1;
            }
            _ => {}
        }
    }

    fn set_steps(&mut self, raw: &Value, explanation: &str) {
        let items = normalize_steps(raw);
        self.steps = (!items.is_empty()).then(|| Steps { explanation: explanation.into(), items, source: StepsSource::List });
        self.steps_rev += 1;
    }

    fn settle(&mut self, key: ItemKey) {
        let blank = match self.text_mut(key) {
            Some(t) => {
                t.draft = false;
                t.text.trim().is_empty()
            }
            None => false,
        };
        self.touch_item(key);
        if blank {
            self.remove(key);
            return;
        }
        if let Some(i) = self.index_of(key)
            && i > 0
            && matches!(self.items[i].body, ItemBody::Thinking(_))
            && matches!(&self.items[i - 1].body, ItemBody::Thinking(prev) if !prev.draft)
        {
            let (text, uuid, partial, at_ms) = match &self.items[i].body {
                ItemBody::Thinking(t) => (t.text.clone(), t.uuid.clone(), t.partial, t.at_ms),
                _ => return,
            };
            let prev_key = self.items[i - 1].key;
            if let ItemBody::Thinking(prev) = &mut self.items[i - 1].body {
                append_thinking(prev, &text, &uuid, partial, at_ms);
            }
            self.touch_item(prev_key);
            self.remove(key);
        }
    }

    /// The socket was attached again. A host that says what is being said to whoever attaches says it whole, so
    /// what this viewer had of it is dropped; from an older host nothing would replace it, and it stays.
    pub fn attached(&mut self, host_revision: u32) {
        if host_revision < HOST_REPLAYS {
            return;
        }
        for key in std::mem::take(&mut self.drafts) {
            self.remove(key);
        }
        self.current = None;
    }

    /// Drafts whose finished message never came (an interrupt) stay as what was said so far.
    fn settle_drafts(&mut self) {
        for key in std::mem::take(&mut self.drafts) {
            self.settle(key);
        }
        self.current = None;
    }

    fn control_request(&mut self, line: &Value) {
        let req = object_or_empty(line.get("request"));
        let request_id = js_text(line.get("request_id"));
        match str_of(&req, "subtype") {
            Some("elicitation") => self.elicitation(&req, &request_id),
            Some("can_use_tool") => {
                let tool_use_id = js_text(req.get("tool_use_id"));
                let input = object_or_empty(req.get("input"));
                let idx = match self.tool_index(&tool_use_id).filter(|_| !tool_use_id.is_empty()) {
                    Some(idx) => {
                        if str_of(&req, "tool_name") == Some("AskUserQuestion") {
                            self.tools[idx].name = "AskUserQuestion".into();
                            if input.get("questions").and_then(Value::as_array).is_some_and(|q| !q.is_empty()) {
                                self.tools[idx].input = input.clone();
                            }
                        }
                        idx
                    }
                    None => {
                        let id = if tool_use_id.is_empty() { request_id.clone() } else { tool_use_id };
                        let name = js_text(req.get("tool_name"));
                        self.standalone_tool(id, if name.is_empty() { "tool".into() } else { name }, input.clone())
                    }
                };
                let suggestions = req.get("permission_suggestions").and_then(Value::as_array).cloned().unwrap_or_default();
                let r = Request {
                    id: request_id.clone(),
                    kind: RequestKind::Permission,
                    elicitation_id: String::new(),
                    input,
                    description: js_text(req.get("description")),
                    open: true,
                    decision: Decision::Pending,
                    answers: None,
                    suggestions,
                    granted: Vec::new(),
                    tool: idx,
                };
                self.attach_request(idx, &request_id, r);
            }
            _ => {}
        }
    }

    fn standalone_tool(&mut self, id: String, name: String, input: Value) -> ToolIdx {
        let mut tool = ToolCall::new(id.clone(), name, input);
        tool.is_solo = true;
        let idx = self.tools.len();
        self.tools.push(tool);
        let key = self.add(ItemBody::Tool(idx));
        self.tools[idx].holder = Some(key);
        self.set_tool(&id, idx);
        idx
    }

    fn attach_request(&mut self, tool: ToolIdx, request_id: &str, request: Request) {
        let r = self.requests.len();
        self.requests.push(request);
        self.request_ids.insert(request_id.to_string(), r);
        self.tools[tool].request = Some(r);
        self.touch_tool(tool);
    }

    /// An MCP server asks the person for input: shown as a question card on its own call.
    fn elicitation(&mut self, req: &Value, request_id: &str) {
        let server = {
            let s = js_text(req.get("mcp_server_name"));
            if s.is_empty() { "MCP".to_string() } else { s }
        };
        let message = js_text(req.get("message"));
        let url = js_text(req.get("url"));
        let header = format!("MCP: {server}");
        let props = req.get("requested_schema").filter(|s| s.is_object()).and_then(|s| s.get("properties")).filter(|p| p.is_object());
        let order: Vec<String> = match req.get("property_order").and_then(Value::as_array).filter(|o| !o.is_empty()) {
            Some(o) => o.iter().map(js_string).collect(),
            None => props.and_then(Value::as_object).map(|p| p.keys().cloned().collect()).unwrap_or_default(),
        };
        let mut questions = Vec::new();
        if let Some(props) = props {
            for key in &order {
                let Some(prop) = props.get(key).filter(|p| p.is_object()) else { continue };
                let label = [js_text(prop.get("title")), js_text(prop.get("description"))].into_iter().find(|s| !s.is_empty()).unwrap_or_else(|| key.clone());
                let options: Vec<Value> = if let Some(values) = prop.get("enum").and_then(Value::as_array) {
                    values.iter().filter_map(Value::as_str).filter(|v| !v.is_empty()).map(|v| json!({ "id": v, "label": v })).collect()
                } else if str_of(prop, "type") == Some("boolean") {
                    vec![json!({ "id": "true", "label": "Yes" }), json!({ "id": "false", "label": "No" })]
                } else {
                    Vec::new()
                };
                questions.push(json!({ "key": key, "header": header, "question": label, "options": options, "multiSelect": false }));
            }
        }
        if questions.is_empty() {
            let mut prompt = if message.is_empty() { format!("MCP server {server} requests input.") } else { message.clone() };
            if !url.is_empty() {
                prompt = format!("{prompt}\n{url}");
            }
            questions.push(json!({ "key": "confirm", "header": header, "question": prompt, "options": [{ "id": "accept", "label": "Accept" }], "multiSelect": false }));
        }
        let input = json!({ "questions": questions });
        let elicitation_id = js_text(req.get("elicitation_id"));
        let tool_id = if elicitation_id.is_empty() { request_id.to_string() } else { elicitation_id.clone() };
        let idx = match self.tool_index(&tool_id) {
            Some(idx) => idx,
            None => self.standalone_tool(tool_id, "AskUserQuestion".into(), input.clone()),
        };
        let r = Request {
            id: request_id.into(),
            kind: RequestKind::Elicitation,
            elicitation_id,
            input,
            description: message,
            open: true,
            decision: Decision::Pending,
            answers: None,
            suggestions: Vec::new(),
            granted: Vec::new(),
            tool: idx,
        };
        self.attach_request(idx, request_id, r);
    }

    fn answered(&mut self, line: &Value) {
        let r = object_or_empty(line.get("response"));
        let inner = object_or_empty(r.get("response"));
        let Some(&ri) = self.request_ids.get(&js_text(r.get("request_id"))) else { return };
        let req = &mut self.requests[ri];
        req.open = false;
        if let Some(action) = str_of(&inner, "action") {
            req.decision = if action == "accept" { Decision::Allow } else { Decision::Deny };
            req.answers = inner.get("content").filter(|c| is_obj(Some(c))).cloned();
        } else {
            req.decision = if str_of(&r, "subtype") == Some("error") {
                Decision::Deny
            } else {
                let behavior = js_text(inner.get("behavior"));
                Decision::parse(if behavior.is_empty() { "allow" } else { &behavior })
            };
            req.answers = inner.get("updatedInput").and_then(|u| u.get("answers")).filter(|a| truthy(Some(a))).cloned();
        }
        req.granted = inner.get("updatedPermissions").and_then(Value::as_array).cloned().unwrap_or_default();
        let tool = req.tool;
        self.touch_tool(tool);
    }

    fn close(&mut self, request_id: &str, decision: Decision) {
        let Some(&ri) = self.request_ids.get(request_id) else { return };
        if !self.requests[ri].open {
            return;
        }
        self.requests[ri].open = false;
        self.requests[ri].decision = decision;
        let tool = self.requests[ri].tool;
        self.touch_tool(tool);
    }

    fn close_open_requests(&mut self) {
        for (id, ri) in self.mapped_requests() {
            if self.requests[ri].open {
                self.close(&id, Decision::Cancelled);
            }
        }
    }

    fn result(&mut self, line: &Value) {
        self.busy = false;
        self.settle_drafts();
        let pending = std::mem::take(&mut self.pending);
        for key in pending {
            let Some(u) = self.user_mut(key) else { continue };
            if u.settled {
                continue;
            }
            u.pending = false;
            u.settled = true;
            self.pending.push(key);
            self.touch_item(key);
        }
        self.close_open_requests();
        let running: HashSet<String> = line.get("running").and_then(Value::as_array).map(|a| a.iter().map(js_string).collect()).unwrap_or_default();
        for idx in self.mapped_tools() {
            let t = &self.tools[idx];
            let parent_running = t.parent.is_some_and(|p| self.task_running(p));
            if t.result.is_some() || t.stopped || parent_running || outlives_turn(&t.name) || running.contains(&t.id) {
                continue;
            }
            self.tools[idx].stopped = true;
            self.touch_tool(idx);
        }
        let subtype = js_text(line.get("subtype"));
        if truthy(line.get("is_error")) && subtype != "error_during_execution" {
            let said = js_text(line.get("result"));
            let text = if !said.is_empty() && line.get("result").is_some_and(Value::is_string) {
                said
            } else if subtype.is_empty() {
                "error".into()
            } else {
                subtype.replace('_', " ")
            };
            self.note(Tone::Error, NoteKind::TurnError, text);
        }
    }

    fn roster(&mut self, line: &Value) {
        let members: Vec<SwarmMember> = line
            .get("members")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter(|m| str_of(m, "name").is_some())
                    .map(|m| SwarmMember {
                        name: string_of(m, "name"),
                        role: js_text(m.get("role")),
                        state: js_text(m.get("state")),
                        activity: js_text(m.get("activity")),
                        steps: num_of(m, "steps").unwrap_or(0.0),
                        failed: crate::js::is_true(m, "failed"),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let title = js_text(line.get("title"));
        let Some(key) = self.swarm else {
            self.swarm = Some(self.add(ItemBody::SwarmRoster(SwarmRoster { title, members, ended: false })));
            return;
        };
        if let Some(ChatItem { body: ItemBody::SwarmRoster(s), .. }) = self.item_mut(key) {
            s.title = title;
            s.members = members;
        }
        self.touch_item(key);
    }

    fn post(&mut self, line: &Value) {
        let seq = match line.get("seq") {
            Some(Value::Number(n)) => n.as_f64(),
            Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
            _ => None,
        };
        let Some(seq) = seq.filter(|s| s.is_finite()).map(|s| s as i64) else { return };
        if !self.posted.insert(seq) {
            return;
        }
        let at = stamp_of(line);
        self.clock(at);
        self.add(ItemBody::SwarmPost(SwarmPost { seq, agent: js_text(line.get("agent")), text: js_text(line.get("text")), at_ms: at }));
    }

    fn system(&mut self, line: &Value) {
        let subtype = str_of(line, "subtype").unwrap_or("");
        let tool_of = |m: &Self| m.tool_index(&js_text(line.get("tool_use_id")));
        match subtype {
            "plan_steps" => {
                let explanation = js_text(line.get("explanation"));
                self.set_steps(line.get("steps").unwrap_or(&Value::Null), &explanation);
            }
            "tool_output_delta" => {
                let Some(idx) = tool_of(self).filter(|&i| self.tools[i].result.is_none()) else { return };
                let delta = js_text(line.get("delta"));
                if delta.is_empty() {
                    return;
                }
                let out = &mut self.tools[idx].live_output;
                out.push_str(&delta);
                if utf16_len(out) > LIVE_OUTPUT_MOST {
                    *out = utf16_suffix(out, LIVE_OUTPUT_MOST).to_string();
                }
                self.touch_tool(idx);
            }
            "tool_progress" => {
                let Some(idx) = tool_of(self).filter(|&i| self.tools[i].result.is_none()) else { return };
                let msg = js_text(line.get("message")).trim().to_string();
                if msg.is_empty() {
                    return;
                }
                self.tools[idx].live_progress = msg;
                self.touch_tool(idx);
            }
            "guardian_denied" => {
                let Some(idx) = tool_of(self) else { return };
                let review_id = js_text(line.get("review_id"));
                let status = js_text(line.get("status"));
                self.tools[idx].guardian = Some(Guardian {
                    review_id: review_id.clone(),
                    status: if status.is_empty() { "denied".into() } else { status },
                    risk_level: js_text(line.get("risk_level")),
                    rationale: js_text(line.get("rationale")),
                    approved: false,
                });
                if !review_id.is_empty() {
                    self.guardian_reviews.insert(review_id, idx);
                }
                self.touch_tool(idx);
            }
            "guardian_approved" => {
                let Some(&idx) = self.guardian_reviews.get(&js_text(line.get("review_id"))) else { return };
                let Some(g) = self.tools[idx].guardian.as_mut() else { return };
                g.approved = true;
                self.touch_tool(idx);
            }
            "elicitation_complete" => {
                let eid = js_text(line.get("elicitation_id"));
                for (id, ri) in self.mapped_requests() {
                    let r = &self.requests[ri];
                    if r.open && r.kind == RequestKind::Elicitation && (eid.is_empty() || r.elicitation_id == eid) {
                        self.close(&id, Decision::Cancelled);
                    }
                }
            }
            "swarm_roster" => self.roster(line),
            "swarm_post" => self.post(line),
            "task_started" | "task_progress" | "task_notification" => {
                let Some(idx) = tool_of(self) else { return };
                let task = self.tools[idx].task.get_or_insert_with(|| TaskState { status: "running".into(), ..Default::default() });
                match subtype {
                    "task_started" => {
                        task.description = js_text(line.get("description"));
                        task.background = truthy(line.get("is_backgrounded"));
                        task.status = "running".into();
                    }
                    "task_progress" => {
                        if truthy(line.get("description")) {
                            task.last = js_text(line.get("description"));
                        }
                        if let Some(uses) = line.get("usage").and_then(|u| num_of(u, "tool_uses")) {
                            task.uses = uses.max(0.0) as u64;
                        }
                    }
                    _ => {
                        let status = js_text(line.get("status"));
                        task.status = if status.is_empty() { "completed".into() } else { status };
                    }
                }
                self.touch_tool(idx);
            }
            "compact_boundary" => {
                self.note(Tone::Plain, NoteKind::CompactBoundary, "Conversation compacted".into());
            }
            "scheduled_task_fire" => {
                let text = js_text(line.get("content")).trim().to_string();
                let said = if text.is_empty() { "Scheduled task fired".to_string() } else { format!("Scheduled task: {}", ellipsize(&text, 240, 239)) };
                self.note(Tone::Plain, NoteKind::Scheduled, said);
            }
            "api_error" | "api_retry" => {
                let err = line.get("error").filter(|e| truthy(Some(e)));
                let why = err
                    .map(|e| if truthy(e.get("message")) { js_text(e.get("message")) } else { js_text(e.get("type")) })
                    .filter(|w| !w.is_empty())
                    .or_else(|| Some(js_text(line.get("message"))).filter(|m| !m.is_empty()))
                    .unwrap_or_else(|| "API error".into());
                self.note(Tone::Error, NoteKind::ApiRetry, why);
            }
            _ => {}
        }
    }

    /// The session ended: nothing outlives it, not a call cut off mid-turn, a timer still to fire, or a subagent
    /// left in the background.
    pub fn exited(&mut self, code: Option<i64>) {
        self.ended = true;
        self.exit_code = code;
        self.busy = false;
        self.settle_drafts();
        self.close_open_requests();
        for idx in self.mapped_tools() {
            let t = &self.tools[idx];
            if t.stopped || (t.result.is_some() && !self.task_running(idx)) {
                continue;
            }
            self.tools[idx].stopped = true;
            self.touch_tool(idx);
        }
        if let Some(key) = self.swarm {
            let mut changed = false;
            if let Some(ChatItem { body: ItemBody::SwarmRoster(s), .. }) = self.item_mut(key) {
                changed = !s.ended;
                s.ended = true;
            }
            if changed {
                self.touch_item(key);
            }
        }
    }

    // ---- earlier conversation ----

    /// A page of earlier conversation, put ahead of what is shown. `next` is where the page before it ends, or
    /// `None` when this is the start. Returns how many items went in.
    pub fn prepend_history(&mut self, lines: &[Value], next: Option<i64>) -> usize {
        let mut older = ChatModel { next_key: self.next_key, local_offset: self.local_offset.clone(), ..ChatModel::new() };
        for line in lines {
            older.ingest_durable_line(line);
        }
        self.next_key = older.next_key;
        let (tool_off, req_off) = (self.tools.len(), self.requests.len());
        for mut t in std::mem::take(&mut older.tools) {
            t.parent = t.parent.map(|p| p + tool_off);
            t.request = t.request.map(|r| r + req_off);
            for c in &mut t.children {
                if let SubEntry::Tool(i) = c {
                    *i += tool_off;
                }
            }
            self.tools.push(t);
        }
        for mut r in std::mem::take(&mut older.requests) {
            r.tool += tool_off;
            self.requests.push(r);
        }
        for item in &mut older.items {
            match &mut item.body {
                ItemBody::Tool(i) => *i += tool_off,
                ItemBody::ToolRun(list) => list.iter_mut().for_each(|i| *i += tool_off),
                _ => {}
            }
        }
        match (older.swarm, self.swarm) {
            (Some(theirs), Some(mine)) => {
                let newest = match self.item(mine).map(|i| &i.body) {
                    Some(ItemBody::SwarmRoster(s)) => Some(s.clone()),
                    _ => None,
                };
                if let (Some(newest), Some(ChatItem { body: ItemBody::SwarmRoster(s), .. })) = (newest, older.items.iter_mut().find(|i| i.key == theirs)) {
                    *s = newest;
                }
                self.remove(mine);
                self.swarm = Some(theirs);
            }
            (Some(theirs), None) => self.swarm = Some(theirs),
            _ => {}
        }
        older.items.retain(|i| !matches!(&i.body, ItemBody::SwarmPost(p) if self.posted.contains(&p.seq)));
        self.posted.extend(older.posted.iter().copied());
        let mut older_ids: Vec<(String, ToolIdx)> = older.tool_ids.into_iter().map(|(id, i)| (id, i + tool_off)).collect();
        older_ids.sort_by_key(|&(_, i)| i);
        for (id, idx) in older_ids {
            if self.tools[idx].result.is_none() {
                match self.orphans.remove(&id) {
                    Some(late) => self.tools[idx].result = Some(late),
                    None => self.tools[idx].stopped = true,
                }
            }
            self.tool_ids.entry(id).or_insert(idx);
        }
        self.orphans.extend(older.orphans);
        match self.items.first().map(|i| (i.key, &i.body)) {
            Some((key, ItemBody::Time { at_ms })) => {
                let at = *at_ms;
                if older.last_at.is_some() && older.mark_at.is_none() && !self.pause_before(older.last_at, at) {
                    self.remove(key);
                }
            }
            Some(_) => {
                if let Some(at) = older.mark_at {
                    let key = self.new_key();
                    older.items.push(ChatItem { key, rev: 0, body: ItemBody::Time { at_ms: at } });
                }
            }
            None => {}
        }
        let seam_is_run = matches!(older.items.last().map(|i| &i.body), Some(ItemBody::ToolRun(_)));
        let first_run = match self.items.first() {
            Some(ChatItem { key, body: ItemBody::ToolRun(_), .. }) => Some(*key),
            _ => None,
        };
        if let (true, Some(first)) = (seam_is_run, first_run)
            && let Some(ChatItem { body: ItemBody::ToolRun(seam), .. }) = older.items.pop()
        {
            for &t in &seam {
                self.tools[t].holder = Some(first);
            }
            if let Some(ChatItem { body: ItemBody::ToolRun(list), .. }) = self.items.first_mut() {
                let mut joined = seam;
                joined.append(list);
                *list = joined;
            }
            self.touch_item(first);
        }
        let seam_is_thinking = matches!(older.items.last().map(|i| &i.body), Some(ItemBody::Thinking(t)) if !t.draft);
        let first_thinking = match self.items.first() {
            Some(ChatItem { key, body: ItemBody::Thinking(t), .. }) if !t.draft => Some(*key),
            _ => None,
        };
        if let (true, Some(first)) = (seam_is_thinking, first_thinking)
            && let Some(ChatItem { body: ItemBody::Thinking(mut seam), .. }) = older.items.pop()
        {
            if let Some(ChatItem { body: ItemBody::Thinking(head), .. }) = self.items.first_mut() {
                append_thinking(&mut seam, &head.text, &head.uuid, head.partial, head.at_ms);
                *head = seam;
            }
            self.touch_item(first);
        }
        let added = older.items.len();
        for item in &older.items {
            self.mark_dirty(item.key);
        }
        let mut items = older.items;
        items.append(&mut self.items);
        self.items = items;
        if older.oldest.is_some() {
            self.oldest = older.oldest;
        }
        self.earlier = next.is_some();
        added
    }

    // ---- the frames of a viewer's socket ----

    /// A request id for something sent to the host (`h1`, `rw2`, …).
    pub fn request_id(&mut self, prefix: &str) -> String {
        let id = format!("{prefix}{}", self.next_ask);
        self.next_ask += 1;
        id
    }

    /// Whether the host can page earlier conversation from its transcript.
    pub fn host_pages(&self) -> bool {
        self.stream.host_revision >= 3
    }

    /// Asks for the page before what is shown; `None` while one is being asked for, or when there is nowhere to ask from.
    pub fn ask_earlier(&mut self) -> Option<ClientMessage> {
        if self.history_request.is_some() {
            return None;
        }
        let ask = self.history_ask()?;
        let request = self.request_id("h");
        self.history_request = Some(request.clone());
        Some(ClientMessage::History { request, ask })
    }

    /// The socket closed: an answer to a question asked on it will not come.
    pub fn disconnected(&mut self) {
        self.history_request = None;
        self.rewind_waiters.clear();
    }

    /// Marks any open tools, requests, drafts, or background work settled for a read-only hibernated transcript.
    pub fn settle_hibernated(&mut self) {
        self.busy = false;
        self.settle_drafts();
        self.close_open_requests();
        for idx in 0..self.tools.len() {
            if self.tools[idx].result.is_none() && !self.tools[idx].stopped {
                self.tools[idx].stopped = true;
                self.touch_tool(idx);
            }
        }
        self.bg_tasks.clear();
        if let Some(key) = self.swarm {
            if let Some(ChatItem { body: ItemBody::SwarmRoster(s), .. }) = self.item_mut(key) {
                s.ended = true;
                for m in &mut s.members {
                    if m.state.eq_ignore_ascii_case("working") {
                        m.state = "waiting".into();
                    }
                }
            }
            self.touch_item(key);
        }
    }

    pub fn apply_snapshot(&mut self, snap: &Snapshot) -> SnapshotOutcome {
        let started_over = starts_over(self.stream.seq, self.stream.epoch, snap);
        if started_over {
            self.reset();
            self.stream.reader = LineBuffer::new(snap.starts_mid_line());
            self.stream.paged = false;
            self.history_request = None;
        }
        self.stream.epoch = snap.epoch;
        self.stream.host_revision = snap.chat;
        self.attached(snap.chat);
        self.stream.seq = snap.start;
        if !self.stream.paged {
            self.earlier = snap.earlier;
        }
        if !snap.session.is_empty() {
            self.stream.session = snap.session.clone();
        }
        SnapshotOutcome { started_over, title: snap.title.clone(), session: snap.session.clone() }
    }

    /// A binary frame: scrollback bytes, split into lines and taken in order.
    pub fn ingest_bytes(&mut self, bytes: &[u8]) {
        self.stream.seq += bytes.len() as u64;
        for line in self.stream.reader.push(bytes) {
            self.ingest_durable_line(&line);
        }
    }

    pub fn apply_frame(&mut self, frame: HostFrame) -> FrameOutcome {
        match frame {
            HostFrame::Snapshot(s) => return FrameOutcome::Snapshot(self.apply_snapshot(&s)),
            HostFrame::Live(line) => self.ingest_live_line(&line),
            HostFrame::Catalog(c) => self.catalog = c,
            HostFrame::Settings(s) => {
                self.takes_images = true;
                if !s.model.is_empty() {
                    self.model = s.model.clone();
                }
                self.settings = s;
            }
            HostFrame::Goal(g) => self.goal = g,
            HostFrame::Usage(u) => self.usage = u,
            HostFrame::RateLimits(r) => self.rate_limits = r,
            HostFrame::TurnDiff(d) => self.turn_diff = d,
            HostFrame::Queue(n) => self.queue_count = n,
            HostFrame::BgTasks(t) => self.bg_tasks = t,
            HostFrame::Exit(code) => self.exited(code),
            HostFrame::History { request, lines, next } => {
                if self.history_request.as_deref() == Some(request.as_str()) {
                    self.history_request = None;
                    self.stream.paged = true;
                    self.prepend_history(&lines, next);
                }
            }
            HostFrame::BtwAnswer { ok, question, response, error, .. } => self.btw.answered(question, ok, response, error),
            HostFrame::TaskResult { ok, action, task_id, output, error, .. } => {
                if !ok {
                    let text = if error.is_empty() { "Task action failed.".into() } else { error };
                    self.note(Tone::Error, NoteKind::TaskResult, text);
                } else {
                    let text = match action.as_str() {
                        "output" => {
                            let out = output.trim();
                            if out.is_empty() { format!("Task {task_id} has no output yet.") } else { format!("Task {task_id} output:\n{}", clip(out, 2000)) }
                        }
                        "stop" => format!("Stopped task {task_id}"),
                        "background" => "Sent running task to the background".into(),
                        _ => return FrameOutcome::Consumed,
                    };
                    self.note(Tone::Plain, NoteKind::TaskResult, text);
                }
            }
            HostFrame::CwdChanged { ok, cwd, error, .. } => {
                if ok {
                    self.note(Tone::Plain, NoteKind::Cwd, format!("Working directory: {cwd}"));
                } else {
                    self.note(Tone::Error, NoteKind::Cwd, if error.is_empty() { "Could not change directory.".into() } else { error });
                }
            }
            HostFrame::Forked { ok, session, error, .. } => {
                if ok {
                    let id = if session.is_empty() { String::new() } else { format!(" ({}…)", utf16_prefix(&session, 8)) };
                    self.note(Tone::Plain, NoteKind::Fork, format!("Forked conversation{id}"));
                } else {
                    self.note(Tone::Error, NoteKind::Fork, if error.is_empty() { "Could not fork conversation.".into() } else { error });
                }
            }
            HostFrame::Rewound { request, ok, dry_run, files_changed, insertions, deletions, error, .. } => {
                let waiter = self.rewind_waiters.remove(&request);
                if !ok {
                    self.clear_armed_rewind();
                    self.note(Tone::Error, NoteKind::Rewind, if error.is_empty() { "Could not rewind.".into() } else { error });
                    return FrameOutcome::Consumed;
                }
                let files = files_changed.len();
                let plural = |n: usize| if n == 1 { "file" } else { "files" };
                if let (true, Some((item, _))) = (dry_run, waiter) {
                    let counts = if insertions > 0 || deletions > 0 { format!(", +{insertions} -{deletions}") } else { String::new() };
                    let label = if files > 0 { format!("Confirm rewind ({files} {}{counts})", plural(files)) } else { "Confirm rewind".into() };
                    self.clear_armed_rewind();
                    self.armed_rewind = Some(ArmedRewind { item, label });
                    self.touch_item(item);
                    return FrameOutcome::Consumed;
                }
                self.clear_armed_rewind();
                let text = if files > 0 { format!("Rewound {files} {}", plural(files)) } else { "Rewound conversation".into() };
                self.note(Tone::Plain, NoteKind::Rewind, text);
            }
            other @ (HostFrame::Sessions { .. }
            | HostFrame::Resumed { .. }
            | HostFrame::Renamed { .. }
            | HostFrame::Commands { .. }
            | HostFrame::Mcp { .. }
            | HostFrame::Title(_)
            | HostFrame::Size { .. }
            | HostFrame::Unknown(_)) => return FrameOutcome::Passthrough(other),
        }
        FrameOutcome::Consumed
    }

    /// A side question that does not interrupt the turn.
    pub fn ask_btw(&mut self, question: &str) -> ClientMessage {
        self.btw.pending = Some(question.to_string());
        let request = self.request_id("btw");
        ClientMessage::Btw { request, question: question.into(), history: self.btw.history() }
    }

    /// Forks the conversation from a message; the note says it is on its way.
    pub fn request_fork(&mut self, item: ItemKey) -> ClientMessage {
        let (message_id, turn_id) = match self.item(item).map(|i| &i.body) {
            Some(ItemBody::User(u)) => (u.uuid.clone(), u.turn_id.clone()),
            _ => (String::new(), String::new()),
        };
        let request = self.request_id("f");
        self.note(Tone::Plain, NoteKind::Fork, "Forking conversation…".into());
        ClientMessage::Fork { request, message_id, turn_id }
    }

    /// The first click asks what a rewind would do (`dry_run`), arming the button; the second does it.
    pub fn request_rewind(&mut self, item: ItemKey, dry_run: bool) -> Option<ClientMessage> {
        let (message_id, turn_id) = match self.item(item).map(|i| &i.body) {
            Some(ItemBody::User(u)) => (u.uuid.clone(), u.turn_id.clone()),
            _ => return None,
        };
        let request = self.request_id("rw");
        self.rewind_waiters.insert(request.clone(), (item, dry_run));
        Some(ClientMessage::Rewind { request, message_id, turn_id, dry_run })
    }

    /// Disarms the rewind button (its 8 s ran out, or another answer came).
    pub fn clear_armed_rewind(&mut self) {
        if let Some(armed) = self.armed_rewind.take() {
            self.touch_item(armed.item);
        }
    }

    pub fn task_action(&mut self, action: &str, task_id: &str) -> ClientMessage {
        ClientMessage::TaskAction { request: self.request_id("ta"), action: action.into(), task_id: task_id.into() }
    }

    pub fn set_cwd(&mut self, path: &str) -> ClientMessage {
        ClientMessage::SetCwd { request: self.request_id("cd"), path: path.into() }
    }
}

fn reasoning_base(uuid: &str) -> &str {
    if let Some((prefix, suffix)) = uuid.rsplit_once('.')
        && prefix.ends_with(":t")
        && !suffix.is_empty()
        && suffix.bytes().all(|b| b.is_ascii_digit())
    {
        prefix
    } else {
        uuid
    }
}

fn append_thinking(prev: &mut TextBlock, text: &str, uuid: &str, partial: bool, at_ms: Option<i64>) {
    if !prev.text.is_empty() && !text.is_empty() {
        let same = !prev.uuid.is_empty() && !uuid.is_empty() && reasoning_base(&prev.uuid) == reasoning_base(uuid);
        if same {
            let ends_space = prev.text.chars().last().is_some_and(char::is_whitespace);
            let starts_space = text.chars().next().is_some_and(char::is_whitespace);
            if !ends_space && !starts_space {
                prev.text.push(' ');
            }
        } else {
            prev.text.push_str("\n\n");
        }
    }
    prev.text.push_str(text);
    if !uuid.is_empty() {
        prev.uuid = uuid.to_string();
    }
    prev.partial = partial;
    prev.at_ms = prev.at_ms.or(at_ms);
}

/// The words of a message: a string, or its text blocks joined.
pub fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| str_of(b, "type") == Some("text"))
            .filter_map(|b| str_of(b, "text"))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// What a tool result says, as text.
pub fn result_text(content: Option<&Value>) -> String {
    match content {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .map(|b| match str_of(b, "type") {
                Some("text") => js_text(b.get("text")),
                Some("image") => "[image]".into(),
                Some("document") => {
                    let title = js_text(b.get("title"));
                    if title.is_empty() { "[PDF]".into() } else { format!("[PDF: {title}]") }
                }
                _ => b.to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) => other.to_string(),
    }
}

/// What a tool the service ran came back with, in the model's own message.
pub fn server_result(block: &Value) -> ToolResult {
    let c = block.get("content");
    if let Some(obj) = c.filter(|c| c.is_object()) {
        let kind = js_text(obj.get("type"));
        if kind.ends_with("_error") {
            let lead = if str_of(block, "type") == Some("advisor_tool_result") { "Advisor unavailable" } else { "Failed" };
            let code = js_text(obj.get("error_code"));
            let text = if code.is_empty() { lead.to_string() } else { format!("{lead} ({code})") };
            return ToolResult { text, error: true };
        }
        if let Some(text) = str_of(obj, "text") {
            return ToolResult { text: text.into(), error: false };
        }
        if kind == "advisor_redacted_result" {
            return ToolResult { text: "Reviewed the conversation. Its advice went to the model and is not shown here.".into(), error: false };
        }
    }
    ToolResult { text: result_text(c), error: false }
}

fn input_of(block: &Value) -> Value {
    match block.get("input") {
        Some(v) if truthy(Some(v)) => v.clone(),
        _ => json!({}),
    }
}
