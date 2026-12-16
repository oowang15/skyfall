# Changelog

All notable changes to Skyfall are documented in this file.

## [0.2.0] - 2026-12-16

### Added
- **Linux Wayland / GNOME backend (`skyfall-linux`)**:
  - **Portal screen capture**: `org.freedesktop.portal.Desktop.Screenshot` with per-display cropping, 15 s clean timeout (overridable via `SKYFALL_PORTAL_TIMEOUT_SECS`) so unanswered consent dialogs never hang, and automatic black-box masking of excluded windows.
  - **AT-SPI Background mode (pointer never moves)**: `org.a11y.Bus` (`EditableText`, `Text`, `Action`, `Component`) plus `org.gtk.Actions` and headerbar close fallback to inspect, focus, invoke, set/read text, and close windows without moving the pointer.
  - **Layered listen-only Esc-twice emergency stop**: (1) `/dev/input/event*` (`evdev`), (2) `org.freedesktop.login1` `TakeDevice`, (3) XWayland root passive grab; replays keys to applications and refuses live mode when no stop monitor is available.
  - **Desktop metadata & pointer proof**: read-only `org.gnome.Mutter.DisplayConfig`, `org.gnome.Mutter.IdleMonitor`, and XWayland `XQueryPointer`.
  - **Hard exclusions parity with Windows**: KakaoTalk (always refused + masked), password managers and AT-SPI `"password text"` subtrees (always refused + masked + skipped), Aside/Chrome (refused unless `--allow-browser`), and UnrealEditor when `ue-editor.lock` exists.
  - **Drive mode OFF by default**: RemoteDesktop/libei hardware input injection remains disabled and refused in this build.
  - **Portal Consent & OS Permissions matrix** in `README.md`, verified on Ubuntu 26.04 / GNOME 50 Wayland.
- **Release binaries for both Windows (`skyfall.exe`) and Linux (`skyfall-linux-x86_64`)** with combined `SHA256SUMS`.

## [0.1.0] - 2026-12-16

### Added
- Initial Rust workspace release (`skyfall-core`, `skyfall-win`, `skyfall-linux` stub, `skyfall` CLI & stdio MCP server), based on Freefall (MIT).
- Windows DXGI Desktop Duplication capture (with GDI fallback) and exclusion masking.
- Windows UI Automation Background mode (pointer never moves; Drive mode OFF by default).
- Global low-level Esc-twice emergency stop hook (`WH_KEYBOARD_LL` + `WH_MOUSE_LL`).
- Providers: `openai-compatible:<model>`, `muse:<model>` (Muse Code MSP stdio), and `fake:demo`.
- Hard exclusions, safety gate, local decider, and JSONL run telemetry/replay.
