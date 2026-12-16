//! Local JSONL telemetry and `skyfall replay` timing tables.

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use chrono::Local;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionTiming {
    pub label: String,
    pub command: String,
    pub obs_ms: Option<f64>,
    pub net_ms: Option<f64>,
    pub inf_ms: Option<f64>,
    pub line_ms: Option<f64>,
    pub disp_ms: Option<f64>,
    pub app_ms: Option<f64>,
    pub fb_ms: Option<f64>,
    pub total_ms: Option<f64>,
}

pub struct Telemetry {
    pub session_id: String,
    pub path: PathBuf,
    start: Instant,
    file: File,
}

impl Telemetry {
    pub fn open(runs_dir: &Path) -> std::io::Result<Self> {
        fs::create_dir_all(runs_dir)?;
        let stamp = Local::now().format("%Y%m%d-%H%M%S");
        let suffix = &uuid::Uuid::new_v4().simple().to_string()[..6];
        let session_id = format!("{stamp}-{suffix}");
        let path = runs_dir.join(format!("{session_id}.jsonl"));
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        Ok(Self {
            session_id,
            path,
            start: Instant::now(),
            file,
        })
    }

    pub fn elapsed_sec(&self) -> f64 {
        self.start.elapsed().as_secs_f64()
    }

    pub fn event(&mut self, kind: &str, mut fields: serde_json::Value) {
        if let Some(obj) = fields.as_object_mut() {
            obj.insert("type".into(), serde_json::Value::String(kind.into()));
            obj.insert("t".into(), serde_json::json!(round3(self.elapsed_sec())));
        }
        if let Ok(line) = serde_json::to_string(&fields) {
            let _ = writeln!(self.file, "{line}");
            let _ = self.file.flush();
        }
    }
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn fmt_ms(v: Option<f64>) -> String {
    match v {
        Some(n) => format!("{:.0}", n),
        None => "-".into(),
    }
}

pub fn timing_table(timings: &[ActionTiming]) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{:<6} {:<36} {:>6} {:>6} {:>6} {:>6} {:>6} {:>6} {:>6} {:>7}\n",
        "#", "command", "obs", "net", "inf", "line", "disp", "app", "fb", "total"
    ));
    out.push_str(&"-".repeat(101));
    out.push('\n');
    for t in timings {
        let cmd: String = if t.command.chars().count() > 35 {
            format!("{}...", t.command.chars().take(32).collect::<String>())
        } else {
            t.command.clone()
        };
        out.push_str(&format!(
            "{:<6} {:<36} {:>6} {:>6} {:>6} {:>6} {:>6} {:>6} {:>6} {:>7}\n",
            t.label,
            cmd,
            fmt_ms(t.obs_ms),
            fmt_ms(t.net_ms),
            fmt_ms(t.inf_ms),
            fmt_ms(t.line_ms),
            fmt_ms(t.disp_ms),
            fmt_ms(t.app_ms),
            fmt_ms(t.fb_ms),
            fmt_ms(t.total_ms),
        ));
    }
    out
}

pub fn resolve_run_path(input: &Path) -> Result<PathBuf, String> {
    if input.is_file() {
        return Ok(input.to_path_buf());
    }
    if input.is_dir() {
        let mut entries: Vec<PathBuf> = fs::read_dir(input)
            .map_err(|e| format!("cannot read {}: {e}", input.display()))?
            .filter_map(|e| e.ok().map(|x| x.path()))
            .filter(|p| p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("jsonl"))
            .collect();
        entries.sort_by_key(|p| {
            let mtime = fs::metadata(p).and_then(|m| m.modified()).ok();
            (mtime, p.file_name().map(|n| n.to_os_string()))
        });
        return entries
            .pop()
            .ok_or_else(|| format!("no .jsonl runs found in {}", input.display()));
    }
    Err(format!("path does not exist: {}", input.display()))
}

pub fn format_replay(path: &Path) -> Result<String, String> {
    let resolved = resolve_run_path(path)?;
    let file = File::open(&resolved).map_err(|e| format!("cannot open {}: {e}", resolved.display()))?;
    let mut out = format!("replay {}\n", resolved.display());
    let mut timings = Vec::new();
    for line in BufReader::new(file).lines() {
        let raw = line.map_err(|e| format!("read error: {e}"))?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val: serde_json::Value =
            serde_json::from_str(trimmed).map_err(|e| format!("malformed jsonl line: {e}"))?;
        let kind = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let t = val.get("t").and_then(|v| v.as_f64()).unwrap_or(0.0);
        match kind {
            "session" => {
                out.push_str(&format!(
                    "session: provider={} decider={} mode={}\n",
                    val.get("provider").and_then(|v| v.as_str()).unwrap_or("?"),
                    val.get("decider").and_then(|v| v.as_str()).unwrap_or("?"),
                    val.get("mode").and_then(|v| v.as_str()).unwrap_or("?"),
                ));
            }
            "provider_startup" => {
                let ms = val.get("startup_ms").and_then(|v| v.as_f64()).unwrap_or(0.0);
                out.push_str(&format!("[{t:7.3}] provider startup: {ms:.0} ms\n"));
            }
            "turn" => {
                out.push_str(&format!(
                    "[{t:7.3}] turn {} frame #{}\n",
                    val.get("turn").and_then(|v| v.as_u64()).unwrap_or(0),
                    val.get("frame_seq").and_then(|v| v.as_u64()).unwrap_or(0),
                ));
            }
            "turn_done" => {
                if let Some(txt) = val.get("text").and_then(|v| v.as_str()) {
                    for l in txt.lines() {
                        if !l.trim().is_empty() {
                            out.push_str(&format!("           | {}\n", l.trim()));
                        }
                    }
                }
            }
            "timing" => {
                if let Ok(at) = serde_json::from_value::<ActionTiming>(val.clone()) {
                    timings.push(at);
                }
            }
            "run_done" => {
                out.push_str(&format!(
                    "[{t:7.3}] {}: {}\n",
                    val.get("status").and_then(|v| v.as_str()).unwrap_or("done"),
                    val.get("summary").and_then(|v| v.as_str()).unwrap_or(""),
                ));
            }
            _ => {}
        }
    }
    if !timings.is_empty() {
        out.push('\n');
        out.push_str(&timing_table(&timings));
    }
    Ok(out)
}
