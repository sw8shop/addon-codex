//! `plan check`: the models and efforts that a draft or a new agent can choose.

use crate::server;
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::io;
use sw8_contract::agent::{Check, CheckAsk, Choice, Model};

const SIGN_IN: &str = "Codex is not signed in on this computer. Sign in, then try again.";

/// What stops a draft now, and the choices. No model call. `setup`: the page of this addon can help.
pub fn check() -> Result<Check> {
    let ask: CheckAsk = serde_json::from_reader(io::stdin()).context("the request of sw8shop")?;
    crate::knows(ask.contract, 2)?;
    Ok(catalog().unwrap_or_else(|e| Check {
        setup: true,
        problem: Some(format!("{e:#}")),
        ..Default::default()
    }))
}

/// What Codex offers on this computer for this login. A draft without a choice keeps the user's own
/// defaults of Codex, so there is no default here.
fn catalog() -> Result<Check> {
    // One page that holds all of them.
    let questions =
        [("account/read", json!({})), ("config/read", json!({})), ("model/list", json!({ "limit": 100 }))];
    let mut answers = server::ask(&questions)?.1.into_iter();
    let signed_in = server::account(answers.next().context("no account")?)?.signed_in;
    let config = answers.next().context("no settings")??;
    let list = answers.next().context("no models")??;
    let (models, efforts) = choices(&config, &list);
    let problem = (!signed_in).then(|| SIGN_IN.to_string());
    Ok(Check { setup: problem.is_some(), problem, models, efforts })
}

/// The models that Codex shows, and the efforts of the model that it starts with: the one of the user's
/// settings, else its own default.
pub fn choices(config: &Value, list: &Value) -> (Vec<Model>, Vec<Choice>) {
    let all: Vec<&Value> = list["data"].as_array().into_iter().flatten().collect();
    let first = match config["config"]["model"].as_str() {
        Some(id) => all.iter().find(|model| model["id"] == id),
        None => all.iter().find(|model| model["isDefault"] == true),
    };
    let models = all
        .iter()
        .filter(|model| model["hidden"] != true)
        .filter_map(|model| {
            let id = model["id"].as_str()?.to_string();
            let name = model["displayName"].as_str().unwrap_or(&id).to_string();
            Some(Model { id, name, efforts: efforts(model) })
        })
        .collect();
    (models, first.map(|model| efforts(model)).unwrap_or_default())
}

/// The model and the effort that Codex itself would take for a new conversation, where `model` or `effort`
/// is not given. Codex has no request that clears them in a conversation, so the default goes in as a value.
pub fn defaults(
    config: &Value,
    list: &Value,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<(String, String)> {
    let config = &config["config"];
    let all: Vec<&Value> = list["data"].as_array().into_iter().flatten().collect();
    let first = || all.iter().find(|model| model["isDefault"] == true).and_then(|model| model["id"].as_str());
    let model = model
        .or(config["model"].as_str())
        .or_else(first)
        .context("Codex names no default model")?
        .to_string();
    let known = all.iter().find(|known| known["id"] == model.as_str());
    let takes = |effort: &&str| known.is_none_or(|known| efforts(known).iter().any(|e| e.id == *effort));
    let effort = effort
        .or(config["model_reasoning_effort"].as_str().filter(takes))
        .or(known.and_then(|known| known["defaultReasoningEffort"].as_str()))
        .with_context(|| format!("Codex names no default effort for {model}"))?;
    Ok((model, effort.into()))
}

fn efforts(model: &Value) -> Vec<Choice> {
    let all = model["supportedReasoningEfforts"].as_array().into_iter().flatten();
    let ids = all.filter_map(|option| option["reasoningEffort"].as_str());
    ids.map(|id| Choice { id: id.into(), name: effort_name(id) }).collect()
}

pub fn effort_name(id: &str) -> String {
    match id {
        "xhigh" => "Extra high".into(),
        _ => with_first(id, str::to_uppercase),
    }
}

/// The word with its first letter changed.
pub fn with_first(word: &str, change: fn(&str) -> String) -> String {
    let (first, rest) = word.split_at(word.chars().next().map_or(0, char::len_utf8));
    change(first) + rest
}
