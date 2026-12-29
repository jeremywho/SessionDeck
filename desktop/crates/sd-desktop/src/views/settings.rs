use chrono::{DateTime, Local, TimeZone, Utc};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::switch::Switch;
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Context, Div, Entity, FocusHandle, FontWeight, KeyDownEvent, MouseButton, MouseDownEvent,
    ScrollHandle, SharedString, Subscription, Task, Window, canvas, div, fill, point, px, size,
};
use sd_protocol::{
    DeviceInfo, GatewayPatch, PairCodeResponse, ROW_ORDER_NAME, ROW_ORDER_STATE, RelayPatch, RelaySettings,
    RelayStatus, Settings, SettingsPatch,
};

use super::modals::{Tone, button, is_escape, pill, section_title, tip};
use crate::state::{ActiveOverlay, AppActionSink, AppCommand, AppState, SettingsNotice};
use crate::theme::DeckPalette;

pub const DEFAULT_TERMINAL_FONT: &str = "CaskaydiaCove NF";
pub const FONT_SIZE_MIN: f64 = 8.0;
pub const FONT_SIZE_MAX: f64 = 28.0;
pub const SCHEMES: [&str; 3] = ["Campbell", "One Half Dark", "Deck"];
const QR_MODULE_PX: f32 = 4.0;
const QR_QUIET_MODULES: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    Font,
    FontSize,
    HibernateHours,
    Port,
    RelayUrl,
    RelayKey,
    ClaudeFlags,
    CodexFlags,
}

const FIELDS: [Field; 8] = [
    Field::Font,
    Field::FontSize,
    Field::HibernateHours,
    Field::Port,
    Field::RelayUrl,
    Field::RelayKey,
    Field::ClaudeFlags,
    Field::CodexFlags,
];

pub const HIBERNATE_HOURS_MAX: i32 = 720;

/// Hours before an untouched chat session hibernates (0 disables auto-hibernation; up to 30 days).
pub fn hibernate_hours_value(typed: &str) -> Option<i32> {
    let v: i32 = typed.trim().parse().ok()?;
    (0..=HIBERNATE_HOURS_MAX).contains(&v).then_some(v)
}

/// A dev build says where the switch takes effect instead of promising what it cannot do.
pub fn run_on_login_hint(applies: bool) -> &'static str {
    if applies { "Start automatically when you sign in to Windows." } else { "Run at login applies to the installed app." }
}

pub fn version_label() -> String {
    format!("v{}", crate::updater::current_version())
}

pub fn font_value(typed: &str) -> String {
    let t = typed.trim();
    if t.is_empty() { DEFAULT_TERMINAL_FONT.into() } else { t.into() }
}

/// A font size the deck accepts, or `None` to put the saved one back.
pub fn font_size_value(typed: &str) -> Option<f64> {
    let v: f64 = typed.trim().parse().ok()?;
    v.is_finite().then(|| v.round().clamp(FONT_SIZE_MIN, FONT_SIZE_MAX))
}

/// A listening port the gateway can take (the WPF box allowed 1024 to 65535), or `None`.
pub fn port_value(typed: &str) -> Option<u16> {
    typed.trim().parse::<u16>().ok().filter(|p| *p >= 1024)
}

/// `SettingsWindow.Save_Click`: trimmed, no trailing slash, `https://` when no scheme is given, and
/// the default URL when left empty.
pub fn relay_url_value(typed: &str) -> String {
    let mut url = typed.trim().trim_end_matches('/').to_string();
    if !url.is_empty() && !url.contains("://") {
        url = format!("https://{url}");
    }
    if url.is_empty() { RelaySettings::default().public_url } else { url }
}

fn gateway(patch: GatewayPatch) -> SettingsPatch {
    SettingsPatch { gateway: Some(patch), ..SettingsPatch::default() }
}

fn relay(patch: RelayPatch) -> SettingsPatch {
    gateway(GatewayPatch { relay: Some(patch), ..GatewayPatch::default() })
}

/// The patch a committed text field sends, or `None` when nothing changed. `Err` means the text is
/// not a value the setting can take and the field should show the saved one again.
fn field_patch(field: Field, typed: &str, s: &Settings) -> Result<Option<SettingsPatch>, ()> {
    let changed = |patch: SettingsPatch, same: bool| Ok((!same).then_some(patch));
    match field {
        Field::Font => {
            let v = font_value(typed);
            changed(SettingsPatch { terminal_font: Some(v.clone()), ..SettingsPatch::default() }, v == s.terminal_font)
        }
        Field::FontSize => {
            let v = font_size_value(typed).ok_or(())?;
            changed(SettingsPatch { terminal_font_size: Some(v), ..SettingsPatch::default() }, v == s.terminal_font_size)
        }
        Field::HibernateHours => {
            let v = hibernate_hours_value(typed).ok_or(())?;
            changed(SettingsPatch { hibernate_idle_hours: Some(v), ..SettingsPatch::default() }, v == s.hibernate_idle_hours)
        }
        Field::Port => {
            let v = port_value(typed).ok_or(())?;
            changed(gateway(GatewayPatch { port: Some(v), ..GatewayPatch::default() }), v == s.gateway.port)
        }
        Field::RelayUrl => {
            let v = relay_url_value(typed);
            changed(relay(RelayPatch { public_url: Some(v.clone()), ..RelayPatch::default() }), v == s.gateway.relay.public_url)
        }
        Field::RelayKey => {
            let v = typed.trim().to_string();
            changed(relay(RelayPatch { key: Some(v.clone()), ..RelayPatch::default() }), v == s.gateway.relay.key)
        }
        Field::ClaudeFlags => {
            let v = typed.trim().to_string();
            changed(SettingsPatch { resume_flags: Some(v.clone()), ..SettingsPatch::default() }, v == s.resume_flags)
        }
        Field::CodexFlags => {
            let v = typed.trim().to_string();
            changed(SettingsPatch { codex_flags: Some(v.clone()), ..SettingsPatch::default() }, v == s.codex_flags)
        }
    }
}

fn saved_text(field: Field, s: &Settings) -> String {
    match field {
        Field::Font => s.terminal_font.clone(),
        Field::FontSize => format!("{}", s.terminal_font_size),
        Field::HibernateHours => s.hibernate_idle_hours.to_string(),
        Field::Port => s.gateway.port.to_string(),
        Field::RelayUrl => s.gateway.relay.public_url.clone(),
        Field::RelayKey => s.gateway.relay.key.clone(),
        Field::ClaudeFlags => s.resume_flags.clone(),
        Field::CodexFlags => s.codex_flags.clone(),
    }
}

#[cfg(windows)]
fn os_random(buf: &mut [u8]) -> bool {
    #[link(name = "bcrypt")]
    unsafe extern "system" {
        fn BCryptGenRandom(algorithm: *mut std::ffi::c_void, buffer: *mut u8, length: u32, flags: u32) -> i32;
    }
    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x2;
    let Ok(len) = u32::try_from(buf.len()) else { return false };
    let status = unsafe { BCryptGenRandom(std::ptr::null_mut(), buf.as_mut_ptr(), len, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    status == 0
}

#[cfg(not(windows))]
fn os_random(buf: &mut [u8]) -> bool {
    use std::io::Read as _;
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(buf)).is_ok()
}

/// A new relay key: 32 bytes from the system's secure generator as lowercase hex, as the WPF button made.
pub fn generate_relay_key() -> Option<String> {
    let mut bytes = [0u8; 32];
    os_random(&mut bytes).then(|| bytes.iter().map(|b| format!("{b:02x}")).collect())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QrMatrix {
    pub width: usize,
    pub dark: Vec<bool>,
}

impl QrMatrix {
    pub fn is_dark(&self, x: usize, y: usize) -> bool {
        x < self.width && y < self.width && self.dark[y * self.width + x]
    }

    /// Each horizontal run of dark modules as `(row, first column, length)`: one quad each.
    pub fn runs(&self) -> Vec<(usize, usize, usize)> {
        let mut runs = Vec::new();
        for y in 0..self.width {
            let mut x = 0;
            while x < self.width {
                if self.is_dark(x, y) {
                    let start = x;
                    while x < self.width && self.is_dark(x, y) {
                        x += 1;
                    }
                    runs.push((y, start, x - start));
                } else {
                    x += 1;
                }
            }
        }
        runs
    }
}

/// The pairing payload as a QR module matrix, error correction M as the WPF window used.
pub fn qr_matrix(payload: &str) -> Option<QrMatrix> {
    let code = qrcode::QrCode::with_error_correction_level(payload.as_bytes(), qrcode::EcLevel::M).ok()?;
    let dark = code.to_colors().into_iter().map(|c| c == qrcode::Color::Dark).collect();
    Some(QrMatrix { width: code.width(), dark })
}

fn qr_element(matrix: QrMatrix) -> AnyElement {
    let side = (matrix.width + 2 * QR_QUIET_MODULES) as f32 * QR_MODULE_PX;
    let runs = matrix.runs();
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let x0 = f32::from(bounds.origin.x).round();
            let y0 = f32::from(bounds.origin.y).round();
            window.paint_quad(fill(
                gpui_kit::Bounds::new(point(px(x0), px(y0)), size(px(side), px(side))),
                gpui_kit::white(),
            ));
            let quiet = QR_QUIET_MODULES as f32 * QR_MODULE_PX;
            for (row, col, len) in &runs {
                let origin = point(px(x0 + quiet + *col as f32 * QR_MODULE_PX), px(y0 + quiet + *row as f32 * QR_MODULE_PX));
                window.paint_quad(fill(
                    gpui_kit::Bounds::new(origin, size(px(*len as f32 * QR_MODULE_PX), px(QR_MODULE_PX))),
                    gpui_kit::black(),
                ));
            }
        },
    )
    .flex_none()
    .size(px(side))
    .into_any_element()
}

/// "just now", "12 min ago", "3 h ago", "4 d ago" (`SettingsWindow.Ago`).
pub fn device_ago(iso: &str, now: DateTime<Utc>) -> String {
    let Some(at) = super::pr_pane::parse_time(iso) else { return "never".into() };
    let minutes = (now - at).num_seconds() as f64 / 60.0;
    if minutes < 2.0 {
        "just now".into()
    } else if minutes < 60.0 {
        format!("{} min ago", minutes as i64)
    } else if minutes < 24.0 * 60.0 {
        format!("{} h ago", (minutes / 60.0) as i64)
    } else {
        format!("{} d ago", (minutes / 1440.0) as i64)
    }
}

pub fn device_line(d: &DeviceInfo, now: DateTime<Utc>) -> String {
    format!("paired {} · last seen {}", device_ago(&d.paired_at_utc, now), device_ago(&d.last_seen_utc, now))
}

/// A short 12-hour time, "2:15 PM", as WPF's `:t` writes it in an en-US locale.
pub fn short_time<Tz: TimeZone>(t: &DateTime<Tz>) -> String
where
    Tz::Offset: std::fmt::Display,
{
    t.format("%-I:%M %p").to_string()
}

fn local_clock(iso: &str) -> Option<String> {
    super::pr_pane::parse_time(iso).map(|t| short_time(&t.with_timezone(&Local)))
}

/// A code with no expiry is taken as live; the daemon always sends one.
pub fn pair_code_live(code: &PairCodeResponse, now: DateTime<Utc>) -> bool {
    code.expires_at_utc.as_deref().and_then(super::pr_pane::parse_time).is_none_or(|until| until > now)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelayTone {
    Off,
    Good,
    Pending,
    Down,
}

/// What `ShowRelayStatus` said about the tunnel, and the colour of its pill. The relay runs only beside the phone
/// listener, so with the gateway off that is what it says.
pub fn relay_status(enabled: bool, gateway_on: bool, status: Option<&RelayStatus>) -> (RelayTone, String) {
    if !enabled {
        return (RelayTone::Off, "Off.".into());
    }
    if !gateway_on {
        return (RelayTone::Pending, "Turn on the Phone gateway above to start the remote relay.".into());
    }
    let Some(s) = status else { return (RelayTone::Pending, "No status yet.".into()) };
    match (s.state.as_str(), s.connected_since_utc.as_deref().and_then(local_clock), &s.reason) {
        ("connected", Some(since), _) => (RelayTone::Good, format!("Connected since {since}.")),
        ("connected", None, _) => (RelayTone::Good, "Connected.".into()),
        ("connecting", _, _) => (RelayTone::Pending, "Connecting…".into()),
        (_, _, Some(reason)) if !reason.is_empty() => (RelayTone::Down, format!("Down: {reason}")),
        _ => (RelayTone::Down, "Down.".into()),
    }
}

pub fn pair_text(code: &PairCodeResponse) -> String {
    let host = code
        .lan_base
        .as_deref()
        .map(|b| b.trim_start_matches("http://").trim_start_matches("https://").trim_end_matches('/').to_string())
        .unwrap_or_default();
    if host.is_empty() { format!("code {}", code.code) } else { format!("{host}   code {}", code.code) }
}

struct TextBox {
    field: Field,
    input: Entity<InputState>,
    /// The text last put in the box or committed from it; anything else in it is an edit not yet sent.
    committed: String,
}

pub struct SettingsView {
    state: Entity<AppState>,
    sink: AppActionSink,
    focus: FocusHandle,
    scroll: ScrollHandle,
    boxes: Vec<TextBox>,
    shown: bool,
    key_revealed: bool,
    expiry: Option<(String, Task<()>)>,
    _subscriptions: Vec<Subscription>,
}

impl SettingsView {
    pub fn new(state: Entity<AppState>, sink: AppActionSink, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let specs = [
            (Field::Font, "e.g. CaskaydiaCove NF", false),
            (Field::FontSize, "12", false),
            (Field::HibernateHours, "24", false),
            (Field::Port, "7420", false),
            (Field::RelayUrl, "https://sessiondeck.example", false),
            (Field::RelayKey, "generate one, then put the same key in the phone build", true),
            (Field::ClaudeFlags, "e.g. --dangerously-skip-permissions", false),
            (Field::CodexFlags, "e.g. --dangerously-bypass-approvals-and-sandbox", false),
        ];
        let mut subscriptions = Vec::new();
        let mut boxes = Vec::new();
        for (field, placeholder, masked) in specs {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).masked(masked));
            subscriptions.push(cx.subscribe_in(&input, window, move |this, _, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    this.commit(field, window, cx);
                }
            }));
            boxes.push(TextBox { field, input, committed: String::new() });
        }
        subscriptions.push(cx.observe_in(&state, window, |this, state, window, cx| {
            let open = state.read(cx).overlay == ActiveOverlay::Settings;
            if open && !this.shown {
                this.seed(window, cx);
                this.focus.focus(window, cx);
            }
            this.shown = open;
            this.watch_expiry(cx);
            cx.notify();
        }));
        Self {
            state,
            sink,
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            boxes,
            shown: false,
            key_revealed: false,
            expiry: None,
            _subscriptions: subscriptions,
        }
    }

    pub fn state(&self) -> &Entity<AppState> {
        &self.state
    }

    pub fn sink(&self) -> &AppActionSink {
        &self.sink
    }

    fn text_box(&self, field: Field) -> &TextBox {
        self.boxes.iter().find(|b| b.field == field).expect("every field has an input")
    }

    fn input(&self, field: Field) -> &Entity<InputState> {
        &self.text_box(field).input
    }

    fn show(&mut self, field: Field, text: String, window: &mut Window, cx: &mut Context<Self>) {
        self.input(field).update(cx, |i, cx| i.set_value(text.clone(), window, cx));
        if let Some(b) = self.boxes.iter_mut().find(|b| b.field == field) {
            b.committed = text;
        }
    }

    fn seed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let settings = self.state.read(cx).settings.clone();
        for field in FIELDS {
            self.show(field, saved_text(field, &settings), window, cx);
        }
        self.key_revealed = false;
        self.input(Field::RelayKey).update(cx, |i, cx| i.set_masked(true, window, cx));
    }

    /// Sends what was typed in `field` since it was last filled or committed. `Err` when the text is not a value the
    /// setting can take.
    fn commit_field(&mut self, field: Field, cx: &mut Context<Self>) -> Result<(), ()> {
        let typed = self.input(field).read(cx).value().to_string();
        if typed == self.text_box(field).committed {
            return Ok(());
        }
        let patch = field_patch(field, &typed, &self.state.read(cx).settings)?;
        if let Some(b) = self.boxes.iter_mut().find(|b| b.field == field) {
            b.committed = typed;
        }
        if let Some(patch) = patch {
            self.patch(patch);
        }
        Ok(())
    }

    fn commit(&mut self, field: Field, window: &mut Window, cx: &mut Context<Self>) {
        if self.commit_field(field, cx).is_err() {
            let text = saved_text(field, &self.state.read(cx).settings);
            self.show(field, text, window, cx);
        }
    }

    /// Every box's unsent edit, so closing by Esc, the backdrop or Close keeps what was typed. A box whose text cannot
    /// be saved is left out; it is filled from the settings again on the next open.
    fn commit_all(&mut self, cx: &mut Context<Self>) {
        for field in FIELDS {
            let _ = self.commit_field(field, cx);
        }
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        self.commit_all(cx);
        (self.sink)(AppCommand::CloseOverlay);
    }

    /// A timer for the shown code's expiry, so a QR code never stays on screen once it can no longer pair anything.
    fn watch_expiry(&mut self, cx: &mut Context<Self>) {
        let Some(code) = self.state.read(cx).pair_code.clone() else {
            self.expiry = None;
            return;
        };
        if self.expiry.as_ref().is_some_and(|(watched, _)| *watched == code.code) {
            return;
        }
        let Some(until) = code.expires_at_utc.as_deref().and_then(super::pr_pane::parse_time) else {
            self.expiry = None;
            return;
        };
        let wait = cx.background_executor().timer((until - Utc::now()).to_std().unwrap_or_default());
        let (sink, expired) = (self.sink.clone(), code.code.clone());
        let task = cx.spawn(async move |_, _| {
            wait.await;
            sink(AppCommand::ExpirePairCode(expired));
        });
        self.expiry = Some((code.code, task));
    }

    fn patch(&self, patch: SettingsPatch) {
        (self.sink)(AppCommand::PatchSettings(Box::new(patch)));
    }

    fn step_font_size(&mut self, delta: f64, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.state.read(cx).settings.terminal_font_size;
        let next = (current + delta).round().clamp(FONT_SIZE_MIN, FONT_SIZE_MAX);
        self.show(Field::FontSize, format!("{next}"), window, cx);
        if next != current {
            self.patch(SettingsPatch { terminal_font_size: Some(next), ..SettingsPatch::default() });
        }
    }

    fn generate_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = generate_relay_key() else { return };
        self.show(Field::RelayKey, key.clone(), window, cx);
        self.patch(relay(RelayPatch { key: Some(key), ..RelayPatch::default() }));
    }

    fn toggle_reveal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.key_revealed = !self.key_revealed;
        let masked = !self.key_revealed;
        self.input(Field::RelayKey).update(cx, |i, cx| i.set_masked(masked, window, cx));
        cx.notify();
    }

    fn act(
        &self,
        cx: &mut Context<Self>,
        f: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> impl Fn(&mut Window, &mut App) + 'static {
        let listener = cx.listener(move |this, _: &(), window, cx| f(this, window, cx));
        move |window, cx| listener(&(), window, cx)
    }

    fn send(&self, cmd: AppCommand) -> impl Fn(&mut Window, &mut App) + 'static {
        let sink = self.sink.clone();
        move |_, _| sink(cmd.clone())
    }

    fn setting_row(&self, label: &str, hint: &str, control: impl IntoElement, p: &DeckPalette) -> Div {
        div()
            .flex()
            .items_center()
            .gap_3()
            .pt(px(10.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(div().text_sm().text_color(p.fg).child(label.to_string()))
                    .when(!hint.is_empty(), |d| d.child(div().text_xs().text_color(p.fg3).child(hint.to_string()))),
            )
            .child(div().flex_none().child(control))
    }

    fn switch(&self, id: &'static str, checked: bool, make: fn(bool) -> SettingsPatch) -> Switch {
        let sink = self.sink.clone();
        Switch::new(id).checked(checked).on_click(move |value: &bool, _, _| {
            sink(AppCommand::PatchSettings(Box::new(make(*value))));
        })
    }

    fn segmented(&self, id: &str, options: &[(&str, &str)], current: &str, make: fn(String) -> SettingsPatch) -> Div {
        let mut row = div().flex().flex_wrap().gap_1();
        for (value, label) in options {
            let selected = current.eq_ignore_ascii_case(value);
            let sink = self.sink.clone();
            let value = value.to_string();
            row = row.child(button(
                SharedString::from(format!("{id}-{value}")),
                label.to_string(),
                if selected { Tone::Primary } else { Tone::Plain },
                true,
                move |_, _| {
                    if !selected {
                        sink(AppCommand::PatchSettings(Box::new(make(value.clone()))));
                    }
                },
            ));
        }
        row
    }

    fn labelled_input(&self, label: &str, field: Field, p: &DeckPalette) -> Div {
        div()
            .flex()
            .items_center()
            .gap_3()
            .pt_2()
            .child(div().flex_none().w(px(44.)).text_sm().text_color(p.fg).child(label.to_string()))
            .child(div().flex_1().min_w_0().child(Input::new(self.input(field))))
    }

    fn appearance(&self, s: &Settings, run_on_login_applies: bool, p: &DeckPalette) -> Div {
        div()
            .child(section_title("Appearance & window", p))
            .child(self.setting_row(
                "Theme",
                "",
                self.segmented("sd-set-theme", &[("Dark", "Dark"), ("Light", "Light")], &s.theme, |v| SettingsPatch {
                    theme: Some(v),
                    ..SettingsPatch::default()
                }),
                p,
            ))
            .child(self.setting_row(
                "Show in taskbar",
                "Turn off to live in the tray only.",
                self.switch("sd-set-taskbar", s.show_in_taskbar, |v| SettingsPatch {
                    show_in_taskbar: Some(v),
                    ..SettingsPatch::default()
                }),
                p,
            ))
            .child(self.setting_row(
                "Run at login",
                run_on_login_hint(run_on_login_applies),
                self.switch("sd-set-login", s.run_on_login, |v| SettingsPatch {
                    run_on_login: Some(v),
                    ..SettingsPatch::default()
                }),
                p,
            ))
            .child(self.setting_row(
                "Restart sessions when their CLI updates",
                "A deck session running an older version than is installed is resumed on the new one once it has been idle a while and is not the tab in front.",
                self.switch("sd-set-autorestart", s.auto_restart_on_update, |v| SettingsPatch {
                    auto_restart_on_update: Some(v),
                    ..SettingsPatch::default()
                }),
                p,
            ))
            .child(self.setting_row(
                "Hibernate idle chats (hours)",
                "Unload idle chat processes after this many hours without activity or viewing (0 = off). Tabs stay open at 0 MB and wake when you send a message or click Wake.",
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().w(px(64.)).child(Input::new(self.input(Field::HibernateHours))))
                    .child(button("sd-set-hibernate-now", "Hibernate idle now", Tone::Plain, true, {
                        let sink = self.sink.clone();
                        move |_, _| sink(AppCommand::HibernateIdle)
                    })),
                p,
            ))
            .child(self.setting_row(
                "Session list order",
                "Within each group. Rows never move for recent activity.",
                self.segmented(
                    "sd-set-order",
                    &[(ROW_ORDER_STATE, "State, then name"), (ROW_ORDER_NAME, "Name only")],
                    &s.row_order,
                    |v| SettingsPatch { row_order: Some(v), ..SettingsPatch::default() },
                ),
                p,
            ))
    }

    fn terminal(&self, s: &Settings, p: &DeckPalette, cx: &mut Context<Self>) -> Div {
        let schemes: Vec<(&str, &str)> = SCHEMES.iter().map(|s| (*s, *s)).collect();
        let current_scheme = if SCHEMES.iter().any(|x| x.eq_ignore_ascii_case(&s.terminal_scheme)) {
            s.terminal_scheme.clone()
        } else {
            SCHEMES[0].to_string()
        };
        div()
            .child(section_title("Terminal", p))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .pt_2()
                    .child(div().flex_1().min_w_0().child(Input::new(self.input(Field::Font))))
                    .child(
                        div()
                            .id("sd-set-fontsize")
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap_1()
                            .tooltip(tip("Font size in points, as in Windows Terminal (8 to 28)"))
                            .child(button("sd-set-font-down", "−", Tone::Plain, s.terminal_font_size > FONT_SIZE_MIN, {
                                self.act(cx, |this, w, cx| this.step_font_size(-1.0, w, cx))
                            }))
                            .child(div().w(px(52.)).child(Input::new(self.input(Field::FontSize))))
                            .child(button("sd-set-font-up", "+", Tone::Plain, s.terminal_font_size < FONT_SIZE_MAX, {
                                self.act(cx, |this, w, cx| this.step_font_size(1.0, w, cx))
                            })),
                    ),
            )
            .child(self.setting_row(
                "Colors",
                "",
                self.segmented("sd-set-scheme", &schemes, &current_scheme, |v| SettingsPatch {
                    terminal_scheme: Some(v),
                    ..SettingsPatch::default()
                }),
                p,
            ))
            .child(
                div()
                    .pt_1()
                    .text_xs()
                    .text_color(p.fg3)
                    .child("Font (size in points) and colors follow Windows Terminal; applied to open tabs."),
            )
    }

    fn phone(&self, state: &Shown, typed_port: Option<u16>, p: &DeckPalette) -> Div {
        let s = &state.settings;
        let now = Utc::now();
        let mut section = div()
            .child(section_title("Phone gateway", p))
            .child(self.setting_row(
                "Session gateway",
                "Lets a paired iPhone on this network list sessions and type into them, with the deck window closed too.",
                self.switch("sd-set-gateway", s.gateway.enabled, |v| {
                    gateway(GatewayPatch { enabled: Some(v), ..GatewayPatch::default() })
                }),
                p,
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .pt_2()
                    .child(div().flex_none().w(px(44.)).text_sm().child("Port"))
                    .child(div().w(px(110.)).child(Input::new(self.input(Field::Port))))
                    .child(div().flex_1())
                    .child(
                        div()
                            .id("sd-set-firewall-wrap")
                            .tooltip(tip(
                                "Adds a Windows Firewall rule for this port on private networks. Asks for administrator approval once.",
                            ))
                            .child(button(
                                "sd-set-firewall",
                                "Allow through firewall",
                                Tone::Plain,
                                true,
                                self.send(AppCommand::AllowFirewall(Some(typed_port.unwrap_or(s.gateway.port)))),
                            )),
                    ),
            );

        let mut pair = div().flex().flex_col().gap_1().min_w_0().child(
            div().child(button("sd-set-pair", "Show pairing code", Tone::Plain, true, self.send(AppCommand::IssuePairCode))),
        );
        let mut qr = None;
        match state.pair_code.as_ref().filter(|code| pair_code_live(code, now)) {
            Some(code) => {
                pair = pair.child(div().text_sm().font_family(crate::theme::mono_font()).child(pair_text(code)));
                let until = code.expires_at_utc.as_deref().and_then(local_clock);
                let note = match (&code.qr_payload, until) {
                    (Some(_), Some(t)) => format!("Scan with each device's Session Deck app, or type the address and code. Good until {t}."),
                    (Some(_), None) => "Scan with each device's Session Deck app, or type the address and code.".into(),
                    (None, _) => "The phone listener is off or only reachable on this computer, so there is no code to scan.".into(),
                };
                pair = pair.child(div().text_xs().text_color(p.fg3).child(note));
                qr = code.qr_payload.as_deref().and_then(qr_matrix).map(qr_element);
            }
            None => {
                let note = if !s.gateway.enabled {
                    "Turn the gateway on to pair a phone."
                } else if state.devices.is_empty() {
                    "No phone is paired yet."
                } else {
                    ""
                };
                if !note.is_empty() {
                    pair = pair.child(div().text_xs().text_color(p.fg3).child(note));
                }
            }
        }
        section = section.child(div().flex().items_center().gap_3().pt(px(10.)).children(qr).child(pair));

        for d in &state.devices {
            let revoke = self.send(AppCommand::RevokeDevice(d.id.clone()));
            section = section.child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .pt_1()
                    .child(div().flex_1().min_w_0().truncate().text_sm().child(if d.name.is_empty() { d.id.clone() } else { d.name.clone() }))
                    .child(div().flex_none().text_xs().text_color(p.fg3).child(device_line(d, now)))
                    .child(button(SharedString::from(format!("sd-set-revoke-{}", d.id)), "Revoke", Tone::Plain, true, revoke)),
            );
        }
        section
    }

    fn remote(&self, state: &Shown, p: &DeckPalette, cx: &mut Context<Self>) -> Div {
        let r = &state.settings.gateway.relay;
        let (tone, text) = relay_status(r.enabled, state.settings.gateway.enabled, state.relay.as_ref());
        let (fg, bg) = match tone {
            RelayTone::Off => (p.fg3, p.badge_bg),
            RelayTone::Good => (p.green, p.badge_bg),
            RelayTone::Pending => (p.amber, p.badge_bg),
            RelayTone::Down => (p.red, p.badge_bg),
        };
        let copy = {
            let sink = self.sink.clone();
            let key = self.input(Field::RelayKey).downgrade();
            move |_: &mut Window, cx: &mut App| {
                let Some(key) = key.upgrade() else { return };
                let text = key.read(cx).value().trim().to_string();
                if !text.is_empty() {
                    sink(AppCommand::CopyText(text));
                }
            }
        };
        div()
            .child(section_title("Remote relay", p))
            .child(self.setting_row(
                "Remote",
                "Reach the deck from anywhere through your own server. The gateway dials out; nothing listens on this network.",
                self.switch("sd-set-relay", r.enabled, |v| relay(RelayPatch { enabled: Some(v), ..RelayPatch::default() })),
                p,
            ))
            .child(self.labelled_input("URL", Field::RelayUrl, p))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .pt_2()
                    .child(div().flex_none().w(px(44.)).text_sm().child("Key"))
                    .child(div().flex_1().min_w_0().child(Input::new(self.input(Field::RelayKey))))
                    .child(button(
                        "sd-set-key-reveal",
                        if self.key_revealed { "Hide" } else { "Show" },
                        Tone::Ghost,
                        true,
                        self.act(cx, |this, w, cx| this.toggle_reveal(w, cx)),
                    ))
                    .child(button("sd-set-key-generate", "Generate", Tone::Plain, true, self.act(cx, |this, w, cx| this.generate_key(w, cx))))
                    .child(button("sd-set-key-copy", "Copy", Tone::Plain, true, copy)),
            )
            .child(div().flex().pt_2().child(pill(text, fg, bg)))
    }

    fn flags(&self, p: &DeckPalette) -> Div {
        let block = |title: &str, hint: &str, field: Field| {
            div()
                .child(section_title(title.to_string(), p))
                .child(div().pt_1().pb(px(6.)).text_xs().text_color(p.fg3).child(hint.to_string()))
                .child(Input::new(self.input(field)))
        };
        div()
            .child(block("Claude flags", "Appended to every new or resumed Claude session (space-separated).", Field::ClaudeFlags))
            .child(block("Codex flags", "Appended to every new or resumed Codex session (space-separated).", Field::CodexFlags))
    }
}

struct Shown {
    settings: Settings,
    run_on_login_applies: bool,
    notice: Option<SettingsNotice>,
    pair_code: Option<PairCodeResponse>,
    devices: Vec<DeviceInfo>,
    relay: Option<RelayStatus>,
}

impl Shown {
    fn of(state: &AppState) -> Self {
        Self {
            settings: state.settings.clone(),
            run_on_login_applies: state.run_on_login_applies,
            notice: state.settings_notice.clone(),
            pair_code: state.pair_code.clone(),
            devices: state.devices.clone(),
            relay: state.relay.clone(),
        }
    }
}

impl Render for SettingsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = DeckPalette::get(cx);
        let shown = Shown::of(self.state.read(cx));
        let appearance = self.appearance(&shown.settings, shown.run_on_login_applies, &p);
        let terminal = self.terminal(&shown.settings, &p, cx);
        let typed_port = port_value(&self.input(Field::Port).read(cx).value());
        let phone = self.phone(&shown, typed_port, &p);
        let remote = self.remote(&shown, &p, cx);
        let flags = self.flags(&p);
        let notice = shown.notice.map(|n| {
            div()
                .debug_selector(|| "sd-settings-notice".into())
                .px_4()
                .py_2()
                .border_b_1()
                .border_color(p.border)
                .text_xs()
                .text_color(if n.error { p.red } else { p.fg2 })
                .child(n.text)
        });
        div()
            .id("sd-settings-root")
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                if is_escape(ev) {
                    this.close(cx);
                    cx.stop_propagation();
                }
            }))
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _: &MouseDownEvent, _, cx| this.close(cx)))
            .child(
                super::overlay_card(&p)
                    .debug_selector(|| "sd-settings-card".into())
                    .w(px(520.))
                    .max_h(gpui_kit::relative(0.9))
                    .gap_0()
                    .p_0()
                    .bg(p.sidebar_bg)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .px_4()
                            .py_3()
                            .border_b_1()
                            .border_color(p.border)
                            .child(div().flex_1().text_base().font_weight(FontWeight::SEMIBOLD).child("Settings"))
                            .child(
                                div().debug_selector(|| "sd-settings-close".into()).child({
                                    let this = cx.entity().downgrade();
                                    super::overlay_close("sd-settings-close", &p, move |cx| {
                                        let _ = this.update(cx, |this, cx| this.close(cx));
                                    })
                                }),
                            ),
                    )
                    .children(notice)
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .id("sd-settings-scroll")
                                    .flex_1()
                                    .min_h_0()
                                    .overflow_y_scroll()
                                    .track_scroll(&self.scroll)
                                    .px_4()
                                    .pb_4()
                                    .child(appearance)
                                    .child(terminal)
                                    .child(phone)
                                    .child(remote)
                                    .child(flags)
                                    .child(
                                        div()
                                            .debug_selector(|| "sd-settings-version".into())
                                            .pt(px(22.))
                                            .text_xs()
                                            .text_color(p.fg3)
                                            .child(version_label()),
                                    ),
                            )
                            .child(Scrollbar::vertical(&self.scroll)),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_fields_normalise_as_the_wpf_save_did() {
        assert_eq!(font_value("  "), DEFAULT_TERMINAL_FONT);
        assert_eq!(font_value(" Cascadia Mono "), "Cascadia Mono");
        assert_eq!(font_size_value("13"), Some(13.0));
        assert_eq!(font_size_value("3"), Some(FONT_SIZE_MIN));
        assert_eq!(font_size_value("99"), Some(FONT_SIZE_MAX));
        assert_eq!(font_size_value("12.6"), Some(13.0));
        assert_eq!(font_size_value("big"), None);
        assert_eq!(port_value("7420"), Some(7420));
        assert_eq!(port_value("80"), None, "privileged ports are refused");
        assert_eq!(port_value("70000"), None);
        assert_eq!(relay_url_value(" sessiondeck.example/ "), "https://sessiondeck.example");
        assert_eq!(relay_url_value("http://box:8080//"), "http://box:8080");
        assert_eq!(relay_url_value(""), RelaySettings::default().public_url);
        assert_eq!(hibernate_hours_value("24"), Some(24));
        assert_eq!(hibernate_hours_value("0"), Some(0));
        assert_eq!(hibernate_hours_value("720"), Some(720));
        assert_eq!(hibernate_hours_value("999"), None);
        assert_eq!(hibernate_hours_value("-1"), None);
        assert_eq!(hibernate_hours_value("abc"), None);
    }

    #[test]
    fn a_committed_field_sends_a_minimal_patch_only_when_it_changed() {
        let mut s = Settings::default();
        s.gateway.port = 7420;
        s.resume_flags = "--a".into();
        assert_eq!(field_patch(Field::Port, "7420", &s), Ok(None));
        let patch = field_patch(Field::Port, "7500", &s).unwrap().unwrap();
        assert_eq!(patch, SettingsPatch { gateway: Some(GatewayPatch { port: Some(7500), ..GatewayPatch::default() }), ..SettingsPatch::default() });
        assert_eq!(field_patch(Field::Port, "oops", &s), Err(()));
        assert_eq!(field_patch(Field::ClaudeFlags, " --a ", &s), Ok(None));
        let flags = field_patch(Field::CodexFlags, " --x --y ", &s).unwrap().unwrap();
        assert_eq!(flags.codex_flags.as_deref(), Some("--x --y"));
        assert_eq!(flags.resume_flags, None);
        let key = field_patch(Field::RelayKey, "abc", &s).unwrap().unwrap();
        let relay = key.gateway.unwrap().relay.unwrap();
        assert_eq!((relay.key.as_deref(), relay.enabled, relay.public_url), (Some("abc"), None, None));
        let json = serde_json::to_value(field_patch(Field::Font, "Consolas", &s).unwrap().unwrap()).unwrap();
        assert_eq!(json, serde_json::json!({ "terminalFont": "Consolas" }), "only the changed key goes out");
    }

    #[test]
    fn the_relay_key_is_32_random_bytes_in_hex() {
        let a = generate_relay_key().expect("the system generator answers");
        let b = generate_relay_key().unwrap();
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_ne!(a, b);
    }

    #[test]
    fn the_qr_matrix_is_a_real_scannable_code() {
        let payload = "sessiondeck://pair?host=192.168.0.10&port=7420&code=ABCD2345";
        let m = qr_matrix(payload).unwrap();
        assert_eq!(m.dark.len(), m.width * m.width);
        assert_eq!((m.width - 17) % 4, 0, "a QR version is 17 + 4n modules wide");
        for (ox, oy) in [(0, 0), (m.width - 7, 0), (0, m.width - 7)] {
            for i in 0..7 {
                assert!(m.is_dark(ox + i, oy) && m.is_dark(ox + i, oy + 6), "finder edge at {ox},{oy}");
                assert!(m.is_dark(ox, oy + i) && m.is_dark(ox + 6, oy + i));
            }
            assert!(!m.is_dark(ox + 1, oy + 1), "finder ring is light inside");
            assert!(m.is_dark(ox + 3, oy + 3), "finder centre is dark");
        }
        assert_ne!(qr_matrix("other").unwrap(), qr_matrix(payload).unwrap());
        let expected = qrcode::QrCode::with_error_correction_level(payload, qrcode::EcLevel::M).unwrap();
        assert_eq!(m.width, expected.width());
    }

    #[test]
    fn qr_runs_cover_exactly_the_dark_modules() {
        let m = qr_matrix("ABCD2345").unwrap();
        let mut painted = vec![false; m.width * m.width];
        for (row, col, len) in m.runs() {
            assert!(len > 0);
            for x in col..col + len {
                assert!(!painted[row * m.width + x], "runs never overlap");
                painted[row * m.width + x] = true;
            }
        }
        assert_eq!(painted, m.dark);
        assert!(m.runs().len() < m.dark.iter().filter(|d| **d).count(), "runs merge neighbours");
    }

    #[test]
    fn device_and_relay_lines_read_as_the_wpf_window() {
        let now = super::super::pr_pane::parse_time("2026-12-18T10:00:00Z").unwrap();
        assert_eq!(device_ago("2026-12-18T09:59:00Z", now), "just now");
        assert_eq!(device_ago("2026-12-18T09:30:00Z", now), "30 min ago");
        assert_eq!(device_ago("2026-12-18T05:00:00Z", now), "5 h ago");
        assert_eq!(device_ago("2026-12-01T18:22:05.1234567Z", now), "16 d ago");
        assert_eq!(device_ago("", now), "never");
        let d = DeviceInfo { paired_at_utc: "2026-12-01T10:00:00Z".into(), last_seen_utc: "2026-12-18T09:59:30Z".into(), ..DeviceInfo::default() };
        assert_eq!(device_line(&d, now), "paired 17 d ago · last seen just now");

        assert_eq!(relay_status(false, true, None), (RelayTone::Off, "Off.".into()));
        assert_eq!(relay_status(true, true, None), (RelayTone::Pending, "No status yet.".into()));
        let s = |state: &str, reason: Option<&str>, since: Option<&str>| RelayStatus {
            state: state.into(),
            reason: reason.map(str::to_string),
            connected_since_utc: since.map(str::to_string),
            last_probe_utc: None,
        };
        assert_eq!(relay_status(true, true, Some(&s("connected", None, None))), (RelayTone::Good, "Connected.".into()));
        let (tone, text) = relay_status(true, true, Some(&s("connected", None, Some("2026-12-18T08:00:00Z"))));
        assert_eq!(tone, RelayTone::Good);
        let since = super::super::pr_pane::parse_time("2026-12-18T08:00:00Z").unwrap().with_timezone(&Local);
        assert_eq!(text, format!("Connected since {}.", short_time(&since)));
        assert_eq!(relay_status(true, true, Some(&s("connecting", None, None))), (RelayTone::Pending, "Connecting…".into()));
        assert_eq!(relay_status(true, true, Some(&s("retrying", Some("ssh exited 255"), None))), (RelayTone::Down, "Down: ssh exited 255".into()));
        assert_eq!(relay_status(true, true, Some(&s("retrying", None, None))), (RelayTone::Down, "Down.".into()));
    }

    #[test]
    fn version_label_matches_updater_current_version() {
        assert_eq!(version_label(), format!("v{}", crate::updater::current_version()));
    }

    #[test]
    fn with_the_gateway_off_the_relay_says_to_turn_it_on_whatever_it_last_said() {
        let hint = (RelayTone::Pending, "Turn on the Phone gateway above to start the remote relay.".to_string());
        assert_eq!(relay_status(true, false, None), hint);
        let stale = RelayStatus { state: "connected".into(), ..RelayStatus::default() };
        assert_eq!(relay_status(true, false, Some(&stale)), hint, "a status from before the gateway stopped is not current");
        assert_eq!(relay_status(false, false, None), (RelayTone::Off, "Off.".into()), "a relay that is off is just off");
    }

    #[test]
    fn times_are_twelve_hour_as_wpf_wrote_them() {
        let at = |h: u32, m: u32| Utc.with_ymd_and_hms(2026, 12, 18, h, m, 0).unwrap();
        assert_eq!(short_time(&at(14, 15)), "2:15 PM");
        assert_eq!(short_time(&at(9, 5)), "9:05 AM");
        assert_eq!(short_time(&at(0, 0)), "12:00 AM");
        assert_eq!(short_time(&at(12, 30)), "12:30 PM");
        let offset = chrono::FixedOffset::west_opt(8 * 3600).unwrap();
        assert_eq!(short_time(&at(22, 45).with_timezone(&offset)), "2:45 PM", "in the zone it is given");
    }

    #[test]
    fn a_pairing_code_is_live_only_until_it_expires() {
        let now = super::super::pr_pane::parse_time("2026-12-18T10:00:00Z").unwrap();
        let until = |at: Option<&str>| PairCodeResponse { code: "ABCD2345".into(), expires_at_utc: at.map(str::to_string), ..PairCodeResponse::default() };
        assert!(pair_code_live(&until(Some("2026-12-18T10:04:59Z")), now));
        assert!(pair_code_live(&until(Some("2026-12-18T10:04:59.1234567Z")), now));
        assert!(!pair_code_live(&until(Some("2026-12-18T10:00:00Z")), now), "a code is dead at its expiry");
        assert!(!pair_code_live(&until(Some("2026-12-18T09:55:00Z")), now));
        assert!(pair_code_live(&until(None), now));
    }

    mod window {
        use super::*;
        use crate::state::SettingsAction;
        use gpui_kit::{Modifiers, Pixels};
        use gpui_test::{TestAppContext, VisualTestContext};
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        type Sent = Arc<Mutex<Vec<AppCommand>>>;

        struct Frame {
            settings: Entity<SettingsView>,
            height: f32,
        }

        impl Render for Frame {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().w(px(900.)).h(px(self.height)).child(self.settings.clone())
            }
        }

        fn frame(cx: &mut VisualTestContext) {
            cx.run_until_parked();
            cx.update(|window, cx| {
                let _ = window.draw(cx);
            });
        }

        fn saved() -> Settings {
            let mut s = Settings::default();
            s.gateway.enabled = true;
            s.gateway.port = 7420;
            s.terminal_font_size = 12.0;
            s.resume_flags = "--a".into();
            s
        }

        fn open_settings(app: &mut TestAppContext, height: f32) -> (Entity<AppState>, Entity<SettingsView>, Sent, &mut VisualTestContext) {
            app.update(gpui_kit::init);
            let sent: Sent = Arc::default();
            let into = sent.clone();
            let sink: AppActionSink = Arc::new(move |cmd| into.lock().unwrap().push(cmd));
            let (root, cx) = app.add_window_view(move |window, cx| {
                let state = cx.new(|_| AppState::new(saved()));
                let settings = cx.new(|cx| SettingsView::new(state, sink, window, cx));
                Frame { settings, height }
            });
            let view = root.read_with(cx, |f, _| f.settings.clone());
            let state = view.read_with(cx, |v, _| v.state().clone());
            state.update(cx, |s, cx| {
                s.handle(AppCommand::OpenSettings);
                cx.notify();
            });
            frame(cx);
            sent.lock().unwrap().clear();
            (state, view, sent, cx)
        }

        fn type_into(view: &Entity<SettingsView>, field: Field, text: &str, cx: &mut VisualTestContext) {
            let input = view.read_with(cx, |v, _| v.input(field).clone());
            cx.update(|window, cx| {
                input.update(cx, |i, cx| {
                    i.set_value(text.to_string(), window, cx);
                    i.focus(window, cx);
                })
            });
            frame(cx);
        }

        fn patches(sent: &Sent) -> Vec<SettingsPatch> {
            sent.lock().unwrap().iter().filter_map(|c| if let AppCommand::PatchSettings(p) = c { Some((**p).clone()) } else { None }).collect()
        }

        fn port_patch(port: u16) -> AppCommand {
            AppCommand::PatchSettings(Box::new(gateway(GatewayPatch { port: Some(port), ..GatewayPatch::default() })))
        }

        #[test]
        fn esc_sends_the_edit_in_the_focused_box_before_closing_and_leaves_untouched_boxes_alone() {
            let mut app = TestAppContext::single();
            let (state, view, sent, cx) = open_settings(&mut app, 800.);
            state.update(cx, |s, cx| {
                s.settings.terminal_font_size = 15.0;
                cx.notify();
            });
            type_into(&view, Field::Port, "7500", cx);
            assert!(sent.lock().unwrap().is_empty(), "control: typing alone sends nothing");

            cx.simulate_keystrokes("escape");
            frame(cx);
            assert_eq!(
                *sent.lock().unwrap(),
                vec![port_patch(7500), AppCommand::CloseOverlay],
                "the port is saved, first; the font box, stale since the size moved under it, is not sent back"
            );
        }

        #[test]
        fn a_backdrop_click_keeps_what_was_typed_and_a_click_on_the_card_closes_nothing() {
            let mut app = TestAppContext::single();
            let (_state, view, sent, cx) = open_settings(&mut app, 800.);
            let card = cx.debug_bounds("sd-settings-card").expect("the card is drawn");
            let inside = point(card.left() + px(12.), card.top() + px(12.));
            cx.simulate_mouse_down(inside, MouseButton::Left, Modifiers::default());
            cx.simulate_mouse_up(inside, MouseButton::Left, Modifiers::default());
            frame(cx);
            assert!(sent.lock().unwrap().is_empty(), "a press on the card is not a press on the backdrop");

            type_into(&view, Field::ClaudeFlags, " --b ", cx);
            let outside = point(px(5.), px(5.));
            assert!(!card.contains(&outside));
            cx.simulate_mouse_down(outside, MouseButton::Left, Modifiers::default());
            cx.simulate_mouse_up(outside, MouseButton::Left, Modifiers::default());
            frame(cx);
            let sent_now = sent.lock().unwrap().clone();
            assert_eq!(sent_now.last(), Some(&AppCommand::CloseOverlay));
            assert_eq!(patches(&sent), vec![SettingsPatch { resume_flags: Some("--b".into()), ..SettingsPatch::default() }], "sent once, even if the box also loses the keyboard");
            assert!(matches!(sent_now.first(), Some(AppCommand::PatchSettings(_))), "the edit goes before the close");
        }

        #[test]
        fn the_close_button_keeps_what_was_typed_and_sends_it_once() {
            let mut app = TestAppContext::single();
            let (_state, view, sent, cx) = open_settings(&mut app, 800.);
            type_into(&view, Field::Font, "Cascadia Mono", cx);
            let close = cx.debug_bounds("sd-settings-close").expect("the close button is drawn").center();
            cx.simulate_mouse_down(close, MouseButton::Left, Modifiers::default());
            cx.simulate_mouse_up(close, MouseButton::Left, Modifiers::default());
            frame(cx);
            assert_eq!(
                *sent.lock().unwrap(),
                vec![
                    AppCommand::PatchSettings(Box::new(SettingsPatch { terminal_font: Some("Cascadia Mono".into()), ..SettingsPatch::default() })),
                    AppCommand::CloseOverlay,
                ]
            );
        }

        #[test]
        fn a_box_committed_by_enter_is_not_sent_again_on_close_and_bad_text_is_put_back() {
            let mut app = TestAppContext::single();
            let (_state, view, sent, cx) = open_settings(&mut app, 800.);
            type_into(&view, Field::Port, "7600", cx);
            cx.simulate_keystrokes("enter");
            frame(cx);
            assert_eq!(*sent.lock().unwrap(), vec![port_patch(7600)]);

            type_into(&view, Field::FontSize, "huge", cx);
            cx.simulate_keystrokes("enter");
            frame(cx);
            let shown = view.read_with(cx, |v, cx| v.input(Field::FontSize).read(cx).value().to_string());
            assert_eq!(shown, "12", "text that is no font size shows the saved one again");

            cx.simulate_keystrokes("escape");
            frame(cx);
            assert_eq!(*sent.lock().unwrap(), vec![port_patch(7600), AppCommand::CloseOverlay]);
        }

        #[test]
        fn the_body_scrolls_to_the_version_under_the_last_section_and_a_notice_shows_above_it() {
            let mut app = TestAppContext::single();
            let (state, view, _sent, cx) = open_settings(&mut app, 400.);
            let card = cx.debug_bounds("sd-settings-card").expect("the card is drawn");
            assert!(card.size.height <= px(400. * 0.9 + 1.), "the card fits the window: {card:?}");
            let scroll = view.read_with(cx, |v, _| v.scroll.clone());
            let max: Pixels = scroll.max_offset().y;
            assert!(max > px(100.), "the body is taller than the card, so it scrolls: {max:?}");
            scroll.set_offset(point(px(0.), -max));
            frame(cx);
            let version = cx.debug_bounds("sd-settings-version").expect("the version is drawn");
            assert!(version.bottom() <= card.bottom() && version.top() >= card.top(), "scrolled to the end it is in the card: {version:?} {card:?}");
            assert!(cx.debug_bounds("sd-settings-notice").is_none(), "control: nothing to say yet");

            state.update(cx, |s, cx| {
                s.settings_failed(SettingsAction::Save, "Save settings: refused");
                cx.notify();
            });
            frame(cx);
            let notice = cx.debug_bounds("sd-settings-notice").expect("the failure is said inside the card");
            assert!(card.contains(&notice.center()));
        }

        #[test]
        fn a_shown_pairing_code_is_dropped_when_it_runs_out() {
            let mut app = TestAppContext::single();
            let (state, _view, sent, cx) = open_settings(&mut app, 800.);
            let until = (Utc::now() + chrono::Duration::minutes(5)).to_rfc3339();
            state.update(cx, |s, cx| {
                s.apply_inbound(crate::state::DaemonInbound::PairCode(PairCodeResponse {
                    code: "ABCD2345".into(),
                    expires_at_utc: Some(until),
                    ..PairCodeResponse::default()
                }));
                cx.notify();
            });
            frame(cx);
            cx.executor().advance_clock(Duration::from_secs(4 * 60));
            frame(cx);
            assert!(sent.lock().unwrap().is_empty(), "still good a minute before it runs out");
            cx.executor().advance_clock(Duration::from_secs(2 * 60));
            frame(cx);
            assert_eq!(*sent.lock().unwrap(), vec![AppCommand::ExpirePairCode("ABCD2345".into())]);
        }
    }

    #[test]
    fn the_run_at_login_hint_says_where_the_switch_takes_effect() {
        assert_eq!(run_on_login_hint(true), "Start automatically when you sign in to Windows.");
        assert!(run_on_login_hint(false).starts_with(crate::platform::RUN_AT_LOGIN_INSTALLED_ONLY));
    }

    #[test]
    fn the_footer_names_this_build() {
        assert_eq!(version_label(), "v0.5.146", "the release series the updater compares against");
        assert_eq!(version_label(), format!("v{}", env!("CARGO_PKG_VERSION")));
        assert!(version_label().starts_with('v') && version_label().matches('.').count() == 2);
    }

    #[test]
    fn the_pairing_line_names_the_lan_address_when_there_is_one() {
        let code = PairCodeResponse { code: "ABCD2345".into(), lan_base: Some("http://192.168.0.10:7420".into()), ..PairCodeResponse::default() };
        assert_eq!(pair_text(&code), "192.168.0.10:7420   code ABCD2345");
        let off = PairCodeResponse { code: "ABCD2345".into(), ..PairCodeResponse::default() };
        assert_eq!(pair_text(&off), "code ABCD2345");
    }
}
