//! Planner loop coordinating capture, provider streaming, safety gate, executor, and telemetry.

use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::capture::{encode_jpeg, ChangeGate};
use crate::commands::{parse_line, Command, ParseError};
use crate::config::Config;
use crate::exclusions::ExclusionPolicy;
use crate::killswitch::KillSwitch;
use crate::platform::{
    BackgroundExecutor, CaptureBackend, DisplayGeometry, ElementTable, Frame, InputMode, PlatformHost,
};
use crate::prompt::{system_prompt, turn_context};
use crate::provider::{ChatMessage, PlannerProvider, ProviderError};
use crate::safety::{GateAction, SafetyGate};
use crate::telemetry::{ActionTiming, Telemetry};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunResult {
    pub status: String, // done | max_turns | stopped | denied | error
    pub summary: String,
    pub turns: usize,
    pub commands: usize,
    pub planned_lines: Vec<String>,
    pub timings: Vec<ActionTiming>,
    pub grabs: usize,
    pub kept: usize,
    pub log_path: Option<String>,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_ms: Option<f64>,
}

pub struct RunOptions {
    pub mode: InputMode,
    pub target_app: Option<String>,
    pub max_turns: usize,
    pub confirmations: bool,
    pub allow_browser: bool,
    pub quiet: bool,
}

pub fn pick_display(host: &dyn PlatformHost, requested: u32) -> Result<DisplayGeometry, String> {
    let displays = host.list_displays().map_err(|e| e.to_string())?;
    if displays.is_empty() {
        return Err("no displays detected".into());
    }
    if requested > 0 {
        if let Some(d) = displays.iter().find(|d| d.display_id == requested) {
            return Ok(d.clone());
        }
        let idx = (requested as usize).saturating_sub(1);
        if let Some(d) = displays.get(idx) {
            return Ok(d.clone());
        }
    }
    if let Ok((cx, cy)) = host.cursor_position() {
        if let Some(d) = displays
            .iter()
            .find(|d| cx >= d.x && cx < d.x + d.width && cy >= d.y && cy < d.y + d.height)
        {
            return Ok(d.clone());
        }
    }
    Ok(displays.into_iter().next().unwrap())
}

pub fn grab_frame(
    capture: &mut dyn CaptureBackend,
    display: &DisplayGeometry,
    cfg: &Config,
    gate: &mut ChangeGate,
    seq: &mut u64,
    start: Instant,
    force_keep: bool,
) -> Result<Option<Frame>, String> {
    let t_sec = start.elapsed().as_secs_f64();
    let g0 = Instant::now();
    let raw = capture
        .grab(display, cfg.max_edge, &cfg.exclude_apps)
        .map_err(|e| e.to_string())?;
    let grab_ms = g0.elapsed().as_secs_f64() * 1000.0;

    let (keep, changed, diff) = gate.check(&raw.rgb, raw.width, raw.height, t_sec);
    if !keep && !force_keep {
        return Ok(None);
    }
    let e0 = Instant::now();
    let jpeg = encode_jpeg(&raw.rgb, raw.width, raw.height, cfg.jpeg_quality)?;
    let encode_ms = e0.elapsed().as_secs_f64() * 1000.0;
    *seq += 1;
    Ok(Some(Frame {
        seq: *seq,
        jpeg,
        width: raw.width,
        height: raw.height,
        t_sec,
        display: display.clone(),
        changed,
        diff,
        backend: raw.backend,
        masked_windows: raw.masked_windows,
        grab_ms,
        encode_ms,
    }))
}

pub async fn run_task(
    task: &str,
    cfg: &Config,
    host: &dyn PlatformHost,
    provider: &PlannerProvider,
    opts: &RunOptions,
    killswitch: KillSwitch,
    mut bg_exec: Option<Box<dyn BackgroundExecutor>>,
    mut print_line: impl FnMut(&str),
) -> RunResult {
    let start = Instant::now();
    let policy = ExclusionPolicy::from_env(opts.allow_browser, cfg.exclude_apps.clone());
    let mut tele = Telemetry::open(&cfg.runs_dir).ok();
    let log_path = tele.as_ref().map(|t| t.path.display().to_string());

    if let Some(ref mut t) = tele {
        t.event(
            "session",
            serde_json::json!({
                "provider": provider.display_name(),
                "decider": cfg.decider,
                "mode": opts.mode.as_str(),
                "target_app": opts.target_app,
            }),
        );
    }

    if opts.mode == InputMode::Drive {
        return RunResult {
            status: "denied".into(),
            summary: String::new(),
            turns: 0,
            commands: 0,
            planned_lines: Vec::new(),
            timings: Vec::new(),
            grabs: 0,
            kept: 0,
            log_path,
            error: Some("Drive mode is OFF by default and disabled on this host".into()),
            startup_ms: None,
        };
    }

    let display = match pick_display(host, cfg.display) {
        Ok(d) => d,
        Err(err) => {
            return RunResult {
                status: "error".into(),
                summary: String::new(),
                turns: 0,
                commands: 0,
                planned_lines: Vec::new(),
                timings: Vec::new(),
                grabs: 0,
                kept: 0,
                log_path,
                error: Some(err),
                startup_ms: None,
            };
        }
    };

    let mut capture = match host.create_capture() {
        Ok(c) => c,
        Err(err) => {
            return RunResult {
                status: "error".into(),
                summary: String::new(),
                turns: 0,
                commands: 0,
                planned_lines: Vec::new(),
                timings: Vec::new(),
                grabs: 0,
                kept: 0,
                log_path,
                error: Some(err.to_string()),
                startup_ms: None,
            };
        }
    };

    if opts.mode == InputMode::Background {
        let Some(ref target) = opts.target_app else {
            return RunResult {
                status: "error".into(),
                summary: String::new(),
                turns: 0,
                commands: 0,
                planned_lines: Vec::new(),
                timings: Vec::new(),
                grabs: 0,
                kept: 0,
                log_path,
                error: Some("Background mode requires --target-app".into()),
                startup_ms: None,
            };
        };
        if bg_exec.is_none() {
            match host.create_background_executor() {
                Ok(mut ex) => {
                    if let Err(err) = ex.bind_target(target, &policy) {
                        return RunResult {
                            status: "denied".into(),
                            summary: String::new(),
                            turns: 0,
                            commands: 0,
                            planned_lines: Vec::new(),
                            timings: Vec::new(),
                            grabs: 0,
                            kept: 0,
                            log_path,
                            error: Some(err.to_string()),
                            startup_ms: None,
                        };
                    }
                    bg_exec = Some(ex);
                }
                Err(err) => {
                    return RunResult {
                        status: "error".into(),
                        summary: String::new(),
                        turns: 0,
                        commands: 0,
                        planned_lines: Vec::new(),
                        timings: Vec::new(),
                        grabs: 0,
                        kept: 0,
                        log_path,
                        error: Some(err.to_string()),
                        startup_ms: None,
                    };
                }
            }
        }
    }

    let windows_rules = host.platform_id() == "windows";
    let mut safety = SafetyGate::new(
        opts.mode != InputMode::DryRun,
        opts.confirmations,
        windows_rules,
        policy.clone(),
    );

    let mut change_gate = ChangeGate::new(cfg.change_threshold, cfg.heartbeat_s);
    let mut seq = 0u64;
    let mut grabs = 0usize;
    let mut kept = 0usize;
    let mut confirmed: Vec<String> = Vec::new();
    let mut feedback: Vec<String> = Vec::new();
    let mut planned_lines: Vec<String> = Vec::new();
    let mut timings: Vec<ActionTiming> = Vec::new();
    let mut total_cmds = 0usize;
    let mut final_status = "max_turns".to_string();
    let mut final_summary = String::new();
    let mut final_error: Option<String> = None;

    print_line(&format!(
        "capture: {} display {} {:.0}x{:.0} px @{}x, <= {} px, change-gated",
        capture.name(),
        display.display_id,
        display.width,
        display.height,
        display.scale,
        cfg.max_edge
    ));
    print_line(&format!("task: {task}"));

    let max_turns = opts.max_turns.max(1);
    let mut turns_run = 0usize;
    let mut startup_ms: Option<f64> = None;

    // One persistent provider session per Skyfall run, reused across all turns.
    let mut session = provider.open_session();
    let initial_sys = system_prompt(host.platform_id(), opts.mode, bg_exec.is_some());
    if !killswitch.is_stopped() {
        match session.start(Some(&initial_sys)).await {
            Ok(Some(ms)) => {
                startup_ms = Some(ms);
                let sid_info = session
                    .session_id()
                    .map(|s| format!(", session={s}"))
                    .unwrap_or_default();
                print_line(&format!(
                    "provider ready: {} (startup={ms:.0} ms{sid_info})",
                    session.display_name()
                ));
                if let Some(ref mut t) = tele {
                    t.event(
                        "provider_startup",
                        serde_json::json!({
                            "provider": session.display_name(),
                            "startup_ms": ms,
                            "session_id": session.session_id(),
                        }),
                    );
                }
            }
            Ok(None) => {}
            Err(err) => {
                session.close().await;
                if let Some(ref mut t) = tele {
                    t.event(
                        "run_done",
                        serde_json::json!({
                            "status": "error",
                            "summary": "",
                            "turns": 0,
                            "commands": 0,
                            "error": err.to_string(),
                        }),
                    );
                }
                return RunResult {
                    status: "error".into(),
                    summary: String::new(),
                    turns: 0,
                    commands: 0,
                    planned_lines: Vec::new(),
                    timings: Vec::new(),
                    grabs,
                    kept,
                    log_path,
                    error: Some(err.to_string()),
                    startup_ms: None,
                };
            }
        }
    }

    for turn in 1..=max_turns {
        if killswitch.is_stopped() {
            final_status = "stopped".into();
            final_summary = killswitch.reason().unwrap_or_else(|| "stopped".into());
            break;
        }
        turns_run = turn;

        let obs0 = Instant::now();
        grabs += 1;
        let frame = match grab_frame(&mut *capture, &display, cfg, &mut change_gate, &mut seq, start, true) {
            Ok(Some(f)) => {
                kept += 1;
                f
            }
            Ok(None) => continue,
            Err(err) => {
                final_status = "error".into();
                final_error = Some(err);
                break;
            }
        };
        let obs_ms = obs0.elapsed().as_secs_f64() * 1000.0;

        let table: Option<ElementTable> = if let Some(ref mut ex) = bg_exec {
            ex.inspect_elements(&frame).ok()
        } else {
            None
        };

        if let Some(ref mut t) = tele {
            t.event(
                "turn",
                serde_json::json!({
                    "turn": turn,
                    "frame_seq": frame.seq,
                    "masked_windows": frame.masked_windows,
                }),
            );
        }

        print_line(&format!(
            "turn {turn}: frame #{} {}x{}, {} KB (masked {} window(s)) -> {}",
            frame.seq,
            frame.width,
            frame.height,
            frame.jpeg.len() / 1024,
            frame.masked_windows,
            provider.display_name()
        ));

        let cursor = host.cursor_position().ok();
        let sys_msg = system_prompt(host.platform_id(), opts.mode, table.is_some());
        let user_msg = turn_context(task, turn, &frame, cursor, table.as_ref(), &confirmed, &feedback);
        let messages = vec![
            ChatMessage {
                role: "system".into(),
                content: sys_msg,
            },
            ChatMessage {
                role: "user".into(),
                content: user_msg,
            },
        ];

        let stream_res = match session
            .complete(&messages, &[&frame], cfg.max_tokens, Some(&killswitch))
            .await
        {
            Ok(r) => r,
            Err(ProviderError::Aborted(msg)) => {
                final_status = "stopped".into();
                final_summary = killswitch.reason().unwrap_or(msg);
                break;
            }
            Err(err) => {
                final_status = "error".into();
                final_error = Some(err.to_string());
                break;
            }
        };

        if let Some(ref mut t) = tele {
            t.event("turn_done", serde_json::json!({ "turn": turn, "text": stream_res.text }));
        }

        let mut turn_done = false;
        let mut cmd_idx = 0usize;

        for raw_line in stream_res.text.lines() {
            if killswitch.is_stopped() {
                final_status = "stopped".into();
                final_summary = killswitch.reason().unwrap_or_else(|| "stopped".into());
                turn_done = true;
                break;
            }
            let cmd = match parse_line(raw_line, windows_rules) {
                Ok(c) => c,
                Err(ParseError::Empty) => continue,
                Err(err) => {
                    feedback.push(format!("ignored invalid line {:?}: {err}", raw_line.trim()));
                    continue;
                }
            };
            cmd_idx += 1;
            total_cmds += 1;
            let label = format!("{turn}.{cmd_idx}");
            let raw_cmd = cmd.raw();
            planned_lines.push(raw_cmd.clone());

            let target_label = match &cmd {
                Command::ElPress { n } | Command::ElFocus { n } | Command::ElType { n, .. } => table
                    .as_ref()
                    .and_then(|tb| tb.get(*n))
                    .map(|el| format!("{} {:?}", el.role, el.name))
                    .unwrap_or_default(),
                _ => String::new(),
            };

            let verdict = safety.assess(&cmd, &target_label, &format!("Task: {task}"));
            if !opts.quiet {
                print_line(&format!("cmd {label}  {raw_cmd}"));
                print_line(&format!(
                    "  gate: {:?} risk={:.2} ({}, {:.0} ms)",
                    verdict.action,
                    verdict.risk.unwrap_or(0.0),
                    verdict.backend,
                    verdict.decision_ms
                ));
            }

            if verdict.action == GateAction::Deny {
                final_status = "denied".into();
                final_error = Some(format!("safety gate denied {raw_cmd}: {}", verdict.reason));
                turn_done = true;
                break;
            }

            let d0 = Instant::now();
            if let Command::Done { ref summary } = cmd {
                final_status = "done".into();
                final_summary = summary.clone();
                let disp_ms = d0.elapsed().as_secs_f64() * 1000.0;
                let at = ActionTiming {
                    label,
                    command: raw_cmd.clone(),
                    obs_ms: Some(obs_ms),
                    net_ms: Some(stream_res.first_token_ms),
                    inf_ms: Some((stream_res.total_ms - stream_res.first_token_ms).max(0.0)),
                    line_ms: Some(0.0),
                    disp_ms: Some(disp_ms),
                    app_ms: None,
                    fb_ms: None,
                    total_ms: Some(obs_ms + stream_res.total_ms + disp_ms),
                };
                if let Some(ref mut t) = tele {
                    t.event("timing", serde_json::to_value(&at).unwrap_or_default());
                }
                timings.push(at);
                turn_done = true;
                break;
            }

            if opts.mode == InputMode::DryRun {
                if !opts.quiet {
                    print_line(&format!("  dry-run: simulated (nothing injected)"));
                }
                confirmed.push(raw_cmd.clone());
                safety.record_executed(&cmd);
            } else if opts.mode == InputMode::Background {
                if verdict.action == GateAction::Confirm {
                    final_status = "denied".into();
                    final_error = Some(format!("confirmation required for {raw_cmd}: {}", verdict.reason));
                    turn_done = true;
                    break;
                }
                if let Some(ref mut ex) = bg_exec {
                    match ex.execute_command(&cmd, Some(&frame), table.as_ref(), &policy) {
                        Ok(outcome) => {
                            if !opts.quiet {
                                print_line(&format!(
                                    "  background: via={} pointer_moved={} {}",
                                    outcome.via, outcome.pointer_moved, outcome.detail
                                ));
                            }
                            confirmed.push(raw_cmd.clone());
                            safety.record_executed(&cmd);
                        }
                        Err(err) => {
                            feedback.push(format!("command failed ({raw_cmd}): {err}"));
                            print_line(&format!("  background error: {err}"));
                        }
                    }
                }
            }

            let disp_ms = d0.elapsed().as_secs_f64() * 1000.0;
            let at = ActionTiming {
                label,
                command: raw_cmd,
                obs_ms: Some(obs_ms),
                net_ms: Some(stream_res.first_token_ms),
                inf_ms: Some((stream_res.total_ms - stream_res.first_token_ms).max(0.0)),
                line_ms: Some(0.0),
                disp_ms: Some(disp_ms),
                app_ms: None,
                fb_ms: None,
                total_ms: Some(obs_ms + stream_res.total_ms + disp_ms),
            };
            if let Some(ref mut t) = tele {
                t.event("timing", serde_json::to_value(&at).unwrap_or_default());
            }
            timings.push(at);
        }

        if turn_done {
            break;
        }
    }

    // Always close the provider session cleanly (EOF -> clean exit for Muse).
    session.close().await;

    if let Some(ref mut t) = tele {
        t.event(
            "run_done",
            serde_json::json!({
                "status": final_status,
                "summary": final_summary,
                "turns": turns_run,
                "commands": total_cmds,
                "startup_ms": startup_ms,
            }),
        );
    }

    RunResult {
        status: final_status,
        summary: final_summary,
        turns: turns_run,
        commands: total_cmds,
        planned_lines,
        timings,
        grabs,
        kept,
        log_path,
        error: final_error,
        startup_ms,
    }
}
