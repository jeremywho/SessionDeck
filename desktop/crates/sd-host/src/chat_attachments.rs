//! PDF attachment persistence and reference formatting matching `Host/ChatAttachments.cs`.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use base64::Engine;
use chrono::Utc;
use regex::Regex;
use uuid::Uuid;

pub const MAX_BYTES: usize = 25 * 1024 * 1024;
const RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);

fn reference_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\[Attached PDF: (?P<name>.+?) -> (?P<path>.+)\]$").expect("valid regex"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedDocument {
    pub name: String,
    pub path: String,
    pub base64_length: usize,
}

pub fn default_directory() -> PathBuf {
    std::env::temp_dir().join("sessiondeck-attachments")
}

pub fn save_pdf(title: Option<&str>, base64_data: &str, root_dir: Option<&Path>) -> Option<SavedDocument> {
    if base64_data.trim().is_empty() {
        return None;
    }
    if (base64_data.len() as u64) * 3 / 4 > (MAX_BYTES as u64) + 4 {
        return None;
    }
    let compact: String = base64_data.chars().filter(|c| !c.is_whitespace()).collect();
    let bytes = base64::engine::general_purpose::STANDARD.decode(&compact).ok()?;
    if bytes.is_empty() || bytes.len() > MAX_BYTES {
        return None;
    }

    let name = safe_pdf_name(title);
    let root = match root_dir {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => default_directory(),
    };
    prune_old(&root);
    let stamp = format!("{}-{}", Utc::now().format("%Y%m%d-%H%M%S"), Uuid::new_v4().simple());
    let folder = root.join(&stamp[..24.min(stamp.len())]);
    std::fs::create_dir_all(&folder).ok()?;
    let full_path = folder.join(&name);
    std::fs::write(&full_path, &bytes).ok()?;
    Some(SavedDocument { name, path: full_path.to_string_lossy().into_owned(), base64_length: base64_data.len() })
}

pub fn safe_pdf_name(title: Option<&str>) -> String {
    let mut raw = title.unwrap_or("").trim();
    if let Some(pos) = raw.rfind(['/', '\\']) {
        raw = &raw[pos + 1..];
    }
    let cleaned: String = raw
        .chars()
        .filter(|&c| {
            !c.is_control()
                && !matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' | '[' | ']')
        })
        .collect();
    let mut cleaned = cleaned.trim_matches([' ', '.']).to_string();
    if cleaned.is_empty() {
        cleaned = "attachment.pdf".to_string();
    }
    if !cleaned.to_ascii_lowercase().ends_with(".pdf") {
        cleaned.push_str(".pdf");
    }
    if cleaned.chars().count() > 100 {
        let prefix: String = cleaned.chars().take(96).collect();
        cleaned = format!("{}.pdf", prefix.trim_end_matches([' ', '.']));
    }
    cleaned
}

pub fn format_reference(name: &str, path: &str) -> String {
    format!("[Attached PDF: {name} -> {path}]")
}

pub fn extract_references(text: &str) -> (String, Vec<String>) {
    let mut docs = Vec::new();
    if text.is_empty() || !text.contains("[Attached PDF:") {
        return (text.to_string(), docs);
    }
    let re = reference_regex();
    let mut kept = Vec::new();
    for raw_line in text.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some(caps) = re.captures(line.trim())
            && let Some(m) = caps.name("name")
        {
            docs.push(m.as_str().to_string());
            continue;
        }
        kept.push(line);
    }
    if docs.is_empty() {
        return (text.to_string(), docs);
    }
    (kept.join("\n").trim().to_string(), docs)
}

fn prune_old(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let Some(cutoff) = SystemTime::now().checked_sub(RETENTION) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let created = entry.metadata().and_then(|m| m.created().or_else(|_| m.modified())).ok();
        if created.is_some_and(|t| t < cutoff) {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}
