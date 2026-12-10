//! Configuration for K6 Ask with Citations (`<data_dir>/ask.json` + env overrides).

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKind {
    /// OpenAI API and OpenAI-compatible local/cloud servers (Ollama, LM Studio, llama.cpp,
    /// OpenRouter, Groq, DeepSeek, etc.).
    #[default]
    OpenAiCompatible,
    /// Anthropic Messages API (`/v1/messages`).
    Anthropic,
}

impl ProviderKind {
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "openai" | "openai-compatible" | "openai_compatible" | "ollama" | "lmstudio" | "local" => {
                Ok(Self::OpenAiCompatible)
            }
            "anthropic" | "claude" => Ok(Self::Anthropic),
            other => bail!("unknown provider {other:?} (expected 'openai-compatible' or 'anthropic')"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiCompatible => "openai-compatible",
            Self::Anthropic => "anthropic",
        }
    }
}

fn default_top_k() -> usize {
    6
}
fn default_max_chunk_lines() -> usize {
    40
}
fn default_max_tokens() -> u32 {
    1024
}
fn default_temperature() -> f32 {
    0.2
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AskConfig {
    #[serde(default)]
    pub provider: ProviderKind,
    /// Base URL, e.g. `http://localhost:11434/v1`, `https://api.openai.com/v1`, or
    /// `https://api.anthropic.com`.
    pub endpoint: String,
    /// Model identifier, e.g. `qwen2.5:7b`, `gpt-4o-mini`, `claude-sonnet-4-20250514`.
    pub model: String,
    /// Environment variable holding the API key (preferred over storing a raw key on disk).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// Optional raw API key stored in `<data>/ask.json` (never printed unmasked).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default = "default_top_k")]
    pub top_k: usize,
    #[serde(default = "default_max_chunk_lines")]
    pub max_chunk_lines: usize,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
    #[serde(default = "default_temperature")]
    pub temperature: f32,
}

impl Default for AskConfig {
    /// Defaults to a local Ollama endpoint (no API key required).
    fn default() -> Self {
        Self::preset("ollama").unwrap()
    }
}

pub fn config_path(data_dir: &Path) -> PathBuf {
    data_dir.join("ask.json")
}

impl AskConfig {
    /// Named presets for one-command setup (`ollama`, `lmstudio`, `openai`, `anthropic`).
    pub fn preset(name: &str) -> Result<Self> {
        let base = |provider, endpoint: &str, model: &str, api_key_env: Option<&str>| Self {
            provider,
            endpoint: endpoint.to_string(),
            model: model.to_string(),
            api_key_env: api_key_env.map(String::from),
            api_key: None,
            top_k: default_top_k(),
            max_chunk_lines: default_max_chunk_lines(),
            max_tokens: default_max_tokens(),
            temperature: default_temperature(),
        };
        Ok(match name.trim().to_ascii_lowercase().as_str() {
            "ollama" => base(
                ProviderKind::OpenAiCompatible,
                "http://localhost:11434/v1",
                "qwen2.5:7b",
                None,
            ),
            "lmstudio" | "lm-studio" => base(
                ProviderKind::OpenAiCompatible,
                "http://localhost:1234/v1",
                "local-model",
                None,
            ),
            "openai" => base(
                ProviderKind::OpenAiCompatible,
                "https://api.openai.com/v1",
                "gpt-4o-mini",
                Some("OPENAI_API_KEY"),
            ),
            "anthropic" | "claude" => base(
                ProviderKind::Anthropic,
                "https://api.anthropic.com",
                "claude-sonnet-4-20250514",
                Some("ANTHROPIC_API_KEY"),
            ),
            other => bail!(
                "unknown preset {other:?} (available: ollama, lmstudio, openai, anthropic)"
            ),
        })
    }

    /// Load `<data_dir>/ask.json` if present, otherwise return `None`.
    pub fn load_file(data_dir: &Path) -> Option<Self> {
        std::fs::read(config_path(data_dir))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
    }

    /// Load effective config: `<data_dir>/ask.json` (or smart default based on env vars), then
    /// apply `MAGNI_ASK_*` overrides.
    pub fn load_effective(data_dir: &Path) -> Self {
        let mut cfg = Self::load_file(data_dir).unwrap_or_else(|| {
            if std::env::var("OPENAI_API_KEY").is_ok_and(|v| !v.trim().is_empty()) {
                Self::preset("openai").unwrap()
            } else if std::env::var("ANTHROPIC_API_KEY").is_ok_and(|v| !v.trim().is_empty()) {
                Self::preset("anthropic").unwrap()
            } else {
                Self::default()
            }
        });
        cfg.apply_env_overrides();
        cfg
    }

    pub fn apply_env_overrides(&mut self) {
        if let Ok(p) = std::env::var("MAGNI_ASK_PROVIDER") {
            if let Ok(parsed) = ProviderKind::parse(&p) {
                self.provider = parsed;
            }
        }
        if let Ok(ep) = std::env::var("MAGNI_ASK_ENDPOINT") {
            if !ep.trim().is_empty() {
                self.endpoint = ep.trim().to_string();
            }
        }
        if let Ok(m) = std::env::var("MAGNI_ASK_MODEL") {
            if !m.trim().is_empty() {
                self.model = m.trim().to_string();
            }
        }
        if let Ok(k) = std::env::var("MAGNI_ASK_API_KEY") {
            if !k.trim().is_empty() {
                self.api_key = Some(k.trim().to_string());
            }
        }
    }

    pub fn save(&self, data_dir: &Path) -> Result<()> {
        let path = config_path(data_dir);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// True if the endpoint points to loopback (Ollama / LM Studio / llama.cpp), where an API
    /// key is typically optional.
    pub fn is_local_endpoint(&self) -> bool {
        let lower = self.endpoint.trim().to_ascii_lowercase();
        lower.starts_with("http://localhost")
            || lower.starts_with("http://127.0.0.1")
            || lower.starts_with("http://[::1]")
            || lower.starts_with("https://localhost")
            || lower.starts_with("https://127.0.0.1")
    }

    /// Resolve the API key to send: `MAGNI_ASK_API_KEY` / explicit `api_key`, then `api_key_env`,
    /// then standard provider env var (`OPENAI_API_KEY` / `ANTHROPIC_API_KEY`).
    pub fn resolve_api_key(&self) -> Option<String> {
        if let Some(k) = self.api_key.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(k.to_string());
        }
        if let Some(var) = self.api_key_env.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            if let Ok(val) = std::env::var(var) {
                let t = val.trim();
                if !t.is_empty() {
                    return Some(t.to_string());
                }
            }
        }
        let fallback_var = match self.provider {
            ProviderKind::OpenAiCompatible if !self.is_local_endpoint() => Some("OPENAI_API_KEY"),
            ProviderKind::Anthropic => Some("ANTHROPIC_API_KEY"),
            _ => None,
        };
        fallback_var
            .and_then(|v| std::env::var(v).ok())
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    }

    /// Human-readable description of key status without ever leaking the secret.
    pub fn api_key_status(&self) -> String {
        if self.api_key.as_deref().is_some_and(|s| !s.trim().is_empty()) {
            let k = self.api_key.as_deref().unwrap().trim();
            return format!("configured in ask.json ({})", mask_secret(k));
        }
        if let Some(var) = self.api_key_env.as_deref().filter(|s| !s.trim().is_empty()) {
            return if std::env::var(var).is_ok_and(|v| !v.trim().is_empty()) {
                format!("env:{var} (set)")
            } else {
                format!("env:{var} (not set)")
            };
        }
        if self.is_local_endpoint() {
            "none (local endpoint)".to_string()
        } else if self.resolve_api_key().is_some() {
            "env fallback (set)".to_string()
        } else {
            "not set".to_string()
        }
    }
}

pub fn mask_secret(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= 8 {
        "****".to_string()
    } else {
        let prefix: String = chars[..4].iter().collect();
        let suffix: String = chars[chars.len() - 4..].iter().collect();
        format!("{prefix}…{suffix}")
    }
}
