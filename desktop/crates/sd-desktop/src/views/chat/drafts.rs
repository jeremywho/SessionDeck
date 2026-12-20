use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// What is kept on disk: the newest drafts that fit both limits.
pub(super) const MOST_DRAFTS: usize = 200;
pub(super) const MOST_BYTES: usize = 512 * 1024;
const QUIET: Duration = Duration::from_millis(750);
const FILE_NAME: &str = "chat-drafts.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Draft {
    pub text: String,
    pub at: i64,
}

#[derive(Serialize)]
struct FileOut<'a> {
    drafts: HashMap<&'a str, &'a Draft>,
}

#[derive(Deserialize)]
struct FileIn {
    #[serde(default)]
    drafts: HashMap<String, Draft>,
}

/// The newest drafts, as many as fit in `most` entries and `budget` bytes of the file; one too large on its own is
/// left out and older ones still go in.
pub(super) fn keep_newest(drafts: &HashMap<String, Draft>, most: usize, budget: usize) -> HashMap<String, Draft> {
    let mut newest: Vec<(&String, &Draft)> = drafts.iter().filter(|(_, d)| !d.text.is_empty()).collect();
    newest.sort_by(|a, b| b.1.at.cmp(&a.1.at).then_with(|| a.0.cmp(b.0)));
    let envelope = br#"{"drafts":{}}"#.len();
    let mut used = envelope;
    let mut kept = HashMap::new();
    for (key, draft) in newest {
        if kept.len() == most {
            break;
        }
        let size = serde_json::to_string(key).map_or(usize::MAX, |s| s.len()) + serde_json::to_string(draft).map_or(usize::MAX, |s| s.len()) + 2;
        if used.saturating_add(size) > budget {
            continue;
        }
        used += size;
        kept.insert(key.clone(), draft.clone());
    }
    kept
}

pub(super) fn encode(drafts: &HashMap<String, Draft>) -> Vec<u8> {
    let kept = keep_newest(drafts, MOST_DRAFTS, MOST_BYTES);
    let out = FileOut { drafts: kept.iter().map(|(k, d)| (k.as_str(), d)).collect() };
    serde_json::to_vec(&out).unwrap_or_default()
}

/// A file that does not read is no drafts, never an error: the box just starts empty.
pub(super) fn decode(bytes: &[u8]) -> HashMap<String, Draft> {
    let drafts = serde_json::from_slice::<FileIn>(bytes).map(|f| f.drafts).unwrap_or_default();
    keep_newest(&drafts, MOST_DRAFTS, MOST_BYTES)
}

/// Written beside the file and renamed over it, so a reader never sees half of one.
pub(super) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut temp = path.as_os_str().to_owned();
    temp.push(".tmp");
    let temp = PathBuf::from(temp);
    {
        let mut file = std::fs::File::create(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    std::fs::rename(&temp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&temp);
    })
}

/// Waits for a change, then for `quiet` with none, then writes once; a closed channel writes what is owed and stops.
pub(super) fn debounce(changes: Receiver<()>, quiet: Duration, mut write: impl FnMut()) {
    while changes.recv().is_ok() {
        loop {
            match changes.recv_timeout(quiet) {
                Ok(()) => continue,
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => {
                    write();
                    return;
                }
            }
        }
        write();
    }
}

pub(super) struct Store {
    drafts: HashMap<String, Draft>,
    owed: bool,
}

impl Store {
    pub(super) fn open(path: Option<&Path>) -> Self {
        let drafts = path.and_then(|p| std::fs::read(p).ok()).map(|b| decode(&b)).unwrap_or_default();
        Store { drafts, owed: false }
    }

    pub(super) fn get(&self, key: &str) -> Option<String> {
        self.drafts.get(key).map(|d| d.text.clone())
    }

    /// Whether anything changed, so an unchanged box writes nothing.
    pub(super) fn set(&mut self, key: &str, text: &str, at: i64) -> bool {
        let changed = if text.is_empty() {
            self.drafts.remove(key).is_some()
        } else if self.drafts.get(key).is_some_and(|d| d.text == text) {
            false
        } else {
            self.drafts.insert(key.to_string(), Draft { text: text.to_string(), at });
            true
        };
        self.owed |= changed;
        changed
    }

    pub(super) fn snapshot(&self) -> Vec<u8> {
        encode(&self.drafts)
    }

    /// The file's bytes when a change has not been written yet, counting it written; `None` when nothing is owed.
    pub(super) fn take_owed(&mut self) -> Option<Vec<u8>> {
        std::mem::take(&mut self.owed).then(|| self.snapshot())
    }
}

/// Writes what the store owes. Both writers (the quiet timer's thread and a flush at quit) take `turn` first, so the
/// bytes taken later are always written later; a failed write is owed again.
pub(super) fn write_owed(store: &Mutex<Store>, turn: &Mutex<()>, path: &Path) {
    let _turn = turn.lock();
    let Some(bytes) = store.lock().ok().and_then(|mut s| s.take_owed()) else { return };
    if write_atomic(path, &bytes).is_err()
        && let Ok(mut s) = store.lock()
    {
        s.owed = true;
    }
}

/// `%LOCALAPPDATA%\SessionDeck\chat-drafts.json`, or under `SD_DATA_DIR` for an isolated deck. Tests keep drafts in
/// memory only, so no test reads or writes the machine's own.
fn file_path() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    if let Some(dir) = std::env::var_os("SD_DATA_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir).join(FILE_NAME));
    }
    std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()).map(|d| PathBuf::from(d).join("SessionDeck").join(FILE_NAME))
}

static PATH: LazyLock<Option<PathBuf>> = LazyLock::new(file_path);
static STORE: LazyLock<Mutex<Store>> = LazyLock::new(|| Mutex::new(Store::open(PATH.as_deref())));
static TURN: Mutex<()> = Mutex::new(());
static WRITER: LazyLock<Option<Mutex<Sender<()>>>> = LazyLock::new(|| {
    let path = PATH.clone()?;
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("chat-drafts".into())
        .spawn(move || {
            debounce(rx, QUIET, || write_owed(&STORE, &TURN, &path))
        })
        .ok()?;
    Some(Mutex::new(tx))
});

pub(super) fn get(key: &str) -> Option<String> {
    STORE.lock().ok().and_then(|s| s.get(key))
}

/// Writes now whatever the quiet timer has not written yet, so a quit inside `QUIET` of the last key loses nothing.
pub(super) fn flush() {
    if let Some(path) = PATH.as_deref() {
        write_owed(&STORE, &TURN, path);
    }
}

pub(super) fn keep(key: &str, text: &str) {
    let changed = STORE.lock().is_ok_and(|mut s| s.set(key, text, super::now_ms()));
    if changed && let Some(writer) = WRITER.as_ref() && let Ok(tx) = writer.lock() {
        let _ = tx.send(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(text: &str, at: i64) -> Draft {
        Draft { text: text.into(), at }
    }

    #[test]
    fn a_draft_is_kept_until_the_box_is_emptied_and_only_a_change_counts() {
        let mut store = Store::open(None);
        assert!(store.set("session:a", "half a thought", 1));
        assert!(!store.set("session:a", "half a thought", 2), "the same words again change nothing");
        assert_eq!(store.get("session:a").as_deref(), Some("half a thought"));
        assert!(store.set("session:a", "", 3));
        assert_eq!(store.get("session:a"), None);
        assert!(!store.set("session:a", "", 4), "nothing to remove");
    }

    #[test]
    fn drafts_survive_a_restart_through_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deep").join(FILE_NAME);
        let mut store = Store::open(Some(&path));
        store.set("session:a", "first line\nsecond \"quoted\" line", 10);
        store.set("host:h1", "unsaved", 11);
        write_atomic(&path, &store.snapshot()).unwrap();
        let back = Store::open(Some(&path));
        assert_eq!(back.get("session:a").as_deref(), Some("first line\nsecond \"quoted\" line"));
        assert_eq!(back.get("host:h1").as_deref(), Some("unsaved"));
    }

    #[test]
    fn the_file_is_replaced_whole_and_leaves_nothing_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        write_atomic(&path, b"{\"drafts\":{}}").unwrap();
        write_atomic(&path, b"second").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, vec![std::ffi::OsString::from(FILE_NAME)], "no temporary file is left");
    }

    #[test]
    fn a_flush_writes_only_what_is_owed_and_a_failed_write_stays_owed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let turn = Mutex::new(());
        let store = Mutex::new(Store::open(Some(&path)));
        write_owed(&store, &turn, &path);
        assert!(!path.exists(), "a store opened and left alone writes nothing");

        store.lock().unwrap().set("session:a", "typed just before quitting", 1);
        write_owed(&store, &turn, &path);
        assert_eq!(Store::open(Some(&path)).get("session:a").as_deref(), Some("typed just before quitting"));

        std::fs::remove_file(&path).unwrap();
        write_owed(&store, &turn, &path);
        assert!(!path.exists(), "written once, nothing is owed: the timer firing after a flush writes nothing");

        store.lock().unwrap().set("session:a", "", 2);
        let blocked = dir.path().join("not-a-folder");
        std::fs::write(&blocked, b"x").unwrap();
        write_owed(&store, &turn, &blocked.join(FILE_NAME));
        assert!(store.lock().unwrap().owed, "a write that failed is tried again");
        write_owed(&store, &turn, &path);
        assert_eq!(Store::open(Some(&path)).get("session:a"), None, "the emptied box reaches the file");
    }

    #[test]
    fn a_file_that_does_not_read_is_no_drafts() {
        assert!(decode(b"").is_empty());
        assert!(decode(b"{not json").is_empty());
        assert!(decode(b"[1,2,3]").is_empty());
        assert!(decode(br#"{"drafts":{"k":{"text":"","at":1}}}"#).is_empty(), "an empty draft is not kept");
        assert_eq!(decode(br#"{"drafts":{"k":{"text":"x","at":1}},"later":true}"#).len(), 1, "control: a good file reads");
    }

    #[test]
    fn the_file_keeps_the_two_hundred_newest() {
        let drafts: HashMap<String, Draft> = (0..250).map(|i| (format!("session:{i:03}"), draft("x", i))).collect();
        let kept = keep_newest(&drafts, MOST_DRAFTS, MOST_BYTES);
        assert_eq!(kept.len(), 200);
        assert!(kept.contains_key("session:249") && kept.contains_key("session:050"));
        assert!(!kept.contains_key("session:049"), "the oldest go first");
    }

    #[test]
    fn the_file_stays_under_half_a_megabyte_and_a_huge_draft_does_not_push_out_the_rest() {
        let big = "y".repeat(100 * 1024);
        let mut drafts: HashMap<String, Draft> = (0..8).map(|i| (format!("session:{i}"), draft(&big, i))).collect();
        drafts.insert("session:huge".into(), draft(&"z".repeat(MOST_BYTES), 100));
        let bytes = encode(&drafts);
        assert!(bytes.len() <= MOST_BYTES, "{} bytes", bytes.len());
        let back = decode(&bytes);
        assert!(!back.contains_key("session:huge"), "too large on its own");
        assert_eq!(back.len(), 5, "the newest five of 100 KB fit");
        assert!(back.contains_key("session:7") && back.contains_key("session:3") && !back.contains_key("session:2"));
    }

    #[test]
    fn a_burst_of_changes_is_one_write_and_a_closed_channel_writes_what_is_owed() {
        let (tx, rx) = mpsc::channel();
        for _ in 0..5 {
            tx.send(()).unwrap();
        }
        drop(tx);
        let mut writes = 0;
        debounce(rx, Duration::from_millis(20), || writes += 1);
        assert_eq!(writes, 1);

        let (tx, rx) = mpsc::channel();
        let sender = std::thread::spawn(move || {
            tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(120));
            tx.send(()).unwrap();
        });
        let mut writes = 0;
        debounce(rx, Duration::from_millis(20), || writes += 1);
        sender.join().unwrap();
        assert_eq!(writes, 2, "changes apart by more than the quiet are two writes");
    }

    #[test]
    fn tests_never_touch_the_machines_own_file() {
        assert_eq!(file_path(), None);
        assert!(WRITER.is_none());
    }
}
