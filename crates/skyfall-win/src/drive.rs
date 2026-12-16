//! SendInput Drive mode scaffold — stays OFF by default.
//!
//! Even if explicitly enabled in unit tests, enforces hard exclusions against the
//! foreground window and window under target coordinates, tags every event with `OUR_TAG`,
//! and releases all held keys on stop.

#![cfg(windows)]

use skyfall_core::commands::Command;
use skyfall_core::exclusions::ExclusionPolicy;
use skyfall_core::platform::{DriveExecutor, ExecOutcome, PlatformError};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY,
};

use crate::win32::{foreground_window, window_at_point, OUR_TAG};

pub struct WindowsDriveExecutor {
    allow_drive: bool,
    held_vks: Vec<u16>,
}

impl WindowsDriveExecutor {
    pub fn new(allow_drive: bool) -> Self {
        Self {
            allow_drive,
            held_vks: Vec::new(),
        }
    }
}

impl DriveExecutor for WindowsDriveExecutor {
    fn is_enabled(&self) -> bool {
        self.allow_drive
    }

    fn execute_command(&mut self, cmd: &Command, policy: &ExclusionPolicy) -> Result<ExecOutcome, PlatformError> {
        if !self.allow_drive {
            return Err(PlatformError::DriveDisabled(
                "Drive mode (SendInput) is OFF by default and disabled; use Background mode (UIA)".into(),
            ));
        }
        if let Some(fg) = foreground_window() {
            policy.check_window(&fg, &fg.process_name)?;
        }
        match cmd {
            Command::Move { x, y } | Command::Click { x, y, .. } | Command::Double { x, y } => {
                if let Some(under) = window_at_point(*x as f64, *y as f64) {
                    policy.check_window(&under, &under.process_name)?;
                }
            }
            _ => {}
        }
        Err(PlatformError::DriveDisabled(
            "Drive mode live injection is intentionally not enabled in this build".into(),
        ))
    }

    fn release_all(&mut self) -> Result<usize, PlatformError> {
        if self.held_vks.is_empty() {
            return Ok(0);
        }
        let inputs: Vec<INPUT> = self
            .held_vks
            .drain(..)
            .map(|vk| INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(vk),
                        wScan: 0,
                        dwFlags: KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: OUR_TAG,
                    },
                },
            })
            .collect();
        let count = inputs.len();
        unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
        Ok(count)
    }
}
