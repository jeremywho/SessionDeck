//! Persisted chat conversation names matching `Host/ChatNames.cs`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

pub const LONGEST: usize = 200;

pub trait ChatNameStore: Send + Sync {
    fn of(&self, session: &str) -> String;
    fn set(&mut self, session: &str, name: &str) -> bool;
}

#[derive(Default)]
pub struct MemoryChatNames {
    names: HashMap<String, String>,
}

impl ChatNameStore for MemoryChatNames {
    fn of(&self, session: &str) -> String {
        self.names.get(session).cloned().unwrap_or_default()
    }

    fn set(&mut self, session: &str, name: &str) -> bool {
        self.names.insert(session.to_string(), name.to_string());
        true
    }
}

pub struct FileChatNames {
    dir: PathBuf,
    provider: String,
}

impl FileChatNames {
    pub fn new(data_dir: impl AsRef<Path>, provider: impl Into<String>) -> Self {
        Self { dir: data_dir.as_ref().join("chat-names"), provider: provider.into() }
    }

    pub fn path_of(&self, session: &str) -> PathBuf {
        let mut hasher = Sha256::new();
        hasher.update(self.provider.as_bytes());
        hasher.update(b"\n");
        hasher.update(session.as_bytes());
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(32);
        for b in &digest[..16] {
            use std::fmt::Write;
            let _ = write!(&mut hex, "{b:02x}");
        }
        self.dir.join(format!("{hex}.txt"))
    }
}

impl ChatNameStore for FileChatNames {
    fn of(&self, session: &str) -> String {
        if session.is_empty() {
            return String::new();
        }
        let path = self.path_of(session);
        std::fs::read_to_string(path).map(|s| clean(&s)).unwrap_or_default()
    }

    fn set(&mut self, session: &str, name: &str) -> bool {
        if session.is_empty() {
            return false;
        }
        if std::fs::create_dir_all(&self.dir).is_err() {
            return false;
        }
        let path = self.path_of(session);
        let temp = PathBuf::from(format!("{}.{}.tmp", path.display(), std::process::id()));
        if std::fs::write(&temp, name.as_bytes()).is_err() {
            return false;
        }
        if std::fs::rename(&temp, &path).is_err() {
            let _ = std::fs::remove_file(&path);
            if std::fs::rename(&temp, &path).is_err() {
                let _ = std::fs::remove_file(&temp);
                return false;
            }
        }
        true
    }
}

/// Cleans a conversation name: single line, collapsed whitespace, max `LONGEST` UTF-16 code units.
pub fn clean(name: &str) -> String {
    let mut out = String::with_capacity(name.len().min(LONGEST));
    let mut utf16_len = 0usize;
    let mut space = false;
    for c in name.chars() {
        if c.is_whitespace() || c.is_control() {
            space = utf16_len > 0;
            continue;
        }
        let char_units = c.len_utf16();
        let need = usize::from(space) + char_units;
        if utf16_len + need > LONGEST {
            break;
        }
        if space {
            out.push(' ');
            utf16_len += 1;
            space = false;
        }
        out.push(c);
        utf16_len += char_units;
    }
    out
}
