//! Reports, once per burst, that Claude Code's credentials file was rewritten, which in practice
//! means the signed-in account changed (`CredentialsWatcher.cs`). The file is replaced by rename, so
//! every kind of event counts; the debounce lets the sibling `~/.claude.json` patch land first.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use notify::{RecommendedWatcher, RecursiveMode, Watcher};

pub const DEFAULT_DEBOUNCE: Duration = Duration::from_secs(1);

type Handler = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct State {
    pending: bool,
    disposed: bool,
    generation: u64,
}

struct Shared {
    state: Mutex<State>,
    handlers: Mutex<Vec<Handler>>,
    debounce: Duration,
}

pub struct CredentialsWatcher {
    dir: PathBuf,
    name: String,
    shared: Arc<Shared>,
    watcher: Mutex<Option<RecommendedWatcher>>,
}

impl CredentialsWatcher {
    pub fn new(path: &Path, debounce: Option<Duration>) -> Self {
        Self {
            dir: path.parent().map(Path::to_path_buf).unwrap_or_default(),
            name: path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            shared: Arc::new(Shared { state: Mutex::new(State::default()), handlers: Mutex::new(Vec::new()), debounce: debounce.unwrap_or(DEFAULT_DEBOUNCE) }),
            watcher: Mutex::new(None),
        }
    }

    /// Raised on a thread of its own, once per burst.
    pub fn on_changed(&self, handler: impl Fn() + Send + Sync + 'static) {
        self.shared.handlers.lock().unwrap_or_else(|e| e.into_inner()).push(Arc::new(handler));
    }

    /// Starts watching; false when there is nothing to watch (no `~/.claude` yet) or the OS refused,
    /// which costs only the immediate refresh.
    pub fn start(&self) -> bool {
        if self.name.is_empty() || !self.dir.is_dir() {
            return false;
        }
        let shared = self.shared.clone();
        let name = self.name.clone();
        let handler = move |res: notify::Result<notify::Event>| {
            let Ok(event) = res else { return };
            if event.kind.is_access() {
                return;
            }
            let ours = event.paths.iter().any(|p| p.file_name().is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(&name)));
            if ours {
                poke_shared(&shared);
            }
        };
        let Ok(mut watcher) = notify::recommended_watcher(handler) else { return false };
        if watcher.watch(&self.dir, RecursiveMode::NonRecursive).is_err() {
            return false;
        }
        *self.watcher.lock().unwrap_or_else(|e| e.into_inner()) = Some(watcher);
        true
    }

    /// The first change opens a window; everything inside it is the same report, because the
    /// handler re-reads current state rather than replaying events.
    pub fn poke(&self) {
        poke_shared(&self.shared);
    }

    pub fn dispose(&self) {
        self.shared.state.lock().unwrap_or_else(|e| e.into_inner()).disposed = true;
        self.watcher.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}

impl Drop for CredentialsWatcher {
    fn drop(&mut self) {
        self.dispose();
    }
}

fn poke_shared(shared: &Arc<Shared>) {
    let generation = {
        let mut s = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.disposed || s.pending {
            return;
        }
        s.pending = true;
        s.generation += 1;
        s.generation
    };
    let shared = shared.clone();
    std::thread::spawn(move || {
        std::thread::sleep(shared.debounce);
        {
            let mut s = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if s.disposed || s.generation != generation {
                return;
            }
            s.pending = false;
        }
        let handlers: Vec<Handler> = shared.handlers.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for h in handlers {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| h()));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::time::Instant;

    const DEBOUNCE: Duration = Duration::from_millis(150);

    fn settle(count: &AtomicI32, want: i32, timeout: Duration) -> i32 {
        let end = Instant::now() + timeout;
        while Instant::now() < end && count.load(Ordering::SeqCst) < want {
            std::thread::sleep(Duration::from_millis(15));
        }
        std::thread::sleep(DEBOUNCE * 3);
        count.load(Ordering::SeqCst)
    }

    fn counted(w: &CredentialsWatcher) -> Arc<AtomicI32> {
        let fired = Arc::new(AtomicI32::new(0));
        let f = fired.clone();
        w.on_changed(move || {
            f.fetch_add(1, Ordering::SeqCst);
        });
        fired
    }

    fn unstarted() -> CredentialsWatcher {
        CredentialsWatcher::new(&std::env::temp_dir().join(".credentials.json"), Some(DEBOUNCE))
    }

    #[test]
    fn a_burst_of_changes_reports_a_single_switch() {
        let w = unstarted();
        let fired = counted(&w);
        for _ in 0..20 {
            w.poke();
        }
        assert_eq!(1, settle(&fired, 1, Duration::from_secs(5)));
    }

    #[test]
    fn a_later_change_reports_again() {
        let w = unstarted();
        let fired = counted(&w);
        w.poke();
        assert_eq!(1, settle(&fired, 1, Duration::from_secs(5)));
        w.poke();
        assert_eq!(2, settle(&fired, 2, Duration::from_secs(5)));
    }

    #[test]
    fn replacing_the_file_by_rename_reports_a_switch() {
        let dir = tempfile::tempdir().unwrap();
        let creds = dir.path().join(".credentials.json");
        std::fs::write(&creds, r#"{ "claudeAiOauth": { "accessToken": "old" } }"#).unwrap();
        let w = CredentialsWatcher::new(&creds, Some(DEBOUNCE));
        let fired = counted(&w);
        assert!(w.start());
        let tmp = dir.path().join(".credentials.json.tmp");
        std::fs::write(&tmp, r#"{ "claudeAiOauth": { "accessToken": "new" } }"#).unwrap();
        std::fs::rename(&tmp, &creds).unwrap();
        assert_eq!(1, settle(&fired, 1, Duration::from_secs(5)));
    }

    #[test]
    fn a_write_to_a_neighbouring_file_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let creds = dir.path().join(".credentials.json");
        std::fs::write(&creds, "{}").unwrap();
        let w = CredentialsWatcher::new(&creds, Some(DEBOUNCE));
        let fired = counted(&w);
        assert!(w.start());
        std::fs::write(dir.path().join("settings.json"), r#"{ "theme": "dark" }"#).unwrap();
        assert_eq!(0, settle(&fired, 1, Duration::from_millis(1200)));
    }

    #[test]
    fn a_missing_directory_declines_instead_of_throwing() {
        let missing = std::env::temp_dir().join(format!("csm-no-such-dir-{}", uuid::Uuid::new_v4())).join(".credentials.json");
        assert!(!CredentialsWatcher::new(&missing, Some(DEBOUNCE)).start());
    }

    #[test]
    fn disposing_cancels_a_pending_report() {
        let w = unstarted();
        let fired = counted(&w);
        w.poke();
        w.dispose();
        std::thread::sleep(DEBOUNCE * 4);
        assert_eq!(0, fired.load(Ordering::SeqCst));
    }
}
