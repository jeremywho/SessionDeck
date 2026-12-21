//! Per-user self-installation into `%LOCALAPPDATA%\Programs\SessionDeck` and Start Menu shortcut
//! creation (`Installer.cs`). Dormant for already-installed copies, dev builds under `\bin\` or
//! `\target\`, `--no-install`, or `SD_NO_INSTALL=1`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::updater;

pub const NO_INSTALL_FLAG: &str = "--no-install";
pub const NO_INSTALL_ENV: &str = "SD_NO_INSTALL";
pub const BUSY_WAIT: Duration = Duration::from_secs(15);
pub const BUSY_STEP: Duration = Duration::from_millis(250);
pub const SHORTCUT_NAME: &str = "Session Deck.lnk";
const SHORTCUT_DESCRIPTION: &str = "Session Deck — Claude Code and Codex sessions side by side";

pub fn is_dev_build_path(exe: &Path) -> bool {
    let lower = exe.to_string_lossy().to_ascii_lowercase();
    lower.contains("\\bin\\") || lower.contains("/bin/") || lower.contains("\\target\\") || lower.contains("/target/")
}

pub fn should_self_install(exe: &Path, install_dir: &Path, args: &[String], no_install_env: Option<&str>) -> bool {
    if updater::is_installed_instance(exe, &install_dir.join(updater::EXE_NAME)) {
        return false;
    }
    if args.iter().any(|a| a == NO_INSTALL_FLAG) {
        return false;
    }
    if no_install_env == Some("1") {
        return false;
    }
    if is_dev_build_path(exe) {
        return false;
    }
    true
}

pub fn copy_with_retry(from: &Path, to: &Path, wait: Duration, step: Duration) -> bool {
    let deadline = Instant::now() + wait;
    loop {
        match std::fs::copy(from, to) {
            Ok(_) => return true,
            Err(_) if Instant::now() < deadline => std::thread::sleep(step),
            Err(_) => return false,
        }
    }
}

pub fn shortcut_target(install_dir: &Path) -> PathBuf {
    let desktop = install_dir.join(updater::EXE_NAME);
    if desktop.is_file() { desktop } else { install_dir.join(updater::BACKEND_EXE_NAME) }
}

/// Copies a freshly downloaded executable into `%LOCALAPPDATA%\Programs\SessionDeck`, writes the
/// Start Menu shortcut, and launches the installed copy. Returns `true` when the caller should exit.
pub fn maybe_self_install(args: &[String]) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(install_dir) = updater::install_dir() else {
        return false;
    };
    let no_install_env = std::env::var(NO_INSTALL_ENV).ok();
    if !should_self_install(&exe, &install_dir, args, no_install_env.as_deref()) {
        return false;
    }
    if let Err(e) = std::fs::create_dir_all(&install_dir) {
        crate::panic_log::note(&format!("self-install: create {}: {e}", install_dir.display()));
        return false;
    }
    let installed_exe = install_dir.join(updater::EXE_NAME);
    if !copy_with_retry(&exe, &installed_exe, BUSY_WAIT, BUSY_STEP) {
        crate::panic_log::note(&format!(
            "self-install: {} is in use after {}s; not installed",
            installed_exe.display(),
            BUSY_WAIT.as_secs()
        ));
        show_busy_notice();
        return true;
    }
    if let Some(sibling_backend) = exe.parent().map(|d| d.join(updater::BACKEND_EXE_NAME)).filter(|p| p.is_file()) {
        let installed_backend = install_dir.join(updater::BACKEND_EXE_NAME);
        let _ = copy_with_retry(&sibling_backend, &installed_backend, Duration::from_secs(5), BUSY_STEP);
    }
    if let Err(e) = create_start_menu_shortcut(&install_dir) {
        crate::panic_log::note(&format!("self-install: shortcut: {e}"));
    }
    if let Err(e) = Command::new(&installed_exe).args(args).current_dir(&install_dir).spawn() {
        crate::panic_log::note(&format!("self-install: launch {}: {e}", installed_exe.display()));
        return false;
    }
    true
}

#[cfg(windows)]
fn show_busy_notice() {
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONINFORMATION, MB_OK, MessageBoxW};
    use windows::core::w;
    unsafe {
        MessageBoxW(
            None,
            w!("Session Deck is still running, so this copy could not be installed over it.\n\nClose the running Session Deck (tray icon \u{2192} Exit) and launch this file again."),
            w!("Session Deck"),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

#[cfg(not(windows))]
fn show_busy_notice() {}

#[cfg(windows)]
pub fn create_start_menu_shortcut(install_dir: &Path) -> Result<(), String> {
    let programs = start_menu_programs_dir()?;
    create_shortcut_at(&programs.join(SHORTCUT_NAME), &shortcut_target(install_dir), install_dir)
}

#[cfg(not(windows))]
pub fn create_start_menu_shortcut(_install_dir: &Path) -> Result<(), String> {
    Ok(())
}

#[cfg(windows)]
fn start_menu_programs_dir() -> Result<PathBuf, String> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_Programs, KF_FLAG_DEFAULT, SHGetKnownFolderPath};

    let raw = unsafe { SHGetKnownFolderPath(&FOLDERID_Programs, KF_FLAG_DEFAULT, None) }
        .map_err(|e| format!("SHGetKnownFolderPath: {e}"))?;
    let path = unsafe { raw.to_string() }.map_err(|e| format!("invalid path: {e}"));
    unsafe { CoTaskMemFree(Some(raw.0 as *const core::ffi::c_void)) };
    path.map(PathBuf::from)
}

#[cfg(windows)]
pub fn create_shortcut_at(lnk_path: &Path, target: &Path, work_dir: &Path) -> Result<(), String> {
    use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistFile,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    use windows::core::{Interface, PCWSTR};

    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let uninit = if hr.is_ok() {
        true
    } else if hr == RPC_E_CHANGED_MODE {
        false
    } else {
        return Err(format!("CoInitializeEx: {hr}"));
    };
    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }
    let _guard = ComGuard(uninit);

    let wide = |p: &str| -> Vec<u16> { p.encode_utf16().chain(std::iter::once(0)).collect() };
    let link: IShellLinkW =
        unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) }.map_err(|e| format!("IShellLinkW: {e}"))?;
    let target_w = wide(&target.to_string_lossy());
    let work_w = wide(&work_dir.to_string_lossy());
    let desc_w = wide(SHORTCUT_DESCRIPTION);
    let lnk_w = wide(&lnk_path.to_string_lossy());

    unsafe {
        link.SetPath(PCWSTR(target_w.as_ptr())).map_err(|e| format!("SetPath: {e}"))?;
        link.SetWorkingDirectory(PCWSTR(work_w.as_ptr())).map_err(|e| format!("SetWorkingDirectory: {e}"))?;
        link.SetIconLocation(PCWSTR(target_w.as_ptr()), 0).map_err(|e| format!("SetIconLocation: {e}"))?;
        link.SetDescription(PCWSTR(desc_w.as_ptr())).map_err(|e| format!("SetDescription: {e}"))?;
        let persist: IPersistFile = link.cast().map_err(|e| format!("IPersistFile: {e}"))?;
        persist.Save(PCWSTR(lnk_w.as_ptr()), true).map_err(|e| format!("Save: {e}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn self_install_skips_installed_dev_builds_and_opt_outs() {
        let dir = PathBuf::from(r"C:\Users\me\AppData\Local\Programs\SessionDeck");
        let download = PathBuf::from(r"C:\Users\me\Downloads\sessiondeck-desktop.exe");
        let installed = dir.join(updater::EXE_NAME);
        let cargo_dev = PathBuf::from(r"C:\Repos\SessionDeck\target\debug\sessiondeck-desktop.exe");
        let bin_dev = PathBuf::from(r"C:\Repos\SessionDeck\bin\Release\sessiondeck-desktop.exe");

        assert!(should_self_install(&download, &dir, &[], None));
        assert!(!should_self_install(&installed, &dir, &[], None));
        assert!(!should_self_install(&download, &dir, &[NO_INSTALL_FLAG.into()], None));
        assert!(!should_self_install(&download, &dir, &[], Some("1")));
        assert!(should_self_install(&download, &dir, &[], Some("0")));
        assert!(!should_self_install(&cargo_dev, &dir, &[], None));
        assert!(!should_self_install(&bin_dev, &dir, &[], None));
    }

    #[test]
    fn copy_with_retry_copies_files_and_times_out_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("from.exe");
        let dst = dir.path().join("to.exe");
        std::fs::write(&src, b"payload").unwrap();
        assert!(copy_with_retry(&src, &dst, Duration::from_millis(200), Duration::from_millis(20)));
        assert_eq!(std::fs::read(&dst).unwrap(), b"payload");
        assert!(!copy_with_retry(&dir.path().join("missing.exe"), &dst, Duration::from_millis(40), Duration::from_millis(10)));
    }

    #[cfg(windows)]
    #[test]
    fn create_shortcut_at_writes_a_valid_lnk_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join(updater::EXE_NAME);
        std::fs::write(&target, b"").unwrap();
        let lnk = dir.path().join(SHORTCUT_NAME);
        create_shortcut_at(&lnk, &target, dir.path()).unwrap();
        let meta = std::fs::metadata(&lnk).unwrap();
        assert!(meta.len() > 0, "shortcut file must be non-empty");
    }
}
