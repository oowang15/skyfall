//! Linux Drive mode scaffold — stays OFF by default.
//!
//! Hardware input injection on Wayland requires a RemoteDesktop portal session backed by
//! libei (one-time user consent), which this build deliberately leaves unwired: Background
//! mode (AT-SPI) covers the required flows with the pointer never moving. Even if
//! explicitly enabled, live injection stays refused in this build.

#![cfg(target_os = "linux")]

use skyfall_core::commands::Command;
use skyfall_core::exclusions::ExclusionPolicy;
use skyfall_core::platform::{DriveExecutor, ExecOutcome, PlatformError};

use crate::desktop::{foreground_window, window_at_point};

pub struct LinuxDriveExecutor {
    allow_drive: bool,
}

impl LinuxDriveExecutor {
    pub fn new(allow_drive: bool) -> Self {
        Self { allow_drive }
    }
}

impl DriveExecutor for LinuxDriveExecutor {
    fn is_enabled(&self) -> bool {
        self.allow_drive
    }

    fn execute_command(&mut self, cmd: &Command, policy: &ExclusionPolicy) -> Result<ExecOutcome, PlatformError> {
        if !self.allow_drive {
            return Err(PlatformError::DriveDisabled(
                "Drive mode (RemoteDesktop/libei injection) is OFF by default and disabled; use Background mode (AT-SPI)".into(),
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
        Ok(0)
    }
}
