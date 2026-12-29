use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::component::menu::{ContextMenuExt, PopupMenu, PopupMenuItem};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Bounds, Context, DragMoveEvent, Entity, FontWeight, Hsla, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, ScrollHandle, SharedString, Stateful, Subscription, Window,
    canvas, div, px, relative,
};
use sd_deck::{DividerDrag, DropColumn, DropSide, drop_target, tab_strip_widths};
use sd_protocol::{ClaudeProfileDto, DesktopStartRequest};

use super::pr_pane::PrPaneView;
use crate::state::{AppActionSink, AppCommand, AppState, TabItem};
use crate::theme::{DeckPalette, with_alpha};

/// Draws the body of a chat or terminal tab. Installed by whoever owns the live pane views.
pub type PaneRenderer = Arc<dyn Fn(&TabItem, &mut Window, &mut App) -> AnyElement + Send + Sync>;

pub const EDGE_WIDTH: f32 = 28.0;
pub const DIVIDER_WIDTH: f32 = 7.0;
pub const STRIP_HEIGHT: f32 = 36.0;
pub const FLY_HEAD_HEIGHT: f32 = STRIP_HEIGHT;
pub const FAB_SIZE: f32 = 48.0;
pub const FAB_INSET: f32 = 24.0;
pub const FLYOUT_MIN_SHARE: f64 = 0.25;
pub const FLYOUT_MAX_SHARE: f64 = 0.8;
pub const FLYOUT_DEFAULT_SHARE: f64 = 0.4;
pub const EMPTY_HINT: &str = "Open a session from the list or click + to start a new one";
pub const DEFAULT_LAUNCH_PROVIDER: &str = "Agy";
const EDGE_LABEL_CHARS: usize = 15;
pub const RESTART_NOT_READY: &str = "The session has not reported an id to resume yet";
pub const UNAVAILABLE_TIP: &str = "sd-unavailable-tip";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkTone {
    Claude,
    Codex,
    Accent,
    Muted,
}

pub fn provider_mark(provider: &str) -> (&'static str, MarkTone) {
    match provider {
        "Codex" => ("◆", MarkTone::Codex),
        "Agy" => ("◈", MarkTone::Accent),
        "OpenCode" => ("◇", MarkTone::Muted),
        "Aeh" => ("✦", MarkTone::Accent),
        "Shell" => (">", MarkTone::Muted),
        _ => ("✳", MarkTone::Claude),
    }
}

#[derive(Debug, PartialEq)]
pub struct TabLook {
    pub fill: Option<Hsla>,
    pub border: Hsla,
    pub title: Hsla,
}

/// `DeckPane.xaml`: the tab a column shows is raised, and the one the deck is on keeps that fill with a blue edge.
/// Every live title is in the full ink, as WPF draws them.
pub fn tab_look(active: bool, foreground: bool, exited: bool, p: &DeckPalette) -> TabLook {
    let (fill, border) = if foreground {
        (Some(p.surface2), p.blue)
    } else if active {
        (Some(p.surface2), p.border)
    } else {
        (None, gpui_kit::transparent_black())
    };
    TabLook { fill, border, title: if exited { p.fg3 } else { p.fg } }
}

/// What a tab's tooltip says, as `DeckTab.Tooltip`.
pub fn tab_tooltip(tab: &TabItem, info: &TabInfo) -> String {
    let title = if tab.title.is_empty() { "Session" } else { tab.title.as_str() };
    let session_id = if info.session_id.is_empty() { tab.session_id.as_str() } else { info.session_id.as_str() };
    let chat = if tab.is_chat() { " chat" } else { "" };
    let profile = if info.profile.is_empty() { String::new() } else { format!(" as {}", info.profile) };
    let tail = if tab.hibernated {
        "hibernated (0 MB — send a message or click Wake)".to_string()
    } else {
        format!("host pid {} · child pid {}", info.host_pid, info.child_pid)
    };
    format!("{title}\n{}\n{}{chat}{profile} · session {session_id}\n{tail}", info.cwd, tab.provider)
}

pub fn mark_color(tone: MarkTone, exited: bool, p: &DeckPalette) -> Hsla {
    if exited {
        return p.fg3;
    }
    match tone {
        MarkTone::Claude => p.claude_mark,
        MarkTone::Codex => p.codex_mark,
        MarkTone::Accent => p.accent,
        MarkTone::Muted => p.fg2,
    }
}

/// A new session in the first offered folder (the daemon lists home first), or wherever the daemon
/// starts one when it is told none.
pub fn launch_request(provider: &str, chat: bool, profile: &str, folders: &[String]) -> DesktopStartRequest {
    DesktopStartRequest {
        provider: provider.to_string(),
        chat,
        profile: profile.to_string(),
        cwd: folders.first().cloned().unwrap_or_default(),
        ..DesktopStartRequest::default()
    }
}

pub fn default_launch_request(folders: &[String]) -> DesktopStartRequest {
    launch_request(DEFAULT_LAUNCH_PROVIDER, true, "", folders)
}

/// A session started from a column's `+` lands in that column: the model adds to the focused column,
/// so the column's own active tab is brought forward first.
pub fn launch_commands(column_active: Option<&str>, request: DesktopStartRequest) -> Vec<AppCommand> {
    let mut commands: Vec<AppCommand> =
        column_active.map(|id| AppCommand::ActivateTab(id.to_string())).into_iter().collect();
    commands.push(AppCommand::StartSession(request));
    commands
}

pub fn pointer_share(x: f32, left: f32, width: f32) -> f64 {
    f64::from((x - left) / width.max(1.0))
}

pub fn dragged_fractions(fractions: &[f64], drag: &DividerDrag, pointer: f64) -> Vec<f64> {
    let mut out = fractions.to_vec();
    let left = drag.left();
    if left + 1 < out.len() {
        let (a, b) = drag.fractions_at(pointer);
        out[left] = a;
        out[left + 1] = b;
    }
    out
}

/// The fractions to draw: the held divider's preview, else a released preview until the app state
/// has taken it (a released drag would otherwise snap back for a frame). The flag says whether the
/// released preview is still pending.
pub fn shown_fractions(snapshot: &[f64], held: Option<&[f64]>, released: Option<(&[f64], &[f64])>) -> (Vec<f64>, bool) {
    if let Some(held) = held {
        return (held.to_vec(), released.is_some());
    }
    match released {
        Some((before, after)) if before == snapshot && after.len() == snapshot.len() => (after.to_vec(), true),
        _ => (snapshot.to_vec(), false),
    }
}

/// The index `MoveTab` takes for a tab dropped on the tab at `to`, as `DeckPane.Tab_Drop`: the right
/// half of the target lands after it, allowing for the dragged tab leaving its own column.
pub fn tab_drop_index(from_in_column: Option<usize>, to: usize, after: bool) -> usize {
    match from_in_column {
        Some(from) if after && to < from => to + 1,
        Some(from) if !after && to > from => to - 1,
        Some(_) => to,
        None if after => to + 1,
        None => to,
    }
}

pub fn divider_positions(fractions: &[f64]) -> Vec<f64> {
    let shares = tab_strip_widths(fractions, 1.0);
    let mut at = 0.0;
    let mut out = Vec::new();
    for share in shares.iter().take(shares.len().saturating_sub(1)) {
        at += share;
        out.push(at);
    }
    out
}

pub fn flyout_share(fraction: f64, pinned_total: f64) -> f64 {
    let total = pinned_total + fraction;
    let share = if total > 0.0 { fraction / total } else { FLYOUT_DEFAULT_SHARE };
    if share.is_nan() { FLYOUT_DEFAULT_SHARE } else { share.clamp(FLYOUT_MIN_SHARE, FLYOUT_MAX_SHARE) }
}

pub fn edge_label(is_pr_pane: bool, active_title: Option<&str>, tab_count: usize) -> String {
    if is_pr_pane {
        return "Pull requests".to_string();
    }
    let title = active_title.filter(|t| !t.is_empty()).unwrap_or("Sessions");
    if tab_count > 1 { format!("{title} ({tab_count})") } else { title.to_string() }
}

fn clipped_chars(label: &str, most: usize) -> Vec<String> {
    let chars: Vec<char> = label.chars().collect();
    if chars.len() <= most {
        return chars.iter().map(|c| c.to_string()).collect();
    }
    let mut out: Vec<String> = chars[..most - 1].iter().map(|c| c.to_string()).collect();
    out.push("…".to_string());
    out
}

/// Every tab's full title, one a line, so a label cut short on the edge is still readable.
pub fn edge_tooltip(is_pr_pane: bool, tabs: &[TabItem]) -> String {
    if is_pr_pane {
        return "Pull requests".to_string();
    }
    let titles: Vec<&str> = tabs.iter().map(|t| if t.title.is_empty() { "Session" } else { t.title.as_str() }).collect();
    if titles.is_empty() { "Sessions".to_string() } else { titles.join("\n") }
}

/// The column's hairline, after `deck.html`: dim at rest, brighter while hovered or while any divider is held,
/// and the accent on the one being dragged.
pub const DIVIDER_REST_OPACITY: f32 = 0.45;
pub const DIVIDER_HOVER_OPACITY: f32 = 0.9;

pub fn divider_line(held: bool, any_held: bool, p: &DeckPalette) -> (Hsla, f32) {
    if held {
        (p.accent, 1.0)
    } else if any_held {
        (p.fg3, DIVIDER_HOVER_OPACITY)
    } else {
        (p.fg3, DIVIDER_REST_OPACITY)
    }
}

/// A PR column takes tabs only beside it, never into it, so a drop that lands in no edge goes to its right.
pub fn pr_strip_side(side: DropSide) -> DropSide {
    if side == DropSide::Left { DropSide::Left } else { DropSide::Right }
}

/// The bar a dragged tab would land beside: the hovered tab's left edge, or its right edge past its middle.
fn insertion_bar(after: bool, p: &DeckPalette) -> impl IntoElement {
    let bar = div().debug_selector(|| "sd-tab-insert".into()).absolute().top(px(2.)).bottom(px(2.)).w(px(2.)).rounded(px(1.)).bg(p.blue);
    if after { bar.right(px(-3.)) } else { bar.left(px(-3.)) }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DropHint {
    pub pinned: usize,
    pub side: DropSide,
    pub left: f32,
    pub right: f32,
    pub column_drag: bool,
}

pub fn drop_hint(pinned: usize, is_pr_pane: bool, offset: f32, width: f32) -> DropHint {
    let t = drop_target(&[DropColumn { fraction: 1.0, is_pr_pane }], f64::from(offset), f64::from(width));
    DropHint { pinned, side: t.side, left: t.left as f32, right: t.right as f32, column_drag: false }
}

/// A spacer or PR column only lands before or after another (`DeckModel::drop_spacer`), so its
/// preview splits at the middle.
pub fn column_drop_hint(pinned: usize, offset: f32, width: f32) -> DropHint {
    DropHint { column_drag: true, ..drop_hint(pinned, true, offset, width) }
}

/// Click-only edge flyout state: edge tabs highlight on hover and only open, switch, or toggle
/// closed on click. `edge` tracks whether the pointer is over the rail so `on_mouse_down_out` on
/// an open flyout does not race with clicking a rail tab.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FlyoutHover {
    edge: bool,
}

impl FlyoutHover {
    pub fn click_tab(&mut self, gi: usize, open: Option<usize>) -> Option<AppCommand> {
        if open == Some(gi) {
            Some(AppCommand::OpenFlyout(None))
        } else {
            Some(AppCommand::OpenFlyout(Some(gi)))
        }
    }

    pub fn set_edge(&mut self, hovered: bool) {
        self.edge = hovered;
    }

    pub fn press_outside(&mut self, open: Option<usize>) -> Option<AppCommand> {
        if self.edge { None } else { self.close(open) }
    }

    pub fn close(&mut self, open: Option<usize>) -> Option<AppCommand> {
        open.is_some().then_some(AppCommand::OpenFlyout(None))
    }

    pub fn drawn(&mut self, has_edge: bool) {
        if !has_edge {
            self.edge = false;
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum MenuEntry {
    Heading(&'static str),
    Separator,
    /// An item with no commands is shown disabled.
    Item { label: SharedString, commands: Vec<AppCommand> },
    /// Shown disabled, saying why when hovered.
    Unavailable { label: SharedString, why: SharedString },
}

fn item(label: impl Into<SharedString>, commands: Vec<AppCommand>) -> MenuEntry {
    MenuEntry::Item { label: label.into(), commands }
}

fn copy(text: &str) -> Vec<AppCommand> {
    if text.is_empty() { Vec::new() } else { vec![AppCommand::CopyText(text.to_string())] }
}

pub fn tab_menu(tab: &TabItem, group_idx: usize, info: &TabInfo) -> Vec<MenuEntry> {
    use AppCommand as C;
    let h = || tab.host_id.clone();
    let restart_label = "Restart session (resume on the installed CLI)";
    let (session_id, cwd) = (info.session_id.as_str(), info.cwd.as_str());
    let mut entries = vec![
        item("Close tab", vec![C::CloseTab(h())]),
        item("Close & end session", vec![C::EndSession(h())]),
        MenuEntry::Separator,
        item("Close other tabs", vec![C::CloseOtherTabs(h())]),
        item("Close all tabs", vec![C::CloseAllTabs]),
    ];
    if tab.hibernated {
        entries.push(item("Wake session", vec![C::WakeSession { host_id: h(), prompt: None }]));
    } else {
        let restart = if info.can_restart {
            item(restart_label, vec![C::RestartSession(h())])
        } else {
            MenuEntry::Unavailable { label: restart_label.into(), why: RESTART_NOT_READY.into() }
        };
        entries.push(restart);
        if tab.is_chat() && !tab.exited && info.can_hibernate {
            entries.push(item("Hibernate session", vec![C::HibernateSession(h())]));
        }
    }
    entries.extend([
        MenuEntry::Separator,
        item("Split right", vec![C::SplitTabRight(h())]),
        item("Unpin column", vec![C::UnpinGroup(group_idx)]),
        item("Add spacer column to the left", vec![C::AddSpacer { at: group_idx }]),
        item("Add spacer column to the right", vec![C::AddSpacer { at: group_idx + 1 }]),
        MenuEntry::Separator,
        item("Copy session id", copy(session_id)),
        item("Copy folder", copy(cwd)),
    ]);
    entries
}

pub struct LaunchMenu<'a> {
    pub heretic_available: bool,
    pub accounts: &'a [ClaudeProfileDto],
    pub folders: &'a [String],
    pub has_pr_pane: bool,
    /// The column the `+` belongs to (an index into the deck's groups); none on an empty deck.
    pub group_idx: Option<usize>,
    pub column_active: Option<&'a str>,
}

pub fn launcher_menu(m: &LaunchMenu<'_>) -> Vec<MenuEntry> {
    let start = |provider: &str, chat: bool, profile: &str| {
        launch_commands(m.column_active, launch_request(provider, chat, profile, m.folders))
    };
    let mut entries = vec![MenuEntry::Heading("Chat"), item("New Claude", start("Claude", true, ""))];
    if m.heretic_available {
        entries.push(item("New Claude Heretic", start("Heretic", true, "")));
    }
    entries.push(item("New Codex", start("Codex", true, "")));
    entries.push(item("New AGY", start("Agy", true, "")));
    entries.push(item("New OpenCode", start("OpenCode", true, "")));
    entries.push(item("New AEH", start("Aeh", true, "")));
    entries.push(MenuEntry::Separator);
    entries.push(MenuEntry::Heading("Terminal"));
    entries.push(item("New Claude", start("Claude", false, "")));
    if m.heretic_available {
        entries.push(item("New Claude Heretic", start("Heretic", false, "")));
    }
    entries.push(item("New Codex", start("Codex", false, "")));
    entries.push(item("New AGY", start("Agy", false, "")));
    entries.push(item("New shell", start("Shell", false, "")));
    for account in m.accounts.iter().filter(|a| !a.name.is_empty()) {
        let label = if account.label.is_empty() { &account.name } else { &account.label };
        entries.push(item(format!("New Claude ({label})"), start("Claude", false, &account.name)));
    }
    let layout = match m.group_idx {
        Some(gi) => {
            let mut layout = vec![
                item("Add spacer column to the left", vec![AppCommand::AddSpacer { at: gi }]),
                item("Add spacer column to the right", vec![AppCommand::AddSpacer { at: gi + 1 }]),
            ];
            if !m.has_pr_pane {
                layout.push(item("Add pull requests column to the right", vec![AppCommand::AddPrPane { at: gi + 1 }]));
            }
            layout.push(MenuEntry::Separator);
            layout.push(item("Unpin this column", vec![AppCommand::UnpinGroup(gi)]));
            layout
        }
        None if !m.has_pr_pane => vec![item("Add pull requests column", vec![AppCommand::AddPrPane { at: 0 }])],
        None => Vec::new(),
    };
    if !layout.is_empty() {
        entries.push(MenuEntry::Separator);
        entries.push(MenuEntry::Heading("Layout"));
        entries.extend(layout);
    }
    entries
}

pub fn move_column(pinned: usize, pinned_count: usize, delta: isize) -> Vec<AppCommand> {
    let to = pinned as isize + delta;
    if delta == 0 || to < 0 || to as usize >= pinned_count {
        return Vec::new();
    }
    let side = if delta < 0 { DropSide::Left } else { DropSide::Right };
    vec![AppCommand::DropSpacer { group_idx: pinned, pinned_group: to as usize, side }]
}

pub fn spacer_menu(group_idx: usize, pinned: usize, pinned_count: usize, has_pr_pane: bool) -> Vec<MenuEntry> {
    let mut entries = vec![
        item("Move left", move_column(pinned, pinned_count, -1)),
        item("Move right", move_column(pinned, pinned_count, 1)),
        MenuEntry::Separator,
    ];
    if !has_pr_pane {
        entries.push(item("Add pull requests column", vec![AppCommand::AddPrPane { at: group_idx + 1 }]));
    }
    entries.push(item("Remove spacer", vec![AppCommand::RemoveSpacer(group_idx)]));
    entries
}

pub fn pr_menu(group_idx: usize, pinned: usize, pinned_count: usize) -> Vec<MenuEntry> {
    vec![
        item("Refresh now", vec![AppCommand::RefreshPrs]),
        MenuEntry::Separator,
        item("Move left", move_column(pinned, pinned_count, -1)),
        item("Move right", move_column(pinned, pinned_count, 1)),
        MenuEntry::Separator,
        item("Unpin column", vec![AppCommand::UnpinGroup(group_idx)]),
        item("Remove pull requests column", vec![AppCommand::RemovePrPane]),
    ]
}

fn build_menu(menu: PopupMenu, entries: &[MenuEntry], sink: &AppActionSink) -> PopupMenu {
    entries.iter().fold(menu, |menu, entry| match entry {
        MenuEntry::Heading(text) => menu.label(*text),
        MenuEntry::Separator => menu.separator(),
        MenuEntry::Item { label, commands } => {
            let sink = sink.clone();
            let commands = commands.clone();
            menu.item(
                PopupMenuItem::new(label.clone()).disabled(commands.is_empty()).on_click(move |_, _, _| send(&sink, &commands)),
            )
        }
        MenuEntry::Unavailable { label, why } => menu.item(unavailable_item(label.clone(), why.clone())),
    })
}

/// A disabled menu row with a tooltip: gpui's own item takes no tooltip, so the row is drawn here.
pub fn unavailable_item(label: SharedString, why: SharedString) -> PopupMenuItem {
    PopupMenuItem::element(move |_, cx| {
        let fg3 = DeckPalette::get(cx).fg3;
        let selector = format!("sd-unavailable-{label}");
        div()
            .id(SharedString::from(selector.clone()))
            .debug_selector(|| selector)
            .w_full()
            .text_color(fg3)
            .tooltip({
                let why = why.clone();
                move |window, cx| {
                    let why = why.clone();
                    Tooltip::element(move |_, _| div().debug_selector(|| UNAVAILABLE_TIP.into()).child(why.clone())).build(window, cx)
                }
            })
            .child(label.clone())
    })
    .disabled(true)
}

fn menu_of(
    entries: Vec<MenuEntry>,
    sink: AppActionSink,
) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
    let entries = Rc::new(entries);
    move |menu, _, _| build_menu(menu, &entries, &sink)
}

fn send(sink: &AppActionSink, commands: &[AppCommand]) {
    for command in commands {
        sink(command.clone());
    }
}

fn tip(text: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> gpui_kit::AnyView + 'static {
    let text: SharedString = text.into();
    move |window, cx| Tooltip::new(text.clone()).build(window, cx)
}

#[derive(Clone, Debug)]
pub struct DraggedTab {
    pub host_id: String,
    pub title: SharedString,
}

/// A spacer or PR column being dragged by its header; `pinned_idx` is its pinned position.
#[derive(Clone, Debug)]
pub struct DraggedColumn {
    pub pinned_idx: usize,
    pub label: SharedString,
}

fn drag_chip(label: SharedString, cx: &App) -> impl IntoElement {
    let p = DeckPalette::get(cx);
    div()
        .px_3()
        .py_1()
        .rounded(px(6.))
        .border_1()
        .border_color(p.blue)
        .bg(p.chat_raised)
        .text_color(p.fg)
        .text_sm()
        .shadow_lg()
        .child(label)
}

impl Render for DraggedTab {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        drag_chip(self.title.clone(), cx)
    }
}

impl Render for DraggedColumn {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        drag_chip(self.label.clone(), cx)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ColumnKind {
    Tabs,
    Spacer,
    Pr,
}

#[derive(Clone, Debug)]
struct ColumnView {
    gi: usize,
    pinned: usize,
    kind: ColumnKind,
    tabs: Vec<TabItem>,
    active: Option<String>,
    fraction: f64,
}

impl ColumnView {
    fn active_tab(&self) -> Option<&TabItem> {
        self.active.as_deref().and_then(|id| self.tabs.iter().find(|t| t.host_id == id))
    }
}

/// What a tab's tooltip and menu need from its session's row.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TabInfo {
    pub session_id: String,
    pub cwd: String,
    pub profile: String,
    pub host_pid: i32,
    pub child_pid: i32,
    pub can_restart: bool,
    pub can_hibernate: bool,
}

impl TabInfo {
    pub fn of(tab: &TabItem, row: Option<&sd_protocol::DesktopSessionEntry>) -> Self {
        match row {
            Some(s) => Self {
                session_id: s.session_id.clone(),
                cwd: s.cwd.clone(),
                profile: s.profile.clone(),
                host_pid: s.host_pid,
                child_pid: s.child_pid,
                can_restart: s.can_restart,
                can_hibernate: s.can_restart
                    && matches!(s.state.as_str(), "Completed" | "Idle")
                    && s.subagents == 0
                    && s.background_tasks == 0
                    && s.background_work == 0,
            },
            None => Self { session_id: tab.session_id.clone(), ..Self::default() },
        }
    }
}

struct DeckSnapshot {
    pinned: Vec<ColumnView>,
    unpinned: Vec<ColumnView>,
    focused: Option<usize>,
    focus_request: u64,
    flyout: Option<usize>,
    has_pr_pane: bool,
    pr_total: i32,
    heretic_available: bool,
    accounts: Vec<ClaudeProfileDto>,
    folders: Vec<String>,
    sessions: HashMap<String, TabInfo>,
}

impl DeckSnapshot {
    fn of(state: &AppState) -> Self {
        let column = |pinned: usize, gi: usize, g: &sd_deck::DeckGroup<TabItem>| ColumnView {
            gi,
            pinned,
            kind: if g.is_pr_pane() {
                ColumnKind::Pr
            } else if g.is_spacer() {
                ColumnKind::Spacer
            } else {
                ColumnKind::Tabs
            },
            tabs: g.tabs().to_vec(),
            active: g.active_id().map(str::to_string),
            fraction: g.fraction(),
        };
        let pinned: Vec<ColumnView> =
            state.deck.pinned().into_iter().enumerate().map(|(p, (gi, g))| column(p, gi, g)).collect();
        let unpinned: Vec<ColumnView> =
            state.deck.unpinned().into_iter().map(|(gi, g)| column(usize::MAX, gi, g)).collect();
        let sessions = pinned
            .iter()
            .chain(unpinned.iter())
            .flat_map(|c| c.tabs.iter())
            .map(|t| (t.host_id.clone(), TabInfo::of(t, state.session(&t.host_id))))
            .collect();
        Self {
            pinned,
            unpinned,
            focused: state.deck.focused_index(),
            focus_request: state.focus_request,
            flyout: state.active_flyout,
            has_pr_pane: state.deck.pr_pane().is_some(),
            pr_total: state.prs.total,
            heretic_available: state.profiles.heretic_available,
            accounts: state.profiles.accounts.clone(),
            folders: state.folders.clone(),
            sessions,
        }
    }

    fn info_of(&self, tab: &TabItem) -> TabInfo {
        self.sessions.get(&tab.host_id).cloned().unwrap_or_else(|| TabInfo::of(tab, None))
    }

    fn fab_target(&self) -> Option<&ColumnView> {
        self.focused
            .and_then(|gi| self.pinned.iter().find(|c| c.gi == gi && c.kind == ColumnKind::Tabs))
            .or_else(|| self.pinned.iter().find(|c| c.kind == ColumnKind::Tabs))
    }

    fn launch_menu<'a>(&'a self, group_idx: Option<usize>, column_active: Option<&'a str>) -> LaunchMenu<'a> {
        LaunchMenu {
            heretic_available: self.heretic_available,
            accounts: &self.accounts,
            folders: &self.folders,
            has_pr_pane: self.has_pr_pane,
            group_idx,
            column_active,
        }
    }
}

struct StripScroll {
    handle: ScrollHandle,
    active: Option<String>,
    focus_request: u64,
    pending: bool,
}

struct DividerState {
    drag: DividerDrag,
    base: Vec<f64>,
    fractions: Vec<f64>,
}

pub struct DeckView {
    state: Entity<AppState>,
    sink: AppActionSink,
    pr_pane: Entity<PrPaneView>,
    pane_renderer: PaneRenderer,
    divider: Option<DividerState>,
    released: Option<(Vec<f64>, Vec<f64>)>,
    drop: Option<DropHint>,
    tab_target: Option<(String, bool)>,
    flyout: FlyoutHover,
    strips: HashMap<usize, StripScroll>,
    _state_changed: Subscription,
}

impl DeckView {
    pub fn new(state: Entity<AppState>, sink: AppActionSink, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let _state_changed = cx.observe(&state, |_, _, cx| cx.notify());
        let pr_pane = cx.new(|cx| PrPaneView::new(state.clone(), sink.clone(), window, cx));
        Self {
            state,
            sink,
            pr_pane,
            pane_renderer: fallback_renderer(),
            divider: None,
            released: None,
            drop: None,
            tab_target: None,
            flyout: FlyoutHover::default(),
            strips: HashMap::new(),
            _state_changed,
        }
    }

    pub fn state(&self) -> &Entity<AppState> {
        &self.state
    }

    pub fn sink(&self) -> &AppActionSink {
        &self.sink
    }

    pub fn pr_pane(&self) -> &Entity<PrPaneView> {
        &self.pr_pane
    }

    pub fn set_pane_renderer(&mut self, renderer: PaneRenderer) {
        self.pane_renderer = renderer;
    }

    /// A strip not yet laid out has recorded neither its viewport nor its overflow, and gpui drops a scroll request made then.
    fn follow_active_tabs(&mut self, snap: &DeckSnapshot, window: &mut Window) {
        let columns: Vec<&ColumnView> = snap.pinned.iter().filter(|c| c.kind == ColumnKind::Tabs).collect();
        self.strips.retain(|gi, _| columns.iter().any(|c| c.gi == *gi));
        for col in columns {
            let strip = self.strips.entry(col.gi).or_insert_with(|| StripScroll {
                handle: ScrollHandle::new(),
                active: None,
                focus_request: snap.focus_request,
                pending: true,
            });
            let asked_again = snap.focused == Some(col.gi) && strip.focus_request != snap.focus_request;
            if strip.active != col.active || asked_again {
                strip.pending = true;
            }
            strip.active = col.active.clone();
            strip.focus_request = snap.focus_request;
            if !strip.pending {
                continue;
            }
            let Some(ix) = col.active.as_deref().and_then(|id| col.tabs.iter().position(|t| t.host_id == id)) else {
                strip.pending = false;
                continue;
            };
            if strip.handle.bounds().size.width > px(0.) {
                strip.handle.scroll_to_item(ix);
                strip.pending = false;
            } else {
                window.request_animation_frame();
            }
        }
    }

    fn begin_divider(&mut self, left: usize, cx: &mut Context<Self>) {
        let state = self.state.read(cx);
        let base = state.deck.pinned_fractions();
        if let Some(drag) = state.deck.begin_divider_drag(left) {
            self.released = None;
            self.divider = Some(DividerState { drag, fractions: base.clone(), base });
            cx.notify();
        }
    }

    fn drag_divider_to(&mut self, pointer: f64, cx: &mut Context<Self>) {
        if let Some(d) = &mut self.divider {
            let next = dragged_fractions(&d.base, &d.drag, pointer);
            if next != d.fractions {
                d.fractions = next;
                cx.notify();
            }
        }
    }

    fn end_divider(&mut self, cx: &mut Context<Self>) {
        if let Some(d) = self.divider.take() {
            if d.fractions != d.base {
                (self.sink)(AppCommand::ApplyFractions(d.fractions.clone()));
                self.released = Some((d.base, d.fractions));
            }
            cx.notify();
        }
    }

    fn track_drop(&mut self, pinned: usize, hint: impl Fn(f32, f32) -> DropHint, at: Point<Pixels>, bounds: Bounds<Pixels>, cx: &mut Context<Self>) {
        let next = if bounds.contains(&at) {
            Some(hint(f32::from(at.x - bounds.left()), f32::from(bounds.size.width)))
        } else if self.drop.is_some_and(|h| h.pinned == pinned) {
            None
        } else {
            return;
        };
        if next != self.drop {
            self.drop = next;
            cx.notify();
        }
    }

    fn take_side(&mut self, pinned: usize) -> DropSide {
        let side = self.drop.filter(|h| h.pinned == pinned).map_or(DropSide::Center, |h| h.side);
        self.drop = None;
        side
    }

    fn track_tab(&mut self, host_id: &str, at: Point<Pixels>, bounds: Bounds<Pixels>, cx: &mut Context<Self>) {
        let next = if bounds.contains(&at) {
            Some((host_id.to_string(), at.x > bounds.left() + bounds.size.width / 2.0))
        } else if self.tab_target.as_ref().is_some_and(|(h, _)| h == host_id) {
            None
        } else {
            return;
        };
        if next != self.tab_target {
            self.tab_target = next;
            cx.notify();
        }
    }

    fn open_flyout(&self, cx: &App) -> Option<usize> {
        self.state.read(cx).active_flyout
    }

    fn send_flyout(&mut self, command: Option<AppCommand>, cx: &mut Context<Self>) {
        if let Some(command) = command {
            (self.sink)(command);
        }
        cx.notify();
    }

    fn click_edge_tab(&mut self, gi: usize, cx: &mut Context<Self>) {
        let open = self.open_flyout(cx);
        let command = self.flyout.click_tab(gi, open);
        let opening = matches!(command, Some(AppCommand::OpenFlyout(Some(_))));
        self.send_flyout(command, cx);
        if opening
            && let Some(front) = self.state.read(cx).deck.group(gi).and_then(|g| g.active_id()).map(str::to_string)
        {
            (self.sink)(AppCommand::ActivateTab(front));
        }
    }

    fn set_edge_hover(&mut self, hovered: bool) {
        self.flyout.set_edge(hovered);
    }

    fn click_outside_flyout(&mut self, cx: &mut Context<Self>) {
        let open = self.open_flyout(cx);
        let command = self.flyout.press_outside(open);
        self.send_flyout(command, cx);
    }

    fn close_flyout(&mut self, cx: &mut Context<Self>) {
        let open = self.open_flyout(cx);
        let command = self.flyout.close(open);
        self.send_flyout(command, cx);
    }

    fn render_launcher(&self, id: SharedString, menu: Vec<MenuEntry>, default: Vec<AppCommand>, p: &DeckPalette) -> impl IntoElement {
        let sink = self.sink.clone();
        let selector = id.to_string();
        div()
            .id(id)
            .debug_selector(move || selector.clone())
            .flex_none()
            .w(px(32.))
            .h(px(26.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(4.))
            .text_color(p.fg2)
            .cursor_pointer()
            .hover(|s| s.bg(p.chat_tint).text_color(p.fg))
            .tooltip(tip("New AGY chat here — right-click for another agent or a terminal"))
            .on_click(move |_, _, _| send(&sink, &default))
            .child(Icon::new(IconName::Plus).size(px(18.)))
            .context_menu(menu_of(menu, self.sink.clone()))
    }

    fn render_new_fab(&self, snap: &DeckSnapshot, p: &DeckPalette) -> AnyElement {
        let target = snap.fab_target();
        let gi = target.map(|c| c.gi);
        let active = target.and_then(|c| c.active.as_deref());
        let menu = launcher_menu(&snap.launch_menu(gi, active));
        let default = launch_commands(active, default_launch_request(&snap.folders));
        let sink = self.sink.clone();
        div()
            .absolute()
            .right(px(FAB_INSET))
            .bottom(px(FAB_INSET))
            .child(
                div()
                    .id("sd-new-fab")
                    .debug_selector(|| "sd-new-fab".into())
                    .size(px(FAB_SIZE))
                    .rounded_full()
                    .border_1()
                    .border_color(with_alpha(p.fg, 0.14))
                    .bg(p.accent)
                    .text_color(p.chat_onaccent)
                    .shadow_lg()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(|s| s.bg(p.chat_accent))
                    .active(|s| s.opacity(0.88))
                    .occlude()
                    .tooltip(tip("New AGY chat — right-click for another agent or a terminal"))
                    .on_click(move |_, _, _| send(&sink, &default))
                    .child(Icon::new(IconName::Plus).size(px(22.)))
                    .context_menu(menu_of(menu, self.sink.clone())),
            )
            .into_any_element()
    }

    fn render_tab(&self, col: &ColumnView, index: usize, tab: &TabItem, snap: &DeckSnapshot, p: &DeckPalette, cx: &mut Context<Self>) -> AnyElement {
        let gi = col.gi;
        let is_active = col.active.as_deref() == Some(tab.host_id.as_str());
        let foreground = is_active && snap.focused == Some(gi);
        let (glyph, tone) = provider_mark(&tab.provider);
        let group: SharedString = format!("sd-tab-group-{}", tab.host_id).into();
        let info = snap.info_of(tab);
        let title: SharedString = if tab.title.is_empty() { "Session".into() } else { tab.title.clone().into() };
        let tooltip = tab_tooltip(tab, &info);
        let TabLook { fill, border, title: title_color } = tab_look(is_active, foreground, tab.exited, p);
        let (activate, middle, close, moved) = (self.sink.clone(), self.sink.clone(), self.sink.clone(), self.sink.clone());
        let insert_after = self.tab_target.as_ref().filter(|(h, _)| *h == tab.host_id).map(|(_, after)| *after);
        let (h4, h5) = (tab.host_id.clone(), tab.host_id.clone());
        let column_hosts: Vec<String> = col.tabs.iter().map(|t| t.host_id.clone()).collect();
        let (h1, h2, h3) = (tab.host_id.clone(), tab.host_id.clone(), tab.host_id.clone());
        let dragged = DraggedTab { host_id: tab.host_id.clone(), title: title.clone() };
        let close_button = div()
            .id(SharedString::from(format!("sd-tab-close-{}", tab.host_id)))
            .flex_none()
            .w(px(20.))
            .h(px(20.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(4.))
            .text_color(if is_active { p.fg2 } else { p.fg3 })
            .group_hover(group.clone(), |s| s.text_color(p.fg2))
            .hover(|s| s.bg(p.chat_tint_strong).text_color(p.fg))
            .tooltip(tip("Close tab (session keeps running) — middle-click also closes"))
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                close(AppCommand::CloseTab(h3.clone()));
            })
            .child(Icon::new(IconName::X).size(px(12.)));
        let selector = format!("sd-tab-{}", tab.host_id);
        div()
            .id(SharedString::from(selector.clone()))
            .debug_selector(|| selector)
            .group(group.clone())
            .relative()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(6.))
            .pl(px(10.))
            .pr(px(4.))
            .py(px(3.))
            .rounded(px(6.))
            .border_1()
            .border_color(border)
            .when_some(fill, |d, fill| d.bg(fill))
            .when(!is_active, |d| d.hover(|s| s.bg(p.row_hover)))
            .cursor_pointer()
            .child(div().text_size(px(9.5)).text_color(mark_color(tone, tab.exited || tab.hibernated, p)).child(glyph))
            .child(
                div()
                    .max_w(px(180.))
                    .truncate()
                    .text_size(px(12.5))
                    .text_color(title_color)
                    .child(title.clone()),
            )
            .when(tab.exited, |d| d.child(div().text_size(px(10.)).text_color(p.fg3).child("exited")))
            .when(tab.hibernated && !tab.exited, |d| d.child(div().text_size(px(10.)).text_color(p.fg3).child("☾")))
            .child(close_button)
            .tooltip(tip(tooltip))
            .on_click(move |_, _, _| activate(AppCommand::ActivateTab(h1.clone())))
            .on_mouse_down(MouseButton::Middle, move |_, _, cx| {
                cx.stop_propagation();
                middle(AppCommand::CloseTab(h2.clone()));
            })
            .when_some(insert_after, |d, after| d.child(insertion_bar(after, p)))
            .on_drag(dragged, |drag, _, _, cx| cx.new(|_| drag.clone()))
            .on_drag_move::<DraggedTab>(cx.listener(move |this, e: &DragMoveEvent<DraggedTab>, _, cx| {
                this.track_tab(&h4, e.event.position, e.bounds, cx)
            }))
            .on_drop(cx.listener(move |this, drag: &DraggedTab, _, cx| {
                cx.stop_propagation();
                let after = this.tab_target.take().is_some_and(|(h, after)| h == h5 && after);
                let from = column_hosts.iter().position(|h| *h == drag.host_id);
                let to = tab_drop_index(from, index, after);
                moved(AppCommand::MoveTab { host_id: drag.host_id.clone(), group_idx: gi, index: to });
            }))
            .context_menu(menu_of(tab_menu(tab, gi, &info), self.sink.clone()))
            .into_any_element()
    }

    fn strip_base(id: SharedString, p: &DeckPalette) -> Stateful<gpui_kit::Div> {
        div()
            .id(id)
            .flex_none()
            .h(px(STRIP_HEIGHT))
            .w_full()
            .flex()
            .items_center()
            .bg(p.titlebar_bg)
            .border_b_1()
            .border_color(p.border)
    }

    fn render_tab_strip(&self, col: &ColumnView, snap: &DeckSnapshot, p: &DeckPalette, cx: &mut Context<Self>) -> AnyElement {
        let gi = col.gi;
        let tabs: Vec<AnyElement> =
            col.tabs.iter().enumerate().map(|(i, t)| self.render_tab(col, i, t, snap, p, cx)).collect();
        let end = col.tabs.len();
        let moved = self.sink.clone();
        let menu = launcher_menu(&snap.launch_menu(Some(gi), col.active.as_deref()));
        let default = launch_commands(col.active.as_deref(), default_launch_request(&snap.folders));
        let scroll_id = format!("sd-strip-scroll-{gi}");
        Self::strip_base(format!("sd-strip-{gi}").into(), p)
            .px(px(6.))
            .gap_1()
            .child(
                div()
                    .id(SharedString::from(scroll_id.clone()))
                    .debug_selector(|| scroll_id)
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_1()
                    .overflow_x_scroll()
                    .when_some(self.strips.get(&gi), |d, strip| d.track_scroll(&strip.handle))
                    .children(tabs),
            )
            .child(self.render_launcher(format!("sd-new-{gi}").into(), menu, default, p))
            .child(div().flex_1().h_full())
            .on_drop(move |drag: &DraggedTab, _, _| {
                moved(AppCommand::MoveTab { host_id: drag.host_id.clone(), group_idx: gi, index: end })
            })
            .into_any_element()
    }

    fn render_spacer_strip(&self, col: &ColumnView, snap: &DeckSnapshot, p: &DeckPalette) -> AnyElement {
        let gi = col.gi;
        let moved = self.sink.clone();
        let drop_bg = p.row_hover;
        let dragged = DraggedColumn { pinned_idx: col.pinned, label: "Spacer".into() };
        Self::strip_base(format!("sd-spacer-{gi}").into(), p)
            .cursor_move()
            .tooltip(tip("Spacer column — drag to move it, drop a tab here to use it, right-click to remove it"))
            .on_drag(dragged, |drag, _, _, cx| cx.new(|_| drag.clone()))
            .drag_over::<DraggedTab>(move |s, _, _, _| s.bg(drop_bg))
            .on_drop(move |drag: &DraggedTab, _, _| {
                moved(AppCommand::MoveTab { host_id: drag.host_id.clone(), group_idx: gi, index: 0 })
            })
            .context_menu(menu_of(spacer_menu(gi, col.pinned, snap.pinned.len(), snap.has_pr_pane), self.sink.clone()))
            .into_any_element()
    }

    fn header_button(&self, id: String, label: &'static str, hint: &'static str, command: AppCommand, p: &DeckPalette) -> impl IntoElement {
        let sink = self.sink.clone();
        div()
            .id(SharedString::from(id))
            .flex_none()
            .px(px(6.))
            .h(px(24.))
            .flex()
            .items_center()
            .rounded(px(4.))
            .text_xs()
            .text_color(p.fg2)
            .cursor_pointer()
            .hover(|s| s.bg(p.row_hover).text_color(p.fg))
            .tooltip(tip(hint))
            .on_click(move |_, _, _| sink(command.clone()))
            .child(label)
    }

    fn header_icon_button(&self, id: String, icon: IconName, hint: &'static str, command: AppCommand, p: &DeckPalette) -> impl IntoElement {
        let sink = self.sink.clone();
        div()
            .id(SharedString::from(id))
            .flex_none()
            .w(px(24.))
            .h(px(24.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(4.))
            .text_color(p.fg2)
            .cursor_pointer()
            .hover(|s| s.bg(p.chat_tint).text_color(p.fg))
            .tooltip(tip(hint))
            .on_click(move |_, _, _| sink(command.clone()))
            .child(Icon::new(icon).size(px(13.)))
    }

    /// `DeckPane.PrStrip_Drop`: a tab dropped on the strip opens a column on that side of the PR column.
    fn render_pr_strip(&self, col: &ColumnView, snap: &DeckSnapshot, p: &DeckPalette, cx: &mut Context<Self>) -> AnyElement {
        let gi = col.gi;
        let pinned = col.pinned;
        let dragged = DraggedColumn { pinned_idx: col.pinned, label: "Pull requests".into() };
        let drop_bg = p.row_hover;
        Self::strip_base(format!("sd-pr-strip-{gi}").into(), p)
            .relative()
            .drag_over::<DraggedTab>(move |s, _, _, _| s.bg(drop_bg))
            .on_drag_move::<DraggedTab>(cx.listener(move |this, e: &DragMoveEvent<DraggedTab>, _, cx| {
                let hint = move |offset, width| drop_hint(pinned, true, offset, width);
                this.track_drop(pinned, hint, e.event.position, e.bounds, cx)
            }))
            .on_drop(cx.listener(move |this, drag: &DraggedTab, _, cx| {
                cx.stop_propagation();
                let side = pr_strip_side(this.take_side(pinned));
                (this.sink)(AppCommand::DropTab { host_id: drag.host_id.clone(), pinned_group: pinned, side });
                cx.notify();
            }))
            .pl(px(12.))
            .pr(px(6.))
            .gap_2()
            .cursor_move()
            .tooltip(tip("Pull requests: drag to move this column, right-click to refresh or remove it"))
            .child(div().text_size(px(12.5)).text_color(p.fg2).child("Pull requests"))
            .child(
                div()
                    .px(px(6.))
                    .rounded(px(8.))
                    .bg(p.badge_bg)
                    .text_xs()
                    .text_color(p.fg2)
                    .child(snap.pr_total.max(0).to_string()),
            )
            .child(div().flex_1())
            .child(self.header_icon_button(format!("sd-pr-refresh-{gi}"), IconName::RefreshCw, "Refresh now", AppCommand::RefreshPrs, p))
            .child(self.header_button(format!("sd-pr-unpin-{gi}"), "Unpin", "Unpin column", AppCommand::UnpinGroup(gi), p))
            .child(self.header_icon_button(format!("sd-pr-close-{gi}"), IconName::X, "Remove pull requests column", AppCommand::RemovePrPane, p))
            .on_drag(dragged, |drag, _, _, cx| cx.new(|_| drag.clone()))
            .context_menu(menu_of(pr_menu(gi, col.pinned, snap.pinned.len()), self.sink.clone()))
            .into_any_element()
    }

    fn render_pane(&self, col: &ColumnView, p: &DeckPalette, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        match col.kind {
            ColumnKind::Pr => self.pr_pane.clone().into_any_element(),
            ColumnKind::Spacer => div().size_full().bg(p.terminal_bg).into_any_element(),
            ColumnKind::Tabs => match col.active_tab() {
                Some(tab) => {
                    let renderer = self.pane_renderer.clone();
                    renderer(tab, window, cx)
                }
                None => div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_sm()
                    .text_color(p.fg3)
                    .child("Empty column")
                    .into_any_element(),
            },
        }
    }

    fn hint_box(&self, pinned: usize, column_drag: bool, p: &DeckPalette) -> Option<gpui_kit::Div> {
        let h = self.drop.filter(|h| h.pinned == pinned && h.column_drag == column_drag)?;
        Some(
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .left(px(h.left))
                .w(px((h.right - h.left).max(0.0)))
                .rounded(px(4.))
                .border_1()
                .border_color(p.blue.opacity(0.7))
                .bg(p.blue.opacity(0.16)),
        )
    }

    /// Over the pane only, so a tab dropped on the strip still reorders.
    fn render_tab_drop_layer(&self, col: &ColumnView, p: &DeckPalette, cx: &mut Context<Self>) -> AnyElement {
        let (pinned, is_pr) = (col.pinned, col.kind == ColumnKind::Pr);
        div()
            .id(SharedString::from(format!("sd-drop-tab-{}", col.gi)))
            .absolute()
            .inset_0()
            .on_drag_move::<DraggedTab>(cx.listener(move |this, e: &DragMoveEvent<DraggedTab>, _, cx| {
                let hint = move |offset, width| drop_hint(pinned, is_pr, offset, width);
                this.track_drop(pinned, hint, e.event.position, e.bounds, cx)
            }))
            .on_drop(cx.listener(move |this, drag: &DraggedTab, _, cx| {
                let side = this.take_side(pinned);
                (this.sink)(AppCommand::DropTab { host_id: drag.host_id.clone(), pinned_group: pinned, side });
                cx.notify();
            }))
            .children(self.hint_box(pinned, false, p))
            .into_any_element()
    }

    fn render_column_drop_layer(&self, col: &ColumnView, p: &DeckPalette, cx: &mut Context<Self>) -> AnyElement {
        let pinned = col.pinned;
        div()
            .id(SharedString::from(format!("sd-drop-column-{}", col.gi)))
            .absolute()
            .inset_0()
            .on_drag_move::<DraggedColumn>(cx.listener(move |this, e: &DragMoveEvent<DraggedColumn>, _, cx| {
                let hint = move |offset, width| column_drop_hint(pinned, offset, width);
                this.track_drop(pinned, hint, e.event.position, e.bounds, cx)
            }))
            .on_drop(cx.listener(move |this, drag: &DraggedColumn, _, cx| {
                let side = this.take_side(pinned);
                (this.sink)(AppCommand::DropSpacer { group_idx: drag.pinned_idx, pinned_group: pinned, side });
                cx.notify();
            }))
            .children(self.hint_box(pinned, true, p))
            .into_any_element()
    }

    fn render_column(&self, col: &ColumnView, share: f64, snap: &DeckSnapshot, dragging: bool, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = DeckPalette::get(cx);
        let header = match col.kind {
            ColumnKind::Tabs => self.render_tab_strip(col, snap, &p, cx),
            ColumnKind::Spacer => self.render_spacer_strip(col, snap, &p),
            ColumnKind::Pr => self.render_pr_strip(col, snap, &p, cx),
        };
        let focus = (snap.focused != Some(col.gi)).then(|| col.active.clone()).flatten();
        let sink = self.sink.clone();
        let pane = self.render_pane(col, &p, window, cx);
        let tab_layer = dragging.then(|| self.render_tab_drop_layer(col, &p, cx));
        let column_layer = dragging.then(|| self.render_column_drop_layer(col, &p, cx));
        div()
            .id(SharedString::from(format!("sd-col-{}", col.gi)))
            .relative()
            .flex_none()
            .w(relative(share as f32))
            .h_full()
            .min_w_0()
            .flex()
            .flex_col()
            .child(header)
            .child(
                div()
                    .id(SharedString::from(format!("sd-body-{}", col.gi)))
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .when_some(focus, |d, host_id| {
                        d.capture_any_mouse_down(move |_, _, _| sink(AppCommand::ActivateTab(host_id.clone())))
                    })
                    .child(pane)
                    .children(tab_layer),
            )
            .children(column_layer)
            .into_any_element()
    }

    fn render_divider(&self, left: usize, at: f64, p: &DeckPalette, cx: &mut Context<Self>) -> AnyElement {
        let held = self.divider.as_ref().is_some_and(|d| d.drag.left() == left);
        let group: SharedString = format!("sd-divider-group-{left}").into();
        let (color, opacity) = divider_line(held, self.divider.is_some(), p);
        let selector = format!("sd-divider-{left}");
        div()
            .id(SharedString::from(selector.clone()))
            .debug_selector(|| selector)
            .group(group.clone())
            .absolute()
            .top_0()
            .bottom_0()
            .left(relative(at as f32))
            .ml(px(-DIVIDER_WIDTH / 2.0))
            .w(px(DIVIDER_WIDTH))
            .cursor_col_resize()
            .occlude()
            .flex()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.begin_divider(left, cx);
                }),
            )
            .child(
                div()
                    .w(px(1.))
                    .h_full()
                    .bg(color)
                    .opacity(opacity)
                    .group_hover(group, |s| s.opacity(DIVIDER_HOVER_OPACITY)),
            )
            .into_any_element()
    }

    /// The divider follows the pointer anywhere in the window and lets go on any mouse-up, the way
    /// gpui-base's resizable panels do; element listeners alone miss a release over the sidebar.
    fn render_divider_tracker(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tracking = self.divider.is_some();
        let view = cx.entity().downgrade();
        canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                if !tracking {
                    return;
                }
                let moving = view.clone();
                window.on_mouse_event(move |e: &MouseMoveEvent, phase, _, cx| {
                    if phase.bubble() {
                        let share = pointer_share(f32::from(e.position.x), f32::from(bounds.left()), f32::from(bounds.size.width));
                        moving.update(cx, |this, cx| this.drag_divider_to(share, cx)).ok();
                    }
                });
                let releasing = view.clone();
                window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                    if phase.bubble() {
                        releasing.update(cx, |this, cx| this.end_divider(cx)).ok();
                    }
                });
            },
        )
        .absolute()
        .inset_0()
    }

    fn render_empty(&self, snap: &DeckSnapshot, p: &DeckPalette) -> AnyElement {
        let menu = launcher_menu(&snap.launch_menu(None, None));
        let default = launch_commands(None, default_launch_request(&snap.folders));
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .bg(p.window_bg)
            .child(div().text_sm().text_color(p.fg3).child(EMPTY_HINT))
            .child(
                div()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(p.border)
                    .child(self.render_launcher("sd-new-empty".into(), menu, default, p)),
            )
            .into_any_element()
    }

    fn render_edge(&self, snap: &DeckSnapshot, p: &DeckPalette, cx: &mut Context<Self>) -> AnyElement {
        let tabs: Vec<AnyElement> = snap
            .unpinned
            .iter()
            .map(|col| {
                let gi = col.gi;
                let open = snap.flyout == Some(gi);
                let label = edge_label(col.kind == ColumnKind::Pr, col.active_tab().map(|t| t.title.as_str()), col.tabs.len());
                let hint = edge_tooltip(col.kind == ColumnKind::Pr, &col.tabs);
                div()
                    .id(SharedString::from(format!("sd-edge-{gi}")))
                    .debug_selector(move || format!("sd-edge-{gi}"))
                    .w_full()
                    .py(px(10.))
                    .max_h(px(240.))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .items_center()
                    .text_size(px(12.))
                    .line_height(px(14.))
                    .text_color(if open { p.fg } else { p.fg2 })
                    .when(open, |d| d.bg(p.row_front))
                    .hover(|s| s.text_color(p.fg).bg(p.row_hover))
                    .cursor_pointer()
                    .tooltip(tip(hint))
                    .on_click(cx.listener(move |this, _, _, cx| this.click_edge_tab(gi, cx)))
                    .children(clipped_chars(&label, EDGE_LABEL_CHARS).into_iter().map(|c| div().child(c)))
                    .into_any_element()
            })
            .collect();
        let strip = div().flex_none().h(px(STRIP_HEIGHT)).w_full().bg(p.titlebar_bg).border_b_1().border_color(p.border);
        div()
            .id("sd-edge")
            .debug_selector(|| "sd-edge".into())
            .flex_none()
            .w(px(EDGE_WIDTH))
            .h_full()
            .flex()
            .flex_col()
            .child(strip)
            .child(
                div()
                    .id("sd-edge-tabs")
                    .debug_selector(|| "sd-edge-tabs".into())
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .pt(px(6.))
                    .bg(p.sidebar_bg)
                    .border_l_1()
                    .border_color(p.border)
                    .on_hover(cx.listener(|this, hovered: &bool, _, _| this.set_edge_hover(*hovered)))
                    .children(tabs),
            )
            .into_any_element()
    }

    fn render_flyout(&self, col: &ColumnView, pinned_total: f64, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = DeckPalette::get(cx);
        let gi = col.gi;
        let share = flyout_share(col.fraction, pinned_total);
        let mut head = div()
            .flex_none()
            .h(px(FLY_HEAD_HEIGHT))
            .w_full()
            .flex()
            .items_center()
            .gap(px(14.))
            .px(px(12.))
            .bg(p.titlebar_bg)
            .border_b_1()
            .border_color(p.border)
            .text_size(px(13.))
            .text_color(p.fg2);
        if col.kind == ColumnKind::Pr {
            head = head.child(div().text_color(p.fg).child("Pull requests"));
        } else {
            for tab in &col.tabs {
                let active = col.active.as_deref() == Some(tab.host_id.as_str());
                let (glyph, tone) = provider_mark(&tab.provider);
                let host_id = tab.host_id.clone();
                let title = if tab.title.is_empty() { "Session".to_string() } else { tab.title.clone() };
                head = head.child(
                    div()
                        .id(SharedString::from(format!("sd-fly-tab-{}", tab.host_id)))
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .max_w(px(220.))
                        .cursor_pointer()
                        .text_color(if active { p.fg } else { p.fg2 })
                        .hover(|s| s.text_color(p.fg))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            (this.sink)(AppCommand::ActivateTab(host_id.clone()));
                            cx.notify();
                        }))
                        .child(div().text_size(px(9.5)).text_color(mark_color(tone, tab.exited, &p)).child(glyph))
                        .child(div().truncate().child(title)),
                );
            }
        }
        let pin = self.sink.clone();
        head = head
            .child(div().flex_1())
            .child(
                div()
                    .id("sd-fly-pin")
                    .flex_none()
                    .cursor_pointer()
                    .text_color(p.blue)
                    .hover(|s| s.text_color(p.fg))
                    .tooltip(tip("Pin this column back into the deck"))
                    .on_click(move |_, _, _| pin(AppCommand::PinGroup(gi)))
                    .child("Pin"),
            )
            .child(
                div()
                    .id("sd-fly-close")
                    .flex_none()
                    .w(px(22.))
                    .h(px(22.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(4.))
                    .cursor_pointer()
                    .hover(|s| s.bg(p.chat_tint).text_color(p.fg))
                    .tooltip(tip("Close flyout"))
                    .on_click(cx.listener(|this, _, _, cx| this.close_flyout(cx)))
                    .child(Icon::new(IconName::X).size(px(13.))),
            );
        let pane = self.render_pane(col, &p, window, cx);
        div()
            .id("sd-flyout")
            .debug_selector(|| "sd-flyout".into())
            .absolute()
            .top_0()
            .bottom_0()
            .right_0()
            .w(relative(share as f32))
            .flex()
            .flex_col()
            .bg(p.window_bg)
            .border_l_1()
            .border_color(p.border)
            .shadow_lg()
            .occlude()
            .on_mouse_down_out(cx.listener(|this, _: &MouseDownEvent, _, cx| this.click_outside_flyout(cx)))
            .child(head)
            .child(div().relative().flex_1().min_h_0().overflow_hidden().child(pane))
            .into_any_element()
    }
}

/// Draws a tab that has no live pane: its provider, kind and whether its host is still running.
pub fn fallback_renderer() -> PaneRenderer {
    Arc::new(|tab: &TabItem, _: &mut Window, cx: &mut App| {
        let p = DeckPalette::get(cx);
        let (glyph, tone) = provider_mark(&tab.provider);
        let kind = if tab.is_chat() { "Chat" } else { "Terminal" };
        let status = if tab.exited { "Exited" } else { "Running" };
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(if tab.is_chat() { p.chat_bg } else { p.terminal_bg })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_4()
                    .min_w(px(220.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(p.border)
                    .bg(p.chat_raised)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().text_color(mark_color(tone, tab.exited, &p)).child(glyph))
                            .child(div().text_sm().font_weight(FontWeight::MEDIUM).text_color(p.fg).child(tab.title.clone())),
                    )
                    .child(div().text_xs().text_color(p.fg2).child(format!("{kind} · {} · {status}", tab.provider))),
            )
            .into_any_element()
    })
}

impl Render for DeckView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = DeckPalette::get(cx);
        let snap = DeckSnapshot::of(self.state.read(cx));
        let dragging = cx.has_active_drag();
        if !dragging {
            self.drop = None;
            self.tab_target = None;
        }
        if self.divider.as_ref().is_some_and(|d| d.base.len() != snap.pinned.len()) {
            self.divider = None;
        }
        self.follow_active_tabs(&snap, window);
        let flyout = snap.flyout.and_then(|gi| snap.unpinned.iter().find(|c| c.gi == gi));
        self.flyout.drawn(!snap.unpinned.is_empty());

        let base: Vec<f64> = snap.pinned.iter().map(|c| c.fraction).collect();
        let held = self.divider.as_ref().map(|d| d.fractions.as_slice());
        let released = self.released.as_ref().map(|(before, after)| (before.as_slice(), after.as_slice()));
        let (fractions, pending) = shown_fractions(&base, held, released);
        if !pending {
            self.released = None;
        }
        let shares = tab_strip_widths(&fractions, 1.0);
        let pinned_total: f64 = snap.pinned.iter().map(|c| c.fraction).sum();

        let mut area = div()
            .id("sd-deck-area")
            .debug_selector(|| "sd-deck-area".into())
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_row()
            .overflow_hidden()
            .bg(p.window_bg);
        if snap.pinned.is_empty() {
            area = area.child(self.render_empty(&snap, &p));
        } else {
            for (col, share) in snap.pinned.iter().zip(shares) {
                area = area.child(self.render_column(col, share, &snap, dragging, window, cx));
            }
            for (left, at) in divider_positions(&fractions).into_iter().enumerate() {
                area = area.child(self.render_divider(left, at, &p, cx));
            }
            area = area.child(self.render_divider_tracker(cx));
        }
        area = area.child(self.render_new_fab(&snap, &p));
        if let Some(col) = flyout {
            area = area.child(self.render_flyout(col, pinned_total, window, cx));
        }

        div()
            .size_full()
            .flex()
            .flex_row()
            .bg(p.window_bg)
            .text_color(p.fg)
            .text_sm()
            .child(area)
            .when(!snap.unpinned.is_empty(), |d| d.child(self.render_edge(&snap, &p, cx)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_open_flyout_continues_the_tab_strip_rule() {
        assert_eq!(FLY_HEAD_HEIGHT, STRIP_HEIGHT);
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    fn commands(entries: &[MenuEntry], label: &str) -> Vec<Vec<AppCommand>> {
        entries
            .iter()
            .filter_map(|e| match e {
                MenuEntry::Item { label: l, commands } if l.as_ref() == label => Some(commands.clone()),
                _ => None,
            })
            .collect()
    }

    fn labels(entries: &[MenuEntry]) -> Vec<String> {
        entries
            .iter()
            .map(|e| match e {
                MenuEntry::Heading(h) => format!("# {h}"),
                MenuEntry::Separator => "-".to_string(),
                MenuEntry::Item { label, .. } => label.to_string(),
                MenuEntry::Unavailable { label, .. } => format!("({label})"),
            })
            .collect()
    }

    fn tab(host: &str, provider: &str) -> TabItem {
        TabItem {
            host_id: host.into(),
            session_id: format!("s-{host}"),
            provider: provider.into(),
            title: host.into(),
            kind: "chat".into(),
            ..TabItem::default()
        }
    }

    #[test]
    fn provider_glyphs_match_deck_pane() {
        assert_eq!(provider_mark("Claude"), ("✳", MarkTone::Claude));
        assert_eq!(provider_mark("Codex"), ("◆", MarkTone::Codex));
        assert_eq!(provider_mark("Agy"), ("◈", MarkTone::Accent));
        assert_eq!(provider_mark("OpenCode"), ("◇", MarkTone::Muted));
        assert_eq!(provider_mark("Aeh"), ("✦", MarkTone::Accent));
        assert_eq!(provider_mark("Shell"), (">", MarkTone::Muted));
        assert_eq!(provider_mark(""), ("✳", MarkTone::Claude), "anything unknown is a Claude session");
        assert_eq!(provider_mark("Heretic"), ("✳", MarkTone::Claude));
    }

    #[test]
    fn provider_colours_come_from_the_palette_and_mute_when_exited() {
        for p in [DeckPalette::dark(), DeckPalette::light()] {
            assert_eq!(mark_color(MarkTone::Claude, false, &p), p.claude_mark);
            assert_eq!(mark_color(MarkTone::Codex, false, &p), p.codex_mark);
            assert_eq!(mark_color(MarkTone::Accent, false, &p), p.accent);
            assert_eq!(mark_color(MarkTone::Muted, false, &p), p.fg2);
            for tone in [MarkTone::Claude, MarkTone::Codex, MarkTone::Accent, MarkTone::Muted] {
                assert_eq!(mark_color(tone, true, &p), p.fg3);
            }
        }
    }

    #[test]
    fn plus_starts_an_agy_chat_in_the_first_offered_folder() {
        let folders = vec!["C:\\Users\\me".to_string(), "D:\\work".to_string()];
        let req = default_launch_request(&folders);
        assert_eq!(req.provider, "Agy");
        assert!(req.chat);
        assert_eq!(req.cwd, "C:\\Users\\me");
        assert!(req.profile.is_empty() && req.name.is_empty() && req.model.is_empty());
        assert_eq!(default_launch_request(&[]).cwd, "", "no folder lets the daemon choose");
    }

    #[test]
    fn a_launch_from_a_column_brings_that_column_forward_first() {
        let req = default_launch_request(&[]);
        assert_eq!(
            launch_commands(Some("h1"), req.clone()),
            vec![AppCommand::ActivateTab("h1".into()), AppCommand::StartSession(req.clone())]
        );
        assert_eq!(launch_commands(None, req.clone()), vec![AppCommand::StartSession(req)]);
    }

    #[test]
    fn the_launcher_menu_offers_heretic_accounts_and_the_pr_column_only_when_they_apply() {
        let accounts = vec![
            ClaudeProfileDto { name: "work".into(), config_dir: "x".into(), label: "Work account".into() },
            ClaudeProfileDto { name: "alt".into(), config_dir: "y".into(), label: String::new() },
        ];
        let folders = vec!["C:\\home".to_string()];
        let menu = LaunchMenu {
            heretic_available: false,
            accounts: &[],
            folders: &folders,
            has_pr_pane: true,
            group_idx: Some(2),
            column_active: Some("h1"),
        };
        let plain = launcher_menu(&menu);
        assert!(!labels(&plain).iter().any(|l| l.contains("Heretic")));
        assert!(!labels(&plain).iter().any(|l| l.contains("pull requests")));
        assert_eq!(
            labels(&plain),
            vec![
                "# Chat", "New Claude", "New Codex", "New AGY", "New OpenCode", "New AEH", "-", "# Terminal", "New Claude",
                "New Codex", "New AGY", "New shell", "-", "# Layout", "Add spacer column to the left",
                "Add spacer column to the right", "-", "Unpin this column",
            ]
        );

        let full = launcher_menu(&LaunchMenu { heretic_available: true, accounts: &accounts, has_pr_pane: false, ..menu });
        let heretic = commands(&full, "New Claude Heretic");
        assert_eq!(heretic.len(), 2, "one chat and one terminal");
        assert!(matches!(&heretic[0][1], AppCommand::StartSession(r) if r.provider == "Heretic" && r.chat));
        assert!(matches!(&heretic[1][1], AppCommand::StartSession(r) if r.provider == "Heretic" && !r.chat));
        let work = commands(&full, "New Claude (Work account)");
        assert!(matches!(&work[0][1], AppCommand::StartSession(r) if r.profile == "work" && !r.chat && r.cwd == "C:\\home"));
        assert_eq!(commands(&full, "New Claude (alt)").len(), 1, "an unlabelled account is named");
        assert_eq!(commands(&full, "Add pull requests column to the right"), vec![vec![AppCommand::AddPrPane { at: 3 }]]);
        assert_eq!(commands(&full, "Add spacer column to the left"), vec![vec![AppCommand::AddSpacer { at: 2 }]]);
        assert_eq!(commands(&full, "Unpin this column"), vec![vec![AppCommand::UnpinGroup(2)]]);
        let opencode = commands(&full, "New OpenCode");
        assert_eq!(opencode[0][0], AppCommand::ActivateTab("h1".into()));
        assert!(matches!(&opencode[0][1], AppCommand::StartSession(r) if r.provider == "OpenCode" && r.chat));
        assert!(matches!(&commands(&full, "New shell")[0][1], AppCommand::StartSession(r) if r.provider == "Shell" && !r.chat));
    }

    #[test]
    fn an_empty_deck_launcher_has_no_column_actions() {
        let menu = LaunchMenu {
            heretic_available: false,
            accounts: &[],
            folders: &[],
            has_pr_pane: false,
            group_idx: None,
            column_active: None,
        };
        let entries = launcher_menu(&menu);
        assert_eq!(commands(&entries, "Add pull requests column"), vec![vec![AppCommand::AddPrPane { at: 0 }]]);
        assert!(!labels(&entries).iter().any(|l| l.contains("spacer") || l.contains("Unpin")));
        let with_pr = launcher_menu(&LaunchMenu { has_pr_pane: true, ..menu });
        assert_eq!(labels(&with_pr).last().map(String::as_str), Some("New shell"), "no empty layout section");
    }

    fn info(session_id: &str, cwd: &str) -> TabInfo {
        TabInfo { session_id: session_id.into(), cwd: cwd.into(), can_restart: true, ..TabInfo::default() }
    }

    #[test]
    fn the_tab_menu_sends_what_deck_pane_does() {
        let t = tab("h1", "Codex");
        let entries = tab_menu(&t, 3, &info("sess-1", "C:\\work"));
        assert_eq!(commands(&entries, "Close tab"), vec![vec![AppCommand::CloseTab("h1".into())]]);
        assert_eq!(
            commands(&entries, "Close & end session"),
            vec![vec![AppCommand::EndSession("h1".into())]]
        );
        assert_eq!(commands(&entries, "Close other tabs"), vec![vec![AppCommand::CloseOtherTabs("h1".into())]]);
        assert_eq!(commands(&entries, "Close all tabs"), vec![vec![AppCommand::CloseAllTabs]], "every tab in the deck, as WPF");
        assert_eq!(
            commands(&entries, "Restart session (resume on the installed CLI)"),
            vec![vec![AppCommand::RestartSession("h1".into())]]
        );
        assert_eq!(commands(&entries, "Split right"), vec![vec![AppCommand::SplitTabRight("h1".into())]]);
        assert_eq!(commands(&entries, "Unpin column"), vec![vec![AppCommand::UnpinGroup(3)]]);
        assert_eq!(commands(&entries, "Add spacer column to the left"), vec![vec![AppCommand::AddSpacer { at: 3 }]]);
        assert_eq!(commands(&entries, "Add spacer column to the right"), vec![vec![AppCommand::AddSpacer { at: 4 }]]);
        assert_eq!(commands(&entries, "Copy session id"), vec![vec![AppCommand::CopyText("sess-1".into())]]);
        assert_eq!(commands(&entries, "Copy folder"), vec![vec![AppCommand::CopyText("C:\\work".into())]]);

        let unknown = tab_menu(&t, 0, &TabInfo::default());
        assert_eq!(commands(&unknown, "Copy folder"), vec![Vec::<AppCommand>::new()], "disabled, not a blank copy");
    }

    #[test]
    fn a_session_with_no_id_to_resume_offers_restart_disabled_and_says_why() {
        let t = tab("h1", "Claude");
        let entries = tab_menu(&t, 0, &TabInfo { can_restart: false, ..info("", "C:\\work") });
        assert!(commands(&entries, "Restart session (resume on the installed CLI)").is_empty(), "no live restart item");
        assert!(entries.contains(&MenuEntry::Unavailable {
            label: "Restart session (resume on the installed CLI)".into(),
            why: RESTART_NOT_READY.into(),
        }));
        assert_eq!(RESTART_NOT_READY, "The session has not reported an id to resume yet");
        let ready = tab_menu(&t, 0, &info("s1", ""));
        assert!(!ready.iter().any(|e| matches!(e, MenuEntry::Unavailable { .. })), "control: a resumable session restarts");
    }

    #[test]
    fn a_tab_tooltip_names_the_profile_and_both_pids_as_deck_pane_did() {
        let mut t = tab("h1", "Claude");
        t.title = "local chess".into();
        let row = sd_protocol::DesktopSessionEntry {
            session_id: "s-9".into(),
            cwd: "C:\\work".into(),
            profile: "work".into(),
            host_pid: 4100,
            child_pid: 4200,
            can_restart: true,
            ..Default::default()
        };
        let info = TabInfo::of(&t, Some(&row));
        assert_eq!(tab_tooltip(&t, &info), "local chess\nC:\\work\nClaude chat as work · session s-9\nhost pid 4100 · child pid 4200");
        t.kind = "terminal".into();
        let plain = TabInfo { profile: String::new(), ..info };
        assert_eq!(tab_tooltip(&t, &plain), "local chess\nC:\\work\nClaude · session s-9\nhost pid 4100 · child pid 4200");
        let unscanned = TabInfo::of(&t, None);
        assert_eq!((unscanned.session_id.as_str(), unscanned.can_restart), ("s-h1", false), "a tab before its first scan keeps its own id");
    }

    #[test]
    fn the_edge_tooltip_lists_every_full_title_and_dividers_brighten_when_hovered_or_held() {
        let (mut a, b) = (tab("h1", "Claude"), tab("h2", "Codex"));
        a.title = "a title far longer than the fifteen characters the edge can show".into();
        assert_eq!(edge_tooltip(false, std::slice::from_ref(&a)), a.title);
        assert_eq!(edge_tooltip(false, &[a.clone(), b]), format!("{}\nh2", a.title));
        assert_eq!(edge_tooltip(true, &[a]), "Pull requests");
        assert_eq!(edge_tooltip(false, &[]), "Sessions");

        let p = DeckPalette::dark();
        assert_eq!(divider_line(false, false, &p), (p.fg3, DIVIDER_REST_OPACITY));
        assert_eq!(divider_line(false, true, &p), (p.fg3, DIVIDER_HOVER_OPACITY), "every divider shows while one is dragged");
        assert_eq!(divider_line(true, true, &p), (p.accent, 1.0));
        assert_eq!((DIVIDER_REST_OPACITY, DIVIDER_HOVER_OPACITY, DIVIDER_WIDTH), (0.45, 0.9, 7.0), "deck.html's .divider");
    }

    #[test]
    fn a_tab_dropped_on_the_pr_strip_lands_beside_the_pr_column() {
        assert_eq!(pr_strip_side(DropSide::Left), DropSide::Left);
        assert_eq!(pr_strip_side(DropSide::Right), DropSide::Right);
        assert_eq!(pr_strip_side(DropSide::Center), DropSide::Right, "never into the PR column");
        assert_eq!(drop_hint(0, true, 40.0, 400.0).side, DropSide::Left, "its left half splits left");
        assert_eq!(drop_hint(0, true, 260.0, 400.0).side, DropSide::Right);
    }

    #[test]
    fn spacer_and_pr_columns_move_one_pinned_place_at_a_time() {
        assert_eq!(move_column(0, 3, -1), Vec::new());
        assert_eq!(
            move_column(1, 3, -1),
            vec![AppCommand::DropSpacer { group_idx: 1, pinned_group: 0, side: DropSide::Left }]
        );
        assert_eq!(
            move_column(1, 3, 1),
            vec![AppCommand::DropSpacer { group_idx: 1, pinned_group: 2, side: DropSide::Right }]
        );
        assert_eq!(move_column(2, 3, 1), Vec::new());

        let spacer = spacer_menu(4, 1, 3, false);
        assert_eq!(labels(&spacer), vec!["Move left", "Move right", "-", "Add pull requests column", "Remove spacer"]);
        assert_eq!(commands(&spacer, "Remove spacer"), vec![vec![AppCommand::RemoveSpacer(4)]]);
        assert_eq!(commands(&spacer, "Add pull requests column"), vec![vec![AppCommand::AddPrPane { at: 5 }]]);
        assert!(!labels(&spacer_menu(4, 1, 3, true)).iter().any(|l| l.contains("pull requests")));

        let pr = pr_menu(2, 0, 2);
        assert_eq!(commands(&pr, "Refresh now"), vec![vec![AppCommand::RefreshPrs]]);
        assert_eq!(commands(&pr, "Move left"), vec![Vec::<AppCommand>::new()]);
        assert_eq!(commands(&pr, "Unpin column"), vec![vec![AppCommand::UnpinGroup(2)]]);
        assert_eq!(commands(&pr, "Remove pull requests column"), vec![vec![AppCommand::RemovePrPane]]);
    }

    #[test]
    fn a_divider_drag_moves_only_its_pair_and_clamps_to_15_85() {
        let base = [0.5, 0.3, 0.2];
        let drag = DividerDrag::begin(&base, 0).unwrap();
        let moved = dragged_fractions(&base, &drag, 0.6);
        assert!(close(moved[0], 0.6) && close(moved[1], 0.2) && close(moved[2], 0.2));
        let far = dragged_fractions(&base, &drag, 1.0);
        assert!(close(far[0], 0.68) && close(far[1], 0.12), "85% of the pair at most");
        let back = dragged_fractions(&base, &drag, -0.5);
        assert!(close(back[0], 0.12) && close(back[1], 0.68), "15% of the pair at least");
        assert!(close(far.iter().sum::<f64>(), 1.0), "the total is unchanged");

        let second = DividerDrag::begin(&base, 1).unwrap();
        let moved = dragged_fractions(&base, &second, 0.9);
        assert!(close(moved[0], 0.5) && close(moved[1], 0.4) && close(moved[2], 0.1));
        let pinned_right = dragged_fractions(&base, &second, 1.0);
        assert!(close(pinned_right[1], 0.425) && close(pinned_right[2], 0.075));
    }

    #[test]
    fn dividers_sit_between_columns_and_the_pointer_is_a_share_of_the_deck() {
        let at = divider_positions(&[1.0, 1.0, 2.0]);
        assert_eq!(at.len(), 2);
        assert!(close(at[0], 0.25) && close(at[1], 0.5));
        assert!(divider_positions(&[1.0]).is_empty());
        assert!(divider_positions(&[]).is_empty());
        assert!(close(pointer_share(350.0, 100.0, 1000.0), 0.25));
        assert!(close(pointer_share(5.0, 0.0, 0.0), 5.0), "a zero width never divides by zero");
    }

    #[test]
    fn the_flyout_is_its_share_clamped_to_25_80_percent() {
        assert!(close(flyout_share(0.5, 0.5), 0.5));
        assert!(close(flyout_share(0.1, 0.9), FLYOUT_MIN_SHARE));
        assert!(close(flyout_share(0.95, 0.05), FLYOUT_MAX_SHARE));
        assert!(close(flyout_share(1.0, 0.0), FLYOUT_MAX_SHARE), "alone, still no wider than 80%");
        assert!(close(flyout_share(0.0, 0.0), FLYOUT_DEFAULT_SHARE));
        assert!(close(flyout_share(f64::NAN, 1.0), FLYOUT_DEFAULT_SHARE));
        assert!(close(flyout_share(1.0, 2.0), 1.0 / 3.0));
    }

    #[test]
    fn a_drop_highlight_splits_at_the_outer_quarter_or_the_pr_middle() {
        let hint = |pinned, side, left, right| DropHint { pinned, side, left, right, column_drag: false };
        assert_eq!(drop_hint(1, false, 10.0, 400.0), hint(1, DropSide::Left, 0.0, 100.0));
        assert_eq!(drop_hint(1, false, 200.0, 400.0).side, DropSide::Center);
        assert_eq!(drop_hint(1, false, 390.0, 400.0), hint(1, DropSide::Right, 300.0, 400.0));
        assert_eq!(drop_hint(0, false, 150.0, 2000.0).side, DropSide::Left);
        assert_eq!(drop_hint(0, false, 170.0, 2000.0).side, DropSide::Center, "the split edge stops at 160 px");
        assert_eq!(drop_hint(0, true, 210.0, 400.0), hint(0, DropSide::Right, 200.0, 400.0));
    }

    #[test]
    fn a_column_drag_previews_only_before_or_after() {
        let left = column_drop_hint(2, 199.0, 400.0);
        assert_eq!(left, DropHint { pinned: 2, side: DropSide::Left, left: 0.0, right: 200.0, column_drag: true });
        let middle_right = column_drop_hint(2, 201.0, 400.0);
        assert_eq!((middle_right.side, middle_right.left, middle_right.right), (DropSide::Right, 200.0, 400.0));
        for x in [0.0, 120.0, 199.0, 200.0, 280.0, 400.0] {
            assert_ne!(column_drop_hint(0, x, 400.0).side, DropSide::Center, "no centre zone at {x}");
        }
    }

    #[test]
    fn a_tab_dropped_on_a_tab_takes_the_index_deck_pane_gives_it() {
        assert_eq!(tab_drop_index(Some(0), 2, false), 1, "A on C's left half of [A,B,C] → [B,A,C]");
        assert_eq!(tab_drop_index(Some(0), 2, true), 2, "A on C's right half → [B,C,A]");
        assert_eq!(tab_drop_index(Some(2), 0, false), 0, "C on A's left half → [C,A,B]");
        assert_eq!(tab_drop_index(Some(2), 0, true), 1, "C on A's right half → [A,C,B]");
        assert_eq!(tab_drop_index(Some(1), 1, true), 1, "onto itself changes nothing");
        assert_eq!(tab_drop_index(None, 1, false), 1, "from another column: before the target");
        assert_eq!(tab_drop_index(None, 1, true), 2, "from another column: after the target");
    }

    #[test]
    fn a_released_divider_holds_its_place_until_the_state_takes_it() {
        let before = [0.5, 0.5];
        let after = [0.7, 0.3];
        assert_eq!(shown_fractions(&before, Some(&[0.6, 0.4]), None), (vec![0.6, 0.4], false));
        assert_eq!(shown_fractions(&before, None, Some((&before, &after))), (after.to_vec(), true), "not applied yet");
        assert_eq!(shown_fractions(&after, None, Some((&before, &after))), (after.to_vec(), false), "applied");
        assert_eq!(shown_fractions(&[0.2, 0.8], None, Some((&before, &after))), (vec![0.2, 0.8], false), "superseded");
        assert_eq!(shown_fractions(&[1.0], None, Some((&before, &after))), (vec![1.0], false), "columns changed");
        assert_eq!(shown_fractions(&before, None, None), (before.to_vec(), false));
    }

    fn open(gi: usize) -> Option<AppCommand> {
        Some(AppCommand::OpenFlyout(Some(gi)))
    }

    const CLOSE: Option<AppCommand> = Some(AppCommand::OpenFlyout(None));

    #[test]
    fn clicking_a_dock_tab_opens_switches_and_toggles_closed() {
        let mut f = FlyoutHover::default();
        assert_eq!(f.click_tab(1, None), open(1), "click opens a closed flyout");
        assert_eq!(f.click_tab(2, Some(1)), open(2), "clicking another tab switches to it");
        assert_eq!(f.click_tab(2, Some(2)), CLOSE, "clicking the open tab toggles it closed");
    }

    #[test]
    fn a_click_outside_closes_unless_it_is_on_the_dock() {
        let mut f = FlyoutHover::default();
        assert_eq!(f.click_tab(1, None), open(1));
        f.drawn(true);
        f.set_edge(true);
        assert_eq!(f.press_outside(Some(1)), None, "a dock tab click is not outside");
        f.set_edge(false);
        assert_eq!(f.press_outside(Some(1)), CLOSE);
        assert_eq!(f.close(None), None, "nothing to close");
        f.set_edge(true);
        f.drawn(false);
        assert_eq!(f.press_outside(Some(1)), CLOSE, "losing the dock clears its hover");
    }

    #[test]
    fn edge_labels_name_the_column() {
        assert_eq!(edge_label(true, Some("ignored"), 3), "Pull requests");
        assert_eq!(edge_label(false, Some("alpha"), 1), "alpha");
        assert_eq!(edge_label(false, Some("alpha"), 3), "alpha (3)");
        assert_eq!(edge_label(false, None, 0), "Sessions");
        assert_eq!(clipped_chars("abc", 5), vec!["a", "b", "c"]);
        assert_eq!(clipped_chars("abcdef", 4), vec!["a", "b", "c", "…"]);
    }

    #[test]
    fn the_front_tab_has_a_blue_edge_on_the_raised_fill_an_active_tab_elsewhere_is_raised_and_the_rest_are_bare() {
        let p = DeckPalette::dark();
        assert_eq!(tab_look(true, true, false, &p), TabLook { fill: Some(p.surface2), border: p.blue, title: p.fg }, "no blue wash");
        assert_eq!(tab_look(true, false, false, &p), TabLook { fill: Some(p.surface2), border: p.border, title: p.fg });
        assert_eq!(
            tab_look(false, false, false, &p),
            TabLook { fill: None, border: gpui_kit::transparent_black(), title: p.fg },
            "a tab behind another is as readable as WPF's"
        );
        assert_eq!(tab_look(false, false, true, &p).title, p.fg3, "an exited session's tab is dimmest");
        assert_eq!(tab_look(true, true, true, &p).border, p.blue, "an exited tab in front still reads as the front");
    }

    mod drawn {
        use super::*;
        use gpui_kit::{ScrollDelta, ScrollEvent, point, size};
        use gpui_test::{TestAppContext, VisualTestContext};
        use sd_protocol::{DeckColumn, DeckLayout, DesktopSessionEntry, DesktopSnapshot};

        const WIDE: usize = 30;

        fn host(i: usize) -> String {
            format!("h{i:02}")
        }

        fn deck_with_tabs<'a>(app: &'a mut TestAppContext, active: &str) -> (Entity<AppState>, Entity<DeckView>, &'a mut VisualTestContext) {
            app.update(gpui_kit::init);
            let cx = app.add_empty_window();
            let sessions: Vec<DesktopSessionEntry> = (0..WIDE)
                .map(|i| DesktopSessionEntry {
                    host_id: host(i),
                    session_id: format!("s{i:02}"),
                    name: format!("a session named {i:02}"),
                    provider: "Claude".into(),
                    kind: "terminal".into(),
                    ..Default::default()
                })
                .collect();
            let column = DeckColumn {
                hosts: sessions.iter().map(|s| s.host_id.clone()).collect(),
                sessions: sessions.iter().map(|s| s.session_id.clone()).collect(),
                active: active.into(),
                fraction: 1.0,
                ..Default::default()
            };
            let snapshot = DesktopSnapshot { sessions, deck: DeckLayout { columns: vec![column], ..Default::default() }, ..Default::default() };
            let (state, deck) = cx.update(|window, cx| {
                let state = cx.new(|_| AppState::from_snapshot(snapshot));
                let sink: AppActionSink = Arc::new(|_| {});
                let deck = cx.new(|cx| DeckView::new(state.clone(), sink, window, cx));
                (state, deck)
            });
            (state, deck, cx)
        }

        fn draw(deck: &Entity<DeckView>, cx: &mut VisualTestContext) {
            cx.draw(point(px(0.), px(0.)), size(px(640.), px(400.)), |_, _| deck.clone().into_any_element());
        }

        fn shown(id: &str, cx: &mut VisualTestContext) -> bool {
            let strip = cx.debug_bounds("sd-strip-scroll-0").expect("the strip is drawn");
            let selector: &'static str = Box::leak(format!("sd-tab-{id}").into_boxed_str());
            let tab = cx.debug_bounds(selector).expect("every tab is laid out");
            tab.left() >= strip.left() && tab.right() <= strip.right()
        }

        fn command(state: &Entity<AppState>, cmd: AppCommand, cx: &mut VisualTestContext) {
            state.update(cx, |s, cx| {
                s.handle(cmd);
                cx.notify();
            });
        }

        fn strip_offset(deck: &Entity<DeckView>, cx: &mut VisualTestContext) -> Pixels {
            deck.read_with(cx, |d, _| d.strips[&0].handle.offset().x)
        }

        #[test]
        fn the_front_tab_of_a_restored_deck_is_scrolled_into_view_once_the_strip_is_laid_out() {
            let mut app = TestAppContext::single();
            let (state, deck, cx) = deck_with_tabs(&mut app, &host(25));
            draw(&deck, cx);
            assert!(!shown(&host(25), cx), "control: on the first frame the strip has no viewport yet");
            draw(&deck, cx);
            assert!(shown(&host(25), cx), "the restored front tab is brought into view on the next frame");
            assert_eq!(state.read_with(cx, |s, _| s.active_host_id().map(str::to_string)), Some(host(25)));
        }

        #[test]
        fn opening_a_session_from_the_list_scrolls_its_tab_into_view_and_asking_again_brings_it_back() {
            let mut app = TestAppContext::single();
            let (state, deck, cx) = deck_with_tabs(&mut app, &host(0));
            draw(&deck, cx);
            draw(&deck, cx);
            assert!(shown(&host(0), cx));
            assert!(!shown(&host(27), cx), "control: tab 27 starts off the right of a narrow strip");

            command(&state, AppCommand::OpenSession(host(27)), cx);
            draw(&deck, cx);
            assert!(shown(&host(27), cx), "the opened session's tab is scrolled into view");
            assert_eq!(state.read_with(cx, |s, _| s.active_host_id().map(str::to_string)), Some(host(27)), "and is the front tab");
            assert!(!shown(&host(0), cx));

            let at = cx.debug_bounds("sd-strip-scroll-0").unwrap().center();
            let before = strip_offset(&deck, cx);
            cx.simulate_event(ScrollEvent { position: at, delta: ScrollDelta::Lines(point(0., 30.)), ..Default::default() });
            draw(&deck, cx);
            assert!(strip_offset(&deck, cx) > before, "a plain wheel turned up scrolls the strip left");
            assert!(!shown(&host(27), cx), "control: the wheel took the front tab out of view");

            command(&state, AppCommand::OpenSession(host(27)), cx);
            draw(&deck, cx);
            assert!(shown(&host(27), cx), "opening the front session again brings its tab back");

            let before = strip_offset(&deck, cx);
            command(&state, AppCommand::ActivateTab(host(26)), cx);
            draw(&deck, cx);
            assert!(shown(&host(26), cx));
            assert_eq!(strip_offset(&deck, cx), before, "a tab already in view does not move the strip");
        }

        #[test]
        fn the_unpinned_edge_starts_under_the_tab_strip_and_the_strip_rule_runs_across_it() {
            let mut app = TestAppContext::single();
            let (state, deck, cx) = deck_with_tabs(&mut app, &host(0));
            command(&state, AppCommand::SplitTabRight(host(1)), cx);
            command(&state, AppCommand::UnpinGroup(1), cx);
            draw(&deck, cx);
            let strip = cx.debug_bounds("sd-strip-scroll-0").expect("the pinned column's strip is drawn");
            let edge = cx.debug_bounds("sd-edge").expect("the edge is drawn for an unpinned column");
            let tabs = cx.debug_bounds("sd-edge-tabs").expect("the edge's tabs are drawn");
            assert_eq!(edge.top(), px(0.));
            assert_eq!(tabs.top(), px(STRIP_HEIGHT), "the edge's tabs begin where the strip ends");
            assert!(strip.bottom() <= tabs.top());
            assert_eq!(edge.right(), px(640.), "the edge is the deck's rightmost");
        }

        #[test]
        fn a_divider_is_seven_pixels_wide_centred_on_the_column_edge() {
            let mut app = TestAppContext::single();
            let (state, deck, cx) = deck_with_tabs(&mut app, &host(0));
            command(&state, AppCommand::SplitTabRight(host(1)), cx);
            draw(&deck, cx);
            let divider = cx.debug_bounds("sd-divider-0").expect("a divider between two columns");
            assert_eq!(divider.size.width, px(DIVIDER_WIDTH));
            assert_eq!(divider.center().x, px(320.), "two equal columns of a 640 px deck meet at 320");
        }

        #[test]
        fn a_plain_wheel_over_the_strip_scrolls_it_sideways_as_deck_pane_did() {
            let mut app = TestAppContext::single();
            let (_, deck, cx) = deck_with_tabs(&mut app, &host(0));
            draw(&deck, cx);
            draw(&deck, cx);
            let at = cx.debug_bounds("sd-strip-scroll-0").unwrap().center();
            cx.simulate_event(ScrollEvent { position: at, delta: ScrollDelta::Lines(point(0., -3.)), ..Default::default() });
            draw(&deck, cx);
            assert!(strip_offset(&deck, cx) < px(0.), "the wheel turned down moves the tabs left, showing those to the right");
        }

        #[test]
        fn hovering_the_pr_edge_tab_never_opens_the_flyout_and_clicking_toggles_it() {
            let mut app = TestAppContext::single();
            app.update(gpui_kit::init);
            let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::<AppCommand>::new()));
            let into = sent.clone();
            let (deck, cx) = app.add_window_view(|window, cx| {
                let mut s = AppState::default();
                s.handle(AppCommand::AddPrPane { at: 0 });
                s.handle(AppCommand::UnpinGroup(0));
                let state = cx.new(|_| s);
                let sink: AppActionSink = Arc::new(move |cmd| into.lock().unwrap().push(cmd));
                DeckView::new(state, sink, window, cx)
            });
            cx.simulate_window_resize(cx.window_handle(), size(px(640.), px(400.)));
            cx.update(|window, cx| {
                let _ = window.draw(cx);
            });
            let edge_tab = cx.debug_bounds("sd-edge-0").expect("unpinned PR edge tab is drawn");
            let mods = gpui_kit::Modifiers::default();

            cx.simulate_mouse_move(edge_tab.center(), None, mods);
            cx.update(|window, cx| {
                let _ = window.draw(cx);
            });
            assert!(sent.lock().unwrap().is_empty(), "hovering the PR rail must not open the flyout");
            assert!(cx.debug_bounds("sd-flyout").is_none());

            cx.simulate_click(edge_tab.center(), mods);
            assert_eq!(*sent.lock().unwrap(), vec![AppCommand::OpenFlyout(Some(0))]);

            let state = deck.read_with(cx, |d, _| d.state.clone());
            command(&state, AppCommand::OpenFlyout(Some(0)), cx);
            cx.update(|window, cx| {
                let _ = window.draw(cx);
            });
            assert!(cx.debug_bounds("sd-flyout").is_some(), "flyout draws once opened by click");

            sent.lock().unwrap().clear();
            cx.simulate_mouse_move(edge_tab.center(), None, mods);
            cx.simulate_click(edge_tab.center(), mods);
            assert_eq!(*sent.lock().unwrap(), vec![AppCommand::OpenFlyout(None)], "clicking the open PR rail tab toggles it closed");
        }

        #[test]
        fn lower_right_fab_sits_clear_of_the_edge_and_matches_the_tab_bar_plus() {
            let mut app = TestAppContext::single();
            app.update(gpui_kit::init);
            let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::<AppCommand>::new()));
            let into = sent.clone();
            let (_deck, cx) = app.add_window_view(|window, cx| {
                let snapshot = DesktopSnapshot {
                    sessions: vec![DesktopSessionEntry {
                        host_id: "h0".into(),
                        session_id: "s0".into(),
                        name: "Session 0".into(),
                        provider: "Agy".into(),
                        kind: "chat".into(),
                        ..Default::default()
                    }],
                    deck: DeckLayout {
                        columns: vec![DeckColumn {
                            hosts: vec!["h0".into()],
                            sessions: vec!["s0".into()],
                            active: "h0".into(),
                            fraction: 1.0,
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                    folders: vec![r"C:\home".into()],
                    ..Default::default()
                };
                let mut s = AppState::from_snapshot(snapshot);
                s.handle(AppCommand::AddPrPane { at: 1 });
                s.handle(AppCommand::UnpinGroup(1));
                let state = cx.new(|_| s);
                let sink: AppActionSink = Arc::new(move |cmd| into.lock().unwrap().push(cmd));
                DeckView::new(state, sink, window, cx)
            });
            cx.simulate_window_resize(cx.window_handle(), size(px(800.), px(500.)));
            cx.update(|window, cx| {
                let _ = window.draw(cx);
            });
            let area = cx.debug_bounds("sd-deck-area").expect("deck area is drawn");
            let edge = cx.debug_bounds("sd-edge").expect("unpinned PR edge rail is drawn");
            let fab = cx.debug_bounds("sd-new-fab").expect("lower-right new-session button is drawn");
            let tab_plus = cx.debug_bounds("sd-new-0").expect("tab bar plus stays in place");

            assert!((f32::from(fab.size.width) - FAB_SIZE).abs() < 1.0);
            assert!((f32::from(fab.size.height) - FAB_SIZE).abs() < 1.0);
            assert!((f32::from(area.right() - fab.right()) - FAB_INSET).abs() < 1.0);
            assert!((f32::from(area.bottom() - fab.bottom()) - FAB_INSET).abs() < 1.0);
            assert!(fab.right() < edge.left(), "lower-right button stays clear of the PR rail");

            let mods = gpui_kit::Modifiers::default();
            cx.simulate_click(tab_plus.center(), mods);
            let from_tab = std::mem::take(&mut *sent.lock().unwrap());
            cx.simulate_click(fab.center(), mods);
            let from_fab = std::mem::take(&mut *sent.lock().unwrap());

            assert_eq!(from_fab, from_tab, "clicking the lower-right button dispatches the same commands as the tab bar plus");
            assert_eq!(
                from_fab,
                launch_commands(Some("h0"), default_launch_request(&[r"C:\home".into()]))
            );
        }
    }
}
