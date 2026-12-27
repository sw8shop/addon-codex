//! `history` and `import`: the conversations that Codex keeps outside sw8shop. A copy goes into the project
//! in the legacy form, the one that Codex forks from a file (see `begin` in link.rs). The original is only read.

use crate::{kept, link, server::Server, tools::Tools};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{BufRead, BufReader, BufWriter, ErrorKind, Read, Write},
    path::{Path, PathBuf},
};
use sw8_contract::agent::{Conversation, History, Import, Imported, Kept};

/// sw8shop takes 1 MiB, so the oldest ones of a very long list stay out.
const MOST_BYTES: usize = 900 * 1024;

pub fn history(asked: &History) -> Result<Kept> {
    let real = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let folder = real(&asked.folder);
    let mut server = Server::start()?;
    let (mut conversations, mut bytes, mut cursor) = (Vec::new(), 0, Value::Null);
    loop {
        // Codex leaves out subagents, `codex exec` and archived ones. Its own filter takes only exact folders.
        let page = server.call(
            "thread/list",
            json!({ "limit": 100, "sortKey": "updated_at", "useStateDbOnly": true, "cursor": cursor }),
        )??;
        for thread in page["data"].as_array().into_iter().flatten() {
            let Some(found) = conversation(thread) else { continue };
            if !real(&found.folder).starts_with(&folder) {
                continue;
            }
            bytes += serde_json::to_vec(&found)?.len() + 1;
            if bytes > MOST_BYTES {
                return Ok(Kept { conversations });
            }
            conversations.push(found);
        }
        cursor = page["nextCursor"].clone();
        if cursor.is_null() {
            return Ok(Kept { conversations });
        }
    }
}

/// `None` for an empty one, and for one that is in a sw8shop project.
fn conversation(thread: &Value) -> Option<Conversation> {
    let path = Path::new(thread["path"].as_str()?);
    let mut parts = path.components().map(|part| part.as_os_str());
    if parts.any(|part| part == ".sw8shop") {
        return None;
    }
    let text = |key: &str| thread[key].as_str().filter(|text| !text.trim().is_empty());
    let title = text("name").or(text("preview"))?.split_whitespace().collect::<Vec<_>>().join(" ");
    let id = text("id")?.to_string();
    Some(Conversation {
        title: title.chars().take(200).collect(),
        model: text("model").map(String::from),
        effort: text("reasoningEffort").map(String::from),
        folder: text("cwd")?.into(),
        updated: thread["updatedAt"].as_u64()?,
        bytes: fs::metadata(path).ok()?.len(),
        running: running(&id),
        id,
    })
}

/// Each Codex program locks a file for a conversation that it has open.
fn running(id: &str) -> Option<bool> {
    match File::open(link::home()?.join("thread-writer-locks").join(format!("{id}.lock"))) {
        Ok(lock) => match lock.try_lock_shared() {
            Ok(()) => Some(false),
            Err(fs::TryLockError::WouldBlock) => Some(true),
            Err(fs::TryLockError::Error(_)) => None,
        },
        Err(e) => (e.kind() == ErrorKind::NotFound).then_some(false),
    }
}

pub fn import(asked: &Import) -> Result<Imported> {
    let id = &asked.session;
    if !crate::is_id(id) {
        bail!("{id:?} is not an id of a Codex conversation");
    }
    let read = Server::start()?
        .call("thread/read", json!({ "threadId": id }))?
        .with_context(|| format!("Codex cannot read the conversation {id}"))?;
    let thread = &read["thread"];
    let conversation =
        conversation(thread).context("This Codex conversation is empty or in a project already")?;
    let parts = parts(Path::new(thread["path"].as_str().context("Codex names no file")?))?;

    let conversations = asked.data.join("conversations");
    kept::make(&conversations)?;
    let to = conversations.join(format!("{id}.jsonl"));
    let written = kept::replace(&to, |out| {
        kept::replace(Tools::of(&conversations, id).file(), |tools| write(&parts, out, tools))?;
        // It knows no name in sw8shop yet, so its first start tells it who it is.
        kept::replace(&conversations.join(format!("{id}.name")), |_| Ok(()))
    });
    written.context("The conversation could not be copied")?;
    Ok(Imported { conversation })
}

/// The files of a conversation with the bytes that count, the oldest first. A fork has only its own part and
/// names its place in the file of its parent.
fn parts(file: &Path) -> Result<Vec<(PathBuf, u64)>> {
    let mut parts = vec![(plain(file)?, u64::MAX)];
    loop {
        let mut first = String::new();
        BufReader::new(File::open(&parts[0].0)?).read_line(&mut first)?;
        let first: Value = serde_json::from_str(&first).context("Codex's file has no beginning")?;
        let base = &first["payload"]["history_base"];
        let (Some(id), Some(end)) = (base["thread_id"].as_str(), base["end_byte_offset"].as_u64()) else {
            return Ok(parts);
        };
        let home = link::home().context("no home folder")?;
        let parent = ["sessions", "archived_sessions"].iter().find_map(|kept| find(&home.join(kept), id));
        let parent = parent.with_context(|| {
            format!("This conversation is a fork, and the file of the one that it continues, {id}, is gone")
        })?;
        // Two files that name each other would never end.
        if parts.iter().any(|(known, _)| *known == parent) {
            bail!("Codex's files of this conversation name each other");
        }
        parts.insert(0, (plain(&parent)?, end));
    }
}

fn plain(file: &Path) -> Result<PathBuf> {
    if file.extension().is_some_and(|extension| extension == "zst") || !file.exists() {
        bail!(
            "This Codex conversation cannot be imported: Codex compressed or moved its file {}",
            file.display()
        );
    }
    Ok(file.to_path_buf())
}

fn find(folder: &Path, id: &str) -> Option<PathBuf> {
    let ends = [format!("{id}.jsonl"), format!("{id}.jsonl.zst")];
    fs::read_dir(folder).ok()?.flatten().find_map(|entry| {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            return find(&entry.path(), id);
        }
        let name = entry.file_name().into_string().ok()?;
        ends.iter().any(|end| name.ends_with(end.as_str())).then(|| entry.path())
    })
}

/// Line by line: a conversation can be larger than the memory that it may take.
fn write(parts: &[(PathBuf, u64)], out: &mut File, tools: &mut File) -> Result<()> {
    let (mut out, mut tools) = (BufWriter::new(out), BufWriter::new(tools));
    // The newest part says what the conversation is.
    let mut head = String::new();
    BufReader::new(File::open(&parts[parts.len() - 1].0)?).read_line(&mut head)?;
    let mut meta: Value = serde_json::from_str(&head)?;
    let paginated = meta["payload"]["history_mode"] == "paginated";
    if paginated {
        meta["payload"]["history_mode"] = "legacy".into();
        for key in ["history_base", "forked_from_ordinal_exclusive", "subagent_history_start_ordinal"] {
            meta["payload"].as_object_mut().context("Codex's file has no beginning")?.remove(key);
        }
        meta.as_object_mut().context("Codex's file has no beginning")?.remove("ordinal");
        writeln!(out, "{meta}")?;
    }
    let mut before = HashMap::<String, usize>::new();
    for (part, end) in parts {
        let mut lines = BufReader::new(File::open(part)?.take(*end));
        let mut line = String::new();
        while lines.read_line(&mut line)? > 0 {
            // A Codex that runs may be in the middle of its last line.
            if !line.ends_with('\n') {
                break;
            }
            if paginated {
                let mut value: Value =
                    serde_json::from_str(&line).context("Codex's file has a broken line")?;
                if keep(&mut value, &mut before, &mut tools)? {
                    writeln!(out, "{value}")?;
                }
            } else {
                out.write_all(line.as_bytes())?;
            }
            line.clear();
        }
    }
    tools.flush()?;
    out.into_inner().map_err(|e| e.into_error())?.sync_all()?;
    Ok(())
}

/// Makes a paginated line a legacy one. The messages become the events that legacy shows. What the agent
/// did, which legacy does not show, goes into the tools.
fn keep(line: &mut Value, before: &mut HashMap<String, usize>, tools: &mut impl Write) -> Result<bool> {
    if line["type"] == "session_meta" || line["type"] == "realtime_item" {
        return Ok(false);
    }
    line.as_object_mut().context("Codex's file has a broken line")?.remove("ordinal");
    if line["type"] != "event_msg" || line["payload"]["type"] != "item_completed" {
        return Ok(true);
    }
    let payload = &line["payload"];
    let item = &payload["item"];
    let turn = payload["turn_id"].as_str().unwrap_or_default().to_string();
    let content = || item["content"].as_array().into_iter().flatten();
    let all = |key: &str| content().filter_map(|part| part[key].as_str()).collect::<Vec<_>>();
    let event = match item["type"].as_str() {
        Some("UserMessage") => json!({ "type": "user_message", "client_id": item["client_id"],
            "message": all("text").concat(), "images": all("image_url"), "local_images": all("path"), "text_elements": [] }),
        Some("AgentMessage") => {
            json!({ "type": "agent_message", "message": all("text").concat(), "phase": item["phase"] })
        }
        // Legacy keeps it as it is.
        Some("Plan") => return Ok(true),
        _ => {
            if let Some(shown) = shown(payload).and_then(|shown| crate::chat::item(&turn, &shown)) {
                let before = before.get(&turn).copied().unwrap_or_default();
                tools.write_all(&Tools::line(&turn, before, shown)?)?;
            }
            return Ok(false);
        }
    };
    *before.entry(turn).or_default() += 1;
    line["payload"] = event;
    Ok(true)
}

/// An item of Codex's file in the form of its app-server, as far as the chat shows it.
fn shown(payload: &Value) -> Option<Value> {
    let mut item = payload["item"].clone();
    let kind = match item["type"].as_str()? {
        // Codex's extensions own these; the field says which one it is.
        "Extension" if item["query"].is_string() => "webSearch".to_string(),
        "Extension" if item["saved_path"].is_string() => "imageGeneration".to_string(),
        kind => crate::plan::with_first(kind, str::to_lowercase),
    };
    item["type"] = kind.as_str().into();
    item["startedAtMs"] = payload["started_at_ms"].clone();
    if item["startedAtMs"].is_null() {
        item["startedAtMs"] = payload["completed_at_ms"].clone();
    }
    if item["status"] == "in_progress" {
        item["status"] = "inProgress".into();
    }
    match kind.as_str() {
        "commandExecution" => {
            let words = item["command"].as_array().into_iter().flatten().filter_map(Value::as_str);
            item["command"] = words.collect::<Vec<_>>().join(" ").into();
            let actions = item["parsed_cmd"].as_array().into_iter().flatten();
            item["commandActions"] = actions.map(|action| json!({ "command": action["cmd"] })).collect();
            item["aggregatedOutput"] = item["aggregated_output"].clone();
            item["exitCode"] = item["exit_code"].clone();
        }
        "fileChange" => {
            let changes = item["changes"].as_object().into_iter().flatten().map(|(path, change)| {
                let diff = change["unified_diff"].as_str().or(change["content"].as_str());
                json!({ "path": path, "diff": diff })
            });
            item["changes"] = changes.collect();
        }
        "imageView" => {
            let path = item["path"].as_str().unwrap_or_default();
            item["path"] = path.strip_prefix("file://").map_or_else(|| path.into(), unescaped).into();
        }
        "imageGeneration" => item["savedPath"] = item["saved_path"].clone(),
        _ => {}
    }
    Some(item)
}

/// The path of a file address, where `%C3%BC` stands for `ü`.
fn unescaped(address: &str) -> String {
    let (mut path, mut rest) = (Vec::new(), address.as_bytes());
    while let [first, after @ ..] = rest {
        let escaped = after
            .get(..2)
            .filter(|two| *first == b'%' && two[0] != b'+')
            .and_then(|two| str::from_utf8(two).ok());
        match escaped.and_then(|two| u8::from_str_radix(two, 16).ok()) {
            Some(byte) => (path.push(byte), rest = &after[2..]),
            None => (path.push(*first), rest = after),
        };
    }
    String::from_utf8_lossy(&path).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn odd_words_and_addresses_of_codex() {
        assert_eq!(["", "öko", "low"].map(crate::plan::effort_name), ["", "Öko", "Low"]);
        let kind = |kind: &str| shown(&json!({ "item": { "type": kind } })).unwrap()["type"].clone();
        assert_eq!(["", "Übung", "FileChange"].map(kind), ["", "übung", "fileChange"]);
        let path = |path: &str| {
            shown(&json!({ "item": { "type": "ImageView", "path": path } })).unwrap()["path"].clone()
        };
        assert_eq!(path("file:///a%20b/%C3%BC%25.png"), "/a b/ü%.png");
        assert_eq!(path("file:///100%/%zz%4"), "/100%/%zz%4");
        assert_eq!(path("/a%20b.png"), "/a%20b.png");
    }
}
