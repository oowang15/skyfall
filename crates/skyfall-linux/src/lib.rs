//! Linux platform backend implementing `skyfall_core::platform::PlatformHost`.
//!
//! Wayland-only design on official APIs: GNOME Shell screenshot capture, AT-SPI
//! Background execution (pointer never moves), a layered Esc-twice monitor, and Drive
//! mode locked OFF. Hard exclusions match the Windows backend exactly.

#[cfg(target_os = "linux")]
pub mod atspi;
#[cfg(target_os = "linux")]
pub mod capture;
#[cfg(target_os = "linux")]
pub mod desktop;
#[cfg(target_os = "linux")]
pub mod drive;
#[cfg(target_os = "linux")]
pub mod hooks;

use skyfall_core::exclusions::ExclusionPolicy;
use skyfall_core::killswitch::KillSwitch;
use skyfall_core::platform::{
    BackgroundExecutor, CaptureBackend, DisplayGeometry, DoctorCheck, DriveExecutor, InputMonitor, PlatformError,
    PlatformHost, WindowInfo,
};

#[derive(Debug, Default)]
pub struct LinuxHost;

impl LinuxHost {
    pub fn new() -> Self {
        Self
    }
}

#[cfg(target_os = "linux")]
impl PlatformHost for LinuxHost {
    fn platform_id(&self) -> &'static str {
        "linux"
    }

    fn list_displays(&self) -> Result<Vec<DisplayGeometry>, PlatformError> {
        desktop::list_displays()
    }

    fn cursor_position(&self) -> Result<(f64, f64), PlatformError> {
        desktop::cursor_position()
    }

    fn list_visible_windows(&self) -> Result<Vec<WindowInfo>, PlatformError> {
        atspi::list_windows()
    }

    fn desktop_idle_seconds(&self) -> Result<f64, PlatformError> {
        desktop::desktop_idle_seconds()
    }

    fn create_capture(&self) -> Result<Box<dyn CaptureBackend>, PlatformError> {
        Ok(Box::new(capture::PortalScreenshotCapture::new()))
    }

    fn create_background_executor(&self) -> Result<Box<dyn BackgroundExecutor>, PlatformError> {
        Ok(Box::new(atspi::LinuxAtspiBackground::new()?))
    }

    fn create_drive_executor(&self, allow_drive: bool) -> Result<Box<dyn DriveExecutor>, PlatformError> {
        Ok(Box::new(drive::LinuxDriveExecutor::new(allow_drive)))
    }

    fn start_input_monitor(
        &self,
        killswitch: KillSwitch,
        on_kill: Box<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn InputMonitor>, PlatformError> {
        let mon = hooks::LinuxInputMonitor::start(killswitch, on_kill)?;
        Ok(Box::new(mon))
    }

    fn doctor_checks(&self, policy: &ExclusionPolicy) -> Vec<DoctorCheck> {
        let mut out = Vec::new();

        // 1. Shell screenshot capture + masking check
        let cap_check = match (self.list_displays(), self.create_capture()) {
            (Ok(disps), Ok(mut cap)) if !disps.is_empty() => {
                match cap.grab(&disps[0], 640, &policy.extra_capture_excludes) {
                    Ok(raw) => DoctorCheck {
                        name: "Portal capture".into(),
                        status: "ok".into(),
                        detail: format!(
                            "{} ({}x{}, masked {} excluded window(s))",
                            raw.backend, raw.width, raw.height, raw.masked_windows
                        ),
                    },
                    Err(e) => DoctorCheck {
                        name: "Portal capture".into(),
                        status: "FAIL".into(),
                        detail: e.to_string(),
                    },
                }
            }
            (Err(e), _) | (_, Err(e)) => DoctorCheck {
                name: "Portal capture".into(),
                status: "FAIL".into(),
                detail: e.to_string(),
            },
            _ => DoctorCheck {
                name: "Portal capture".into(),
                status: "FAIL".into(),
                detail: "no displays found".into(),
            },
        };
        out.push(cap_check);

        // 2. AT-SPI check
        let atspi_check = match atspi::list_windows() {
            Ok(wins) => DoctorCheck {
                name: "Linux AT-SPI".into(),
                status: "ok".into(),
                detail: format!(
                    "Background mode ready ({} window(s) visible, pointer never moves); Drive RemoteDesktop/libei OFF by default",
                    wins.len()
                ),
            },
            Err(e) => DoctorCheck {
                name: "Linux AT-SPI".into(),
                status: "FAIL".into(),
                detail: e.to_string(),
            },
        };
        out.push(atspi_check);

        // 3. Layered Esc-twice monitor check
        let esc_check = match hooks::LinuxInputMonitor::start(KillSwitch::default(), Box::new(|| {})) {
            Ok(mon) => {
                let layer = mon.layer().to_string();
                Box::new(mon).stop();
                DoctorCheck {
                    name: "Esc x2 monitor".into(),
                    status: "ok".into(),
                    detail: format!("installed and stopped cleanly [{layer}]"),
                }
            }
            Err(e) => DoctorCheck {
                name: "Esc x2 monitor".into(),
                status: "FAIL".into(),
                detail: e.to_string(),
            },
        };
        out.push(esc_check);

        // 4. Pointer position source check (needed for honest pointer-moved proofs)
        let ptr_check = match self.cursor_position() {
            Ok((x, y)) => DoctorCheck {
                name: "Pointer query".into(),
                status: "ok".into(),
                detail: format!("XWayland XQueryPointer at ({x:.0},{y:.0})"),
            },
            Err(e) => DoctorCheck {
                name: "Pointer query".into(),
                status: "FAIL".into(),
                detail: e.to_string(),
            },
        };
        out.push(ptr_check);

        // 5. Hard exclusions check
        let ue_state = match policy.active_ue_lock() {
            Some(p) => format!("ACTIVE ({})", p.display()),
            None => "inactive".into(),
        };
        out.push(DoctorCheck {
            name: "Exclusions".into(),
            status: "ok".into(),
            detail: format!(
                "KakaoTalk=blocked+masked, PasswordMgrs=blocked+masked, UE-lock={ue_state}, Aside/Chrome={}",
                if policy.allow_browser { "allowed (--allow-browser)" } else { "blocked (default)" }
            ),
        });

        out
    }
}

#[cfg(not(target_os = "linux"))]
fn not_impl(feature: &str) -> PlatformError {
    PlatformError::NotImplemented(format!(
        "Linux backend ({feature}) is a stub on this OS; build on Linux for the full backend"
    ))
}

#[cfg(not(target_os = "linux"))]
struct LinuxCaptureStub;

#[cfg(not(target_os = "linux"))]
impl CaptureBackend for LinuxCaptureStub {
    fn name(&self) -> &str {
        "linux-pipewire-stub"
    }

    fn grab(
        &mut self,
        _display: &DisplayGeometry,
        _max_edge: u32,
        _extra_excludes: &[String],
    ) -> Result<skyfall_core::platform::RawCapture, PlatformError> {
        Err(not_impl("PipeWire / xdg-desktop-portal capture"))
    }
}

#[cfg(not(target_os = "linux"))]
struct LinuxBackgroundStub;

#[cfg(not(target_os = "linux"))]
impl BackgroundExecutor for LinuxBackgroundStub {
    fn name(&self) -> &str {
        "linux-atspi-stub"
    }

    fn bind_target(&mut self, target_app: &str, policy: &ExclusionPolicy) -> Result<WindowInfo, PlatformError> {
        policy.check_target("", "", "", target_app)?;
        Err(not_impl("AT-SPI Background executor"))
    }

    fn inspect_elements(
        &mut self,
        _frame: &skyfall_core::platform::Frame,
    ) -> Result<skyfall_core::platform::ElementTable, PlatformError> {
        Err(not_impl("AT-SPI accessibility tree inspection"))
    }

    fn execute_command(
        &mut self,
        _cmd: &skyfall_core::commands::Command,
        _frame: Option<&skyfall_core::platform::Frame>,
        _table: Option<&skyfall_core::platform::ElementTable>,
        _policy: &ExclusionPolicy,
    ) -> Result<skyfall_core::platform::ExecOutcome, PlatformError> {
        Err(not_impl("AT-SPI Background action execution"))
    }

    fn read_primary_text(&mut self, _policy: &ExclusionPolicy) -> Result<String, PlatformError> {
        Err(not_impl("AT-SPI text readback"))
    }

    fn close_without_saving(&mut self, _policy: &ExclusionPolicy) -> Result<String, PlatformError> {
        Err(not_impl("AT-SPI window close"))
    }
}

#[cfg(not(target_os = "linux"))]
struct LinuxDriveStub {
    allow_drive: bool,
}

#[cfg(not(target_os = "linux"))]
impl DriveExecutor for LinuxDriveStub {
    fn is_enabled(&self) -> bool {
        self.allow_drive
    }

    fn execute_command(
        &mut self,
        _cmd: &skyfall_core::commands::Command,
        _policy: &ExclusionPolicy,
    ) -> Result<skyfall_core::platform::ExecOutcome, PlatformError> {
        if !self.allow_drive {
            return Err(PlatformError::DriveDisabled("Drive mode is OFF by default on Linux".into()));
        }
        Err(not_impl("Linux uinput/XTest Drive executor"))
    }

    fn release_all(&mut self) -> Result<usize, PlatformError> {
        Ok(0)
    }
}

#[cfg(not(target_os = "linux"))]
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

#[cfg(all(test, not(target_os = "linux")))]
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

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use super::*;

    #[test]
    fn linux_drive_is_off_by_default() {
        let host = LinuxHost::new();
        let pol = ExclusionPolicy {
            allow_browser: false,
            ue_lock_paths: vec![],
            extra_capture_excludes: vec![],
        };
        let mut drive = host.create_drive_executor(false).unwrap();
        assert!(!drive.is_enabled());
        let cmd = skyfall_core::commands::parse_line("move 10 10", false).unwrap();
        assert!(matches!(
            drive.execute_command(&cmd, &pol),
            Err(PlatformError::DriveDisabled(_))
        ));
        assert_eq!(drive.release_all().unwrap(), 0);
    }

    #[test]
    fn linux_displays_atspi_and_hook_smoke() {
        let host = LinuxHost::new();
        assert_eq!(host.platform_id(), "linux");
        let disps = host.list_displays().unwrap();
        assert!(!disps.is_empty());
        assert!(disps[0].is_main);
        assert!(disps[0].width > 0.0 && disps[0].height > 0.0);

        let mon = host
            .start_input_monitor(KillSwitch::default(), Box::new(|| {}))
            .unwrap();
        mon.stop();

        let pol = ExclusionPolicy {
            allow_browser: false,
            ue_lock_paths: vec![],
            extra_capture_excludes: vec![],
        };
        let mut bg = host.create_background_executor().unwrap();
        assert!(matches!(
            bg.bind_target("KakaoTalk", &pol),
            Err(PlatformError::Excluded { ref rule, .. }) if rule == "kakaotalk"
        ));
        assert!(matches!(
            bg.bind_target("Aside", &pol),
            Err(PlatformError::Excluded { ref rule, .. }) if rule == "aside_chrome"
        ));
        assert!(matches!(
            bg.bind_target("1Password", &pol),
            Err(PlatformError::Excluded { ref rule, .. }) if rule == "password_manager"
        ));
    }

    #[test]
    #[ignore = "calls live portal Screenshot; run with --ignored after granting one-time portal consent"]
    fn linux_doctor_reports_all_checks() {
        let host = LinuxHost::new();
        let pol = ExclusionPolicy {
            allow_browser: false,
            ue_lock_paths: vec![],
            extra_capture_excludes: vec![],
        };
        let checks = host.doctor_checks(&pol);
        assert_eq!(checks.len(), 5);
        for chk in &checks {
            assert_ne!(chk.status, "FAIL", "doctor check {} failed: {}", chk.name, chk.detail);
        }
    }
}
