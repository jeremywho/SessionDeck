//! `Updater.cs` for `sessiondeck-desktop.exe`: the latest GitHub release through the installed `gh`, staged beside the
//! install, swapped in by rename-and-relaunch, and rolled back if the new build fails to start twice. Dormant unless
//! this process is the installed copy.

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

pub const REPO: &str = "jeremywho/SessionDeck";
pub const EXE_NAME: &str = "sessiondeck-desktop.exe";
/// Not WPF's `update.pending.json`: the two apps share the install folder and update apart.
pub const MARKER_NAME: &str = "desktop-update.pending.json";
pub const FAKE_UPDATE_ENV: &str = "SD_FAKE_UPDATE";
pub const MIN_CHECK_GAP: Duration = Duration::from_secs(5 * 60);
pub const CHECK_PERIOD: Duration = Duration::from_secs(30 * 60);
/// As WPF's `settle` timer: a build that has stayed up this long started.
pub const CONFIRM_AFTER: Duration = Duration::from_secs(6);
pub const MIN_ASSET_BYTES: u64 = 1_000_000;
const API_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub type Version = (u64, u64, u64);

pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// `v0.5.147` and `0.6.0-rc1` as `(major, minor, patch)`; two to four numbers as `System.Version` takes them.
pub fn parse_tag(tag: &str) -> Option<Version> {
    let core = tag.trim().trim_start_matches(['v', 'V']);
    let core = core.split_once('-').map_or(core, |(c, _)| c);
    let parts: Vec<u64> = core.split('.').map(|p| p.parse::<u64>().ok()).collect::<Option<_>>()?;
    match parts.as_slice() {
        [major, minor] => Some((*major, *minor, 0)),
        [major, minor, patch] | [major, minor, patch, _] => Some((*major, *minor, *patch)),
        _ => None,
    }
}

pub fn is_newer(candidate: &str, current: &str) -> bool {
    matches!((parse_tag(candidate), parse_tag(current)), (Some(c), Some(now)) if c > now)
}

pub fn should_check_now(last: Option<Instant>, now: Instant, gap: Duration) -> bool {
    last.is_none_or(|last| now.saturating_duration_since(last) >= gap)
}

pub fn asset_name(tag: &str) -> String {
    format!("sessiondeck-desktop-{tag}.exe")
}

/// `SD_INSTALL_DIR`, else `%LOCALAPPDATA%\Programs\SessionDeck`, as `Installer.InstallDir`.
pub fn install_dir_from(install_override: Option<OsString>, local_app_data: Option<OsString>) -> Option<PathBuf> {
    if let Some(dir) = install_override.filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    local_app_data.filter(|d| !d.is_empty()).map(|d| PathBuf::from(d).join("Programs").join("SessionDeck"))
}

pub fn install_dir() -> Option<PathBuf> {
    install_dir_from(std::env::var_os("SD_INSTALL_DIR"), std::env::var_os("LOCALAPPDATA"))
}

/// Both made absolute and compared without case, as `Path.GetFullPath` with `OrdinalIgnoreCase`; a missing file is no error.
pub fn is_installed_instance(exe: &Path, installed: &Path) -> bool {
    let full = |p: &Path| std::path::absolute(p).ok().map(|p| p.to_string_lossy().to_lowercase());
    matches!((full(exe), full(installed)), (Some(a), Some(b)) if a == b)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallPaths {
    pub dir: PathBuf,
}

impl InstallPaths {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn exe(&self) -> PathBuf {
        self.dir.join(EXE_NAME)
    }

    pub fn old(&self) -> PathBuf {
        self.dir.join(format!("{EXE_NAME}.old"))
    }

    pub fn bad(&self) -> PathBuf {
        self.dir.join(format!("{EXE_NAME}.bad"))
    }

    pub fn marker(&self) -> PathBuf {
        self.dir.join(MARKER_NAME)
    }

    pub fn staging(&self) -> PathBuf {
        self.dir.join("staging")
    }

    /// Where the install would be, whatever is running.
    pub fn expected() -> Option<Self> {
        install_dir().map(Self::new)
    }

    /// The install, only when this process is its exe.
    pub fn of_running_instance() -> Option<Self> {
        let paths = Self::expected()?;
        let exe = std::env::current_exe().ok()?;
        is_installed_instance(&exe, &paths.exe()).then_some(paths)
    }
}

/// The arguments a relaunch passes on: `--cutover` keeps the shared lock; `--updated` only when asked for.
pub fn relaunch_args(args: &[String], updated: bool) -> Vec<String> {
    let mut out: Vec<String> = args.iter().skip(1).filter(|a| *a == crate::platform::CUTOVER_FLAG).cloned().collect();
    out.dedup();
    if updated {
        out.push(crate::platform::UPDATED_FLAG.to_string());
    }
    out
}

/// Starts the exe on its own, with no window of ours and no handles shared.
pub fn launch_detached(exe: &Path, args: &[String]) -> std::io::Result<()> {
    let mut cmd = Command::new(exe);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    if let Some(dir) = exe.parent() {
        cmd.current_dir(dir);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }
    cmd.spawn().map(|_| ())
}

// ---------------- rollback ----------------

#[derive(Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase", default)]
pub struct Marker {
    pub tag: String,
    pub old: String,
    pub boots: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Rollback {
    /// No update is waiting to be confirmed.
    Nothing,
    /// The first boot after an update: it gets its chance.
    FirstBoot,
    /// The previous build is back in place and should be started instead of this one.
    Reverted,
    /// The marker was unreadable or nothing was left to go back to; it is gone.
    Dropped,
}

/// `Updater.CheckRollbackOnStartup` without the relaunch: a second boot that still finds the marker means the
/// update did not start, so the `.old` exe goes back.
pub fn check_rollback(paths: &InstallPaths) -> Rollback {
    let marker_path = paths.marker();
    let Ok(text) = std::fs::read_to_string(&marker_path) else { return Rollback::Nothing };
    let Ok(mut marker) = serde_json::from_str::<Marker>(&text) else {
        let _ = std::fs::remove_file(&marker_path);
        return Rollback::Dropped;
    };
    marker.boots += 1;
    if marker.boots < 2 {
        if let Ok(json) = serde_json::to_string(&marker) {
            let _ = std::fs::write(&marker_path, json);
        }
        return Rollback::FirstBoot;
    }
    let reverted = paths.old().is_file() && put_old_back(paths);
    let _ = std::fs::remove_file(&marker_path);
    if reverted { Rollback::Reverted } else { Rollback::Dropped }
}

/// The running (bad) exe is renamed out of the way, as Windows allows, and `.old` takes its name. A failure part way
/// puts the bad one back, so there is always an exe to start.
fn put_old_back(paths: &InstallPaths) -> bool {
    let (cur, old, bad) = (paths.exe(), paths.old(), paths.bad());
    let _ = std::fs::remove_file(&bad);
    if std::fs::rename(&cur, &bad).is_err() {
        return false;
    }
    if std::fs::rename(&old, &cur).is_ok() {
        return true;
    }
    let _ = std::fs::rename(&bad, &cur);
    false
}

/// Run before anything else at startup. True when the previous build was put back and started, and this process
/// should exit without opening a window.
pub fn startup_rollback() -> bool {
    let Some(paths) = InstallPaths::of_running_instance() else { return false };
    match check_rollback(&paths) {
        Rollback::Reverted => {
            let args: Vec<String> = std::env::args().collect();
            match launch_detached(&paths.exe(), &relaunch_args(&args, false)) {
                Ok(()) => true,
                Err(e) => {
                    crate::panic_log::note(&format!("update rollback: could not start the previous build: {e}"));
                    false
                }
            }
        }
        Rollback::Dropped => {
            crate::panic_log::note("update rollback: the pending-update marker was dropped");
            false
        }
        Rollback::Nothing | Rollback::FirstBoot => false,
    }
}

/// `Updater.ConfirmStartupOk`: clears the marker and the `.old` and `.bad` exes.
pub fn confirm_startup_ok(paths: &InstallPaths) {
    let _ = std::fs::remove_file(paths.marker());
    let _ = std::fs::remove_file(paths.old());
    let _ = std::fs::remove_file(paths.bad());
}

// ---------------- gh ----------------

/// `gh`, which signs in for a private repository so the app carries no token.
pub trait Gh: Send + Sync {
    fn run(&self, args: &[String], timeout: Duration) -> Result<String, String>;
}

/// Runs `program` (`gh` itself, except in tests) with no console window: a check must never flash one on the desktop.
pub struct GhCli {
    pub program: OsString,
}

impl Default for GhCli {
    fn default() -> Self {
        Self { program: OsString::from("gh") }
    }
}

impl Gh for GhCli {
    fn run(&self, args: &[String], timeout: Duration) -> Result<String, String> {
        let mut cmd = Command::new(&self.program);
        cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn().map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => "gh is not installed or not on PATH".to_string(),
            _ => format!("could not start gh: {e}"),
        })?;
        // Both pipes drained at once: a release's JSON outgrows a pipe's buffer, and gh would wait on us.
        let drain = |pipe: Option<Box<dyn Read + Send>>| {
            std::thread::spawn(move || {
                let mut out = Vec::new();
                if let Some(mut pipe) = pipe {
                    let _ = pipe.read_to_end(&mut out);
                }
                String::from_utf8_lossy(&out).into_owned()
            })
        };
        let stdout = drain(child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
        let stderr = drain(child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("gh took longer than {} s", timeout.as_secs()));
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(100)),
                Err(e) => return Err(format!("gh: {e}")),
            }
        };
        let (out, err) = (stdout.join().unwrap_or_default(), stderr.join().unwrap_or_default());
        if status.success() {
            Ok(out)
        } else {
            let detail = err.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
            Err(if detail.is_empty() { format!("gh exited with {status}") } else { detail.to_string() })
        }
    }
}

#[derive(Debug, Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    assets: Vec<ReleaseAsset>,
}

#[derive(Debug, Deserialize)]
struct ReleaseAsset {
    name: String,
}

// ---------------- check and apply ----------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckOutcome {
    NotInstalled,
    Skipped,
    InProgress,
    UpToDate(String),
    AlreadyStaged(String),
    NoDesktopAsset(String),
    Staged(String),
    Failed(String),
}

impl CheckOutcome {
    /// The tag of an update waiting to be applied.
    pub fn ready_tag(&self) -> Option<&str> {
        match self {
            Self::Staged(tag) | Self::AlreadyStaged(tag) => Some(tag),
            _ => None,
        }
    }

    /// What a check asked for by hand says: the text, and whether it is a warning.
    pub fn feedback(&self) -> (String, bool) {
        match self {
            Self::UpToDate(current) => (format!("Session Deck is up to date (v{current})"), false),
            Self::Staged(tag) | Self::AlreadyStaged(tag) => {
                (format!("Update {tag} ready \u{2014} click the titlebar button to restart"), false)
            }
            Self::NotInstalled => ("Not an installed instance \u{2014} updates apply to the installed app only".into(), true),
            Self::NoDesktopAsset(tag) => (format!("Release {tag} has no native desktop build yet"), false),
            Self::InProgress | Self::Skipped => ("Already checking for updates\u{2026}".into(), false),
            Self::Failed(why) => (format!("Could not check for updates: {why}"), true),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Staged {
    tag: String,
    exe: PathBuf,
}

#[derive(Default)]
struct Inner {
    last_check: Option<Instant>,
    staged: Option<Staged>,
}

pub struct Updater {
    paths: InstallPaths,
    current: String,
    gh: Box<dyn Gh>,
    inner: Mutex<Inner>,
    in_flight: AtomicBool,
}

struct InFlight<'a>(&'a AtomicBool);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Updater {
    pub fn new(paths: InstallPaths, current: impl Into<String>, gh: Box<dyn Gh>) -> Self {
        Self { paths, current: current.into(), gh, inner: Mutex::new(Inner::default()), in_flight: AtomicBool::new(false) }
    }

    /// The updater of this process when it is the installed copy; `None` keeps dev and test builds dormant.
    pub fn for_running_instance() -> Option<Self> {
        InstallPaths::of_running_instance().map(|paths| Self::new(paths, current_version(), Box::new(GhCli::default())))
    }

    pub fn paths(&self) -> &InstallPaths {
        &self.paths
    }

    pub fn current(&self) -> &str {
        &self.current
    }

    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn staged_tag(&self) -> Option<String> {
        self.inner().staged.as_ref().map(|s| s.tag.clone())
    }

    /// `Updater.CheckAsync`, blocking: call it off the UI thread. One check at a time; `force` skips the debounce.
    pub fn check(&self, force: bool, now: Instant) -> CheckOutcome {
        if !force && !should_check_now(self.inner().last_check, now, MIN_CHECK_GAP) {
            return CheckOutcome::Skipped;
        }
        if self.in_flight.swap(true, Ordering::AcqRel) {
            return CheckOutcome::InProgress;
        }
        let _flight = InFlight(&self.in_flight);
        // Stamped before the work: a slow or failing gh must not let another trigger start a second one behind it.
        self.inner().last_check = Some(now);
        self.check_now()
    }

    fn check_now(&self) -> CheckOutcome {
        let api = vec!["api".to_string(), format!("repos/{REPO}/releases/latest")];
        let release = match self.gh.run(&api, API_TIMEOUT) {
            Ok(body) => match serde_json::from_str::<Release>(&body) {
                Ok(release) => release,
                Err(e) => return CheckOutcome::Failed(format!("unreadable release: {e}")),
            },
            Err(why) => return CheckOutcome::Failed(why),
        };
        let tag = release.tag_name.trim().to_string();
        if parse_tag(&tag).is_none() {
            return CheckOutcome::Failed(format!("unreadable release tag \"{tag}\""));
        }
        if !is_newer(&tag, &self.current) {
            return CheckOutcome::UpToDate(self.current.clone());
        }
        if self.inner().staged.as_ref().is_some_and(|s| s.tag == tag && s.exe.is_file()) {
            return CheckOutcome::AlreadyStaged(tag);
        }
        let asset = asset_name(&tag);
        if !release.assets.iter().any(|a| a.name.eq_ignore_ascii_case(&asset)) {
            return CheckOutcome::NoDesktopAsset(tag);
        }
        let staging = self.paths.staging();
        if let Err(e) = std::fs::create_dir_all(&staging) {
            return CheckOutcome::Failed(format!("could not create {}: {e}", staging.display()));
        }
        let download = vec![
            "release".to_string(),
            "download".to_string(),
            tag.clone(),
            "--repo".to_string(),
            REPO.to_string(),
            "--pattern".to_string(),
            asset.clone(),
            "--dir".to_string(),
            staging.to_string_lossy().into_owned(),
            "--clobber".to_string(),
        ];
        if let Err(why) = self.gh.run(&download, DOWNLOAD_TIMEOUT) {
            return CheckOutcome::Failed(why);
        }
        let dest = staging.join(&asset);
        match std::fs::metadata(&dest) {
            Ok(m) if m.len() >= MIN_ASSET_BYTES => {}
            Ok(m) => return CheckOutcome::Failed(format!("{asset} is only {} bytes", m.len())),
            Err(_) => return CheckOutcome::Failed(format!("{asset} was not downloaded")),
        }
        self.inner().staged = Some(Staged { tag: tag.clone(), exe: dest });
        CheckOutcome::Staged(tag)
    }

    /// `Updater.Apply`: the staged exe takes the running one's place, which becomes `.old`, and is started with `launch`.
    /// The caller quits right after `Ok`. The running exe can be renamed, not deleted, which is what makes this work.
    pub fn apply_staged(&self, launch: impl FnOnce(&Path) -> std::io::Result<()>) -> Result<String, String> {
        let staged = self.inner().staged.clone().ok_or_else(|| "No update has been downloaded".to_string())?;
        if !staged.exe.is_file() {
            self.inner().staged = None;
            return Err(format!("The downloaded update {} is gone", staged.tag));
        }
        let (cur, old) = (self.paths.exe(), self.paths.old());
        let _ = std::fs::remove_file(&old);
        std::fs::rename(&cur, &old).map_err(|e| format!("Could not set the running build aside: {e}"))?;
        if let Err(e) = std::fs::copy(&staged.exe, &cur) {
            let _ = std::fs::remove_file(&cur);
            let _ = std::fs::rename(&old, &cur);
            return Err(format!("Could not put the update in place: {e}"));
        }
        let marker = Marker { tag: staged.tag.clone(), old: old.to_string_lossy().into_owned(), boots: 0 };
        let json = serde_json::to_string(&marker).map_err(|e| e.to_string())?;
        std::fs::write(self.paths.marker(), json).map_err(|e| format!("Could not write the update marker: {e}"))?;
        let _ = std::fs::remove_file(&staged.exe);
        self.inner().staged = None;
        launch(&cur).map_err(|e| format!("Could not start the updated build: {e}"))?;
        Ok(staged.tag)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[derive(Clone)]
    struct FakeGh {
        calls: Arc<Mutex<Vec<Vec<String>>>>,
        release: Arc<Mutex<Result<String, String>>>,
        download_bytes: Arc<Mutex<Option<usize>>>,
        hold: Arc<Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
    }

    impl FakeGh {
        fn with(release: Result<String, String>, download_bytes: Option<usize>) -> Self {
            Self {
                calls: Arc::default(),
                release: Arc::new(Mutex::new(release)),
                download_bytes: Arc::new(Mutex::new(download_bytes)),
                hold: Arc::default(),
            }
        }

        fn calls(&self) -> Vec<Vec<String>> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Gh for FakeGh {
        fn run(&self, args: &[String], _timeout: Duration) -> Result<String, String> {
            self.calls.lock().unwrap().push(args.to_vec());
            if let Some(gate) = self.hold.lock().unwrap().take() {
                let _ = gate.recv();
            }
            if args.first().map(String::as_str) == Some("api") {
                return self.release.lock().unwrap().clone();
            }
            let dir = args.iter().skip_while(|a| *a != "--dir").nth(1).expect("--dir").clone();
            let pattern = args.iter().skip_while(|a| *a != "--pattern").nth(1).expect("--pattern").clone();
            if let Some(bytes) = *self.download_bytes.lock().unwrap() {
                std::fs::write(Path::new(&dir).join(pattern), vec![0u8; bytes]).unwrap();
            }
            Ok(String::new())
        }
    }

    fn release_json(tag: &str, assets: &[&str]) -> Result<String, String> {
        let assets: Vec<_> = assets.iter().map(|n| serde_json::json!({ "name": n, "size": 1 })).collect();
        Ok(serde_json::json!({ "tag_name": tag, "assets": assets, "draft": false }).to_string())
    }

    fn install() -> (tempfile::TempDir, InstallPaths) {
        let dir = tempfile::tempdir().unwrap();
        let paths = InstallPaths::new(dir.path());
        std::fs::write(paths.exe(), b"running build").unwrap();
        (dir, paths)
    }

    fn updater(paths: &InstallPaths, gh: &FakeGh) -> Updater {
        Updater::new(paths.clone(), "0.5.146", Box::new(gh.clone()))
    }

    #[test]
    fn tags_parse_as_system_version_does_and_a_prerelease_suffix_is_dropped() {
        assert_eq!(parse_tag("v0.5.147"), Some((0, 5, 147)));
        assert_eq!(parse_tag("V1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_tag("v0.6.0-rc1"), Some((0, 6, 0)));
        assert_eq!(parse_tag("0.6"), Some((0, 6, 0)));
        assert_eq!(parse_tag("1.2.3.4"), Some((1, 2, 3)));
        for bad in ["", "v", "v1", "vx.y.z", "1.2.3.4.5", "1..2", "latest"] {
            assert_eq!(parse_tag(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn only_a_higher_version_is_newer() {
        assert!(is_newer("v0.5.147", "0.5.146"));
        assert!(is_newer("v0.6.0-rc1", "0.5.146"));
        assert!(is_newer("v1.0", "0.99.99"));
        assert!(!is_newer("v0.5.146", "0.5.146"));
        assert!(!is_newer("v0.5.145", "0.5.146"));
        assert!(!is_newer("v0.5.146-rc2", "0.5.146"), "a pre-release of the same version is that version");
        assert!(!is_newer("garbage", "0.5.146"));
        assert!(!is_newer("v0.5.147", "garbage"));
    }

    #[test]
    fn checks_are_spaced_five_minutes_apart_unless_none_has_run() {
        let t0 = Instant::now();
        assert!(should_check_now(None, t0, MIN_CHECK_GAP));
        assert!(!should_check_now(Some(t0), t0 + Duration::from_secs(299), MIN_CHECK_GAP));
        assert!(should_check_now(Some(t0), t0 + MIN_CHECK_GAP, MIN_CHECK_GAP));
        assert!(!should_check_now(Some(t0 + Duration::from_secs(10)), t0, MIN_CHECK_GAP), "a clock that went back is no gap");
        assert_eq!(CHECK_PERIOD, Duration::from_secs(1800));
    }

    #[test]
    fn the_install_folder_follows_sd_install_dir_then_local_app_data() {
        let local = Some(OsString::from(r"C:\Users\me\AppData\Local"));
        assert_eq!(install_dir_from(None, local.clone()), Some(PathBuf::from(r"C:\Users\me\AppData\Local\Programs\SessionDeck")));
        assert_eq!(install_dir_from(Some(OsString::from(r"D:\iso")), local.clone()), Some(PathBuf::from(r"D:\iso")));
        assert_eq!(install_dir_from(Some(OsString::new()), local), Some(PathBuf::from(r"C:\Users\me\AppData\Local\Programs\SessionDeck")));
        assert_eq!(install_dir_from(None, None), None);
        let paths = InstallPaths::new(r"C:\x");
        assert_eq!(paths.exe(), PathBuf::from(r"C:\x\sessiondeck-desktop.exe"));
        assert_eq!(paths.marker(), PathBuf::from(r"C:\x\desktop-update.pending.json"));
        assert_ne!(MARKER_NAME, "update.pending.json", "never the WPF deck's marker");
    }

    #[test]
    fn the_installed_copy_is_recognised_whatever_the_case_or_dots_and_nothing_else_is() {
        let installed = Path::new(r"C:\Users\me\AppData\Local\Programs\SessionDeck\sessiondeck-desktop.exe");
        assert!(is_installed_instance(installed, installed));
        assert!(is_installed_instance(Path::new(r"c:\users\ME\appdata\local\programs\sessiondeck\SESSIONDECK-DESKTOP.EXE"), installed));
        assert!(is_installed_instance(Path::new(r"C:\Users\me\AppData\Local\Programs\SessionDeck\.\sessiondeck-desktop.exe"), installed));
        assert!(!is_installed_instance(Path::new(r"D:\_cargo-target\debug\sessiondeck-desktop.exe"), installed));
        assert!(!is_installed_instance(Path::new(r"C:\Users\me\AppData\Local\Programs\SessionDeck\SessionDeck.exe"), installed));
    }

    #[test]
    fn a_relaunch_keeps_cutover_and_adds_updated_only_when_asked() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(relaunch_args(&args(&["deck.exe"]), true), args(&["--updated"]));
        assert_eq!(relaunch_args(&args(&["deck.exe", "--cutover", "--updated"]), false), args(&["--cutover"]));
        assert_eq!(relaunch_args(&args(&["deck.exe", "--cutover", "--other"]), true), args(&["--cutover", "--updated"]));
        assert_eq!(relaunch_args(&args(&["--cutover"]), false), Vec::<String>::new(), "the program's own name is not an argument");
    }

    #[test]
    fn an_older_or_equal_release_is_up_to_date_and_nothing_is_downloaded() {
        let (_dir, paths) = install();
        for tag in ["v0.5.146", "v0.5.100"] {
            let gh = FakeGh::with(release_json(tag, &[&asset_name(tag)]), Some(2_000_000));
            assert_eq!(updater(&paths, &gh).check(true, Instant::now()), CheckOutcome::UpToDate("0.5.146".into()));
            assert_eq!(gh.calls(), vec![vec!["api".to_string(), "repos/jeremywho/SessionDeck/releases/latest".to_string()]]);
        }
        assert!(!paths.staging().exists());
    }

    #[test]
    fn a_newer_release_is_downloaded_into_staging_and_offered() {
        let (_dir, paths) = install();
        let gh = FakeGh::with(release_json("v0.5.147", &["SessionDeck-v0.5.147.exe", "sessiondeck-desktop-v0.5.147.exe"]), Some(1_000_000));
        let up = updater(&paths, &gh);

        assert_eq!(up.check(false, Instant::now()), CheckOutcome::Staged("v0.5.147".into()));
        assert_eq!(up.staged_tag().as_deref(), Some("v0.5.147"));
        assert!(paths.staging().join("sessiondeck-desktop-v0.5.147.exe").is_file());
        let download = &gh.calls()[1];
        assert_eq!(download[..3], ["release", "download", "v0.5.147"]);
        for (flag, value) in [("--repo", REPO.to_string()), ("--pattern", asset_name("v0.5.147")), ("--dir", paths.staging().to_string_lossy().into_owned())] {
            let at = download.iter().position(|a| a == flag).unwrap_or_else(|| panic!("{flag} is passed"));
            assert_eq!(download[at + 1], value);
        }
        assert!(download.contains(&"--clobber".to_string()));

        assert_eq!(up.check(true, Instant::now()), CheckOutcome::AlreadyStaged("v0.5.147".into()));
        assert_eq!(gh.calls().len(), 3, "staged once: the next check asks and downloads nothing");
    }

    #[test]
    fn a_release_with_only_the_wpf_build_says_so_and_downloads_nothing() {
        let (_dir, paths) = install();
        let gh = FakeGh::with(release_json("v0.5.147", &["SessionDeck-v0.5.147.exe"]), Some(2_000_000));
        let outcome = updater(&paths, &gh).check(true, Instant::now());
        assert_eq!(outcome, CheckOutcome::NoDesktopAsset("v0.5.147".into()));
        assert_eq!(outcome.feedback().0, "Release v0.5.147 has no native desktop build yet");
        assert_eq!(gh.calls().len(), 1);
    }

    #[test]
    fn a_download_too_small_to_be_the_exe_or_missing_is_a_failure_and_nothing_is_offered() {
        let (_dir, paths) = install();
        let tag = "v0.5.147";
        for bytes in [Some(999_999), None] {
            let gh = FakeGh::with(release_json(tag, &[&asset_name(tag)]), bytes);
            let up = updater(&paths, &gh);
            assert!(matches!(up.check(true, Instant::now()), CheckOutcome::Failed(_)), "{bytes:?}");
            assert_eq!(up.staged_tag(), None);
        }
    }

    #[test]
    fn gh_failing_or_answering_nonsense_is_a_failure() {
        let (_dir, paths) = install();
        let failing = FakeGh::with(Err("gh auth login required".into()), None);
        assert_eq!(updater(&paths, &failing).check(true, Instant::now()), CheckOutcome::Failed("gh auth login required".into()));
        let nonsense = FakeGh::with(Ok("<html>".into()), None);
        assert!(matches!(updater(&paths, &nonsense).check(true, Instant::now()), CheckOutcome::Failed(m) if m.starts_with("unreadable release")));
        let tagless = FakeGh::with(release_json("nightly", &[]), None);
        assert!(matches!(updater(&paths, &tagless).check(true, Instant::now()), CheckOutcome::Failed(m) if m.contains("nightly")));
    }

    #[test]
    fn an_unforced_check_inside_five_minutes_of_the_last_is_skipped_even_when_that_one_failed() {
        let (_dir, paths) = install();
        let gh = FakeGh::with(Err("offline".into()), None);
        let up = updater(&paths, &gh);
        let t0 = Instant::now();
        assert!(matches!(up.check(false, t0), CheckOutcome::Failed(_)));
        assert_eq!(up.check(false, t0 + Duration::from_secs(60)), CheckOutcome::Skipped);
        assert!(matches!(up.check(true, t0 + Duration::from_secs(61)), CheckOutcome::Failed(_)), "asked for by hand, it runs");
        assert!(matches!(up.check(false, t0 + Duration::from_secs(61) + MIN_CHECK_GAP), CheckOutcome::Failed(_)));
        assert_eq!(gh.calls().len(), 3);
    }

    #[test]
    fn a_second_check_while_one_runs_does_not_start_another_gh() {
        let (_dir, paths) = install();
        let gh = FakeGh::with(release_json("v0.5.100", &[]), None);
        let (release, gate) = std::sync::mpsc::channel();
        *gh.hold.lock().unwrap() = Some(gate);
        let up = Arc::new(updater(&paths, &gh));
        let first = {
            let up = up.clone();
            std::thread::spawn(move || up.check(true, Instant::now()))
        };
        while gh.calls().is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(up.check(true, Instant::now()), CheckOutcome::InProgress);
        release.send(()).unwrap();
        assert_eq!(first.join().unwrap(), CheckOutcome::UpToDate("0.5.146".into()));
        assert_eq!(gh.calls().len(), 1);
        assert_eq!(up.check(true, Instant::now()), CheckOutcome::UpToDate("0.5.146".into()), "and the next one runs");
    }

    fn staged(paths: &InstallPaths) -> Updater {
        let tag = "v0.5.147";
        let gh = FakeGh::with(release_json(tag, &[&asset_name(tag)]), Some(1_200_000));
        let up = updater(paths, &gh);
        assert_eq!(up.check(true, Instant::now()), CheckOutcome::Staged(tag.into()));
        up
    }

    #[test]
    fn applying_swaps_the_exe_keeps_the_old_one_marks_the_boot_and_launches_the_new_one() {
        let (_dir, paths) = install();
        let up = staged(&paths);
        let mut launched = None;
        assert_eq!(up.apply_staged(|exe| {
            launched = Some(exe.to_path_buf());
            Ok(())
        }), Ok("v0.5.147".into()));

        assert_eq!(launched, Some(paths.exe()));
        assert_eq!(std::fs::metadata(paths.exe()).unwrap().len(), 1_200_000, "the update is in place");
        assert_eq!(std::fs::read(paths.old()).unwrap(), b"running build", "the running build is kept as .old");
        assert!(!paths.staging().join(asset_name("v0.5.147")).exists(), "the staged copy is cleaned up");
        let marker: Marker = serde_json::from_str(&std::fs::read_to_string(paths.marker()).unwrap()).unwrap();
        assert_eq!(marker, Marker { tag: "v0.5.147".into(), old: paths.old().to_string_lossy().into_owned(), boots: 0 });
        assert_eq!(up.staged_tag(), None);
        assert!(up.apply_staged(|_| Ok(())).is_err(), "nothing left to apply");
    }

    #[test]
    fn nothing_staged_or_a_staged_file_gone_applies_nothing_and_leaves_the_exe() {
        let (_dir, paths) = install();
        let gh = FakeGh::with(release_json("v0.5.100", &[]), None);
        assert!(updater(&paths, &gh).apply_staged(|_| panic!("nothing to launch")).is_err());

        let up = staged(&paths);
        std::fs::remove_file(paths.staging().join(asset_name("v0.5.147"))).unwrap();
        assert!(up.apply_staged(|_| panic!("nothing to launch")).is_err());
        assert_eq!(std::fs::read(paths.exe()).unwrap(), b"running build");
        assert!(!paths.old().exists() && !paths.marker().exists());
    }

    #[test]
    fn a_running_build_that_cannot_be_set_aside_is_left_running_and_nothing_is_marked() {
        let (_dir, paths) = install();
        let up = staged(&paths);
        std::fs::create_dir(paths.old()).unwrap();
        std::fs::write(paths.old().join("in-the-way"), b"x").unwrap();
        assert!(up.apply_staged(|_| panic!("nothing to launch")).is_err());
        assert_eq!(std::fs::read(paths.exe()).unwrap(), b"running build");
        assert!(!paths.marker().exists());
        assert_eq!(up.staged_tag().as_deref(), Some("v0.5.147"), "still offered");
    }

    #[cfg(windows)]
    #[test]
    fn a_copy_that_fails_after_the_rename_puts_the_running_build_back() {
        use std::os::windows::fs::OpenOptionsExt;
        let (_dir, paths) = install();
        let up = staged(&paths);
        let staged_exe = paths.staging().join(asset_name("v0.5.147"));
        let _locked = std::fs::OpenOptions::new().read(true).share_mode(0).open(&staged_exe).unwrap();
        assert!(up.apply_staged(|_| panic!("nothing to launch")).is_err());
        assert_eq!(std::fs::read(paths.exe()).unwrap(), b"running build", "the running build has its name back");
        assert!(!paths.old().exists() && !paths.marker().exists());
    }

    #[test]
    fn a_second_boot_whose_exe_cannot_be_set_aside_keeps_it_and_drops_the_marker() {
        let (_dir, paths) = install();
        std::fs::write(paths.old(), b"last good build").unwrap();
        std::fs::create_dir(paths.bad()).unwrap();
        std::fs::write(paths.bad().join("in-the-way"), b"x").unwrap();
        write_marker(&paths, 1);
        assert_eq!(check_rollback(&paths), Rollback::Dropped);
        assert_eq!(std::fs::read(paths.exe()).unwrap(), b"running build");
        assert_eq!(std::fs::read(paths.old()).unwrap(), b"last good build");
    }

    fn write_marker(paths: &InstallPaths, boots: u32) {
        let m = Marker { tag: "v0.5.147".into(), old: paths.old().to_string_lossy().into_owned(), boots };
        std::fs::write(paths.marker(), serde_json::to_string(&m).unwrap()).unwrap();
    }

    #[test]
    fn the_first_boot_after_an_update_gets_its_chance_and_the_second_rolls_back() {
        let (_dir, paths) = install();
        std::fs::write(paths.exe(), b"new build").unwrap();
        std::fs::write(paths.old(), b"last good build").unwrap();
        write_marker(&paths, 0);

        assert_eq!(check_rollback(&paths), Rollback::FirstBoot);
        let m: Marker = serde_json::from_str(&std::fs::read_to_string(paths.marker()).unwrap()).unwrap();
        assert_eq!(m.boots, 1);
        assert_eq!(std::fs::read(paths.exe()).unwrap(), b"new build");

        assert_eq!(check_rollback(&paths), Rollback::Reverted);
        assert_eq!(std::fs::read(paths.exe()).unwrap(), b"last good build");
        assert_eq!(std::fs::read(paths.bad()).unwrap(), b"new build");
        assert!(!paths.old().exists() && !paths.marker().exists());
        assert_eq!(check_rollback(&paths), Rollback::Nothing);
    }

    #[test]
    fn a_confirmed_start_clears_the_marker_and_the_kept_builds() {
        let (_dir, paths) = install();
        std::fs::write(paths.old(), b"old").unwrap();
        std::fs::write(paths.bad(), b"bad").unwrap();
        write_marker(&paths, 1);
        confirm_startup_ok(&paths);
        assert!(!paths.marker().exists() && !paths.old().exists() && !paths.bad().exists());
        assert!(paths.exe().is_file());
        assert_eq!(check_rollback(&paths), Rollback::Nothing);
        confirm_startup_ok(&paths);
    }

    #[test]
    fn a_bad_marker_or_a_second_boot_with_no_old_build_drops_the_marker_and_keeps_the_exe() {
        let (_dir, paths) = install();
        std::fs::write(paths.marker(), "{ not json").unwrap();
        assert_eq!(check_rollback(&paths), Rollback::Dropped);
        assert!(!paths.marker().exists());

        write_marker(&paths, 1);
        assert_eq!(check_rollback(&paths), Rollback::Dropped);
        assert!(!paths.marker().exists());
        assert_eq!(std::fs::read(paths.exe()).unwrap(), b"running build");
    }

    #[test]
    fn the_marker_reads_what_the_wpf_shape_writes() {
        let m: Marker = serde_json::from_str(r#"{"Tag":"v0.5.147","Old":"C:\\x\\sessiondeck-desktop.exe.old","Boots":1}"#).unwrap();
        assert_eq!(m, Marker { tag: "v0.5.147".into(), old: r"C:\x\sessiondeck-desktop.exe.old".into(), boots: 1 });
        assert_eq!(serde_json::from_str::<Marker>("{}").unwrap(), Marker::default());
    }

    #[test]
    fn what_a_check_asked_for_by_hand_says() {
        assert_eq!(CheckOutcome::UpToDate("0.5.146".into()).feedback(), ("Session Deck is up to date (v0.5.146)".into(), false));
        assert_eq!(
            CheckOutcome::Staged("v0.5.147".into()).feedback().0,
            "Update v0.5.147 ready \u{2014} click the titlebar button to restart"
        );
        assert_eq!(CheckOutcome::AlreadyStaged("v0.5.147".into()).feedback(), CheckOutcome::Staged("v0.5.147".into()).feedback());
        assert!(CheckOutcome::NotInstalled.feedback().0.starts_with("Not an installed instance"));
        assert_eq!(CheckOutcome::Failed("offline".into()).feedback(), ("Could not check for updates: offline".into(), true));
        assert_eq!(CheckOutcome::Staged("v1".into()).ready_tag(), Some("v1"));
        assert_eq!(CheckOutcome::UpToDate("v1".into()).ready_tag(), None);
    }

    #[cfg(windows)]
    fn cmd(args: &[&str]) -> (GhCli, Vec<String>) {
        let mut all = vec!["/d".to_string(), "/c".to_string()];
        all.extend(args.iter().map(|a| a.to_string()));
        (GhCli { program: OsString::from("cmd.exe") }, all)
    }

    #[cfg(windows)]
    #[test]
    fn the_runner_reads_output_past_a_pipe_buffer_without_waiting_on_itself() {
        let (runner, args) = cmd(&["for", "/L", "%i", "in", "(1,1,4000)", "do", "@echo", "line", "%i"]);
        let out = runner.run(&args, Duration::from_secs(30)).expect("cmd succeeds");
        assert_eq!(out.lines().count(), 4000);
        assert!(out.len() > 32 * 1024, "more than a pipe holds: {}", out.len());
        assert_eq!(out.lines().last(), Some("line 4000"));
    }

    #[cfg(windows)]
    #[test]
    fn the_runner_reports_a_failure_by_its_first_line_of_stderr() {
        let (runner, args) = cmd(&["echo", "gh:", "not", "logged", "in", "1>&2", "&", "exit", "4"]);
        assert_eq!(runner.run(&args, Duration::from_secs(30)), Err("gh: not logged in".to_string()));
        let (runner, args) = cmd(&["exit", "3"]);
        assert!(runner.run(&args, Duration::from_secs(30)).unwrap_err().contains("exit code: 3"));
    }

    #[cfg(windows)]
    #[test]
    fn the_runner_gives_up_at_its_timeout() {
        let (runner, args) = cmd(&["ping", "-n", "6", "127.0.0.1"]);
        let started = Instant::now();
        let err = runner.run(&args, Duration::from_millis(300)).unwrap_err();
        assert!(err.starts_with("gh took longer than"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(4), "it did not wait for the command: {:?}", started.elapsed());
    }

    #[test]
    fn a_runner_for_a_program_that_is_not_there_says_gh_is_missing() {
        let runner = GhCli { program: OsString::from("sd-no-such-program-7f3a") };
        assert_eq!(runner.run(&[], Duration::from_secs(5)), Err("gh is not installed or not on PATH".to_string()));
        assert_eq!(GhCli::default().program, OsString::from("gh"));
        assert_eq!(CREATE_NO_WINDOW, 0x0800_0000);
    }

    #[test]
    fn this_build_is_the_release_series_the_updater_compares_against() {
        assert_eq!(current_version(), "0.5.146");
        assert!(parse_tag(current_version()).is_some());
    }
}
