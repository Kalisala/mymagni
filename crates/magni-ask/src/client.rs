//! HTTP LLM clients (OpenAI-compatible and Anthropic Messages API) using OS TLS (SChannel).

use crate::config::{AskConfig, ProviderKind};
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::time::Duration;

pub trait LlmClient: Send + Sync {
    fn model_name(&self) -> &str;
    fn complete(&self, system_prompt: &str, user_prompt: &str) -> Result<String>;
}

pub struct HttpLlmClient {
    config: AskConfig,
}

impl HttpLlmClient {
    pub fn new(config: AskConfig) -> Self {
        Self { config }
    }

    fn build_agent(&self) -> ureq::Agent {
        ureq::Agent::new_with_config(
            ureq::config::Config::builder()
                .timeout_global(Some(Duration::from_secs(90)))
                .http_status_as_error(false)
                .tls_config(
                    ureq::tls::TlsConfig::builder()
                        .provider(ureq::tls::TlsProvider::NativeTls)
                        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                        .build(),
                )
                .build(),
        )
    }

    fn complete_openai(&self, system_prompt: &str, user_prompt: &str) -> Result<String> {
        let api_key = self.config.resolve_api_key();
        if api_key.is_none() && !self.config.is_local_endpoint() {
            let hint = self
                .config
                .api_key_env
                .as_deref()
                .unwrap_or("OPENAI_API_KEY");
            bail!(
                "API key is not set (set environment variable `{hint}` or run `magni ask config --preset ollama` for a local model)"
            );
        }
        let base = self.config.endpoint.trim().trim_end_matches('/');
        let url = if base.ends_with("/chat/completions") {
            base.to_string()
        } else {
            format!("{base}/chat/completions")
        };
        let payload = json!({
            "model": self.config.model,
            "temperature": self.config.temperature,
            "max_tokens": self.config.max_tokens,
            "messages": [
                { "role": "system", "content": system_prompt },
                { "role": "user", "content": user_prompt }
            ]
        });
        let agent = self.build_agent();
        let mut req = agent
            .post(&url)
            .header("Content-Type", "application/json");
        if let Some(key) = api_key {
            req = req.header("Authorization", &format!("Bearer {key}"));
        }
        let mut resp = req.send(&payload.to_string()).map_err(|e| {
            if self.config.is_local_endpoint() {
                anyhow!(
                    "failed to connect to local model at {url}: {e} (is Ollama / LM Studio running?)"
                )
            } else {
                anyhow!("request to {url} failed: {e}")
            }
        })?;
        let status = resp.status().as_u16();
        let body = resp
            .body_mut()
            .read_to_string()
            .context("reading LLM response body")?;
        if !(200..300).contains(&status) {
            bail!("LLM endpoint returned HTTP {status}: {}", extract_api_error(&body));
        }
        let v: Value = serde_json::from_str(&body).context("parsing OpenAI-compatible response")?;
        let text = v["choices"][0]["message"]["content"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("LLM response contained no text in choices[0].message.content"))?;
        Ok(text.to_string())
    }

    fn complete_anthropic(&self, system_prompt: &str, user_prompt: &str) -> Result<String> {
        let Some(api_key) = self.config.resolve_api_key() else {
            let hint = self
                .config
                .api_key_env
                .as_deref()
                .unwrap_or("ANTHROPIC_API_KEY");
            bail!("Anthropic API key is not set (set environment variable `{hint}`)");
        };
        let base = self.config.endpoint.trim().trim_end_matches('/');
        let url = if base.ends_with("/v1/messages") {
            base.to_string()
        } else if base.ends_with("/v1") {
            format!("{base}/messages")
        } else {
            format!("{base}/v1/messages")
        };
        let payload = json!({
            "model": self.config.model,
            "max_tokens": self.config.max_tokens,
            "temperature": self.config.temperature,
            "system": system_prompt,
            "messages": [
                { "role": "user", "content": user_prompt }
            ]
        });
        let agent = self.build_agent();
        let mut resp = agent
            .post(&url)
            .header("Content-Type", "application/json")
            .header("x-api-key", &api_key)
            .header("anthropic-version", "2023-06-01")
            .send(&payload.to_string())
            .with_context(|| format!("request to {url} failed"))?;
        let status = resp.status().as_u16();
        let body = resp
            .body_mut()
            .read_to_string()
            .context("reading Anthropic response body")?;
        if !(200..300).contains(&status) {
            bail!(
                "Anthropic endpoint returned HTTP {status}: {}",
                extract_api_error(&body)
            );
        }
        let v: Value = serde_json::from_str(&body).context("parsing Anthropic response")?;
        let parts: Vec<&str> = v["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect();
        let text = parts.join("\n").trim().to_string();
        if text.is_empty() {
            bail!("Anthropic response contained no text blocks");
        }
        Ok(text)
    }
}

impl LlmClient for HttpLlmClient {
    fn model_name(&self) -> &str {
        &self.config.model
    }

    fn complete(&self, system_prompt: &str, user_prompt: &str) -> Result<String> {
        match self.config.provider {
            ProviderKind::OpenAiCompatible => self.complete_openai(system_prompt, user_prompt),
            ProviderKind::Anthropic => self.complete_anthropic(system_prompt, user_prompt),
        }
    }
}

fn extract_api_error(body: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        if let Some(msg) = v["error"]["message"].as_str() {
            return msg.to_string();
        }
        if let Some(msg) = v["message"].as_str() {
            return msg.to_string();
        }
    }
    let trimmed = body.trim();
    match trimmed.char_indices().nth(240) {
        Some((b, _)) => format!("{}…", &trimmed[..b]),
        None => trimmed.to_string(),
    }
}
