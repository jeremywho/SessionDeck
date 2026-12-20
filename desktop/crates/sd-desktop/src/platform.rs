
use std::io::Cursor;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

pub const APP_USER_MODEL_ID: &str = "com.jeremywho.sessiondeck";
pub const WINDOW_TITLE: &str = "Session Deck";
/// gpui-pre-windows registers every window under this class.
pub const GPUI_WINDOW_CLASS: &str = "Zed::Window";
/// Must match `Settings.InstanceMutexName` in the WPF app.
pub const LEGACY_MUTEX_BASE: &str = "SessionDeck_SingleInstance";
pub const DESKTOP_MUTEX_BASE: &str = "SessionDeckDesktop_SingleInstance";
pub const CUTOVER_ENV: &str = "SD_DESKTOP_CUTOVER";
pub const CUTOVER_FLAG: &str = "--cutover";
pub const UPDATED_FLAG: &str = "--updated";
pub const RUN_VALUE_NAME: &str = "SessionDeck";

const APP_ICON: &[u8] = include_bytes!("../../../../app.ico");
const TRAY_ICON_SIDE: u32 = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ListNavKey {
    PrevRow,
    NextRow,
    PrevUnread,
    NextUnread,
}

impl ListNavKey {
    pub const ALL: [ListNavKey; 4] = [Self::PrevRow, Self::NextRow, Self::PrevUnread, Self::NextUnread];

    pub fn virtual_key(self) -> u32 {
        match self {
            Self::PrevRow => 0x7C,
            Self::NextRow => 0x7D,
            Self::PrevUnread => 0x7E,
            Self::NextUnread => 0x7F,
        }
    }

    pub fn hotkey_id(self) -> i32 {
        match self {
            Self::PrevRow => 0x5D01,
            Self::NextRow => 0x5D02,
            Self::PrevUnread => 0x5D03,
            Self::NextUnread => 0x5D04,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::PrevRow => "F13",
            Self::NextRow => "F14",
            Self::PrevUnread => "F15",
            Self::NextUnread => "F16",
        }
    }

    pub fn from_hotkey_id(id: i32) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.hotkey_id() == id)
    }

    pub fn from_key_name(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.name().eq_ignore_ascii_case(key))
    }
}

/// The list keys another app registered first, by name, as `App.RegisterListHotKeys` logs them.
pub fn hotkeys_owned_elsewhere(owned: &[ListNavKey]) -> Vec<&'static str> {
    ListNavKey::ALL.into_iter().filter(|k| !owned.contains(k)).map(ListNavKey::name).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeShellCommand {
    ShowWindow,
    OpenSettings,
    CheckUpdates,
    ListKey(ListNavKey),
    Quit,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NativeShellStatus {
    pub tray_active: bool,
    /// The keys registered here; the rest belong to another app (the WPF deck, side by side).
    pub hotkeys_owned: Vec<ListNavKey>,
}

pub struct NativeShellGuard {
    #[cfg(windows)]
    thread_id: u32,
}

#[cfg(windows)]
impl Drop for NativeShellGuard {
    fn drop(&mut self) {
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};
        if self.thread_id != 0 {
            let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        }
    }
}

pub struct SingleInstanceGuard {
    #[cfg(windows)]
    handle: windows::Win32::Foundation::HANDLE,
    pub mutex_name: String,
}

#[cfg(windows)]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            let _ = unsafe { windows::Win32::Foundation::CloseHandle(self.handle) };
        }
    }
}

pub fn resolve_data_dir() -> PathBuf {
    if let Some(dir) = data_dir_override() {
        return dir;
    }
    let appdata = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    appdata.join("SessionDeck")
}

fn data_dir_override() -> Option<PathBuf> {
    std::env::var_os("SD_DATA_DIR").filter(|v| !v.is_empty()).map(PathBuf::from)
}

pub fn cutover_requested(args: &[String], env_value: Option<&str>) -> bool {
    args.iter().any(|a| a == CUTOVER_FLAG) || env_value.is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

fn cutover_from_process() -> bool {
    let args: Vec<String> = std::env::args().collect();
    cutover_requested(&args, std::env::var(CUTOVER_ENV).ok().as_deref())
}

/// Hashed as `Settings.InstanceMutexName` does, so after cutover both apps share one lock per data dir.
pub fn instance_mutex_name(data_dir_override: Option<&Path>, cutover: bool) -> String {
    let base = if cutover { LEGACY_MUTEX_BASE } else { DESKTOP_MUTEX_BASE };
    let Some(dir) = data_dir_override else { return base.to_string() };
    let full = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
    let upper = full.to_string_lossy().to_uppercase();
    let digest = Sha256::digest(upper.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02X}")).collect();
    format!("{base}_{}", &hex[..16])
}

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
pub fn configure_process_identity() {
    use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
    use windows::core::PCWSTR;
    let id = wide(APP_USER_MODEL_ID);
    let _ = unsafe { SetCurrentProcessExplicitAppUserModelID(PCWSTR(id.as_ptr())) };
}

#[cfg(not(windows))]
pub fn configure_process_identity() {}

pub const SINGLE_INSTANCE_STEP: std::time::Duration = std::time::Duration::from_millis(100);

/// `Program.AcquireSingleInstance`: a relaunch right behind an exiting instance waits for the lock, about 3 s, or
/// 8 s after an update, whose old instance is still on its way out.
pub fn single_instance_retries(updated: bool) -> u32 {
    if updated { 80 } else { 30 }
}

#[cfg(windows)]
pub fn acquire_single_instance(data_dir: &Path, window_title: &str) -> Option<SingleInstanceGuard> {
    use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError};
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::core::PCWSTR;

    let override_dir = data_dir_override().map(|_| data_dir.to_path_buf());
    let mutex_name = instance_mutex_name(override_dir.as_deref(), cutover_from_process());
    let name = wide(&mutex_name);
    let retries = single_instance_retries(std::env::args().any(|a| a == UPDATED_FLAG));
    for attempt in 0..=retries {
        unsafe {
            let handle = CreateMutexW(None, false, PCWSTR(name.as_ptr())).ok()?;
            if GetLastError() != ERROR_ALREADY_EXISTS {
                return Some(SingleInstanceGuard { handle, mutex_name });
            }
            let _ = CloseHandle(handle);
        }
        if attempt < retries {
            std::thread::sleep(SINGLE_INSTANCE_STEP);
        }
    }
    crate::panic_log::note(&format!("launch: another instance holds {mutex_name} after {retries} retries; exiting"));
    focus_existing_gpui_window(window_title);
    None
}

#[cfg(not(windows))]
pub fn acquire_single_instance(data_dir: &Path, _window_title: &str) -> Option<SingleInstanceGuard> {
    Some(SingleInstanceGuard { mutex_name: instance_mutex_name(Some(data_dir), false) })
}

/// The 32 px entry of `app.ico` as RGBA. Every entry of the icon is PNG-compressed.
pub fn decode_tray_icon_rgba() -> Option<(Vec<u8>, u32, u32)> {
    let png = ico_png_entry(APP_ICON, TRAY_ICON_SIDE)?;
    let mut decoder = png::Decoder::new(Cursor::new(png));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    let raw = &buf[..info.buffer_size()];
    let rgba = match info.color_type {
        png::ColorType::Rgba => raw.to_vec(),
        png::ColorType::Rgb => raw.as_chunks::<3>().0.iter().flat_map(|&[r, g, b]| [r, g, b, 0xFF]).collect(),
        png::ColorType::GrayscaleAlpha => raw.as_chunks::<2>().0.iter().flat_map(|&[v, a]| [v, v, v, a]).collect(),
        png::ColorType::Grayscale => raw.iter().flat_map(|&v| [v, v, v, 0xFF]).collect(),
        png::ColorType::Indexed => return None,
    };
    Some((rgba, info.width, info.height))
}

fn ico_png_entry(ico: &[u8], side: u32) -> Option<&[u8]> {
    let count = u16::from_le_bytes([*ico.get(4)?, *ico.get(5)?]) as usize;
    let mut best: Option<(u32, &[u8])> = None;
    for i in 0..count {
        let e = ico.get(6 + i * 16..22 + i * 16)?;
        let w = if e[0] == 0 { 256 } else { u32::from(e[0]) };
        let size = u32::from_le_bytes([e[8], e[9], e[10], e[11]]) as usize;
        let offset = u32::from_le_bytes([e[12], e[13], e[14], e[15]]) as usize;
        let data = ico.get(offset..offset.checked_add(size)?)?;
        if !data.starts_with(b"\x89PNG") {
            continue;
        }
        let better = match best {
            None => true,
            Some((bw, _)) => (w >= side && (bw < side || w < bw)) || (bw < side && w > bw),
        };
        if better {
            best = Some((w, data));
        }
    }
    best.map(|(_, d)| d)
}

#[cfg(windows)]
pub fn init_native_shell() -> (NativeShellStatus, async_channel::Receiver<NativeShellCommand>, NativeShellGuard) {
    use windows::Win32::System::Threading::GetCurrentThreadId;

    let (cmd_tx, cmd_rx) = async_channel::unbounded::<NativeShellCommand>();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<(NativeShellStatus, u32)>();
    let spawned = std::thread::Builder::new().name("sd-native-shell".into()).spawn(move || {
        let thread_id = unsafe { GetCurrentThreadId() };
        let tray = build_tray(&cmd_tx);
        if let Some(tray) = &tray {
            TRAY_HWND.store(tray.window_handle() as isize, std::sync::atomic::Ordering::Release);
        }
        let owned = register_list_hotkeys();
        let status = NativeShellStatus { tray_active: tray.is_some(), hotkeys_owned: owned.clone() };
        let _ = ready_tx.send((status, thread_id));
        run_message_loop(&cmd_tx);
        unregister_list_hotkeys(&owned);
        TRAY_HWND.store(0, std::sync::atomic::Ordering::Release);
        drop(tray);
    });
    let (status, thread_id) = match spawned {
        Ok(_) => ready_rx.recv().unwrap_or_default(),
        Err(_) => (NativeShellStatus::default(), 0),
    };
    (status, cmd_rx, NativeShellGuard { thread_id })
}

#[cfg(not(windows))]
pub fn init_native_shell() -> (NativeShellStatus, async_channel::Receiver<NativeShellCommand>, NativeShellGuard) {
    let (_tx, rx) = async_channel::unbounded();
    (NativeShellStatus::default(), rx, NativeShellGuard {})
}

#[cfg(windows)]
fn build_tray(cmd_tx: &async_channel::Sender<NativeShellCommand>) -> Option<tray_icon::TrayIcon> {
    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    let open = MenuItem::new("Open", true, None);
    let settings = MenuItem::new("Settings\u{2026}", true, None);
    let updates = MenuItem::new("Check for updates\u{2026}", true, None);
    let exit = MenuItem::new("Exit", true, None);
    let routes = [
        (open.id().clone(), NativeShellCommand::ShowWindow),
        (settings.id().clone(), NativeShellCommand::OpenSettings),
        (updates.id().clone(), NativeShellCommand::CheckUpdates),
        (exit.id().clone(), NativeShellCommand::Quit),
    ];
    let menu = Menu::new();
    let _ = menu.append(&open);
    let _ = menu.append(&settings);
    let _ = menu.append(&updates);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&exit);

    let menu_tx = cmd_tx.clone();
    MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |event: MenuEvent| {
        if let Some((_, cmd)) = routes.iter().find(|(id, _)| *id == event.id) {
            let _ = menu_tx.try_send(*cmd);
        }
    })));
    let click_tx = cmd_tx.clone();
    TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
        if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
            let _ = click_tx.try_send(NativeShellCommand::ShowWindow);
        }
    }));

    let (rgba, w, h) = decode_tray_icon_rgba()?;
    let icon = tray_icon::Icon::from_rgba(rgba, w, h).ok()?;
    TrayIconBuilder::new()
        .with_tooltip(WINDOW_TITLE)
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_icon(icon)
        .build()
        .ok()
}

/// The tray icon's own window, for a balloon from it. tray-icon numbers icons from 1 as it makes them, and this
/// process makes one.
#[cfg(windows)]
static TRAY_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
#[cfg(windows)]
const TRAY_ICON_UID: u32 = 1;

/// `NotifyIcon.ShowBalloonTip`: a notice from the tray icon, seen with the deck hidden. False when there is no tray
/// icon to say it from.
pub fn show_tray_balloon(title: &str, text: &str, warning: bool) -> bool {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::Shell::{NIF_INFO, NIIF_INFO, NIIF_WARNING, NIM_MODIFY, NOTIFYICONDATAW, Shell_NotifyIconW};
        let hwnd = TRAY_HWND.load(std::sync::atomic::Ordering::Acquire);
        if hwnd == 0 {
            return false;
        }
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: HWND(hwnd as *mut _),
            uID: TRAY_ICON_UID,
            uFlags: NIF_INFO,
            dwInfoFlags: if warning { NIIF_WARNING } else { NIIF_INFO },
            ..Default::default()
        };
        copy_wide(&mut nid.szInfo, text);
        copy_wide(&mut nid.szInfoTitle, title);
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) }.as_bool()
    }
    #[cfg(not(windows))]
    {
        let _ = (title, text, warning);
        false
    }
}

/// `text` into a fixed UTF-16 field, cut to fit with its terminating nul.
pub fn copy_wide(dst: &mut [u16], text: &str) {
    let Some(room) = dst.len().checked_sub(1) else { return };
    let mut n = 0;
    for (slot, unit) in dst.iter_mut().zip(text.encode_utf16().take(room)) {
        *slot = unit;
        n += 1;
    }
    if n > 0 && (0xD800..0xDC00).contains(&dst[n - 1]) {
        n -= 1;
    }
    dst[n..].fill(0);
}

/// A null window registers the keys to this thread, which then gets `WM_HOTKEY` in its queue.
/// A key another app owns fails to register and is left to it.
#[cfg(windows)]
fn register_list_hotkeys() -> Vec<ListNavKey> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{MOD_NOREPEAT, RegisterHotKey};
    ListNavKey::ALL
        .into_iter()
        .filter(|k| unsafe { RegisterHotKey(None, k.hotkey_id(), MOD_NOREPEAT, k.virtual_key()) }.is_ok())
        .collect()
}

#[cfg(windows)]
fn unregister_list_hotkeys(owned: &[ListNavKey]) {
    use windows::Win32::UI::Input::KeyboardAndMouse::UnregisterHotKey;
    for k in owned {
        let _ = unsafe { UnregisterHotKey(None, k.hotkey_id()) };
    }
}

#[cfg(windows)]
fn run_message_loop(cmd_tx: &async_channel::Sender<NativeShellCommand>) {
    use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, GetMessageW, MSG, TranslateMessage, WM_HOTKEY};
    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        if msg.message == WM_HOTKEY && msg.hwnd.0.is_null() {
            if let Some(key) = ListNavKey::from_hotkey_id(msg.wParam.0 as i32) {
                let _ = cmd_tx.try_send(NativeShellCommand::ListKey(key));
            }
            continue;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

#[cfg(windows)]
mod win {
    use windows::Win32::Foundation::{HWND, LPARAM, RECT};
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO};
    use windows::core::BOOL;

    use super::GPUI_WINDOW_CLASS;

    pub fn find_main_hwnd(title: &str) -> Option<HWND> {
        use windows::Win32::System::Threading::GetCurrentProcessId;
        use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetClassNameW, GetWindowTextW, GetWindowThreadProcessId};

        struct Search<'a> {
            pid: u32,
            title: &'a str,
            found: Option<HWND>,
        }

        unsafe extern "system" fn visit(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let search = unsafe { &mut *(lparam.0 as *mut Search<'_>) };
            let mut pid = 0u32;
            unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
            if pid != search.pid {
                return BOOL(1);
            }
            let mut class = [0u16; 64];
            let class_len = unsafe { GetClassNameW(hwnd, &mut class) };
            if class_len <= 0 || String::from_utf16_lossy(&class[..class_len as usize]) != GPUI_WINDOW_CLASS {
                return BOOL(1);
            }
            let mut text = [0u16; 256];
            let len = unsafe { GetWindowTextW(hwnd, &mut text) };
            if search.title.is_empty() || (len > 0 && String::from_utf16_lossy(&text[..len as usize]) == search.title) {
                search.found = Some(hwnd);
                return BOOL(0);
            }
            BOOL(1)
        }

        let mut search = Search { pid: unsafe { GetCurrentProcessId() }, title, found: None };
        let _ = unsafe { EnumWindows(Some(visit), LPARAM((&mut search as *mut Search<'_>) as isize)) };
        search.found
    }

    /// Restoring a minimized window and keeping a maximized one maximized: a bare `SW_RESTORE`
    /// would un-maximize a window that was hidden to the tray.
    pub fn activate(hwnd: HWND) {
        use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
        use windows::Win32::UI::WindowsAndMessaging::{
            ASFW_ANY, AllowSetForegroundWindow, BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId,
            IsIconic, SW_RESTORE, SW_SHOW, SetForegroundWindow, ShowWindow,
        };
        unsafe {
            let _ = ShowWindow(hwnd, if IsIconic(hwnd).as_bool() { SW_RESTORE } else { SW_SHOW });
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            let fg = GetForegroundWindow();
            let fg_tid = if fg.0.is_null() { 0 } else { GetWindowThreadProcessId(fg, None) };
            let cur_tid = GetCurrentThreadId();
            let attached = fg_tid != 0 && fg_tid != cur_tid && AttachThreadInput(fg_tid, cur_tid, true).as_bool();
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
            if attached {
                let _ = AttachThreadInput(fg_tid, cur_tid, false);
            }
        }
    }

    pub fn monitor_offset(monitor: HMONITOR) -> (i32, i32) {
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
            (info.rcWork.left - info.rcMonitor.left, info.rcWork.top - info.rcMonitor.top)
        } else {
            (0, 0)
        }
    }

    pub fn is_tool_window(hwnd: HWND) -> bool {
        use windows::Win32::UI::WindowsAndMessaging::{GWL_EXSTYLE, GetWindowLongPtrW, WS_EX_TOOLWINDOW};
        let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
        ex & WS_EX_TOOLWINDOW.0 as isize != 0
    }

    /// Never shown; made on the window's own thread, which pumps its messages.
    pub fn hidden_owner() -> Option<HWND> {
        use std::cell::Cell;
        use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, WINDOW_EX_STYLE, WS_POPUP};
        use windows::core::w;
        thread_local! {
            static OWNER: Cell<isize> = const { Cell::new(0) };
        }
        OWNER.with(|owner| {
            if owner.get() == 0 {
                let made = unsafe {
                    CreateWindowExW(WINDOW_EX_STYLE(0), w!("Static"), w!(""), WS_POPUP, 0, 0, 0, 0, None, None, None, None)
                };
                owner.set(made.map(|h| h.0 as isize).unwrap_or(0));
            }
            (owner.get() != 0).then(|| HWND(owner.get() as *mut _))
        })
    }

    pub fn rect_size(r: &RECT) -> (i32, i32) {
        (r.right - r.left, r.bottom - r.top)
    }
}

#[cfg(windows)]
fn focus_existing_gpui_window(window_title: &str) {
    use windows::Win32::UI::WindowsAndMessaging::FindWindowW;
    use windows::core::PCWSTR;
    let class = wide(GPUI_WINDOW_CLASS);
    let title = wide(window_title);
    if let Ok(hwnd) = unsafe { FindWindowW(PCWSTR(class.as_ptr()), PCWSTR(title.as_ptr())) } {
        win::activate(hwnd);
    }
}

/// `cx.hide()` is a no-op on gpui-pre-windows, so the deck hides itself to the tray here.
pub fn hide_main_window(title: &str) {
    #[cfg(windows)]
    if let Some(hwnd) = win::find_main_hwnd(title) {
        use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, ShowWindow};
        let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
    }
    #[cfg(not(windows))]
    let _ = title;
}

pub fn show_and_focus_main_window(title: &str) {
    #[cfg(windows)]
    if let Some(hwnd) = win::find_main_hwnd(title) {
        win::activate(hwnd);
    }
    #[cfg(not(windows))]
    let _ = title;
}

/// Shell surfaces that hold the foreground while they are open: the pointer crossing the deck must not close them.
pub(crate) fn is_protected_foreground_class(class: &str) -> bool {
    matches!(
        class,
        "#32768" | "MultitaskingViewFrame" | "TaskSwitcherWnd" | "Windows.UI.Core.CoreWindow" | "XamlExplorerHostIslandWindow"
    )
}

/// Brings the deck forward because the pointer is over it. Never shows a hidden or minimized deck, never takes the
/// foreground mid-drag, from a shell popup or from another window of this process, and never when another window
/// covers the pointer.
pub fn activate_main_window_on_hover(title: &str) -> bool {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::System::Threading::GetCurrentProcessId;
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON};
        use windows::Win32::UI::WindowsAndMessaging::{
            GA_ROOT, GetAncestor, GetClassNameW, GetCursorPos, GetForegroundWindow, GetWindowThreadProcessId, IsIconic,
            IsWindowVisible, WindowFromPoint,
        };
        let Some(hwnd) = win::find_main_hwnd(title) else { return false };
        unsafe {
            if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                return false;
            }
            let fg = GetForegroundWindow();
            if fg == hwnd {
                return false;
            }
            if [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON].into_iter().any(|vk| GetAsyncKeyState(i32::from(vk.0)) < 0) {
                return false;
            }
            if !fg.0.is_null() {
                // The attach dialog has no owner, so the deck stays enabled behind it and would cover it.
                let mut fg_pid = 0u32;
                GetWindowThreadProcessId(fg, Some(&mut fg_pid));
                if fg_pid == GetCurrentProcessId() {
                    return false;
                }
                let mut class = [0u16; 64];
                let len = GetClassNameW(fg, &mut class);
                if len > 0 && is_protected_foreground_class(&String::from_utf16_lossy(&class[..len as usize])) {
                    return false;
                }
            }
            let mut pt = POINT::default();
            if GetCursorPos(&mut pt).is_err() {
                return false;
            }
            let hit = WindowFromPoint(pt);
            if hit.0.is_null() || GetAncestor(hit, GA_ROOT) != hwnd {
                return false;
            }
        }
        win::activate(hwnd);
        true
    }
    #[cfg(not(windows))]
    {
        let _ = title;
        false
    }
}

pub fn is_main_window_visible(title: &str) -> bool {
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindowVisible};
        win::find_main_hwnd(title)
            .is_some_and(|hwnd| unsafe { IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() })
    }
    #[cfg(not(windows))]
    {
        let _ = title;
        true
    }
}

pub fn set_always_on_top(title: &str, topmost: bool) -> bool {
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::{
            HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos,
        };
        let Some(hwnd) = win::find_main_hwnd(title) else { return false };
        let after = if topmost { HWND_TOPMOST } else { HWND_NOTOPMOST };
        unsafe { SetWindowPos(hwnd, Some(after), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE) }.is_ok()
    }
    #[cfg(not(windows))]
    {
        let _ = (title, topmost);
        false
    }
}

/// As WPF's `ShowInTaskbar=false` does: an owned window gets no taskbar button and keeps its full
/// caption, which `WS_EX_TOOLWINDOW` would shrink. gpui-pre-windows sets `WS_EX_APPWINDOW`, which
/// forces a button even on an owned window, so it goes too. The taskbar reads both only as a window
/// is shown, so a visible window is hidden around the change.
pub fn set_show_in_taskbar(title: &str, show: bool) -> bool {
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::{
            GWL_EXSTYLE, GWLP_HWNDPARENT, GetWindowLongPtrW, IsWindowVisible, SW_HIDE, SW_SHOWNA, SetWindowLongPtrW,
            ShowWindow, WS_EX_APPWINDOW,
        };
        let Some(hwnd) = win::find_main_hwnd(title) else { return false };
        let owner = if show {
            0
        } else {
            match win::hidden_owner() {
                Some(owner) => owner.0 as isize,
                None => return false,
            }
        };
        unsafe {
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let app = WS_EX_APPWINDOW.0 as isize;
            let next_ex = if show { ex | app } else { ex & !app };
            if GetWindowLongPtrW(hwnd, GWLP_HWNDPARENT) == owner && next_ex == ex {
                return true;
            }
            let visible = IsWindowVisible(hwnd).as_bool();
            if visible {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, owner);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next_ex);
            if visible {
                let _ = ShowWindow(hwnd, SW_SHOWNA);
            }
        }
        true
    }
    #[cfg(not(windows))]
    {
        let _ = (title, show);
        false
    }
}

/// A minimized window is neither shown maximized nor zoomed; only its restore flag says it was maximized.
pub fn placement_maximized(shown_maximized: bool, minimized: bool, restores_maximized: bool) -> bool {
    if minimized { restores_maximized } else { shown_maximized }
}

/// In DIPs, the units WPF kept in `Settings.Window*`.
pub fn get_window_placement_rect(title: &str) -> Option<(f64, f64, f64, f64, bool)> {
    #[cfg(windows)]
    {
        use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
        use windows::Win32::UI::HiDpi::GetDpiForWindow;
        use windows::Win32::UI::WindowsAndMessaging::{
            GetWindowPlacement, GetWindowRect, IsIconic, IsZoomed, SW_SHOWMAXIMIZED, WINDOWPLACEMENT,
            WPF_RESTORETOMAXIMIZED,
        };
        let hwnd = win::find_main_hwnd(title)?;
        let mut wp = WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
        unsafe { GetWindowPlacement(hwnd, &mut wp) }.ok()?;
        let iconic = unsafe { IsIconic(hwnd) }.as_bool();
        let maximized = placement_maximized(
            wp.showCmd == SW_SHOWMAXIMIZED.0 as u32 || unsafe { IsZoomed(hwnd) }.as_bool(),
            iconic,
            (wp.flags & WPF_RESTORETOMAXIMIZED).0 != 0,
        );
        let rect = if !maximized && !iconic {
            let mut r = Default::default();
            unsafe { GetWindowRect(hwnd, &mut r) }.ok()?;
            r
        } else {
            // rcNormalPosition is in workspace coordinates (screen minus the taskbar's edge) unless
            // the window is a tool window.
            let mut r = wp.rcNormalPosition;
            if !win::is_tool_window(hwnd) {
                let (dx, dy) = win::monitor_offset(unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) });
                r.left += dx;
                r.right += dx;
                r.top += dy;
                r.bottom += dy;
            }
            r
        };
        let dpi = unsafe { GetDpiForWindow(hwnd) };
        let scale = if dpi == 0 { 1.0 } else { f64::from(dpi) / 96.0 };
        let (w, h) = win::rect_size(&rect);
        Some((
            f64::from(rect.left) / scale,
            f64::from(rect.top) / scale,
            f64::from(w) / scale,
            f64::from(h) / scale,
            maximized,
        ))
    }
    #[cfg(not(windows))]
    {
        let _ = title;
        None
    }
}

fn placement_rect(left: f64, top: f64, width: f64, height: f64, scale: f64, (dx, dy): (i32, i32)) -> (i32, i32, i32, i32) {
    let l = ((left * scale).round() as i32).saturating_sub(dx);
    let t = ((top * scale).round() as i32).saturating_sub(dy);
    (l, t, l.saturating_add((width * scale).round() as i32), t.saturating_add((height * scale).round() as i32))
}

pub fn apply_window_placement(title: &str, left: f64, top: f64, width: f64, height: f64, maximized: bool) -> bool {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::{POINT, RECT};
        use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromPoint};
        use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
        use windows::Win32::UI::WindowsAndMessaging::{
            IsWindowVisible, SW_HIDE, SW_SHOWMAXIMIZED, SW_SHOWNORMAL, SetWindowPlacement, WINDOWPLACEMENT,
        };
        if !(width > 0.0 && height > 0.0 && left.is_finite() && top.is_finite()) {
            return false;
        }
        let Some(hwnd) = win::find_main_hwnd(title) else { return false };
        let monitor = unsafe { MonitorFromPoint(POINT { x: left as i32, y: top as i32 }, MONITOR_DEFAULTTONEAREST) };
        let (mut dpi_x, mut dpi_y) = (96u32, 96u32);
        let _ = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
        let scale = f64::from(dpi_x.max(1)) / 96.0;
        let (dx, dy) = if win::is_tool_window(hwnd) { (0, 0) } else { win::monitor_offset(monitor) };
        let (l, t, r, b) = placement_rect(left, top, width, height, scale, (dx, dy));
        let rect = RECT { left: l, top: t, right: r, bottom: b };
        let visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
        let show = if !visible {
            SW_HIDE
        } else if maximized {
            SW_SHOWMAXIMIZED
        } else {
            SW_SHOWNORMAL
        };
        let wp = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            showCmd: show.0 as u32,
            rcNormalPosition: rect,
            ..Default::default()
        };
        unsafe { SetWindowPlacement(hwnd, &wp) }.is_ok()
    }
    #[cfg(not(windows))]
    {
        let _ = (title, left, top, width, height, maximized);
        false
    }
}

pub const RUN_AT_LOGIN_INSTALLED_ONLY: &str = "Run at login applies to the installed app";

/// Whether this process may write the Run value: the installed copy, or one started with `--cutover`.
pub fn run_on_login_applies(installed_instance: bool, cutover: bool) -> bool {
    installed_instance || cutover
}

/// `App.ApplyRunOnLogin`: the Run value always names the installed exe, whoever writes it, so a dev build never
/// points Windows at itself, and one without `--cutover` leaves the key to the deck in daily use.
pub fn run_on_login_target(
    installed_instance: bool,
    cutover: bool,
    installed_exe: Option<&Path>,
    exists: impl Fn(&Path) -> bool,
) -> Result<PathBuf, String> {
    if !run_on_login_applies(installed_instance, cutover) {
        return Err(RUN_AT_LOGIN_INSTALLED_ONLY.to_string());
    }
    let exe = installed_exe.ok_or_else(|| "No install folder: LOCALAPPDATA is not set".to_string())?;
    if !installed_instance && !exists(exe) {
        return Err(format!("{RUN_AT_LOGIN_INSTALLED_ONLY}, which is not at {}", exe.display()));
    }
    Ok(exe.to_path_buf())
}

/// The Run value is shared with the WPF deck; it belongs to whichever deck is the daily driver.
pub fn set_run_on_login(enabled: bool, exe_path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        use windows::Win32::System::Registry::{
            HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey, RegCreateKeyExW,
            RegDeleteValueW, RegSetValueExW,
        };
        use windows::core::PCWSTR;

        let subkey = wide(r"Software\Microsoft\Windows\CurrentVersion\Run");
        let value_name = wide(RUN_VALUE_NAME);
        let mut hkey = HKEY::default();
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey.as_ptr()),
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                None,
                &mut hkey,
                None,
            )
        };
        if status.is_err() {
            return Err(format!("Failed to open the Windows startup key: {status:?}"));
        }
        let result = if enabled {
            let quoted = wide(&format!("\"{}\"", exe_path.display()));
            let bytes: Vec<u8> = quoted.iter().flat_map(|u| u.to_le_bytes()).collect();
            let set = unsafe { RegSetValueExW(hkey, PCWSTR(value_name.as_ptr()), None, REG_SZ, Some(&bytes)) };
            if set.is_err() { Err(format!("Failed to save the startup entry: {set:?}")) } else { Ok(()) }
        } else {
            let _ = unsafe { RegDeleteValueW(hkey, PCWSTR(value_name.as_ptr())) };
            Ok(())
        };
        let _ = unsafe { RegCloseKey(hkey) };
        result
    }
    #[cfg(not(windows))]
    {
        let _ = (enabled, exe_path);
        Ok(())
    }
}

/// Only a process that may set the foreground itself can hand the right on, so call it while handling input.
pub fn allow_daemon_foreground(daemon_pid: u32) -> bool {
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;
        daemon_pid != 0 && unsafe { AllowSetForegroundWindow(daemon_pid) }.is_ok()
    }
    #[cfg(not(windows))]
    {
        let _ = daemon_pid;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_maximized_window_minimized_is_still_saved_as_maximized() {
        assert!(placement_maximized(true, false, false));
        assert!(!placement_maximized(false, false, true), "a restored window shown normally is not maximized");
        assert!(placement_maximized(false, true, true), "minimized from maximized");
        assert!(!placement_maximized(false, true, false), "minimized from a normal window");
    }

    #[test]
    fn hover_never_takes_the_foreground_from_a_shell_popup_but_does_from_an_app() {
        for shell in ["#32768", "MultitaskingViewFrame", "TaskSwitcherWnd", "Windows.UI.Core.CoreWindow", "XamlExplorerHostIslandWindow"] {
            assert!(is_protected_foreground_class(shell), "{shell} is a shell surface");
        }
        for app in ["MozillaWindowClass", "CASCADIA_HOSTING_WINDOW_CLASS", GPUI_WINDOW_CLASS, "Chrome_WidgetWin_1", ""] {
            assert!(!is_protected_foreground_class(app), "{app:?} is an app window");
        }
        assert!(!is_protected_foreground_class("#32769"), "the desktop is not a popup menu");
        assert!(!is_protected_foreground_class("windows.ui.core.corewindow"), "class names are matched exactly");
    }

    #[test]
    fn a_window_size_past_what_a_rect_holds_is_held_at_its_edge() {
        assert_eq!(placement_rect(100.0, 50.0, 800.0, 600.0, 1.5, (0, 0)), (150, 75, 1350, 975));
        assert_eq!(placement_rect(100.0, 50.0, 800.0, 600.0, 1.0, (-20, 10)), (120, 40, 920, 640));
        let (l, t, r, b) = placement_rect(100.0, 50.0, 1e39, f64::INFINITY, 1.0, (0, 0));
        assert_eq!((l, t, r, b), (100, 50, i32::MAX, i32::MAX));
        let (l, _, r, _) = placement_rect(-1e12, 0.0, 800.0, 600.0, 1.0, (5, 0));
        assert_eq!((l, r), (i32::MIN, i32::MIN + 800));
    }

    #[test]
    fn the_tray_icon_is_the_32_px_entry_of_app_ico() {
        let (rgba, w, h) = decode_tray_icon_rgba().expect("app.ico has a PNG entry");
        assert_eq!((w, h), (32, 32));
        assert_eq!(rgba.len(), 32 * 32 * 4);
        assert!(rgba.as_chunks::<4>().0.iter().any(|px| px[3] > 0));
    }

    #[test]
    fn the_icon_entry_nearest_at_or_above_the_asked_size_is_picked() {
        let png16 = ico_png_entry(APP_ICON, 16).unwrap();
        let png20 = ico_png_entry(APP_ICON, 20).unwrap();
        let png256 = ico_png_entry(APP_ICON, 1000).unwrap();
        assert!(png16.len() < png20.len());
        assert!(png256.len() > png20.len());
        assert!(ico_png_entry(b"\0\0\x01\0", 16).is_none());
    }

    #[test]
    fn list_keys_map_f13_to_f16_as_list_hot_keys_does() {
        assert_eq!(ListNavKey::PrevRow.virtual_key(), 0x7C);
        assert_eq!(ListNavKey::NextUnread.virtual_key(), 0x7F);
        assert_eq!(ListNavKey::from_hotkey_id(0x5D02), Some(ListNavKey::NextRow));
        assert_eq!(ListNavKey::from_hotkey_id(1), None);
        assert_eq!(ListNavKey::from_key_name("f15"), Some(ListNavKey::PrevUnread));
        assert_eq!(ListNavKey::from_key_name("f12"), None);
    }

    #[test]
    fn the_mutex_name_is_distinct_side_by_side_and_shared_after_cutover() {
        assert_eq!(instance_mutex_name(None, false), "SessionDeckDesktop_SingleInstance");
        assert_eq!(instance_mutex_name(None, true), "SessionDeck_SingleInstance");
        let dir = Path::new(r"C:\Temp\sd-iso");
        assert_eq!(instance_mutex_name(Some(dir), true), "SessionDeck_SingleInstance_5AC162D6740D8002");
        assert_eq!(instance_mutex_name(Some(dir), false), "SessionDeckDesktop_SingleInstance_5AC162D6740D8002");
    }

    #[test]
    fn list_keys_taken_by_another_app_are_named() {
        assert_eq!(hotkeys_owned_elsewhere(&ListNavKey::ALL), Vec::<&str>::new());
        assert_eq!(hotkeys_owned_elsewhere(&[ListNavKey::NextRow, ListNavKey::PrevRow]), vec!["F15", "F16"]);
        assert_eq!(hotkeys_owned_elsewhere(&[]), vec!["F13", "F14", "F15", "F16"]);
    }

    #[test]
    fn a_relaunch_waits_for_the_lock_as_the_wpf_deck_does() {
        assert_eq!(single_instance_retries(false), 30);
        assert_eq!(single_instance_retries(true), 80);
        assert_eq!(SINGLE_INSTANCE_STEP, std::time::Duration::from_millis(100));
    }

    #[test]
    fn run_at_login_names_the_installed_exe_and_only_the_installed_copy_or_cutover_writes_it() {
        let installed = Path::new(r"C:\Users\me\AppData\Local\Programs\SessionDeck\sessiondeck-desktop.exe");
        let there = |_: &Path| true;
        let missing = |_: &Path| false;
        assert_eq!(run_on_login_target(false, false, Some(installed), there), Err(RUN_AT_LOGIN_INSTALLED_ONLY.to_string()));
        assert_eq!(run_on_login_target(true, false, Some(installed), missing), Ok(installed.to_path_buf()));
        assert_eq!(run_on_login_target(false, true, Some(installed), there), Ok(installed.to_path_buf()), "a cutover dev build names the install");
        let absent = run_on_login_target(false, true, Some(installed), missing).unwrap_err();
        assert!(absent.starts_with(RUN_AT_LOGIN_INSTALLED_ONLY) && absent.contains("sessiondeck-desktop.exe"), "{absent}");
        assert!(run_on_login_target(true, true, None, there).is_err());
        assert!(run_on_login_applies(true, false) && run_on_login_applies(false, true) && !run_on_login_applies(false, false));
    }

    #[test]
    fn a_balloon_text_is_cut_to_its_field_with_a_nul_and_never_splits_a_character() {
        let mut field = [0xFFFFu16; 8];
        copy_wide(&mut field, "Up to date");
        assert_eq!(String::from_utf16(&field[..7]).unwrap(), "Up to d");
        assert_eq!(field[7], 0);

        let mut field = [0xFFFFu16; 8];
        copy_wide(&mut field, "ok");
        assert_eq!(field, [b'o' as u16, b'k' as u16, 0, 0, 0, 0, 0, 0]);

        let mut field = [0xFFFFu16; 4];
        copy_wide(&mut field, "ab\u{1F600}");
        assert_eq!(field, [b'a' as u16, b'b' as u16, 0, 0], "half an emoji is left out");
        copy_wide(&mut [], "nothing fits");
    }

    #[test]
    fn cutover_is_opt_in_by_flag_or_environment() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(!cutover_requested(&args(&["deck.exe"]), None));
        assert!(cutover_requested(&args(&["deck.exe", "--cutover"]), None));
        assert!(cutover_requested(&args(&["deck.exe"]), Some("1")));
        assert!(cutover_requested(&args(&["deck.exe"]), Some("TRUE")));
        assert!(!cutover_requested(&args(&["deck.exe"]), Some("0")));
    }
}
