//! How long a turn worked. The link and the chat each keep one from the same messages of Codex. The link also
//! writes it down, for a chat that joins during the turn.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashMap,
    time::{SystemTime, UNIX_EPOCH},
};
use sw8_contract::chat::Item;

/// In the runtime folder of the agent's start, while a turn runs.
pub const FILE: &str = "turn.json";

/// In milliseconds.
#[derive(Serialize, Deserialize, Default)]
pub struct Clock {
    pub turn: String,
    began: u64,
    waited: u64,
    /// Since when Codex waits for the user.
    waiting: Option<u64>,
    thought: Option<u64>,
    /// It did more than to compact the conversation, for which nobody asked the agent.
    worked: bool,
    /// The work of the turn when each open item began, and whether it is a thought.
    open: HashMap<String, (u64, bool)>,
}

impl Clock {
    pub fn start(turn: &str, now: u64) -> Clock {
        Clock { turn: turn.into(), began: now, ..Clock::default() }
    }

    /// The work until now, without the waiting.
    fn work(&self, now: u64) -> u64 {
        let waited = self.waited + self.waiting.map_or(0, |since| now.saturating_sub(since));
        now.saturating_sub(self.began + waited)
    }

    /// The start of the turn plus the waiting, in seconds.
    pub fn moved(&self) -> u64 {
        (self.began + self.waited) / 1000
    }

    pub fn waits(&mut self, waits: bool, now: u64) {
        if !waits {
            self.waited += self.waiting.take().map_or(0, |since| now.saturating_sub(since));
        } else if self.waiting.is_none() {
            self.waiting = Some(now);
        }
    }

    /// An item of Codex began or ended. The seconds that a tool took, once it ended.
    pub fn item(&mut self, it: &Value, ended: bool, now: u64) -> Option<u64> {
        let kind = it["type"].as_str()?;
        self.worked |= !matches!(kind, "contextCompaction" | "reasoning");
        let id = it["id"].as_str()?;
        if !ended {
            self.open.insert(id.into(), (self.work(now), kind == "reasoning"));
            return None;
        }
        let took = self.work(now).saturating_sub(self.open.remove(id)?.0);
        match kind {
            "reasoning" => *self.thought.get_or_insert(0) += took,
            "userMessage" | "agentMessage" | "plan" => return None,
            _ => {}
        }
        // Codex's own time of a command or a call leaves out its approval.
        (kind != "reasoning").then(|| it["durationMs"].as_u64().unwrap_or(took) / 1000)
    }

    /// The last item of the turn, from Codex's end of it.
    pub fn end(mut self, turn: &Value, now: u64) -> Option<Item> {
        // A stop can come while it thinks.
        for (began, _) in self.open.values().filter(|(_, thinks)| *thinks) {
            *self.thought.get_or_insert(0) += self.work(now).saturating_sub(*began);
        }
        self.worked.then(|| Item {
            id: format!("{}/turn", self.turn),
            kind: "turn".into(),
            state: Some(if turn["status"] == "interrupted" { "stopped" } else { "done" }.into()),
            at: now / 1000,
            took: Some(self.work(now) / 1000),
            thought: self.thought.map(|thought| thought / 1000),
            ..Item::default()
        })
    }
}

/// Unix milliseconds.
pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_time_of_a_turn_is_its_work() {
        let mut clock = Clock::start("t", 1_000);
        let item = |kind: &str| json!({ "type": kind, "id": kind });
        assert_eq!(clock.item(&item("reasoning"), false, 2_000), None);
        assert_eq!(clock.item(&item("reasoning"), true, 5_500), None);
        // A command that waits for the user's yes for an hour.
        clock.item(&item("commandExecution"), false, 6_000);
        clock.waits(true, 7_000);
        clock.waits(true, 8_000);
        assert_eq!(clock.moved(), 1);
        clock.waits(false, 3_607_000);
        assert_eq!(clock.moved(), 3_601);
        assert_eq!(clock.item(&item("commandExecution"), true, 3_611_000), Some(5));
        let end = clock.end(&json!({ "status": "interrupted" }), 3_613_000).unwrap();
        assert_eq!((end.took, end.thought, end.at), (Some(12), Some(3), 3_613));
        assert_eq!((end.id.as_str(), end.state.as_deref()), ("t/turn", Some("stopped")));

        // Nobody asked the agent for a compaction.
        let mut clock = Clock::start("t", 0);
        clock.item(&item("contextCompaction"), false, 1_000);
        assert!(clock.end(&json!({ "status": "completed" }), 9_000).is_none());
    }
}
