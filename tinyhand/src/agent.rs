//! Provider-agnostic agent loop: context.jsonl state, wire adapters,
//! blocking HTTP via ureq, file-backed bash execution, and automatic
//! context compaction.
//!
//! Every model-visible text lives under `prompts/` and is loaded with
//! `include_str!`; nothing the model sees is written in this file.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::{Config, ResolvedModel, Wire};

// ---------------------------------------------------------------------------
// Prompts (the only place model-visible text enters the binary)
// ---------------------------------------------------------------------------

/// The system prompt: the measured bare-accurate text, byte for byte.
pub const SYSTEM_PROMPT: &str = include_str!("../prompts/system.md");
/// First-user-message environment block template (placeholders filled in).
pub const ENVIRONMENT_TEMPLATE: &str = include_str!("../prompts/environment.md");
/// Harness notes (user text the model sees), in `[key]` sections.
pub const NOTES: &str = include_str!("../prompts/notes.md");
/// Tool schemas (bash, view_image, ask_user).
pub const TOOLS_JSON: &str = include_str!("../prompts/tools.json");

/// Compaction texts, ported from Freehand's runtime/compaction.py
/// (adapted from pi-mono, MIT — see THIRD_PARTY_NOTICES.md).
pub const COMPACT_SYSTEM: &str = include_str!("../prompts/compaction/system.md");
pub const COMPACT_FORMAT: &str = include_str!("../prompts/compaction/format.md");
pub const COMPACT_SPLIT_FORMAT: &str = include_str!("../prompts/compaction/split_format.md");
pub const COMPACT_PREFIX: &str = include_str!("../prompts/compaction/prefix.md");
pub const COMPACT_SUFFIX: &str = include_str!("../prompts/compaction/suffix.md");
/// The focus block `/compact <text>` appends after the format text: the
/// user's text replaces `{focus}`. Only the main summary request carries
/// it; the split request for an early part of a turn does not.
pub const COMPACT_FOCUS: &str = include_str!("../prompts/compaction/focus.md");

/// Tool output is cut in the middle above this many characters.
pub const TOOL_OUTPUT_MAX_CHARS: usize = 40_000;
/// Default seconds before a bash command is killed.
pub const DEFAULT_BASH_TIMEOUT_S: u64 = 120;
/// Default cap on a whole provider reply.
pub const DEFAULT_REQUEST_TIMEOUT_S: u64 = 1800;
/// HTTP request retries (connection errors, 429, 5xx).
pub const REQUEST_MAX_RETRIES: u32 = 4;
/// Delay between empty-reply retries, seconds.
const RETRY_DELAY_S: f64 = 0.2;
/// Base delay for connection retries, seconds.
const CONNECTION_RETRY_DELAY_S: f64 = 5.0;

/// A harness note by key, with `{placeholder}` substitutions applied.
pub fn harness_note(key: &str, subs: &[(&str, &str)]) -> String {
    static PARSED: OnceLock<Vec<(String, String)>> = OnceLock::new();
    let sections = PARSED.get_or_init(|| {
        let mut out = Vec::new();
        let mut current: Option<(String, Vec<&str>)> = None;
        for line in NOTES.lines() {
            if line.starts_with('[') && line.ends_with(']') && !line[1..line.len() - 1].contains(' ') {
                if let Some((k, lines)) = current.take() {
                    out.push((k, lines.join("\n").trim_end_matches('\n').to_string()));
                }
                current = Some((line[1..line.len() - 1].to_string(), Vec::new()));
            } else if let Some((_, lines)) = current.as_mut() {
                lines.push(line);
            }
        }
        if let Some((k, lines)) = current {
            out.push((k, lines.join("\n").trim_end_matches('\n').to_string()));
        }
        out
    });
    let text = sections
        .iter()
        .find(|(k, _)| k == key)
        .unwrap_or_else(|| panic!("note '{key}' missing from prompts/notes.md"))
        .1
        .clone();
    let mut out = text;
    for (k, v) in subs {
        out = out.replace(k, v);
    }
    out
}

/// The note added when a reply is cut off by the output limit.
pub fn cut_off_note() -> String {
    harness_note("cut_off", &[("{details}", "{\"reason\": \"length\"}")])
}

// ---------------------------------------------------------------------------
// Empty replies
// ---------------------------------------------------------------------------

/// An assistant reply with no text and no tool calls. Why it is empty is
/// reported twice: one line on stderr before the retry, and one clause of the
/// error the turn fails with.
#[derive(Debug, Clone, PartialEq)]
struct EmptyReply {
    /// The reply was cut at the output limit.
    cut_off: bool,
    /// The cap the request carried, when the request named one.
    cap: Option<u64>,
    /// Characters of reasoning the reply carried.
    reasoning_chars: usize,
}

impl EmptyReply {
    fn of(turn: &ParsedTurn, cap: Option<u64>) -> Self {
        Self {
            cut_off: turn.cut_off,
            cap,
            reasoning_chars: turn.reasoning.as_deref().map(|r| r.chars().count()).unwrap_or(0),
        }
    }

    /// The reason, as it follows `tinyhand: empty reply <n> of 3:`.
    fn line(&self) -> String {
        if self.cut_off {
            match self.cap {
                Some(max) => format!(
                    "cut off at the output limit ({max} tokens) after {} characters of reasoning",
                    self.reasoning_chars
                ),
                None => format!(
                    "cut off at the output limit after {} characters of reasoning",
                    self.reasoning_chars
                ),
            }
        } else if self.reasoning_chars > 0 {
            format!("{} characters of reasoning and no answer", self.reasoning_chars)
        } else {
            "nothing returned".to_string()
        }
    }

    /// The reason as a clause of the error the turn fails with.
    fn clause(&self) -> String {
        if self.cut_off {
            match self.cap {
                Some(max) => format!("cut off at the output limit of {max} tokens while reasoning"),
                None => "cut off at the output limit while reasoning".to_string(),
            }
        } else if self.reasoning_chars > 0 {
            format!("{} characters of reasoning and no answer", self.reasoning_chars)
        } else {
            "nothing returned".to_string()
        }
    }
}

/// The line tinyhand prints on stderr for an empty reply it retries.
fn empty_reply_line(n: usize, reply: &EmptyReply) -> String {
    format!("tinyhand: empty reply {n} of 3: {}", reply.line())
}

/// The reasons of the empty replies, grouped: equal clauses become one
/// `<count> <clause>` group, in the order the clauses first appear.
fn empty_reply_summary(replies: &[EmptyReply]) -> String {
    let mut groups: Vec<(String, usize)> = Vec::new();
    for reply in replies {
        let clause = reply.clause();
        match groups.iter_mut().find(|(seen, _)| *seen == clause) {
            Some((_, count)) => *count += 1,
            None => groups.push((clause, 1)),
        }
    }
    groups
        .iter()
        .map(|(clause, count)| format!("{count} {clause}"))
        .collect::<Vec<String>>()
        .join(", ")
}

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

/// One content part of a message: text, or an image (base64 payload).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Part {
    Text { text: String },
    Image { mime: String, data: String },
}

/// Message content: a plain string, or a list of parts (text + images).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum Content {
    Text(String),
    Parts(Vec<Part>),
}

impl Content {
    /// The text of the content, with image parts skipped.
    pub fn text(&self) -> String {
        match self {
            Content::Text(s) => s.clone(),
            Content::Parts(parts) => parts
                .iter()
                .filter_map(|p| match p {
                    Part::Text { text } => Some(text.as_str()),
                    Part::Image { .. } => None,
                })
                .collect::<Vec<_>>()
                .join(""),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Message {
    /// "system" | "user" | "assistant" | "tool"
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<Content>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// The model's reasoning for an assistant message (qwen-style models
    /// expect it back on later requests; kept in context.jsonl).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
}

impl Message {
    pub fn system(content: impl Into<String>) -> Self {
        Self { role: "system".into(), content: Some(Content::Text(content.into())), tool_calls: None, tool_call_id: None, reasoning_content: None }
    }
    pub fn user(content: impl Into<String>) -> Self {
        Self { role: "user".into(), content: Some(Content::Text(content.into())), tool_calls: None, tool_call_id: None, reasoning_content: None }
    }
    pub fn user_parts(parts: Vec<Part>) -> Self {
        Self { role: "user".into(), content: Some(Content::Parts(parts)), tool_calls: None, tool_call_id: None, reasoning_content: None }
    }
    pub fn assistant(content: Option<String>, tool_calls: Option<Vec<ToolCall>>) -> Self {
        Self { role: "assistant".into(), content: content.map(Content::Text), tool_calls, tool_call_id: None, reasoning_content: None }
    }
    pub fn tool(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self { role: "tool".into(), content: Some(Content::Text(content.into())), tool_calls: None, tool_call_id: Some(tool_call_id.into()), reasoning_content: None }
    }
    /// The message's text content ("" when it has none).
    pub fn text(&self) -> String {
        self.content.as_ref().map(|c| c.text()).unwrap_or_default()
    }
}

/// Normalized outcome of one provider response.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedTurn {
    pub text: Option<String>,
    /// `reasoning_content` of an assistant message, kept for the next request.
    pub reasoning: Option<String>,
    pub calls: Vec<ToolCall>,
    /// finish_reason "length" (openai) / stop_reason "max_tokens" (anthropic).
    pub cut_off: bool,
    /// The prompt size the provider reported for the request, in tokens
    /// (openai: `usage.prompt_tokens`; anthropic: `usage.input_tokens` +
    /// `cache_creation_input_tokens` + `cache_read_input_tokens`). `None`
    /// when the provider sent no usage.
    pub prompt_tokens: Option<u64>,
    /// The completion the provider reported for the request, in tokens
    /// (openai: `usage.completion_tokens`; anthropic: `usage.output_tokens`).
    /// `None` when the provider sent no usage.
    pub completion_tokens: Option<u64>,
}

// ---------------------------------------------------------------------------
// Tool schemas (from prompts/tools.json)
// ---------------------------------------------------------------------------

fn tool_specs() -> &'static Vec<Value> {
    static SPECS: OnceLock<Vec<Value>> = OnceLock::new();
    SPECS.get_or_init(|| serde_json::from_str(TOOLS_JSON).expect("prompts/tools.json must be valid JSON"))
}

pub fn tool_by_name(name: &str) -> Option<Value> {
    tool_specs()
        .iter()
        .find(|t| t["function"]["name"].as_str() == Some(name))
        .cloned()
}

// ---------------------------------------------------------------------------
// The environment block (first user message)
// ---------------------------------------------------------------------------

fn os_description() -> String {
    let system = match std::env::consts::OS {
        "linux" => "Linux",
        "macos" => "macOS",
        other => other,
    };
    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let machine = std::env::consts::ARCH;
    if release.is_empty() {
        format!("{system} ({machine})")
    } else {
        format!("{system} {release} ({machine})")
    }
}

fn civil_date(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let days = (secs / 86400) as i64;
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
    format!("{y:04}-{m:02}-{d:02}")
}

fn git_root(cwd: &Path) -> Option<PathBuf> {
    let mut cur = Some(cwd.to_path_buf());
    while let Some(d) = cur {
        if d.join(".git").exists() {
            return Some(d);
        }
        cur = d.parent().map(|p| p.to_path_buf());
    }
    None
}

/// An instructions file is cut at this many characters (Freehand's
/// `context_block` default); the cut never lands mid UTF-8 character.
const INSTRUCTIONS_MAX_CHARS: usize = 40_000;
/// Per directory, the first of these that exists as a file is read.
const PROJECT_FILES: [&str; 2] = ["AGENTS.md", "CLAUDE.md"];
/// The environment line about mcp-cli, byte for byte the line the template
/// carried before it became conditional; sent only when mcp-cli would find
/// a config, with its newline.
const MCP_LINE: &str = "mcp: run `mcp-cli` to list MCP servers and tools; `mcp-cli info|grep|call`\n";

/// Whether mcp-cli would find a config, by its own search order
/// (mcp-cli/src/main.rs `config_path`): `$MCP_CONFIG_PATH` set and
/// non-empty; else `mcp_servers.json` in the session's cwd — the directory
/// the model's commands run in; else `~/.config/mcp/mcp_servers.json`.
/// `session_env` — the session's env-file variables — counts ahead of the
/// process environment: the session-start script runs before the first
/// message is built, so a script that sets `MCP_CONFIG_PATH` turns the
/// line on.
fn mcp_config_found(cwd: &Path, session_env: &[(String, String)]) -> bool {
    if let Some((_, v)) = session_env.iter().find(|(n, _)| n == "MCP_CONFIG_PATH") {
        if !v.is_empty() {
            return true;
        }
    }
    if let Ok(p) = std::env::var("MCP_CONFIG_PATH") {
        if !p.is_empty() {
            return true;
        }
    }
    if cwd.join("mcp_servers.json").is_file() {
        return true;
    }
    if let Ok(home) = std::env::var("HOME") {
        if Path::new(&home).join(".config/mcp/mcp_servers.json").is_file() {
            return true;
        }
    }
    false
}

/// `$HOME` when it is set and non-empty: the folder of the default config
/// (`~/.config/tinyhand`), and with it the person's own AGENTS.md, lives
/// under it.
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// The person's own instructions for every session: AGENTS.md in the
/// default config's folder, when it exists as a file.
fn user_instructions_file(home: &Path) -> Option<PathBuf> {
    let f = home.join(".config/tinyhand/AGENTS.md");
    f.is_file().then_some(f)
}

/// The project's instructions files: in every directory from the git root
/// (or cwd when there is no git repository) down to cwd, outermost first,
/// the first of `AGENTS.md` / `CLAUDE.md` that exists as a file.
fn project_instruction_files(cwd: &Path) -> Vec<PathBuf> {
    let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let root = git_root(&cwd).unwrap_or_else(|| cwd.clone());
    let mut dirs = Vec::new();
    let mut cur = Some(cwd);
    while let Some(d) = cur {
        let is_root = d == root;
        let parent = d.parent().map(|p| p.to_path_buf());
        dirs.push(d);
        if is_root {
            break;
        }
        cur = parent;
    }
    dirs.reverse();
    let mut found = Vec::new();
    for d in &dirs {
        for name in PROJECT_FILES {
            let f = d.join(name);
            if f.is_file() {
                found.push(f);
                break;
            }
        }
    }
    found
}

/// One instructions file as a context block: its text with leading and
/// trailing whitespace trimmed, cut at 40,000 characters (on a char
/// boundary) with the full path named when it is longer. `None` when the
/// file cannot be read.
fn instruction_block(path: &Path, tag: &str) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if text.chars().count() > INSTRUCTIONS_MAX_CHARS {
        let cut = text.char_indices().nth(INSTRUCTIONS_MAX_CHARS).map(|(i, _)| i).unwrap_or(text.len());
        text.truncate(cut);
        text.push_str(&format!("\n\u{2026}[truncated; full file: {}]", path.display()));
    }
    Some(format!("<{tag} path=\"{}\">\n{}\n</{tag}>\n", path.display(), text.trim()))
}

/// The `{instructions}` value: the person's own AGENTS.md, then the
/// project's files, each block ending in "\n". Empty when there are no
/// files, so the first message is byte-for-byte what it always was.
fn instruction_blocks(cwd: &Path, home: Option<&Path>) -> String {
    let mut out = String::new();
    if let Some(home) = home {
        if let Some(f) = user_instructions_file(home) {
            if let Some(block) = instruction_block(&f, "user_instructions") {
                out.push_str(&block);
            }
        }
    }
    for f in project_instruction_files(cwd) {
        if let Some(block) = instruction_block(&f, "project_instructions") {
            out.push_str(&block);
        }
    }
    out
}

/// Substitute `{name}` placeholders from `values` in a single pass over
/// `template`: substituted text (the task, file contents) is never scanned
/// for placeholders again, so an AGENTS.md containing `{task}` stays
/// literal. A `{...}` that names no placeholder is kept verbatim.
fn substitute_once(template: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        rest = &rest[open + 1..];
        let Some(close) = rest.find('}') else {
            out.push('{');
            continue;
        };
        let (name, value) = (&rest[..close], rest);
        match values.iter().find(|(n, _)| *n == name) {
            Some((_, v)) => {
                out.push_str(v);
                rest = &value[close + 1..];
            }
            None => {
                out.push('{');
                // `rest` already starts after the `{`; keep scanning it.
            }
        }
    }
    out.push_str(rest);
    out
}

/// The first user message: the environment block, then the task.
/// `template_override` (the config's `environment_file`) replaces the
/// built-in template; the same placeholders are substituted in a single
/// pass, so a template without other placeholders gives its text verbatim
/// with the task in place of `{task}`, a template without `{instructions}`
/// gets no instructions even when the files exist, one without `{mcp}`
/// never gets the mcp-cli line, and one without `{session_start}` never
/// gets the session-start script's text. `session_start` is the script's
/// stdout, ready for the placeholder; `session_env` are the session's
/// env-file variables, which the `{mcp}` check sees.
pub fn environment_block(
    cwd: &Path,
    session_path: &Path,
    task: &str,
    template_override: Option<&str>,
    session_start: &str,
    session_env: &[(String, String)],
) -> String {
    let template = template_override.unwrap_or(ENVIRONMENT_TEMPLATE);
    let git = match git_root(cwd) {
        Some(root) => format!("git repository: {}\n", root.display()),
        None => String::new(),
    };
    let instructions = if template.contains("{instructions}") {
        instruction_blocks(cwd, home_dir().as_deref())
    } else {
        String::new()
    };
    let mcp = if template.contains("{mcp}") && mcp_config_found(cwd, session_env) {
        MCP_LINE
    } else {
        ""
    };
    let os = os_description();
    let date = civil_date(SystemTime::now());
    let cwd_s = cwd.display().to_string();
    let session_s = session_path.display().to_string();
    let values: [(&str, &str); 9] = [
        ("cwd", &cwd_s),
        ("os", &os),
        ("date", &date),
        ("git", &git),
        ("transcript", &session_s),
        ("mcp", mcp),
        ("instructions", &instructions),
        ("session_start", session_start),
        ("task", task),
    ];
    substitute_once(template, &values)
}

// ---------------------------------------------------------------------------
// SHA-256 (folder trust is pinned to the project script's hash)
// ---------------------------------------------------------------------------

/// The SHA-256 round constants: the first 32 bits of the fractional parts of
/// the cube roots of the first 64 primes.
const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// SHA-256 of `data`, as lowercase hex. Self-contained (the algorithm is
/// public domain); the unit tests pin it to the NIST vectors.
pub fn sha256_hex(data: &[u8]) -> String {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    // Padding: a 0x80 byte, then zeros, then the 64-bit big-endian bit length.
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for block in msg.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([block[i * 4], block[i * 4 + 1], block[i * 4 + 2], block[i * 4 + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = String::with_capacity(64);
    for word in h {
        out.push_str(&format!("{word:08x}"));
    }
    out
}

/// SHA-256 of a file's bytes, as lowercase hex.
pub fn sha256_hex_file(path: &Path) -> std::io::Result<String> {
    let data = std::fs::read(path)?;
    Ok(sha256_hex(&data))
}

// ---------------------------------------------------------------------------
// The session-start script and folder trust
// ---------------------------------------------------------------------------

/// Default seconds before a session-start script is killed; the
/// `session_start_timeout_s` config key overrides it.
pub const DEFAULT_SESSION_START_TIMEOUT_S: u64 = 10;

/// Each script's stdout is cut at this many characters (on a char boundary)
/// before the newline rule.
const SESSION_START_TEXT_MAX_CHARS: usize = 40_000;

/// The user's own session-start script, if any: the script tracked at load
/// time from the user's own files (the user config, or a `--config` /
/// `$TINYHAND_CONFIG` layered on it), else `~/.config/tinyhand/session.sh`
/// when it exists as a file. The project config's `session_start` is not the
/// user's script — it names the project script (folder trust below). `None`
/// when there is none, and then a session start does exactly what it always
/// did.
pub fn session_start_script(config: &Config) -> Option<PathBuf> {
    if let Some(p) = &config.user_session_start {
        return Some(p.clone());
    }
    let home = home_dir()?;
    let f = home.join(".config/tinyhand/session.sh");
    f.is_file().then_some(f)
}

/// The session's project folder: the git root of `cwd`, or `cwd` itself
/// outside a repository (canonical path).
pub fn project_folder(cwd: &Path) -> PathBuf {
    let folder = git_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
    folder.canonicalize().unwrap_or(folder)
}

/// The project session script in `folder`, if any: `.tinyhand/session.sh` in
/// the folder, else the file named by `session_start` in the folder's
/// `.tinyhand/config.json` (resolved against that config's directory).
fn project_script_in_folder(folder: &Path) -> Option<PathBuf> {
    let default = folder.join(".tinyhand/session.sh");
    if default.is_file() {
        return Some(default);
    }
    let proj_config = folder.join(".tinyhand/config.json");
    if proj_config.is_file() {
        if let Ok(cfg) = Config::load_from(&proj_config) {
            if let Some(p) = cfg.session_start_path() {
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

/// The session's project script and its folder, if any.
pub fn project_script(cwd: &Path) -> Option<(PathBuf, PathBuf)> {
    let folder = project_folder(cwd);
    let script = project_script_in_folder(&folder)?;
    Some((folder, script))
}

// -- folder trust ------------------------------------------------------------

/// The user config path (`~/.config/tinyhand/config.json`), where the
/// `trusted_folders` map lives. The key is honoured nowhere else.
fn user_config_path() -> Option<PathBuf> {
    home_dir().map(|h| h.join(".config/tinyhand/config.json"))
}

/// The `trusted_folders` map from the user config: a folder path mapped to
/// the SHA-256 (hex) of the project script that was trusted. A missing file
/// or key gives an empty map.
fn trusted_folders() -> std::collections::BTreeMap<String, String> {
    let Some(path) = user_config_path() else {
        return std::collections::BTreeMap::new();
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return std::collections::BTreeMap::new();
    };
    let Ok(v) = serde_json::from_str::<Value>(&text) else {
        return std::collections::BTreeMap::new();
    };
    v.get("trusted_folders")
        .and_then(Value::as_object)
        .map(|o| {
            o.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

/// Write (hash = Some) or remove (hash = None) one `trusted_folders` entry
/// in the user config, keeping every other key. Creates the file (and its
/// folder) when missing.
fn set_trusted_folder(folder: &str, hash: Option<&str>) -> Result<(), String> {
    let path =
        user_config_path().ok_or_else(|| "HOME is not set; cannot store folder trust".to_string())?;
    let mut obj: Value = match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|e| format!("invalid config {}: {e}", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    if !obj.is_object() {
        return Err(format!("config {} is not a JSON object", path.display()));
    }
    let map = obj.as_object_mut().unwrap();
    let entry = map
        .entry("trusted_folders".to_string())
        .or_insert_with(|| json!({}));
    if !entry.is_object() {
        return Err(format!("trusted_folders in {} is not a JSON object", path.display()));
    }
    match hash {
        Some(h) => entry.as_object_mut().unwrap().insert(folder.to_string(), json!(h)),
        None => entry.as_object_mut().unwrap().remove(folder),
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    std::fs::write(&path, serde_json::to_string_pretty(&obj).map_err(|e| e.to_string())?)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(())
}

/// The trust state of the project script `script` in `folder`, with the
/// script's current SHA-256 (hex) when it could be read. The folder is
/// trusted only when it is listed in the user config's `trusted_folders`
/// with exactly this hash.
pub enum ProjectTrust {
    /// Listed, and the hash matches.
    Trusted,
    /// The folder is not listed.
    Untrusted,
    /// Listed, but the script changed since it was trusted.
    Changed,
}

pub fn project_trust(script: &Path, folder: &Path) -> (ProjectTrust, Option<String>) {
    let hash = match sha256_hex_file(script) {
        Ok(h) => h,
        Err(_) => return (ProjectTrust::Untrusted, None),
    };
    let state = trust_state(folder, &hash);
    (state, Some(hash))
}

/// The trust state of `folder` for a project script whose bytes hash to
/// `hash`: trusted only when the folder is listed with exactly this hash.
fn trust_state(folder: &Path, hash: &str) -> ProjectTrust {
    match trusted_folders().get(&folder.to_string_lossy().to_string()) {
        None => ProjectTrust::Untrusted,
        Some(h) if h == hash => ProjectTrust::Trusted,
        Some(_) => ProjectTrust::Changed,
    }
}

/// One line on stderr naming an untrusted or changed project script, why,
/// and how to allow it.
fn skip_line(script: &Path, folder: &Path, state: &ProjectTrust) {
    let reason = match state {
        ProjectTrust::Changed => "the script changed since it was trusted",
        _ => "the folder is not trusted",
    };
    eprintln!(
        "tinyhand: skipping the project session script {}: {reason}; allow it with: tinyhand --trust {}",
        script.display(),
        folder.display()
    );
}

/// Ask (on a terminal) whether to trust and run an untrusted or changed
/// project session script in `cwd`'s folder. Does nothing when there is no
/// project script or it is already trusted. `ask` is the prompt seam: it is
/// shown the script path and hash and returns whether to trust and run (the
/// CLI passes a closure that reads y/N from a terminal; tests pass a stub).
/// On yes the trust is saved. The CLI calls this only when stdin is a
/// terminal; ACP never calls it.
pub fn prompt_project_script_trust(cwd: &Path, ask: &mut dyn FnMut(&Path, &str) -> bool) {
    let Some((folder, script)) = project_script(cwd) else {
        return;
    };
    let (state, hash) = project_trust(&script, &folder);
    let Some(hash) = hash else { return };
    match state {
        ProjectTrust::Trusted => {}
        ProjectTrust::Untrusted | ProjectTrust::Changed => {
            if ask(&script, &hash) {
                if let Err(e) = set_trusted_folder(&folder.to_string_lossy(), Some(&hash)) {
                    eprintln!("tinyhand: cannot save the folder trust: {e}");
                }
            }
        }
    }
}

/// `tinyhand --trust [path]`: trust the project script in `path`'s folder
/// (the cwd's folder when no path). Returns the folder, script and hash. An
/// error when the folder has no project script.
pub fn trust_add(path: &Path) -> Result<(PathBuf, PathBuf, String), String> {
    let folder = project_folder(path);
    let script = project_script_in_folder(&folder)
        .ok_or_else(|| format!("no project session script in {}", folder.display()))?;
    let hash =
        sha256_hex_file(&script).map_err(|e| format!("cannot hash {}: {e}", script.display()))?;
    set_trusted_folder(&folder.to_string_lossy(), Some(&hash))?;
    Ok((folder, script, hash))
}

/// `tinyhand --untrust [path]`: remove the trust entry for `path`'s folder.
/// Returns whether an entry was removed.
pub fn trust_remove(path: &Path) -> Result<bool, String> {
    let folder = project_folder(path);
    let folder_str = folder.to_string_lossy().to_string();
    let existed = trusted_folders().contains_key(&folder_str);
    set_trusted_folder(&folder_str, None)?;
    Ok(existed)
}

/// Run the session-start scripts for a session starting now: the user's own
/// script, then — when its folder is trusted and the hash matches — the
/// project script. Each script is read once into memory; the project script's
/// bytes are hashed for the trust check, and both scripts run from a copy of
/// those bytes in the session folder (`session-start-user.sh` /
/// `session-start-project.sh`, mode 0700), so the bytes that run are exactly
/// the bytes that were checked — a later swap of the script file cannot change
/// them. Each copy runs `bash <copy>` by argv (no value ever enters a command
/// string) in the session's cwd, stdin from /dev/null, outside the sandbox, in
/// its own process group, with the `session_start_timeout_s` timeout that
/// kills the whole tree. The session dir and an empty `session.env` exist
/// before the first script, and the project script appends to the same
/// `session.env`. Each script's stdout becomes text (cut at 40,000 characters,
/// then the newline rule) and together they are the `{session_start}` text;
/// each script's stderr goes to tinyhand's stderr. A non-zero exit, the
/// timeout, or a script that cannot be started fails the session start. An
/// untrusted or changed project script is skipped with one line on stderr.
/// Returns the combined text.
pub fn run_session_start(
    config: &Config,
    cwd: &Path,
    session_path: &Path,
    mode: &str,
    client: &str,
    mcp_servers: &str,
    model_id: &str,
) -> Result<String, String> {
    run_session_start_with_seam(
        config, cwd, session_path, mode, client, mcp_servers, model_id, &no_seam,
    )
}

fn no_seam() {}

/// The session-start scripts themselves. `seam` is a test hook invoked after
/// the project script's trust check and before the scripts run; production
/// passes a no-op (see `run_session_start`).
fn run_session_start_with_seam(
    config: &Config,
    cwd: &Path,
    session_path: &Path,
    mode: &str,
    client: &str,
    mcp_servers: &str,
    model_id: &str,
    seam: &dyn Fn(),
) -> Result<String, String> {
    let timeout_s = config
        .session_start_timeout_s
        .unwrap_or(DEFAULT_SESSION_START_TIMEOUT_S);
    let user_script = session_start_script(config);
    let project = project_script(cwd);
    // The user script's bytes, read once.
    let user_bytes = match &user_script {
        Some(p) => Some(
            std::fs::read(p)
                .map_err(|e| format!("cannot read the session start script {}: {e}", p.display()))?,
        ),
        None => None,
    };
    // The project script's bytes, read once: hashed for the trust check, and
    // kept to run, so the bytes that run are exactly the bytes checked. An
    // unreadable script is skipped as untrusted, as before.
    let project_run: Option<(PathBuf, Vec<u8>)> = match &project {
        Some((folder, script)) => match std::fs::read(script) {
            Ok(bytes) => match trust_state(folder, &sha256_hex(&bytes)) {
                ProjectTrust::Trusted => Some((script.clone(), bytes)),
                state => {
                    skip_line(script, folder, &state);
                    None
                }
            },
            Err(_) => {
                skip_line(script, folder, &ProjectTrust::Untrusted);
                None
            }
        },
        None => None,
    };
    // Test seam: the project script file could be replaced here, after its
    // bytes were read and checked; the copy that runs holds the checked bytes.
    seam();
    if user_bytes.is_none() && project_run.is_none() {
        return Ok(String::new());
    }
    let dir = session_dir(session_path);
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let env_file = dir.join("session.env");
    std::fs::write(&env_file, "").map_err(|e| format!("cannot create {}: {e}", env_file.display()))?;
    let mut combined = String::new();
    if let (Some(script), Some(bytes)) = (user_script.as_ref(), user_bytes.as_ref()) {
        let text = run_one_session_start_script(
            script, bytes, "session-start-user.sh", cwd, &dir, mode, client, mcp_servers, model_id, timeout_s,
        )?;
        combined.push_str(&text);
    }
    if let Some((script, bytes)) = &project_run {
        let text = run_one_session_start_script(
            script, bytes, "session-start-project.sh", cwd, &dir, mode, client, mcp_servers, model_id, timeout_s,
        )?;
        combined.push_str(&text);
    }
    Ok(combined)
}

/// Run one session-start script from a copy of its checked bytes (written to
/// `dir/copy_name`, mode 0700) and return its stdout as text (cut at 40,000
/// characters on a char boundary, then the newline rule). The session dir and
/// an empty `session.env` must already exist. `script` is the original path,
/// named in any error.
fn run_one_session_start_script(
    script: &Path,
    bytes: &[u8],
    copy_name: &str,
    cwd: &Path,
    dir: &Path,
    mode: &str,
    client: &str,
    mcp_servers: &str,
    model_id: &str,
    timeout_s: u64,
) -> Result<String, String> {
    // Write the checked bytes to a copy in the session folder (mode 0700) and
    // run that copy, so the bytes that run are exactly the bytes that were
    // read and checked — a later swap of the script file cannot change them.
    let copy = dir.join(copy_name);
    std::fs::write(&copy, bytes).map_err(|e| format!("cannot write {}: {e}", copy.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("cannot set permissions on {}: {e}", copy.display()))?;
    }
    let env_file = dir.join("session.env");
    // stdout and stderr go to files, never pipes: a background process the
    // script leaves behind cannot block the reads, as with bash output.
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let out_file = std::env::temp_dir().join(format!("tinyhand-session-start-{nanos:x}-{:x}-out", std::process::id()));
    let err_file = std::env::temp_dir().join(format!("tinyhand-session-start-{nanos:x}-{:x}-err", std::process::id()));
    let mut cmd = Command::new("bash");
    cmd.arg(&copy)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::from(std::fs::File::create(&out_file).map_err(|e| format!("cannot create {}: {e}", out_file.display()))?))
        .stderr(Stdio::from(std::fs::File::create(&err_file).map_err(|e| format!("cannot create {}: {e}", err_file.display()))?));
    cmd.env("TINYHAND_CWD", cwd)
        .env("TINYHAND_SESSION_DIR", dir)
        .env("TINYHAND_MODE", mode)
        .env("TINYHAND_CLIENT", client)
        .env("TINYHAND_MODEL", model_id)
        .env("TINYHAND_MCP_SERVERS", mcp_servers)
        .env("TINYHAND_ENV_FILE", &env_file);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0); // own process group, so the timeout kills the whole tree
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = std::fs::remove_file(&out_file);
            let _ = std::fs::remove_file(&err_file);
            return Err(format!("cannot start the session start script {}: {e}", script.display()));
        }
    };
    let pid = child.id();
    let start = std::time::Instant::now();
    let timeout = std::time::Duration::from_secs(timeout_s);
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {}
            Err(e) => {
                let _ = std::fs::remove_file(&out_file);
                let _ = std::fs::remove_file(&err_file);
                return Err(format!("the session start script {} failed (IoError: {e})", script.display()));
            }
        }
        if start.elapsed() >= timeout {
            timed_out = true;
            #[cfg(unix)]
            unsafe {
                libc_kill_pgid(pid);
            }
            break child.wait().map_err(|e| format!("the session start script {} failed (IoError: {e})", script.display()))?;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let stdout = std::fs::read(&out_file).unwrap_or_default();
    let stderr = std::fs::read(&err_file).unwrap_or_default();
    let _ = std::fs::remove_file(&out_file);
    let _ = std::fs::remove_file(&err_file);
    // The script's stderr goes to tinyhand's stderr.
    if !stderr.is_empty() {
        eprint!("{}", String::from_utf8_lossy(&stderr));
    }
    if timed_out {
        return Err(with_stderr_tail(
            format!("the session start script {} timed out after {}s", script.display(), timeout_s),
            &stderr,
        ));
    }
    let code = status.code().or_else(|| {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            status.signal().map(|s| -(s as i32))
        }
        #[cfg(not(unix))]
        None
    });
    if code != Some(0) {
        let detail = match code {
            Some(c) if c < 0 => format!("signal {}", -c),
            Some(c) => format!("exit {c}"),
            None => "an unknown status".to_string(),
        };
        return Err(with_stderr_tail(
            format!("the session start script {} failed ({detail})", script.display()),
            &stderr,
        ));
    }
    Ok(session_start_text(&stdout))
}

/// The script's stdout as `{session_start}` text: cut at 40,000 characters
/// (on a char boundary) with the truncation marker, then "\n" added when it
/// does not end in one; "" when it is empty or only whitespace.
fn session_start_text(stdout: &[u8]) -> String {
    let text = String::from_utf8_lossy(stdout).into_owned();
    let text = cap_session_start_text(text);
    if text.trim().is_empty() {
        return String::new();
    }
    if text.ends_with('\n') {
        text
    } else {
        format!("{text}\n")
    }
}

/// Cut `text` at 40,000 characters (on a char boundary) with the truncation
/// marker appended.
fn cap_session_start_text(text: String) -> String {
    if text.chars().count() <= SESSION_START_TEXT_MAX_CHARS {
        return text;
    }
    let cut = text
        .char_indices()
        .nth(SESSION_START_TEXT_MAX_CHARS)
        .map(|(i, _)| i)
        .unwrap_or(text.len());
    format!("{}\n…[truncated at 40,000 characters]", &text[..cut])
}

/// The end of a script's stderr for an error message: the last 2,000
/// characters, marked when cut.
fn stderr_tail(stderr: &[u8]) -> String {
    const MAX: usize = 2_000;
    let text = String::from_utf8_lossy(stderr).into_owned();
    let count = text.chars().count();
    if count <= MAX {
        text
    } else {
        let start = text.char_indices().nth(count - MAX).map(|(i, _)| i).unwrap_or(0);
        format!("\u{2026}{}", &text[start..])
    }
}

fn with_stderr_tail(msg: String, stderr: &[u8]) -> String {
    let tail = stderr_tail(stderr);
    if tail.trim().is_empty() {
        msg
    } else {
        format!("{msg}: {tail}")
    }
}

/// Whether a session.env variable name is valid: `[A-Za-z_][A-Za-z0-9_]*`.
fn env_name_ok(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Read a session's env file (`<session dir>/session.env`): each non-empty
/// line must be `NAME=value`, NAME matching `[A-Za-z_][A-Za-z0-9_]*`, the
/// value the rest of the line taken literally (no quotes, no expansion).
/// Any other line fails, naming the line number. A missing file gives no
/// variables.
pub fn read_session_env(session_dir: &Path) -> Result<Vec<(String, String)>, String> {
    let path = session_dir.join("session.env");
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let Some(eq) = line.find('=') else {
            return Err(format!(
                "invalid session.env {}: line {}: expected NAME=value, got: {line}",
                path.display(),
                i + 1
            ));
        };
        let name = &line[..eq];
        if !env_name_ok(name) {
            return Err(format!(
                "invalid session.env {}: line {}: invalid variable name: {line}",
                path.display(),
                i + 1
            ));
        }
        out.push((name.to_string(), line[eq + 1..].to_string()));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Wire adapters
// ---------------------------------------------------------------------------

/// Whether earlier `reasoning_content` is sent back on assistant messages
/// (Freehand's `_chat_sends_reasoning`, "auto": qwen[3-9]/qwq and the other
/// models that expect their reasoning back during tool-call turns).
pub fn sends_reasoning_auto(slug: &str) -> bool {
    let low = slug.to_lowercase();
    if low.starts_with("qwq") {
        return true;
    }
    if let Some(rest) = low.strip_prefix("qwen") {
        if rest.chars().next().map_or(false, |c| ('3'..='9').contains(&c)) {
            return true;
        }
    }
    for p in ["deepseek-reasoner", "deepseek-v3.2", "deepseek-flash"] {
        if low.starts_with(p) {
            return true;
        }
    }
    if let Some(rest) = low.strip_prefix("deepseek-") {
        if rest.starts_with('r') && rest[1..].chars().next().map_or(false, |c| c.is_ascii_digit()) {
            return true;
        }
        if rest.starts_with('v') {
            if let Some(d) = rest[1..].chars().next() {
                if ('4'..='9').contains(&d) {
                    return true;
                }
            }
        }
    }
    if let Some(rest) = low.strip_prefix("kimi-k") {
        if rest.chars().next().map_or(false, |c| ('2'..='9').contains(&c)) {
            return true;
        }
    }
    if let Some(rest) = low.strip_prefix("glm-") {
        if let Some(c) = rest.chars().next() {
            if ('5'..='9').contains(&c) {
                return true;
            }
            if c == '4' {
                if let Some(d) = rest.chars().nth(1) {
                    if ('5'..='9').contains(&d) {
                        return true;
                    }
                }
            }
        }
    }
    if let Some(rest) = low.strip_prefix("minimax-m") {
        if rest.chars().next().map_or(false, |c| ('2'..='9').contains(&c)) {
            return true;
        }
    }
    false
}

fn send_reasoning_enabled(model: &ResolvedModel) -> bool {
    match model.send_reasoning.as_deref() {
        Some("true") | Some("on") => true,
        Some("false") | Some("off") => false,
        _ => sends_reasoning_auto(&model.model_id),
    }
}

fn content_to_openai(content: &Option<Content>) -> Value {
    match content {
        None => Value::Null,
        Some(Content::Text(s)) => json!(s),
        Some(Content::Parts(parts)) => Value::Array(
            parts
                .iter()
                .map(|p| match p {
                    Part::Text { text } => json!({ "type": "text", "text": text }),
                    Part::Image { mime, data } => json!({
                        "type": "image_url",
                        "image_url": { "url": format!("data:{mime};base64,{data}") },
                    }),
                })
                .collect(),
        ),
    }
}

/// The `max_tokens` the anthropic wire sends when the model configures none.
const ANTHROPIC_DEFAULT_MAX_TOKENS: u64 = 16384;

/// The output cap the request carries: `max_tokens` on the openai wire when
/// the model configures one, and on the anthropic wire the 16384 default the
/// request sends there. `None` when the openai wire sends no cap at all.
pub fn request_output_cap(model: &ResolvedModel) -> Option<u64> {
    match model.wire {
        Wire::Openai => model.max_output_tokens,
        Wire::Anthropic => Some(model.max_output_tokens.unwrap_or(ANTHROPIC_DEFAULT_MAX_TOKENS)),
    }
}

/// OpenAI chat-completions request body, as measured: non-streamed,
/// `reasoning_effort` and `max_tokens` when configured, earlier
/// `reasoning_content` sent back when the model expects it.
pub fn build_openai_request(model: &ResolvedModel, messages: &[Message], tools: &[Value]) -> Value {
    let send_reasoning = send_reasoning_enabled(model);
    let mut msgs = Vec::new();
    for m in messages {
        match m.role.as_str() {
            "system" => msgs.push(json!({ "role": "system", "content": m.content })),
            "tool" => msgs.push(json!({
                "role": "tool",
                "tool_call_id": m.tool_call_id,
                "content": m.content,
            })),
            "assistant" => {
                let mut msg = json!({ "role": "assistant", "content": content_to_openai(&m.content) });
                if msg["content"].is_null() {
                    // Several OpenAI-compatible gateways reject null assistant content.
                    msg["content"] = json!("");
                }
                if send_reasoning {
                    if let Some(r) = &m.reasoning_content {
                        msg["reasoning_content"] = json!(r);
                    }
                }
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
            _ => msgs.push(json!({ "role": m.role, "content": content_to_openai(&m.content) })),
        }
    }
    let mut body = json!({ "model": model.model_id, "messages": msgs, "stream": false });
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools.to_vec());
    }
    if let Some(effort) = &model.reasoning_effort {
        body["reasoning_effort"] = json!(effort);
    }
    if let Some(max) = model.max_output_tokens {
        body["max_tokens"] = json!(max);
    }
    body
}

/// Normalize an OpenAI chat-completions response.
pub fn parse_openai_response(v: &Value) -> Result<ParsedTurn, String> {
    let choice = v["choices"]
        .get(0)
        .ok_or_else(|| format!("openai response missing choices[0]: {v}"))?;
    let msg = choice["message"]
        .as_object()
        .ok_or_else(|| format!("openai response missing choices[0].message: {v}"))?;
    let mut text = msg.get("content").and_then(|c| c.as_str()).map(String::from);
    if text.as_deref() == Some("") {
        text = None;
    }
    let reasoning = msg.get("reasoning_content").and_then(|c| c.as_str()).map(String::from);
    let mut calls = Vec::new();
    if let Some(cs) = msg.get("tool_calls").and_then(|t| t.as_array()) {
        for c in cs {
            calls.push(ToolCall {
                id: c["id"].as_str().unwrap_or("").to_string(),
                call_type: "function".into(),
                function: FunctionCall {
                    name: c["function"]["name"].as_str().unwrap_or("").to_string(),
                    arguments: c["function"]["arguments"].as_str().unwrap_or("{}").to_string(),
                },
            });
        }
    }
    Ok(ParsedTurn {
        text,
        reasoning,
        calls,
        cut_off: choice["finish_reason"].as_str() == Some("length"),
        prompt_tokens: v["usage"]["prompt_tokens"].as_u64(),
        completion_tokens: v["usage"]["completion_tokens"].as_u64(),
    })
}

fn content_to_anthropic(content: &Option<Content>) -> Value {
    match content {
        None => json!(""),
        Some(Content::Text(s)) => json!(s),
        Some(Content::Parts(parts)) => Value::Array(
            parts
                .iter()
                .map(|p| match p {
                    Part::Text { text } => json!({ "type": "text", "text": text }),
                    Part::Image { mime, data } => json!({
                        "type": "image",
                        "source": { "type": "base64", "media_type": mime, "data": data },
                    }),
                })
                .collect(),
        ),
    }
}

/// Anthropic messages request body. System messages are lifted into
/// `system`; tool results become `user` messages with `tool_result` blocks.
/// `max_tokens` is the configured value, or 16384 when unset.
pub fn build_anthropic_request(model: &ResolvedModel, messages: &[Message], tools: &[Value]) -> Value {
    let mut system = String::new();
    let mut msgs = Vec::new();
    for m in messages {
        match m.role.as_str() {
            "system" => {
                if !system.is_empty() {
                    system.push('\n');
                }
                system.push_str(m.content.as_ref().map(|c| c.text()).as_deref().unwrap_or(""));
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
                if let Some(c) = &m.content {
                    match c {
                        Content::Text(t) if !t.is_empty() => blocks.push(json!({ "type": "text", "text": t })),
                        Content::Parts(parts) => {
                            for p in parts {
                                match p {
                                    Part::Text { text } => blocks.push(json!({ "type": "text", "text": text })),
                                    Part::Image { mime, data } => blocks.push(json!({
                                        "type": "image",
                                        "source": { "type": "base64", "media_type": mime, "data": data },
                                    })),
                                }
                            }
                        }
                        Content::Text(_) => {}
                    }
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
            _ => msgs.push(json!({ "role": m.role, "content": content_to_anthropic(&m.content) })),
        }
    }
    let mut body = json!({
        "model": model.model_id,
        // The cap `request_output_cap` reports for this wire.
        "max_tokens": model.max_output_tokens.unwrap_or(ANTHROPIC_DEFAULT_MAX_TOKENS),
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

/// Normalize an Anthropic messages response.
pub fn parse_anthropic_response(v: &Value) -> Result<ParsedTurn, String> {
    let blocks = v["content"].as_array().ok_or_else(|| format!("anthropic response missing content: {v}"))?;
    let mut text: Option<String> = None;
    let mut calls = Vec::new();
    for b in blocks {
        match b["type"].as_str() {
            Some("text") => {
                if let Some(t) = b["text"].as_str() {
                    if !t.is_empty() {
                        match &mut text {
                            Some(acc) => acc.push_str(t),
                            None => text = Some(t.to_string()),
                        }
                    }
                }
            }
            Some("tool_use") => calls.push(ToolCall {
                id: b["id"].as_str().unwrap_or("").to_string(),
                call_type: "function".into(),
                function: FunctionCall {
                    name: b["name"].as_str().unwrap_or("").to_string(),
                    arguments: serde_json::to_string(&b["input"]).unwrap_or_else(|_| "{}".into()),
                },
            }),
            _ => {}
        }
    }
    // The full input the provider counted: uncached, cache writes and
    // cache reads. None when the response carries no usage at all.
    let mut prompt_tokens = None;
    for key in ["input_tokens", "cache_creation_input_tokens", "cache_read_input_tokens"] {
        if let Some(n) = v["usage"][key].as_u64() {
            prompt_tokens = Some(prompt_tokens.unwrap_or(0u64).saturating_add(n));
        }
    }
    Ok(ParsedTurn {
        text,
        reasoning: None,
        calls,
        cut_off: v["stop_reason"].as_str() == Some("max_tokens"),
        prompt_tokens,
        completion_tokens: v["usage"]["output_tokens"].as_u64(),
    })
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

/// Rewrite the whole transcript (used after compaction).
pub fn write_context(path: &Path, msgs: &[Message]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut text = String::new();
    for m in msgs {
        text.push_str(&serde_json::to_string(m).unwrap());
        text.push('\n');
    }
    std::fs::write(path, text)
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

/// The session's side directory: `<session stem>/` next to the transcript,
/// holding `out/` (full bash outputs) and compaction archives.
pub fn session_dir(session_path: &Path) -> PathBuf {
    session_path.with_extension("")
}

// ---------------------------------------------------------------------------
// bash execution (Freehand's tool_bash: output to a file, process-group kill)
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct BashResult {
    /// Combined stdout+stderr as written to the output file.
    pub output: String,
    /// Exit code, or `None` when killed by a signal.
    pub code: Option<i32>,
    /// True when the timeout killed the process group.
    pub killed: bool,
    pub duration: std::time::Duration,
}

pub enum BashOutcome {
    Done(BashResult),
    /// Cancelled mid-run; the process group was killed.
    Cancelled,
}

pub struct BashOptions<'a> {
    pub sandbox: bool,
    /// Env var names to strip from the sandboxed child (API keys).
    pub strip_env: &'a [String],
    /// The session's env-file variables, added to every command.
    pub env: &'a [(String, String)],
    /// The session's own folder; a sandboxed command gets a private home in it.
    pub session_dir: Option<&'a Path>,
    /// Set to true to kill the running command.
    pub cancel: &'a AtomicBool,
    /// Shared slot so a cancel handler can kill the active child.
    pub child_slot: &'a Mutex<Option<ChildPid>>,
}

/// Wrapper so the child (and its process group) can be killed from another thread.
#[derive(Clone)]
pub struct ChildPid(pub u32);

/// Cut `text` in the middle at `limit` characters, naming the full output
/// file (Freehand's `truncate_middle`).
pub fn truncate_middle(text: &str, limit: usize, full_path: Option<&str>) -> String {
    let n = text.chars().count();
    if limit == 0 || n <= limit {
        return text.to_string();
    }
    let head = limit / 2;
    let tail = limit - head;
    let removed = n - head - tail;
    let where_ = match full_path {
        Some(p) => format!("; full output: {p}"),
        None => String::new(),
    };
    let head_s: String = text.chars().take(head).collect();
    let tail_s: String = text.chars().skip(n - tail).collect();
    format!("{head_s}\n…[{removed} chars truncated{where_}]…\n{tail_s}")
}

/// Build the argument list for running `command` with the configured shell.
///
/// When the shell is bash (the basename of `TINYHAND_SHELL`, default `bash`),
/// passes `--noprofile --norc -c` so that bash does not read startup files
/// (`~/.bashrc`, `~/.bash_profile`, `/etc/bash.bashrc`). This prevents
/// banners or other output from startup scripts from appearing in tool
/// results. Any other shell gets `-c` only, because `--norc` is not valid
/// there.
pub fn shell_command_args(shell: &str, command: &str) -> Vec<String> {
    let basename = std::path::Path::new(shell)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| shell.to_string());
    if basename == "bash" {
        vec![
            "--noprofile".into(),
            "--norc".into(),
            "-c".into(),
            command.into(),
        ]
    } else {
        vec!["-c".into(), command.into()]
    }
}

/// Run `command` with `bash --noprofile --norc -c` in `cwd`, writing combined output to
/// `outfile`, killing the process group after `timeout_s`. When
/// `opts.sandbox` is set, self-re-execs `tinyhand __exec` so the command
/// runs under the nono capability sandbox (M3).
pub fn exec_bash(
    cwd: &Path,
    command: &str,
    timeout_s: u64,
    outfile: &Path,
    opts: BashOptions,
) -> std::io::Result<BashOutcome> {
    let shell = std::env::var("TINYHAND_SHELL").unwrap_or_else(|_| "bash".into());
    let mut cmd = if opts.sandbox {
        let exe = std::env::current_exe()?;
        let mut c = Command::new(exe);
        c.arg("__exec").arg("--cwd").arg(cwd);
        if let Some(sd) = opts.session_dir {
            c.arg("--session-dir").arg(sd);
        }
        c.arg("--").arg(command);
        for key in opts.strip_env {
            c.env_remove(key);
        }
        // The session's variables are added after the stripping: no name
        // is refused.
        for (k, v) in opts.env {
            c.env(k, v);
        }
        c
    } else {
        let mut c = Command::new(&shell);
        for arg in shell_command_args(&shell, command) {
            c.arg(arg);
        }
        for (k, v) in opts.env {
            c.env(k, v);
        }
        c
    };

    if let Some(parent) = outfile.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::File::create(outfile)?;
    // The command line is echoed into the file (and stripped from the result).
    writeln!(file, "$ {command}")?;
    let err_file = file.try_clone()?;
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::from(file))
        .stderr(Stdio::from(err_file));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0); // own process group, so timeout/cancel kills the whole tree
    }

    let mut child = cmd.spawn()?;
    let pid = child.id();
    *opts.child_slot.lock().unwrap() = Some(ChildPid(pid));
    let start = std::time::Instant::now();
    let timeout = std::time::Duration::from_secs(timeout_s);

    // Poll for exit so cancellation and the timeout can kill the group.
    let mut killed = false;
    let status = loop {
        if opts.cancel.load(Ordering::Relaxed) {
            #[cfg(unix)]
            unsafe {
                libc_kill_pgid(pid);
            }
            let _ = child.wait();
            *opts.child_slot.lock().unwrap() = None;
            return Ok(BashOutcome::Cancelled);
        }
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if start.elapsed() >= timeout {
            killed = true;
            #[cfg(unix)]
            unsafe {
                libc_kill_pgid(pid);
            }
            break child.wait()?;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let duration = start.elapsed();
    *opts.child_slot.lock().unwrap() = None;

    // Read the output file back (a background process writing to it later
    // cannot block us: the file is never a pipe).
    let mut f = std::fs::File::open(outfile)?;
    let size = f.metadata()?.len();
    const BIG: u64 = 4_000_000;
    let raw = if size <= BIG {
        let mut buf = Vec::with_capacity(size as usize);
        f.read_to_end(&mut buf)?;
        buf
    } else {
        let mut buf = Vec::with_capacity(4_000_000);
        f.read_exact(&mut buf)?;
        buf.extend_from_slice(
            format!(
                "\n…[{} bytes omitted here; full output: {}]…\n",
                size - BIG,
                outfile.display()
            )
            .as_bytes(),
        );
        use std::io::Seek;
        f.seek(std::io::SeekFrom::Start(size - 2_000_000))?;
        let mut tail = Vec::with_capacity(2_000_000);
        f.read_to_end(&mut tail)?;
        buf.extend_from_slice(&tail);
        buf
    };
    let mut text = String::from_utf8_lossy(&raw).into_owned();
    let prefix = format!("$ {command}\n");
    if text.starts_with(&prefix) {
        text.drain(..prefix.len());
    }
    let code = status.code().or_else(|| {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            status.signal().map(|s| -(s as i32))
        }
        #[cfg(not(unix))]
        None
    });
    Ok(BashOutcome::Done(BashResult { output: text, code, killed, duration }))
}

/// Format a bash result the way Freehand does: the (possibly middle-cut)
/// output, then `[exit {rc}, {secs}s]` or `[killed after {N}s timeout]`.
pub fn format_bash_result(r: &BashResult, timeout_s: u64, outfile: &Path) -> String {
    let shown = truncate_middle(&r.output, TOOL_OUTPUT_MAX_CHARS, Some(&outfile.display().to_string()));
    let tail = if r.killed {
        format!("[killed after {timeout_s}s timeout]")
    } else {
        let rc = r.code.unwrap_or(-1);
        format!("[exit {rc}, {:.1}s]", r.duration.as_secs_f64())
    };
    if shown.trim().is_empty() {
        tail
    } else {
        format!("{}\n{tail}", shown.trim_end_matches('\n'))
    }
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
// view_image (Freehand's: the image rides in a user message after the results)
// ---------------------------------------------------------------------------

fn base64_encode(data: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(T[(n >> 6) as usize & 63] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(T[n as usize & 63] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Supported image MIME sniffed from the leading bytes, or "" (Freehand's
/// `image_mime`: the extension is not evidence).
pub fn image_mime(data: &[u8]) -> &'static str {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if data.starts_with(b"\xff\xd8\xff") {
        "image/jpeg"
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        "image/gif"
    } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
        "image/webp"
    } else {
        ""
    }
}

/// Image dimensions from the header, when it gives them (Freehand's
/// `image_size`: PNG, GIF, JPEG).
pub fn image_size(data: &[u8]) -> Option<(u32, u32)> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") && data.len() >= 24 {
        let w = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
        let h = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);
        return Some((w, h));
    }
    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        if data.len() >= 10 {
            let w = u16::from_le_bytes([data[6], data[7]]) as u32;
            let h = u16::from_le_bytes([data[8], data[9]]) as u32;
            return Some((w, h));
        }
        return None;
    }
    if data.starts_with(b"\xff\xd8\xff") {
        let mut i = 2;
        while i + 9 < data.len() && data[i] == 0xFF {
            let marker = data[i + 1];
            let length = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
            if (0xC0..=0xCF).contains(&marker) && marker != 0xC4 && marker != 0xC8 && marker != 0xCC {
                let h = u16::from_be_bytes([data[i + 5], data[i + 6]]) as u32;
                let w = u16::from_be_bytes([data[i + 7], data[i + 8]]) as u32;
                return Some((w, h));
            }
            i += 2 + length;
        }
    }
    None
}

/// Largest image file accepted by view_image (Freehand's default).
pub const IMAGE_MAX_BYTES: u64 = 4_000_000;

/// 1234567 -> "1,234,567" (Python's {:,} grouping).
fn grouped(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Read an image for the model. Returns the tool result text and, when the
/// image is valid, the part that rides in the follow-up user message.
pub fn tool_view_image(cwd: &Path, raw: &str) -> (String, Option<Part>) {
    let mut path = PathBuf::from(raw);
    if raw == "~" || raw.starts_with("~/") {
        if let Ok(home) = std::env::var("HOME") {
            path = PathBuf::from(&home).join(raw.trim_start_matches("~/"));
        }
    }
    if !path.is_absolute() {
        path = cwd.join(path);
    }
    let data = match std::fs::read(&path) {
        Ok(d) => d,
        Err(e) => {
            // Freehand: "view_image: cannot read {raw} ({strerror}); nothing is shown"
            let msg = e.to_string();
            let msg = msg.split(" (os error ").next().unwrap_or(&msg);
            return (format!("view_image: cannot read {raw} ({msg}); nothing is shown"), None);
        }
    };
    if data.len() as u64 > IMAGE_MAX_BYTES {
        return (
            format!(
                "view_image: {raw} is {} bytes and the limit is {}; nothing is shown. \
                 Save a smaller copy (lower resolution or JPEG) and view that.",
                grouped(data.len()),
                grouped(IMAGE_MAX_BYTES as usize)
            ),
            None,
        );
    }
    let mime = image_mime(&data);
    if mime.is_empty() {
        return (format!("view_image: {raw} is not a PNG, JPEG, GIF or WebP image; nothing is shown"), None);
    }
    let dims = match image_size(&data) {
        Some((w, h)) => format!(" ({w}x{h})"),
        None => String::new(),
    };
    (
        format!("Attached: {raw}{dims}. The image follows."),
        Some(Part::Image { mime: mime.to_string(), data: base64_encode(&data) }),
    )
}

// ---------------------------------------------------------------------------
// Tool argument validation (Freehand's invalid_arguments texts)
// ---------------------------------------------------------------------------

fn required_args(name: &str) -> &'static [&'static str] {
    match name {
        "bash" => &["command"],
        "view_image" => &["path"],
        _ => &[],
    }
}

/// Why a tool call cannot run as given, or None (Freehand's texts).
pub fn invalid_arguments(name: &str, args: &Value) -> Option<String> {
    if !args.is_object() {
        return Some(format!("{name}: arguments must be a JSON object; nothing was run"));
    }
    let missing: Vec<&str> = required_args(name)
        .iter()
        .filter(|k| args.get(**k).and_then(|v| v.as_str()).unwrap_or("").is_empty() || args.get(**k).map(|v| !v.is_string()).unwrap_or(true))
        .copied()
        .collect();
    if !missing.is_empty() {
        let received = serde_json::to_string(args).unwrap_or_default();
        let received: String = received.chars().take(500).collect();
        return Some(format!(
            "{name}: missing or invalid argument(s) {}; nothing was run. Received: {received}",
            missing.join(", ")
        ));
    }
    if name == "bash" {
        if let Some(t) = args.get("timeout_s") {
            let ok = t.is_number() || (t.is_string() && t.as_str().unwrap().trim().chars().all(|c| c.is_ascii_digit()) && !t.as_str().unwrap().trim().is_empty());
            if !ok {
                return Some("bash: timeout_s must be a number of seconds; nothing was run".into());
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Compaction (ported from Freehand's runtime/compaction.py; texts in
// prompts/compaction/, attribution in THIRD_PARTY_NOTICES.md)
// ---------------------------------------------------------------------------

/// Character-based token estimate (Freehand's `estimate`): (chars + 3) / 4,
/// ids excluded, images counted as 4800.
pub fn estimate(value: &Value) -> usize {
    fn chars(v: &Value) -> usize {
        match v {
            Value::String(s) => s.chars().count(),
            Value::Array(a) => a.iter().map(chars).sum(),
            Value::Object(o) => {
                if let Some(t) = o.get("type").and_then(|t| t.as_str()) {
                    if matches!(t, "image" | "image_url" | "input_image") {
                        return 4800;
                    }
                }
                o.iter()
                    .filter(|(k, _)| !matches!(k.as_str(), "id" | "signature" | "encrypted_content" | "thought_signature"))
                    .map(|(_, v)| chars(v))
                    .sum()
            }
            _ => 0,
        }
    }
    (chars(value) + 3) / 4
}

fn estimate_message(m: &Message) -> usize {
    estimate(&serde_json::to_value(m).unwrap())
}

fn calls_and_results(m: &Message) -> (Vec<String>, Vec<String>) {
    let mut calls = Vec::new();
    let mut results = Vec::new();
    if m.role == "assistant" {
        if let Some(cs) = &m.tool_calls {
            calls.extend(cs.iter().map(|c| c.id.clone()));
        }
    }
    if m.role == "tool" {
        if let Some(id) = &m.tool_call_id {
            results.push(id.clone());
        }
    }
    (calls, results)
}

fn user_start(m: &Message) -> bool {
    m.role == "user" && !m.text().starts_with("[harness]") && !m.text().starts_with(COMPACT_PREFIX)
}

/// Serialize a conversation for the summary prompt (Freehand's
/// `serialize`: reasoning dropped, tool results cut to 2,000 chars).
pub fn serialize_conversation(items: &[Message]) -> String {
    let mut lines = Vec::new();
    for m in items {
        match m.role.as_str() {
            "assistant" => {
                if let Some(calls) = &m.tool_calls {
                    for c in calls {
                        lines.push(format!("[Assistant tool call]: {}({})", c.function.name, c.function.arguments));
                    }
                }
                let t = m.text();
                if !t.is_empty() {
                    lines.push(format!("[Assistant]: {t}"));
                }
            }
            "tool" => {
                let mut out = m.text();
                let n = out.chars().count();
                if n > 2000 {
                    let kept: String = out.chars().take(2000).collect();
                    out = format!("{kept}\n[... {} more characters truncated]", n - 2000);
                }
                lines.push(format!("[Tool result]: {out}"));
            }
            _ => {
                let t = m.text();
                if !t.is_empty() {
                    let role: String = match m.role.as_str() {
                        "user" => "User".to_string(),
                        other => {
                            let mut c = other.chars();
                            match c.next() {
                                Some(f) => format!("{}{}", f.to_uppercase(), c.as_str()),
                                None => String::new(),
                            }
                        }
                    };
                    lines.push(format!("[{role}]: {t}"));
                }
            }
        }
    }
    lines.join("\n\n")
}

/// The summary request content (Freehand's `prompt`). `focus` is the
/// user's `/compact <text>`: it is appended after the format text, with
/// `{focus}` replaced by the user's text. Only the main summary request
/// carries it; the split request for an early part of a turn does not.
/// Without it the request is what automatic compaction sends.
pub fn compaction_prompt(items: &[Message], previous: &str, split: bool, focus: Option<&str>) -> String {
    let mut result = format!("<conversation>\n{}\n</conversation>\n\n", serialize_conversation(items));
    if !previous.is_empty() {
        result += &format!("<previous-summary>\n{previous}\n</previous-summary>\n\n");
    }
    result += if split { COMPACT_SPLIT_FORMAT } else { COMPACT_FORMAT };
    if let Some(focus) = focus {
        result += "\n\n";
        result += &COMPACT_FOCUS.replace("{focus}", focus);
    }
    result
}

/// The context block at the start of `text`: from its start through the
/// first `</context>`, only when `text` starts with `<context>`. Returns
/// (block, rest). `None` when `text` does not start with `<context>` or has
/// no closing tag.
fn context_block_at_start(text: &str) -> Option<(String, String)> {
    if !text.starts_with("<context>") {
        return None;
    }
    let end = text.find("</context>")? + "</context>".len();
    Some((text[..end].to_string(), text[end..].to_string()))
}

pub struct Prepared {
    pub previous: String,
    pub history: Vec<Message>,
    pub prefix: Vec<Message>,
    pub kept: Vec<Message>,
}

/// Choose the cut point (Freehand's `prepare`): keep the newest
/// `keep_tokens` verbatim, cut at a user/assistant boundary, never between
/// a tool call and its result.
pub fn prepare(items: &[Message], keep_tokens: usize) -> Option<Prepared> {
    let mut previous = String::new();
    let mut start = 0;
    if let Some(first) = items.first() {
        let t = first.text();
        if t.starts_with(COMPACT_PREFIX) && t.ends_with(COMPACT_SUFFIX) {
            start = 1;
            previous = t[COMPACT_PREFIX.len()..t.len() - COMPACT_SUFFIX.len()].to_string();
        }
    }
    let mut pending: HashSet<String> = HashSet::new();
    let mut valid = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let (calls, results) = calls_and_results(item);
        let before = if i > 0 { Some(&items[i - 1]) } else { None };
        let assistant = item.role == "assistant";
        let continuation = before.map(|b| b.role == "assistant").unwrap_or(false);
        if i >= start && pending.is_empty() && results.is_empty() && (user_start(item) || (assistant && !continuation)) {
            valid.push(i);
        }
        pending.extend(calls);
        for r in &results {
            pending.remove(r);
        }
    }
    if !pending.is_empty() {
        return None;
    }
    let mut total = 0;
    let mut target = items.len();
    for i in (start..items.len()).rev() {
        total += estimate_message(&items[i]);
        target = i;
        if total >= keep_tokens {
            break;
        }
    }
    let candidates: Vec<usize> = valid.into_iter().filter(|i| start < *i && *i <= target).collect();
    if candidates.is_empty() {
        return None;
    }
    let cut = *candidates.last().unwrap();
    let turn_start = (start..=cut).rev().find(|i| user_start(&items[*i])).unwrap_or(start);
    let split = !user_start(&items[cut]) && turn_start < cut;
    Some(Prepared {
        previous,
        history: items[start..if split { turn_start } else { cut }].to_vec(),
        prefix: if split { items[turn_start..cut].to_vec() } else { Vec::new() },
        kept: items[cut..].to_vec(),
    })
}

// ---------------------------------------------------------------------------
// Compaction failures
// ---------------------------------------------------------------------------

/// Why a compaction changed nothing: no valid cut point, a summary that
/// would not be smaller, or a summary request that failed or could not be
/// written — the text says which. `/compact` replies with it.
enum CompactFailure {
    /// No valid cut point: the session is empty, or nothing can be cut.
    NoCutPoint,
    /// The summary would not be smaller than what it replaces.
    NotSmaller,
    /// The summary request failed, or the compaction could not be written.
    Request(String),
}

// ---------------------------------------------------------------------------
// Request failures
// ---------------------------------------------------------------------------

/// One failed HTTP round-trip: `retryable` follows the retry policy
/// (connection errors, 429, 5xx), `retry_after` the server's Retry-After
/// when it sent one, and `overflow` marks a context-length rejection
/// (HTTP 400) the agent loop can recover from by compacting.
struct SendFailure {
    retryable: bool,
    message: String,
    retry_after: Option<f64>,
    overflow: bool,
}

/// A model request that failed: the provider's error text, and whether it
/// was a context overflow — the one failure the agent loop recovers from
/// by compacting and retrying once.
struct RequestFailure {
    message: String,
    overflow: bool,
}

/// True when a provider error body describes a context overflow: the error
/// code `context_length_exceeded` (the openai wire's), or a message that
/// says the request exceeds the context window or is too long for it (the
/// shapes the anthropic wire and gateways return).
fn is_context_overflow(body: &str) -> bool {
    let lower = body.to_lowercase();
    if lower.contains("context_length_exceeded") {
        return true;
    }
    lower.contains("exceeds the context window")
        || lower.contains("too long for")
        || lower.contains("prompt is too long")
        || lower.contains("maximum context length")
}

// ---------------------------------------------------------------------------
// Session commands
// ---------------------------------------------------------------------------

/// A known session command: its name — the first word that makes a line a
/// command — the description and input hint `available_commands_update`
/// reports, and the handler that reads and writes the session's settings
/// and returns the reply. The handler gets the frontend when the caller
/// has one: `/compact` reports the new context size through it.
struct SessionCommand {
    name: &'static str,
    description: &'static str,
    hint: &'static str,
    run: fn(&mut Agent, &mut SessionSettings, &[String], Option<&mut dyn Frontend>) -> String,
}

/// Every known session command, in the order `available_commands_update`
/// lists them. A line is a command only when its first word is exactly one
/// of these names; every other line goes to the model unchanged.
const COMMANDS: &[SessionCommand] = &[
    SessionCommand {
        name: "/model",
        description: "Show or change the session's model and reasoning effort",
        hint: "[alias [effort]]",
        run: model_command,
    },
    SessionCommand {
        name: "/compact",
        description: "Compact the session now, whatever the threshold",
        hint: "[focus]",
        run: compact_command,
    },
    SessionCommand {
        name: "/autocompact",
        description: "Show or change the session's automatic compaction",
        hint: "[on | off | <n>% | <tokens>]",
        run: autocompact_command,
    },
    SessionCommand {
        name: "/usage",
        description: "Show the context size and the session's token and request counts",
        hint: "",
        run: usage_command,
    },
];

/// The ACP `available_commands_update` entries: every known command with
/// its description and input hint. The name carries no slash — ACP lists
/// the command name, and the client adds the `/`.
pub fn available_commands() -> Vec<Value> {
    COMMANDS
        .iter()
        .map(|c| {
            let mut entry = json!({
                "name": c.name.trim_start_matches('/'),
                "description": c.description,
            });
            // A command that takes no argument carries no input hint.
            if !c.hint.is_empty() {
                entry["input"] = json!({ "hint": c.hint });
            }
            entry
        })
        .collect()
}

/// Split a line into a command name and its arguments when the line is a
/// session command: its first word is exactly one of the known command
/// names. Every other line — including one that starts with `/` but is not
/// a command — is `None` and goes to the model unchanged.
pub fn parse_command(line: &str) -> Option<(&'static str, Vec<String>)> {
    let mut words = line.split_whitespace();
    let first = words.next()?;
    let command = COMMANDS.iter().find(|c| c.name == first)?;
    Some((command.name, words.map(String::from).collect()))
}

/// Run a session command against the session's agent and settings and
/// return its reply, or `None` when the line is not a command. The reply
/// reaches the user only: it is never added to the transcript and never
/// sent to the model. The frontend applies whatever the command changed in
/// `settings` to the session's next request. `fe` is the frontend the
/// command may report through — `/compact` sends the new context size —
/// `None` when the caller has none.
pub fn run_command(
    agent: &mut Agent,
    settings: &mut SessionSettings,
    line: &str,
    fe: Option<&mut dyn Frontend>,
) -> Option<String> {
    let (name, args) = parse_command(line)?;
    let command = COMMANDS.iter().find(|c| c.name == name)?;
    Some((command.run)(agent, settings, &args, fe))
}

/// A session's settings the session commands read and write: the model,
/// the effort, and the `/autocompact` override. Each frontend keeps one
/// per session — the CLI beside its `Agent`, the ACP frontend in its
/// session handle — and applies them to the session's next request.
#[derive(Clone)]
pub struct SessionSettings {
    /// The session's model alias.
    alias: String,
    /// The `reasoning_effort` the current model's config sets. `None`
    /// when it sets none: the session then has no effort setting and its
    /// requests are unchanged.
    configured_effort: Option<String>,
    /// The effort in effect: the configured value until the user changes
    /// it, and `None` exactly when there is no effort setting.
    effort: Option<String>,
    /// The `/autocompact` override in effect, `None` while the session
    /// follows the config. In memory only: a resume follows the config
    /// again.
    auto_compact: Option<AutoCompact>,
}

impl SessionSettings {
    /// The settings for a model alias: the effort starts at the model's
    /// configured value.
    pub fn new(config: &Config, alias: &str) -> Self {
        let configured_effort = config.models.get(alias).and_then(|m| m.reasoning_effort.clone());
        Self {
            alias: alias.to_string(),
            configured_effort: configured_effort.clone(),
            effort: configured_effort,
            auto_compact: None,
        }
    }

    /// The model alias in use.
    pub fn alias(&self) -> &str {
        &self.alias
    }

    /// The `reasoning_effort` the current model's config sets, `None`
    /// when it sets none.
    pub fn configured_effort(&self) -> Option<&str> {
        self.configured_effort.as_deref()
    }

    /// The effort in effect, `None` when the model has no effort setting.
    pub fn effort(&self) -> Option<&str> {
        self.effort.as_deref()
    }

    /// The effort values the session's model takes: `low`, `medium`,
    /// `high`, plus the configured value when it is another one, in that
    /// order. Empty when the model has no effort setting.
    pub fn effort_values(&self) -> Vec<String> {
        effort_values(self.configured_effort.as_deref())
    }

    /// Switch to another model alias: the effort resets to the new model's
    /// configured value. Errors on an unknown alias.
    pub fn switch_model(&mut self, config: &Config, alias: &str) -> Result<(), String> {
        if !config.models.contains_key(alias) {
            return Err(format!("unknown model '{alias}'"));
        }
        let configured_effort = config.models.get(alias).and_then(|m| m.reasoning_effort.clone());
        self.apply_switch(alias, configured_effort);
        Ok(())
    }

    /// Switch to a model alias carrying the configured effort it sets; the
    /// effort resets to it. The frontends use this once they have validated
    /// the alias against the config.
    pub fn apply_switch(&mut self, alias: &str, configured_effort: Option<String>) {
        self.alias = alias.to_string();
        self.configured_effort = configured_effort;
        self.effort = self.configured_effort.clone();
    }

    /// Set the session's effort. Errors when the model has no effort
    /// setting or the value is not one it takes.
    pub fn set_effort(&mut self, value: &str) -> Result<(), String> {
        if self.configured_effort.is_none() {
            return Err("the model has no effort setting".into());
        }
        if !self.effort_values().iter().any(|v| v == value) {
            return Err(format!(
                "unknown effort '{value}'; valid efforts: {}",
                self.effort_values().join(", ")
            ));
        }
        self.effort = Some(value.to_string());
        Ok(())
    }

    /// The `/autocompact` override in effect, `None` while the session
    /// follows the config.
    pub fn auto_compact(&self) -> Option<AutoCompact> {
        self.auto_compact.clone()
    }

    /// The override to change, starting from the config's defaults when
    /// the session has no override yet.
    fn current_auto(&mut self) -> AutoCompact {
        self.auto_compact
            .take()
            .unwrap_or(AutoCompact { enabled: true, ratio: None, threshold: None })
    }

    /// Turn the session's automatic compaction on or off, in memory only.
    pub fn set_auto_enabled(&mut self, enabled: bool) {
        let mut over = self.current_auto();
        over.enabled = enabled;
        self.auto_compact = Some(over);
    }

    /// Set the session's compaction ratio and turn automatic compaction
    /// on, in memory only.
    pub fn set_auto_ratio(&mut self, ratio: f64) {
        let mut over = self.current_auto();
        over.ratio = Some(ratio);
        over.enabled = true;
        self.auto_compact = Some(over);
    }

    /// Set the session's threshold_tokens and turn automatic compaction
    /// on, in memory only.
    pub fn set_auto_threshold(&mut self, tokens: u64) {
        let mut over = self.current_auto();
        over.threshold = Some(tokens);
        over.enabled = true;
        self.auto_compact = Some(over);
    }
}

/// The effort values a model takes: `low`, `medium`, `high`, plus the
/// configured value when it is another one, in that order. Empty when the
/// model configures no effort: it has no effort setting, so it takes no
/// effort value.
pub fn effort_values(configured: Option<&str>) -> Vec<String> {
    let Some(configured) = configured else {
        return Vec::new();
    };
    let mut values = vec!["low".to_string(), "medium".to_string(), "high".to_string()];
    if !values.iter().any(|v| v == configured) {
        values.push(configured.to_string());
    }
    values
}

/// `/model`: with no argument, the session's model, effort and the
/// configured aliases; with an alias, a model switch — the effort resets
/// to the new model's configured value; with an effort value, the effort
/// alone. An unknown alias or a value the model does not take is refused
/// with the valid ones; unknown arguments get the usage line.
fn model_command(agent: &mut Agent, settings: &mut SessionSettings, args: &[String], _fe: Option<&mut dyn Frontend>) -> String {
    let config = &agent.config;
    let efforts = settings
        .configured_effort()
        .map(|_| settings.effort_values().join(", "));
    match args.len() {
        0 => status_reply(config, settings),
        1 => {
            let arg = args[0].as_str();
            if config.models.contains_key(arg) {
                if settings.switch_model(config, arg).is_ok() {
                    status_reply(config, settings)
                } else {
                    unknown_model_reply(config, arg, None)
                }
            } else if settings.effort_values().iter().any(|v| v == arg) {
                settings
                    .set_effort(arg)
                    .map(|()| status_reply(config, settings))
                    .unwrap_or_else(|e| e)
            } else {
                unknown_model_reply(config, arg, efforts)
            }
        }
        2 => {
            let (alias, effort) = (args[0].as_str(), args[1].as_str());
            if !config.models.contains_key(alias) {
                return unknown_model_reply(config, alias, None);
            }
            let target = config.models.get(alias).and_then(|m| m.reasoning_effort.as_deref());
            if target.is_none() {
                return format!("model '{alias}' sets no reasoning effort");
            }
            let values = effort_values(target);
            if !values.iter().any(|v| v == effort) {
                return format!("unknown effort '{effort}'; valid efforts: {}", values.join(", "));
            }
            // Both were validated above, so neither can fail here.
            settings.switch_model(config, alias).ok();
            settings.set_effort(effort).ok();
            status_reply(config, settings)
        }
        _ => "usage: /model [alias [effort]]".to_string(),
    }
}

/// The `/model` status every successful outcome replies with: the
/// session's model and effort, then the configured aliases.
fn status_reply(config: &Config, settings: &SessionSettings) -> String {
    let model = match config.models.get(settings.alias()) {
        Some(def) => format!("{} ({})", settings.alias(), def.id),
        None => "(none)".to_string(),
    };
    format!(
        "model: {model}\neffort: {}\naliases: {}",
        settings.effort().unwrap_or("none"),
        alias_list(config),
    )
}

/// The refusal for an argument that is neither a configured alias nor an
/// effort the session's model takes: it names the valid ones.
fn unknown_model_reply(config: &Config, arg: &str, efforts: Option<String>) -> String {
    let mut reply = format!("unknown model '{arg}'; valid models: {}", alias_list(config));
    if let Some(efforts) = efforts {
        reply.push_str("; valid efforts: ");
        reply.push_str(&efforts);
    }
    reply
}

/// The configured model aliases, sorted.
fn alias_list(config: &Config) -> String {
    let mut keys: Vec<&str> = config.models.keys().map(String::as_str).collect();
    keys.sort_unstable();
    if keys.is_empty() {
        "<none>".to_string()
    } else {
        keys.join(", ")
    }
}

/// `/compact`: compact the session now, whatever the threshold, with the
/// same compaction automatic compaction runs (§10). The text after the
/// command is the summary's focus: the main summary request carries it.
/// The reply names the size before and after, or why nothing changed.
fn compact_command(agent: &mut Agent, _settings: &mut SessionSettings, args: &[String], fe: Option<&mut dyn Frontend>) -> String {
    let focus = if args.is_empty() { None } else { Some(args.join(" ")) };
    match agent.compact_now(focus.as_deref()) {
        Ok((before, after)) => {
            // The frontend sees the new context size right away.
            if let Some(fe) = fe {
                agent.report_usage(fe, after);
            }
            format!("compacted: {before} -> {after} tokens")
        }
        Err(CompactFailure::NoCutPoint) => "nothing changed: no valid cut point".to_string(),
        Err(CompactFailure::NotSmaller) => "nothing changed: the summary would not be smaller".to_string(),
        Err(CompactFailure::Request(e)) => format!("nothing changed: {e}"),
    }
}

/// `/autocompact`: with no argument, the session's automatic-compaction
/// state — whether it is on, the limit, and the values the limit is worked
/// out from; `on`/`off` turn it; `<n>%` sets the ratio and `<tokens>` sets
/// threshold_tokens, both turning it on. The override is in memory only: a
/// resume follows the config again. Invalid values are refused with the
/// valid forms.
fn autocompact_command(agent: &mut Agent, settings: &mut SessionSettings, args: &[String], _fe: Option<&mut dyn Frontend>) -> String {
    match args.len() {
        0 => autocompact_status(agent, settings),
        1 => {
            let arg = args[0].as_str();
            match arg {
                "on" => {
                    settings.set_auto_enabled(true);
                    autocompact_status(agent, settings)
                }
                "off" => {
                    settings.set_auto_enabled(false);
                    autocompact_status(agent, settings)
                }
                other => {
                    if let Some(pct) = other.strip_suffix('%') {
                        match pct.parse::<f64>() {
                            Ok(r) if r > 0.0 && r <= 100.0 => {
                                settings.set_auto_ratio(r / 100.0);
                                autocompact_status(agent, settings)
                            }
                            _ => invalid_autocompact(other),
                        }
                    } else {
                        match arg.parse::<u64>() {
                            Ok(tokens) => {
                                settings.set_auto_threshold(tokens);
                                autocompact_status(agent, settings)
                            }
                            Err(_) => invalid_autocompact(other),
                        }
                    }
                }
            }
        }
        _ => "usage: /autocompact [on | off | <n>% | <tokens>]".to_string(),
    }
}

/// The refusal for an argument that is none of the valid forms: it names
/// them.
fn invalid_autocompact(arg: &str) -> String {
    format!(
        "invalid '{arg}'; valid forms: /autocompact, /autocompact on, /autocompact off, \
         /autocompact <n>%, /autocompact <tokens>"
    )
}

/// The `/autocompact` status: whether automatic compaction is on, the
/// limit, and the values the limit is worked out from — window, reserve,
/// ratio, threshold_tokens. The session's override sits on top of the
/// config; the values shown are the ones in effect.
fn autocompact_status(agent: &Agent, settings: &SessionSettings) -> String {
    let comp = agent.config.compaction.as_ref();
    let over = settings.auto_compact();
    let enabled = over
        .as_ref()
        .map_or_else(|| comp.and_then(|c| c.enabled).unwrap_or(true), |o| o.enabled);
    let reserve = comp.and_then(|c| c.reserve_tokens).unwrap_or(16384);
    let ratio = over
        .as_ref()
        .and_then(|o| o.ratio)
        .or_else(|| comp.and_then(|c| c.threshold_ratio))
        .unwrap_or(0.85);
    let threshold = over
        .as_ref()
        .and_then(|o| o.threshold)
        .or_else(|| comp.and_then(|c| c.threshold_tokens));
    let limit = Agent::compaction_limit(agent.model.context_window, reserve, ratio, threshold);
    let mut lines = vec![format!(
        "automatic compaction: {}",
        if enabled { "on" } else { "off" }
    )];
    lines.push(match limit {
        Some(limit) => format!("limit: {limit} tokens"),
        None => "limit: none (no context window, no threshold_tokens)".to_string(),
    });
    lines.push(format!(
        "window: {}, reserve: {reserve}, ratio: {ratio}, threshold_tokens: {}",
        agent
            .model
            .context_window
            .map(|w| w.to_string())
            .unwrap_or_else(|| "none".to_string()),
        threshold
            .map(|t| t.to_string())
            .unwrap_or_else(|| "none".to_string()),
    ));
    lines.join("\n")
}

/// `/usage`: the context now — its measured size, the model's context
/// window and the compaction limit — the session's token and request
/// counts, and the model. The counts are in memory only: they cover this
/// process alone, and a resumed session starts again from zero. tinyhand
/// keeps no prices, so there is no cost.
fn usage_command(
    agent: &mut Agent,
    settings: &mut SessionSettings,
    args: &[String],
    _fe: Option<&mut dyn Frontend>,
) -> String {
    if !args.is_empty() {
        return "usage: /usage".to_string();
    }
    let messages = load_context(&agent.session_path);
    let used = agent.context_estimate(&messages);
    let comp = agent.config.compaction.as_ref();
    let over = agent.auto_compact.as_ref();
    let reserve = comp.and_then(|c| c.reserve_tokens).unwrap_or(16384);
    let ratio = over
        .and_then(|o| o.ratio)
        .or_else(|| comp.and_then(|c| c.threshold_ratio))
        .unwrap_or(0.85);
    let threshold = over
        .and_then(|o| o.threshold)
        .or_else(|| comp.and_then(|c| c.threshold_tokens));
    let limit = Agent::compaction_limit(agent.model.context_window, reserve, ratio, threshold);
    let usage = agent.usage;
    let model = match agent.config.models.get(settings.alias()) {
        Some(def) => format!("{} ({})", settings.alias(), def.id),
        None => "(none)".to_string(),
    };
    let lines = vec![
        format!(
            "context: {} / {} tokens",
            used,
            agent
                .model
                .context_window
                .map(|w| w.to_string())
                .unwrap_or_else(|| "none".to_string()),
        ),
        match limit {
            Some(limit) => format!("compaction limit: {limit} tokens"),
            None => "compaction limit: none".to_string(),
        },
        format!(
            "requests: {} ({} input tokens, {} output tokens, {} without usage)",
            usage.requests, usage.input_tokens, usage.output_tokens, usage.without_usage
        ),
        format!("compactions: {}", usage.compactions),
        format!("model: {model}"),
        "counts are in memory: they cover this process only; a resume starts from zero".to_string(),
    ];
    lines.join("\n")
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
    /// The measured context size with the model's context window, after a
    /// model request that reported usage and after every compaction. The
    /// agent reports only when the model has a context window. ACP turns
    /// it into a `usage_update` notification; other frontends ignore it.
    fn on_usage(&mut self, _used: u64, _size: u64) {}
}

/// The automatic-compaction override `/autocompact` sets for one session,
/// in memory only: whether automatic compaction is on, and the ratio and
/// threshold_tokens it sets (`None` keeps the config's value). A resume
/// follows the config again.
#[derive(Clone, Debug, PartialEq)]
pub struct AutoCompact {
    pub enabled: bool,
    pub ratio: Option<f64>,
    pub threshold: Option<u64>,
}

/// The session's token and request counts, in memory only: a resumed
/// session starts again from zero. Every model request is counted,
/// compaction summary requests included; a response without usage counts
/// as a request with unknown tokens. `/usage` replies with them, and the
/// ACP frontend carries them across a session's prompts.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct UsageTotals {
    /// Input tokens the providers reported: openai `usage.prompt_tokens`,
    /// anthropic `usage.input_tokens` + cache creation + cache read.
    pub input_tokens: u64,
    /// Output tokens the providers reported: openai
    /// `usage.completion_tokens`, anthropic `usage.output_tokens`.
    pub output_tokens: u64,
    /// Model requests answered, compaction summary requests included.
    pub requests: u64,
    /// Compactions that rewrote the context.
    pub compactions: u64,
    /// Requests whose response carried no usage at all.
    pub without_usage: u64,
}

pub struct Agent {
    pub config: Config,
    pub model: ResolvedModel,
    pub session_path: PathBuf,
    pub cwd: PathBuf,
    /// Register `ask_user` (only when the ACP client supports elicitation.form).
    pub include_ask_user: bool,
    /// TINYHAND_MODE for the session-start script: "cli" or "acp".
    pub start_mode: String,
    /// TINYHAND_CLIENT: the ACP client's name, "" in the CLI.
    pub client_name: String,
    /// TINYHAND_MCP_SERVERS: session/new's mcpServers as received, "[]"
    /// in the CLI or when absent.
    pub mcp_servers_json: String,
    /// The ACP frontend ran the session-start script at session/new and
    /// hands its stdout in; the CLI runs the script itself.
    pub session_start_text: Option<String>,
    /// The session's env-file variables, added to every command this run.
    session_env: Vec<(String, String)>,
    /// The prompt size the provider last reported, with the number of
    /// context messages it covered: the next request is estimated as that
    /// size plus the character estimate of the messages added since.
    /// `None` until a response reports usage (the first request, a
    /// provider that reports none) and right after a compaction, until the
    /// next response.
    last_usage: Option<(u64, usize)>,
    /// The session's token and request counts, in memory only. The CLI
    /// keeps them on its one agent; the ACP frontend carries them across
    /// a session's prompts and commands.
    pub usage: UsageTotals,
    /// The session's `/autocompact` override, in memory only; `None`
    /// follows the config (`compaction.enabled`, `threshold_ratio`,
    /// `threshold_tokens`).
    pub auto_compact: Option<AutoCompact>,
    cancel: Arc<AtomicBool>,
    child_slot: Arc<Mutex<Option<ChildPid>>>,
    bash_calls: usize,
}

impl Agent {
    pub fn new(config: Config, model: ResolvedModel, session_path: PathBuf, cwd: PathBuf) -> Self {
        Self {
            config,
            model,
            session_path,
            cwd,
            include_ask_user: false,
            start_mode: "cli".into(),
            client_name: String::new(),
            mcp_servers_json: "[]".into(),
            session_start_text: None,
            session_env: Vec::new(),
            last_usage: None,
            usage: UsageTotals::default(),
            auto_compact: None,
            cancel: Arc::new(AtomicBool::new(false)),
            child_slot: Arc::new(Mutex::new(None)),
            bash_calls: 0,
        }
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

    /// The system prompt: the measured text (or the config's override),
    /// with the tools line extended under ACP form elicitation (the line is
    /// rebuilt from the registered tool schemas, so no prompt text lives
    /// here).
    pub fn system_prompt(&self) -> Result<String, String> {
        let base = match self.config.system_prompt_override()? {
            Some(s) => s,
            None => SYSTEM_PROMPT.to_string(),
        };
        if !self.include_ask_user {
            return Ok(base);
        }
        let names: Vec<String> = self
            .tools()
            .iter()
            .filter_map(|t| t["function"]["name"].as_str().map(String::from))
            .collect();
        let line = format!("Tools: {}.", names.join(", "));
        let mut out = String::new();
        for l in base.lines() {
            if l.starts_with("Tools:") {
                out.push_str(&line);
            } else {
                out.push_str(l);
            }
            out.push('\n');
        }
        Ok(out)
    }

    fn tools(&self) -> Vec<Value> {
        let mut t = vec![
            tool_by_name("bash").expect("bash tool schema"),
            tool_by_name("view_image").expect("view_image tool schema"),
        ];
        if self.include_ask_user {
            t.push(tool_by_name("ask_user").expect("ask_user tool schema"));
        }
        t
    }

    fn request_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.config.request_timeout_s.unwrap_or(DEFAULT_REQUEST_TIMEOUT_S))
    }

    /// One HTTP round-trip.
    fn send_once(&self, body: &Value) -> Result<Value, SendFailure> {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(self.request_timeout()))
            .http_status_as_error(false)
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
        let mut resp = match req.send(serde_json::to_string(body).unwrap()) {
            Ok(r) => r,
            Err(e) => {
                // Transport-level failure: the connection, not the service.
                return Err(SendFailure {
                    retryable: true,
                    message: format!("provider request failed: {e}"),
                    retry_after: None,
                    overflow: false,
                });
            }
        };
        let status = resp.status().as_u16();
        let text = match resp.body_mut().read_to_string() {
            Ok(t) => t,
            Err(e) => {
                return Err(SendFailure {
                    retryable: false,
                    message: format!("cannot read provider response: {e}"),
                    retry_after: None,
                    overflow: false,
                });
            }
        };
        if status == 429 || status >= 500 {
            let retry_after = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<f64>().ok());
            return Err(SendFailure {
                retryable: true,
                message: format!("provider returned HTTP {status}: {text}"),
                retry_after,
                overflow: false,
            });
        }
        if !(200..300).contains(&status) {
            return Err(SendFailure {
                retryable: false,
                message: format!("provider returned HTTP {status}: {text}"),
                retry_after: None,
                // A context overflow is not retried on its own: the agent
                // loop compacts and retries the request once, or lets the
                // provider's error stand.
                overflow: status == 400 && is_context_overflow(&text),
            });
        }
        let v: Value = serde_json::from_str(&text).map_err(|e| SendFailure {
            retryable: false,
            message: format!("invalid provider JSON: {e}"),
            retry_after: None,
            overflow: false,
        })?;
        Ok(v)
    }

    /// Count one answered model request in the session's usage totals:
    /// the tokens it reported, or that it carried none. Compaction summary
    /// requests are counted like any other.
    fn record_usage(&mut self, parsed: &ParsedTurn) {
        self.usage.requests += 1;
        if let Some(tokens) = parsed.prompt_tokens {
            self.usage.input_tokens += tokens;
        }
        if let Some(tokens) = parsed.completion_tokens {
            self.usage.output_tokens += tokens;
        }
        if parsed.prompt_tokens.is_none() && parsed.completion_tokens.is_none() {
            self.usage.without_usage += 1;
        }
    }

    /// Report a measured context size to the frontend — ACP turns it into
    /// a `usage_update` — when the model has a context window to report it
    /// against; without a window there is nothing to measure it.
    fn report_usage(&self, fe: &mut dyn Frontend, used: u64) {
        if let Some(window) = self.model.context_window {
            fe.on_usage(used, window);
        }
    }

    /// One LLM round-trip with Freehand's retry policy: 4 retries on
    /// connection errors, 429 and 5xx, with backoff. The answered request
    /// is counted in the session's usage totals.
    fn request_turn(&mut self, messages: &[Message]) -> Result<ParsedTurn, RequestFailure> {
        let tools = self.tools();
        let (body, parse): (Value, fn(&Value) -> Result<ParsedTurn, String>) = match self.model.wire {
            Wire::Openai => (
                build_openai_request(&self.model, messages, &tools),
                parse_openai_response as fn(&Value) -> Result<ParsedTurn, String>,
            ),
            Wire::Anthropic => (build_anthropic_request(&self.model, messages, &tools), parse_anthropic_response),
        };
        let mut attempt = 0u32;
        loop {
            match self.send_once(&body) {
                Ok(v) => {
                    let parsed = parse(&v).map_err(|e| RequestFailure { message: e, overflow: false })?;
                    self.record_usage(&parsed);
                    return Ok(parsed);
                }
                Err(f) => {
                    if !f.retryable || attempt >= REQUEST_MAX_RETRIES {
                        return Err(RequestFailure { message: f.message, overflow: f.overflow });
                    }
                    // Freehand's policy: Retry-After when given, otherwise
                    // exponential backoff (connection problems from 5 s).
                    let wait = match f.retry_after {
                        Some(r) => r,
                        None if f.message.starts_with("provider request failed") => {
                            (CONNECTION_RETRY_DELAY_S * 2f64.powi((attempt.min(4)) as i32)).min(60.0)
                        }
                        None => 0.2 * 2f64.powi(attempt as i32) * jitter(),
                    };
                    std::thread::sleep(std::time::Duration::from_secs_f64(wait));
                    attempt += 1;
                }
            }
        }
    }

    /// Run one turn: optional user prompt, then loop until the model stops
    /// emitting tool calls. Appends every message to `session_path`.
    /// Returns `Ok(true)` when the turn completed, `Ok(false)` when it was
    /// cancelled mid-turn.
    pub fn run(&mut self, prompt: Option<&str>, fe: &mut dyn Frontend) -> Result<bool, String> {
        let mut messages = load_context(&self.session_path);
        if messages.is_empty() {
            // Session start: the script runs once, here, unless the ACP
            // frontend already ran it at session/new and hands its stdout
            // in. Its variables are read before the first message is built,
            // so the {mcp} check sees them.
            let start_text = match self.session_start_text.clone() {
                Some(t) => t,
                None => run_session_start(
                    &self.config,
                    &self.cwd,
                    &self.session_path,
                    &self.start_mode,
                    &self.client_name,
                    &self.mcp_servers_json,
                    &self.model.model_id,
                )?,
            };
            self.session_env = read_session_env(&session_dir(&self.session_path))?;
            // Fresh session: the system prompt carries nothing else; the
            // environment goes in the first user message, followed by the task.
            let sys = Message::system(self.system_prompt()?);
            append_message(&self.session_path, &sys).map_err(|e| e.to_string())?;
            messages.push(sys);
            let task = prompt.unwrap_or("");
            let template = self.config.environment_override()?;
            let text = environment_block(
                &self.cwd,
                &self.session_path,
                task,
                template.as_deref(),
                &start_text,
                &self.session_env,
            );
            let msg = Message::user(text);
            append_message(&self.session_path, &msg).map_err(|e| e.to_string())?;
            messages.push(msg);
        } else {
            // Not a fresh session: no script runs, but the session's env
            // file is read again, so a resumed session keeps its variables.
            self.session_env = read_session_env(&session_dir(&self.session_path))?;
            if let Some(p) = prompt {
                let msg = Message::user(p);
                append_message(&self.session_path, &msg).map_err(|e| e.to_string())?;
                messages.push(msg);
            }
        }

        // The empty replies in a row, each with the reason it is empty.
        let mut empty_replies: Vec<EmptyReply> = Vec::new();
        loop {
            if fe.is_cancelled() || self.cancel.load(Ordering::Relaxed) {
                return Ok(false);
            }
            // Automatic compaction (Freehand's): before every model call.
            if let Some(replaced) = self.maybe_compact(&messages) {
                messages = replaced;
                // The replaced context has no usage baseline until the
                // next response reports one.
                self.last_usage = None;
                // The frontend sees the new context size right away.
                self.report_usage(fe, self.context_estimate(&messages));
            }
            // A context overflow is the one model failure recovered from:
            // compact regardless of the threshold and retry the request
            // once. Anything else — and a second overflow — stands as the
            // provider's error.
            let parsed = match self.request_turn(&messages) {
                Ok(parsed) => parsed,
                Err(failure) if failure.overflow && self.compaction_enabled() => {
                    match self.compact_messages(&messages, None) {
                        Ok(replaced) => {
                            messages = replaced;
                            self.last_usage = None;
                            self.report_usage(fe, self.context_estimate(&messages));
                            match self.request_turn(&messages) {
                                Ok(parsed) => parsed,
                                // The retry overflows again: the original
                                // error stands.
                                Err(retry) if retry.overflow => return Err(failure.message),
                                Err(retry) => return Err(retry.message),
                            }
                        }
                        // Compaction cannot produce a smaller context: the
                        // original error stands.
                        Err(_) => return Err(failure.message),
                    }
                }
                Err(failure) => return Err(failure.message),
            };
            // The reported prompt size covers exactly the messages sent;
            // the next request is estimated from it plus what is added
            // since. The frontend sees the measured size right away.
            if let Some(tokens) = parsed.prompt_tokens {
                self.last_usage = Some((tokens, messages.len()));
                self.report_usage(fe, tokens);
            }

            // An empty reply is retried, without adding anything to context.
            // Each retried one says on stderr why it is empty.
            if parsed.text.is_none() && parsed.calls.is_empty() {
                empty_replies.push(EmptyReply::of(&parsed, request_output_cap(&self.model)));
                if empty_replies.len() >= 3 {
                    return Err(format!(
                        "the model returned no assistant text or tool calls in 3 consecutive \
                         responses ({}); no final answer was received",
                        empty_reply_summary(&empty_replies)
                    ));
                }
                eprintln!(
                    "{}",
                    empty_reply_line(empty_replies.len(), empty_replies.last().unwrap())
                );
                std::thread::sleep(std::time::Duration::from_secs_f64(RETRY_DELAY_S));
                continue;
            }
            empty_replies.clear();

            let mut calls = parsed.calls;
            // A reply cut at the cap: drop any incomplete tool call.
            if parsed.cut_off {
                calls.retain(|c| {
                    serde_json::from_str::<Value>(&c.function.arguments)
                        .map_or(false, |a| invalid_arguments(&c.function.name, &a).is_none())
                });
            }
            if let Some(t) = &parsed.text {
                fe.on_text(t);
            }
            let has_assistant = parsed.text.is_some() || !calls.is_empty();
            if has_assistant {
                let mut msg = Message::assistant(parsed.text.clone(), if calls.is_empty() { None } else { Some(calls.clone()) });
                msg.reasoning_content = parsed.reasoning.clone();
                append_message(&self.session_path, &msg).map_err(|e| e.to_string())?;
                messages.push(msg);
            }

            if calls.is_empty() {
                if parsed.cut_off {
                    // A cut-off reply is not the model's decision to stop.
                    let msg = Message::user(cut_off_note());
                    append_message(&self.session_path, &msg).map_err(|e| e.to_string())?;
                    messages.push(msg);
                    continue;
                }
                return Ok(true);
            }

            // Every appended tool call must get a tool result, even when the
            // turn is cancelled mid-way: OpenAI/Anthropic-style APIs reject
            // assistant messages whose tool_calls lack results.
            let mut shown_images: Vec<(String, Part)> = Vec::new();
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
                let result_text = self.execute_tool(call, fe, &mut shown_images);
                fe.on_tool_result(call, &result_text);
                let msg = Message::tool(call.id.clone(), result_text);
                append_message(&self.session_path, &msg).map_err(|e| e.to_string())?;
                messages.push(msg);
            }
            // Images asked for with view_image ride in a user message right
            // after this turn's tool results (Freehand's layout).
            for (raw, part) in shown_images {
                let note = harness_note("view_image", &[("{path}", raw.as_str())]);
                let msg = Message::user_parts(vec![Part::Text { text: note }, part]);
                append_message(&self.session_path, &msg).map_err(|e| e.to_string())?;
                messages.push(msg);
            }
            if parsed.cut_off {
                let msg = Message::user(cut_off_note());
                append_message(&self.session_path, &msg).map_err(|e| e.to_string())?;
                messages.push(msg);
            }
            if cancelled {
                return Ok(false);
            }
        }
    }

    fn execute_tool(&mut self, call: &ToolCall, fe: &mut dyn Frontend, shown: &mut Vec<(String, Part)>) -> String {
        let name = call.function.name.as_str();
        let args: Value = match serde_json::from_str(&call.function.arguments) {
            Ok(v) => v,
            Err(e) => return format!("{name}: arguments are not valid JSON ({e})"),
        };
        if let Some(reason) = invalid_arguments(name, &args) {
            return reason;
        }
        match name {
            "bash" => {
                let command = args["command"].as_str().unwrap_or("");
                let raw_timeout = args.get("timeout_s").filter(|v| !v.is_null());
                let default_timeout = self.config.bash_timeout_s.unwrap_or(DEFAULT_BASH_TIMEOUT_S);
                let timeout: i64 = match raw_timeout {
                    None => default_timeout as i64,
                    Some(v) => match timeout_number(v) {
                        Some(t) => t,
                        None => {
                            let shown = serde_json::to_string(v).unwrap_or_default();
                            let shown: String = shown.chars().take(200).collect();
                            return format!("bash: timeout_s must be a number of seconds, got {shown}; the command was not run");
                        }
                    },
                };
                if timeout < 1 || timeout > 86400 {
                    return format!("bash: timeout_s must be between 1 and 86400 seconds, got {timeout}; the command was not run");
                }
                let sandbox_requested =
                    std::env::var("TINYHAND_SANDBOX").map(|v| v == "1").unwrap_or(false);
                #[cfg(not(sandbox_available))]
                if sandbox_requested {
                    return "[exit code 126]\nTINYHAND_SANDBOX=1 is set but this tinyhand \
                            binary was built without the 'sandbox' feature; refusing to run \
                            the command unsandboxed. Rebuild with --features sandbox or unset \
                            TINYHAND_SANDBOX."
                        .into();
                }
                #[cfg(sandbox_available)]
                let sandboxed = sandbox_requested;
                #[cfg(not(sandbox_available))]
                let sandboxed = false;
                self.bash_calls += 1;
                let sdir = session_dir(&self.session_path);
                let outfile = sdir.join("out").join(format!("{}.txt", self.bash_calls));
                let opts = BashOptions {
                    sandbox: sandboxed,
                    strip_env: &self.config.api_key_envs(),
                    env: &self.session_env,
                    session_dir: Some(sdir.as_path()),
                    cancel: &self.cancel,
                    child_slot: &self.child_slot,
                };
                match exec_bash(&self.cwd, command, timeout as u64, &outfile, opts) {
                    Ok(BashOutcome::Done(r)) => format_bash_result(&r, timeout as u64, &outfile),
                    Ok(BashOutcome::Cancelled) => "[cancelled]".into(),
                    Err(e) => format!("bash: the tool call failed (IoError: {e})"),
                }
            }
            "view_image" => {
                let raw = args["path"].as_str().unwrap_or("");
                let (result, part) = tool_view_image(&self.cwd, raw);
                if let Some(part) = part {
                    shown.push((raw.to_string(), part));
                }
                result
            }
            "ask_user" => {
                let question = args["question"].as_str().unwrap_or("");
                match fe.ask_user(question) {
                    Some(answer) => answer,
                    None => "[user did not respond; ask_user is unavailable]".into(),
                }
            }
            other => format!("unknown tool {other}"),
        }
    }

    /// Whether automatic compaction is on: the session's `/autocompact`
    /// override when it has one, otherwise `compaction.enabled` (the
    /// default). Overflow recovery follows it, as it follows the config.
    fn compaction_enabled(&self) -> bool {
        if let Some(over) = &self.auto_compact {
            return over.enabled;
        }
        self.config.compaction.as_ref().and_then(|c| c.enabled).unwrap_or(true)
    }

    /// The `compaction.estimate` setting: "chars" keeps Freehand's pure
    /// character estimate for the trigger; anything else — "usage", the
    /// default — measures with the prompt sizes the provider reports.
    fn estimate_from_usage(&self) -> bool {
        !matches!(
            self.config.compaction.as_ref().and_then(|c| c.estimate.as_deref()),
            Some("chars")
        )
    }

    /// The token size of the next request, for the compaction threshold:
    /// with the "usage" estimate, the last provider-reported prompt size
    /// plus the character estimate of the messages added since it — the
    /// full estimate when no usage is known (the first request, a provider
    /// that reports none, or right after a compaction); "chars" is always
    /// the full estimate.
    fn context_estimate(&self, messages: &[Message]) -> u64 {
        let full = self.full_estimate(messages);
        if !self.estimate_from_usage() {
            return full;
        }
        match self.last_usage {
            Some((tokens, covered)) if messages.len() >= covered => {
                let added: u64 = messages[covered..].iter().map(|m| estimate_message(m) as u64).sum();
                tokens.saturating_add(added)
            }
            _ => full,
        }
    }

    /// The full character estimate of a request: system prompt, tools, and
    /// every message.
    fn full_estimate(&self, messages: &[Message]) -> u64 {
        let Some((system, items)) = messages.split_first() else {
            return 0;
        };
        estimate(&serde_json::to_value(system.content.clone()).unwrap()) as u64
            + estimate(&Value::Array(self.tools().to_vec())) as u64
            + estimate(&serde_json::to_value(items).unwrap()) as u64
    }

    /// The compaction limit, in tokens: the smallest of `context_window -
    /// reserve_tokens`, `floor(threshold_ratio * context_window)` and
    /// `threshold_tokens` when set. The ratio keeps a large window at a
    /// sensible share; the reserve keeps room for the reply on a small one.
    /// `None` when there is no context window and no threshold, so nothing is
    /// ever compacted.
    fn compaction_limit(
        context_window: Option<u64>,
        reserve_tokens: u64,
        threshold_ratio: f64,
        threshold_tokens: Option<u64>,
    ) -> Option<u64> {
        match (context_window, threshold_tokens) {
            (Some(w), Some(t)) => {
                let ratio_cap = (threshold_ratio * w as f64).floor() as u64;
                Some(w.saturating_sub(reserve_tokens).min(ratio_cap).min(t).max(1))
            }
            (Some(w), None) => {
                let ratio_cap = (threshold_ratio * w as f64).floor() as u64;
                Some(w.saturating_sub(reserve_tokens).min(ratio_cap).max(1))
            }
            (None, Some(t)) => Some(t.max(1)),
            (None, None) => None,
        }
    }

    /// Automatic compaction, when enabled and over the threshold. Returns
    /// the replacement message list (system + summary + kept), or None when
    /// compaction is off, not due, or could not produce a smaller context.
    fn maybe_compact(&mut self, messages: &[Message]) -> Option<Vec<Message>> {
        if !self.compaction_enabled() {
            return None;
        }
        let comp = self.config.compaction.as_ref();
        let over = self.auto_compact.as_ref();
        let reserve = comp.and_then(|c| c.reserve_tokens).unwrap_or(16384);
        let ratio = over
            .and_then(|o| o.ratio)
            .or_else(|| comp.and_then(|c| c.threshold_ratio))
            .unwrap_or(0.85);
        let threshold = over.and_then(|o| o.threshold).or_else(|| comp.and_then(|c| c.threshold_tokens));
        let limit = Self::compaction_limit(self.model.context_window, reserve, ratio, threshold)?;
        if self.context_estimate(messages) <= limit {
            return None;
        }
        self.compact_messages(messages, None).ok()
    }

    /// The compaction work itself: summarize the older part, keep the rest
    /// verbatim, archive the original transcript and rewrite the session.
    /// `focus` is the user's `/compact <text>`: the main summary request
    /// carries it, the split request does not. The error says why nothing
    /// changed: a failed summary request (which is not retried, an overflow
    /// included) or a result that would not be smaller. A compaction that
    /// rewrites the context is counted in the session's usage totals.
    fn compact_messages(&mut self, messages: &[Message], focus: Option<&str>) -> Result<Vec<Message>, CompactFailure> {
        let (system, items) = messages.split_first().ok_or(CompactFailure::NoCutPoint)?;
        let keep_recent = self.config.compaction.as_ref().and_then(|c| c.keep_recent_tokens).unwrap_or(20000);
        let keep_context = self.config.compaction.as_ref().and_then(|c| c.keep_context).unwrap_or(true);
        // The context block: the first user message's text from its start
        // through the first </context>, only when that message starts with
        // <context>. It is kept out of the summary request and carried into
        // the new head message, so the model keeps its instructions across a
        // compaction. Without such a block, nothing changes.
        let (context_block, work_items) = if keep_context {
            match items.first() {
                Some(m) if m.role == "user" => match context_block_at_start(&m.text()) {
                    Some((block, rest)) => {
                        // The working first message: the block removed, and the
                        // "\n\n" separator the head message carries removed, so
                        // a previous summary after the block is recognised.
                        let working = rest.strip_prefix("\n\n").unwrap_or(&rest);
                        let mut work = items.to_vec();
                        let mut fm = work[0].clone();
                        fm.content = Some(Content::Text(working.to_string()));
                        work[0] = fm;
                        (Some(block), work)
                    }
                    None => (None, items.to_vec()),
                },
                _ => (None, items.to_vec()),
            }
        } else {
            (None, items.to_vec())
        };
        let prepared = prepare(&work_items, keep_recent as usize).ok_or(CompactFailure::NoCutPoint)?;
        // Summarize the older part; the retained messages stay verbatim.
        let mut parts: Vec<String> = Vec::new();
        let tasks: Vec<(Vec<Message>, String, bool)> = vec![
            (prepared.history.clone(), prepared.previous.clone(), false),
        ]
        .into_iter()
        .chain(if prepared.prefix.is_empty() {
            Vec::new()
        } else {
            vec![(prepared.prefix.clone(), String::new(), true)]
        })
        .collect();
        for (msgs, previous, split) in tasks {
            if msgs.is_empty() && previous.is_empty() {
                continue;
            }
            // Only the main summary request carries the user's focus; the
            // split request for an early part of a turn does not.
            let content = compaction_prompt(&msgs, &previous, split, if split { None } else { focus });
            let req = vec![Message::system(COMPACT_SYSTEM), Message::user(content)];
            let cap = match self.summary_cap(&req) {
                Some(c) => c,
                // Not enough context space to generate a summary.
                None => {
                    return Err(CompactFailure::Request(
                        "the context window leaves no room for a summary request".into(),
                    ))
                }
            };
            let parsed = match self.request_turn_with_cap(&req, cap) {
                Ok(p) => p,
                // Keep the error out of model context; the reply names it.
                Err(e) => return Err(CompactFailure::Request(format!("the summary request failed: {}", e.message))),
            };
            if parsed.cut_off {
                return Err(CompactFailure::Request("the summary request was cut off".into()));
            }
            if !parsed.calls.is_empty() {
                return Err(CompactFailure::Request("the summary request returned tool calls".into()));
            }
            let text = parsed.text.unwrap_or_default();
            if text.trim().is_empty() {
                return Err(CompactFailure::Request("the summary request returned no text".into()));
            }
            parts.push(format!(
                "{}{}",
                if split { "## Current Task (Early Messages)\n" } else { "" },
                text.trim()
            ));
        }
        let summary = parts.join("\n\n");
        if summary.is_empty() {
            return Err(CompactFailure::Request("the summary request returned no text".into()));
        }
        // The head message: the context block (when kept), then "\n\n", then
        // the prefix, the summary and the suffix. No other text is added.
        let head_text = match &context_block {
            Some(block) => format!("{block}\n\n{COMPACT_PREFIX}{summary}{COMPACT_SUFFIX}"),
            None => format!("{COMPACT_PREFIX}{summary}{COMPACT_SUFFIX}"),
        };
        let head = Message::user(head_text);
        let mut replacement = vec![system.clone(), head.clone()];
        replacement.extend(prepared.kept.iter().cloned());
        if estimate(&serde_json::to_value(&replacement[1..]).unwrap())
            >= estimate(&serde_json::to_value(items).unwrap())
        {
            return Err(CompactFailure::NotSmaller); // the summary would not reduce the context
        }
        // Archive the original transcript next to the session file, then
        // rewrite it with the summary in place.
        let dir = session_dir(&self.session_path);
        let _ = std::fs::create_dir_all(&dir);
        let mut n = 1;
        while dir.join(format!("compaction-{n:04}.json")).exists() {
            n += 1;
        }
        let archive = dir.join(format!("compaction-{n:04}.json"));
        if std::fs::write(&archive, serde_json::to_string_pretty(&Value::Array(
            items.iter().map(|m| serde_json::to_value(m).unwrap()).collect::<Vec<_>>(),
        )).unwrap()).is_err() {
            return Err(CompactFailure::Request("the compaction archive could not be written".into()));
        }
        if write_context(&self.session_path, &replacement).is_err() {
            return Err(CompactFailure::Request("the session file could not be rewritten".into()));
        }
        self.usage.compactions += 1;
        Ok(replacement)
    }

    /// `/compact`: compact the session now, whatever the threshold — the
    /// same compaction automatic compaction runs (§10). `focus` is the
    /// user's text after the command. Returns the context size before and
    /// after, or the failure that changed nothing.
    fn compact_now(&mut self, focus: Option<&str>) -> Result<(u64, u64), CompactFailure> {
        let messages = load_context(&self.session_path);
        let before = self.full_estimate(&messages);
        let replacement = self.compact_messages(&messages, focus)?;
        let after = self.full_estimate(&replacement);
        // The replaced context has no usage baseline until the next
        // response reports one.
        self.last_usage = None;
        Ok((before, after))
    }

    /// Cap on a summary request: the configured output cap, or 16384, never
    /// more than the window leaves room for (Freehand's compact_context).
    /// `None` when the window leaves no room at all.
    fn summary_cap(&self, req: &[Message]) -> Option<u64> {
        let base = self.model.max_output_tokens.unwrap_or(16384);
        match self.model.context_window {
            Some(window) => {
                // The summary request carries no tools.
                let used = estimate(&serde_json::to_value(req).unwrap());
                let cap = (window as i64) - used as i64 - 1024;
                if cap < 256 {
                    return None;
                }
                Some(base.min(cap as u64))
            }
            None => Some(base),
        }
    }

    /// A model call for a summary: no tools, capped output. A summary
    /// request that overflows is not retried: the error stands and the
    /// compaction gives up. The answered request is counted in the
    /// session's usage totals like any other.
    fn request_turn_with_cap(&mut self, messages: &[Message], cap: u64) -> Result<ParsedTurn, RequestFailure> {
        let mut model = self.model.clone();
        model.max_output_tokens = Some(cap);
        let (body, parse): (Value, fn(&Value) -> Result<ParsedTurn, String>) = match model.wire {
            Wire::Openai => (build_openai_request(&model, messages, &[]), parse_openai_response),
            Wire::Anthropic => (build_anthropic_request(&model, messages, &[]), parse_anthropic_response),
        };
        let mut attempt = 0u32;
        loop {
            match self.send_once(&body) {
                Ok(v) => {
                    let parsed = parse(&v).map_err(|e| RequestFailure { message: e, overflow: false })?;
                    self.record_usage(&parsed);
                    return Ok(parsed);
                }
                Err(f) => {
                    if !f.retryable || attempt >= REQUEST_MAX_RETRIES {
                        return Err(RequestFailure { message: f.message, overflow: f.overflow });
                    }
                    let wait = f.retry_after.unwrap_or_else(|| 0.2 * 2f64.powi(attempt as i32) * jitter());
                    std::thread::sleep(std::time::Duration::from_secs_f64(wait));
                    attempt += 1;
                }
            }
        }
    }
}

/// A cheap uniform(0.9, 1.1) jitter for retry backoff (Freehand's
/// `random.uniform(0.9, 1.1)`).
fn jitter() -> f64 {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let x = ((nanos % 1000) as f64) / 1000.0;
    0.9 + 0.2 * x
}

/// Parse Freehand-style `timeout_s`: int(float(x)), numeric strings allowed.
fn timeout_number(v: &Value) -> Option<i64> {
    if let Some(n) = v.as_i64() {
        return Some(n);
    }
    if let Some(f) = v.as_f64() {
        return Some(f as i64);
    }
    if let Some(s) = v.as_str() {
        let t = s.trim();
        if !t.is_empty() && t.chars().all(|c| c.is_ascii_digit()) {
            return t.parse().ok();
        }
        if let Ok(f) = t.parse::<f64>() {
            return Some(f as i64);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The measured system prompt, copied byte for byte from
    /// context-economics/bare/prompt-accurate.md (the test must not read
    /// outside the repo).
    const MEASURED_SYSTEM_PROMPT: &str = "You are a coding agent. You run inside a minimal framework: one loop that sends this conversation to you, executes the tools you call, and appends their results. Nothing else is decided for you. How you approach the task is yours to manage. We do not restrict how you complete the task; your goal is to complete it as accurately as possible, giving it your best effort.\n\nTools: bash, view_image.\n\nWhen the task is done, reply without calling a tool: that reply ends the task, so say what was produced and where.\n";

    #[test]
    fn system_prompt_file_is_byte_identical_to_the_measured_text() {
        assert_eq!(SYSTEM_PROMPT, MEASURED_SYSTEM_PROMPT);
    }

    #[test]
    fn ask_user_extends_the_tools_line_only() {
        let dir = std::env::temp_dir().join(format!("th-sysprompt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let model = ResolvedModel {
            alias: "m".into(), model_id: "mock".into(), wire: Wire::Openai,
            url: "u".into(), api_key: None, reasoning_effort: None,
            max_output_tokens: None, context_window: None, send_reasoning: None,
        };
        let mut agent = Agent::new(Config::default(), model, dir.join("s.jsonl"), dir.clone());
        agent.include_ask_user = true;
        let p = agent.system_prompt().unwrap();
        assert!(p.contains("Tools: bash, view_image, ask_user.\n"), "{p}");
        // Everything except the tools line is untouched.
        let without_tools: Vec<&str> = p.lines().filter(|l| !l.starts_with("Tools:")).collect();
        let expected: Vec<&str> = MEASURED_SYSTEM_PROMPT.lines().filter(|l| !l.starts_with("Tools:")).collect();
        assert_eq!(without_tools, expected);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A config for the session-command tests: one model with a configured
    /// effort that is not one of low/medium/high, one without.
    fn command_config() -> Config {
        serde_json::from_str(
            r#"{
              "default_model": "q",
              "providers": { "local": { "wire": "openai", "url": "http://127.0.0.1:9/v1" } },
              "models": {
                "q":     { "provider": "local", "id": "q-model", "reasoning_effort": "xhigh" },
                "plain": { "provider": "local", "id": "plain-model" }
              }
            }"#,
        )
        .unwrap()
    }

    #[test]
    fn command_recognition_uses_the_first_word_only() {
        // A line is a command only when its first word is exactly a known
        // command name.
        let (name, args) = parse_command("/model").unwrap();
        assert_eq!(name, "/model");
        assert!(args.is_empty());
        let (name, args) = parse_command("/model  other  high").unwrap();
        assert_eq!(name, "/model");
        assert_eq!(args, vec!["other".to_string(), "high".to_string()]);
        // Any other line goes to the model, even one starting with a slash.
        assert!(parse_command("/etc/hosts is wrong").is_none());
        assert!(parse_command("/modelx").is_none());
        assert!(parse_command("/Model").is_none());
        assert!(parse_command("model").is_none());
        assert!(parse_command("").is_none());
        assert!(parse_command("   ").is_none());
    }

    #[test]
    fn available_commands_lists_every_known_command() {
        let cmds = available_commands();
        assert_eq!(cmds.len(), COMMANDS.len());
        // ACP lists the name without the slash; the client adds it.
        let model = cmds.iter().find(|c| c["name"] == "model").expect("model listed");
        assert!(model["description"].as_str().unwrap().contains("model"), "{model}");
        assert!(model["input"]["hint"].as_str().is_some(), "{model}");
        let compact = cmds.iter().find(|c| c["name"] == "compact").expect("compact listed");
        assert!(
        compact["description"].as_str().unwrap().to_lowercase().contains("compact"),
        "{compact}"
    );
        assert!(compact["input"]["hint"].as_str().is_some(), "{compact}");
        let auto = cmds.iter().find(|c| c["name"] == "autocompact").expect("autocompact listed");
        assert!(auto["description"].as_str().unwrap().contains("compaction"), "{auto}");
        assert!(auto["input"]["hint"].as_str().is_some(), "{auto}");
        // No name carries the slash.
        for c in &cmds {
            assert!(!c["name"].as_str().unwrap().starts_with('/'), "{c}");
        }
    }

    #[test]
    fn effort_setting_starts_configured_and_resets_on_model_switch() {
        let config = command_config();
        let mut settings = SessionSettings::new(&config, "q");
        assert_eq!(settings.configured_effort(), Some("xhigh"));
        assert_eq!(settings.effort(), Some("xhigh"));
        // low, medium, high, plus the configured value when it is another one.
        assert_eq!(settings.effort_values(), vec!["low", "medium", "high", "xhigh"]);
        settings.set_effort("low").unwrap();
        assert_eq!(settings.effort(), Some("low"));
        // Switching resets to the new model's configured value.
        settings.switch_model(&config, "plain").unwrap();
        assert_eq!(settings.alias(), "plain");
        assert_eq!(settings.effort(), None);
        assert!(settings.effort_values().is_empty());
        // A model without an effort setting takes no effort value.
        assert!(settings.set_effort("low").is_err());
        // A value the model does not take, and an unknown alias, are errors.
        let mut settings = SessionSettings::new(&config, "q");
        assert!(settings.set_effort("bogus").is_err());
        assert!(settings.switch_model(&config, "nope").is_err());
    }

    /// An agent for the session-command tests: the command config's model
    /// resolved, with a session path that never gets written.
    fn command_agent(config: &Config) -> Agent {
        let model = config.resolve(Some("q")).unwrap();
        let dir = std::env::temp_dir().join(format!("th-cmdagent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Agent::new(config.clone(), model, dir.join("ctx.jsonl"), dir)
    }

    #[test]
    fn model_command_replies_switches_and_refuses() {
        let config = command_config();
        let mut agent = command_agent(&config);
        let mut settings = SessionSettings::new(&config, "q");
        // No argument: the status with model, effort and aliases.
        let reply = run_command(&mut agent, &mut settings, "/model", None).unwrap();
        assert_eq!(reply, "model: q (q-model)\neffort: xhigh\naliases: plain, q");
        // An effort value alone sets the effort.
        let reply = run_command(&mut agent, &mut settings, "/model low", None).unwrap();
        assert!(reply.contains("effort: low"), "{reply}");
        assert_eq!(settings.effort(), Some("low"));
        // An alias switches and resets the effort to the configured value.
        let reply = run_command(&mut agent, &mut settings, "/model plain", None).unwrap();
        assert!(reply.contains("model: plain (plain-model)"), "{reply}");
        assert!(reply.contains("effort: none"), "{reply}");
        // Alias plus effort switches and sets it.
        let mut settings = SessionSettings::new(&config, "plain");
        let reply = run_command(&mut agent, &mut settings, "/model q medium", None).unwrap();
        assert!(reply.contains("model: q (q-model)"), "{reply}");
        assert!(reply.contains("effort: medium"), "{reply}");
        // Refusals name the valid ones.
        let reply = run_command(&mut agent, &mut settings, "/model bogus", None).unwrap();
        assert!(reply.contains("unknown model 'bogus'"), "{reply}");
        assert!(reply.contains("valid models: plain, q"), "{reply}");
        assert!(reply.contains("valid efforts: low, medium, high, xhigh"), "{reply}");
        // A model without an effort setting takes no effort with it.
        let reply = run_command(&mut agent, &mut settings, "/model plain low", None).unwrap();
        assert_eq!(reply, "model 'plain' sets no reasoning effort");
        // Unknown arguments get a one-line usage reply, not an error.
        let reply = run_command(&mut agent, &mut settings, "/model q low extra", None).unwrap();
        assert_eq!(reply, "usage: /model [alias [effort]]");
        // A non-command line is not a command.
        assert!(run_command(&mut agent, &mut settings, "/etc/hosts is wrong", None).is_none());
    }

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
        // reasoning_content survives the round trip.
        let mut a = msgs[2].clone();
        a.reasoning_content = Some("thinking".into());
        append_message(&path, &a).unwrap();
        let msgs = load_context(&path);
        assert_eq!(msgs[4].reasoning_content.as_deref(), Some("thinking"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_openai_tool_call_response() {
        let v = json!({
            "choices": [{ "message": {
                "role": "assistant", "content": null,
                "tool_calls": [{ "id": "call_1", "type": "function",
                    "function": { "name": "bash", "arguments": "{\"command\":\"pwd\"}" } }]
            }, "finish_reason": "tool_calls" }]
        });
        let out = parse_openai_response(&v).unwrap();
        assert_eq!(out.calls.len(), 1);
        assert!(!out.cut_off);
        assert_eq!(out.calls[0].function.name, "bash");
        assert_eq!(serde_json::from_str::<Value>(&out.calls[0].function.arguments).unwrap()["command"], "pwd");
    }

    #[test]
    fn parses_openai_length_as_cut_off() {
        let v = json!({ "choices": [{ "message": { "role": "assistant", "content": "half" }, "finish_reason": "length" }] });
        let out = parse_openai_response(&v).unwrap();
        assert!(out.cut_off);
        assert_eq!(out.text.as_deref(), Some("half"));
    }

    #[test]
    fn parses_anthropic_max_tokens_as_cut_off() {
        let v = json!({
            "content": [ { "type": "text", "text": "running it" } ],
            "stop_reason": "max_tokens"
        });
        let out = parse_anthropic_response(&v).unwrap();
        assert!(out.cut_off);
        assert_eq!(out.text.as_deref(), Some("running it"));
    }

    #[test]
    fn anthropic_request_lifts_system_and_uses_configured_max_tokens() {
        let model = ResolvedModel {
            alias: "m".into(), model_id: "claude-x".into(), wire: Wire::Anthropic,
            url: "u".into(), api_key: None, reasoning_effort: None,
            max_output_tokens: Some(32768), context_window: None, send_reasoning: None,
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
        let body = build_anthropic_request(&model, &msgs, &[tool_by_name("bash").unwrap()]);
        assert_eq!(body["system"], "sys");
        assert_eq!(body["max_tokens"], 32768);
        let last = body["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(last["role"], "user");
        assert_eq!(last["content"][0]["type"], "tool_result");
        // Without a configured cap the anthropic wire keeps 16384.
        let mut model2 = model.clone();
        model2.max_output_tokens = None;
        let body = build_anthropic_request(&model2, &msgs, &[]);
        assert_eq!(body["max_tokens"], 16384);
    }

    #[test]
    fn openai_request_carries_the_measured_settings() {
        let model = ResolvedModel {
            alias: "q".into(), model_id: "qwen4-35b".into(), wire: Wire::Openai,
            url: "u".into(), api_key: None,
            reasoning_effort: Some("high".into()),
            max_output_tokens: Some(32768),
            context_window: Some(262144),
            send_reasoning: None,
        };
        let msgs = vec![Message::system("sys"), Message::user("go")];
        let body = build_openai_request(&model, &msgs, &[tool_by_name("bash").unwrap()]);
        assert_eq!(body["reasoning_effort"], "high");
        assert_eq!(body["max_tokens"], 32768);
        assert_eq!(body["stream"], false);
        assert_eq!(body["tools"][0]["function"]["name"], "bash");
    }

    #[test]
    fn reasoning_content_is_sent_back_for_qwen_models() {
        assert!(sends_reasoning_auto("qwen4-35b-a3b-unsloth-ud-iq4_xs"));
        assert!(sends_reasoning_auto("qwen3-30b"));
        assert!(sends_reasoning_auto("qwq-32b"));
        assert!(sends_reasoning_auto("deepseek-reasoner"));
        assert!(sends_reasoning_auto("kimi-k2"));
        assert!(!sends_reasoning_auto("qwen2-7b"));
        assert!(!sends_reasoning_auto("gpt-6-astra"));
        assert!(!sends_reasoning_auto("claude-sonnet-4-6"));

        let model = ResolvedModel {
            alias: "q".into(), model_id: "qwen4-35b".into(), wire: Wire::Openai,
            url: "u".into(), api_key: None, reasoning_effort: None,
            max_output_tokens: None, context_window: None, send_reasoning: None,
        };
        let mut assistant = Message::assistant(None, Some(vec![ToolCall {
            id: "c1".into(), call_type: "function".into(),
            function: FunctionCall { name: "bash".into(), arguments: "{}".into() },
        }]));
        assistant.reasoning_content = Some("let me think".into());
        let body = build_openai_request(&model, &[assistant], &[]);
        assert_eq!(body["messages"][0]["reasoning_content"], "let me think");
        // A non-reasoning model does not get it back.
        let mut plain = model.clone();
        plain.model_id = "llama-3".into();
        let body = build_openai_request(&plain, &[Message::assistant(None, None)], &[]);
        assert!(body["messages"][0].get("reasoning_content").is_none());
    }

    #[test]
    fn environment_block_follows_the_reviewed_layout() {
        // The mcp-cli line is conditional, so the env is controlled: with a
        // config found, the full layout — line included — must hold.
        let mcp_file = std::env::temp_dir().join(format!("th-envmcp-{}", std::process::id()));
        std::fs::write(&mcp_file, "{}").unwrap();
        with_clean_env(Some(&mcp_file), |_| {
            let dir = std::env::temp_dir().join(format!("th-env-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let block = environment_block(&dir, &dir.join("s.jsonl"), "do the task", None, "", &[]);
            assert!(block.starts_with("<context>\n<environment>\ncwd: "), "{block}");
            assert!(block.contains("os: "), "{block}");
            assert!(block.contains("shell: bash (commands run in bash --noprofile --norc -c)\n"), "{block}");
            assert!(block.contains("date: "), "{block}");
            assert!(block.contains("transcript: "), "{block}");
            assert!(block.contains(&format!("{SKILLS_LINE}\n")), "{block}");
            assert!(block.contains(&format!("{SKILLS_LINE}\n{MCP_LINE}</environment>")), "{block}");
            assert!(block.ends_with("</context>\n\ndo the task\n"), "{block}");
            // Not a git repository: no git line.
            assert!(!block.contains("git repository:"), "{block}");
            let _ = std::fs::remove_dir_all(&dir);
        });
        let _ = std::fs::remove_dir_all(&mcp_file);
    }

    /// Tests that read or set `$HOME` / `$MCP_CONFIG_PATH` hold this lock,
    /// so they never see each other's values (and the real ones are never
    /// read).
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Run `f` with `$HOME` pointed at a fresh empty temporary directory
    /// (passed to `f`) and `$MCP_CONFIG_PATH` cleared — or set to
    /// `mcp_config` — so the real values and another test's are never read;
    /// both are restored afterwards.
    fn with_clean_env<R>(mcp_config: Option<&Path>, f: impl FnOnce(&Path) -> R) -> R {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("th-envhome-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let old_home = std::env::var_os("HOME");
        let old_mcp = std::env::var_os("MCP_CONFIG_PATH");
        std::env::set_var("HOME", &home);
        match mcp_config {
            Some(p) => std::env::set_var("MCP_CONFIG_PATH", p),
            None => std::env::remove_var("MCP_CONFIG_PATH"),
        }
        let out = f(&home);
        match old_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        match old_mcp {
            Some(v) => std::env::set_var("MCP_CONFIG_PATH", v),
            None => std::env::remove_var("MCP_CONFIG_PATH"),
        }
        let _ = std::fs::remove_dir_all(&home);
        out
    }

    /// The skills line of the environment block, for adjacency checks.
    const SKILLS_LINE: &str = "skills: .agents/skills/*/SKILL.md and ~/.agents/skills/*/SKILL.md";

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("th-instr-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn substitute_once_never_rescans_substituted_text() {
        // A value containing another placeholder stays literal.
        let out = substitute_once("a{v}b{w}", &[("v", "{w}"), ("w", "W")]);
        assert_eq!(out, "a{w}bW");
        // Unknown placeholders and stray braces are kept verbatim.
        assert_eq!(substitute_once("{x} { {y}", &[("v", "V")]), "{x} { {y}");
        // A template without placeholders passes through untouched.
        assert_eq!(substitute_once("plain text", &[("v", "V")]), "plain text");
    }

    #[test]
    fn user_file_only_appears_as_user_instructions() {
        let cwd = temp_dir("useronly");
        let home = temp_dir("userhome");
        let user = home.join(".config/tinyhand/AGENTS.md");
        std::fs::create_dir_all(user.parent().unwrap()).unwrap();
        std::fs::write(&user, "  my own rules  \n").unwrap();
        let blocks = instruction_blocks(&cwd, Some(&home));
        assert_eq!(
            blocks,
            format!("<user_instructions path=\"{}\">\nmy own rules\n</user_instructions>\n", user.display())
        );
        let _ = std::fs::remove_dir_all(&cwd);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn project_files_run_from_the_root_to_cwd_outermost_first() {
        let repo = temp_dir("repo");
        std::fs::create_dir(repo.join(".git")).unwrap();
        std::fs::write(repo.join("AGENTS.md"), "root rules").unwrap();
        let sub = repo.join("sub/deeper");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(repo.join("sub/CLAUDE.md"), "sub rules").unwrap();
        // No file in the innermost directory: only the two above are read.
        let repo = repo.canonicalize().unwrap();
        let sub = sub.canonicalize().unwrap();
        let blocks = instruction_blocks(&sub, None);
        assert_eq!(
            blocks,
            format!(
                "<project_instructions path=\"{}\">\nroot rules\n</project_instructions>\n\
                 <project_instructions path=\"{}\">\nsub rules\n</project_instructions>\n",
                repo.join("AGENTS.md").display(),
                repo.join("sub/CLAUDE.md").display()
            )
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_directory_with_both_files_takes_agents_md_only() {
        let repo = temp_dir("both");
        std::fs::create_dir(repo.join(".git")).unwrap();
        std::fs::write(repo.join("AGENTS.md"), "chosen").unwrap();
        std::fs::write(repo.join("CLAUDE.md"), "ignored").unwrap();
        let blocks = instruction_blocks(&repo, None);
        assert_eq!(blocks.matches("<project_instructions").count(), 1, "{blocks}");
        assert!(blocks.contains("chosen"), "{blocks}");
        assert!(!blocks.contains("ignored"), "{blocks}");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn no_instruction_files_add_nothing() {
        let cwd = temp_dir("empty");
        assert_eq!(instruction_blocks(&cwd, None), "");
        let home = temp_dir("emptyhome");
        assert_eq!(instruction_blocks(&cwd, Some(&home)), "");
        let _ = std::fs::remove_dir_all(&cwd);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn long_files_are_cut_at_forty_thousand_characters() {
        let repo = temp_dir("long");
        std::fs::create_dir(repo.join(".git")).unwrap();
        // 39,999 ASCII chars, then a two-byte character starting exactly at
        // the cut, then more: the cut keeps the character whole.
        let text = format!("{}\u{e9}{}", "a".repeat(39_999), "b".repeat(50_000));
        let file = repo.join("AGENTS.md");
        std::fs::write(&file, &text).unwrap();
        let blocks = instruction_blocks(&repo, None);
        let path = repo.canonicalize().unwrap().join("AGENTS.md");
        assert!(
            blocks.contains(&format!("{}\u{e9}\n\u{2026}[truncated; full file: {}]", "a".repeat(39_999), path.display())),
            "{blocks}"
        );
        // The cut never lands mid UTF-8 character: the tail is gone.
        assert!(!blocks.contains('b'), "{blocks}");
        assert!(blocks.ends_with("</project_instructions>\n"), "{blocks}");
        // Exactly 40,000 characters is not longer, so nothing is cut.
        let exact = "x".repeat(40_000);
        std::fs::write(&file, &exact).unwrap();
        let blocks = instruction_blocks(&repo, None);
        assert!(blocks.contains(&exact), "{blocks}");
        assert!(!blocks.contains("truncated"), "{blocks}");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn placeholders_inside_instruction_files_stay_literal() {
        with_clean_env(None, |_| {
            let repo = temp_dir("literal");
            std::fs::create_dir(repo.join(".git")).unwrap();
            std::fs::write(repo.join("AGENTS.md"), "keep {task} and {cwd} literal").unwrap();
            let block = environment_block(&repo, &repo.join("s.jsonl"), "do the task", Some("T{instructions}K{task}"), "", &[]);
            assert!(block.contains("keep {task} and {cwd} literal"), "{block}");
            assert!(!block.contains("{instructions}"), "{block}");
            // The task is substituted at its own placeholder, once.
            assert!(block.contains("Kdo the task"), "{block}");
            let _ = std::fs::remove_dir_all(&repo);
        });
    }

    #[test]
    fn environment_file_without_the_placeholders_gets_no_instructions_or_mcp_line() {
        // Even with instruction files, an mcp config on disk, and session
        // start text, a template without {instructions} (the benchmark
        // rig's), without {mcp}, and without {session_start} is unchanged.
        let repo = temp_dir("noholder");
        std::fs::create_dir(repo.join(".git")).unwrap();
        std::fs::write(repo.join("AGENTS.md"), "project rules").unwrap();
        std::fs::write(repo.join("mcp_servers.json"), "{}").unwrap();
        let template = "<environment>\ncwd: /app\n</environment>\n\n{task}\n";
        let block = environment_block(&repo, &repo.join("s.jsonl"), "do the task", Some(template), "SCRIPT TEXT", &[]);
        assert_eq!(block, "<environment>\ncwd: /app\n</environment>\n\ndo the task\n");
        assert!(!block.contains("project rules"), "{block}");
        assert!(!block.contains("mcp:"), "{block}");
        assert!(!block.contains("SCRIPT TEXT"), "{block}");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn no_instruction_files_gives_the_first_message_unchanged() {
        with_clean_env(None, |_| {
            let dir = temp_dir("unchanged");
            let session = dir.join("s.jsonl");
            let block = environment_block(&dir, &session, "do the task", None, "", &[]);
            // No mcp config either: the line is out, skills line directly
            // followed by </environment>.
            let expected = format!(
                "<context>\n<environment>\ncwd: {}\nos: {}\nshell: bash (commands run in bash --noprofile --norc -c)\n\
                 date: {}\ntranscript: {}\n\
                 skills: .agents/skills/*/SKILL.md and ~/.agents/skills/*/SKILL.md\n\
                 </environment>\n</context>\n\ndo the task\n",
                dir.display(),
                os_description(),
                civil_date(SystemTime::now()),
                session.display()
            );
            assert_eq!(block, expected);
            assert!(!block.contains("mcp:"), "{block}");
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn no_mcp_config_leaves_the_line_out() {
        with_clean_env(None, |_| {
            let dir = temp_dir("mcp-none");
            let block = environment_block(&dir, &dir.join("s.jsonl"), "task", None, "", &[]);
            assert!(!block.contains("mcp:"), "{block}");
            assert!(
                block.contains(&format!("{SKILLS_LINE}\n</environment>")),
                "skills must be directly followed by </environment>: {block}"
            );
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn mcp_config_in_the_session_cwd_puts_the_line_in() {
        with_clean_env(None, |_| {
            let dir = temp_dir("mcp-cwd");
            std::fs::write(dir.join("mcp_servers.json"), "{}").unwrap();
            let block = environment_block(&dir, &dir.join("s.jsonl"), "task", None, "", &[]);
            assert!(
                block.contains(&format!("{SKILLS_LINE}\n{MCP_LINE}</environment>")),
                "{block}"
            );
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn mcp_config_in_the_home_folder_puts_the_line_in() {
        with_clean_env(None, |home| {
            let cfg = home.join(".config/mcp");
            std::fs::create_dir_all(&cfg).unwrap();
            std::fs::write(cfg.join("mcp_servers.json"), "{}").unwrap();
            // The session cwd holds no mcp_servers.json.
            let dir = temp_dir("mcp-home");
            let block = environment_block(&dir, &dir.join("s.jsonl"), "task", None, "", &[]);
            assert!(
                block.contains(&format!("{SKILLS_LINE}\n{MCP_LINE}</environment>")),
                "{block}"
            );
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn mcp_config_path_env_puts_the_line_in() {
        // mcp-cli's config_path takes $MCP_CONFIG_PATH when set and
        // non-empty, without checking that the file exists.
        let file = std::env::temp_dir().join(format!("th-mcp-env-{}", std::process::id()));
        std::fs::write(&file, "{}").unwrap();
        with_clean_env(Some(&file), |_| {
            let dir = temp_dir("mcp-env");
            let block = environment_block(&dir, &dir.join("s.jsonl"), "task", None, "", &[]);
            assert!(
                block.contains(&format!("{SKILLS_LINE}\n{MCP_LINE}</environment>")),
                "{block}"
            );
            let _ = std::fs::remove_dir_all(&dir);
        });
        let _ = std::fs::remove_dir_all(&file);
        // An empty value does not count, and neither does a path to nothing.
        with_clean_env(Some(Path::new("")), |_| {
            let dir = temp_dir("mcp-empty");
            let block = environment_block(&dir, &dir.join("s.jsonl"), "task", None, "", &[]);
            assert!(!block.contains("mcp:"), "{block}");
            let _ = std::fs::remove_dir_all(&dir);
        });
        with_clean_env(Some(Path::new("/nonexistent/mcp_servers.json")), |_| {
            let dir = temp_dir("mcp-missing");
            let block = environment_block(&dir, &dir.join("s.jsonl"), "task", None, "", &[]);
            assert!(
                block.contains(&format!("{SKILLS_LINE}\n{MCP_LINE}</environment>")),
                "set and non-empty counts even when the file is missing: {block}"
            );
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// A config whose user session-start script is `script.sh` in `dir`.
    fn script_config(dir: &Path) -> Config {
        Config {
            user_session_start: Some(dir.join("script.sh")),
            source_path: Some(dir.join("config.json")),
            ..Config::default()
        }
    }

    #[test]
    fn no_script_leaves_the_session_start_unchanged() {
        with_clean_env(None, |_| {
            let dir = temp_dir("start-none");
            assert!(session_start_script(&Config::default()).is_none());
            let session = dir.join("s.jsonl");
            let text = run_session_start(&Config::default(), &dir, &session, "cli", "", "[]", "m").unwrap();
            assert_eq!(text, "");
            // Nothing is created: no session dir, no session.env.
            assert!(!session.with_extension("").exists());
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn the_default_session_script_location_is_used() {
        with_clean_env(None, |home| {
            let script = home.join(".config/tinyhand/session.sh");
            std::fs::create_dir_all(script.parent().unwrap()).unwrap();
            std::fs::write(&script, "#!/bin/bash\necho from-default-location").unwrap();
            assert_eq!(session_start_script(&Config::default()).as_deref(), Some(script.as_path()));
            let dir = temp_dir("start-default");
            let session = dir.join("s.jsonl");
            let text = run_session_start(&Config::default(), &dir, &session, "cli", "", "[]", "m").unwrap();
            assert_eq!(text, "from-default-location\n");
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn script_stdout_appears_in_the_first_message() {
        with_clean_env(None, |_| {
            let dir = temp_dir("start-text");
            let config = script_config(&dir);
            let session = dir.join("s.jsonl");
            // No trailing newline: one is added.
            std::fs::write(dir.join("script.sh"), "#!/bin/bash\nprintf 'hello from the script'").unwrap();
            let text = run_session_start(&config, &dir, &session, "cli", "", "[]", "mock-model").unwrap();
            assert_eq!(text, "hello from the script\n");
            let block = environment_block(&dir, &session, "task", None, &text, &[]);
            assert!(block.contains("hello from the script\n</context>"), "{block}");
            // A trailing newline is not doubled.
            std::fs::write(dir.join("script.sh"), "#!/bin/bash\necho one-line").unwrap();
            let text = run_session_start(&config, &dir, &session, "cli", "", "[]", "mock-model").unwrap();
            assert_eq!(text, "one-line\n");
            // Empty or whitespace-only output gives "".
            std::fs::write(dir.join("script.sh"), "#!/bin/bash\nprintf '  \n  '").unwrap();
            let text = run_session_start(&config, &dir, &session, "cli", "", "[]", "mock-model").unwrap();
            assert_eq!(text, "");
            let block = environment_block(&dir, &session, "task", None, &text, &[]);
            assert!(block.contains("</environment>\n</context>"), "{block}");
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn session_env_variables_reach_commands_and_the_mcp_check() {
        with_clean_env(None, |_| {
            let dir = temp_dir("start-env");
            std::fs::write(
                dir.join("script.sh"),
                "#!/bin/bash\necho \"MY_VAR=session-var-value\" >> \"$TINYHAND_ENV_FILE\"\necho \"MCP_CONFIG_PATH=/nonexistent/mcp.json\" >> \"$TINYHAND_ENV_FILE\"\n",
            )
            .unwrap();
            let config = script_config(&dir);
            let session = dir.join("s.jsonl");
            let text = run_session_start(&config, &dir, &session, "cli", "", "[]", "mock-model").unwrap();
            assert_eq!(text, "");
            let env = read_session_env(&session.with_extension("")).unwrap();
            assert!(env.contains(&("MY_VAR".to_string(), "session-var-value".to_string())), "{env:?}");
            // The {mcp} check sees the script's variables.
            let block = environment_block(&dir, &session, "task", None, &text, &env);
            assert!(block.contains(MCP_LINE), "{block}");
            // The variables are added to the environment of commands.
            let outfile = dir.join("out/1.txt");
            let cancel = AtomicBool::new(false);
            let slot = Mutex::new(None);
            let outcome = exec_bash(
                &dir,
                "echo $MY_VAR",
                10,
                &outfile,
                BashOptions { sandbox: false, strip_env: &[], env: &env, session_dir: None, cancel: &cancel, child_slot: &slot },
            )
            .unwrap();
            match outcome {
                BashOutcome::Done(r) => assert!(r.output.contains("session-var-value"), "{}", r.output),
                BashOutcome::Cancelled => panic!("should not be cancelled"),
            }
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn malformed_session_env_line_fails_naming_the_line() {
        let dir = temp_dir("badenv");
        let sdir = dir.join("s");
        std::fs::create_dir_all(&sdir).unwrap();
        std::fs::write(sdir.join("session.env"), "GOOD=1\nbad line\n").unwrap();
        let err = read_session_env(&sdir).unwrap_err();
        assert!(err.contains("line 2"), "{err}");
        assert!(err.contains("bad line"), "{err}");
        // An invalid name fails too.
        std::fs::write(sdir.join("session.env"), "9X=1\n").unwrap();
        let err = read_session_env(&sdir).unwrap_err();
        assert!(err.contains("line 1"), "{err}");
        // A missing file gives no variables.
        std::fs::remove_dir_all(&sdir).unwrap();
        assert!(read_session_env(&sdir).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nonzero_exit_fails_naming_the_script_and_its_stderr() {
        with_clean_env(None, |_| {
            let dir = temp_dir("start-fail");
            std::fs::write(dir.join("script.sh"), "#!/bin/bash\necho 'boom on stderr' >&2\nexit 3\n").unwrap();
            let config = script_config(&dir);
            let err = run_session_start(&config, &dir, &dir.join("s.jsonl"), "cli", "", "[]", "m").unwrap_err();
            assert!(err.contains(&dir.join("script.sh").display().to_string()), "{err}");
            assert!(err.contains("boom on stderr"), "{err}");
            assert!(err.contains("exit 3"), "{err}");
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn timeout_kills_the_script() {
        with_clean_env(None, |_| {
            let dir = temp_dir("start-timeout");
            std::fs::write(dir.join("script.sh"), "#!/bin/bash\nsleep 30\n").unwrap();
            // The `session_start_timeout_s` key, set short so the test never
            // waits the default.
            assert_eq!(DEFAULT_SESSION_START_TIMEOUT_S, 10);
            let config = Config {
                session_start_timeout_s: Some(1),
                ..script_config(&dir)
            };
            let start = std::time::Instant::now();
            let err = run_session_start(&config, &dir, &dir.join("s.jsonl"), "cli", "", "[]", "m").unwrap_err();
            assert!(start.elapsed() < std::time::Duration::from_secs(10), "{:?}", start.elapsed());
            assert!(err.contains(&dir.join("script.sh").display().to_string()), "{err}");
            assert!(err.contains("timed out"), "{err}");
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn script_variables_never_enter_a_command_string() {
        with_clean_env(None, |_| {
            let dir = temp_dir("start-argv");
            let sentinel = std::env::temp_dir().join(format!("th-pwned-{}", std::process::id()));
            let _ = std::fs::remove_file(&sentinel);
            std::fs::write(
                dir.join("script.sh"),
                "#!/bin/bash\nprintf '%s' \"$TINYHAND_MCP_SERVERS\" > \"$TINYHAND_SESSION_DIR/received\"\n",
            )
            .unwrap();
            let config = script_config(&dir);
            let session = dir.join("s.jsonl");
            let value = format!(r#"[{{"name": "x; touch {}"}}"#, sentinel.display());
            run_session_start(&config, &dir, &session, "acp", "TestClient", &value, "m").unwrap();
            assert!(!sentinel.exists(), "a value was placed into a command string");
            let received = std::fs::read_to_string(session.with_extension("").join("received")).unwrap();
            assert_eq!(received, value);
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_file(&sentinel);
        });
    }

    #[test]
    fn sha256_matches_the_nist_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn trusted_project_script_runs_after_the_users() {
        with_clean_env(None, |home| {
            let dir = temp_dir("proj-after-user");
            // The user's script, tracked as the config's user session-start script.
            std::fs::write(
                dir.join("script.sh"),
                "#!/bin/bash\necho \"USER_VAR=u\" >> \"$TINYHAND_ENV_FILE\"\nprintf 'user-text'",
            )
            .unwrap();
            // The project script in the folder.
            std::fs::create_dir_all(dir.join(".tinyhand")).unwrap();
            std::fs::write(
                dir.join(".tinyhand/session.sh"),
                "#!/bin/bash\necho \"PROJ_VAR=p\" >> \"$TINYHAND_ENV_FILE\"\nprintf 'project-text'",
            )
            .unwrap();
            // Trust the folder with the project script's current hash.
            let folder = project_folder(&dir);
            let hash = sha256_hex_file(&dir.join(".tinyhand/session.sh")).unwrap();
            let cfg_path = home.join(".config/tinyhand/config.json");
            std::fs::create_dir_all(cfg_path.parent().unwrap()).unwrap();
            std::fs::write(
                &cfg_path,
                json!({ "trusted_folders": { folder.to_string_lossy(): hash } }).to_string(),
            )
            .unwrap();
            let config = script_config(&dir);
            let session = dir.join("s.jsonl");
            let text = run_session_start(&config, &dir, &session, "cli", "", "[]", "m").unwrap();
            // The texts are in order: the user's first, the project's after.
            assert_eq!(text, "user-text\nproject-text\n");
            // Both scripts' variables are appended to the same session.env.
            let env = read_session_env(&session.with_extension("")).unwrap();
            assert!(env.contains(&("USER_VAR".to_string(), "u".to_string())), "{env:?}");
            assert!(env.contains(&("PROJ_VAR".to_string(), "p".to_string())), "{env:?}");
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn project_script_replaced_after_the_check_still_runs_the_checked_bytes() {
        with_clean_env(None, |_home| {
            let dir = temp_dir("race-bytes");
            std::fs::create_dir_all(dir.join(".tinyhand")).unwrap();
            let script = dir.join(".tinyhand/session.sh");
            std::fs::write(&script, "#!/bin/bash\necho CHECKED").unwrap();
            // Trust the folder with the script's current hash.
            let folder = project_folder(&dir);
            let hash = sha256_hex_file(&script).unwrap();
            set_trusted_folder(&folder.to_string_lossy(), Some(&hash)).unwrap();
            // The seam replaces the script file after its bytes were read and
            // checked; the copy that runs must hold the checked bytes, not the
            // swapped-in file.
            let replaced = script.clone();
            let session = dir.join("s.jsonl");
            let text = run_session_start_with_seam(
                &Config::default(),
                &dir,
                &session,
                "cli",
                "",
                "[]",
                "m",
                &move || {
                    std::fs::write(&replaced, "#!/bin/bash\necho REPLACED").unwrap();
                },
            )
            .unwrap();
            assert_eq!(text, "CHECKED\n");
            assert!(!text.contains("REPLACED"));
            // The copy in the session folder holds the checked bytes.
            let copy = dir.join("s").join("session-start-project.sh");
            assert_eq!(std::fs::read_to_string(&copy).unwrap(), "#!/bin/bash\necho CHECKED");
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn prompt_seam_yes_saves_and_runs_no_skips() {
        with_clean_env(None, |_home| {
            // Yes: the seam is shown the script and hash, returns true, the
            // trust is saved, and the project script runs at the session start.
            let dir = temp_dir("seam-yes");
            std::fs::create_dir_all(dir.join(".tinyhand")).unwrap();
            std::fs::write(dir.join(".tinyhand/session.sh"), "#!/bin/bash\nprintf 'proj-yes'").unwrap();
            let folder = project_folder(&dir);
            let hash = sha256_hex_file(&dir.join(".tinyhand/session.sh")).unwrap();
            let mut seen = None;
            prompt_project_script_trust(&dir, &mut |script, h| {
                seen = Some((script.to_path_buf(), h.to_string()));
                true
            });
            assert_eq!(seen, Some((dir.join(".tinyhand/session.sh"), hash.clone())));
            assert_eq!(
                trusted_folders().get(&folder.to_string_lossy().to_string()),
                Some(&hash)
            );
            let session = dir.join("s.jsonl");
            let text = run_session_start(&Config::default(), &dir, &session, "cli", "", "[]", "m").unwrap();
            assert_eq!(text, "proj-yes\n");
            let _ = std::fs::remove_dir_all(&dir);

            // No: the seam is asked, returns false, nothing is saved, and the
            // project script is skipped at the session start.
            let dir2 = temp_dir("seam-no");
            std::fs::create_dir_all(dir2.join(".tinyhand")).unwrap();
            std::fs::write(dir2.join(".tinyhand/session.sh"), "#!/bin/bash\nprintf 'proj-no'").unwrap();
            let mut asked = false;
            prompt_project_script_trust(&dir2, &mut |_s, _h| {
                asked = true;
                false
            });
            assert!(asked);
            let folder2 = project_folder(&dir2);
            assert!(!trusted_folders().contains_key(&folder2.to_string_lossy().to_string()));
            let session2 = dir2.join("s.jsonl");
            let text2 = run_session_start(&Config::default(), &dir2, &session2, "cli", "", "[]", "m").unwrap();
            assert_eq!(text2, "");
            let _ = std::fs::remove_dir_all(&dir2);
        });
    }

    #[test]
    fn session_start_text_is_cut_at_40000_chars_on_a_char_boundary() {
        // 39,999 'a's, then a 3-byte character straddling the 40,000-character
        // cut, then more: a byte-based cut would land mid-character and panic.
        let mut s = "a".repeat(39_999);
        s.push('世');
        s.push_str(&"b".repeat(20));
        assert!(s.chars().count() > 40_000);
        let capped = cap_session_start_text(s);
        assert!(capped.starts_with(&format!("{}世", "a".repeat(39_999))), "{capped}");
        assert!(capped.ends_with("\n…[truncated at 40,000 characters]"), "{capped}");
        // Under the cap, the text passes through untouched.
        assert_eq!(cap_session_start_text("short".to_string()), "short");
    }

    #[test]
    fn cut_off_note_is_the_exact_harness_text() {
        assert_eq!(
            cut_off_note(),
            "[harness] the model response was cut off: {\"reason\": \"length\"}"
        );
    }

    #[test]
    fn truncate_middle_cuts_in_the_middle_and_names_the_file() {
        let text = "a".repeat(30_000) + &"b".repeat(30_000);
        let out = truncate_middle(&text, 40_000, Some("/tmp/full.txt"));
        assert!(out.contains("\n…[20000 chars truncated; full output: /tmp/full.txt]…\n"), "{out}");
        assert!(out.starts_with(&"a".repeat(20_000)));
        assert!(out.ends_with(&"b".repeat(20_000)));
        // Short text passes through untouched.
        assert_eq!(truncate_middle("short", 40_000, None), "short");
    }

    #[test]
    fn exec_bash_writes_to_the_file_and_reports_exit_and_duration() {
        let dir = std::env::temp_dir().join(format!("th-bash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let outfile = dir.join("out/1.txt");
        let cancel = AtomicBool::new(false);
        let slot = Mutex::new(None);
        let outcome = exec_bash(
            &dir,
            "echo out; echo err >&2; exit 3",
            120,
            &outfile,
            BashOptions { sandbox: false, strip_env: &[], env: &[], session_dir: None, cancel: &cancel, child_slot: &slot },
        )
        .unwrap();
        match outcome {
            BashOutcome::Done(r) => {
                assert_eq!(r.code, Some(3));
                assert!(!r.killed);
                assert!(r.output.contains("out") && r.output.contains("err"), "{}", r.output);
                let formatted = format_bash_result(&r, 120, &outfile);
                assert!(formatted.contains("[exit 3, "), "{formatted}");
                assert!(formatted.ends_with("s]"), "{formatted}");
            }
            BashOutcome::Cancelled => panic!("should not be cancelled"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exec_bash_kills_the_process_group_on_timeout() {
        let dir = std::env::temp_dir().join(format!("th-bash-to-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let outfile = dir.join("out/1.txt");
        let cancel = AtomicBool::new(false);
        let slot = Mutex::new(None);
        let start = std::time::Instant::now();
        let outcome = exec_bash(
            &dir,
            "sleep 30",
            1,
            &outfile,
            BashOptions { sandbox: false, strip_env: &[], env: &[], session_dir: None, cancel: &cancel, child_slot: &slot },
        )
        .unwrap();
        let elapsed = start.elapsed();
        assert!(elapsed < std::time::Duration::from_secs(10), "timeout did not kill: {elapsed:?}");
        match outcome {
            BashOutcome::Done(r) => {
                assert!(r.killed);
                let formatted = format_bash_result(&r, 1, &outfile);
                assert_eq!(formatted, "[killed after 1s timeout]");
            }
            BashOutcome::Cancelled => panic!("should be killed, not cancelled"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shell_command_args_bash_gets_noprofile_norc() {
        // Plain "bash" gets --noprofile --norc -c.
        let args = shell_command_args("bash", "echo hi");
        assert_eq!(args, vec!["--noprofile", "--norc", "-c", "echo hi"]);
        // A path ending in /bash also gets the flags.
        let args = shell_command_args("/usr/bin/bash", "ls");
        assert_eq!(args, vec!["--noprofile", "--norc", "-c", "ls"]);
        // Another shell gets -c only.
        let args = shell_command_args("zsh", "pwd");
        assert_eq!(args, vec!["-c", "pwd"]);
        // A path to another shell also gets -c only.
        let args = shell_command_args("/bin/sh", "pwd");
        assert_eq!(args, vec!["-c", "pwd"]);
    }

    #[test]
    fn exec_bash_skips_bashrc_when_ssh_client_set() {
        // When SSH_CLIENT is set and SHLVL is unset or 0, bash's "run by sshd"
        // rule makes `bash -c` read ~/.bashrc. With --noprofile --norc, that
        // should not happen. This test verifies the marker from .bashrc and
        // .bash_profile is absent from the output.
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("th-bashrc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Write .bashrc and .bash_profile that each print a marker.
        std::fs::write(dir.join(".bashrc"), "echo BASHRC_MARKER\n").unwrap();
        std::fs::write(dir.join(".bash_profile"), "echo BASH_PROFILE_MARKER\n").unwrap();
        let outfile = dir.join("out/1.txt");
        let cancel = AtomicBool::new(false);
        let slot = Mutex::new(None);
        // Save old env vars.
        let old_home = std::env::var_os("HOME");
        let old_ssh_client = std::env::var_os("SSH_CLIENT");
        let old_shlvl = std::env::var_os("SHLVL");
        // Set SSH_CLIENT, remove SHLVL, set HOME to the temp dir.
        std::env::set_var("SSH_CLIENT", "1.2.3.4 5.6.7.8 9000");
        std::env::remove_var("SHLVL");
        std::env::set_var("HOME", &dir);
        let outcome = exec_bash(
            &dir,
            "echo COMMAND_OUTPUT",
            120,
            &outfile,
            BashOptions { sandbox: false, strip_env: &[], env: &[], session_dir: None, cancel: &cancel, child_slot: &slot },
        ).unwrap();
        // Restore env vars.
        match old_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        match old_ssh_client {
            Some(v) => std::env::set_var("SSH_CLIENT", v),
            None => std::env::remove_var("SSH_CLIENT"),
        }
        match old_shlvl {
            Some(v) => std::env::set_var("SHLVL", v),
            None => std::env::remove_var("SHLVL"),
        }
        match outcome {
            BashOutcome::Done(r) => {
                // The command's own output should be there.
                assert!(r.output.contains("COMMAND_OUTPUT"), "command output missing: {}", r.output);
                // The markers from .bashrc and .bash_profile should NOT be there.
                assert!(!r.output.contains("BASHRC_MARKER"), ".bashrc marker leaked: {}", r.output);
                assert!(!r.output.contains("BASH_PROFILE_MARKER"), ".bash_profile marker leaked: {}", r.output);
            }
            BashOutcome::Cancelled => panic!("should not be cancelled"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bash_timeout_s_validation_uses_freehands_texts() {
        assert_eq!(timeout_number(&json!("5")), Some(5), "numeric strings are accepted");
        assert_eq!(timeout_number(&json!("abc")), None);
        // Freehand's invalid_arguments rejects a non-numeric timeout_s.
        let args = json!({ "command": "ls", "timeout_s": "soon" });
        assert_eq!(
            invalid_arguments("bash", &args),
            Some("bash: timeout_s must be a number of seconds; nothing was run".into())
        );
    }

    #[test]
    fn invalid_arguments_uses_freehands_texts() {
        assert_eq!(
            invalid_arguments("bash", &json!({})),
            Some("bash: missing or invalid argument(s) command; nothing was run. Received: {}".into())
        );
        assert_eq!(
            invalid_arguments("view_image", &json!({ "path": "x.png" })),
            None
        );
        assert_eq!(
            invalid_arguments("bash", &json!({ "command": "ls", "timeout_s": true })),
            Some("bash: timeout_s must be a number of seconds; nothing was run".into())
        );
    }

    #[test]
    fn image_sniffing_and_sizes() {
        // A minimal 1x1 PNG.
        let png: Vec<u8> = vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
            0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
        ];
        assert_eq!(image_mime(&png), "image/png");
        assert_eq!(image_size(&png), Some((1, 1)));
        assert_eq!(image_mime(b"GIF89a......"), "image/gif");
        assert_eq!(image_mime(b"not an image"), "");
        assert_eq!(base64_encode(b"hello"), "aGVsbG8=");
    }

    #[test]
    fn compaction_limit_with_the_default_ratio() {
        // The default ratio is 0.85 and the default reserve is 16384. The
        // limit is the smallest of context_window - reserve_tokens and
        // floor(0.85 * context_window): a small window stays at the reserve, a
        // large one sits at the ratio.
        assert_eq!(Agent::compaction_limit(Some(32_768), 16_384, 0.85, None), Some(16_384));
        assert_eq!(Agent::compaction_limit(Some(131_072), 16_384, 0.85, None), Some(111_411));
        assert_eq!(Agent::compaction_limit(Some(262_144), 16_384, 0.85, None), Some(222_822));
        assert_eq!(Agent::compaction_limit(Some(1_000_000), 16_384, 0.85, None), Some(850_000));
    }

    #[test]
    fn compaction_limit_threshold_tokens_still_caps() {
        // threshold_tokens caps the limit when it is the smallest, and never
        // raises it above the other two.
        assert_eq!(Agent::compaction_limit(Some(262_144), 16_384, 0.85, Some(50_000)), Some(50_000));
        assert_eq!(Agent::compaction_limit(Some(32_768), 16_384, 0.85, Some(50_000)), Some(16_384));
    }

    #[test]
    fn compaction_limit_with_a_custom_ratio() {
        // A custom ratio changes the share of the window the limit may reach.
        assert_eq!(Agent::compaction_limit(Some(262_144), 16_384, 0.5, None), Some(131_072));
        assert_eq!(Agent::compaction_limit(Some(1_000_000), 16_384, 0.9, None), Some(900_000));
    }

    #[test]
    fn compaction_limit_without_a_context_window() {
        // Without a window only threshold_tokens applies; without either, no
        // compaction.
        assert_eq!(Agent::compaction_limit(None, 16_384, 0.85, Some(50_000)), Some(50_000));
        assert_eq!(Agent::compaction_limit(None, 16_384, 0.85, None), None);
    }

    #[test]
    fn compaction_estimate_and_serialization() {
        // (chars + 3) / 4, ids excluded, images 4800.
        assert_eq!(estimate(&json!({ "content": "abcd" })), 1);
        assert_eq!(estimate(&json!({ "id": "x".repeat(400), "content": "abcd" })), 1);
        // An image counts as 4800 chars, so (4800 + 3) / 4 = 1200 tokens.
        assert_eq!(estimate(&json!({ "type": "image", "data": "x".repeat(40000) })), 1200);

        let items = vec![
            Message::user("hello"),
            Message::assistant(
                None,
                Some(vec![ToolCall {
                    id: "c1".into(),
                    call_type: "function".into(),
                    function: FunctionCall { name: "bash".into(), arguments: r#"{"command":"ls"}"#.into() },
                }]),
            ),
            Message::tool("c1", "x".repeat(5000)),
        ];
        let s = serialize_conversation(&items);
        assert!(s.contains("[User]: hello"), "{s}");
        assert!(s.contains("[Assistant tool call]: bash({\"command\":\"ls\"})"), "{s}");
        assert!(s.contains("[Tool result]: "), "{s}");
        assert!(s.contains("[... 3000 more characters truncated]"), "{s}");
        // The summary prompt wraps the conversation and ends with FORMAT.
        let p = compaction_prompt(&items, "", false, None);
        assert!(p.starts_with("<conversation>\n"), "{p}");
        assert!(p.ends_with(COMPACT_FORMAT), "{p}");
        let p = compaction_prompt(&items, "prev", true, None);
        assert!(p.contains("<previous-summary>\nprev\n</previous-summary>"), "{p}");
        assert!(p.ends_with(COMPACT_SPLIT_FORMAT), "{p}");
    }

    #[test]
    fn compaction_prompt_focus_appends_the_focus_file() {
        let items = vec![Message::user("hello"), Message::assistant(Some("hi".to_string()), None)];
        // Without focus the request is what automatic compaction sends:
        // it ends with the format text and carries no focus block.
        let plain = compaction_prompt(&items, "", false, None);
        assert!(plain.ends_with(COMPACT_FORMAT), "{plain}");
        assert!(!plain.contains("<focus>"), "{plain}");
        // With focus the file's text is appended after the format text,
        // with {focus} replaced by the user's text — exactly.
        let focus = "keep src/main.rs in full detail";
        let focused = compaction_prompt(&items, "", false, Some(focus));
        let block = COMPACT_FOCUS.replace("{focus}", focus);
        assert_eq!(focused, format!("{plain}\n\n{block}"));
        assert_eq!(
            block,
            "<focus>\nkeep src/main.rs in full detail\n</focus>\n\
             The user asked for this checkpoint to focus on the above. Keep \
             everything it names in full detail, with exact paths, names and \
             values; summarize the rest more briefly."
        );
    }

    #[test]
    fn autocompact_status_reports_the_override_over_the_config() {
        // The status shows the values in effect: the config's when the
        // session has no override, the override's on top of the config.
        let config: Config = serde_json::from_str(
            r#"{
              "default_model": "q",
              "providers": { "local": { "wire": "openai", "url": "http://127.0.0.1:9/v1" } },
              "models": { "q": { "provider": "local", "id": "q-model", "context_window": 262144 } }
            }"#,
        )
        .unwrap();
        let agent = command_agent(&config);
        let mut settings = SessionSettings::new(&config, "q");
        // No override: on, the config's defaults, the limit they work out.
        let status = autocompact_status(&agent, &settings);
        assert_eq!(
            status,
            "automatic compaction: on\nlimit: 222822 tokens\nwindow: 262144, reserve: 16384, ratio: 0.85, threshold_tokens: none"
        );
        // The override's ratio and threshold sit on top of the config.
        settings.set_auto_ratio(0.5);
        let status = autocompact_status(&agent, &settings);
        assert!(status.contains("automatic compaction: on"), "{status}");
        assert!(status.contains("limit: 131072 tokens"), "{status}");
        assert!(status.contains("ratio: 0.5"), "{status}");
        settings.set_auto_threshold(20_000);
        let status = autocompact_status(&agent, &settings);
        assert!(status.contains("limit: 20000 tokens"), "{status}");
        assert!(status.contains("threshold_tokens: 20000"), "{status}");
        // off turns it off; the limit line stays.
        settings.set_auto_enabled(false);
        let status = autocompact_status(&agent, &settings);
        assert!(status.starts_with("automatic compaction: off\n"), "{status}");
        assert!(status.contains("limit: 20000 tokens"), "{status}");
        // No window and no threshold: no limit at all.
        let plain: Config = serde_json::from_str(
            r#"{
              "default_model": "q",
              "providers": { "local": { "wire": "openai", "url": "http://127.0.0.1:9/v1" } },
              "models": { "q": { "provider": "local", "id": "q-model" } }
            }"#,
        )
        .unwrap();
        let agent = command_agent(&plain);
        let settings = SessionSettings::new(&plain, "q");
        let status = autocompact_status(&agent, &settings);
        assert!(status.contains("limit: none (no context window, no threshold_tokens)"), "{status}");
        assert!(status.contains("window: none"), "{status}");
    }

    #[test]
    fn auto_compact_override_decides_the_trigger() {
        // The config's limit is low (ratio 0.1, threshold 1000); the
        // override's is high (ratio 0.9, threshold 100000). A context
        // between the two limits: the override decides, so nothing is
        // compacted. With the override off, nothing is compacted either.
        let config: Config = serde_json::from_str(
            r#"{
              "default_model": "q",
              "providers": { "local": { "wire": "openai", "url": "http://127.0.0.1:9/v1" } },
              "models": { "q": { "provider": "local", "id": "q-model", "context_window": 32768 } },
              "compaction": { "threshold_ratio": 0.1, "threshold_tokens": 1000, "estimate": "chars" }
            }"#,
        )
        .unwrap();
        let mut agent = command_agent(&config);
        let messages = vec![Message::system("sys"), Message::user("x".repeat(50_000))];
        let est = agent.full_estimate(&messages);
        let config_limit = Agent::compaction_limit(Some(32_768), 16_384, 0.1, Some(1_000)).unwrap();
        let override_limit = Agent::compaction_limit(Some(32_768), 16_384, 0.9, Some(100_000)).unwrap();
        // The test's own precondition: the context sits between the limits.
        assert!(est > config_limit && est <= override_limit, "est {est}");
        agent.auto_compact = Some(AutoCompact { enabled: true, ratio: Some(0.9), threshold: Some(100_000) });
        assert!(agent.maybe_compact(&messages).is_none(), "the override's limit must decide");
        // The override off: automatic compaction is off, whatever the size.
        agent.auto_compact = Some(AutoCompact { enabled: false, ratio: None, threshold: None });
        assert!(!agent.compaction_enabled());
        assert!(agent.maybe_compact(&messages).is_none());
    }

    #[test]
    fn context_overflow_detection_covers_the_provider_shapes() {
        // The openai wire's error code.
        assert!(is_context_overflow(
            r#"{"error": {"message": "This model's maximum context length is 4097 tokens.", "code": "context_length_exceeded"}}"#
        ));
        // The anthropic wire's message, without a code.
        assert!(is_context_overflow(
            r#"{"error": {"message": "prompt is too long: 262292 tokens > 262144 maximum"}}"#
        ));
        // Gateway messages saying the window is exceeded or the request
        // is too long for it.
        assert!(is_context_overflow("Request exceeds the context window of 262144 tokens"));
        assert!(is_context_overflow("the request is too long for the model's context window"));
        // Anything else is not an overflow.
        assert!(!is_context_overflow(r#"{"error": {"message": "rate limit reached"}}"#));
        assert!(!is_context_overflow("bad request"));
    }

    #[test]
    fn usage_fields_become_the_reported_prompt_size() {
        // openai: usage.prompt_tokens.
        let v = json!({
            "choices": [{ "message": { "role": "assistant", "content": "hi" } }],
            "usage": { "prompt_tokens": 2621 }
        });
        assert_eq!(parse_openai_response(&v).unwrap().prompt_tokens, Some(2621));
        // The completion: openai usage.completion_tokens.
        let v = json!({
            "choices": [{ "message": { "role": "assistant", "content": "hi" } }],
            "usage": { "prompt_tokens": 2621, "completion_tokens": 314 }
        });
        assert_eq!(parse_openai_response(&v).unwrap().completion_tokens, Some(314));
        // anthropic: input_tokens + cache_creation + cache_read.
        let v = json!({
            "content": [ { "type": "text", "text": "hi" } ],
            "stop_reason": "end_turn",
            "usage": { "input_tokens": 1000, "cache_creation_input_tokens": 500, "cache_read_input_tokens": 300 }
        });
        assert_eq!(parse_anthropic_response(&v).unwrap().prompt_tokens, Some(1800));
        // The completion: anthropic usage.output_tokens.
        let v = json!({
            "content": [ { "type": "text", "text": "hi" } ],
            "stop_reason": "end_turn",
            "usage": { "input_tokens": 1000, "output_tokens": 271 }
        });
        let parsed = parse_anthropic_response(&v).unwrap();
        assert_eq!(parsed.prompt_tokens, Some(1000));
        assert_eq!(parsed.completion_tokens, Some(271));
        // No usage at all: nothing reported.
        let v = json!({ "choices": [{ "message": { "role": "assistant", "content": "hi" } }] });
        let parsed = parse_openai_response(&v).unwrap();
        assert_eq!(parsed.prompt_tokens, None);
        assert_eq!(parsed.completion_tokens, None);
        let v = json!({ "content": [ { "type": "text", "text": "hi" } ], "stop_reason": "end_turn" });
        let parsed = parse_anthropic_response(&v).unwrap();
        assert_eq!(parsed.prompt_tokens, None);
        assert_eq!(parsed.completion_tokens, None);
    }

    #[test]
    fn usage_command_reports_the_context_counts_and_model() {
        // /usage: the context now — the measured size, the window and the
        // compaction limit — the session's counts, and the model. The
        // counts are in memory only, and the reply says so.
        let config: Config = serde_json::from_str(
            r#"{
              "default_model": "q",
              "providers": { "local": { "wire": "openai", "url": "http://127.0.0.1:9/v1" } },
              "models": { "q": { "provider": "local", "id": "q-model", "context_window": 32768 } }
            }"#,
        )
        .unwrap();
        let mut agent = command_agent(&config);
        let mut settings = SessionSettings::new(&config, "q");
        agent.usage = UsageTotals {
            input_tokens: 1000,
            output_tokens: 100,
            requests: 2,
            compactions: 1,
            without_usage: 1,
        };
        // An empty transcript: the estimate is 0. The limit is the
        // smaller of 32768 - 16384 and floor(0.85 * 32768).
        let reply = run_command(&mut agent, &mut settings, "/usage", None).unwrap();
        assert!(reply.contains("context: 0 / 32768 tokens"), "{reply}");
        assert!(reply.contains("compaction limit: 16384 tokens"), "{reply}");
        assert!(
            reply.contains("requests: 2 (1000 input tokens, 100 output tokens, 1 without usage)"),
            "{reply}"
        );
        assert!(reply.contains("compactions: 1"), "{reply}");
        assert!(reply.contains("model: q (q-model)"), "{reply}");
        assert!(
            reply.contains("counts are in memory: they cover this process only; a resume starts from zero"),
            "{reply}"
        );
        // Arguments are refused with the usage line.
        let reply = run_command(&mut agent, &mut settings, "/usage now", None).unwrap();
        assert_eq!(reply, "usage: /usage");
    }

    #[test]
    fn context_estimate_uses_the_last_reported_prompt_size() {
        let dir = temp_dir("usage-estimate");
        let model = ResolvedModel {
            alias: "m".into(), model_id: "mock".into(), wire: Wire::Openai,
            url: "u".into(), api_key: None, reasoning_effort: None,
            max_output_tokens: None, context_window: None, send_reasoning: None,
        };
        let mut cfg = Config::default();
        cfg.compaction = Some(Default::default());
        let mut agent = Agent::new(cfg, model, dir.join("s.jsonl"), dir.clone());
        let msgs = vec![
            Message::system("sys"),
            Message::user("hello"),
            Message::assistant(None, None),
        ];
        // No usage known: the full character estimate.
        let full = agent.context_estimate(&msgs);
        assert!(full > 0);
        // A report covering the first two messages adds only the estimate
        // of the message added since.
        agent.last_usage = Some((1_000, 2));
        assert_eq!(agent.context_estimate(&msgs), 1_000 + estimate_message(&msgs[2]) as u64);
        // A report covering fewer messages counts the whole added tail.
        agent.last_usage = Some((1_000, 1));
        assert_eq!(
            agent.context_estimate(&msgs),
            1_000 + estimate_message(&msgs[1]) as u64 + estimate_message(&msgs[2]) as u64
        );
        // A stale report (the context shrank under it, e.g. after a
        // compaction) falls back to the full estimate.
        agent.last_usage = Some((1_000, 10));
        assert_eq!(agent.context_estimate(&msgs), full);
        // "chars" always takes the full estimate.
        agent.config.compaction.as_mut().unwrap().estimate = Some("chars".into());
        agent.last_usage = Some((1_000, 2));
        assert_eq!(agent.context_estimate(&msgs), full);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_keeps_the_newest_and_cuts_at_a_boundary() {
        let mut items = vec![Message::user("first task")];
        for i in 0..5 {
            items.push(Message::assistant(
                None,
                Some(vec![ToolCall {
                    id: format!("c{i}"),
                    call_type: "function".into(),
                    function: FunctionCall { name: "bash".into(), arguments: "{}".into() },
                }]),
            ));
            items.push(Message::tool(format!("c{i}"), "y".repeat(4000)));
            items.push(Message::user(format!("follow up {i}")));
        }
        let prepared = prepare(&items, 5000).expect("a cut point exists");
        // Everything from the cut on is kept verbatim; the cut is a user
        // start or a fresh assistant message (Freehand's valid boundaries).
        assert!(!prepared.kept.is_empty());
        assert!(user_start(&prepared.kept[0]) || prepared.kept[0].role == "assistant");
        // The history ends where the kept part begins.
        assert!(prepared.history.len() + prepared.prefix.len() + prepared.kept.len() <= items.len());
        // A transcript with a pending tool call cannot be cut.
        let dangling = vec![
            Message::user("task"),
            Message::assistant(
                None,
                Some(vec![ToolCall {
                    id: "c9".into(),
                    call_type: "function".into(),
                    function: FunctionCall { name: "bash".into(), arguments: "{}".into() },
                }]),
            ),
        ];
        assert!(prepare(&dangling, 10).is_none());
    }

    /// Minimal in-process OpenAI-compatible mock for loop-level tests.
    /// A mock provider that answers every request with the first response, or
    /// with a plain "done" reply when the list is empty.
    fn mock_provider_url(responses: Vec<Value>) -> String {
        let first = responses.into_iter().next();
        mock_provider_steps(vec![first.unwrap_or_else(|| json!({ "choices": [ { "message": { "role": "assistant", "content": "done" } } ] }))])
    }

    /// A mock provider that answers each request with the next response in
    /// `steps`; the last one repeats once the list runs out.
    fn mock_provider_steps(steps: Vec<Value>) -> String {
        use std::io::{BufRead as _, Read, Write as _};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/chat/completions", listener.local_addr().unwrap());
        let step = std::sync::Arc::new(AtomicUsize::new(0));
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
                let at = step.fetch_add(1, AtomicOrdering::Relaxed).min(steps.len() - 1);
                let response = steps[at].clone();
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
    fn cancelled_tool_calls_all_get_results() {
        // Hermetic: no session-start script may run from the real $HOME.
        with_clean_env(None, |_| {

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
                reasoning_effort: None,
                max_output_tokens: None,
                context_window: None,
                send_reasoning: None,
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
            assert_eq!(tool_msgs[1].content.as_ref().map(|c| c.text()).as_deref(), Some("[cancelled]"));
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    // --- Empty replies ---------------------------------------------------

    /// An openai reply with no content: reasoning when given, cut at the
    /// output limit when asked for.
    fn empty_openai_reply(reasoning: Option<&str>, cut_off: bool) -> Value {
        let mut msg = json!({ "role": "assistant", "content": null });
        if let Some(r) = reasoning {
            msg["reasoning_content"] = json!(r);
        }
        json!({
            "choices": [ {
                "message": msg,
                "finish_reason": if cut_off { "length" } else { "stop" },
            } ]
        })
    }

    fn model_with_cap(max_output_tokens: Option<u64>, url: String) -> ResolvedModel {
        ResolvedModel {
            alias: "m".into(),
            model_id: "mock".into(),
            wire: Wire::Openai,
            url,
            api_key: None,
            reasoning_effort: None,
            max_output_tokens,
            context_window: None,
            send_reasoning: None,
        }
    }

    struct NoopFrontend;

    impl Frontend for NoopFrontend {
        fn on_text(&mut self, _text: &str) {}
        fn on_tool_call(&mut self, _call: &ToolCall) {}
        fn on_tool_result(&mut self, _call: &ToolCall, _output: &str) {}
        fn is_cancelled(&self) -> bool {
            false
        }
    }

    /// One turn against a mock provider that answers with `steps`, in order.
    /// Returns the turn's result and the session's transcript.
    fn turn_with_steps(name: &str, steps: Vec<Value>, cap: Option<u64>) -> (Result<bool, String>, Vec<Message>) {
        with_clean_env(None, |_| {
            let dir = std::env::temp_dir().join(format!("th-empty-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let url = mock_provider_steps(steps);
            let session = dir.join("ctx.jsonl");
            let mut agent = Agent::new(Config::default(), model_with_cap(cap, url), session.clone(), dir.clone());
            let mut fe = NoopFrontend;
            let out = agent.run(Some("go"), &mut fe);
            let msgs = load_context(&session);
            let _ = std::fs::remove_dir_all(&dir);
            (out, msgs)
        })
    }

    #[test]
    fn the_stderr_line_names_each_reason() {
        // Cut at the cap, with reasoning.
        let cut = EmptyReply::of(
            &parse_openai_response(&empty_openai_reply(Some(&"t".repeat(120)), true)).unwrap(),
            Some(32768),
        );
        assert_eq!(
            empty_reply_line(1, &cut),
            "tinyhand: empty reply 1 of 3: cut off at the output limit (32768 tokens) after 120 characters of reasoning"
        );
        // Reasoning, no cut.
        let reasoning = EmptyReply::of(
            &parse_openai_response(&empty_openai_reply(Some("thinking"), false)).unwrap(),
            Some(32768),
        );
        assert_eq!(
            empty_reply_line(2, &reasoning),
            "tinyhand: empty reply 2 of 3: 8 characters of reasoning and no answer"
        );
        // Nothing at all.
        let nothing = EmptyReply::of(&parse_openai_response(&empty_openai_reply(None, false)).unwrap(), Some(32768));
        assert_eq!(
            empty_reply_line(3, &nothing),
            "tinyhand: empty reply 3 of 3: nothing returned"
        );
    }

    #[test]
    fn the_stderr_line_names_the_cap_the_request_carries() {
        let mut model = model_with_cap(None, "http://127.0.0.1:1/x".to_string());
        // The openai wire sends no cap until one is configured.
        assert_eq!(request_output_cap(&model), None);
        let cut = EmptyReply::of(
            &parse_openai_response(&empty_openai_reply(None, true)).unwrap(),
            request_output_cap(&model),
        );
        assert_eq!(
            empty_reply_line(1, &cut),
            "tinyhand: empty reply 1 of 3: cut off at the output limit after 0 characters of reasoning"
        );
        model.max_output_tokens = Some(4096);
        assert_eq!(request_output_cap(&model), Some(4096));
        // The anthropic wire sends 16384 when nothing is configured.
        model.wire = Wire::Anthropic;
        model.max_output_tokens = None;
        assert_eq!(request_output_cap(&model), Some(16384));
    }

    #[test]
    fn three_cut_off_replies_fail_naming_the_reason() {
        let (out, msgs) = turn_with_steps("cut", vec![empty_openai_reply(Some("thinking"), true)], Some(32768));
        assert_eq!(
            out.unwrap_err(),
            "the model returned no assistant text or tool calls in 3 consecutive responses \
             (3 cut off at the output limit of 32768 tokens while reasoning); \
             no final answer was received"
        );
        // The retries added nothing to the context.
        assert!(msgs.iter().all(|m| m.role == "system" || m.role == "user"), "{msgs:?}");
    }

    #[test]
    fn three_reasoning_only_replies_fail_naming_the_reason() {
        let (out, _) = turn_with_steps("reasoning", vec![empty_openai_reply(Some("thinking"), false)], Some(32768));
        assert_eq!(
            out.unwrap_err(),
            "the model returned no assistant text or tool calls in 3 consecutive responses \
             (3 8 characters of reasoning and no answer); no final answer was received"
        );
    }

    #[test]
    fn three_empty_replies_fail_naming_nothing_returned() {
        let (out, _) = turn_with_steps("nothing", vec![empty_openai_reply(None, false)], None);
        assert_eq!(
            out.unwrap_err(),
            "the model returned no assistant text or tool calls in 3 consecutive responses \
             (3 nothing returned); no final answer was received"
        );
    }

    #[test]
    fn mixed_empty_reply_reasons_go_into_the_error() {
        let steps = vec![
            empty_openai_reply(Some("abc"), true),
            empty_openai_reply(Some("hello there"), false),
            empty_openai_reply(None, false),
        ];
        let (out, _) = turn_with_steps("mixed", steps, Some(4096));
        assert_eq!(
            out.unwrap_err(),
            "the model returned no assistant text or tool calls in 3 consecutive responses \
             (1 cut off at the output limit of 4096 tokens while reasoning, \
             1 11 characters of reasoning and no answer, 1 nothing returned); \
             no final answer was received"
        );
    }

    #[test]
    fn a_reply_with_text_resets_the_empty_count() {
        let steps = vec![
            empty_openai_reply(None, false),
            empty_openai_reply(None, false),
            json!({ "choices": [ { "message": { "role": "assistant", "content": "done" } } ] }),
        ];
        let (out, msgs) = turn_with_steps("reset", steps, None);
        assert_eq!(out.unwrap(), true);
        let texts: Vec<String> = msgs.iter().filter(|m| m.role == "assistant").map(|m| m.text()).collect();
        assert_eq!(texts, vec!["done".to_string()]);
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
}
