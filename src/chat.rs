//! `chat`: the agent's conversation for the window, beside its terminal. It is one more client of the
//! shared Codex server on the agent's conversation, as Codex's own apps are, so the TUI in the terminal
//! keeps running and shows the same turns. The questions of Codex keep their path through the link.

use crate::call::{self, Said, Sign, Talk};
use crate::clock::{self, Clock};
use crate::context::{self, Background, Tokens};
use crate::link::{self, Connection};
use crate::plan;
use crate::search;
use crate::server;
use crate::tools::Tools;
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    process,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc::{Sender, channel},
    },
    thread,
    time::Duration,
};
use sw8_contract::{
    agent::{Ask, Choice, Event, Model},
    chat::{
        ChatIn, ChatOut, Context as Filled, Item, PlanLimit, Problem, Settings, Status, Step, UsageWindow,
        Withdrawn,
    },
};
use sw8_platform::UnixStream;

/// A page of items must stay far below one frame of the daemon.
const LONGEST_DETAIL: usize = 64 * 1024;
/// Codex answers a request at once; one that hangs would hold the chat forever.
const LONGEST_ANSWER: Duration = Duration::from_secs(30);
/// The turns that Codex reads at once from the history.
const TURNS: u32 = 10;
/// The addon's name for the three settings of Codex that decide what an agent may do alone.
pub struct Permission {
    pub id: &'static str,
    name: &'static str,
    pub reviewer: &'static str,
    /// The sandbox as Codex names it at a start.
    pub sandbox: &'static str,
    /// The same as Codex names it in a change of settings.
    kind: &'static str,
}

impl Permission {
    /// Codex's approval policy. In a sandbox Codex itself asks the reviewer or the user to run a command that
    /// the sandbox blocked, such as `sw8shop` on its daemon's socket or a commit in `.git`, outside it. Under
    /// `on-request` only the model can ask, and an agent stopped at the first refusal instead.
    pub fn policy(&self) -> Value {
        match self.sandbox {
            "danger-full-access" => "never".into(),
            _ => json!({ "granular": { "sandbox_approval": true, "rules": true, "skill_approval": true,
                "request_permissions": true, "mcp_elicitations": true } }),
        }
    }
}

pub const DEFAULT_PERMISSION: &str = "approve-for-me";

const FULL_ACCESS: &str = "full-access";

pub const PERMISSIONS: [Permission; 4] = [
    Permission {
        id: "read-only",
        name: "Read only",
        reviewer: "user",
        sandbox: "read-only",
        kind: "readOnly",
    },
    Permission {
        id: "ask",
        name: "Ask me",
        reviewer: "user",
        sandbox: "workspace-write",
        kind: "workspaceWrite",
    },
    Permission {
        id: DEFAULT_PERMISSION,
        name: "Approve for me",
        reviewer: "auto_review",
        sandbox: "workspace-write",
        kind: "workspaceWrite",
    },
    Permission {
        id: FULL_ACCESS,
        name: "Full access",
        reviewer: "user",
        sandbox: "danger-full-access",
        kind: "dangerFullAccess",
    },
];

pub fn run() -> Result<()> {
    let mut first = String::new();
    io::stdin().read_line(&mut first)?;
    let ask: Ask = serde_json::from_str(&first).context("the request of sw8shop")?;
    crate::knows(ask.contract, 1)?;
    match open(&ask) {
        Ok(chat) => chat.serve(),
        Err(e) => {
            out(&ChatOut::Problem(Problem { text: format!("{e:#}"), ..Problem::default() }));
            Ok(())
        }
    }
}

/// Joins the conversation that the agent's terminal opened. It never opens one itself: that would
/// load it without the settings of the agent's start.
fn open(ask: &Ask) -> Result<Chat> {
    let events = ask.events.as_deref().context("the chat needs the events of the agent's start")?;
    // Right after a start the terminal may not have opened it yet. The daemon ends this program with the
    // terminal.
    let thread = loop {
        if let Some(id) = opened(events) {
            break id;
        }
        thread::sleep(Duration::from_millis(200));
    };
    let socket =
        link::running_socket().context("Codex's shared server does not run. Start the agent first.")?;
    let mut connection = Connection::open(&socket)?;
    let loaded = connection.call("thread/loaded/list", json!({}))?;
    if !loaded["data"].as_array().into_iter().flatten().any(|id| *id == thread.as_str()) {
        bail!("This agent's Codex does not run. Start the agent first.");
    }
    let resumed = connection.call("thread/resume", json!({ "threadId": thread, "excludeTurns": true }))?;
    let config = connection.call("config/read", json!({}))?;
    let list = connection.call("model/list", json!({ "limit": 100 }))?;
    let (models, efforts) = plan::choices(&config, &list);
    let chat = Chat {
        thread: thread.clone(),
        name: ask.agent.name.clone(),
        project: ask.project.name.clone(),
        root: ask.project.root.clone(),
        runtime: ask.runtime.clone(),
        folder: ask.folder.clone(),
        program: ask.program.clone(),
        conversations: ask.data.join("conversations"),
        writer: connection.writer.clone(),
        waiting: Arc::default(),
        next: Arc::default(),
        state: Arc::new(Mutex::new(State { models, efforts, ..State::default() })),
        voice: Arc::default(),
    };
    let (tokens, at) = context::last(&chat.conversations.join(format!("{thread}.jsonl")));
    out(&ChatOut::Session { id: thread });
    {
        let mut state = chat.lock();
        state.settings(&resumed, &resumed["reasoningEffort"], &resumed["sandbox"]);
        out(&ChatOut::Settings(state.shown()));
        // The link has it from the start of the turn. Between two turns there is none.
        let running = chat.runtime.as_ref().and_then(|runtime| fs::read(runtime.join(clock::FILE)).ok());
        state.clock = running.and_then(|clock| serde_json::from_slice(&clock).ok());
        state.status(&resumed["thread"]["status"]);
        state.tokens.now = tokens;
        if tokens.is_some() {
            state.context(at);
        }
    }
    // A chat waits as long as the conversation is quiet.
    connection.reader.set_read_timeout(None)?;
    let reading = chat.clone();
    thread::spawn(move || reading.read(connection));
    chat.hang_up();
    // Before the limits: an update of theirs can arrive at any time, and waits for the name.
    let account = server::usage_account(chat.call("account/read", json!({})));
    chat.lock().account = account;
    if let Ok(limits) = chat.call("account/rateLimits/read", Value::Null) {
        chat.limit(&limits["rateLimits"]);
        match limits["rateLimitsByLimitId"].as_object() {
            Some(each) => each.values().for_each(|limit| chat.usage(limit)),
            None => chat.usage(&limits["rateLimits"]),
        }
    }
    chat.join_background();
    // A message that the window sends again after a new start of this program counts once.
    let recent = chat.call("thread/turns/list", chat.page(None)).unwrap_or_default();
    // Newest first.
    let turns = recent["data"].as_array().into_iter().flatten().rev();
    let items = turns.flat_map(|turn| turn["items"].as_array().into_iter().flatten());
    let sent = items.clone().flat_map(|item| split(item).unwrap_or_else(|| vec![item.clone()]));
    let sent: Vec<String> = sent.filter_map(|item| item["clientId"].as_str().map(String::from)).collect();
    let mut state = chat.lock();
    state.sent.extend(sent);
    state.said.before(items);
    drop(state);
    Ok(chat)
}

/// The conversation that the link of this start opened. It writes the line once Codex has it loaded, also
/// for a new or forked one, whose id the daemon does not know yet.
fn opened(events: &Path) -> Option<String> {
    let lines = std::fs::read_to_string(events).ok()?;
    let mut sessions = lines.lines().filter_map(|line| match serde_json::from_str(line) {
        Ok(Event::Session { id, .. }) => Some(id),
        _ => None,
    });
    sessions.next_back()
}

#[derive(Default)]
struct Compacting {
    by: Option<String>,
    turn: Option<String>,
    numbers: (Option<u64>, Option<u64>),
}

#[derive(Default)]
pub struct State {
    turn: Option<String>,
    /// The state, since when, the start of its turn without the waiting, and whether work runs without a turn.
    shown: Option<(String, u64, Option<u64>, bool)>,
    background: Background,
    /// The messages of the turn that were typed in the terminal. A chat that joins later counts from there.
    typed: usize,
    clock: Option<Clock>,
    tokens: Tokens,
    /// The compaction that sw8shop asked for and that did not end yet.
    compacting: Option<Compacting>,
    model: Option<String>,
    effort: Option<String>,
    permission: Option<String>,
    models: Vec<Model>,
    efforts: Vec<Choice>,
    /// The ids of the window's messages that Codex has.
    sent: HashSet<String>,
    /// The messages that the model has not read yet, oldest first. Codex drops them when their turn stops.
    unread: Vec<Unread>,
    /// The turn that ended last.
    ended: Option<String>,
    /// The Interrupt that waits for the end of the turn.
    stopping: Option<Sender<Vec<Unread>>>,
    /// The Interrupt sends the messages of the turn again.
    keeping: bool,
    history: History,
    pub talk: Option<Talk>,
    /// Ready before a call, so that the call does not wait for Codex's history.
    pub said: Said,
    /// Codex may have a voice conversation of this chat open.
    pub open: bool,
    /// Who talks with Codex about the voice now.
    pub signs: Option<Sender<Sign>>,
    limit: Option<PlanLimit>,
    /// The CLI's name for the account. `None` until it is known, and no usage goes out before.
    account: Option<Option<String>>,
    /// What Codex said last of each of its limits.
    limits: BTreeMap<String, Value>,
    usage: Vec<UsageWindow>,
}

struct Unread {
    id: String,
    text: String,
    paths: Vec<PathBuf>,
    /// The turn that took it, once Codex has said which.
    turn: Option<String>,
}

impl State {
    fn settings(&mut self, settings: &Value, effort: &Value, sandbox: &Value) {
        self.model = settings["model"].as_str().map(String::from);
        self.effort = effort.as_str().map(String::from);
        let reviewer = match settings["approvalsReviewer"].as_str() {
            Some("guardian_subagent") => Some("auto_review"),
            reviewer => reviewer,
        };
        let now = (&settings["approvalPolicy"], reviewer, sandbox["type"].as_str());
        self.permission = PERMISSIONS
            .iter()
            .find(|p| now == (&p.policy(), Some(p.reviewer), Some(p.kind)))
            .map(|p| p.id.to_string());
    }

    fn shown(&self) -> Settings {
        let permissions =
            PERMISSIONS.iter().map(|p| Choice { id: p.id.to_string(), name: p.name.to_string() });
        Settings {
            model: self.model.clone(),
            effort: self.effort.clone(),
            permission: self.permission.clone(),
            models: self.models.clone(),
            efforts: self.efforts.clone(),
            permissions: permissions.collect(),
            // Approve for me asks too: its reviewer can refuse.
            unasked: vec![FULL_ACCESS.into()],
        }
    }

    fn status(&mut self, status: &Value) {
        let waits = waits(status);
        if let Some(clock) = &mut self.clock {
            clock.waits(waits, clock::now());
        }
        let state = match status["type"].as_str() {
            Some("active") if waits => "waiting",
            Some("active") => "working",
            _ => "idle",
        };
        self.show(state);
    }

    pub fn waits(&self) -> bool {
        self.shown.as_ref().is_some_and(|(shown, ..)| shown == "waiting")
    }

    fn context(&self, at: Option<u64>) {
        out(&ChatOut::Context(Filled { tokens: self.tokens.now, model: self.model.clone(), at }));
    }

    fn show(&mut self, state: &str) {
        let turn = self.clock.as_ref().filter(|_| state != "idle").map(Clock::moved);
        let background = state == "idle" && self.background.open();
        let same = self.shown.as_ref().filter(|(shown, ..)| shown == state);
        if same.is_some_and(|(_, _, moved, ran)| (*moved, *ran) == (turn, background)) {
            return;
        }
        let since = same.map_or_else(now, |(_, since, ..)| *since);
        self.shown = Some((state.to_string(), since, turn, background));
        out(&ChatOut::Status(Status { state: state.to_string(), since, turn, background }));
    }

    /// Sends the status again if the open work changed it.
    fn reshow(&mut self) {
        if let Some((shown, ..)) = self.shown.clone() {
            self.show(&shown);
        }
    }
}

#[derive(Clone)]
pub struct Chat {
    pub thread: String,
    pub name: String,
    pub project: String,
    /// The project's folder.
    pub root: PathBuf,
    pub runtime: Option<PathBuf>,
    /// Where Codex starts, for the settings that hold there.
    folder: PathBuf,
    /// The program of this sw8shop.
    program: PathBuf,
    pub conversations: PathBuf,
    pub writer: Arc<Mutex<UnixStream>>,
    waiting: Arc<Mutex<HashMap<String, Sender<Result<Value>>>>>,
    next: Arc<AtomicU64>,
    state: Arc<Mutex<State>>,
    pub voice: Arc<Mutex<()>>,
}

impl Chat {
    pub fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The window's lines, until it closes the chat. The agent goes on in its terminal.
    fn serve(self) -> Result<()> {
        for line in io::stdin().lines() {
            let Ok(asked) = serde_json::from_str::<ChatIn>(&line?) else { continue };
            if let Err(e) = self.take(asked) {
                out(&ChatOut::Item(notice(
                    &uuid::Uuid::new_v4().to_string(),
                    &format!("Codex did not take this: {e:#}"),
                )));
            }
        }
        self.hang_up();
        Ok(())
    }

    fn take(&self, asked: ChatIn) -> Result<()> {
        match asked {
            ChatIn::Send { id, text, paths } => {
                if !self.lock().sent.insert(id.clone()) {
                    return Ok(());
                }
                let input = input(&text, &paths);
                let params = json!({ "threadId": self.thread, "input": input, "clientUserMessageId": id });
                self.lock().unread.push(Unread { id: id.clone(), text, paths, turn: None });
                // Codex starts a turn, or takes the message into the running one at its next step. A review or
                // a compaction that the user started takes none: the first line with this id then says why.
                if let Err(e) = self.ask(&format!("send-{id}"), "turn/start", params) {
                    let mut state = self.lock();
                    state.sent.remove(&id);
                    state.unread.retain(|unread| unread.id != id);
                    drop(state);
                    // Codex names the kind of turn only in the debug text of its reason.
                    let e = format!("{e:#}");
                    let text = if e.contains("turn_kind: Review") {
                        "Codex runs a review (/review) and takes no message until it ends. Send it again then.".into()
                    } else if e.contains("turn_kind: Compact") {
                        "Codex compacts the conversation (/compact) and takes no message until it ends. Send it again then."
                            .into()
                    } else {
                        format!("Codex did not take this message: {e}")
                    };
                    out(&ChatOut::Item(notice(&id, &text)));
                }
                Ok(())
            }
            // With nothing that waits there is nothing to send now.
            ChatIn::Interrupt { keep } if keep && self.lock().unread.is_empty() => {
                out(&ChatOut::Interrupted { withdrawn: Vec::new() });
                Ok(())
            }
            ChatIn::Interrupt { keep } => {
                let (tell, stopped) = channel();
                let (turn, running) = {
                    let mut state = self.lock();
                    state.stopping = Some(tell);
                    state.keeping = keep;
                    let idle = state.shown.as_ref().is_none_or(|(shown, ..)| shown == "idle");
                    (state.turn.clone(), state.turn.is_some() || !idle)
                };
                // A chat that joined during a turn did not see it start. Without an id Codex stops whatever
                // runs, as its TUI does before it knows the turn.
                let asked = json!({ "threadId": self.thread, "turnId": turn.unwrap_or_default() });
                let mut gone = match self.call("turn/interrupt", asked) {
                    // sw8shop waits 5 s for the answer.
                    Ok(_) if running => stopped.recv_timeout(Duration::from_secs(4)).unwrap_or_default(),
                    _ => stopped.try_recv().unwrap_or_default(),
                };
                {
                    let mut state = self.lock();
                    (state.stopping, state.keeping) = (None, false);
                }
                if keep && !gone.is_empty() {
                    match self.send_together(&gone) {
                        Ok(()) => gone.clear(),
                        Err(e) => {
                            eprintln!("Codex did not take the waiting messages: {e:#}");
                            gone.iter().for_each(not_read);
                        }
                    }
                }
                let withdrawn =
                    gone.into_iter().map(|u| Withdrawn { text: u.text, paths: u.paths }).collect();
                out(&ChatOut::Interrupted { withdrawn });
                Ok(())
            }
            ChatIn::Set { model, effort, permission, auto_compact } => {
                let problem = self.set(model, effort, permission).err().map(|e| format!("{e:#}"));
                // A conversation that Codex has loaded takes a new limit only at its next start.
                out(&ChatOut::Set { problem, later: auto_compact.is_some() });
                Ok(())
            }
            ChatIn::Compact { instructions, by } => {
                if let Err(e) = self.compact(instructions, by) {
                    let problem = Some(format!("{e:#}"));
                    out(&ChatOut::Compacted { before: None, after: None, problem });
                }
                Ok(())
            }
            ChatIn::CallStart { id, offer } => {
                self.call_start(id, offer);
                Ok(())
            }
            ChatIn::CallEnd { id } => {
                self.call_end(id);
                Ok(())
            }
            ChatIn::History { before, count, around, after } => {
                let from = From::new(before.as_deref(), around.as_deref(), after.as_deref());
                let (items, more, later) = self.history(from, count as usize)?;
                out(&ChatOut::History { items, more, later });
                Ok(())
            }
        }
    }

    /// The messages that a stop left unread, as one turn that Codex reads at once. Its id keeps them apart.
    fn send_together(&self, waiting: &[Unread]) -> Result<()> {
        let (mut parts, mut ids) = (Vec::new(), Vec::new());
        for unread in waiting {
            let own = input(&unread.text, &unread.paths);
            let text = own.iter().find_map(|part| part["text"].as_str()).unwrap_or_default();
            ids.push((&unread.id, own.len(), text.len()));
            parts.extend(own);
        }
        let id = format!("{TOGETHER}{}", serde_json::to_string(&ids)?);
        let params = json!({ "threadId": self.thread, "input": parts, "clientUserMessageId": id });
        self.call("turn/start", params).map(drop)
    }

    /// Codex answers at once, and the compaction is a turn of its own.
    fn compact(&self, instructions: Option<String>, by: Option<String>) -> Result<()> {
        if instructions.is_some_and(|text| !text.is_empty()) {
            bail!("Codex takes no instructions for a compaction. Compact without them.");
        }
        let marker = self.runtime.as_ref().map(|runtime| runtime.join(context::BY));
        if let (Some(marker), Some(by)) = (&marker, &by) {
            fs::write(marker, by)?;
        }
        self.lock().compacting = Some(Compacting { by, ..Compacting::default() });
        if let Err(e) = self.call("thread/compact/start", json!({ "threadId": self.thread })) {
            self.compacted();
            return Err(e);
        }
        Ok(())
    }

    /// Forgets the compaction that sw8shop asked for.
    fn compacted(&self) -> Option<Compacting> {
        if let Some(runtime) = &self.runtime {
            let _ = fs::remove_file(runtime.join(context::BY));
        }
        self.lock().compacting.take()
    }

    /// Codex takes all of it or nothing, for the next turns, and tells every client.
    fn set(&self, model: Option<String>, effort: Option<String>, permission: Option<String>) -> Result<()> {
        let mut params = json!({ "threadId": self.thread });
        let default = |value: &Option<String>| value.as_deref() == Some("");
        let given = |value: &Option<String>| value.clone().filter(|value| !value.is_empty());
        let (mut to_model, mut to_effort) = (given(&model), given(&effort));
        // Codex takes any name, and the agent's next turn then fails on it.
        {
            let state = self.lock();
            if let Some(model) = &to_model
                && !state.models.iter().any(|m| m.id == *model)
            {
                bail!("Codex has no model {model:?} here");
            }
        }
        if default(&model) || default(&effort) {
            let config = self.call("config/read", json!({ "cwd": self.folder }))?;
            let list = self.call("model/list", json!({ "limit": 100 }))?;
            let now = self.lock().model.clone();
            let of = if default(&model) { None } else { to_model.clone().or(now) };
            let (a_model, an_effort) = plan::defaults(&config, &list, of.as_deref(), to_effort.as_deref())?;
            if default(&model) {
                to_model = Some(a_model);
            }
            if default(&effort) {
                to_effort = Some(an_effort);
            }
        }
        if let Some(chosen) = &to_effort {
            let state = self.lock();
            let of = to_model.as_ref().or(state.model.as_ref());
            let efforts = match state.models.iter().find(|m| Some(&m.id) == of) {
                Some(model) => &model.efforts,
                None => &state.efforts,
            };
            // A default comes from Codex itself, also for a model that its list does not have.
            if !default(&effort) && !efforts.iter().any(|e| e.id == *chosen) {
                bail!("this model has no effort {chosen:?}");
            }
        }
        if let Some(model) = to_model {
            params["model"] = model.into();
        }
        if let Some(effort) = to_effort {
            params["effort"] = effort.into();
        }
        if let Some(permission) = permission {
            let id = if permission.is_empty() { DEFAULT_PERMISSION } else { &permission };
            let chosen = PERMISSIONS
                .iter()
                .find(|p| p.id == id)
                .with_context(|| format!("there is no permission {permission:?}"))?;
            params["approvalPolicy"] = chosen.policy();
            params["approvalsReviewer"] = chosen.reviewer.into();
            params["sandboxPolicy"] = json!({ "type": chosen.kind });
        }
        self.call("thread/settings/update", params)?;
        let mut chosen = link::chosen(&self.conversations, &self.thread);
        if let Some(model) = model {
            chosen.0 = Some(model).filter(|model| !model.is_empty());
        }
        if let Some(effort) = effort {
            chosen.1 = Some(effort).filter(|effort| !effort.is_empty());
        }
        // Codex has it already, so a file that cannot be written is no refusal.
        let _ = link::choose(&self.conversations, &self.thread, &chosen);
        Ok(())
    }

    /// Items oldest first, from what this chat read of the history, whether there are older ones, and newer
    /// ones. An item that it has not read yet, such as one that came live, makes it read again from the newest.
    fn history(&self, from: From, count: usize) -> Result<(Vec<Item>, bool, bool)> {
        let anchor = match from {
            From::Newest => None,
            From::Before(id) | From::Around(id) | From::After(id) => Some(id),
        };
        let known = anchor.is_some_and(|id| self.lock().history.items.iter().any(|item| item.id == id));
        // Around and after say whether newer ones exist, which only a new read knows.
        if !known || matches!(from, From::Around(_) | From::After(_)) {
            self.lock().history = History::default();
        }
        let at = loop {
            {
                let state = self.lock();
                let read = &state.history;
                match anchor {
                    None => break 0,
                    Some(id) => {
                        if let Some(at) = read.items.iter().position(|item| item.id == id) {
                            break at;
                        }
                        if read.done {
                            return Ok((Vec::new(), false, false));
                        }
                    }
                }
            }
            self.read_page()?;
        };
        // Newest first: a smaller index is a newer item.
        let (start, end) = match from {
            From::Newest => (0, count),
            From::Before(_) => (at + 1, at + 1 + count),
            From::Around(_) => {
                let start = at.saturating_sub(count.saturating_sub(1) / 2);
                (start, start + count)
            }
            From::After(_) => (at.saturating_sub(count), at),
        };
        loop {
            let state = self.lock();
            if state.history.items.len() >= end || state.history.done {
                break;
            }
            drop(state);
            self.read_page()?;
        }
        let state = self.lock();
        let read = &state.history;
        let end = read.items.len().min(end);
        // At the oldest end, newer ones fill the rest.
        let start = match from {
            From::Around(_) => start.min(end.saturating_sub(count)),
            _ => start.min(end),
        };
        let mut items = read.items[start..end].to_vec();
        items.reverse();
        let later = matches!(from, From::Around(_) | From::After(_)) && start > 0;
        Ok((items, end < read.items.len() || !read.done, later))
    }

    /// Newest first. Codex lists no items of a legacy conversation, only its turns.
    /// The work that was open before this chat joined. A Codex that cannot list it has none here.
    fn join_background(&self) {
        let list = |method, params| {
            let answer = self.call(method, params).unwrap_or_default();
            answer["data"].as_array().cloned().unwrap_or_default()
        };
        let terminals = list("thread/backgroundTerminals/list", json!({ "threadId": self.thread }));
        for id in terminals.iter().filter_map(|terminal| terminal["itemId"].as_str()) {
            let mut state = self.lock();
            state.background.runs(id, true);
            state.reshow();
        }
        for id in list("thread/loaded/list", json!({})).iter().filter_map(Value::as_str) {
            let read = self.call("thread/read", json!({ "threadId": id })).unwrap_or_default();
            if read["thread"]["parentThreadId"] == self.thread.as_str() {
                let mut state = self.lock();
                state.background.subagent(id, read["thread"]["status"]["type"] == "active");
                state.reshow();
            }
        }
    }

    fn page(&self, cursor: Option<String>) -> Value {
        json!({ "threadId": self.thread, "limit": TURNS, "sortDirection": "desc", "itemsView": "full",
            "cursor": cursor })
    }

    fn read_page(&self) -> Result<()> {
        let cursor = self.lock().history.cursor.clone();
        let page = self.call("thread/turns/list", self.page(cursor))?;
        let turns = || page["data"].as_array().into_iter().flatten();
        let ids: Vec<&str> = turns().filter_map(|turn| turn["id"].as_str()).collect();
        let mut tools = Tools::of(&self.conversations, &self.thread).read(&ids);
        let file = self.conversations.join(format!("{}.jsonl", self.thread));
        let mut answers = search::answers(&file, &ids);
        let mut items = Vec::new();
        for turn in turns() {
            let id = turn["id"].as_str().unwrap_or_default();
            let tools = tools.remove(id).unwrap_or_default();
            items.extend(whole(turn, tools, &answers.remove(id).unwrap_or_default()).into_iter().rev());
        }
        let mut state = self.lock();
        let read = &mut state.history;
        read.items.extend(items);
        read.cursor = page["nextCursor"].as_str().map(String::from);
        read.done = read.cursor.is_none();
        Ok(())
    }

    pub fn call(&self, method: &str, params: Value) -> Result<Value> {
        self.ask(&format!("chat-{}", self.next.fetch_add(1, Ordering::SeqCst)), method, params)
    }

    fn ask(&self, id: &str, method: &str, params: Value) -> Result<Value> {
        let (tell, answer) = channel();
        self.waiting.lock().unwrap_or_else(|e| e.into_inner()).insert(id.to_string(), tell);
        link::send(&self.writer, &json!({ "id": id, "method": method, "params": params }))?;
        let answer = answer.recv_timeout(LONGEST_ANSWER).map_err(|_| anyhow!("Codex did not answer"));
        self.waiting.lock().unwrap_or_else(|e| e.into_inner()).remove(id);
        answer?
    }

    /// Codex's messages for this conversation, as the window's lines.
    fn read(self, mut connection: Connection) {
        while let Ok(message) = connection.receive() {
            if let (Some(id), None) = (message["id"].as_str(), message.get("method")) {
                // The turn that took a message, read here before the end of that turn. The message is queued
                // until the model reads it, so that sw8shop keeps this program, which knows it, running.
                if let (Some(sent), Some(turn)) =
                    (id.strip_prefix("send-"), message["result"]["turn"]["id"].as_str())
                {
                    let ended = {
                        let mut state = self.lock();
                        if let Some(unread) = state.unread.iter_mut().find(|unread| unread.id == sent) {
                            unread.turn = Some(turn.into());
                            let item = Item {
                                id: unread.id.clone(),
                                kind: "user".into(),
                                text: unread.text.clone(),
                                state: Some("queued".into()),
                                paths: unread.paths.clone(),
                                at: now(),
                                ..Item::default()
                            };
                            out(&ChatOut::Item(item));
                        }
                        state.ended.as_deref() == Some(turn)
                    };
                    if ended {
                        self.withdraw(turn);
                    }
                }
                if let Some(tell) = self.waiting.lock().unwrap_or_else(|e| e.into_inner()).remove(id) {
                    let _ = tell.send(server::result(&message));
                }
                continue;
            }
            let params = &message["params"];
            // The only one here that belongs to no conversation. Other limits are for single models.
            if message["method"] == "account/rateLimits/updated" {
                let limits = &params["rateLimits"];
                if limits["limitId"].as_str().is_none_or(|id| id == "codex") {
                    self.limit(limits);
                }
                self.usage(limits);
                continue;
            }
            if params["threadId"] != self.thread.as_str() {
                if message["method"] == "thread/status/changed" {
                    let mut state = self.lock();
                    state.background.status(params);
                    state.reshow();
                }
                continue;
            }
            self.event(message["method"].as_str().unwrap_or_default(), params);
        }
        self.call_lost();
        out(&ChatOut::Problem(Problem {
            text: "Codex's shared server closed the connection.".into(),
            ..Problem::default()
        }));
        process::exit(0);
    }

    /// The messages that waited in a turn that ended: Codex dropped them with the stop.
    fn withdraw(&self, turn: &str) -> Vec<Unread> {
        let (gone, keeping): (Vec<Unread>, bool) = {
            let mut state = self.lock();
            let (gone, kept) = std::mem::take(&mut state.unread)
                .into_iter()
                .partition(|unread| unread.turn.as_deref() == Some(turn));
            state.unread = kept;
            (gone, state.keeping)
        };
        if !keeping {
            gone.iter().for_each(not_read);
        }
        gone
    }

    /// An update names only what changed, so the rest stays.
    fn usage(&self, limit: &Value) {
        let Some(fields) = limit.as_object() else { return };
        let mut state = self.lock();
        let id = limit["limitId"].as_str().unwrap_or("codex").to_string();
        let known = state.limits.entry(id).or_insert_with(|| json!({}));
        for (key, value) in fields.iter().filter(|(_, value)| !value.is_null()) {
            known[key] = value.clone();
        }
        let windows = call::windows(&state.limits);
        if let Some(account) = state.account.clone()
            && state.usage != windows
        {
            state.usage = windows.clone();
            out(&ChatOut::Usage { account, windows });
        }
    }

    fn limit(&self, limits: &Value) {
        let Some(limit) = call::limit(limits) else { return };
        let mut state = self.lock();
        if state.limit.as_ref() != Some(&limit) {
            state.limit = Some(limit.clone());
            out(&ChatOut::Limit(limit));
        }
    }

    fn event(&self, method: &str, params: &Value) {
        let turn = params["turnId"].as_str().unwrap_or_default();
        match method {
            "turn/started" => {
                let mut state = self.lock();
                state.typed = 0;
                state.turn = params["turn"]["id"].as_str().map(String::from);
                state.clock = state.turn.as_deref().map(|turn| Clock::start(turn, clock::now()));
                let turn = state.turn.clone();
                if let Some(compacting) = &mut state.compacting {
                    compacting.turn = compacting.turn.take().or(turn);
                }
                // Codex may name the state before the turn.
                if let Some((shown, ..)) = state.shown.clone().filter(|(shown, ..)| shown != "idle") {
                    state.show(&shown);
                }
            }
            "turn/completed" => {
                let ended = params["turn"]["id"].as_str().unwrap_or_default();
                let withdrawn = self.withdraw(ended);
                let mut state = self.lock();
                (state.turn, state.ended) = (None, Some(ended.into()));
                let clock = state.clock.take().filter(|clock| clock.turn == ended);
                if let Some(item) = clock.and_then(|clock| clock.end(&params["turn"], clock::now())) {
                    out(&ChatOut::Item(item));
                }
                if let Some(stopping) = state.stopping.take() {
                    let _ = stopping.send(withdrawn);
                }
                let ours = state.compacting.as_ref().is_some_and(|c| c.turn.as_deref() == Some(ended));
                drop(state);
                if ours && let Some(Compacting { numbers: (before, after), .. }) = self.compacted() {
                    let status = params["turn"]["status"].as_str().unwrap_or_default();
                    let problem = (status != "completed").then(|| {
                        let why = params["turn"]["error"]["message"].as_str();
                        why.map_or_else(|| "The compaction was stopped.".into(), String::from)
                    });
                    out(&ChatOut::Compacted { before, after, problem });
                }
            }
            "thread/status/changed" => {
                let mut state = self.lock();
                let waited = state.waits();
                state.status(&params["status"]);
                drop(state);
                if !waited {
                    self.speak_waiting();
                }
            }
            "thread/settings/updated" => {
                let settings = &params["threadSettings"];
                let mut state = self.lock();
                state.settings(settings, &settings["effort"], &settings["sandboxPolicy"]);
                out(&ChatOut::Settings(state.shown()));
            }
            "thread/tokenUsage/updated" => {
                let mut state = self.lock();
                state.tokens.usage(params);
                state.context(Some(now()));
            }
            "item/started" | "item/completed" => {
                let it = &params["item"];
                if let Some(messages) = split(it) {
                    for message in messages {
                        self.event(method, &json!({ "turnId": turn, "item": message }));
                    }
                    return;
                }
                if let Some(read) = it["clientId"].as_str() {
                    self.lock().unread.retain(|unread| unread.id != read);
                }
                if method == "item/completed" {
                    self.lock().said.add(it);
                    self.speak_answer(it);
                }
                let took = {
                    let mut state = self.lock();
                    let timed = state.clock.as_mut().filter(|clock| clock.turn == turn);
                    timed.and_then(|clock| clock.item(it, method == "item/completed", clock::now()))
                };
                // A user's message ends as it began.
                if method == "item/completed" && it["type"] == "userMessage" {
                    return;
                }
                let mut state = self.lock();
                state.background.item(method, it);
                state.reshow();
                if it["type"] == "contextCompaction" {
                    if method == "item/started" {
                        state.tokens.began();
                        return;
                    }
                    let numbers = state.tokens.ended();
                    let by = state.compacting.as_mut().and_then(|compacting| {
                        compacting.numbers = numbers;
                        compacting.by.clone()
                    });
                    if let Some(item) = item(turn, it) {
                        out(&ChatOut::Item(context::notice(item, numbers, by.as_deref())));
                    }
                    return;
                }
                if it["type"] == "reasoning" {
                    if state.shown.as_ref().is_some_and(|(shown, ..)| shown != "waiting") {
                        state.show(if method == "item/started" { "thinking" } else { "working" });
                    }
                    return;
                }
                if state.shown.as_ref().is_some_and(|(shown, ..)| shown == "thinking") {
                    state.show("working");
                }
                if let Some(mut item) = item(turn, it) {
                    if it["type"] == "userMessage" && it["clientId"].is_null() {
                        state.typed += 1;
                        item.id = typed_id(turn, state.typed);
                    }
                    item.took = took;
                    crate::free::shorten(&mut item.text, &self.program);
                    out(&ChatOut::Item(item));
                }
            }
            "item/agentMessage/delta" | "item/plan/delta" => {
                let (Some(id), Some(text)) = (params["itemId"].as_str(), params["delta"].as_str()) else {
                    return;
                };
                let id = match method {
                    "item/plan/delta" => proposal_id(turn),
                    _ => format!("{turn}/{id}"),
                };
                out(&ChatOut::Append { id, text: text.into() });
            }
            "turn/plan/updated" => {
                let steps = params["plan"].as_array().into_iter().flatten().map(|step| Step {
                    text: step["step"].as_str().unwrap_or_default().into(),
                    state: match step["status"].as_str() {
                        Some("completed") => "done",
                        Some("inProgress") => "running",
                        _ => "pending",
                    }
                    .into(),
                });
                let text = params["explanation"].as_str().unwrap_or_default().into();
                let item = Item {
                    id: format!("{turn}/plan"),
                    kind: "plan".into(),
                    text,
                    steps: steps.collect(),
                    at: now(),
                    ..Item::default()
                };
                out(&ChatOut::Item(item));
            }
            "error" if params["willRetry"] != true => {
                let text = params["error"]["message"].as_str().unwrap_or("Codex stopped with an error.");
                self.speak(text);
                out(&ChatOut::Item(notice(&uuid::Uuid::new_v4().to_string(), text)));
            }
            "thread/closed" | "thread/archived" | "thread/deleted" => {
                let text = "Codex closed this conversation.".into();
                out(&ChatOut::Problem(Problem { text, ..Problem::default() }));
                process::exit(0);
            }
            _ => self.call_event(method, params),
        }
    }
}

fn not_read(unread: &Unread) {
    let files = unread.paths.iter().map(|path| path.display().to_string());
    let said = Some(unread.text.clone()).filter(|text| !text.is_empty()).into_iter().chain(files);
    let text = format!("Stopped before Codex read this message: {}", said.collect::<Vec<_>>().join("\n"));
    out(&ChatOut::Item(notice(&unread.id, &text)));
}

/// In front of the id of a message that holds several: each one's id, number of parts and bytes of text.
const TOGETHER: &str = "together:";

pub fn together(client: &str) -> Option<Vec<(String, usize, usize)>> {
    serde_json::from_str(client.strip_prefix(TOGETHER)?).ok()
}

/// The messages that one of Codex's holds, each with its own parts and id. The running turn has one text part
/// for each, the history of a stored conversation one for all, so the texts go by their bytes.
pub fn split(entry: &Value) -> Option<Vec<Value>> {
    let ids = together(entry["clientId"].as_str()?)?;
    let (mut text, mut marks, mut pictures) = (String::new(), Vec::new(), Vec::new());
    for part in entry["content"].as_array()? {
        let Some(own) = part["text"].as_str() else {
            pictures.push(part.clone());
            continue;
        };
        for mark in part["text_elements"].as_array().into_iter().flatten() {
            marks.push((shifted(mark, text.len() as i64), mark["placeholder"].clone()));
        }
        text += own;
    }
    let (mut from, mut pictures) = (0, pictures.into_iter());
    let messages = ids.into_iter().map(|(id, parts, bytes)| {
        let own = from..from + bytes;
        from = own.end;
        let within = marks.iter().filter(|(range, _)| own.contains(&(range.0 as usize)));
        let within: Vec<Value> = within
            .map(|((start, end), file)| {
                let range = json!({ "start": start - own.start as i64, "end": end - own.start as i64 });
                json!({ "byteRange": range, "placeholder": file })
            })
            .collect();
        let said = json!({ "type": "text", "text": text.get(own.clone()).unwrap_or_default(),
            "text_elements": within });
        let mut content: Vec<Value> = (bytes > 0).then_some(said).into_iter().collect();
        content.extend(pictures.by_ref().take(parts.saturating_sub(content.len())));
        let mut message = entry.clone();
        message["clientId"] = id.into();
        message["content"] = content.into();
        message
    });
    Some(messages.collect())
}

/// The bytes of a mark, moved by `by`.
fn shifted(mark: &Value, by: i64) -> (i64, i64) {
    let at = |key: &str| mark["byteRange"][key].as_i64().unwrap_or_default() + by;
    (at("start"), at("end"))
}

/// Which part of the history is asked for.
#[derive(Clone, Copy)]
pub enum From<'a> {
    Newest,
    Before(&'a str),
    Around(&'a str),
    After(&'a str),
}

impl<'a> From<'a> {
    pub fn new(before: Option<&'a str>, around: Option<&'a str>, after: Option<&'a str>) -> Self {
        match (before, around, after) {
            (Some(id), ..) => From::Before(id),
            (_, Some(id), _) => From::Around(id),
            (.., Some(id)) => From::After(id),
            _ => From::Newest,
        }
    }
}

/// What the chat read of the history, newest first.
#[derive(Default)]
struct History {
    items: Vec<Item>,
    cursor: Option<String>,
    done: bool,
}

/// Whether Codex waits for the user.
pub fn waits(status: &Value) -> bool {
    status["activeFlags"].as_array().is_some_and(|flags| !flags.is_empty())
}

/// A turn as Codex has it, with the tools that Codex left out at their places, and how long it took.
pub fn whole(turn: &Value, tools: Vec<(usize, Item)>, answers: &[String]) -> Vec<Item> {
    let id = turn["id"].as_str().unwrap_or_default();
    // The saved line of a compaction has its numbers, and Codex's own one does not.
    let saved = tools.iter().any(|(_, tool)| tool.kind == "notice");
    let (mut answers, mut typed) = (answers.iter(), 0);
    let mut kept: Vec<(bool, Option<Item>)> = turn["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| !(saved && entry["type"] == "contextCompaction"))
        .flat_map(|entry| match split(entry) {
            // One message of Codex, so only the first counts for the places of the tools.
            Some(messages) => messages.into_iter().enumerate().map(|(at, m)| (at == 0, m)).collect(),
            None => vec![(true, entry.clone())],
        })
        .map(|(first, entry)| {
            let entry = &entry;
            let user = entry["type"] == "userMessage";
            let mut item = item(id, entry);
            // The ids of the running chat, which Codex's history of a stored conversation does not have.
            if entry["type"] == "agentMessage"
                && let Some(answer) = answers.next().filter(|answer| !answer.is_empty())
                && let Some(item) = &mut item
            {
                item.id = format!("{id}/{answer}");
            }
            if user
                && entry["clientId"].is_null()
                && let Some(item) = &mut item
            {
                typed += 1;
                item.id = typed_id(id, typed);
            }
            // Codex keeps no time of a message in a legacy conversation, only those of its turn.
            let at = turn["completedAt"].as_u64().filter(|_| !user).or(turn["startedAt"].as_u64());
            if let (Some(item), Some(at), None) = (&mut item, at, entry["startedAtMs"].as_u64()) {
                item.at = at;
            }
            (first && (user || entry["type"] == "agentMessage"), item)
        })
        .collect();
    for item in kept.iter_mut().filter_map(|(_, item)| item.as_mut()) {
        item.took = tools.iter().find(|(_, tool)| tool.id == item.id).and_then(|(_, tool)| tool.took);
    }
    let known: HashSet<String> =
        kept.iter().filter_map(|(_, item)| Some(item.as_ref()?.id.clone())).collect();
    let mut tools = tools.into_iter().filter(|(_, tool)| !known.contains(&tool.id)).peekable();
    let (mut all, mut messages) = (Vec::new(), 0);
    for (message, item) in kept {
        if message {
            all.extend(
                std::iter::from_fn(|| tools.next_if(|(before, _)| *before <= messages)).map(|(_, t)| t),
            );
            messages += 1;
        }
        all.extend(item);
    }
    all.extend(tools.map(|(_, tool)| tool));
    all
}

/// Codex keeps a picture whole in the file of the conversation, which it reads at each start. A larger one goes as
/// a path, which the agent can open too.
const LARGEST_PICTURE: u64 = 10_000_000;

/// By its content, because Codex takes a file that it cannot decode without a word to the user.
fn picture(path: &Path) -> bool {
    // Opening something else, such as a pipe, could wait forever.
    if !path.metadata().is_ok_and(|file| file.is_file() && file.len() <= LARGEST_PICTURE) {
        return false;
    }
    let mut start = Vec::new();
    let read = File::open(path).and_then(|file| file.take(12).read_to_end(&mut start));
    read.is_ok()
        && (start.starts_with(b"\x89PNG\r\n\x1a\n")
            || start.starts_with(b"\xff\xd8\xff")
            || start.starts_with(b"GIF8")
            || start.starts_with(b"RIFF") && start.ends_with(b"WEBP"))
}

/// Pictures go as pictures. Each other path goes on a line of its own in the text, with a mark that Codex keeps,
/// so that `without_files` finds it again.
fn input(text: &str, paths: &[PathBuf]) -> Vec<Value> {
    let (pictures, files): (Vec<_>, Vec<_>) = paths.iter().partition(|path| picture(path));
    let (mut text, mut marks) = (text.to_string(), Vec::new());
    for file in files {
        if !text.is_empty() {
            text.push('\n');
        }
        let (start, file) = (text.len(), file.display().to_string());
        text += &file;
        marks.push(json!({ "byteRange": { "start": start, "end": text.len() }, "placeholder": file }));
    }
    let mut input = Vec::new();
    if !text.is_empty() {
        input.push(json!({ "type": "text", "text": text, "text_elements": marks }));
    }
    input.extend(pictures.iter().map(|path| json!({ "type": "localImage", "path": path })));
    input
}

/// The plan that a turn proposes. A turn has one at most.
fn proposal_id(turn: &str) -> String {
    format!("{turn}/proposed")
}

/// A message typed in the terminal has no id that lasts, so it goes by its place among those of its turn.
pub fn typed_id(turn: &str, number: usize) -> String {
    format!("{turn}/user-{number}")
}

/// A text of the user and the files that `input` put into it. Codex's TUI marks other things there.
fn without_files(part: &Value) -> Option<(String, Vec<PathBuf>)> {
    let (mut text, mut files) = (part["text"].as_str()?.to_string(), Vec::new());
    for mark in part["text_elements"].as_array().into_iter().flatten().rev() {
        let at = |key: &str| mark["byteRange"][key].as_u64().and_then(|at| usize::try_from(at).ok());
        let (Some(start), Some(end), Some(file)) = (at("start"), at("end"), mark["placeholder"].as_str())
        else {
            continue;
        };
        if text.get(start..end) == Some(file) && Path::new(file).is_absolute() {
            let line = if text[..start].ends_with('\n') { start - 1 } else { start };
            text.replace_range(line..end, "");
            files.insert(0, file.into());
        }
    }
    Some((text, files))
}

/// One item of Codex as an item of the chat. Its reasoning shows only as the status.
pub fn item(turn: &str, it: &Value) -> Option<Item> {
    let id = it["id"].as_str()?;
    let mut item = Item {
        id: format!("{turn}/{id}"),
        at: it["startedAtMs"].as_u64().map_or_else(now, |ms| ms / 1000),
        ..Item::default()
    };
    let text = |key: &str| it[key].as_str().unwrap_or_default().to_string();
    match it["type"].as_str()? {
        "userMessage" => {
            if let Some(client) = it["clientId"].as_str() {
                item.id = client.into();
            }
            let parts = it["content"].as_array().into_iter().flatten();
            let (texts, files): (Vec<_>, Vec<_>) = parts.clone().filter_map(without_files).unzip();
            (item.kind, item.text, item.state) = ("user".into(), texts.join("\n"), Some("sent".into()));
            let pictures = parts.filter_map(|part| part["path"].as_str()).map(Into::into);
            item.paths = files.into_iter().flatten().chain(pictures).collect();
            if let Some(said) = call::spoken(&item.text) {
                (item.text, item.spoken) = (said?, true);
            }
        }
        "agentMessage" => (item.kind, item.text) = ("agent".into(), text("text")),
        "plan" => {
            item.id = proposal_id(turn);
            (item.kind, item.text) = ("plan".into(), text("text"));
        }
        "commandExecution" => {
            let actions = it["commandActions"].as_array().into_iter().flatten();
            let actions: Vec<&str> = actions.filter_map(|action| action["command"].as_str()).collect();
            let command = if actions.is_empty() { text("command") } else { actions.join(" && ") };
            item.text = format!("Run {command}");
            detail(&mut item, &text("aggregatedOutput"));
        }
        "fileChange" => {
            let changes = it["changes"].as_array().into_iter().flatten();
            item.paths =
                changes.clone().filter_map(|change| change["path"].as_str()).map(Into::into).collect();
            let names: Vec<String> = item.paths.iter().map(|path| path.display().to_string()).collect();
            item.text = format!("Edit {}", names.join(", "));
            let diffs: Vec<&str> = changes.filter_map(|change| change["diff"].as_str()).collect();
            detail(&mut item, &diffs.join("\n"));
        }
        "mcpToolCall" => {
            item.text = format!("{}: {}", text("server"), text("tool"));
            let error = it["error"]["message"].as_str();
            detail(&mut item, &error.map_or_else(|| it["result"].to_string(), String::from));
        }
        "dynamicToolCall" | "collabAgentToolCall" => item.text = text("tool"),
        "webSearch" => item.text = format!("Search the web for {}", text("query")),
        "imageView" => (item.text, item.paths) = ("View an image".into(), vec![text("path").into()]),
        "imageGeneration" => {
            (item.text, item.paths) = ("Make an image".into(), vec![text("savedPath").into()])
        }
        "contextCompaction" => {
            (item.kind, item.text) = ("notice".into(), "Codex compacted the conversation.".into())
        }
        "enteredReviewMode" => (item.kind, item.text) = ("notice".into(), "Codex started a review.".into()),
        "exitedReviewMode" => (item.kind, item.text) = ("notice".into(), "Codex ended the review.".into()),
        _ => return None,
    }
    if item.kind.is_empty() {
        item.kind = "tool".into();
        item.state = Some(match (it["status"].as_str(), it["exitCode"].as_i64()) {
            (Some("inProgress"), _) => "running".into(),
            (Some("failed" | "declined"), _) => "failed".into(),
            (_, Some(code)) if code != 0 => "failed".into(),
            _ => "done".into(),
        });
    }
    Some(item)
}

/// At most `LONGEST_DETAIL` bytes, and the whole size when it is cut.
fn detail(item: &mut Item, text: &str) {
    if text.is_empty() {
        return;
    }
    let mut end = text.len().min(LONGEST_DETAIL);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    item.detail = Some(text[..end].to_string());
    item.size = (end < text.len()).then_some(text.len() as u64);
}

pub fn notice(id: &str, text: &str) -> Item {
    Item { id: id.into(), kind: "notice".into(), text: text.into(), at: now(), ..Item::default() }
}

/// One line for each, whole.
pub fn out(line: &ChatOut) {
    if let Ok(text) = serde_json::to_string(line) {
        println!("{text}");
    }
}

/// Unix seconds.
pub fn now() -> u64 {
    clock::now() / 1000
}
