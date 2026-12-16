//! Platform backend traits shared by Windows (`skyfall-win`) and Linux (`skyfall-linux`).

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::commands::Command;
use crate::exclusions::ExclusionPolicy;
use crate::killswitch::KillSwitch;

#[derive(Debug, Error)]
pub enum PlatformError {
    #[error("not implemented on this platform: {0}")]
    NotImplemented(String),
    #[error("excluded target ({rule}): {reason}")]
    Excluded { rule: String, reason: String },
    #[error("drive mode disabled: {0}")]
    DriveDisabled(String),
    #[error("target not found: {0}")]
    TargetNotFound(String),
    #[error("capture failed: {0}")]
    Capture(String),
    #[error("accessibility/UIA error: {0}")]
    Accessibility(String),
    #[error("input hook failed: {0}")]
    Hook(String),
    #[error("OS error: {0}")]
    Os(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InputMode {
    DryRun,
    Background,
    Drive,
    Guide,
}

impl InputMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            InputMode::DryRun => "dry-run",
            InputMode::Background => "background",
            InputMode::Drive => "drive",
            InputMode::Guide => "guide",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DisplayGeometry {
    pub display_id: u32,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub scale: f64,
    pub is_main: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WindowInfo {
    pub hwnd: u64,
    pub pid: u32,
    pub process_name: String,
    pub process_path: String,
    pub title: String,
    pub class_name: String,
    /// Physical screen rect `[left, top, right, bottom]`.
    pub rect: [i32; 4],
    pub visible: bool,
    pub minimized: bool,
    pub cloaked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UiaElement {
    pub n: u32,
    pub role: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub automation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    pub enabled: bool,
    pub is_password: bool,
    /// Frame-pixel coordinates `[x, y, w, h]`.
    pub rect: [i32; 4],
    pub hwnd: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ElementTable {
    pub table_id: String,
    pub frame_seq: u64,
    pub width: u32,
    pub height: u32,
    pub elements: Vec<UiaElement>,
}

impl ElementTable {
    pub fn get(&self, n: u32) -> Option<&UiaElement> {
        self.elements.iter().find(|e| e.n == n)
    }

    pub fn prompt_lines(&self, limit: usize) -> Vec<String> {
        self.elements
            .iter()
            .filter(|e| !e.is_password)
            .take(limit)
            .map(|e| {
                let cx = e.rect[0] + e.rect[2] / 2;
                let cy = e.rect[1] + e.rect[3] / 2;
                let mut line = format!("#{} {}", e.n, e.role);
                if !e.name.is_empty() {
                    let clipped: String = e.name.chars().take(60).collect();
                    line.push_str(&format!(" \"{}\"", clipped.replace('"', "\\\"")));
                }
                if let Some(ref v) = e.value {
                    if !v.is_empty() && v != &e.name {
                        let clipped: String = v.chars().take(60).collect();
                        line.push_str(&format!(" = \"{}\"", clipped.replace('"', "\\\"")));
                    }
                }
                if !e.enabled {
                    line.push_str(" (disabled)");
                }
                format!("{line} @{cx},{cy}")
            })
            .collect()
    }
}

#[derive(Debug, Clone)]
pub struct RawCapture {
    pub width: u32,
    pub height: u32,
    /// Tightly packed RGB8 pixels (`width * height * 3`).
    pub rgb: Vec<u8>,
    pub backend: String,
    pub masked_windows: usize,
}

#[derive(Debug, Clone)]
pub struct Frame {
    pub seq: u64,
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub t_sec: f64,
    pub display: DisplayGeometry,
    pub changed: bool,
    pub diff: f64,
    pub backend: String,
    pub masked_windows: usize,
    pub grab_ms: f64,
    pub encode_ms: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecOutcome {
    pub via: String,
    pub injected: bool,
    pub pointer_moved: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub name: String,
    pub status: String,
    pub detail: String,
}

/// Captures frames from a display, masking excluded windows before returning RGB.
pub trait CaptureBackend: Send {
    fn name(&self) -> &str;
    fn grab(
        &mut self,
        display: &DisplayGeometry,
        max_edge: u32,
        extra_excludes: &[String],
    ) -> Result<RawCapture, PlatformError>;
}

/// Executes actions inside a bound target app via OS accessibility (pointer never moves).
pub trait BackgroundExecutor: Send {
    fn name(&self) -> &str;
    fn bind_target(&mut self, target_app: &str, policy: &ExclusionPolicy) -> Result<WindowInfo, PlatformError>;
    fn inspect_elements(&mut self, frame: &Frame) -> Result<ElementTable, PlatformError>;
    fn execute_command(
        &mut self,
        cmd: &Command,
        frame: Option<&Frame>,
        table: Option<&ElementTable>,
        policy: &ExclusionPolicy,
    ) -> Result<ExecOutcome, PlatformError>;
    fn read_primary_text(&mut self, policy: &ExclusionPolicy) -> Result<String, PlatformError>;
    fn close_without_saving(&mut self, policy: &ExclusionPolicy) -> Result<String, PlatformError>;
}

/// Hardware input injection (Drive mode): stays OFF by default.
pub trait DriveExecutor: Send {
    fn is_enabled(&self) -> bool;
    fn execute_command(&mut self, cmd: &Command, policy: &ExclusionPolicy) -> Result<ExecOutcome, PlatformError>;
    fn release_all(&mut self) -> Result<usize, PlatformError>;
}

/// Global listen-only input hook (Esc twice stops everything and releases held keys).
pub trait InputMonitor: Send {
    fn stop(self: Box<Self>);
}

/// Top-level OS platform provider behind which Windows and Linux backends plug in.
pub trait PlatformHost: Send + Sync {
    fn platform_id(&self) -> &'static str;
    fn list_displays(&self) -> Result<Vec<DisplayGeometry>, PlatformError>;
    fn cursor_position(&self) -> Result<(f64, f64), PlatformError>;
    fn list_visible_windows(&self) -> Result<Vec<WindowInfo>, PlatformError>;
    fn desktop_idle_seconds(&self) -> Result<f64, PlatformError>;
    fn create_capture(&self) -> Result<Box<dyn CaptureBackend>, PlatformError>;
    fn create_background_executor(&self) -> Result<Box<dyn BackgroundExecutor>, PlatformError>;
    fn create_drive_executor(&self, allow_drive: bool) -> Result<Box<dyn DriveExecutor>, PlatformError>;
    fn start_input_monitor(
        &self,
        killswitch: KillSwitch,
        on_kill: Box<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn InputMonitor>, PlatformError>;
    fn doctor_checks(&self, policy: &ExclusionPolicy) -> Vec<DoctorCheck>;
}
