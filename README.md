# Skyfall (v0.2.0)

Single-binary Rust desktop screen-and-action host and stdio MCP server for Windows and Linux (Wayland), built to be driven directly from the command line or by external agents over MCP.

> **Attribution**: Skyfall is **based on Freefall by walidboulanouar** ([walidboulanouar/freefall](https://github.com/walidboulanouar/freefall), MIT License), ported from upstream commit `736c8378bb37fabd003f4554ce3ec6a4c71f6af8` into a unified Rust workspace (`edition = "2021"`).

See [CHANGELOG.md](CHANGELOG.md) for release notes.

## Platform Status

- **Windows**: Supported (`skyfall-win` — DXGI Desktop Duplication with GDI fallback, Windows UI Automation Background executor, global Esc-twice emergency stop hook).
- **Linux (Wayland / GNOME)**: Supported (`skyfall-linux` — `org.freedesktop.portal.Desktop.Screenshot` capture with per-app black-box masking, AT-SPI Background executor where the pointer never moves, layered listen-only Esc-twice monitor, Drive mode OFF by default, and the same hard exclusions as Windows). Verified against Ubuntu 26.04 / GNOME 50 Wayland; live screenshot capture requires the user to approve GNOME's one-time screenshot portal consent dialog.

## Windows Install & Use

### 1. Download `skyfall.exe`

Download `skyfall.exe` and `SHA256SUMS` from the [GitHub Releases](../../releases) page, verify the checksum, and place `skyfall.exe` on your `PATH` (or run `.\skyfall.exe` directly):

```powershell
Get-FileHash .\skyfall.exe -Algorithm SHA256
Get-Content .\SHA256SUMS
```

Or build from source with Rust (`cargo`):

```powershell
cargo test --workspace
cargo build --release
# Output: target\release\skyfall.exe
```

### 2. Run `doctor`

Verify capture, UI Automation, the global Esc-twice stop hook, exclusion rules, environment variable names, and provider connectivity before running live actions:

```powershell
skyfall doctor --ping

# Check with a Muse Code model instead of the default OpenAI-compatible endpoint
skyfall doctor --provider muse:muse-spark-1.3 --ping
```

### 3. Your First Run

Skyfall defaults to **dry-run mode**: it captures the screen and prints the planned commands without injecting any input.

```powershell
# Safe dry-run (default; prints planned commands, injects nothing)
skyfall run --text "open Notepad and type hello"

# Live Background mode (UI Automation only; pointer never moves)
skyfall run --live --yes-live --mode background --target-app notepad --text "type hello"

# Replay the per-action timing table from recorded JSONL run logs
skyfall replay runs/

# Start the stdio MCP server
skyfall mcp
```

### 4. Emergency Stop (Esc Twice)

Press **Esc twice** quickly at any time during a live run to stop immediately. On Windows, Skyfall installs a global low-level input hook (`WH_KEYBOARD_LL` + `WH_MOUSE_LL`). On Linux Wayland, Skyfall uses a layered listen-only Esc monitor (`evdev` -> `logind TakeDevice` -> XWayland root grab) that replays keys to apps. In both cases, Skyfall cancels any in-flight planner turn, releases held keys, and halts execution. Live mode refuses to start if no stop monitor can be installed.

## Linux (Wayland / GNOME) Install, Permissions & Portal Consent

Download `skyfall-linux-x86_64` and `SHA256SUMS` from the [GitHub Releases](../../releases) page, verify the checksum, and make it executable:

```bash
sha256sum -c SHA256SUMS --ignore-missing
chmod +x ./skyfall-linux-x86_64
./skyfall-linux-x86_64 doctor
```

Or build from source on Linux:

```bash
cargo test --workspace
cargo build --release
# Output: target/release/skyfall
./target/release/skyfall doctor
```

### Portal Consent & OS Permissions (Verified on Ubuntu 26.04 / GNOME 50 Wayland)

Skyfall uses official portals and desktop APIs only and **never auto-accepts** a portal consent dialog.

| Capability | Official Linux API | Consent / Permission Required | Notes |
| --- | --- | --- | --- |
| Screen capture | `org.freedesktop.portal.Desktop.Screenshot` | **One-time GNOME Shell consent dialog** (`"Allow Apps to Take Screenshots?"` — Deny / Allow) | Direct `org.gnome.Shell.Screenshot` returns `AccessDenied` on GNOME 50. Approval is persisted in `org.freedesktop.impl.portal.PermissionStore` (`screenshot/screenshot`). While unanswered, Skyfall times out cleanly (15 s default, override with `SKYFALL_PORTAL_TIMEOUT_SECS`) and reports the dialog instead of hanging. |
| ScreenCast (PipeWire) | `org.freedesktop.portal.Desktop.ScreenCast` | **Per-session or restore-token picker dialog** ("Share Screen") | Not used by default; the still-image `Screenshot` portal + AT-SPI window masking needs only a one-time approval. |
| Background mode (pointer never moves) | AT-SPI (`org.a11y.Bus`: `EditableText`, `Text`, `Action`, `Component`) + `org.gtk.Actions` | **No portal consent dialog** | Requires `at-spi2-registryd` running. Verified on GTK4 GNOME Text Editor 50.1 with default desktop settings (`toolkit-accessibility=false`). |
| Drive mode (hardware input) | `org.freedesktop.portal.Desktop.RemoteDesktop` (libei) | **One-time / per-session RemoteDesktop consent dialog** | **OFF by default and refused in this build** (matches Windows `SendInput` Drive OFF). |
| Esc-twice emergency stop | Layered listen-only: (1) `/dev/input/event*` (`evdev`), (2) `org.freedesktop.login1` `TakeDevice`, (3) XWayland root passive grab | **No portal consent dialog** | Layer 1 (full coverage) requires membership in the `input` group or an ACL; Layer 2 requires session controller ownership (`TakeControl`, normally held by Mutter); Layer 3 works whenever XWayland is present (partial: fires while an X11 window has focus). |
| Displays & desktop idle | `org.gnome.Mutter.DisplayConfig`, `org.gnome.Mutter.IdleMonitor` | **No consent dialog** | Read-only session D-Bus calls. |
| Pointer position proof | XWayland `XQueryPointer` | **No consent dialog** | Read-only; returns an honest error when XWayland is unavailable. |

After granting the one-time screenshot portal dialog, live portal tests can be run explicitly with:

```bash
cargo test -p skyfall-linux -- --ignored --test-threads=1
```

## Providers

Configure a provider via `--provider`, `SKYFALL_PROVIDER`, or `~/.config/skyfall/config.toml`:

- **`openai-compatible:<model>`** — Thin streaming HTTP vision client (SSE + JPEG data URLs) supporting any OpenAI-compatible server (`openai-compatible`, `ollama`, `lmstudio`, `vllm`).
  - Default base URL: `http://127.0.0.1:10100/v1` (override with `SKYFALL_OPENAI_COMPATIBLE_BASE_URL` or `base_urls` in `config.toml`).
  - API keys are never written to disk or printed; they are read from environment variables at call time (e.g., `OPENAI_COMPATIBLE_API_KEY`).
- **`muse:<model>`** (e.g., `muse:muse-spark-1.3`, `muse:muse-ember-1.1`) — Drives the signed-in local Muse Code CLI (`muse serve` over MSP stdio).
  - Reuses one MSP session across turns in a run, sends screenshots as native JPEG image parts, spawns hidden (`CREATE_NO_WINDOW`), cancels cleanly on Esc-twice stop, and enforces a guardrail forbidding `--yolo`, `--disable-sandbox`, and `--disable-approval`.
  - Binary lookup checks `SKYFALL_MUSE_BIN`, `MUSE_BIN`, standard Muse Code install paths, and `PATH`.
- **`fake:demo`** — Offline stub provider for local smoke testing.

## Safety

- **Dry-run by default**: `skyfall run` never injects input unless `--live` is explicitly enabled.
- **Pointer never moves in Background mode**: Windows Background mode uses UI Automation (`IUIAutomation`) and Linux Background mode uses AT-SPI (`EditableText`/`Action`/`Text` + `org.gtk.Actions`) to inspect, focus, invoke, set text, read back text, and close windows without saving — the mouse cursor never moves. Drive mode (`SendInput` on Windows, `RemoteDesktop`/libei on Linux) stays **OFF by default**.
- **Blocked apps & capture masking** (enforced across capture, executors, safety gate, CLI, and MCP):
  - **KakaoTalk**: unconditionally refused as a target and always masked to black in screen captures.
  - **Password managers & credential dialogs** (1Password, Bitwarden, KeePass/KeePassXC, LastPass, Dashlane, Enpass, RoboForm, NordPass, Proton Pass, Authy, Windows Security / Credential UI): refused as targets and masked to black in captures; UIA password fields (`CurrentIsPassword`) are never read or acted on.
  - **Aside / Chrome**: refused by default unless explicitly enabled with `--allow-browser` (or `allow_browser = true` in config / `SKYFALL_ALLOW_BROWSER=1`).
  - **UnrealEditor**: refused whenever a configured lock file (`SKYFALL_UE_LOCK_PATH`, or `~/.config/skyfall/ue-editor.lock` by default) exists.
  - Extra apps can be masked from capture with repeatable `--exclude-app <name>` flags.
- **Safety gate & local decider**: Destructive shell and system commands are hard-denied; risky key combos and multiline actions require confirmation; `--decider local` runs offline policy checks.

## Workspace Layout

- `crates/skyfall-core` — OS-agnostic planner loop, command parser, safety gate, hard exclusions, providers (`openai-compatible`, `muse`), telemetry/replay, and platform traits.
- `crates/skyfall-win` — Windows DXGI/GDI capture with exclusion masking, UIA Background executor, Esc-twice stop hook, and hidden process execution.
- `crates/skyfall-linux` — Linux Wayland backend (`org.freedesktop.portal.Screenshot` capture with exclusion masking, AT-SPI Background executor, layered Esc-twice monitor, Mutter DisplayConfig/IdleMonitor, Drive OFF; compiles as non-Linux stubs on Windows).
- `crates/skyfall` — Single self-contained CLI and stdio MCP server (`skyfall_observe`, `skyfall_run_task`, `skyfall_task_status`, `skyfall_tasks`, `skyfall_act`, `skyfall_decide`, `skyfall_stop`, `skyfall_set_mode`).

## Configuration

Optional user config file: `~/.config/skyfall/config.toml` (API key values are never stored in config; reference env var names only).

## License

MIT. See [LICENSE](LICENSE).
