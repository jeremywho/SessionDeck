use std::cell::Cell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName;
use gpui_kit::component::menu::{ContextMenuExt, PopupMenu, PopupMenuItem};
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Icon, VirtualListScrollHandle, v_virtual_list};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, AnyView, App, ClickEvent, Context, DismissEvent, DispatchPhase, Entity, EntityId, FocusHandle,
    FontWeight, HitboxBehavior, Hsla, KeyDownEvent, MouseButton, Pixels, Point, ScrollEvent, ScrollStrategy,
    SharedString, Size, Subscription, WeakEntity, Window, canvas, div, px, relative, size, white,
};
use sd_protocol::{DesktopSessionEntry, ROW_ORDER_NAME, ROW_ORDER_STATE, SessionGroup, Settings};

use super::deck::{RESTART_NOT_READY, unavailable_item};
use crate::state::{AppActionSink, AppCommand, AppState, SidebarSection, list_step};
use crate::theme::DeckPalette;

pub const ROW_HEIGHT: f32 = 46.0;
pub const GROUP_HEADER_HEIGHT: f32 = 30.0;
pub const NAME_LINE_HEIGHT: f32 = 1.3;
pub const DRAG_MIN_DISTANCE: f32 = 14.0;
pub const DRAG_MIN_HOLD: Duration = Duration::from_millis(180);

const GLYPH_WIDTH: f32 = 40.0;
const END_WIDTH: f32 = 44.0;
const ROW_GROUP: &str = "sd-sidebar-row";
pub const TIP_SELECTOR: &str = "sd-sidebar-tip";
pub const STATE_TIP_SELECTOR: &str = "sd-sidebar-tip-state";
pub const MODEL_TIP_SELECTOR: &str = "sd-sidebar-tip-model";
pub const SUBAGENT_TIP_SELECTOR: &str = "sd-sidebar-tip-subagents";

#[derive(Clone, Debug, PartialEq)]
pub enum FlatItem {
    GroupHeader { name: String, count: usize, collapsed: bool },
    SessionRow(Box<DesktopSessionEntry>),
}

/// Ungrouped rows have no header; a collapsed group keeps its header and hides its rows. A group with no
/// sessions shows nothing, as WPF's grouping shows no group without rows; it stays in the saved groups.
pub fn flatten_sections(sections: &[SidebarSection<'_>]) -> Vec<FlatItem> {
    let mut items = Vec::new();
    for section in sections {
        if section.rows.is_empty() {
            continue;
        }
        if !section.name.is_empty() {
            items.push(FlatItem::GroupHeader {
                name: section.name.to_string(),
                count: section.rows.len(),
                collapsed: section.collapsed,
            });
        }
        if !section.collapsed {
            items.extend(section.rows.iter().map(|row| FlatItem::SessionRow(Box::new((*row).clone()))));
        }
    }
    items
}

pub fn item_sizes(items: &[FlatItem], zoom: f32) -> Vec<Size<Pixels>> {
    items
        .iter()
        .map(|item| {
            let height = match item {
                FlatItem::GroupHeader { .. } => GROUP_HEADER_HEIGHT,
                FlatItem::SessionRow(_) => ROW_HEIGHT,
            };
            size(px(0.), px(height * zoom))
        })
        .collect()
}

/// The row Up or Down lands on: a step through the rows the list shows (agents in the background cannot be
/// opened), from the front session, clamped at the ends. `None` when that is where the list already is.
pub fn arrow_target(items: &[FlatItem], front: Option<&str>, delta: i32) -> Option<String> {
    let rows: Vec<&DesktopSessionEntry> = items
        .iter()
        .filter_map(|item| match item {
            FlatItem::SessionRow(row) if !row.is_background_agent => Some(&**row),
            _ => None,
        })
        .collect();
    let current = front.and_then(|front| rows.iter().position(|r| r.host_id == front));
    let target = list_step(rows.len(), current, delta)?;
    (Some(target) != current).then(|| rows[target].host_id.clone())
}

/// The app header's bottom border is the rule above the first item; a second one there would be a 2px line.
pub fn draws_top_rule(ix: usize) -> bool {
    ix > 0
}

/// The key a group stores for a row: the CLI's session id, or the host id before one is reported.
pub fn group_key(row: &DesktopSessionEntry) -> &str {
    if row.session_id.is_empty() { &row.host_id } else { &row.session_id }
}

/// `None` when the row is already where it would go, so nothing is saved for a no-op.
pub fn move_to_group(groups: &[SessionGroup], row: &DesktopSessionEntry, target: Option<&str>) -> Option<Vec<SessionGroup>> {
    let target = target.filter(|t| !t.is_empty());
    if target.unwrap_or("") == row.group {
        return None;
    }
    let key = group_key(row).to_string();
    let mut next = groups.to_vec();
    for g in &mut next {
        g.members.retain(|m| *m != key && *m != row.host_id);
    }
    if let Some(name) = target {
        let at = match next.iter().position(|g| g.name == name) {
            Some(at) => at,
            None => {
                next.push(SessionGroup { name: name.to_string(), ..SessionGroup::default() });
                next.len() - 1
            }
        };
        next[at].members.push(key);
    }
    Some(next)
}

pub fn toggle_collapsed(groups: &[SessionGroup], name: &str) -> Option<Vec<SessionGroup>> {
    let at = groups.iter().position(|g| g.name == name)?;
    let mut next = groups.to_vec();
    next[at].collapsed = !next[at].collapsed;
    Some(next)
}

pub fn remove_group(groups: &[SessionGroup], name: &str) -> Option<Vec<SessionGroup>> {
    groups.iter().any(|g| g.name == name).then(|| groups.iter().filter(|g| g.name != name).cloned().collect())
}

/// `SessionGroup.Reorder`: the dragged group takes the target's slot; with no target it goes first
/// when dropped on the ungrouped rows (`to_top`), otherwise last.
pub fn reorder_groups(groups: &[SessionGroup], dragged: &str, target: Option<&str>, to_top: bool) -> Option<Vec<SessionGroup>> {
    let from = groups.iter().position(|g| g.name == dragged)?;
    if target == Some(dragged) {
        return None;
    }
    let to = match target {
        None if to_top => 0,
        None => groups.len() - 1,
        Some(t) => groups.iter().position(|g| g.name == t)?,
    };
    if to == from {
        return None;
    }
    let mut next = groups.to_vec();
    let moved = next.remove(from);
    next.insert(to, moved);
    Some(next)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum OptionalColumn {
    Status,
    Pid,
    Id,
    ContextTokens,
    LastTool,
    Cwd,
    Version,
}

impl OptionalColumn {
    pub const ALL: [OptionalColumn; 7] = [
        OptionalColumn::Status,
        OptionalColumn::Pid,
        OptionalColumn::Id,
        OptionalColumn::ContextTokens,
        OptionalColumn::LastTool,
        OptionalColumn::Cwd,
        OptionalColumn::Version,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::Status => "Status",
            Self::Pid => "Pid",
            Self::Id => "Id",
            Self::ContextTokens => "ContextTokens",
            Self::LastTool => "LastTool",
            Self::Cwd => "Cwd",
            Self::Version => "Version",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Status => "Status",
            Self::Pid => "PID",
            Self::Id => "Id",
            Self::ContextTokens => "Context tokens",
            Self::LastTool => "Last Tool",
            Self::Cwd => "CWD",
            Self::Version => "Version",
        }
    }

    pub fn default_width(self) -> f32 {
        match self {
            Self::Status => 90.0,
            Self::Pid => 70.0,
            Self::Id => 92.0,
            Self::ContextTokens => 100.0,
            Self::LastTool => 120.0,
            Self::Cwd => 220.0,
            Self::Version => 84.0,
        }
    }

    /// The display index WPF gives it before anyone reorders: after the four curated columns.
    fn default_order(self) -> i32 {
        4 + Self::ALL.iter().position(|c| *c == self).unwrap_or(0) as i32
    }

    pub fn cell(self, row: &DesktopSessionEntry) -> String {
        match self {
            Self::Status => row.raw_status.clone(),
            Self::Pid => if row.pid > 0 { row.pid.to_string() } else { String::new() },
            Self::Id => row.session_id.chars().take(8).collect(),
            Self::ContextTokens => tokens_text(row.context_tokens),
            Self::LastTool => row.last_tool.clone(),
            Self::Cwd => row.cwd.clone(),
            Self::Version => row.version.clone(),
        }
    }
}

pub fn is_column_visible(settings: &Settings, column: OptionalColumn) -> bool {
    settings.column_visible.get(column.key()).copied().unwrap_or(false)
}

/// The shown optional columns in saved display order, each with its saved (or default) width.
pub fn visible_columns(settings: &Settings) -> Vec<(OptionalColumn, f32)> {
    let mut shown: Vec<OptionalColumn> =
        OptionalColumn::ALL.into_iter().filter(|c| is_column_visible(settings, *c)).collect();
    shown.sort_by_key(|c| (settings.column_order.get(c.key()).copied().unwrap_or_else(|| c.default_order()), *c));
    shown
        .into_iter()
        .map(|c| {
            let width = settings
                .column_width
                .get(c.key())
                .copied()
                .filter(|w| w.is_finite() && *w > 0.0)
                .map_or(c.default_width(), |w| w as f32);
            (c, width)
        })
        .collect()
}

/// `UpdateColumns` replaces all three maps, so the other two go back unchanged.
pub fn toggle_column(settings: &Settings, column: OptionalColumn) -> AppCommand {
    let mut visible: BTreeMap<String, bool> = settings.column_visible.clone();
    visible.insert(column.key().to_string(), !is_column_visible(settings, column));
    AppCommand::UpdateColumns { visible, order: settings.column_order.clone(), width: settings.column_width.clone() }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlyphKind {
    Error,
    Awaiting,
    Working,
    Scheduled,
    Completed,
    Unread,
    Hibernated,
    Idle,
}

/// Follows the WPF trigger order: unread recolours a finished row, but a live state still shows.
pub fn glyph_kind(state: &str, is_unread: bool) -> GlyphKind {
    match state {
        "Error" => GlyphKind::Error,
        "Awaiting" => GlyphKind::Awaiting,
        "Working" => GlyphKind::Working,
        "Scheduled" => GlyphKind::Scheduled,
        "Idle" => GlyphKind::Idle,
        _ if is_unread => GlyphKind::Unread,
        "Hibernated" => GlyphKind::Hibernated,
        "Completed" => GlyphKind::Completed,
        _ => GlyphKind::Idle,
    }
}

pub fn tokens_text(tokens: i64) -> String {
    match tokens {
        t if t <= 0 => String::new(),
        t if t < 1_000 => t.to_string(),
        t if t < 1_000_000 => format!("{:.1}k", t as f64 / 1_000.0),
        t => format!("{:.1}M", t as f64 / 1_000_000.0),
    }
}

pub fn provider_glyph(provider: &str) -> &'static str {
    match provider {
        "Codex" => "◆",
        "Agy" => "◈",
        "OpenCode" => "◇",
        "Aeh" => "✦",
        _ => "✳",
    }
}

fn provider_color(provider: &str, p: &DeckPalette) -> Hsla {
    match provider {
        "Claude" => p.claude_mark,
        "Codex" => p.codex_mark,
        _ => p.accent,
    }
}

pub fn restart_label(row: &DesktopSessionEntry) -> String {
    if row.update_pending {
        format!("Restart to update (v{} → v{})", row.version, row.installed_version)
    } else {
        "Restart session (resume on the installed CLI)".to_string()
    }
}

/// A twitch on a click is not a drag: the pointer must travel well past a click's wobble and the
/// button must have been held a moment, or the drop moves sessions between groups unasked.
pub fn drag_meant(distance: f32, held: Duration) -> bool {
    distance >= DRAG_MIN_DISTANCE && held >= DRAG_MIN_HOLD
}

pub fn wheel_zoom(zoom: f32, delta_y: f32) -> Option<f32> {
    crate::state::wheel_step(zoom, delta_y, crate::state::clamp_zoom)
}

#[derive(Clone, Debug)]
pub struct DraggedSession {
    pub host_id: String,
    pub session_id: String,
    pub name: String,
}

#[derive(Clone, Debug)]
pub struct DraggedGroup {
    pub name: String,
}

struct DragPreview {
    label: SharedString,
    p: DeckPalette,
}

impl Render for DragPreview {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_3()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(self.p.accent)
            .bg(self.p.chat_raised)
            .text_color(self.p.fg)
            .text_sm()
            .shadow_md()
            .child(self.label.clone())
    }
}

#[derive(Clone, Debug)]
enum DropOn {
    Row { host_id: String, group: String },
    Header(String),
    /// The list below its last row: rows and headers take their own drops first.
    Empty,
}

fn send(sink: &AppActionSink, cmd: AppCommand) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let sink = sink.clone();
    move |_, _, _| sink(cmd.clone())
}

fn move_on_click(
    state: &Entity<AppState>,
    sink: &AppActionSink,
    host_id: &str,
    target: Option<String>,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let (state, sink, host_id) = (state.clone(), sink.clone(), host_id.to_string());
    move |_, _, cx| {
        let s = state.read(cx);
        if let Some(row) = s.session(&host_id)
            && let Some(groups) = move_to_group(&s.groups, row, target.as_deref())
        {
            sink(AppCommand::UpdateGroups(groups));
        }
    }
}

fn row_menu(
    menu: PopupMenu,
    state: &Entity<AppState>,
    sink: &AppActionSink,
    host_id: &str,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let s = state.read(cx);
    let Some(row) = s.session(host_id).cloned() else { return menu };
    let any_unread = s.unread_count() > 0;
    let host = row.host_id.clone();
    let mut menu = if row.host_exited {
        menu.item(PopupMenuItem::new("Remove").on_click(send(sink, AppCommand::RemoveSession(host.clone()))))
            .item(
                PopupMenuItem::new("Restart session")
                    .disabled(!row.can_restart)
                    .on_click(send(sink, AppCommand::RestartSession(host.clone()))),
            )
    } else if row.hibernated {
        menu.item(
            PopupMenuItem::new("Wake session")
                .on_click(send(sink, AppCommand::WakeSession { host_id: host.clone(), prompt: None })),
        )
        .item(PopupMenuItem::new("End session").on_click(send(sink, AppCommand::EndSession(host.clone()))))
    } else {
        let restart = if row.can_restart {
            PopupMenuItem::new(restart_label(&row)).on_click(send(sink, AppCommand::RestartSession(host.clone())))
        } else {
            unavailable_item(restart_label(&row).into(), RESTART_NOT_READY.into())
        };
        let mut m = menu
            .item(PopupMenuItem::new("End session").on_click(send(sink, AppCommand::EndSession(host.clone()))))
            .item(restart);
        let settled = matches!(row.state.as_str(), "Completed" | "Idle")
            && row.subagents == 0
            && row.background_tasks == 0
            && row.background_work == 0;
        if row.is_chat() && row.can_restart && settled {
            m = m.item(PopupMenuItem::new("Hibernate session").on_click(send(sink, AppCommand::HibernateSession(host.clone()))));
        }
        m
    }
    .separator();
    if row.is_unread {
        menu = menu
            .item(PopupMenuItem::new("Mark as read").on_click(send(sink, AppCommand::MarkRead(row.session_id.clone()))));
    }
    if any_unread {
        menu = menu.item(PopupMenuItem::new("Mark all as read").on_click(send(sink, AppCommand::MarkAllRead)));
    }
    let (sub_state, sub_sink, sub_host) = (state.clone(), sink.clone(), host.clone());
    let menu = menu
        .submenu("Group", window, cx, move |sub, _window, cx| group_submenu(sub, &sub_state, &sub_sink, &sub_host, cx))
        .item(PopupMenuItem::new("Copy session id").on_click(send(sink, AppCommand::CopyText(row.session_id.clone()))))
        .item(PopupMenuItem::new("Copy folder").on_click(send(sink, AppCommand::CopyText(row.cwd.clone()))))
        .separator();
    let menu = columns_submenu(menu, state, sink, window, cx);
    sort_submenu(menu, state, sink, window, cx)
}

fn group_submenu(
    sub: PopupMenu,
    state: &Entity<AppState>,
    sink: &AppActionSink,
    host_id: &str,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let s = state.read(cx);
    let current = s.session(host_id).map(|r| r.group.clone()).unwrap_or_default();
    let names: Vec<String> = s.groups.iter().map(|g| g.name.clone()).collect();
    let mut sub = sub;
    for name in &names {
        sub = sub.item(
            PopupMenuItem::new(name.clone())
                .checked(current == *name)
                .on_click(move_on_click(state, sink, host_id, Some(name.clone()))),
        );
    }
    if !names.is_empty() {
        sub = sub.separator();
    }
    sub = sub.item(
        PopupMenuItem::new("New group…").on_click(send(sink, AppCommand::OpenNewGroupPrompt(Some(host_id.to_string())))),
    );
    if !current.is_empty() {
        sub = sub.item(PopupMenuItem::new("Remove from group").on_click(move_on_click(state, sink, host_id, None)));
    }
    sub
}

fn group_menu(
    menu: PopupMenu,
    state: &Entity<AppState>,
    sink: &AppActionSink,
    name: &str,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let (ungroup_state, ungroup_sink, ungroup_name) = (state.clone(), sink.clone(), name.to_string());
    let menu = menu
        .item(PopupMenuItem::new("Rename…").on_click(send(sink, AppCommand::OpenRenameGroupPrompt(name.to_string()))))
        .item(PopupMenuItem::new("Ungroup (keep the sessions)").on_click(move |_, _, cx| {
            if let Some(groups) = remove_group(&ungroup_state.read(cx).groups, &ungroup_name) {
                ungroup_sink(AppCommand::UpdateGroups(groups));
            }
        }))
        .separator();
    let menu = columns_submenu(menu, state, sink, window, cx);
    sort_submenu(menu, state, sink, window, cx)
}

fn sort_items(menu: PopupMenu, by_name: bool, sink: &AppActionSink) -> PopupMenu {
    menu.item(
        PopupMenuItem::new("By state")
            .checked(!by_name)
            .on_click(send(sink, AppCommand::SetRowOrder(ROW_ORDER_STATE.to_string()))),
    )
    .item(
        PopupMenuItem::new("By name")
            .checked(by_name)
            .on_click(send(sink, AppCommand::SetRowOrder(ROW_ORDER_NAME.to_string()))),
    )
}

/// A full list has no empty area to right-click, so rows and group headers offer the sort order too.
fn sort_submenu(
    menu: PopupMenu,
    state: &Entity<AppState>,
    sink: &AppActionSink,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let by_name = state.read(cx).is_name_order();
    let sink = sink.clone();
    menu.submenu("Sort rows", window, cx, move |sub, _, _| sort_items(sub, by_name, &sink))
}

fn column_items(menu: PopupMenu, state: &Entity<AppState>, sink: &AppActionSink, cx: &mut Context<PopupMenu>) -> PopupMenu {
    let settings = &state.read(cx).settings;
    let shown: Vec<bool> = OptionalColumn::ALL.iter().map(|c| is_column_visible(settings, *c)).collect();
    let mut menu = menu;
    for (column, visible) in OptionalColumn::ALL.into_iter().zip(shown) {
        let (state, sink) = (state.clone(), sink.clone());
        menu = menu.item(PopupMenuItem::new(column.label()).checked(visible).on_click(move |_, _, cx| {
            sink(toggle_column(&state.read(cx).settings, column));
        }));
    }
    menu
}

/// The list's own menu needs an empty area to right-click; rows and group headers offer the columns too.
fn columns_submenu(
    menu: PopupMenu,
    state: &Entity<AppState>,
    sink: &AppActionSink,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let (state, sink) = (state.clone(), sink.clone());
    menu.submenu("Columns", window, cx, move |sub, _, cx| column_items(sub, &state, &sink, cx))
}

fn list_menu(menu: PopupMenu, state: &Entity<AppState>, sink: &AppActionSink, cx: &mut Context<PopupMenu>) -> PopupMenu {
    let by_name = state.read(cx).is_name_order();
    let menu = column_items(menu.item(PopupMenuItem::label("Columns")), state, sink, cx);
    sort_items(menu.separator().item(PopupMenuItem::label("Sort rows")), by_name, sink)
}

fn tip(text: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    tip_as(TIP_SELECTOR, text)
}

fn tip_as(selector: &'static str, text: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let text = text.into();
    move |window, cx| {
        let text = text.clone();
        Tooltip::element(move |_, _| div().debug_selector(|| selector.into()).child(text.clone())).build(window, cx)
    }
}

type MenuBuilder = dyn Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu;

/// gpui paints tooltips above popups and the menu's backdrop does not cover the rows, so a row's tooltip would open
/// over its own menu: the sidebar learns of every menu it opens and draws no tooltips until that menu goes.
fn tracked(
    sidebar: &WeakEntity<SidebarView>,
    build: impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static,
) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
    let build: Rc<MenuBuilder> = Rc::new(build);
    let sidebar = sidebar.clone();
    move |menu, window, cx| {
        let built = build(menu, window, cx);
        let (opened, sidebar) = (cx.weak_entity(), sidebar.clone());
        // The menu entity does not exist until this builder returns.
        cx.defer(move |cx| {
            if let Some(menu) = opened.upgrade() {
                let _ = sidebar.update(cx, |this, cx| this.menu_opened(&menu, cx));
            }
        });
        built
    }
}

type Press = (Point<Pixels>, Instant);

pub struct SidebarView {
    state: Entity<AppState>,
    sink: AppActionSink,
    items: Rc<Vec<FlatItem>>,
    sizes: Rc<Vec<Size<Pixels>>>,
    columns: Rc<Vec<(OptionalColumn, f32)>>,
    front: Option<String>,
    sidebar_reveal: u64,
    pending_reveal: Option<String>,
    zoom: f32,
    scroll: VirtualListScrollHandle,
    focus: FocusHandle,
    press: Rc<Cell<Option<Press>>>,
    open_menu: Option<EntityId>,
    _menu_watch: Vec<Subscription>,
    _state_changed: Subscription,
}

impl SidebarView {
    pub fn new(state: Entity<AppState>, sink: AppActionSink, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let _state_changed = cx.observe(&state, |this, _, cx| {
            this.rebuild(cx);
            cx.notify();
        });
        let mut this = Self {
            state,
            sink,
            items: Rc::default(),
            sizes: Rc::default(),
            columns: Rc::default(),
            front: None,
            sidebar_reveal: 0,
            pending_reveal: None,
            zoom: 1.0,
            scroll: VirtualListScrollHandle::new(),
            focus: cx.focus_handle(),
            press: Rc::default(),
            open_menu: None,
            _menu_watch: Vec::new(),
            _state_changed,
        };
        this.rebuild(cx);
        this
    }

    pub fn state(&self) -> &Entity<AppState> {
        &self.state
    }

    pub fn sink(&self) -> &AppActionSink {
        &self.sink
    }

    pub fn menu_open(&self) -> bool {
        self.open_menu.is_some()
    }

    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus
    }

    /// Up and Down step through the list while it has the keyboard, opening each session as they go and leaving
    /// the keyboard here, so the next press steps again.
    fn on_key(&mut self, ev: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let m = &ev.keystroke.modifiers;
        if m.control || m.alt || m.shift || m.platform || m.function {
            return;
        }
        let delta = match ev.keystroke.key.as_str() {
            "up" => -1,
            "down" => 1,
            _ => return,
        };
        cx.stop_propagation();
        if let Some(host_id) = arrow_target(&self.items, self.front.as_deref(), delta) {
            (self.sink)(AppCommand::BrowseSession(host_id));
        }
    }

    fn menu_opened(&mut self, menu: &Entity<PopupMenu>, cx: &mut Context<Self>) {
        let id = menu.entity_id();
        self.open_menu = Some(id);
        // A menu released without a dismiss (its trigger re-rendered away) must not leave tooltips off for good.
        self._menu_watch = vec![
            cx.subscribe(menu, move |this, _, _: &DismissEvent, cx| this.menu_closed(id, cx)),
            cx.observe_release(menu, move |this, _, cx| this.menu_closed(id, cx)),
        ];
        cx.notify();
    }

    /// Only the menu still recorded closes: right-clicking a second row opens its menu before the first one goes.
    fn menu_closed(&mut self, id: EntityId, cx: &mut Context<Self>) {
        if self.open_menu == Some(id) {
            self.open_menu = None;
            cx.notify();
        }
    }

    /// The list is flattened once per state change, not per frame, so scrolling stays O(viewport).
    fn rebuild(&mut self, cx: &App) {
        let s = self.state.read(cx);
        let items = flatten_sections(&s.sidebar_sections());
        self.zoom = s.zoom;
        self.sizes = Rc::new(item_sizes(&items, s.zoom));
        self.columns = Rc::new(visible_columns(&s.settings));
        let front = s.active_host_id().map(str::to_string);
        let explicit_reveal = s.sidebar_reveal != self.sidebar_reveal;
        let ready_pending = !explicit_reveal
            && self.pending_reveal.is_some()
            && self.pending_reveal == front
            && front.as_deref().is_some_and(|id| s.session(id).is_some());
        self.front = front;
        self.sidebar_reveal = s.sidebar_reveal;
        if explicit_reveal {
            self.pending_reveal = self.front.as_deref().filter(|id| s.session(id).is_none()).map(str::to_string);
        } else if ready_pending || self.pending_reveal != self.front {
            self.pending_reveal = None;
        }
        self.items = Rc::new(items);
        if explicit_reveal || ready_pending {
            self.reveal_front();
        }
    }

    fn reveal_front(&self) {
        let Some(front) = self.front.as_deref() else { return };
        let row = self.items.iter().position(|item| matches!(item, FlatItem::SessionRow(r) if r.host_id == front));
        if let Some(ix) = row {
            self.scroll.scroll_to_item(ix, ScrollStrategy::Nearest);
        }
    }

    fn z(&self, v: f32) -> Pixels {
        px(v * self.zoom)
    }

    fn take_meant(&self, window: &Window) -> bool {
        match self.press.take() {
            Some((at, when)) => {
                let d = window.mouse_position() - at;
                drag_meant(f32::from(d.x).hypot(f32::from(d.y)), when.elapsed())
            }
            None => true,
        }
    }

    fn drop_session(&mut self, drag: &DraggedSession, on: &DropOn, window: &Window, cx: &mut Context<Self>) {
        let meant = self.take_meant(window);
        let s = self.state.read(cx);
        let Some(row) = s.session(&drag.host_id) else { return };
        if !meant {
            if matches!(on, DropOn::Row { host_id, .. } if *host_id == drag.host_id) && !row.is_background_agent {
                (self.sink)(AppCommand::OpenSession(drag.host_id.clone()));
            }
            return;
        }
        let target = match on {
            DropOn::Row { group, .. } => (!group.is_empty()).then(|| group.clone()),
            DropOn::Header(name) => Some(name.clone()),
            DropOn::Empty => None,
        };
        if let Some(groups) = move_to_group(&s.groups, row, target.as_deref()) {
            (self.sink)(AppCommand::UpdateGroups(groups));
        }
    }

    fn drop_group(&mut self, drag: &DraggedGroup, on: &DropOn, window: &Window, cx: &mut Context<Self>) {
        let meant = self.take_meant(window);
        let groups = &self.state.read(cx).groups;
        let next = match (meant, on) {
            (false, DropOn::Header(name)) if *name == drag.name => toggle_collapsed(groups, name),
            (false, _) => None,
            (true, DropOn::Header(name)) => reorder_groups(groups, &drag.name, Some(name), false),
            (true, DropOn::Row { group, .. }) => {
                reorder_groups(groups, &drag.name, (!group.is_empty()).then_some(group.as_str()), true)
            }
            (true, DropOn::Empty) => reorder_groups(groups, &drag.name, None, false),
        };
        if let Some(groups) = next {
            (self.sink)(AppCommand::UpdateGroups(groups));
        }
    }

    fn toggle_group(&mut self, name: &str, cx: &mut Context<Self>) {
        if let Some(groups) = toggle_collapsed(&self.state.read(cx).groups, name) {
            (self.sink)(AppCommand::UpdateGroups(groups));
        }
    }

    fn render_item(&mut self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let p = DeckPalette::get(cx);
        let items = self.items.clone();
        let rule = draws_top_rule(ix);
        match items.get(ix) {
            Some(FlatItem::GroupHeader { name, count, collapsed }) => {
                self.render_group_header(name, *count, *collapsed, rule, &p, cx)
            }
            Some(FlatItem::SessionRow(row)) => self.render_row(row, rule, &p, cx),
            None => div().into_any_element(),
        }
    }

    fn with_drop_targets<E: InteractiveElement>(&self, el: E, on: DropOn, p: &DeckPalette, cx: &mut Context<Self>) -> E {
        let (hover, accent) = (p.row_hover, p.accent);
        let on_group = on.clone();
        el.drag_over::<DraggedSession>(move |s, _, _, _| s.bg(hover).border_color(accent))
            .drag_over::<DraggedGroup>(move |s, _, _, _| s.bg(hover).border_color(accent))
            .on_drop(cx.listener(move |this, drag: &DraggedSession, window, cx| this.drop_session(drag, &on, window, cx)))
            .on_drop(cx.listener(move |this, drag: &DraggedGroup, window, cx| this.drop_group(drag, &on_group, window, cx)))
    }

    fn press_recorder(&self) -> impl Fn(&gpui_kit::MouseDownEvent, &mut Window, &mut App) + 'static {
        let press = self.press.clone();
        move |e, _, _| press.set(Some((e.position, Instant::now())))
    }

    fn render_group_header(
        &self,
        name: &str,
        count: usize,
        collapsed: bool,
        rule: bool,
        p: &DeckPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = *p;
        let click_name = name.to_string();
        let (menu_state, menu_sink, menu_name) = (self.state.clone(), self.sink.clone(), name.to_string());
        let header = div()
            .id(SharedString::from(format!("sd-group-{name}")))
            .h(self.z(GROUP_HEADER_HEIGHT))
            .w_full()
            .flex()
            .items_center()
            .pl(self.z(14.))
            .pr(self.z(12.))
            .bg(p.titlebar_bg)
            .when(rule, |d| d.border_t_1().border_color(p.border))
            .cursor_pointer()
            .child(
                Icon::new(if collapsed { IconName::ChevronRight } else { IconName::ChevronDown })
                    .size(self.z(10.))
                    .text_color(p.fg3),
            )
            .child(
                div()
                    .ml(self.z(10.))
                    .min_w_0()
                    .truncate()
                    .text_size(self.z(12.))
                    .line_height(relative(NAME_LINE_HEIGHT))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.fg2)
                    .child(name.to_string()),
            )
            .child(div().flex_none().text_size(self.z(11.)).text_color(p.fg3).child(format!(" · {count}")))
            .on_mouse_down(MouseButton::Left, self.press_recorder())
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.toggle_group(&click_name, cx)))
            .on_drag(DraggedGroup { name: name.to_string() }, move |drag: &DraggedGroup, _, _, cx| {
                let label = SharedString::from(drag.name.clone());
                cx.new(|_| DragPreview { label, p })
            });
        self.with_drop_targets(header, DropOn::Header(name.to_string()), &p, cx)
            .context_menu(tracked(&cx.weak_entity(), move |menu, window, cx| {
                group_menu(menu, &menu_state, &menu_sink, &menu_name, window, cx)
            }))
            .into_any_element()
    }

    /// Whether the row's parts may show their own tooltips: never over an open menu, as for the row's.
    fn tips(&self) -> bool {
        self.open_menu.is_none()
    }

    fn render_glyph(&self, row: &DesktopSessionEntry, is_front: bool, p: &DeckPalette) -> impl IntoElement {
        let d = self.z(18.);
        let dot = div().size(d).rounded_full().flex().items_center().justify_center().flex_none();
        let mark = |text: &'static str| {
            div().text_size(self.z(11.)).font_weight(FontWeight::BOLD).text_color(white()).child(text)
        };
        let glyph = match glyph_kind(&row.state, row.is_unread) {
            GlyphKind::Error => dot.bg(p.red).child(mark("!")),
            GlyphKind::Completed => dot.bg(p.green).child(Icon::new(IconName::Check).size(self.z(11.)).text_color(white())),
            GlyphKind::Unread => dot.bg(p.unread).child(Icon::new(IconName::Check).size(self.z(11.)).text_color(white())),
            GlyphKind::Working => dot.bg(p.blue).child(Icon::new(IconName::Play).size(self.z(9.)).text_color(white())),
            GlyphKind::Awaiting => dot.border_2().border_color(p.amber),
            GlyphKind::Idle => dot.border_2().border_color(p.slate),
            GlyphKind::Hibernated => {
                dot.border_1().border_color(p.fg3).child(div().text_size(self.z(10.)).text_color(p.fg3).child("☾"))
            }
            GlyphKind::Scheduled => {
                dot.border_2().border_color(p.blue).child(div().size(self.z(6.)).rounded_full().bg(p.blue))
            }
        };
        let tooltip = (self.tips() && !row.state_tooltip.is_empty()).then(|| row.state_tooltip.clone());
        div()
            .id(SharedString::from(format!("sd-row-glyph-{}", row.host_id)))
            .relative()
            .h_full()
            .w(self.z(GLYPH_WIDTH))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .when(is_front, |d| d.child(div().absolute().left_0().top_0().bottom_0().w(px(3.)).bg(p.blue)))
            .child(glyph)
            .when_some(tooltip, |d, text| d.tooltip(tip_as(STATE_TIP_SELECTOR, text)))
    }

    fn render_session_cell(&self, row: &DesktopSessionEntry, p: &DeckPalette) -> impl IntoElement {
        let pill = |radius: f32| {
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(self.z(4.))
                .ml(self.z(8.))
                .px(self.z(6.))
                .py(self.z(1.))
                .rounded(self.z(radius))
        };
        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .items_center()
            .pr(self.z(4.))
            .when(row.is_background_agent, |d| {
                d.child(
                    pill(8.)
                        .ml_0()
                        .mr(self.z(8.))
                        .bg(p.track_bg)
                        .border_1()
                        .border_color(p.border)
                        .child(Icon::new(IconName::Bot).size(self.z(10.)).text_color(p.fg3))
                        .child(
                            div()
                                .text_size(self.z(10.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.fg3)
                                .child("agent"),
                        ),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(self.z(14.5))
                    .line_height(relative(NAME_LINE_HEIGHT))
                    .text_color(if row.is_unread { p.unread } else { p.fg })
                    .when(row.is_unread, |d| d.font_weight(FontWeight::SEMIBOLD))
                    .child(row.name.clone()),
            )
            .when(row.subagents > 0, |d| {
                let tooltip = (self.tips() && !row.subagent_tooltip.is_empty()).then(|| row.subagent_tooltip.clone());
                d.child(
                    pill(8.)
                        .id(SharedString::from(format!("sd-row-subagents-{}", row.host_id)))
                        .debug_selector(|| "sd-row-subagents".into())
                        .when_some(tooltip, |d, text| d.tooltip(tip_as(SUBAGENT_TIP_SELECTOR, text)))
                        .bg(p.blue)
                        .child(Icon::new(IconName::Settings).size(self.z(10.)).text_color(white()))
                        .child(
                            div()
                                .text_size(self.z(11.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(white())
                                .child(row.subagents.to_string()),
                        ),
                )
            })
            .when(!row.model_chip.is_empty(), |d| {
                let tooltip = (self.tips() && !row.model_tooltip.is_empty()).then(|| row.model_tooltip.clone());
                d.child(
                    pill(4.)
                        .id(SharedString::from(format!("sd-row-model-{}", row.host_id)))
                        .debug_selector(|| "sd-row-model".into())
                        .when_some(tooltip, |d, text| d.tooltip(tip_as(MODEL_TIP_SELECTOR, text)))
                        .bg(p.track_bg)
                        .border_1()
                        .border_color(p.border)
                        .child(
                            div()
                                .text_size(self.z(9.5))
                                .text_color(provider_color(&row.provider, p))
                                .child(provider_glyph(&row.provider)),
                        )
                        .child(
                            div()
                                .text_size(self.z(10.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.fg2)
                                .child(row.model_chip.clone()),
                        )
                        .when(!row.effort.is_empty(), |d| {
                            d.child(div().text_size(self.z(10.)).text_color(p.fg3).child(row.effort.clone()))
                        }),
                )
            })
    }

    fn render_end_cell(&self, row: &DesktopSessionEntry, p: &DeckPalette) -> impl IntoElement {
        let host = row.host_id.clone();
        let exited = row.host_exited;
        let tips = self.open_menu.is_none();
        let sink = self.sink.clone();
        let red = p.red;
        div().debug_selector(|| "sd-row-end".into()).w(self.z(END_WIDTH)).h_full().flex_none().flex().items_center().justify_center().child(
            div()
                .id(SharedString::from(format!("sd-end-{host}")))
                .size(self.z(26.))
                .rounded(self.z(6.))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .when(!exited, |d| d.opacity(0.).group_hover(ROW_GROUP, |s| s.opacity(1.)))
                .hover(move |s| s.bg(red))
                .child(Icon::new(IconName::X).size(self.z(12.)).text_color(p.fg2))
                .when(tips, |d| d.tooltip(tip(if exited { "Session ended — remove" } else { "End this session" })))
                // The press stops here so the row never starts a click or a drag from it.
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    sink(if exited { AppCommand::RemoveSession(host.clone()) } else { AppCommand::EndSession(host.clone()) });
                    cx.stop_propagation();
                }),
        )
    }

    fn render_row(&self, row: &DesktopSessionEntry, rule: bool, p: &DeckPalette, cx: &mut Context<Self>) -> AnyElement {
        let p = *p;
        let is_front = self.front.as_deref() == Some(row.host_id.as_str());
        let tint = if is_front {
            Some(p.row_front)
        } else if row.is_unread {
            Some(p.unread_tint)
        } else {
            None
        };
        let hover = p.row_hover;
        let columns = self.columns.clone();
        let selector = format!("sd-row-{}", row.host_id);
        let mut el = div()
            .id(SharedString::from(selector.clone()))
            .debug_selector(|| selector)
            .group(ROW_GROUP)
            .h(self.z(ROW_HEIGHT))
            .w_full()
            .flex()
            .items_center()
            .when(rule, |d| d.border_t_1().border_color(p.border))
            .cursor_pointer()
            .when_some(tint, |d, c| d.bg(c))
            .hover(move |s| s.bg(hover))
            .child(self.render_glyph(row, is_front, &p))
            .child(self.render_session_cell(row, &p))
            .child(self.render_end_cell(row, &p))
            .children(columns.iter().map(|(column, width)| {
                div()
                    .w(self.z(*width))
                    .flex_none()
                    .px(self.z(6.))
                    .truncate()
                    .text_size(self.z(12.))
                    .text_color(p.fg2)
                    .child(column.cell(row))
            }))
            .on_mouse_down(MouseButton::Left, self.press_recorder())
            .on_drag(
                DraggedSession { host_id: row.host_id.clone(), session_id: row.session_id.clone(), name: row.name.clone() },
                move |drag: &DraggedSession, _, _, cx| {
                    let label = SharedString::from(drag.name.clone());
                    cx.new(|_| DragPreview { label, p })
                },
            );
        if !row.row_tooltip.is_empty() && self.open_menu.is_none() {
            el = el.tooltip(tip(row.row_tooltip.clone()));
        }
        let el = self.with_drop_targets(
            el,
            DropOn::Row { host_id: row.host_id.clone(), group: row.group.clone() },
            &p,
            cx,
        );
        if row.is_background_agent {
            return el.into_any_element();
        }
        let open = self.sink.clone();
        let host = row.host_id.clone();
        let (menu_state, menu_sink, menu_host) = (self.state.clone(), self.sink.clone(), row.host_id.clone());
        el.on_click(move |_, _, _| open(AppCommand::OpenSession(host.clone())))
            .context_menu(tracked(&cx.weak_entity(), move |menu, window, cx| {
                row_menu(menu, &menu_state, &menu_sink, &menu_host, window, cx)
            }))
            .into_any_element()
    }

    fn render_zoom_layer(&self) -> impl IntoElement {
        let (sink, zoom) = (self.sink.clone(), self.zoom);
        canvas(
            |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
            move |_, hitbox, window, _| {
                // Capture phase: the list scrolls in the bubble phase, and Ctrl+wheel must zoom instead.
                window.on_mouse_event(move |e: &ScrollEvent, phase, window, cx| {
                    if phase != DispatchPhase::Capture || !e.modifiers.control || !hitbox.is_hovered(window) {
                        return;
                    }
                    if let Some(next) = wheel_zoom(zoom, f32::from(e.delta.pixel_delta(px(1.)).y)) {
                        sink(AppCommand::SetZoom(next));
                    }
                    cx.stop_propagation();
                });
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    }
}

impl Render for SidebarView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = DeckPalette::get(cx);
        let state = self.state.clone();
        let s = state.read(cx);
        let empty = s.sessions.is_empty();
        let detail = match (&s.status_message, s.daemon_connected) {
            (Some(message), _) => message.clone(),
            (None, true) => "No live sessions".to_string(),
            (None, false) => "Waiting for the Session Deck service".to_string(),
        };
        let (menu_state, menu_sink) = (self.state.clone(), self.sink.clone());
        let list = div().id("sd-sidebar-list").relative().flex_1().min_h_0().w_full();
        let list = if empty {
            list.child(super::placeholder("Sessions", detail, &p))
        } else {
            list.child(
                v_virtual_list(cx.entity(), "sd-session-list", self.sizes.clone(), |this, range, _window, cx| {
                    range.map(|ix| this.render_item(ix, cx)).collect::<Vec<_>>()
                })
                .track_scroll(&self.scroll)
                .size_full(),
            )
            .child(Scrollbar::vertical(&self.scroll))
            .on_drop(cx.listener(|this, drag: &DraggedSession, window, cx| this.drop_session(drag, &DropOn::Empty, window, cx)))
            .on_drop(cx.listener(|this, drag: &DraggedGroup, window, cx| this.drop_group(drag, &DropOn::Empty, window, cx)))
        };
        let list = list.context_menu(tracked(&cx.weak_entity(), move |menu, _, cx| list_menu(menu, &menu_state, &menu_sink, cx)));
        div()
            .id("sd-sidebar")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, window, cx| window.focus(&this.focus, cx)))
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(p.sidebar_bg)
            .text_color(p.fg)
            .child(list)
            .child(self.render_zoom_layer())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use gpui_kit::{Bounds, point};
    use gpui_test::TestAppContext;
    use sd_protocol::DesktopSnapshot;

    fn entry(host: &str, session: &str, name: &str) -> DesktopSessionEntry {
        DesktopSessionEntry {
            host_id: host.into(),
            session_id: session.into(),
            name: name.into(),
            provider: "Claude".into(),
            state: "Working".into(),
            group_order: 100,
            ..Default::default()
        }
    }

    fn grouped(mut e: DesktopSessionEntry, group: &str, order: i32) -> DesktopSessionEntry {
        e.group = group.into();
        e.group_order = order;
        e
    }

    fn group(name: &str, collapsed: bool, members: &[&str]) -> SessionGroup {
        SessionGroup {
            name: name.into(),
            collapsed,
            members: members.iter().map(|m| m.to_string()).collect(),
            ..Default::default()
        }
    }

    fn state_with(sessions: Vec<DesktopSessionEntry>, groups: Vec<SessionGroup>) -> AppState {
        let mut state = AppState::default();
        state.apply_snapshot(DesktopSnapshot { sessions, groups, ..Default::default() });
        state
    }

    fn shape(items: &[FlatItem]) -> Vec<String> {
        items
            .iter()
            .map(|i| match i {
                FlatItem::GroupHeader { name, count, collapsed } => format!("[{name} {count}{}]", if *collapsed { " +" } else { "" }),
                FlatItem::SessionRow(r) => r.name.clone(),
            })
            .collect()
    }

    #[test]
    fn flattening_puts_headers_over_named_groups_and_hides_collapsed_rows() {
        let state = state_with(
            vec![
                grouped(entry("h1", "s1", "work-a"), "Work", 1),
                grouped(entry("h2", "s2", "work-b"), "Work", 1),
                grouped(entry("h3", "s3", "hidden"), "Later", 2),
                entry("h4", "s4", "loose"),
            ],
            vec![group("Work", false, &["s1", "s2"]), group("Later", true, &["s3"]), group("Empty", false, &[])],
        );
        let items = flatten_sections(&state.sidebar_sections());
        assert_eq!(shape(&items), vec!["[Work 2]", "work-a", "work-b", "[Later 1 +]", "loose"]);
        assert!(!items.iter().any(|i| matches!(i, FlatItem::GroupHeader { name, .. } if name.is_empty())));
    }

    #[test]
    fn a_group_with_no_sessions_shows_nothing_but_stays_saved() {
        let state = state_with(vec![entry("h1", "s1", "loose")], vec![group("Empty", false, &[]), group("Gone", true, &["s9"])]);
        assert_eq!(shape(&flatten_sections(&state.sidebar_sections())), vec!["loose"]);
        assert_eq!(state.groups.iter().map(|g| g.name.as_str()).collect::<Vec<_>>(), vec!["Empty", "Gone"]);
    }

    #[test]
    fn up_and_down_step_through_the_rows_shown_from_the_front_session() {
        let mut agent = entry("h3", "s3", "agent");
        agent.is_background_agent = true;
        let items = flatten_sections(&state_with(
            vec![
                grouped(entry("h1", "s1", "a"), "Work", 1),
                grouped(entry("h2", "s2", "b"), "Work", 1),
                agent,
                grouped(entry("h4", "s4", "hidden"), "Later", 2),
                entry("h5", "s5", "c"),
            ],
            vec![group("Work", false, &["s1", "s2"]), group("Later", true, &["s4"])],
        )
        .sidebar_sections());
        assert_eq!(arrow_target(&items, None, 1).as_deref(), Some("h1"), "nothing in front: Down starts at the top");
        assert_eq!(arrow_target(&items, None, -1).as_deref(), Some("h5"), "and Up at the bottom");
        assert_eq!(arrow_target(&items, Some("h1"), 1).as_deref(), Some("h2"));
        assert_eq!(arrow_target(&items, Some("h2"), 1).as_deref(), Some("h5"), "past the agent and the collapsed group");
        assert_eq!(arrow_target(&items, Some("h5"), -1).as_deref(), Some("h2"));
        assert_eq!(arrow_target(&items, Some("h5"), 1), None, "the last row stays put");
        assert_eq!(arrow_target(&items, Some("h1"), -1), None, "as does the first");
        assert_eq!(arrow_target(&items, Some("h4"), 1).as_deref(), Some("h1"), "a front session the list hides counts as none");
        assert_eq!(arrow_target(&[], None, 1), None);
    }

    #[test]
    fn item_sizes_follow_kind_and_zoom_one_for_one() {
        let items = vec![
            FlatItem::GroupHeader { name: "G".into(), count: 1, collapsed: false },
            FlatItem::SessionRow(Box::new(entry("h1", "s1", "a"))),
        ];
        let sizes = item_sizes(&items, 1.5);
        assert_eq!(sizes.len(), items.len());
        assert_eq!(sizes[0].height, px(GROUP_HEADER_HEIGHT * 1.5));
        assert_eq!(sizes[1].height, px(ROW_HEIGHT * 1.5));
    }

    #[test]
    fn sort_order_flows_through_to_the_flat_list() {
        let mut a = entry("h1", "s1", "zeta");
        a.sort_priority = 0;
        let mut b = entry("h2", "s2", "alpha");
        b.sort_priority = 3;
        let mut state = state_with(vec![a, b], vec![]);
        assert_eq!(shape(&flatten_sections(&state.sidebar_sections())), vec!["zeta", "alpha"]);
        state.handle(AppCommand::SetRowOrder(ROW_ORDER_NAME.into()));
        assert_eq!(shape(&flatten_sections(&state.sidebar_sections())), vec!["alpha", "zeta"]);
    }

    #[test]
    fn moving_a_session_rewrites_membership_by_its_group_key() {
        let mut flag = group("Work", false, &["s1"]);
        flag.unknown.insert("FutureGroupFlag".into(), serde_json::json!("blue"));
        let groups = vec![flag, group("Home", false, &["h2"])];

        let row = grouped(entry("h1", "s1", "a"), "Work", 1);
        let moved = move_to_group(&groups, &row, Some("Home")).expect("a move");
        assert_eq!(moved[0].members, Vec::<String>::new());
        assert_eq!(moved[1].members, vec!["h2", "s1"]);
        assert_eq!(moved[0].unknown["FutureGroupFlag"], serde_json::json!("blue"), "unknown keys survive");

        let fresh = entry("h9", "", "new");
        let created = move_to_group(&groups, &fresh, Some("Brand new")).expect("a new group");
        assert_eq!(created.last().map(|g| (g.name.as_str(), g.members.clone())), Some(("Brand new", vec!["h9".to_string()])));

        let by_host = grouped(entry("h2", "s2", "b"), "Home", 2);
        let ungrouped = move_to_group(&groups, &by_host, None).expect("an ungroup");
        assert!(ungrouped.iter().all(|g| g.members.iter().all(|m| m != "h2" && m != "s2")), "host key goes too");

        assert_eq!(move_to_group(&groups, &row, Some("Work")), None, "already there");
        assert_eq!(move_to_group(&groups, &entry("h3", "s3", "c"), None), None, "already ungrouped");
        assert_eq!(move_to_group(&groups, &entry("h3", "s3", "c"), Some("")), None, "empty name is ungrouped");
    }

    #[test]
    fn group_reorder_matches_the_csharp_rules() {
        let groups = vec![group("A", false, &[]), group("B", false, &[]), group("C", false, &[])];
        let names = |g: Option<Vec<SessionGroup>>| g.map(|g| g.into_iter().map(|g| g.name).collect::<Vec<_>>());
        assert_eq!(names(reorder_groups(&groups, "A", Some("C"), false)), Some(vec!["B".into(), "C".into(), "A".into()]));
        assert_eq!(names(reorder_groups(&groups, "C", Some("A"), false)), Some(vec!["C".into(), "A".into(), "B".into()]));
        assert_eq!(names(reorder_groups(&groups, "B", None, true)), Some(vec!["B".into(), "A".into(), "C".into()]));
        assert_eq!(names(reorder_groups(&groups, "B", None, false)), Some(vec!["A".into(), "C".into(), "B".into()]));
        assert_eq!(reorder_groups(&groups, "A", Some("A"), false), None);
        assert_eq!(reorder_groups(&groups, "A", None, true), None, "already first");
        assert_eq!(reorder_groups(&groups, "Z", Some("A"), false), None);
        assert_eq!(reorder_groups(&groups, "A", Some("Z"), false), None);
    }

    #[test]
    fn collapsing_and_ungrouping_touch_only_the_named_group() {
        let groups = vec![group("A", false, &["s1"]), group("B", true, &["s2"])];
        let toggled = toggle_collapsed(&groups, "A").unwrap();
        assert!(toggled[0].collapsed && toggled[1].collapsed);
        assert_eq!(toggle_collapsed(&groups, "Z"), None);
        let removed = remove_group(&groups, "A").unwrap();
        assert_eq!(removed, vec![group("B", true, &["s2"])]);
        assert_eq!(remove_group(&groups, "Z"), None);
    }

    #[test]
    fn optional_columns_show_in_saved_order_with_saved_widths() {
        let mut settings = Settings::default();
        assert!(visible_columns(&settings).is_empty(), "hidden unless saved visible");
        for key in ["Cwd", "Pid", "Version"] {
            settings.column_visible.insert(key.into(), true);
        }
        settings.column_visible.insert("LastTool".into(), false);
        settings.column_order.insert("Cwd".into(), 2);
        settings.column_width.insert("Cwd".into(), 150.0);
        settings.column_width.insert("Pid".into(), f64::NAN);
        assert_eq!(
            visible_columns(&settings),
            vec![(OptionalColumn::Cwd, 150.0), (OptionalColumn::Pid, 70.0), (OptionalColumn::Version, 84.0)]
        );
    }

    #[test]
    fn toggling_a_column_flips_one_key_and_sends_every_map_back() {
        let mut settings = Settings::default();
        settings.column_visible.insert("Pid".into(), true);
        settings.column_order.insert("Pid".into(), 5);
        settings.column_width.insert("Cwd".into(), 200.0);
        let AppCommand::UpdateColumns { visible, order, width } = toggle_column(&settings, OptionalColumn::LastTool) else {
            panic!("UpdateColumns expected");
        };
        assert_eq!(visible.get("LastTool"), Some(&true));
        assert_eq!(visible.get("Pid"), Some(&true));
        assert_eq!((order, width), (settings.column_order.clone(), settings.column_width.clone()));
        let AppCommand::UpdateColumns { visible, .. } = toggle_column(&settings, OptionalColumn::Pid) else {
            panic!("UpdateColumns expected");
        };
        assert_eq!(visible.get("Pid"), Some(&false));
    }

    #[test]
    fn cells_format_like_the_wpf_columns() {
        let mut row = entry("h1", "0b341f64-fa57-447d", "a");
        row.pid = 4242;
        row.context_tokens = 173_240;
        assert_eq!(OptionalColumn::Id.cell(&row), "0b341f64");
        assert_eq!(OptionalColumn::Pid.cell(&row), "4242");
        assert_eq!(OptionalColumn::ContextTokens.cell(&row), "173.2k");
        assert_eq!(tokens_text(0), "");
        assert_eq!(tokens_text(950), "950");
        assert_eq!(tokens_text(1_250_000), "1.2M");
    }

    #[test]
    fn glyphs_follow_the_trigger_order() {
        assert_eq!(glyph_kind("Completed", false), GlyphKind::Completed);
        assert_eq!(glyph_kind("Completed", true), GlyphKind::Unread);
        assert_eq!(glyph_kind("Working", true), GlyphKind::Working);
        assert_eq!(glyph_kind("Error", true), GlyphKind::Error);
        assert_eq!(glyph_kind("Awaiting", false), GlyphKind::Awaiting);
        assert_eq!(glyph_kind("Scheduled", false), GlyphKind::Scheduled);
        assert_eq!(glyph_kind("Hibernated", false), GlyphKind::Hibernated);
        assert_eq!(glyph_kind("Hibernated", true), GlyphKind::Unread);
        assert_eq!(glyph_kind("Idle", false), GlyphKind::Idle);
        assert_eq!(glyph_kind("whatever", false), GlyphKind::Idle);
        assert_eq!(glyph_kind("whatever", true), GlyphKind::Unread);
    }

    #[test]
    fn restart_names_the_update() {
        let mut row = entry("h1", "s1", "a");
        assert_eq!(restart_label(&row), "Restart session (resume on the installed CLI)");
        row.update_pending = true;
        row.version = "2.1.3".into();
        row.installed_version = "2.1.4".into();
        assert_eq!(restart_label(&row), "Restart to update (v2.1.3 → v2.1.4)");
    }

    #[test]
    fn a_drag_needs_both_distance_and_hold() {
        assert!(drag_meant(14.0, Duration::from_millis(180)));
        assert!(!drag_meant(13.9, Duration::from_millis(500)));
        assert!(!drag_meant(40.0, Duration::from_millis(179)));
    }

    #[test]
    fn ctrl_wheel_steps_zoom_by_a_tenth_within_bounds() {
        assert_eq!(wheel_zoom(1.0, 3.0), Some(1.1));
        assert_eq!(wheel_zoom(1.0, -3.0), Some(0.9));
        assert_eq!(wheel_zoom(1.0, 0.0), None);
        assert_eq!(wheel_zoom(crate::state::MAX_ZOOM, 1.0), None);
        assert_eq!(wheel_zoom(crate::state::MIN_ZOOM, -1.0), None);
        assert_eq!(wheel_zoom(2.45, 1.0), Some(crate::state::MAX_ZOOM));
    }

    #[test]
    fn provider_marks_match_the_wpf_pill() {
        assert_eq!(provider_glyph("Claude"), "✳");
        assert_eq!(provider_glyph("Codex"), "◆");
        assert_eq!(provider_glyph("Agy"), "◈");
        assert_eq!(provider_glyph("OpenCode"), "◇");
        assert_eq!(provider_glyph("Aeh"), "✦");
    }

    #[test]
    fn only_the_first_item_leaves_its_top_rule_to_the_app_header() {
        assert!(!draws_top_rule(0));
        assert!(draws_top_rule(1));
        assert!(draws_top_rule(40));
    }

    fn draw_sidebar(row: DesktopSessionEntry) -> (Bounds<Pixels>, Option<Bounds<Pixels>>, Option<Bounds<Pixels>>) {
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let cx = app.add_empty_window();
        let sidebar = cx.update(|window, cx| {
            let state = cx.new(|_| state_with(vec![row], vec![]));
            let sink: AppActionSink = Arc::new(|_| {});
            cx.new(|cx| SidebarView::new(state, sink, window, cx))
        });
        let area = Bounds { origin: point(px(0.), px(0.)), size: size(px(360.), px(400.)) };
        cx.draw(area.origin, area.size, |_, _| sidebar.clone().into_any_element());
        (area, cx.debug_bounds("sd-row-model"), cx.debug_bounds("sd-row-end"))
    }

    #[test]
    fn the_model_pill_sits_against_the_end_button_with_no_context_column_between() {
        let mut row = entry("h1", "s1", "a session");
        row.model_chip = "Opus 5.5".into();
        row.effort = "high".into();
        row.context_pct = 64;
        let (area, pill, end) = draw_sidebar(row);
        let (pill, end) = (pill.expect("the model pill is drawn"), end.expect("the end button's cell is drawn"));
        assert_eq!(end.right(), area.right(), "the end cell is the row's last");
        assert!(end.left() - pill.right() <= px(4.), "pill ends at {:?}, end cell starts at {:?}", pill.right(), end.left());
    }

    #[test]
    fn a_row_without_a_model_draws_no_pill() {
        let (_, pill, end) = draw_sidebar(entry("h1", "s1", "a session"));
        assert!(pill.is_none());
        assert!(end.is_some(), "the control shows the row was drawn");
    }

    type Sent = Arc<std::sync::Mutex<Vec<AppCommand>>>;

    fn recording_sink() -> (AppActionSink, Sent) {
        let sent: Sent = Arc::default();
        let into = sent.clone();
        (Arc::new(move |cmd| into.lock().unwrap().push(cmd)), sent)
    }

    fn zooms(sent: &Sent) -> Vec<f32> {
        sent.lock().unwrap().iter().filter_map(|c| if let AppCommand::SetZoom(z) = c { Some(*z) } else { None }).collect()
    }

    fn wheel(cx: &mut gpui_test::VisualTestContext, at: Point<Pixels>, lines: f32, control: bool) {
        cx.simulate_event(ScrollEvent {
            position: at,
            delta: gpui_kit::ScrollDelta::Lines(point(0., lines)),
            modifiers: gpui_kit::Modifiers { control, ..Default::default() },
            ..Default::default()
        });
    }

    #[test]
    fn ctrl_wheel_over_a_row_zooms_by_a_tenth_and_leaves_the_list_where_it_was() {
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let cx = app.add_empty_window();
        let (sink, sent) = recording_sink();
        let rows = (0..30).map(|i| entry(&format!("h{i}"), &format!("s{i}"), &format!("session {i}"))).collect();
        let sidebar = cx.update(|window, cx| {
            let state = cx.new(|_| state_with(rows, vec![]));
            cx.new(|cx| SidebarView::new(state, sink, window, cx))
        });
        cx.draw(point(px(0.), px(0.)), size(px(360.), px(400.)), |_, _| sidebar.clone().into_any_element());
        let over_a_row = point(px(120.), px(ROW_HEIGHT * 2.5));
        let offset = |cx: &mut gpui_test::VisualTestContext| sidebar.read_with(cx, |s, _| s.scroll.offset().y);
        let start = offset(cx);

        wheel(cx, over_a_row, 3.0, true);
        assert_eq!(zooms(&sent), vec![1.1], "Windows reports the wheel turned up as positive lines: that zooms in");
        wheel(cx, over_a_row, -3.0, true);
        assert_eq!(zooms(&sent), vec![1.1, 0.9]);
        assert_eq!(offset(cx), start, "the list does not scroll while zooming");

        wheel(cx, over_a_row, -3.0, false);
        assert_eq!(zooms(&sent).len(), 2, "a plain wheel is not a zoom");
        assert!(offset(cx) < start, "a plain wheel still scrolls the list");
    }

    fn frame(cx: &mut gpui_test::VisualTestContext) {
        cx.run_until_parked();
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
    }

    fn tip_shown_after_hover(cx: &mut gpui_test::VisualTestContext, at: Point<Pixels>) -> bool {
        cx.simulate_mouse_move(point(px(300.), px(380.)), None, gpui_kit::Modifiers::default());
        frame(cx);
        cx.simulate_mouse_move(at, None, gpui_kit::Modifiers::default());
        frame(cx);
        cx.executor().advance_clock(Duration::from_millis(800));
        frame(cx);
        cx.debug_bounds(TIP_SELECTOR).is_some()
    }

    fn browsed(sent: &Sent) -> Vec<String> {
        sent.lock()
            .unwrap()
            .iter()
            .filter_map(|c| if let AppCommand::BrowseSession(h) = c { Some(h.clone()) } else { None })
            .collect()
    }

    #[test]
    fn a_click_in_the_list_gives_it_the_keyboard_and_up_and_down_browse_without_taking_it_away() {
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let (sink, sent) = recording_sink();
        let rows = vec![entry("h1", "s1", "first"), entry("h2", "s2", "second")];
        let (sidebar, cx) = app.add_window_view(|window, cx| {
            let state = cx.new(|_| {
                let mut state = state_with(rows, vec![]);
                state.handle(AppCommand::CloseAllTabs);
                state
            });
            SidebarView::new(state, sink, window, cx)
        });
        frame(cx);
        cx.simulate_keystrokes("down");
        assert!(browsed(&sent).is_empty(), "keys reach the list only once it has the keyboard");

        let below_the_rows = point(px(120.), px(ROW_HEIGHT * 4.));
        cx.simulate_mouse_down(below_the_rows, MouseButton::Left, gpui_kit::Modifiers::default());
        cx.simulate_mouse_up(below_the_rows, MouseButton::Left, gpui_kit::Modifiers::default());
        frame(cx);
        let focused = cx.update(|window, cx| sidebar.read(cx).focus_handle().is_focused(window));
        assert!(focused, "a click in the list gives it the keyboard");

        cx.simulate_keystrokes("down");
        assert_eq!(browsed(&sent), vec!["h1"]);
        cx.simulate_keystrokes("up");
        assert_eq!(browsed(&sent), vec!["h1", "h2"], "with nothing in front, Up starts from the bottom");
        cx.simulate_keystrokes("ctrl-down shift-up left");
        assert_eq!(browsed(&sent).len(), 2, "only a plain Up or Down steps");
        assert!(!sent.lock().unwrap().iter().any(|c| matches!(c, AppCommand::OpenSession(_))), "browsing never asks for the keyboard");
    }

    fn hover_shows(cx: &mut gpui_test::VisualTestContext, at: Point<Pixels>, selector: &'static str) -> bool {
        tip_shown_after_hover(cx, at);
        cx.debug_bounds(selector).is_some()
    }

    #[test]
    fn the_state_glyph_the_model_pill_and_the_subagent_badge_each_explain_themselves() {
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let mut row = entry("h1", "s1", "a session");
        row.row_tooltip = "the whole row".into();
        row.state_tooltip = "Working".into();
        row.model_chip = "Opus 5.5".into();
        row.model_tooltip = "Claude Code · claude-opus-5-5".into();
        row.subagents = 2;
        row.subagent_tooltip = "2 subagents working".into();
        let (sidebar, cx) = app.add_window_view(|window, cx| {
            let state = cx.new(|_| state_with(vec![row], vec![]));
            let sink: AppActionSink = Arc::new(|_| {});
            SidebarView::new(state, sink, window, cx)
        });
        frame(cx);
        let model = cx.debug_bounds("sd-row-model").expect("the model pill is drawn").center();
        let badge = cx.debug_bounds("sd-row-subagents").expect("the badge is drawn").center();
        let glyph = point(px(20.), px(ROW_HEIGHT * 0.5));
        let name = point(px(70.), px(ROW_HEIGHT * 0.5));

        assert!(hover_shows(cx, glyph, STATE_TIP_SELECTOR), "the glyph names the state");
        assert!(cx.debug_bounds(TIP_SELECTOR).is_none(), "in place of the row's tooltip");
        assert!(hover_shows(cx, model, MODEL_TIP_SELECTOR));
        assert!(hover_shows(cx, badge, SUBAGENT_TIP_SELECTOR));
        assert!(hover_shows(cx, name, TIP_SELECTOR), "the rest of the row keeps the row's tooltip");
        assert!(cx.debug_bounds(STATE_TIP_SELECTOR).is_none());

        let press = point(px(70.), px(ROW_HEIGHT * 0.5));
        cx.simulate_mouse_down(press, MouseButton::Right, gpui_kit::Modifiers::default());
        cx.simulate_mouse_up(press, MouseButton::Right, gpui_kit::Modifiers::default());
        frame(cx);
        assert!(sidebar.read_with(cx, |s, _| s.menu_open()));
        assert!(!hover_shows(cx, glyph, STATE_TIP_SELECTOR), "no part's tooltip opens over a menu either");
    }

    fn restart_offered_disabled(can_restart: bool) -> bool {
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let mut row = entry("h1", "", "a session");
        row.can_restart = can_restart;
        let (_sidebar, cx) = app.add_window_view(|window, cx| {
            let state = cx.new(|_| state_with(vec![row], vec![]));
            let sink: AppActionSink = Arc::new(|_| {});
            SidebarView::new(state, sink, window, cx)
        });
        frame(cx);
        let press = point(px(70.), px(ROW_HEIGHT * 0.5));
        cx.simulate_mouse_down(press, MouseButton::Right, gpui_kit::Modifiers::default());
        cx.simulate_mouse_up(press, MouseButton::Right, gpui_kit::Modifiers::default());
        frame(cx);
        let Some(item) = cx.debug_bounds("sd-unavailable-Restart session (resume on the installed CLI)") else { return false };
        cx.simulate_mouse_move(item.center(), None, gpui_kit::Modifiers::default());
        frame(cx);
        cx.executor().advance_clock(Duration::from_millis(800));
        frame(cx);
        assert!(cx.debug_bounds(super::super::deck::UNAVAILABLE_TIP).is_some(), "hovering the disabled item says why");
        true
    }

    #[test]
    fn restart_is_offered_disabled_with_its_reason_until_the_session_reports_an_id() {
        assert!(restart_offered_disabled(false));
        assert!(!restart_offered_disabled(true), "a session that can restart gets the plain item");
    }

    #[test]
    fn no_row_tooltip_opens_over_an_open_context_menu() {
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let tipped = |host: &str, name: &str| {
            let mut row = entry(host, &format!("s-{host}"), name);
            row.row_tooltip = format!("tip for {name}");
            row
        };
        let rows = vec![tipped("h1", "first"), tipped("h2", "second")];
        let (sidebar, cx) = app.add_window_view(|window, cx| {
            let state = cx.new(|_| state_with(rows, vec![]));
            let sink: AppActionSink = Arc::new(|_| {});
            SidebarView::new(state, sink, window, cx)
        });
        frame(cx);
        let first = point(px(20.), px(ROW_HEIGHT * 0.5));
        let second = point(px(20.), px(ROW_HEIGHT * 1.5));
        assert!(tip_shown_after_hover(cx, first), "a row shows its tooltip when no menu is open");

        let press = point(px(120.), px(ROW_HEIGHT * 0.5));
        cx.simulate_mouse_down(press, MouseButton::Right, gpui_kit::Modifiers::default());
        cx.simulate_mouse_up(press, MouseButton::Right, gpui_kit::Modifiers::default());
        frame(cx);
        assert!(sidebar.read_with(cx, |s, _| s.menu_open()), "the row's menu is recorded as open");
        assert!(!tip_shown_after_hover(cx, first), "the row under the menu shows no tooltip");
        assert!(!tip_shown_after_hover(cx, second), "nor does any other row");

        let press = point(px(120.), px(ROW_HEIGHT * 1.5));
        cx.simulate_mouse_down(press, MouseButton::Right, gpui_kit::Modifiers::default());
        cx.simulate_mouse_up(press, MouseButton::Right, gpui_kit::Modifiers::default());
        frame(cx);
        assert!(sidebar.read_with(cx, |s, _| s.menu_open()), "the first menu going as the second opens leaves the second open");
        assert!(!tip_shown_after_hover(cx, first));

        cx.simulate_keystrokes("escape");
        frame(cx);
        assert!(!sidebar.read_with(cx, |s, _| s.menu_open()), "dismissing the menu clears it");
        assert!(tip_shown_after_hover(cx, first), "tooltips come back once the menu is gone");
    }

    #[test]
    fn the_front_row_is_kept_in_view_as_tabs_come_forward_and_a_row_in_view_stays_put() {
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let cx = app.add_empty_window();
        let rows = (0..40).map(|i| entry(&format!("h{i:02}"), &format!("s{i:02}"), &format!("session {i:02}"))).collect();
        let (state, sidebar) = cx.update(|window, cx| {
            let state = cx.new(|_| state_with(rows, vec![]));
            let sink: AppActionSink = Arc::new(|_| {});
            let sidebar = cx.new(|cx| SidebarView::new(state.clone(), sink, window, cx));
            (state, sidebar)
        });
        let area = size(px(360.), px(400.));
        let draw = |cx: &mut gpui_test::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), area, |_, _| sidebar.clone().into_any_element());
        };
        let in_view = |id: &str, cx: &mut gpui_test::VisualTestContext| {
            cx.debug_bounds(Box::leak(format!("sd-row-{id}").into_boxed_str()))
                .is_some_and(|row| row.top() >= px(0.) && row.bottom() <= area.height)
        };
        let send = |cmd: AppCommand, cx: &mut gpui_test::VisualTestContext| {
            state.update(cx, |s, cx| {
                s.handle(cmd);
                cx.notify();
            });
        };
        let offset = |cx: &mut gpui_test::VisualTestContext| sidebar.read_with(cx, |s, _| s.scroll.offset().y);

        draw(cx);
        let front = state.read_with(cx, |s, _| s.active_host_id().map(str::to_string)).expect("a tab is in front");
        assert_eq!(front, "h39", "the snapshot leaves the last row's tab in front");
        assert!(in_view("h39", cx), "the front row is in view from the first frame");
        assert!(!in_view("h05", cx), "control: row 5 is above the fold");

        send(AppCommand::ActivateTab("h05".into()), cx);
        draw(cx);
        assert!(in_view("h05", cx), "the row of the tab brought forward in the deck is scrolled into view");
        assert_eq!(sidebar.read_with(cx, |s, _| s.front.clone()), Some("h05".to_string()), "and is the highlighted row");

        let settled = offset(cx);
        assert!(in_view("h07", cx), "a neighbour is in view too");
        send(AppCommand::ActivateTab("h07".into()), cx);
        draw(cx);
        assert_eq!(offset(cx), settled, "a row already in view does not move the list");
        assert!(in_view("h07", cx));

        sidebar.update(cx, |s, _| s.scroll.base_handle().set_offset(point(px(0.), px(-1440.))));
        draw(cx);
        assert!(!in_view("h07", cx), "control: scrolled away to the bottom");
        send(AppCommand::OpenSession("h07".into()), cx);
        draw(cx);
        assert!(in_view("h07", cx), "asking for the front session again brings its row back");
    }

    #[test]
    fn a_front_session_in_a_collapsed_group_leaves_the_group_collapsed_and_the_list_still() {
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let cx = app.add_empty_window();
        let rows = (0..40)
            .map(|i| {
                let e = entry(&format!("h{i:02}"), &format!("s{i:02}"), &format!("session {i:02}"));
                if i == 5 { grouped(e, "G", 1) } else { e }
            })
            .collect();
        let (state, sidebar) = cx.update(|window, cx| {
            let state = cx.new(|_| state_with(rows, vec![group("G", true, &["s05"])]));
            let sink: AppActionSink = Arc::new(|_| {});
            let sidebar = cx.new(|cx| SidebarView::new(state.clone(), sink, window, cx));
            (state, sidebar)
        });
        let draw = |cx: &mut gpui_test::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(360.), px(400.)), |_, _| sidebar.clone().into_any_element());
        };
        let offset = |cx: &mut gpui_test::VisualTestContext| sidebar.read_with(cx, |s, _| s.scroll.offset().y);
        let collapsed = |cx: &mut gpui_test::VisualTestContext| {
            state.read_with(cx, |s, _| s.groups.iter().find(|g| g.name == "G").map(|g| g.collapsed))
        };

        draw(cx);
        let start = offset(cx);
        assert!(start < px(0.), "control: the list starts scrolled to the front row, h39");
        assert_eq!(collapsed(cx), Some(true));

        for cmd in [AppCommand::ActivateTab("h05".into()), AppCommand::OpenSession("h05".into())] {
            state.update(cx, |s, cx| {
                s.handle(cmd);
                cx.notify();
            });
            draw(cx);
            assert_eq!(state.read_with(cx, |s, _| s.active_host_id().map(str::to_string)), Some("h05".to_string()));
            assert_eq!(collapsed(cx), Some(true), "bringing its tab forward does not open the group");
            assert!(cx.debug_bounds("sd-row-h05").is_none(), "its row stays hidden");
            assert_eq!(offset(cx), start, "and the list does not move");
        }
    }

    #[test]
    fn ending_a_session_or_closing_a_tab_never_scrolls_the_sidebar_to_the_fallback_tab() {
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let cx = app.add_empty_window();
        let rows: Vec<DesktopSessionEntry> =
            (0..40).map(|i| entry(&format!("h{i:02}"), &format!("s{i:02}"), &format!("session {i:02}"))).collect();
        let (state, sidebar) = cx.update(|window, cx| {
            let mut s = state_with(rows, vec![]);
            s.handle(AppCommand::CloseOtherTabs("h39".into()));
            s.handle(AppCommand::OpenSession("h05".into()));
            let state = cx.new(|_| s);
            let sink: AppActionSink = Arc::new(|_| {});
            let sidebar = cx.new(|cx| SidebarView::new(state.clone(), sink, window, cx));
            (state, sidebar)
        });
        let area = size(px(360.), px(400.));
        let draw = |cx: &mut gpui_test::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), area, |_, _| sidebar.clone().into_any_element());
        };
        let in_view = |id: &str, cx: &mut gpui_test::VisualTestContext| {
            cx.debug_bounds(Box::leak(format!("sd-row-{id}").into_boxed_str()))
                .is_some_and(|row| row.top() >= px(0.) && row.bottom() <= area.height)
        };
        let offset = |cx: &mut gpui_test::VisualTestContext| sidebar.read_with(cx, |s, _| s.scroll.offset().y);
        let send = |cmd: AppCommand, cx: &mut gpui_test::VisualTestContext| {
            state.update(cx, |s, cx| {
                s.handle(cmd);
                cx.notify();
            });
        };

        draw(cx);
        let at_top = offset(cx);
        assert_eq!(sidebar.read_with(cx, |s, _| s.front.as_deref().map(str::to_string)), Some("h05".into()));
        assert!(in_view("h05", cx));
        assert!(!in_view("h39", cx), "control: fallback tab h39 is off-screen at the bottom");

        send(AppCommand::EndSession("h05".into()), cx);
        draw(cx);
        assert_eq!(sidebar.read_with(cx, |s, _| s.front.as_deref().map(str::to_string)), Some("h39".into()));
        assert_eq!(offset(cx), at_top, "ending the front session must not scroll the sidebar to fallback tab h39");
        assert!(!in_view("h39", cx));

        send(AppCommand::EndSession("h03".into()), cx);
        draw(cx);
        assert_eq!(offset(cx), at_top, "ending a non-front session must not scroll the sidebar");

        send(AppCommand::OpenSession("h02".into()), cx);
        draw(cx);
        let before_close = offset(cx);
        assert!(in_view("h02", cx));
        assert!(!in_view("h39", cx));
        send(AppCommand::CloseTab("h02".into()), cx);
        draw(cx);
        assert_eq!(sidebar.read_with(cx, |s, _| s.front.as_deref().map(str::to_string)), Some("h39".into()));
        assert_eq!(offset(cx), before_close, "closing a tab must not jump the sidebar to fallback tab h39");
        assert!(!in_view("h39", cx));
    }
}
