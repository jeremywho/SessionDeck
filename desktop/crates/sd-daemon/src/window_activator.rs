//! Brings a session's terminal window and tab to the foreground (`WindowActivator.cs`, `TabSelector.cs`, `ConsoleTitle.cs`).
//!
//! Windows Terminal hosts sessions as tabs across one or more top-level windows under a single
//! process. We walk from the session's PID up to the first ancestor owning a visible titled window,
//! then use Windows UI Automation to find and select the matching `TabItem` (breaking duplicate
//! console-title ties with a brief `csm-<hex>` title marker) and focus `TermControl`.

use std::collections::HashMap;
use std::sync::Mutex;

use crate::types::SessionInfo;

/// One visible, titled top-level window: its handle as an integer, and its title.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopWindow {
    pub hwnd: isize,
    pub title: String,
}

pub type WindowsByPid = HashMap<u32, Vec<TopWindow>>;

/// `TabSelector.Normalize`: letters and digits only, lower-cased, so punctuation and spinner glyphs
/// in a title never decide a match.
pub fn normalize(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// Strings that might be the terminal's title, longest first. The session id is in here for
/// Codex, which titles its terminal with the thread UUID; a UUID cannot collide with a Claude title.
pub fn candidates(s: &SessionInfo) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in [s.name.as_str(), s.title.as_str(), s.display_name(), s.session_id.as_str()] {
        if raw.trim().is_empty() {
            continue;
        }
        let n = normalize(raw);
        if !n.is_empty() && !out.contains(&n) {
            out.push(n);
        }
    }
    out.sort_by_key(|c| std::cmp::Reverse(c.chars().count()));
    out
}

/// First ancestor process (from the session PID upward) that owns a visible titled window.
pub fn find_host_pid(session_pid: u32, by_pid: &WindowsByPid, parents: &HashMap<u32, u32>) -> u32 {
    let mut cur = session_pid;
    for _ in 0..32 {
        if by_pid.contains_key(&cur) {
            return cur;
        }
        match parents.get(&cur) {
            Some(&par) if par != 0 && par != cur => cur = par,
            _ => break,
        }
    }
    0
}

/// An exact (normalized) title match first, for any candidate, then a containing one.
pub fn match_by_title(windows: &[TopWindow], candidates: &[String]) -> Option<isize> {
    let titles: Vec<(isize, String)> = windows.iter().map(|w| (w.hwnd, normalize(&w.title))).collect();
    for c in candidates {
        if let Some((h, _)) = titles.iter().find(|(_, t)| t == c) {
            return Some(*h);
        }
    }
    for c in candidates {
        if let Some((h, _)) = titles.iter().find(|(_, t)| t.contains(c.as_str())) {
            return Some(*h);
        }
    }
    None
}

/// Which window a session resolves to, with the live console title (if it could be read) tried
/// before the metadata candidates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pick {
    NoHost,
    OwnWindow(isize),
    ConsoleTitle(isize),
    ByTitle(isize),
    Single(isize),
    NoMatch,
}

pub fn pick(s: &SessionInfo, by_pid: &WindowsByPid, parents: &HashMap<u32, u32>, own_pid: u32, console_title: Option<&str>) -> Pick {
    let host = find_host_pid(s.pid, by_pid, parents);
    let Some(windows) = by_pid.get(&host).filter(|w| host != 0 && !w.is_empty()) else { return Pick::NoHost };
    if host == own_pid {
        return Pick::OwnWindow(windows[0].hwnd);
    }
    if let Some(live) = console_title.map(normalize).filter(|t| !t.is_empty()) {
        let exact: Vec<&TopWindow> = windows.iter().filter(|w| normalize(&w.title) == live).collect();
        if exact.len() == 1 {
            return Pick::ConsoleTitle(exact[0].hwnd);
        }
    }
    if let Some(h) = match_by_title(windows, &candidates(s)) {
        return Pick::ByTitle(h);
    }
    if windows.len() == 1 { Pick::Single(windows[0].hwnd) } else { Pick::NoMatch }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabLabel {
    pub hwnd: isize,
    pub name: String,
    pub norm: String,
}

impl TabLabel {
    pub fn new(hwnd: isize, name: impl Into<String>) -> Self {
        let name = name.into();
        let norm = normalize(&name);
        Self { hwnd, name, norm }
    }
}

pub fn exact_tab_indices(tabs: &[TabLabel], normalized: &str) -> Vec<usize> {
    if normalized.is_empty() {
        return Vec::new();
    }
    tabs.iter().enumerate().filter_map(|(i, t)| (t.norm == normalized).then_some(i)).collect()
}

pub fn pick_tab_index(tabs: &[TabLabel], candidates: &[String]) -> Option<usize> {
    for c in candidates {
        if let Some(i) = tabs.iter().position(|t| t.norm == *c) {
            return Some(i);
        }
    }
    for c in candidates {
        if let Some(i) = tabs.iter().position(|t| !t.norm.is_empty() && (t.norm.contains(c.as_str()) || c.contains(t.norm.as_str()))) {
            return Some(i);
        }
    }
    None
}

/// Diagnostic (`--windows`): what a session resolves to, without foregrounding anything.
pub fn debug_pick(s: &SessionInfo, by_pid: &WindowsByPid) -> String {
    let parents = parent_map();
    let own = std::process::id();
    let host = find_host_pid(s.pid, by_pid, &parents);
    let Some(windows) = by_pid.get(&host).filter(|w| host != 0 && !w.is_empty()) else {
        return "(no host window)".to_string();
    };
    if host == own {
        return format!("this app's own window (hwnd {})", windows[0].hwnd);
    }
    let hwnds: Vec<isize> = windows.iter().map(|w| w.hwnd).collect();
    let console = console_title_read(s.pid);
    #[cfg(windows)]
    if let Some(tabs) = uia::enumerate_tabs(&hwnds) {
        let labels: Vec<TabLabel> = tabs.iter().map(|t| t.label.clone()).collect();
        if let Some(live) = console.as_deref().filter(|t| !t.trim().is_empty()) {
            let exact = exact_tab_indices(&labels, &normalize(live));
            if exact.len() == 1 {
                return format!("console title '{live}' -> its tab (hwnd {})", labels[exact[0]].hwnd);
            }
            if exact.len() > 1 {
                return format!("console title '{live}' matches {} tabs -> marker tiebreak", exact.len());
            }
        }
        let cands = candidates(s);
        if let Some(idx) = pick_tab_index(&labels, &cands) {
            let hit = &labels[idx];
            let win_title = windows.iter().find(|w| w.hwnd == hit.hwnd).map(|w| w.title.as_str()).unwrap_or("");
            return format!("tab '{}' in window '{win_title}' (hwnd {})", hit.name, hit.hwnd);
        }
    }
    let _ = &hwnds;
    match pick(s, by_pid, &parents, own, console.as_deref()) {
        Pick::NoHost => "(no host window)".to_string(),
        Pick::OwnWindow(h) => format!("this app's own window (hwnd {h})"),
        Pick::ConsoleTitle(h) => format!("console title '{}' -> its window (hwnd {h})", console.unwrap_or_default()),
        Pick::ByTitle(h) => format!("window-title match (hwnd {h})"),
        Pick::Single(h) => format!("single window (hwnd {h})"),
        Pick::NoMatch => "(no match)".to_string(),
    }
}

pub fn activate(s: &SessionInfo) -> bool {
    let by_pid = top_windows_by_pid();
    let parents = parent_map();
    let own = std::process::id();
    let host = find_host_pid(s.pid, &by_pid, &parents);
    let Some(windows) = by_pid.get(&host).filter(|w| host != 0 && !w.is_empty()) else {
        return false;
    };
    if host == own {
        force_foreground(windows[0].hwnd);
        return true;
    }
    let hwnds: Vec<isize> = windows.iter().map(|w| w.hwnd).collect();
    #[cfg(windows)]
    {
        if activate_by_console_title(s, &hwnds) {
            return true;
        }
        let cands = candidates(s);
        if !cands.is_empty() && uia::activate_candidate_tab(&hwnds, &cands) {
            return true;
        }
    }
    let _ = &hwnds;
    let console = console_title_read(s.pid);
    match pick(s, &by_pid, &parents, own, console.as_deref()) {
        Pick::OwnWindow(h) => {
            force_foreground(h);
            true
        }
        Pick::ConsoleTitle(h) | Pick::ByTitle(h) | Pick::Single(h) => {
            force_foreground(h);
            #[cfg(windows)]
            uia::focus_terminal(h);
            true
        }
        Pick::NoHost | Pick::NoMatch => false,
    }
}

#[cfg(windows)]
fn activate_by_console_title(s: &SessionInfo, hwnds: &[isize]) -> bool {
    let Some(title) = console_title_read(s.pid).filter(|t| !t.trim().is_empty()) else {
        return false;
    };
    let norm = normalize(&title);
    let Some(tabs) = uia::enumerate_tabs(hwnds) else {
        return false;
    };
    let labels: Vec<TabLabel> = tabs.iter().map(|t| t.label.clone()).collect();
    let hits = exact_tab_indices(&labels, &norm);
    if hits.len() == 1 {
        let hit = &tabs[hits[0]];
        uia::select_and_focus(hit);
        return true;
    }
    if hits.is_empty() {
        return false;
    }
    let marker = format!("csm-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    if !console_title_write(s.pid, &marker) {
        return false;
    }
    struct RestoreTitle {
        pid: u32,
        title: String,
    }
    impl Drop for RestoreTitle {
        fn drop(&mut self) {
            let _ = console_title_write(self.pid, &self.title);
        }
    }
    let _restore = RestoreTitle { pid: s.pid, title };
    let marker_norm = normalize(&marker);
    for _ in 0..20 {
        if let Some(tabs) = uia::enumerate_tabs(hwnds) {
            let labels: Vec<TabLabel> = tabs.iter().map(|t| t.label.clone()).collect();
            let marked = exact_tab_indices(&labels, &marker_norm);
            if marked.len() == 1 {
                uia::select_and_focus(&tabs[marked[0]]);
                return true;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    false
}

/// Child PID to parent PID for every process.
pub fn parent_map() -> HashMap<u32, u32> {
    #[cfg(windows)]
    {
        sd_host::tcp_peer::build_process_table().into_iter().map(|(pid, (parent, _))| (pid, parent)).collect()
    }
    #[cfg(not(windows))]
    {
        HashMap::new()
    }
}

/// Console attachment is per process: two overlapping attaches would steal each other's console.
static CONSOLE_GATE: Mutex<()> = Mutex::new(());

#[cfg(windows)]
pub fn top_windows_by_pid() -> WindowsByPid {
    use windows::Win32::Foundation::{HWND, LPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible};
    use windows::core::BOOL;

    unsafe extern "system" fn visit(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let map = unsafe { &mut *(lparam.0 as *mut WindowsByPid) };
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return BOOL(1);
        }
        let len = unsafe { GetWindowTextLengthW(hwnd) };
        if len <= 0 {
            return BOOL(1);
        }
        let mut text = vec![0u16; len as usize + 1];
        let n = unsafe { GetWindowTextW(hwnd, &mut text) }.max(0) as usize;
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        map.entry(pid).or_default().push(TopWindow { hwnd: hwnd.0 as isize, title: String::from_utf16_lossy(&text[..n]) });
        BOOL(1)
    }

    let mut map = WindowsByPid::new();
    let _ = unsafe { EnumWindows(Some(visit), LPARAM((&mut map as *mut WindowsByPid) as isize)) };
    map
}

#[cfg(not(windows))]
pub fn top_windows_by_pid() -> WindowsByPid {
    WindowsByPid::new()
}

/// The title the session's console has now, or none. Refused when this process has a console of
/// its own: detaching from it is one-way, and its output would then go nowhere.
#[cfg(windows)]
pub fn console_title_read(pid: u32) -> Option<String> {
    use windows::Win32::System::Console::{FreeConsole, GetConsoleTitleW};
    let _gate = CONSOLE_GATE.lock().unwrap_or_else(|e| e.into_inner());
    if !attach(pid) {
        return None;
    }
    let mut buf = vec![0u16; 1024];
    let n = unsafe { GetConsoleTitleW(&mut buf) } as usize;
    let _ = unsafe { FreeConsole() };
    (n > 0).then(|| String::from_utf16_lossy(&buf[..n.min(buf.len())]))
}

#[cfg(not(windows))]
pub fn console_title_read(_pid: u32) -> Option<String> {
    let _gate = CONSOLE_GATE.lock();
    None
}

#[cfg(windows)]
pub fn console_title_write(pid: u32, title: &str) -> bool {
    use windows::Win32::System::Console::{FreeConsole, SetConsoleTitleW};
    use windows::core::PCWSTR;
    let _gate = CONSOLE_GATE.lock().unwrap_or_else(|e| e.into_inner());
    if !attach(pid) {
        return false;
    }
    let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    let ok = unsafe { SetConsoleTitleW(PCWSTR(wide.as_ptr())) }.is_ok();
    let _ = unsafe { FreeConsole() };
    ok
}

#[cfg(not(windows))]
pub fn console_title_write(_pid: u32, _title: &str) -> bool {
    let _gate = CONSOLE_GATE.lock();
    false
}

#[cfg(windows)]
mod uia {
    use windows::Win32::Foundation::{HWND, RPC_E_CHANGED_MODE};
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
    };
    use windows::Win32::System::Variant::VARIANT;
    use windows::Win32::UI::Accessibility::{
        CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationInvokePattern,
        IUIAutomationSelectionItemPattern, TreeScope_Descendants, UIA_ClassNamePropertyId,
        UIA_ControlTypePropertyId, UIA_InvokePatternId, UIA_IsKeyboardFocusablePropertyId,
        UIA_SelectionItemPatternId, UIA_TabItemControlTypeId,
    };

    use super::{TabLabel, force_foreground, pick_tab_index};

    struct ComScope {
        uninit: bool,
    }

    impl ComScope {
        fn enter() -> Option<Self> {
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            if hr.is_ok() {
                Some(Self { uninit: true })
            } else if hr == RPC_E_CHANGED_MODE {
                Some(Self { uninit: false })
            } else {
                None
            }
        }
    }

    impl Drop for ComScope {
        fn drop(&mut self) {
            if self.uninit {
                unsafe { CoUninitialize() };
            }
        }
    }

    pub struct UiaTab {
        pub label: TabLabel,
        element: IUIAutomationElement,
        _com: ComScope,
    }

    fn create_automation() -> Option<IUIAutomation> {
        unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }.ok()
    }

    pub fn enumerate_tabs(hwnds: &[isize]) -> Option<Vec<UiaTab>> {
        let com = ComScope::enter()?;
        let automation = create_automation()?;
        let cond = unsafe {
            automation.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_TabItemControlTypeId.0))
        }
        .ok()?;
        let mut out = Vec::new();
        for &hwnd in hwnds {
            if hwnd == 0 {
                continue;
            }
            let Ok(root) = (unsafe { automation.ElementFromHandle(HWND(hwnd as *mut core::ffi::c_void)) }) else {
                continue;
            };
            let Ok(tabs) = (unsafe { root.FindAll(TreeScope_Descendants, &cond) }) else {
                continue;
            };
            let len = unsafe { tabs.Length() }.unwrap_or(0);
            for i in 0..len {
                let Ok(el) = (unsafe { tabs.GetElement(i) }) else {
                    continue;
                };
                let name = unsafe { el.CurrentName() }.map(|b| b.to_string()).unwrap_or_default();
                let label = TabLabel::new(hwnd, name);
                if !label.norm.is_empty() {
                    if let Some(tab_com) = ComScope::enter() {
                        out.push(UiaTab { label, element: el, _com: tab_com });
                    }
                }
            }
        }
        drop(com);
        Some(out)
    }

    pub fn activate_candidate_tab(hwnds: &[isize], candidates: &[String]) -> bool {
        let Some(tabs) = enumerate_tabs(hwnds) else {
            return false;
        };
        let labels: Vec<TabLabel> = tabs.iter().map(|t| t.label.clone()).collect();
        let Some(idx) = pick_tab_index(&labels, candidates) else {
            return false;
        };
        select_and_focus(&tabs[idx]);
        true
    }

    pub fn select_and_focus(tab: &UiaTab) {
        if let Ok(sip) = unsafe { tab.element.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId) } {
            let _ = unsafe { sip.Select() };
        } else if let Ok(ip) = unsafe { tab.element.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) } {
            let _ = unsafe { ip.Invoke() };
        }
        force_foreground(tab.label.hwnd);
        focus_terminal(tab.label.hwnd);
    }

    pub fn focus_terminal(hwnd: isize) {
        if hwnd == 0 {
            return;
        }
        let Some(_com) = ComScope::enter() else {
            return;
        };
        let Some(automation) = create_automation() else {
            return;
        };
        let Ok(root) = (unsafe { automation.ElementFromHandle(HWND(hwnd as *mut core::ffi::c_void)) }) else {
            return;
        };
        let Ok(class_cond) = (unsafe {
            automation.CreatePropertyCondition(UIA_ClassNamePropertyId, &VARIANT::from("TermControl"))
        }) else {
            return;
        };
        let Ok(focus_cond) = (unsafe {
            automation.CreatePropertyCondition(UIA_IsKeyboardFocusablePropertyId, &VARIANT::from(true))
        }) else {
            return;
        };
        let Ok(and_cond) = (unsafe { automation.CreateAndCondition(&class_cond, &focus_cond) }) else {
            return;
        };
        if let Ok(pane) = unsafe { root.FindFirst(TreeScope_Descendants, &and_cond) } {
            let _ = unsafe { pane.SetFocus() };
        }
    }
}

#[cfg(windows)]
fn attach(pid: u32) -> bool {
    use windows::Win32::System::Console::{AttachConsole, GetConsoleWindow};
    if !unsafe { GetConsoleWindow() }.0.is_null() {
        return false;
    }
    unsafe { AttachConsole(pid) }.is_ok()
}

/// `SetForegroundWindow` with the `AttachThreadInput` dance that gets past focus-stealing limits.
#[cfg(windows)]
fn force_foreground(hwnd: isize) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId, IsIconic, SW_RESTORE, SetForegroundWindow, ShowWindow,
    };
    if hwnd == 0 {
        return;
    }
    let hwnd = HWND(hwnd as *mut core::ffi::c_void);
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let fg = GetForegroundWindow();
        let fg_thread = if fg.0.is_null() { 0 } else { GetWindowThreadProcessId(fg, None) };
        let our_thread = GetCurrentThreadId();
        let attached = fg_thread != 0 && fg_thread != our_thread && AttachThreadInput(our_thread, fg_thread, true).as_bool();
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
        if attached {
            let _ = AttachThreadInput(our_thread, fg_thread, false);
        }
    }
}

#[cfg(not(windows))]
fn force_foreground(_hwnd: isize) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(pid: u32, name: &str, title: &str, id: &str) -> SessionInfo {
        SessionInfo { pid, name: name.into(), title: title.into(), session_id: id.into(), ..SessionInfo::default() }
    }

    fn w(hwnd: isize, title: &str) -> TopWindow {
        TopWindow { hwnd, title: title.into() }
    }

    #[test]
    fn normalize_keeps_letters_and_digits_lowercased() {
        assert_eq!("fixthebug2", normalize("✳ Fix the bug #2"));
        assert_eq!("", normalize("  -- ⠋ "));
        assert_eq!("ümlaut", normalize("Ümlaut!"));
    }

    #[test]
    fn candidates_are_distinct_non_empty_and_longest_first() {
        let s = session(1, "Fix bug", "fix-bug", "019a2b3c-0000-0000-0000-000000000000");
        let c = candidates(&s);
        assert_eq!(vec!["019a2b3c000000000000000000000000".to_string(), "fixbug".to_string()], c);
        assert!(candidates(&session(1, "", "  ", "")).iter().all(|c| !c.is_empty()));
    }

    #[test]
    fn the_host_is_the_first_ancestor_with_a_window() {
        let by_pid: WindowsByPid = HashMap::from([(10, vec![w(1, "Terminal")])]);
        let parents = HashMap::from([(30, 20), (20, 10), (10, 1)]);
        assert_eq!(10, find_host_pid(30, &by_pid, &parents));
        assert_eq!(10, find_host_pid(10, &by_pid, &parents));
        assert_eq!(0, find_host_pid(99, &by_pid, &parents));
        let looped = HashMap::from([(5, 6), (6, 5)]);
        assert_eq!(0, find_host_pid(5, &by_pid, &looped));
        let self_parent = HashMap::from([(7, 7)]);
        assert_eq!(0, find_host_pid(7, &by_pid, &self_parent));
    }

    #[test]
    fn a_title_matches_exactly_before_it_matches_by_containment() {
        let windows = [w(1, "fixbug and more"), w(2, "Fix bug")];
        assert_eq!(Some(2), match_by_title(&windows, &["fixbug".to_string()]));
        assert_eq!(Some(1), match_by_title(&windows, &["andmore".to_string()]));
        assert_eq!(None, match_by_title(&windows, &["absent".to_string()]));
        assert_eq!(None, match_by_title(&windows, &[]));
    }

    #[test]
    fn pick_prefers_the_live_console_title_then_metadata_then_the_only_window() {
        let parents = HashMap::from([(30, 10)]);
        let s = session(30, "Fix bug", "", "");
        let two: WindowsByPid = HashMap::from([(10, vec![w(1, "Other"), w(2, "Fix bug"), w(3, "Jeremy")])]);
        assert_eq!(Pick::ConsoleTitle(3), pick(&s, &two, &parents, 999, Some("Jeremy")));
        assert_eq!(Pick::ByTitle(2), pick(&s, &two, &parents, 999, None));
        assert_eq!(Pick::ByTitle(2), pick(&s, &two, &parents, 999, Some("not a window")));

        let anon = session(30, "", "", "");
        let one: WindowsByPid = HashMap::from([(10, vec![w(4, "Whatever")])]);
        assert_eq!(Pick::Single(4), pick(&anon, &one, &parents, 999, None));
        assert_eq!(Pick::NoMatch, pick(&anon, &two, &parents, 999, None));
        assert_eq!(Pick::NoHost, pick(&anon, &WindowsByPid::new(), &parents, 999, None));
    }

    #[test]
    fn this_apps_own_window_is_picked_without_reading_any_title() {
        let parents = HashMap::from([(30, 10)]);
        let by_pid: WindowsByPid = HashMap::from([(10, vec![w(5, "Session Deck"), w(6, "Fix bug")])]);
        assert_eq!(Pick::OwnWindow(5), pick(&session(30, "Fix bug", "", ""), &by_pid, &parents, 10, Some("Fix bug")));
    }

    #[test]
    fn two_windows_with_the_console_title_fall_back_to_metadata() {
        let parents = HashMap::from([(30, 10)]);
        let by_pid: WindowsByPid = HashMap::from([(10, vec![w(1, "Jeremy"), w(2, "Jeremy"), w(3, "Fix bug")])]);
        assert_eq!(Pick::ByTitle(3), pick(&session(30, "Fix bug", "", ""), &by_pid, &parents, 999, Some("Jeremy")));
    }

    #[test]
    fn tab_matching_prefers_exact_before_containment_and_reports_duplicate_ties() {
        let tabs = vec![
            TabLabel::new(10, "Jeremy"),
            TabLabel::new(11, "Jeremy"),
            TabLabel::new(11, "✳ Fix bug — extra"),
            TabLabel::new(12, "Fix bug"),
        ];
        assert_eq!(exact_tab_indices(&tabs, "jeremy"), vec![0, 1]);
        assert_eq!(exact_tab_indices(&tabs, "fixbug"), vec![3]);
        assert_eq!(pick_tab_index(&tabs, &["fixbug".into()]), Some(3));
        assert_eq!(pick_tab_index(&tabs, &["extra".into()]), Some(2));
        assert_eq!(pick_tab_index(&tabs, &["missing".into()]), None);
    }
}
