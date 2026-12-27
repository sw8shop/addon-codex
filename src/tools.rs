//! What the agent did, such as its commands, and how long it worked, beside its conversation. Codex keeps most
//! of it out of a legacy conversation, so without this file the chat would lose it at the next start.

use crate::kept;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
};
use sw8_contract::chat::Item;

pub struct Tools(PathBuf);

/// The place of an item after all others of its turn, such as the turn itself.
pub const END: usize = usize::MAX;

#[derive(Serialize, Deserialize)]
struct Line {
    turn: String,
    /// The messages of the turn that came before it: Codex gives them new ids in the history.
    before: usize,
    item: Item,
}

impl Tools {
    pub fn of(conversations: &Path, id: &str) -> Tools {
        Tools(conversations.join(format!("{id}.tools")))
    }

    pub fn file(&self) -> &Path {
        &self.0
    }

    /// The items of all turns.
    pub fn all(&self) -> Vec<Item> {
        let Ok(file) = kept::open(&self.0) else { return Vec::new() };
        let lines = BufReader::new(file).lines().map_while(Result::ok);
        lines.filter_map(|line| serde_json::from_str::<Line>(&line).ok()).map(|line| line.item).collect()
    }

    pub fn line(turn: &str, before: usize, item: Item) -> Result<Vec<u8>> {
        let mut line = serde_json::to_vec(&Line { turn: turn.into(), before, item })?;
        line.push(b'\n');
        Ok(line)
    }

    pub fn add(&self, turn: &str, before: usize, item: Item) -> Result<()> {
        kept::append(&self.0, &Tools::line(turn, before, item)?)
    }

    /// Those of these turns, in their order.
    pub fn read(&self, turns: &[&str]) -> HashMap<String, Vec<(usize, Item)>> {
        let mut found = HashMap::<String, Vec<(usize, Item)>>::new();
        let Ok(file) = kept::open(&self.0) else { return found };
        for line in BufReader::new(file).lines().map_while(Result::ok) {
            // The turn comes first in a line, so the outputs of other turns are not parsed.
            let turn = line.strip_prefix("{\"turn\":\"").and_then(|rest| rest.split('"').next());
            if !turn.is_some_and(|turn| turns.contains(&turn)) {
                continue;
            }
            let Ok(line) = serde_json::from_str::<Line>(&line) else { continue };
            found.entry(line.turn).or_default().push((line.before, line.item));
        }
        for tools in found.values_mut() {
            // They are written as they end, and shown where they began.
            tools.sort_by_key(|(before, _)| *before);
        }
        found
    }
}
