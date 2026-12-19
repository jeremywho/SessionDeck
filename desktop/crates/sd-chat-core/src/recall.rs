//! What Up and Down bring back into the message box, as a terminal's history does.

#[derive(Debug, Clone, Default)]
pub struct Recall {
    list: Vec<String>,
    at: Option<usize>,
    draft: String,
}

impl Recall {
    pub fn new() -> Self {
        Self::default()
    }

    /// The conversation's earlier messages, oldest first.
    pub fn seed<I, S>(&mut self, texts: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.list.clear();
        for t in texts {
            self.push(t.as_ref());
        }
    }

    /// Something sent from here (commands too); the same message twice in a row is kept once. Ends any recall.
    pub fn push(&mut self, text: &str) {
        let t = text.trim();
        if !t.is_empty() && self.list.last().map(String::as_str) != Some(t) {
            self.list.push(t.to_string());
        }
        self.at = None;
    }

    /// The message before the one shown; `current` is kept for the way back. `None` when there is none.
    pub fn older(&mut self, current: &str) -> Option<&str> {
        if self.list.is_empty() || self.at == Some(0) {
            return None;
        }
        let next = match self.at {
            None => {
                self.draft = current.to_string();
                self.list.len() - 1
            }
            Some(at) => at - 1,
        };
        self.at = Some(next);
        Some(&self.list[next])
    }

    /// The message after the one shown; past the newest, what was being typed. `None` when nothing was recalled.
    pub fn newer(&mut self) -> Option<&str> {
        let at = self.at? + 1;
        if at < self.list.len() {
            self.at = Some(at);
            return Some(&self.list[at]);
        }
        self.at = None;
        Some(&self.draft)
    }

    pub fn entries(&self) -> &[String] {
        &self.list
    }

    pub fn is_recalling(&self) -> bool {
        self.at.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn up_brings_back_earlier_messages_down_returns_and_past_the_newest_gives_back_the_draft() {
        let mut r = Recall::new();
        assert_eq!(r.older("typing"), None);
        assert_eq!(r.newer(), None);
        r.seed(["first", "  second  ", "", "second", "third"]);
        assert_eq!(r.entries(), ["first", "second", "third"]);
        assert_eq!(r.older("half typed"), Some("third"));
        assert_eq!(r.older("third"), Some("second"));
        assert_eq!(r.older("second"), Some("first"));
        assert_eq!(r.older("first"), None);
        assert_eq!(r.newer(), Some("second"));
        assert_eq!(r.newer(), Some("third"));
        assert_eq!(r.newer(), Some("half typed"));
        assert_eq!(r.newer(), None);
        r.older("");
        r.push("/rename ship it");
        r.push("/rename ship it");
        assert_eq!(&r.entries()[r.entries().len() - 2..], ["third", "/rename ship it"]);
        assert_eq!(r.older(""), Some("/rename ship it"));
        r.push("   ");
        assert!(!r.is_recalling());
        assert_eq!(r.older(""), Some("/rename ship it"));
    }
}
