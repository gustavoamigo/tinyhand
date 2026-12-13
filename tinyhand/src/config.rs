//! Provider/model registry: `config.json` loading with env overrides.
//!
//! The user config (`~/.config/tinyhand/config.json`), when it exists, is
//! always loaded first as the base. The chosen config — `--config <path>`,
//! else `$TINYHAND_CONFIG`, else `./.tinyhand/config.json` — is layered on
//! top. The merge works on the JSON: objects merge key by key and recursively,
//! every other value (arrays included) replaces the base's. The relative
//! paths (`system_prompt_file`, `environment_file`, `session_start`) resolve
//! against the folder of the file that set them, resolved per file before the
//! merge. When the chosen file is the user config, it is loaded once. Without
//! a user config the result is exactly the chosen file alone.
//!
//! A provider may hold `api_key` directly, but only in the user config; an
//! `api_key` in any other config is an error naming the file. Secrets
//! otherwise stay in environment variables referenced by `api_key_env`.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

/// Wire protocol adapter used to talk to a provider endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Wire {
    Openai,
    Anthropic,
}

#[derive(Clone, Deserialize)]
pub struct Provider {
    pub wire: Wire,
    pub url: String,
    /// Name of the environment variable holding the API key, if any.
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// The API key itself. Allowed only in the user config
    /// (`~/.config/tinyhand/config.json`); an `api_key` in any other config
    /// is an error naming the file. A provider sets this or `api_key_env`,
    /// never both. The key reaches only the provider request — never output,
    /// logs, the transcript, or a command's environment.
    #[serde(default)]
    pub api_key: Option<String>,
}

/// `Debug` with the `api_key` redacted, so a stray `{:?}` can never print a
/// key. A set key shows as `Some("<redacted>")`; an absent one shows `None`.
impl fmt::Debug for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Provider")
            .field("wire", &self.wire)
            .field("url", &self.url)
            .field("api_key_env", &self.api_key_env)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ModelDef {
    pub provider: String,
    pub id: String,
    /// Sent as `reasoning_effort` on every request (measured: "high").
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    /// Cap on output tokens per call: `max_tokens` on the openai wire,
    /// `max_tokens` on the anthropic wire (instead of the 16384 default).
    #[serde(default)]
    pub max_output_tokens: Option<u64>,
    /// The model's context window in tokens (compaction threshold base).
    #[serde(default)]
    pub context_window: Option<u64>,
    /// "auto" (default) | "true" | "false": send earlier `reasoning_content`
    /// back on assistant messages (qwen[3-9]-style models expect it).
    #[serde(default)]
    pub send_reasoning: Option<String>,
}

/// Automatic context compaction settings (Freehand's defaults).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CompactionConfig {
    /// On by default.
    #[serde(default)]
    pub enabled: Option<bool>,
    /// A cap on the compaction limit (§10). The limit is otherwise the
    /// smallest of `context_window - reserve_tokens` and
    /// `floor(threshold_ratio * context_window)`.
    #[serde(default)]
    pub threshold_tokens: Option<u64>,
    /// The share of the context window the compaction limit may reach; default
    /// 0.85. Must be a number greater than 0 and at most 1 (§10).
    #[serde(default)]
    pub threshold_ratio: Option<f64>,
    #[serde(default)]
    pub reserve_tokens: Option<u64>,
    #[serde(default)]
    pub keep_recent_tokens: Option<u64>,
    /// How the trigger measures the context: "usage" (default) measures
    /// with the prompt sizes the provider reports, "chars" is the pure
    /// character estimate (Freehand's). Overflow recovery applies with
    /// both.
    #[serde(default)]
    pub estimate: Option<String>,
    /// Keep the first user message's `<context>` block (environment,
    /// instructions, session-start text) across a compaction: the block is
    /// carried into the new head message and left out of the summary request.
    /// On by default; `false` folds the block into the summary as before.
    #[serde(default)]
    pub keep_context: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub providers: BTreeMap<String, Provider>,
    #[serde(default)]
    pub models: BTreeMap<String, ModelDef>,
    /// Replaces prompts/system.md at run time; relative to this config file.
    #[serde(default)]
    pub system_prompt_file: Option<String>,
    /// Replaces prompts/environment.md at run time; relative to this config
    /// file, same placeholders ({cwd} {os} {date} {git} {transcript} {mcp}
    /// {instructions} {session_start} {task}); a template without
    /// {instructions} gets no instructions even when the files exist, one
    /// without {mcp} never gets the mcp-cli line, and one without
    /// {session_start} never gets the script's text.
    #[serde(default)]
    pub environment_file: Option<String>,
    /// Names a session-start script (a path relative to the config file,
    /// like `system_prompt_file`). In the user config it is the user's own
    /// script; in the project config it names the project script, which runs
    /// only when its folder is trusted (§ folder trust).
    #[serde(default)]
    pub session_start: Option<String>,
    /// Seconds before a session-start script is killed (default 10).
    #[serde(default)]
    pub session_start_timeout_s: Option<u64>,
    /// Default seconds before a bash command is killed (default 120).
    #[serde(default)]
    pub bash_timeout_s: Option<u64>,
    /// Cap on a whole provider reply (default 1800: a 32,768-token reply at
    /// 57 tok/s takes ~575 s).
    #[serde(default)]
    pub request_timeout_s: Option<u64>,
    #[serde(default)]
    pub compaction: Option<CompactionConfig>,
    /// Where this config was loaded from (for `system_prompt_file`).
    #[serde(skip)]
    pub source_path: Option<PathBuf>,
    /// The user's own session-start script, resolved while the config files
    /// are loaded. It comes from the user's files only — the user config, or a
    /// `--config` / `$TINYHAND_CONFIG` layered on it (the chosen one wins). A
    /// project config's `session_start` never lands here: it names only the
    /// project script. `None` when the user's files name no script.
    #[serde(skip)]
    pub user_session_start: Option<PathBuf>,
}

/// A model alias resolved to everything the agent loop needs.
#[derive(Clone)]
pub struct ResolvedModel {
    pub alias: String,
    pub model_id: String,
    pub wire: Wire,
    pub url: String,
    pub api_key: Option<String>,
    pub reasoning_effort: Option<String>,
    pub max_output_tokens: Option<u64>,
    pub context_window: Option<u64>,
    pub send_reasoning: Option<String>,
}

/// `Debug` with the `api_key` redacted, so a stray `{:?}` can never print a
/// key. A set key shows as `Some("<redacted>")`; an absent one shows `None`.
impl fmt::Debug for ResolvedModel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedModel")
            .field("alias", &self.alias)
            .field("model_id", &self.model_id)
            .field("wire", &self.wire)
            .field("url", &self.url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("reasoning_effort", &self.reasoning_effort)
            .field("max_output_tokens", &self.max_output_tokens)
            .field("context_window", &self.context_window)
            .field("send_reasoning", &self.send_reasoning)
            .finish()
    }
}

/// The user config path (`~/.config/tinyhand/config.json`): the always-loaded
/// base, and the only file that may hold `api_key` or `trusted_folders`.
fn user_config_path() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(".config/tinyhand/config.json"))
}

/// Whether `path` is the user config. Canonical paths are compared when both
/// resolve, so a symlink or a relative spelling still matches.
fn is_user_config(path: &Path) -> bool {
    match user_config_path() {
        Some(user) => same_file(path, &user),
        None => false,
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

/// The keys that hold a path relative to the config file that sets them.
const RELATIVE_PATH_KEYS: [&str; 3] = ["system_prompt_file", "environment_file", "session_start"];

/// Resolve the relative-path keys against the folder of the file that set
/// them, making them absolute so the merge cannot re-resolve them against a
/// different file's folder. Absolute values pass through.
fn resolve_relative_paths(value: &mut Value, file: &Path) {
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    let dir = file.parent().unwrap_or(Path::new(".")).to_path_buf();
    for key in RELATIVE_PATH_KEYS {
        let Some(Value::String(rel)) = obj.get(key).cloned() else {
            continue;
        };
        let path = Path::new(&rel);
        if path.is_absolute() {
            continue;
        }
        let joined = dir.join(path);
        let absolute = if joined.is_relative() {
            match std::env::current_dir() {
                Ok(cwd) => cwd.join(joined),
                Err(_) => joined,
            }
        } else {
            joined
        };
        obj.insert(key.to_string(), Value::String(absolute.to_string_lossy().into_owned()));
    }
}

/// Whether any provider in `value` sets `api_key` to a non-null value.
fn holds_api_key(value: &Value) -> bool {
    value
        .get("providers")
        .and_then(Value::as_object)
        .map(|providers| {
            providers
                .values()
                .any(|p| p.get("api_key").map_or(false, |k| !k.is_null()))
        })
        .unwrap_or(false)
}

/// Refuse a user config that holds an `api_key` while group or others can
/// read it; the key would be exposed. Enforced on Unix only.
#[cfg(unix)]
fn refuse_shared_read(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?
        .permissions()
        .mode();
    if mode & 0o044 != 0 {
        return Err(format!(
            "{} holds an api_key but is readable by group or others; run chmod 600 {}",
            path.display(),
            path.display()
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn refuse_shared_read(_path: &Path) -> Result<(), String> {
    Ok(())
}

/// Merge `overlay` on top of `base` in place. Objects merge key by key and
/// recursively; every other value (arrays included) replaces the base's.
fn merge_json(base: &mut Value, overlay: Value) {
    match overlay {
        Value::Object(overlay_map) => match base {
            Value::Object(base_map) => {
                for (key, value) in overlay_map {
                    let entry = base_map.entry(key).or_insert(Value::Null);
                    merge_json(entry, value);
                }
            }
            _ => *base = Value::Object(overlay_map),
        },
        other => *base = other,
    }
}

/// Read one config file into a JSON value: enforce the `api_key` rule and
/// resolve its relative paths. `is_user` marks the user config, the only file
/// that may hold `api_key`.
fn load_file_json(path: &Path, is_user: bool) -> Result<Value, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read config {}: {e}", path.display()))?;
    let mut value: Value = serde_json::from_str(&text)
        .map_err(|e| format!("invalid config {}: {e}", path.display()))?;
    if holds_api_key(&value) {
        if is_user {
            refuse_shared_read(path)?;
        } else {
            return Err(format!(
                "api_key is only allowed in the user config ~/.config/tinyhand/config.json, not in {}",
                path.display()
            ));
        }
    }
    resolve_relative_paths(&mut value, path);
    Ok(value)
}

/// The chosen config: `$TINYHAND_CONFIG` when it names an existing file, else
/// `./.tinyhand/config.json` when it exists, else None. The user config is not
/// a candidate here — it is always the base.
fn chosen_config_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("TINYHAND_CONFIG") {
        if !p.is_empty() {
            let path = PathBuf::from(p);
            if path.is_file() {
                return Some(path);
            }
        }
    }
    let project = PathBuf::from("./.tinyhand/config.json");
    if project.is_file() {
        return Some(project);
    }
    None
}

/// The `session_start` of an already-resolved config value, as the absolute
/// path it now holds. `None` when the key is absent or null.
fn session_start_of(value: &Value) -> Option<PathBuf> {
    value.get("session_start").and_then(Value::as_str).map(PathBuf::from)
}

/// Load the effective config: the user config as the base with `chosen`
/// layered on top. `chosen` is None when only the user config may apply.
/// `project` marks `chosen` as the project config
/// (`./.tinyhand/config.json`), whose `trusted_folders` is an error.
fn load_effective(chosen: Option<PathBuf>, project: bool) -> Result<Config, String> {
    // The base: the user config, when it exists.
    let user_path = user_config_path();
    let mut merged: Option<Value> = None;
    // The user's own session-start script, tracked as the files are read. It
    // comes from the user's files only: the user config, or a --config /
    // $TINYHAND_CONFIG layered on it (the chosen one wins). A project config's
    // session_start never lands here — it names only the project script.
    let mut user_session_start: Option<PathBuf> = None;
    if let Some(p) = &user_path {
        if p.is_file() {
            let value = load_file_json(p, true)?;
            user_session_start = session_start_of(&value);
            merged = Some(value);
        }
    }
    let mut source = user_path.clone();

    // The chosen config, layered on the base. When it is the user config
    // itself, it is already the base: loaded once.
    if let Some(chosen_path) = chosen.as_ref() {
        let chosen_is_user = is_user_config(chosen_path);
        let already_base = chosen_is_user && merged.is_some();
        if !already_base {
            let chosen_value = load_file_json(chosen_path, chosen_is_user)?;
            // A --config / $TINYHAND_CONFIG is one of the user's own files, so
            // its session_start becomes the user's (the chosen one wins). A
            // project config's session_start does not.
            if !project {
                if let Some(s) = session_start_of(&chosen_value) {
                    user_session_start = Some(s);
                }
            }
            match &mut merged {
                None => merged = Some(chosen_value),
                Some(base) => merge_json(base, chosen_value),
            }
        }
        source = Some(chosen_path.clone());
    }

    // Folder trust is honoured only in the user's own config; `trusted_folders`
    // in the project config is an error.
    if project {
        if let Some(chosen_path) = chosen.as_ref() {
            let raw: Value = serde_json::from_str(
                &std::fs::read_to_string(chosen_path)
                    .map_err(|e| format!("cannot read config {}: {e}", chosen_path.display()))?,
            )
            .map_err(|e| format!("invalid config {}: {e}", chosen_path.display()))?;
            if raw.get("trusted_folders").is_some() {
                return Err(format!(
                    "trusted_folders is honoured only in ~/.config/tinyhand/config.json, not in the project config {}",
                    chosen_path.display()
                ));
            }
        }
    }

    let value = merged.unwrap_or_else(|| Value::Object(Default::default()));
    let mut cfg: Config = serde_json::from_value(value).map_err(|e| {
        format!(
            "invalid config {}: {e}",
            source
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "<config>".to_string())
        )
    })?;
    cfg.source_path = source;
    cfg.user_session_start = user_session_start;

    // A provider may set `api_key` or `api_key_env`, not both.
    for (name, provider) in &cfg.providers {
        if provider.api_key.is_some() && provider.api_key_env.is_some() {
            return Err(format!(
                "provider '{name}' sets both api_key and api_key_env; a provider may set only one"
            ));
        }
    }

    // The compaction ratio must be a number greater than 0 and at most 1.
    if let Some(ratio) = cfg.compaction.as_ref().and_then(|c| c.threshold_ratio) {
        if !(ratio > 0.0 && ratio <= 1.0) {
            return Err(format!(
                "compaction.threshold_ratio must be a number greater than 0 and at most 1, got {ratio}"
            ));
        }
    }
    Ok(cfg)
}

impl Config {
    /// Load the effective config: the user config (`~/.config/tinyhand/config.json`)
    /// as the base, with the chosen config layered on top. The chosen config is
    /// `$TINYHAND_CONFIG` when it names an existing file, else
    /// `./.tinyhand/config.json` when it exists. Returns an empty config when
    /// neither exists (resolution then fails with guidance).
    pub fn load() -> Result<Config, String> {
        let chosen = chosen_config_path();
        let project = chosen
            .as_ref()
            .map(|p| p == Path::new("./.tinyhand/config.json"))
            .unwrap_or(false);
        load_effective(chosen, project)
    }

    pub fn load_from(path: &Path) -> Result<Config, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read config {}: {e}", path.display()))?;
        let mut cfg: Config = serde_json::from_str(&text)
            .map_err(|e| format!("invalid config {}: {e}", path.display()))?;
        cfg.source_path = Some(path.to_path_buf());
        Ok(cfg)
    }

    /// Load the config file named by `--config`, layered on the user config.
    /// The file must exist and be readable; tinyhand never falls back to any
    /// other config. A relative path resolves against the directory tinyhand
    /// was started in. The file is the user's choice, like `$TINYHAND_CONFIG`:
    /// it is not a project config, so `session_start` is allowed in it and
    /// `trusted_folders` is simply not honoured here (only
    /// `~/.config/tinyhand/config.json` is).
    pub fn load_explicit(path: &Path) -> Result<Config, String> {
        // Any problem with the named file itself is reported as a --config
        // error; there is no fallback.
        if let Err(e) = std::fs::read_to_string(path) {
            return Err(format!("--config {}: {e}", path.display()));
        }
        load_effective(Some(path.to_path_buf()), false)
    }

    /// Resolve a config-relative path (absolute paths pass through).
    fn resolve_config_path(&self, rel: &str) -> PathBuf {
        match &self.source_path {
            Some(dir) if !Path::new(rel).is_absolute() => dir.parent().unwrap_or(Path::new(".")).join(rel),
            _ => PathBuf::from(rel),
        }
    }

    /// The `system_prompt_file` override, read at run time (relative to the
    /// config file's directory). `Ok(None)` when the key is absent.
    pub fn system_prompt_override(&self) -> Result<Option<String>, String> {
        let Some(rel) = &self.system_prompt_file else {
            return Ok(None);
        };
        let path = self.resolve_config_path(rel);
        std::fs::read_to_string(&path)
            .map(Some)
            .map_err(|e| format!("cannot read system_prompt_file {}: {e}", path.display()))
    }

    /// The `environment_file` override, read at run time (relative to the
    /// config file's directory). `Ok(None)` when the key is absent.
    pub fn environment_override(&self) -> Result<Option<String>, String> {
        let Some(rel) = &self.environment_file else {
            return Ok(None);
        };
        let path = self.resolve_config_path(rel);
        std::fs::read_to_string(&path)
            .map(Some)
            .map_err(|e| format!("cannot read environment_file {}: {e}", path.display()))
    }

    /// The `session_start` override as a path (relative paths resolve
    /// against the config file's directory, like `system_prompt_file`'s).
    /// `None` when the key is absent.
    pub fn session_start_path(&self) -> Option<PathBuf> {
        self.session_start.as_ref().map(|rel| self.resolve_config_path(rel))
    }

    /// Every `api_key_env` name referenced across all providers.
    /// The sandbox strips these from child environments.
    pub fn api_key_envs(&self) -> Vec<String> {
        self.providers
            .values()
            .filter_map(|p| p.api_key_env.clone())
            .collect()
    }

    /// Resolve a model alias. `None` falls back to `$TINYHAND_MODEL`,
    /// then `default_model`.
    pub fn resolve(&self, alias: Option<&str>) -> Result<ResolvedModel, String> {
        let alias: String = match alias {
            Some(a) => a.to_string(),
            None => match std::env::var("TINYHAND_MODEL") {
                Ok(m) if !m.is_empty() => m,
                _ => self
                    .default_model
                    .clone()
                    .ok_or_else(|| "no model alias given and no default_model configured".to_string())?,
            },
        };
        let def = self.models.get(&alias).ok_or_else(|| {
            let mut keys: Vec<&str> = self.models.keys().map(String::as_str).collect();
            keys.sort();
            format!(
                "unknown model alias '{alias}' (configured: {})",
                if keys.is_empty() { "<none>".to_string() } else { keys.join(", ") }
            )
        })?;
        let provider = self.providers.get(&def.provider).ok_or_else(|| {
            format!("model '{alias}' references unknown provider '{}'", def.provider)
        })?;
        // A provider sets `api_key` (the user config only) or `api_key_env`,
        // never both; the key reaches only this request.
        let api_key = if let Some(key) = &provider.api_key {
            Some(key.clone())
        } else if let Some(env) = &provider.api_key_env {
            Some(
                std::env::var(env).map_err(|_| {
                    format!("api key env var '{env}' is not set (required by provider '{}')", def.provider)
                })?,
            )
        } else {
            None
        };
        Ok(ResolvedModel {
            alias,
            model_id: def.id.clone(),
            wire: provider.wire,
            url: provider.url.clone(),
            api_key,
            reasoning_effort: def.reasoning_effort.clone(),
            max_output_tokens: def.max_output_tokens,
            context_window: def.context_window,
            send_reasoning: def.send_reasoning.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
      "default_model": "sonnet",
      "providers": {
        "anthropic": {
          "wire": "anthropic",
          "url": "https://api.anthropic.com/v1/messages",
          "api_key_env": "ANTHROPIC_API_KEY"
        },
        "local": { "wire": "openai", "url": "http://127.0.0.1:8080/v1/chat/completions", "api_key_env": null }
      },
      "models": {
        "sonnet": { "provider": "anthropic", "id": "claude-sonnet-4-6" },
        "qwen":   { "provider": "local",     "id": "qwen-35b" }
      }
    }"#;

    #[test]
    fn parses_sample_config() {
        let cfg: Config = serde_json::from_str(SAMPLE).unwrap();
        assert_eq!(cfg.default_model.as_deref(), Some("sonnet"));
        assert_eq!(cfg.models.len(), 2);
        assert_eq!(cfg.providers["local"].wire, Wire::Openai);
        assert_eq!(cfg.providers["anthropic"].wire, Wire::Anthropic);
        assert_eq!(cfg.providers["local"].api_key_env, None);
    }

    #[test]
    fn resolves_alias_and_reads_key_from_env() {
        let cfg: Config = serde_json::from_str(SAMPLE).unwrap();
        std::env::set_var("TH_TEST_KEY", "secret123");
        let mut cfg = cfg;
        cfg.providers.get_mut("anthropic").unwrap().api_key_env = Some("TH_TEST_KEY".into());
        let m = cfg.resolve(Some("sonnet")).unwrap();
        assert_eq!(m.model_id, "claude-sonnet-4-6");
        assert_eq!(m.api_key.as_deref(), Some("secret123"));
        assert_eq!(m.wire, Wire::Anthropic);
        std::env::remove_var("TH_TEST_KEY");
    }

    #[test]
    fn missing_key_env_is_an_error() {
        let cfg: Config = serde_json::from_str(SAMPLE).unwrap();
        let err = cfg.resolve(Some("sonnet")).unwrap_err();
        assert!(err.contains("ANTHROPIC_API_KEY"), "{err}");
    }

    #[test]
    fn unknown_alias_lists_configured_models() {
        let cfg: Config = serde_json::from_str(SAMPLE).unwrap();
        let err = cfg.resolve(Some("nope")).unwrap_err();
        assert!(err.contains("qwen") && err.contains("sonnet"), "{err}");
    }

    #[test]
    fn collects_api_key_envs_for_sandbox_stripping() {
        let cfg: Config = serde_json::from_str(SAMPLE).unwrap();
        let mut envs = cfg.api_key_envs();
        envs.sort();
        assert_eq!(envs, vec!["ANTHROPIC_API_KEY".to_string()]);
    }

    #[test]
    fn merge_json_merges_objects_and_replaces_other_values() {
        let mut base = serde_json::json!({
            "providers": {
                "a": { "wire": "openai", "url": "a-url" },
                "b": { "wire": "openai", "url": "b-url" }
            },
            "default_model": "base-model",
            "list": [1, 2, 3]
        });
        let overlay = serde_json::json!({
            "providers": {
                "b": { "url": "b-url-2" },
                "c": { "wire": "anthropic", "url": "c-url" }
            },
            "default_model": "chosen-model",
            "list": [9]
        });
        merge_json(&mut base, overlay);
        // Nested objects merge key by key: a is kept, b is updated, c is added.
        assert_eq!(base["providers"]["a"]["url"], serde_json::json!("a-url"));
        assert_eq!(base["providers"]["b"]["url"], serde_json::json!("b-url-2"));
        assert_eq!(base["providers"]["c"]["url"], serde_json::json!("c-url"));
        // A scalar in the overlay replaces the base's.
        assert_eq!(base["default_model"], serde_json::json!("chosen-model"));
        // An array is replaced, not concatenated.
        assert_eq!(base["list"], serde_json::json!([9]));
    }

    #[test]
    fn resolve_uses_a_direct_api_key() {
        let mut cfg: Config = serde_json::from_str(SAMPLE).unwrap();
        cfg.providers.get_mut("local").unwrap().api_key = Some("file-key".into());
        let m = cfg.resolve(Some("qwen")).unwrap();
        assert_eq!(m.api_key.as_deref(), Some("file-key"));
    }

    #[test]
    fn debug_output_redacts_the_api_key() {
        // A provider holding a key must never print it.
        let mut cfg: Config = serde_json::from_str(SAMPLE).unwrap();
        cfg.providers.get_mut("local").unwrap().api_key = Some("sk-live-secret".into());
        let provider_dbg = format!("{:?}", cfg.providers["local"]);
        assert!(!provider_dbg.contains("sk-live-secret"), "{provider_dbg}");
        assert!(provider_dbg.contains("<redacted>"), "{provider_dbg}");

        // The resolved model carries the same key and must redact it too.
        let model = cfg.resolve(Some("qwen")).unwrap();
        let model_dbg = format!("{:?}", model);
        assert!(!model_dbg.contains("sk-live-secret"), "{model_dbg}");
        assert!(model_dbg.contains("<redacted>"), "{model_dbg}");

        // A provider without a key shows None, not a redaction placeholder.
        cfg.providers.get_mut("local").unwrap().api_key = None;
        let provider_dbg = format!("{:?}", cfg.providers["local"]);
        assert!(provider_dbg.contains("api_key: None"), "{provider_dbg}");
    }
}
