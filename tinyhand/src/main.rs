//! tinyhand — minimalist headless coding agent harness.
//!
//! `USAGE` below is the text `--help` prints. This comment summarises the
//! same interface for `cargo doc`; they live together so they do not drift.
//!
//! ```text
//! tinyhand "<prompt>"                     Single-shot CLI mode
//! tinyhand                                Interactive CLI mode (stdin loop)
//! tinyhand --acp                          ACP v1 agent over stdin/stdout
//! tinyhand -m <alias> "<prompt>"          Pick a configured model alias
//! tinyhand --session <path> "<prompt>"    Resume or target a context.jsonl
//! tinyhand --config <path> "<prompt>"     Use this config file for the run
//! tinyhand --trust [path]                 Trust a folder's project session script
//! tinyhand -h, --help                     Print USAGE and exit
//! tinyhand -V, --version                  Print the version and exit
//! tinyhand __exec --cwd <dir> -- <cmd>    Internal self-re-exec
//! ```

const USAGE: &str = r#"tinyhand — minimalist headless coding agent

Usage:
  tinyhand "<prompt>"       Run one prompt and exit
  tinyhand                  Interactive mode: one turn per stdin line
  tinyhand --acp            ACP v1 agent over stdin/stdout

Options:
  -m, --model <alias>       Use a configured model alias
  --session <path>          Resume or target a session context.jsonl
  --config <path>           Use this config file for the run
  --trust [path]            Trust a folder's project session script
  --untrust [path]          Remove a folder's trust
  -h, --help                Print this help and exit
  -V, --version             Print the version and exit

Environment:
  TINYHAND_CONFIG           Config file to use, like --config
  TINYHAND_SANDBOX=1        Run the bash tool in the sandbox
  TINYHAND_NET=0            Block network for sandboxed commands
"#;

mod acp;
mod agent;
mod config;
mod sandbox;

use std::io::{self, BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use agent::{Agent, Frontend};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();

    // Internal self-re-exec target for sandboxed bash (M3).
    if args.first().map(String::as_str) == Some("__exec") {
        let mut cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let mut session_dir: Option<PathBuf> = None;
        let mut command: Option<String> = None;
        let mut it = args.into_iter().skip(1);
        while let Some(a) = it.next() {
            match a.as_str() {
                "--cwd" => {
                    if let Some(d) = it.next() {
                        cwd = PathBuf::from(d);
                    }
                }
                "--session-dir" => {
                    if let Some(d) = it.next() {
                        session_dir = Some(PathBuf::from(d));
                    }
                }
                "--" => {
                    let mut cmd_parts = Vec::new();
                    for p in it {
                        cmd_parts.push(p);
                    }
                    command = Some(cmd_parts.join(" "));
                    break;
                }
                _ => {}
            }
        }
        let command = command.unwrap_or_default();
        sandbox::run_exec(&cwd, session_dir.as_deref(), &command);
    }

    // -h/--help and -V/--version print and exit before any config, session
    // or request. __exec is matched above, so a -h after its -- stays a word.
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{USAGE}");
        return;
    }
    if args.iter().any(|a| a == "-V" || a == "--version") {
        println!("tinyhand {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    if args.iter().any(|a| a == "--acp") {
        acp::run(config_arg(&args));
        return;
    }

    // Folder trust management: `tinyhand --trust [path]` / `--untrust [path]`.
    if let Some(pos) = args.iter().position(|a| a == "--trust" || a == "--untrust") {
        let trust = args[pos] == "--trust";
        let path = args
            .get(pos + 1)
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        if trust {
            match agent::trust_add(&path) {
                Ok((folder, script, hash)) => {
                    println!("tinyhand: trusted folder {}", folder.display());
                    println!("tinyhand: project script {}", script.display());
                    println!("tinyhand: sha256 {hash}");
                }
                Err(e) => {
                    eprintln!("tinyhand: {e}");
                    std::process::exit(1);
                }
            }
        } else {
            let folder = agent::project_folder(&path);
            match agent::trust_remove(&path) {
                Ok(true) => println!("tinyhand: removed the trust for {}", folder.display()),
                Ok(false) => println!("tinyhand: {} was not trusted", folder.display()),
                Err(e) => {
                    eprintln!("tinyhand: {e}");
                    std::process::exit(1);
                }
            }
        }
        return;
    }

    // CLI mode.
    let config_path = config_arg(&args);
    let mut model_alias: Option<String> = None;
    let mut session: Option<PathBuf> = None;
    let mut prompt_parts: Vec<String> = Vec::new();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-m" | "--model" => model_alias = it.next(),
            "--session" => session = it.next().map(PathBuf::from),
            // Already read by config_arg; skip it so it is not a prompt word.
            "--config" => {
                it.next();
            }
            other => prompt_parts.push(other.to_string()),
        }
    }
    let prompt = if prompt_parts.is_empty() { None } else { Some(prompt_parts.join(" ")) };

    let cfg = match match config_path {
        Some(p) => config::Config::load_explicit(&p),
        None => config::Config::load(),
    } {
        Ok(c) => c,
        Err(e) => {
            eprintln!("tinyhand: {e}");
            std::process::exit(1);
        }
    };
    let model = match cfg.resolve(model_alias.as_deref()) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("tinyhand: {e}");
            std::process::exit(1);
        }
    };

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let session_path = session.unwrap_or_else(|| agent::new_session_path(&cwd));
    // Tell the user where the transcript lives so they can resume with --session.
    eprintln!("tinyhand: session: {}", session_path.display());

    // The project session script trust prompt: when stdin is a terminal and
    // an untrusted or changed project script is found, ask once before the
    // session starts. ACP never reaches here, and a non-terminal never asks.
    if io::stdin().is_terminal() {
        agent::prompt_project_script_trust(&cwd, &mut |script, hash| {
            eprintln!("tinyhand: project session script {} (sha256 {hash})", script.display());
            eprint!("Run this folder's session script? [y/N] ");
            let _ = io::stderr().flush();
            let mut answer = String::new();
            match io::stdin().lock().read_line(&mut answer) {
                Ok(0) => false,
                Ok(_) => {
                    let a = answer.trim().to_ascii_lowercase();
                    a == "y" || a == "yes"
                }
                Err(_) => false,
            }
        });
    }

    let mut agent = Agent::new(cfg, model, session_path.clone(), cwd.clone());
    let cancel = AtomicBool::new(false);
    let mut fe = CliFrontend { cancel: &cancel };

    match prompt {
        Some(p) => {
            if let Err(e) = agent.run(Some(&p), &mut fe) {
                eprintln!("tinyhand: {e}");
                std::process::exit(1);
            }
        }
        None => {
            // Interactive mode: one turn per stdin line.
            eprintln!("tinyhand interactive (model: {}, session: {})", model_alias_or_default(&agent), session_path.display());
            // Session commands (/model …) are handled here; every other
            // line goes to the model. Single-shot mode takes no commands.
            let mut settings = agent::SessionSettings::new(&agent.config, &agent.model.alias);
            let stdin = io::stdin();
            for line in stdin.lock().lines() {
                let Ok(line) = line else { break };
                let line = line.trim().to_string();
                if line.is_empty() {
                    continue;
                }
                if line == "exit" || line == "quit" {
                    break;
                }
                // A command's line and reply never reach the transcript or
                // the model: print the reply and apply its changes.
                if let Some(reply) = agent::run_command(&mut agent, &mut settings, &line, Some(&mut fe)) {
                    println!("{reply}");
                    let _ = io::stdout().flush();
                    match agent.config.resolve(Some(settings.alias())) {
                        Ok(mut model) => {
                            // The session's effort, when it has one, goes
                            // out as reasoning_effort.
                            model.reasoning_effort = settings.effort().map(String::from);
                            agent.model = model;
                        }
                        Err(e) => eprintln!("tinyhand: {e}"),
                    }
                    // The /autocompact override applies to the session's
                    // next turn; it stays in memory only.
                    agent.auto_compact = settings.auto_compact();
                    continue;
                }
                cancel.store(false, Ordering::Relaxed);
                if let Err(e) = agent.run(Some(&line), &mut fe) {
                    eprintln!("tinyhand: {e}");
                }
            }
        }
    }
}

/// The `--config <path>` option, shared by every mode that loads a config.
/// `None` when the option is absent; exits 1 when it is given without a
/// path. A relative path is used as given, so it resolves against the
/// directory tinyhand was started in.
fn config_arg(args: &[String]) -> Option<PathBuf> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a != "--config" {
            continue;
        }
        match it.next() {
            Some(p) => return Some(PathBuf::from(p)),
            None => {
                eprintln!("tinyhand: --config needs a path");
                std::process::exit(1);
            }
        }
    }
    None
}

fn model_alias_or_default(agent: &Agent) -> &str {
    &agent.model.alias
}

struct CliFrontend<'a> {
    cancel: &'a AtomicBool,
}

impl Frontend for CliFrontend<'_> {
    fn on_text(&mut self, text: &str) {
        println!("{text}");
        let _ = io::stdout().flush();
    }
    fn on_tool_call(&mut self, call: &agent::ToolCall) {
        eprintln!("[tool] {} {}", call.function.name, call.function.arguments);
    }
    fn on_tool_result(&mut self, _call: &agent::ToolCall, output: &str) {
        let mut preview = output.replace('\n', " ");
        if preview.len() > 200 {
            preview.push_str(" ...");
        }
        eprintln!("[result] {preview}");
    }
    fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}
