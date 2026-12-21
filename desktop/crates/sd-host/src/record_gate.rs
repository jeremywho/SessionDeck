//! Host record writes (`Host/RecordGate.cs`).

use std::path::{Path, PathBuf};
use std::time::Duration;

pub const DEFAULT_ATTEMPTS: usize = 8;
pub const DEFAULT_WAIT_MS: u64 = 15;

/// Whether a serialized record differs from the last one written, remembering it when it does.
pub fn changed(json: &str, last_written: &mut Option<String>) -> bool {
    if last_written.as_deref() == Some(json) {
        return false;
    }
    *last_written = Some(json.to_string());
    true
}

/// Puts the record in place of the one on disk. A reader that has the file open without sharing
/// delete makes the replace fail for a moment, so it is tried again. False when it could not be
/// written at all: the caller must then not count it as written, or the change is never seen.
pub fn write(path: &Path, json: &str, attempts: usize, wait_ms: u64) -> bool {
    let tmp = tmp_path(path);
    for i in 0..attempts {
        let attempt = std::fs::write(&tmp, json).and_then(|()| std::fs::rename(&tmp, path));
        if attempt.is_ok() {
            return true;
        }
        if i + 1 < attempts {
            std::thread::sleep(Duration::from_millis(wait_ms));
        }
    }
    false
}

pub fn write_default(path: &Path, json: &str) -> bool {
    write(path, json, DEFAULT_ATTEMPTS, DEFAULT_WAIT_MS)
}

fn tmp_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(".tmp");
    PathBuf::from(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_is_written_only_when_its_content_changed() {
        let mut last = None;
        assert!(changed("{\"a\":1}", &mut last));
        assert!(!changed("{\"a\":1}", &mut last));
        assert!(!changed("{\"a\":1}", &mut last));
        assert!(changed("{\"a\":2}", &mut last));
        assert_eq!(last.as_deref(), Some("{\"a\":2}"));
    }

    #[test]
    fn the_temporary_file_sits_beside_the_record() {
        assert_eq!(
            tmp_path(Path::new(r"C:\hosts\h1.json")),
            PathBuf::from(r"C:\hosts\h1.json.tmp")
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_record_is_written_past_a_reader_that_has_the_file_open_and_says_so_when_it_cannot_be() {
        use std::io::Read;
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h.json");
        assert!(write_default(&path, "{\"n\":1}"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"n\":1}");

        let mut reader = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&path)
            .unwrap();
        assert!(!write(&path, "{\"n\":2}", 2, 5));
        let mut held = String::new();
        reader.read_to_string(&mut held).unwrap();
        assert_eq!(held, "{\"n\":1}");

        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            drop(reader);
        });
        assert!(write(&path, "{\"n\":3}", 200, 5));
        release.join().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"n\":3}");
    }
}
