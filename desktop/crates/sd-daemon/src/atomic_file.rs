//! Crash-safe state file persistence with `.tmp` flush + `.bak` fallback, mirroring `AtomicFile.cs`.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use chrono::Local;

#[derive(Default)]
struct State {
    unreadable: HashSet<String>,
    set_aside: HashSet<String>,
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(State::default()))
}

fn normalize_key(path: &Path) -> (PathBuf, String) {
    let full = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let key = full.to_string_lossy().to_lowercase();
    (full, key)
}

fn bak_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".bak");
    PathBuf::from(os)
}

fn tmp_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".tmp");
    PathBuf::from(os)
}

fn corrupt_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(format!(".corrupt-{}", Local::now().format("%Y%m%d-%H%M%S-%3f")));
    PathBuf::from(os)
}

/// Atomically writes `text` to `path` via `<path>.tmp`, preserving the previous file as `<path>.bak`.
/// Refuses (`false`) if this process previously saw `path` corrupt and could not move it aside.
pub fn write(path: &Path, text: &str) -> bool {
    write_with_hook(path, text, None)
}

pub fn write_with_hook(path: &Path, text: &str, before_swap: Option<&dyn Fn(&Path)>) -> bool {
    let (full, key) = normalize_key(path);
    let _guard = state().lock().unwrap_or_else(|e| e.into_inner());
    if _guard.unreadable.contains(&key) {
        return false;
    }
    if let Some(parent) = full.parent()
        && fs::create_dir_all(parent).is_err()
    {
        return false;
    }
    let tmp = tmp_path(&full);
    {
        let Ok(mut f) = OpenOptions::new().create(true).write(true).truncate(true).open(&tmp) else {
            return false;
        };
        if f.write_all(text.as_bytes()).is_err() || f.sync_all().is_err() {
            return false;
        }
    }
    if let Some(hook) = before_swap {
        hook(&full);
    }
    if full.exists() {
        let bak = bak_path(&full);
        if replace_file(&tmp, &full, &bak).is_err() {
            return false;
        }
    } else if fs::rename(&tmp, &full).is_err() {
        return false;
    }
    true
}

#[cfg(windows)]
fn replace_file(tmp: &Path, dest: &Path, bak: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::{REPLACEFILE_IGNORE_MERGE_ERRORS, ReplaceFileW};
    use windows::core::PCWSTR;

    let to_wide = |p: &Path| -> Vec<u16> {
        p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
    };
    let w_dest = to_wide(dest);
    let w_tmp = to_wide(tmp);
    let w_bak = to_wide(bak);
    // Retry briefly if a concurrent reader has the target open.
    for i in 0..5 {
        let res = unsafe {
            ReplaceFileW(
                PCWSTR(w_dest.as_ptr()),
                PCWSTR(w_tmp.as_ptr()),
                PCWSTR(w_bak.as_ptr()),
                REPLACEFILE_IGNORE_MERGE_ERRORS,
                None,
                None,
            )
        };
        if res.is_ok() {
            return Ok(());
        }
        if i + 1 < 5 {
            std::thread::sleep(Duration::from_millis(20));
        } else {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn replace_file(tmp: &Path, dest: &Path, bak: &Path) -> std::io::Result<()> {
    let _ = fs::copy(dest, bak);
    fs::rename(tmp, dest)
}

/// Reads and parses `path`, moving corrupt files aside to `<path>.corrupt-<stamp>` and falling back to `.bak`.
pub fn read<T>(path: &Path, parse: impl Fn(&str) -> Option<T>) -> Option<T> {
    let (full, key) = normalize_key(path);
    let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
    let bak = bak_path(&full);
    if !full.exists() {
        return if guard.set_aside.contains(&key) {
            try_parse(&bak, &parse)
        } else {
            None
        };
    }
    if let Some(value) = try_parse(&full, &parse) {
        return Some(value);
    }
    let aside = corrupt_path(&full);
    match fs::rename(&full, &aside) {
        Ok(()) => {
            guard.set_aside.insert(key);
        }
        Err(e) => {
            guard.unreadable.insert(key);
            crate::paths::log_error(&format!("atomic_file move aside {}: {e}", full.display()));
        }
    }
    try_parse(&bak, &parse)
}

/// Opens `path` with shared read/write/delete access on Windows so concurrent atomic replaces never fail.
pub fn read_shared_string(path: &Path) -> std::io::Result<String> {
    #[cfg(windows)]
    let mut f = {
        use std::os::windows::fs::OpenOptionsExt;
        OpenOptions::new().read(true).share_mode(0x0000_0001 | 0x0000_0002 | 0x0000_0004).open(path)?
    };
    #[cfg(not(windows))]
    let mut f = std::fs::File::open(path)?;
    let mut s = String::new();
    f.read_to_string(&mut s)?;
    Ok(s)
}

fn try_parse<T>(file: &Path, parse: &impl Fn(&str) -> Option<T>) -> Option<T> {
    for i in 0..5 {
        if !file.exists() {
            return None;
        }
        match read_shared_string(file) {
            Ok(text) => return parse(&text),
            Err(_) if i + 1 < 5 => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => return None,
        }
    }
    None
}
