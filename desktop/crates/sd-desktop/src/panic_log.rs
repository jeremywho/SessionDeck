use std::backtrace::Backtrace;
use std::fmt::Display;
use std::fs::OpenOptions;
use std::io::Write;
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, SecondsFormat};

const LOG_NAME: &str = "sessiondeck-desktop-error.log";
const ROTATE_AT: u64 = 1024 * 1024;
const PASTE_LOG_NAME: &str = "sessiondeck-desktop-paste.log";
const PASTE_ROTATE_AT: u64 = 256 * 1024;

static INSTALL: Once = Once::new();

/// `%TEMP%\sessiondeck-desktop-error.log`, beside the tray app's `sessiondeck-error.log`.
pub fn log_path() -> PathBuf {
    temp_folder().join(LOG_NAME)
}

/// `%TEMP%\sessiondeck-desktop-paste.log`: how each Ctrl+V was routed and what the clipboard gave, never its text.
pub fn paste_log_path() -> PathBuf {
    temp_folder().join(PASTE_LOG_NAME)
}

fn temp_folder() -> PathBuf {
    std::env::var_os("TEMP").filter(|t| !t.is_empty()).map_or_else(std::env::temp_dir, PathBuf::from)
}

/// Tests never write to `%TEMP%`.
pub(crate) fn trace_paste(detail: &str) {
    #[cfg(not(test))]
    append_with_limit(&paste_log_path(), &format_paste_record(&utc_now(), detail), PASTE_ROTATE_AT);
    #[cfg(test)]
    let _ = detail;
}

pub(crate) fn format_paste_record(at: &str, detail: &str) -> String {
    format!("{at} pid={} {detail}\n", std::process::id())
}

/// One record in [`log_path`] for a failure the deck carried on through. Tests never write to `%TEMP%`.
pub(crate) fn note(detail: &str) {
    #[cfg(not(test))]
    append(&log_path(), &format_note(&utc_now(), detail));
    #[cfg(test)]
    let _ = detail;
}

pub(crate) fn format_note(at: &str, detail: &str) -> String {
    format!("==== sessiondeck-desktop note {at}\nprocess: {}\n{detail}\n\n", std::process::id())
}

/// Records every panic to [`log_path`] before the previous hook runs. A panic inside a GPUI window procedure
/// aborts the process, so this file is the only trace a crash leaves on a machine with no console.
pub fn install() {
    INSTALL.call_once(|| {
        let path = log_path();
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            append(&path, &record_for(info));
            previous(info);
        }));
    });
}

fn record_for(info: &PanicHookInfo<'_>) -> String {
    let thread = std::thread::current();
    let message = info
        .payload_as_str()
        .unwrap_or("<non-string panic payload>");
    let location = info.location().map_or_else(|| "<unknown>".to_string(), |l| format!("{}:{}:{}", l.file(), l.line(), l.column()));
    format_record(&utc_now(), thread.name().unwrap_or("<unnamed>"), message, &location, &Backtrace::force_capture())
}

fn utc_now() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| DateTime::from_timestamp(i64::try_from(d.as_secs()).ok()?, d.subsec_nanos()))
        .map_or_else(|| "<clock unavailable>".to_string(), |t| t.to_rfc3339_opts(SecondsFormat::Millis, true))
}

pub(crate) fn format_record(at: &str, thread: &str, message: &str, location: &str, backtrace: &dyn Display) -> String {
    format!(
        "==== sessiondeck-desktop panic {at}\nprocess: {}\nthread: {thread}\nlocation: {location}\nmessage: {message}\nbacktrace:\n{backtrace}\n\n",
        std::process::id()
    )
}

/// Best effort and never panics: a failure to write is dropped, since the hook has nowhere to report it.
pub(crate) fn append(path: &Path, record: &str) {
    append_with_limit(path, record, ROTATE_AT);
}

pub(crate) fn append_with_limit(path: &Path, record: &str, rotate_at: u64) {
    if std::fs::metadata(path).is_ok_and(|m| m.len() >= rotate_at) {
        let _ = std::fs::rename(path, path.with_extension("log.old"));
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(record.as_bytes());
        let _ = file.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_names_when_where_and_why() {
        let record = format_record("2026-12-19T10:00:00.000Z", "main", "already mutably borrowed: BorrowError", "src/list.rs:776:28", &"frame 0\nframe 1");
        assert!(record.starts_with("==== sessiondeck-desktop panic 2026-12-19T10:00:00.000Z\n"));
        assert!(record.contains(&format!("process: {}\n", std::process::id())));
        assert!(record.contains("thread: main\n"));
        assert!(record.contains("location: src/list.rs:776:28\n"));
        assert!(record.contains("message: already mutably borrowed: BorrowError\n"));
        assert!(record.ends_with("backtrace:\nframe 0\nframe 1\n\n"));
    }

    #[test]
    fn a_note_names_when_which_process_and_what() {
        let note = format_note("2026-12-20T10:00:00.000Z", "list hot keys owned elsewhere: F15,F16");
        assert_eq!(
            note,
            format!("==== sessiondeck-desktop note 2026-12-20T10:00:00.000Z\nprocess: {}\nlist hot keys owned elsewhere: F15,F16\n\n", std::process::id())
        );
    }

    #[test]
    fn records_are_appended_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LOG_NAME);
        append(&path, "first\n");
        append(&path, "second\n");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first\nsecond\n");
    }

    #[test]
    fn a_full_log_is_set_aside_and_a_new_one_started() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LOG_NAME);
        std::fs::write(&path, vec![b'x'; ROTATE_AT as usize]).unwrap();
        append(&path, "fresh\n");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "fresh\n");
        assert_eq!(std::fs::metadata(path.with_extension("log.old")).unwrap().len(), ROTATE_AT);
    }

    #[test]
    fn a_log_that_cannot_be_opened_is_skipped_quietly() {
        let dir = tempfile::tempdir().unwrap();
        append(&dir.path().join("missing").join(LOG_NAME), "lost\n");
    }

    #[test]
    fn the_log_sits_in_the_temp_folder() {
        assert_eq!(log_path().file_name().and_then(|n| n.to_str()), Some(LOG_NAME));
        assert_eq!(paste_log_path().file_name().and_then(|n| n.to_str()), Some(PASTE_LOG_NAME));
        assert_eq!(paste_log_path().parent(), log_path().parent());
        assert!(utc_now().ends_with('Z'));
    }

    #[test]
    fn a_paste_trace_is_one_line_with_when_and_which_process() {
        let line = format_paste_record("2026-12-19T10:00:00.000Z", "key=ctrl-v route=fallback handled=true");
        assert_eq!(line, format!("2026-12-19T10:00:00.000Z pid={} key=ctrl-v route=fallback handled=true\n", std::process::id()));
    }

    #[test]
    fn the_paste_log_is_set_aside_at_its_own_smaller_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(PASTE_LOG_NAME);
        std::fs::write(&path, vec![b'x'; PASTE_ROTATE_AT as usize - 1]).unwrap();
        append_with_limit(&path, "a\n", PASTE_ROTATE_AT);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), PASTE_ROTATE_AT + 1, "under the limit it is appended to");
        append_with_limit(&path, "b\n", PASTE_ROTATE_AT);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "b\n");
        assert_eq!(std::fs::metadata(path.with_extension("log.old")).unwrap().len(), PASTE_ROTATE_AT + 1);
    }
}
