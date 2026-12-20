use std::ops::Range;
use std::sync::Arc;
use std::time::Instant;

use gpui_kit::{
    App, BorderStyle, Bounds, Context, Corners, CursorStyle, DispatchPhase, Edges, Element,
    ElementId, ElementInputHandler, Entity, EntityInputHandler, FocusHandle, Focusable, Font,
    FontFallbacks, FontStyle, FontWeight, Global, GlobalElementId, Hitbox, HitboxBehavior, Hsla,
    InspectorElementId, InteractiveElement, IntoElement, KeyBinding, KeyDownEvent, LayoutId,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, NoAction, ParentElement, Pixels,
    Point, Render, ScrollDelta, ScrollEvent, ShapedLine, SharedString, StrikethroughStyle, Style,
    Styled, Task, TextAlign, TextRun, UTF16Selection, UnderlineStyle, Window, div, fill, font,
    point, px, quad, relative, size,
};

use crate::grid::{
    CursorShape, LinkSpan, MouseButtonKind, MouseMods, MouseReportKind, RenderSnapshot,
    SelectionType, Side, TerminalEmulator, UnderlineKind, WheelAction, mouse_report, wheel_action,
};
use crate::keys::{
    self, KeyInput, KeyModes, PASTE_FALLBACK, TerminalKeyAction, encode_key, encode_paste,
};
use crate::palette::{TerminalScheme, hsla_rgba};

pub const KEY_CONTEXT: &str = "Terminal";

/// deck.html insets xterm by `padding: 6px 0 0 8px`, and the fit addon keeps 14 px for the scrollbar.
const PAD_LEFT: f32 = 8.0;
const PAD_TOP: f32 = 6.0;
const SCROLLBAR_GUTTER: f32 = 14.0;
const CURSOR_BAR_WIDTH: f32 = 2.0;
const FALLBACK_FONTS: [&str; 3] = ["Cascadia Code", "Cascadia Mono", "Consolas"];

pub enum PasteContent {
    Text(String),
    NonTextImage,
    Empty,
}

#[derive(Clone)]
pub struct TerminalCallbacks {
    pub on_input: Arc<dyn Fn(Vec<u8>) + Send + Sync>,
    pub on_resize: Arc<dyn Fn(u16, u16) + Send + Sync>,
    pub on_copy: Arc<dyn Fn(String) + Send + Sync>,
    pub on_paste_request: Arc<dyn Fn() -> PasteContent + Send + Sync>,
    pub on_open_link: Arc<dyn Fn(String) + Send + Sync>,
    pub on_list_key: Arc<dyn Fn(&str) + Send + Sync>,
    pub on_title: Arc<dyn Fn(String) + Send + Sync>,
    /// Ctrl+wheel: `1` for the wheel turned up (bigger), `-1` for down. Without it Ctrl+wheel scrolls like a wheel.
    pub on_zoom: Option<Arc<dyn Fn(i32) + Send + Sync>>,
}

impl Default for TerminalCallbacks {
    fn default() -> Self {
        Self {
            on_input: Arc::new(|_| {}),
            on_resize: Arc::new(|_, _| {}),
            on_copy: Arc::new(|_| {}),
            on_paste_request: Arc::new(|| PasteContent::Empty),
            on_open_link: Arc::new(|_| {}),
            on_list_key: Arc::new(|_| {}),
            on_title: Arc::new(|_| {}),
            on_zoom: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TerminalLook {
    pub font_family: String,
    pub font_size_pt: f32,
    pub scheme: TerminalScheme,
}

impl Default for TerminalLook {
    fn default() -> Self {
        Self {
            font_family: "CaskaydiaCove NF".into(),
            font_size_pt: 12.0,
            scheme: TerminalScheme::Campbell,
        }
    }
}

impl TerminalLook {
    /// deck.html's `Math.round(size * 96 / 72)`.
    pub fn font_size_px(&self) -> f32 {
        (self.font_size_pt * 96.0 / 72.0).round()
    }

    fn font(&self, bold: bool, italic: bool) -> Font {
        let mut f = font(SharedString::from(self.font_family.clone()));
        f.fallbacks = Some(FontFallbacks::from_fonts(
            FALLBACK_FONTS.iter().map(|s| s.to_string()).collect(),
        ));
        if bold {
            f.weight = FontWeight::BOLD;
        }
        if italic {
            f.style = FontStyle::Italic;
        }
        f
    }
}

/// Where the grid sits on screen and how big a cell is, as last laid out.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Geometry {
    origin: Point<Pixels>,
    cell_width: Pixels,
    line_height: Pixels,
    cols: usize,
    rows: usize,
}

impl Geometry {
    /// The cell under a point, clamped into the grid, and which half of it the point is in.
    fn cell_at(&self, position: Point<Pixels>) -> (usize, usize, Side) {
        let x = f32::from(position.x - self.origin.x).max(0.0);
        let y = f32::from(position.y - self.origin.y).max(0.0);
        let cw = f32::from(self.cell_width).max(1.0);
        let lh = f32::from(self.line_height).max(1.0);
        let col_f = x / cw;
        let col = (col_f as usize).min(self.cols.saturating_sub(1));
        let row = ((y / lh) as usize).min(self.rows.saturating_sub(1));
        let side = if col_f - col as f32 >= 0.5 {
            Side::Right
        } else {
            Side::Left
        };
        (col, row, side)
    }

    fn cell_bounds(&self, col: usize, row: usize, cells: usize) -> Bounds<Pixels> {
        Bounds::new(
            point(
                self.origin.x + self.cell_width * col as f32,
                self.origin.y + self.line_height * row as f32,
            ),
            size(self.cell_width * cells as f32, self.line_height),
        )
    }
}

struct Drag {
    col: usize,
    row: usize,
    side: Side,
    moved: bool,
    link: Option<String>,
}

#[derive(Default)]
struct KeysBound;

impl Global for KeysBound {}

/// gpui-base's `Root` binds `tab`, `shift-tab` and `ctrl-c`; inside a terminal those keys belong to the program,
/// so a `NoAction` in the deeper `Terminal` context lets them through to the key handler.
fn bind_terminal_keys(cx: &mut App) {
    if cx.has_global::<KeysBound>() {
        return;
    }
    cx.set_global(KeysBound);
    cx.bind_keys([
        KeyBinding::new("tab", NoAction, Some(KEY_CONTEXT)),
        KeyBinding::new("shift-tab", NoAction, Some(KEY_CONTEXT)),
        KeyBinding::new("ctrl-c", NoAction, Some(KEY_CONTEXT)),
    ]);
}

pub struct TerminalView {
    emulator: TerminalEmulator,
    callbacks: TerminalCallbacks,
    look: TerminalLook,
    focus_handle: FocusHandle,
    exited: Option<i32>,
    geometry: Option<Geometry>,
    reported_size: Option<(usize, usize)>,
    drag: Option<Drag>,
    reporting_mouse: Option<MouseButtonKind>,
    last_motion_cell: Option<(usize, usize)>,
    hovered_link: Option<(LinkSpan, String)>,
    wheel_remainder: f32,
    marked_text: Option<String>,
    sync_task: Option<Task<()>>,
}

impl TerminalView {
    pub fn new(callbacks: TerminalCallbacks, look: TerminalLook, cx: &mut Context<Self>) -> Self {
        bind_terminal_keys(cx);
        let mut emulator = TerminalEmulator::new(80, 24);
        emulator.set_palette(look.scheme.palette());
        Self {
            emulator,
            callbacks,
            look,
            focus_handle: cx.focus_handle(),
            exited: None,
            geometry: None,
            reported_size: None,
            drag: None,
            reporting_mouse: None,
            last_motion_cell: None,
            hovered_link: None,
            wheel_remainder: 0.0,
            marked_text: None,
            sync_task: None,
        }
    }

    pub fn emulator(&self) -> &TerminalEmulator {
        &self.emulator
    }

    pub fn look(&self) -> &TerminalLook {
        &self.look
    }

    pub fn exit_code(&self) -> Option<i32> {
        self.exited
    }

    pub fn is_exited(&self) -> bool {
        self.exited.is_some()
    }

    pub fn paste_from_outside(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.exited.is_some() {
            return false;
        }
        window.focus(&self.focus_handle, cx);
        self.request_paste();
        cx.notify();
        true
    }

    pub fn feed_bytes(&mut self, bytes: &[u8], cx: &mut Context<Self>) {
        self.emulator.feed_bytes(bytes);
        self.after_feed(cx);
    }

    fn after_feed(&mut self, cx: &mut Context<Self>) {
        for reply in self.emulator.take_pty_replies() {
            (self.callbacks.on_input)(reply);
        }
        if let Some(title) = self.emulator.take_title_change() {
            (self.callbacks.on_title)(title.unwrap_or_default());
        }
        self.emulator.take_bell();
        self.schedule_sync_flush(cx);
        cx.notify();
    }

    /// A synchronized update left open is let go at its deadline, or its last frame would never be drawn.
    fn schedule_sync_flush(&mut self, cx: &mut Context<Self>) {
        let Some(deadline) = self.emulator.sync_deadline() else {
            self.sync_task = None;
            return;
        };
        if self.sync_task.is_some() {
            return;
        }
        let wait = deadline.saturating_duration_since(Instant::now());
        self.sync_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            this.update(cx, |view, cx| {
                view.sync_task = None;
                view.emulator.flush_sync_if_due(Instant::now());
                view.after_feed(cx);
            })
            .ok();
        }));
    }

    /// The host's snapshot frame: `reset` starts the screen over before the replay (deck.html resets unless the
    /// snapshot continues exactly where the pane left off). The snapshot's title is the caller's to pass on, as in
    /// deck.html, so a reset reports none. The pane's own size is reported again afterwards.
    pub fn apply_snapshot(&mut self, reset: bool, cols: u16, rows: u16, cx: &mut Context<Self>) {
        if reset {
            self.emulator.reset();
            self.exited = None;
            self.drag = None;
            self.hovered_link = None;
            self.emulator.take_title_change();
        }
        if cols > 0 && rows > 0 {
            self.emulator.resize(cols as usize, rows as usize);
        }
        self.reported_size = None;
        cx.notify();
    }

    pub fn set_exited(&mut self, code: i32, cx: &mut Context<Self>) {
        self.exited = Some(code);
        let banner = format!("\r\n\x1b[90m[process exited with code {code}]\x1b[0m\r\n");
        self.emulator.feed_bytes(banner.as_bytes());
        self.emulator.take_pty_replies();
        cx.notify();
    }

    pub fn set_look(&mut self, look: TerminalLook, cx: &mut Context<Self>) {
        if self.look == look {
            return;
        }
        self.emulator.set_palette(look.scheme.palette());
        self.look = look;
        cx.notify();
    }

    pub fn set_callbacks(&mut self, callbacks: TerminalCallbacks) {
        self.callbacks = callbacks;
    }

    /// Pastes text as xterm.js's `paste()` does: CR line breaks, bracketed when the program asked for it.
    pub fn paste_text(&mut self, text: &str) {
        let bytes = encode_paste(text, self.emulator.bracketed_paste());
        self.send_input(bytes);
    }

    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        window.focus(&self.focus_handle, cx);
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus_handle.clone()
    }

    fn send_input(&mut self, bytes: Vec<u8>) {
        if bytes.is_empty() || self.exited.is_some() {
            return;
        }
        self.emulator.scroll_to_bottom();
        (self.callbacks.on_input)(bytes);
    }

    /// deck.html: text on the clipboard is pasted; anything else is a bare Ctrl+V so the CLI reads the image itself.
    fn request_paste(&mut self) {
        match (self.callbacks.on_paste_request)() {
            PasteContent::Text(text) if !text.is_empty() => self.paste_text(&text),
            _ => self.send_input(vec![PASTE_FALLBACK]),
        }
    }

    fn copy_selection(&mut self) -> bool {
        let Some(text) = self.emulator.selected_text() else {
            return false;
        };
        (self.callbacks.on_copy)(text);
        self.emulator.clear_selection();
        true
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let stroke = &event.keystroke;
        let input = KeyInput {
            key: &stroke.key,
            key_char: stroke.key_char.as_deref(),
            ctrl: stroke.modifiers.control,
            alt: stroke.modifiers.alt,
            shift: stroke.modifiers.shift,
            meta: stroke.modifiers.platform,
        };
        // An `Ignored` key is left to propagate: a handled WM_SYSKEYDOWN never reaches DefWindowProc, so consuming
        // Alt+F4 would keep the window open.
        // Printable text arrives through the input handler (WM_CHAR, IME, dictation); handling it here too would
        // type it twice, since a handled key down suppresses WM_CHAR.
        if keys::is_text_input(&input) {
            return;
        }
        let modes = KeyModes {
            has_selection: self.emulator.has_selection(),
            app_cursor: self.emulator.app_cursor(),
        };
        match encode_key(&input, modes) {
            TerminalKeyAction::WriteBytes(bytes) => self.send_input(bytes),
            TerminalKeyAction::CopySelection => {
                self.copy_selection();
            }
            TerminalKeyAction::RequestPaste => self.request_paste(),
            TerminalKeyAction::ListKey(key) => (self.callbacks.on_list_key)(&key),
            TerminalKeyAction::ScrollPages(pages) => {
                let lines = (self.emulator.rows() as i32 - 1).max(1);
                self.emulator.scroll_lines(pages * lines);
            }
            TerminalKeyAction::Ignored => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn sync_geometry(&mut self, geometry: Geometry, cell_px: (u16, u16)) {
        self.geometry = Some(geometry);
        self.emulator.set_cell_size(cell_px.0, cell_px.1);
        self.emulator.resize(geometry.cols, geometry.rows);
        let now = (self.emulator.cols(), self.emulator.rows());
        if self.reported_size != Some(now) {
            self.reported_size = Some(now);
            (self.callbacks.on_resize)(now.0 as u16, now.1 as u16);
        }
    }

    fn mouse_mods(modifiers: &gpui_kit::Modifiers) -> MouseMods {
        MouseMods {
            shift: modifiers.shift,
            alt: modifiers.alt,
            ctrl: modifiers.control,
        }
    }

    fn button_kind(button: MouseButton) -> Option<MouseButtonKind> {
        match button {
            MouseButton::Left => Some(MouseButtonKind::Left),
            MouseButton::Middle => Some(MouseButtonKind::Middle),
            MouseButton::Right => Some(MouseButtonKind::Right),
            _ => None,
        }
    }

    /// xterm.js gives mouse events to a program that asked for them, unless Shift is held to select instead.
    fn reports_mouse(&self, shift: bool) -> bool {
        self.emulator.mouse_mode() && !shift && self.exited.is_none()
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(geometry) = self.geometry else {
            return;
        };
        window.focus(&self.focus_handle, cx);
        let (col, row, side) = geometry.cell_at(event.position);

        if event.button == MouseButton::Right {
            if !self.copy_selection() {
                self.request_paste();
            }
            cx.notify();
            return;
        }

        if self.reports_mouse(event.modifiers.shift)
            && let Some(kind) = Self::button_kind(event.button)
        {
            let mode = self.emulator.mode();
            if let Some(bytes) = mouse_report(
                mode,
                MouseReportKind::Press(kind),
                col,
                row,
                Self::mouse_mods(&event.modifiers),
            ) {
                self.reporting_mouse = Some(kind);
                self.last_motion_cell = Some((col, row));
                (self.callbacks.on_input)(bytes);
            }
            return;
        }

        if event.button != MouseButton::Left {
            return;
        }

        let link = self.emulator.link_at(col, row).map(|(_, _, uri)| uri);
        if event.modifiers.control
            && let Some(uri) = link
        {
            (self.callbacks.on_open_link)(uri);
            return;
        }

        match event.click_count {
            2 => {
                self.emulator
                    .start_selection(col, row, SelectionType::Semantic);
                self.emulator.update_selection(col, row);
                self.drag = Some(Drag {
                    col,
                    row,
                    side,
                    moved: true,
                    link: None,
                });
            }
            n if n >= 3 => {
                self.emulator
                    .start_selection(col, row, SelectionType::Lines);
                self.emulator.update_selection(col, row);
                self.drag = Some(Drag {
                    col,
                    row,
                    side,
                    moved: true,
                    link: None,
                });
            }
            _ if event.modifiers.shift && self.emulator.has_selection() => {
                self.emulator.update_selection_side(col, row, side);
                self.drag = Some(Drag {
                    col,
                    row,
                    side,
                    moved: true,
                    link: None,
                });
            }
            _ => {
                self.emulator.clear_selection();
                self.drag = Some(Drag {
                    col,
                    row,
                    side,
                    moved: false,
                    link,
                });
            }
        }
        cx.notify();
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, hovered: bool, cx: &mut Context<Self>) {
        let Some(geometry) = self.geometry else {
            return;
        };
        let (col, row, side) = geometry.cell_at(event.position);

        if let Some(kind) = self.reporting_mouse {
            if self.last_motion_cell.replace((col, row)) == Some((col, row)) {
                return;
            }
            let mode = self.emulator.mode();
            if let Some(bytes) = mouse_report(
                mode,
                MouseReportKind::Drag(kind),
                col,
                row,
                Self::mouse_mods(&event.modifiers),
            ) {
                (self.callbacks.on_input)(bytes);
            }
            return;
        }

        if event.pressed_button == Some(MouseButton::Left)
            && let Some(drag) = self.drag.as_mut()
        {
            if !drag.moved {
                if (drag.col, drag.row, drag.side) == (col, row, side) {
                    return;
                }
                drag.moved = true;
                drag.link = None;
                let (c, r, s) = (drag.col, drag.row, drag.side);
                self.emulator
                    .start_selection_side(c, r, s, SelectionType::Simple);
            }
            self.emulator.update_selection_side(col, row, side);
            cx.notify();
            return;
        }

        if hovered && event.pressed_button.is_none() && self.reports_mouse(event.modifiers.shift) {
            let mode = self.emulator.mode();
            let moved_cell = self.last_motion_cell.replace((col, row)) != Some((col, row));
            if moved_cell
                && let Some(bytes) = mouse_report(
                    mode,
                    MouseReportKind::Move,
                    col,
                    row,
                    Self::mouse_mods(&event.modifiers),
                )
            {
                (self.callbacks.on_input)(bytes);
            }
        }

        let hover = if hovered {
            self.emulator.link_at(col, row).map(|(start, end, uri)| {
                (
                    LinkSpan {
                        row,
                        start_col: start,
                        end_col: end,
                    },
                    uri,
                )
            })
        } else {
            None
        };
        if hover.as_ref().map(|h| h.0) != self.hovered_link.as_ref().map(|h| h.0) {
            self.hovered_link = hover;
            cx.notify();
        }
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, cx: &mut Context<Self>) {
        if let Some(kind) = self.reporting_mouse.take() {
            if let Some(geometry) = self.geometry {
                let (col, row, _) = geometry.cell_at(event.position);
                let mode = self.emulator.mode();
                if let Some(bytes) = mouse_report(
                    mode,
                    MouseReportKind::Release(kind),
                    col,
                    row,
                    Self::mouse_mods(&event.modifiers),
                ) {
                    (self.callbacks.on_input)(bytes);
                }
            }
            return;
        }
        if event.button != MouseButton::Left {
            return;
        }
        if let Some(drag) = self.drag.take()
            && !drag.moved
            && let Some(uri) = drag.link
        {
            (self.callbacks.on_open_link)(uri);
        }
        cx.notify();
    }

    fn scroll(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        if event.modifiers.control
            && let Some(on_zoom) = &self.callbacks.on_zoom
        {
            if let Some(step) = zoom_step(&event.delta) {
                on_zoom(step);
            }
            return;
        }
        let Some(geometry) = self.geometry else {
            return;
        };
        let lines = match event.delta {
            ScrollDelta::Lines(delta) => -delta.y,
            ScrollDelta::Pixels(delta) => {
                -f32::from(delta.y) / f32::from(geometry.line_height).max(1.0)
            }
        } + self.wheel_remainder;
        let whole = lines.trunc();
        self.wheel_remainder = lines - whole;
        if whole == 0.0 {
            return;
        }
        let (col, row, _) = geometry.cell_at(event.position);
        let mode = if self.exited.is_some() {
            Default::default()
        } else {
            self.emulator.mode()
        };
        match wheel_action(
            mode,
            whole as i32,
            col,
            row,
            Self::mouse_mods(&event.modifiers),
        ) {
            WheelAction::Scroll(n) => self.emulator.scroll_lines(n),
            WheelAction::Write(bytes) => (self.callbacks.on_input)(bytes),
        }
        cx.notify();
    }
}

fn zoom_step(delta: &ScrollDelta) -> Option<i32> {
    let y = match delta {
        ScrollDelta::Lines(d) => d.y,
        ScrollDelta::Pixels(d) => f32::from(d.y),
    };
    (y != 0.0 && y.is_finite()).then_some(if y > 0.0 { 1 } else { -1 })
}

impl Focusable for TerminalView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for TerminalView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("sd-terminal")
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .size_full()
            .child(TerminalCanvas { view: cx.entity() })
    }
}

impl EntityInputHandler for TerminalView {
    fn text_for_range(
        &mut self,
        _range: Range<usize>,
        _adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        None
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let at = self
            .marked_text
            .as_ref()
            .map_or(0, |t| t.encode_utf16().count());
        Some(UTF16Selection {
            range: at..at,
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_text
            .as_ref()
            .map(|t| 0..t.encode_utf16().count())
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.marked_text = None;
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked_text = None;
        self.send_input(text.as_bytes().to_vec());
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        new_text: &str,
        _new_selected_range: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked_text = (!new_text.is_empty()).then(|| new_text.to_string());
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        _element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let geometry = self.geometry?;
        let (col, row) = self.emulator.cursor_position().unwrap_or((0, 0));
        Some(geometry.cell_bounds(col, row, 1))
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }

    fn accepts_text_input(&self, _window: &mut Window, _cx: &mut Context<Self>) -> bool {
        self.exited.is_none()
    }
}

struct TerminalCanvas {
    view: Entity<TerminalView>,
}

impl IntoElement for TerminalCanvas {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

/// The fit addon's sum: the pane less its padding and the scrollbar gutter, in whole cells, at least 2 x 1.
fn fit_grid(width: f32, height: f32, cell_width: f32, line_height: f32) -> (usize, usize) {
    let avail_w = width - PAD_LEFT - SCROLLBAR_GUTTER;
    let avail_h = height - PAD_TOP;
    let cols = (avail_w / cell_width.max(1.0)).floor().max(0.0) as usize;
    let rows = (avail_h / line_height.max(1.0)).floor().max(0.0) as usize;
    (cols.max(2), rows.max(1))
}

struct ShapedRun {
    origin: Point<Pixels>,
    line: ShapedLine,
}

struct CursorPaint {
    bounds: Bounds<Pixels>,
    shape: CursorShape,
    glyph: Option<ShapedRun>,
}

struct CanvasPrepaint {
    hitbox: Hitbox,
    geometry: Geometry,
    snapshot: RenderSnapshot,
    runs: Vec<ShapedRun>,
    cursor: Option<CursorPaint>,
    marked: Option<ShapedRun>,
    dark: bool,
}

fn measure_cell(look: &TerminalLook, window: &mut Window) -> (Pixels, Pixels) {
    let font_size = px(look.font_size_px());
    let font = look.font(false, false);
    let run = TextRun {
        len: 1,
        font: font.clone(),
        color: Hsla::default(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let text_system = window.text_system().clone();
    let width = f32::from(text_system.layout_line("W", font_size, &[run], None).width);
    let font_id = text_system.resolve_font(&font);
    let height = f32::from(text_system.ascent(font_id, font_size))
        + f32::from(text_system.descent(font_id, font_size)).abs();
    let scale = window.scale_factor();
    let width = ((width * scale).floor() / scale).max(1.0);
    let height = ((height * scale).ceil() / scale).max(1.0);
    (px(width), px(height))
}

#[derive(Clone, Copy)]
struct GlyphStyle {
    color: Hsla,
    bold: bool,
    italic: bool,
    underline: Option<(UnderlineKind, Hsla)>,
    strikeout: bool,
}

impl GlyphStyle {
    fn of(run: &crate::grid::TextRunSpec) -> Self {
        Self {
            color: run.fg,
            bold: run.bold,
            italic: run.italic,
            underline: run.underline,
            strikeout: run.strikeout,
        }
    }

    fn plain(color: Hsla) -> Self {
        Self {
            color,
            bold: false,
            italic: false,
            underline: None,
            strikeout: false,
        }
    }
}

/// `cell_width` is forced as every glyph's advance, so a fallback font's glyphs cannot drift off the grid.
fn shape_run(
    window: &mut Window,
    look: &TerminalLook,
    text: &str,
    style: GlyphStyle,
    cell_width: Pixels,
) -> ShapedLine {
    let color = style.color;
    let run = TextRun {
        len: text.len(),
        font: look.font(style.bold, style.italic),
        color,
        background_color: None,
        underline: style.underline.map(|(kind, color)| UnderlineStyle {
            thickness: px(if kind == UnderlineKind::Double {
                2.0
            } else {
                1.0
            }),
            color: Some(color),
            wavy: kind == UnderlineKind::Curl,
        }),
        strikethrough: style.strikeout.then_some(StrikethroughStyle {
            thickness: px(1.0),
            color: Some(color),
        }),
    };
    window.text_system().shape_line(
        SharedString::from(text.to_string()),
        px(look.font_size_px()),
        &[run],
        Some(cell_width),
    )
}

impl Element for TerminalCanvas {
    type RequestLayoutState = ();
    type PrepaintState = CanvasPrepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let look = self.view.read(cx).look.clone();
        let (cell_width, line_height) = measure_cell(&look, window);
        let (cols, rows) = fit_grid(
            f32::from(bounds.size.width),
            f32::from(bounds.size.height),
            f32::from(cell_width),
            f32::from(line_height),
        );
        let geometry = Geometry {
            origin: point(
                bounds.origin.x + px(PAD_LEFT),
                bounds.origin.y + px(PAD_TOP),
            ),
            cell_width,
            line_height,
            cols,
            rows,
        };
        let scale = window.scale_factor();
        let cell_px = (
            (f32::from(cell_width) * scale).round() as u16,
            (f32::from(line_height) * scale).round() as u16,
        );
        self.view
            .update(cx, |view, _| view.sync_geometry(geometry, cell_px));

        let view = self.view.read(cx);
        let cursor_shown = view.focus_handle.is_focused(window) && window.is_window_active();
        let snapshot = view
            .emulator
            .render_snapshot(view.hovered_link.as_ref().map(|h| h.0));
        let marked_text = view.marked_text.clone();
        let dark = view.emulator.palette().is_dark();

        let mut runs = Vec::new();
        for (row, line) in snapshot.lines.iter().enumerate() {
            for run in &line.text_runs {
                let origin = geometry.cell_bounds(run.start_col, row, run.cells).origin;
                let width = if run.wide {
                    cell_width * 2.0
                } else {
                    cell_width
                };
                let shaped = shape_run(window, &look, &run.text, GlyphStyle::of(run), width);
                runs.push(ShapedRun {
                    origin,
                    line: shaped,
                });
            }
        }

        let cursor = snapshot.cursor.filter(|_| cursor_shown).map(|c| {
            let cells = if c.wide { 2 } else { 1 };
            let cell = geometry.cell_bounds(c.col, c.row, cells);
            let glyph = (c.shape == CursorShape::Block)
                .then(|| {
                    snapshot.lines[c.row].text_runs.iter().find_map(|run| {
                        if run.wide {
                            (run.start_col == c.col).then(|| run.text.clone())
                        } else {
                            run.text
                                .chars()
                                .nth(c.col.checked_sub(run.start_col)?)
                                .filter(|_| c.col < run.start_col + run.cells)
                                .map(|ch| ch.to_string())
                        }
                        .map(|text| {
                            let style = GlyphStyle {
                                bold: run.bold,
                                italic: run.italic,
                                ..GlyphStyle::plain(snapshot.background)
                            };
                            (text, style)
                        })
                    })
                })
                .flatten()
                .map(|(text, style)| ShapedRun {
                    origin: cell.origin,
                    line: shape_run(window, &look, &text, style, cell.size.width),
                });
            CursorPaint {
                bounds: cell,
                shape: c.shape,
                glyph,
            }
        });

        let marked = marked_text
            .filter(|t| !t.is_empty() && cursor_shown)
            .map(|text| {
                let (col, row) = snapshot.cursor.map_or((0, 0), |c| (c.col, c.row));
                let style = GlyphStyle {
                    underline: Some((UnderlineKind::Single, snapshot.foreground)),
                    ..GlyphStyle::plain(snapshot.foreground)
                };
                ShapedRun {
                    origin: geometry.cell_bounds(col, row, 1).origin,
                    line: shape_run(window, &look, &text, style, cell_width),
                }
            });

        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        CanvasPrepaint {
            hitbox,
            geometry,
            snapshot,
            runs,
            cursor,
            marked,
            dark,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let geometry = prepaint.geometry;
        let snapshot = &prepaint.snapshot;
        let focus_handle = self.view.read(cx).focus_handle.clone();

        window.with_content_mask(Some(gpui_kit::ContentMask { bounds }), |window| {
            window.paint_quad(fill(bounds, snapshot.background));

            for (row, line) in snapshot.lines.iter().enumerate() {
                for run in &line.bg_runs {
                    window.paint_quad(fill(
                        geometry.cell_bounds(run.start_col, row, run.cells),
                        run.color,
                    ));
                }
            }
            for span in &snapshot.selection {
                let cells = span.end_col.saturating_sub(span.start_col);
                window.paint_quad(fill(
                    geometry.cell_bounds(span.start_col, span.row, cells),
                    snapshot.selection_color,
                ));
            }

            if let Some(cursor) = prepaint.cursor.as_ref() {
                paint_cursor_under(window, cursor, snapshot.cursor_color);
            }

            for run in &prepaint.runs {
                let _ = run.line.paint(
                    run.origin,
                    geometry.line_height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }

            if let Some(link) = snapshot.hovered_link {
                let cells = link.end_col.saturating_sub(link.start_col);
                let cell = geometry.cell_bounds(link.start_col, link.row, cells);
                let underline = Bounds::new(
                    point(cell.origin.x, cell.origin.y + cell.size.height - px(1.0)),
                    size(cell.size.width, px(1.0)),
                );
                window.paint_quad(fill(underline, snapshot.foreground));
            }

            if let Some(cursor) = prepaint.cursor.as_ref() {
                paint_cursor_over(
                    window,
                    cursor,
                    snapshot.cursor_color,
                    geometry.line_height,
                    cx,
                );
            }

            if let Some(marked) = prepaint.marked.as_ref() {
                let width = marked.line.width;
                let back = Bounds::new(marked.origin, size(width, geometry.line_height));
                window.paint_quad(fill(back, snapshot.background));
                let _ = marked.line.paint(
                    marked.origin,
                    geometry.line_height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }

            if snapshot.display_offset > 0 {
                paint_scroll_thumb(window, bounds, snapshot, prepaint.dark);
            }
        });

        let hovering_link = snapshot.hovered_link.is_some();
        window.set_cursor_style(
            if hovering_link {
                CursorStyle::PointingHand
            } else {
                CursorStyle::IBeam
            },
            &prepaint.hitbox,
        );

        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.view.clone()),
            cx,
        );

        let view = self.view.clone();
        let hitbox = prepaint.hitbox.clone();
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble && hitbox.is_hovered(window) {
                view.update(cx, |view, cx| view.mouse_down(event, window, cx));
                cx.stop_propagation();
            }
        });

        let view = self.view.clone();
        let hitbox = prepaint.hitbox.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble {
                let hovered = hitbox.is_hovered(window);
                view.update(cx, |view, cx| view.mouse_move(event, hovered, cx));
            }
        });

        let view = self.view.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, _window, cx| {
            if phase == DispatchPhase::Bubble {
                view.update(cx, |view, cx| view.mouse_up(event, cx));
            }
        });

        let view = self.view.clone();
        let hitbox = prepaint.hitbox.clone();
        window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble && hitbox.is_hovered(window) {
                view.update(cx, |view, cx| view.scroll(event, cx));
                cx.stop_propagation();
            }
        });
    }
}

/// A block cursor is a filled cell drawn before the text; the glyph under it is redrawn in the background colour.
fn paint_cursor_under(window: &mut Window, cursor: &CursorPaint, color: Hsla) {
    if cursor.shape == CursorShape::Block {
        window.paint_quad(fill(cursor.bounds, color));
    }
}

fn paint_cursor_over(
    window: &mut Window,
    cursor: &CursorPaint,
    color: Hsla,
    line_height: Pixels,
    cx: &mut App,
) {
    let b = cursor.bounds;
    match cursor.shape {
        CursorShape::Block => {
            if let Some(glyph) = cursor.glyph.as_ref() {
                let _ =
                    glyph
                        .line
                        .paint(glyph.origin, line_height, TextAlign::Left, None, window, cx);
            }
        }
        CursorShape::Bar => {
            window.paint_quad(fill(
                Bounds::new(b.origin, size(px(CURSOR_BAR_WIDTH), b.size.height)),
                color,
            ));
        }
        CursorShape::Underline => {
            let origin = point(b.origin.x, b.origin.y + b.size.height - px(2.0));
            window.paint_quad(fill(
                Bounds::new(origin, size(b.size.width, px(2.0))),
                color,
            ));
        }
        CursorShape::HollowBlock => {
            window.paint_quad(quad(
                b,
                Corners::default(),
                gpui_kit::transparent_black(),
                Edges::all(px(1.0)),
                color,
                BorderStyle::Solid,
            ));
        }
    }
}

/// Windows Terminal's overlay thumb as deck.html styles it: 6 px, rounded, translucent ink.
fn paint_scroll_thumb(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    snapshot: &RenderSnapshot,
    dark: bool,
) {
    let total = (snapshot.history_size + snapshot.rows) as f32;
    let height = f32::from(bounds.size.height);
    let thumb_h = (snapshot.rows as f32 / total * height)
        .max(20.0)
        .min(height);
    let lines_above =
        (snapshot.history_size - snapshot.display_offset.min(snapshot.history_size)) as f32;
    let scrollable = (total - snapshot.rows as f32).max(1.0);
    let top =
        (lines_above / scrollable * (height - thumb_h)).clamp(0.0, (height - thumb_h).max(0.0));
    let thumb = Bounds::new(
        point(
            bounds.origin.x + bounds.size.width - px(8.0),
            bounds.origin.y + px(top),
        ),
        size(px(6.0), px(thumb_h)),
    );
    let ink = if dark { 0xffffff38 } else { 0x00000038 };
    window.paint_quad(fill(thumb, hsla_rgba(ink)).corner_radii(px(3.0)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ctrl_wheel_is_one_font_step_by_direction() {
        assert_eq!(zoom_step(&ScrollDelta::Lines(point(0.0, 3.0))), Some(1));
        assert_eq!(zoom_step(&ScrollDelta::Lines(point(0.0, -1.0))), Some(-1));
        assert_eq!(zoom_step(&ScrollDelta::Pixels(point(px(0.0), px(-40.0)))), Some(-1));
        assert_eq!(zoom_step(&ScrollDelta::Lines(point(2.0, 0.0))), None);
        assert_eq!(zoom_step(&ScrollDelta::Lines(point(0.0, f32::NAN))), None);
    }

    #[test]
    fn font_size_converts_points_like_deck_html() {
        let look = |pt| TerminalLook {
            font_size_pt: pt,
            ..TerminalLook::default()
        };
        assert_eq!(look(12.0).font_size_px(), 16.0);
        assert_eq!(look(10.5).font_size_px(), 14.0);
        assert_eq!(look(9.0).font_size_px(), 12.0);
        assert_eq!(look(11.0).font_size_px(), 15.0);
        assert_eq!(TerminalLook::default().font_family, "CaskaydiaCove NF");
    }

    #[test]
    fn fit_subtracts_padding_and_scrollbar_gutter() {
        assert_eq!(
            fit_grid(8.0 + 14.0 + 80.0 * 9.0, 6.0 + 24.0 * 18.0, 9.0, 18.0),
            (80, 24)
        );
        assert_eq!(
            fit_grid(
                8.0 + 14.0 + 80.0 * 9.0 - 0.5,
                6.0 + 24.0 * 18.0 - 0.5,
                9.0,
                18.0
            ),
            (79, 23)
        );
        assert_eq!(fit_grid(0.0, 0.0, 9.0, 18.0), (2, 1));
    }

    #[test]
    fn cells_are_hit_by_position_and_half() {
        let g = Geometry {
            origin: point(px(8.0), px(6.0)),
            cell_width: px(10.0),
            line_height: px(20.0),
            cols: 80,
            rows: 24,
        };
        assert_eq!(g.cell_at(point(px(8.0), px(6.0))), (0, 0, Side::Left));
        assert_eq!(
            g.cell_at(point(px(8.0 + 14.0), px(6.0 + 25.0))),
            (1, 1, Side::Left)
        );
        assert_eq!(
            g.cell_at(point(px(8.0 + 16.0), px(6.0 + 25.0))),
            (1, 1, Side::Right)
        );
        assert_eq!(g.cell_at(point(px(0.0), px(0.0))), (0, 0, Side::Left));
        assert_eq!(g.cell_at(point(px(5000.0), px(5000.0))).0, 79);
        assert_eq!(g.cell_at(point(px(5000.0), px(5000.0))).1, 23);
        let b = g.cell_bounds(3, 2, 2);
        assert_eq!(b.origin, point(px(38.0), px(46.0)));
        assert_eq!(b.size, size(px(20.0), px(20.0)));
    }

    #[test]
    fn a_paste_from_outside_takes_the_keyboard_and_sends_the_clipboard_until_the_process_exits() {
        let mut app = gpui_test::TestAppContext::single();
        app.update(gpui_kit::init);
        let typed = Arc::new(std::sync::Mutex::new(Vec::<Vec<u8>>::new()));
        let callbacks = TerminalCallbacks {
            on_input: Arc::new({
                let typed = typed.clone();
                move |bytes| typed.lock().unwrap().push(bytes)
            }),
            on_paste_request: Arc::new(|| PasteContent::Text("spoken words".into())),
            ..TerminalCallbacks::default()
        };
        let (term, cx) = app.add_window_view(|_, cx| TerminalView::new(callbacks, TerminalLook::default(), cx));
        let focused = |cx: &mut gpui_test::VisualTestContext| cx.update(|window, cx| term.read(cx).focus_handle().is_focused(window));
        let paste = |cx: &mut gpui_test::VisualTestContext| cx.update(|window, cx| term.update(cx, |t, cx| t.paste_from_outside(window, cx)));

        assert!(!focused(cx));
        assert!(!term.read_with(cx, |t, _| t.is_exited()));
        assert!(paste(cx));
        assert!(focused(cx), "the terminal takes the keyboard with the paste");
        assert_eq!(*typed.lock().unwrap(), vec![b"spoken words".to_vec()]);

        term.update(cx, |t, cx| t.set_exited(0, cx));
        cx.update(|window, cx| window.blur(cx));
        assert!(term.read_with(cx, |t, _| t.is_exited()));
        assert!(!paste(cx), "an exited process takes no paste");
        assert!(!focused(cx), "nor the keyboard");
        assert_eq!(typed.lock().unwrap().len(), 1);
    }
}
