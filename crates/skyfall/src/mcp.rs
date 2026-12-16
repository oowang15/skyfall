//! Stdio MCP (Model Context Protocol, JSON-RPC 2.0) server for Skyfall.
//!
//! Exposes tools:
//! - `skyfall_observe`
//! - `skyfall_run_task`
//! - `skyfall_task_status`
//! - `skyfall_tasks`
//! - `skyfall_act`
//! - `skyfall_decide`
//! - `skyfall_stop`
//! - `skyfall_set_mode`

use std::sync::Arc;
use std::time::Instant;

use base64::Engine;
use serde_json::{json, Value};
use skyfall_core::brain::{grab_frame, pick_display, run_task, RunOptions};
use skyfall_core::capture::ChangeGate;
use skyfall_core::commands::{parse_line, ParseError};
use skyfall_core::config::Config;
use skyfall_core::decider::{DecisionQuestion, LocalDecider};
use skyfall_core::exclusions::ExclusionPolicy;
use skyfall_core::killswitch::KillSwitch;
use skyfall_core::platform::{InputMode, PlatformHost};
use skyfall_core::provider::PlannerProvider;
use skyfall_core::safety::{GateAction, SafetyGate};
use skyfall_core::tasks::TaskStore;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const PROTOCOL_VERSION: &str = "2024-11-05";

pub struct McpServer {
    cfg: Config,
    host: Arc<dyn PlatformHost>,
    mode: InputMode,
    target_app: Option<String>,
    allow_browser: bool,
    tasks: TaskStore,
    killswitch: KillSwitch,
    change_gate: ChangeGate,
    frame_seq: u64,
    start: Instant,
}

impl McpServer {
    pub fn new(cfg: Config, host: Arc<dyn PlatformHost>) -> Self {
        let allow_browser = cfg.allow_browser;
        let change_gate = ChangeGate::new(cfg.change_threshold, cfg.heartbeat_s);
        Self {
            cfg,
            host,
            mode: InputMode::DryRun,
            target_app: None,
            allow_browser,
            tasks: TaskStore::new(),
            killswitch: KillSwitch::default(),
            change_gate,
            frame_seq: 0,
            start: Instant::now(),
        }
    }

    pub fn tool_definitions() -> Value {
        json!([
            {
                "name": "skyfall_observe",
                "description": "Capture the latest screen frame (DXGI on Windows, with KakaoTalk and password managers automatically masked) plus metadata, mode, and tasks.",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }
            },
            {
                "name": "skyfall_run_task",
                "description": "Plan and optionally run a task in dry-run (default) or background mode (requires target_app). Drive mode is OFF. KakaoTalk is unconditionally refused; UnrealEditor is refused while ue-editor.lock exists; Aside/Chrome require allow_browser=true.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "text": { "type": "string", "description": "Task instruction" },
                        "mode": { "type": "string", "enum": ["dry-run", "background", "drive", "guide"] },
                        "provider": { "type": "string", "description": "Optional provider spec (e.g. openai-compatible:gpt-6.2-sol, muse:muse-spark-1.3, or fake:demo)" },
                        "decider": { "type": "string", "description": "Optional decider (default: local)" },
                        "target_app": { "type": "string", "description": "Target app name/process for background mode" },
                        "allow_browser": { "type": "boolean", "description": "Explicit opt-in required to target Aside or Chrome (default false)" },
                        "max_turns": { "type": "integer", "minimum": 1, "maximum": 10 }
                    },
                    "required": ["text"]
                }
            },
            {
                "name": "skyfall_task_status",
                "description": "Look up one task by numeric ID.",
                "inputSchema": {
                    "type": "object",
                    "properties": { "id": { "type": "integer", "minimum": 1 } },
                    "required": ["id"]
                }
            },
            {
                "name": "skyfall_tasks",
                "description": "List all tasks tracked by this Skyfall session.",
                "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
            },
            {
                "name": "skyfall_act",
                "description": "Run validated Skyfall command lines in order through the safety gate in the current mode (dry-run default; background requires target_app).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "lines": { "type": "array", "items": { "type": "string" } },
                        "target_app": { "type": "string" },
                        "allow_browser": { "type": "boolean" }
                    },
                    "required": ["lines"]
                }
            },
            {
                "name": "skyfall_decide",
                "description": "Ask typed predicate, choice, or score decision questions about the current screen without acting.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "questions": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "name": { "type": "string" },
                                    "kind": { "type": "string", "enum": ["predicate", "choice", "score"] },
                                    "instructions": { "type": "string" },
                                    "options": { "type": "array", "items": { "type": "string" } },
                                    "levels": { "type": "integer", "minimum": 2, "maximum": 10 }
                                },
                                "required": ["name", "kind", "instructions"]
                            }
                        }
                    },
                    "required": ["questions"]
                }
            },
            {
                "name": "skyfall_stop",
                "description": "Trigger the stop kill switch immediately.",
                "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
            },
            {
                "name": "skyfall_set_mode",
                "description": "Switch between dry-run and background (requires target_app). Drive mode is disabled.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "mode": { "type": "string", "enum": ["dry-run", "background", "drive", "guide"] },
                        "target_app": { "type": "string" },
                        "allow_browser": { "type": "boolean" }
                    },
                    "required": ["mode"]
                }
            }
        ])
    }

    pub async fn handle_request(&mut self, req: &Value) -> Option<Value> {
        let id = req.get("id").cloned();
        let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");

        // JSON-RPC notifications have no id and receive no response.
        if id.is_none() || method.starts_with("notifications/") {
            return None;
        }
        let id = id.unwrap();

        let result = match method {
            "initialize" => Ok(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "skyfall",
                    "version": env!("CARGO_PKG_VERSION")
                }
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": Self::tool_definitions() })),
            "tools/call" => {
                let params = req.get("params").cloned().unwrap_or_else(|| json!({}));
                let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                match self.call_tool(name, &args).await {
                    Ok(content) => Ok(json!({ "content": content, "isError": false })),
                    Err(err) => Ok(json!({
                        "content": [{ "type": "text", "text": err }],
                        "isError": true
                    })),
                }
            }
            _ => Err((-32601, format!("method not found: {method}"))),
        };

        Some(match result {
            Ok(val) => json!({ "jsonrpc": "2.0", "id": id, "result": val }),
            Err((code, msg)) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": code, "message": msg }
            }),
        })
    }

    async fn call_tool(&mut self, name: &str, args: &Value) -> Result<Value, String> {
        match name {
            "skyfall_observe" => {
                let disp = pick_display(&*self.host, self.cfg.display)?;
                let mut cap = self.host.create_capture().map_err(|e| e.to_string())?;
                let frame = grab_frame(
                    &mut *cap,
                    &disp,
                    &self.cfg,
                    &mut self.change_gate,
                    &mut self.frame_seq,
                    self.start,
                    true,
                )?
                .ok_or_else(|| "no screen frame captured".to_string())?;
                let b64 = base64::engine::general_purpose::STANDARD.encode(&frame.jpeg);
                let meta = json!({
                    "seq": frame.seq,
                    "width": frame.width,
                    "height": frame.height,
                    "backend": frame.backend,
                    "masked_windows": frame.masked_windows,
                    "mode": self.mode.as_str(),
                    "target_app": self.target_app,
                    "platform": self.host.platform_id(),
                    "tasks": self.tasks.list(),
                });
                Ok(json!([
                    { "type": "text", "text": meta.to_string() },
                    { "type": "image", "data": b64, "mimeType": "image/jpeg" }
                ]))
            }
            "skyfall_tasks" => {
                let txt = serde_json::to_string(&self.tasks.list()).unwrap_or_else(|_| "[]".into());
                Ok(json!([{ "type": "text", "text": txt }]))
            }
            "skyfall_task_status" => {
                let id = args
                    .get("id")
                    .and_then(|v| v.as_u64())
                    .ok_or_else(|| "missing numeric id".to_string())?;
                let rec = self
                    .tasks
                    .get(id)
                    .ok_or_else(|| format!("task {id} not found"))?;
                let txt = serde_json::to_string(&rec).unwrap_or_default();
                Ok(json!([{ "type": "text", "text": txt }]))
            }
            "skyfall_stop" => {
                self.killswitch.trigger("stopped via MCP skyfall_stop");
                Ok(json!([{ "type": "text", "text": json!({ "stopped": true }).to_string() }]))
            }
            "skyfall_set_mode" => {
                let raw_mode = args
                    .get("mode")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "missing mode".to_string())?;
                let allow_browser = args
                    .get("allow_browser")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(self.allow_browser);
                let target_app = args
                    .get("target_app")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned)
                    .or_else(|| self.target_app.clone());
                let policy = ExclusionPolicy::from_env(allow_browser, self.cfg.exclude_apps.clone());
                if let Some(ref t) = target_app {
                    policy.check_target("", "", "", t).map_err(|e| e.to_string())?;
                }
                let new_mode = match raw_mode {
                    "dry-run" => InputMode::DryRun,
                    "guide" => InputMode::Guide,
                    "background" => {
                        if target_app.is_none() {
                            return Err("background mode requires target_app".into());
                        }
                        InputMode::Background
                    }
                    "drive" => return Err("Drive mode is OFF by default and disabled on this host".into()),
                    other => return Err(format!("unknown mode {other:?}")),
                };
                self.mode = new_mode;
                self.target_app = target_app;
                self.allow_browser = allow_browser;
                Ok(json!([{
                    "type": "text",
                    "text": json!({ "mode": self.mode.as_str(), "target_app": self.target_app }).to_string()
                }]))
            }
            "skyfall_decide" => {
                let qs_val = args
                    .get("questions")
                    .cloned()
                    .ok_or_else(|| "missing questions array".to_string())?;
                let qs: Vec<DecisionQuestion> =
                    serde_json::from_value(qs_val).map_err(|e| format!("invalid questions: {e}"))?;
                let decider = LocalDecider;
                let answers = decider.decide(&qs, "");
                let txt = serde_json::to_string(&answers).unwrap_or_else(|_| "[]".into());
                Ok(json!([{ "type": "text", "text": txt }]))
            }
            "skyfall_act" => {
                let lines_val = args
                    .get("lines")
                    .and_then(|v| v.as_array())
                    .ok_or_else(|| "missing lines array".to_string())?;
                let lines: Vec<String> = lines_val
                    .iter()
                    .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                    .collect();
                let allow_browser = args
                    .get("allow_browser")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(self.allow_browser);
                let target_app = args
                    .get("target_app")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned)
                    .or_else(|| self.target_app.clone());
                let policy = ExclusionPolicy::from_env(allow_browser, self.cfg.exclude_apps.clone());
                if let Some(ref t) = target_app {
                    policy.check_target("", "", "", t).map_err(|e| e.to_string())?;
                }
                let windows_rules = self.host.platform_id() == "windows";
                let gate = SafetyGate::new(
                    self.mode != InputMode::DryRun,
                    self.cfg.confirmations,
                    windows_rules,
                    policy.clone(),
                );
                let mut bg = if self.mode == InputMode::Background {
                    let t = target_app
                        .as_deref()
                        .ok_or_else(|| "background mode requires target_app".to_string())?;
                    let mut ex = self.host.create_background_executor().map_err(|e| e.to_string())?;
                    ex.bind_target(t, &policy).map_err(|e| e.to_string())?;
                    Some(ex)
                } else {
                    None
                };

                let mut results = Vec::new();
                for raw in lines {
                    let cmd = match parse_line(&raw, windows_rules) {
                        Ok(c) => c,
                        Err(ParseError::Empty) => continue,
                        Err(err) => {
                            results.push(format!("rejected: {raw} ({err})"));
                            continue;
                        }
                    };
                    let verdict = gate.assess(&cmd, "", "");
                    if verdict.action == GateAction::Deny {
                        results.push(format!("denied: {} ({})", cmd.raw(), verdict.reason));
                        break;
                    }
                    if self.mode == InputMode::DryRun {
                        results.push(format!("simulated: {}", cmd.raw()));
                    } else if let Some(ref mut ex) = bg {
                        if verdict.action == GateAction::Confirm {
                            results.push(format!("confirm_required: {} ({})", cmd.raw(), verdict.reason));
                            break;
                        }
                        match ex.execute_command(&cmd, None, None, &policy) {
                            Ok(o) => results.push(format!("ok ({}): {}", o.via, cmd.raw())),
                            Err(e) => {
                                results.push(format!("error: {} ({e})", cmd.raw()));
                                break;
                            }
                        }
                    }
                }
                let txt = serde_json::to_string(&results).unwrap_or_else(|_| "[]".into());
                Ok(json!([{ "type": "text", "text": txt }]))
            }
            "skyfall_run_task" => {
                let text = args
                    .get("text")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "missing non-empty text".to_string())?
                    .to_string();
                let mode_str = args
                    .get("mode")
                    .and_then(|v| v.as_str())
                    .unwrap_or(self.mode.as_str());
                let mode = match mode_str {
                    "dry-run" => InputMode::DryRun,
                    "background" => InputMode::Background,
                    "guide" => InputMode::Guide,
                    "drive" => return Err("Drive mode is OFF by default and disabled on this host".into()),
                    other => return Err(format!("unknown mode {other:?}")),
                };
                let allow_browser = args
                    .get("allow_browser")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(self.allow_browser);
                let target_app = args
                    .get("target_app")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned)
                    .or_else(|| self.target_app.clone());
                let policy = ExclusionPolicy::from_env(allow_browser, self.cfg.exclude_apps.clone());
                if let Some(ref t) = target_app {
                    policy.check_target("", "", "", t).map_err(|e| e.to_string())?;
                }
                let provider_spec = args
                    .get("provider")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&self.cfg.provider);
                let provider = PlannerProvider::from_spec(provider_spec, &self.cfg)
                    .map_err(|e| e.to_string())?;
                let max_turns = args
                    .get("max_turns")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize)
                    .unwrap_or(if mode == InputMode::DryRun { 2 } else { self.cfg.max_turns });

                self.killswitch.reset();
                // Live Background mode requires the global Esc-twice hook to install cleanly.
                let _hook_guard = if mode == InputMode::Background {
                    let ks = self.killswitch.clone();
                    Some(
                        self.host
                            .start_input_monitor(ks, Box::new(|| {}))
                            .map_err(|e| format!("refusing live background task without Esc x2 hook: {e}"))?,
                    )
                } else {
                    None
                };

                let task_rec = self.tasks.add(&text, mode.as_str(), true);
                let opts = RunOptions {
                    mode,
                    target_app,
                    max_turns,
                    confirmations: self.cfg.confirmations,
                    allow_browser,
                    quiet: true,
                };

                let res = run_task(
                    &text,
                    &self.cfg,
                    &*self.host,
                    &provider,
                    &opts,
                    self.killswitch.clone(),
                    None,
                    |_| {},
                )
                .await;

                if let Some(mon) = _hook_guard {
                    mon.stop();
                }

                self.tasks.note(task_rec.id, format!("status={} summary={}", res.status, res.summary));
                self.tasks.set_status(task_rec.id, &res.status);
                let out = json!({
                    "task_id": task_rec.id,
                    "status": res.status,
                    "mode": mode.as_str(),
                    "provider": provider.display_name(),
                    "summary": res.summary,
                    "turns": res.turns,
                    "commands": res.commands,
                    "planned_lines": res.planned_lines,
                    "startup_ms": res.startup_ms,
                    "log_path": res.log_path,
                    "error": res.error,
                });
                Ok(json!([{ "type": "text", "text": out.to_string() }]))
            }
            other => Err(format!("unknown tool {other:?}")),
        }
    }
}

pub async fn serve_stdio(cfg: Config, host: Arc<dyn PlatformHost>) -> Result<(), String> {
    let mut server = McpServer::new(cfg, host);
    let stdin = BufReader::new(tokio::io::stdin());
    let mut lines = stdin.lines();
    let mut stdout = tokio::io::stdout();

    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("parse error: {err}") }
                });
                let _ = stdout.write_all(format!("{resp}\n").as_bytes()).await;
                let _ = stdout.flush().await;
                continue;
            }
        };
        if let Some(resp) = server.handle_request(&req).await {
            let line_out = format!("{resp}\n");
            stdout
                .write_all(line_out.as_bytes())
                .await
                .map_err(|e| format!("stdout write failed: {e}"))?;
            stdout.flush().await.map_err(|e| format!("stdout flush failed: {e}"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use skyfall_core::platform::{
        BackgroundExecutor, CaptureBackend, DisplayGeometry, DoctorCheck, DriveExecutor, InputMonitor, PlatformError,
        RawCapture, WindowInfo,
    };

    struct FakeCapture;
    impl CaptureBackend for FakeCapture {
        fn name(&self) -> &str {
            "fake"
        }
        fn grab(
            &mut self,
            _d: &DisplayGeometry,
            _max_edge: u32,
            _ex: &[String],
        ) -> Result<RawCapture, PlatformError> {
            Ok(RawCapture {
                width: 64,
                height: 36,
                rgb: vec![120u8; 64 * 36 * 3],
                backend: "fake".into(),
                masked_windows: 1,
            })
        }
    }

    struct FakeHost;
    impl PlatformHost for FakeHost {
        fn platform_id(&self) -> &'static str {
            "windows"
        }
        fn list_displays(&self) -> Result<Vec<DisplayGeometry>, PlatformError> {
            Ok(vec![DisplayGeometry {
                display_id: 1,
                x: 0.0,
                y: 0.0,
                width: 64.0,
                height: 36.0,
                scale: 1.0,
                is_main: true,
            }])
        }
        fn cursor_position(&self) -> Result<(f64, f64), PlatformError> {
            Ok((10.0, 10.0))
        }
        fn list_visible_windows(&self) -> Result<Vec<WindowInfo>, PlatformError> {
            Ok(vec![])
        }
        fn desktop_idle_seconds(&self) -> Result<f64, PlatformError> {
            Ok(100.0)
        }
        fn create_capture(&self) -> Result<Box<dyn CaptureBackend>, PlatformError> {
            Ok(Box::new(FakeCapture))
        }
        fn create_background_executor(&self) -> Result<Box<dyn BackgroundExecutor>, PlatformError> {
            Err(PlatformError::NotImplemented("fake".into()))
        }
        fn create_drive_executor(&self, _allow_drive: bool) -> Result<Box<dyn DriveExecutor>, PlatformError> {
            Err(PlatformError::DriveDisabled("off".into()))
        }
        fn start_input_monitor(
            &self,
            _ks: KillSwitch,
            _on_kill: Box<dyn Fn() + Send + Sync>,
        ) -> Result<Box<dyn InputMonitor>, PlatformError> {
            Err(PlatformError::Hook("fake".into()))
        }
        fn doctor_checks(&self, _p: &ExclusionPolicy) -> Vec<DoctorCheck> {
            vec![]
        }
    }

    #[tokio::test]
    async fn mcp_protocol_initialize_list_observe_run_task_and_exclusions() {
        let mut cfg = Config::default();
        cfg.provider = "fake:demo".into();
        let mut srv = McpServer::new(cfg, Arc::new(FakeHost));

        let init = srv
            .handle_request(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}))
            .await
            .unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "skyfall");

        let list = srv
            .handle_request(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
            .await
            .unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        assert!(tools.iter().any(|t| t["name"] == "skyfall_observe"));
        assert!(tools.iter().any(|t| t["name"] == "skyfall_run_task"));

        let obs = srv
            .handle_request(&json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "skyfall_observe", "arguments": {} }
            }))
            .await
            .unwrap();
        assert_eq!(obs["result"]["isError"], false);
        assert_eq!(obs["result"]["content"][1]["mimeType"], "image/jpeg");

        // Refuses KakaoTalk
        let kakao = srv
            .handle_request(&json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "skyfall_run_task",
                    "arguments": { "text": "hello", "mode": "dry-run", "target_app": "KakaoTalk" }
                }
            }))
            .await
            .unwrap();
        assert_eq!(kakao["result"]["isError"], true);
        assert!(kakao["result"]["content"][0]["text"].as_str().unwrap().contains("kakaotalk"));

        // Refuses Drive mode
        let drive = srv
            .handle_request(&json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "skyfall_set_mode",
                    "arguments": { "mode": "drive" }
                }
            }))
            .await
            .unwrap();
        assert_eq!(drive["result"]["isError"], true);

        // Dry-run task succeeds with fake:demo
        let run = srv
            .handle_request(&json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {
                    "name": "skyfall_run_task",
                    "arguments": { "text": "open Notepad and type hello", "mode": "dry-run" }
                }
            }))
            .await
            .unwrap();
        assert_eq!(run["result"]["isError"], false);
        let body: Value = serde_json::from_str(run["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(body["status"], "done");
        assert_eq!(body["mode"], "dry-run");
    }
}
