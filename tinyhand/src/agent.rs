//! Provider-agnostic agent loop: context.jsonl state, wire adapters,
//! blocking HTTP via ureq, and bash execution.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::{Config, ResolvedModel, Wire};

/// Tool output is truncated to this many characters before it re-enters context.
pub const MAX_TOOL_OUTPUT_CHARS: usize = 64_000;

// ---------------------------------------------------------------------------
// Context messages (normalized, JSONL on disk)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FunctionCall {
    pub name: String,
    /// JSON-encoded argument object, exactly as the model emitted it.
    pub arguments: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type", default = "default_tool_call_type")]
    pub call_type: String,
    pub function: FunctionCall,
}

fn default_tool_call_type() -> String {
    "function".into()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Message {
    /// "system" | "user" | "assistant" | "tool"
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl Message {
    pub fn system(content: impl Into<String>) -> Self {
        Self { role: "system".into(), content: Some(content.into()), tool_calls: None, tool_call_id: None }
    }
    pub fn user(content: impl Into<String>) -> Self {
        Self { role: "user".into(), content: Some(content.into()), tool_calls: None, tool_call_id: None }
    }
    pub fn assistant(content: Option<String>, tool_calls: Option<Vec<ToolCall>>) -> Self {
        Self { role: "assistant".into(), content, tool_calls, tool_call_id: None }
    }
    pub fn tool(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self { role: "tool".into(), content: Some(content.into()), tool_calls: None, tool_call_id: Some(tool_call_id.into()) }
    }
}

/// Normalized outcome of one provider response.
#[derive(Debug, Clone, PartialEq)]
pub enum TurnOutput {
    TextChunk(String),
    ToolCall(ToolCall),
    Done,
}

// ---------------------------------------------------------------------------
// Tool schemas (only ever `bash`, plus `ask_user` under ACP elicitation)
// ---------------------------------------------------------------------------

pub fn bash_tool() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "bash",
            "description": "Run a shell command via `bash -c` in the working directory. Returns combined stdout+stderr and the exit code.",
            "parameters": {
                "type": "object",
                "properties": { "command": { "type": "string", "description": "Shell command to run." } },
                "required": ["command"]
            }
        }
    })
}

pub fn ask_user_tool() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "ask_user",
            "description": "Ask the user a question and wait for their answer. Only available when the client supports form elicitation.",
            "parameters": {
                "type": "object",
                "properties": { "question": { "type": "string", "description": "The question to ask." } },
                "required": ["question"]
            }
        }
    })
}

// ---------------------------------------------------------------------------
// Wire adapters
// ---------------------------------------------------------------------------

/// Build the system prompt (kept minimal, <300 tokens).
pub fn system_prompt(cwd: &Path, session_path: &Path, include_ask_user: bool) -> String {
    let session = session_path.display();
    let cwd = cwd.display();
    let mut s = format!(
        "You are tinyhand, a headless coding agent.\n\
         Working directory: {cwd}\n\
         Session context file: {session} (append-only JSONL of this conversation; \
         you may inspect, summarize, or truncate it yourself via bash).\n\
         Your sole execution tool is `bash` (runs `bash -c <command>` in the working directory).\n\
         Agent Skills live in .agents/skills/*/SKILL.md and ~/.agents/skills/*/SKILL.md \
         (read them on demand with bash).\n\
         `mcp-cli` is on $PATH for MCP servers: `mcp-cli` lists servers and tools, \
         `mcp-cli info <server> <tool>` shows a schema, `mcp-cli grep <pattern>` searches, \
         `mcp-cli call <server> <tool> [json]` invokes.\n\
         When the task is complete, reply with a short summary and make no tool calls."
    );
    if include_ask_user {
        s.push_str("\nYou also have `ask_user` to ask the user a question when blocked.");
    }
    s
}

/// OpenAI chat-completions request body.
pub fn build_openai_request(model: &ResolvedModel, messages: &[Message], tools: &[Value]) -> Value {
    let mut msgs = Vec::new();
    for m in messages {
        match m.role.as_str() {
            "system" => msgs.push(json!({ "role": "system", "content": m.content })),
            "tool" => msgs.push(json!({
                "role": "tool",
                "tool_call_id": m.tool_call_id,
                "content": m.content,
            })),
            _ => {
                let mut msg = json!({ "role": m.role, "content": m.content });
                if let Some(calls) = &m.tool_calls {
                    msg["tool_calls"] = Value::Array(
                        calls
                            .iter()
                            .map(|c| {
                                json!({
                                    "id": c.id,
                                    "type": "function",
                                    "function": { "name": c.function.name, "arguments": c.function.arguments },
                                })
                            })
                            .collect(),
                    );
                }
                msgs.push(msg);
            }
        }
    }
    let mut body = json!({ "model": model.model_id, "messages": msgs });
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools.to_vec());
    }
    body
}

/// Normalize an OpenAI chat-completions response into turn outputs.
pub fn parse_openai_response(v: &Value) -> Result<Vec<TurnOutput>, String> {
    let msg = v["choices"][0]["message"]
        .as_object()
        .ok_or_else(|| format!("openai response missing choices[0].message: {v}"))?;
    let mut out = Vec::new();
    if let Some(text) = msg.get("content").and_then(|c| c.as_str()) {
        if !text.is_empty() {
            out.push(TurnOutput::TextChunk(text.to_string()));
        }
    }
    if let Some(calls) = msg.get("tool_calls").and_then(|t| t.as_array()) {
        for c in calls {
            let id = c["id"].as_str().unwrap_or("").to_string();
            let name = c["function"]["name"].as_str().unwrap_or("").to_string();
            let arguments = c["function"]["arguments"].as_str().unwrap_or("{}").to_string();
            out.push(TurnOutput::ToolCall(ToolCall {
                id,
                call_type: "function".into(),
                function: FunctionCall { name, arguments },
            }));
        }
    }
    if out.is_empty() {
        out.push(TurnOutput::Done);
    }
    Ok(out)
}

/// Anthropic messages request body. System messages are lifted into
/// `system`; tool results become `user` messages with `tool_result` blocks.
pub fn build_anthropic_request(model: &ResolvedModel, messages: &[Message], tools: &[Value]) -> Value {
    let mut system = String::new();
    let mut msgs = Vec::new();
    for m in messages {
        match m.role.as_str() {
            "system" => {
                if !system.is_empty() {
                    system.push('\n');
                }
                system.push_str(m.content.as_deref().unwrap_or(""));
            }
            "tool" => {
                // Merge consecutive tool results into one user message.
                if msgs.last().map(|x: &Value| x["role"] == "user").unwrap_or(false)
                    && msgs.last().map(|x: &Value| x["content"].is_array()).unwrap_or(false)
                {
                    msgs.last_mut().unwrap()["content"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!({ "type": "tool_result", "tool_use_id": m.tool_call_id, "content": m.content }));
                } else {
                    msgs.push(json!({
                        "role": "user",
                        "content": [ { "type": "tool_result", "tool_use_id": m.tool_call_id, "content": m.content } ]
                    }));
                }
            }
            "assistant" => {
                let mut blocks = Vec::new();
                if let Some(text) = &m.content {
                    blocks.push(json!({ "type": "text", "text": text }));
                }
                if let Some(calls) = &m.tool_calls {
                    for c in calls {
                        let input: Value =
                            serde_json::from_str(&c.function.arguments).unwrap_or(json!({}));
                        blocks.push(json!({ "type": "tool_use", "id": c.id, "name": c.function.name, "input": input }));
                    }
                }
                msgs.push(json!({ "role": "assistant", "content": blocks }));
            }
            _ => msgs.push(json!({ "role": m.role, "content": m.content })),
        }
    }
    let mut body = json!({
        "model": model.model_id,
        "max_tokens": 16384,
        "messages": msgs,
    });
    if !system.is_empty() {
        body["system"] = json!(system);
    }
    if !tools.is_empty() {
        body["tools"] = Value::Array(
            tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t["function"]["name"],
                        "description": t["function"]["description"],
                        "input_schema": t["function"]["parameters"],
                    })
                })
                .collect(),
        );
    }
    body
}

/// Normalize an Anthropic messages response into turn outputs.
pub fn parse_anthropic_response(v: &Value) -> Result<Vec<TurnOutput>, String> {
    let blocks = v["content"].as_array().ok_or_else(|| format!("anthropic response missing content: {v}"))?;
    let mut out = Vec::new();
    for b in blocks {
        match b["type"].as_str() {
            Some("text") => {
                if let Some(t) = b["text"].as_str() {
                    if !t.is_empty() {
                        out.push(TurnOutput::TextChunk(t.to_string()));
                    }
                }
            }
            Some("tool_use") => out.push(TurnOutput::ToolCall(ToolCall {
                id: b["id"].as_str().unwrap_or("").to_string(),
                call_type: "function".into(),
                function: FunctionCall {
                    name: b["name"].as_str().unwrap_or("").to_string(),
                    arguments: serde_json::to_string(&b["input"]).unwrap_or_else(|_| "{}".into()),
                },
            })),
            _ => {}
        }
    }
    if out.is_empty() {
        out.push(TurnOutput::Done);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// context.jsonl state
// ---------------------------------------------------------------------------

pub fn load_context(path: &Path) -> Vec<Message> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<Message>(l).ok())
        .collect()
}

pub fn append_message(path: &Path, msg: &Message) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(f, "{}", serde_json::to_string(msg).unwrap())
}

/// Default session path: `<cwd>/.tinyhand/sessions/<id>.jsonl`.
pub fn new_session_path(cwd: &Path) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    // Cheap pseudo-random suffix without a dependency.
    let rand: u32 = {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        ((nanos as u64) ^ ((std::process::id() as u64) << 32) ^ (n as u64)) as u32
    };
    cwd.join(".tinyhand")
        .join("sessions")
        .join(format!("session-{nanos:x}-{rand:08x}.jsonl"))
}

// ---------------------------------------------------------------------------
// bash execution
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct BashResult {
    /// Combined stdout+stderr.
    pub output: String,
    /// Exit code, or `None` if killed by a signal.
    pub code: Option<i32>,
}

pub struct BashOptions<'a> {
    pub sandbox: bool,
    /// Env var names to strip from the sandboxed child (API keys).
    pub strip_env: &'a [String],
    /// Set to true to kill the running command.
    pub cancel: &'a AtomicBool,
    /// Shared slot so a cancel handler can kill the active child.
    pub child_slot: &'a Mutex<Option<ChildPid>>,
}

/// Wrapper so the child (and its process group) can be killed from another thread.
#[derive(Clone)]
pub struct ChildPid(pub u32);

fn format_bash_result(r: &BashResult) -> String {
    let mut out = r.output.clone();
    if out.len() > MAX_TOOL_OUTPUT_CHARS {
        // Cut on a char boundary so multi-byte UTF-8 at the cut cannot panic.
        let mut cut = MAX_TOOL_OUTPUT_CHARS;
        while cut > 0 && !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out = format!(
            "{}\n... [truncated {} chars]",
            &out[..cut],
            r.output.len() - cut
        );
    }
    match r.code {
        Some(0) => out,
        Some(c) => format!("[exit code {c}]\n{out}"),
        None => format!("[terminated by signal]\n{out}"),
    }
}

/// Grace period after the shell exits to let the output pipe drain.
/// A background process holding the pipe open (e.g. `cmd &`) must not
/// make us wait for EOF forever.
const PIPE_GRACE: std::time::Duration = std::time::Duration::from_millis(250);

/// Create one pipe shared by the child's stdout and stderr so combined
/// output keeps its real interleaving. Returns the parent's read end and
/// a `Stdio` for the child's write end.
/// Create a pipe with both ends close-on-exec atomically. On Linux this is
/// `pipe2(O_CLOEXEC)`; elsewhere `pipe()` + `fcntl` (a tiny race window
/// remains there, but fork+exec from other threads is not a thing we do).
#[cfg(unix)]
fn pipe_cloexec() -> std::io::Result<[i32; 2]> {
    #[cfg(target_os = "linux")]
    {
        extern "C" {
            fn pipe2(fds: *mut i32, flags: i32) -> i32;
        }
        const O_CLOEXEC: i32 = 0o2000000;
        let mut fds = [0i32; 2];
        if unsafe { pipe2(fds.as_mut_ptr(), O_CLOEXEC) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(fds)
    }
    #[cfg(not(target_os = "linux"))]
    {
        extern "C" {
            fn pipe(fds: *mut i32) -> i32;
            fn fcntl(fd: i32, cmd: i32, ...) -> i32;
        }
        const F_SETFD: i32 = 2;
        const FD_CLOEXEC: i32 = 1;
        let mut fds = [0i32; 2];
        if unsafe { pipe(fds.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        for fd in fds {
            unsafe { fcntl(fd, F_SETFD, FD_CLOEXEC) };
        }
        Ok(fds)
    }
}

#[cfg(unix)]
fn make_merged_pipe() -> std::io::Result<(std::fs::File, Stdio, Stdio)> {
    use std::os::fd::{FromRawFd, OwnedFd};
    extern "C" {
        fn dup(fd: i32) -> i32;
    }
    let fds = pipe_cloexec()?;
    // dup preserves FD_CLOEXEC; std clears it on the child's copy.
    let write_dup = unsafe { dup(fds[1]) };
    if write_dup < 0 {
        return Err(std::io::Error::last_os_error());
    }
    unsafe {
        let read_file = std::fs::File::from_raw_fd(fds[0]);
        let stdout_stdio = Stdio::from(OwnedFd::from_raw_fd(write_dup));
        let stderr_stdio = Stdio::from(OwnedFd::from_raw_fd(fds[1]));
        Ok((read_file, stdout_stdio, stderr_stdio))
    }
}

/// Run `command` with `bash -c` in `cwd`, capturing combined output.
/// When `opts.sandbox` is set, self-re-execs `tinyhand __exec` so the
/// command runs under the nono capability sandbox (M3).
pub fn exec_bash(cwd: &Path, command: &str, opts: BashOptions) -> std::io::Result<BashResult> {
    let shell = std::env::var("TINYHAND_SHELL").unwrap_or_else(|_| "bash".into());
    let mut cmd = if opts.sandbox {
        let exe = std::env::current_exe()?;
        let mut c = Command::new(exe);
        c.arg("__exec").arg("--cwd").arg(cwd).arg("--").arg(command);
        for key in opts.strip_env {
            c.env_remove(key);
        }
        c
    } else {
        let mut c = Command::new(&shell);
        c.arg("-c").arg(command);
        c
    };
    // One pipe for stdout+stderr on unix so output interleaves as it happened.
    #[cfg(unix)]
    let (merged_reader, stdout_stdio, stderr_stdio) = {
        let (read_file, out, err) = make_merged_pipe()?;
        (Some(read_file), out, err)
    };
    #[cfg(not(unix))]
    let (merged_reader, stdout_stdio, stderr_stdio) = (None, Stdio::piped(), Stdio::piped());

    cmd.current_dir(cwd)
       .stdin(Stdio::null())
       .stdout(stdout_stdio)
       .stderr(stderr_stdio);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0); // own process group, so cancel can kill the whole tree
    }

    let mut child = cmd.spawn()?;
    // Drop the Command so the parent's copies of the pipe write ends close;
    // otherwise EOF never arrives and every command pays the full grace.
    drop(cmd);
    let pid = child.id();
    *opts.child_slot.lock().unwrap() = Some(ChildPid(pid));

    // Reader threads append into a shared buffer; a completion counter lets
    // us stop waiting after PIPE_GRACE even if a background process still
    // holds the pipe open (it keeps running; we just return what we have).
    let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let done = Arc::new((Mutex::new(0u32), std::sync::Condvar::new()));
    // Once exec_bash returns past the grace period, readers keep draining
    // the pipe (so a background writer never blocks) but discard the data.
    let collecting = Arc::new(AtomicBool::new(true));
    let readers_expected = if merged_reader.is_some() { 1 } else { 2 };

    #[cfg(unix)]
    {
        let mut reader = merged_reader.unwrap();
        let buf2 = buf.clone();
        let done2 = done.clone();
        let collecting2 = collecting.clone();
        std::thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if collecting2.load(Ordering::Relaxed) {
                            buf2.lock().unwrap().extend_from_slice(&chunk[..n]);
                        }
                    }
                }
            }
            let (lock, cv) = &*done2;
            *lock.lock().unwrap() += 1;
            cv.notify_one();
        });
    }
    #[cfg(not(unix))]
    {
        let mut stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        for mut pipe in [stdout, stderr].into_iter() {
            let buf2 = buf.clone();
            let done2 = done.clone();
            let collecting2 = collecting.clone();
            std::thread::spawn(move || {
                let mut chunk = [0u8; 8192];
                loop {
                    match pipe.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if collecting2.load(Ordering::Relaxed) {
                                buf2.lock().unwrap().extend_from_slice(&chunk[..n]);
                            }
                        }
                    }
                }
                let (lock, cv) = &*done2;
                *lock.lock().unwrap() += 1;
                cv.notify_one();
            });
        }
    }

    // Poll for exit so cancellation can terminate the child's process group.
    let status = loop {
        if opts.cancel.load(Ordering::Relaxed) {
            #[cfg(unix)]
            unsafe {
                libc_kill_pgid(pid);
            }
            let _ = child.wait();
            *opts.child_slot.lock().unwrap() = None;
            return Ok(BashResult { output: "[cancelled]".into(), code: None });
        }
        if let Some(st) = child.try_wait()? {
            break st;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };

    // Give the pipe a short grace period to drain, then return whatever was
    // read (a background process may hold the write end open forever).
    {
        let (lock, cv) = &*done;
        let start = std::time::Instant::now();
        let mut guard = lock.lock().unwrap();
        while *guard < readers_expected && start.elapsed() < PIPE_GRACE {
            guard = cv
                .wait_timeout_while(guard, std::time::Duration::from_millis(25), |c| *c < readers_expected)
                .unwrap()
                .0;
        }
    }
    // Stop collecting: late writes from a lingering background process are
    // drained (so its writes never block) but discarded.
    collecting.store(false, Ordering::Relaxed);
    let out = buf.lock().unwrap().clone();
    *opts.child_slot.lock().unwrap() = None;
    Ok(BashResult {
        output: String::from_utf8_lossy(&out).into_owned(),
        code: status.code(),
    })
}

/// Kill a process (and its group) by pid. Used by ACP session/cancel.
pub fn kill_pid(pid: u32) {
    #[cfg(unix)]
    unsafe {
        libc_kill_pgid(pid);
    }
    #[cfg(not(unix))]
    let _ = pid;
}

#[cfg(unix)]
unsafe fn libc_kill_pgid(pid: u32) {
    // kill(-pid, SIGKILL) via libc syscall shim without pulling in libc crate.
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    unsafe {
        kill(-(pid as i32), 9);
    }
}

// ---------------------------------------------------------------------------
// The agent loop
// ---------------------------------------------------------------------------

/// Frontend sink: CLI prints to stdout; ACP emits session/update notifications.
pub trait Frontend {
    fn on_text(&mut self, text: &str);
    fn on_tool_call(&mut self, call: &ToolCall);
    fn on_tool_result(&mut self, call: &ToolCall, output: &str);
    fn is_cancelled(&self) -> bool;
    /// Ask the user a question (ACP elicitation). `None` = not supported.
    fn ask_user(&mut self, _question: &str) -> Option<String> {
        None
    }
}

pub struct Agent {
    pub config: Config,
    pub model: ResolvedModel,
    pub session_path: PathBuf,
    pub cwd: PathBuf,
    /// Register `ask_user` (only when the ACP client supports elicitation.form).
    pub include_ask_user: bool,
    cancel: Arc<AtomicBool>,
    child_slot: Arc<Mutex<Option<ChildPid>>>,
}

impl Agent {
    pub fn new(config: Config, model: ResolvedModel, session_path: PathBuf, cwd: PathBuf) -> Self {
        Self { config, model, session_path, cwd, include_ask_user: false, cancel: Arc::new(AtomicBool::new(false)), child_slot: Arc::new(Mutex::new(None)) }
    }

    #[allow(dead_code)]
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        self.cancel.clone()
    }

    /// Share the agent's internal cancel flag with the frontend/session so
    /// an external cancel also interrupts a running bash command promptly.
    pub fn set_cancel(&mut self, flag: Arc<AtomicBool>) {
        self.cancel = flag;
    }

    #[allow(dead_code)]
    pub fn child_slot(&self) -> Arc<Mutex<Option<ChildPid>>> {
        self.child_slot.clone()
    }

    /// Share the agent's child-process slot with the frontend/session so an
    /// external cancel can kill the active bash process group.
    pub fn set_child_slot(&mut self, slot: Arc<Mutex<Option<ChildPid>>>) {
        self.child_slot = slot;
    }

    fn tools(&self) -> Vec<Value> {
        let mut t = vec![bash_tool()];
        if self.include_ask_user {
            t.push(ask_user_tool());
        }
        t
    }

    /// One LLM round-trip: send context, get normalized turn outputs.
    fn request_turn(&self, messages: &[Message]) -> Result<Vec<TurnOutput>, String> {
        let tools = self.tools();
        let (body, parse): (Value, fn(&Value) -> Result<Vec<TurnOutput>, String>) = match self.model.wire {
            Wire::Openai => (
                build_openai_request(&self.model, messages, &tools),
                parse_openai_response as fn(&Value) -> Result<Vec<TurnOutput>, String>,
            ),
            Wire::Anthropic => (build_anthropic_request(&self.model, messages, &tools), parse_anthropic_response),
        };
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(std::time::Duration::from_secs(600)))
            .build()
            .new_agent();
        let mut req = agent.post(&self.model.url).header("content-type", "application/json");
        if let Some(key) = &self.model.api_key {
            match self.model.wire {
                Wire::Anthropic => {
                    req = req.header("x-api-key", key).header("anthropic-version", "2023-06-01");
                }
                Wire::Openai => {
                    req = req.header("authorization", format!("Bearer {key}"));
                }
            }
        }
        let mut resp = req
            .send(serde_json::to_string(&body).unwrap())
            .map_err(|e| format!("provider request failed: {e}"))?;
        let status = resp.status().as_u16();
        let text = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| format!("cannot read provider response: {e}"))?;
        if !(200..300).contains(&status) {
            return Err(format!("provider returned HTTP {status}: {text}"));
        }
        let v: Value = serde_json::from_str(&text).map_err(|e| format!("invalid provider JSON: {e}"))?;
        parse(&v)
    }

    /// Run one turn: optional user prompt, then loop until the model stops
    /// emitting tool calls. Appends every message to `session_path`.
    /// Returns `Ok(true)` when the turn completed, `Ok(false)` when it was
    /// cancelled mid-turn.
    pub fn run(&mut self, prompt: Option<&str>, fe: &mut dyn Frontend) -> Result<bool, String> {
        let mut messages = load_context(&self.session_path);
        if messages.iter().all(|m| m.role != "system") {
            let sys = Message::system(system_prompt(&self.cwd, &self.session_path, self.include_ask_user));
            append_message(&self.session_path, &sys).map_err(|e| e.to_string())?;
            messages.insert(0, sys);
        }
        if let Some(p) = prompt {
            let msg = Message::user(p);
            append_message(&self.session_path, &msg).map_err(|e| e.to_string())?;
            messages.push(msg);
        }

        loop {
            if fe.is_cancelled() || self.cancel.load(Ordering::Relaxed) {
                return Ok(false);
            }
            let outputs = self.request_turn(&messages)?;

            let mut text: Option<String> = None;
            let mut calls: Vec<ToolCall> = Vec::new();
            for o in outputs {
                match o {
                    TurnOutput::TextChunk(t) => match &mut text {
                        Some(acc) => acc.push_str(&t),
                        None => text = Some(t),
                    },
                    TurnOutput::ToolCall(c) => calls.push(c),
                    TurnOutput::Done => {}
                }
            }
            if let Some(t) = &text {
                fe.on_text(t);
            }
            if calls.is_empty() {
                if let Some(t) = text {
                    append_message(&self.session_path, &Message::assistant(Some(t), None)).map_err(|e| e.to_string())?;
                }
                return Ok(true);
            }
            append_message(
                &self.session_path,
                &Message::assistant(text.clone(), Some(calls.clone())),
            )
            .map_err(|e| e.to_string())?;
            messages.push(Message::assistant(text, Some(calls.clone())));

            // Every appended tool call must get a tool result, even when the
            // turn is cancelled mid-way: OpenAI/Anthropic-style APIs reject
            // assistant messages whose tool_calls lack results.
            let mut cancelled = false;
            for call in &calls {
                if cancelled || fe.is_cancelled() || self.cancel.load(Ordering::Relaxed) {
                    cancelled = true;
                    let msg = Message::tool(call.id.clone(), "[cancelled]");
                    append_message(&self.session_path, &msg).map_err(|e| e.to_string())?;
                    messages.push(msg);
                    continue;
                }
                fe.on_tool_call(call);
                let result_text = self.execute_tool(call, fe);
                fe.on_tool_result(call, &result_text);
                let msg = Message::tool(call.id.clone(), result_text);
                append_message(&self.session_path, &msg).map_err(|e| e.to_string())?;
                messages.push(msg);
            }
            if cancelled {
                return Ok(false);
            }
        }
    }

    fn execute_tool(&self, call: &ToolCall, fe: &mut dyn Frontend) -> String {
        let args: Value = serde_json::from_str(&call.function.arguments).unwrap_or(json!({}));
        match call.function.name.as_str() {
            "bash" => {
                let command = args["command"].as_str().unwrap_or("");
                if command.is_empty() {
                    return "[exit code 1]\nbash: empty command".into();
                }
                let sandbox_requested =
                    std::env::var("TINYHAND_SANDBOX").map(|v| v == "1").unwrap_or(false);
                #[cfg(not(feature = "sandbox"))]
                if sandbox_requested {
                    return "[exit code 126]\nTINYHAND_SANDBOX=1 is set but this tinyhand \
                            binary was built without the 'sandbox' feature; refusing to run \
                            the command unsandboxed. Rebuild with --features sandbox or unset \
                            TINYHAND_SANDBOX."
                        .into();
                }
                #[cfg(feature = "sandbox")]
                let sandboxed = sandbox_requested;
                #[cfg(not(feature = "sandbox"))]
                let sandboxed = false;
                let opts = BashOptions {
                    sandbox: sandboxed,
                    strip_env: &self.config.api_key_envs(),
                    cancel: &self.cancel,
                    child_slot: &self.child_slot,
                };
                match exec_bash(&self.cwd, command, opts) {
                    Ok(r) => format_bash_result(&r),
                    Err(e) => format!("[exit code 127]\nfailed to spawn: {e}"),
                }
            }
            "ask_user" => {
                let question = args["question"].as_str().unwrap_or("");
                match fe.ask_user(question) {
                    Some(answer) => answer,
                    None => "[user did not respond; ask_user is unavailable]".into(),
                }
            }
            other => format!("[exit code 1]\nunknown tool '{other}' (only bash is available)"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_jsonl_roundtrip() {
        let dir = std::env::temp_dir().join(format!("th-agent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("ctx.jsonl");
        append_message(&path, &Message::system("sys")).unwrap();
        append_message(&path, &Message::user("hi")).unwrap();
        append_message(
            &path,
            &Message::assistant(
                None,
                Some(vec![ToolCall {
                    id: "c1".into(),
                    call_type: "function".into(),
                    function: FunctionCall { name: "bash".into(), arguments: r#"{"command":"ls"}"#.into() },
                }]),
            ),
        )
        .unwrap();
        append_message(&path, &Message::tool("c1", "file.txt")).unwrap();
        let msgs = load_context(&path);
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[0].role, "system");
        assert_eq!(msgs[2].tool_calls.as_ref().unwrap()[0].function.name, "bash");
        assert_eq!(msgs[3].tool_call_id.as_deref(), Some("c1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_openai_tool_call_response() {
        let v = json!({
            "choices": [{ "message": {
                "role": "assistant", "content": null,
                "tool_calls": [{ "id": "call_1", "type": "function",
                    "function": { "name": "bash", "arguments": "{\"command\":\"pwd\"}" } }]
            }}]
        });
        let out = parse_openai_response(&v).unwrap();
        assert_eq!(out.len(), 1);
        match &out[0] {
            TurnOutput::ToolCall(c) => {
                assert_eq!(c.function.name, "bash");
                assert_eq!(serde_json::from_str::<Value>(&c.function.arguments).unwrap()["command"], "pwd");
            }
            _ => panic!("expected tool call"),
        }
    }

    #[test]
    fn parses_openai_text_response_as_done() {
        let v = json!({ "choices": [{ "message": { "role": "assistant", "content": "all done" } }] });
        let out = parse_openai_response(&v).unwrap();
        assert!(matches!(out[0], TurnOutput::TextChunk(ref t) if t == "all done"));
    }

    #[test]
    fn parses_anthropic_tool_use_response() {
        let v = json!({
            "content": [
                { "type": "text", "text": "running it" },
                { "type": "tool_use", "id": "tu_1", "name": "bash", "input": { "command": "ls" } }
            ]
        });
        let out = parse_anthropic_response(&v).unwrap();
        assert_eq!(out.len(), 2);
        assert!(matches!(out[0], TurnOutput::TextChunk(_)));
        match &out[1] {
            TurnOutput::ToolCall(c) => assert_eq!(c.function.name, "bash"),
            _ => panic!(),
        }
    }

    #[test]
    fn anthropic_request_lifts_system_and_merges_tool_results() {
        let model = ResolvedModel {
            alias: "m".into(), model_id: "claude-x".into(), wire: Wire::Anthropic,
            url: "u".into(), api_key: None,
        };
        let msgs = vec![
            Message::system("sys"),
            Message::user("go"),
            Message::assistant(None, Some(vec![ToolCall {
                id: "t1".into(), call_type: "function".into(),
                function: FunctionCall { name: "bash".into(), arguments: "{}".into() },
            }])),
            Message::tool("t1", "out"),
        ];
        let body = build_anthropic_request(&model, &msgs, &[bash_tool()]);
        assert_eq!(body["system"], "sys");
        assert_eq!(body["tools"][0]["name"], "bash");
        assert!(body["tools"][0]["input_schema"].is_object());
        let last = body["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(last["role"], "user");
        assert_eq!(last["content"][0]["type"], "tool_result");
        assert_eq!(last["content"][0]["tool_use_id"], "t1");
    }

    #[test]
    fn exec_bash_captures_combined_output_and_exit_code() {
        let dir = std::env::temp_dir();
        let cancel = AtomicBool::new(false);
        let slot = Mutex::new(None);
        let r = exec_bash(
            &dir,
            "echo out; echo err >&2; exit 3",
            BashOptions { sandbox: false, strip_env: &[], cancel: &cancel, child_slot: &slot },
        )
        .unwrap();
        assert_eq!(r.code, Some(3));
        assert!(r.output.contains("out") && r.output.contains("err"));
        let formatted = format_bash_result(&r);
        assert!(formatted.contains("[exit code 3]"));
    }

    #[test]
    fn exec_bash_truncates_huge_output() {
        let cancel = AtomicBool::new(false);
        let slot = Mutex::new(None);
        let r = exec_bash(
            &std::env::temp_dir(),
            "head -c 200000 /dev/zero | tr '\\0' 'x'",
            BashOptions { sandbox: false, strip_env: &[], cancel: &cancel, child_slot: &slot },
        )
        .unwrap();
        let formatted = format_bash_result(&r);
        assert!(formatted.contains("truncated"));
        assert!(formatted.len() < MAX_TOOL_OUTPUT_CHARS + 200);
    }

    /// Minimal in-process OpenAI-compatible mock for loop-level tests.
    fn mock_provider_url(responses: Vec<Value>) -> String {
        use std::io::{BufRead as _, Read, Write as _};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/chat/completions", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    if line == "\r\n" || line == "\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; len];
                let _ = reader.read_exact(&mut body);
                let response = responses
                    .first()
                    .cloned()
                    .unwrap_or_else(|| json!({ "choices": [ { "message": { "role": "assistant", "content": "done" } } ] }));
                let body = serde_json::to_vec(&response).unwrap();
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            }
        });
        url
    }

    fn two_bash_calls_response(id1: &str, id2: &str) -> Value {
        json!({
            "choices": [ { "message": {
                "role": "assistant", "content": null,
                "tool_calls": [
                    { "id": id1, "type": "function",
                      "function": { "name": "bash", "arguments": json!({ "command": "echo first" }).to_string() } },
                    { "id": id2, "type": "function",
                      "function": { "name": "bash", "arguments": json!({ "command": "echo second" }).to_string() } }
                ]
            } } ]
        })
    }

    #[test]
    fn format_bash_result_cuts_on_char_boundary() {
        // 63,999 ASCII bytes then a 2-byte char: cutting at 64,000 bytes
        // would split the char and panic on a naive slice.
        let mut output = "a".repeat(MAX_TOOL_OUTPUT_CHARS - 1);
        output.push('é');
        output.push_str(&"b".repeat(1000));
        let r = BashResult { output, code: Some(0) };
        let formatted = format_bash_result(&r);
        assert!(formatted.contains("truncated"));
        // The kept prefix must be valid UTF-8 ending before the é.
        let kept = formatted.split("\n... [truncated").next().unwrap();
        assert!(kept.ends_with(&"a".repeat(MAX_TOOL_OUTPUT_CHARS - 1)));
        assert!(!kept.contains('é'));
    }

    #[test]
    fn exec_bash_merges_stdout_and_stderr_in_order() {
        let cancel = AtomicBool::new(false);
        let slot = Mutex::new(None);
        let r = exec_bash(
            &std::env::temp_dir(),
            "echo out1; echo err1 >&2; echo out2",
            BashOptions { sandbox: false, strip_env: &[], cancel: &cancel, child_slot: &slot },
        )
        .unwrap();
        // One shared pipe => the interleaving is preserved exactly.
        assert_eq!(r.output.replace("\r\n", "\n"), "out1\nerr1\nout2\n");
    }

    #[test]
    fn exec_bash_returns_when_background_process_holds_the_pipe() {
        let cancel = AtomicBool::new(false);
        let slot = Mutex::new(None);
        let start = std::time::Instant::now();
        let r = exec_bash(
            &std::env::temp_dir(),
            "sleep 30 & echo $! > /tmp/th-bg-pid; echo started",
            BashOptions { sandbox: false, strip_env: &[], cancel: &cancel, child_slot: &slot },
        )
        .unwrap();
        let elapsed = start.elapsed();
        // Without the grace-period fix this blocks until `sleep 30` exits.
        assert!(elapsed < std::time::Duration::from_secs(5), "exec_bash hung: {elapsed:?}");
        assert!(r.output.contains("started"), "{}", r.output);
        assert_eq!(r.code, Some(0));
        // Clean up the background process we deliberately left running.
        if let Ok(pid) = std::fs::read_to_string("/tmp/th-bg-pid") {
            if let Ok(pid) = pid.trim().parse::<u32>() {
                kill_pid(pid);
            }
        }
        let _ = std::fs::remove_file("/tmp/th-bg-pid");
    }

    #[test]
    fn cancelled_tool_calls_all_get_results() {
        // One response with two bash tool calls; the frontend cancels after
        // the first tool result. The second call must still get a tool
        // result ("[cancelled]") so the context stays API-valid.
        let dir = std::env::temp_dir().join(format!("th-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let url = mock_provider_url(vec![
            two_bash_calls_response("c1", "c2"),
            json!({ "choices": [ { "message": { "role": "assistant", "content": "never" } } ] }),
        ]);
        let model = ResolvedModel {
            alias: "m".into(),
            model_id: "mock".into(),
            wire: Wire::Openai,
            url,
            api_key: None,
        };
        let session = dir.join("ctx.jsonl");
        let mut agent = Agent::new(Config::default(), model, session.clone(), dir.clone());
        let mut fe = CancelAfterFirstTool { done: 0 };
        let completed = agent.run(Some("go"), &mut fe).unwrap();
        assert!(!completed, "run should report cancellation");
        let msgs = load_context(&session);
        let tool_msgs: Vec<&Message> = msgs.iter().filter(|m| m.role == "tool").collect();
        assert_eq!(tool_msgs.len(), 2, "both tool calls need results: {msgs:?}");
        assert_eq!(tool_msgs[0].tool_call_id.as_deref(), Some("c1"));
        assert_eq!(tool_msgs[1].tool_call_id.as_deref(), Some("c2"));
        assert_eq!(tool_msgs[1].content.as_deref(), Some("[cancelled]"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct CancelAfterFirstTool {
        done: usize,
    }

    impl Frontend for CancelAfterFirstTool {
        fn on_text(&mut self, _text: &str) {}
        fn on_tool_call(&mut self, _call: &ToolCall) {}
        fn on_tool_result(&mut self, _call: &ToolCall, _output: &str) {
            self.done += 1;
        }
        fn is_cancelled(&self) -> bool {
            self.done >= 1
        }
    }

    #[test]
    fn system_prompt_mentions_key_contract_points() {
        let p = system_prompt(Path::new("/work"), Path::new("/work/.tinyhand/sessions/a.jsonl"), false);
        assert!(p.contains("/work"));
        assert!(p.contains("context.jsonl") || p.contains("a.jsonl"));
        assert!(p.contains("bash"));
        assert!(p.contains("SKILL.md"));
        assert!(p.contains("mcp-cli"));
        assert!(p.split_whitespace().count() < 300);
        assert!(!p.contains("ask_user"));
    }
}
