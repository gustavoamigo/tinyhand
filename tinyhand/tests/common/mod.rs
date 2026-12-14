//! Shared test helpers: an in-process mock OpenAI-compatible provider that
//! records every request body, and process drivers.

#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

/// One canned reply: a JSON body with a status (and optional Retry-After).
pub enum Canned {
    Json(Value),
    Status { code: u16, body: String, retry_after: Option<u64> },
}

impl From<Value> for Canned {
    fn from(v: Value) -> Canned {
        Canned::Json(v)
    }
}

/// A recording mock OpenAI chat-completions server.
/// Each incoming request pops the next canned response from `responses`
/// and records the request body for later assertions.
pub struct MockProvider {
    pub url: String,
    requests: Arc<Mutex<Vec<Value>>>,
    shutdown: mpsc::Sender<()>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MockProvider {
    pub fn start(responses: Vec<Value>) -> MockProvider {
        Self::start_with(responses.into_iter().map(Canned::Json).collect())
    }

    pub fn start_with(responses: Vec<Canned>) -> MockProvider {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel::<()>();
        let requests: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let recorder = requests.clone();
        let handle = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            let mut responses = responses.into_iter();
            loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        serve_one(stream, &mut responses, &recorder);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if rx.try_recv().is_ok() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => break,
                }
            }
        });
        MockProvider {
            url: format!("http://{addr}/v1/chat/completions"),
            requests,
            shutdown: tx,
            handle: Some(handle),
        }
    }

    /// Every request body received so far, in order.
    pub fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }

    pub fn config_json(&self) -> Value {
        json!({
            "default_model": "mock",
            "providers": {
                "mock": { "wire": "openai", "url": self.url, "api_key_env": null }
            },
            "models": {
                "mock": { "provider": "mock", "id": "mock-model" }
            }
        })
    }
}

impl Drop for MockProvider {
    fn drop(&mut self) {
        let _ = self.shutdown.send(());
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn serve_one(mut stream: TcpStream, responses: &mut dyn Iterator<Item = Canned>, recorder: &Arc<Mutex<Vec<Value>>>) {
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            content_length = v.trim().parse().unwrap_or(0);
        }
    }
    let mut buf = vec![0u8; content_length];
    if reader.read_exact(&mut buf).is_err() {
        return;
    }
    let request: Value = serde_json::from_slice(&buf).unwrap_or(json!({}));
    recorder.lock().unwrap().push(request);
    let (status_line, extra_headers, body) = match responses.next().unwrap_or(Canned::Json(
        json!({ "choices": [ { "message": { "role": "assistant", "content": "no more canned responses" } } ] }),
    )) {
        Canned::Json(v) => ("200 OK".to_string(), String::new(), serde_json::to_vec(&v).unwrap()),
        Canned::Status { code, body, retry_after } => {
            let extra = match retry_after {
                Some(ra) => format!("retry-after: {ra}\r\n"),
                None => String::new(),
            };
            (format!("{code} Error"), extra, body.into_bytes())
        }
    };
    let head = format!(
        "HTTP/1.1 {status_line}\r\n{extra_headers}content-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&body);
    let _ = stream.flush();
}

/// Canned assistant text response.
pub fn text_response(text: &str) -> Value {
    json!({ "choices": [ { "message": { "role": "assistant", "content": text } } ] })
}

/// Canned bash tool-call response.
pub fn bash_response(id: &str, command: &str) -> Value {
    json!({
        "choices": [ { "message": {
            "role": "assistant", "content": null,
            "tool_calls": [ {
                "id": id, "type": "function",
                "function": { "name": "bash", "arguments": json!({ "command": command }).to_string() }
            } ]
        } } ]
    })
}

/// Canned assistant reply cut off by the output limit.
pub fn finish_length_response(text: &str) -> Value {
    json!({ "choices": [ { "message": { "role": "assistant", "content": text }, "finish_reason": "length" } ] })
}

/// Canned assistant text reply with both openai usage fields:
/// `usage.prompt_tokens` and `usage.completion_tokens`.
pub fn text_response_with_usage(text: &str, prompt_tokens: u64, completion_tokens: u64) -> Value {
    json!({
        "choices": [ { "message": { "role": "assistant", "content": text } } ],
        "usage": { "prompt_tokens": prompt_tokens, "completion_tokens": completion_tokens }
    })
}

/// Canned anthropic text reply with every usage field the anthropic wire
/// reports: input, cache creation, cache read and output tokens.
pub fn anthropic_text_response_with_output(
    text: &str,
    input_tokens: u64,
    cache_creation: u64,
    cache_read: u64,
    output_tokens: u64,
) -> Value {
    json!({
        "content": [ { "type": "text", "text": text } ],
        "stop_reason": "end_turn",
        "usage": {
            "input_tokens": input_tokens,
            "cache_creation_input_tokens": cache_creation,
            "cache_read_input_tokens": cache_read,
            "output_tokens": output_tokens
        }
    })
}

/// Canned anthropic text reply without any usage.
pub fn anthropic_text_response_without_usage(text: &str) -> Value {
    json!({
        "content": [ { "type": "text", "text": text } ],
        "stop_reason": "end_turn"
    })
}

/// Canned bash tool-call response with a reported prompt size (openai
/// wire: `usage.prompt_tokens`).
pub fn bash_response_with_usage(id: &str, command: &str, prompt_tokens: u64) -> Value {
    json!({
        "choices": [ { "message": {
            "role": "assistant", "content": null,
            "tool_calls": [ {
                "id": id, "type": "function",
                "function": { "name": "bash", "arguments": json!({ "command": command }).to_string() }
            } ]
        } } ],
        "usage": { "prompt_tokens": prompt_tokens }
    })
}

/// Canned anthropic text reply with the usage fields the anthropic wire
/// reports (`input_tokens` + `cache_creation_input_tokens` +
/// `cache_read_input_tokens`).
pub fn anthropic_text_response(text: &str, input_tokens: u64, cache_creation: u64, cache_read: u64) -> Value {
    json!({
        "content": [ { "type": "text", "text": text } ],
        "stop_reason": "end_turn",
        "usage": {
            "input_tokens": input_tokens,
            "cache_creation_input_tokens": cache_creation,
            "cache_read_input_tokens": cache_read
        }
    })
}

/// Canned anthropic bash tool-call reply with the usage fields the
/// anthropic wire reports.
pub fn anthropic_bash_response(
    id: &str,
    command: &str,
    input_tokens: u64,
    cache_creation: u64,
    cache_read: u64,
) -> Value {
    json!({
        "content": [ { "type": "tool_use", "id": id, "name": "bash", "input": { "command": command } } ],
        "stop_reason": "tool_use",
        "usage": {
            "input_tokens": input_tokens,
            "cache_creation_input_tokens": cache_creation,
            "cache_read_input_tokens": cache_read
        }
    })
}

/// A canned HTTP 400 context overflow in the openai wire's shape: the
/// error code `context_length_exceeded`.
pub fn context_overflow_status(message: &str) -> Canned {
    Canned::Status {
        code: 400,
        body: json!({
            "error": {
                "message": message,
                "type": "invalid_request_error",
                "param": null,
                "code": "context_length_exceeded"
            }
        })
        .to_string(),
        retry_after: None,
    }
}

/// Canned assistant reply with reasoning_content and a bash tool call.
pub fn reasoning_bash_response(id: &str, command: &str, reasoning: &str) -> Value {
    json!({
        "choices": [ { "message": {
            "role": "assistant", "content": null,
            "reasoning_content": reasoning,
            "tool_calls": [ {
                "id": id, "type": "function",
                "function": { "name": "bash", "arguments": json!({ "command": command }).to_string() }
            } ]
        }, "finish_reason": "tool_calls" } ]
    })
}

/// Canned view_image tool-call response.
pub fn view_image_response(id: &str, path: &str) -> Value {
    json!({
        "choices": [ { "message": {
            "role": "assistant", "content": null,
            "tool_calls": [ {
                "id": id, "type": "function",
                "function": { "name": "view_image", "arguments": json!({ "path": path }).to_string() }
            } ]
        }, "finish_reason": "tool_calls" } ]
    })
}

/// Canned empty reply (no text, no tool calls).
pub fn empty_response() -> Value {
    json!({ "choices": [ { "message": { "role": "assistant", "content": null }, "finish_reason": "stop" } ] })
}

/// Canned empty reply cut off by the output limit, after some reasoning.
pub fn cut_off_empty_response(reasoning: &str) -> Value {
    json!({ "choices": [ { "message": {
        "role": "assistant", "content": null, "reasoning_content": reasoning
    }, "finish_reason": "length" } ] })
}

/// Canned empty reply that carries reasoning and no answer.
pub fn reasoning_empty_response(reasoning: &str) -> Value {
    json!({ "choices": [ { "message": {
        "role": "assistant", "content": null, "reasoning_content": reasoning
    }, "finish_reason": "stop" } ] })
}

/// Canned ask_user tool-call response.
pub fn ask_user_response(id: &str, question: &str) -> Value {
    json!({
        "choices": [ { "message": {
            "role": "assistant", "content": null,
            "tool_calls": [ {
                "id": id, "type": "function",
                "function": { "name": "ask_user", "arguments": json!({ "question": question }).to_string() }
            } ]
        } } ]
    })
}

/// Write a tinyhand config.json into `dir` and return its path.
pub fn write_config(dir: &Path, cfg: &Value) -> std::path::PathBuf {
    let path = dir.join("config.json");
    std::fs::write(&path, serde_json::to_string_pretty(cfg).unwrap()).unwrap();
    path
}

/// Serializes e2e tests so they don't hammer the shared local model
/// server concurrently (which can perturb model behavior).
pub fn e2e_lock() -> std::sync::MutexGuard<'static, ()> {
    use std::sync::{Mutex, OnceLock};
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(())).lock().unwrap_or_else(|e| e.into_inner())
}

/// True if the local model server used for e2e tests is reachable.
pub fn local_model_available() -> bool {
    TcpStream::connect_timeout(
        &"127.0.0.1:8094".parse().unwrap(),
        Duration::from_millis(500),
    )
    .is_ok()
}

/// Read JSONL lines from a file.
pub fn read_jsonl(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}
