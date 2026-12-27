//! The connection of one agent to the user's shared Codex server, the one that the Codex apps and
//! Remote Control use. It opens the agent's conversation before the terminal shows it, so its id is
//! known from the start, and it keeps the connection while the agent runs: the questions of Codex
//! for this conversation go to the window as well, and the first answer from anywhere counts. When
//! the terminal ends, Codex ends the agent's turn and the commands that it left running.

use crate::chat::PERMISSIONS;
use crate::clock::{self, Clock};
use crate::context::{self, Background, Tokens};
use crate::kept;
use crate::server;
use crate::tools::{self, Tools};
use crate::trust;
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    env, fs,
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{self, Command, Stdio},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, RecvTimeoutError, channel},
    },
    thread,
    time::{Duration, Instant},
};
use sw8_contract::agent::{Answer, Event};
use sw8_platform::{Ending, Parent, UnixListener, UnixStream};

/// The window's answer comes in here, short for the 103 bytes of a socket path on macOS.
const ANSWERS: &str = "a.sock";
/// The start of the agent, in its runtime folder.
pub const RUN: &str = "run.json";
/// How the link tells the terminal's program that the user has to decide about the folder first. The id of the
/// question follows.
pub const ASKS: &str = "asks ";
/// What Codex's TUI calls the free answer of a question with options.
const OTHER: &str = "None of the above";
const TRUST: &str = "Trust this folder";
const NOT_NOW: &str = "Not now";
const RENAMED: &str = include_str!("../notes/prompts/codex-renamed.md");
// The daemon refuses a question with a longer text, header, option label or option description, and the
// question then stays in the terminal only. In bytes, so also within its limits in characters.
const LONGEST_TEXT: usize = 4096;
const LONGEST_LABEL: usize = 200;
const LONGEST_DESCRIPTION: usize = 500;

/// What Codex says of the shared server, if it runs. Asking starts nothing.
pub fn running() -> Option<Value> {
    let output = Command::new("codex")
        .args(["app-server", "daemon", "version"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let answer: Value = serde_json::from_slice(&output.stdout).ok()?;
    (output.status.success() && answer["status"] == "running").then_some(answer)
}

/// The control socket of the shared server, if it runs.
pub fn running_socket() -> Option<PathBuf> {
    running()?["socketPath"].as_str().map(PathBuf::from)
}

/// The id of this start of the agent, new each time.
const TERMINAL: &str = "SW8SHOP_TERMINAL";

/// Codex's own folder.
pub fn home() -> Option<PathBuf> {
    env::var_os("CODEX_HOME").map(PathBuf::from).or_else(|| Some(env::home_dir()?.join(".codex")))
}

/// Starts the shared server as Codex's TUI does, detached and outside the terminal, with the user's saved
/// Remote Control setting and feature overrides. A plain `daemon start` would drop the overrides.
pub fn start_server() -> Result<PathBuf> {
    let settings = home().and_then(|home| fs::read(home.join("app-server-daemon/settings.json")).ok());
    let saved: Value =
        settings.and_then(|settings| serde_json::from_slice(&settings).ok()).unwrap_or_default();
    let mut start = Command::new("codex");
    for (name, on) in saved["featureOverrides"].as_object().into_iter().flatten() {
        start.args(["-c".into(), format!("features.{name}={on}")]);
    }
    sw8_platform::keep_stdio();
    // Only sw8shop sets them, and the server keeps them for every conversation of the user.
    let output = start
        .args(["app-server", "daemon", "start"])
        .env_remove("PYTHONDONTWRITEBYTECODE")
        .env_remove(TERMINAL)
        .stdin(Stdio::null())
        .output()
        .context("codex")?;
    let answer: Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
    match answer["socketPath"].as_str() {
        Some(path) if output.status.success() => Ok(path.into()),
        _ => {
            let errors = String::from_utf8_lossy(&output.stderr);
            let why: Vec<&str> = errors.lines().filter(|line| !line.starts_with('{')).collect();
            bail!("Codex could not start its shared server: {}", why.join(" ").trim())
        }
    }
}

/// JSON-RPC over a WebSocket over the control socket, the transport of the shared server.
pub struct Connection {
    pub reader: UnixStream,
    pub writer: Arc<Mutex<UnixStream>>,
    next: u64,
}

impl Connection {
    pub fn open(socket: &Path) -> Result<Connection> {
        let mut stream =
            UnixStream::connect(socket).map_err(|_| anyhow!("Codex's shared server is not reachable"))?;
        // A server that takes the connection and never answers would leave the agent's terminal empty.
        stream.set_read_timeout(Some(Duration::from_secs(8)))?;
        // The key only has to be 16 bytes in base64: the server answers it, and nothing else reads it.
        stream.write_all(
            b"GET / HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
              Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
        )?;
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            stream.read_exact(&mut byte).context("Codex's shared server")?;
            head.push(byte[0]);
        }
        if !head.starts_with(b"HTTP/1.1 101") {
            bail!("Codex's shared server refused the connection");
        }
        let writer = Arc::new(Mutex::new(stream.try_clone()?));
        let mut connection = Connection { reader: stream, writer, next: 0 };
        connection.call("initialize", server::client())?;
        send(&connection.writer, &json!({ "method": "initialized" }))?;
        Ok(connection)
    }

    /// Waits for the answer and passes over what else comes meanwhile.
    pub fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next += 1;
        let id = self.next;
        send(&self.writer, &json!({ "id": id, "method": method, "params": params }))?;
        loop {
            let message = self.receive()?;
            if message["id"] == id && message.get("method").is_none() {
                return server::result(&message);
            }
        }
    }

    pub fn receive(&mut self) -> Result<Value> {
        let mut text = Vec::new();
        loop {
            let mut head = [0; 2];
            self.reader.read_exact(&mut head)?;
            let length = match head[1] & 0x7f {
                126 => u64::from(u16::from_be_bytes(self.exact()?)),
                127 => u64::from_be_bytes(self.exact()?),
                n => u64::from(n),
            };
            let mut data = vec![0; usize::try_from(length)?];
            self.reader.read_exact(&mut data)?;
            match head[0] & 0x0f {
                0x8 => bail!("Codex's shared server closed the connection"),
                0x9 => frame(&self.writer, 0xa, &data)?,
                0x0..=0x2 => {
                    text.extend(data);
                    if head[0] & 0x80 != 0 && !text.is_empty() {
                        return Ok(serde_json::from_slice(&text)?);
                    }
                }
                _ => {}
            }
        }
    }

    fn exact<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut bytes = [0; N];
        self.reader.read_exact(&mut bytes)?;
        Ok(bytes)
    }
}

pub fn send(writer: &Mutex<UnixStream>, message: &Value) -> Result<()> {
    frame(writer, 0x1, message.to_string().as_bytes())
}

/// A client masks what it sends.
fn frame(writer: &Mutex<UnixStream>, kind: u8, data: &[u8]) -> Result<()> {
    let mut bytes = vec![0x80 | kind];
    match data.len() {
        n if n < 126 => bytes.push(0x80 | n as u8),
        n if n < 65536 => {
            bytes.push(0x80 | 126);
            bytes.extend((n as u16).to_be_bytes());
        }
        n => {
            bytes.push(0x80 | 127);
            bytes.extend((n as u64).to_be_bytes());
        }
    }
    let mask: [u8; 4] = uuid::Uuid::new_v4().as_bytes()[..4].try_into()?;
    bytes.extend(mask);
    bytes.extend(data.iter().enumerate().map(|(i, byte)| byte ^ mask[i % 4]));
    let mut writer = writer.lock().map_err(|_| anyhow!("a broken lock"))?;
    Ok(writer.write_all(&bytes)?)
}

/// One start of an agent, from `launch` to the link.
#[derive(Serialize, Deserialize)]
pub struct Open {
    pub socket: PathBuf,
    pub runtime: PathBuf,
    pub events: PathBuf,
    /// The session that the daemon expects for this start.
    pub expected: String,
    /// The conversation to continue, and whether under a new id.
    pub old: Option<String>,
    pub fork: bool,
    /// The agent's folder of conversations, in the project: one file for each.
    pub conversations: PathBuf,
    pub name: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub auto_compact: Option<u64>,
    pub instructions: String,
    /// The commands of sw8shop that run without a question.
    pub free: Vec<Vec<String>>,
    pub program: PathBuf,
    /// sw8shop made the folder itself, for a project or for a draft.
    pub new_folder: bool,
    pub draft: bool,
    /// The user's choice in the chat, else Codex's approve-for-me: its reviewer decides what runs outside
    /// the workspace sandbox, such as `sw8shop`, whatever the user's own approval policy says.
    pub permission: String,
    /// Codex's unelevated Windows sandbox for this conversation. Without a Windows sandbox, Codex runs
    /// workspace-write as read-only, and the reviewer then has to decide on each write.
    pub unelevated: bool,
}

/// Opens the conversation on the shared server and answers its id. Then threads serve the questions
/// until the terminal ends, its program (the parent of this process) ends, or the connection ends.
pub fn open(open: &Open) -> Result<String> {
    // The terminal asks its programs to end, and kills them 3 s later.
    let ending = Ending::watch()?;
    let terminal = Parent::now()?;
    let opened = Arc::new(OnceLock::new());
    // While the question about the folder is open, nothing is there to end. Afterwards the conversation opens
    // first, so that nothing of it stays behind.
    let asking = Arc::new(AtomicBool::new(true));
    let finish = {
        let (opened, asking) = (opened.clone(), asking.clone());
        move || loop {
            if let Some(link) = opened.get() {
                Link::end(link);
            }
            if asking.load(Ordering::SeqCst) {
                process::exit(0);
            }
            thread::sleep(Duration::from_millis(50));
        }
    };
    let signalled = finish.clone();
    thread::spawn(move || {
        ending.wait();
        signalled();
    });
    thread::spawn(move || {
        terminal.wait();
        finish();
    });
    let answers = answers(&open.runtime);
    let mut connection =
        Connection::open(&open.socket).context("Start the agent again to open its conversation")?;
    decide(open, &mut connection, answers.as_ref())?;
    asking.store(false, Ordering::SeqCst);
    // For this conversation only.
    let permission = PERMISSIONS.iter().find(|p| p.id == open.permission).context("no such permission")?;
    let mut params = json!({ "developerInstructions": open.instructions, "approvalPolicy": permission.policy(),
        "approvalsReviewer": permission.reviewer, "sandbox": permission.sandbox });
    if let Some(model) = &open.model {
        params["model"] = model.as_str().into();
    }
    if let Some(effort) = &open.effort {
        params["config"] = json!({ "model_reasoning_effort": effort });
    }
    if open.unelevated {
        params["config"]["windows.sandbox"] = "unelevated".into();
    }
    params["config"]["hooks"] = crate::free::hooks(&open.runtime.join(RUN))?;
    if let Some(tokens) = open.auto_compact {
        params["config"]["model_auto_compact_token_limit"] = tokens.into();
    }
    // By it sw8shop knows whose command calls it. The shared server runs the commands of every agent, so each
    // conversation brings its own, beside the user's own values there.
    if let Ok(terminal) = env::var(TERMINAL) {
        params["config"][format!("shell_environment_policy.set.{TERMINAL}")] = terminal.into();
    }
    // The project's folder now, also for a conversation that began where the project was before.
    params["cwd"] = env::current_dir()?.to_str().context("the folder is not UTF-8")?.into();
    let file = |id: &str| -> Result<String> {
        Ok(open.conversations.join(format!("{id}.jsonl")).to_str().context("the folder is not UTF-8")?.into())
    };
    // Codex keeps the model and the effort of a conversation, so a start without them does not bring back the
    // defaults after a choice was removed while the agent was stopped.
    let chosen = open.old.as_deref().map(|old| chosen(&open.conversations, old)).unwrap_or_default();
    if (&open.model, &open.effort) == (&None, &None) && chosen != (None, None) {
        let config = connection.call("config/read", json!({ "cwd": params["cwd"] }))?;
        let list = connection.call("model/list", json!({ "limit": 100 }))?;
        let (model, effort) = crate::plan::defaults(&config, &list, None, None)?;
        params["model"] = model.into();
        params["config"]["model_reasoning_effort"] = effort.into();
    }
    let (id, from) = match &open.old {
        Some(old) if !open.fork => (old.clone(), None),
        _ => {
            let id = begin(&mut connection, open, params.clone(), &file)?;
            (id, Some(open.old.clone().unwrap_or_else(|| open.expected.clone())))
        }
    };
    // Codex writes the conversation on into the file in the project, on any computer.
    params["threadId"] = id.as_str().into();
    let path = file(&id)?;
    // Codex follows a link there.
    kept::open(path.as_ref())?;
    params["path"] = path.into();
    let resumed = connection.call("thread/resume", params).context("Codex's thread/resume")?;
    if resumed["thread"]["id"] != id.as_str() {
        bail!("Codex opened another conversation than the one of this agent");
    }
    // A call from before this start, when nothing was left to end it. A Codex without calls refuses it.
    let _ = connection.call("thread/realtime/stop", json!({ "threadId": id }));
    choose(&open.conversations, &id, &(open.model.clone(), open.effort.clone()))?;
    if from.is_none() {
        // Codex keeps the name in its own index, which another computer does not have.
        connection.call("thread/name/set", json!({ "threadId": id, "name": open.name }))?;
    }
    // Codex keeps the developer instructions that a conversation began with, so a renamed agent learns
    // its new name from a message. The name that it had lies beside the conversation it continues.
    let named = |id: &str| open.conversations.join(format!("{id}.name"));
    let before = kept::read(&named(from.as_deref().unwrap_or(&id))).ok();
    // Codex answers when it took the turn, not when the turn ends. If it refuses, the next start tells it.
    let told = match &before {
        // An imported one began outside sw8shop, and Codex takes no new developer instructions for it.
        Some(before) if before.is_empty() => {
            let item = json!([{ "type": "message", "role": "developer",
                "content": [{ "type": "input_text", "text": open.instructions }] }]);
            connection.call("thread/inject_items", json!({ "threadId": id, "items": item })).is_ok()
        }
        Some(before) if *before != open.name => {
            let text = crate::template(RENAMED).replace("{name}", &open.name);
            let input = json!([{ "type": "text", "text": text }]);
            connection.call("turn/start", json!({ "threadId": id, "input": input })).is_ok()
        }
        _ => true,
    };
    // What it was not told now, the next start tells it, also when this one gave it a new id.
    let name = if told { &open.name } else { before.as_ref().unwrap_or(&open.name) };
    kept::replace(&named(&id), |file| Ok(file.write_all(name.as_bytes())?))?;
    crate::append(&open.events, &[Event::Session { id: id.clone(), from }])?;

    connection.reader.set_read_timeout(None)?;
    let link = Link {
        thread: id.clone(),
        answerable: answers.is_some(),
        events: open.events.clone(),
        writer: connection.writer.clone(),
        open: Arc::new(Mutex::new(HashMap::new())),
        turn: Arc::new(Mutex::new(None)),
        cleaned: Arc::new(AtomicBool::new(false)),
        tools: Arc::new(Tools::of(&open.conversations, &id)),
        tokens: context::last(&open.conversations.join(format!("{id}.jsonl"))).0,
        by: open.runtime.join(context::BY),
        clock: open.runtime.join(clock::FILE),
        program: open.program.clone(),
    };
    if let Some(answers) = answers {
        let serving = link.clone();
        thread::spawn(move || serving.answers(answers));
    }
    let watching = link.clone();
    thread::spawn(move || watching.serve(connection));
    let _ = opened.set(link);
    Ok(id)
}

/// An answer of the window or of the terminal, and where it wants to know if it counted.
type Given = (UnixStream, String);

/// A folder too deep for a socket costs the answers from the window.
fn answers(runtime: &Path) -> Option<Receiver<Given>> {
    let socket = runtime.join(ANSWERS);
    let _ = fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).ok()?;
    let (tell, given) = channel();
    thread::spawn(move || {
        for stream in listener.incoming().map_while(Result::ok) {
            let mut line = String::new();
            if BufReader::new(&stream).read_line(&mut line).is_ok() && tell.send((stream, line)).is_err() {
                return;
            }
        }
    });
    Some(given)
}

fn tell(mut stream: &UnixStream, outcome: Result<()>) {
    let reply = match outcome {
        Ok(()) => "ok".to_string(),
        Err(e) => format!("{e:#}").replace('\n', " "),
    };
    let _ = stream.write_all(format!("{reply}\n").as_bytes());
}

/// Opens nothing of a project before its user trusts the folder. What sw8shop made itself needs no question.
fn decide(open: &Open, connection: &mut Connection, answers: Option<&Receiver<Given>>) -> Result<()> {
    let folder = env::current_dir()?;
    let mut keys = trust::undecided(connection, &folder)?;
    if open.new_folder || open.draft && !keys.is_empty() {
        // Only this folder, also where it lies in another project.
        trust::trust(connection, &[trust::key(&folder)?])?;
        keys = trust::undecided(connection, &folder)?;
    }
    if keys.is_empty() {
        return Ok(());
    }
    let answers = answers.context(
        "You have not told Codex yet if you trust this folder. Run codex in it once and answer its question, \
         then start the agent again",
    )?;
    let id = uuid::Uuid::new_v4().to_string();
    let text = format!(
        "{}\n\nThis project can bring its own settings and programs for Codex, such as MCP servers and hooks. \
         Codex loads them only if you trust the folder, and they can then run without a question. Codex \
         remembers your trust for all its sessions.",
        keys.join("\n")
    );
    let options = [(TRUST.into(), json!(true)), (NOT_NOW.into(), json!(false))];
    let (mut line, _) = choice("Do you trust this folder?", text, options.into());
    line["id"] = id.clone().into();
    crate::append(&open.events, &[Event::Question(line)])?;
    println!("{ASKS}{id}");
    io::stdout().flush()?;
    let trusted = loop {
        match answers.recv_timeout(Duration::from_secs(2)) {
            Ok((stream, line)) => {
                let ask: Value = serde_json::from_str(&line).unwrap_or_default();
                let chosen = ask["answers"]["choice"]["option"].as_str();
                match chosen.filter(|_| ask["question"] == id.as_str()) {
                    Some("0") => {
                        let saved = trust::trust(connection, &keys);
                        let done = saved.is_ok();
                        tell(&stream, saved);
                        if done {
                            break true;
                        }
                    }
                    Some("1") => {
                        tell(&stream, Ok(()));
                        break false;
                    }
                    _ => tell(&stream, Err(anyhow!("Codex does not ask this."))),
                }
            }
            // The user may answer another agent of the same folder, or Codex itself.
            Err(RecvTimeoutError::Timeout) if trust::undecided(connection, &folder)?.is_empty() => {
                break true;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => bail!("the answers ended"),
        }
    };
    crate::append(&open.events, &[Event::QuestionEnd { id }])?;
    if !trusted {
        bail!(
            "Codex opened nothing, because you do not trust this folder now. Start the agent again to decide anew."
        );
    }
    if !trust::undecided(connection, &folder)?.is_empty() {
        bail!("Codex did not keep the trust for this folder. Run codex in it once and answer its question");
    }
    Ok(())
}

/// The same question for a user who sits at the terminal. Until the conversation is open, sw8shop passes only the
/// keys of a menu on, so the arrow and Enter answer it.
pub fn ask_in_terminal(run: &Path, question: String) -> Result<()> {
    // As Codex's TUI reports a dialog, so that sw8shop knows that this start waits for the user.
    print!("\x1b]7501;state=blocked:app=codex:kind=permission:id=sw8shop/trust\x1b\\");
    println!("Do you trust {}?\n", env::current_dir()?.display());
    println!(
        "This project can bring its own settings and programs for Codex. Codex loads them only if you trust"
    );
    println!("the folder, and they can then run without a question.\n");
    // On Windows Codex runs as a child, and this would take keys from it.
    if cfg!(windows) {
        println!("Answer it in the chat of this agent.");
    } else {
        println!("Press Enter for \"{NOT_NOW}\", or the down arrow and then Enter for \"{TRUST}\".");
        let runtime = run.parent().context("no runtime folder")?.to_path_buf();
        thread::spawn(move || {
            let mut line = String::new();
            // The end of the input is no answer.
            while io::stdin().read_line(&mut line).is_ok_and(|read| read > 0) {
                let trusts = line.contains("\x1b[B") || line.contains("\x1bOB");
                let option = Answer::Option(if trusts { "0" } else { "1" }.into());
                match answer(&runtime, &question, &BTreeMap::from([("choice".into(), option)])) {
                    Ok(()) => return,
                    Err(e) => println!("{e:#}"),
                }
                line.clear();
            }
        });
    }
    Ok(io::stdout().flush()?)
}

/// The model and the effort that the user chose for a conversation, `None` for Codex's default.
pub type Chosen = (Option<String>, Option<String>);

/// The choice that Codex had last. It lies beside the conversation.
pub fn chosen(conversations: &Path, id: &str) -> Chosen {
    let saved = kept::read(&conversations.join(format!("{id}.chosen"))).ok();
    saved.and_then(|saved| serde_json::from_str(&saved).ok()).unwrap_or_default()
}

pub fn choose(conversations: &Path, id: &str, chosen: &Chosen) -> Result<()> {
    let text = serde_json::to_vec(chosen)?;
    kept::replace(&conversations.join(format!("{id}.chosen")), |file| Ok(file.write_all(&text)?))
}

/// A new conversation, or a fork, begins in Codex's own folder. Codex saves it once it has a name, and
/// unloads it at once without a client; then its file moves into the project.
fn begin(
    connection: &mut Connection,
    open: &Open,
    mut params: Value,
    file: &dyn Fn(&str) -> Result<String>,
) -> Result<String> {
    params["config"]["thread_unload_delay_secs"] = 0.into();
    let method = match &open.old {
        Some(old) => {
            params["threadId"] = old.as_str().into();
            let path = file(old)?;
            kept::open(path.as_ref())?;
            params["path"] = path.into();
            "thread/fork"
        }
        None => {
            // Legacy keeps the whole conversation in its one file. Codex's default, paginated, keeps it in
            // Codex's own databases and resumes no file from elsewhere. A fork of a legacy one is legacy.
            // historyMode is experimental in Codex's API. Without it, this has to move to Codex's import.
            params["historyMode"] = "legacy".into();
            // The agent's own sandbox comes with `thread/resume`.
            params["sandbox"] = "read-only".into();
            "thread/start"
        }
    };
    let opened = connection.call(method, params).with_context(|| format!("Codex's {method}"))?;
    let id = opened["thread"]["id"].as_str().context("Codex named no conversation")?.to_string();
    let first = opened["thread"]["path"].as_str().context("Codex named no file")?.to_string();
    connection.call("thread/name/set", json!({ "threadId": id, "name": open.name }))?;
    connection.call("thread/unsubscribe", json!({ "threadId": id }))?;
    let end = Instant::now() + Duration::from_secs(10);
    while connection.call("thread/loaded/list", json!({}))?["data"]
        .as_array()
        .is_some_and(|loaded| loaded.iter().any(|loaded| *loaded == id.as_str()))
    {
        if Instant::now() > end {
            bail!(
                "Another app keeps the new Codex conversation {id} open, so it cannot move into the project"
            );
        }
        thread::sleep(Duration::from_millis(50));
    }
    kept::make(&open.conversations)?;
    let to = file(&id)?;
    kept::replace(to.as_ref(), |file| Ok(io::copy(&mut fs::File::open(&first)?, file).map(drop)?))
        .with_context(|| format!("move {first} to {to}"))?;
    fs::remove_file(&first)?;
    if let Some(old) = &open.old {
        let (old, new) = (Tools::of(&open.conversations, old), Tools::of(&open.conversations, &id));
        if old.file().symlink_metadata().is_ok() {
            let mut old = kept::open(old.file())?;
            kept::replace(new.file(), |file| Ok(io::copy(&mut old, file).map(drop)?))?;
        }
    }
    Ok(id)
}

/// For each part of a question: its id, and the answer to Codex for each option.
type Parts = Vec<(String, Vec<Value>)>;

/// A question of Codex that waits for an answer.
struct Waiting {
    request: Value,
    method: String,
    /// The window answered. Codex says when it took an answer, from anywhere.
    answered: bool,
    parts: Parts,
}

#[derive(Clone)]
struct Link {
    thread: String,
    answerable: bool,
    events: PathBuf,
    writer: Arc<Mutex<UnixStream>>,
    open: Arc<Mutex<HashMap<String, Waiting>>>,
    /// The turn that runs now, whoever started it.
    turn: Arc<Mutex<Option<String>>>,
    /// Codex ended the commands that the conversation left running.
    cleaned: Arc<AtomicBool>,
    tools: Arc<Tools>,
    clock: PathBuf,
    /// The context at the start.
    tokens: Option<u64>,
    by: PathBuf,
    program: PathBuf,
}

impl Link {
    fn serve(self, mut connection: Connection) {
        // The messages of each turn, and where in its turn a tool began.
        let (mut messages, mut began) = (HashMap::<String, usize>::new(), HashMap::<String, usize>::new());
        let mut clock = None::<Clock>;
        let mut tokens = Tokens::default();
        tokens.now = self.tokens;
        // What Codex said last of the plan's limits.
        let mut plan = json!({});
        // For sw8shop, also when nobody reads the chat.
        let (mut background, mut said) = (Background::default(), false);
        while let Ok(message) = connection.receive() {
            let method = message["method"].as_str().unwrap_or_default();
            let params = &message["params"];
            if method == "account/rateLimits/updated" {
                let limits = &params["rateLimits"];
                if limits["limitId"].as_str().is_none_or(|id| id == "codex") {
                    for (key, value) in limits.as_object().into_iter().flatten() {
                        if !value.is_null() {
                            plan[key] = value.clone();
                        }
                    }
                }
                continue;
            }
            if message["id"] == "clean" && method.is_empty() {
                self.cleaned.store(true, Ordering::SeqCst);
                continue;
            }
            if params["threadId"] != self.thread.as_str() {
                if method == "thread/status/changed" {
                    background.status(params);
                    self.report(&background, &mut said);
                }
                continue;
            }
            if method == "turn/started" || method == "turn/completed" {
                let error = &params["turn"]["error"];
                if error["codexErrorInfo"] == "usageLimitExceeded" {
                    // Codex's own words say which limit, and when it resets if Codex knows.
                    let text = format!(
                        "Stopped at a limit of Codex. {}",
                        error["message"].as_str().unwrap_or_default()
                    );
                    let _ = crate::append(
                        &self.events,
                        &[Event::Limit { text: text.trim_end().into(), resets: crate::call::reached(&plan) }],
                    );
                }
                let running = params["turn"]["id"].as_str().filter(|_| method == "turn/started");
                // Before the turn counts as ended: this program may end then.
                if let Some(ended) = clock.take().filter(|clock| params["turn"]["id"] == clock.turn.as_str())
                    && running.is_none()
                {
                    let turn = ended.turn.clone();
                    if let Some(item) = ended.end(&params["turn"], clock::now()) {
                        let _ = self.tools.add(&turn, tools::END, item);
                    }
                }
                clock = running.map(|turn| Clock::start(turn, clock::now()));
                self.keep(clock.as_ref());
                *self.turn.lock().unwrap_or_else(|e| e.into_inner()) = running.map(String::from);
                self.report(&background, &mut said);
                continue;
            }
            if method == "thread/tokenUsage/updated" {
                tokens.usage(params);
                continue;
            }
            if method == "thread/status/changed" {
                if let Some(clock) = &mut clock {
                    clock.waits(crate::chat::waits(&params["status"]), clock::now());
                    self.keep(Some(clock));
                }
                continue;
            }
            if method == "item/started" || method == "item/completed" {
                background.item(method, &params["item"]);
                self.report(&background, &mut said);
                let turn = params["turnId"].as_str().unwrap_or_default();
                let timed = clock.as_mut().filter(|clock| clock.turn == turn);
                let took = timed
                    .and_then(|clock| clock.item(&params["item"], method == "item/completed", clock::now()));
                self.keep(clock.as_ref());
                let before = messages.entry(turn.into()).or_default();
                let Some(mut item) = crate::chat::item(turn, &params["item"]) else { continue };
                item.took = took;
                if params["item"]["type"] == "contextCompaction" {
                    if method == "item/started" {
                        tokens.began();
                    } else {
                        let by = fs::read_to_string(&self.by).ok();
                        let _ = fs::remove_file(&self.by);
                        let item = context::notice(item, tokens.ended(), by.as_deref());
                        let _ = self.tools.add(turn, *before, item);
                    }
                    continue;
                }
                crate::free::shorten(&mut item.text, &self.program);
                if params["item"]["type"] == "userMessage" || params["item"]["type"] == "agentMessage" {
                    *before += usize::from(method == "item/completed");
                } else if item.kind == "tool" && method == "item/started" {
                    began.insert(item.id, *before);
                } else if item.kind == "tool" {
                    let before = began.remove(&item.id).unwrap_or(*before);
                    let _ = self.tools.add(turn, before, item);
                }
                continue;
            }
            if method == "serverRequest/resolved" {
                let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
                let ended: Vec<String> = open
                    .iter()
                    .filter(|(_, w)| w.request == params["requestId"])
                    .map(|(q, _)| q.clone())
                    .collect();
                for question in ended {
                    open.remove(&question);
                    let _ = crate::append(&self.events, &[Event::QuestionEnd { id: question }]);
                }
                continue;
            }
            let Some((mut line, parts)) = question(method, params) else { continue };
            // Never the id of a question of an earlier start, which a window may still answer.
            let id = uuid::Uuid::new_v4().to_string();
            line["id"] = id.clone().into();
            if !self.answerable {
                line["answerable"] = false.into();
            }
            let waiting =
                Waiting { request: message["id"].clone(), method: method.into(), answered: false, parts };
            self.open.lock().unwrap_or_else(|e| e.into_inner()).insert(id, waiting);
            let _ = crate::append(&self.events, &[Event::Question(line)]);
        }
        self.end();
    }

    /// Says when work starts or stops to run beside the turns.
    fn report(&self, background: &Background, said: &mut bool) {
        let open = background.open() && self.turn.lock().unwrap_or_else(|e| e.into_inner()).is_none();
        if open != *said {
            *said = open;
            let _ = crate::append(&self.events, &[Event::Background { open }]);
        }
    }

    /// For a chat that joins during the turn. Without the file, only its running time is missing.
    fn keep(&self, clock: Option<&Clock>) {
        let _ = match clock.and_then(|clock| serde_json::to_vec(clock).ok()) {
            Some(clock) => fs::write(&self.clock, clock),
            None => fs::remove_file(&self.clock),
        };
    }

    /// Each connection brings one answer and gets `ok` or the reason why it did not count.
    fn answers(self, given: Receiver<Given>) {
        for (stream, line) in given {
            tell(&stream, serde_json::from_str(&line).map_err(Into::into).and_then(|ask| self.answer(ask)));
        }
    }

    fn answer(&self, ask: Value) -> Result<()> {
        let question = ask["question"].as_str().unwrap_or_default();
        let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        let Some(waiting) = open.get_mut(question).filter(|waiting| !waiting.answered) else {
            bail!("This question was already answered, or Codex no longer asks it.");
        };
        let result = reply(waiting, &ask["answers"])?;
        send(&self.writer, &json!({ "id": waiting.request, "result": result }))?;
        waiting.answered = true;
        Ok(())
    }

    /// Nothing of the agent runs on without its terminal: Codex ends its turn and the commands that
    /// stay after a turn, within the terminal's grace time. Its open questions are gone with it.
    fn end(&self) -> ! {
        static ENDING: AtomicBool = AtomicBool::new(false);
        if ENDING.swap(true, Ordering::SeqCst) {
            loop {
                thread::park();
            }
        }
        let until = Instant::now() + Duration::from_secs(2);
        let wait = |done: &dyn Fn() -> bool| {
            while !done() && Instant::now() < until {
                thread::sleep(Duration::from_millis(50));
            }
        };
        // Also when the chat or the whole daemon was killed: no voice and no microphone stays open.
        let _ = send(
            &self.writer,
            &json!({ "id": "hang-up", "method": "thread/realtime/stop",
            "params": { "threadId": self.thread } }),
        );
        let running = self.turn.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(turn) = running {
            let interrupt = json!({ "id": "interrupt", "method": "turn/interrupt",
                "params": { "threadId": self.thread, "turnId": turn } });
            if send(&self.writer, &interrupt).is_ok() {
                wait(&|| self.turn.lock().unwrap_or_else(|e| e.into_inner()).is_none());
            }
        }
        let clean = json!({ "id": "clean", "method": "thread/backgroundTerminals/clean",
            "params": { "threadId": self.thread } });
        if send(&self.writer, &clean).is_ok() {
            wait(&|| self.cleaned.load(Ordering::SeqCst));
        }
        let open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        let lines: Vec<Event> = open.keys().map(|id| Event::QuestionEnd { id: id.clone() }).collect();
        let _ = crate::append(&self.events, &lines);
        process::exit(0)
    }
}

fn option(id: usize, label: &str, description: &str) -> Value {
    json!({ "id": id.to_string(), "label": cut(label, LONGEST_LABEL), "description": cut(description, LONGEST_DESCRIPTION) })
}

/// At most `most` bytes.
pub fn cut(text: &str, most: usize) -> String {
    if text.len() <= most {
        return text.to_string();
    }
    let mut end = most - '…'.len_utf8();
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// One part with options that each answer Codex with a whole result.
fn choice(header: &str, text: String, options: Vec<(String, Value)>) -> (Value, Parts) {
    let shown: Vec<Value> = options.iter().enumerate().map(|(i, (label, _))| option(i, label, "")).collect();
    let line = json!({ "header": cut(header, LONGEST_LABEL), "text": cut(&text, LONGEST_TEXT), "link": null,
        "parts": [{ "id": "choice", "text": "", "secret": false, "other": false, "options": shown }] });
    (line, vec![("choice".into(), options.into_iter().map(|(_, result)| result).collect())])
}

/// The question line for the window and the answers, the same words as in Codex's TUI.
fn question(method: &str, params: &Value) -> Option<(Value, Parts)> {
    let reason = params["reason"].as_str().map(|r| format!("\n\nReason: {r}")).unwrap_or_default();
    match method {
        "item/commandExecution/requestApproval" => {
            // As Codex's TUI shows it, without the shell around it.
            let actions: Vec<&str> = params["commandActions"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|a| a["command"].as_str())
                .collect();
            let command = match actions.as_slice() {
                [] => params["command"].as_str().unwrap_or("a command").to_string(),
                actions => actions.join(" && "),
            };
            let cwd = params["cwd"].as_str().map(|cwd| format!("\nin {cwd}")).unwrap_or_default();
            let host = params["networkApprovalContext"]["host"].as_str();
            let decisions = match params["availableDecisions"].as_array() {
                Some(decisions) => decisions.clone(),
                None => vec![json!("accept"), json!("cancel")],
            };
            let options = decisions.iter().filter_map(|decision| {
                let label: String = match decision.as_str() {
                    Some("accept") if host.is_some() => "Yes, just this once".into(),
                    Some("accept") => "Yes, proceed".into(),
                    Some("acceptForSession") if host.is_some() => {
                        "Yes, and allow this host for this conversation".into()
                    }
                    Some("acceptForSession") => {
                        "Yes, and don't ask again for this command in this session".into()
                    }
                    Some("decline") => "No, continue without running it".into(),
                    Some("cancel") => "No, and tell Codex what to do differently".into(),
                    _ => match &decision["applyNetworkPolicyAmendment"]["network_policy_amendment"]["action"]
                    {
                        Value::String(action) if action == "allow" => {
                            "Yes, and allow this host in the future".into()
                        }
                        Value::String(_) => "No, and block this host in the future".into(),
                        _ => {
                            let words = decision["acceptWithExecpolicyAmendment"]["execpolicy_amendment"]
                                .as_array()?
                                .iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>();
                            let prefix = match words.as_slice() {
                                [_, "-lc", script] => script.to_string(),
                                words => words.join(" "),
                            };
                            if prefix.contains('\n') {
                                return None;
                            }
                            format!("Yes, and don't ask again for commands that start with `{prefix}`")
                        }
                    },
                };
                Some((label, json!({ "decision": decision })))
            });
            let text = match host {
                Some(host) => format!("Allow network access to {host}?\n{command}{cwd}{reason}"),
                None => format!("Asks to run: {command}{cwd}{reason}"),
            };
            Some(choice("Codex asks to run a command", text, options.collect()))
        }
        "item/fileChange/requestApproval" => {
            let root = params["grantRoot"]
                .as_str()
                .map(|root| format!("\nWrite access to {root}"))
                .unwrap_or_default();
            let options = [
                ("Yes, proceed", "accept"),
                ("Yes, and don't ask again for these files", "acceptForSession"),
                ("No, and tell Codex what to do differently", "cancel"),
            ];
            let options = options.map(|(label, decision)| (label.into(), json!({ "decision": decision })));
            Some(choice(
                "Codex asks to change files",
                format!("Codex wants to change files.{root}{reason}"),
                options.into(),
            ))
        }
        "item/permissions/requestApproval" => {
            let asked = &params["permissions"];
            let text = format!("Codex asks for more permissions:\n{asked}{reason}");
            let options = [
                ("Yes, grant these permissions for this turn", asked.clone(), "turn"),
                ("Yes, grant these permissions for this session", asked.clone(), "session"),
                ("No, continue without permissions", json!({}), "turn"),
            ];
            let options = options.map(|(label, granted, scope)| {
                (label.into(), json!({ "permissions": granted, "scope": scope }))
            });
            Some(choice("Codex asks for permissions", text, options.into()))
        }
        "item/tool/requestUserInput" => {
            let questions = params["questions"].as_array()?;
            let mut parts = Vec::new();
            let mut shown = Vec::new();
            for asked in questions {
                let id = asked["id"].as_str()?;
                let options = asked["options"].as_array().cloned().unwrap_or_default();
                let labels: Vec<Value> = options.iter().map(|o| o["label"].clone()).collect();
                shown.push(json!({ "id": id, "secret": asked["isSecret"] == true, "other": asked["isOther"] == true
                        || options.is_empty(),
                    "text": cut(&format!("{}: {}", asked["header"].as_str()?, asked["question"].as_str()?), LONGEST_TEXT),
                    "options": options.iter().enumerate().map(|(i, o)| {
                        option(i, o["label"].as_str().unwrap_or_default(), o["description"].as_str().unwrap_or_default())
                    }).collect::<Vec<_>>() }));
                parts.push((id.to_string(), labels));
            }
            let header = match questions.as_slice() {
                [one] => one["header"].as_str().unwrap_or("Codex asks").to_string(),
                more => format!("Codex asks {} questions", more.len()),
            };
            Some((
                json!({ "header": cut(&header, LONGEST_LABEL), "text": "", "link": null, "parts": shown }),
                parts,
            ))
        }
        "mcpServer/elicitation/request" => elicitation(params),
        _ => None,
    }
}

/// A form of an MCP server, like Computer Use's "Allow Computer Use to use sw8shop?". Only a form
/// without fields is answered here; the others show where to answer them.
fn elicitation(params: &Value) -> Option<(Value, Parts)> {
    let server = params["serverName"].as_str().unwrap_or("An MCP server");
    let message = params["message"].as_str().unwrap_or_default();
    let header = format!("{server} asks");
    let fields = params["requestedSchema"]["properties"].as_object().map_or(0, |f| f.len());
    if params["mode"] != "form" || fields > 0 {
        let link = params["url"].as_str().filter(|url| url.starts_with("https://"));
        return Some((
            json!({ "header": cut(&header, LONGEST_LABEL), "text": cut(message, LONGEST_TEXT), "link": link,
                "parts": [], "answerable": false }),
            Vec::new(),
        ));
    }
    let meta = &params["_meta"];
    let tool = meta["codex_approval_kind"] == "mcp_tool_call";
    let persist = |mode: &str| match &meta["persist"] {
        Value::String(value) => value == mode,
        Value::Array(values) => values.iter().any(|value| value == mode),
        _ => false,
    };
    let accept = |persist: Option<&str>| json!({ "action": "accept", "content": {}, "_meta": persist.map(|mode| json!({ "persist": mode })) });
    let mut options = vec![("Allow".to_string(), accept(None))];
    if persist("session") {
        options.push(("Allow for this session".into(), accept(Some("session"))));
    }
    if persist("always") {
        options.push(("Always allow".into(), accept(Some("always"))));
    }
    if !tool {
        options.push(("Deny".into(), json!({ "action": "decline", "content": null, "_meta": null })));
    }
    let cancel = tool.then(|| json!({ "codex_approval_cancellation_reason": "user" }));
    options.push(("Cancel".into(), json!({ "action": "cancel", "content": null, "_meta": cancel })));
    Some(choice(&header, message.to_string(), options))
}

/// The result for Codex from the window's answers, in the form of Codex's TUI.
fn reply(waiting: &Waiting, answers: &Value) -> Result<Value> {
    let pick = |part: &str| -> Result<Result<usize, String>> {
        let answer = &answers[part];
        if let Some(text) = answer["text"].as_str() {
            return Ok(Err(text.to_string()));
        }
        let option = answer["option"].as_str().context("an answer without an option")?;
        Ok(Ok(option.parse().context("an unknown option")?))
    };
    if waiting.method != "item/tool/requestUserInput" {
        let (part, results) = waiting.parts.first().context("this question has no answers here")?;
        let chosen = pick(part)?.map_err(|_| anyhow!("this question takes one of its options"))?;
        return results.get(chosen).cloned().context("an unknown option");
    }
    let mut all = serde_json::Map::new();
    for (part, labels) in &waiting.parts {
        let given = match pick(part)? {
            Ok(chosen) => vec![labels.get(chosen).cloned().context("an unknown option")?],
            Err(text) if labels.is_empty() => vec![json!(format!("user_note: {text}"))],
            Err(text) => vec![json!(OTHER), json!(format!("user_note: {text}"))],
        };
        all.insert(part.clone(), json!({ "answers": given }));
    }
    Ok(json!({ "answers": all }))
}

/// `<command> answer`: hands the window's answer to the link of that start.
pub fn answer(runtime: &Path, question: &str, answers: &BTreeMap<String, Answer>) -> Result<()> {
    let mut stream = UnixStream::connect(runtime.join(ANSWERS))
        .map_err(|_| anyhow!("This agent's Codex no longer runs."))?;
    writeln!(stream, "{}", json!({ "question": question, "answers": answers }))?;
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply)?;
    match reply.trim() {
        "ok" => Ok(()),
        "" => bail!("This agent's Codex did not take the answer."),
        reason => bail!("{reason}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ping_between_the_fragments_of_a_message_is_answered_apart() {
        let (link, mut server) = UnixStream::pair().unwrap();
        let writer = Arc::new(Mutex::new(link.try_clone().unwrap()));
        let mut connection = Connection { reader: link, writer, next: 0 };
        server.write_all(b"\x01\x04{\"a\"\x89\x00\x80\x03:1}").unwrap();
        assert_eq!(connection.receive().unwrap(), json!({ "a": 1 }));
        let mut pong = [0; 2];
        server.read_exact(&mut pong).unwrap();
        assert_eq!(pong, [0x8a, 0x80]);
    }
}
