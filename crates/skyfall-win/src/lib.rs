//! Windows backend implementing `skyfall_core::platform::PlatformHost`.

#[cfg(windows)]
pub mod capture;
#[cfg(windows)]
pub mod drive;
#[cfg(windows)]
pub mod hooks;
#[cfg(windows)]
pub mod uia;
#[cfg(windows)]
pub mod win32;

use skyfall_core::exclusions::ExclusionPolicy;
use skyfall_core::killswitch::KillSwitch;
use skyfall_core::platform::{
    BackgroundExecutor, CaptureBackend, DisplayGeometry, DoctorCheck, DriveExecutor, InputMonitor, PlatformError,
    PlatformHost, WindowInfo,
};

#[derive(Debug, Default)]
pub struct WindowsHost;

impl WindowsHost {
    pub fn new() -> Self {
        Self
    }
}

#[cfg(windows)]
impl PlatformHost for WindowsHost {
    fn platform_id(&self) -> &'static str {
        "windows"
    }

    fn list_displays(&self) -> Result<Vec<DisplayGeometry>, PlatformError> {
        win32::list_displays()
    }

    fn cursor_position(&self) -> Result<(f64, f64), PlatformError> {
        win32::cursor_position()
    }

    fn list_visible_windows(&self) -> Result<Vec<WindowInfo>, PlatformError> {
        win32::list_visible_windows()
    }

    fn desktop_idle_seconds(&self) -> Result<f64, PlatformError> {
        win32::desktop_idle_seconds()
    }

    fn create_capture(&self) -> Result<Box<dyn CaptureBackend>, PlatformError> {
        Ok(Box::new(capture::DxgiCaptureBackend::new()))
    }

    fn create_background_executor(&self) -> Result<Box<dyn BackgroundExecutor>, PlatformError> {
        Ok(Box::new(uia::WindowsUiaBackground::new()?))
    }

    fn create_drive_executor(&self, allow_drive: bool) -> Result<Box<dyn DriveExecutor>, PlatformError> {
        Ok(Box::new(drive::WindowsDriveExecutor::new(allow_drive)))
    }

    fn start_input_monitor(
        &self,
        killswitch: KillSwitch,
        on_kill: Box<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn InputMonitor>, PlatformError> {
        let mon = hooks::WindowsInputMonitor::start(killswitch, on_kill)?;
        Ok(Box::new(mon))
    }

    fn doctor_checks(&self, policy: &ExclusionPolicy) -> Vec<DoctorCheck> {
        let mut out = Vec::new();

        // 1. DXGI capture + masking check
        let cap_check = match (self.list_displays(), self.create_capture()) {
            (Ok(disps), Ok(mut cap)) if !disps.is_empty() => {
                match cap.grab(&disps[0], 640, &policy.extra_capture_excludes) {
                    Ok(raw) => DoctorCheck {
                        name: "DXGI capture".into(),
                        status: "ok".into(),
                        detail: format!(
                            "{} ({}x{}, masked {} excluded window(s))",
                            raw.backend, raw.width, raw.height, raw.masked_windows
                        ),
                    },
                    Err(e) => DoctorCheck {
                        name: "DXGI capture".into(),
                        status: "FAIL".into(),
                        detail: e.to_string(),
                    },
                }
            }
            (Err(e), _) | (_, Err(e)) => DoctorCheck {
                name: "DXGI capture".into(),
                status: "FAIL".into(),
                detail: e.to_string(),
            },
            _ => DoctorCheck {
                name: "DXGI capture".into(),
                status: "FAIL".into(),
                detail: "no displays found".into(),
            },
        };
        out.push(cap_check);

        // 2. UI Automation check
        let uia_check = match uia::WindowsUiaBackground::new() {
            Ok(_) => DoctorCheck {
                name: "UI Automation".into(),
                status: "ok".into(),
                detail: "Background mode ready (pointer never moves); Drive SendInput OFF by default".into(),
            },
            Err(e) => DoctorCheck {
                name: "UI Automation".into(),
                status: "FAIL".into(),
                detail: e.to_string(),
            },
        };
        out.push(uia_check);

        // 3. Global Esc-twice hook check
        let hook_check = match self.start_input_monitor(KillSwitch::default(), Box::new(|| {})) {
            Ok(mon) => {
                mon.stop();
                DoctorCheck {
                    name: "Esc x2 hook".into(),
                    status: "ok".into(),
                    detail: "WH_KEYBOARD_LL + WH_MOUSE_LL installed and unhooked cleanly".into(),
                }
            }
            Err(e) => DoctorCheck {
                name: "Esc x2 hook".into(),
                status: "FAIL".into(),
                detail: e.to_string(),
            },
        };
        out.push(hook_check);

        // 4. Hard exclusions check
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

#[cfg(not(windows))]
impl PlatformHost for WindowsHost {
    fn platform_id(&self) -> &'static str {
        "windows"
    }

    fn list_displays(&self) -> Result<Vec<DisplayGeometry>, PlatformError> {
        Err(PlatformError::NotImplemented("WindowsHost requires Windows".into()))
    }

    fn cursor_position(&self) -> Result<(f64, f64), PlatformError> {
        Err(PlatformError::NotImplemented("WindowsHost requires Windows".into()))
    }

    fn list_visible_windows(&self) -> Result<Vec<WindowInfo>, PlatformError> {
        Err(PlatformError::NotImplemented("WindowsHost requires Windows".into()))
    }

    fn desktop_idle_seconds(&self) -> Result<f64, PlatformError> {
        Err(PlatformError::NotImplemented("WindowsHost requires Windows".into()))
    }

    fn create_capture(&self) -> Result<Box<dyn CaptureBackend>, PlatformError> {
        Err(PlatformError::NotImplemented("WindowsHost requires Windows".into()))
    }

    fn create_background_executor(&self) -> Result<Box<dyn BackgroundExecutor>, PlatformError> {
        Err(PlatformError::NotImplemented("WindowsHost requires Windows".into()))
    }

    fn create_drive_executor(&self, _allow_drive: bool) -> Result<Box<dyn DriveExecutor>, PlatformError> {
        Err(PlatformError::NotImplemented("WindowsHost requires Windows".into()))
    }

    fn start_input_monitor(
        &self,
        _killswitch: KillSwitch,
        _on_kill: Box<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn InputMonitor>, PlatformError> {
        Err(PlatformError::NotImplemented("WindowsHost requires Windows".into()))
    }

    fn doctor_checks(&self, _policy: &ExclusionPolicy) -> Vec<DoctorCheck> {
        vec![]
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use skyfall_core::commands::parse_line;

    #[test]
    fn windows_displays_and_hook_smoke() {
        let host = WindowsHost::new();
        let disps = host.list_displays().unwrap();
        assert!(!disps.is_empty());
        assert!(disps[0].is_main);
        assert!(disps[0].width > 0.0 && disps[0].height > 0.0);

        let mon = host.start_input_monitor(KillSwitch::default(), Box::new(|| {})).unwrap();
        mon.stop();
    }

    #[test]
    fn windows_drive_is_off_by_default_and_uia_refuses_kakaotalk() {
        let host = WindowsHost::new();
        let pol = ExclusionPolicy {
            allow_browser: false,
            ue_lock_paths: vec![],
            extra_capture_excludes: vec![],
        };
        let mut drive = host.create_drive_executor(false).unwrap();
        assert!(!drive.is_enabled());
        let cmd = parse_line("move 10 10", true).unwrap();
        assert!(matches!(
            drive.execute_command(&cmd, &pol),
            Err(PlatformError::DriveDisabled(_))
        ));

        let mut uia = host.create_background_executor().unwrap();
        assert!(matches!(
            uia.bind_target("KakaoTalk", &pol),
            Err(PlatformError::Excluded { ref rule, .. }) if rule == "kakaotalk"
        ));
        assert!(matches!(
            uia.bind_target("Aside", &pol),
            Err(PlatformError::Excluded { ref rule, .. }) if rule == "aside_chrome"
        ));
    }

    #[test]
    fn hidden_command_runs_without_console_window() {
        let out = win32::hidden_command("cmd.exe")
            .args(["/C", "echo", "skyfall-hidden-ok"])
            .output()
            .unwrap();
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).contains("skyfall-hidden-ok"));
    }
}
