//! Questions to a private app-server of Codex, the API of its editor clients: the login, the settings,
//! the models and the conversations. One short process answers all questions of one call.
//! Nothing here calls a model.

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, ErrorKind, Write},
    process::{Child, Command, Stdio},
    sync::mpsc::{Receiver, channel},
    thread,
    time::{Duration, Instant},
};

/// A Codex that never answers would hold the sign-in page forever. The daemon ends a launch or a check
/// after 10 s, so this says why before that.
const LONGEST: Duration = Duration::from_secs(8);
pub const NOT_INSTALLED: &str = "Codex is not installed on this computer, or \"codex\" is not in the PATH";

/// Codex's version and the answers, in the order of the questions. An error of Codex is an `Err` in its place.
pub fn ask(questions: &[(&str, Value)]) -> Result<(String, Vec<Result<Value>>)> {
    let mut server = Server::start()?;
    let answers: Result<_> =
        questions.iter().map(|(method, params)| server.call(method, params.clone())).collect();
    Ok((server.version.clone(), answers?))
}

pub struct Server {
    /// Of the installed CLI, such as "0.179.0".
    pub version: String,
    child: Child,
    said: Receiver<String>,
    calls: u64,
    end: Instant,
}

impl Server {
    pub fn start() -> Result<Server> {
        let child = Command::new("codex")
            .arg("app-server")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let mut child = match child {
            Err(e) if e.kind() == ErrorKind::NotFound => bail!(NOT_INSTALLED),
            other => other.context("codex app-server")?,
        };
        let stdout = child.stdout.take().context("codex has no output")?;
        let (send, said) = channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = send.send(line);
            }
        });
        let mut server =
            Server { version: String::new(), child, said, calls: 0, end: Instant::now() + LONGEST };
        let hello = server.call("initialize", client())??;
        // "sw8shop/0.179.0 (Mac OS 27.2.0; arm64) ..."
        let version = hello["userAgent"].as_str().and_then(|agent| agent.split(['/', ' ']).nth(1));
        server.version = version.context("Codex did not name its version")?.into();
        server.send(&json!({ "method": "initialized" }))?;
        Ok(server)
    }

    fn send(&mut self, line: &Value) -> Result<()> {
        let stdin = self.child.stdin.as_mut().context("codex has no input")?;
        Ok(stdin.write_all(format!("{line}\n").as_bytes())?)
    }

    /// The inner error is Codex's own.
    pub fn call(&mut self, method: &str, params: Value) -> Result<Result<Value>> {
        self.calls += 1;
        self.send(&json!({ "id": self.calls, "method": method, "params": params }))?;
        loop {
            let left = self.end.saturating_duration_since(Instant::now());
            let line = self
                .said
                .recv_timeout(left)
                .map_err(|_| anyhow!("Codex did not answer in {} seconds", LONGEST.as_secs()))?;
            let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
            if message["id"] != self.calls || message.get("method").is_some() {
                continue;
            }
            return Ok(result(&message));
        }
    }
}

/// What Codex wants to know of a client first.
pub fn client() -> Value {
    json!({ "clientInfo": { "name": "sw8shop", "version": env!("CARGO_PKG_VERSION") },
        "capabilities": { "experimentalApi": true } })
}

/// Of an answer, or the reason that Codex gives.
pub fn result(answer: &Value) -> Result<Value> {
    match &answer["error"] {
        Value::Null => Ok(answer["result"].clone()),
        error => Err(anyhow!("{}", error["message"].as_str().unwrap_or("Codex gave no reason"))),
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub struct Account {
    /// Codex can work: with a login, or with a provider of the user's own that needs none.
    pub signed_in: bool,
    /// The email of a ChatGPT login.
    pub name: Option<String>,
}

/// The account to report usage under. `None`: a ChatGPT login that Codex does not name, whose usage is not
/// reported, so that it never stands beside the named one. `Some(None)`: a login without a name.
pub fn usage_account(answer: Result<Value>) -> Option<Option<String>> {
    let answer = answer.ok()?;
    let unnamed = answer["account"]["type"] == "chatgpt" && answer["account"]["email"].is_null();
    (!unnamed).then(|| account(Ok(answer)).ok().map(|account| account.name))?
}

pub fn account(answer: Result<Value>) -> Result<Account> {
    let answer = answer?;
    let account = &answer["account"];
    let signed_in = !account.is_null() || answer["requiresOpenaiAuth"] == false;
    let name = match account["type"].as_str() {
        Some("apiKey") => Some("an API key".into()),
        _ => account["email"].as_str().map(String::from),
    };
    Ok(Account { signed_in, name })
}
