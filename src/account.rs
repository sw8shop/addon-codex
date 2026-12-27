//! The login of Codex on this computer, for the window of sw8shop: it draws the states that this program
//! prints. The official `codex login --device-auth` does all of it. The user enters its one-time code in
//! the browser, so the page shows the code and the address, and no other text of the CLI.

use crate::{call, server};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::{self, BufRead, BufReader, Read},
    process::{Child, Command, Stdio},
    sync::mpsc::{Receiver, Sender, channel},
    thread,
};
use sw8_contract::{
    agent::{Tone, UsageAnswer, UsageAsk},
    setup::{Control, Hello, SetupAnswer, SetupLink, SetupState},
};

/// Of the official login: the page for the code, and the one for a browser on this computer.
const OFFICIAL: &str = "https://auth.openai.com/";
const REFUSED: &str = "Codex could not sign in. Start again, and enter the new code within 15 minutes. Also check \
    that this computer is online.";
const UNKNOWN_ADDRESS: &str = "Codex gave a sign-in address that this addon does not know. Update the addon, then \
    try again.";

/// The number is the login that it comes from. One that the user cancelled can still say something.
enum Event {
    User(SetupAnswer),
    Closed,
    Says(u32, String),
    Ends(u32),
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Default)]
struct Login {
    address: Option<String>,
    code: Option<String>,
    /// The next line of the CLI is the code.
    code_next: bool,
}

/// Lives as long as the page is open.
pub fn page() -> Result<()> {
    let mut first = String::new();
    io::stdin().read_line(&mut first)?;
    let ask: Hello = serde_json::from_str(&first).context("the request of sw8shop")?;
    crate::knows(ask.contract, 1)?;
    let (send, events) = channel();
    let answers = send.clone();
    thread::spawn(move || {
        for line in io::stdin().lines().map_while(Result::ok) {
            if let Ok(answer) = serde_json::from_str(&line) {
                let _ = answers.send(Event::User(answer));
            }
        }
        let _ = answers.send(Event::Closed);
    });
    run(&send, &events)
}

fn button(id: &str, title: &str) -> Control {
    Control { id: id.into(), title: title.into(), setup: false }
}

fn state(text: &str, tone: Tone, buttons: Vec<Control>, link: Option<(&str, &str)>) -> SetupState {
    let link = link.map(|(title, url)| SetupLink { title: title.into(), url: url.into() });
    SetupState { text: text.into(), tone, link, input: None, choices: Vec::new(), buttons }
}

fn show(state: &SetupState) -> Result<()> {
    println!("{}", serde_json::to_string(state)?);
    Ok(())
}

fn rest(problem: Option<&str>) -> SetupState {
    let sign_in = |title| button("sign_in", title);
    let check = || button("check", "Check again");
    let account =
        server::ask(&[("account/read", json!({}))]).and_then(|(_, mut all)| server::account(all.remove(0)));
    let mut state = match account {
        Ok(account) if account.signed_in => {
            let name = account.name.map(|name| format!(" with {name}")).unwrap_or_default();
            state(&format!("Codex is signed in{name}."), Tone::Ok, vec![sign_in("Sign in again")], None)
        }
        Ok(_) => state(
            "Codex is not signed in. You sign in with your ChatGPT account in a browser, and Codex keeps the login \
             on this computer.",
            Tone::Attention,
            vec![sign_in("Sign in")],
            None,
        ),
        Err(e) if e.to_string() == server::NOT_INSTALLED => state(
            "Codex is not installed on this computer. Install it there, then check again.",
            Tone::Attention,
            vec![check()],
            Some(("How to install it", "https://developers.openai.com/codex/cli")),
        ),
        Err(_) => state(
            "Codex did not say if it is signed in.",
            Tone::Unknown,
            vec![sign_in("Sign in"), check()],
            None,
        ),
    };
    if let Some(problem) = problem {
        state.text = format!("{problem}\n\n{}", state.text);
        state.tone = Tone::Attention;
    }
    state
}

fn run(send: &Sender<Event>, events: &Receiver<Event>) -> Result<()> {
    let (mut running, mut number, mut login) = (None::<Running>, 0, Login::default());
    let busy = |text: &str, link: Option<&str>| {
        state(
            text,
            Tone::Busy,
            vec![button("cancel", "Cancel")],
            link.map(|url| ("Open the sign-in page", url)),
        )
    };
    show(&rest(None))?;
    for event in events {
        let state = match event {
            Event::Closed => return Ok(()),
            Event::User(SetupAnswer::Button { button }) => match &*button {
                "sign_in" if running.is_none() => {
                    number += 1;
                    login = Login::default();
                    match start(number, send) {
                        Ok(child) => {
                            running = Some(Running(child));
                            busy("Codex prepares the sign-in…", None)
                        }
                        Err(_) => rest(Some("Codex did not start. Check its installation there.")),
                    }
                }
                "cancel" => {
                    running = None;
                    rest(None)
                }
                "check" if running.is_none() => rest(None),
                _ => continue,
            },
            Event::Says(from, line) if from == number && running.is_some() => {
                let line = plain(&line);
                let line = line.trim();
                let address = line.find("https://").and_then(|at| line[at..].split_whitespace().next());
                if let Some(address) = address.filter(|_| login.address.is_none()) {
                    if !official(address) {
                        running = None;
                        show(&rest(Some(UNKNOWN_ADDRESS)))?;
                        continue;
                    }
                    login.address = Some(address.into());
                } else if login.code_next && !line.is_empty() {
                    (login.code, login.code_next) = (Some(line.into()), false);
                } else if line.contains("one-time code") {
                    login.code_next = true;
                }
                match (&login.address, &login.code) {
                    (Some(address), Some(code)) => busy(
                        &format!(
                            "Open the sign-in page, sign in, and enter this one-time code: {code}\nIt expires in 15 \
                             minutes. Then come back, this goes on by itself."
                        ),
                        Some(address),
                    ),
                    // Without a device code Codex waits for a browser on its own computer.
                    (Some(address), None) if !address.contains("/codex/device") => busy(
                        "Open the sign-in page in a browser on the computer that runs Codex, and approve it there. \
                         Then come back, this goes on by itself.",
                        Some(address),
                    ),
                    _ => continue,
                }
            }
            Event::Ends(from) if from == number => {
                let Some(mut ended) = running.take() else { continue };
                let good = ended.0.wait()?.success();
                rest((!good).then_some(REFUSED))
            }
            _ => continue,
        };
        show(&state)?;
    }
    Ok(())
}

fn official(address: &str) -> bool {
    address.starts_with(OFFICIAL) && !address.contains(char::is_whitespace)
}

/// Without the colors of the CLI.
fn plain(line: &str) -> String {
    let mut text = String::new();
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            chars.by_ref().find(|c| c.is_ascii_alphabetic());
        } else {
            text.push(c);
        }
    }
    text
}

fn start(number: u32, send: &Sender<Event>) -> Result<Child> {
    let mut command = Command::new("codex");
    command.args(["login", "--device-auth"]);
    let mut child = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        bail!("codex has no output");
    };
    let lines = |from: Box<dyn Read + Send>| {
        let send = send.clone();
        thread::spawn(move || {
            for line in BufReader::new(from).lines().map_while(Result::ok) {
                let _ = send.send(Event::Says(number, line));
            }
            send
        })
    };
    let (says, complains) = (lines(Box::new(stdout)), lines(Box::new(stderr)));
    thread::spawn(move || {
        let _ = says.join();
        if let Ok(send) = complains.join() {
            let _ = send.send(Event::Ends(number));
        }
    });
    Ok(child)
}

/// The usage of the account's limits, without an agent and without a turn.
pub fn usage(_: &UsageAsk) -> Result<UsageAnswer> {
    let questions = [("account/read", json!({})), ("account/rateLimits/read", Value::Null)];
    let (_, answers) = server::ask(&questions)?;
    let mut answers = answers.into_iter();
    let account = server::usage_account(answers.next().context("no account")?);
    let account = account.context("Codex does not name the ChatGPT account now")?;
    let limits = answers.next().context("no limits")??;
    let each = match limits["rateLimitsByLimitId"].as_object() {
        Some(each) => each.clone().into_iter().collect(),
        None => BTreeMap::from([("codex".to_string(), limits["rateLimits"].clone())]),
    };
    Ok(UsageAnswer { account, windows: call::windows(&each) })
}
