use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, Utc};
use gpui_kit::assets::IconName;
use gpui_kit::component::menu::{ContextMenuExt, PopupMenu, PopupMenuItem};
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Icon, VirtualListScrollHandle, v_virtual_list};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, DispatchPhase, Entity, FontWeight, HitboxBehavior, Hsla, MouseButton,
    Pixels, Point, ScrollEvent, SharedString, Size, Subscription, Window, canvas, div, px, relative, size, white,
};
use sd_protocol::{DesktopSessionEntry, ROW_ORDER_NAME, ROW_ORDER_STATE, SessionGroup, Settings, UsageMeterDto};

use crate::state::{AppActionSink, AppCommand, AppState, SidebarSection};
use crate::theme::{DeckPalette, MONO_FONT};

pub const ROW_HEIGHT: f32 = 46.0;
pub const GROUP_HEADER_HEIGHT: f32 = 30.0;
pub const COLUMN_BAR_HEIGHT: f32 = 34.0;
pub const ZOOM_STEP: f32 = 0.1;
pub const DRAG_MIN_DISTANCE: f32 = 14.0;
pub const DRAG_MIN_HOLD: Duration = Duration::from_millis(180);

const GLYPH_WIDTH: f32 = 40.0;
const CTX_WIDTH: f32 = 48.0;
const END_WIDTH: f32 = 44.0;
const ROW_GROUP: &str = "sd-sidebar-row";

#[derive(Clone, Debug, PartialEq)]
pub enum FlatItem {
    GroupHeader { name: String, count: usize, collapsed: bool },
    SessionRow(Box<DesktopSessionEntry>),
}

/// Ungrouped rows have no header; a collapsed group keeps its header and hides its rows.
pub fn flatten_sections(sections: &[SidebarSection<'_>]) -> Vec<FlatItem> {
    let mut items = Vec::new();
    for section in sections {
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

    pub fn header(self) -> &'static str {
        match self {
            Self::Status => "STATUS",
            Self::Pid => "PID",
            Self::Id => "ID",
            Self::ContextTokens => "CTX TOKENS",
            Self::LastTool => "LAST TOOL",
            Self::Cwd => "CWD",
            Self::Version => "VERSION",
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
        "Completed" => GlyphKind::Completed,
        _ => GlyphKind::Idle,
    }
}

pub fn context_text(percent: i32) -> String {
    if percent > 0 { format!("{percent}%") } else { String::new() }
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

pub fn footer_label(live: usize, external: usize, status: Option<&str>, connected: bool) -> String {
    match (status, connected) {
        (Some(message), _) => message.to_string(),
        (None, false) => "Disconnected".to_string(),
        (None, true) if external > 0 => format!("{live} in deck · {external} elsewhere"),
        (None, true) => format!("{live} in deck"),
    }
}

fn age_text(age: chrono::Duration) -> String {
    if age.num_hours() >= 24 {
        format!("{}d", age.num_days())
    } else if age.num_minutes() >= 60 {
        format!("{}h", age.num_hours())
    } else {
        format!("{}m", age.num_minutes().max(0))
    }
}

fn parse_utc(value: Option<&str>) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value?).ok().map(|t| t.with_timezone(&Utc))
}

/// `UsageMeter.Tooltip`, worked out when the tooltip opens so the countdown is current.
pub fn meter_tooltip(meter: &UsageMeterDto, now: DateTime<Utc>) -> String {
    let resets = parse_utc(meter.resets_at_utc.as_deref());
    let read = parse_utc(meter.read_at_utc.as_deref());
    if resets.is_none() && read.is_none() && meter.note.is_empty() && !meter.tooltip.is_empty() {
        return meter.tooltip.clone();
    }
    let mut text = format!("{} — {}% used", meter.label, meter.percent);
    if let Some(at) = resets {
        let left = at - now;
        let local = at.with_timezone(&Local);
        if left.num_seconds() <= 0 {
            text.push_str("\nResetting now");
        } else if left.num_hours() < 24 {
            text.push_str(&format!(
                "\nResets in {}h {}m ({})",
                left.num_hours(),
                left.num_minutes() % 60,
                local.format("%-I:%M %p")
            ));
        } else {
            text.push_str(&format!(
                "\nResets in {}d {}h ({})",
                left.num_days(),
                left.num_hours() % 24,
                local.format("%a %-I:%M %p")
            ));
        }
    }
    if !meter.note.is_empty() {
        text.push('\n');
        text.push_str(&meter.note);
    }
    if let Some(at) = read {
        text.push_str(&format!("\nAs of your last Codex turn, {} ago", age_text(now - at)));
    }
    text
}

/// A twitch on a click is not a drag: the pointer must travel well past a click's wobble and the
/// button must have been held a moment, or the drop moves sessions between groups unasked.
pub fn drag_meant(distance: f32, held: Duration) -> bool {
    distance >= DRAG_MIN_DISTANCE && held >= DRAG_MIN_HOLD
}

pub fn wheel_zoom(zoom: f32, delta_y: f32) -> Option<f32> {
    if delta_y == 0.0 || !delta_y.is_finite() {
        return None;
    }
    let step = if delta_y > 0.0 { ZOOM_STEP } else { -ZOOM_STEP };
    let next = (crate::state::clamp_zoom(zoom + step) * 100.0).round() / 100.0;
    ((next - zoom).abs() > f32::EPSILON).then_some(next)
}

fn severity_color(severity: &str, p: &DeckPalette, text: bool) -> Hsla {
    match severity {
        "critical" => p.red,
        "warning" => p.amber,
        _ if text => p.fg,
        _ => p.bar,
    }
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
    } else {
        menu.item(PopupMenuItem::new("End session").on_click(send(sink, AppCommand::EndSession(host.clone()))))
            .item(
                PopupMenuItem::new(restart_label(&row))
                    .disabled(!row.can_restart)
                    .on_click(send(sink, AppCommand::RestartSession(host.clone()))),
            )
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
    menu.submenu("Group", window, cx, move |sub, _window, cx| group_submenu(sub, &sub_state, &sub_sink, &sub_host, cx))
        .item(PopupMenuItem::new("Copy session id").on_click(send(sink, AppCommand::CopyText(row.session_id.clone()))))
        .item(PopupMenuItem::new("Copy folder").on_click(send(sink, AppCommand::CopyText(row.cwd.clone()))))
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
    sub = sub.item(PopupMenuItem::new("New group…").on_click(send(sink, AppCommand::OpenNewGroupPrompt)));
    if !current.is_empty() {
        sub = sub.item(PopupMenuItem::new("Remove from group").on_click(move_on_click(state, sink, host_id, None)));
    }
    sub
}

fn group_menu(menu: PopupMenu, state: &Entity<AppState>, sink: &AppActionSink, name: &str) -> PopupMenu {
    let (state, ungroup_sink, ungroup_name) = (state.clone(), sink.clone(), name.to_string());
    menu.item(PopupMenuItem::new("Rename…").on_click(send(sink, AppCommand::OpenRenameGroupPrompt(name.to_string()))))
        .item(PopupMenuItem::new("Ungroup (keep the sessions)").on_click(move |_, _, cx| {
            if let Some(groups) = remove_group(&state.read(cx).groups, &ungroup_name) {
                ungroup_sink(AppCommand::UpdateGroups(groups));
            }
        }))
}

fn column_menu(menu: PopupMenu, state: &Entity<AppState>, sink: &AppActionSink, cx: &mut Context<PopupMenu>) -> PopupMenu {
    let s = state.read(cx);
    let by_name = s.is_name_order();
    let shown: Vec<bool> = OptionalColumn::ALL.iter().map(|c| is_column_visible(&s.settings, *c)).collect();
    let mut menu = menu.item(PopupMenuItem::label("Columns"));
    for (column, visible) in OptionalColumn::ALL.into_iter().zip(shown) {
        let (state, sink) = (state.clone(), sink.clone());
        menu = menu.item(PopupMenuItem::new(column.label()).checked(visible).on_click(move |_, _, cx| {
            sink(toggle_column(&state.read(cx).settings, column));
        }));
    }
    menu.separator()
        .item(PopupMenuItem::label("Sort rows"))
        .item(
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

type Press = (Point<Pixels>, Instant);

pub struct SidebarView {
    state: Entity<AppState>,
    sink: AppActionSink,
    items: Rc<Vec<FlatItem>>,
    sizes: Rc<Vec<Size<Pixels>>>,
    columns: Rc<Vec<(OptionalColumn, f32)>>,
    front: Option<String>,
    zoom: f32,
    scroll: VirtualListScrollHandle,
    press: Rc<Cell<Option<Press>>>,
    end_armed: Rc<RefCell<Option<String>>>,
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
            zoom: 1.0,
            scroll: VirtualListScrollHandle::new(),
            press: Rc::default(),
            end_armed: Rc::default(),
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

    /// The list is flattened once per state change, not per frame, so scrolling stays O(viewport).
    fn rebuild(&mut self, cx: &App) {
        let s = self.state.read(cx);
        let items = flatten_sections(&s.sidebar_sections());
        self.zoom = s.zoom;
        self.sizes = Rc::new(item_sizes(&items, s.zoom));
        self.columns = Rc::new(visible_columns(&s.settings));
        self.front = s.active_host_id().map(str::to_string);
        self.items = Rc::new(items);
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
        match items.get(ix) {
            Some(FlatItem::GroupHeader { name, count, collapsed }) => self.render_group_header(name, *count, *collapsed, &p, cx),
            Some(FlatItem::SessionRow(row)) => self.render_row(row, &p, cx),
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
            .border_t_1()
            .border_color(p.border2)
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
            .context_menu(move |menu, _, _| group_menu(menu, &menu_state, &menu_sink, &menu_name))
            .into_any_element()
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
            GlyphKind::Scheduled => {
                dot.border_2().border_color(p.blue).child(div().size(self.z(6.)).rounded_full().bg(p.blue))
            }
        };
        div()
            .relative()
            .h_full()
            .w(self.z(GLYPH_WIDTH))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .when(is_front, |d| d.child(div().absolute().left_0().top_0().bottom_0().w(px(3.)).bg(p.blue)))
            .child(glyph)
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
                        .border_color(p.border2)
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
                    .text_color(if row.is_unread { p.unread } else { p.fg })
                    .when(row.is_unread, |d| d.font_weight(FontWeight::SEMIBOLD))
                    .child(row.name.clone()),
            )
            .when(row.subagents > 0, |d| {
                d.child(
                    pill(8.)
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
                d.child(
                    pill(4.)
                        .bg(p.track_bg)
                        .border_1()
                        .border_color(p.border2)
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
        let (armed_down, armed_up) = (self.end_armed.clone(), self.end_armed.clone());
        let (down_host, sink) = (host.clone(), self.sink.clone());
        let red = p.red;
        div().w(self.z(END_WIDTH)).h_full().flex_none().flex().items_center().justify_center().child(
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
                .tooltip(move |window, cx| {
                    Tooltip::new(if exited { "Session ended — remove" } else { "End this session" }).build(window, cx)
                })
                // Handled on press and release, not click: the row's own click and drag must never see it,
                // and a release that ends some other drag over the button must not end this session.
                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                    *armed_down.borrow_mut() = Some(down_host.clone());
                    cx.stop_propagation();
                })
                .on_mouse_up(MouseButton::Left, move |_, _, cx| {
                    if armed_up.borrow_mut().take().as_deref() == Some(host.as_str()) {
                        sink(if exited { AppCommand::RemoveSession(host.clone()) } else { AppCommand::EndSession(host.clone()) });
                        cx.stop_propagation();
                    }
                }),
        )
    }

    fn render_row(&self, row: &DesktopSessionEntry, p: &DeckPalette, cx: &mut Context<Self>) -> AnyElement {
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
        let mut el = div()
            .id(SharedString::from(format!("sd-row-{}", row.host_id)))
            .group(ROW_GROUP)
            .h(self.z(ROW_HEIGHT))
            .w_full()
            .flex()
            .items_center()
            .border_t_1()
            .border_color(p.border2)
            .cursor_pointer()
            .when_some(tint, |d, c| d.bg(c))
            .hover(move |s| s.bg(hover))
            .child(self.render_glyph(row, is_front, &p))
            .child(self.render_session_cell(row, &p))
            .child(
                div()
                    .w(self.z(CTX_WIDTH))
                    .flex_none()
                    .flex()
                    .justify_end()
                    .font_family(MONO_FONT)
                    .text_size(self.z(13.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.context_color(row.context_pct))
                    .child(context_text(row.context_pct)),
            )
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
        if !row.row_tooltip.is_empty() {
            let tip = SharedString::from(row.row_tooltip.clone());
            el = el.tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx));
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
            .context_menu(move |menu, window, cx| row_menu(menu, &menu_state, &menu_sink, &menu_host, window, cx))
            .into_any_element()
    }

    fn render_column_bar(&self, p: &DeckPalette) -> impl IntoElement {
        let (menu_state, menu_sink) = (self.state.clone(), self.sink.clone());
        let label = |text: &'static str| div().text_size(self.z(10.)).font_weight(FontWeight::SEMIBOLD).child(text);
        div()
            .id("sd-sidebar-columns")
            .h(self.z(COLUMN_BAR_HEIGHT))
            .w_full()
            .flex_none()
            .flex()
            .items_center()
            .border_b_1()
            .border_color(p.border)
            .text_color(p.fg3)
            .child(div().w(self.z(GLYPH_WIDTH)).flex_none())
            .child(div().flex_1().min_w_0().child(label("SESSION")))
            .child(div().w(self.z(CTX_WIDTH)).flex_none().flex().justify_end().child(label("CONTEXT")))
            .child(div().w(self.z(END_WIDTH)).flex_none())
            .children(self.columns.iter().map(|(column, width)| {
                div().w(self.z(*width)).flex_none().px(self.z(6.)).truncate().child(label(column.header()))
            }))
            .context_menu(move |menu, _, cx| column_menu(menu, &menu_state, &menu_sink, cx))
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

    fn render_footer(&self, s: &AppState, p: &DeckPalette) -> impl IntoElement {
        let usage = &s.usage;
        let warn = s.status_message.is_some() || !s.daemon_connected;
        let label = footer_label(s.live_count(), s.external_count, s.status_message.as_deref(), s.daemon_connected);
        let account = if usage.email.is_empty() { usage.organization.clone() } else { usage.email.clone() };
        let meters = usage.meters.clone();
        let bar = || {
            div()
                .w_full()
                .flex()
                .items_center()
                .px(self.z(18.))
                .bg(p.titlebar_bg)
                .border_t_1()
                .border_color(p.border2)
                .text_size(self.z(11.5))
                .text_color(p.fg3)
        };
        div()
            .flex_none()
            .flex()
            .flex_col()
            .child(
                bar()
                    .py(self.z(9.))
                    .child(div().flex_none().mr(self.z(12.)).when(warn, |d| d.text_color(p.amber)).child(label))
                    .child(div().flex_1().min_w_0().flex().justify_end().truncate().child(account))
                    .when(!usage.state_label.is_empty(), |d| {
                        d.child(
                            div()
                                .flex_none()
                                .ml(self.z(6.))
                                .when(usage.is_stale, |d| d.text_color(p.amber))
                                .child(usage.state_label.clone()),
                        )
                    }),
            )
            .when(!meters.is_empty(), |d| {
                d.child(bar().py(self.z(7.)).children(meters.into_iter().enumerate().map(|(i, meter)| {
                    let fill = severity_color(&meter.severity, p, false);
                    let ink = severity_color(&meter.severity, p, true);
                    let fraction = meter.percent.clamp(0, 100) as f32 / 100.0;
                    let (label, percent) = (meter.label.clone(), format!("{}%", meter.percent));
                    div()
                        .id(SharedString::from(format!("sd-meter-{i}")))
                        .relative()
                        .flex_1()
                        .min_w(self.z(72.))
                        .h(self.z(21.))
                        .mx(self.z(3.))
                        .rounded(self.z(10.))
                        .overflow_hidden()
                        .bg(p.track_bg)
                        .child(
                            div()
                                .absolute()
                                .top_0()
                                .left_0()
                                .h_full()
                                .w(relative(fraction))
                                .rounded(self.z(10.))
                                .bg(Hsla { a: 0.32, ..fill }),
                        )
                        .child(
                            div()
                                .relative()
                                .size_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .gap(self.z(5.))
                                .text_size(self.z(11.))
                                .child(div().text_color(p.fg2).child(label))
                                .child(div().font_weight(FontWeight::SEMIBOLD).text_color(ink).child(percent)),
                        )
                        .tooltip(move |window, cx| Tooltip::new(meter_tooltip(&meter, Utc::now())).build(window, cx))
                })))
            })
    }
}

impl Render for SidebarView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = DeckPalette::get(cx);
        let state = self.state.clone();
        let s = state.read(cx);
        let empty = s.sessions.is_empty() && s.groups.is_empty();
        let detail = match (&s.status_message, s.daemon_connected) {
            (Some(message), _) => message.clone(),
            (None, true) => "No live sessions".to_string(),
            (None, false) => "Waiting for the Session Deck service".to_string(),
        };
        let footer = self.render_footer(s, &p);
        let list = div().relative().flex_1().min_h_0().w_full();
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
        };
        div()
            .id("sd-sidebar")
            .size_full()
            .flex()
            .flex_col()
            .bg(p.sidebar_bg)
            .text_color(p.fg)
            .child(self.render_column_bar(&p))
            .child(list.child(self.render_zoom_layer()))
            .child(footer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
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
        assert_eq!(shape(&items), vec!["[Work 2]", "work-a", "work-b", "[Later 1 +]", "loose", "[Empty 0]"]);
        assert!(!items.iter().any(|i| matches!(i, FlatItem::GroupHeader { name, .. } if name.is_empty())));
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
        assert_eq!(context_text(0), "");
        assert_eq!(context_text(42), "42%");
    }

    #[test]
    fn glyphs_follow_the_trigger_order() {
        assert_eq!(glyph_kind("Completed", false), GlyphKind::Completed);
        assert_eq!(glyph_kind("Completed", true), GlyphKind::Unread);
        assert_eq!(glyph_kind("Working", true), GlyphKind::Working);
        assert_eq!(glyph_kind("Error", true), GlyphKind::Error);
        assert_eq!(glyph_kind("Awaiting", false), GlyphKind::Awaiting);
        assert_eq!(glyph_kind("Scheduled", false), GlyphKind::Scheduled);
        assert_eq!(glyph_kind("Idle", false), GlyphKind::Idle);
        assert_eq!(glyph_kind("whatever", false), GlyphKind::Idle);
        assert_eq!(glyph_kind("whatever", true), GlyphKind::Unread);
    }

    #[test]
    fn restart_names_the_update_and_footer_counts_sessions() {
        let mut row = entry("h1", "s1", "a");
        assert_eq!(restart_label(&row), "Restart session (resume on the installed CLI)");
        row.update_pending = true;
        row.version = "2.1.3".into();
        row.installed_version = "2.1.4".into();
        assert_eq!(restart_label(&row), "Restart to update (v2.1.3 → v2.1.4)");

        assert_eq!(footer_label(3, 0, None, true), "3 in deck");
        assert_eq!(footer_label(3, 2, None, true), "3 in deck · 2 elsewhere");
        assert_eq!(footer_label(3, 2, None, false), "Disconnected");
        assert_eq!(footer_label(3, 2, Some("restart: busy"), true), "restart: busy");
    }

    #[test]
    fn meter_tooltips_count_down_from_the_reset_time() {
        let now = Utc.with_ymd_and_hms(2026, 12, 18, 8, 45, 0).unwrap();
        let mut meter = UsageMeterDto {
            label: "5h".into(),
            percent: 42,
            resets_at_utc: Some("2026-12-18T11:00:00Z".into()),
            tooltip: "stale text".into(),
            ..Default::default()
        };
        let text = meter_tooltip(&meter, now);
        assert!(text.starts_with("5h — 42% used\nResets in 2h 15m ("), "{text}");

        meter.resets_at_utc = Some("2026-12-21T12:00:00Z".into());
        assert!(meter_tooltip(&meter, now).contains("\nResets in 3d 3h ("));
        meter.resets_at_utc = Some("2026-12-18T08:00:00Z".into());
        assert!(meter_tooltip(&meter, now).ends_with("\nResetting now"));

        meter.resets_at_utc = None;
        meter.note = "Codex Plus plan".into();
        meter.read_at_utc = Some("2026-12-18T06:30:00Z".into());
        assert_eq!(meter_tooltip(&meter, now), "5h — 42% used\nCodex Plus plan\nAs of your last Codex turn, 2h ago");

        let bare = UsageMeterDto { label: "x".into(), tooltip: "from the service".into(), ..Default::default() };
        assert_eq!(meter_tooltip(&bare, now), "from the service");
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
    }
}
