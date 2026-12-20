use std::borrow::Cow;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::resizable::{ResizableState, h_resizable, resizable_panel};
use gpui_kit::component::{Sizable as _, TitleBar};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyWindowHandle, App, AssetSource, Bounds, Context, DispatchPhase, Entity, FontWeight, KeyContext, Modifiers, MouseButton,
    MouseMoveEvent, Pixels, Point, ScrollEvent, SharedString, Subscription, Task, TitlebarOptions, WeakEntity, Window,
    WindowBounds, WindowOptions, canvas, div, px, size,
};
use sd_protocol::{Settings, SettingsPatch};

use crate::daemon_bridge::LiveBridgeHandle;
use crate::pane_host::PaneHost;
use crate::platform::{self, ListNavKey, NativeShellCommand, NativeShellGuard, NativeShellStatus, SingleInstanceGuard, WINDOW_TITLE};
use crate::state::{self, ActiveOverlay, AppActionSink, AppCommand, AppState, DaemonInbound, DaemonRequest, Effect, PlatformEffect};
use crate::theme::{self, DeckPalette};
use crate::updater::{self, CheckOutcome, InstallPaths, Updater};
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
const GEOMETRY_SETTLE: Duration = Duration::from_millis(500);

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
    let lifecycle = Lifecycle::of_process();

    gpui_kit::application().with_assets(SessionDeckAssets).run(move |cx: &mut App| {
        gpui_kit::init(cx);
        let _ = cx.text_system().add_fonts(FONTS.iter().map(|f| Cow::Borrowed(*f)).collect());
        theme::resolve_fonts(cx);
        theme::apply_theme(theme::is_dark_theme(&settings.theme), None, cx);
        let (shell_status, shell_rx, shell_guard) = platform::init_native_shell();

        let (w, h) = initial_size(&settings);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(w), px(h)), cx))),
            titlebar: Some(titlebar_options()),
            window_min_size: Some(size(px(MIN_WIDTH), px(MIN_HEIGHT))),
            ..TitleBar::window_options()
        };
        let init = AppInit { settings, cutover, lifecycle, shell_status, shell_rx, shell_guard, instance, connect, live };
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

pub fn has_input_context(context_stack: &[KeyContext]) -> bool {
    context_stack.iter().any(|ctx| ctx.contains("Input"))
}

/// A Ctrl+V that no text box or terminal will take goes to the front pane, wherever the keyboard is: dictation
/// tools send one after a click on a button, a menu or the pane itself has left the focus there.
pub fn intercept_pastes(pastes: WeakEntity<PaneHost>, main_window: AnyWindowHandle, cx: &mut App) -> Subscription {
    cx.intercept_keystrokes(move |event, window, cx| {
        if window.window_handle() != main_window {
            return;
        }
        let ks = &event.keystroke;
        let in_input = has_input_context(&event.context_stack);
        let in_terminal = || pastes.read_with(cx, |host, cx| host.is_terminal_focused(window, cx)).unwrap_or(false);
        if is_plain_paste(ks) {
            let in_terminal = in_terminal();
            let had_focus = window.focused(cx).is_some();
            let active_win = window.is_window_active();
            let pane = pastes.read_with(cx, |host, cx| host.active_pane_kind(cx)).unwrap_or("none");
            if in_input {
                crate::panic_log::trace_paste(&format!("key=ctrl-v route=input-context active_win={active_win} had_focus={had_focus} pane={pane}"));
                return;
            }
            if in_terminal {
                crate::panic_log::trace_paste(&format!("key=ctrl-v route=terminal-focused active_win={active_win} had_focus={had_focus} pane={pane}"));
                return;
            }
            let handled = pastes.update(cx, |host, cx| host.paste_into_active_pane(window, cx)).unwrap_or(false);
            crate::panic_log::trace_paste(&format!(
                "key=ctrl-v route=fallback handled={handled} active_win={active_win} had_focus={had_focus} pane={pane}"
            ));
            if handled {
                cx.stop_propagation();
            }
        } else if ks.key == "v" {
            let m = &ks.modifiers;
            if m.control || m.platform || (!in_input && !in_terminal()) {
                crate::panic_log::trace_paste(&format!(
                    "key=v ctrl={} alt={} shift={} win={} in_input={in_input} had_focus={} active_win={}",
                    m.control,
                    m.alt,
                    m.shift,
                    m.platform,
                    window.focused(cx).is_some(),
                    window.is_window_active()
                ));
            }
        }
    })
}

/// Long enough that a pointer sweeping across the deck on its way to the other monitor does not take the foreground.
pub const HOVER_ACTIVATE_DELAY: Duration = Duration::from_millis(150);

/// Alt is held through Alt+Tab and the Windows key through the shell's shortcuts: the window is being chosen by keyboard.
pub fn should_hover_activate(window_active: bool, pressed_button: Option<MouseButton>, modifiers: &Modifiers) -> bool {
    !window_active && pressed_button.is_none() && !modifiers.alt && !modifiers.platform
}

pub fn should_scroll_activate(window_active: bool, modifiers: &Modifiers) -> bool {
    !window_active && !modifiers.alt && !modifiers.platform
}

/// Brings the deck to the foreground for the pointer; `true` when it did.
pub type PointerActivator = Rc<dyn Fn(&mut Window, &mut App) -> bool>;

/// On Windows the platform checks the pointer is over the deck itself, not over a window covering it.
pub fn activate_for_pointer(window: &mut Window, _cx: &mut App) -> bool {
    #[cfg(windows)]
    {
        let _ = window;
        platform::activate_main_window_on_hover(WINDOW_TITLE)
    }
    #[cfg(not(windows))]
    {
        if !window.is_window_hovered() {
            return false;
        }
        window.activate_window();
        true
    }
}

/// Focus follows the pointer: Windows scrolls a window under the pointer without bringing it forward, so a deck being
/// read and scrolled on one monitor showed no caret while dictation's Ctrl+V went to the window in front on the other.
/// The deck comes forward on a wheel at once, or once the pointer has rested on it, and the front pane takes the caret.
pub struct PointerFocus {
    panes: WeakEntity<PaneHost>,
    activate: PointerActivator,
    pending: Option<Task<()>>,
    last_move: Option<Point<Pixels>>,
    /// Where the pointer sat when the deck lost the foreground. Windows repeats a move there as windows rearrange
    /// under a still pointer, which is not the person coming back.
    left_at: Option<Point<Pixels>>,
    _activation: Subscription,
}

impl PointerFocus {
    pub fn new(panes: WeakEntity<PaneHost>, activate: PointerActivator, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let activation = cx.observe_window_activation(window, |this, window, cx| this.activation_changed(window, cx));
        Self { panes, activate, pending: None, last_move: None, left_at: None, _activation: activation }
    }

    /// Capture phase, so it sees every move and wheel before anything that stops one (Ctrl+wheel zooms in capture),
    /// as long as it is painted first. It never stops one itself: what is under the pointer still hovers and scrolls.
    pub fn layer(this: &Entity<Self>) -> impl IntoElement {
        let (moves, wheels) = (this.downgrade(), this.downgrade());
        canvas(
            |_, _, _| (),
            move |_, _, window, _| {
                window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, cx| {
                    if phase == DispatchPhase::Capture {
                        moves.update(cx, |this, cx| this.pointer_moved(e, window, cx)).ok();
                    }
                });
                window.on_mouse_event(move |e: &ScrollEvent, phase, window, cx| {
                    if phase == DispatchPhase::Capture {
                        wheels.update(cx, |this, cx| this.wheel_turned(e, window, cx)).ok();
                    }
                });
            },
        )
        .absolute()
        .inset_0()
    }

    fn activation_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.pending = None;
        if window.is_window_active() {
            self.left_at = None;
            self.focus_front_pane(window, cx);
        } else {
            self.left_at = self.last_move;
        }
    }

    fn focus_front_pane(&self, window: &mut Window, cx: &mut App) -> bool {
        self.panes.update(cx, |host, cx| host.ensure_active_pane_focused(window, cx)).unwrap_or(false)
    }

    /// The dwell runs from the first move and is not pushed back by later ones, or a pointer that keeps moving over
    /// the deck would never bring it forward.
    fn pointer_moved(&mut self, event: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.last_move = Some(event.position);
        if !should_hover_activate(window.is_window_active(), event.pressed_button, &event.modifiers) {
            self.pending = None;
            return;
        }
        if self.pending.is_some() || self.left_at == Some(event.position) {
            return;
        }
        self.left_at = None;
        let dwell = cx.background_executor().timer(HOVER_ACTIVATE_DELAY);
        self.pending = Some(cx.spawn_in(window, async move |this, cx| {
            dwell.await;
            this.update_in(cx, |this, window, cx| this.activate_now(window, cx)).ok();
        }));
    }

    /// Activated from a task, off the input callback: taking the foreground sends the window messages of its own.
    fn wheel_turned(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        let active = window.is_window_active();
        if should_scroll_activate(active, &event.modifiers) {
            self.pending = Some(cx.spawn_in(window, async move |this, cx| {
                this.update_in(cx, |this, window, cx| this.activate_now(window, cx)).ok();
            }));
        } else if active && window.focused(cx).is_none() {
            self.focus_front_pane(window, cx);
        }
    }

    fn activate_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.pending = None;
        if !window.is_window_active() && (self.activate)(window, cx) {
            self.focus_front_pane(window, cx);
        }
    }
}

/// The native title names the window for Alt+Tab, the taskbar and every `FindWindowW` in `platform`.
pub fn titlebar_options() -> TitlebarOptions {
    TitlebarOptions { title: Some(WINDOW_TITLE.into()), ..TitleBar::title_bar_options() }
}

/// `None` when the settings already hold this placement, to within the pixel a round trip through DPI scaling can move it.
pub fn geometry_patch(s: &Settings, (left, top, width, height, maximized): (f64, f64, f64, f64, bool)) -> Option<SettingsPatch> {
    let near = |a: f64, b: f64| (a - b).abs() < 1.0;
    let same = s.window_left.is_some_and(|l| near(l, left))
        && s.window_top.is_some_and(|t| near(t, top))
        && near(s.window_width, width)
        && near(s.window_height, height)
        && s.window_maximized == maximized;
    (!same).then(|| SettingsPatch {
        window_left: Some(Some(left)),
        window_top: Some(Some(top)),
        window_width: Some(width),
        window_height: Some(height),
        window_maximized: Some(maximized),
        ..SettingsPatch::default()
    })
}

pub fn title_status(state: &AppState) -> String {
    match (&state.status_message, state.daemon_connected) {
        (Some(message), _) => message.clone(),
        (None, true) => format!("{} live · {} unread", state.live_count(), state.unread_count()),
        (None, false) => "Connecting…".to_string(),
    }
}

/// On Windows a press anywhere in the bar's drag area is a caption press (`HTCAPTION`) that starts the system move
/// loop and never reaches the button, unless a hitbox that blocks the mouse sits above the area: hence `occlude`.
/// The actions in `SessionsWindow`'s order: an update waiting to be applied (shown only then), Settings, and
/// Always on top, which is filled while it is on.
pub fn title_bar(status: String, update_tag: Option<&str>, on_top: bool, sink: &AppActionSink, p: &DeckPalette) -> TitleBar {
    let (update, top, settings) = (sink.clone(), sink.clone(), sink.clone());
    let update_tip = update_tag.map(|tag| format!("Update to {tag} ready \u{2014} click to restart"));
    TitleBar::new()
        .bg(p.titlebar_bg)
        .border_color(p.border)
        .child(
            // `TitleBar`'s own row has no `min-width: 0`: a status whose text counted towards it would push the actions out.
            div()
                .flex_1()
                .w_0()
                .min_w_0()
                .flex()
                .items_center()
                .gap_2()
                .child(div().flex_none().text_sm().font_weight(FontWeight::SEMIBOLD).child(WINDOW_TITLE))
                .child(div().debug_selector(|| "sd-title-status".into()).min_w_0().truncate().text_xs().text_color(p.fg2).child(status)),
        )
        .child(
            div()
                .id("sd-title-actions")
                .debug_selector(|| "sd-title-actions".into())
                .flex_none()
                .flex()
                .items_center()
                .gap_1()
                .pr_1()
                .occlude()
                .on_mouse_down(MouseButton::Left, |_, window, cx| {
                    window.prevent_default();
                    cx.stop_propagation();
                })
                .when_some(update_tip, |d, tip| {
                    d.child(
                        Button::new("sd-update")
                            .debug_selector(|| "sd-update".into())
                            .primary()
                            .small()
                            .icon(IconName::CircleArrowUp)
                            .tooltip(tip)
                            .on_click(move |_, _, _| update(AppCommand::ApplyUpdate)),
                    )
                })
                .child(
                    Button::new("sd-settings")
                        .debug_selector(|| "sd-settings".into())
                        .ghost()
                        .small()
                        .icon(IconName::Settings)
                        .tooltip("Settings")
                        .on_click(move |_, _, _| settings(AppCommand::OpenSettings)),
                )
                .child({
                    let button = Button::new("sd-always-on-top").debug_selector(|| "sd-always-on-top".into());
                    if on_top { button.primary() } else { button.ghost() }
                        .small()
                        .icon(IconName::Pin)
                        .tooltip(if on_top { "Always on top: ON (click to turn off)" } else { "Keep window always on top" })
                        .on_click(move |_, _, _| top(AppCommand::ToggleAlwaysOnTop))
                }),
        )
}

/// The install's paths when this process is the installed copy, and its updater when it checks. A dev or test build has neither.
struct Lifecycle {
    installed: Option<InstallPaths>,
    updater: Option<Arc<Updater>>,
    /// `SD_FAKE_UPDATE`: the update button shows for this tag and no `gh` runs, as in the WPF deck.
    fake_update: Option<String>,
}

impl Lifecycle {
    fn of_process() -> Self {
        let fake_update = std::env::var(updater::FAKE_UPDATE_ENV).ok().filter(|t| !t.trim().is_empty());
        Self::new(InstallPaths::of_running_instance(), fake_update, |paths| {
            Updater::new(paths, updater::current_version(), Box::<updater::GhCli>::default())
        })
    }

    fn new(installed: Option<InstallPaths>, fake_update: Option<String>, updater_for: impl FnOnce(InstallPaths) -> Updater) -> Self {
        let updater = match (&installed, &fake_update) {
            (Some(paths), None) => Some(Arc::new(updater_for(paths.clone()))),
            _ => None,
        };
        Self { installed, updater, fake_update }
    }
}

struct AppInit {
    settings: Settings,
    cutover: bool,
    lifecycle: Lifecycle,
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
    installed: bool,
    updater: Option<Arc<Updater>>,
    fake_update: Option<String>,
    run_on_login_synced: bool,
    quitting: bool,
    split: Entity<ResizableState>,
    sidebar_width_seen: f32,
    geometry_save: Option<Task<()>>,
    sidebar: Entity<SidebarView>,
    deck: Entity<DeckView>,
    _pane_host: Option<Entity<PaneHost>>,
    pointer: Option<Entity<PointerFocus>>,
    reported_active: Option<String>,
    window_visible_seen: Option<bool>,
    status_seen: u64,
    status_clear: Option<Task<()>>,
    settings_view: Entity<SettingsView>,
    modals: Entity<ModalsView>,
    _subscriptions: Vec<Subscription>,
    _tasks: Vec<Task<()>>,
    _shell_guard: NativeShellGuard,
    _instance: SingleInstanceGuard,
}

impl SessionDeckApp {
    fn new(init: AppInit, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let AppInit { settings, cutover, lifecycle, shell_status, shell_rx, shell_guard, instance, connect, live } = init;
        let Lifecycle { installed: install, updater, fake_update } = lifecycle;
        let installed = install.is_some();
        let state = cx.new(|_| {
            let mut s = AppState::new(settings.clone());
            s.run_on_login_applies = platform::run_on_login_applies(installed, cutover);
            s.update_ready_tag = fake_update.clone();
            s
        });
        let missing_keys = platform::hotkeys_owned_elsewhere(&shell_status.hotkeys_owned);
        if !missing_keys.is_empty() {
            crate::panic_log::note(&format!("list hot keys owned elsewhere: {}", missing_keys.join(",")));
        }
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
                this.follow_sidebar_width(window, cx);
                this.clear_status_later(cx);
                cx.notify();
            }),
            cx.observe_window_bounds(window, |this, _, cx| this.save_geometry_when_settled(cx)),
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
        let mut tasks = vec![
            Self::pump(cmd_rx, window, cx, Self::dispatch),
            Self::pump(inbound_rx, window, cx, Self::take_inbound),
            Self::pump(shell_rx, window, cx, Self::take_shell),
        ];
        if let Some(paths) = install {
            tasks.push(Self::confirm_startup(paths, cx));
        }
        if let Some(updater) = &updater {
            tasks.push(Self::start_updater(updater.clone(), cx));
        }

        let sidebar = cx.new(|cx| SidebarView::new(state.clone(), sink.clone(), window, cx));
        let deck = cx.new(|cx| DeckView::new(state.clone(), sink.clone(), window, cx));
        let pane_host = live.map(|bridge| {
            let host = cx.new(|cx| PaneHost::new(state.clone(), sink.clone(), bridge, window, cx));
            let renderer = PaneHost::renderer(&host, fallback_renderer());
            deck.update(cx, |deck, _| deck.set_pane_renderer(renderer));
            subscriptions.push(cx.observe(&host, |_, _, cx| cx.notify()));
            subscriptions.push(intercept_pastes(host.downgrade(), main_window, cx));
            host
        });
        let pointer = pane_host.as_ref().map(|host| {
            let panes = host.downgrade();
            cx.new(|cx| PointerFocus::new(panes, Rc::new(activate_for_pointer), window, cx))
        });
        let settings_view = cx.new(|cx| SettingsView::new(state.clone(), sink.clone(), window, cx));
        let modals = cx.new(|cx| ModalsView::new(state.clone(), sink.clone(), window, cx));

        cx.defer_in(window, move |_, _, _| apply_startup_window(&settings));
        let sidebar_width_seen = state.read(cx).sidebar_width;
        let status_seen = state.read(cx).status_generation;

        Self {
            state,
            sink,
            daemon_tx,
            daemon_pid,
            shell_status,
            cutover,
            installed,
            updater,
            fake_update,
            run_on_login_synced: false,
            quitting: false,
            split: cx.new(|_| ResizableState::default()),
            sidebar_width_seen,
            geometry_save: None,
            sidebar,
            deck,
            _pane_host: pane_host,
            pointer,
            reported_active: None,
            window_visible_seen: None,
            status_seen,
            status_clear: None,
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
            self.sync_run_on_login_once(cx);
        }
    }

    // ---------------- lifecycle: update and run at login ----------------

    /// Any installed build, `SD_FAKE_UPDATE` or not, ends a pending update's boot count once it has stayed up; otherwise
    /// the next start would count a second boot and roll back.
    fn confirm_startup(paths: updater::InstallPaths, cx: &mut Context<Self>) -> Task<()> {
        let settle = cx.background_executor().timer(updater::CONFIRM_AFTER);
        cx.background_executor().spawn(async move {
            settle.await;
            updater::confirm_startup_ok(&paths);
        })
    }

    /// `App.StartUpdater`: check now and every 30 minutes.
    fn start_updater(updater: Arc<Updater>, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                let checking = updater.clone();
                let outcome = cx.background_executor().spawn(async move { checking.check(false, Instant::now()) }).await;
                if this.update(cx, |this, cx| this.take_check(outcome, false, cx)).is_err() {
                    break;
                }
                cx.background_executor().timer(updater::CHECK_PERIOD).await;
            }
        })
    }

    /// `force` is a check asked for by hand: past the debounce, and answered in the title bar and from the tray.
    fn check_for_update(&mut self, force: bool, cx: &mut Context<Self>) {
        if let Some(tag) = &self.fake_update {
            if force {
                self.take_check(CheckOutcome::AlreadyStaged(tag.clone()), true, cx);
            }
            return;
        }
        let Some(updater) = self.updater.clone() else {
            if force {
                self.take_check(CheckOutcome::NotInstalled, true, cx);
            }
            return;
        };
        cx.spawn(async move |this, cx| {
            let outcome = cx.background_executor().spawn(async move { updater.check(force, Instant::now()) }).await;
            let _ = this.update(cx, |this, cx| this.take_check(outcome, force, cx));
        })
        .detach();
    }

    fn take_check(&mut self, outcome: CheckOutcome, feedback: bool, cx: &mut Context<Self>) {
        if let Some(tag) = outcome.ready_tag() {
            let tag = tag.to_string();
            self.state.update(cx, |s, cx| {
                s.update_ready_tag = Some(tag);
                cx.notify();
            });
        }
        if feedback {
            let (text, warning) = outcome.feedback();
            platform::show_tray_balloon(WINDOW_TITLE, &text, warning);
            self.set_status(text, cx);
        }
    }

    /// `App.ApplyUpdate`: what the deck holds is saved first, then the staged build takes this one's place and starts.
    fn apply_update(&mut self, cx: &mut Context<Self>) {
        if self.fake_update.is_some() {
            self.set_status(format!("{} is set: there is no real update to apply", updater::FAKE_UPDATE_ENV), cx);
            return;
        }
        let Some(updater) = self.updater.clone() else {
            self.set_status(CheckOutcome::NotInstalled.feedback().0, cx);
            return;
        };
        self.remember_geometry(cx);
        crate::views::chat::flush_drafts();
        let args: Vec<String> = std::env::args().collect();
        match updater.apply_staged(|exe| updater::launch_detached(exe, &updater::relaunch_args(&args, true))) {
            Ok(_) => self.quit(cx),
            Err(message) => {
                crate::panic_log::note(&format!("update: {message}"));
                self.set_status(message, cx);
            }
        }
    }

    fn run_on_login_target(&self) -> Result<std::path::PathBuf, String> {
        let installed_exe = InstallPaths::expected().map(|p| p.exe());
        platform::run_on_login_target(self.installed, self.cutover, installed_exe.as_deref(), Path::is_file)
    }

    /// `App.ApplyRunOnLogin` at startup, from the daemon's settings, so the Run value follows the install if it moved.
    fn sync_run_on_login_once(&mut self, cx: &mut Context<Self>) {
        if self.run_on_login_synced {
            return;
        }
        self.run_on_login_synced = true;
        if !platform::run_on_login_applies(self.installed, self.cutover) {
            return;
        }
        let enabled = self.state.read(cx).settings.run_on_login;
        if let Err(message) = self.run_on_login_target().and_then(|exe| platform::set_run_on_login(enabled, &exe)) {
            crate::panic_log::note(&format!("run at login: {message}"));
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

    /// `.size()` on the panel counts only before its first layout, so a width the settings bring later is applied here.
    fn follow_sidebar_width(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let width = self.state.read(cx).sidebar_width;
        if width == self.sidebar_width_seen {
            return;
        }
        self.sidebar_width_seen = width;
        let shown = self.split.read(cx).sizes().first().copied().map(f32::from);
        if shown.is_some_and(|shown| (shown - width).abs() > 0.5) {
            self.split.update(cx, |split, cx| split.resize_panel(0, px(width), window, cx));
        }
    }

    /// A status said through `set_status` goes after `STATUS_SHOWN_FOR`, unless another has replaced it by then.
    fn clear_status_later(&mut self, cx: &mut Context<Self>) {
        let generation = self.state.read(cx).status_generation;
        if generation == self.status_seen {
            return;
        }
        self.status_seen = generation;
        let (sink, wait) = (self.sink.clone(), cx.background_executor().timer(state::STATUS_SHOWN_FOR));
        self.status_clear = Some(cx.spawn(async move |_, _| {
            wait.await;
            sink(AppCommand::ClearStatus(generation));
        }));
    }

    fn save_geometry_when_settled(&mut self, cx: &mut Context<Self>) {
        let settle = cx.background_executor().timer(GEOMETRY_SETTLE);
        self.geometry_save = Some(cx.spawn(async move |this, cx| {
            settle.await;
            let _ = this.update(cx, |this, cx| this.remember_geometry(cx));
        }));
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
                self.check_for_update(false, cx);
            }
            PlatformEffect::SetAlwaysOnTop(on) => {
                platform::set_always_on_top(WINDOW_TITLE, on);
            }
            PlatformEffect::SetShowInTaskbar(show) => {
                platform::set_show_in_taskbar(WINDOW_TITLE, show);
            }
            PlatformEffect::SetRunOnLogin(enabled) => {
                let applies = platform::run_on_login_applies(self.installed, self.cutover);
                let outcome = self.run_on_login_target().and_then(|exe| platform::set_run_on_login(enabled, &exe));
                self.state.update(cx, |s, cx| {
                    match outcome {
                        Ok(()) => s.settings_succeeded(state::SettingsAction::RunOnLogin),
                        Err(message) if !applies => s.settings_noted(state::SettingsAction::RunOnLogin, message),
                        Err(message) => s.settings_failed(state::SettingsAction::RunOnLogin, message),
                    }
                    cx.notify();
                });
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
            PlatformEffect::CheckUpdates => self.check_for_update(true, cx),
            PlatformEffect::ApplyUpdate => self.apply_update(cx),
            PlatformEffect::Quit => self.quit(cx),
        }
    }

    fn set_status(&self, message: String, cx: &mut Context<Self>) {
        self.state.update(cx, |s, cx| {
            s.set_status(message);
            cx.notify();
        });
    }

    fn report_visibility(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let visible = platform::is_main_window_visible(WINDOW_TITLE);
        if self.window_visible_seen != Some(visible) {
            self.window_visible_seen = Some(visible);
            (self.sink)(AppCommand::SetWindowVisible(visible));
        }
        let request = self.state.read(cx).visibility(visible, visible && window.is_window_active());
        self.reported_active = Some(request.active_host_id.clone()).filter(|id| !id.is_empty());
        self.send(DaemonRequest::Visibility(request));
    }

    fn quit(&mut self, cx: &mut Context<Self>) {
        self.quitting = true;
        self.remember_geometry(cx);
        crate::views::chat::flush_drafts();
        cx.quit();
    }

    fn should_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        crate::views::chat::flush_drafts();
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

    fn remember_geometry(&mut self, cx: &mut Context<Self>) {
        let Some(placement) = platform::get_window_placement_rect(WINDOW_TITLE) else {
            return;
        };
        let Some(patch) = geometry_patch(&self.state.read(cx).settings, placement) else {
            return;
        };
        let effects = self.state.update(cx, |s, _| s.handle(AppCommand::PatchSettings(Box::new(patch))));
        for effect in effects {
            if let Effect::Daemon(request) = effect {
                self.send(request);
            }
        }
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
        let sink = self.sink.clone();
        let body = h_resizable("sd-split")
            .with_state(&self.split)
            .on_resize(move |split, _, cx| {
                if let Some(width) = split.read(cx).sizes().first().copied() {
                    sink(AppCommand::SetSidebarWidth(f32::from(width)));
                }
            })
            .child(
                resizable_panel()
                    .size(px(sidebar_width))
                    .size_range(px(state::SIDEBAR_RANGE.start)..px(state::SIDEBAR_RANGE.end))
                    .child(self.sidebar.clone()),
            )
            .child(resizable_panel().child(self.deck.clone()));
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
            .children(self.pointer.as_ref().map(PointerFocus::layer))
            .child({
                let s = self.state.read(cx);
                title_bar(title_status(s), s.update_ready_tag.as_deref(), s.settings.always_on_top, &self.sink, &p)
            })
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
    use gpui_kit::{Pixels, Point, ScrollDelta, ScrollEvent, point};
    use gpui_test::{TestAppContext, VisualTestContext};
    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::Mutex;

    fn mods(control: bool, shift: bool, alt: bool) -> Modifiers {
        Modifiers { control, shift, alt, ..Default::default() }
    }

    #[test]
    fn an_installed_build_is_confirmed_whether_or_not_it_checks_for_updates() {
        let paths = InstallPaths::new(r"C:\Users\me\AppData\Local\Programs\SessionDeck");
        let made = Cell::new(0);
        let updater_for = |p: InstallPaths| {
            made.set(made.get() + 1);
            Updater::new(p, "0.5.146", Box::<updater::GhCli>::default())
        };

        let faked = Lifecycle::new(Some(paths.clone()), Some("v9.9.9".into()), updater_for);
        assert_eq!(faked.installed.as_ref(), Some(&paths), "SD_FAKE_UPDATE must not skip confirming a pending update's boot");
        assert!(faked.updater.is_none());
        assert_eq!(made.get(), 0);

        let checking = Lifecycle::new(Some(paths.clone()), None, updater_for);
        assert_eq!(checking.installed.as_ref(), Some(&paths));
        assert_eq!(checking.updater.as_ref().map(|u| u.paths().clone()), Some(paths));
        assert_eq!(made.get(), 1);

        let dev = Lifecycle::new(None, None, updater_for);
        assert!(dev.installed.is_none() && dev.updater.is_none());
        assert_eq!(made.get(), 1);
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
    fn a_keystroke_is_in_a_text_box_when_any_context_on_its_path_is_an_input() {
        let ctx = |s: &str| KeyContext::parse(s).unwrap();
        assert!(!has_input_context(&[]));
        assert!(!has_input_context(&[ctx("Root"), ctx("ChatView")]));
        assert!(!has_input_context(&[ctx("Root"), ctx("Terminal")]));
        assert!(has_input_context(&[ctx("Root"), ctx("ChatView"), ctx("Input")]));
        assert!(has_input_context(&[ctx("Input multiline")]), "a textarea is an input too");
        assert!(has_input_context(&[ctx("Input"), ctx("PopupMenu")]), "wherever on the path it sits");
    }

    #[test]
    fn only_a_deck_behind_with_no_button_alt_or_windows_key_down_is_brought_forward_by_the_pointer() {
        let none = Modifiers::default();
        assert!(should_hover_activate(false, None, &none));
        assert!(!should_hover_activate(true, None, &none), "a deck already in front");
        assert!(!should_hover_activate(false, Some(MouseButton::Left), &none), "a drag from another window");
        assert!(!should_hover_activate(false, Some(MouseButton::Right), &none));
        assert!(!should_hover_activate(false, None, &mods(false, false, true)), "Alt+Tab is choosing a window");
        assert!(!should_hover_activate(false, None, &Modifiers { platform: true, ..none }), "so is the Windows key");
        assert!(should_hover_activate(false, None, &mods(true, true, false)), "Ctrl and Shift do not choose windows");

        assert!(should_scroll_activate(false, &none));
        assert!(should_scroll_activate(false, &mods(true, false, false)), "a Ctrl+wheel zoom brings it forward too");
        assert!(!should_scroll_activate(true, &none));
        assert!(!should_scroll_activate(false, &mods(false, false, true)));
        assert!(!should_scroll_activate(false, &Modifiers { platform: true, ..none }));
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
    fn the_integrated_bar_keeps_the_native_title_the_platform_finds_the_window_by() {
        let options = titlebar_options();
        assert_eq!(options.title.as_deref(), Some(WINDOW_TITLE));
        assert_eq!(WINDOW_TITLE, "Session Deck");
        assert!(options.appears_transparent, "the system caption is hidden for the drawn bar");
    }

    #[test]
    fn the_window_placement_is_saved_without_cutover_and_only_when_it_moved() {
        let placed = (100.0, 50.0, 1280.0, 820.0, false);
        let fresh = Settings::default();
        let patch = geometry_patch(&fresh, placed).expect("a deck with no saved place saves where it is");
        assert_eq!(
            patch,
            SettingsPatch {
                window_left: Some(Some(100.0)),
                window_top: Some(Some(50.0)),
                window_width: Some(1280.0),
                window_height: Some(820.0),
                window_maximized: Some(false),
                ..SettingsPatch::default()
            }
        );

        let mut saved = fresh.clone();
        crate::state::apply_settings_patch(&mut saved, &patch);
        assert_eq!(geometry_patch(&saved, placed), None, "the same place is not written again");
        assert_eq!(geometry_patch(&saved, (100.4, 49.6, 1280.3, 820.0, false)), None, "nor the same place read back through DPI rounding");
        assert!(geometry_patch(&saved, (101.0, 50.0, 1280.0, 820.0, false)).is_some(), "a pixel's move is");
        assert!(geometry_patch(&saved, (100.0, 50.0, 1281.5, 820.0, false)).is_some());
        assert!(geometry_patch(&saved, (100.0, 50.0, 1280.0, 820.0, true)).is_some(), "maximizing is");
    }

    type Sent = Arc<Mutex<Vec<AppCommand>>>;

    struct Bar {
        status: String,
        update: Option<String>,
        width: Pixels,
        sink: AppActionSink,
        probe: Rc<Cell<bool>>,
    }

    impl Render for Bar {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let p = DeckPalette::get(cx);
            let probe = self.probe.clone();
            // The bar's drag area is a hitbox under everything in it: a wheel that reaches this wrapper reached it too.
            div()
                .id("bar-probe")
                .w(self.width)
                .on_scroll(move |_, _, _| probe.set(true))
                .child(title_bar(self.status.clone(), self.update.as_deref(), false, &self.sink, &p))
        }
    }

    fn bar_window<'a>(app: &'a mut TestAppContext, status: &str, width: f32) -> (Sent, Rc<Cell<bool>>, &'a mut VisualTestContext) {
        bar_window_with(app, status, None, width)
    }

    fn bar_window_with<'a>(
        app: &'a mut TestAppContext,
        status: &str,
        update: Option<&str>,
        width: f32,
    ) -> (Sent, Rc<Cell<bool>>, &'a mut VisualTestContext) {
        app.update(gpui_kit::init);
        let sent: Sent = Arc::default();
        let into = sent.clone();
        let sink: AppActionSink = Arc::new(move |cmd| into.lock().unwrap().push(cmd));
        let probe = Rc::new(Cell::new(false));
        let (status, reached, update) = (status.to_string(), probe.clone(), update.map(str::to_string));
        let (_, cx) = app.add_window_view(move |_, _| Bar { status, update, width: px(width), sink, probe: reached });
        cx.run_until_parked();
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        (sent, probe, cx)
    }

    fn reaches_the_drag_area(cx: &mut VisualTestContext, probe: &Cell<bool>, at: Point<Pixels>) -> bool {
        probe.set(false);
        cx.simulate_event(ScrollEvent { position: at, delta: ScrollDelta::Lines(point(0., 1.)), ..Default::default() });
        probe.get()
    }

    #[test]
    fn the_title_bar_holds_the_name_status_and_three_actions_and_each_click_lands() {
        let mut app = TestAppContext::single();
        let (sent, probe, cx) = bar_window_with(&mut app, "86 live · 3 unread", Some("v0.6.0"), 900.);
        let status = cx.debug_bounds("sd-title-status").expect("the status is in the bar");
        let actions = cx.debug_bounds("sd-title-actions").expect("the actions are in the bar");
        assert!(status.size.height <= px(34.) && actions.size.height <= px(34.), "one 34px bar");
        assert!(actions.left() > status.right(), "the actions sit after the status");

        assert!(reaches_the_drag_area(cx, &probe, status.center()), "control: the status is in the drag area");
        for (id, expected) in [
            ("sd-update", AppCommand::ApplyUpdate),
            ("sd-always-on-top", AppCommand::ToggleAlwaysOnTop),
            ("sd-settings", AppCommand::OpenSettings),
        ] {
            let at = cx.debug_bounds(id).unwrap_or_else(|| panic!("{id} is drawn")).center();
            assert!(!reaches_the_drag_area(cx, &probe, at), "{id} is above the drag area, so Windows hit-tests it as client");
            sent.lock().unwrap().clear();
            let drift = point(at.x + px(1.), at.y);
            cx.simulate_mouse_down(at, MouseButton::Left, Modifiers::default());
            cx.simulate_mouse_move(drift, Some(MouseButton::Left), Modifiers::default());
            cx.simulate_mouse_up(drift, MouseButton::Left, Modifiers::default());
            assert_eq!(*sent.lock().unwrap(), vec![expected], "{id}: a press that drifts a pixel is still its click, not a window move");
        }
        let gap = point(cx.debug_bounds("sd-always-on-top").unwrap().left() - px(1.), actions.center().y);
        assert!(!reaches_the_drag_area(cx, &probe, gap), "nor does a press between two buttons move the window");
        let [update, settings, on_top] = ["sd-update", "sd-settings", "sd-always-on-top"].map(|id| cx.debug_bounds(id).unwrap().left());
        assert!(update < settings && settings < on_top, "update, settings, then on top");
    }

    #[test]
    fn the_update_button_shows_only_while_an_update_is_ready() {
        let mut app = TestAppContext::single();
        let (_, _, cx) = bar_window(&mut app, "86 live · 3 unread", 900.);
        assert!(cx.debug_bounds("sd-update").is_none(), "nothing to apply, no button");
        assert!(cx.debug_bounds("sd-settings").is_some() && cx.debug_bounds("sd-always-on-top").is_some());
    }

    #[test]
    fn a_long_status_truncates_before_the_actions_at_the_minimum_width() {
        let mut app = TestAppContext::single();
        let long = "Not connected to the Session Deck service, and here is a great deal more said about why";
        let (_, _, cx) = bar_window(&mut app, long, MIN_WIDTH);
        let status = cx.debug_bounds("sd-title-status").unwrap();
        let actions = cx.debug_bounds("sd-title-actions").unwrap();
        assert!(status.right() <= actions.left(), "status ends at {:?}, actions start at {:?}", status.right(), actions.left());
        assert!(actions.right() + px(34.) <= px(MIN_WIDTH), "the caption buttons keep their room: actions end at {:?}", actions.right());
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
