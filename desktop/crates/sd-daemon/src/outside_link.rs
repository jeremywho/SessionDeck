//! What clicking a link in a pane does (`OutsideLink.cs`). The link was written by an agent, so it
//! is not trusted: a web address goes to the browser, and a file on this machine is opened only
//! when it is a kind that is looked at (a picture, a video, a page, a document). Anything else is
//! shown in its folder, never run.

use sd_protocol::OpenLinkResult;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    None,
    Web,
    Open,
    Show,
    Folder,
}

impl Kind {
    pub fn action(self) -> &'static str {
        match self {
            Kind::None => "none",
            Kind::Web => "web",
            Kind::Open => "open",
            Kind::Show => "show",
            Kind::Folder => "folder",
        }
    }
}

/// Kinds of file whose default program shows them. Source that Windows can hand to something that
/// runs it (`.js`, `.vbs`, `.py`, `.ps1`, `.sh`, `.bat`, `.cmd`) is deliberately not here.
const VIEWED: &[&str] = &[
    ".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".svg", ".mp4", ".webm", ".mov", ".mkv", ".mp3", ".wav", ".pdf", ".txt", ".md", ".log",
    ".csv", ".json", ".xml", ".yaml", ".yml", ".html", ".htm", ".cs", ".ts", ".tsx", ".jsx", ".css", ".scss", ".c", ".h", ".cpp", ".hpp", ".rs",
    ".go", ".java", ".kt", ".swift", ".sql", ".toml", ".xaml", ".razor", ".cshtml",
];

pub fn decide(link: Option<&str>, file_exists: &dyn Fn(&str) -> bool, folder_exists: &dyn Fn(&str) -> bool) -> (Kind, String) {
    let uri = link.unwrap_or("").trim();
    if uri.is_empty() {
        return (Kind::None, String::new());
    }
    if starts_with_ignore_case(uri, "http://") || starts_with_ignore_case(uri, "https://") {
        return (Kind::Web, uri.to_string());
    }
    let Some(path) = local_path(uri, file_exists) else { return (Kind::None, String::new()) };
    if folder_exists(&path) {
        return (Kind::Folder, path);
    }
    if file_exists(&path) {
        let ext = extension_of(&path);
        let viewed = VIEWED.iter().any(|v| v.eq_ignore_ascii_case(ext));
        return (if viewed { Kind::Open } else { Kind::Show }, path);
    }
    match directory_of(&path) {
        Some(parent) if folder_exists(&parent) => (Kind::Folder, parent),
        _ => (Kind::None, String::new()),
    }
}

fn starts_with_ignore_case(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

/// The file a link names on this machine's own drives, or none. A share on another machine is not
/// followed: asking Windows about one hands that machine this account's credentials, so the decision
/// is made from the text alone before anything on disk is asked.
fn local_path(uri: &str, file_exists: &dyn Fn(&str) -> bool) -> Option<String> {
    let mut path = if starts_with_ignore_case(uri, "file:") {
        file_uri_path(&uri[5..])?
    } else {
        uri.replace('/', "\\")
    };
    if !on_a_drive(&path) {
        return None;
    }
    if let Some(mark) = path.find('#')
        && mark > 0
        && !file_exists(&path)
    {
        path.truncate(mark);
    }
    let full = std::path::absolute(&path).ok()?;
    let full = full.to_str()?.to_string();
    (on_a_drive(&full) && !names_a_device(&full)).then_some(full)
}

/// `Uri.LocalPath` for a `file:` URI with no host: `///C:/a%20b` becomes `C:\a b`. Any host, even
/// `localhost`, is refused, and the fragment and query are not part of the path.
fn file_uri_path(rest: &str) -> Option<String> {
    let rest = rest.strip_prefix("///")?;
    let end = rest.find(['#', '?']).unwrap_or(rest.len());
    Some(percent_decode(&rest[..end])?.replace('/', "\\"))
}

fn percent_decode(s: &str) -> Option<String> {
    fn hex(b: u8) -> Option<u8> {
        (b as char).to_digit(16).map(|v| v as u8)
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push(hi * 16 + lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

/// A full path on a lettered drive, naming no stream of a file (`C:\a.exe:b.png` reads as a picture
/// and is not one).
fn on_a_drive(path: &str) -> bool {
    let b = path.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' && !path[2..].contains(':')
}

/// A reserved device name as any component (`C:\work\nul`). Older Windows resolves those to
/// `\\.\nul`, newer Windows does not, so the refusal cannot be left to path resolution.
fn names_a_device(path: &str) -> bool {
    const DEVICES: &[&str] = &["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"];
    path[3..].split('\\').any(|component| {
        let stem = component.split('.').next().unwrap_or("").trim_end_matches([' ', '.']);
        if DEVICES.iter().any(|d| d.eq_ignore_ascii_case(stem)) {
            return true;
        }
        let upper = stem.to_ascii_uppercase();
        (upper.starts_with("COM") || upper.starts_with("LPT"))
            && upper.chars().count() == 4
            && upper.chars().nth(3).is_some_and(|c| c.is_ascii_digit() || matches!(c, '¹' | '²' | '³'))
    })
}

/// `Path.GetExtension`: the last `.` of the file name, or empty.
fn extension_of(path: &str) -> &str {
    let name = &path[path.rfind('\\').map_or(0, |i| i + 1)..];
    name.rfind('.').map_or("", |i| &name[i..])
}

/// `Path.GetDirectoryName` for a full drive path: none for a drive's root.
fn directory_of(path: &str) -> Option<String> {
    let i = path.rfind('\\')?;
    if path.len() <= 3 {
        return None;
    }
    Some(if i <= 2 { path[..3].to_string() } else { path[..i].to_string() })
}

/// Decides, then makes exactly the launch the deck makes for that kind.
pub fn open_link(uri: &str) -> OpenLinkResult {
    let (kind, target) = decide(Some(uri), &|p| std::path::Path::new(p).is_file(), &|p| std::path::Path::new(p).is_dir());
    let opened = match kind {
        Kind::None => false,
        Kind::Web | Kind::Open => shell_open(&target),
        Kind::Show => explorer(&format!("/select,\"{target}\"")),
        Kind::Folder => explorer(&format!("\"{target}\"")),
    };
    OpenLinkResult { action: kind.action().to_string(), target, opened }
}

#[cfg(windows)]
fn explorer(raw_args: &str) -> bool {
    use std::os::windows::process::CommandExt;
    let windir = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
    let exe = std::path::Path::new(&windir).join("explorer.exe");
    match std::process::Command::new(exe).raw_arg(raw_args).creation_flags(crate::gh_cli::CREATE_NO_WINDOW).spawn() {
        Ok(_) => true,
        Err(e) => {
            crate::paths::log_error(&format!("open-link explorer {raw_args}: {e}"));
            false
        }
    }
}

#[cfg(not(windows))]
fn explorer(_raw_args: &str) -> bool {
    false
}

#[cfg(windows)]
fn shell_open(target: &str) -> bool {
    match shell_execute(target, "", "") {
        Ok(()) => true,
        Err(e) => {
            crate::paths::log_error(&format!("open-link {e}"));
            false
        }
    }
}

#[cfg(not(windows))]
fn shell_open(_target: &str) -> bool {
    false
}

/// Runs `ShellExecuteExW` on a dedicated STA thread with `SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI`,
/// matching `.NET`'s `Process.Start(UseShellExecute = true)` so protocol handlers and shell
/// extensions (such as `FirefoxURL` / DDE / COM verbs) finish synchronously in an STA apartment.
#[cfg(windows)]
pub(crate) fn shell_execute(file: &str, arguments: &str, verb: &str) -> Result<(), String> {
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    shell_execute_with_show(file, arguments, verb, SW_SHOWNORMAL.0)
}

#[cfg(windows)]
fn shell_execute_with_show(file: &str, arguments: &str, verb: &str, n_show: i32) -> Result<(), String> {
    let file = file.to_string();
    let arguments = arguments.to_string();
    let verb = verb.to_string();
    let handle = std::thread::Builder::new()
        .name("sd-shell-exec".into())
        .spawn(move || shell_execute_on_sta_thread(&file, &arguments, &verb, n_show))
        .map_err(|e| format!("could not start shell thread: {e}"))?;
    handle.join().unwrap_or_else(|_| Err("shell launch thread panicked".into()))
}

#[cfg(windows)]
fn shell_execute_on_sta_thread(file: &str, arguments: &str, verb: &str, n_show: i32) -> Result<(), String> {
    use windows::Win32::Foundation::GetLastError;
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize};
    use windows::Win32::UI::Shell::{SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows::core::{HSTRING, PCWSTR};

    let coinit = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
    let need_uninit = coinit.is_ok();

    let file_w = HSTRING::from(file);
    let verb_w = HSTRING::from(verb);
    let args_w = HSTRING::from(arguments);
    let verb_p = if verb.is_empty() { PCWSTR::null() } else { PCWSTR(verb_w.as_ptr()) };
    let args_p = if arguments.is_empty() { PCWSTR::null() } else { PCWSTR(args_w.as_ptr()) };

    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb: verb_p,
        lpFile: PCWSTR(file_w.as_ptr()),
        lpParameters: args_p,
        nShow: n_show,
        ..Default::default()
    };

    // SAFETY: `info` and every UTF-16 string it points to remain valid across the synchronous call.
    let result = unsafe { ShellExecuteExW(&mut info) };
    let outcome = match result {
        Ok(()) => Ok(()),
        Err(err) => {
            let win32 = unsafe { GetLastError().0 };
            let inst = info.hInstApp.0 as isize;
            Err(format!("could not open {file} (win32 {win32}, hinst {inst}: {err})"))
        }
    };

    if need_uninit {
        unsafe { CoUninitialize() };
    }
    outcome
}

#[cfg(not(windows))]
pub(crate) fn shell_execute(file: &str, _arguments: &str, _verb: &str) -> Result<(), String> {
    Err(format!("could not open {file}: no shell on this platform"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const FILES: &[&str] = &[
        r"C:\work\out\diagram.png",
        r"C:\work\out\clip.MP4",
        r"C:\work\out\walk through.html",
        r"C:\work\out\notes.md",
        r"C:\work\out\setup.exe",
        r"C:\work\out\run.ps1",
        r"C:\work\out\go.lnk",
        r"C:\work\out\data.bin",
        r"C:\work\src\a.cs",
        r"C:\work\out\odd#name.txt",
        r"C:\work\src\build.js",
        r"C:\work\src\tool.py",
        r"C:\work\src\run.bat",
        r"C:\work\src\setup.sh",
        r"C:\work\src\old.vbs",
    ];
    const FOLDERS: &[&str] = &[r"C:\work", r"C:\work\out", r"C:\work\src"];

    fn has(set: &[&str], p: &str) -> bool {
        set.iter().any(|s| s.eq_ignore_ascii_case(p))
    }

    fn d(link: Option<&str>) -> (Kind, String) {
        decide(link, &|p| has(FILES, p), &|p| has(FOLDERS, p))
    }

    fn check(kind: Kind, rows: &[(&str, &str)]) {
        for (link, target) in rows {
            assert_eq!((kind, target.to_string()), d(Some(link)), "{link}");
        }
    }

    #[test]
    fn a_web_address_goes_to_the_browser() {
        check(
            Kind::Web,
            &[
                ("https://example.com/a?b=1", "https://example.com/a?b=1"),
                ("HTTP://example.com", "HTTP://example.com"),
                ("  https://example.com  ", "https://example.com"),
            ],
        );
    }

    #[test]
    fn a_file_that_is_looked_at_or_edited_is_opened() {
        check(
            Kind::Open,
            &[
                ("file:///C:/work/out/diagram.png", r"C:\work\out\diagram.png"),
                ("file:///C:/work/out/clip.MP4", r"C:\work\out\clip.MP4"),
                ("file:///C:/work/out/walk%20through.html", r"C:\work\out\walk through.html"),
                ("file:///C:/work/out/walk%20through.html#step-2", r"C:\work\out\walk through.html"),
                ("C:/work/out/notes.md", r"C:\work\out\notes.md"),
                (r"C:\work\out\notes.md", r"C:\work\out\notes.md"),
                ("C:/work/out/../out/notes.md", r"C:\work\out\notes.md"),
                ("C:/work/out/odd#name.txt", r"C:\work\out\odd#name.txt"),
                ("C:/work/src/a.cs", r"C:\work\src\a.cs"),
                ("C:/work/src/a.cs#L10", r"C:\work\src\a.cs"),
            ],
        );
    }

    #[test]
    fn anything_that_could_run_or_is_unknown_is_shown_in_its_folder_and_never_opened() {
        check(
            Kind::Show,
            &[
                ("file:///C:/work/out/setup.exe", r"C:\work\out\setup.exe"),
                ("file:///C:/work/out/run.ps1", r"C:\work\out\run.ps1"),
                ("file:///C:/work/out/go.lnk", r"C:\work\out\go.lnk"),
                ("file:///C:/work/out/data.bin", r"C:\work\out\data.bin"),
                ("C:/work/src/build.js", r"C:\work\src\build.js"),
                ("C:/work/src/tool.py", r"C:\work\src\tool.py"),
                ("C:/work/src/run.bat", r"C:\work\src\run.bat"),
                ("C:/work/src/setup.sh", r"C:\work\src\setup.sh"),
                ("C:/work/src/old.vbs", r"C:\work\src\old.vbs"),
            ],
        );
    }

    #[test]
    fn a_folder_is_opened_and_a_file_that_is_not_there_opens_where_it_would_be() {
        check(
            Kind::Folder,
            &[
                ("file:///C:/work/out", r"C:\work\out"),
                ("file:///C:/work/out/", r"C:\work\out"),
                ("file:///C:/work/out/not-written-yet.png", r"C:\work\out"),
            ],
        );
    }

    #[test]
    fn another_machines_share_a_relative_path_and_every_other_kind_of_link_do_nothing() {
        assert_eq!((Kind::None, String::new()), d(None));
        for link in [
            "",
            "   ",
            "file://fileserver/share/diagram.png",
            r"\\fileserver\share\diagram.png",
            "//fileserver/share/diagram.png",
            r"\\?\C:\work\out\diagram.png",
            "file:///C:/nowhere/at/all.png",
            "out/diagram.png",
            "./diagram.png",
            "javascript:alert(1)",
            "ms-settings:privacy",
            "mailto:someone@example.com",
            "C:diagram.png",
            "file:///etc/passwd",
        ] {
            assert_eq!((Kind::None, String::new()), d(Some(link)), "{link}");
        }
    }

    #[test]
    fn a_share_on_another_machine_is_never_asked_about_not_even_whether_the_file_is_there() {
        for link in [
            r"\\fileserver\share\a.cs",
            r"\\fileserver\share\a.cs#L10",
            "//fileserver/share/a.cs#L10",
            "file://fileserver/share/diagram.png",
            "file:////fileserver/share/diagram.png",
            "file://localhost/C:/work/out/diagram.png",
            r"\\?\UNC\fileserver\share\a.cs#L10",
        ] {
            let asked = RefCell::new(Vec::<String>::new());
            let ask = |p: &str| {
                asked.borrow_mut().push(p.to_string());
                true
            };
            assert_eq!((Kind::None, String::new()), decide(Some(link), &ask, &ask), "{link}");
            assert!(asked.borrow().is_empty(), "{link} asked {:?}", asked.borrow());
        }
    }

    #[test]
    fn nothing_is_opened_for_a_path_that_is_not_a_plain_file_on_a_drive_even_where_such_a_file_exists() {
        for link in [
            "out/diagram.png",
            "./diagram.png",
            "diagram.png",
            "C:diagram.png",
            "/etc/passwd",
            "file:///etc/passwd",
            "C:/work/out/nul",
            "file:///C:/work/out/nul",
            "C:/work/out/setup.exe:diagram.png",
            "file:///C:/work/out/setup.exe:diagram.png",
        ] {
            assert_eq!((Kind::None, String::new()), decide(Some(link), &|_| true, &|_| true), "{link}");
        }
    }

    #[test]
    fn device_names_are_refused_in_any_component_and_with_an_extension() {
        assert!(names_a_device(r"C:\work\NUL.txt"));
        assert!(names_a_device(r"C:\com1\a.png"));
        assert!(names_a_device(r"C:\work\lpt9"));
        assert!(!names_a_device(r"C:\work\null.txt"));
        assert!(!names_a_device(r"C:\work\com10"));
        assert!(!names_a_device(r"C:\console\a.md"));
    }

    #[test]
    fn the_action_names_match_the_wire() {
        assert_eq!(["none", "web", "open", "show", "folder"], [Kind::None, Kind::Web, Kind::Open, Kind::Show, Kind::Folder].map(Kind::action));
    }

    #[cfg(windows)]
    #[test]
    fn shell_execute_runs_on_sta_thread_and_reports_win32_errors_without_ui() {
        use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
        let windir = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
        let cmd = format!(r"{windir}\System32\cmd.exe");
        assert_eq!(shell_execute_with_show(&cmd, "/c exit 0", "", SW_HIDE.0), Ok(()));
        let err = shell_execute_with_show(r"C:\nonexistent_sd_shell_exec_probe_9a7494e\missing.exe", "", "", SW_HIDE.0)
            .expect_err("missing target must fail cleanly without error UI");
        assert!(err.contains("could not open") && err.contains("win32 "), "{err}");
    }
}
