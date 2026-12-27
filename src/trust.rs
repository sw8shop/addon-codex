//! The user's trust for a folder: Codex loads the settings of a project only from a folder that its user trusts.

use crate::link::Connection;
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// The folders that the user has not decided about, by Codex's rules. None: it can open, with or without the
/// settings of the project.
pub fn undecided(connection: &mut Connection, folder: &Path) -> Result<Vec<String>> {
    let folder = sw8_platform::canonical(folder)?;
    let path = utf8(&folder)?;
    let read = connection.call("config/read", json!({ "cwd": path, "includeLayers": true }))?;
    let decided = |dir: &Path| {
        let key = key(dir);
        let projects = read["config"]["projects"].as_object().into_iter().flatten();
        key.is_ok_and(|key| {
            projects
                .filter(|(_, project)| project["trust_level"].is_string())
                .any(|(known, _)| same(known, &key))
        })
    };
    if decided(&folder) {
        return Ok(Vec::new());
    }
    let layers = read["layers"].as_array().context("Codex names no settings")?;
    let projects: Vec<&Value> = layers.iter().filter(|layer| layer["name"]["type"] == "project").collect();
    if projects.is_empty() {
        // Nothing to load yet. Codex still asks where a project begins, but not in any other folder.
        let own: Vec<&str> = match read["config"]["project_root_markers"].as_array() {
            Some(markers) => markers.iter().filter_map(Value::as_str).collect(),
            None => Vec::new(),
        };
        let begins =
            |dir: &&Path| dir.join(".git").exists() || own.iter().any(|marker| dir.join(marker).exists());
        let Some(root) = folder.ancestors().find(begins) else { return Ok(Vec::new()) };
        let main = main_checkout(root);
        let known = decided(root) || main.is_some_and(|main| decided(&main));
        return if known { Ok(Vec::new()) } else { Ok(vec![key(root)?]) };
    }
    let mut keys = Vec::new();
    for layer in projects {
        let Some(reason) = layer["disabledReason"].as_str() else { continue };
        if reason.contains(" is marked as untrusted ") {
            continue;
        }
        // "To load ..., add FOLDER as a trusted project in FILE.", as Codex's own TUI reads it.
        let named =
            reason.split_once(", add ").and_then(|(_, rest)| rest.rsplit_once(" as a trusted project in "));
        let key = match named {
            Some((folder, _)) => folder.to_string(),
            None => {
                let codex = layer["name"]["dotCodexFolder"].as_str().context("Codex names no folder")?;
                key(Path::new(codex).parent().context("Codex names no folder")?)?
            }
        };
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    Ok(keys)
}

/// Saves the user's yes as Codex's TUI does, for all their Codex sessions.
pub fn trust(connection: &mut Connection, keys: &[String]) -> Result<()> {
    let edits: Vec<Value> = keys
        .iter()
        .map(|key| {
            let key = key.replace('\\', r"\\").replace('"', "\\\"");
            json!({ "keyPath": format!("projects.\"{key}\".trust_level"), "value": "trusted", "mergeStrategy": "replace" })
        })
        .collect();
    let write = json!({ "edits": edits, "reloadUserConfig": true });
    connection.call("config/batchWrite", write).context("Codex could not save the trust for this folder")?;
    Ok(())
}

/// A folder as Codex names it in its settings.
pub fn key(folder: &Path) -> Result<String> {
    let path = utf8(&sw8_platform::canonical(folder)?)?;
    Ok(if cfg!(windows) { path.to_ascii_lowercase() } else { path })
}

fn same(known: &str, key: &str) -> bool {
    known == key || cfg!(windows) && known.eq_ignore_ascii_case(key)
}

/// The main checkout of a git worktree: Codex takes the trust for it also for its worktrees.
fn main_checkout(root: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(root.join(".git")).ok()?;
    let git = root.join(text.strip_prefix("gitdir:")?.trim());
    let common = git.parent()?.parent()?;
    (git.parent()?.ends_with("worktrees") && common.ends_with(".git"))
        .then(|| common.parent().map(Into::into))?
}

fn utf8(path: &Path) -> Result<String> {
    Ok(path.to_str().context("the folder is not UTF-8")?.into())
}
