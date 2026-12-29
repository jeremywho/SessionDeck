//! Standard data paths, per-data-dir mutex names, and append-only diagnostic logs.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::Local;
use sha2::{Digest, Sha256};

pub fn data_dir() -> PathBuf {
    if let Ok(d) = std::env::var("SD_DATA_DIR")
        && !d.is_empty()
    {
        return PathBuf::from(d);
    }
    if let Ok(appdata) = std::env::var("APPDATA")
        && !appdata.is_empty()
    {
        return PathBuf::from(appdata).join("SessionDeck");
    }
    std::env::temp_dir().join("SessionDeck")
}

pub fn hosts_dir() -> PathBuf {
    data_dir().join("hosts")
}

pub fn hibernated_chat_dir() -> PathBuf {
    data_dir().join("hibernated-chat")
}

pub fn settings_path() -> PathBuf {
    data_dir().join("settings.json")
}

pub fn gateway_record_path() -> PathBuf {
    data_dir().join("gateway.json")
}

pub fn gateway_log_path() -> PathBuf {
    std::env::temp_dir().join("sessiondeck-gateway.log")
}

pub fn perf_log_path() -> PathBuf {
    std::env::temp_dir().join("sessiondeck-perf.log")
}

pub fn error_log_path() -> PathBuf {
    std::env::temp_dir().join("sessiondeck-error.log")
}

pub fn user_home() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn local_app_data() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| user_home().join("AppData").join("Local"))
}

pub fn mutex_name_for(base: &str) -> String {
    match std::env::var("SD_DATA_DIR") {
        Ok(d) if !d.is_empty() => mutex_name_for_dir(base, Path::new(&d)),
        _ => base.to_string(),
    }
}

pub fn mutex_name_for_dir(base: &str, dir: &Path) -> String {
    let full = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
    let upper = full.to_string_lossy().to_uppercase();
    let digest = Sha256::digest(upper.as_bytes());
    let mut hex = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02X}");
    }
    format!("{base}_{hex}")
}

pub fn instance_mutex_name() -> String {
    mutex_name_for("SessionDeck_SingleInstance")
}

pub fn gateway_mutex_name() -> String {
    format!("{}_Gateway", instance_mutex_name())
}

pub fn wpf_deck_mutex_name() -> String {
    mutex_name_for("SessionDeck_WpfDeck")
}

pub fn native_deck_mutex_name() -> String {
    mutex_name_for("SessionDeckDesktop_SingleInstance")
}

pub fn resume_mutex_name() -> String {
    mutex_name_for("SessionDeck_Resume")
}

pub fn log_gateway(line: &str) {
    append_log(&gateway_log_path(), line);
}

pub fn log_perf(line: &str) {
    append_log(&perf_log_path(), line);
}

pub fn log_error(line: &str) {
    append_log(&error_log_path(), line);
}

fn append_log(path: &Path, line: &str) {
    let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) else {
        return;
    };
    let ts = Local::now().to_rfc3339();
    let _ = writeln!(f, "{ts} [{}] {line}", std::process::id());
}
