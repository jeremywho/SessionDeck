#![allow(dead_code)]
//! A bare launch of the backend exe hands off to the native deck beside it (`Program.ResolveNativeDesktopHandoff`).

use std::path::{Path, PathBuf};

pub const USE_WPF_VARIABLE: &str = "SD_USE_WPF";
pub const NATIVE_DESKTOP_EXE: &str = "sessiondeck-desktop.exe";

const HEADLESS_COMMANDS: [&str; 11] = ["--host", "--gateway", "--daemon", "--start", "--sessions", "--send", "--rename", "--hook", "--list", "--prs", "--windows"];

/// The native deck beside this exe, when a bare launch should hand off to it; `None` keeps this process. A headless
/// command, `--wpf` or `SD_USE_WPF` always stays here.
pub fn resolve_native_desktop_handoff(args: &[String], current_exe: Option<&str>, exists: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
    let env = std::env::var(USE_WPF_VARIABLE).ok();
    resolve_with_env(args, current_exe, env.as_deref(), exists)
}

pub fn resolve_with_env(args: &[String], current_exe: Option<&str>, use_wpf_env: Option<&str>, exists: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
    if args.iter().any(|a| a == "--wpf" || HEADLESS_COMMANDS.contains(&a.as_str())) {
        return None;
    }
    if let Some(env) = use_wpf_env.map(str::trim)
        && (env == "1" || env.eq_ignore_ascii_case("true"))
    {
        return None;
    }
    let dir = Path::new(current_exe.filter(|e| !e.is_empty())?).parent().filter(|d| !d.as_os_str().is_empty())?;
    let sibling = dir.join(NATIVE_DESKTOP_EXE);
    exists(&sibling).then_some(sibling)
}

/// Starts the native deck with this launch's arguments, with no console of its own.
pub fn launch_desktop(path: &Path, args: &[String]) -> std::io::Result<()> {
    let mut command = std::process::Command::new(path);
    command.args(args);
    if let Some(dir) = path.parent() {
        command.current_dir(dir);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command.spawn().map(drop)
}

#[cfg(all(test, windows))]
mod tests {
    use std::cell::RefCell;

    use super::*;

    const EXE: &str = r"C:\Users\me\AppData\Local\Programs\SessionDeck\SessionDeck.exe";
    const DESKTOP: &str = r"C:\Users\me\AppData\Local\Programs\SessionDeck\sessiondeck-desktop.exe";

    fn present(files: &'static [&'static str]) -> impl Fn(&Path) -> bool {
        move |p| files.iter().any(|f| f.eq_ignore_ascii_case(&p.to_string_lossy()))
    }

    fn args(line: &str) -> Vec<String> {
        line.split(' ').filter(|a| !a.is_empty()).map(str::to_string).collect()
    }

    #[test]
    fn a_bare_launch_hands_off_to_the_native_deck_beside_it() {
        for line in ["", "--updated", "--cutover --updated"] {
            assert_eq!(resolve_with_env(&args(line), Some(EXE), None, &present(&[DESKTOP])), Some(PathBuf::from(DESKTOP)), "{line}");
        }
    }

    #[test]
    fn without_the_native_deck_beside_it_the_launch_stays() {
        assert_eq!(resolve_with_env(&[], Some(EXE), None, &present(&[])), None);
        assert_eq!(resolve_with_env(&[], Some(EXE), None, &present(&[r"C:\elsewhere\sessiondeck-desktop.exe"])), None);
        assert_eq!(resolve_with_env(&[], None, None, &present(&[DESKTOP])), None);
        assert_eq!(resolve_with_env(&[], Some(""), None, &present(&[DESKTOP])), None);
        assert_eq!(resolve_with_env(&[], Some("SessionDeck.exe"), None, &|_| true), None);
    }

    #[test]
    fn sd_use_wpf_keeps_this_process() {
        for env in ["1", "true", "TRUE", " True "] {
            assert_eq!(resolve_with_env(&[], Some(EXE), Some(env), &present(&[DESKTOP])), None, "{env}");
        }
    }

    #[test]
    fn any_other_sd_use_wpf_value_still_hands_off() {
        for env in ["", "0", "false"] {
            assert_eq!(resolve_with_env(&[], Some(EXE), Some(env), &present(&[DESKTOP])), Some(PathBuf::from(DESKTOP)), "{env}");
        }
    }

    #[test]
    fn the_wpf_flag_keeps_this_process() {
        assert_eq!(resolve_with_env(&args("--wpf"), Some(EXE), None, &present(&[DESKTOP])), None);
        assert_eq!(resolve_with_env(&args("--updated --wpf"), Some(EXE), None, &present(&[DESKTOP])), None);
    }

    #[test]
    fn a_headless_command_never_hands_off_or_looks_for_the_deck() {
        for command in HEADLESS_COMMANDS {
            let asked = RefCell::new(Vec::new());
            let exists = |p: &Path| {
                asked.borrow_mut().push(p.to_path_buf());
                true
            };
            assert_eq!(resolve_with_env(&args(&format!("{command} x y")), Some(EXE), None, &exists), None, "{command}");
            assert!(asked.borrow().is_empty(), "{command}");
        }
    }
}
