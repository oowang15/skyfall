//! Configuration for Skyfall: defaults -> ~/.config/skyfall/config.toml -> env -> CLI overrides.
//!
//! API keys are NEVER written to disk or serialized into logs: they are read
//! strictly from environment variables at call time.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const DEFAULT_PROVIDER: &str = "openai-compatible:gpt-6.2-sol";
pub const DEFAULT_DECIDER: &str = "local";
pub const DEFAULT_OCX_BASE_URL: &str = "http://127.0.0.1:10100/v1";

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse config {path}: {source}")]
    Toml {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    #[error("disallowed model {model:?}: {reason}")]
    DisallowedModel { model: String, reason: String },
    #[error("invalid configuration: {0}")]
    Invalid(String),
}

#[derive(Debug, Clone, Deserialize, Default)]
struct FileConfig {
    provider: Option<String>,
    decider: Option<String>,
    dry_run: Option<bool>,
    allow_browser: Option<bool>,
    confirmations: Option<bool>,
    max_edge: Option<u32>,
    fps: Option<f64>,
    jpeg_quality: Option<u8>,
    change_threshold: Option<f64>,
    heartbeat_s: Option<f64>,
    max_turns: Option<usize>,
    max_seconds: Option<f64>,
    max_tokens: Option<u32>,
    display: Option<u32>,
    runs_dir: Option<String>,
    exclude_apps: Option<Vec<String>>,
    base_urls: Option<HashMap<String, String>>,
    keys: Option<HashMap<String, String>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Config {
    pub provider: String,
    pub decider: String,
    pub dry_run: bool,
    pub allow_browser: bool,
    pub confirmations: bool,
    pub max_edge: u32,
    pub fps: f64,
    pub jpeg_quality: u8,
    pub change_threshold: f64,
    pub heartbeat_s: f64,
    pub max_turns: usize,
    pub max_seconds: f64,
    pub max_tokens: u32,
    pub display: u32,
    pub runs_dir: PathBuf,
    pub exclude_apps: Vec<String>,
    pub base_urls: HashMap<String, String>,
    /// Env var names only (never secret values!).
    pub key_envs: HashMap<String, Vec<String>>,
}

impl Default for Config {
    fn default() -> Self {
        let mut base_urls = HashMap::new();
        base_urls.insert("openai-compatible".into(), DEFAULT_OCX_BASE_URL.into());
        base_urls.insert("ollama".into(), "http://127.0.0.1:11434/v1".into());
        base_urls.insert("lmstudio".into(), "http://127.0.0.1:1234/v1".into());
        base_urls.insert("vllm".into(), "http://127.0.0.1:8000/v1".into());

        let mut key_envs = HashMap::new();
        key_envs.insert(
            "openai-compatible".into(),
            vec!["OPENAI_COMPATIBLE_API_KEY".into(), "OPENCODEX_API_KEY".into()],
        );
        key_envs.insert("ollama".into(), vec!["OLLAMA_API_KEY".into()]);
        key_envs.insert("lmstudio".into(), vec!["LMSTUDIO_API_KEY".into()]);
        key_envs.insert("vllm".into(), vec!["VLLM_API_KEY".into()]);

        Self {
            provider: DEFAULT_PROVIDER.into(),
            decider: DEFAULT_DECIDER.into(),
            dry_run: true,
            allow_browser: false,
            confirmations: true,
            max_edge: 1280,
            fps: 4.0,
            jpeg_quality: 70,
            change_threshold: 1.5,
            heartbeat_s: 2.0,
            max_turns: 6,
            max_seconds: 120.0,
            max_tokens: 600,
            display: 0,
            runs_dir: PathBuf::from("runs"),
            exclude_apps: Vec::new(),
            base_urls,
            key_envs,
        }
    }
}

pub fn split_spec(spec: &str) -> (String, String) {
    match spec.split_once(':') {
        Some((v, m)) => (v.trim().to_lowercase(), m.trim().to_string()),
        None => (spec.trim().to_lowercase(), String::new()),
    }
}

/// Enforce model policy: disallow Astra and Claude model specs.
pub fn validate_model_policy(spec: &str) -> Result<(), ConfigError> {
    let (vendor, model) = split_spec(spec);
    let combined = format!("{vendor}:{model}").to_lowercase();
    if combined.contains("astra") {
        return Err(ConfigError::DisallowedModel {
            model: spec.into(),
            reason: "Astra models are disallowed by policy; use another OpenAI-compatible or Muse model".into(),
        });
    }
    if vendor == "anthropic" || vendor == "claude" || combined.contains("claude") {
        return Err(ConfigError::DisallowedModel {
            model: spec.into(),
            reason: "Claude models are disallowed by host policy; use a non-Claude vision model such as openai-compatible:gpt-6.2-sol".into(),
        });
    }
    Ok(())
}

pub fn user_config_path() -> Option<PathBuf> {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)?;
    Some(home.join(".config").join("skyfall").join("config.toml"))
}

impl Config {
    pub fn load(explicit_path: Option<&Path>) -> Result<Self, ConfigError> {
        let mut cfg = Self::default();
        if let Some(path) = explicit_path {
            cfg.apply_file(path)?;
        } else if let Some(user_path) = user_config_path() {
            if user_path.is_file() {
                cfg.apply_file(&user_path)?;
            }
        }
        cfg.apply_env();
        Ok(cfg)
    }

    fn apply_file(&mut self, path: &Path) -> Result<(), ConfigError> {
        let raw = std::fs::read_to_string(path).map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        // Strip UTF-8 BOM if present (PowerShell 5.1 writes BOM with -Encoding UTF8).
        let text = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
        let fc: FileConfig = toml::from_str(text).map_err(|source| ConfigError::Toml {
            path: path.to_path_buf(),
            source,
        })?;
        if let Some(v) = fc.provider {
            self.provider = v;
        }
        if let Some(v) = fc.decider {
            self.decider = v;
        }
        if let Some(v) = fc.dry_run {
            self.dry_run = v;
        }
        if let Some(v) = fc.allow_browser {
            self.allow_browser = v;
        }
        if let Some(v) = fc.confirmations {
            self.confirmations = v;
        }
        if let Some(v) = fc.max_edge {
            self.max_edge = v;
        }
        if let Some(v) = fc.fps {
            self.fps = v;
        }
        if let Some(v) = fc.jpeg_quality {
            self.jpeg_quality = v;
        }
        if let Some(v) = fc.change_threshold {
            self.change_threshold = v;
        }
        if let Some(v) = fc.heartbeat_s {
            self.heartbeat_s = v;
        }
        if let Some(v) = fc.max_turns {
            self.max_turns = v;
        }
        if let Some(v) = fc.max_seconds {
            self.max_seconds = v;
        }
        if let Some(v) = fc.max_tokens {
            self.max_tokens = v;
        }
        if let Some(v) = fc.display {
            self.display = v;
        }
        if let Some(v) = fc.runs_dir {
            self.runs_dir = PathBuf::from(v);
        }
        if let Some(v) = fc.exclude_apps {
            self.exclude_apps.extend(v);
        }
        if let Some(urls) = fc.base_urls {
            for (k, v) in urls {
                self.base_urls.insert(k.to_lowercase(), v);
            }
        }
        if let Some(keys) = fc.keys {
            for (k, env_name) in keys {
                let list = self.key_envs.entry(k.to_lowercase()).or_default();
                list.retain(|x| x != &env_name);
                list.insert(0, env_name);
            }
        }
        Ok(())
    }

    fn apply_env(&mut self) {
        if let Ok(v) = std::env::var("SKYFALL_PROVIDER") {
            if !v.trim().is_empty() {
                self.provider = v.trim().to_string();
            }
        }
        if let Ok(v) = std::env::var("SKYFALL_DECIDER") {
            if !v.trim().is_empty() {
                self.decider = v.trim().to_string();
            }
        }
        if let Ok(v) = std::env::var("SKYFALL_OPENAI_COMPATIBLE_BASE_URL")
            .or_else(|_| std::env::var("FREEFALL_OPENAI_COMPATIBLE_BASE_URL"))
        {
            if !v.trim().is_empty() {
                self.base_urls
                    .insert("openai-compatible".into(), v.trim().trim_end_matches('/').to_string());
            }
        }
    }

    pub fn base_url(&self, vendor: &str) -> String {
        let env_name = format!("SKYFALL_{}_BASE_URL", vendor.to_uppercase().replace('-', "_"));
        if let Ok(v) = std::env::var(&env_name) {
            if !v.trim().is_empty() {
                return v.trim().trim_end_matches('/').to_string();
            }
        }
        self.base_urls
            .get(&vendor.to_lowercase())
            .cloned()
            .unwrap_or_else(|| DEFAULT_OCX_BASE_URL.to_string())
            .trim_end_matches('/')
            .to_string()
    }

    /// Read API key from environment at call time (never cached or logged).
    pub fn api_key(&self, vendor: &str) -> Option<String> {
        let envs = self
            .key_envs
            .get(&vendor.to_lowercase())
            .or_else(|| self.key_envs.get("openai-compatible"))?;
        for name in envs {
            if let Ok(val) = std::env::var(name) {
                if !val.trim().is_empty() {
                    return Some(val);
                }
            }
        }
        None
    }

    /// Name of the env var supplying the key (never the value!).
    pub fn api_key_source(&self, vendor: &str) -> Option<String> {
        let envs = self
            .key_envs
            .get(&vendor.to_lowercase())
            .or_else(|| self.key_envs.get("openai-compatible"))?;
        for name in envs {
            if let Ok(val) = std::env::var(name) {
                if !val.trim().is_empty() {
                    return Some(name.clone());
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_rejects_astra_and_claude_allows_sol() {
        assert!(validate_model_policy("openai-compatible:gpt-6.2-sol").is_ok());
        assert!(validate_model_policy("openai-compatible:qwen3.6-plus").is_ok());
        assert!(validate_model_policy("openai-compatible:gpt-6.3-astra").is_err());
        assert!(validate_model_policy("anthropic:claude-sonnet-4").is_err());
        assert!(validate_model_policy("openai-compatible:anthropic/claude-haiku").is_err());
    }

    #[test]
    fn defaults_are_dry_run_local_decider_and_ocx() {
        let cfg = Config::default();
        assert!(cfg.dry_run);
        assert!(!cfg.allow_browser);
        assert_eq!(cfg.provider, "openai-compatible:gpt-6.2-sol");
        assert_eq!(cfg.decider, "local");
        assert_eq!(cfg.base_url("openai-compatible"), "http://127.0.0.1:10100/v1");
    }
}
