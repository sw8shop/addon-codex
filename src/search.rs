//! The file of a conversation in the project, read as it is.

use crate::{chat, context, is_id, kept, tools::Tools};
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    io::{BufRead, BufReader},
    path::Path,
};
use sw8_contract::{
    chat::Item,
    search::{Found, Hit, Problem, Search, matched},
};

/// The hits in the conversations, newest first. Only files are read.
pub fn search(asked: &Search) -> Found {
    let conversations = asked.data.join("conversations");
    let (mut hits, mut problems) = (Vec::new(), Vec::new());
    for session in &asked.sessions {
        let session = &session.session;
        let items = match items(&conversations, session, asked.tools) {
            Ok(items) => items,
            Err(e) => {
                problems.push(Problem { session: session.clone(), text: format!("{e:#}") });
                continue;
            }
        };
        let mut seen = HashSet::new();
        // Newest first, so that the sort keeps the order of messages of the same second.
        for item in items.into_iter().rev() {
            if let Some(text) = matched(&item, &asked.text, asked.tools)
                && seen.insert(item.id.clone())
            {
                hits.push(Hit {
                    session: session.clone(),
                    item: item.id,
                    kind: item.kind,
                    at: item.at,
                    text,
                });
            }
        }
    }
    hits.sort_by_key(|hit| std::cmp::Reverse(hit.at));
    let more = hits.len().saturating_sub(asked.count as usize) as u32;
    hits.truncate(asked.count as usize);
    Found { hits, more, problems }
}

/// The messages of a conversation with the ids that the chat gives them, and its tools if they are asked for.
fn items(conversations: &Path, session: &str, tools: bool) -> Result<Vec<Item>> {
    // An id names files: a path in it could read anything.
    if !is_id(session) {
        bail!("{session:?} is not an id of a Codex conversation");
    }
    let file = kept::open(&conversations.join(format!("{session}.jsonl")))?;
    let (mut items, mut turn, mut typed) = (Vec::new(), String::new(), 0);
    for line in BufReader::new(file).lines() {
        let line = line?;
        // Most lines are none of these, and are not parsed.
        if !["\"task_started\"", "\"user_message\"", "\"role\":\"assistant\""]
            .iter()
            .any(|k| line.contains(k))
        {
            continue;
        }
        let Ok(line) = serde_json::from_str::<Value>(&line) else { continue };
        let at = line["timestamp"].as_str().and_then(context::seconds).unwrap_or_default();
        let payload = &line["payload"];
        match (line["type"].as_str(), payload["type"].as_str()) {
            (Some("event_msg"), Some("task_started")) => {
                (turn, typed) = (payload["turn_id"].as_str().unwrap_or_default().into(), 0);
            }
            (Some("event_msg"), Some("user_message")) => {
                for (client, text, marks) in said(payload) {
                    let entry = json!({ "type": "userMessage", "id": "", "clientId": client,
                        "content": [{ "type": "text", "text": text, "text_elements": marks }] });
                    let Some(mut item) = chat::item(&turn, &entry) else { continue };
                    if client.is_none() {
                        typed += 1;
                        item.id = chat::typed_id(&turn, typed);
                    }
                    item.at = at;
                    items.push(item);
                }
            }
            (Some("response_item"), Some("message")) if payload["role"] == "assistant" => {
                let parts = payload["content"].as_array().into_iter().flatten();
                let text: Vec<&str> = parts.filter_map(|part| part["text"].as_str()).collect();
                let id = format!("{turn}/{}", payload["id"].as_str().unwrap_or_default());
                items.push(Item { id, kind: "agent".into(), text: text.join(""), at, ..Item::default() });
            }
            _ => {}
        }
    }
    if tools {
        items.extend(Tools::of(conversations, session).all());
    }
    Ok(items)
}

/// The messages of a line that Codex wrote for one of its user's: each one's id, text and marks.
fn said(payload: &Value) -> Vec<(Option<String>, String, Value)> {
    let message = payload["message"].as_str().unwrap_or_default();
    let client = payload["client_id"].as_str().map(String::from);
    match chat::together(client.as_deref().unwrap_or_default()) {
        Some(ids) => {
            let mut from = 0;
            let each = ids.into_iter().map(|(id, _, bytes)| {
                let text = message.get(from..from + bytes).unwrap_or_default().to_string();
                from += bytes;
                (Some(id), text, Value::Null)
            });
            each.collect()
        }
        None => vec![(client, message.into(), payload["text_elements"].clone())],
    }
}

/// The ids that the running chat had for the agent's messages of these turns, in order. Codex's history of a
/// stored conversation numbers them anew, and only the file keeps them.
pub fn answers(conversation: &Path, turns: &[&str]) -> HashMap<String, Vec<String>> {
    let mut found = HashMap::<String, Vec<String>>::new();
    let Ok(file) = kept::open(conversation) else { return found };
    let mut turn = String::new();
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        // Most lines are neither, and are not parsed.
        if !line.contains("\"task_started\"") && !line.contains("\"role\":\"assistant\"") {
            continue;
        }
        let Ok(line) = serde_json::from_str::<Value>(&line) else { continue };
        let payload = &line["payload"];
        if line["type"] == "event_msg" && payload["type"] == "task_started" {
            turn = payload["turn_id"].as_str().unwrap_or_default().into();
        } else if line["type"] == "response_item"
            && payload["role"] == "assistant"
            && turns.contains(&turn.as_str())
        {
            found.entry(turn.clone()).or_default().push(payload["id"].as_str().unwrap_or_default().into());
        }
    }
    found
}
