//! ACP v1 frontend: line-delimited JSON-RPC 2.0 over stdin/stdout.
//!
//! Threading model (per spec):
//! * Thread 1 (reader): reads JSON-RPC messages from stdin, dispatches
//!   client requests, and routes agent-initiated responses (e.g.
//!   `elicitation/create`) back to the blocked agent thread.
//! * Thread 2 (agent loop): runs `agent.rs` synchronously and emits
//!   `session/update` notifications to stdout (Mutex-guarded).

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::agent::{self, Agent, ChildPid, Frontend, ToolCall};
use crate::config::{Config, ResolvedModel, Wire};

const PROTOCOL_VERSION: i64 = 1;
const JSONRPC: &str = "2.0";

// ---------------------------------------------------------------------------
// Shared state
// ---------------------------------------------------------------------------

struct SessionHandle {
    cwd: PathBuf,
    session_path: PathBuf,
    /// The session's model, effort and `/autocompact` settings, which the
    /// session commands and the config options change.
    settings: agent::SessionSettings,
    cancel: Arc<AtomicBool>,
    child: Arc<Mutex<Option<ChildPid>>>,
    /// True while a session/prompt is running, so a second prompt is rejected.
    busy: Arc<AtomicBool>,
    /// The session-start script's stdout, run once at session/new.
    session_start_text: String,
    /// session/new's mcpServers, as compact JSON exactly as received.
    mcp_servers_json: String,
    /// The session's token and request counts, in memory only: a loaded
    /// session starts again from zero. The prompts and the commands run
    /// against them and write them back.
    usage: agent::UsageTotals,
}

/// The session's config options as ACP v1 `SessionConfigOption`s, as
/// returned by `session/new`, `session/load` and
/// `session/set_config_option`: the model selector, and — only while the
/// current model's config sets `reasoning_effort` — the effort selector
/// after it.
fn config_options(shared: &Shared, settings: Option<&agent::SessionSettings>) -> Value {
    let alias = settings
        .map(|s| s.alias().to_string())
        .or_else(|| shared.config.default_model.clone())
        .unwrap_or_default();
    let options: Vec<Value> = shared
        .config
        .models
        .iter()
        .map(|(k, def)| {
            json!({
                "value": k,
                "name": format!("{k} ({})", def.id),
                "description": format!("alias {k}"),
            })
        })
        .collect();
    let mut opts = vec![json!({
        "id": "model",
        "name": "Model",
        "category": "model",
        "type": "select",
        "currentValue": alias,
        "options": options,
    })];
    // The effort option exists only while the current model has an effort
    // setting; its current value is the effort in effect.
    if let Some(configured) = shared
        .config
        .models
        .get(&alias)
        .and_then(|m| m.reasoning_effort.clone())
    {
        let current = settings.and_then(|s| s.effort()).unwrap_or(configured.as_str());
        opts.push(json!({
            "id": "effort",
            "name": "Effort",
            "category": "thought_level",
            "type": "select",
            "currentValue": current,
            "options": agent::effort_values(Some(&configured))
                .iter()
                .map(|v| json!({ "value": v, "name": v }))
                .collect::<Vec<_>>(),
        }));
    }
    json!(opts)
}

/// The ACP tool-call title: the bash `description` argument when present.
fn tool_title(call: &ToolCall, input: &Value) -> String {
    input
        .get("description")
        .and_then(|d| d.as_str())
        .filter(|d| !d.is_empty())
        .unwrap_or(call.function.name.as_str())
        .to_string()
}

/// The model a session's commands run against: the session's alias and
/// effort, resolved like a prompt's. A session whose alias does not resolve
/// yet (no `default_model` configured) still gets the commands that only
/// read the config — `/model` and `/autocompact` — against a placeholder
/// model with no window; `/compact` fails like a prompt would.
fn command_model(config: &Config, alias: &str, effort: Option<String>) -> ResolvedModel {
    config.resolve(Some(alias)).unwrap_or_else(|_| ResolvedModel {
        alias: alias.to_string(),
        model_id: alias.to_string(),
        wire: Wire::Openai,
        url: String::new(),
        api_key: None,
        reasoning_effort: effort,
        max_output_tokens: None,
        context_window: None,
        send_reasoning: None,
    })
}

/// Switch a session's model alias; errors on unknown session/model. The
/// session's effort resets to the new model's configured value.
fn switch_model(shared: &mut Shared, session_id: &str, alias: &str) -> Result<(), String> {
    if !shared.config.models.contains_key(alias) {
        return Err(format!("unknown model '{alias}'"));
    }
    let configured = shared
        .config
        .models
        .get(alias)
        .and_then(|m| m.reasoning_effort.clone());
    match shared.sessions.get_mut(session_id) {
        Some(s) => {
            s.settings.apply_switch(alias, configured);
            Ok(())
        }
        None => Err("unknown session".into()),
    }
}

/// ISO 8601 (UTC) rendering of a `SystemTime`, e.g. for SessionInfo.updatedAt.
fn iso8601(t: std::time::SystemTime) -> String {
    let secs = t
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let (hh, mm, ss) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Howard Hinnant's civil_from_days algorithm.
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y0 = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y0 + 1 } else { y0 };
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

struct Shared {
    config: Config,
    sessions: HashMap<String, SessionHandle>,
    /// Pending agent->client requests (elicitation), keyed by JSON-RPC id.
    pending: HashMap<String, Sender<Value>>,
    next_id: u64,
    form_elicitation: bool,
    /// The client's `clientInfo.name` from initialize, "" when absent.
    client_name: String,
}

pub struct Acp {
    shared: Arc<Mutex<Shared>>,
    out: Arc<Mutex<std::io::Stdout>>,
}

impl Acp {
    fn send(&self, value: Value) {
        let mut o = self.out.lock().unwrap();
        o.write_all(serde_json::to_string(&value).unwrap().as_bytes())
            .unwrap();
        o.write_all(b"\n").unwrap();
        let _ = o.flush();
    }

    fn notify(&self, session_id: &str, update: Value) {
        self.send(json!({
            "jsonrpc": JSONRPC,
            "method": "session/update",
            "params": { "sessionId": session_id, "update": update }
        }));
    }

    fn respond(&self, id: Value, result: Value) {
        self.send(json!({ "jsonrpc": JSONRPC, "id": id, "result": result }));
    }

    fn error(&self, id: Value, code: i64, message: String) {
        self.send(json!({ "jsonrpc": JSONRPC, "id": id, "error": { "code": code, "message": message } }));
    }
}

// ---------------------------------------------------------------------------
// Frontend bridging agent events into session/update notifications
// ---------------------------------------------------------------------------

struct AcpFrontend {
    acp: Arc<Acp>,
    session_id: String,
    cancel: Arc<AtomicBool>,
    shared: Arc<Mutex<Shared>>,
    tool_seq: u64,
}

impl Frontend for AcpFrontend {
    fn on_text(&mut self, text: &str) {
        self.acp.notify(
            &self.session_id,
            json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": text } }),
        );
    }
    fn on_tool_call(&mut self, call: &ToolCall) {
        self.tool_seq += 1;
        let input: Value = serde_json::from_str(&call.function.arguments).unwrap_or(json!({}));
        self.acp.notify(
            &self.session_id,
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": call.id,
                "kind": "execute",
                "title": tool_title(call, &input),
                "status": "in_progress",
                "rawInput": input,
            }),
        );
    }
    fn on_tool_result(&mut self, call: &ToolCall, output: &str) {
        self.acp.notify(
            &self.session_id,
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": call.id,
                "status": "completed",
                "content": [ { "type": "content", "content": { "type": "text", "text": output } } ],
            }),
        );
    }
    fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
    fn on_usage(&mut self, used: u64, size: u64) {
        // ACP v1 "Session usage updates": the measured context size and
        // the model's context window. Never a cost: tinyhand has no
        // prices. The agent reports only when the model has a window.
        self.acp.notify(
            &self.session_id,
            json!({
                "sessionUpdate": "usage_update",
                "used": used,
                "size": size,
            }),
        );
    }
    fn ask_user(&mut self, question: &str) -> Option<String> {
        // Only when the client advertised elicitation.form support.
        let (id, rx) = {
            let mut shared = self.shared.lock().unwrap();
            if !shared.form_elicitation {
                return None;
            }
            shared.next_id += 1;
            let id = format!("elic-{}", shared.next_id);
            let (tx, rx) = mpsc::channel();
            shared.pending.insert(id.clone(), tx);
            (id, rx)
        };
        self.acp.send(json!({
            "jsonrpc": JSONRPC,
            "id": id,
            "method": "elicitation/create",
            "params": {
                "sessionId": self.session_id,
                "mode": "form",
                "message": question,
                "requestedSchema": {
                    "type": "object",
                    "properties": { "answer": { "type": "string", "description": "Your answer" } },
                    "required": ["answer"]
                }
            }
        }));
        match rx.recv() {
            Ok(v) => {
                let action = v.get("action").and_then(|a| a.as_str()).unwrap_or("accept");
                match action {
                    "accept" => {
                        let answer = v
                            .get("content")
                            .and_then(|c| c.get("answer"))
                            .and_then(|a| a.as_str())
                            .map(String::from)
                            .or_else(|| v.get("answer").and_then(|a| a.as_str()).map(String::from));
                        Some(answer.unwrap_or_else(|| "(empty answer)".into()))
                    }
                    "decline" => Some("[user declined to answer]".into()),
                    "cancel" => Some("[elicitation cancelled; no answer provided]".into()),
                    other => Some(format!("[elicitation {other}; no answer provided]")),
                }
            }
            // Sender dropped without a response (e.g. session cancelled).
            Err(_) => Some("[elicitation cancelled; no answer provided]".into()),
        }
    }
}

// ---------------------------------------------------------------------------
// Main loop
// ---------------------------------------------------------------------------

pub fn run(config_path: Option<PathBuf>) {
    // `--config` names this run's config file: it must load, with no fallback
    // to any other config. Without it, the usual precedence applies and an
    // empty config is a valid (if unusable) starting point.
    let config = match config_path {
        Some(p) => match Config::load_explicit(&p) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("tinyhand: {e}");
                std::process::exit(1);
            }
        },
        None => Config::load().unwrap_or_default(),
    };
    let acp = Arc::new(Acp {
        shared: Arc::new(Mutex::new(Shared {
            config,
            sessions: HashMap::new(),
            pending: HashMap::new(),
            next_id: 0,
            form_elicitation: false,
            client_name: String::new(),
        })),
        out: Arc::new(Mutex::new(std::io::stdout())),
    });

    // Thread 1: reader over stdin.
    let stdin = std::io::stdin();
    let mut lines = stdin.lock().lines();
    while let Some(line) = lines.next() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        handle_message(&acp, msg);
    }
}

fn handle_message(acp: &Arc<Acp>, msg: Value) {
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("").to_string();
    let params = msg.get("params").cloned().unwrap_or(json!({}));

    // A response to an agent-initiated request (e.g. elicitation/create).
    if msg.get("method").is_none() {
        if let Some(id) = &id {
            let key = match id {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            let sender = acp.shared.lock().unwrap().pending.remove(&key);
            if let Some(tx) = sender {
                let result = msg.get("result").cloned().unwrap_or(json!({}));
                let _ = tx.send(result);
            }
        }
        return;
    }

    let id = match id {
        Some(i) => i,
        None => return, // notifications we don't act on
    };

    match method.as_str() {
        "initialize" => {
            {
                let mut shared = acp.shared.lock().unwrap();
                shared.form_elicitation = params
                    .get("clientCapabilities")
                    .map(|c| c.get("elicitation").map(|e| e.get("form").is_some()).unwrap_or(false))
                    .unwrap_or(false);
                shared.client_name = params
                    .get("clientInfo")
                    .and_then(|c| c.get("name"))
                    .and_then(|n| n.as_str())
                    .unwrap_or("")
                    .to_string();
            }
            acp.respond(
                id,
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "agentCapabilities": {
                        "loadSession": true,
                        "sessionCapabilities": { "list": {} },
                        "promptCapabilities": { "image": false, "audio": false, "embeddedContext": true }
                    },
                    "agentInfo": { "name": "tinyhand", "title": "tinyhand", "version": env!("CARGO_PKG_VERSION") },
                }),
            );
        }
        "session/new" => {
            let cwd = params.get("cwd").and_then(|c| c.as_str()).unwrap_or(".");
            let cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| PathBuf::from(cwd));
            let session_path = agent::new_session_path(&cwd);
            let session_id = session_path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "session".into());
            // session/new's mcpServers, as compact JSON exactly as received.
            let mcp_servers = params
                .get("mcpServers")
                .map(|v| v.to_string())
                .unwrap_or_else(|| "[]".to_string());
            // The session-start script runs once, here; its failure fails
            // the session start, which is this response.
            let (config, client_name, model_id) = {
                let shared = acp.shared.lock().unwrap();
                let current = shared.config.default_model.clone().unwrap_or_default();
                let model_id = shared
                    .config
                    .models
                    .get(&current)
                    .map(|d| d.id.clone())
                    .unwrap_or_default();
                (shared.config.clone(), shared.client_name.clone(), model_id)
            };
            let session_start_text = match agent::run_session_start(
                &config,
                &cwd,
                &session_path,
                "acp",
                &client_name,
                &mcp_servers,
                &model_id,
            ) {
                Ok(text) => text,
                Err(e) => {
                    acp.error(id, -32603, e);
                    return;
                }
            };
            let handle = SessionHandle {
                cwd: cwd.clone(),
                session_path: session_path.clone(),
                settings: agent::SessionSettings::new(
                    &config,
                    config.default_model.as_deref().unwrap_or(""),
                ),
                cancel: Arc::new(AtomicBool::new(false)),
                child: Arc::new(Mutex::new(None)),
                busy: Arc::new(AtomicBool::new(false)),
                session_start_text,
                mcp_servers_json: mcp_servers,
                usage: agent::UsageTotals::default(),
            };
            let models = {
                let mut shared = acp.shared.lock().unwrap();
                let available: Vec<Value> = shared
                    .config
                    .models
                    .keys()
                    .map(|k| {
                        json!({
                            "modelId": k,
                            "name": format!("{k} ({})", shared.config.models[k].id),
                            "description": format!("alias {k}"),
                        })
                    })
                    .collect();
                let current = shared.config.default_model.clone().unwrap_or_default();
                shared.sessions.insert(session_id.clone(), handle);
                json!({ "availableModels": available, "currentModelId": current })
            };
            let config_options = {
                let shared = acp.shared.lock().unwrap();
                config_options(&shared, shared.sessions.get(&session_id).map(|s| &s.settings))
            };
            acp.respond(id, json!({
                "sessionId": session_id,
                "models": models,
                "configOptions": config_options,
            }));
            // The session commands, so the client can offer them.
            acp.notify(
                &session_id,
                json!({
                    "sessionUpdate": "available_commands_update",
                    "availableCommands": agent::available_commands(),
                }),
            );
        }
        "session/set_model" => {
            let session_id = params.get("sessionId").and_then(|s| s.as_str()).unwrap_or("");
            let model_id = params.get("modelId").and_then(|s| s.as_str()).unwrap_or("");
            let mut shared = acp.shared.lock().unwrap();
            if let Err(e) = switch_model(&mut shared, session_id, model_id) {
                acp.error(id, -32602, e);
                return;
            }
            acp.respond(id, json!({}));
        }
        "session/set_config_option" => {
            // ACP v1 option changes: { sessionId, configId, value } ->
            // { configOptions: [...with the new currentValue] }.
            let session_id = params.get("sessionId").and_then(|s| s.as_str()).unwrap_or("");
            let config_id = params.get("configId").and_then(|s| s.as_str()).unwrap_or("");
            let value = params.get("value").and_then(|s| s.as_str()).unwrap_or("");
            let mut shared = acp.shared.lock().unwrap();
            match config_id {
                "model" => {
                    if let Err(e) = switch_model(&mut shared, session_id, value) {
                        acp.error(id, -32602, e);
                        return;
                    }
                }
                "effort" => {
                    // Only a session whose model has an effort setting has
                    // the option; set_effort refuses the rest.
                    let session = match shared.sessions.get_mut(session_id) {
                        Some(s) => s,
                        None => {
                            acp.error(id, -32602, "unknown session".into());
                            return;
                        }
                    };
                    if let Err(e) = session.settings.set_effort(value) {
                        acp.error(id, -32602, e);
                        return;
                    }
                }
                other => {
                    acp.error(id, -32602, format!("unknown config option '{other}'"));
                    return;
                }
            }
            let opts = config_options(&shared, shared.sessions.get(session_id).map(|s| &s.settings));
            acp.respond(id, json!({ "configOptions": opts }));
        }
        "session/prompt" => {
            let session_id = params.get("sessionId").and_then(|s| s.as_str()).unwrap_or("").to_string();
            let text: String = params
                .get("prompt")
                .and_then(|p| p.as_array())
                .map(|blocks| {
                    blocks
                        .iter()
                        .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("text"))
                        .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();

            // A session command never reaches the model: it runs here, its
            // reply goes out as agent text, and the turn ends. Its line and
            // reply are never added to the transcript. The command runs
            // against the session's settings and a short-lived agent built
            // like the prompt's; the settings are written back after.
            if agent::parse_command(&text).is_some() {
                let (config, cwd, session_path, mut settings, usage, cancel) = {
                    let shared = acp.shared.lock().unwrap();
                    match shared.sessions.get(&session_id) {
                        Some(s) => (
                            shared.config.clone(),
                            s.cwd.clone(),
                            s.session_path.clone(),
                            s.settings.clone(),
                            s.usage,
                            s.cancel.clone(),
                        ),
                        None => {
                            acp.error(id, -32602, "unknown session".into());
                            return;
                        }
                    }
                };
                let mut agent = Agent::new(
                    config.clone(),
                    command_model(&config, settings.alias(), settings.effort().map(String::from)),
                    session_path,
                    cwd,
                );
                agent.auto_compact = settings.auto_compact();
                // The session's counts travel with the session: /usage
                // reports them, and a /compact adds to them.
                agent.usage = usage;
                let mut fe = AcpFrontend {
                    acp: acp.clone(),
                    session_id: session_id.clone(),
                    cancel,
                    shared: acp.shared.clone(),
                    tool_seq: 0,
                };
                let before = (settings.alias().to_string(), settings.effort().map(String::from));
                let reply = agent::run_command(&mut agent, &mut settings, &text, Some(&mut fe)).unwrap_or_default();
                let changed = (settings.alias().to_string(), settings.effort().map(String::from)) != before;
                {
                    let mut shared = acp.shared.lock().unwrap();
                    if let Some(s) = shared.sessions.get_mut(&session_id) {
                        s.settings = settings;
                        s.usage = agent.usage;
                    }
                }
                acp.notify(
                    &session_id,
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": reply },
                    }),
                );
                // A command that changed the model or effort pushes the
                // full option list, so the client's pickers follow.
                if changed {
                    let shared = acp.shared.lock().unwrap();
                    let opts =
                        config_options(&shared, shared.sessions.get(&session_id).map(|s| &s.settings));
                    acp.notify(
                        &session_id,
                        json!({
                            "sessionUpdate": "config_option_update",
                            "configOptions": opts,
                        }),
                    );
                }
                acp.respond(id, json!({ "stopReason": "end_turn" }));
                return;
            }

            let (cwd, session_path, cancel, model_alias, effort, auto_compact, form_elicitation, busy, session_start_text, mcp_servers_json, client_name, usage) = {
                let shared = acp.shared.lock().unwrap();
                match shared.sessions.get(&session_id) {
                    Some(s) => {
                        if s.busy.swap(true, Ordering::Relaxed) {
                            acp.error(id, -32603, "a prompt is already running for this session".into());
                            return;
                        }
                        (
                            s.cwd.clone(),
                            s.session_path.clone(),
                            s.cancel.clone(),
                            s.settings.alias().to_string(),
                            s.settings.effort().map(String::from),
                            s.settings.auto_compact(),
                            shared.form_elicitation,
                            s.busy.clone(),
                            s.session_start_text.clone(),
                            s.mcp_servers_json.clone(),
                            shared.client_name.clone(),
                            s.usage,
                        )
                    }
                    None => {
                        acp.error(id, -32602, "unknown session".into());
                        return;
                    }
                }
            };
            // A fresh prompt starts from a clean cancel state.
            cancel.store(false, Ordering::Relaxed);

            // Thread 2: run the agent loop off the reader thread so
            // session/cancel and elicitation responses keep flowing.
            let acp2 = acp.clone();
            let shared2 = acp.shared.clone();
            let (tx, rx) = mpsc::channel::<Result<bool, String>>();
            std::thread::spawn(move || {
                let config = shared2.lock().unwrap().config.clone();
                let mut model = match config.resolve(Some(model_alias.as_str())) {
                    Ok(m) => m,
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        return;
                    }
                };
                // The session's effort, when it has one, goes out as
                // reasoning_effort; a model whose config sets none is
                // unchanged.
                model.reasoning_effort = effort;
                let mut agent = Agent::new(config, model, session_path, cwd);
                // The session's /autocompact override, in memory only.
                agent.auto_compact = auto_compact;
                // The session's usage counts travel with the session.
                agent.usage = usage;
                agent.include_ask_user = form_elicitation;
                agent.start_mode = "acp".into();
                agent.client_name = client_name;
                agent.mcp_servers_json = mcp_servers_json;
                agent.session_start_text = Some(session_start_text);
                // The session's cancel flag must also interrupt exec_bash.
                agent.set_cancel(cancel.clone());
                let child_slot = {
                    let shared = shared2.lock().unwrap();
                    shared.sessions.get(&session_id).map(|s| s.child.clone())
                };
                if let Some(slot) = child_slot {
                    agent.set_child_slot(slot);
                }
                let mut fe = AcpFrontend {
                    acp: acp2.clone(),
                    session_id: session_id.clone(),
                    cancel: cancel.clone(),
                    shared: shared2.clone(),
                    tool_seq: 0,
                };
                let outcome = agent.run(Some(&text), &mut fe);
                // The counts the prompt made travel back to the session,
                // so /usage and the next prompt see them.
                {
                    let mut shared = shared2.lock().unwrap();
                    if let Some(s) = shared.sessions.get_mut(&session_id) {
                        s.usage = agent.usage;
                    }
                }
                let _ = tx.send(outcome);
            });
            // A third thread waits for the agent outcome so the reader
            // stays free to route elicitation responses and cancels.
            let acp3 = acp.clone();
            std::thread::spawn(move || {
                let outcome = rx.recv();
                match outcome {
                    Ok(Ok(true)) => acp3.respond(id, json!({ "stopReason": "end_turn" })),
                    Ok(Ok(false)) => acp3.respond(id, json!({ "stopReason": "cancelled" })),
                    Ok(Err(e)) => acp3.error(id, -32603, e),
                    Err(_) => acp3.error(id, -32603, "agent thread died".into()),
                }
                busy.store(false, Ordering::Relaxed);
            });
        }
        "session/cancel" => {
            let session_id = params.get("sessionId").and_then(|s| s.as_str()).unwrap_or("");
            let mut shared = acp.shared.lock().unwrap();
            if let Some(s) = shared.sessions.get(session_id) {
                s.cancel.store(true, Ordering::Relaxed);
                if let Ok(Some(pid)) = s.child.lock().map(|mut c| c.take()) {
                    agent::kill_pid(pid.0);
                }
            }
            // Unblock any elicitation waiting on the user: a cancelled
            // elicitation must reach the model, not hang forever.
            let pending: Vec<Sender<Value>> = shared.pending.drain().map(|(_, tx)| tx).collect();
            drop(shared);
            for tx in pending {
                let _ = tx.send(json!({ "action": "cancel" }));
            }
            acp.respond(id, json!({}));
        }
        "session/list" => {
            let mut sessions = Vec::new();
            // Enumerate .tinyhand/sessions/*.jsonl under the client's cwd
            // (falling back to the agent's process cwd).
            let cwd = params
                .get("cwd")
                .and_then(|c| c.as_str())
                .map(PathBuf::from)
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            let dir = cwd.join(".tinyhand/sessions");
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for e in entries.flatten() {
                    let p = e.path();
                    if p.extension().and_then(|x| x.to_str()) == Some("jsonl") {
                        let name = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                        let updated_at = std::fs::metadata(&p)
                            .ok()
                            .and_then(|m| m.modified().ok())
                            .map(iso8601);
                        let mut entry = json!({
                            "sessionId": name,
                            "cwd": cwd.to_string_lossy(),
                            "title": name,
                        });
                        if let Some(ts) = updated_at {
                            entry["updatedAt"] = json!(ts);
                        }
                        sessions.push(entry);
                    }
                }
            }
            // Plus any in-memory sessions not yet on disk under that dir.
            for (sid, s) in acp.shared.lock().unwrap().sessions.iter() {
                if !sessions.iter().any(|x| x["sessionId"] == *sid) {
                    sessions.push(json!({
                        "sessionId": sid,
                        "cwd": s.cwd.to_string_lossy(),
                        "title": sid,
                    }));
                }
            }
            acp.respond(id, json!({ "sessions": sessions }));
        }
        "session/load" => {
            let session_id = params.get("sessionId").and_then(|s| s.as_str()).unwrap_or("");
            // The client sends the session's cwd; fall back to the process cwd.
            let cwd = params
                .get("cwd")
                .and_then(|c| c.as_str())
                .map(PathBuf::from)
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            // Find the context.jsonl: in-memory session, or the sessions dir.
            let path: Option<PathBuf> = {
                let shared = acp.shared.lock().unwrap();
                shared.sessions.get(session_id).map(|s| s.session_path.clone())
            };
            let path = match path {
                Some(p) => Some(p),
                None => {
                    let candidate = cwd.join(".tinyhand/sessions").join(format!("{session_id}.jsonl"));
                    candidate.is_file().then_some(candidate)
                }
            };
            let path = match path {
                Some(p) => p,
                None => {
                    acp.error(id, -32602, format!("unknown session '{session_id}'"));
                    return;
                }
            };
            // A loaded session re-runs the session-start scripts (the user's
            // and a trusted project's) with the cwd and mcpServers this
            // request passes, so a reopened session gets fresh MCP settings;
            // session.env is rewritten from scratch. Their text is discarded —
            // the first message is already in the history.
            let (config, client_name, mcp_servers) = {
                let shared = acp.shared.lock().unwrap();
                (
                    shared.config.clone(),
                    shared.client_name.clone(),
                    params
                        .get("mcpServers")
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "[]".to_string()),
                )
            };
            let model_id = {
                let shared = acp.shared.lock().unwrap();
                let alias = shared
                    .sessions
                    .get(session_id)
                    .map(|s| s.settings.alias().to_string())
                    .or_else(|| shared.config.default_model.clone())
                    .unwrap_or_default();
                shared
                    .config
                    .models
                    .get(&alias)
                    .map(|d| d.id.clone())
                    .unwrap_or_default()
            };
            if let Err(e) =
                agent::run_session_start(&config, &cwd, &path, "acp", &client_name, &mcp_servers, &model_id)
            {
                acp.error(id, -32603, e);
                return;
            }
            // Register the loaded session so session/prompt works on it.
            let config_options = {
                let mut shared = acp.shared.lock().unwrap();
                let settings = agent::SessionSettings::new(
                    &shared.config,
                    shared.config.default_model.as_deref().unwrap_or(""),
                );
                shared.sessions.entry(session_id.to_string()).or_insert_with(|| SessionHandle {
                    cwd,
                    session_path: path.clone(),
                    settings,
                    cancel: Arc::new(AtomicBool::new(false)),
                    child: Arc::new(Mutex::new(None)),
                    busy: Arc::new(AtomicBool::new(false)),
                    // The scripts re-ran above for their side effects; their
                    // text is discarded (the first message is in the history).
                    session_start_text: String::new(),
                    mcp_servers_json: mcp_servers,
                    // A loaded session's counts start again from zero.
                    usage: agent::UsageTotals::default(),
                });
                config_options(&shared, shared.sessions.get(session_id).map(|s| &s.settings))
            };
            // Replay entries as session/update chunks.
            for m in agent::load_context(&path) {
                match m.role.as_str() {
                    "user" => acp.notify(
                        session_id,
                        json!({ "sessionUpdate": "user_message_chunk", "content": { "type": "text", "text": m.text() } }),
                    ),
                    "assistant" => {
                        let t = m.text();
                        if !t.is_empty() {
                            acp.notify(
                                session_id,
                                json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": t } }),
                            );
                        }
                        if let Some(calls) = &m.tool_calls {
                            for c in calls {
                                acp.notify(
                                    session_id,
                                    {
                                        let input = serde_json::from_str::<Value>(&c.function.arguments).unwrap_or(json!({}));
                                        json!({
                                            "sessionUpdate": "tool_call",
                                            "toolCallId": c.id,
                                            "kind": "execute",
                                            "title": tool_title(c, &input),
                                            "status": "completed",
                                            "rawInput": input,
                                        })
                                    },
                                );
                            }
                        }
                    }
                    _ => {}
                }
            }
            acp.respond(id, json!({ "configOptions": config_options }));
            // The session commands, so the client can offer them.
            acp.notify(
                session_id,
                json!({
                    "sessionUpdate": "available_commands_update",
                    "availableCommands": agent::available_commands(),
                }),
            );
        }
        other => acp.error(id, -32601, format!("method not found: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso8601_renders_known_timestamps() {
        let at = |secs: u64| at_unix_epoch(secs);
        assert_eq!(at(0), "1970-01-01T00:00:00Z");
        assert_eq!(at(1_700_000_000), "2023-11-14T22:13:20Z");
        assert_eq!(at(1_735_689_540), "2024-12-31T23:59:00Z");
        assert_eq!(at(1_704_067_199), "2023-12-31T23:59:59Z");
    }

    fn at_unix_epoch(secs: u64) -> String {
        iso8601(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
    }
}
