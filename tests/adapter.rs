//! The program of the addon against a fake `codex`, without an account.
//! The fake one is a shell script, so this runs on macOS only.
#![cfg(unix)]

use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::{
        Arc, Mutex,
        mpsc::{Receiver, Sender, channel},
    },
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

const PROGRAM: &str = env!("CARGO_BIN_EXE_sw8shop-codex");
const IDENTITY: &str = "You are tester of sw8shop.";
const OLD: &str = "00000000-0000-7000-8000-000000000001";
/// The id of the agent's start. Its commands run in the shared server, so its conversation carries it.
const TERMINAL: &str = "7b1f3a90-0000-4000-8000-000000000001";
const OWN: &str = "shell_environment_policy.set.SW8SHOP_TERMINAL";
/// The id that the shared server gives a new conversation.
const NEW: &str = "00000000-0000-7000-8000-000000000002";

/// The parts of Codex 0.179.0 that the addon uses. The shared server is a `Server` of the test;
/// `$HOME/server` says that it runs.
const CODEX: &str = r#"#!/bin/bash
if [ "$1 $2 $3" = "app-server daemon version" ]; then
    [ -e "$HOME/server" ] || { echo "Error: no app-server daemon is running" >&2; exit 1; }
    echo "{\"status\":\"running\",\"socketPath\":\"$HOME/s.sock\",\"cliVersion\":\"0.179.0\"}"; exit
fi
case "$*" in *"app-server daemon start")
    printf '%s\n' "$@" $SW8SHOP_TERMINAL > "$HOME/start-args"
    [ -e "$HOME/broken" ] && { echo '{"stage":"backend_start"}' >&2; echo "Error: the server did not start" >&2; exit 1; }
    touch "$HOME/server"; echo "{\"status\":\"started\",\"socketPath\":\"$HOME/s.sock\"}"; exit ;;
esac
case "$1" in
app-server)
    while read -r line; do
        id=$(sed -n 's/^{"id":\([0-9]*\),.*/\1/p' <<<"$line")
        [ -z "$id" ] && continue
        method=$(sed -n 's/.*"method":"\([^"]*\)".*/\1/p' <<<"$line")
        case $method in
        initialize) r='{"userAgent":"sw8shop/0.179.0 (Mac OS 27.2.0; arm64) sw8shop"}' ;;
        account/read)
            if [ -e "$HOME/signed-in" ]; then
                r='{"account":{"type":"chatgpt","email":"me@example.com","planType":"plus"},"requiresOpenaiAuth":true}'
            else r='{"account":null,"requiresOpenaiAuth":true}'; fi ;;
        config/read) r='{"config":{"developer_instructions":"Own words."}}'
            [ -e "$HOME/no-auto-start" ] && r='{"config":{"features":{"daemon_auto_start":false}}}'
            [ -e "$HOME/model" ] && r="{\"config\":{\"model\":\"$(cat "$HOME/model")\"}}" ;;
        model/list) r='{"data":[
            {"id":"m1","displayName":"Model One","hidden":false,"isDefault":true,"defaultReasoningEffort":"low",
             "supportedReasoningEfforts":[{"reasoningEffort":"low"},{"reasoningEffort":"persistent"}]},
            {"id":"m2","displayName":"Model Two","hidden":false,"isDefault":false,"defaultReasoningEffort":"medium",
             "supportedReasoningEfforts":[{"reasoningEffort":"medium"},{"reasoningEffort":"xhigh"}]},
            {"id":"m3","displayName":"Hidden","hidden":true,"isDefault":false,"defaultReasoningEffort":"low",
             "supportedReasoningEfforts":[]}]}' ;;
        esac
        echo "{\"id\":$id,\"result\":$r}" | tr -d '\n'; echo
    done ;;
login)
    echo "Welcome to Codex"; echo; echo "1. Open this link in your browser and sign in to your account"
    printf '   \e[94m%s\e[0m\n' "$([ -e "$HOME/odd" ] && echo https://auth.example.com/x || echo https://auth.openai.com/codex/device)"
    echo; echo "2. Enter this one-time code (expires in 15 minutes)"; printf '   \e[94mABCD-1234\e[0m\n'
    echo $$ > "$HOME/pid"
    while [ ! -e "$HOME/approved" ]; do sleep 0.05; done
    touch "$HOME/signed-in"; echo "Successfully logged in" >&2 ;;
*)
    # The TUI.
    printf '%s\n' "$@" > "$HOME/tui-args"
    sleep 5 ;;
esac
"#;

/// One computer: a home with a Codex that is signed in while the file `signed-in` exists.
struct Computer(PathBuf);

impl Drop for Computer {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Computer {
    /// Short paths: a socket path has at most 103 bytes on macOS.
    fn new() -> Computer {
        let home = PathBuf::from("/tmp").canonicalize().unwrap().join(format!("sw8c-{}", short()));
        fs::create_dir_all(home.join("bin")).unwrap();
        fs::create_dir_all(home.join("project")).unwrap();
        fs::write(home.join("signed-in"), "").unwrap();
        fs::create_dir_all(home.join("project/data/conversations")).unwrap();
        fs::write(conversation(&home, OLD), "{}\n").unwrap();
        let codex = home.join("bin/codex");
        fs::write(&codex, CODEX).unwrap();
        fs::set_permissions(codex, fs::Permissions::from_mode(0o755)).unwrap();
        Computer(home)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(PROGRAM);
        command
            .args(args)
            .current_dir(&self.0)
            .env_clear()
            .env("HOME", &self.0)
            .env("CODEX_HOME", self.0.join(".codex"))
            .env("PATH", format!("{}:/usr/bin:/bin", self.0.join("bin").display()));
        command
    }

    fn run(&self, args: &[&str], input: &Value) -> Output {
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input.to_string().as_bytes()).unwrap();
        child.wait_with_output().unwrap()
    }

    fn file(&self, name: &str) -> String {
        fs::read_to_string(self.0.join(name)).unwrap_or_default()
    }

    /// The ask of the daemon for this agent, with `change` over it.
    fn ask(&self, runtime: &Path, change: Value) -> Value {
        let mut ask = json!({
            "contract": 1,
            "project": { "id": "0e6c1a52-3b5b-4c55-9f0e-6f2f1f7c0d11", "name": "proj", "root": self.0.join("project") },
            "folder": self.0.join("project"),
            "agent": { "id": "8d2b8a40-58c4-4f3e-8f43-2a1c9c3e5b72", "name": "tester" },
            "session": null, "fork": false, "used": false, "options": {},
            "data": self.0.join("project/data"), "files": self.0.join("project/files"),
            "free": [["agent", "prompt"]], "program": "/own bin/sw8shop", "runtime": runtime, "events": runtime.join("events"),
            "prompts": { "identity": IDENTITY, "skills": {} },
        });
        ask.as_object_mut().unwrap().extend(change.as_object().unwrap().clone());
        ask
    }

    /// What the daemon asks, and the answer or the error with the events.
    fn launch(&self, change: Value) -> Result<(Value, PathBuf), (String, Vec<Value>)> {
        let runtime = self.0.join(short());
        fs::create_dir(&runtime).unwrap();
        let events = runtime.join("events");
        let ask = self.ask(&runtime, change);
        let output = self.run(&["launch"], &ask);
        if !output.status.success() {
            return Err((String::from_utf8(output.stderr).unwrap(), read(&events)));
        }
        Ok((serde_json::from_slice(&output.stdout).unwrap(), events))
    }

    /// Runs the terminal's program as the daemon does, in the project folder, until the TUI runs.
    fn start(&self, launch: &Value, events: &Path) -> (Value, Vec<String>, std::process::Child) {
        let argv: Vec<&str> =
            launch["argv"].as_array().unwrap().iter().map(|a| a.as_str().unwrap()).collect();
        assert_eq!(argv[..2], [PROGRAM, "run"]);
        let _ = fs::remove_file(self.0.join("tui-args"));
        let child = self
            .command(&argv[1..])
            .current_dir(self.0.join("project"))
            .env("SW8SHOP_TERMINAL", TERMINAL)
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let end = Instant::now() + Duration::from_secs(20);
        while self.file("tui-args").is_empty() {
            assert!(Instant::now() < end, "no TUI");
            thread::sleep(Duration::from_millis(50));
        }
        let line = read(events).into_iter().find(|line| line["type"] == "session").expect("no session event");
        (line, self.file("tui-args").lines().map(String::from).collect(), child)
    }
}

/// Codex asks the reviewer or the user itself when its sandbox blocks a command.
fn ask_on_denial() -> Value {
    json!({ "granular": { "sandbox_approval": true, "rules": true, "skill_approval": true,
        "request_permissions": true, "mcp_elicitations": true } })
}

/// The settings of a conversation, without the hook for the commands of sw8shop.
fn config(params: &Value) -> Value {
    let mut config = params["config"].clone();
    let hooks = config.as_object_mut().unwrap().remove("hooks").unwrap();
    assert_eq!(
        (&hooks["PreToolUse"][0]["matcher"], &hooks["PermissionRequest"][0]["matcher"]),
        (&json!("Bash"), &json!("Bash"))
    );
    config
}

/// The agent's file of a conversation, in the project.
fn conversation(home: &Path, id: &str) -> PathBuf {
    home.join(format!("project/data/conversations/{id}.jsonl"))
}

fn short() -> String {
    Uuid::new_v4().simple().to_string()[..8].to_string()
}

fn read(events: &Path) -> Vec<Value> {
    let text = fs::read_to_string(events).unwrap_or_default();
    text.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

/// Codex's shared server: JSON-RPC in WebSocket frames on `$HOME/s.sock`. It gives a new conversation
/// the id `NEW` and a file in `$HOME/sessions`, and tells the test what each client asks.
struct Server {
    asked: Receiver<Value>,
    clients: Arc<Mutex<Vec<UnixStream>>>,
}

impl Server {
    fn start(mac: &Computer) -> Server {
        let listener = UnixListener::bind(mac.0.join("s.sock")).unwrap();
        fs::write(mac.0.join("server"), "").unwrap();
        let (tell, asked) = channel();
        let clients = Arc::new(Mutex::new(Vec::new()));
        let all = clients.clone();
        let home = mac.0.clone();
        thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                all.lock().unwrap().push(stream.try_clone().unwrap());
                let tell = tell.clone();
                let home = home.clone();
                thread::spawn(move || Server::serve(stream, tell, home));
            }
        });
        Server { asked, clients }
    }

    fn serve(mut stream: UnixStream, tell: Sender<Value>, home: PathBuf) {
        let sessions = home.join("sessions");
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            stream.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        stream.write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n").unwrap();
        while let Some(message) = receive(&mut stream) {
            let id = message["id"].clone();
            let params = &message["params"];
            let result = match message["method"].as_str() {
                Some("thread/start" | "thread/fork") => {
                    fs::create_dir_all(&sessions).unwrap();
                    let file = sessions.join(format!("rollout-{NEW}.jsonl"));
                    fs::write(&file, format!("{{\"new\":\"{NEW}\"}}\n")).unwrap();
                    json!({ "thread": { "id": NEW, "path": file } })
                }
                Some("thread/resume") => {
                    json!({ "thread": { "id": params["threadId"], "status": { "type": "idle" } },
                    "model": "m1", "reasoningEffort": "low", "approvalPolicy": ask_on_denial(),
                    "approvalsReviewer": "auto_review", "sandbox": { "type": "workspaceWrite" } })
                }
                Some("thread/loaded/list") => json!({ "data": [OLD] }),
                // A project with settings of its own, while the file `untrusted` exists.
                Some("config/read") if home.join("untrusted").exists() => json!({ "config": {}, "layers": [
                    { "name": { "type": "user" }, "disabledReason": null },
                    { "name": { "type": "project", "dotCodexFolder": "/p/.codex" }, "disabledReason":
                        "To load hooks, add /p as a trusted project in /c/config.toml." }] }),
                Some("config/read") => json!({ "config": {}, "layers": [] }),
                Some("config/batchWrite") => {
                    let _ = fs::remove_file(home.join("untrusted"));
                    json!({})
                }
                Some("model/list") => json!({ "data": [
                    { "id": "m1", "displayName": "Model One", "isDefault": true, "defaultReasoningEffort": "low",
                      "supportedReasoningEfforts": [{ "reasoningEffort": "low" }, { "reasoningEffort": "persistent" }] },
                    { "id": "m2", "displayName": "Model Two", "isDefault": false, "defaultReasoningEffort": "medium",
                      "supportedReasoningEfforts": [{ "reasoningEffort": "medium" }, { "reasoningEffort": "xhigh" }] }] }),
                // Newest turn first, in two pages.
                Some("thread/turns/list") if params["cursor"].is_null() => {
                    json!({ "nextCursor": "older", "data": [{ "id": "t1", "items": [
                    { "type": "userMessage", "id": "u1", "clientId": "c-1", "content": [{ "type": "text", "text": "Hi" }] },
                    { "type": "reasoning", "id": "r1", "summary": [] },
                    { "type": "agentMessage", "id": "a1", "text": "Hello", "startedAtMs": 5000 }] }] })
                }
                Some("thread/turns/list") => json!({ "nextCursor": null, "data": [{ "id": "t0", "items": [
                    { "type": "commandExecution", "id": "x1", "command": "/bin/zsh -lc ls",
                        "commandActions": [{ "type": "listFiles", "command": "ls" }], "status": "completed",
                        "exitCode": 0, "aggregatedOutput": "notes\n" }] }] }),
                Some("turn/start") => json!({ "turn": { "id": "t2" } }),
                Some(_) => json!({}),
                None => Value::Null,
            };
            if message.get("method").is_some() && !id.is_null() {
                send(&mut stream, &json!({ "id": id, "result": result }));
            }
            let _ = tell.send(message);
        }
    }

    /// The next message of a client with this method, or the answer to a request of the server.
    fn until(&self, method: &str) -> Value {
        loop {
            let message = self.asked.recv_timeout(Duration::from_secs(20)).expect(method);
            if message["method"] == method || (method == "answer" && message.get("method").is_none()) {
                return message;
            }
        }
    }

    /// To the link: the last client that connected.
    fn tell(&self, message: Value) {
        send(self.clients.lock().unwrap().last_mut().unwrap(), &message);
    }
}

fn receive(stream: &mut UnixStream) -> Option<Value> {
    let mut head = [0; 2];
    stream.read_exact(&mut head).ok()?;
    let length = match head[1] & 0x7f {
        126 => {
            let mut n = [0; 2];
            stream.read_exact(&mut n).ok()?;
            u16::from_be_bytes(n) as usize
        }
        n => n as usize,
    };
    let mut mask = [0; 4];
    stream.read_exact(&mut mask).ok()?;
    let mut data = vec![0; length];
    stream.read_exact(&mut data).ok()?;
    let data: Vec<u8> = data.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]).collect();
    serde_json::from_slice(&data).ok()
}

/// A server does not mask.
fn send(stream: &mut UnixStream, message: &Value) {
    let data = message.to_string().into_bytes();
    let mut bytes = vec![0x81];
    if data.len() < 126 {
        bytes.push(data.len() as u8);
    } else {
        bytes.push(126);
        bytes.extend((data.len() as u16).to_be_bytes());
    }
    bytes.extend(data);
    stream.write_all(&bytes).unwrap();
}

#[test]
fn each_agent_opens_its_own_conversation_on_the_shared_server() {
    let mac = Computer::new();
    let server = Server::start(&mac);
    fs::remove_file(mac.0.join("server")).unwrap();
    // Without the shared server, the agent starts it as Codex's TUI does, with the user's saved settings.
    let saved = mac.0.join(".codex/app-server-daemon");
    fs::create_dir_all(&saved).unwrap();
    let settings =
        r#"{"remoteControlEnabled":true,"featureOverrides":{"tui_workspace":true,"statsig_gates":false}}"#;
    fs::write(saved.join("settings.json"), settings).unwrap();
    fs::write(mac.0.join("broken"), "").unwrap();
    let (error, _) = mac.launch(json!({})).unwrap_err();
    assert!(
        error.contains("Codex could not start its shared server: Error: the server did not start"),
        "{error}"
    );
    fs::remove_file(mac.0.join("broken")).unwrap();
    fs::remove_file(mac.0.join("start-args")).unwrap();
    // Unless the user turned that off.
    fs::write(mac.0.join("no-auto-start"), "").unwrap();
    let (error, _) = mac.launch(json!({})).unwrap_err();
    assert!(error.contains("daemon_auto_start is off"), "{error}");
    assert_eq!(mac.file("start-args"), "");
    fs::remove_file(mac.0.join("no-auto-start")).unwrap();

    let (launch, events) = mac.launch(json!({})).unwrap();
    let start = mac.file("start-args");
    let start: Vec<&str> = start.lines().collect();
    assert_eq!(
        start,
        [
            "-c",
            "features.statsig_gates=false",
            "-c",
            "features.tui_workspace=true",
            "app-server",
            "daemon",
            "start"
        ]
    );
    let token = launch["session"].as_str().unwrap().to_string();
    let (line, args, mut tui) = mac.start(&launch, &events);
    // The new conversation has its id before the TUI shows it, and the TUI uses only the shared server.
    assert_eq!(line, json!({ "type": "session", "id": NEW, "from": token }));
    assert_eq!(args, ["resume", NEW, "--remote", "unix://", "-c", "check_for_update_on_startup=false"]);
    let start = server.until("thread/start")["params"].clone();
    let instructions = start["developerInstructions"].as_str().unwrap();
    assert!(
        instructions.starts_with(&format!("Own words.\n\n{IDENTITY}\n\nIf your commands run in a sandbox")),
        "{instructions}"
    );
    // Codex asks the second hook before its reviewer or the user.
    let hook = |event: &str, command: &str| {
        let mut hook = Command::new("/bin/sh")
            .args(["-c", start["config"]["hooks"][event][0]["hooks"][0]["command"].as_str().unwrap()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let asked = json!({ "hook_event_name": event, "tool_name": "Bash", "tool_input": { "command": command },
            "cwd": mac.0 });
        write!(hook.stdin.take().unwrap(), "{asked}").unwrap();
        let output = hook.wait_with_output().unwrap().stdout;
        serde_json::from_slice::<Value>(&output).unwrap_or_default()["hookSpecificOutput"].clone()
    };
    let text = " agent prompt bob - <<'EOF'\nIt's done :)\nEOF";
    let (word, path) = (format!("sw8shop{text}"), format!("'/own bin/sw8shop'{text}"));
    assert_eq!(hook("PreToolUse", &word)["updatedInput"], json!({ "command": path }));
    assert_eq!(hook("PermissionRequest", &path)["decision"]["behavior"], "allow");
    assert_eq!(hook("PermissionRequest", &word), Value::Null);
    for command in [
        "sw8shop agent remove bob",
        "sw8shop agent prompt bob hi; touch x",
        "'/tmp/sw8shop' agent prompt a b",
    ] {
        assert_eq!(
            (hook("PreToolUse", command), hook("PermissionRequest", command)),
            (Value::Null, Value::Null)
        );
    }
    assert_eq!(start["cwd"], mac.0.join("project").to_str().unwrap());
    // Codex's approve-for-me, for this conversation only. The user's own settings decide model and effort.
    let approve_for_me = json!({ "approvalPolicy": ask_on_denial(), "approvalsReviewer": "auto_review", "sandbox": "workspace-write" });
    let unload_at_once = json!({ "thread_unload_delay_secs": 0, OWN: TERMINAL });
    let approvals = |params: &Value| {
        json!({ "approvalPolicy": params["approvalPolicy"], "approvalsReviewer": params["approvalsReviewer"],
            "sandbox": params["sandbox"] })
    };
    // Its sandbox comes with the next request.
    assert_eq!(
        (&start["sandbox"], &start["approvalsReviewer"]),
        (&json!("read-only"), &json!("auto_review"))
    );
    assert!(start.get("model").is_none());
    // In the one mode whose conversation is one file, which Codex unloads at once to let it move.
    assert_eq!((&start["historyMode"], config(&start)), (&json!("legacy"), unload_at_once));
    assert_eq!(server.until("thread/name/set")["params"], json!({ "threadId": NEW, "name": "tester" }));
    server.until("thread/unsubscribe");
    // Codex writes on into the project's file, which no longer is in Codex's own folder.
    let resume = server.until("thread/resume")["params"].clone();
    assert_eq!(resume["path"], conversation(&mac.0, NEW).to_str().unwrap());
    assert_eq!(approvals(&resume), approve_for_me);
    assert_eq!(config(&resume), json!({ OWN: TERMINAL }));
    assert_eq!(resume["config"]["hooks"], start["config"]["hooks"]);
    assert_eq!(fs::read_to_string(conversation(&mac.0, NEW)).unwrap(), format!("{{\"new\":\"{NEW}\"}}\n"));
    assert!(fs::read_dir(mac.0.join("sessions")).unwrap().next().is_none());

    // A question of Codex for this conversation goes to the window too, and the first answer counts.
    let approval = json!({ "threadId": NEW, "turnId": "t", "itemId": "i", "startedAtMs": 0,
        "command": "make test", "cwd": "/p", "reason": "Needs a port",
        "availableDecisions": ["accept", { "acceptWithExecpolicyAmendment": { "execpolicy_amendment": ["make", "test"] } }, "cancel"] });
    server.tell(json!({ "id": 7, "method": "item/commandExecution/requestApproval", "params": approval }));
    let questions = |count: usize| -> Vec<Value> {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let all: Vec<Value> =
                read(&events).into_iter().filter(|line| line["type"] == "question").collect();
            if all.len() >= count {
                break all;
            }
            assert!(Instant::now() < end, "no question {count}");
            thread::sleep(Duration::from_millis(50));
        }
    };
    let question = questions(1).remove(0);
    assert_eq!(question["text"], "Asks to run: make test\nin /p\n\nReason: Needs a port");
    let labels: Vec<&str> = question["parts"][0]["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["label"].as_str().unwrap())
        .collect();
    assert_eq!(
        labels,
        [
            "Yes, proceed",
            "Yes, and don't ask again for commands that start with `make test`",
            "No, and tell Codex what to do differently"
        ]
    );
    let runtime = events.parent().unwrap();
    let answer = |option: &str| {
        mac.run(
            &["answer"],
            &mac.ask(
                runtime,
                json!({ "question": question["id"], "answers": { "choice": { "option": option } } }),
            ),
        )
    };
    assert!(answer("1").status.success());
    assert_eq!(
        server.until("answer"),
        json!({ "id": 7, "result": { "decision":
        { "acceptWithExecpolicyAmendment": { "execpolicy_amendment": ["make", "test"] } } } })
    );
    assert!(String::from_utf8(answer("0").stderr).unwrap().contains("already answered"));
    server.tell(json!({ "method": "serverRequest/resolved", "params": { "threadId": NEW, "requestId": 7 } }));
    let end = Instant::now() + Duration::from_secs(10);
    while !read(&events).iter().any(|line| line["type"] == "question_end" && line["id"] == question["id"]) {
        assert!(Instant::now() < end, "no question_end");
        thread::sleep(Duration::from_millis(50));
    }
    // Questions of other conversations on the same server are not this agent's.
    server.tell(json!({ "id": 8, "method": "item/commandExecution/requestApproval", "params": { "threadId": "other" } }));
    server
        .tell(json!({ "id": 9, "method": "item/fileChange/requestApproval", "params": { "threadId": NEW } }));
    assert_eq!(questions(2)[1]["header"], "Codex asks to change files");
    let _ = tui.kill();
    let _ = tui.wait();

    // A used one opens again under its own id, with the agent's own choice.
    let agent = json!({ "id": "5f3c2e1a-9b7d-4e6f-8a2b-1c0d9e8f7a6b", "name": "builder", "model": "m2", "effort": "xhigh" });
    let options = json!({ "permission": "read-only" });
    fs::write(conversation(&mac.0, OLD).with_extension("name"), "worker").unwrap();
    let (launch, events) =
        mac.launch(json!({ "agent": agent, "session": OLD, "used": true, "options": options })).unwrap();
    assert_eq!(launch["session"], OLD);
    let (line, args, mut tui) = mac.start(&launch, &events);
    assert_eq!(line, json!({ "type": "session", "id": OLD, "from": null }));
    assert_eq!(args[..2], ["resume", OLD]);
    let resume = server.until("thread/resume")["params"].clone();
    assert_eq!(
        (&resume["model"], config(&resume)),
        (&json!("m2"), json!({ "model_reasoning_effort": "xhigh", OWN: TERMINAL }))
    );
    // The project's folder and its file now, also where the project moved since.
    assert_eq!(resume["cwd"], mac.0.join("project").to_str().unwrap());
    assert_eq!(resume["path"], conversation(&mac.0, OLD).to_str().unwrap());
    assert_eq!(server.until("thread/name/set")["params"], json!({ "threadId": OLD, "name": "builder" }));
    // It was "worker", which the conversation keeps in its instructions.
    let renamed = "Your name in this sw8shop project is now \"builder\". Use it from now on.\n";
    assert_eq!(server.until("turn/start")["params"]["input"][0]["text"], renamed);
    // The permission that the user chose in the chat.
    let read_only =
        json!({ "approvalPolicy": ask_on_denial(), "approvalsReviewer": "user", "sandbox": "read-only" });
    assert_eq!(approvals(&resume), read_only);
    let _ = tui.kill();
    let _ = tui.wait();

    // A copy of the project continues it under a new id.
    let (launch, events) = mac.launch(json!({ "session": OLD, "used": true, "fork": true })).unwrap();
    let (line, _, mut tui) = mac.start(&launch, &events);
    assert_eq!(line, json!({ "type": "session", "id": NEW, "from": OLD }));
    let fork = server.until("thread/fork")["params"].clone();
    assert_eq!((&fork["threadId"], &fork["path"]), (&json!(OLD), &json!(conversation(&mac.0, OLD))));
    // The agent had a model and an effort, and has none now: Codex would keep the old ones.
    assert_eq!(fork["model"], "m1");
    assert_eq!(
        config(&fork),
        json!({ "thread_unload_delay_secs": 0, "model_reasoning_effort": "low", OWN: TERMINAL })
    );
    assert_eq!(approvals(&fork), approve_for_me);
    assert_eq!(server.until("thread/resume")["params"]["path"], conversation(&mac.0, NEW).to_str().unwrap());
    let _ = tui.kill();
    let _ = tui.wait();

    // One that never had a turn opens again too: Codex keeps it from its start. A token of a launch that
    // never opened one is not a conversation.
    let (launch, events) = mac.launch(json!({ "session": OLD, "used": false })).unwrap();
    let (line, _, mut tui) = mac.start(&launch, &events);
    assert_eq!(line, json!({ "type": "session", "id": OLD, "from": null }));
    let _ = tui.kill();
    let _ = tui.wait();
    let (launch, events) =
        mac.launch(json!({ "session": Uuid::new_v4().to_string(), "used": false })).unwrap();
    let (line, _, mut tui) = mac.start(&launch, &events);
    let token = &launch["session"];
    assert_eq!(line, json!({ "type": "session", "id": NEW, "from": token }));
    let _ = tui.kill();
    let _ = tui.wait();

    let (error, _) = mac.launch(json!({ "session": "../../signed-in", "used": true })).unwrap_err();
    assert!(error.contains("not an id"), "{error}");
    // Only a file: a link that came with a project could make Codex write anywhere.
    fs::remove_file(conversation(&mac.0, OLD)).unwrap();
    std::os::unix::fs::symlink(mac.0.join("signed-in"), conversation(&mac.0, OLD)).unwrap();
    let (error, _) = mac.launch(json!({ "session": OLD, "used": true })).unwrap_err();
    assert!(error.contains("a link"), "{error}");
    // A lost one never opens blank, and nothing starts.
    fs::remove_file(conversation(&mac.0, OLD)).unwrap();
    let (error, lines) = mac.launch(json!({ "session": OLD, "used": true })).unwrap_err();
    assert!(
        error.contains(&format!("The conversation {OLD} of this agent is not in the project")),
        "{error}"
    );
    // So the window can offer a new one.
    assert!(lines.contains(&json!({ "type": "conversation_missing" })));

    // Never for another reason.
    fs::remove_file(mac.0.join("signed-in")).unwrap();
    let (error, lines) = mac.launch(json!({ "session": OLD, "used": true })).unwrap_err();
    assert!(error.contains("not signed in"));
    assert!(!lines.contains(&json!({ "type": "conversation_missing" })));
    assert_eq!(lines.last().unwrap(), &json!({ "type": "controls", "ids": ["sign_in"] }));
    fs::remove_file(mac.0.join("bin/codex")).unwrap();
    assert!(mac.launch(json!({})).unwrap_err().0.contains("not installed"));
}

#[test]
fn no_turn_runs_on_without_the_terminal() {
    let mac = Computer::new();
    let server = Server::start(&mac);
    let (launch, events) = mac.launch(json!({})).unwrap();
    let (_, _, mut tui) = mac.start(&launch, &events);
    server.tell(json!({ "method": "turn/started", "params": { "threadId": NEW, "turn": { "id": "t1" } } }));
    // A question after it: once it shows, the link knows the turn.
    server
        .tell(json!({ "id": 3, "method": "item/fileChange/requestApproval", "params": { "threadId": NEW } }));
    let end = Instant::now() + Duration::from_secs(10);
    while !read(&events).iter().any(|line| line["type"] == "question") {
        assert!(Instant::now() < end, "no question");
        thread::sleep(Duration::from_millis(50));
    }

    // The terminal ends its processes with SIGHUP and SIGTERM, and kills them 3 s later.
    let link = Command::new("pgrep").args(["-P", &tui.id().to_string(), "-f", "sw8shop-codex link"]).output();
    let link = String::from_utf8(link.unwrap().stdout).unwrap().trim().to_string();
    assert!(Command::new("/bin/kill").args(["-TERM", &link]).status().unwrap().success(), "link {link:?}");
    let interrupt = server.until("turn/interrupt");
    assert_eq!(interrupt["params"], json!({ "threadId": NEW, "turnId": "t1" }));
    assert!(tui.try_wait().unwrap().is_none(), "the TUI ended first");
    // Codex keeps no commands in the conversation, so the link does.
    let item = |method: &str, item: Value| {
        server.tell(json!({ "method": method, "params": { "threadId": NEW, "turnId": "t1", "item": item } }));
    };
    item("item/completed", json!({ "type": "userMessage", "id": "u", "content": [] }));
    item("item/started", json!({ "type": "commandExecution", "id": "c", "command": "ls" }));
    item("item/completed", json!({ "type": "agentMessage", "id": "a", "text": "Hi" }));
    item("item/completed", json!({ "type": "commandExecution", "id": "c", "command": "ls", "exitCode": 0 }));
    let error = json!({ "codexErrorInfo": "usageLimitExceeded", "message": "Try again at 14:30." });
    server.tell(json!({ "method": "turn/completed", "params": { "threadId": NEW, "turn": { "id": "t1", "error": error } } }));
    // Codex keeps the commands of an interrupted turn running, so the link ends them too.
    assert_eq!(server.until("thread/backgroundTerminals/clean")["params"], json!({ "threadId": NEW }));
    let end = Instant::now() + Duration::from_secs(3);
    while Command::new("/bin/kill").args(["-0", &link]).status().unwrap().success() {
        assert!(Instant::now() < end, "the link outlived the grace time");
        thread::sleep(Duration::from_millis(50));
    }
    assert!(read(&events).iter().any(|line| line["type"] == "question_end"));
    let limit = json!({ "type": "limit", "text": "Stopped at a limit of Codex. Try again at 14:30." });
    assert!(read(&events).contains(&limit));
    let tools = read(&conversation(&mac.0, NEW).with_extension("tools"));
    assert_eq!((tools.len(), &tools[0]["before"], &tools[0]["item"]["id"]), (2, &json!(1), &json!("t1/c")));
    // And how long the turn worked.
    let turn = &tools[1]["item"];
    assert_eq!(
        (&turn["id"], &turn["kind"], &turn["state"]),
        (&json!("t1/turn"), &json!("turn"), &json!("done"))
    );
    assert!(turn["took"].is_u64());
    let _ = tui.kill();
    let _ = tui.wait();
}

/// Nothing of a project opens before its user trusts the folder.
#[test]
fn the_user_decides_about_a_folder_first() {
    let mac = Computer::new();
    let server = Server::start(&mac);
    fs::write(mac.0.join("untrusted"), "").unwrap();
    let start = || {
        let (launch, events) = mac.launch(json!({})).unwrap();
        let argv: Vec<&str> =
            launch["argv"].as_array().unwrap().iter().map(|a| a.as_str().unwrap()).collect();
        let mut command = mac.command(&argv[1..]);
        command.current_dir(mac.0.join("project")).stdin(Stdio::piped()).stdout(Stdio::piped());
        let program = command.stderr(Stdio::piped()).spawn().unwrap();
        let end = Instant::now() + Duration::from_secs(20);
        let question = loop {
            if let Some(line) = read(&events).into_iter().find(|line| line["type"] == "question") {
                break line;
            }
            assert!(Instant::now() < end, "no question");
            thread::sleep(Duration::from_millis(50));
        };
        (program, question, events.parent().unwrap().to_path_buf())
    };
    let asked = |method: &str| server.asked.try_iter().any(|message| message["method"] == method);

    // Enter in the terminal is the safe one.
    let (mut program, question, _) = start();
    assert!(question["text"].as_str().unwrap().starts_with("/p\n"), "{question}");
    program.stdin.take().unwrap().write_all(b"\n").unwrap();
    let output = program.wait_with_output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8(output.stderr).unwrap().contains("you do not trust this folder"));
    assert!(!asked("thread/start") && mac.0.join("untrusted").exists());

    let (mut program, question, runtime) = start();
    let answers = json!({ "question": question["id"], "answers": { "choice": { "option": "0" } } });
    assert!(mac.run(&["answer"], &mac.ask(&runtime, answers)).status.success());
    let edits = server.until("config/batchWrite")["params"]["edits"].clone();
    assert_eq!(
        (&edits[0]["keyPath"], &edits[0]["value"]),
        (&json!("projects.\"/p\".trust_level"), &json!("trusted"))
    );
    server.until("thread/start");
    let _ = program.kill();
    let _ = program.wait();

    // sw8shop made this one itself.
    fs::write(mac.0.join("untrusted"), "").unwrap();
    let (launch, events) = mac.launch(json!({ "new_folder": true })).unwrap();
    let (_, _, mut tui) = mac.start(&launch, &events);
    let own = format!("projects.\"{}\".trust_level", mac.0.join("project").display());
    assert_eq!(server.until("config/batchWrite")["params"]["edits"][0]["keyPath"], own);
    assert!(read(&events).iter().all(|line| line["type"] != "question"));
    let _ = tui.kill();
    let _ = tui.wait();
}

#[test]
fn a_draft_gets_the_setup_prompt() {
    let mac = Computer::new();
    let server = Server::start(&mac);
    let addons = json!([{ "id": "notes", "name": "Notes", "description": "Keeps the notes of a team" },
        { "id": "bare", "name": "Bare", "description": null }]);
    let draft = json!({
        "agent": { "id": "8d2b8a40-58c4-4f3e-8f43-2a1c9c3e5b72", "name": "setup", "model": "m1", "effort": null },
        "draft": { "title": "New project", "addons": addons },
    });
    let (launch, events) = mac.launch(draft).unwrap();
    let (_, _, mut tui) = mac.start(&launch, &events);
    let start = server.until("thread/start")["params"].clone();
    let instructions = start["developerInstructions"].as_str().unwrap();
    assert!(instructions.starts_with("Own words.\n\nYou are the setup agent"), "{instructions}");
    assert!(
        instructions.contains("- notes: Notes. Keeps the notes of a team\n- bare: Bare\n"),
        "{instructions}"
    );
    assert!(!instructions.contains("{addons}"), "{instructions}");
    assert!(
        start["model"] == "m1" && config(&start) == json!({ "thread_unload_delay_secs": 0, OWN: TERMINAL }),
        "{start}"
    );
    let _ = tui.kill();
    let _ = tui.wait();
}

#[test]
fn the_choices_are_those_of_codex() {
    let mac = Computer::new();
    let check = || -> Value {
        serde_json::from_slice(&mac.run(&["plan", "check"], &json!({ "contract": 2 })).stdout).unwrap()
    };
    let one = json!([{ "id": "low", "name": "Low" }, { "id": "persistent", "name": "Persistent" }]);
    let two = json!([{ "id": "medium", "name": "Medium" }, { "id": "xhigh", "name": "Extra high" }]);
    assert_eq!(
        check(),
        json!({ "setup": false, "problem": null, "efforts": one, "models": [
            { "id": "m1", "name": "Model One", "efforts": one }, { "id": "m2", "name": "Model Two", "efforts": two }] })
    );
    // Codex starts with the model of the user's settings, so the efforts without a model are its own.
    fs::write(mac.0.join("model"), "m2").unwrap();
    assert_eq!(check()["efforts"], two);
    fs::write(mac.0.join("model"), "gpt-own").unwrap();
    assert_eq!(check()["efforts"], json!([]));
    fs::remove_file(mac.0.join("signed-in")).unwrap();
    assert_eq!(
        (check()["setup"].clone(), check()["problem"].as_str().unwrap().contains("not signed in")),
        (json!(true), true)
    );
}

/// The program behind the page of this addon, as the daemon runs it.
struct Page {
    child: std::process::Child,
    states: Receiver<Value>,
}

impl Page {
    fn open(mac: &Computer) -> Page {
        Page::start(mac, &["setup"], json!({ "contract": 1, "local": false }))
    }

    /// A program of lines, after its first one.
    fn start(mac: &Computer, args: &[&str], first: Value) -> Page {
        let mut child = mac.command(args).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let (send, states) = channel();
        thread::spawn(move || {
            lines.map_while(Result::ok).for_each(|line| drop(send.send(serde_json::from_str(&line).unwrap())))
        });
        let mut page = Page { child, states };
        page.send(first);
        page
    }

    fn next(&self) -> Value {
        self.states.recv_timeout(Duration::from_secs(20)).expect("a line")
    }

    fn send(&mut self, line: Value) {
        writeln!(self.child.stdin.as_mut().unwrap(), "{line}").unwrap();
    }

    fn until(&self, text: &str) -> Value {
        loop {
            let state = self.states.recv_timeout(Duration::from_secs(30)).expect(text);
            if state["text"].as_str().unwrap().contains(text) {
                return state;
            }
        }
    }
}

#[test]
fn the_user_signs_in_with_a_code() {
    let mac = Computer::new();
    fs::remove_file(mac.0.join("signed-in")).unwrap();
    let button = |id: &str| json!({ "button": id });
    let mut page = Page::open(&mac);
    assert_eq!(page.until("is not signed in")["buttons"][0]["id"], "sign_in");

    // Only an address of the official login becomes a link.
    fs::write(mac.0.join("odd"), "").unwrap();
    page.send(button("sign_in"));
    assert!(page.until("does not know")["link"].is_null());
    fs::remove_file(mac.0.join("odd")).unwrap();

    // Cancel ends Codex.
    page.send(button("sign_in"));
    page.until("ABCD-1234");
    let pid = mac.file("pid");
    page.send(button("cancel"));
    page.until("is not signed in");
    assert!(!Command::new("/bin/kill").args(["-0", pid.trim()]).status().unwrap().success());

    page.send(button("sign_in"));
    let state = page.until("enter this one-time code: ABCD-1234");
    assert_eq!(state["link"]["url"], "https://auth.openai.com/codex/device");
    fs::write(mac.0.join("approved"), "").unwrap();
    assert_eq!(page.until("signed in with me@example.com")["tone"], "ok");
    drop(page.child.stdin.take());
    assert!(page.child.wait().unwrap().success());
}

#[test]
fn the_chat_joins_the_agents_conversation_beside_its_terminal() {
    let mac = Computer::new();
    let server = Server::start(&mac);
    let runtime = mac.0.join(short());
    let mut chat = Page::start(&mac, &["chat"], mac.ask(&runtime, json!({ "session": null })));
    let kept = json!({ "id": "t1/c1", "kind": "tool", "text": "Run pwd", "at": 4 });
    let turn = json!({ "id": "t1/turn", "kind": "turn", "state": "done", "at": 5, "took": 134 });
    let end = usize::MAX;
    let kept = format!(
        "{{\"turn\":\"t1\",\"before\":1,\"item\":{kept}}}\n{{\"turn\":\"t1\",\"before\":{end},\"item\":{turn}}}\n"
    );
    fs::write(conversation(&mac.0, OLD).with_extension("tools"), kept).unwrap();
    // It waits until the terminal's link has opened the conversation.
    fs::create_dir_all(&runtime).unwrap();
    fs::write(runtime.join("events"), format!("{}\n", json!({ "type": "session", "id": OLD }))).unwrap();
    // It only joins: no settings of its own, and only a conversation that the terminal has open.
    assert_eq!(server.until("thread/resume")["params"], json!({ "threadId": OLD, "excludeTurns": true }));
    assert_eq!(chat.next(), json!({ "type": "session", "id": OLD }));
    let settings = chat.next();
    assert_eq!(
        (&settings["model"], &settings["effort"], &settings["permission"]),
        (&json!("m1"), &json!("low"), &json!("approve-for-me"))
    );
    assert_eq!(
        settings["efforts"],
        json!([{ "id": "low", "name": "Low" }, { "id": "persistent", "name": "Persistent" }])
    );
    let permissions: Vec<&str> =
        settings["permissions"].as_array().unwrap().iter().map(|p| p["id"].as_str().unwrap()).collect();
    assert_eq!(permissions, ["read-only", "ask", "approve-for-me", "full-access"]);
    assert_eq!(settings["unasked"], json!(["full-access"]));
    assert_eq!(chat.next()["state"], "idle");
    server.until("thread/turns/list");

    // A message goes with turn/start, which also steers a running turn, once for each id.
    chat.send(json!({ "type": "send", "id": "c-1", "text": "Again" }));
    let (picture, heic, folder) = (mac.0.join("a.png"), mac.0.join("b.jpg"), mac.0.join("project"));
    fs::write(&picture, b"\x89PNG\r\n\x1a\n....").unwrap();
    fs::write(&heic, b"\0\0\0\x24ftypheic").unwrap();
    chat.send(json!({ "type": "send", "id": "c-2", "text": "Look", "paths": [picture, heic, folder] }));
    chat.send(json!({ "type": "send", "id": "c-2", "text": "Look" }));
    let start = server.until("turn/start")["params"].clone();
    assert_eq!(start["clientUserMessageId"], "c-2");
    // Codex drops a picture that it cannot read without a word, whatever its name says.
    let input = &start["input"];
    assert_eq!(input[0]["text"], format!("Look\n{}\n{}", heic.display(), folder.display()));
    assert_eq!(input[1], json!({ "type": "localImage", "path": picture }));
    // It waits until the model reads it.
    let queued = chat.next();
    assert_eq!((&queued["id"], &queued["state"]), (&json!("c-2"), &json!("queued")));
    chat.send(json!({ "type": "set", "model": "m2", "effort": "low" }));
    let refused = chat.next();
    assert_eq!(
        (&refused["type"], &refused["problem"]),
        (&json!("set"), &json!("this model has no effort \"low\""))
    );
    chat.send(json!({ "type": "set", "model": "m2", "effort": "xhigh", "permission": "read-only" }));
    let set = server.until("thread/settings/update")["params"].clone();
    assert_eq!(
        set,
        json!({ "threadId": OLD, "model": "m2", "effort": "xhigh", "approvalPolicy": ask_on_denial(),
            "approvalsReviewer": "user", "sandboxPolicy": { "type": "readOnly" } })
    );
    assert_eq!(chat.next(), json!({ "type": "set", "later": false }));
    // Codex cannot clear a value, so its defaults go in as values.
    chat.send(json!({ "type": "set", "model": "", "effort": "" }));
    let set = server.until("thread/settings/update")["params"].clone();
    assert_eq!(set, json!({ "threadId": OLD, "model": "m1", "effort": "low" }));
    assert_eq!(chat.next(), json!({ "type": "set", "later": false }));

    // Codex's events of this conversation, and of no other.
    let event = |method: &str, params: Value| {
        let mut params = params;
        params["threadId"] = OLD.into();
        server.tell(json!({ "method": method, "params": params }));
    };
    server.tell(json!({ "method": "turn/started", "params": { "threadId": NEW, "turn": { "id": "t9" } } }));
    event("turn/started", json!({ "turn": { "id": "t2" } }));
    event(
        "item/started",
        json!({ "turnId": "t2", "item": { "type": "userMessage", "id": "u2", "clientId": "c-2",
        "content": input } }),
    );
    let user = chat.next();
    assert_eq!(
        (&user["id"], &user["state"], &user["text"], &user["paths"]),
        (&json!("c-2"), &json!("sent"), &json!("Look"), &json!([heic, folder, picture]))
    );
    // Codex ends the user's message unchanged: it does not come again.
    event(
        "item/completed",
        json!({ "turnId": "t2", "item": { "type": "userMessage", "id": "u2", "clientId": "c-2",
        "content": input } }),
    );
    event("item/started", json!({ "turnId": "t2", "item": { "type": "reasoning", "id": "r2" } }));
    let status = chat.next();
    assert!(status["state"] == "thinking" && status["turn"].is_u64(), "{status}");
    event(
        "item/started",
        json!({ "turnId": "t2", "item": { "type": "agentMessage", "id": "a2", "text": "" } }),
    );
    assert_eq!(chat.next()["state"], "working");
    assert_eq!(chat.next()["id"], "t2/a2");
    event("item/agentMessage/delta", json!({ "turnId": "t2", "itemId": "a2", "delta": "Hel" }));
    assert_eq!(chat.next(), json!({ "type": "append", "id": "t2/a2", "text": "Hel" }));
    event(
        "turn/plan/updated",
        json!({ "turnId": "t2", "explanation": null,
        "plan": [{ "step": "Read", "status": "completed" }, { "step": "Write", "status": "inProgress" }] }),
    );
    let plan = chat.next();
    assert_eq!((&plan["id"], &plan["kind"]), (&json!("t2/plan"), &json!("plan")));
    assert_eq!(
        plan["steps"],
        json!([{ "text": "Read", "state": "done" }, { "text": "Write", "state": "running" }])
    );
    event(
        "thread/settings/updated",
        json!({ "threadSettings": { "model": "m2", "effort": "xhigh",
        "approvalPolicy": "never", "approvalsReviewer": "user", "sandboxPolicy": { "type": "dangerFullAccess" } } }),
    );
    let settings = chat.next();
    assert_eq!((&settings["model"], &settings["permission"]), (&json!("m2"), &json!("full-access")));
    // A stop drops what the model has not read yet, and the chat says which.
    chat.send(json!({ "type": "send", "id": "c-3", "text": "Wait" }));
    assert_eq!(chat.next()["state"], "queued");
    chat.send(json!({ "type": "interrupt" }));
    assert_eq!(server.until("turn/interrupt")["params"], json!({ "threadId": OLD, "turnId": "t2" }));
    event("turn/completed", json!({ "turn": { "id": "t2", "status": "interrupted" } }));
    let dropped = chat.next();
    assert_eq!((&dropped["id"], &dropped["kind"]), (&json!("c-3"), &json!("notice")));
    let turn = chat.next();
    assert_eq!(
        (&turn["id"], &turn["kind"], &turn["state"]),
        (&json!("t2/turn"), &json!("turn"), &json!("stopped"))
    );
    assert!(turn["took"].is_u64() && turn["thought"].is_u64(), "{turn}");
    assert_eq!(chat.next(), json!({ "type": "interrupted", "withdrawn": [{ "text": "Wait" }] }));

    // The history comes from Codex, oldest first, without its reasoning, and pages back from an item.
    chat.send(json!({ "type": "history", "before": null, "count": 4 }));
    let page = chat.next();
    let ids: Vec<&str> =
        page["items"].as_array().unwrap().iter().map(|i| i["id"].as_str().unwrap()).collect();
    assert_eq!((ids, &page["more"]), (vec!["c-1", "t1/c1", "t1/a1", "t1/turn"], &json!(true)));
    assert_eq!((&page["items"][2]["at"], &page["items"][3]["took"]), (&json!(5), &json!(134)));
    chat.send(json!({ "type": "history", "before": "c-1", "count": 10 }));
    let page = chat.next();
    let tool = &page["items"][0];
    assert_eq!(
        (&tool["id"], &tool["kind"], &tool["text"]),
        (&json!("t0/x1"), &json!("tool"), &json!("Run ls"))
    );
    assert_eq!(
        (&tool["state"], &tool["detail"], &page["more"]),
        (&json!("done"), &json!("notes\n"), &json!(false))
    );
    drop(chat.child.stdin.take());
    assert!(chat.child.wait().unwrap().success());
}

/// Each way a call ends leaves none at Codex, and nothing of an old call reaches a newer one.
#[test]
fn the_newest_call_wins_and_every_end_reaches_codex() {
    let mac = Computer::new();
    let server = Server::start(&mac);
    let runtime = mac.0.join(short());
    fs::create_dir_all(&runtime).unwrap();
    fs::write(runtime.join("events"), format!("{}\n", json!({ "type": "session", "id": OLD }))).unwrap();
    let open = || {
        let chat = Page::start(&mac, &["chat"], mac.ask(&runtime, json!({ "session": null })));
        while chat.next()["type"] != "status" {}
        chat
    };
    let event = |method: &str, params: Value| {
        let mut params = params;
        params["threadId"] = OLD.into();
        server.tell(json!({ "method": format!("thread/realtime/{method}"), "params": params }));
    };
    let started = |offer: &str, answer: &str| {
        let start = server.until("thread/realtime/start")["params"].clone();
        assert_eq!(start["transport"], json!({ "type": "webrtc", "sdp": offer }));
        // The voice is the agent from the first word: its name, and its chat so far.
        assert!(start["prompt"].as_str().unwrap().starts_with("You are "));
        let chat = json!([{ "role": "user", "text": "Hi" }, { "role": "assistant", "text": "Hello" }]);
        let (identity, before) = start["initialItems"].as_array().unwrap().split_last().unwrap();
        assert_eq!((json!(before), &identity["role"]), (chat, &json!("developer")));
        event("sdp", json!({ "sdp": answer }));
    };
    let stopped = || {
        server.until("thread/realtime/stop");
        event("closed", json!({ "reason": "requested" }));
    };
    // The next line about calls: its type, the id and what it says.
    let said = |chat: &mut Page| {
        loop {
            let line = chat.next();
            let what = match line["type"].as_str() {
                Some("call_answer") if line["answer"].is_null() => line["problem"].clone(),
                Some("call_answer") => line["answer"].clone(),
                Some("call") if line["replaced"] == true => json!("replaced"),
                Some("call") if line["reason"].is_null() => line["state"].clone(),
                Some("call") => line["reason"].clone(),
                _ => continue,
            };
            return (line["id"].as_str().unwrap().to_string(), what.as_str().unwrap().to_string());
        }
    };
    let ids: Vec<String> = (0..6).map(|_| Uuid::new_v4().to_string()).collect();
    let is = |n: usize, what: &str| (ids[n].clone(), what.to_string());
    let start = |chat: &mut Page, n: usize, offer: &str| {
        chat.send(json!({ "type": "call_start", "id": ids[n], "offer": offer }));
    };
    let end = |chat: &mut Page, n: usize| chat.send(json!({ "type": "call_end", "id": ids[n] }));

    let mut chat = open();
    start(&mut chat, 0, "o0");
    started("o0", "a0");
    assert_eq!([said(&mut chat), said(&mut chat)], [is(0, "a0"), is(0, "on")]);
    // One question gets one answer: nothing that the agent says on its way, and not what a question asks.
    let turn = |method: &str, params: Value| {
        let mut params = params;
        params["threadId"] = OLD.into();
        server.tell(json!({ "method": method, "params": params }));
    };
    let message = |phase: &str, text: &str| json!({ "turnId": "t3", "item": { "type": "agentMessage", "id": "a3", "phase": phase, "text": text } });
    turn("item/completed", message("commentary", "I look"));
    turn(
        "thread/status/changed",
        json!({ "status": { "type": "active", "activeFlags": ["waitingOnApproval"] } }),
    );
    let speech =
        || server.until("thread/realtime/appendSpeech")["params"]["text"].as_str().unwrap().to_string();
    assert!(speech().ends_with("waits in sw8shop."));
    turn("thread/status/changed", json!({ "status": { "type": "idle" } }));
    turn("error", json!({ "error": { "message": "It failed" } }));
    assert_eq!(speech(), "It failed");
    // The sound was lost: the same call goes on.
    start(&mut chat, 0, "o0b");
    stopped();
    started("o0b", "a0b");
    assert_eq!([said(&mut chat), said(&mut chat)], [is(0, "a0b"), is(0, "on")]);
    // OpenAI gave up the silent connection: the call stays on until the client is back.
    event("closed", json!({ "reason": "transport_closed" }));
    start(&mut chat, 0, "o0c");
    server.until("thread/realtime/start");
    // Codex's answer to a stop that found nothing open. It does not end the new voice.
    event("closed", json!({ "reason": "requested" }));
    event("sdp", json!({ "sdp": "a0c" }));
    assert_eq!([said(&mut chat), said(&mut chat)], [is(0, "a0c"), is(0, "on")]);
    // Another call takes its place, and the late end of the old one changes nothing.
    start(&mut chat, 1, "o1");
    assert_eq!(said(&mut chat), is(0, "replaced"));
    stopped();
    started("o1", "a1");
    assert_eq!([said(&mut chat), said(&mut chat)], [is(1, "a1"), is(1, "on")]);
    end(&mut chat, 0);
    // Pressed twice before Codex answers: only the newer one gets a voice, and not the answer of the older.
    start(&mut chat, 2, "o2");
    assert_eq!(said(&mut chat), is(1, "replaced"));
    stopped();
    server.until("thread/realtime/start");
    start(&mut chat, 3, "o3");
    server.until("thread/realtime/stop");
    event("sdp", json!({ "sdp": "a2" }));
    event("closed", json!({ "reason": "requested" }));
    started("o3", "a3");
    let two = [said(&mut chat), said(&mut chat), said(&mut chat)];
    assert_eq!(two, [is(2, "The call ended before it began."), is(3, "a3"), is(3, "on")]);
    // OpenAI ends it, such as at the end of the plan.
    event("error", json!({ "message": "usage limit reached" }));
    event("closed", json!({ "reason": "error" }));
    assert_eq!(said(&mut chat), is(3, "usage limit reached"));
    // Hung up before it stands.
    start(&mut chat, 4, "o4");
    server.until("thread/realtime/start");
    end(&mut chat, 4);
    stopped();
    assert_eq!(said(&mut chat), is(4, "The call ended before it began."));
    // This program is killed in a call, and the next one ends it.
    start(&mut chat, 5, "o5");
    started("o5", "a5");
    assert_eq!([said(&mut chat), said(&mut chat)], [is(5, "a5"), is(5, "on")]);
    chat.child.kill().unwrap();
    chat.child.wait().unwrap();
    let mut chat = open();
    stopped();
    // sw8shop closes the chat in a call.
    start(&mut chat, 0, "o6");
    started("o6", "a6");
    assert_eq!([said(&mut chat), said(&mut chat)], [is(0, "a6"), is(0, "on")]);
    drop(chat.child.stdin.take());
    stopped();
    assert!(chat.child.wait().unwrap().success());

    // Codex's server goes away in a call: the chat says so and ends.
    let mut chat = open();
    start(&mut chat, 1, "o7");
    started("o7", "a7");
    assert_eq!([said(&mut chat), said(&mut chat)], [is(1, "a7"), is(1, "on")]);
    let socket = server.clients.lock().unwrap().last().unwrap().try_clone().unwrap();
    socket.shutdown(std::net::Shutdown::Both).unwrap();
    assert_eq!(said(&mut chat), is(1, "Codex's shared server closed the connection."));
}
