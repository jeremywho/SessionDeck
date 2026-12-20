use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use gpui_kit::prelude::*;
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::{
    AnyElement, Context, Div, Entity, FontFeatures, FontWeight, Hsla, ScrollHandle, SharedString, Subscription, Task,
    Window, canvas, div, px,
};
use sd_protocol::{Board, BoardAgent, BoardRow, BoardSection};

use super::modals::{Tone, button, dot, tip};
use crate::state::{AppActionSink, AppCommand, AppState};
use crate::theme::DeckPalette;

const TICK: Duration = Duration::from_secs(10);
const GH_INSTALL_URL: &str = "https://cli.github.com";
/// Where prs.css's `@container (max-width: 420px)` takes over.
pub const NARROW_AT: f32 = 420.0;

/// Whether a pane this wide drops the repo label and lets the second line wrap; a pane not yet
/// laid out (width 0) is not narrow.
pub fn is_narrow(width: f32) -> bool {
    width > 0.0 && width <= NARROW_AT
}

pub fn parse_time(iso: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(iso.trim()).ok().map(|t| t.with_timezone(&Utc))
}

/// "12s ago", "4m ago", "3h ago" (`ago` in prs.js); empty when there is no time.
pub fn ago(iso: Option<&str>, now: DateTime<Utc>) -> String {
    let Some(at) = iso.and_then(parse_time) else { return String::new() };
    let s = (now - at).num_milliseconds().max(0) as f64 / 1000.0;
    let s = s.round() as i64;
    if s < 60 {
        format!("{s}s ago")
    } else if s < 3600 {
        format!("{}m ago", s / 60)
    } else {
        format!("{}h ago", s / 3600)
    }
}

/// A whole span at least a minute long: "5m", "3h", "4d" (`span` in prs.js).
pub fn span(iso: &str, now: DateTime<Utc>) -> String {
    let m = parse_time(iso).map(|at| (now - at).num_minutes()).unwrap_or(0).max(1);
    if m < 60 {
        format!("{m}m")
    } else if m < 48 * 60 {
        format!("{}h", m / 60)
    } else {
        format!("{}d", m / 1440)
    }
}

pub fn age_text(created: &str, last_commit: Option<&str>, now: DateTime<Utc>) -> String {
    let mut text = format!("opened {} ago", span(created, now));
    if let Some(commit) = last_commit.filter(|c| !c.is_empty()) {
        text.push_str(&format!(", last commit {} ago", span(commit, now)));
    }
    text
}

/// What the CI dot's tooltip lists: failed checks, then running and queued ones; for a series, each
/// member that is not green on a line of its own.
pub fn ci_tip(row: &BoardRow, now: DateTime<Utc>) -> String {
    if row.series_count > 0 {
        return row
            .members
            .iter()
            .filter(|m| m.ci != "success")
            .map(|m| format!("#{}: {}", m.number, ci_tip(m, now).replace('\n', "; ")))
            .collect::<Vec<_>>()
            .join("\n");
    }
    let failed = row.checks.iter().filter(|c| c.state == "failure").map(|c| format!("Failed: {}", c.name));
    let pending = row.checks.iter().filter(|c| c.state == "pending").map(|c| match &c.started_at {
        Some(at) => format!("Running {}: {}", span(at, now), c.name),
        None => format!("Queued: {}", c.name),
    });
    let lines: Vec<String> = failed.chain(pending).collect();
    if !lines.is_empty() {
        return lines.join("\n");
    }
    match row.ci.as_str() {
        "success" => "All checks passed".into(),
        "none" => "No checks".into(),
        _ => String::new(),
    }
}

pub fn is_stale(board: &Board, now: DateTime<Utc>) -> bool {
    board
        .fetched_at
        .as_deref()
        .and_then(parse_time)
        .is_some_and(|at| (now - at).num_milliseconds() as f64 / 1000.0 > f64::from(board.stale_after_seconds))
}

pub fn state_word(state: &str) -> String {
    match state.to_ascii_lowercase().as_str() {
        "awaiting" => "awaiting input".into(),
        "working" | "idle" | "error" | "scheduled" => state.to_ascii_lowercase(),
        _ => state.to_string(),
    }
}

pub fn section_count(section: &BoardSection) -> String {
    if section.collapsed { format!("{} hidden", section.count) } else { section.count.to_string() }
}

pub fn repo_label(repo: &str) -> &str {
    repo.rsplit('/').next().unwrap_or(repo)
}

fn ci_color(ci: &str, p: &DeckPalette) -> Hsla {
    match ci {
        "success" => p.pr_green,
        "pending" => p.pr_amber,
        "failure" => p.pr_red,
        _ => p.fg3,
    }
}

fn band_color(band: i32, p: &DeckPalette) -> Hsla {
    match band {
        1 => p.pr_red,
        2 => p.pr_amber,
        4 => p.pr_green,
        _ => p.fg2,
    }
}

fn agent_state_color(state: &str, p: &DeckPalette) -> Hsla {
    match state.to_ascii_lowercase().as_str() {
        "awaiting" => p.pr_amber,
        "error" => p.pr_red,
        _ => p.fg3,
    }
}

fn tabular() -> FontFeatures {
    FontFeatures(Arc::new(vec![("tnum".into(), 1)]))
}

pub struct PrPaneView {
    state: Entity<AppState>,
    sink: AppActionSink,
    scroll: ScrollHandle,
    width: Rc<Cell<f32>>,
    _state_changed: Subscription,
    _tick: Task<()>,
}

impl PrPaneView {
    pub fn new(state: Entity<AppState>, sink: AppActionSink, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let _state_changed = cx.observe(&state, |_, _, cx| cx.notify());
        let _tick = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(TICK).await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        });
        Self { state, sink, scroll: ScrollHandle::new(), width: Rc::new(Cell::new(0.0)), _state_changed, _tick }
    }

    pub fn state(&self) -> &Entity<AppState> {
        &self.state
    }

    pub fn sink(&self) -> &AppActionSink {
        &self.sink
    }

    fn send(&self, cmd: AppCommand) -> impl Fn(&mut Window, &mut gpui_kit::App) + 'static {
        let sink = self.sink.clone();
        move |_, _| sink(cmd.clone())
    }

    /// Records the pane's width as it is laid out, and draws again when that crosses `NARROW_AT`.
    fn width_recorder(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let width = self.width.clone();
        let entity = cx.entity_id();
        canvas(
            move |bounds, _, cx| {
                let now = f32::from(bounds.size.width);
                if is_narrow(width.replace(now)) != is_narrow(now) {
                    // gpui drops a notify made while a frame is being drawn; this one is made once it is done.
                    cx.defer(move |cx| cx.notify(entity));
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .inset_0()
    }

    fn header(&self, board: &Board, now: DateTime<Utc>, p: &DeckPalette) -> Option<Div> {
        if board.status != "ok" {
            return None;
        }
        let stale = is_stale(board, now);
        let mut updated = div()
            .id("sd-prs-updated")
            .text_xs()
            .text_color(if stale { p.pr_amber } else { p.fg3 })
            .child(format!("Updated {}", ago(board.fetched_at.as_deref(), now)));
        if !board.error.is_empty() {
            updated = updated.tooltip(tip(board.error.clone()));
        }
        Some(
            div()
                .flex()
                .items_baseline()
                .gap_2()
                .pb_2()
                .child(div().font_weight(FontWeight::SEMIBOLD).child(format!("{} open", board.total)))
                .child(div().flex_1())
                .child(updated),
        )
    }

    fn note(&self, body: AnyElement, retry: bool, p: &DeckPalette) -> Div {
        div()
            .flex()
            .flex_col()
            .items_start()
            .gap_3()
            .py_4()
            .text_color(p.fg2)
            .child(body)
            .when(retry, |d| {
                d.child(button("sd-prs-retry", "Refresh", Tone::Plain, true, self.send(AppCommand::RefreshPrs)))
            })
    }

    fn status_note(&self, board: &Board, p: &DeckPalette) -> Option<Div> {
        let text = |s: String| div().child(s).into_any_element();
        Some(match board.status.as_str() {
            "loading" => self.note(text("Loading pull requests".into()), false, p),
            "gh-missing" => {
                let open = self.send(AppCommand::OpenLink(GH_INSTALL_URL.into()));
                let body = div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .child("The GitHub CLI (gh) was not found. Install it from")
                    .child(
                        div()
                            .id("sd-prs-gh-link")
                            .text_color(p.blue)
                            .cursor_pointer()
                            .hover(|s| s.underline())
                            .child("cli.github.com")
                            .on_click(move |_, w, cx| open(w, cx)),
                    )
                    .into_any_element();
                self.note(body, true, p)
            }
            "gh-auth" => {
                let body = div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .child("gh is not signed in. Run")
                    .child(div().font_family(crate::theme::mono_font()).text_xs().child("gh auth login"))
                    .child("in a terminal.")
                    .into_any_element();
                self.note(body, true, p)
            }
            "failed" => self.note(text(format!("Pull requests could not be loaded: {}", board.error)), true, p),
            _ if board.total == 0 => self.note(text("No open pull requests".into()), false, p),
            _ => return None,
        })
    }

    fn section_header(&self, section: &BoardSection, p: &DeckPalette) -> Div {
        let toggle = self.send(AppCommand::TogglePrSection(section.name.clone()));
        let verb = if section.collapsed { "Show" } else { "Hide" };
        div()
            .flex()
            .items_baseline()
            .gap_2()
            .mt(px(14.))
            .mb_1()
            .font_weight(FontWeight::SEMIBOLD)
            .child(
                div()
                    .id(SharedString::from(format!("sd-prs-section-{}", section.name)))
                    .cursor_pointer()
                    .hover(|s| s.underline())
                    .tooltip(tip(format!("{verb} the {} pull requests", section.name.to_lowercase())))
                    .child(section.name.clone())
                    .on_click(move |_, w, cx| toggle(w, cx)),
            )
            .child(
                div()
                    .font_weight(FontWeight::NORMAL)
                    .text_color(p.fg3)
                    .font_features(tabular())
                    .child(section_count(section)),
            )
    }

    fn agent(&self, key: &str, i: usize, a: &BoardAgent, narrow: bool, p: &DeckPalette) -> Div {
        let id = SharedString::from(format!("sd-prs-agent-{key}-{i}"));
        let name = if a.clickable {
            let focus = self.send(AppCommand::FocusSessionById(a.session_id.clone()));
            div()
                .id(id)
                .text_color(p.pr_blue)
                .cursor_pointer()
                .hover(|s| s.underline())
                .when(!a.tip.is_empty(), |d| d.tooltip(tip(a.tip.clone())))
                .child(a.name.clone())
                .on_click(move |_, w, cx| focus(w, cx))
        } else {
            div().id(id).text_color(p.fg2).when(!a.tip.is_empty(), |d| d.tooltip(tip(a.tip.clone()))).child(a.name.clone())
        };
        shrink(div().flex().gap_1(), narrow)
            .child(name)
            .child(div().text_color(agent_state_color(&a.state, p)).child(state_word(&a.state)))
            .when(a.via_codex, |d| d.child(div().text_color(p.fg3).child("via Codex")))
    }

    fn row(&self, r: &BoardRow, now: DateTime<Utc>, narrow: bool, p: &DeckPalette, out: &mut Vec<AnyElement>) {
        let first = out.is_empty();
        let key = r.key.clone();
        let series = r.is_series();
        let ci = div()
            .id(SharedString::from(format!("sd-prs-ci-{key}")))
            .flex_none()
            .child(dot(ci_color(&r.ci, p), 10.))
            .tooltip(tip(ci_tip(r, now)));
        let title: AnyElement = if series {
            let toggle = self.send(AppCommand::TogglePrSeries(r.series_key().unwrap_or_default().to_string()));
            let verb = if r.expanded { "Hide" } else { "Show" };
            div()
                .flex()
                .flex_1()
                .min_w_0()
                .gap_2()
                .items_baseline()
                .child(
                    div()
                        .id(SharedString::from(format!("sd-prs-series-{key}")))
                        .min_w_0()
                        .truncate()
                        .cursor_pointer()
                        .hover(|s| s.underline())
                        .tooltip(tip(format!("{verb} the {} pull requests", r.series_count)))
                        .child(format!("{} {}", if r.expanded { "▾" } else { "▸" }, r.title))
                        .on_click(move |_, w, cx| toggle(w, cx)),
                )
                .child(div().flex_none().text_xs().text_color(p.fg3).child(format!("{} PRs", r.series_count)))
                .into_any_element()
        } else {
            let open = self.send(AppCommand::OpenLink(r.url.clone()));
            div()
                .flex()
                .flex_1()
                .min_w_0()
                .gap_2()
                .items_baseline()
                .child(div().flex_none().text_color(p.fg3).font_features(tabular()).child(format!("#{}", r.number)))
                .child(
                    div()
                        .id(SharedString::from(format!("sd-prs-title-{key}")))
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .cursor_pointer()
                        .hover(|s| s.underline())
                        .tooltip(tip(r.title.clone()))
                        .child(r.title.clone())
                        .on_click(move |_, w, cx| open(w, cx)),
                )
                .into_any_element()
        };
        let line1 = div()
            .flex()
            .items_center()
            .gap_2()
            .min_w_0()
            .child(ci)
            .child(title)
            .when(!r.marker.is_empty(), |d| d.child(div().flex_none().text_xs().text_color(p.fg3).child(r.marker.clone())))
            .when(!narrow, |d| {
                d.child(
                    div()
                        .debug_selector(|| "sd-prs-repo".into())
                        .flex_none()
                        .text_xs()
                        .text_color(p.fg3)
                        .child(repo_label(&r.repo).to_string()),
                )
            });

        let mut line2 = div()
            .flex()
            .flex_wrap()
            .items_baseline()
            .gap_x_2()
            .gap_y(px(2.))
            .mt(px(2.))
            .pl(px(18.))
            .text_xs()
            .child(
                shrink(div().id(SharedString::from(format!("sd-prs-action-{key}"))), narrow)
                    .text_color(band_color(r.band, p))
                    .when(!r.action_tip.is_empty(), |d| d.tooltip(tip(r.action_tip.clone())))
                    .child(r.action.clone()),
            );
        for (i, a) in r.agents.iter().enumerate() {
            line2 = line2.child(self.agent(&key, i, a, narrow, p));
        }
        if !r.local.is_empty() {
            line2 = line2.child(
                shrink(div().id(SharedString::from(format!("sd-prs-local-{key}"))), narrow)
                    .text_color(p.pr_amber)
                    .when(!r.local_tip.is_empty(), |d| d.tooltip(tip(r.local_tip.clone())))
                    .child(r.local.clone()),
            );
        }
        line2 = line2.child(
            shrink(div(), narrow)
                .when(!narrow, |d| d.ml_auto())
                .text_color(p.fg3)
                .font_features(tabular())
                .child(age_text(&r.created_at, r.last_commit_at.as_deref(), now)),
        );

        out.push(
            div()
                .py(px(6.))
                .pl(px(r.depth.max(0) as f32 * 20.))
                .when(!first, |d| d.border_t_1().border_color(p.pr_line))
                .child(line1)
                .child(line2)
                .into_any_element(),
        );
        if series && r.expanded {
            for m in &r.members {
                self.row(m, now, narrow, p, out);
            }
        }
    }
}

/// A line-two part that keeps its width, or, in a narrow pane, gives way and wraps
/// (`.prs-line2 > * { flex: 0 1 auto; min-width: 0 }`).
fn shrink<E: Styled>(e: E, narrow: bool) -> E {
    if narrow { e.flex_initial().min_w_0() } else { e.flex_none() }
}

impl Render for PrPaneView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = DeckPalette::get(cx);
        let now = Utc::now();
        let board = self.state.read(cx).prs.clone();
        let narrow = is_narrow(self.width.get());
        let mut body = div()
            .id("sd-prs-body")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .px(px(14.))
            .pt_2()
            .pb_4()
            .children(self.header(&board, now, &p));
        for w in &board.warnings {
            body = body.child(div().pb_2().text_xs().text_color(p.pr_amber).child(w.clone()));
        }
        if let Some(note) = self.status_note(&board, &p) {
            body = body.child(note);
        } else {
            for section in &board.sections {
                body = body.child(self.section_header(section, &p));
                if section.collapsed {
                    continue;
                }
                let mut rows = Vec::new();
                for r in &section.rows {
                    self.row(r, now, narrow, &p, &mut rows);
                }
                body = body.children(rows);
            }
        }
        div()
            .id("sd-prs")
            .relative()
            .size_full()
            .bg(p.terminal_bg)
            .text_color(p.fg)
            .text_sm()
            .child(self.width_recorder(cx))
            .child(body)
            .child(Scrollbar::vertical(&self.scroll))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sd_protocol::BoardCheck;

    fn at(iso: &str) -> DateTime<Utc> {
        parse_time(iso).unwrap()
    }

    #[test]
    fn times_parse_with_seven_fraction_digits_as_dotnet_writes_them() {
        assert_eq!(at("2026-12-18T09:00:00.1234567Z").timestamp(), at("2026-12-18T09:00:00Z").timestamp());
        assert!(parse_time("yesterday").is_none());
    }

    #[test]
    fn updated_ago_counts_seconds_then_minutes_then_hours() {
        let now = at("2026-12-18T10:00:00Z");
        assert_eq!(ago(Some("2026-12-18T09:59:55Z"), now), "5s ago");
        assert_eq!(ago(Some("2026-12-18T09:59:00.6Z"), now), "59s ago");
        assert_eq!(ago(Some("2026-12-18T09:58:59Z"), now), "1m ago");
        assert_eq!(ago(Some("2026-12-18T09:00:01Z"), now), "59m ago");
        assert_eq!(ago(Some("2026-12-18T07:00:00Z"), now), "3h ago");
        assert_eq!(ago(Some("2026-12-18T10:00:30Z"), now), "0s ago", "a clock ahead of ours is now");
        assert_eq!(ago(None, now), "");
    }

    #[test]
    fn spans_are_at_least_a_minute_and_days_from_two_days() {
        let now = at("2026-12-18T10:00:00Z");
        assert_eq!(span("2026-12-18T09:59:50Z", now), "1m");
        assert_eq!(span("2026-12-18T09:15:00Z", now), "45m");
        assert_eq!(span("2026-12-17T10:00:00Z", now), "24h");
        assert_eq!(span("2026-12-16T10:01:00Z", now), "47h");
        assert_eq!(span("2026-12-16T10:00:00Z", now), "2d");
        assert_eq!(age_text("2026-12-10T10:00:00Z", Some("2026-12-18T08:45:00Z"), now), "opened 8d ago, last commit 1h ago");
        assert_eq!(age_text("2026-12-18T09:00:00Z", None, now), "opened 1h ago");
        assert_eq!(age_text("2026-12-18T09:00:00Z", Some(""), now), "opened 1h ago");
    }

    #[test]
    fn the_board_is_stale_past_its_own_threshold() {
        let now = at("2026-12-18T10:00:00Z");
        let mut b = Board { fetched_at: Some("2026-12-18T09:57:31Z".into()), ..Board::default() };
        assert!(!is_stale(&b, now), "149 s is fresh at 150");
        b.fetched_at = Some("2026-12-18T09:57:29Z".into());
        assert!(is_stale(&b, now));
        b.stale_after_seconds = 300;
        assert!(!is_stale(&b, now));
        b.fetched_at = None;
        assert!(!is_stale(&b, now), "a board never fetched is loading, not stale");
    }

    fn check(name: &str, state: &str, started: Option<&str>) -> BoardCheck {
        BoardCheck { name: name.into(), state: state.into(), started_at: started.map(str::to_string) }
    }

    #[test]
    fn the_ci_tooltip_lists_failed_then_running_then_queued_checks() {
        let now = at("2026-12-18T10:00:00Z");
        let r = BoardRow {
            ci: "failure".into(),
            checks: vec![
                check("ui", "pending", None),
                check("build", "failure", Some("2026-12-18T09:00:00Z")),
                check("lint", "pending", Some("2026-12-18T09:48:00Z")),
            ],
            ..BoardRow::default()
        };
        assert_eq!(ci_tip(&r, now), "Failed: build\nQueued: ui\nRunning 12m: lint");
        let green = BoardRow { ci: "success".into(), ..BoardRow::default() };
        assert_eq!(ci_tip(&green, now), "All checks passed");
        assert_eq!(ci_tip(&BoardRow::default(), now), "No checks");
        let pending_no_checks = BoardRow { ci: "pending".into(), ..BoardRow::default() };
        assert_eq!(ci_tip(&pending_no_checks, now), "");
    }

    #[test]
    fn a_series_tooltip_names_each_member_that_is_not_green() {
        let now = at("2026-12-18T10:00:00Z");
        let member = |n: i32, ci: &str, checks: Vec<BoardCheck>| BoardRow { number: n, ci: ci.into(), checks, ..BoardRow::default() };
        let series = BoardRow {
            key: "series:a/b|t".into(),
            series_count: 3,
            members: vec![
                member(200, "pending", vec![check("teamcity", "pending", Some("2026-12-18T09:59:00Z"))]),
                member(201, "success", vec![]),
                member(202, "failure", vec![check("a", "failure", None), check("b", "failure", None)]),
            ],
            ..BoardRow::default()
        };
        assert_eq!(ci_tip(&series, now), "#200: Running 1m: teamcity\n#202: Failed: a; Failed: b");
    }

    #[test]
    fn words_counts_and_labels_match_prs_js() {
        assert_eq!(state_word("awaiting"), "awaiting input");
        assert_eq!(state_word("Working"), "working");
        assert_eq!(state_word("scheduled"), "scheduled");
        assert_eq!(state_word("Paused"), "Paused");
        let s = BoardSection { name: "Draft".into(), count: 3, collapsed: true, ..BoardSection::default() };
        assert_eq!(section_count(&s), "3 hidden");
        assert_eq!(section_count(&BoardSection { count: 4, ..BoardSection::default() }), "4");
        assert_eq!(repo_label("trainerroad/TrainerRoadWeb"), "TrainerRoadWeb");
        assert_eq!(repo_label("solo"), "solo");
    }

    #[test]
    fn a_pane_at_most_420_pixels_wide_is_narrow_as_prs_css_has_it() {
        assert!(!is_narrow(0.0), "a pane not laid out yet keeps the wide layout");
        assert!(is_narrow(300.0));
        assert!(is_narrow(420.0));
        assert!(!is_narrow(420.5));
        assert!(!is_narrow(900.0));
    }

    struct Column {
        pane: Entity<PrPaneView>,
        width: f32,
        _seen: Subscription,
    }

    impl Render for Column {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div().w(px(self.width)).h(px(500.)).child(self.pane.clone())
        }
    }

    fn draw(cx: &mut gpui_test::VisualTestContext) {
        cx.run_until_parked();
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        cx.run_until_parked();
    }

    #[test]
    fn a_column_narrowed_to_420_pixels_or_less_redraws_itself_narrow_without_waiting_for_the_clock() {
        let mut app = gpui_test::TestAppContext::single();
        app.update(gpui_kit::init);
        let row = BoardRow { key: "a/web#7".into(), number: 7, title: "Fix it".into(), repo: "a/web".into(), ..BoardRow::default() };
        let section = BoardSection { name: "Open".into(), count: 1, rows: vec![row], ..BoardSection::default() };
        let board = Board { status: "ok".into(), total: 1, sections: vec![section], ..Board::default() };
        let asked = Rc::new(Cell::new(0usize));
        let counted = asked.clone();
        let (column, cx) = app.add_window_view(move |window, cx| {
            let state = cx.new(|_| AppState { prs: board, ..AppState::default() });
            let sink: AppActionSink = Arc::new(|_| {});
            let pane = cx.new(|cx| PrPaneView::new(state, sink, window, cx));
            let _seen = cx.observe(&pane, move |_, _, cx| {
                counted.set(counted.get() + 1);
                cx.notify();
            });
            Column { pane, width: 600., _seen }
        });
        let resize = |width: f32, cx: &mut gpui_test::VisualTestContext| {
            column.update(cx, |c, cx| {
                c.width = width;
                cx.notify();
            });
            draw(cx);
        };
        draw(cx);
        draw(cx);
        assert!(cx.debug_bounds("sd-prs-repo").is_some(), "a wide pane shows the repo");
        let wide = asked.get();

        resize(400., cx);
        assert_eq!(asked.get(), wide + 1, "the frame that finds the pane narrow asks for another, after it is drawn");
        draw(cx);
        assert!(cx.debug_bounds("sd-prs-repo").is_none(), "the narrow pane drops the repo label");

        resize(410., cx);
        assert_eq!(asked.get(), wide + 1, "a width that stays narrow asks for nothing");
        resize(800., cx);
        assert_eq!(asked.get(), wide + 2);
        draw(cx);
        assert!(cx.debug_bounds("sd-prs-repo").is_some());
    }

    #[test]
    fn a_series_toggles_by_its_key_without_the_prefix() {
        let r = BoardRow { key: "series:trainerroad/web|Cleanup".into(), ..BoardRow::default() };
        assert_eq!(r.series_key(), Some("trainerroad/web|Cleanup"));
    }
}
