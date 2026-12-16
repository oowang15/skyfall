//! Muse Code CLI planner provider (`muse:<model>`) over MSP (Muse Session Protocol) stdio.
//!
//! Strictly compliant with Meta / Muse Code CLI policy:
//! - Drives the signed-in local `muse` binary via `muse serve` NDJSON JSON-RPC 2.0 over stdio.
//! - Never extracts credentials and never calls the Meta Model API directly.
//! - Safety guardrail: NEVER passes `--yolo`, `--disable-sandbox`,
//!   or `--disable-approval`.
//! - Keeps every spawned process hidden (`CREATE_NO_WINDOW` on Windows) and reaps children
//!   cleanly on close, Esc-twice stop, or drop.

use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;

use crate::config::{split_spec, validate_model_policy, Config};
use crate::killswitch::KillSwitch;
use crate::platform::Frame;
use crate::provider::{ChatMessage, ProviderError, StreamResult};

/// Machine identifier matching `^[a-z0-9_]+$` required by MSP SS1.4.1.
pub const MUSE_CLIENT_NAME: &str = "skyfall_muse_provider";
pub const MUSE_CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Default reasoning effort for fast Skyfall planning turns (`none` is rejected by Meta provider).
pub const DEFAULT_MUSE_REASONING_EFFORT: &str = "minimal";
pub const VALID_MUSE_REASONING_EFFORTS: &[&str] = &[
    "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];

/// CLI flags that MUST NEVER be passed to `muse`.
pub const FORBIDDEN_MUSE_ARGS: &[&str] = &["--yolo", "--disable-sandbox", "--disable-approval"];

const DEFAULT_TURN_TIMEOUT_SECS: u64 = 90;
const SHUTDOWN_GRACE_MS: u64 = 3_000;
const CANCEL_WAIT_MS: u64 = 1_500;
const STDERR_MAX_LINES: usize = 40;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static UUIDV7_STATE: AtomicU64 = AtomicU64::new(0);

/// Mint a strictly monotonic RFC 9562 UUIDv7 string for MSP `commandId` (SS3.1.1).
pub fn mint_uuid_v7() -> String {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    // Pack 48-bit timestamp + 12-bit monotonic sequence into one u64: (ms << 12) | seq.
    let (ts_ms, seq) = loop {
        let prev = UUIDV7_STATE.load(Ordering::Relaxed);
        let prev_ms = prev >> 12;
        let prev_seq = prev & 0x0fff;
        let (next_ms, next_seq) = if now_ms > prev_ms {
            (now_ms, 0u64)
        } else if prev_seq < 0x0fff {
            (prev_ms, prev_seq + 1)
        } else {
            (prev_ms + 1, 0u64)
        };
        let next = (next_ms << 12) | next_seq;
        if UUIDV7_STATE
            .compare_exchange_weak(prev, next, Ordering::SeqCst, Ordering::Relaxed)
            .is_ok()
        {
            break (next_ms, next_seq as u16);
        }
    };

    let mut bytes = *uuid::Uuid::new_v4().as_bytes();
    bytes[0] = ((ts_ms >> 40) & 0xff) as u8;
    bytes[1] = ((ts_ms >> 32) & 0xff) as u8;
    bytes[2] = ((ts_ms >> 24) & 0xff) as u8;
    bytes[3] = ((ts_ms >> 16) & 0xff) as u8;
    bytes[4] = ((ts_ms >> 8) & 0xff) as u8;
    bytes[5] = (ts_ms & 0xff) as u8;
    bytes[6] = 0x70 | (((seq >> 8) & 0x0f) as u8);
    bytes[7] = (seq & 0xff) as u8;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes).hyphenated().to_string()
}

/// Normalize a requested Muse reasoning effort tier; falls back to `"minimal"`.
pub fn normalize_reasoning_effort(raw: Option<&str>) -> String {
    if let Some(val) = raw {
        let low = val.trim().to_lowercase();
        if VALID_MUSE_REASONING_EFFORTS.contains(&low.as_str()) {
            return low;
        }
    }
    DEFAULT_MUSE_REASONING_EFFORT.to_string()
}

/// Build the exact `muse serve` arguments for Skyfall's read-only planning host.
///
/// Never includes `--yolo`, `--disable-sandbox`, or `--disable-approval`.
pub fn build_muse_serve_args(effort: &str) -> Vec<String> {
    let eff = normalize_reasoning_effort(Some(effort));
    vec![
        "serve".into(),
        "--no-session-log".into(),
        "--disable-write".into(),
        "--disable-shell".into(),
        "--disable-request-user-input".into(),
        "--preset".into(),
        "empty".into(),
        "-c".into(),
        "hooks.enabled=false".into(),
        "-c".into(),
        "plugins.enabled=false".into(),
        "-c".into(),
        "prompt.surfaces.skills=false".into(),
        "-c".into(),
        "prompt.surfaces.memories=false".into(),
        "-c".into(),
        "prompt.surfaces.rules=false".into(),
        "-c".into(),
        "prompt.surfaces.personal_context=false".into(),
        "-c".into(),
        "prompt.surfaces.reminders=false".into(),
        "-c".into(),
        format!("reasoning_effort=\"{eff}\""),
    ]
}

/// Guardrail check enforced before every `muse` spawn.
pub fn validate_muse_args(args: &[String]) -> Result<(), ProviderError> {
    for arg in args {
        let low = arg.trim().to_lowercase();
        for forbidden in FORBIDDEN_MUSE_ARGS {
            if low == *forbidden || low.starts_with(&format!("{forbidden}=")) {
                return Err(ProviderError::Policy(format!(
                    "forbidden Muse CLI argument {arg:?} (guardrail forbids --yolo / --disable-sandbox / --disable-approval)"
                )));
            }
        }
    }
    Ok(())
}

/// Resolve the local `muse` binary from env override, standard install paths, or PATH.
pub fn resolve_muse_bin_with(
    env_override: Option<&str>,
    home: Option<&Path>,
    path_var: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(ov) = env_override.map(str::trim).filter(|s| !s.is_empty()) {
        let p = PathBuf::from(ov);
        return p.is_file().then_some(p);
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(h) = home {
        let win_dir = h.join("AppData").join("Local").join("Programs").join("muse");
        let version_file = win_dir.join(".muse-version");
        if let Ok(raw) = std::fs::read_to_string(&version_file) {
            let ver = raw.trim();
            if !ver.is_empty()
                && ver
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            {
                candidates.push(win_dir.join(format!("muse-bin-{ver}.exe")));
            }
        }
        candidates.push(win_dir.join("muse.cmd"));
        candidates.push(win_dir.join("muse"));
        candidates.push(h.join(".local").join("bin").join("muse"));
    }
    candidates.push(PathBuf::from("/usr/local/bin/muse"));

    if let Some(found) = candidates.into_iter().find(|p| p.is_file()) {
        return Some(found);
    }

    if let Some(path_os) = path_var {
        for dir in std::env::split_paths(path_os) {
            for name in ["muse.exe", "muse.cmd", "muse"] {
                let p = dir.join(name);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

pub fn resolve_muse_bin() -> Option<PathBuf> {
    let env_override = std::env::var("SKYFALL_MUSE_BIN")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("MUSE_BIN")
                .ok()
                .filter(|s| !s.trim().is_empty())
        });
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from);
    let path_var = std::env::var_os("PATH");
    resolve_muse_bin_with(env_override.as_deref(), home.as_deref(), path_var.as_deref())
}

/// Split Skyfall `ChatMessage`s into an optional developer/system prompt and the user turn text.
pub fn split_muse_messages(messages: &[ChatMessage]) -> Result<(Option<String>, String), ProviderError> {
    let mut sys_parts: Vec<&str> = Vec::new();
    let mut conv: Vec<(&str, &str)> = Vec::new();
    for msg in messages {
        let text = msg.content.trim();
        if text.is_empty() {
            continue;
        }
        if msg.role == "system" {
            sys_parts.push(text);
        } else if matches!(msg.role.as_str(), "user" | "assistant") {
            conv.push((msg.role.as_str(), text));
        }
    }
    let dev_prompt = if sys_parts.is_empty() {
        None
    } else {
        Some(sys_parts.join("\n\n"))
    };
    if conv.is_empty() {
        return Err(ProviderError::Malformed(
            "Muse provider: messages contain no user/assistant prompt text".into(),
        ));
    }
    let prompt = if conv.len() == 1 && conv[0].0 == "user" {
        conv[0].1.to_string()
    } else {
        conv.into_iter()
            .map(|(role, text)| {
                if role == "user" {
                    format!("User:\n{text}")
                } else {
                    format!("Assistant:\n{text}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    };
    Ok((dev_prompt, prompt))
}

pub fn build_initialize_request(id: u64) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "initialize",
        "params": {
            "clientInfo": {
                "name": MUSE_CLIENT_NAME,
                "version": MUSE_CLIENT_VERSION,
            },
            "capabilities": {
                "userInputDialogs": false,
            }
        }
    })
}

pub fn build_initialized_notification() -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "initialized"
    })
}

pub fn build_model_list_request(id: u64) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "model/list",
        "params": {}
    })
}

pub fn build_session_start_request(
    id: u64,
    command_id: &str,
    workspace_root: &str,
    model_id: &str,
    developer_prompt: Option<&str>,
) -> Value {
    let mut params = json!({
        "commandId": command_id,
        "workspaceRoot": workspace_root,
        "modelId": model_id,
    });
    if let Some(dev) = developer_prompt.map(str::trim).filter(|s| !s.is_empty()) {
        params["config"] = json!({ "developerPrompt": dev });
    }
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/start",
        "params": params,
    })
}

pub fn build_turn_start_request(
    id: u64,
    command_id: &str,
    session_id: &str,
    prompt: &str,
    images: &[&Frame],
    reasoning_effort: Option<&str>,
) -> Value {
    let mut input: Vec<Value> = Vec::with_capacity(images.len() + 1);
    for frame in images {
        let b64 = base64::engine::general_purpose::STANDARD.encode(&frame.jpeg);
        let mut part = json!({
            "type": "image",
            "mediaType": "image/jpeg",
            "base64Data": b64,
        });
        if frame.width > 0 && frame.height > 0 {
            part["width"] = json!(frame.width);
            part["height"] = json!(frame.height);
        }
        input.push(part);
    }
    input.push(json!({
        "type": "text",
        "text": prompt,
    }));

    let mut params = json!({
        "commandId": command_id,
        "sessionId": session_id,
        "input": input,
    });
    if let Some(eff) = reasoning_effort {
        params["reasoningEffort"] = json!(normalize_reasoning_effort(Some(eff)));
    }
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "turn/start",
        "params": params,
    })
}

pub fn build_turn_cancel_request(
    id: u64,
    command_id: &str,
    session_id: &str,
    turn_id: Option<&str>,
) -> Value {
    let mut params = json!({
        "commandId": command_id,
        "sessionId": session_id,
    });
    if let Some(tid) = turn_id {
        params["turnId"] = json!(tid);
    }
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "turn/cancel",
        "params": params,
    })
}

pub fn parse_model_list_result(val: &Value) -> Result<Vec<String>, ProviderError> {
    let models = val
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| ProviderError::Malformed("MSP model/list missing models array".into()))?;
    let ids = models
        .iter()
        .filter_map(|m| m.get("modelId").and_then(Value::as_str).map(ToOwned::to_owned))
        .collect();
    Ok(ids)
}

pub fn map_msp_rpc_error(err: &Value) -> ProviderError {
    let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32000);
    let message = err
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("unknown MSP error");
    let data = err.get("data");
    let kind = data.and_then(|d| d.get("kind")).and_then(Value::as_str);
    let retryable = data.and_then(|d| d.get("retryable")).and_then(Value::as_bool);

    let detail = match (kind, retryable) {
        (Some(k), Some(r)) => format!("MSP error {k} ({code}, retryable={r}): {message}"),
        (Some(k), None) => format!("MSP error {k} ({code}): {message}"),
        (None, _) => format!("MSP error ({code}): {message}"),
    };

    if matches!(kind, Some("overloaded" | "backpressured")) {
        ProviderError::RateLimit(detail)
    } else if matches!(kind, Some("cancelled" | "interrupted")) {
        ProviderError::Aborted(detail)
    } else {
        ProviderError::Protocol(detail)
    }
}

pub fn map_turn_completed_outcome(
    params: &Value,
    canceled_for_fg_done: bool,
    aborted_by_user: bool,
) -> Result<(), ProviderError> {
    if aborted_by_user {
        return Err(ProviderError::Aborted("Muse turn stopped by kill switch".into()));
    }
    let terminal = params
        .get("terminal")
        .and_then(Value::as_str)
        .unwrap_or("completed");
    match terminal {
        "completed" => Ok(()),
        "cancelled" if canceled_for_fg_done => Ok(()),
        "cancelled" => Err(ProviderError::Aborted("Muse turn cancelled".into())),
        other => {
            let err = params.get("error");
            let kind = err.and_then(|e| e.get("kind")).and_then(Value::as_str);
            let msg = err
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .or_else(|| params.get("reason").and_then(Value::as_str))
                .unwrap_or_else(|| {
                    if other == "failed" {
                        "Muse turn failed"
                    } else {
                        "Muse turn ended abnormally"
                    }
                });

            if let Some(quota) = err.and_then(|e| e.get("quota")) {
                let limit_kind = quota
                    .get("limitKind")
                    .and_then(Value::as_str)
                    .unwrap_or("quota");
                return Err(ProviderError::RateLimit(format!(
                    "Muse quota limit ({limit_kind}): {msg}"
                )));
            }
            if params.get("finishReason").and_then(Value::as_str) == Some("content_filter") {
                return Err(ProviderError::Protocol(format!(
                    "Muse content filter refusal: {msg}"
                )));
            }
            let prefix = kind.map(|k| format!("{k}: ")).unwrap_or_default();
            Err(ProviderError::Protocol(format!(
                "{prefix}{msg} (terminal={other})"
            )))
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct MuseItemState {
    pub item_id: String,
    pub kind: String,
    pub message_phase: Option<String>,
    pub status: Option<String>,
    pub text: Option<String>,
    pub revision: u64,
}

impl MuseItemState {
    pub fn from_value(v: &Value) -> Option<Self> {
        let item_id = v.get("itemId").and_then(Value::as_str)?.to_string();
        let kind = v
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let message_phase = v
            .get("messagePhase")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let status = v.get("status").and_then(Value::as_str).map(ToOwned::to_owned);
        let text = v.get("text").and_then(Value::as_str).map(ToOwned::to_owned);
        let revision = v.get("revision").and_then(Value::as_u64).unwrap_or(0);
        Some(Self {
            item_id,
            kind,
            message_phase,
            status,
            text,
            revision,
        })
    }

    pub fn is_final_agent_message(&self) -> bool {
        self.kind == "agentMessage"
            && self.message_phase.as_deref() != Some("commentary")
            && self.status.as_deref() != Some("failed")
    }
}

/// Select the authoritative final answer text from collected MSP items.
pub fn pick_final_answer_text(items: &[MuseItemState]) -> Option<String> {
    let mut best: Option<String> = None;
    for item in items {
        if !item.is_final_agent_message() {
            continue;
        }
        if let Some(ref txt) = item.text {
            best = Some(txt.clone());
        }
    }
    best
}

pub fn classify_exit_error(exit_code: Option<i32>, stderr_tail: &[String]) -> ProviderError {
    let kind = match exit_code {
        Some(2) => "usage error (exit 2)",
        Some(3) => "config error (exit 3)",
        Some(4) => "lease unavailable (exit 4)",
        Some(5) => "SDK surface unavailable (exit 5)",
        Some(code) => {
            let tail = format_stderr_tail(stderr_tail);
            return ProviderError::Process(format!("Muse host exited with code {code}{tail}"));
        }
        None => "terminated unexpectedly",
    };
    let tail = format_stderr_tail(stderr_tail);
    ProviderError::Process(format!("Muse host {kind}{tail}"))
}

fn format_stderr_tail(stderr_tail: &[String]) -> String {
    let non_empty: Vec<&str> = stderr_tail
        .iter()
        .map(String::as_str)
        .filter(|l| !l.trim().is_empty())
        .collect();
    if non_empty.is_empty() {
        return String::new();
    }
    let start = non_empty.len().saturating_sub(5);
    format!("\nMuse stderr:\n{}", non_empty[start..].join("\n"))
}

/// Generic NDJSON JSON-RPC 2.0 MSP connection over any async reader/writer pair.
pub struct MspConn<R, W> {
    reader: R,
    writer: W,
    next_id: u64,
    buffered_notifications: VecDeque<Value>,
}

impl<R, W> MspConn<R, W>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    pub fn new(reader: R, writer: W) -> Self {
        Self {
            reader,
            writer,
            next_id: 1,
            buffered_notifications: VecDeque::new(),
        }
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    async fn write_frame(&mut self, frame: &Value) -> Result<(), ProviderError> {
        let mut line = serde_json::to_string(frame)
            .map_err(|e| ProviderError::Protocol(format!("serialize MSP frame: {e}")))?;
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .await
            .map_err(|e| ProviderError::Process(format!("MSP stdin write failed: {e}")))?;
        self.writer
            .flush()
            .await
            .map_err(|e| ProviderError::Process(format!("MSP stdin flush failed: {e}")))?;
        Ok(())
    }

    async fn read_frame(&mut self) -> Result<Option<Value>, ProviderError> {
        loop {
            let mut line = String::new();
            let n = self
                .reader
                .read_line(&mut line)
                .await
                .map_err(|e| ProviderError::Process(format!("MSP stdout read failed: {e}")))?;
            if n == 0 {
                return Ok(None);
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let val: Value = serde_json::from_str(trimmed)
                .map_err(|e| ProviderError::Malformed(format!("invalid MSP JSON frame: {e}")))?;
            return Ok(Some(val));
        }
    }

    async fn reply_to_server_request(&mut self, req: &Value) -> Result<(), ProviderError> {
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let resp = if matches!(method, "approval/request" | "userInput/request") {
            // Receipt only (MSP SS5.3.3); never approves tool calls (default-deny).
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {}
            })
        } else {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32601,
                    "message": format!("method not found: {method}"),
                    "data": { "kind": "methodNotFound", "retryable": false }
                }
            })
        };
        self.write_frame(&resp).await
    }

    async fn request_with_frame(&mut self, frame: Value) -> Result<Value, ProviderError> {
        let expected_id = frame
            .get("id")
            .cloned()
            .ok_or_else(|| ProviderError::Protocol("MSP request missing id".into()))?;
        self.write_frame(&frame).await?;
        loop {
            let Some(msg) = self.read_frame().await? else {
                return Err(ProviderError::Process(
                    "Muse host closed stdout before answering request".into(),
                ));
            };
            let has_id = msg.get("id").is_some();
            let has_method = msg.get("method").is_some();
            if has_id && has_method {
                self.reply_to_server_request(&msg).await?;
                continue;
            }
            if has_id && !has_method {
                if msg.get("id") == Some(&expected_id) {
                    if let Some(err) = msg.get("error") {
                        return Err(map_msp_rpc_error(err));
                    }
                    return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
                }
                // Response for a background/fire-and-forget request (e.g. turn/cancel): ignore.
                continue;
            }
            if has_method {
                self.buffered_notifications.push_back(msg);
            }
        }
    }

    pub async fn initialize(&mut self) -> Result<Value, ProviderError> {
        let id = self.alloc_id();
        let res = self.request_with_frame(build_initialize_request(id)).await?;
        if res
            .get("schema")
            .and_then(|s| s.get("fingerprint"))
            .and_then(Value::as_str)
            .is_none()
        {
            return Err(ProviderError::Malformed(
                "MSP initialize result missing schema.fingerprint".into(),
            ));
        }
        self.write_frame(&build_initialized_notification()).await?;
        Ok(res)
    }

    pub async fn list_models(&mut self) -> Result<Vec<String>, ProviderError> {
        let id = self.alloc_id();
        let res = self.request_with_frame(build_model_list_request(id)).await?;
        parse_model_list_result(&res)
    }

    pub async fn start_session(
        &mut self,
        workspace_root: &str,
        model_id: &str,
        developer_prompt: Option<&str>,
    ) -> Result<String, ProviderError> {
        let id = self.alloc_id();
        let cmd_id = mint_uuid_v7();
        let frame =
            build_session_start_request(id, &cmd_id, workspace_root, model_id, developer_prompt);
        let res = self.request_with_frame(frame).await?;
        let session_id = res
            .get("session")
            .and_then(|s| s.get("sessionId"))
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ProviderError::Malformed("MSP session/start result missing session.sessionId".into())
            })?;
        Ok(session_id.to_string())
    }

    async fn send_turn_cancel(&mut self, session_id: &str, turn_id: Option<&str>) -> Result<(), ProviderError> {
        let id = self.alloc_id();
        let cmd_id = mint_uuid_v7();
        let frame = build_turn_cancel_request(id, &cmd_id, session_id, turn_id);
        self.write_frame(&frame).await
    }

    /// Execute one MSP turn on an already-started session, streaming `item/delta` until completion.
    pub async fn run_turn(
        &mut self,
        session_id: &str,
        model_id: &str,
        prompt: &str,
        images: &[&Frame],
        reasoning_effort: Option<&str>,
        turn_timeout: Duration,
        killswitch: Option<&KillSwitch>,
    ) -> Result<StreamResult, ProviderError> {
        if let Some(ks) = killswitch {
            if ks.is_stopped() {
                return Err(ProviderError::Aborted(
                    ks.reason().unwrap_or_else(|| "stopped".into()),
                ));
            }
        }

        let t0 = Instant::now();
        let req_id = self.alloc_id();
        let cmd_id = mint_uuid_v7();
        let frame = build_turn_start_request(
            req_id,
            &cmd_id,
            session_id,
            prompt,
            images,
            reasoning_effort,
        );
        let ack = self.request_with_frame(frame).await?;
        let active_turn_id = ack
            .get("turnId")
            .and_then(Value::as_str)
            .unwrap_or(&cmd_id)
            .to_string();

        let mut items: Vec<MuseItemState> = Vec::new();
        let mut item_index: HashMap<String, usize> = HashMap::new();
        let mut unattributed_deltas: HashMap<String, (f64, String)> = HashMap::new();
        let mut streamed_text = String::new();
        let mut first_token_ms: Option<f64> = None;
        let mut canceled_for_fg_done = false;
        let mut aborted_by_user = false;
        let mut timed_out = false;
        let mut cancel_deadline: Option<Instant> = None;
        let turn_deadline = Instant::now() + turn_timeout;

        let mut ks_tick = tokio::time::interval(Duration::from_millis(25));
        ks_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            // Drain any notifications queued during request_with_frame first.
            let next_msg = if let Some(queued) = self.buffered_notifications.pop_front() {
                Ok(Some(queued))
            } else {
                let effective_deadline = match cancel_deadline {
                    Some(cd) if cd < turn_deadline => cd,
                    _ => turn_deadline,
                };
                let sleep_dur = effective_deadline.saturating_duration_since(Instant::now());
                if sleep_dur.is_zero() {
                    if aborted_by_user {
                        return Err(ProviderError::Aborted(
                            killswitch
                                .and_then(KillSwitch::reason)
                                .unwrap_or_else(|| "Muse turn stopped by kill switch".into()),
                        ));
                    }
                    if timed_out {
                        return Err(ProviderError::Timeout(format!(
                            "Muse turn timed out after {} s",
                            turn_timeout.as_secs()
                        )));
                    }
                    // Overall turn timeout reached: send turn/cancel and wait briefly.
                    timed_out = true;
                    let _ = self.send_turn_cancel(session_id, Some(&active_turn_id)).await;
                    cancel_deadline = Some(Instant::now() + Duration::from_millis(CANCEL_WAIT_MS));
                    continue;
                }

                tokio::select! {
                    read_res = self.read_frame() => read_res,
                    _ = tokio::time::sleep(sleep_dur) => {
                        if aborted_by_user {
                            return Err(ProviderError::Aborted(
                                killswitch
                                    .and_then(KillSwitch::reason)
                                    .unwrap_or_else(|| "Muse turn stopped by kill switch".into()),
                            ));
                        }
                        if timed_out || cancel_deadline.is_some() {
                            if canceled_for_fg_done && !aborted_by_user && !timed_out {
                                // Fallback: foreground agentMessage already completed; return it.
                                let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
                                let final_text = pick_final_answer_text(&items).unwrap_or(streamed_text);
                                return Ok(StreamResult {
                                    text: final_text,
                                    first_token_ms: first_token_ms.unwrap_or(total_ms),
                                    total_ms,
                                    model_used: model_id.to_string(),
                                    startup_ms: None,
                                });
                            }
                            return Err(ProviderError::Timeout(format!(
                                "Muse turn timed out after {} s",
                                turn_timeout.as_secs()
                            )));
                        }
                        timed_out = true;
                        let _ = self.send_turn_cancel(session_id, Some(&active_turn_id)).await;
                        cancel_deadline = Some(Instant::now() + Duration::from_millis(CANCEL_WAIT_MS));
                        continue;
                    }
                    _ = ks_tick.tick(), if killswitch.is_some() && !aborted_by_user => {
                        if killswitch.is_some_and(KillSwitch::is_stopped) {
                            aborted_by_user = true;
                            let _ = self.send_turn_cancel(session_id, Some(&active_turn_id)).await;
                            cancel_deadline = Some(Instant::now() + Duration::from_millis(CANCEL_WAIT_MS));
                        }
                        continue;
                    }
                }
            };

            let Some(msg) = next_msg? else {
                if aborted_by_user {
                    return Err(ProviderError::Aborted(
                        killswitch
                            .and_then(KillSwitch::reason)
                            .unwrap_or_else(|| "Muse turn stopped by kill switch".into()),
                    ));
                }
                return Err(ProviderError::Process(
                    "Muse host closed stdout before turn/completed".into(),
                ));
            };

            let has_id = msg.get("id").is_some();
            let has_method = msg.get("method").is_some();
            if has_id && has_method {
                self.reply_to_server_request(&msg).await?;
                continue;
            }
            if has_id && !has_method {
                // Ack for async turn/cancel; ignore.
                continue;
            }
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            let params = msg.get("params").unwrap_or(&Value::Null);

            // Ignore notifications belonging to another session if multiplexed.
            if let Some(sid) = params.get("sessionId").and_then(Value::as_str) {
                if sid != session_id {
                    continue;
                }
            }

            match method {
                "item/started" | "item/updated" | "item/completed" => {
                    if let Some(item_val) = params.get("item") {
                        if let Some(parsed) = MuseItemState::from_value(item_val) {
                            let is_completed = method == "item/completed";
                            let id_key = parsed.item_id.clone();
                            let entry = if let Some(&idx) = item_index.get(&id_key) {
                                let existing = &mut items[idx];
                                if is_completed || parsed.revision >= existing.revision {
                                    *existing = parsed;
                                }
                                &items[idx]
                            } else {
                                let idx = items.len();
                                items.push(parsed);
                                item_index.insert(id_key.clone(), idx);
                                &items[idx]
                            };

                            if entry.is_final_agent_message() {
                                if let Some((dt_ms, buffered)) = unattributed_deltas.remove(&id_key) {
                                    if first_token_ms.is_none() && !buffered.is_empty() {
                                        first_token_ms = Some(dt_ms);
                                    }
                                    streamed_text.push_str(&buffered);
                                }
                                if is_completed
                                    && first_token_ms.is_none()
                                    && entry.text.as_deref().is_some_and(|t| !t.is_empty())
                                {
                                    first_token_ms = Some(t0.elapsed().as_secs_f64() * 1000.0);
                                }
                            } else if is_completed {
                                unattributed_deltas.remove(&id_key);
                            }
                        }
                    }
                }
                "item/delta" => {
                    let field = params.get("field").and_then(Value::as_str).unwrap_or("");
                    if !field.is_empty() && field != "text" {
                        continue;
                    }
                    let delta = params.get("delta").and_then(Value::as_str).unwrap_or("");
                    if delta.is_empty() {
                        continue;
                    }
                    let Some(iid) = params.get("itemId").and_then(Value::as_str) else {
                        continue;
                    };
                    if let Some(&idx) = item_index.get(iid) {
                        if items[idx].is_final_agent_message() {
                            if first_token_ms.is_none() {
                                first_token_ms = Some(t0.elapsed().as_secs_f64() * 1000.0);
                            }
                            streamed_text.push_str(delta);
                        }
                    } else {
                        let dt = t0.elapsed().as_secs_f64() * 1000.0;
                        let slot = unattributed_deltas
                            .entry(iid.to_string())
                            .or_insert_with(|| (dt, String::new()));
                        slot.1.push_str(delta);
                    }
                }
                "turn/foregroundCompleted" => {
                    let matches_turn = params
                        .get("turnId")
                        .and_then(Value::as_str)
                        .map(|t| t == active_turn_id)
                        .unwrap_or(true);
                    if matches_turn && !canceled_for_fg_done && !aborted_by_user {
                        let has_answer = pick_final_answer_text(&items)
                            .map(|s| !s.trim().is_empty())
                            .unwrap_or(false)
                            || !streamed_text.trim().is_empty();
                        if has_answer {
                            // Foreground model answer is already final; cancel blocking reminder children
                            // (e.g. goal-reminder) so Skyfall never stalls 4-17s waiting on them.
                            canceled_for_fg_done = true;
                            let _ = self.send_turn_cancel(session_id, Some(&active_turn_id)).await;
                            cancel_deadline = Some(Instant::now() + Duration::from_millis(CANCEL_WAIT_MS));
                        }
                    }
                }
                "turn/unqueued" => {
                    let matches_turn = params
                        .get("turnId")
                        .and_then(Value::as_str)
                        .map(|t| t == active_turn_id)
                        .unwrap_or(true);
                    if matches_turn {
                        return Err(ProviderError::Protocol(
                            "Muse turn was unqueued before it ran".into(),
                        ));
                    }
                }
                "turn/completed" => {
                    let matches_turn = params
                        .get("turnId")
                        .and_then(Value::as_str)
                        .map(|t| t == active_turn_id)
                        .unwrap_or(true);
                    if !matches_turn {
                        continue;
                    }
                    if timed_out {
                        return Err(ProviderError::Timeout(format!(
                            "Muse turn timed out after {} s",
                            turn_timeout.as_secs()
                        )));
                    }
                    map_turn_completed_outcome(params, canceled_for_fg_done, aborted_by_user)?;
                    let final_text = pick_final_answer_text(&items).unwrap_or(streamed_text);
                    let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    return Ok(StreamResult {
                        text: final_text,
                        first_token_ms: first_token_ms.unwrap_or(total_ms),
                        total_ms,
                        model_used: model_id.to_string(),
                        startup_ms: None,
                    });
                }
                _ => {}
            }
        }
    }
}

struct LiveMuseHost {
    child: Child,
    conn: Option<MspConn<BufReader<ChildStdout>, ChildStdin>>,
    session_id: String,
    stderr_tail: Arc<Mutex<Vec<String>>>,
    stderr_task: Option<JoinHandle<()>>,
}

impl Drop for LiveMuseHost {
    fn drop(&mut self) {
        self.conn.take();
        let _ = self.child.start_kill();
        if let Some(h) = self.stderr_task.take() {
            h.abort();
        }
    }
}

#[derive(Clone, Debug)]
pub struct MuseProvider {
    pub model: String,
    pub muse_bin: PathBuf,
    pub reasoning_effort: String,
    pub workspace_root: PathBuf,
    pub turn_timeout: Duration,
}

impl MuseProvider {
    pub fn from_spec(spec: &str, _cfg: &Config) -> Result<Self, ProviderError> {
        validate_model_policy(spec).map_err(|e| ProviderError::Policy(e.to_string()))?;
        let (vendor, model) = split_spec(spec);
        if vendor != "muse" {
            return Err(ProviderError::Policy(format!(
                "expected muse:<model>, got {spec:?}"
            )));
        }
        if model.is_empty() {
            return Err(ProviderError::Policy(format!(
                "provider spec {spec:?} must include a model id (e.g. muse:muse-spark-1.3)"
            )));
        }
        let muse_bin = resolve_muse_bin().ok_or_else(|| {
            ProviderError::Unavailable(
                "Muse Code CLI (`muse`) was not found; install Muse Code or set SKYFALL_MUSE_BIN / MUSE_BIN".into(),
            )
        })?;
        let effort_env = std::env::var("SKYFALL_MUSE_REASONING_EFFORT").ok();
        let reasoning_effort = normalize_reasoning_effort(effort_env.as_deref());
        let timeout_secs = std::env::var("SKYFALL_MUSE_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&n| n >= 5 && n <= 600)
            .unwrap_or(DEFAULT_TURN_TIMEOUT_SECS);
        let workspace_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Ok(Self {
            model,
            muse_bin,
            reasoning_effort,
            workspace_root,
            turn_timeout: Duration::from_secs(timeout_secs),
        })
    }

    pub fn display_name(&self) -> String {
        format!("muse:{}", self.model)
    }

    pub fn endpoint_summary(&self) -> String {
        format!("muse CLI ({})", self.muse_bin.display())
    }

    pub fn open_session(&self) -> MuseSession {
        MuseSession {
            provider: self.clone(),
            host: None,
        }
    }

    pub async fn list_models(&self) -> Result<Vec<String>, ProviderError> {
        let mut child = spawn_muse_process(
            &self.muse_bin,
            &build_muse_serve_args(&self.reasoning_effort),
            &self.workspace_root,
        )?;
        let (mut conn, stderr_tail, stderr_task) = attach_stdio(&mut child)?;
        let init_res = conn.initialize().await;
        let models_res = match init_res {
            Ok(_) => conn.list_models().await,
            Err(e) => Err(e),
        };
        drop(conn);
        let exit_code = reap_child(&mut child).await;
        let _ = stderr_task.await;
        match models_res {
            Ok(m) => Ok(m),
            Err(ProviderError::Process(_)) => {
                let tail = stderr_tail.lock().unwrap().clone();
                Err(classify_exit_error(exit_code, &tail))
            }
            Err(e) => Err(e),
        }
    }

    pub async fn ping(&self) -> Result<StreamResult, ProviderError> {
        let mut session = self.open_session();
        let startup_ms = session.start(Some("Reply concisely with plain text only.")).await?;
        let msgs = vec![ChatMessage {
            role: "user".into(),
            content: "Reply with the single word: ok".into(),
        }];
        let res = session.complete(&msgs, &[], 20, None).await;
        session.close().await;
        res.map(|mut r| {
            r.startup_ms = Some(startup_ms);
            r
        })
    }
}

pub struct MuseSession {
    provider: MuseProvider,
    host: Option<LiveMuseHost>,
}

impl MuseSession {
    pub fn display_name(&self) -> String {
        self.provider.display_name()
    }

    pub fn session_id(&self) -> Option<&str> {
        self.host.as_ref().map(|h| h.session_id.as_str())
    }

    /// Spawn `muse serve`, perform MSP handshake, and start one reusable session.
    /// Returns startup latency in milliseconds. Idempotent if already started.
    pub async fn start(&mut self, developer_prompt: Option<&str>) -> Result<f64, ProviderError> {
        if self.host.is_some() {
            return Ok(0.0);
        }
        let t0 = Instant::now();
        let args = build_muse_serve_args(&self.provider.reasoning_effort);
        let mut child = spawn_muse_process(&self.provider.muse_bin, &args, &self.provider.workspace_root)?;
        let (mut conn, stderr_tail, stderr_task) = attach_stdio(&mut child)?;

        let ws_abs = std::fs::canonicalize(&self.provider.workspace_root)
            .unwrap_or_else(|_| self.provider.workspace_root.clone());
        let ws_str = strip_win_verbatim_prefix(&ws_abs);

        let start_res = async {
            conn.initialize().await?;
            conn.start_session(&ws_str, &self.provider.model, developer_prompt)
                .await
        }
        .await;

        match start_res {
            Ok(session_id) => {
                let startup_ms = t0.elapsed().as_secs_f64() * 1000.0;
                self.host = Some(LiveMuseHost {
                    child,
                    conn: Some(conn),
                    session_id,
                    stderr_tail,
                    stderr_task: Some(stderr_task),
                });
                Ok(startup_ms)
            }
            Err(err) => {
                drop(conn);
                let exit_code = reap_child(&mut child).await;
                let _ = stderr_task.await;
                if matches!(err, ProviderError::Process(_)) {
                    let tail = stderr_tail.lock().unwrap().clone();
                    Err(classify_exit_error(exit_code, &tail))
                } else {
                    Err(err)
                }
            }
        }
    }

    pub async fn complete(
        &mut self,
        messages: &[ChatMessage],
        images: &[&Frame],
        _max_tokens: u32,
        killswitch: Option<&KillSwitch>,
    ) -> Result<StreamResult, ProviderError> {
        let (dev_prompt, prompt) = split_muse_messages(messages)?;
        let mut lazy_startup: Option<f64> = None;
        if self.host.is_none() {
            let ms = self.start(dev_prompt.as_deref()).await?;
            lazy_startup = Some(ms);
        }

        let res = {
            let host = self.host.as_mut().expect("host started above");
            let conn = host
                .conn
                .as_mut()
                .ok_or_else(|| ProviderError::Process("Muse MSP connection is closed".into()))?;
            conn.run_turn(
                &host.session_id,
                &self.provider.model,
                &prompt,
                images,
                Some(&self.provider.reasoning_effort),
                self.provider.turn_timeout,
                killswitch,
            )
            .await
        };

        match res {
            Ok(mut stream_res) => {
                if lazy_startup.is_some() {
                    stream_res.startup_ms = lazy_startup;
                }
                Ok(stream_res)
            }
            Err(ProviderError::Process(_)) => {
                // Host died mid-turn: reap and enrich with exit code + stderr tail.
                let (exit_code, tail) = self.teardown_and_collect_exit().await;
                Err(classify_exit_error(exit_code, &tail))
            }
            Err(err) => Err(err),
        }
    }

    /// Gracefully shut down `muse serve` via stdin EOF, escalating to kill after grace window.
    pub async fn close(&mut self) {
        let _ = self.teardown_and_collect_exit().await;
    }

    async fn teardown_and_collect_exit(&mut self) -> (Option<i32>, Vec<String>) {
        let Some(mut host) = self.host.take() else {
            return (None, Vec::new());
        };
        // Drop conn -> closes stdin -> triggers clean `stdin_closed` exit in `muse serve`.
        host.conn.take();
        let exit_code = reap_child(&mut host.child).await;
        if let Some(handle) = host.stderr_task.take() {
            let _ = tokio::time::timeout(Duration::from_millis(500), handle).await;
        }
        let tail = host.stderr_tail.lock().unwrap().clone();
        (exit_code, tail)
    }
}

fn strip_win_verbatim_prefix(path: &Path) -> String {
    let s = path.to_string_lossy();
    if let Some(stripped) = s.strip_prefix(r"\\?\") {
        stripped.to_string()
    } else {
        s.into_owned()
    }
}

fn spawn_muse_process(bin: &Path, args: &[String], cwd: &Path) -> Result<Child, ProviderError> {
    validate_muse_args(args)?;

    #[cfg(windows)]
    let mut cmd = {
        let is_batch = bin
            .extension()
            .and_then(OsStr::to_str)
            .map(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
            .unwrap_or(false);
        let mut c = if is_batch {
            let mut cc = Command::new("cmd.exe");
            cc.args(["/d", "/s", "/c"]);
            cc.arg(bin);
            cc.args(args);
            cc
        } else {
            let mut cc = Command::new(bin);
            cc.args(args);
            cc
        };
        c.creation_flags(CREATE_NO_WINDOW);
        c
    };

    #[cfg(not(windows))]
    let mut cmd = {
        let mut c = Command::new(bin);
        c.args(args);
        c
    };

    cmd.current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    cmd.spawn().map_err(|e| {
        ProviderError::Process(format!(
            "failed to spawn Muse CLI ({}): {e}",
            bin.display()
        ))
    })
}

fn attach_stdio(
    child: &mut Child,
) -> Result<(MspConn<BufReader<ChildStdout>, ChildStdin>, Arc<Mutex<Vec<String>>>, JoinHandle<()>), ProviderError>
{
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| ProviderError::Process("failed to capture Muse stdin".into()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| ProviderError::Process("failed to capture Muse stdout".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| ProviderError::Process("failed to capture Muse stderr".into()))?;

    let stderr_tail = Arc::new(Mutex::new(Vec::<String>::new()));
    let tail_clone = Arc::clone(&stderr_tail);
    let stderr_task = tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let mut g = tail_clone.lock().unwrap();
            g.push(line);
            if g.len() > STDERR_MAX_LINES {
                let excess = g.len() - STDERR_MAX_LINES;
                g.drain(..excess);
            }
        }
    });

    Ok((MspConn::new(BufReader::new(stdout), stdin), stderr_tail, stderr_task))
}

async fn reap_child(child: &mut Child) -> Option<i32> {
    match tokio::time::timeout(Duration::from_millis(SHUTDOWN_GRACE_MS), child.wait()).await {
        Ok(Ok(status)) => status.code(),
        Ok(Err(_)) => None,
        Err(_) => {
            let _ = child.kill().await;
            child.wait().await.ok().and_then(|s| s.code())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::DisplayGeometry;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn sample_frame() -> Frame {
        Frame {
            seq: 1,
            jpeg: vec![0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0xff, 0xd9],
            width: 1280,
            height: 720,
            t_sec: 0.1,
            display: DisplayGeometry {
                display_id: 1,
                x: 0.0,
                y: 0.0,
                width: 1280.0,
                height: 720.0,
                scale: 1.0,
                is_main: true,
            },
            changed: true,
            diff: 5.0,
            backend: "dxgi".into(),
            masked_windows: 0,
            grab_ms: 4.0,
            encode_ms: 2.0,
        }
    }

    #[test]
    fn guardrail_serve_args_never_include_yolo_or_disable_sandbox() {
        for eff in ["minimal", "low", "high", "none", "invalid"] {
            let args = build_muse_serve_args(eff);
            assert_eq!(args[0], "serve");
            assert!(validate_muse_args(&args).is_ok());
            for arg in &args {
                let low = arg.to_lowercase();
                assert!(!low.contains("--yolo"), "forbidden --yolo in {args:?}");
                assert!(
                    !low.contains("--disable-sandbox"),
                    "forbidden --disable-sandbox in {args:?}"
                );
                assert!(
                    !low.contains("--disable-approval"),
                    "forbidden --disable-approval in {args:?}"
                );
            }
        }
        assert!(validate_muse_args(&["serve".into(), "--yolo".into()]).is_err());
        assert!(validate_muse_args(&["serve".into(), "--disable-sandbox".into()]).is_err());
        assert!(validate_muse_args(&["serve".into(), "--disable-approval".into()]).is_err());
    }

    #[test]
    fn mint_uuid_v7_produces_monotonic_rfc9562_ids() {
        let a = mint_uuid_v7();
        let b = mint_uuid_v7();
        assert_eq!(a.len(), 36);
        assert_eq!(b.len(), 36);
        assert_ne!(a, b);
        assert!(b > a, "UUIDv7 must be monotonically ordered: {a} vs {b}");
        let parsed = uuid::Uuid::parse_str(&a).unwrap();
        assert_eq!(parsed.get_version_num(), 7);
    }

    #[test]
    fn resolve_muse_bin_prefers_versioned_native_exe_and_override() {
        let tmp = std::env::temp_dir().join(format!("skyfall_muse_res_{}", uuid::Uuid::new_v4()));
        let muse_dir = tmp.join("AppData").join("Local").join("Programs").join("muse");
        std::fs::create_dir_all(&muse_dir).unwrap();
        let native = muse_dir.join("muse-bin-1.5.0-R11039.1.exe");
        let cmd = muse_dir.join("muse.cmd");
        std::fs::write(&native, b"exe").unwrap();
        std::fs::write(&cmd, b"cmd").unwrap();
        std::fs::write(muse_dir.join(".muse-version"), "1.5.0-R11039.1\n").unwrap();

        let resolved = resolve_muse_bin_with(None, Some(&tmp), None).unwrap();
        assert_eq!(resolved, native);

        // Removing native exe falls back to muse.cmd
        std::fs::remove_file(&native).unwrap();
        let fallback = resolve_muse_bin_with(None, Some(&tmp), None).unwrap();
        assert_eq!(fallback, cmd);

        // Explicit override wins when it exists
        let custom = tmp.join("custom-muse.exe");
        std::fs::write(&custom, b"custom").unwrap();
        let over = resolve_muse_bin_with(Some(custom.to_str().unwrap()), Some(&tmp), None).unwrap();
        assert_eq!(over, custom);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn turn_start_payload_includes_jpeg_image_and_text_parts() {
        let frame = sample_frame();
        let req = build_turn_start_request(
            7,
            "01950000-0000-7000-8000-000000000001",
            "sess-1",
            "Type hello",
            &[&frame],
            Some("minimal"),
        );
        assert_eq!(req["method"], "turn/start");
        assert_eq!(req["params"]["sessionId"], "sess-1");
        assert_eq!(req["params"]["reasoningEffort"], "minimal");
        let input = req["params"]["input"].as_array().unwrap();
        assert_eq!(input.len(), 2);
        assert_eq!(input[0]["type"], "image");
        assert_eq!(input[0]["mediaType"], "image/jpeg");
        assert_eq!(input[0]["width"], 1280);
        assert_eq!(input[0]["height"], 720);
        assert!(input[0]["base64Data"].as_str().unwrap().len() >= 8);
        assert_eq!(input[1]["type"], "text");
        assert_eq!(input[1]["text"], "Type hello");
    }

    #[test]
    fn maps_msp_errors_quotas_and_final_answer_filtering() {
        let rpc_overloaded = json!({
            "code": -32001,
            "message": "rate limited",
            "data": { "kind": "overloaded", "retryable": true }
        });
        assert!(matches!(
            map_msp_rpc_error(&rpc_overloaded),
            ProviderError::RateLimit(_)
        ));

        let quota_turn = json!({
            "terminal": "failed",
            "error": {
                "kind": "modelError",
                "message": "weekly allowance reached",
                "retryable": false,
                "quota": { "limitKind": "tierLimit" }
            }
        });
        assert!(matches!(
            map_turn_completed_outcome(&quota_turn, false, false),
            Err(ProviderError::RateLimit(_))
        ));

        let cancelled_fg = json!({ "terminal": "cancelled" });
        assert!(map_turn_completed_outcome(&cancelled_fg, true, false).is_ok());
        assert!(matches!(
            map_turn_completed_outcome(&cancelled_fg, false, false),
            Err(ProviderError::Aborted(_))
        ));

        let items = vec![
            MuseItemState {
                item_id: "i1".into(),
                kind: "reasoning".into(),
                text: Some("thinking...".into()),
                ..Default::default()
            },
            MuseItemState {
                item_id: "i2".into(),
                kind: "agentMessage".into(),
                message_phase: Some("commentary".into()),
                status: Some("completed".into()),
                text: Some("commentary ignored".into()),
                revision: 1,
            },
            MuseItemState {
                item_id: "i3".into(),
                kind: "agentMessage".into(),
                message_phase: Some("finalAnswer".into()),
                status: Some("completed".into()),
                text: Some("type #1 \"hello\"\ndone \"ok\"".into()),
                revision: 1,
            },
        ];
        assert_eq!(
            pick_final_answer_text(&items).as_deref(),
            Some("type #1 \"hello\"\ndone \"ok\"")
        );
    }

    #[tokio::test]
    async fn msp_duplex_handshake_session_reuse_image_streaming_and_fg_cancel() {
        let (client_rx, mut server_tx) = tokio::io::duplex(64 * 1024);
        let (server_rx, client_tx) = tokio::io::duplex(64 * 1024);

        let server = tokio::spawn(async move {
            let mut lines = BufReader::new(server_rx).lines();

            // 1. initialize
            let line = lines.next_line().await.unwrap().unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req["method"], "initialize");
            assert_eq!(req["params"]["clientInfo"]["name"], MUSE_CLIENT_NAME);
            let resp = json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": {
                    "schema": { "version": 1, "fingerprint": "sha256:fixture" },
                    "serverInfo": { "name": "muse", "version": "1.5.0" }
                }
            });
            server_tx
                .write_all(format!("{resp}\n").as_bytes())
                .await
                .unwrap();

            // 2. initialized notification
            let notif: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(notif["method"], "initialized");

            // 3. model/list
            let ml_req: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(ml_req["method"], "model/list");
            let ml_resp = json!({
                "jsonrpc": "2.0",
                "id": ml_req["id"],
                "result": { "models": [{ "modelId": "muse-spark-1.3" }, { "modelId": "muse-ember-1.1" }] }
            });
            server_tx
                .write_all(format!("{ml_resp}\n").as_bytes())
                .await
                .unwrap();

            // 4. session/start
            let ss_req: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(ss_req["method"], "session/start");
            assert_eq!(ss_req["params"]["modelId"], "muse-spark-1.3");
            let ss_resp = json!({
                "jsonrpc": "2.0",
                "id": ss_req["id"],
                "result": { "session": { "sessionId": "sess-fixture-1" }, "viewCursor": "1" }
            });
            server_tx
                .write_all(format!("{ss_resp}\n").as_bytes())
                .await
                .unwrap();

            // 5. Turn 1 with image + commentary filtered + foregroundCompleted auto-cancel
            let t1_req: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(t1_req["method"], "turn/start");
            assert_eq!(t1_req["params"]["input"][0]["type"], "image");
            let t1_ack = json!({
                "jsonrpc": "2.0",
                "id": t1_req["id"],
                "result": { "commandId": t1_req["params"]["commandId"], "status": "accepted", "disposition": "started", "startedNewTurn": true, "turnId": "turn-1" }
            });
            server_tx
                .write_all(format!("{t1_ack}\n").as_bytes())
                .await
                .unwrap();

            let frames = vec![
                json!({"jsonrpc":"2.0","method":"item/started","params":{"sessionId":"sess-fixture-1","item":{"itemId":"c1","kind":"agentMessage","messagePhase":"commentary","status":"inProgress","revision":1}}}),
                json!({"jsonrpc":"2.0","method":"item/delta","params":{"sessionId":"sess-fixture-1","itemId":"c1","field":"text","delta":"ignored commentary"}}),
                json!({"jsonrpc":"2.0","method":"item/started","params":{"sessionId":"sess-fixture-1","item":{"itemId":"a1","kind":"agentMessage","messagePhase":"finalAnswer","status":"inProgress","revision":1}}}),
                json!({"jsonrpc":"2.0","method":"item/delta","params":{"sessionId":"sess-fixture-1","itemId":"a1","field":"text","delta":"type #1 \"hello\"\n"}}),
                json!({"jsonrpc":"2.0","method":"item/delta","params":{"sessionId":"sess-fixture-1","itemId":"a1","field":"text","delta":"done \"ok\""}}),
                json!({"jsonrpc":"2.0","method":"item/completed","params":{"sessionId":"sess-fixture-1","item":{"itemId":"a1","kind":"agentMessage","messagePhase":"finalAnswer","status":"completed","text":"type #1 \"hello\"\ndone \"ok\"","revision":2}}}),
                json!({"jsonrpc":"2.0","method":"turn/foregroundCompleted","params":{"sessionId":"sess-fixture-1","turnId":"turn-1","blockingAgents":["goal-reminder"]}}),
            ];
            for f in frames {
                server_tx.write_all(format!("{f}\n").as_bytes()).await.unwrap();
            }

            // Client cancels blocking reminder -> server replies cancelled
            let cancel_req: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(cancel_req["method"], "turn/cancel");
            assert_eq!(cancel_req["params"]["turnId"], "turn-1");
            let cancel_ack = json!({"jsonrpc":"2.0","id":cancel_req["id"],"result":{"commandId":cancel_req["params"]["commandId"],"status":"accepted","turnId":"turn-1"}});
            let t1_done = json!({"jsonrpc":"2.0","method":"turn/completed","params":{"sessionId":"sess-fixture-1","turnId":"turn-1","terminal":"cancelled"}});
            server_tx.write_all(format!("{cancel_ack}\n{t1_done}\n").as_bytes()).await.unwrap();

            // 6. Turn 2 reused on SAME session
            let t2_req: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(t2_req["method"], "turn/start");
            assert_eq!(t2_req["params"]["sessionId"], "sess-fixture-1");
            let t2_ack = json!({"jsonrpc":"2.0","id":t2_req["id"],"result":{"commandId":t2_req["params"]["commandId"],"status":"accepted","disposition":"started","startedNewTurn":true,"turnId":"turn-2"}});
            let t2_item = json!({"jsonrpc":"2.0","method":"item/completed","params":{"sessionId":"sess-fixture-1","item":{"itemId":"a2","kind":"agentMessage","messagePhase":"finalAnswer","status":"completed","text":"done \"turn 2\"","revision":1}}});
            let t2_done = json!({"jsonrpc":"2.0","method":"turn/completed","params":{"sessionId":"sess-fixture-1","turnId":"turn-2","terminal":"completed"}});
            server_tx
                .write_all(format!("{t2_ack}\n{t2_item}\n{t2_done}\n").as_bytes())
                .await
                .unwrap();
        });

        let mut conn = MspConn::new(BufReader::new(client_rx), client_tx);
        conn.initialize().await.unwrap();
        let models = conn.list_models().await.unwrap();
        assert_eq!(models, vec!["muse-spark-1.3", "muse-ember-1.1"]);

        let sid = conn
            .start_session("/tmp/skyfall-test", "muse-spark-1.3", Some("sys"))
            .await
            .unwrap();
        assert_eq!(sid, "sess-fixture-1");

        let frame = sample_frame();
        let r1 = conn
            .run_turn(&sid, "muse-spark-1.3", "type hello", &[&frame], Some("minimal"), Duration::from_secs(5), None)
            .await
            .unwrap();
        assert_eq!(r1.text, "type #1 \"hello\"\ndone \"ok\"");

        let r2 = conn
            .run_turn(&sid, "muse-spark-1.3", "next", &[&frame], Some("minimal"), Duration::from_secs(5), None)
            .await
            .unwrap();
        assert_eq!(r2.text, "done \"turn 2\"");

        server.await.unwrap();
    }

    #[tokio::test]
    async fn killswitch_sends_turn_cancel_and_returns_aborted() {
        let (client_rx, mut server_tx) = tokio::io::duplex(64 * 1024);
        let (server_rx, client_tx) = tokio::io::duplex(64 * 1024);

        let server = tokio::spawn(async move {
            let mut lines = BufReader::new(server_rx).lines();
            let t_req: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let t_ack = json!({"jsonrpc":"2.0","id":t_req["id"],"result":{"commandId":t_req["params"]["commandId"],"status":"accepted","disposition":"started","startedNewTurn":true,"turnId":"turn-ks"}});
            server_tx.write_all(format!("{t_ack}\n").as_bytes()).await.unwrap();

            // Expect turn/cancel when killswitch triggers
            let cancel_req: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(cancel_req["method"], "turn/cancel");
            assert_eq!(cancel_req["params"]["turnId"], "turn-ks");
            let done = json!({"jsonrpc":"2.0","method":"turn/completed","params":{"sessionId":"sess-ks","turnId":"turn-ks","terminal":"cancelled"}});
            server_tx.write_all(format!("{done}\n").as_bytes()).await.unwrap();
        });

        let ks = KillSwitch::default();
        let ks_fire = ks.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            ks_fire.trigger("Esc pressed twice");
        });

        let mut conn = MspConn::new(BufReader::new(client_rx), client_tx);
        let res = conn
            .run_turn(
                "sess-ks",
                "muse-spark-1.3",
                "wait forever",
                &[],
                Some("minimal"),
                Duration::from_secs(5),
                Some(&ks),
            )
            .await;
        assert!(matches!(res, Err(ProviderError::Aborted(_))));
        server.await.unwrap();
    }

    #[test]
    fn splits_messages_and_classifies_exit_and_content_filter_errors() {
        let msgs = vec![
            ChatMessage { role: "system".into(), content: "You are Skyfall.".into() },
            ChatMessage { role: "user".into(), content: "Turn 1".into() },
        ];
        let (dev, prompt) = split_muse_messages(&msgs).unwrap();
        assert_eq!(dev.as_deref(), Some("You are Skyfall."));
        assert_eq!(prompt, "Turn 1");

        let empty_only_sys = vec![ChatMessage { role: "system".into(), content: "sys".into() }];
        assert!(matches!(split_muse_messages(&empty_only_sys), Err(ProviderError::Malformed(_))));

        let cf = json!({
            "terminal": "failed",
            "finishReason": "content_filter",
            "error": { "kind": "modelError", "message": "blocked", "retryable": false }
        });
        let err = map_turn_completed_outcome(&cf, false, false).unwrap_err();
        assert!(err.to_string().contains("content filter"));

        let exit_err = classify_exit_error(Some(3), &["bad setting".into()]);
        assert!(exit_err.to_string().contains("config error (exit 3)"));
        assert!(exit_err.to_string().contains("bad setting"));
    }

    #[tokio::test]
    async fn buffers_pre_start_deltas_handles_server_requests_and_unqueued() {
        let (client_rx, mut server_tx) = tokio::io::duplex(64 * 1024);
        let (server_rx, client_tx) = tokio::io::duplex(64 * 1024);

        let server = tokio::spawn(async move {
            let mut lines = BufReader::new(server_rx).lines();
            let t_req: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let t_ack = json!({"jsonrpc":"2.0","id":t_req["id"],"result":{"commandId":t_req["params"]["commandId"],"status":"accepted","disposition":"started","startedNewTurn":true,"turnId":"turn-edge"}});
            // Send approval/request + unknown server request + delta BEFORE item/started!
            let frames = vec![
                t_ack,
                json!({"jsonrpc":"2.0","id":99,"method":"approval/request","params":{"approvalId":"ap-1"}}),
                json!({"jsonrpc":"2.0","id":100,"method":"unknown/srv","params":{}}),
                json!({"jsonrpc":"2.0","method":"item/delta","params":{"sessionId":"sess-e","itemId":"r1","field":"text","delta":"secret reasoning"}}),
                json!({"jsonrpc":"2.0","method":"item/started","params":{"sessionId":"sess-e","item":{"itemId":"r1","kind":"reasoning","status":"inProgress","revision":1}}}),
                json!({"jsonrpc":"2.0","method":"item/delta","params":{"sessionId":"sess-e","itemId":"m1","field":"text","delta":"done \"buffered\""}}),
                json!({"jsonrpc":"2.0","method":"item/started","params":{"sessionId":"sess-e","item":{"itemId":"m1","kind":"agentMessage","messagePhase":"finalAnswer","status":"inProgress","revision":1}}}),
                json!({"jsonrpc":"2.0","method":"turn/completed","params":{"sessionId":"sess-e","turnId":"turn-edge","terminal":"completed"}}),
            ];
            for f in frames {
                server_tx.write_all(format!("{f}\n").as_bytes()).await.unwrap();
            }

            // Read the two server-request replies from client
            let r99: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(r99["id"], 99);
            assert_eq!(r99["result"], json!({}));

            let r100: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(r100["id"], 100);
            assert_eq!(r100["error"]["code"], -32601);

            // Second turn gets unqueued
            let t2_req: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let t2_ack = json!({"jsonrpc":"2.0","id":t2_req["id"],"result":{"commandId":t2_req["params"]["commandId"],"status":"accepted","disposition":"queued","startedNewTurn":false,"turnId":"turn-unq"}});
            let t2_unq = json!({"jsonrpc":"2.0","method":"turn/unqueued","params":{"sessionId":"sess-e","turnId":"turn-unq"}});
            server_tx
                .write_all(format!("{t2_ack}\n{t2_unq}\n").as_bytes())
                .await
                .unwrap();
        });

        let mut conn = MspConn::new(BufReader::new(client_rx), client_tx);
        let r1 = conn
            .run_turn("sess-e", "muse-ember-1.1", "hi", &[], Some("minimal"), Duration::from_secs(5), None)
            .await
            .unwrap();
        assert_eq!(r1.text, "done \"buffered\"");

        let r2 = conn
            .run_turn("sess-e", "muse-ember-1.1", "hi2", &[], Some("minimal"), Duration::from_secs(5), None)
            .await;
        assert!(matches!(r2, Err(ProviderError::Protocol(_))));
        server.await.unwrap();
    }
}
