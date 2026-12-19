use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Datelike, Local};
use gpui_kit::component::button::Button;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::text::TextView;
use gpui_kit::component::{Selectable as _, Sizable as _};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Context, Div, Entity, FocusHandle, FontWeight, Hsla, KeyDownEvent, ScrollHandle,
    ScrollEvent, SharedString, Subscription, Task, WeakEntity, Window, div, point, px, relative,
};
use sd_chat_core::gist::{post_folds, short_model, thought_gist};
use sd_protocol::{
    SwarmBoardSnapshot, SwarmGoal, SwarmMember, SwarmMemberInfo, SwarmMemberItem, SwarmMemberTranscript, SwarmPost,
};

use super::modals::{Tone, button, dot, is_escape, pill, tip};
use crate::state::{AppActionSink, AppCommand, AppState};
use crate::theme::DeckPalette;

const POLL: Duration = Duration::from_millis(1500);
const POLL_GIVE_UP: Duration = Duration::from_secs(10);
const FLASH: Duration = Duration::from_millis(1200);
const POSTS_SHOWN: usize = 400;
const LATEST_FROM_PX: f32 = 140.0;
const STICK_WITHIN_PX: f32 = 80.0;
const SEQ_SCHEME: &str = "sd-seq:";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoardTab {
    Overview,
    Feed,
    Members,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BoardFilter {
    pub channel: String,
    pub agent: String,
    pub mention: String,
    pub query: String,
}

impl BoardFilter {
    pub fn is_active(&self) -> bool {
        !(self.channel.trim().is_empty()
            && self.agent.trim().is_empty()
            && self.mention.trim().is_empty()
            && self.query.trim().is_empty())
    }
}

/// `filterBoardPosts` in chat.js: channel, poster and `@`-mention match exactly (any case); the query
/// is a substring of poster, `#seq`, channel and text, and `#12` or `12` alone also finds post 12.
pub fn filter_posts<'a>(posts: &'a [SwarmPost], f: &BoardFilter) -> Vec<&'a SwarmPost> {
    let channel = f.channel.trim().to_lowercase();
    let agent = f.agent.trim().to_lowercase();
    let mention = f.mention.trim().to_lowercase();
    let query = f.query.trim().to_lowercase();
    let seq_query = query.strip_prefix('#').unwrap_or(&query);
    let seq_query = (!seq_query.is_empty() && seq_query.chars().all(|c| c.is_ascii_digit()))
        .then(|| seq_query.parse::<i64>().ok())
        .flatten();
    posts
        .iter()
        .filter(|p| {
            let post_channel = if p.channel.is_empty() { "main".to_string() } else { p.channel.to_lowercase() };
            if !channel.is_empty() && post_channel != channel {
                return false;
            }
            if !agent.is_empty() && p.agent.to_lowercase() != agent {
                return false;
            }
            if !mention.is_empty() && !(p.all || p.mentions.iter().any(|m| m.to_lowercase() == mention)) {
                return false;
            }
            if !query.is_empty() {
                if seq_query == Some(p.seq) {
                    return true;
                }
                let hay = format!("{} #{} {} {}", p.agent, p.seq, p.channel, p.text).to_lowercase();
                if !hay.contains(&query) {
                    return false;
                }
            }
            true
        })
        .collect()
}

#[derive(Clone, Copy, Debug)]
pub struct MemberFacts<'a> {
    pub killed: bool,
    pub state: &'a str,
    pub failed: bool,
    pub fail_kind: &'a str,
    pub done: bool,
}

impl<'a> From<&'a SwarmMember> for MemberFacts<'a> {
    fn from(m: &'a SwarmMember) -> Self {
        Self { killed: m.killed, state: &m.state, failed: m.failed, fail_kind: &m.fail_kind, done: m.done }
    }
}

impl<'a> From<&'a SwarmMemberInfo> for MemberFacts<'a> {
    fn from(m: &'a SwarmMemberInfo) -> Self {
        Self { killed: m.killed, state: &m.state, failed: m.failed, fail_kind: &m.fail_kind, done: false }
    }
}

fn is_killed(m: &SwarmMember) -> bool {
    m.killed || m.state == "killed"
}

/// `boardMemberState`: what a member's row says, once the session has ended every member is stopped.
pub fn member_state(m: Option<MemberFacts<'_>>, ended: bool) -> &'static str {
    let Some(m) = m else { return "queued" };
    if ended || m.killed || m.state == "killed" {
        "stopped"
    } else if m.failed {
        if m.fail_kind == "quota" { "quota" } else { "failed" }
    } else if m.done {
        "done"
    } else if m.state == "waiting" {
        "waiting"
    } else {
        "working"
    }
}

/// `sortBoardMembers`: working, then waiting, then stopped; the coordinator first within each; then by name.
pub fn sort_members(members: &[SwarmMember], show_killed: bool) -> Vec<&SwarmMember> {
    let rank = |m: &SwarmMember| if is_killed(m) { 2 } else if m.state == "waiting" { 1 } else { 0 };
    let mut list: Vec<&SwarmMember> = members.iter().filter(|m| show_killed || !is_killed(m)).collect();
    list.sort_by(|a, b| {
        rank(a)
            .cmp(&rank(b))
            .then_with(|| (a.role != "coordinator").cmp(&(b.role != "coordinator")))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    list
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskRow {
    pub name: String,
    pub description: String,
    pub member: Option<SwarmMember>,
    pub state: &'static str,
    pub activity: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadView {
    pub id: String,
    pub title: String,
    pub goal: String,
    pub rows: Vec<TaskRow>,
    pub done: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Overview {
    pub goal: Option<SwarmGoal>,
    pub tasks_total: usize,
    pub tasks_done: usize,
    pub failed: Vec<SwarmMember>,
    pub threads: Vec<ThreadView>,
    pub others: Vec<SwarmMember>,
}

/// `boardOverview`: the plan's goal and progress, failing members, each workstream's tasks with the
/// member running each, and the members no workstream names.
pub fn overview(snap: &SwarmBoardSnapshot, ended: bool) -> Overview {
    let by_name = |name: &str| snap.members.iter().find(|m| m.name == name);
    let Some(plan) = &snap.plan else {
        return Overview { failed: failed_members(snap, ended), ..Overview::default() };
    };
    let mut placed = HashSet::new();
    let threads = plan
        .threads
        .iter()
        .map(|th| {
            let rows: Vec<TaskRow> = th
                .tasks
                .iter()
                .map(|name| {
                    placed.insert(name.clone());
                    let m = by_name(name);
                    TaskRow {
                        name: name.clone(),
                        description: plan.tasks.get(name).cloned().unwrap_or_default(),
                        member: m.cloned(),
                        state: member_state(m.map(MemberFacts::from), ended),
                        activity: m
                            .filter(|m| !ended && !m.killed && m.state == "working")
                            .map(|m| m.activity.clone())
                            .unwrap_or_default(),
                    }
                })
                .collect();
            let done = rows.iter().filter(|r| r.state == "done").count();
            ThreadView { id: th.id.clone(), title: th.title.clone(), goal: th.goal.clone(), rows, done }
        })
        .collect();
    let workers: Vec<&SwarmMember> =
        snap.members.iter().filter(|m| !matches!(m.role.as_str(), "coordinator" | "narrator" | "monitor")).collect();
    let (tasks_total, tasks_done) = if plan.tasks.is_empty() {
        let tracked: Vec<&&SwarmMember> = workers.iter().filter(|m| !m.killed || m.done).collect();
        (tracked.len(), tracked.iter().filter(|m| m.done).count())
    } else {
        (plan.tasks.len(), plan.tasks.keys().filter(|n| by_name(n).is_some_and(|m| m.done)).count())
    };
    let unplaced: Vec<SwarmMember> =
        snap.members.iter().filter(|m| m.role != "coordinator" && !placed.contains(&m.name)).cloned().collect();
    Overview {
        goal: plan.goal.clone(),
        tasks_total,
        tasks_done,
        failed: failed_members(snap, ended),
        threads,
        others: sort_members(&unplaced, false).into_iter().cloned().collect(),
    }
}

fn failed_members(snap: &SwarmBoardSnapshot, ended: bool) -> Vec<SwarmMember> {
    if ended { Vec::new() } else { snap.members.iter().filter(|m| !m.killed && m.failed).cloned().collect() }
}

pub fn has_plan(snap: &SwarmBoardSnapshot) -> bool {
    snap.plan.as_ref().is_some_and(|p| p.goal.is_some() || !p.threads.is_empty())
}

/// The line under the title: "2 working · 1 waiting · 1 failed · 3 stopped · 57 posts".
pub fn header_meta(snap: &SwarmBoardSnapshot, ended: bool) -> String {
    let workers: Vec<&SwarmMember> = snap.members.iter().filter(|m| m.role != "coordinator").collect();
    let live: Vec<&&SwarmMember> = workers.iter().filter(|m| !m.killed).collect();
    let count = |state: &str| if ended { 0 } else { live.iter().filter(|m| m.state == state).count() };
    let killed = workers.iter().filter(|m| m.killed).count();
    let failed = if ended { 0 } else { snap.members.iter().filter(|m| !m.killed && m.failed).count() };
    let mut parts = Vec::new();
    for (n, word) in [(count("working"), "working"), (count("waiting"), "waiting"), (failed, "failed"), (killed, "stopped")] {
        if n > 0 {
            parts.push(format!("{n} {word}"));
        }
    }
    let total = post_total(snap);
    parts.push(if total == 1 { "1 post".into() } else { format!("{total} posts") });
    parts.join(" · ")
}

fn post_total(snap: &SwarmBoardSnapshot) -> usize {
    if snap.total_posts > 0 { snap.total_posts as usize } else { snap.posts.len() }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Where a markdown inline link that opens at `start` (`[`) ends: the index of its `)`.
fn link_end(chars: &[char], start: usize) -> Option<usize> {
    let close = start + 1 + chars[start + 1..].iter().position(|c| *c == ']')?;
    if chars.get(close + 1) != Some(&'(') {
        return None;
    }
    Some(close + 2 + chars[close + 2..].iter().position(|c| *c == ')')?)
}

fn link_line(line: &str, valid: &HashSet<i64>) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(line.len());
    let mut code_run: Option<usize> = None;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '`' {
            let run = chars[i..].iter().take_while(|c| **c == '`').count();
            code_run = match code_run {
                None => Some(run),
                Some(r) if r == run => None,
                open => open,
            };
            out.extend(&chars[i..i + run]);
            i += run;
            continue;
        }
        if code_run.is_none() {
            if c == '['
                && let Some(end) = link_end(&chars, i)
            {
                out.extend(&chars[i..=end]);
                i = end + 1;
                continue;
            }
            if c == '<'
                && let Some(len) = chars[i + 1..].iter().position(|c| *c == '>' || c.is_whitespace())
                && chars[i + 1 + len] == '>'
            {
                out.extend(&chars[i..=i + 1 + len]);
                i += len + 2;
                continue;
            }
            let after_boundary = i == 0 || chars[i - 1].is_whitespace() || matches!(chars[i - 1], '(' | '[' | '{');
            if c == '#' && after_boundary {
                let end = i + 1 + chars[i + 1..].iter().take_while(|c| c.is_ascii_digit()).count();
                if end > i + 1 && chars.get(end).is_none_or(|c| !is_word(*c)) {
                    let digits: String = chars[i + 1..end].iter().collect();
                    if let Ok(n) = digits.parse::<i64>()
                        && valid.contains(&n)
                    {
                        out.push_str(&format!("[#{n}]({SEQ_SCHEME}{n})"));
                        i = end;
                        continue;
                    }
                }
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

/// `linkSeqCitations`: each `#N` that names a post on the board becomes a link the board follows,
/// except in code and inside links already written.
pub fn link_citations(text: &str, valid: &HashSet<i64>) -> String {
    if valid.is_empty() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len() + 16);
    let mut fence: Option<&str> = None;
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let lead = line.trim_start();
        match fence {
            Some(f) => {
                if lead.starts_with(f) {
                    fence = None;
                }
                out.push_str(line);
            }
            None if lead.starts_with("```") || lead.starts_with("~~~") => {
                fence = Some(&lead[..3]);
                out.push_str(line);
            }
            None => out.push_str(&link_line(line, valid)),
        }
    }
    out
}

pub fn cited_seq(url: &str) -> Option<i64> {
    url.strip_prefix(SEQ_SCHEME)?.parse().ok()
}

/// Where post `seq` sits among the feed's children: after the toolbar and the note, if shown.
pub fn post_child_index(shown: &[&SwarmPost], seq: i64, has_note: bool) -> Option<usize> {
    shown.iter().position(|p| p.seq == seq).map(|i| 1 + usize::from(has_note) + i)
}

/// `timeLabel`: "Today 9:04 AM", "Yesterday 9:04 AM", a weekday within the week, else the date.
pub fn time_label(at: DateTime<Local>, now: DateTime<Local>) -> String {
    let clock = at.format("%-I:%M %p").to_string();
    let days = (now.date_naive() - at.date_naive()).num_days();
    if days <= 0 {
        format!("Today {clock}")
    } else if days == 1 {
        format!("Yesterday {clock}")
    } else if days < 7 {
        format!("{} {clock}", at.format("%A"))
    } else if at.year() != now.year() {
        at.format("%b %-d, %Y").to_string()
    } else {
        at.format("%b %-d").to_string()
    }
}

fn local_time(iso: Option<&str>) -> Option<DateTime<Local>> {
    iso.and_then(super::pr_pane::parse_time).map(|t| t.with_timezone(&Local))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MemberOpen {
    name: String,
    conversation: String,
    role: String,
    model: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum MemberSnap {
    Loading,
    Missing,
    Loaded(Box<SwarmMemberTranscript>),
}

type CloseCallback = Arc<dyn Fn() + Send + Sync>;
type BoardPoll = Arc<dyn Fn(Option<String>) + Send + Sync>;
type MemberPoll = Arc<dyn Fn(String, Option<String>) + Send + Sync>;

pub struct SwarmBoardView {
    state: Entity<AppState>,
    sink: AppActionSink,
    focus: FocusHandle,
    scroll: ScrollHandle,
    search: Entity<InputState>,
    host_id: String,
    open: bool,
    snap: Option<SwarmBoardSnapshot>,
    board_etag: String,
    offline: bool,
    tab: BoardTab,
    tab_picked: bool,
    filter: BoardFilter,
    follow: bool,
    show_killed: bool,
    opened_posts: HashSet<i64>,
    member: Option<MemberOpen>,
    member_snap: MemberSnap,
    member_etag: String,
    member_back: BoardTab,
    opened_details: HashSet<String>,
    flash: Option<(i64, u64)>,
    flash_gen: u64,
    stick: bool,
    in_flight: Option<Instant>,
    pending_focus: bool,
    clear_search: bool,
    on_close: Option<CloseCallback>,
    on_poll_board: Option<BoardPoll>,
    on_poll_member: Option<MemberPoll>,
    _flash_task: Option<Task<()>>,
    _poll: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl SwarmBoardView {
    pub fn new(state: Entity<AppState>, sink: AppActionSink, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search posts, @member, #seq…"));
        let typed = cx.subscribe(&search, |this: &mut Self, search, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                this.filter.query = search.read(cx).value().to_string();
                this.stick = this.follow;
                cx.notify();
            }
        });
        let observe = cx.observe(&state, |_, _, cx| cx.notify());
        let _poll = cx.spawn_in(window, async move |this: WeakEntity<Self>, cx| {
            loop {
                cx.background_executor().timer(POLL).await;
                if this.upgrade().is_none() {
                    break;
                }
                let _ = this.update_in(cx, |this, window, cx| {
                    if window.is_window_active() {
                        this.poll_now(cx);
                    }
                });
            }
        });
        Self {
            state,
            sink,
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            search,
            host_id: String::new(),
            open: false,
            snap: None,
            board_etag: String::new(),
            offline: false,
            tab: BoardTab::Feed,
            tab_picked: false,
            filter: BoardFilter::default(),
            follow: true,
            show_killed: false,
            opened_posts: HashSet::new(),
            member: None,
            member_snap: MemberSnap::Loading,
            member_etag: String::new(),
            member_back: BoardTab::Members,
            opened_details: HashSet::new(),
            flash: None,
            flash_gen: 0,
            stick: false,
            in_flight: None,
            pending_focus: false,
            clear_search: false,
            on_close: None,
            on_poll_board: None,
            on_poll_member: None,
            _flash_task: None,
            _poll,
            _subscriptions: vec![typed, observe],
        }
    }

    pub fn state(&self) -> &Entity<AppState> {
        &self.state
    }

    pub fn sink(&self) -> &AppActionSink {
        &self.sink
    }

    /// Opens the board on a session's swarm, optionally on one channel (`/swarm board --channel x`).
    pub fn set_host(&mut self, host_id: String, initial_channel: Option<String>, cx: &mut Context<Self>) {
        if host_id != self.host_id {
            self.snap = None;
            self.board_etag.clear();
            self.filter = BoardFilter::default();
            self.clear_search = true;
            self.opened_posts.clear();
            self.tab = BoardTab::Feed;
            self.tab_picked = false;
            self.in_flight = None;
        }
        self.host_id = host_id;
        if let Some(channel) = initial_channel.map(|c| c.trim().to_string()).filter(|c| !c.is_empty()) {
            self.filter.channel = channel;
            self.tab = BoardTab::Feed;
            self.tab_picked = true;
        }
        self.leave_member();
        self.open = true;
        self.follow = true;
        self.stick = true;
        self.pending_focus = true;
        self.poll_now(cx);
        cx.notify();
    }

    pub fn set_callbacks(&mut self, on_close: CloseCallback, on_poll_board: BoardPoll, on_poll_member: MemberPoll) {
        self.on_close = Some(on_close);
        self.on_poll_board = Some(on_poll_board);
        self.on_poll_member = Some(on_poll_member);
    }

    pub fn apply_board(&mut self, snapshot: SwarmBoardSnapshot, cx: &mut Context<Self>) {
        if self.member.is_none() {
            self.in_flight = None;
        }
        self.offline = false;
        if snapshot.unchanged {
            cx.notify();
            return;
        }
        self.board_etag = snapshot.etag.clone();
        let first_plan = self.snap.is_none() && snapshot.exists && snapshot.plan.is_some() && !self.tab_picked;
        let grew = self.snap.as_ref().is_none_or(|s| s.head != snapshot.head || s.posts.len() != snapshot.posts.len());
        if grew && self.follow {
            self.stick = true;
        }
        let names: Vec<&str> = snapshot.members.iter().map(|m| m.name.as_str()).collect();
        if !self.filter.agent.is_empty() && !names.contains(&self.filter.agent.as_str()) {
            self.filter.agent.clear();
        }
        if !self.filter.mention.is_empty() && !names.contains(&self.filter.mention.as_str()) {
            self.filter.mention.clear();
        }
        if first_plan && has_plan(&snapshot) {
            self.tab = BoardTab::Overview;
            self.to_top_unless_feed();
        }
        self.snap = Some(snapshot);
        if self.tab == BoardTab::Overview && !self.snap.as_ref().is_some_and(has_plan) {
            self.tab = BoardTab::Feed;
        }
        cx.notify();
    }

    pub fn apply_member(&mut self, conversation: String, transcript: SwarmMemberTranscript, cx: &mut Context<Self>) {
        if self.member.as_ref().is_none_or(|m| m.conversation != conversation) {
            return;
        }
        self.in_flight = None;
        self.offline = false;
        if transcript.unchanged {
            return;
        }
        let near_bottom = {
            let (offset, max) = (self.scroll.offset().y, self.scroll.max_offset().y);
            f32::from(max) + f32::from(offset) < STICK_WITHIN_PX
        };
        self.stick = near_bottom || !matches!(self.member_snap, MemberSnap::Loaded(_));
        self.member_etag = transcript.etag.clone();
        self.member_snap = MemberSnap::Loaded(Box::new(transcript));
        cx.notify();
    }

    /// The member's transcript is gone (`404`).
    pub fn apply_member_missing(&mut self, conversation: String, cx: &mut Context<Self>) {
        if self.member.as_ref().is_some_and(|m| m.conversation == conversation) {
            self.in_flight = None;
            self.member_snap = MemberSnap::Missing;
            cx.notify();
        }
    }

    /// A poll that failed: the header reads "Reconnecting" until one succeeds.
    pub fn apply_poll_error(&mut self, cx: &mut Context<Self>) {
        self.in_flight = None;
        self.offline = true;
        cx.notify();
    }

    fn ended(&self, cx: &App) -> bool {
        self.state.read(cx).session(&self.host_id).is_some_and(|s| s.host_exited)
    }

    fn poll_now(&mut self, cx: &mut Context<Self>) {
        if !self.open || self.host_id.is_empty() {
            return;
        }
        if self.in_flight.is_some_and(|at| at.elapsed() < POLL_GIVE_UP) {
            return;
        }
        let etag = |e: &str| (!e.is_empty()).then(|| e.to_string());
        match &self.member {
            Some(m) => {
                let Some(f) = self.on_poll_member.clone() else { return };
                let (conversation, tag) = (m.conversation.clone(), etag(&self.member_etag));
                self.in_flight = Some(Instant::now());
                cx.defer(move |_| f(conversation, tag));
            }
            None => {
                let Some(f) = self.on_poll_board.clone() else { return };
                let tag = etag(&self.board_etag);
                self.in_flight = Some(Instant::now());
                cx.defer(move |_| f(tag));
            }
        }
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.in_flight = None;
        self.poll_now(cx);
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        self.open = false;
        self.in_flight = None;
        if let Some(f) = self.on_close.clone() {
            cx.defer(move |_| f());
        }
    }

    fn leave_member(&mut self) {
        self.member = None;
        self.member_snap = MemberSnap::Loading;
        self.member_etag.clear();
    }

    fn to_top_unless_feed(&self) {
        if self.tab != BoardTab::Feed {
            self.scroll.set_offset(point(px(0.), px(0.)));
        }
    }

    fn pick_tab(&mut self, tab: BoardTab, cx: &mut Context<Self>) {
        self.tab = tab;
        self.tab_picked = true;
        self.leave_member();
        self.in_flight = None;
        self.stick = tab == BoardTab::Feed && self.follow;
        self.to_top_unless_feed();
        self.poll_now(cx);
        cx.notify();
    }

    fn open_member(&mut self, name: String, conversation: String, role: String, model: String, cx: &mut Context<Self>) {
        if conversation.is_empty() {
            return;
        }
        self.member_back = self.tab;
        self.member = Some(MemberOpen { name, conversation, role, model });
        self.member_snap = MemberSnap::Loading;
        self.member_etag.clear();
        self.opened_details.clear();
        self.in_flight = None;
        self.poll_now(cx);
        cx.notify();
    }

    fn close_member(&mut self, cx: &mut Context<Self>) {
        self.leave_member();
        self.tab = self.member_back;
        self.in_flight = None;
        self.stick = self.tab == BoardTab::Feed && self.follow;
        self.to_top_unless_feed();
        self.poll_now(cx);
        cx.notify();
    }

    fn clear_filters(&mut self) {
        self.filter = BoardFilter::default();
        self.clear_search = true;
    }

    fn jump_to(&mut self, seq: i64, cx: &mut Context<Self>) {
        let Some(snap) = &self.snap else { return };
        if !filter_posts(&snap.posts, &self.filter).iter().any(|p| p.seq == seq) && self.filter.is_active() {
            self.clear_filters();
        }
        let shown = self.shown_posts();
        let note = self.snap.as_ref().is_some_and(|s| s.omitted_posts > 0);
        let Some(index) = post_child_index(&shown, seq, note) else { return };
        self.follow = false;
        self.stick = false;
        self.scroll.scroll_to_item(index);
        self.flash_gen += 1;
        let generation = self.flash_gen;
        self.flash = Some((seq, generation));
        self._flash_task = Some(cx.spawn(async move |this: WeakEntity<Self>, cx| {
            cx.background_executor().timer(FLASH).await;
            let _ = this.update(cx, |this, cx| {
                if this.flash.is_some_and(|(_, g)| g == generation) {
                    this.flash = None;
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    fn shown_posts(&self) -> Vec<&SwarmPost> {
        let Some(snap) = &self.snap else { return Vec::new() };
        let mut shown = filter_posts(&snap.posts, &self.filter);
        if shown.len() > POSTS_SHOWN {
            shown.drain(..shown.len() - POSTS_SHOWN);
        }
        shown
    }

    fn act(
        &self,
        cx: &mut Context<Self>,
        f: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> impl Fn(&mut Window, &mut App) + 'static {
        let listener = cx.listener(move |this, _: &(), window, cx| f(this, window, cx));
        move |window, cx| listener(&(), window, cx)
    }

    fn toggle_detail(&mut self, key: String, cx: &mut Context<Self>) {
        if !self.opened_details.remove(&key) {
            self.opened_details.insert(key);
        }
        cx.notify();
    }

    fn state_color(state: &str, p: &DeckPalette) -> Hsla {
        match state {
            "working" => p.blue,
            "done" => p.green,
            "failed" | "quota" => p.red,
            _ => p.fg2,
        }
    }

    fn state_dot(state: &str, p: &DeckPalette) -> Div {
        match state {
            "waiting" => div().flex_none().size(px(8.)).rounded_full().border_1().border_color(p.fg2),
            "working" => dot(p.blue, 8.),
            "done" => dot(p.green, 8.),
            "failed" | "quota" => dot(p.red, 8.),
            _ => dot(p.fg3, 8.),
        }
    }

    fn markdown(&self, id: impl Into<SharedString>, text: String, cx: &mut Context<Self>) -> TextView {
        let weak = cx.entity().downgrade();
        let sink = self.sink.clone();
        TextView::markdown(gpui_kit::ElementId::Name(id.into()), text).selectable(true).on_link_click(move |url, _, _, cx| {
            match cited_seq(url) {
                Some(seq) => {
                    let _ = weak.update(cx, |this, cx| this.jump_to(seq, cx));
                }
                None => sink(AppCommand::OpenLink(url.to_string())),
            }
        })
    }

    fn header(&self, ended: bool, p: &DeckPalette, cx: &mut Context<Self>) -> Div {
        let exists = self.snap.as_ref().is_some_and(|s| s.exists);
        let (mode, word) = if self.offline {
            (p.amber, "Reconnecting")
        } else if !exists {
            (p.blue, "Watching")
        } else if ended {
            (p.fg3, "Ended")
        } else {
            (p.green, "Live")
        };
        let title = self.snap.as_ref().filter(|s| s.exists && !s.title.is_empty()).map(|s| s.title.clone()).unwrap_or_else(|| "Swarm".into());
        let mut head = div().flex_none().border_b_1().border_color(p.border).bg(p.chat_bg).px_4().pt_3().child(
            div()
                .flex()
                .items_center()
                .gap(px(10.))
                .min_w_0()
                .child(div().min_w_0().truncate().text_base().font_weight(FontWeight::SEMIBOLD).child(title))
                .child(div().flex().flex_none().items_center().gap(px(6.)).text_xs().text_color(p.fg2).child(dot(mode, 8.)).child(word))
                .child(div().flex_1())
                .child(button("sd-sb-refresh", "Refresh", Tone::Plain, true, self.act(cx, |this, _, cx| this.refresh(cx))))
                .child(
                    div()
                        .id("sd-sb-close-wrap")
                        .tooltip(tip("Close board (Esc)"))
                        .child(button("sd-sb-close", "×", Tone::Ghost, true, self.act(cx, |this, _, cx| this.close(cx)))),
                ),
        );
        let Some(snap) = self.snap.as_ref().filter(|s| s.exists) else { return head.pb_3() };
        head = head.child(div().mt_1().text_sm().text_color(p.fg3).child(header_meta(snap, ended)));
        if self.member.is_some() {
            return head.pb_3();
        }
        let total = post_total(snap);
        let live = snap.members.iter().filter(|m| !m.killed).count();
        let members = if live > 0 { live } else { snap.members.len() };
        let mut tabs = div().flex().gap(px(6.)).mt(px(10.));
        let entries = [
            (BoardTab::Overview, "Overview", 0usize, has_plan(snap)),
            (BoardTab::Feed, "Board", total, true),
            (BoardTab::Members, "Members", members, true),
        ];
        for (tab, label, count, shown) in entries {
            if !shown {
                continue;
            }
            let active = self.tab == tab;
            tabs = tabs.child(
                div()
                    .id(SharedString::from(format!("sd-sb-tab-{label}")))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .px_3()
                    .py(px(6.))
                    .rounded_t_md()
                    .border_b_2()
                    .border_color(if active { p.blue } else { gpui_kit::transparent_black() })
                    .text_sm()
                    .text_color(if active { p.fg } else { p.fg2 })
                    .when(active, |d| d.font_weight(FontWeight::SEMIBOLD))
                    .hover(|s| s.bg(p.chat_tint))
                    .cursor_pointer()
                    .child(label)
                    .when(count > 0, |d| d.child(div().text_xs().text_color(p.fg3).child(count.to_string())))
                    .on_click(cx.listener(move |this, _, _, cx| this.pick_tab(tab, cx))),
            );
        }
        head.child(tabs)
    }

    fn picker(
        &self,
        id: &'static str,
        all: &'static str,
        options: Vec<String>,
        hash: bool,
        field: fn(&mut BoardFilter) -> &mut String,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let current = field(&mut self.filter.clone()).clone();
        let label = if current.is_empty() {
            all.to_string()
        } else if hash {
            format!("#{current}")
        } else {
            current.clone()
        };
        let weak = cx.entity().downgrade();
        Button::new(id).label(label).small().outline().dropdown_menu(move |menu, _, _| {
            let mut menu = menu;
            for value in std::iter::once(String::new()).chain(options.iter().cloned()) {
                let text = if value.is_empty() {
                    all.to_string()
                } else if hash {
                    format!("#{value}")
                } else {
                    value.clone()
                };
                let weak = weak.clone();
                let checked = value == current;
                menu = menu.item(PopupMenuItem::new(text).checked(checked).on_click(move |_, _, cx| {
                    let value = value.clone();
                    let _ = weak.update(cx, |this, cx| {
                        *field(&mut this.filter) = value;
                        this.stick = this.follow;
                        cx.notify();
                    });
                }));
            }
            menu
        })
    }

    fn feed(&mut self, ended: bool, p: &DeckPalette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let _ = ended;
        let Some(snap) = self.snap.clone() else { return Vec::new() };
        let members: Vec<String> = snap.members.iter().map(|m| m.name.clone()).filter(|n| !n.is_empty()).collect();
        let channels: Vec<String> = if snap.channels.is_empty() { vec!["main".into()] } else { snap.channels.clone() };
        let follow = self.follow;
        let toolbar = div()
            .flex()
            .flex_col()
            .gap_2()
            .pb(px(10.))
            .mb_3()
            .border_b_1()
            .border_color(p.border)
            .child(Input::new(&self.search).cleanable(true))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(self.picker("sd-sb-from", "From anyone", members.clone(), false, |f| &mut f.agent, cx))
                    .child(self.picker("sd-sb-to", "To anyone", members, false, |f| &mut f.mention, cx))
                    .when(channels.len() > 1, |d| {
                        d.child(self.picker("sd-sb-channel", "All channels", channels.clone(), true, |f| &mut f.channel, cx))
                    })
                    .child(div().flex_1())
                    .child(
                        Button::new("sd-sb-follow")
                            .label("Follow")
                            .small()
                            .outline()
                            .selected(follow)
                            .tooltip("Keep the newest post in view")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.follow = !this.follow;
                                this.stick = this.follow;
                                cx.notify();
                            })),
                    ),
            );
        let mut out = vec![toolbar.into_any_element()];
        if snap.omitted_posts > 0 {
            out.push(
                div()
                    .pb_2()
                    .text_sm()
                    .text_color(p.fg3)
                    .child(format!("Showing the newest {} of {} posts.", snap.posts.len(), snap.total_posts))
                    .into_any_element(),
            );
        }
        let shown: Vec<SwarmPost> = self.shown_posts().into_iter().cloned().collect();
        if shown.is_empty() {
            let filtered = self.filter.is_active();
            out.push(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(10.))
                    .py_8()
                    .child(div().text_sm().text_color(p.fg3).child(if filtered {
                        "No posts match the current filters."
                    } else {
                        "No board posts yet."
                    }))
                    .when(filtered, |d| {
                        d.child(button("sd-sb-clear", "Clear filters", Tone::Plain, true, self.act(cx, |this, _, cx| {
                            this.clear_filters();
                            cx.notify();
                        })))
                    })
                    .into_any_element(),
            );
            return out;
        }
        let valid: HashSet<i64> = snap.posts.iter().map(|p| p.seq).collect();
        let now = Local::now();
        for post in shown {
            let seq = post.seq;
            let flashing = self.flash.is_some_and(|(s, _)| s == seq);
            let to: Vec<String> = if post.all { vec!["@all".into()] } else { post.mentions.iter().map(|m| format!("@{m}")).collect() };
            let mut head = div()
                .flex()
                .flex_wrap()
                .items_baseline()
                .gap_x_2()
                .mb(px(6.))
                .text_sm()
                .child(div().font_weight(FontWeight::SEMIBOLD).child(if post.agent.is_empty() { "unnamed".to_string() } else { post.agent.clone() }))
                .when(!post.channel.is_empty() && post.channel != "main", |d| d.child(pill(format!("#{}", post.channel), p.fg2, p.chat_tint)))
                .when(!to.is_empty(), |d| d.child(div().text_color(p.fg2).child(format!("→ {}", to.join(" ")))))
                .child(div().font_family(crate::theme::mono_font()).text_xs().text_color(p.fg3).child(format!("#{seq}")));
            if let Some(at) = local_time(post.timestamp.as_deref()) {
                head = head.child(
                    div()
                        .id(SharedString::from(format!("sd-sb-time-{seq}")))
                        .ml_auto()
                        .text_xs()
                        .text_color(p.fg3)
                        .tooltip(tip(at.format("%A, %B %-d, %Y at %-I:%M %p").to_string()))
                        .child(time_label(at, now)),
                );
            }
            let body = self.markdown(format!("sd-sb-post-{seq}"), link_citations(&post.text, &valid), cx);
            let mut card = div()
                .mb(px(10.))
                .px_4()
                .py_3()
                .rounded_xl()
                .bg(p.chat_raised)
                .border_1()
                .border_color(if flashing { p.blue } else { gpui_kit::transparent_black() })
                .child(head);
            if post_folds(&post.text) {
                let open = self.opened_posts.contains(&seq);
                card = card.child(
                    div()
                        .id(SharedString::from(format!("sd-sb-fold-{seq}")))
                        .flex()
                        .gap_2()
                        .cursor_pointer()
                        .text_sm()
                        .text_color(p.fg2)
                        .child(if open { "▾" } else { "▸" })
                        .child(div().min_w_0().child(thought_gist(&post.text)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !this.opened_posts.remove(&seq) {
                                this.opened_posts.insert(seq);
                            }
                            cx.notify();
                        })),
                );
                if open {
                    card = card.child(div().mt_2().child(body));
                }
            } else {
                card = card.child(body);
            }
            out.push(card.into_any_element());
        }
        out
    }

    fn task_row(
        &self,
        id: SharedString,
        row: &TaskRow,
        p: &DeckPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let state = row.state;
        let mut el = div()
            .id(id)
            .flex()
            .flex_col()
            .gap(px(2.))
            .px(px(10.))
            .py_2()
            .rounded_lg()
            .bg(p.chat_tint)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .child(Self::state_dot(state, p))
                    .child(div().min_w_0().font_weight(FontWeight::SEMIBOLD).child(row.name.clone()))
                    .child(div().ml_auto().text_xs().text_color(Self::state_color(state, p)).child(state)),
            )
            .when(!row.description.is_empty(), |d| d.child(div().pl_4().text_sm().text_color(p.fg2).child(row.description.clone())))
            .when(!row.activity.is_empty(), |d| d.child(div().pl_4().text_xs().text_color(p.fg3).truncate().child(row.activity.clone())));
        if let Some(m) = row.member.clone().filter(|m| !m.conversation.is_empty()) {
            el = el.cursor_pointer().hover(|s| s.bg(p.chat_tint_strong)).on_click(cx.listener(move |this, _, _, cx| {
                this.open_member(m.name.clone(), m.conversation.clone(), m.role.clone(), m.model.clone(), cx)
            }));
        }
        el.into_any_element()
    }

    fn overview_tab(&self, ended: bool, p: &DeckPalette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(snap) = &self.snap else { return Vec::new() };
        let ov = overview(snap, ended);
        let mut out = Vec::new();
        let card = || div().mb(px(14.)).px_4().py_3().rounded_xl().bg(p.chat_raised);
        if let Some(goal) = &ov.goal {
            let mut c = card().child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_baseline()
                    .gap_2()
                    .child(div().flex_1().font_weight(FontWeight::SEMIBOLD).child(if goal.title.is_empty() { "Swarm goal".to_string() } else { goal.title.clone() }))
                    .when(ov.tasks_total > 0, |d| {
                        d.child(div().text_sm().text_color(p.fg2).child(format!("{} of {} tasks done", ov.tasks_done, ov.tasks_total)))
                    }),
            );
            if !goal.line.is_empty() {
                c = c.child(div().mt_1().text_sm().text_color(p.fg2).child(goal.line.clone()));
            }
            if ov.tasks_total > 0 {
                let fraction = ov.tasks_done as f32 / ov.tasks_total as f32;
                c = c.child(
                    div().mt(px(10.)).h(px(6.)).w_full().rounded_full().bg(p.chat_tint).child(
                        div()
                            .h_full()
                            .w(relative(fraction))
                            .rounded_full()
                            .bg(if ov.tasks_done == ov.tasks_total { p.green } else { p.blue }),
                    ),
                );
            }
            out.push(c.into_any_element());
        }
        if !ov.failed.is_empty() {
            let mut alerts = div().flex().flex_col().gap_2().mb(px(14.));
            for (i, m) in ov.failed.iter().enumerate() {
                let mut row = div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .px(px(14.))
                    .py(px(10.))
                    .rounded_lg()
                    .bg(p.chat_raised)
                    .border_1()
                    .border_color(p.red)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_wrap()
                            .items_baseline()
                            .gap_x_2()
                            .child(div().font_weight(FontWeight::SEMIBOLD).child(m.name.clone()))
                            .child(div().text_xs().font_weight(FontWeight::SEMIBOLD).text_color(p.red).child(if m.fail_kind == "quota" { "quota" } else { "error" }))
                            .when(!m.fail_text.is_empty(), |d| d.child(div().w_full().text_sm().text_color(p.fg2).child(m.fail_text.clone()))),
                    );
                if !m.conversation.is_empty() {
                    let m = m.clone();
                    row = row.child(button(SharedString::from(format!("sd-sb-alert-inspect-{i}")), "Inspect", Tone::Plain, true, self.act(cx, move |this, _, cx| {
                        this.open_member(m.name.clone(), m.conversation.clone(), m.role.clone(), m.model.clone(), cx)
                    })));
                }
                alerts = alerts.child(row);
            }
            out.push(alerts.into_any_element());
        }
        for (ti, th) in ov.threads.iter().enumerate() {
            let mut list = div().flex().flex_col().gap(px(6.)).mt(px(10.));
            for (ri, r) in th.rows.iter().enumerate() {
                list = list.child(self.task_row(SharedString::from(format!("sd-sb-task-{ti}-{ri}")), r, p, cx));
            }
            let title = [&th.title, &th.id].into_iter().find(|s| !s.is_empty()).cloned().unwrap_or_else(|| "Workstream".into());
            out.push(
                card()
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap_2()
                            .child(div().flex_1().font_weight(FontWeight::SEMIBOLD).child(title))
                            .when(!th.rows.is_empty(), |d| d.child(div().text_sm().text_color(p.fg2).child(format!("{}/{} done", th.done, th.rows.len())))),
                    )
                    .when(!th.goal.is_empty(), |d| d.child(div().mt_1().text_sm().text_color(p.fg2).child(th.goal.clone())))
                    .child(list)
                    .into_any_element(),
            );
        }
        if !ov.others.is_empty() {
            let mut list = div().flex().flex_col().gap(px(6.)).mt(px(10.));
            for (i, m) in ov.others.iter().enumerate() {
                let row = TaskRow {
                    name: m.name.clone(),
                    description: String::new(),
                    member: Some(m.clone()),
                    state: member_state(Some(m.into()), ended),
                    activity: if !ended && m.state == "working" { m.activity.clone() } else { String::new() },
                };
                list = list.child(self.task_row(SharedString::from(format!("sd-sb-other-{i}")), &row, p, cx));
            }
            out.push(card().child(div().font_weight(FontWeight::SEMIBOLD).child("Other members")).child(list).into_any_element());
        }
        out
    }

    fn members_tab(&self, ended: bool, p: &DeckPalette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(snap) = &self.snap else { return Vec::new() };
        let mut out = Vec::new();
        let killed = snap.members.iter().filter(|m| is_killed(m)).count();
        if killed > 0 {
            out.push(
                div()
                    .mb_3()
                    .child(
                        Button::new("sd-sb-show-killed")
                            .label(format!("{} stopped ({killed})", if self.show_killed { "Hide" } else { "Show" }))
                            .small()
                            .outline()
                            .selected(self.show_killed)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_killed = !this.show_killed;
                                cx.notify();
                            })),
                    )
                    .into_any_element(),
            );
        }
        let shown = sort_members(&snap.members, self.show_killed);
        if shown.is_empty() {
            out.push(div().text_sm().text_color(p.fg3).child("No active members.").into_any_element());
            return out;
        }
        for (i, m) in shown.into_iter().enumerate() {
            let st = member_state(Some(m.into()), ended);
            let mut top = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .min_w_0()
                .child(Self::state_dot(st, p))
                .child(div().font_weight(FontWeight::SEMIBOLD).child(m.name.clone()))
                .when(!m.role.is_empty() && m.role != "worker", |d| d.child(pill(m.role.clone(), p.fg2, p.chat_tint)))
                .when(!m.workspace_mode.is_empty() && m.workspace_mode != "inherit", |d| d.child(pill(m.workspace_mode.clone(), p.fg2, p.chat_tint)))
                .when(!m.model.is_empty(), |d| d.child(div().text_xs().text_color(p.fg3).child(short_model(&m.model))));
            if !m.conversation.is_empty() {
                let m2 = m.clone();
                top = top.child(div().ml_auto().child(button(SharedString::from(format!("sd-sb-inspect-{i}")), "Inspect", Tone::Plain, true, self.act(cx, move |this, _, cx| {
                    this.open_member(m2.name.clone(), m2.conversation.clone(), m2.role.clone(), m2.model.clone(), cx)
                }))));
            }
            let mut parts = vec![
                match st {
                    "quota" => "quota error".to_string(),
                    "failed" => "last step failed".to_string(),
                    s => s.to_string(),
                },
                if m.steps == 1 { "1 step".into() } else { format!("{} steps", m.steps) },
                if m.posts == 1 { "1 post".into() } else { format!("{} posts", m.posts) },
            ];
            if !ended && !m.killed && m.unread > 0 {
                parts.push(format!("{} unread", m.unread));
            }
            let meta_color = match st {
                "working" => p.fg,
                "failed" | "quota" => p.red,
                _ => p.fg2,
            };
            let mut card = div()
                .mb(px(10.))
                .flex()
                .flex_col()
                .gap_1()
                .px_4()
                .py_3()
                .rounded_xl()
                .bg(p.chat_raised)
                .child(top)
                .child(div().pl_4().text_sm().text_color(meta_color).child(parts.join(" · ")));
            if !ended && !m.killed && m.state == "working" && !m.activity.is_empty() {
                card = card.child(
                    div()
                        .id(SharedString::from(format!("sd-sb-activity-{i}")))
                        .pl_4()
                        .text_sm()
                        .text_color(p.fg2)
                        .truncate()
                        .tooltip(tip(m.activity.clone()))
                        .child(m.activity.clone()),
                );
            }
            if !ended && !m.killed && m.failed && !m.fail_text.is_empty() {
                card = card.child(div().pl_4().text_xs().text_color(p.red).child(m.fail_text.clone()));
            }
            out.push(card.into_any_element());
        }
        out
    }

    fn fold_head(&self, key: String, open: bool, parts: Vec<AnyElement>, p: &DeckPalette, cx: &mut Context<Self>) -> AnyElement {
        let k = key.clone();
        div()
            .id(SharedString::from(format!("sd-sb-d-{key}")))
            .flex()
            .items_center()
            .gap_2()
            .min_w_0()
            .cursor_pointer()
            .text_sm()
            .text_color(p.fg2)
            .child(if open { "▾" } else { "▸" })
            .children(parts)
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_detail(k.clone(), cx)))
            .into_any_element()
    }

    fn member_view(&self, ended: bool, p: &DeckPalette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(open) = self.member.clone() else { return Vec::new() };
        let loaded = match &self.member_snap {
            MemberSnap::Loaded(t) => Some(t.as_ref().clone()),
            _ => None,
        };
        let info = loaded.as_ref().and_then(|t| t.member.clone());
        let (name, role, model) = match &info {
            Some(m) => (m.name.clone(), m.role.clone(), m.model.clone()),
            None => (open.name.clone(), open.role.clone(), open.model.clone()),
        };
        let st = info.as_ref().map(|m| member_state(Some(m.into()), ended));
        let mut sub = vec!["read-only".to_string()];
        if !model.is_empty() {
            sub.push(short_model(&model));
        }
        if let Some(t) = &loaded {
            sub.push(if t.shown_steps < t.total_steps {
                format!("latest {} of {} steps", t.shown_steps, t.total_steps)
            } else {
                format!("{} steps", t.total_steps)
            });
        }
        let mut out = vec![
            div()
                .flex()
                .items_center()
                .gap_3()
                .pb(px(10.))
                .mb_3()
                .border_b_1()
                .border_color(p.border)
                .child(
                    div()
                        .id("sd-sb-back-wrap")
                        .tooltip(tip("Back to board (Esc)"))
                        .child(button("sd-sb-back", "← Back", Tone::Plain, true, self.act(cx, |this, _, cx| this.close_member(cx)))),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap_2()
                                .child(div().font_weight(FontWeight::SEMIBOLD).child(name))
                                .when(!role.is_empty() && role != "worker", |d| d.child(pill(role.clone(), p.fg2, p.chat_tint)))
                                .when_some(st, |d, st| d.child(div().text_xs().text_color(Self::state_color(st, p)).child(st))),
                        )
                        .child(div().text_xs().text_color(p.fg3).child(sub.join(" · "))),
                )
                .into_any_element(),
        ];
        let note = |text: &str| div().text_sm().text_color(p.fg3).child(text.to_string()).into_any_element();
        let Some(t) = loaded else {
            out.push(note(if self.member_snap == MemberSnap::Missing { "Member transcript not found." } else { "Loading transcript…" }));
            return out;
        };
        if t.items.is_empty() {
            out.push(note("No transcript steps yet."));
            return out;
        }
        let conv = open.conversation.clone();
        for (idx, item) in t.items.iter().enumerate() {
            let key_base = |index: i32| if index >= 0 { index.to_string() } else { idx.to_string() };
            match item {
                SwarmMemberItem::User { index, text, .. } | SwarmMemberItem::System { index, text, .. } => {
                    let label = if matches!(item, SwarmMemberItem::User { .. }) { "Prompt" } else { "System" };
                    let tag = div().flex_none().text_xs().font_weight(FontWeight::SEMIBOLD).text_color(p.fg2).child(label);
                    let body = div().mt_1().text_sm().text_color(p.fg2).whitespace_normal().child(text.clone());
                    let mut boxed = div().mb(px(10.)).px_4().py_3().rounded_xl().bg(p.chat_raised);
                    if post_folds(text) {
                        let key = format!("in:{}", key_base(*index));
                        let open = self.opened_details.contains(&key);
                        boxed = boxed.child(self.fold_head(
                            key,
                            open,
                            vec![tag.into_any_element(), div().min_w_0().truncate().child(thought_gist(text)).into_any_element()],
                            p,
                            cx,
                        ));
                        if open {
                            boxed = boxed.child(body);
                        }
                    } else {
                        boxed = boxed.child(tag).child(body);
                    }
                    out.push(boxed.into_any_element());
                }
                SwarmMemberItem::Error { text, .. } => {
                    out.push(
                        div()
                            .mb(px(10.))
                            .text_sm()
                            .text_color(p.red)
                            .child(if text.is_empty() { "Error".to_string() } else { text.clone() })
                            .into_any_element(),
                    );
                }
                SwarmMemberItem::Planner { index, thinking, gist, content, calls, .. } => {
                    let base = key_base(*index);
                    if !thinking.is_empty() {
                        let key = format!("th:{base}");
                        let open = self.opened_details.contains(&key);
                        let gist = if gist.is_empty() { thought_gist(thinking) } else { gist.clone() };
                        let mut block = div().mb_2().child(self.fold_head(
                            key,
                            open,
                            vec![
                                div().font_weight(FontWeight::SEMIBOLD).child("Thinking").into_any_element(),
                                div().min_w_0().truncate().text_color(p.fg3).child(gist).into_any_element(),
                            ],
                            p,
                            cx,
                        ));
                        if open {
                            block = block.child(div().mt_1().pl_4().text_sm().text_color(p.fg2).child(thinking.clone()));
                        }
                        out.push(block.into_any_element());
                    }
                    for (ci, c) in calls.iter().enumerate() {
                        let key = format!("tc:{base}:{ci}");
                        let open = self.opened_details.contains(&key);
                        let failed = c.status.eq_ignore_ascii_case("error");
                        let mut parts = vec![
                            div().flex_none().font_family(crate::theme::mono_font()).text_color(if failed { p.red } else { p.fg }).child(if c.name.is_empty() { "tool".to_string() } else { c.name.clone() }).into_any_element(),
                            div().min_w_0().truncate().text_color(p.fg2).child(c.brief.clone()).into_any_element(),
                        ];
                        if !c.status.is_empty() && !c.status.eq_ignore_ascii_case("done") {
                            parts.push(div().flex_none().ml_auto().text_xs().text_color(if failed { p.red } else { p.fg3 }).child(c.status.to_lowercase()).into_any_element());
                        }
                        let mut block = div().mb_2().child(self.fold_head(key, open, parts, p, cx));
                        if open {
                            let pre = |text: &str, color: Hsla| {
                                div()
                                    .mt_1()
                                    .p_2()
                                    .rounded_md()
                                    .bg(p.chat_tint)
                                    .font_family(crate::theme::mono_font())
                                    .text_xs()
                                    .text_color(color)
                                    .child(text.to_string())
                            };
                            let mut body = div().pl_4();
                            if !c.args.is_empty() {
                                body = body.child(pre(&c.args, p.fg2));
                            }
                            if !c.output.is_empty() {
                                body = body.child(pre(&c.output, if failed { p.red } else { p.fg2 }));
                            }
                            if c.args.is_empty() && c.output.is_empty() {
                                body = body.child(div().mt_1().text_xs().text_color(p.fg3).child(if c.status.is_empty() { "No output recorded".to_string() } else { c.status.clone() }));
                            }
                            block = block.child(body);
                        }
                        out.push(block.into_any_element());
                    }
                    if !content.is_empty() {
                        out.push(div().mb(px(10.)).child(self.markdown(format!("sd-sb-step-{conv}-{base}"), content.clone(), cx)).into_any_element());
                    }
                }
                SwarmMemberItem::Unknown => {}
            }
        }
        out
    }
}

impl Render for SwarmBoardView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.pending_focus {
            self.pending_focus = false;
            cx.defer_in(window, |this, window, cx| this.focus.focus(window, cx));
        }
        if self.clear_search {
            self.clear_search = false;
            cx.defer_in(window, |this, window, cx| {
                this.search.update(cx, |s, cx| s.set_value("", window, cx));
            });
        }
        let p = DeckPalette::get(cx);
        let ended = self.ended(cx);
        let header = self.header(ended, &p, cx);
        let exists = self.snap.as_ref().is_some_and(|s| s.exists);
        let children: Vec<AnyElement> = if self.member.is_some() {
            self.member_view(ended, &p, cx)
        } else if !exists {
            let found = self.snap.is_some();
            vec![
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(10.))
                    .py_12()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(if found {
                        "No swarm in this conversation"
                    } else {
                        "Looking for this conversation’s swarm…"
                    }))
                    .when(found, |d| d.child(div().text_sm().text_color(p.fg3).child("Start one with /swarm <task>. Watching for a swarm…")))
                    .into_any_element(),
            ]
        } else {
            match self.tab {
                BoardTab::Overview => self.overview_tab(ended, &p, cx),
                BoardTab::Feed => self.feed(ended, &p, cx),
                BoardTab::Members => self.members_tab(ended, &p, cx),
            }
        };
        let sticks = self.member.is_some() || self.tab == BoardTab::Feed;
        if self.stick && !sticks {
            self.stick = false;
        }
        if self.stick && !children.is_empty() {
            self.stick = false;
            self.scroll.scroll_to_item(children.len() - 1);
        }
        let on_feed = self.member.is_none() && exists && self.tab == BoardTab::Feed;
        let below = f32::from(self.scroll.max_offset().y) + f32::from(self.scroll.offset().y);
        let latest = on_feed && !self.follow && below > LATEST_FROM_PX;

        div()
            .id("sd-swarm-board")
            .size_full()
            .flex()
            .flex_col()
            .bg(p.chat_bg)
            .text_color(p.chat_fg)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                if is_escape(ev) {
                    if this.member.is_some() {
                        this.close_member(cx);
                    } else {
                        this.close(cx);
                    }
                    cx.stop_propagation();
                }
            }))
            .child(header)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .id("sd-sb-body")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll)
                            .px_4()
                            .pt(px(14.))
                            .pb_6()
                            .on_scroll(cx.listener(|this, ev: &ScrollEvent, _, cx| {
                                if ev.delta.pixel_delta(px(20.)).y > px(0.) && this.follow && this.tab == BoardTab::Feed {
                                    this.follow = false;
                                    cx.notify();
                                }
                            }))
                            .children(children),
                    )
                    .when(latest, |d| {
                        d.child(
                            div().absolute().bottom(px(18.)).left_0().right_0().flex().justify_center().child(
                                Button::new("sd-sb-latest").label("Latest").small().on_click(cx.listener(|this, _, _, cx| {
                                    this.follow = true;
                                    this.stick = true;
                                    cx.notify();
                                })),
                            ),
                        )
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use sd_protocol::{SwarmPlan, SwarmThread};

    fn post(seq: i64, agent: &str, channel: &str, text: &str, mentions: &[&str], all: bool) -> SwarmPost {
        SwarmPost {
            seq,
            agent: agent.into(),
            channel: channel.into(),
            text: text.into(),
            mentions: mentions.iter().map(|m| m.to_string()).collect(),
            all,
            ..SwarmPost::default()
        }
    }

    fn posts() -> Vec<SwarmPost> {
        vec![
            post(1, "coordinator", "main", "Kick off the schemas", &["worker-1"], false),
            post(2, "worker-1", "main", "[done] schemas", &["coordinator"], false),
            post(3, "coordinator", "review", "@all review please", &[], true),
            post(12, "Worker-2", "", "Tests green", &[], false),
        ]
    }

    fn seqs(list: Vec<&SwarmPost>) -> Vec<i64> {
        list.into_iter().map(|p| p.seq).collect()
    }

    #[test]
    fn posts_filter_by_text_and_seq() {
        let all = posts();
        let q = |query: &str| seqs(filter_posts(&all, &BoardFilter { query: query.into(), ..BoardFilter::default() }));
        assert_eq!(q(""), vec![1, 2, 3, 12]);
        assert_eq!(q("SCHEMAS"), vec![1, 2]);
        assert_eq!(q("#12"), vec![12]);
        assert_eq!(q("12"), vec![12], "a bare number finds the post by seq");
        assert_eq!(q("#2"), vec![2]);
        assert_eq!(q("worker-2"), vec![12], "the poster's name is searched too");
        assert_eq!(q("review"), vec![3]);
        assert_eq!(q("nothing like it"), Vec::<i64>::new());
    }

    #[test]
    fn posts_filter_by_poster_recipient_and_channel() {
        let all = posts();
        let f = |agent: &str, mention: &str, channel: &str| {
            seqs(filter_posts(&all, &BoardFilter { agent: agent.into(), mention: mention.into(), channel: channel.into(), query: String::new() }))
        };
        assert_eq!(f("coordinator", "", ""), vec![1, 3]);
        assert_eq!(f("worker-2", "", ""), vec![12], "names match in any case");
        assert_eq!(f("", "coordinator", ""), vec![2, 3], "@all reaches everyone");
        assert_eq!(f("", "worker-1", ""), vec![1, 3]);
        assert_eq!(f("", "", "review"), vec![3]);
        assert_eq!(f("", "", "main"), vec![1, 2, 12], "a post with no channel is in main");
        assert_eq!(f("coordinator", "worker-1", "main"), vec![1]);
        assert!(BoardFilter { mention: "x".into(), ..BoardFilter::default() }.is_active());
        assert!(!BoardFilter { query: "  ".into(), ..BoardFilter::default() }.is_active());
    }

    #[test]
    fn citations_link_only_posts_on_the_board_and_never_inside_code_or_links() {
        let valid: HashSet<i64> = [12, 57].into_iter().collect();
        assert_eq!(link_citations("see #12 and #13", &valid), "see [#12](sd-seq:12) and #13");
        assert_eq!(link_citations("#57 first", &valid), "[#57](sd-seq:57) first");
        assert_eq!(link_citations("(#12), {#57}", &valid), "([#12](sd-seq:12)), {[#57](sd-seq:57)}");
        assert_eq!(link_citations("pr#12 #12a #120", &valid), "pr#12 #12a #120");
        assert_eq!(link_citations("run `cargo #12` now", &valid), "run `cargo #12` now");
        assert_eq!(link_citations("```\n#12\n```\n#12", &valid), "```\n#12\n```\n[#12](sd-seq:12)");
        assert_eq!(link_citations("[issue #12](https://x/12) #57", &valid), "[issue #12](https://x/12) [#57](sd-seq:57)");
        assert_eq!(link_citations("<https://x/#12> #12", &valid), "<https://x/#12> [#12](sd-seq:12)");
        assert_eq!(link_citations("[#12] alone", &valid), "[[#12](sd-seq:12)] alone");
        assert_eq!(link_citations("#12", &HashSet::new()), "#12");
        assert_eq!(cited_seq("sd-seq:57"), Some(57));
        assert_eq!(cited_seq("https://x"), None);
    }

    #[test]
    fn a_cited_post_is_found_after_the_toolbar_and_note() {
        let all = posts();
        let shown: Vec<&SwarmPost> = all.iter().collect();
        assert_eq!(post_child_index(&shown, 1, false), Some(1));
        assert_eq!(post_child_index(&shown, 12, true), Some(5));
        assert_eq!(post_child_index(&shown, 99, false), None);
    }

    fn member(name: &str, role: &str, state: &str) -> SwarmMember {
        SwarmMember { name: name.into(), role: role.into(), state: state.into(), conversation: format!("c-{name}"), ..SwarmMember::default() }
    }

    #[test]
    fn member_states_and_order_follow_chat_js() {
        let mut quota = member("q", "worker", "working");
        quota.failed = true;
        quota.fail_kind = "quota".into();
        let mut done = member("d", "worker", "waiting");
        done.done = true;
        let mut killed = member("k", "worker", "working");
        killed.killed = true;
        assert_eq!(member_state(None, false), "queued");
        assert_eq!(member_state(Some((&quota).into()), false), "quota");
        assert_eq!(member_state(Some((&done).into()), false), "done");
        assert_eq!(member_state(Some((&killed).into()), false), "stopped");
        assert_eq!(member_state(Some((&member("w", "worker", "waiting")).into()), false), "waiting");
        assert_eq!(member_state(Some((&member("w", "worker", "working")).into()), true), "stopped", "an ended session stops everyone");

        let list = vec![member("zed", "worker", "waiting"), killed.clone(), member("Alpha", "worker", "working"), member("boss", "coordinator", "waiting")];
        let names = |v: Vec<&SwarmMember>| v.into_iter().map(|m| m.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(sort_members(&list, false)), vec!["Alpha", "boss", "zed"]);
        assert_eq!(names(sort_members(&list, true)), vec!["Alpha", "boss", "zed", "k"]);
    }

    #[test]
    fn the_overview_tracks_tasks_threads_and_failures() {
        let mut a = member("schemas", "worker", "working");
        a.activity = "Run cargo test".into();
        let mut b = member("tests", "worker", "waiting");
        b.done = true;
        let mut c = member("extra", "worker", "working");
        c.failed = true;
        c.fail_text = "exit code 101".into();
        let snap = SwarmBoardSnapshot {
            exists: true,
            plan: Some(SwarmPlan {
                goal: Some(SwarmGoal { title: "Ship".into(), line: "Typed".into() }),
                tasks: [("schemas".to_string(), "Write types".to_string()), ("tests".to_string(), "Golden".to_string()), ("docs".to_string(), String::new())].into_iter().collect(),
                threads: vec![SwarmThread { id: "t1".into(), title: "Protocol".into(), goal: String::new(), tasks: vec!["schemas".into(), "tests".into(), "docs".into()] }],
            }),
            members: vec![member("boss", "coordinator", "waiting"), a, b, c],
            ..SwarmBoardSnapshot::default()
        };
        assert!(has_plan(&snap));
        let ov = overview(&snap, false);
        assert_eq!((ov.tasks_done, ov.tasks_total), (1, 3));
        let rows: Vec<(&str, &str, &str)> = ov.threads[0].rows.iter().map(|r| (r.name.as_str(), r.state, r.activity.as_str())).collect();
        assert_eq!(rows, vec![("schemas", "working", "Run cargo test"), ("tests", "done", ""), ("docs", "queued", "")]);
        assert_eq!(ov.threads[0].done, 1);
        assert_eq!(ov.threads[0].rows[0].description, "Write types");
        assert_eq!(ov.failed.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), vec!["extra"]);
        assert_eq!(ov.others.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), vec!["extra"], "the coordinator is never an other member");
        assert!(overview(&snap, true).failed.is_empty(), "an ended session has no live failures");

        assert_eq!(header_meta(&snap, false), "2 working · 1 waiting · 1 failed · 0 posts", "a failing member still counts as working, as in chat.js");
        let mut posted = snap.clone();
        posted.total_posts = 1;
        assert!(header_meta(&posted, true).ends_with("1 post"));
        assert!(!has_plan(&SwarmBoardSnapshot { plan: Some(SwarmPlan::default()), ..SwarmBoardSnapshot::default() }));
    }

    #[test]
    fn post_times_read_by_the_day() {
        let now = Local.with_ymd_and_hms(2026, 12, 18, 15, 0, 0).unwrap();
        assert_eq!(time_label(Local.with_ymd_and_hms(2026, 12, 18, 9, 4, 0).unwrap(), now), "Today 9:04 AM");
        assert_eq!(time_label(Local.with_ymd_and_hms(2026, 12, 17, 21, 30, 0).unwrap(), now), "Yesterday 9:30 PM");
        assert_eq!(time_label(Local.with_ymd_and_hms(2026, 12, 15, 8, 0, 0).unwrap(), now), "Tuesday 8:00 AM");
        assert_eq!(time_label(Local.with_ymd_and_hms(2026, 11, 2, 8, 0, 0).unwrap(), now), "Nov 2");
        assert_eq!(time_label(Local.with_ymd_and_hms(2025, 11, 2, 8, 0, 0).unwrap(), now), "Nov 2, 2025");
    }
}
