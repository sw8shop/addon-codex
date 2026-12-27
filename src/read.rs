//! `read`: the chat of an agent that does not run, from the file of its conversation in the project.

use crate::{chat, kept, link, search, server::Server, tools::Tools};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::path::Path;
use sw8_contract::{
    agent::{Items, Read},
    chat::Item,
};

/// sw8shop takes 1 MiB.
const MOST_BYTES: usize = 900 * 1024;

pub fn read(asked: &Read) -> Result<Items> {
    let conversations = asked.data.join("conversations");
    let file = conversations.join(format!("{}.jsonl", asked.session));
    if let Err(e) = kept::open(&file) {
        if !kept::missing(&e) {
            return Err(e);
        }
        bail!("The file of this Codex conversation is gone: {}", file.display());
    }
    let thread = thread(&mut Server::start()?, &asked.session, &file)?;
    let turns = thread["turns"].as_array().context("Codex gave no messages")?;
    let ids: Vec<&str> = turns.iter().filter_map(|turn| turn["id"].as_str()).collect();
    let mut tools = Tools::of(&conversations, &asked.session).read(&ids);
    let mut answers = search::answers(&file, &ids);
    let all = turns.iter().flat_map(|turn| {
        let id = turn["id"].as_str().unwrap_or_default();
        chat::whole(turn, tools.remove(id).unwrap_or_default(), &answers.remove(id).unwrap_or_default())
    });
    let from = chat::From::new(asked.before.as_deref(), asked.around.as_deref(), asked.after.as_deref());
    window(all.collect(), from, asked.count as usize, MOST_BYTES)
}

fn thread(server: &mut Server, id: &str, file: &Path) -> Result<Value> {
    // Codex finds a conversation by its id only where it was open before, and in a copied project it finds the
    // other copy.
    if let Ok(read) = server.call("thread/read", json!({ "threadId": id, "includeTurns": true }))? {
        let found = read["thread"]["path"].as_str().and_then(|path| Path::new(path).canonicalize().ok());
        if found.is_some() && found == file.canonicalize().ok() {
            return Ok(read["thread"].clone());
        }
    }
    // A fork that Codex keeps only in memory, for as long as this server runs. It starts the user's MCP servers
    // too, so it comes second.
    let fork = json!({ "threadId": id, "path": file, "ephemeral": true, "cwd": file.parent() });
    let fork = server.call("thread/fork", fork)?.context("Codex cannot read this conversation")?;
    Ok(fork["thread"].clone())
}

/// The items that were asked for, oldest first, as many of them as fit.
fn window(mut all: Vec<Item>, from: chat::From, count: usize, most: usize) -> Result<Items> {
    use chat::From;
    let find =
        |id| all.iter().position(|item| item.id == id).context("This conversation has no such message");
    let length = all.len();
    // The places to take, the most wanted first.
    let wanted: Vec<usize> = match from {
        From::Newest => (0..length).rev().take(count).collect(),
        From::Before(id) => (0..find(id)?).rev().take(count).collect(),
        From::After(id) => (find(id)? + 1..length).take(count).collect(),
        From::Around(id) => {
            let at = find(id)?;
            let outward = (1..=length).flat_map(|far| [at.checked_sub(far), Some(at + far)]);
            std::iter::once(at).chain(outward.flatten().filter(|at| *at < length)).take(count).collect()
        }
    };
    let (mut bytes, mut taken) = (0, Vec::new());
    for at in wanted {
        let item = &mut all[at];
        let mut size = serde_json::to_vec(item)?.len();
        if !taken.is_empty() && bytes + size > most {
            break;
        }
        while size > most && item.text.len() > 100 {
            item.text = link::cut(&item.text, item.text.len() / 2);
            size = serde_json::to_vec(item)?.len();
        }
        bytes += size + 1;
        taken.push(at);
    }
    let (Some(&first), Some(&last)) = (taken.iter().min(), taken.iter().max()) else {
        // Nothing before the first one, or nothing after the last.
        let later = matches!(from, From::After(_)) && count == 0;
        return Ok(Items { items: Vec::new(), more: matches!(from, From::After(_)), later });
    };
    let later = matches!(from, From::Around(_) | From::After(_)) && last + 1 < length;
    Ok(Items { items: all.drain(first..=last).collect(), more: first > 0, later })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_has_the_newest_messages_that_fit() {
        let all = || {
            let texts = ["a".into(), "b".repeat(600), "c".into(), "d".repeat(5000)];
            texts.iter().enumerate().map(|(at, text)| chat::notice(&at.to_string(), text)).collect::<Vec<_>>()
        };
        let read = |before, count| {
            let read = window(all(), chat::From::new(before, None, None), count, 1000).unwrap();
            assert!(serde_json::to_vec(&read.items).unwrap().len() <= 1002);
            (read.items.into_iter().map(|item| item.id).collect::<Vec<_>>().concat(), read.more)
        };
        assert_eq!(read(None, 50), ("23".into(), true));
        assert_eq!(read(Some("3"), 1), ("2".into(), true));
        assert_eq!(read(Some("3"), 50), ("012".into(), false));
        assert_eq!(read(Some("0"), 50), (String::new(), false));
        assert!(window(all(), chat::From::Before("9"), 1, 1000).is_err());
    }
}
