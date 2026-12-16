//! Thin HTTP planner provider (`openai-compatible:` endpoints and `muse:<model>` MSP stdio).
//!
//! Keys are supplied from environment variables at call time and are NEVER printed or logged.

use std::time::{Duration, Instant};

use base64::Engine;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::{split_spec, validate_model_policy, Config};
use crate::killswitch::KillSwitch;
use crate::muse::{MuseProvider, MuseSession};
use crate::platform::Frame;

#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("provider policy error: {0}")]
    Policy(String),
    #[error("provider unavailable: {0}")]
    Unavailable(String),
    #[error("HTTP request failed: {0}")]
    Http(String),
    #[error("provider returned HTTP {status}: {body}")]
    Status { status: u16, body: String },
    #[error("provider process error: {0}")]
    Process(String),
    #[error("provider protocol error: {0}")]
    Protocol(String),
    #[error("provider rate/quota limit: {0}")]
    RateLimit(String),
    #[error("provider request aborted: {0}")]
    Aborted(String),
    #[error("provider request timed out: {0}")]
    Timeout(String),
    #[error("malformed response: {0}")]
    Malformed(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Clone)]
pub struct StreamResult {
    pub text: String,
    pub first_token_ms: f64,
    pub total_ms: f64,
    pub model_used: String,
    pub startup_ms: Option<f64>,
}

pub fn redact_secret(text: &str, secret: Option<&str>) -> String {
    let mut out = text.to_string();
    if let Some(key) = secret {
        if key.len() >= 4 {
            out = out.replace(key, "[REDACTED]");
        }
    }
    out
}

pub fn build_chat_payload(
    model: &str,
    messages: &[ChatMessage],
    images: &[&Frame],
    max_tokens: u32,
    stream: bool,
) -> serde_json::Value {
    let mut out: Vec<serde_json::Value> = messages
        .iter()
        .map(|m| serde_json::json!({ "role": m.role, "content": m.content }))
        .collect();

    if !images.is_empty() {
        if out.last().and_then(|m| m.get("role")).and_then(|r| r.as_str()) != Some("user") {
            out.push(serde_json::json!({ "role": "user", "content": "" }));
        }
        let last = out.last_mut().unwrap();
        let text = last.get("content").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let mut parts: Vec<serde_json::Value> = images
            .iter()
            .map(|f| {
                let b64 = base64::engine::general_purpose::STANDARD.encode(&f.jpeg);
                serde_json::json!({
                    "type": "image_url",
                    "image_url": { "url": format!("data:image/jpeg;base64,{b64}") }
                })
            })
            .collect();
        if !text.is_empty() {
            parts.push(serde_json::json!({ "type": "text", "text": text }));
        }
        last["content"] = serde_json::Value::Array(parts);
    }

    let mut payload = serde_json::json!({
        "model": model,
        "messages": out,
        "stream": stream,
        "max_tokens": max_tokens,
        "temperature": 0.2,
    });
    if stream {
        payload["stream_options"] = serde_json::json!({ "include_usage": true });
    }
    payload
}

pub fn parse_sse_delta(data: &str) -> Result<Option<String>, ProviderError> {
    let trimmed = data.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" {
        return Ok(None);
    }
    let val: serde_json::Value =
        serde_json::from_str(trimmed).map_err(|e| ProviderError::Malformed(e.to_string()))?;
    if let Some(err) = val.get("error") {
        let msg = err
            .get("message")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| err.to_string());
        return Err(ProviderError::Malformed(msg));
    }
    let mut chunk = String::new();
    if let Some(choices) = val.get("choices").and_then(|v| v.as_array()) {
        for ch in choices {
            if let Some(s) = ch.get("delta").and_then(|d| d.get("content")).and_then(|c| c.as_str()) {
                chunk.push_str(s);
            } else if let Some(s) = ch.get("message").and_then(|m| m.get("content")).and_then(|c| c.as_str()) {
                chunk.push_str(s);
            }
        }
    }
    if chunk.is_empty() {
        Ok(None)
    } else {
        Ok(Some(chunk))
    }
}

#[derive(Clone)]
pub struct OpenAICompatibleProvider {
    pub vendor: String,
    pub model: String,
    pub base_url: String,
    key_env_vendor: String,
    cfg: Config,
    client: reqwest::Client,
}

impl OpenAICompatibleProvider {
    pub fn from_spec(spec: &str, cfg: &Config) -> Result<Self, ProviderError> {
        validate_model_policy(spec).map_err(|e| ProviderError::Policy(e.to_string()))?;
        let (vendor, model) = split_spec(spec);
        if vendor == "fake" {
            return Ok(Self {
                vendor,
                model: if model.is_empty() { "demo".into() } else { model },
                base_url: String::new(),
                key_env_vendor: "fake".into(),
                cfg: cfg.clone(),
                client: reqwest::Client::new(),
            });
        }
        if model.is_empty() {
            return Err(ProviderError::Policy(format!(
                "provider spec {spec:?} must include a model id (e.g. openai-compatible:gpt-6.2-sol)"
            )));
        }
        let supported = matches!(vendor.as_str(), "openai-compatible" | "ollama" | "lmstudio" | "vllm");
        if !supported {
            return Err(ProviderError::Policy(format!(
                "unsupported provider vendor {vendor:?}; use openai-compatible:<model>, muse:<model>, ollama:<model>, lmstudio:<model>, vllm:<model>, or fake:demo"
            )));
        }
        let base_url = cfg.base_url(&vendor);
        let is_loopback = base_url.contains("127.0.0.1") || base_url.contains("localhost") || base_url.contains("[::1]");
        let mut builder = reqwest::Client::builder().timeout(Duration::from_secs(60));
        if is_loopback {
            builder = builder.no_proxy();
        }
        let client = builder
            .build()
            .map_err(|e| ProviderError::Http(e.to_string()))?;
        Ok(Self {
            key_env_vendor: vendor.clone(),
            vendor,
            model,
            base_url,
            cfg: cfg.clone(),
            client,
        })
    }

    pub fn display_name(&self) -> String {
        format!("{}:{}", self.vendor, self.model)
    }

    fn call_key(&self) -> Option<String> {
        self.cfg.api_key(&self.key_env_vendor)
    }

    pub async fn list_models(&self) -> Result<Vec<String>, ProviderError> {
        if self.vendor == "fake" {
            return Ok(vec!["demo".into()]);
        }
        let key = self.call_key();
        let url = format!("{}/models", self.base_url);
        let mut req = self.client.get(&url).timeout(Duration::from_secs(4));
        if let Some(ref k) = key {
            req = req.bearer_auth(k);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| ProviderError::Http(redact_secret(&e.to_string(), key.as_deref())))?;
        let status = resp.status().as_u16();
        let body = resp.text().await.unwrap_or_default();
        if status != 200 {
            return Err(ProviderError::Status {
                status,
                body: redact_secret(&body.chars().take(200).collect::<String>(), key.as_deref()),
            });
        }
        let val: serde_json::Value =
            serde_json::from_str(&body).map_err(|e| ProviderError::Malformed(e.to_string()))?;
        let ids = val
            .get("data")
            .and_then(|v| v.as_array())
            .ok_or_else(|| ProviderError::Malformed("missing data array".into()))?
            .iter()
            .filter_map(|item| item.get("id").and_then(|v| v.as_str()).map(ToOwned::to_owned))
            .collect();
        Ok(ids)
    }

    pub async fn ping(&self) -> Result<StreamResult, ProviderError> {
        let msgs = vec![ChatMessage {
            role: "user".into(),
            content: "Reply with the single word: ok".into(),
        }];
        self.complete(&msgs, &[], 20).await
    }

    pub async fn complete(
        &self,
        messages: &[ChatMessage],
        images: &[&Frame],
        max_tokens: u32,
    ) -> Result<StreamResult, ProviderError> {
        let t0 = Instant::now();
        if self.vendor == "fake" {
            let text = "move 640 360\nclick 640 360 left\ndone \"Demo dry-run completed\"\n".to_string();
            return Ok(StreamResult {
                text,
                first_token_ms: 1.0,
                total_ms: 2.0,
                model_used: self.display_name(),
                startup_ms: None,
            });
        }
        let key = self.call_key();
        let url = format!("{}/chat/completions", self.base_url);
        let payload = build_chat_payload(&self.model, messages, images, max_tokens, true);
        let mut req = self
            .client
            .post(&url)
            .header("content-type", "application/json")
            .json(&payload);
        if let Some(ref k) = key {
            req = req.bearer_auth(k);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| ProviderError::Http(redact_secret(&e.to_string(), key.as_deref())))?;
        let status = resp.status().as_u16();
        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_lowercase();

        if status != 200 {
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::Status {
                status,
                body: redact_secret(&body.chars().take(300).collect::<String>(), key.as_deref()),
            });
        }

        // Handle non-SSE JSON response gracefully if a compatible server ignored stream=true.
        if content_type.contains("application/json") && !content_type.contains("event-stream") {
            let body = resp
                .text()
                .await
                .map_err(|e| ProviderError::Http(redact_secret(&e.to_string(), key.as_deref())))?;
            let text = parse_sse_delta(&body)?.unwrap_or_default();
            let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
            return Ok(StreamResult {
                text,
                first_token_ms: total_ms,
                total_ms,
                model_used: self.model.clone(),
                startup_ms: None,
            });
        }

        let mut stream = resp.bytes_stream();
        let mut buf = String::new();
        let mut full_text = String::new();
        let mut first_token_ms: Option<f64> = None;

        while let Some(item) = stream.next().await {
            let bytes = item.map_err(|e| ProviderError::Http(redact_secret(&e.to_string(), key.as_deref())))?;
            buf.push_str(&String::from_utf8_lossy(&bytes));
            while let Some(pos) = buf.find('\n') {
                let line = buf[..pos].trim_end_matches('\r').to_string();
                buf.drain(..=pos);
                if let Some(data) = line.strip_prefix("data:") {
                    if let Some(delta) = parse_sse_delta(data)? {
                        if first_token_ms.is_none() {
                            first_token_ms = Some(t0.elapsed().as_secs_f64() * 1000.0);
                        }
                        full_text.push_str(&delta);
                    }
                }
            }
        }
        // Flush any trailing non-newline JSON line
        let rem = buf.trim();
        if let Some(data) = rem.strip_prefix("data:") {
            if let Some(delta) = parse_sse_delta(data)? {
                if first_token_ms.is_none() {
                    first_token_ms = Some(t0.elapsed().as_secs_f64() * 1000.0);
                }
                full_text.push_str(&delta);
            }
        } else if rem.starts_with('{') {
            if let Some(delta) = parse_sse_delta(rem)? {
                if first_token_ms.is_none() {
                    first_token_ms = Some(t0.elapsed().as_secs_f64() * 1000.0);
                }
                full_text.push_str(&delta);
            }
        }

        let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
        Ok(StreamResult {
            text: full_text,
            first_token_ms: first_token_ms.unwrap_or(total_ms),
            total_ms,
            model_used: self.model.clone(),
            startup_ms: None,
        })
    }
}

/// Unified planner provider supporting HTTP (`openai-compatible:`, `ollama:`, `lmstudio:`, `vllm:`, `fake:`)
/// and local Muse Code CLI (`muse:<model>` via MSP stdio).
#[derive(Clone)]
pub enum PlannerProvider {
    OpenAICompatible(OpenAICompatibleProvider),
    Muse(MuseProvider),
}

impl PlannerProvider {
    pub fn from_spec(spec: &str, cfg: &Config) -> Result<Self, ProviderError> {
        validate_model_policy(spec).map_err(|e| ProviderError::Policy(e.to_string()))?;
        let (vendor, _) = split_spec(spec);
        if vendor == "muse" {
            Ok(Self::Muse(MuseProvider::from_spec(spec, cfg)?))
        } else {
            Ok(Self::OpenAICompatible(OpenAICompatibleProvider::from_spec(
                spec, cfg,
            )?))
        }
    }

    pub fn display_name(&self) -> String {
        match self {
            Self::OpenAICompatible(p) => p.display_name(),
            Self::Muse(p) => p.display_name(),
        }
    }

    pub fn endpoint_summary(&self) -> String {
        match self {
            Self::OpenAICompatible(p) => {
                if p.vendor == "fake" {
                    "fake (in-process)".into()
                } else {
                    p.base_url.clone()
                }
            }
            Self::Muse(p) => p.endpoint_summary(),
        }
    }

    pub async fn list_models(&self) -> Result<Vec<String>, ProviderError> {
        match self {
            Self::OpenAICompatible(p) => p.list_models().await,
            Self::Muse(p) => p.list_models().await,
        }
    }

    pub async fn ping(&self) -> Result<StreamResult, ProviderError> {
        match self {
            Self::OpenAICompatible(p) => p.ping().await,
            Self::Muse(p) => p.ping().await,
        }
    }

    pub fn open_session(&self) -> PlannerSession {
        match self {
            Self::OpenAICompatible(p) => PlannerSession::OpenAICompatible(p.clone()),
            Self::Muse(p) => PlannerSession::Muse(p.open_session()),
        }
    }
}

/// Per-run planner session reused across turns (for Muse: one `muse serve` process + MSP session per run).
pub enum PlannerSession {
    OpenAICompatible(OpenAICompatibleProvider),
    Muse(MuseSession),
}

impl PlannerSession {
    pub fn display_name(&self) -> String {
        match self {
            Self::OpenAICompatible(p) => p.display_name(),
            Self::Muse(s) => s.display_name(),
        }
    }

    pub fn session_id(&self) -> Option<&str> {
        match self {
            Self::OpenAICompatible(_) => None,
            Self::Muse(s) => s.session_id(),
        }
    }

    /// Initialize any persistent backend session before Turn 1.
    /// Returns `Some(startup_ms)` for process-backed providers (Muse), `None` for stateless HTTP providers.
    pub async fn start(&mut self, developer_prompt: Option<&str>) -> Result<Option<f64>, ProviderError> {
        match self {
            Self::OpenAICompatible(_) => Ok(None),
            Self::Muse(s) => s.start(developer_prompt).await.map(Some),
        }
    }

    pub async fn complete(
        &mut self,
        messages: &[ChatMessage],
        images: &[&Frame],
        max_tokens: u32,
        killswitch: Option<&KillSwitch>,
    ) -> Result<StreamResult, ProviderError> {
        match self {
            Self::OpenAICompatible(p) => {
                if let Some(ks) = killswitch {
                    if ks.is_stopped() {
                        return Err(ProviderError::Aborted(
                            ks.reason().unwrap_or_else(|| "stopped".into()),
                        ));
                    }
                }
                p.complete(messages, images, max_tokens).await
            }
            Self::Muse(s) => s.complete(messages, images, max_tokens, killswitch).await,
        }
    }

    pub async fn close(&mut self) {
        if let Self::Muse(s) = self {
            s.close().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn builds_vision_payload_with_base64_data_url() {
        let disp = crate::platform::DisplayGeometry {
            display_id: 1,
            x: 0.0,
            y: 0.0,
            width: 1280.0,
            height: 720.0,
            scale: 1.0,
            is_main: true,
        };
        let frame = Frame {
            seq: 1,
            jpeg: vec![0xff, 0xd8, 0xff, 0xd9],
            width: 1280,
            height: 720,
            t_sec: 0.1,
            display: disp,
            changed: true,
            diff: 10.0,
            backend: "dxgi".into(),
            masked_windows: 0,
            grab_ms: 5.0,
            encode_ms: 2.0,
        };
        let msgs = vec![
            ChatMessage {
                role: "system".into(),
                content: "sys".into(),
            },
            ChatMessage {
                role: "user".into(),
                content: "open notepad".into(),
            },
        ];
        let payload = build_chat_payload("gpt-6.2-sol", &msgs, &[&frame], 300, true);
        assert_eq!(payload["model"], "gpt-6.2-sol");
        let parts = payload["messages"][1]["content"].as_array().unwrap();
        assert_eq!(parts[0]["type"], "image_url");
        assert!(parts[0]["image_url"]["url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/jpeg;base64,"));
        assert_eq!(parts[1]["text"], "open notepad");
    }

    #[tokio::test]
    async fn streams_sse_from_mock_http_server_and_redacts_key() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = vec![0u8; 8192];
            let n = sock.read(&mut req_buf).await.unwrap();
            let req_txt = String::from_utf8_lossy(&req_buf[..n]).to_string();
            assert!(req_txt.contains("POST /v1/chat/completions"));
            assert!(req_txt.to_lowercase().contains("authorization: bearer test-secret-xyz"));
            let sse = concat!(
                "HTTP/1.1 200 OK\r\n",
                "Content-Type: text/event-stream\r\n",
                "Connection: close\r\n\r\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"type \\\"hello\\\"\\n\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"done \\\"ok\\\"\"}}]}\n\n",
                "data: [DONE]\n\n"
            );
            sock.write_all(sse.as_bytes()).await.unwrap();
        });

        let mut cfg = Config::default();
        cfg.base_urls
            .insert("openai-compatible".into(), format!("http://{addr}/v1"));
        let env_var = "SKYFALL_TEST_KEY_MOCK_HTTP";
        std::env::set_var(env_var, "test-secret-xyz");
        cfg.key_envs.insert("openai-compatible".into(), vec![env_var.into()]);

        let prov = OpenAICompatibleProvider::from_spec("openai-compatible:gpt-6.2-sol", &cfg).unwrap();
        let res = prov
            .complete(
                &[ChatMessage {
                    role: "user".into(),
                    content: "type hello".into(),
                }],
                &[],
                100,
            )
            .await
            .unwrap();
        server.await.unwrap();
        std::env::remove_var(env_var);

        assert_eq!(res.text, "type \"hello\"\ndone \"ok\"");
        assert_eq!(redact_secret("failed with test-secret-xyz!", Some("test-secret-xyz")), "failed with [REDACTED]!");
    }

    #[test]
    fn planner_provider_validates_muse_specs_and_policy() {
        let cfg = Config::default();
        assert!(matches!(
            PlannerProvider::from_spec("muse:", &cfg),
            Err(ProviderError::Policy(_))
        ));
        assert!(matches!(
            PlannerProvider::from_spec("muse:claude-sonnet-4", &cfg),
            Err(ProviderError::Policy(_))
        ));
        assert!(matches!(
            PlannerProvider::from_spec("muse:gpt-6.3-astra", &cfg),
            Err(ProviderError::Policy(_))
        ));
        let fake = PlannerProvider::from_spec("fake:demo", &cfg).unwrap();
        assert_eq!(fake.display_name(), "fake:demo");
    }
}
