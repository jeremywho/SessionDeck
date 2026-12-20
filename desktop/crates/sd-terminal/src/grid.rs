use std::sync::{Arc, Mutex};
use std::time::Instant;

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::selection::Selection;
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::{Config, MIN_COLUMNS, MIN_SCREEN_LINES, Osc52, Term, TermMode};
use alacritty_terminal::vte::ansi::{
    CursorShape as VteCursorShape, CursorStyle as VteCursorStyle, NamedColor, Processor, Rgb,
};
use gpui_kit::Hsla;

pub use alacritty_terminal::index::Side;
pub use alacritty_terminal::selection::SelectionType;

use crate::links::{self, StitchedCell};
use crate::palette::{TerminalPalette, TerminalScheme, hsla_rgb, resolve_cell, split};

pub const SCROLLBACK_LINES: usize = 20_000;

/// xterm.js's default `wordSeparator`, which decides what a double-click selects.
pub const WORD_SEPARATORS: &str = " ()[]{}',\"`";

/// How far a URL is followed across wrapped rows in each direction, as addon-web-links bounds its window.
const WRAP_SCAN_CHARS: usize = 2048;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorShape {
    Bar,
    Block,
    Underline,
    HollowBlock,
}

#[derive(Clone, Copy, Debug)]
struct TermDims {
    cols: usize,
    rows: usize,
}

impl Dimensions for TermDims {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

enum Pending {
    Bytes(Vec<u8>),
    Color(usize, Arc<dyn Fn(Rgb) -> String + Send + Sync>),
    Size(Arc<dyn Fn(WindowSize) -> String + Send + Sync>),
}

#[derive(Default)]
struct ProxyState {
    pending: Vec<Pending>,
    title: Option<Option<String>>,
    bell: bool,
}

/// Collects what `Term` reports while it parses; drained after every feed.
#[derive(Clone, Default)]
pub struct TermEventProxy {
    state: Arc<Mutex<ProxyState>>,
}

impl EventListener for TermEventProxy {
    fn send_event(&self, event: Event) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match event {
            Event::PtyWrite(text) => state.pending.push(Pending::Bytes(text.into_bytes())),
            Event::ColorRequest(index, format) => state.pending.push(Pending::Color(index, format)),
            Event::TextAreaSizeRequest(format) => state.pending.push(Pending::Size(format)),
            Event::Title(title) => state.title = Some(Some(title)),
            Event::ResetTitle => state.title = Some(None),
            Event::Bell => state.bell = true,
            _ => {}
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BgRun {
    pub start_col: usize,
    pub cells: usize,
    pub color: Hsla,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnderlineKind {
    Single,
    Double,
    Curl,
    Dotted,
    Dashed,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TextRunSpec {
    pub start_col: usize,
    /// Cells the run covers; a wide character is a run of its own covering two.
    pub cells: usize,
    pub text: String,
    pub fg: Hsla,
    pub bold: bool,
    pub italic: bool,
    pub underline: Option<(UnderlineKind, Hsla)>,
    pub strikeout: bool,
    pub wide: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RenderLine {
    pub bg_runs: Vec<BgRun>,
    pub text_runs: Vec<TextRunSpec>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RenderCursor {
    pub col: usize,
    pub row: usize,
    pub shape: CursorShape,
    pub wide: bool,
    /// The program asked for a blinking cursor (DECSCUSR 1, 3, 5 or `CSI ? 12 h`).
    pub blinking: bool,
}

/// One visible row's part of the selection, `start_col..end_col`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SelectionSpan {
    pub row: usize,
    pub start_col: usize,
    pub end_col: usize,
}

/// A hovered link's cells on one visible row, `start_col..end_col`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkSpan {
    pub row: usize,
    pub start_col: usize,
    pub end_col: usize,
}

/// A link under the pointer: the whole URI, and its cells on every visible row (a URL that wraps covers several).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkHit {
    pub uri: String,
    pub spans: Vec<LinkSpan>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RenderSnapshot {
    pub cols: usize,
    pub rows: usize,
    pub background: Hsla,
    pub foreground: Hsla,
    pub cursor_color: Hsla,
    pub selection_color: Hsla,
    pub lines: Vec<RenderLine>,
    pub cursor: Option<RenderCursor>,
    pub selection: Vec<SelectionSpan>,
    pub hovered_links: Vec<LinkSpan>,
    pub display_offset: usize,
    pub history_size: usize,
}

/// What a wheel step does, decided the way xterm.js decides it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WheelAction {
    /// Scroll the view by this many lines; negative goes back into history.
    Scroll(i32),
    Write(Vec<u8>),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MouseMods {
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButtonKind {
    Left,
    Middle,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseReportKind {
    Press(MouseButtonKind),
    Release(MouseButtonKind),
    Drag(MouseButtonKind),
    Move,
}

fn mods_bits(mods: MouseMods) -> u8 {
    (mods.shift as u8) * 4 + (mods.alt as u8) * 8 + (mods.ctrl as u8) * 16
}

fn encode_mouse(mode: TermMode, button: u8, release: bool, col: usize, row: usize) -> Vec<u8> {
    if mode.contains(TermMode::SGR_MOUSE) {
        let suffix = if release { 'm' } else { 'M' };
        return format!("\x1b[<{button};{};{}{suffix}", col + 1, row + 1).into_bytes();
    }
    let button = if release { 3 + (button & !3) } else { button };
    let coord = |v: usize| -> u8 { (32 + 1 + v).min(255) as u8 };
    vec![0x1b, b'[', b'M', 32 + button, coord(col), coord(row)]
}

/// Encodes a mouse event for a program that asked for mouse reports, or `None` when it did not ask for this kind.
pub fn mouse_report(
    mode: TermMode,
    kind: MouseReportKind,
    col: usize,
    row: usize,
    mods: MouseMods,
) -> Option<Vec<u8>> {
    if !mode.intersects(TermMode::MOUSE_MODE) {
        return None;
    }
    let code = |b: MouseButtonKind| match b {
        MouseButtonKind::Left => 0u8,
        MouseButtonKind::Middle => 1,
        MouseButtonKind::Right => 2,
    };
    let m = mods_bits(mods);
    match kind {
        MouseReportKind::Press(b) => Some(encode_mouse(mode, code(b) + m, false, col, row)),
        MouseReportKind::Release(b) => Some(encode_mouse(mode, code(b) + m, true, col, row)),
        MouseReportKind::Drag(b)
            if mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION) =>
        {
            Some(encode_mouse(mode, code(b) + 32 + m, false, col, row))
        }
        MouseReportKind::Move if mode.contains(TermMode::MOUSE_MOTION) => {
            Some(encode_mouse(mode, 3 + 32 + m, false, col, row))
        }
        _ => None,
    }
}

/// `lines` is negative for a wheel turned up (back into history). A program gets one report or one arrow key
/// per wheel event whatever the line count, as xterm.js sends them.
pub fn wheel_action(
    mode: TermMode,
    lines: i32,
    col: usize,
    row: usize,
    mods: MouseMods,
) -> WheelAction {
    if lines == 0 {
        return WheelAction::Scroll(0);
    }
    if mode.intersects(TermMode::MOUSE_MODE) {
        let button = if lines < 0 { 64 } else { 65 } + mods_bits(mods);
        return WheelAction::Write(encode_mouse(mode, button, false, col, row));
    }
    if mode.contains(TermMode::ALT_SCREEN) {
        let prefix: &[u8] = if mode.contains(TermMode::APP_CURSOR) {
            b"\x1bO"
        } else {
            b"\x1b["
        };
        let letter = if lines < 0 { b'A' } else { b'B' };
        let mut seq = prefix.to_vec();
        seq.push(letter);
        return WheelAction::Write(seq);
    }
    WheelAction::Scroll(lines)
}

pub struct TerminalEmulator {
    term: Term<TermEventProxy>,
    processor: Processor,
    proxy: TermEventProxy,
    dims: TermDims,
    palette: TerminalPalette,
    title: Option<String>,
    title_changed: bool,
    bell: bool,
    replies: Vec<Vec<u8>>,
    cell_px: (u16, u16),
}

fn term_config() -> Config {
    Config {
        scrolling_history: SCROLLBACK_LINES,
        default_cursor_style: VteCursorStyle {
            shape: VteCursorShape::Beam,
            blinking: false,
        },
        semantic_escape_chars: WORD_SEPARATORS.to_string(),
        kitty_keyboard: false,
        osc52: Osc52::Disabled,
        ..Config::default()
    }
}

fn clamp_dims(cols: usize, rows: usize) -> TermDims {
    TermDims {
        cols: cols.max(MIN_COLUMNS),
        rows: rows.max(MIN_SCREEN_LINES),
    }
}

impl TerminalEmulator {
    pub fn new(cols: usize, rows: usize) -> Self {
        let dims = clamp_dims(cols, rows);
        let proxy = TermEventProxy::default();
        Self {
            term: Term::new(term_config(), &dims, proxy.clone()),
            processor: Processor::new(),
            proxy,
            dims,
            palette: TerminalScheme::Campbell.palette(),
            title: None,
            title_changed: false,
            bell: false,
            replies: Vec::new(),
            cell_px: (8, 16),
        }
    }

    pub fn feed_bytes(&mut self, bytes: &[u8]) {
        self.processor.advance(&mut self.term, bytes);
        self.drain_events();
    }

    /// When a synchronized update (DEC mode 2026) is holding output back, the moment it must be let go.
    pub fn sync_deadline(&self) -> Option<Instant> {
        self.processor.sync_timeout().sync_timeout()
    }

    /// Applies a synchronized update whose time is up. Returns whether anything was applied.
    pub fn flush_sync_if_due(&mut self, now: Instant) -> bool {
        match self.sync_deadline() {
            Some(deadline) if now >= deadline => {
                self.processor.stop_sync(&mut self.term);
                self.drain_events();
                true
            }
            _ => false,
        }
    }

    fn drain_events(&mut self) {
        let (pending, title, bell) = {
            let mut state = self.proxy.state.lock().unwrap_or_else(|e| e.into_inner());
            (
                std::mem::take(&mut state.pending),
                state.title.take(),
                std::mem::take(&mut state.bell),
            )
        };
        for item in pending {
            let reply = match item {
                Pending::Bytes(bytes) => bytes,
                Pending::Color(index, format) => {
                    let palette = self.palette.with_overrides(self.term.colors());
                    let rgb = match index {
                        0..=255 => palette.indexed[index],
                        i if i == NamedColor::Background as usize => palette.background,
                        i if i == NamedColor::Cursor as usize => palette.cursor,
                        _ => palette.foreground,
                    };
                    let (r, g, b) = split(rgb);
                    format(Rgb { r, g, b }).into_bytes()
                }
                Pending::Size(format) => format(WindowSize {
                    num_lines: self.dims.rows as u16,
                    num_cols: self.dims.cols as u16,
                    cell_width: self.cell_px.0,
                    cell_height: self.cell_px.1,
                })
                .into_bytes(),
            };
            self.replies.push(reply);
        }
        if let Some(title) = title {
            self.title = title;
            self.title_changed = true;
        }
        self.bell |= bell;
    }

    /// Answers the program asked for (cursor position, device attributes, colours): the caller writes them
    /// back to the PTY, as xterm.js does through `onData`.
    pub fn take_pty_replies(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.replies)
    }

    pub fn take_title_change(&mut self) -> Option<Option<String>> {
        if std::mem::take(&mut self.title_changed) {
            Some(self.title.clone())
        } else {
            None
        }
    }

    pub fn take_bell(&mut self) -> bool {
        std::mem::take(&mut self.bell)
    }

    /// Returns whether the size changed.
    pub fn resize(&mut self, cols: usize, rows: usize) -> bool {
        let dims = clamp_dims(cols, rows);
        if dims.cols == self.dims.cols && dims.rows == self.dims.rows {
            return false;
        }
        self.dims = dims;
        self.term.resize(dims);
        true
    }

    pub fn set_cell_size(&mut self, width_px: u16, height_px: u16) {
        self.cell_px = (width_px.max(1), height_px.max(1));
    }

    pub fn reset(&mut self) {
        self.proxy = TermEventProxy::default();
        self.term = Term::new(term_config(), &self.dims, self.proxy.clone());
        self.processor = Processor::new();
        self.replies.clear();
        if self.title.is_some() {
            self.title = None;
            self.title_changed = true;
        }
    }

    pub fn set_palette(&mut self, palette: TerminalPalette) {
        self.palette = palette;
    }

    pub fn palette(&self) -> &TerminalPalette {
        &self.palette
    }

    pub fn cols(&self) -> usize {
        self.dims.cols
    }

    pub fn rows(&self) -> usize {
        self.dims.rows
    }

    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    pub fn mode(&self) -> TermMode {
        *self.term.mode()
    }

    pub fn app_cursor(&self) -> bool {
        self.term.mode().contains(TermMode::APP_CURSOR)
    }

    pub fn bracketed_paste(&self) -> bool {
        self.term.mode().contains(TermMode::BRACKETED_PASTE)
    }

    pub fn alt_screen(&self) -> bool {
        self.term.mode().contains(TermMode::ALT_SCREEN)
    }

    pub fn mouse_mode(&self) -> bool {
        self.term.mode().intersects(TermMode::MOUSE_MODE)
    }

    /// Negative scrolls back into history, as xterm's `scrollLines`.
    pub fn scroll_lines(&mut self, delta: i32) {
        if delta != 0 {
            // alacritty adds the delta to the display offset as i32; a wheel set to a page at a time reports
            // u32::MAX lines, so bound it by the history it can scroll through anyway.
            let history = i32::try_from(self.history_size()).unwrap_or(i32::MAX);
            let up = delta.saturating_neg().clamp(-history, history);
            self.term.scroll_display(Scroll::Delta(up));
        }
    }

    pub fn scroll_to_bottom(&mut self) {
        self.term.scroll_display(Scroll::Bottom);
    }

    /// Shows the view `offset` lines back into history, clamped to `0..=history_size`.
    pub fn set_display_offset(&mut self, offset: usize) {
        let target = i64::try_from(offset.min(self.history_size())).unwrap_or(i64::MAX);
        let now = i64::try_from(self.display_offset()).unwrap_or(i64::MAX);
        let delta = i32::try_from(target - now).unwrap_or(0);
        if delta != 0 {
            self.term.scroll_display(Scroll::Delta(delta));
        }
    }

    pub fn display_offset(&self) -> usize {
        self.term.grid().display_offset()
    }

    pub fn history_size(&self) -> usize {
        self.term.grid().history_size()
    }

    fn grid_point(&self, col: usize, row: usize) -> Point {
        let row = row.min(self.dims.rows - 1) as i32;
        let col = col.min(self.dims.cols - 1);
        Point::new(Line(row - self.display_offset() as i32), Column(col))
    }

    pub fn start_selection(&mut self, col: usize, row: usize, ty: SelectionType) {
        self.start_selection_side(col, row, Side::Left, ty);
    }

    pub fn start_selection_side(&mut self, col: usize, row: usize, side: Side, ty: SelectionType) {
        let point = self.grid_point(col, row);
        self.term.selection = Some(Selection::new(ty, point, side));
    }

    pub fn update_selection(&mut self, col: usize, row: usize) {
        self.update_selection_side(col, row, Side::Right);
    }

    pub fn update_selection_side(&mut self, col: usize, row: usize, side: Side) {
        let point = self.grid_point(col, row);
        if let Some(selection) = self.term.selection.as_mut() {
            selection.update(point, side);
        }
    }

    pub fn clear_selection(&mut self) {
        self.term.selection = None;
    }

    pub fn has_selection(&self) -> bool {
        self.term.selection.as_ref().is_some_and(|s| !s.is_empty())
    }

    /// A line selection ends without the final line break, as xterm.js's triple-click does.
    pub fn selected_text(&self) -> Option<String> {
        let mut text = self.term.selection_to_string()?;
        if self
            .term
            .selection
            .as_ref()
            .is_some_and(|s| s.ty == SelectionType::Lines)
            && text.ends_with('\n')
        {
            text.pop();
        }
        (!text.is_empty()).then_some(text)
    }

    /// The cursor's place in the visible rows, or `None` when it is scrolled out of view.
    pub fn cursor_position(&self) -> Option<(usize, usize)> {
        let content = self.term.renderable_content();
        let row = content.cursor.point.line.0 + content.display_offset as i32;
        (0..self.dims.rows as i32)
            .contains(&row)
            .then_some((content.cursor.point.column.0, row as usize))
    }

    /// `None` when the program hid the cursor.
    pub fn cursor_shape(&self) -> Option<CursorShape> {
        match self.term.renderable_content().cursor.shape {
            VteCursorShape::Hidden => None,
            VteCursorShape::Beam => Some(CursorShape::Bar),
            VteCursorShape::Block => Some(CursorShape::Block),
            VteCursorShape::Underline => Some(CursorShape::Underline),
            VteCursorShape::HollowBlock => Some(CursorShape::HollowBlock),
        }
    }

    fn row_cells(&self, row: usize) -> Option<&alacritty_terminal::grid::Row<Cell>> {
        if row >= self.dims.rows {
            return None;
        }
        let line = Line(row as i32 - self.display_offset() as i32);
        Some(&self.term.grid()[line])
    }

    /// A visible row's text with exactly one `char` per column (a wide character's spacer is a space).
    pub fn line_text(&self, row: usize) -> String {
        let Some(cells) = self.row_cells(row) else {
            return String::new();
        };
        (0..self.dims.cols)
            .map(|c| {
                let cell = &cells[Column(c)];
                if cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    ' '
                } else {
                    cell.c
                }
            })
            .collect()
    }

    /// The link under a visible cell as `(start_col, end_col, uri)`, `end_col` exclusive: `uri` is the whole link
    /// and the columns are its part on this row.
    pub fn link_at(&self, col: usize, row: usize) -> Option<(usize, usize, String)> {
        let hit = self.link_hit_at(col, row)?;
        let span = hit.spans.iter().find(|s| s.row == row)?;
        Some((span.start_col, span.end_col, hit.uri))
    }

    /// The link under a visible cell. An OSC 8 hyperlink on the cell wins; otherwise a URL is looked for in the
    /// cell's logical line, the rows that soft-wrap into each other, so a URL wrapped across rows is found whole.
    pub fn link_hit_at(&self, col: usize, row: usize) -> Option<LinkHit> {
        let cells = self.row_cells(row)?;
        if col >= self.dims.cols {
            return None;
        }
        let links: Vec<_> = (0..self.dims.cols)
            .map(|c| cells[Column(c)].hyperlink())
            .collect();
        let osc8 = links::run_extent(&links, col).and_then(|(start, end)| {
            links[col]
                .as_ref()
                .map(|link| (start, end, link.uri().to_string()))
        });
        if let Some((start, end, uri)) = osc8.filter(|(_, _, uri)| !uri.is_empty()) {
            return Some(LinkHit {
                uri,
                spans: vec![LinkSpan {
                    row,
                    start_col: start,
                    end_col: end,
                }],
            });
        }
        self.url_hit_at(col, row)
    }

    fn wraps(&self, line: Line) -> bool {
        let cols = self.term.grid().columns();
        cols > 0 && self.term.grid()[line][Column(cols - 1)].flags.contains(Flags::WRAPLINE)
    }

    /// The first and last grid lines of the logical line holding `line`, history included, bounded each way.
    fn logical_line(&self, line: i32) -> (i32, i32) {
        let top = -i32::try_from(self.history_size()).unwrap_or(i32::MAX);
        let bottom = self.dims.rows as i32 - 1;
        let reach = i32::try_from((WRAP_SCAN_CHARS / self.dims.cols.max(1)).max(1)).unwrap_or(1);
        let mut first = line;
        while first > top && line - first < reach && self.wraps(Line(first - 1)) {
            first -= 1;
        }
        let mut last = line;
        while last < bottom && last - line < reach && self.wraps(Line(last)) {
            last += 1;
        }
        (first, last)
    }

    fn url_hit_at(&self, col: usize, row: usize) -> Option<LinkHit> {
        let display_offset = self.display_offset() as i32;
        let line = row as i32 - display_offset;
        let (first, last) = self.logical_line(line);
        let cols = self.term.grid().columns();
        let mut text = String::new();
        let mut cells = Vec::new();
        for l in first..=last {
            let grid_row = &self.term.grid()[Line(l)];
            for c in 0..cols {
                let cell = &grid_row[Column(c)];
                if cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                text.push(if cell.c == '\0' { ' ' } else { cell.c });
                cells.push(StitchedCell {
                    row: l,
                    col: c,
                    width: if cell.flags.contains(Flags::WIDE_CHAR) { 2 } else { 1 },
                });
            }
        }
        let found = links::stitched_url_at(&text, &cells, line, col)?;
        let spans = found
            .segments
            .into_iter()
            .filter_map(|(l, start_col, end_col)| {
                let row = l + display_offset;
                (0..self.dims.rows as i32).contains(&row).then_some(LinkSpan {
                    row: row as usize,
                    start_col,
                    end_col,
                })
            })
            .collect();
        Some(LinkHit {
            uri: found.url,
            spans,
        })
    }

    pub fn render_snapshot(&self, hovered_link: Option<LinkSpan>) -> RenderSnapshot {
        self.render_snapshot_with_links(hovered_link.as_slice())
    }

    /// A snapshot that underlines every visible piece of the hovered link.
    pub fn render_snapshot_with_links(&self, hovered_links: &[LinkSpan]) -> RenderSnapshot {
        let palette = self.palette.with_overrides(self.term.colors());
        let content = self.term.renderable_content();
        let display_offset = content.display_offset;
        let cols = self.dims.cols;
        let rows = self.dims.rows;

        let mut lines = vec![RenderLine::default(); rows];
        let mut builders: Vec<LineBuilder> = (0..rows).map(|_| LineBuilder::default()).collect();
        for indexed in content.display_iter {
            let row = indexed.point.line.0 + display_offset as i32;
            if !(0..rows as i32).contains(&row) {
                continue;
            }
            builders[row as usize].push(indexed.point.column.0, indexed.cell, &palette);
        }
        for (line, builder) in lines.iter_mut().zip(builders) {
            *line = builder.finish();
        }

        let cursor = {
            let row = content.cursor.point.line.0 + display_offset as i32;
            let shape = match content.cursor.shape {
                VteCursorShape::Hidden => None,
                VteCursorShape::Beam => Some(CursorShape::Bar),
                VteCursorShape::Block => Some(CursorShape::Block),
                VteCursorShape::Underline => Some(CursorShape::Underline),
                VteCursorShape::HollowBlock => Some(CursorShape::HollowBlock),
            };
            match shape {
                Some(shape) if (0..rows as i32).contains(&row) => {
                    let col = content.cursor.point.column.0;
                    let wide = self.term.grid()[content.cursor.point]
                        .flags
                        .contains(Flags::WIDE_CHAR);
                    Some(RenderCursor {
                        col,
                        row: row as usize,
                        shape,
                        wide,
                        blinking: self.term.cursor_style().blinking,
                    })
                }
                _ => None,
            }
        };

        let mut selection = Vec::new();
        if let Some(range) = content.selection {
            for row in 0..rows {
                let line = Line(row as i32 - display_offset as i32);
                if line < range.start.line || line > range.end.line {
                    continue;
                }
                let (start, end) = if range.is_block {
                    (range.start.column.0, range.end.column.0)
                } else {
                    (
                        if line == range.start.line {
                            range.start.column.0
                        } else {
                            0
                        },
                        if line == range.end.line {
                            range.end.column.0
                        } else {
                            cols - 1
                        },
                    )
                };
                if start <= end {
                    selection.push(SelectionSpan {
                        row,
                        start_col: start,
                        end_col: (end + 1).min(cols),
                    });
                }
            }
        }

        RenderSnapshot {
            cols,
            rows,
            background: palette.background_hsla(),
            foreground: palette.foreground_hsla(),
            cursor_color: palette.cursor_hsla(),
            selection_color: palette.selection_hsla(),
            lines,
            cursor,
            selection,
            hovered_links: hovered_links
                .iter()
                .copied()
                .filter(|l| l.row < rows)
                .collect(),
            display_offset,
            history_size: self.term.grid().history_size(),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct RunStyle {
    fg: Hsla,
    bold: bool,
    italic: bool,
    underline: Option<(UnderlineKind, Hsla)>,
    strikeout: bool,
}

#[derive(Default)]
struct LineBuilder {
    line: RenderLine,
    open: Option<(TextRunSpec, RunStyle)>,
}

impl LineBuilder {
    fn flush(&mut self) {
        if let Some((run, _)) = self.open.take() {
            self.line.text_runs.push(run);
        }
    }

    fn push_bg(&mut self, col: usize, cells: usize, color: Hsla) {
        if let Some(last) = self.line.bg_runs.last_mut()
            && last.start_col + last.cells == col
            && last.color == color
        {
            last.cells += cells;
            return;
        }
        self.line.bg_runs.push(BgRun {
            start_col: col,
            cells,
            color,
        });
    }

    fn push(&mut self, col: usize, cell: &Cell, palette: &TerminalPalette) {
        if cell
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        {
            return;
        }
        let wide = cell.flags.contains(Flags::WIDE_CHAR);
        let cells = if wide { 2 } else { 1 };
        let colors = resolve_cell(cell.fg, cell.bg, cell.flags, palette);
        if let Some(bg) = colors.bg {
            self.push_bg(col, cells, bg);
        }

        let underline = underline_kind(cell.flags).map(|kind| {
            let color = match cell.underline_color() {
                Some(c) => hsla_rgb(palette.rgb_of(c)),
                None => colors.fg,
            };
            (kind, color)
        });
        let strikeout = cell.flags.contains(Flags::STRIKEOUT);
        let blank = cell.c == ' ' || cell.c == '\t' || cell.c == '\0';
        let zerowidth = cell.zerowidth().filter(|z| !z.is_empty());
        if (blank && underline.is_none() && !strikeout && zerowidth.is_none()) || colors.fg.a == 0.0
        {
            self.flush();
            return;
        }

        let style = RunStyle {
            fg: colors.fg,
            bold: cell.flags.contains(Flags::BOLD),
            italic: cell.flags.contains(Flags::ITALIC),
            underline,
            strikeout,
        };
        let mut text = String::new();
        text.push(if blank { ' ' } else { cell.c });
        if let Some(extra) = zerowidth {
            text.extend(extra.iter());
        }

        let solo = wide || zerowidth.is_some();
        if !solo
            && let Some((run, open_style)) = self.open.as_mut()
            && !run.wide
            && *open_style == style
            && run.start_col + run.cells == col
        {
            run.text.push_str(&text);
            run.cells += 1;
            return;
        }
        self.flush();
        let run = TextRunSpec {
            start_col: col,
            cells,
            text,
            fg: style.fg,
            bold: style.bold,
            italic: style.italic,
            underline: style.underline,
            strikeout: style.strikeout,
            wide,
        };
        if solo {
            self.line.text_runs.push(run);
        } else {
            self.open = Some((run, style));
        }
    }

    fn finish(mut self) -> RenderLine {
        self.flush();
        self.line
    }
}

fn underline_kind(flags: Flags) -> Option<UnderlineKind> {
    if flags.contains(Flags::DOUBLE_UNDERLINE) {
        Some(UnderlineKind::Double)
    } else if flags.contains(Flags::UNDERCURL) {
        Some(UnderlineKind::Curl)
    } else if flags.contains(Flags::DOTTED_UNDERLINE) {
        Some(UnderlineKind::Dotted)
    } else if flags.contains(Flags::DASHED_UNDERLINE) {
        Some(UnderlineKind::Dashed)
    } else if flags.contains(Flags::UNDERLINE) {
        Some(UnderlineKind::Single)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgb_of(h: Hsla) -> u32 {
        let c = gpui_kit::Rgba::from(h);
        let to = |v: f32| (v * 255.0).round() as u32;
        (to(c.r) << 16) | (to(c.g) << 8) | to(c.b)
    }

    fn row_text(snap: &RenderSnapshot, row: usize) -> String {
        let mut out = vec![' '; snap.cols];
        for run in &snap.lines[row].text_runs {
            for (i, ch) in run.text.chars().enumerate() {
                if run.wide {
                    out[run.start_col] = ch;
                } else if run.start_col + i < out.len() {
                    out[run.start_col + i] = ch;
                }
            }
        }
        out.into_iter().collect::<String>().trim_end().to_string()
    }

    #[test]
    fn plain_text_lands_in_the_grid() {
        let mut t = TerminalEmulator::new(20, 4);
        t.feed_bytes(b"hello\r\nworld");
        assert_eq!(t.line_text(0).trim_end(), "hello");
        assert_eq!(t.line_text(1).trim_end(), "world");
        assert_eq!(t.cursor_position(), Some((5, 1)));
        let snap = t.render_snapshot(None);
        assert_eq!(row_text(&snap, 0), "hello");
        assert_eq!(snap.lines[0].text_runs.len(), 1);
    }

    #[test]
    fn sgr_colours_become_styled_runs() {
        let mut t = TerminalEmulator::new(20, 2);
        t.feed_bytes(
            b"\x1b[31mred\x1b[0m \x1b[1;32mgo\x1b[0m \x1b[38;5;208mo\x1b[48;2;1;2;3mX\x1b[0m",
        );
        let snap = t.render_snapshot(None);
        let runs = &snap.lines[0].text_runs;
        assert_eq!(runs[0].text, "red");
        assert_eq!(rgb_of(runs[0].fg), 0xc50f1f);
        assert_eq!(runs[1].text, "go");
        assert!(runs[1].bold);
        assert_eq!(rgb_of(runs[1].fg), 0x16c60c);
        assert_eq!(runs[2].text, "oX");
        assert_eq!(rgb_of(runs[2].fg), 0xff8700);
        let bg = &snap.lines[0].bg_runs;
        assert_eq!(bg.len(), 1);
        assert_eq!((bg[0].start_col, bg[0].cells), (8, 1));
        assert_eq!(rgb_of(bg[0].color), 0x010203);
    }

    #[test]
    fn inverse_and_decorations() {
        let mut t = TerminalEmulator::new(20, 2);
        t.feed_bytes(b"\x1b[7mINV\x1b[0m\x1b[4;3;9mu\x1b[0m");
        let snap = t.render_snapshot(None);
        let line = &snap.lines[0];
        assert_eq!(
            line.bg_runs[0],
            BgRun {
                start_col: 0,
                cells: 3,
                color: line.bg_runs[0].color
            }
        );
        assert_eq!(rgb_of(line.bg_runs[0].color), 0xcccccc);
        assert_eq!(rgb_of(line.text_runs[0].fg), 0x0c0c0c);
        let u = &line.text_runs[1];
        assert!(u.italic && u.strikeout);
        assert_eq!(u.underline.map(|(k, _)| k), Some(UnderlineKind::Single));
    }

    #[test]
    fn palette_change_reaches_the_snapshot() {
        let mut t = TerminalEmulator::new(10, 2);
        t.set_palette(TerminalScheme::DeckLight.palette());
        t.feed_bytes(b"x");
        let snap = t.render_snapshot(None);
        assert_eq!(rgb_of(snap.background), 0xffffff);
        assert_eq!(rgb_of(snap.lines[0].text_runs[0].fg), 0x1a1c1f);
    }

    #[test]
    fn scrollback_keeps_twenty_thousand_lines() {
        let mut t = TerminalEmulator::new(10, 5);
        let mut buf = Vec::new();
        for i in 0..20_100 {
            buf.extend_from_slice(format!("{i}\r\n").as_bytes());
        }
        t.feed_bytes(&buf);
        assert_eq!(t.history_size(), SCROLLBACK_LINES);
        assert_eq!(t.display_offset(), 0);
        t.scroll_lines(-3);
        assert_eq!(t.display_offset(), 3);
        t.scroll_lines(1);
        assert_eq!(t.display_offset(), 2);
        t.scroll_lines(-1_000_000);
        assert_eq!(t.display_offset(), SCROLLBACK_LINES);
        assert_eq!(t.line_text(0).trim_end(), "96");
        t.scroll_to_bottom();
        assert_eq!(t.display_offset(), 0);
        assert_eq!(t.line_text(3).trim_end(), "20099");
    }

    #[test]
    fn a_page_at_a_time_wheel_scrolls_to_the_ends_of_history() {
        let mut t = TerminalEmulator::new(10, 5);
        t.feed_bytes(&(0..50).map(|i| format!("{i}\r\n")).collect::<String>().into_bytes());
        let history = t.history_size();
        assert!(history > 0);
        t.scroll_lines(i32::MIN);
        assert_eq!(t.display_offset(), history);
        t.scroll_lines(i32::MIN);
        assert_eq!(t.display_offset(), history, "a second notch at the top stays there");
        t.scroll_lines(i32::MAX);
        assert_eq!(t.display_offset(), 0);
        t.scroll_lines(i32::MAX);
        assert_eq!(t.display_offset(), 0);
    }

    #[test]
    fn resize_changes_geometry_and_clamps() {
        let mut t = TerminalEmulator::new(80, 24);
        assert!(!t.resize(80, 24));
        assert!(t.resize(100, 30));
        assert_eq!((t.cols(), t.rows()), (100, 30));
        assert!(t.resize(0, 0));
        assert_eq!((t.cols(), t.rows()), (MIN_COLUMNS, MIN_SCREEN_LINES));
        let mut t = TerminalEmulator::new(10, 3);
        t.feed_bytes(b"abcdefghij");
        t.resize(5, 3);
        assert_eq!(t.cols(), 5);
    }

    #[test]
    fn simple_selection_copies_text() {
        let mut t = TerminalEmulator::new(20, 3);
        t.feed_bytes(b"hello world\r\nsecond line");
        assert!(!t.has_selection());
        assert_eq!(t.selected_text(), None);
        t.start_selection(6, 0, SelectionType::Simple);
        t.update_selection(10, 0);
        assert!(t.has_selection());
        assert_eq!(t.selected_text().as_deref(), Some("world"));
        let snap = t.render_snapshot(None);
        assert_eq!(
            snap.selection,
            vec![SelectionSpan {
                row: 0,
                start_col: 6,
                end_col: 11
            }]
        );
        t.update_selection(5, 1);
        assert_eq!(t.selected_text().as_deref(), Some("world\nsecond"));
        t.clear_selection();
        assert!(!t.has_selection());
    }

    #[test]
    fn word_and_line_selection() {
        let mut t = TerminalEmulator::new(40, 3);
        t.feed_bytes(b"run (https://x.io/a) now\r\nnext");
        t.start_selection(8, 0, SelectionType::Semantic);
        t.update_selection(8, 0);
        assert_eq!(t.selected_text().as_deref(), Some("https://x.io/a"));
        t.start_selection(2, 1, SelectionType::Lines);
        t.update_selection(2, 1);
        assert_eq!(t.selected_text().as_deref(), Some("next"));
    }

    #[test]
    fn wide_characters_take_two_cells() {
        let mut t = TerminalEmulator::new(10, 2);
        t.feed_bytes("日本a".as_bytes());
        assert_eq!(t.cursor_position(), Some((5, 0)));
        let snap = t.render_snapshot(None);
        let runs = &snap.lines[0].text_runs;
        assert_eq!(runs.len(), 3);
        assert_eq!(
            (runs[0].start_col, runs[0].cells, runs[0].wide),
            (0, 2, true)
        );
        assert_eq!((runs[1].start_col, runs[1].text.as_str()), (2, "本"));
        assert_eq!((runs[2].start_col, runs[2].text.as_str()), (4, "a"));
        assert_eq!(t.line_text(0).chars().count(), 10);
        t.start_selection(0, 0, SelectionType::Simple);
        t.update_selection(3, 0);
        assert_eq!(t.selected_text().as_deref(), Some("日本"));
    }

    #[test]
    fn osc_titles_are_reported() {
        let mut t = TerminalEmulator::new(10, 2);
        assert_eq!(t.take_title_change(), None);
        t.feed_bytes(b"\x1b]2;my title\x07");
        assert_eq!(t.title(), Some("my title"));
        assert_eq!(t.take_title_change(), Some(Some("my title".to_string())));
        assert_eq!(t.take_title_change(), None);
        t.feed_bytes(b"\x1b]0;other\x1b\\");
        assert_eq!(t.title(), Some("other"));
    }

    #[test]
    fn dsr_and_da_are_answered() {
        let mut t = TerminalEmulator::new(20, 5);
        t.feed_bytes(b"ab\r\ncd\x1b[6n");
        assert_eq!(t.take_pty_replies(), vec![b"\x1b[2;3R".to_vec()]);
        assert!(t.take_pty_replies().is_empty());
        t.feed_bytes(b"\x1b[c");
        let da = t.take_pty_replies();
        assert_eq!(da.len(), 1);
        assert!(da[0].starts_with(b"\x1b[?"));
    }

    #[test]
    fn colour_queries_are_answered_from_the_palette() {
        let mut t = TerminalEmulator::new(20, 5);
        t.feed_bytes(b"\x1b]11;?\x07");
        let reply = String::from_utf8(t.take_pty_replies().concat()).unwrap();
        assert!(reply.contains("rgb:0c0c/0c0c/0c0c"), "{reply}");
        t.feed_bytes(b"\x1b]4;1;?\x07");
        let reply = String::from_utf8(t.take_pty_replies().concat()).unwrap();
        assert!(reply.contains("rgb:c5c5/0f0f/1f1f"), "{reply}");
    }

    #[test]
    fn modes_are_tracked() {
        let mut t = TerminalEmulator::new(20, 5);
        assert!(!t.app_cursor() && !t.bracketed_paste() && !t.alt_screen() && !t.mouse_mode());
        t.feed_bytes(b"\x1b[?1h\x1b[?2004h\x1b[?1049h\x1b[?1000h\x1b[?1006h");
        assert!(t.app_cursor() && t.bracketed_paste() && t.alt_screen() && t.mouse_mode());
    }

    #[test]
    fn cursor_follows_decscusr_and_hides() {
        let mut t = TerminalEmulator::new(20, 5);
        assert_eq!(t.cursor_shape(), Some(CursorShape::Bar));
        t.feed_bytes(b"\x1b[2 q");
        assert_eq!(t.cursor_shape(), Some(CursorShape::Block));
        t.feed_bytes(b"\x1b[?25l");
        assert_eq!(t.cursor_shape(), None);
        assert_eq!(t.render_snapshot(None).cursor, None);
    }

    #[test]
    fn reset_clears_screen_and_title() {
        let mut t = TerminalEmulator::new(20, 5);
        t.feed_bytes(b"\x1b]2;t\x07junk\x1b[?1h");
        t.take_title_change();
        t.reset();
        assert_eq!(t.line_text(0).trim_end(), "");
        assert!(!t.app_cursor());
        assert_eq!(t.title(), None);
        assert_eq!(t.take_title_change(), Some(None));
        assert_eq!((t.cols(), t.rows()), (20, 5));
    }

    #[test]
    fn osc8_and_text_links() {
        let mut t = TerminalEmulator::new(60, 3);
        t.feed_bytes(
            b"a \x1b]8;;https://osc.example/x\x07label\x1b]8;;\x07 https://web.example/y.",
        );
        assert_eq!(
            t.link_at(3, 0),
            Some((2, 7, "https://osc.example/x".to_string()))
        );
        assert_eq!(t.link_at(1, 0), None);
        assert_eq!(
            t.link_at(10, 0),
            Some((8, 29, "https://web.example/y".to_string()))
        );
    }

    fn span(row: usize, start_col: usize, end_col: usize) -> LinkSpan {
        LinkSpan {
            row,
            start_col,
            end_col,
        }
    }

    #[test]
    fn a_url_wrapped_onto_a_second_row_is_one_link_from_either_row() {
        let mut t = TerminalEmulator::new(20, 5);
        t.feed_bytes(b"see https://example.com/abc/def next");
        let want = LinkHit {
            uri: "https://example.com/abc/def".into(),
            spans: vec![span(0, 4, 20), span(1, 0, 11)],
        };
        assert_eq!(t.link_hit_at(5, 0), Some(want.clone()));
        assert_eq!(t.link_hit_at(19, 0), Some(want.clone()));
        assert_eq!(t.link_hit_at(2, 1), Some(want.clone()));
        assert_eq!(t.link_hit_at(1, 0), None);
        assert_eq!(t.link_hit_at(13, 1), None);
        assert_eq!(
            t.link_at(3, 1),
            Some((0, 11, "https://example.com/abc/def".to_string())),
            "link_at gives the whole URI with this row's part of it"
        );
    }

    #[test]
    fn a_url_wrapped_across_three_rows_is_one_link_from_each_row() {
        let mut t = TerminalEmulator::new(10, 5);
        t.feed_bytes(b"https://a.io/0123456789abcdef");
        let want = LinkHit {
            uri: "https://a.io/0123456789abcdef".into(),
            spans: vec![span(0, 0, 10), span(1, 0, 10), span(2, 0, 9)],
        };
        for (col, row) in [(0, 0), (9, 0), (4, 1), (8, 2)] {
            assert_eq!(t.link_hit_at(col, row), Some(want.clone()), "({col}, {row})");
        }
        assert_eq!(t.link_hit_at(9, 2), None);
    }

    #[test]
    fn a_hard_line_break_ends_the_url_even_when_the_row_is_full() {
        let mut t = TerminalEmulator::new(20, 5);
        t.feed_bytes(b"https://x.io/aaaaaaa\r\n/more\r\nhttps://y.io\r\nz");
        assert_eq!(t.line_text(0), "https://x.io/aaaaaaa", "the URL fills the row exactly");
        assert_eq!(
            t.link_hit_at(3, 0),
            Some(LinkHit {
                uri: "https://x.io/aaaaaaa".into(),
                spans: vec![span(0, 0, 20)],
            })
        );
        assert_eq!(t.link_hit_at(1, 1), None);
        assert_eq!(t.link_hit_at(0, 3), None);
        assert_eq!(
            t.link_hit_at(0, 2).map(|h| h.uri),
            Some("https://y.io".to_string())
        );
    }

    #[test]
    fn wide_characters_before_and_inside_a_wrapped_url_keep_their_columns() {
        let mut t = TerminalEmulator::new(12, 4);
        t.feed_bytes("日本 https://w.io/xyz".as_bytes());
        let want = LinkHit {
            uri: "https://w.io/xyz".into(),
            spans: vec![span(0, 5, 12), span(1, 0, 9)],
        };
        assert_eq!(t.link_hit_at(6, 0), Some(want.clone()));
        assert_eq!(t.link_hit_at(8, 1), Some(want));
        assert_eq!(t.link_hit_at(1, 0), None);

        let mut t = TerminalEmulator::new(15, 4);
        t.feed_bytes("https://x.io/a日c".as_bytes());
        assert_eq!(
            t.link_hit_at(2, 0),
            Some(LinkHit {
                uri: "https://x.io/a日c".into(),
                spans: vec![span(0, 0, 14), span(1, 0, 3)],
            }),
            "a wide character pushed to the next row leaves a spacer that is not part of the text"
        );
    }

    #[test]
    fn a_wrapped_url_half_in_history_is_found_whole() {
        let mut t = TerminalEmulator::new(20, 3);
        t.feed_bytes(b"https://example.com/abc/def\r\none\r\ntwo");
        assert_eq!(t.line_text(0).trim_end(), "abc/def", "the URL's first row went into history");
        assert_eq!(
            t.link_hit_at(2, 0),
            Some(LinkHit {
                uri: "https://example.com/abc/def".into(),
                spans: vec![span(0, 0, 7)],
            }),
            "only the visible part is underlined, but the URI is whole"
        );
        t.scroll_lines(-1);
        assert_eq!(
            t.link_hit_at(2, 0),
            Some(LinkHit {
                uri: "https://example.com/abc/def".into(),
                spans: vec![span(0, 0, 20), span(1, 0, 7)],
            })
        );
    }

    #[test]
    fn an_osc8_link_wins_over_a_url_in_its_text_even_when_wrapped() {
        let mut t = TerminalEmulator::new(20, 4);
        t.feed_bytes(b"\x1b]8;;https://osc.example/t\x07https://shown.example/wrap\x1b]8;;\x07");
        assert_eq!(
            t.link_hit_at(3, 0),
            Some(LinkHit {
                uri: "https://osc.example/t".into(),
                spans: vec![span(0, 0, 20)],
            })
        );
        assert_eq!(
            t.link_hit_at(2, 1).map(|h| h.uri),
            Some("https://osc.example/t".to_string())
        );
    }

    #[test]
    fn hovered_link_spans_reach_the_snapshot_on_visible_rows_only() {
        let t = TerminalEmulator::new(20, 3);
        let snap = t.render_snapshot_with_links(&[span(0, 4, 20), span(1, 0, 3), span(7, 0, 3)]);
        assert_eq!(snap.hovered_links, vec![span(0, 4, 20), span(1, 0, 3)]);
        assert_eq!(t.render_snapshot(Some(span(2, 1, 2))).hovered_links, vec![span(2, 1, 2)]);
        assert!(t.render_snapshot(None).hovered_links.is_empty());
    }

    #[test]
    fn the_view_can_be_put_at_an_exact_place_in_history() {
        let mut t = TerminalEmulator::new(10, 5);
        t.feed_bytes(&(0..50).map(|i| format!("{i}\r\n")).collect::<String>().into_bytes());
        let history = t.history_size();
        t.set_display_offset(7);
        assert_eq!(t.display_offset(), 7);
        t.set_display_offset(3);
        assert_eq!(t.display_offset(), 3);
        t.set_display_offset(usize::MAX);
        assert_eq!(t.display_offset(), history);
        t.set_display_offset(0);
        assert_eq!(t.display_offset(), 0);
    }

    #[test]
    fn the_cursor_blinks_only_when_the_program_asks() {
        let mut t = TerminalEmulator::new(20, 5);
        let blinking = |t: &TerminalEmulator| t.render_snapshot(None).cursor.map(|c| c.blinking);
        assert_eq!(blinking(&t), Some(false), "the default bar is steady, as deck.html sets it");
        t.feed_bytes(b"\x1b[5 q");
        assert_eq!(blinking(&t), Some(true));
        t.feed_bytes(b"\x1b[6 q");
        assert_eq!(blinking(&t), Some(false));
        t.feed_bytes(b"\x1b[1 q");
        assert_eq!(blinking(&t), Some(true));
        t.feed_bytes(b"\x1b[0 q");
        assert_eq!(blinking(&t), Some(false), "DECSCUSR 0 goes back to the steady default");
        t.feed_bytes(b"\x1b[?12h");
        assert_eq!(blinking(&t), Some(true));
    }

    #[test]
    fn synchronized_update_is_held_until_its_end() {
        let mut t = TerminalEmulator::new(20, 3);
        t.feed_bytes(b"\x1b[?2026hheld");
        assert!(t.sync_deadline().is_some());
        assert_eq!(t.line_text(0).trim_end(), "");
        t.feed_bytes(b"\x1b[?2026l");
        assert_eq!(t.line_text(0).trim_end(), "held");
        t.feed_bytes(b"\x1b[?2026hlate");
        let deadline = t.sync_deadline().unwrap();
        assert!(!t.flush_sync_if_due(deadline - std::time::Duration::from_millis(1)));
        assert!(t.flush_sync_if_due(deadline));
        assert_eq!(t.line_text(0).trim_end(), "heldlate");
    }

    #[test]
    fn wheel_routing_matches_xterm() {
        let none = MouseMods::default();
        assert_eq!(
            wheel_action(TermMode::empty(), -3, 0, 0, none),
            WheelAction::Scroll(-3)
        );
        assert_eq!(
            wheel_action(TermMode::ALT_SCREEN, -3, 0, 0, none),
            WheelAction::Write(b"\x1b[A".to_vec())
        );
        assert_eq!(
            wheel_action(TermMode::ALT_SCREEN | TermMode::APP_CURSOR, 1, 0, 0, none),
            WheelAction::Write(b"\x1bOB".to_vec())
        );
        let sgr = TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE;
        assert_eq!(
            wheel_action(sgr, -1, 4, 2, none),
            WheelAction::Write(b"\x1b[<64;5;3M".to_vec())
        );
        assert_eq!(
            wheel_action(sgr, 3, 0, 0, none),
            WheelAction::Write(b"\x1b[<65;1;1M".to_vec())
        );
        assert_eq!(
            wheel_action(TermMode::MOUSE_REPORT_CLICK, -1, 0, 0, none),
            WheelAction::Write(vec![0x1b, b'[', b'M', 32 + 64, 33, 33])
        );
    }

    #[test]
    fn mouse_reports() {
        let sgr = TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE;
        let none = MouseMods::default();
        assert_eq!(
            mouse_report(
                TermMode::empty(),
                MouseReportKind::Press(MouseButtonKind::Left),
                0,
                0,
                none
            ),
            None
        );
        assert_eq!(
            mouse_report(
                sgr,
                MouseReportKind::Press(MouseButtonKind::Left),
                2,
                3,
                none
            ),
            Some(b"\x1b[<0;3;4M".to_vec())
        );
        assert_eq!(
            mouse_report(
                sgr,
                MouseReportKind::Release(MouseButtonKind::Right),
                0,
                0,
                none
            ),
            Some(b"\x1b[<2;1;1m".to_vec())
        );
        assert_eq!(
            mouse_report(
                sgr,
                MouseReportKind::Drag(MouseButtonKind::Left),
                0,
                0,
                none
            ),
            None
        );
        let drag = sgr | TermMode::MOUSE_DRAG;
        assert_eq!(
            mouse_report(
                drag,
                MouseReportKind::Drag(MouseButtonKind::Left),
                0,
                0,
                MouseMods { ctrl: true, ..none }
            ),
            Some(b"\x1b[<48;1;1M".to_vec())
        );
        assert_eq!(
            mouse_report(
                TermMode::MOUSE_REPORT_CLICK,
                MouseReportKind::Release(MouseButtonKind::Left),
                0,
                0,
                none
            ),
            Some(vec![0x1b, b'[', b'M', 32 + 3, 33, 33])
        );
    }
}
