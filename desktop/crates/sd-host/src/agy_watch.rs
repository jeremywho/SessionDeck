//! Watches what the subagents of the open Antigravity conversation write to disk, a look at a time
//! (`Host/AgyWatch.cs`).
//!
//! The protocol says a subagent was started and nothing after that; the agent writes each of the
//! subagent's steps to the subagent's own transcript as it happens (measured, 1.5.13: a step is on
//! disk within a second of being made, whole, and never rewritten). A subagent's file says `ALIVE`
//! long after its process is gone, so only the ones that appear while this process is watching are
//! followed. The swarm the conversation coordinates is read on the same looks; its posts are told
//! of from the first look on.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};

use crate::agy_disk::{AgyDisk, AgyStep, AgySubagent};
use crate::agy_swarm::{AgySwarmNews, AgySwarmReader};

/// What a subagent has written since it was last looked at: the steps, and what its file says of it now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgySubagentNews {
    pub subagent: AgySubagent,
    pub steps: Vec<AgyStep>,
}

/// What the subagents of a conversation, and the swarm it coordinates, have done since the last look.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgyNews {
    pub conversation: String,
    pub subagents: Vec<AgySubagentNews>,
    pub swarm: Option<AgySwarmNews>,
}

pub struct AgyWatch {
    disk: AgyDisk,
    conversation: String,
    before: HashSet<String>,
    read: HashMap<String, u64>,
    state: HashMap<String, String>,
    swarm: Option<AgySwarmReader>,
}

impl AgyWatch {
    pub fn new(disk: AgyDisk) -> Self {
        Self { disk, conversation: String::new(), before: HashSet::new(), read: HashMap::new(), state: HashMap::new(), swarm: None }
    }

    /// What is new since the last look at this conversation; none when nothing is.
    pub fn look(&mut self, conversation: &str, now: DateTime<Utc>) -> Option<AgyNews> {
        if !AgyDisk::is_conversation(conversation) {
            return None;
        }
        let subagents = self.disk.subagents(conversation);
        if conversation != self.conversation {
            self.conversation = conversation.to_string();
            self.before.clear();
            self.read.clear();
            self.state.clear();
            self.before.extend(subagents.iter().map(|s| s.id.clone()));
            let mut reader = AgySwarmReader::new(self.disk.clone(), conversation);
            let first = reader.read(now);
            self.swarm = Some(reader);
            return first.map(|swarm| AgyNews { conversation: conversation.to_string(), subagents: Vec::new(), swarm: Some(swarm) });
        }
        let mut news = Vec::new();
        for subagent in subagents {
            if self.before.contains(&subagent.id) {
                continue;
            }
            let known = self.read.contains_key(&subagent.id);
            let mut read = self.read.get(&subagent.id).copied().unwrap_or(0);
            let steps = self.disk.since(&subagent.id, &mut read);
            self.read.insert(subagent.id.clone(), read);
            let changed = self.state.get(&subagent.id) != Some(&subagent.state);
            self.state.insert(subagent.id.clone(), subagent.state.clone());
            if !known || changed || !steps.is_empty() {
                news.push(AgySubagentNews { subagent, steps });
            }
        }
        let swarm = self.swarm.as_mut().and_then(|r| r.read(now));
        if news.is_empty() && swarm.is_none() {
            return None;
        }
        Some(AgyNews { conversation: conversation.to_string(), subagents: news, swarm })
    }
}
