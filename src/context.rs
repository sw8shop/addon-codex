//! How full the context of the conversation is, and the line of a compaction. The link and the chat each keep one
//! from the same messages of Codex.

use crate::kept;
use serde_json::Value;
use std::{
    collections::HashSet,
    io::{Read, Seek, SeekFrom},
    path::Path,
};
use sw8_contract::chat::Item;

/// In the runtime folder of the agent's start: who asked for the compaction that runs, for the link's line.
pub const BY: &str = "compact.by";
/// Enough for the last lines of a conversation that count.
const TAIL: u64 = 1024 * 1024;

/// The commands and subagents that run, by their ids. They go on after their turn.
#[derive(Default)]
pub struct Background {
    running: HashSet<String>,
    subagents: HashSet<String>,
}

impl Background {
    pub fn open(&self) -> bool {
        !self.running.is_empty()
    }

    pub fn runs(&mut self, id: &str, runs: bool) {
        if runs {
            self.running.insert(id.into());
        } else {
            self.running.remove(id);
        }
    }

    /// From an `item/started` or `item/completed` of the conversation.
    pub fn item(&mut self, method: &str, item: &Value) {
        if item["type"] == "commandExecution"
            && let Some(id) = item["id"].as_str()
        {
            self.runs(id, method == "item/started");
        }
        if item["type"] == "subAgentActivity"
            && let Some(id) = item["agentThreadId"].as_str()
        {
            match item["kind"].as_str() {
                Some("started") => self.subagent(id, true),
                Some("completed" | "interrupted") => self.runs(id, false),
                _ => {}
            }
        }
    }

    pub fn subagent(&mut self, id: &str, active: bool) {
        self.subagents.insert(id.into());
        self.runs(id, active);
    }

    /// From a `thread/status/changed` of another conversation: one of a subagent counts.
    pub fn status(&mut self, params: &Value) {
        if let Some(id) = params["threadId"].as_str().filter(|id| self.subagents.contains(*id)) {
            self.runs(id, params["status"]["type"] == "active");
        }
    }
}

#[derive(Default)]
pub struct Tokens {
    pub now: Option<u64>,
    /// When the compaction that runs began.
    before: Option<u64>,
}

impl Tokens {
    /// From a `thread/tokenUsage/updated`.
    pub fn usage(&mut self, params: &Value) {
        if let Some(tokens) = params["tokenUsage"]["last"]["totalTokens"].as_u64() {
            self.now = Some(tokens);
        }
    }

    pub fn began(&mut self) {
        self.before = self.now;
    }

    /// The numbers of the compaction that ended. Codex counts anew before it ends.
    pub fn ended(&mut self) -> (Option<u64>, Option<u64>) {
        let before = self.before.take();
        (before, self.now.filter(|_| before.is_some()))
    }
}

/// The notice of a compaction, in place of Codex's own one, which has no numbers.
pub fn notice(mut item: Item, numbers: (Option<u64>, Option<u64>), by: Option<&str>) -> Item {
    let short = |tokens: u64| match tokens {
        1000.. => format!("{}k", (tokens + 500) / 1000),
        _ => tokens.to_string(),
    };
    item.text = match numbers {
        (Some(before), Some(after)) => {
            format!("Compacted from {} to {} tokens", short(before), short(after))
        }
        _ => "Codex compacted the conversation".into(),
    };
    if let Some(by) = by {
        item.text += &format!(", by {by}");
    }
    item
}

/// The tokens in the context after the last answer in the file of a conversation, and its Unix seconds.
pub fn last(conversation: &Path) -> (Option<u64>, Option<u64>) {
    let read = || -> anyhow::Result<String> {
        let mut file = kept::open(conversation)?;
        let length = file.metadata()?.len();
        file.seek(SeekFrom::Start(length.saturating_sub(TAIL)))?;
        let mut tail = Vec::new();
        file.read_to_end(&mut tail)?;
        Ok(String::from_utf8_lossy(&tail).into_owned())
    };
    let tail = read().unwrap_or_default();
    let found = tail.lines().rev().filter(|line| line.contains("\"token_count\"")).find_map(|line| {
        let line: Value = serde_json::from_str(line).ok()?;
        let tokens = line["payload"]["info"]["last_token_usage"]["total_tokens"].as_u64()?;
        Some((tokens, line["timestamp"].as_str().and_then(seconds)))
    });
    found.map_or((None, None), |(tokens, at)| (Some(tokens), at))
}

/// Unix seconds of a time as Codex writes it, such as `2026-12-25T11:51:17.032Z`.
pub fn seconds(time: &str) -> Option<u64> {
    let part = |from: usize, to: usize| time.get(from..to)?.parse::<u64>().ok();
    let (year, month, day) = (part(0, 4)?, part(5, 7)?, part(8, 10)?);
    // Days since 1970, with the year counted from March.
    let year = year - u64::from(month <= 2);
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let days = year * 365 + year / 4 - year / 100 + year / 400 + of_year - 719_468;
    Some(days * 86_400 + part(11, 13)? * 3600 + part(14, 16)? * 60 + part(17, 19)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_compaction_has_its_numbers() {
        assert_eq!(seconds("2026-03-01T00:00:01.5Z"), Some(1_772_323_201));
        let mut tokens = Tokens::default();
        tokens.usage(&serde_json::json!({ "tokenUsage": { "last": { "totalTokens": 180_400 } } }));
        tokens.began();
        tokens.usage(&serde_json::json!({ "tokenUsage": { "last": { "totalTokens": 900 } } }));
        let item = notice(Item::default(), tokens.ended(), Some("amy"));
        assert_eq!(item.text, "Compacted from 180k to 900 tokens, by amy");
    }
}
