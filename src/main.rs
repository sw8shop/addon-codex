//! Runs the installed Codex as an agent of sw8shop, also the setup agent of a draft. The daemon calls it with
//! the verbs in `main`. An agent's terminal runs `run <file>`, which starts `link <file>`, and Codex runs
//! `free <file>`. It never sees a login: the official CLI signs in and reads its own credentials.
//!
//! Agents run on the user's shared Codex server, the one of the Codex apps and Remote Control. If it does
//! not run, `launch` starts it as Codex's TUI does, and it runs on without sw8shop. The link opens the
//! conversation there and names its id before the terminal shows it.

mod account;
mod call;
mod chat;
mod clock;
mod context;
mod free;
mod import;
mod kept;
mod link;
mod plan;
mod read;
mod search;
mod server;
mod tools;
mod trust;
mod update;

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{self, BufRead, BufReader, Read, Write},
    path::Path,
    process::{Command, ExitCode, Stdio},
    thread,
};
use sw8_contract::agent::{Ask, Controlled, Event, Forget, Launch, Plain, Tone};
use uuid::Uuid;

const SANDBOX: &str = include_str!("../notes/prompts/codex-sandbox.md");
const SETUP_AGENT: &str = include_str!("../notes/prompts/codex-setup.md");
const SIGNED_OUT: &str = "Not signed in at the last start. After you sign in, start the agent again.";

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let outcome = match args[..] {
        ["launch"] => ask().and_then(|ask| launch(&ask)).and_then(print),
        ["control", id] => ask().and_then(|_| control(id)).and_then(print),
        ["plan", "check"] => plan::check().and_then(print),
        ["forget"] => forget().and_then(print),
        ["answer"] => ask().and_then(|ask| answer(&ask)).and_then(print),
        ["history"] => asked().and_then(|asked| import::history(&asked)).and_then(print),
        ["import"] => asked().and_then(|asked| import::import(&asked)).and_then(print),
        ["read"] => asked().and_then(|asked| read::read(&asked)).and_then(print),
        ["search"] => asked().and_then(|asked| print(search::search(&asked))),
        ["usage"] => asked().and_then(|asked| account::usage(&asked)).and_then(print),
        ["update"] => asked().and_then(update::run),
        ["chat"] => chat::run(),
        ["setup"] => account::page(),
        ["run", file] => run(Path::new(file)),
        ["link", file] => serve(Path::new(file)),
        ["free", file] => free::answer(Path::new(file)),
        _ => Err(anyhow!(
            "use launch, control ID, plan check, forget, answer, history, import, read, search, usage, update, chat, setup or run FILE"
        )),
    };
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e:#}");
            ExitCode::from(1)
        }
    }
}

fn print(answer: impl Serialize) -> Result<()> {
    println!("{}", serde_json::to_string(&answer)?);
    Ok(())
}

fn asked<T: serde::de::DeserializeOwned>() -> Result<T> {
    serde_json::from_reader(io::stdin()).context("the request of sw8shop")
}

fn ask() -> Result<Ask> {
    let ask: Ask = asked()?;
    knows(ask.contract, 1)?;
    Ok(ask)
}

/// The number that the daemon puts into a request. Another one means another form of the request.
fn knows(given: impl Into<i64>, known: i64) -> Result<()> {
    let given = given.into();
    if given != known {
        bail!("this addon does not know contract {given}");
    }
    Ok(())
}

/// The id of a conversation names files: a path in it could write outside the project.
fn is_id(text: &str) -> bool {
    Uuid::parse_str(text).is_ok_and(|uuid| uuid.to_string() == text)
}

fn launch(ask: &Ask) -> Result<Launch> {
    let (Some(runtime), Some(events)) = (&ask.runtime, &ask.events) else {
        bail!("a launch needs its runtime folder");
    };
    let questions = [("account/read", json!({})), ("config/read", json!({}))];
    let (version, answers) = server::ask(&questions)?;
    let mut answers = answers.into_iter();
    let account = server::account(answers.next().context("no account")?)?;
    if !account.signed_in {
        let lines = [signal("login", "Login", SIGNED_OUT, Tone::Attention), controls(&["sign_in"])];
        append(events, &lines)?;
        bail!("Codex is not signed in on this computer. Use \"Sign in\", then start the agent again.");
    }
    let config = answers.next().context("no config")?.unwrap_or_default();
    // The link puts a new conversation into the project at once, also without a turn: an agent that never
    // worked opens the same one again. Before its first start, the session is only a token.
    let conversations = ask.data.join("conversations");
    let old = match ask.session.as_deref() {
        Some(session) => {
            if !is_id(session) {
                bail!("{session:?} is not an id of a Codex conversation");
            }
            let file = conversations.join(format!("{session}.jsonl"));
            match kept::open(&file) {
                Ok(_) => Some(session),
                // A link that came with a project could make Codex write anywhere.
                Err(e) if !kept::missing(&e) => return Err(e),
                Err(_) if ask.used => {
                    append(events, &[Event::ConversationMissing])?;
                    bail!(
                        "The conversation {session} of this agent is not in the project: {} is missing. The \
                         agent's settings stay as they are",
                        file.display()
                    )
                }
                Err(_) => None,
            }
        }
        None => None,
    };

    let socket = match link::running_socket() {
        Some(socket) => socket,
        None if config["config"]["features"]["daemon_auto_start"] == false => bail!(
            "Codex's shared server does not run, and daemon_auto_start is off in your Codex settings, so \
             sw8shop does not start it. Turn daemon_auto_start on or start the server yourself, then start the \
             agent again"
        ),
        None => link::start_server()?,
    };
    let expected = old.map_or_else(|| Uuid::new_v4().to_string(), String::from);
    let run = runtime.join(link::RUN);
    let open = link::Open {
        socket,
        runtime: runtime.clone(),
        events: events.clone(),
        expected: expected.clone(),
        old: old.map(String::from),
        fork: ask.fork,
        conversations,
        name: ask.agent.name.clone(),
        model: ask.agent.model.clone(),
        effort: ask.agent.effort.clone(),
        auto_compact: ask.agent.auto_compact,
        instructions: instructions(ask, &config["config"]),
        free: ask.free.clone(),
        program: ask.program.clone(),
        new_folder: ask.new_folder,
        draft: ask.draft.is_some(),
        permission: ask
            .options
            .get("permission")
            .filter(|chosen| chat::PERMISSIONS.iter().any(|p| p.id == chosen.as_str()))
            .map_or(chat::DEFAULT_PERMISSION, String::as_str)
            .into(),
        // Only where the user chose no Windows sandbox, also not with Codex's older feature keys.
        unelevated: cfg!(windows)
            && config["config"]["windows"]["sandbox"].is_null()
            && [
                "elevated_windows_sandbox",
                "experimental_windows_sandbox",
                "enable_experimental_windows_sandbox",
            ]
            .iter()
            .all(|key| config["config"]["features"][*key] != true),
    };
    fs::write(&run, serde_json::to_vec(&open)?)?;
    let program = utf8(&env::current_exe()?)?;
    let signed_in = signal("login", "Login", "Signed in", Tone::Ok);
    append(events, &[Event::Version { version }, signed_in, controls(&[])])?;
    Ok(Launch {
        argv: vec![program, "run".into(), utf8(&run)?],
        env: Default::default(),
        session: expected,
        setup: None,
    })
}

/// The user's own ones first, then who the agent is: a member of the team, or the setup agent of a draft. Then
/// how it reaches sw8shop.
fn instructions(ask: &Ask, config: &Value) -> String {
    let ours = match &ask.draft {
        Some(draft) => {
            let addons: Vec<String> = draft
                .addons
                .iter()
                .map(|a| match &a.description {
                    Some(description) => format!("- {}: {}. {description}", a.id, a.name),
                    None => format!("- {}: {}", a.id, a.name),
                })
                .collect();
            template(SETUP_AGENT).replace("{addons}", &addons.join("\n"))
        }
        None => ask.prompts.identity.clone(),
    };
    let ours = format!("{}\n\n{}", ours.trim_end(), template(SANDBOX));
    match config["developer_instructions"].as_str().filter(|text| !text.trim().is_empty()) {
        Some(own) => format!("{own}\n\n{ours}"),
        None => ours,
    }
}

/// Becomes Codex's TUI on the shared server, so the terminal's program is Codex itself. The link
/// opens the conversation first and stays with the TUI.
fn run(file: &Path) -> Result<()> {
    let mut link = Command::new(env::current_exe()?)
        .args(["link".as_ref(), file.as_os_str()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut id = String::new();
    let mut says = BufReader::new(link.stdout.take().context("no output")?);
    says.read_line(&mut id)?;
    if let Some(question) = id.strip_prefix(link::ASKS) {
        link::ask_in_terminal(file, question.trim().into())?;
        id.clear();
        says.read_line(&mut id)?;
    }
    if id.trim().is_empty() {
        let mut why = String::new();
        link.stderr.take().context("no errors")?.read_to_string(&mut why)?;
        bail!("{}", why.trim());
    }
    // Only the shared server: without it, Codex fails here and starts nothing of its own.
    let mut codex = Command::new("codex");
    // Codex's update dialog would hold the agent at every start until somebody answers it in the terminal.
    let quiet = ["-c", "check_for_update_on_startup=false"];
    Err(sw8_platform::become_program(codex.args(["resume", id.trim(), "--remote", "unix://"]).args(quiet)))
        .context("codex")
}

/// `link`: the id on the first line of the output, then nothing more; it ends with the TUI.
fn serve(file: &Path) -> Result<()> {
    let id = link::open(&serde_json::from_slice(&fs::read(file)?)?)?;
    println!("{id}");
    io::stdout().flush()?;
    loop {
        thread::park();
    }
}

/// The window's answer to a question of this agent's Codex.
fn answer(ask: &Ask) -> Result<Value> {
    let (Some(runtime), Some(question), Some(answers)) = (&ask.runtime, &ask.question, &ask.answers) else {
        bail!("the answer needs the running start, its question and the answers");
    };
    link::answer(runtime, question, answers)?;
    Ok(json!({}))
}

fn control(id: &str) -> Result<Controlled> {
    match id {
        "sign_in" => {
            let argv = ["codex", "login", "--device-auth"].map(String::from).into();
            Ok(Controlled { terminal: Some(Plain { argv }), ..Default::default() })
        }
        _ => bail!("there is no control {id:?}"),
    }
}

/// Nothing of Codex's to delete.
fn forget() -> Result<Value> {
    let ask: Forget = asked()?;
    knows(ask.contract, 1)?;
    // The conversation is a file in the draft's folder, which sw8shop deletes with the draft. Codex's own
    // delete refuses a file outside Codex's folders.
    Ok(json!({}))
}

/// The part of a prompt file that the product uses.
fn template(file: &'static str) -> &'static str {
    file.split_once("\n<!-- prompt -->\n").expect("each prompt file has the line <!-- prompt -->").1
}

fn signal(id: &str, label: &str, text: &str, tone: Tone) -> Event {
    Event::Signal { id: id.into(), label: label.into(), text: Some(text.into()), tone, switch: None }
}

fn controls(ids: &[&str]) -> Event {
    Event::Controls { ids: ids.iter().map(|id| id.to_string()).collect() }
}

/// With one write, so a reader never sees half of two lines.
pub fn append(events: &Path, lines: &[Event]) -> Result<()> {
    let mut text = String::new();
    for line in lines {
        text += &serde_json::to_string(line)?;
        text.push('\n');
    }
    let mut file = fs::OpenOptions::new().create(true).append(true).open(events)?;
    Ok(file.write_all(text.as_bytes())?)
}

fn utf8(path: &Path) -> Result<String> {
    Ok(path.to_str().with_context(|| format!("{} is not UTF-8", path.display()))?.to_string())
}
