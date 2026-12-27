//! A call of the user with the agent: Codex's voice conversation on the agent's own thread. The sound goes
//! between the client and OpenAI. Only the client's offer and OpenAI's answer pass here, and they hold network
//! addresses and keys, so they go into no text.

use crate::chat::{Chat, State, notice, now, out};
use crate::link;
use crate::tools::{self, Tools};
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    path::PathBuf,
    sync::mpsc::{Receiver, channel},
    thread,
    time::{Duration, Instant},
};
use sw8_contract::chat::{Call, CallState, ChatOut, PlanLimit, UsageWindow};
use uuid::Uuid;

const TO_AGENT: &str = include_str!("../notes/prompts/codex-call-agent.md");
const TO_VOICE: &str = include_str!("../notes/prompts/codex-call-voice.md");
const IDENTITY: &str = include_str!("../notes/prompts/codex-call-identity.md");
/// sw8shop waits 10 s for the answer.
const LONGEST_START: Duration = Duration::from_secs(9);
/// A client that is back but sends no new offer would else show a call without a voice.
const LONGEST_GAP: Duration = Duration::from_secs(60);
/// OpenAI ends a voice session two hours after its start. Only the client's own connection hears the time.
const LONGEST_CALL: u64 = 2 * 60 * 60;

/// Codex refuses first messages of more than 8,192 tokens together, which it counts as 4 bytes each.
const LAST_MESSAGES: usize = 20;
const LONGEST_NEWEST: usize = 6000;
const LONGEST_OLDER: usize = 600;
/// The voice has room for about 5,000 tokens of instructions.
const LONGEST_NOTES: usize = 3000;

/// The last messages of the chat for the voice, oldest first: who said it and what.
#[derive(Default)]
pub struct Said(VecDeque<(bool, String)>);

impl Said {
    /// Only what the user and the agent said to each other: no commands, and nothing of the agent on its way.
    pub fn add(&mut self, it: &Value) {
        if let Some(said) = said(it) {
            self.0.push_back(said);
            self.0.drain(..self.0.len().saturating_sub(LAST_MESSAGES));
        }
    }

    /// What came before this chat program.
    pub fn before<'a>(&mut self, items: impl Iterator<Item = &'a Value>) {
        let since = std::mem::take(&mut self.0);
        items.for_each(|it| self.add(it));
        self.0.extend(since);
        self.0.drain(..self.0.len().saturating_sub(LAST_MESSAGES));
    }

    fn items(&self) -> Vec<Value> {
        let newest = |user| self.0.iter().rposition(|(by, _)| *by == user);
        let whole = [newest(true), newest(false)];
        let items = self.0.iter().enumerate().map(|(at, (user, text))| {
            let most = if whole.contains(&Some(at)) { LONGEST_NEWEST } else { LONGEST_OLDER };
            json!({ "role": if *user { "user" } else { "assistant" }, "text": link::cut(text, most) })
        });
        items.collect()
    }
}

fn said(it: &Value) -> Option<(bool, String)> {
    if it["phase"] == "commentary" {
        return None;
    }
    let item = crate::chat::item("", it).filter(|item| !item.text.trim().is_empty())?;
    match item.kind.as_str() {
        "user" => Some((true, item.text)),
        "agent" => Some((false, item.text)),
        _ => None,
    }
}

/// The beginning of the project's notes, and the later lines that name the agent, such as its role in the team.
fn about(notes: &str, name: &str) -> String {
    let start = link::cut(notes, LONGEST_NOTES);
    let rest = notes.get(start.trim_end_matches('…').len()..).unwrap_or_default();
    let names =
        |line: &&str| line.split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_').any(|w| w == name);
    let lines: Vec<&str> = rest.lines().skip(1).filter(names).collect();
    format!("{start}\n{}", link::cut(&lines.join("\n"), LONGEST_NOTES)).trim().to_string()
}

pub struct Talk {
    id: Uuid,
    /// A newer start, also of the same call, has another one.
    attempt: Uuid,
    since: u64,
    until: u64,
    /// The client has the answer of this attempt.
    live: bool,
    /// sw8shop knows the call as on.
    on: bool,
    /// Codex's last error, the reason of the end that follows.
    error: Option<String>,
}

pub enum Sign {
    Answer(String),
    Error(String),
    /// `lost`: the client's sound broke off, and nobody ended the call.
    Closed {
        lost: bool,
    },
}

impl Chat {
    /// The newest call wins: it takes the place of any other at once, and that one then ends itself.
    pub fn call_start(&self, id: Uuid, offer: String) {
        let attempt = Uuid::new_v4();
        let mut talk = Talk {
            id,
            attempt,
            since: now(),
            until: now() + LONGEST_CALL,
            live: false,
            on: false,
            error: None,
        };
        let before = {
            let mut state = self.lock();
            // The same call goes on with a new offer: the client lost the sound.
            if let Some(same) = state.talk.as_ref().filter(|talk| talk.id == id) {
                (talk.since, talk.on) = (same.since, same.on);
            }
            state.talk.replace(talk)
        };
        let chat = self.clone();
        thread::spawn(move || {
            if let Some(before) = before.filter(|talk| talk.id != id && talk.on) {
                chat.ended(&before, None, true);
            }
            chat.voice(|signs| chat.connect(id, attempt, &offer, signs));
        });
    }

    fn connect(&self, id: Uuid, attempt: Uuid, offer: &str, signs: &Receiver<Sign>) {
        let answer = self.negotiate(attempt, offer, signs);
        let mut state = self.lock();
        let current = &mut *state;
        match (current.talk.as_mut().filter(|talk| talk.attempt == attempt), answer) {
            (Some(talk), Ok(answer)) => {
                (talk.live, talk.on) = (true, true);
                let until = Some(talk.until);
                let on = Call {
                    id,
                    state: CallState::On,
                    since: talk.since,
                    until,
                    reason: None,
                    replaced: false,
                };
                current.signs = None;
                out(&ChatOut::CallAnswer { id, answer: Some(answer), problem: None });
                out(&ChatOut::Call(on));
                drop(state);
                for sign in signs.try_iter() {
                    self.sign(sign);
                }
                self.speak_waiting();
            }
            (Some(_), Err(e)) => {
                let talk = current.talk.take();
                drop(state);
                self.close(signs);
                let problem = format!("{e:#}");
                out(&ChatOut::CallAnswer { id, answer: None, problem: Some(problem.clone()) });
                if let Some(talk) = talk.filter(|talk| talk.on) {
                    self.ended(&talk, Some(problem), false);
                }
            }
            // Hung up, or a newer start took its place while Codex answered.
            (None, _) => {
                let goes_on = current.talk.as_ref().is_some_and(|talk| talk.id == id);
                drop(state);
                self.close(signs);
                if !goes_on {
                    let problem = Some("The call ended before it began.".into());
                    out(&ChatOut::CallAnswer { id, answer: None, problem });
                }
            }
        }
    }

    fn negotiate(&self, attempt: Uuid, offer: &str, signs: &Receiver<Sign>) -> Result<String> {
        let end = Instant::now() + LONGEST_START;
        self.close(signs);
        let notes = fs::read_to_string(self.root.join("AGENTS.md")).unwrap_or_default();
        let named = |prompt| {
            crate::template(prompt).trim().replace("{name}", &self.name).replace("{project}", &self.project)
        };
        let voice = named(TO_VOICE).replace("{about}", &about(&notes, &self.name));
        let mut items = self.lock().said.items();
        items.push(json!({ "role": "developer", "text": named(IDENTITY) }));
        // Codex would hand the voice each message of the agent, also those on its way to an answer, so the user
        // would hear several answers to one question. Its own context is of all the user's projects.
        let start = json!({ "threadId": self.thread, "outputModality": "audio", "version": "v3",
            "transport": { "type": "webrtc", "sdp": offer }, "prompt": voice,
            "clientManagedHandoffs": true, "includeStartupContext": false,
            "realtimeStartInstructions": crate::template(TO_AGENT).trim(),
            "initialItems": items });
        let wanted = || self.lock().talk.as_ref().is_some_and(|talk| talk.attempt == attempt);
        'start: while wanted() {
            self.lock().open = true;
            // For the next chat program, if this one is killed.
            if let Some(marker) = self.marker() {
                let _ = fs::write(marker, "");
            }
            self.call("thread/realtime/start", start.clone())?;
            while wanted() {
                if Instant::now() > end {
                    bail!("OpenAI did not answer the call");
                }
                match signs.recv_timeout(Duration::from_millis(50)) {
                    Ok(Sign::Answer(answer)) => return Ok(answer),
                    // A voice conversation from Codex's own terminal was open. Codex ends it and wants the
                    // start again.
                    Ok(Sign::Error(text)) if text.contains("temporarily unavailable") => {
                        let _ = signs.recv_timeout(Duration::from_secs(1));
                        continue 'start;
                    }
                    Ok(Sign::Error(text)) => bail!("Codex could not start the call: {text}"),
                    // Of the voice before it. A start that fails says an error first.
                    Ok(Sign::Closed { .. }) => {}
                    Err(_) => {}
                }
            }
        }
        bail!("another call took its place")
    }

    /// The voice says it. It comes from the thread that reads Codex's answers, so nothing waits for one.
    pub fn speak(&self, text: &str) {
        if self.lock().talk.as_ref().is_some_and(|talk| talk.live) {
            let speech = json!({ "id": "speech", "method": "thread/realtime/appendSpeech",
                "params": { "threadId": self.thread, "text": text } });
            let _ = link::send(&self.writer, &speech);
        }
    }

    /// Without what it asks: others may hear it.
    pub fn speak_waiting(&self) {
        if self.lock().waits() {
            self.speak(&format!("A question from {} waits in sw8shop.", self.name));
        }
    }

    /// An answer of the agent, also in a turn that another agent started.
    pub fn speak_answer(&self, it: &Value) {
        if let Some((false, text)) = said(it) {
            self.speak(&text);
        }
    }

    /// A late end of an older call changes nothing.
    pub fn call_end(&self, id: Uuid) {
        let talk = self.lock().talk.take_if(|talk| talk.id == id);
        if let Some(talk) = talk {
            let chat = self.clone();
            thread::spawn(move || {
                chat.close_unless_called();
                if talk.on {
                    chat.ended(&talk, None, false);
                }
            });
        }
    }

    /// This program ends, or the one before it was killed in a call.
    pub fn hang_up(&self) {
        let talk = {
            let mut state = self.lock();
            state.open |= self.marker().is_some_and(|marker| marker.exists());
            state.talk.take()
        };
        self.close_unless_called();
        if let Some(talk) = talk.filter(|talk| talk.on) {
            self.ended(&talk, None, false);
        }
    }

    fn close_unless_called(&self) {
        self.voice(|signs| {
            // A newer call closes the old one itself.
            if self.lock().talk.is_none() {
                self.close(signs);
            }
        });
    }

    /// One at a time talks with Codex about the voice, because its signs do not name the call.
    fn voice(&self, work: impl FnOnce(&Receiver<Sign>)) {
        let _one = self.voice.lock().unwrap_or_else(|e| e.into_inner());
        let (tell, signs) = channel();
        self.lock().signs = Some(tell);
        work(&signs);
        self.lock().signs = None;
    }

    /// Ends the voice at Codex and waits for it, so that nothing of it reaches the next call.
    fn close(&self, signs: &Receiver<Sign>) {
        if !self.lock().open {
            return;
        }
        if self.call("thread/realtime/stop", json!({ "threadId": self.thread })).is_ok() {
            let end = Instant::now() + Duration::from_secs(2);
            while let Ok(sign) = signs.recv_timeout(end.saturating_duration_since(Instant::now())) {
                if matches!(sign, Sign::Closed { .. }) {
                    break;
                }
            }
            self.closed(&mut self.lock());
        }
        while signs.try_recv().is_ok() {}
    }

    fn closed(&self, state: &mut State) {
        state.open = false;
        if let Some(marker) = self.marker() {
            let _ = fs::remove_file(marker);
        }
    }

    fn marker(&self) -> Option<PathBuf> {
        Some(self.runtime.as_ref()?.join("call"))
    }

    fn ended(&self, talk: &Talk, reason: Option<String>, replaced: bool) {
        say_ended(talk, reason, replaced);
        let long = now().saturating_sub(talk.since);
        let line = notice(&format!("call/{}", talk.id), &format!("Call, {}:{:02}", long / 60, long % 60));
        out(&ChatOut::Item(line.clone()));
        // Codex's history does not have it. It stands after the newest turn.
        let newest = json!({ "threadId": self.thread, "limit": 1, "sortDirection": "desc" });
        if let Ok(page) = self.call("thread/turns/list", newest)
            && let Some(turn) = page["data"][0]["id"].as_str()
        {
            let _ = Tools::of(&self.conversations, &self.thread).add(turn, tools::END, line);
        }
    }

    /// Codex's shared server is gone, and the call with it.
    pub fn call_lost(&self) {
        if let Some(talk) = self.lock().talk.take_if(|talk| talk.on) {
            say_ended(&talk, Some("Codex's shared server closed the connection.".into()), false);
        }
    }

    pub fn call_event(&self, method: &str, params: &Value) {
        let sign = match method {
            "thread/realtime/sdp" => Sign::Answer(params["sdp"].as_str().unwrap_or_default().into()),
            "thread/realtime/error" => {
                Sign::Error(params["message"].as_str().unwrap_or("Codex gave no reason").into())
            }
            "thread/realtime/closed" => Sign::Closed { lost: params["reason"] == "transport_closed" },
            _ => return,
        };
        let listening = self.lock().signs.clone();
        match listening {
            Some(listening) => drop(listening.send(sign)),
            None => self.sign(sign),
        }
    }

    /// To the call that is on.
    fn sign(&self, sign: Sign) {
        let mut state = self.lock();
        if !state.talk.as_ref().is_some_and(|talk| talk.live) {
            return;
        }
        if matches!(sign, Sign::Closed { .. }) {
            self.closed(&mut state);
        }
        let Some(talk) = &mut state.talk else { return };
        match sign {
            Sign::Answer(_) => {}
            Sign::Error(text) => talk.error = Some(text),
            // OpenAI gives up a silent connection after about 40 s, sooner than a gap in a mobile network may
            // last. The call stays on for the client's new offer.
            Sign::Closed { lost: true } if talk.error.is_none() && now() + 60 < talk.until => {
                talk.live = false;
                let attempt = talk.attempt;
                let chat = self.clone();
                thread::spawn(move || {
                    thread::sleep(LONGEST_GAP);
                    let talk = chat.lock().talk.take_if(|talk| talk.attempt == attempt);
                    if let Some(talk) = talk {
                        chat.ended(&talk, Some("The connection was lost.".into()), false);
                    }
                });
            }
            Sign::Closed { .. } => {
                let reason = if now() + 60 >= talk.until {
                    "The call reached its limit of 2 hours.".into()
                } else {
                    talk.error.take().unwrap_or_else(|| "The connection to OpenAI ended.".into())
                };
                let talk = state.talk.take();
                drop(state);
                // The thread that reads Codex's answers comes here, and the end asks Codex something.
                let chat = self.clone();
                thread::spawn(move || {
                    if let Some(talk) = talk {
                        chat.ended(&talk, Some(reason), false);
                    }
                });
            }
        }
    }
}

fn say_ended(talk: &Talk, reason: Option<String>, replaced: bool) {
    let (id, since) = (talk.id, talk.since);
    out(&ChatOut::Call(Call { id, state: CallState::Ended, since, until: None, reason, replaced }));
}

/// What the user said in a call, without the transcript that Codex adds for the model. `None`: only the
/// transcript, which is no request.
pub fn spoken(text: &str) -> Option<Option<String>> {
    let inner = text.trim().strip_prefix("<realtime_delegation>")?;
    if inner.contains("<source>transcript_tail_flush</source>") {
        return Some(None);
    }
    let said =
        inner.split_once("<input>").and_then(|(_, rest)| rest.split_once("</input>")).map(|(said, _)| said);
    let said = said.unwrap_or_default().replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&");
    Some(Some(said.trim().to_string()).filter(|said| !said.is_empty()))
}

fn window(window: &Value) -> String {
    match window["windowDurationMins"].as_u64() {
        Some(10080) => "week".into(),
        Some(minutes) if minutes >= 2880 => format!("{} days", minutes / 1440),
        Some(minutes) => format!("{} hours", minutes.div_ceil(60)),
        None => "plan".into(),
    }
}

/// All windows of all limits. `codex` is the plan's own, each other one has its name in front.
pub fn windows(limits: &BTreeMap<String, Value>) -> Vec<UsageWindow> {
    let both = limits.iter().flat_map(|(id, limit)| [(id, limit, "primary"), (id, limit, "secondary")]);
    both.filter(|(_, limit, key)| limit[key].is_object())
        .map(|(id, limit, key)| {
            let mut name = window(&limit[key]);
            if id != "codex" {
                name = format!("{} {name}", limit["limitName"].as_str().unwrap_or(id));
            }
            let used = limit[key]["usedPercent"].as_f64().map(|used| used.clamp(0., 100.) as u8);
            UsageWindow { name, used, resets: limit[key]["resetsAt"].as_u64() }
        })
        .collect()
}

/// When the last used-up window of the plan resets.
pub fn reached(limits: &Value) -> Option<u64> {
    let windows = [&limits["primary"], &limits["secondary"]].into_iter();
    let full = windows.filter(|window| window["usedPercent"].as_f64().is_some_and(|used| used >= 100.));
    full.filter_map(|window| window["resetsAt"].as_u64()).max()
}

/// The window of the plan with the least left. Codex names two at most.
pub fn limit(limits: &Value) -> Option<PlanLimit> {
    let windows = [&limits["primary"], &limits["secondary"]].into_iter();
    let used = |window: &&Value| window["usedPercent"].as_i64();
    let fullest = windows.filter(|window| used(window).is_some()).max_by_key(used)?;
    let window = window(fullest);
    let left = 100 - used(&fullest)?.clamp(0, 100);
    Some(PlanLimit { left: left as u8, window, resets: fullest["resetsAt"].as_u64() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spoken_request_is_told_from_the_transcript() {
        let text = "<realtime_delegation>\n  <input>a &lt; b &amp;&amp; c</input>\n  <transcript_delta>user: x</transcript_delta>\n</realtime_delegation>";
        assert_eq!(spoken(text), Some(Some("a < b && c".into())));
        assert_eq!(spoken("Hello"), None);
        let tail = "<realtime_delegation><source>transcript_tail_flush</source></realtime_delegation>";
        assert_eq!(spoken(tail), Some(None));
    }

    #[test]
    fn the_voice_knows_the_chat_and_the_agents_role() {
        let mut said = Said::default();
        let agent = |text: &str, phase: &str| json!({ "id": "a", "type": "agentMessage", "text": text, "phase": phase });
        let user = |text: &str| json!({ "id": "u", "type": "userMessage", "content": [{ "text": text }] });
        said.add(&agent("done", "final_answer"));
        said.before([user(&"x".repeat(1000)), agent("I look", "commentary"), user(&"y".repeat(1000))].iter());
        let items = said.items();
        assert_eq!(items.len(), 3);
        assert!(items[0]["text"].as_str().unwrap().len() <= LONGEST_OLDER);
        assert_eq!(items[1]["text"].as_str().unwrap().len(), 1000);
        assert_eq!(items[2], json!({ "role": "assistant", "text": "done" }));

        let notes = format!("# Shop\n{}\n| art | the pictures |\n| lead | party |\n", "filler\n".repeat(600));
        let about = about(&notes, "art");
        assert!(about.starts_with("# Shop") && about.ends_with("| art | the pictures |"), "{about}");
    }
}
