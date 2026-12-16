//! Linux platform backend stub behind `skyfall-core::platform` traits.
//!
//! Compiles cleanly on both Linux and Windows so the Linux backend can
//! implement PipeWire/xdg-desktop-portal capture, AT-SPI Background execution,
//! and evdev/X11 Esc-twice monitoring directly behind the shared traits.

use skyfall_core::commands::Command;
use skyfall_core::exclusions::ExclusionPolicy;
use skyfall_core::killswitch::KillSwitch;
use skyfall_core::platform::{
    BackgroundExecutor, CaptureBackend, DisplayGeometry, DoctorCheck, DriveExecutor, ElementTable, ExecOutcome, Frame,
    InputMonitor, PlatformError, PlatformHost, RawCapture, WindowInfo,
};

fn not_impl(feature: &str) -> PlatformError {
    PlatformError::NotImplemented(format!(
        "Linux backend ({feature}) is a stub; implement PipeWire/portal + AT-SPI in skyfall-linux"
    ))
}

#[derive(Debug, Default)]
pub struct LinuxCaptureStub;

impl CaptureBackend for LinuxCaptureStub {
    fn name(&self) -> &str {
        "linux-pipewire-stub"
    }

    fn grab(
        &mut self,
        _display: &DisplayGeometry,
        _max_edge: u32,
        _extra_excludes: &[String],
    ) -> Result<RawCapture, PlatformError> {
        Err(not_impl("PipeWire / xdg-desktop-portal capture"))
    }
}

#[derive(Debug, Default)]
pub struct LinuxBackgroundStub;

impl BackgroundExecutor for LinuxBackgroundStub {
    fn name(&self) -> &str {
        "linux-atspi-stub"
    }

    fn bind_target(&mut self, target_app: &str, policy: &ExclusionPolicy) -> Result<WindowInfo, PlatformError> {
        // Hard exclusions still apply even on the stub.
        policy.check_target("", "", "", target_app)?;
        Err(not_impl("AT-SPI Background executor"))
    }

    fn inspect_elements(&mut self, _frame: &Frame) -> Result<ElementTable, PlatformError> {
        Err(not_impl("AT-SPI accessibility tree inspection"))
    }

    fn execute_command(
        &mut self,
        _cmd: &Command,
        _frame: Option<&Frame>,
        _table: Option<&ElementTable>,
        _policy: &ExclusionPolicy,
    ) -> Result<ExecOutcome, PlatformError> {
        Err(not_impl("AT-SPI Background action execution"))
    }

    fn read_primary_text(&mut self, _policy: &ExclusionPolicy) -> Result<String, PlatformError> {
        Err(not_impl("AT-SPI text readback"))
    }

    fn close_without_saving(&mut self, _policy: &ExclusionPolicy) -> Result<String, PlatformError> {
        Err(not_impl("AT-SPI window close"))
    }
}

#[derive(Debug)]
pub struct LinuxDriveStub {
    allow_drive: bool,
}

impl DriveExecutor for LinuxDriveStub {
    fn is_enabled(&self) -> bool {
        self.allow_drive
    }

    fn execute_command(&mut self, _cmd: &Command, _policy: &ExclusionPolicy) -> Result<ExecOutcome, PlatformError> {
        if !self.allow_drive {
            return Err(PlatformError::DriveDisabled(
                "Drive mode is OFF by default on Linux".into(),
            ));
        }
        Err(not_impl("Linux uinput/XTest Drive executor"))
    }

    fn release_all(&mut self) -> Result<usize, PlatformError> {
        Ok(0)
    }
}

#[derive(Debug, Default)]
pub struct LinuxHost;

impl LinuxHost {
    pub fn new() -> Self {
        Self
    }
}

impl PlatformHost for LinuxHost {
    fn platform_id(&self) -> &'static str {
        "linux"
    }

    fn list_displays(&self) -> Result<Vec<DisplayGeometry>, PlatformError> {
        Err(not_impl("display enumeration (Wayland/X11)"))
    }

    fn cursor_position(&self) -> Result<(f64, f64), PlatformError> {
        Err(not_impl("cursor position"))
    }

    fn list_visible_windows(&self) -> Result<Vec<WindowInfo>, PlatformError> {
        Err(not_impl("window enumeration"))
    }

    fn desktop_idle_seconds(&self) -> Result<f64, PlatformError> {
        Err(not_impl("idle timer"))
    }

    fn create_capture(&self) -> Result<Box<dyn CaptureBackend>, PlatformError> {
        Ok(Box::new(LinuxCaptureStub))
    }

    fn create_background_executor(&self) -> Result<Box<dyn BackgroundExecutor>, PlatformError> {
        Ok(Box::new(LinuxBackgroundStub))
    }

    fn create_drive_executor(&self, allow_drive: bool) -> Result<Box<dyn DriveExecutor>, PlatformError> {
        Ok(Box::new(LinuxDriveStub { allow_drive }))
    }

    fn start_input_monitor(
        &self,
        _killswitch: KillSwitch,
        _on_kill: Box<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn InputMonitor>, PlatformError> {
        Err(not_impl("global Esc-twice input monitor"))
    }

    fn doctor_checks(&self, policy: &ExclusionPolicy) -> Vec<DoctorCheck> {
        vec![
            DoctorCheck {
                name: "Linux capture".into(),
                status: "stub".into(),
                detail: "PipeWire / xdg-desktop-portal backend in progress".into(),
            },
            DoctorCheck {
                name: "Linux AT-SPI".into(),
                status: "stub".into(),
                detail: "AT-SPI Background executor in progress (Drive OFF by default)".into(),
            },
            DoctorCheck {
                name: "Exclusions".into(),
                status: "ok".into(),
                detail: format!(
                    "KakaoTalk=blocked+masked, PasswordMgrs=blocked+masked, Aside/Chrome={}",
                    if policy.allow_browser { "allowed" } else { "blocked (default)" }
                ),
            },
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_stub_returns_clear_not_implemented_and_enforces_exclusions() {
        let host = LinuxHost::new();
        assert_eq!(host.platform_id(), "linux");
        assert!(matches!(host.list_displays(), Err(PlatformError::NotImplemented(_))));
        let mut bg = host.create_background_executor().unwrap();
        let pol = ExclusionPolicy {
            allow_browser: false,
            ue_lock_paths: vec![],
            extra_capture_excludes: vec![],
        };
        assert!(matches!(
            bg.bind_target("KakaoTalk", &pol),
            Err(PlatformError::Excluded { ref rule, .. }) if rule == "kakaotalk"
        ));
        assert!(matches!(
            bg.bind_target("gedit", &pol),
            Err(PlatformError::NotImplemented(_))
        ));
        let mut drive = host.create_drive_executor(false).unwrap();
        assert!(!drive.is_enabled());
        let cmd = skyfall_core::commands::parse_line("move 1 2", false).unwrap();
        assert!(matches!(
            drive.execute_command(&cmd, &pol),
            Err(PlatformError::DriveDisabled(_))
        ));
    }
}
