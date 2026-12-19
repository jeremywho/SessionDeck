use std::borrow::Cow;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::resizable::{ResizableState, h_resizable, resizable_panel};
use gpui_kit::component::{Selectable as _, Sizable as _};
use gpui_kit::prelude::*;
use gpui_kit::{
    App, AssetSource, Bounds, Context, Entity, FontWeight, Modifiers, SharedString, Subscription, Task, TitlebarOptions,
    Window, WindowBounds, WindowOptions, div, px, size,
};
use sd_protocol::{Settings, SettingsPatch};

use crate::daemon_bridge::LiveBridgeHandle;
use crate::pane_host::PaneHost;
use crate::platform::{self, ListNavKey, NativeShellCommand, NativeShellGuard, NativeShellStatus, SingleInstanceGuard, WINDOW_TITLE};
use crate::state::{self, ActiveOverlay, AppActionSink, AppCommand, AppState, DaemonInbound, DaemonRequest, Effect, PlatformEffect};
use crate::theme::{self, DeckPalette};
use crate::views::deck::{DeckView, fallback_renderer};
use crate::views::modals::ModalsView;
use crate::views::settings::SettingsView;
use crate::views::sidebar::SidebarView;

gpui_kit::assets::icon_assets!(
    DeckIcons,
    [CircleArrowUp, Download, GitPullRequest, MessageSquare, PanelLeft, Pin, PinOff, RefreshCw, Settings, SquareTerminal, X]
);

pub struct SessionDeckAssets;

impl AssetSource for SessionDeckAssets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<Cow<'static, [u8]>>> {
        if let Some(bytes) = DeckIcons.load(path)? {
            return Ok(Some(bytes));
        }
        gpui_kit::assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> gpui_kit::Result<Vec<SharedString>> {
        let mut paths = gpui_kit::assets::Assets.list(path)?;
        paths.extend(DeckIcons.list(path)?);
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}

const FONTS: [&[u8]; 5] = [
    include_bytes!("../assets/fonts/Inter-Regular.ttf"),
    include_bytes!("../assets/fonts/Inter-Medium.ttf"),
    include_bytes!("../assets/fonts/Inter-SemiBold.ttf"),
    include_bytes!("../assets/fonts/JetBrainsMono-Regular.ttf"),
    include_bytes!("../assets/fonts/JetBrainsMono-Medium.ttf"),
];

const MIN_WIDTH: f32 = 460.0;
const MIN_HEIGHT: f32 = 360.0;
const SIDEBAR_RANGE: std::ops::Range<f32> = 260.0..900.0;

/// `daemon_pid` is set by the link once it knows the daemon, for `AllowSetForegroundWindow`.
pub struct DaemonLink {
    pub requests: async_channel::Receiver<DaemonRequest>,
    pub inbound: async_channel::Sender<DaemonInbound>,
    pub daemon_pid: Arc<AtomicU32>,
}

pub type DaemonConnector = Box<dyn FnOnce(DaemonLink) + Send>;

pub fn run() {
    run_with_daemon(None);
}

pub fn run_with_daemon(connect: Option<DaemonConnector>) {
    run_with(connect, None);
}

/// `live` gives the deck real panes: each tab attaches to its host's socket through the bridge.
pub fn run_with(connect: Option<DaemonConnector>, live: Option<LiveBridgeHandle>) {
    crate::panic_log::install();
    platform::configure_process_identity();
    let args: Vec<String> = std::env::args().collect();
    let cutover = platform::cutover_requested(&args, std::env::var(platform::CUTOVER_ENV).ok().as_deref());
    let data_dir = platform::resolve_data_dir();
    let Some(instance) = platform::acquire_single_instance(&data_dir, WINDOW_TITLE) else {
        return;
    };
    let settings = load_settings(&data_dir);

    gpui_kit::application().with_assets(SessionDeckAssets).run(move |cx: &mut App| {
        gpui_kit::init(cx);
        let _ = cx.text_system().add_fonts(FONTS.iter().map(|f| Cow::Borrowed(*f)).collect());
        theme::resolve_fonts(cx);
        theme::apply_theme(theme::is_dark_theme(&settings.theme), None, cx);
        let (shell_status, shell_rx, shell_guard) = platform::init_native_shell();

        let (w, h) = initial_size(&settings);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(w), px(h)), cx))),
            titlebar: Some(TitlebarOptions { title: Some(WINDOW_TITLE.into()), ..Default::default() }),
            window_min_size: Some(size(px(MIN_WIDTH), px(MIN_HEIGHT))),
            ..Default::default()
        };
        let init = AppInit { settings, cutover, shell_status, shell_rx, shell_guard, instance, connect, live };
        let opened = gpui_kit::open_window(options, cx, move |window, cx| {
            let root = cx.new(|cx| SessionDeckApp::new(init, window, cx));
            let for_close = root.clone();
            window.on_window_should_close(cx, move |window, cx| for_close.update(cx, |this, cx| this.should_close(window, cx)));
            root
        });
        if opened.is_err() {
            cx.quit();
            return;
        }
        cx.activate(true);
    });
}

/// `settings.json` as the WPF deck wrote it, read and never written here: the daemon owns it.
fn load_settings(data_dir: &Path) -> Settings {
    std::fs::read_to_string(data_dir.join("settings.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn initial_size(s: &Settings) -> (f32, f32) {
    let pick = |v: f64, fallback: f32, min: f32| if v.is_finite() && v > 0.0 { (v as f32).max(min) } else { fallback };
    (pick(s.window_width, 1280.0, MIN_WIDTH), pick(s.window_height, 820.0, MIN_HEIGHT))
}

/// AltGr arrives as Ctrl+Alt, so anything with Alt is typing.
pub fn shortcut_command(key: &str, m: &Modifiers, secondary: bool) -> Option<AppCommand> {
    if m.alt {
        return None;
    }
    if secondary {
        return match key {
            "tab" => Some(AppCommand::CycleTab(if m.shift { -1 } else { 1 })),
            "w" if m.shift => Some(AppCommand::CloseActiveTab),
            "0" if !m.shift => Some(AppCommand::ResetZoom),
            _ => None,
        };
    }
    if m.shift || m.control || m.platform {
        return None;
    }
    ListNavKey::from_key_name(key).map(AppCommand::ListKey)
}

/// Ctrl+V and nothing else held: AltGr arrives as Ctrl+Alt and is typing.
pub fn is_plain_paste(keystroke: &gpui_kit::Keystroke) -> bool {
    let m = &keystroke.modifiers;
    keystroke.key == "v" && m.control && !m.alt && !m.shift && !m.platform
}

struct AppInit {
    settings: Settings,
    cutover: bool,
    shell_status: NativeShellStatus,
    shell_rx: async_channel::Receiver<NativeShellCommand>,
    shell_guard: NativeShellGuard,
    instance: SingleInstanceGuard,
    connect: Option<DaemonConnector>,
    live: Option<LiveBridgeHandle>,
}

pub struct SessionDeckApp {
    state: Entity<AppState>,
    sink: AppActionSink,
    daemon_tx: async_channel::Sender<DaemonRequest>,
    daemon_pid: Arc<AtomicU32>,
    shell_status: NativeShellStatus,
    cutover: bool,
    quitting: bool,
    split: Entity<ResizableState>,
    sidebar: Entity<SidebarView>,
    deck: Entity<DeckView>,
    pane_host: Option<Entity<PaneHost>>,
    reported_active: Option<String>,
    settings_view: Entity<SettingsView>,
    modals: Entity<ModalsView>,
    _subscriptions: Vec<Subscription>,
    _tasks: Vec<Task<()>>,
    _shell_guard: NativeShellGuard,
    _instance: SingleInstanceGuard,
}

impl SessionDeckApp {
    fn new(init: AppInit, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let AppInit { settings, cutover, shell_status, shell_rx, shell_guard, instance, connect, live } = init;
        let state = cx.new(|_| AppState::new(settings.clone()));
        let (cmd_tx, cmd_rx) = async_channel::unbounded();
        let sink = state::channel_sink(cmd_tx);
        let (daemon_tx, daemon_rx) = async_channel::unbounded();
        let (inbound_tx, inbound_rx) = async_channel::unbounded();
        let daemon_pid = Arc::new(AtomicU32::new(0));
        match connect {
            Some(connect) => connect(DaemonLink { requests: daemon_rx, inbound: inbound_tx, daemon_pid: daemon_pid.clone() }),
            None => state.update(cx, |s, _| s.status_message = Some("Not connected to the Session Deck service".into())),
        }

        let main_window = window.window_handle();
        let keys = sink.clone();
        let mut subscriptions = vec![
            cx.observe_in(&state, window, |this, _, window, cx| {
                this.follow_active_tab(window, cx);
                cx.notify();
            }),
            cx.intercept_keystrokes(move |event, window, cx| {
                if window.window_handle() != main_window {
                    return;
                }
                let ks = &event.keystroke;
                if let Some(cmd) = shortcut_command(&ks.key, &ks.modifiers, ks.modifiers.secondary(cx)) {
                    keys(cmd);
                    cx.stop_propagation();
                }
            }),
            cx.observe_window_activation(window, |this, window, cx| this.report_visibility(window, cx)),
        ];
        let tasks = vec![
            Self::pump(cmd_rx, window, cx, Self::dispatch),
            Self::pump(inbound_rx, window, cx, Self::take_inbound),
            Self::pump(shell_rx, window, cx, Self::take_shell),
        ];

        let sidebar = cx.new(|cx| SidebarView::new(state.clone(), sink.clone(), window, cx));
        let deck = cx.new(|cx| DeckView::new(state.clone(), sink.clone(), window, cx));
        let pane_host = live.map(|bridge| {
            let host = cx.new(|cx| PaneHost::new(state.clone(), sink.clone(), bridge, window, cx));
            let renderer = PaneHost::renderer(&host, fallback_renderer());
            deck.update(cx, |deck, _| deck.set_pane_renderer(renderer));
            subscriptions.push(cx.observe(&host, |_, _, cx| cx.notify()));
            let pastes = host.downgrade();
            subscriptions.push(cx.intercept_keystrokes(move |event, window, cx| {
                if window.window_handle() != main_window || window.focused(cx).is_some() || !is_plain_paste(&event.keystroke) {
                    return;
                }
                if pastes.update(cx, |host, cx| host.paste_into_active_chat(window, cx)).unwrap_or(false) {
                    cx.stop_propagation();
                }
            }));
            host
        });
        let settings_view = cx.new(|cx| SettingsView::new(state.clone(), sink.clone(), window, cx));
        let modals = cx.new(|cx| ModalsView::new(state.clone(), sink.clone(), window, cx));

        cx.defer_in(window, move |_, _, _| apply_startup_window(&settings));

        Self {
            state,
            sink,
            daemon_tx,
            daemon_pid,
            shell_status,
            cutover,
            quitting: false,
            split: cx.new(|_| ResizableState::default()),
            sidebar,
            deck,
            pane_host,
            reported_active: None,
            settings_view,
            modals,
            _subscriptions: subscriptions,
            _tasks: tasks,
            _shell_guard: shell_guard,
            _instance: instance,
        }
    }

    fn pump<M: 'static>(
        rx: async_channel::Receiver<M>,
        window: &Window,
        cx: &mut Context<Self>,
        on: fn(&mut Self, M, &mut Window, &mut Context<Self>),
    ) -> Task<()> {
        cx.spawn_in(window, async move |this, cx| {
            while let Ok(msg) = rx.recv().await {
                if this.update_in(cx, |this, window, cx| on(this, msg, window, cx)).is_err() {
                    break;
                }
            }
        })
    }

    fn dispatch(&mut self, cmd: AppCommand, window: &mut Window, cx: &mut Context<Self>) {
        let effects = self.state.update(cx, |s, cx| {
            let effects = s.handle(cmd);
            cx.notify();
            effects
        });
        self.run_effects(effects, window, cx);
    }

    fn take_inbound(&mut self, inbound: DaemonInbound, window: &mut Window, cx: &mut Context<Self>) {
        let hydrated = matches!(inbound, DaemonInbound::Snapshot(_));
        let effects = self.state.update(cx, |s, cx| {
            let effects = s.apply_inbound(inbound);
            cx.notify();
            effects
        });
        self.run_effects(effects, window, cx);
        if hydrated {
            self.report_visibility(window, cx);
        }
    }

    /// The daemon's idle auto-restart skips the tab in front, so it hears whenever that changes.
    fn follow_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = self.state.read(cx);
        if !state.has_snapshot {
            return;
        }
        let active = state.active_host_id().map(str::to_string);
        if active != self.reported_active {
            self.report_visibility(window, cx);
        }
    }

    fn take_shell(&mut self, cmd: NativeShellCommand, window: &mut Window, cx: &mut Context<Self>) {
        match cmd {
            NativeShellCommand::ShowWindow => self.run_platform(PlatformEffect::ShowWindow, window, cx),
            NativeShellCommand::OpenSettings => self.dispatch(AppCommand::OpenSettings, window, cx),
            NativeShellCommand::CheckUpdates => self.dispatch(AppCommand::CheckUpdates, window, cx),
            NativeShellCommand::ListKey(key) => self.dispatch(AppCommand::ListKey(key), window, cx),
            NativeShellCommand::Quit => self.quit(cx),
        }
    }

    fn run_effects(&mut self, effects: Vec<Effect>, window: &mut Window, cx: &mut Context<Self>) {
        for effect in effects {
            match effect {
                Effect::Daemon(request) => self.send(request),
                Effect::Platform(effect) => self.run_platform(effect, window, cx),
            }
        }
    }

    fn send(&self, request: DaemonRequest) {
        let _ = self.daemon_tx.try_send(request);
    }

    fn run_platform(&mut self, effect: PlatformEffect, window: &mut Window, cx: &mut Context<Self>) {
        match effect {
            PlatformEffect::ShowWindow => {
                platform::show_and_focus_main_window(WINDOW_TITLE);
                #[cfg(not(windows))]
                window.activate_window();
                self.report_visibility(window, cx);
            }
            PlatformEffect::SetAlwaysOnTop(on) => {
                platform::set_always_on_top(WINDOW_TITLE, on);
            }
            PlatformEffect::SetShowInTaskbar(show) => {
                platform::set_show_in_taskbar(WINDOW_TITLE, show);
            }
            PlatformEffect::SetRunOnLogin(enabled) => {
                let outcome = if !self.cutover {
                    Err("Run on login stays with the WPF deck until cutover".to_string())
                } else {
                    std::env::current_exe()
                        .map_err(|e| e.to_string())
                        .and_then(|exe| platform::set_run_on_login(enabled, &exe))
                };
                if let Err(message) = outcome {
                    self.set_status(message, cx);
                }
            }
            PlatformEffect::ApplyTheme { dark } => {
                theme::apply_theme(dark, Some(window), cx);
                cx.notify();
            }
            PlatformEffect::CopyText(text) => {
                if !crate::clipboard::write_clipboard_text(&text) {
                    self.set_status("Could not copy to the clipboard".to_string(), cx);
                }
            }
            PlatformEffect::AllowDaemonForeground => {
                let pid = self.daemon_pid.load(Ordering::Relaxed);
                if pid != 0 {
                    platform::allow_daemon_foreground(pid);
                }
            }
            PlatformEffect::CheckUpdates => {
                self.set_status("Update checks are not built into this deck yet".to_string(), cx);
            }
            PlatformEffect::Quit => self.quit(cx),
        }
    }

    fn set_status(&self, message: String, cx: &mut Context<Self>) {
        self.state.update(cx, |s, cx| {
            s.status_message = Some(message);
            cx.notify();
        });
    }

    fn report_visibility(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let visible = platform::is_main_window_visible(WINDOW_TITLE);
        let request = self.state.read(cx).visibility(visible, visible && window.is_window_active());
        self.reported_active = Some(request.active_host_id.clone()).filter(|id| !id.is_empty());
        self.send(DaemonRequest::Visibility(request));
    }

    fn quit(&mut self, cx: &mut Context<Self>) {
        self.quitting = true;
        self.remember_geometry(cx);
        cx.quit();
    }

    fn should_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.quitting || !self.shell_status.tray_active {
            self.quitting = true;
            self.remember_geometry(cx);
            cx.defer(|cx| cx.quit());
            return true;
        }
        self.remember_geometry(cx);
        platform::hide_main_window(WINDOW_TITLE);
        self.report_visibility(window, cx);
        false
    }

    /// Geometry lives in the settings the WPF deck shares, so it is saved only after cutover.
    fn remember_geometry(&mut self, cx: &mut Context<Self>) {
        if !self.cutover {
            return;
        }
        let Some((left, top, width, height, maximized)) = platform::get_window_placement_rect(WINDOW_TITLE) else {
            return;
        };
        let patch = SettingsPatch {
            window_left: Some(Some(left)),
            window_top: Some(Some(top)),
            window_width: Some(width),
            window_height: Some(height),
            window_maximized: Some(maximized),
            ..SettingsPatch::default()
        };
        let effects = self.state.update(cx, |s, _| s.handle(AppCommand::PatchSettings(Box::new(patch))));
        for effect in effects {
            if let Effect::Daemon(request) = effect {
                self.send(request);
            }
        }
    }

    fn render_header(&self, p: &DeckPalette, cx: &Context<Self>) -> impl IntoElement {
        let state = self.state.read(cx);
        let on_top = state.settings.always_on_top;
        let status = match (&state.status_message, state.daemon_connected) {
            (Some(message), _) => message.clone(),
            (None, true) => format!("{} live · {} unread", state.live_count(), state.unread_count()),
            (None, false) => "Connecting…".to_string(),
        };
        let (update, top, settings) = (self.sink.clone(), self.sink.clone(), self.sink.clone());
        div()
            .flex()
            .items_center()
            .gap_2()
            .h(px(40.))
            .px_3()
            .bg(p.titlebar_bg)
            .border_b_1()
            .border_color(p.border)
            .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(WINDOW_TITLE))
            .child(div().flex_1().min_w_0().truncate().text_xs().text_color(p.fg2).child(status))
            .child(
                Button::new("sd-update")
                    .ghost()
                    .small()
                    .icon(IconName::CircleArrowUp)
                    .tooltip("Check for updates")
                    .on_click(move |_, _, _| update(AppCommand::CheckUpdates)),
            )
            .child(
                Button::new("sd-always-on-top")
                    .ghost()
                    .small()
                    .icon(if on_top { IconName::PinOff } else { IconName::Pin })
                    .selected(on_top)
                    .tooltip(if on_top { "Stop keeping on top" } else { "Keep on top" })
                    .on_click(move |_, _, _| top(AppCommand::ToggleAlwaysOnTop)),
            )
            .child(
                Button::new("sd-settings")
                    .ghost()
                    .small()
                    .icon(IconName::Settings)
                    .tooltip("Settings")
                    .on_click(move |_, _, _| settings(AppCommand::OpenSettings)),
            )
    }
}

impl SessionDeckApp {
    /// The deck, with a session's swarm board or MCP manager over it while one is open.
    fn render_deck(&self, cx: &Context<Self>) -> impl IntoElement {
        let overlay = self.pane_host.as_ref().filter(|host| host.read(cx).overlay().is_some()).cloned();
        div().relative().size_full().child(self.deck.clone()).when_some(overlay, |deck, host| {
            deck.child(div().id("sd-pane-overlay").absolute().inset_0().occlude().child(host))
        })
    }
}

fn apply_startup_window(s: &Settings) {
    if s.always_on_top {
        platform::set_always_on_top(WINDOW_TITLE, true);
    }
    if !s.show_in_taskbar {
        platform::set_show_in_taskbar(WINDOW_TITLE, false);
    }
    if let (Some(left), Some(top)) = (s.window_left, s.window_top) {
        let (w, h) = initial_size(s);
        platform::apply_window_placement(WINDOW_TITLE, left, top, f64::from(w), f64::from(h), s.window_maximized);
    }
}

impl Render for SessionDeckApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = DeckPalette::get(cx);
        let (sidebar_width, overlay) = {
            let s = self.state.read(cx);
            (s.sidebar_width, s.overlay.clone())
        };
        let state = self.state.clone();
        let body = h_resizable("sd-split")
            .with_state(&self.split)
            .on_resize(move |split, _, cx| {
                if let Some(width) = split.read(cx).sizes().first().copied() {
                    state.update(cx, |s, _| s.sidebar_width = f32::from(width));
                }
            })
            .child(
                resizable_panel()
                    .size(px(sidebar_width))
                    .size_range(px(SIDEBAR_RANGE.start)..px(SIDEBAR_RANGE.end))
                    .child(self.sidebar.clone()),
            )
            .child(resizable_panel().child(self.render_deck(cx)));
        let overlay = match overlay {
            ActiveOverlay::None => None,
            ActiveOverlay::Settings => Some(self.settings_view.clone().into_any_element()),
            ActiveOverlay::GroupPrompt(_) => Some(self.modals.clone().into_any_element()),
        };
        div()
            .id("sd-root")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(p.window_bg)
            .text_color(p.fg)
            .font_family(theme::ui_font())
            .child(self.render_header(&p, cx))
            .child(div().flex_1().min_h_0().child(body))
            .when_some(overlay, |root, card| {
                root.child(
                    div()
                        .id("sd-scrim")
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(gpui_kit::black().opacity(0.4))
                        .occlude()
                        .child(card),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mods(control: bool, shift: bool, alt: bool) -> Modifiers {
        Modifiers { control, shift, alt, ..Default::default() }
    }

    #[test]
    fn window_shortcuts_map_to_their_commands() {
        assert_eq!(shortcut_command("tab", &mods(true, false, false), true), Some(AppCommand::CycleTab(1)));
        assert_eq!(shortcut_command("tab", &mods(true, true, false), true), Some(AppCommand::CycleTab(-1)));
        assert_eq!(shortcut_command("w", &mods(true, true, false), true), Some(AppCommand::CloseActiveTab));
        assert_eq!(shortcut_command("0", &mods(true, false, false), true), Some(AppCommand::ResetZoom));
        for key in ListNavKey::ALL {
            let name = key.name().to_ascii_lowercase();
            assert_eq!(shortcut_command(&name, &mods(false, false, false), false), Some(AppCommand::ListKey(key)));
        }
    }

    #[test]
    fn only_a_bare_ctrl_v_is_a_paste() {
        let ks = |s: &'static str| gpui_kit::Keystroke::parse(s).unwrap();
        assert!(is_plain_paste(&ks("ctrl-v")));
        assert!(!is_plain_paste(&ks("ctrl-shift-v")));
        assert!(!is_plain_paste(&ks("ctrl-alt-v")), "AltGr+V is typing");
        assert!(!is_plain_paste(&ks("v")));
        assert!(!is_plain_paste(&ks("ctrl-c")));
    }

    #[test]
    fn typing_is_left_alone() {
        assert_eq!(shortcut_command("w", &mods(true, false, false), true), None, "Ctrl+W is the terminal's");
        assert_eq!(shortcut_command("0", &mods(true, true, true), true), None, "AltGr is Ctrl+Alt");
        assert_eq!(shortcut_command("tab", &mods(false, false, false), false), None);
        assert_eq!(shortcut_command("f13", &mods(false, true, false), false), None);
        assert_eq!(shortcut_command("a", &mods(false, false, false), false), None);
    }

    #[test]
    fn the_first_window_takes_its_size_from_settings_within_the_minimum() {
        let mut s = Settings::default();
        assert_eq!(initial_size(&s), (1280.0, 820.0), "unset sizes fall back");
        s.window_width = 300.0;
        s.window_height = 900.0;
        assert_eq!(initial_size(&s), (MIN_WIDTH, 900.0));
        s.window_width = f64::NAN;
        assert_eq!(initial_size(&s).0, 1280.0);
    }

    #[test]
    fn settings_are_read_from_the_data_folder_and_a_bad_file_is_the_default() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load_settings(dir.path()), Settings::default());
        std::fs::write(dir.path().join("settings.json"), r#"{ "Theme": "Light", "AlwaysOnTop": true }"#).unwrap();
        let s = load_settings(dir.path());
        assert_eq!(s.theme, "Light");
        assert!(s.always_on_top);
        std::fs::write(dir.path().join("settings.json"), "not json").unwrap();
        assert_eq!(load_settings(dir.path()), Settings::default());
    }
}
