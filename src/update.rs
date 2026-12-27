//! The version of the user's Codex and its update. Only the CLI changes: the shared server updates itself,
//! and `codex update` would restart it under the user's other sessions.

use crate::{link, server::Server};
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};
use sw8_contract::agent::{CliVersion, InstallLine, Update};

const NPM: &str = "https://registry.npmjs.org/@openai%2fcodex/latest";
const BREW: &str = "https://formulae.brew.sh/api/cask/codex.json";
const GITHUB: &str = "https://api.github.com/repos/openai/codex/releases/latest";

/// How this Codex came to the computer, as Codex itself tells it from its path.
enum Install {
    /// `scope` is npm's folder `@openai`, `entry` the program below `scope/codex`.
    Npm {
        scope: PathBuf,
        entry: PathBuf,
    },
    /// Codex's own installer. It puts each version into its own folder and then moves a link.
    Standalone,
    /// These replace the old version in place, so one that is stopped halfway could leave no Codex.
    ByHand {
        command: &'static str,
        newest: &'static str,
    },
    Unknown,
}

pub fn run(ask: Update) -> Result<()> {
    match ask {
        Update::Check => crate::print(check()),
        Update::Install => {
            let problem = install().err().map(|e| format!("{e:#}"));
            crate::print(InstallLine::Installed { installed: installed(), problem })
        }
    }
}

fn installed() -> Option<String> {
    Some(Server::start().ok()?.version.clone())
}

fn check() -> CliVersion {
    let mut answer = CliVersion {
        title: "Codex".into(),
        installed: None,
        newest: None,
        command: None,
        stops: false,
        outside: None,
    };
    let Ok(mut server) = Server::start() else { return answer };
    answer.installed = Some(server.version.clone());
    let config = server.call("config/read", json!({}));
    let install = find();
    // The user's own switch for this question. Without the user's settings, nobody is asked either.
    if let Ok(Ok(config)) = config
        && config["config"]["check_for_update_on_startup"] != false
    {
        answer.newest = newest(&install);
    }
    if answer.newest.is_some() && answer.newest != answer.installed {
        answer.command = match &install {
            Install::ByHand { command, .. } => Some(command.to_string()),
            Install::Npm { scope, .. } if !writable(scope) => {
                Some("sudo npm install -g @openai/codex".into())
            }
            _ => None,
        };
    }
    // A server from before Codex gave it a folder of its own runs from the CLI's and restarts with it.
    if matches!(install, Install::Standalone) && server_shares_the_cli() {
        answer.outside =
            Some("Codex's shared server restarts too, also for your Codex sessions outside sw8shop.".into());
    }
    answer
}

fn find() -> Install {
    let name = format!("codex{}", env::consts::EXE_SUFFIX);
    let path = env::var_os("PATH").unwrap_or_default();
    match env::split_paths(&path).find_map(|folder| fs::canonicalize(folder.join(&name)).ok()) {
        Some(program) => kind(&program),
        None => Install::Unknown,
    }
}

fn kind(program: &Path) -> Install {
    let by_hand = |command, newest| Install::ByHand { command, newest };
    let text = program.to_string_lossy().replace('\\', "/");
    if text.contains("/packages/standalone/releases/") {
        return Install::Standalone;
    }
    if let Some(root) = program.ancestors().find(|folder| folder.ends_with("node_modules/@openai/codex")) {
        let (Some(scope), Ok(entry)) = (root.parent(), program.strip_prefix(root)) else {
            return Install::Unknown;
        };
        return if text.contains("/.bun/") {
            by_hand("bun install -g @openai/codex", NPM)
        } else if text.contains("/.pnpm/") || text.contains("/pnpm/") {
            by_hand("pnpm add -g @openai/codex", NPM)
        } else if text.contains("/packages/@openai/") {
            by_hand("vp install -g @openai/codex", NPM)
        } else if scope.ends_with("lib/node_modules/@openai") {
            Install::Npm { scope: scope.into(), entry: entry.into() }
        } else {
            // A project's own copy, which its package.json rules.
            Install::Unknown
        };
    }
    if text.contains("/Caskroom/") { by_hand("brew upgrade --cask codex", BREW) } else { Install::Unknown }
}

fn newest(install: &Install) -> Option<String> {
    let url = match install {
        Install::Npm { .. } => NPM,
        Install::Standalone => GITHUB,
        Install::ByHand { newest, .. } => newest,
        Install::Unknown => return None,
    };
    // Without the user's curl settings, which could add a name or a login. The check has 10 s in all.
    let output =
        Command::new("curl").args(["-q", "-fsSL", "-m", "5", url]).stdin(Stdio::null()).output().ok()?;
    let answer: Value = serde_json::from_slice(&output.stdout).ok()?;
    let version =
        answer["version"].as_str().or_else(|| answer["tag_name"].as_str()?.strip_prefix("rust-v"))?;
    Some(version.into())
}

fn writable(folder: &Path) -> bool {
    Command::new("test").arg("-w").arg(folder).status().is_ok_and(|status| status.success())
}

fn server_shares_the_cli() -> bool {
    link::running().is_some_and(|server| {
        server["managedCodexPath"].as_str().is_some_and(|path| path.contains("standalone"))
    })
}

fn install() -> Result<()> {
    let step = |step: &str| crate::print(InstallLine::Step { step: step.into() });
    match find() {
        Install::Npm { scope, entry } => {
            step("Downloading")?;
            // npm removes the old version before the new one is complete. So the new one goes beside it, on
            // the same disk, and takes its place when it runs.
            let beside = scope.join(".sw8shop-update");
            let _ = fs::remove_dir_all(&beside);
            let done = replace(&scope, &entry, &beside, || step("Installing"));
            let _ = fs::remove_dir_all(&beside);
            done
        }
        Install::Standalone => {
            step("Downloading")?;
            let mut installer = if cfg!(windows) {
                let mut powershell = Command::new("powershell");
                powershell.args([
                    "-ExecutionPolicy",
                    "Bypass",
                    "-c",
                    "irm https://chatgpt.com/codex/install.ps1 | iex",
                ]);
                powershell
            } else {
                let mut sh = Command::new("sh");
                sh.args(["-c", r#"s=$(curl -fsSL https://chatgpt.com/codex/install.sh) && eval "$s""#]);
                sh
            };
            finish(installer.env("CODEX_NON_INTERACTIVE", "1")).map(drop)
        }
        Install::ByHand { command, .. } => bail!("sw8shop cannot update this Codex. Run: {command}"),
        Install::Unknown => bail!("sw8shop does not know how this Codex was installed"),
    }
}

fn replace(scope: &Path, entry: &Path, beside: &Path, ready: impl Fn() -> Result<()>) -> Result<()> {
    let npm = ["install", "-g", "--no-audit", "--no-fund", "--prefix"];
    finish(Command::new("npm").args(npm).arg(beside).arg("@openai/codex@latest"))?;
    let new = beside.join("lib/node_modules/@openai/codex");
    finish(Command::new(new.join(entry)).arg("--version")).context("the new Codex does not start")?;
    ready()?;
    let (current, old) = (scope.join("codex"), beside.join("old"));
    fs::rename(&current, &old)?;
    fs::rename(&new, &current).inspect_err(|_| drop(fs::rename(&old, &current)))?;
    Ok(())
}

fn finish(command: &mut Command) -> Result<Output> {
    let name = command.get_program().to_string_lossy().into_owned();
    let output = command.stdin(Stdio::null()).output().with_context(|| name.clone())?;
    if output.status.success() {
        return Ok(output);
    }
    let said = String::from_utf8_lossy(&output.stderr);
    let mut last: Vec<&str> = said.lines().filter(|line| !line.trim().is_empty()).rev().take(4).collect();
    last.reverse();
    Err(anyhow!("{name} failed: {}", last.join(" ")))
}
