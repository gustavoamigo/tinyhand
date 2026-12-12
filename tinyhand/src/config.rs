//! Provider/model registry: `config.json` loading with env overrides.
//!
//! Precedence: `--config <path>` > `$TINYHAND_CONFIG` >
//! `./.tinyhand/config.json` > `~/.config/tinyhand/config.json`. Secrets
//! stay in environment variables referenced by `api_key_env`.

use std::collections::BTreeMap;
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

#[derive(Debug, Clone, Deserialize)]
pub struct Provider {
    pub wire: Wire,
    pub url: String,
    /// Name of the environment variable holding the API key, if any.
    #[serde(default)]
    pub api_key_env: Option<String>,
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
    /// Fixed threshold; default: context_window - reserve_tokens.
    #[serde(default)]
    pub threshold_tokens: Option<u64>,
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
    /// True when this config is the project config (`./.tinyhand/config.json`),
    /// whose `session_start` names the project script rather than the user's.
    #[serde(skip)]
    pub from_project_config: bool,
}

/// A model alias resolved to everything the agent loop needs.
#[derive(Debug, Clone)]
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

impl Config {
    /// Candidate config paths in precedence order.
    pub fn candidate_paths() -> Vec<PathBuf> {
        let mut paths = Vec::new();
        if let Ok(p) = std::env::var("TINYHAND_CONFIG") {
            if !p.is_empty() {
                paths.push(PathBuf::from(p));
            }
        }
        paths.push(PathBuf::from("./.tinyhand/config.json"));
        if let Ok(home) = std::env::var("HOME") {
            paths.push(Path::new(&home).join(".config/tinyhand/config.json"));
        }
        paths
    }

    /// Load the first existing candidate config. Returns an empty config
    /// when no candidate exists (resolution then fails with guidance).
    pub fn load() -> Result<Config, String> {
        for path in Self::candidate_paths() {
            if path.is_file() {
                let mut cfg = Self::load_from(&path)?;
                if path == Path::new("./.tinyhand/config.json") {
                    // Folder trust is honoured only in the user's own config;
                    // `trusted_folders` in the project config is an error.
                    let named = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
                    let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path)
                        .map_err(|e| format!("cannot read config {}: {e}", path.display()))?)
                        .map_err(|e| format!("invalid config {}: {e}", named.display()))?;
                    if raw.get("trusted_folders").is_some() {
                        return Err(format!(
                            "trusted_folders is honoured only in ~/.config/tinyhand/config.json, not in the project config {}",
                            named.display()
                        ));
                    }
                    cfg.from_project_config = true;
                }
                return Ok(cfg);
            }
        }
        Ok(Config::default())
    }

    pub fn load_from(path: &Path) -> Result<Config, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read config {}: {e}", path.display()))?;
        let mut cfg: Config = serde_json::from_str(&text)
            .map_err(|e| format!("invalid config {}: {e}", path.display()))?;
        cfg.source_path = Some(path.to_path_buf());
        Ok(cfg)
    }

    /// Load the config file named by `--config`. The file must exist and be
    /// readable; tinyhand never falls back to any other config. A relative
    /// path resolves against the directory tinyhand was started in. The file
    /// is the user's choice, like `$TINYHAND_CONFIG`: it is not a project
    /// config, so `session_start` is allowed in it and `trusted_folders` is
    /// simply not honoured here (only `~/.config/tinyhand/config.json` is).
    pub fn load_explicit(path: &Path) -> Result<Config, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("--config {}: {e}", path.display()))?;
        let mut cfg: Config = serde_json::from_str(&text)
            .map_err(|e| format!("--config {}: invalid config: {e}", path.display()))?;
        cfg.source_path = Some(path.to_path_buf());
        Ok(cfg)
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
        let api_key = match &provider.api_key_env {
            Some(env) => Some(
                std::env::var(env)
                    .map_err(|_| format!("api key env var '{env}' is not set (required by provider '{}')", def.provider))?,
            ),
            None => None,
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
    fn tinyhand_config_env_takes_precedence() {
        let dir = std::env::temp_dir().join(format!("th-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.json");
        std::fs::write(&p, SAMPLE).unwrap();
        std::env::set_var("TINYHAND_CONFIG", &p);
        let paths = Config::candidate_paths();
        assert_eq!(paths[0], p);
        let cfg = Config::load().unwrap();
        assert_eq!(cfg.default_model.as_deref(), Some("sonnet"));
        std::env::remove_var("TINYHAND_CONFIG");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_explicit_reads_the_named_file_and_errors_without_it() {
        let dir = std::env::temp_dir().join(format!("th-cfg-expl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.json");
        std::fs::write(&p, SAMPLE).unwrap();
        let cfg = Config::load_explicit(&p).unwrap();
        assert_eq!(cfg.default_model.as_deref(), Some("sonnet"));
        assert_eq!(cfg.source_path.as_deref(), Some(p.as_path()));
        // A missing file is an error naming --config and the path; no fallback.
        let missing = dir.join("nope.json");
        let err = Config::load_explicit(&missing).unwrap_err();
        assert!(err.contains("--config"), "{err}");
        assert!(err.contains("nope.json"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
