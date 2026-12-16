//! Layered listen-only Esc-twice input monitor.
//!
//! Wayland exposes no global key API, so three layers are tried in order and the first
//! working one wins (live mode refuses to start only when ALL fail):
//!
//! 1. `evdev` — direct read of `/dev/input/event*` (needs the `input` group or an ACL).
//! 2. `logind-takedevice` — the same nodes via logind `TakeDevice` (needs an in-session
//!    process; the official path Wayland compositors themselves use).
//! 3. `x11-root-grab` — a passive Esc grab on the XWayland root (always installs when an
//!    X server is reachable, but fires only while an X11 window holds keyboard focus).
//!
//! Every layer is listen-only: evdev opens are read-only and the X11 grab replays each
//! key (`AllowEvents(AsyncKeyboard)`) so applications still receive it.

#![cfg(target_os = "linux")]

use std::io::Read;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use skyfall_core::killswitch::KillSwitch;
use skyfall_core::platform::{InputMonitor, PlatformError};

const EV_KEY: u16 = 1;
const KEY_ESC: u16 = 1;
const KEY_PRESS: i32 = 1;
const INPUT_EVENT_SIZE: usize = 24;
const INPUT_MAJOR: u32 = 13;

/// Parse one `struct input_event` (24 bytes on 64-bit Linux) into `(type, code, value)`.
pub(crate) fn parse_input_event(buf: &[u8]) -> Option<(u16, u16, i32)> {
    if buf.len() < INPUT_EVENT_SIZE {
        return None;
    }
    let ev_type = u16::from_ne_bytes([buf[16], buf[17]]);
    let code = u16::from_ne_bytes([buf[18], buf[19]]);
    let value = i32::from_ne_bytes([buf[20], buf[21], buf[22], buf[23]]);
    Some((ev_type, code, value))
}

pub(crate) fn is_escape_press(ev_type: u16, code: u16, value: i32) -> bool {
    ev_type == EV_KEY && code == KEY_ESC && value == KEY_PRESS
}

fn set_nonblocking(file: &std::fs::File) -> std::io::Result<()> {
    let fd = file.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn event_node_minors() -> Vec<u32> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/dev/input") else {
        return out;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(n) = name.to_str() else { continue };
        if !n.starts_with("event") {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let rdev = meta.rdev() as libc::dev_t;
        if libc::major(rdev) == INPUT_MAJOR {
            out.push(libc::minor(rdev));
        }
    }
    out.sort_unstable();
    out
}

fn open_event_nodes_direct() -> Vec<std::fs::File> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/dev/input") else {
        return out;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(n) = name.to_str() else { continue };
        if !n.starts_with("event") {
            continue;
        }
        let Ok(file) = std::fs::File::open(entry.path()) else {
            continue;
        };
        if set_nonblocking(&file).is_err() {
            continue;
        }
        out.push(file);
    }
    out
}

fn takedevice_nodes() -> Result<Vec<std::fs::File>, String> {
    use zbus::blocking::{Connection, Proxy};
    let minors = event_node_minors();
    if minors.is_empty() {
        return Err("no /dev/input/event* nodes found".into());
    }
    let system = Connection::system().map_err(|e| format!("system bus: {e}"))?;
    let mgr = Proxy::new(
        &system,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .map_err(|e| format!("login1 Manager proxy: {e}"))?;
    let session_path: zbus::zvariant::OwnedObjectPath = mgr
        .call("GetSessionByPID", &std::process::id())
        .map_err(|e| format!("GetSessionByPID: {e}"))?;
    let session = Proxy::new(
        &system,
        "org.freedesktop.login1",
        session_path,
        "org.freedesktop.login1.Session",
    )
    .map_err(|e| format!("login1 Session proxy: {e}"))?;
    let mut out = Vec::new();
    let mut last_err: Option<String> = None;
    for minor in minors {
        let res: Result<(zbus::zvariant::OwnedFd, bool), _> =
            session.call("TakeDevice", &(INPUT_MAJOR, minor));
        let (fd, _inactive) = match res {
            Ok(v) => v,
            Err(e) => {
                last_err = Some(format!("TakeDevice(13,{minor}): {e}"));
                continue;
            }
        };
        let std_fd: OwnedFd = fd.into();
        let file = std::fs::File::from(std_fd);
        if set_nonblocking(&file).is_err() {
            continue;
        }
        out.push(file);
    }
    if out.is_empty() {
        return Err(last_err.unwrap_or_else(|| "TakeDevice returned no readable nodes".into()));
    }
    Ok(out)
}

fn drain_evdev_fd(file: &mut std::fs::File, on_press: &mut dyn FnMut()) {
    let mut buf = [0u8; INPUT_EVENT_SIZE * 64];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                for chunk in buf[..n].chunks_exact(INPUT_EVENT_SIZE) {
                    if let Some((t, c, v)) = parse_input_event(chunk) {
                        if is_escape_press(t, c, v) {
                            on_press();
                        }
                    }
                }
                if n < buf.len() {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

fn spawn_evdev_thread(
    mut files: Vec<std::fs::File>,
    killswitch: KillSwitch,
    on_kill: Arc<dyn Fn() + Send + Sync>,
    stop: Arc<AtomicBool>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("skyfall-esc-evdev".into())
        .spawn(move || {
            let mut pfds: Vec<libc::pollfd> = files
                .iter()
                .map(|f| libc::pollfd {
                    fd: f.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                })
                .collect();
            while !stop.load(Ordering::Relaxed) {
                let ready = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, 200) };
                if ready <= 0 {
                    continue;
                }
                for (i, pfd) in pfds.iter().enumerate() {
                    if pfd.revents & libc::POLLIN == 0 {
                        continue;
                    }
                    if let Some(file) = files.get_mut(i) {
                        drain_evdev_fd(file, &mut || {
                            if killswitch.on_escape() {
                                on_kill();
                            }
                        });
                    }
                }
            }
        })
        .expect("spawn esc monitor thread")
}

/// Find the keycode producing `keysym` in an X keyboard mapping (pure helper).
pub(crate) fn find_keycode_for_keysym(
    keysyms: &[u32],
    min_keycode: u8,
    per_keycode: u8,
    keysym: u32,
) -> Option<u8> {
    if per_keycode == 0 {
        return None;
    }
    let per = per_keycode as usize;
    for (i, chunk) in keysyms.chunks(per).enumerate() {
        if chunk.iter().any(|k| *k == keysym) {
            return Some(min_keycode.saturating_add(i as u8));
        }
    }
    None
}

const KEYSYM_ESCAPE: u32 = 0xff1b;

struct X11Grab {
    conn: x11rb::rust_connection::RustConnection,
    root: u32,
    keycode: u8,
}

impl X11Grab {
    fn install() -> Result<Self, String> {
        use x11rb::connection::Connection as _;
        use x11rb::protocol::xproto::{GrabMode, ModMask};
        let (conn, screen_num) = x11rb::connect(None).map_err(|e| format!("X connect: {e}"))?;
        let setup = conn.setup().clone();
        let screen = setup
            .roots
            .get(screen_num)
            .ok_or_else(|| format!("X screen {screen_num} missing"))?;
        let root = screen.root;
        let mapping = x11rb::protocol::xproto::get_keyboard_mapping(
            &conn,
            setup.min_keycode,
            setup.max_keycode - setup.min_keycode + 1,
        )
        .map_err(|e| format!("GetKeyboardMapping: {e}"))?
        .reply()
        .map_err(|e| format!("GetKeyboardMapping reply: {e}"))?;
        let keycode = find_keycode_for_keysym(
            &mapping.keysyms,
            setup.min_keycode,
            mapping.keysyms_per_keycode,
            KEYSYM_ESCAPE,
        )
        .ok_or_else(|| "Escape keysym missing from X keyboard mapping".to_string())?;
        // Grab across lock-modifier combos so CapsLock/NumLock do not dodge the monitor.
        let combos = [
            ModMask::default(),
            ModMask::LOCK,
            ModMask::M2,
            ModMask::LOCK | ModMask::M2,
        ];
        for mods in combos {
            x11rb::protocol::xproto::grab_key(
                &conn,
                false,
                root,
                mods,
                keycode,
                GrabMode::ASYNC,
                GrabMode::SYNC,
            )
            .map_err(|e| format!("XGrabKey: {e}"))?
            .check()
            .map_err(|e| format!("XGrabKey check: {e}"))?;
        }
        Ok(Self { conn, root, keycode })
    }

    fn run_event_loop(
        &self,
        killswitch: &KillSwitch,
        on_kill: Arc<dyn Fn() + Send + Sync>,
        stop: Arc<AtomicBool>,
    ) {
        use x11rb::connection::Connection as _;
        use x11rb::protocol::Event;
        use x11rb::protocol::xproto::Allow;
        while !stop.load(Ordering::Relaxed) {
            let ev = match self.conn.poll_for_event() {
                Ok(ev) => ev,
                Err(_) => {
                    std::thread::sleep(Duration::from_millis(200));
                    continue;
                }
            };
            let Some(ev) = ev else {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            };
            match ev {
                Event::KeyPress(kp) if kp.detail == self.keycode => {
                    if killswitch.on_escape() {
                        on_kill();
                    }
                    // Never swallow: replay so the focused X client still receives Esc.
                    let _ = x11rb::protocol::xproto::allow_events(
                        &self.conn,
                        Allow::ASYNC_KEYBOARD,
                        x11rb::CURRENT_TIME,
                    );
                }
                Event::MappingNotify(_) => {
                    // Keyboard mapping changed; parry best-effort without swallowing.
                    let _ = x11rb::protocol::xproto::allow_events(
                        &self.conn,
                        Allow::ASYNC_KEYBOARD,
                        x11rb::CURRENT_TIME,
                    );
                }
                _ => {}
            }
        }
    }

    fn uninstall(&self) {
        use x11rb::protocol::xproto::ModMask;
        for mods in [
            ModMask::default(),
            ModMask::LOCK,
            ModMask::M2,
            ModMask::LOCK | ModMask::M2,
        ] {
            let _ =
                x11rb::protocol::xproto::ungrab_key(&self.conn, self.keycode, self.root, mods);
        }
    }
}

pub struct LinuxInputMonitor {
    layer: String,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    cleanup: Option<Box<dyn FnOnce() + Send>>,
}

impl LinuxInputMonitor {
    pub fn start(
        killswitch: KillSwitch,
        on_kill: Box<dyn Fn() + Send + Sync>,
    ) -> Result<Self, PlatformError> {
        let on_kill: Arc<dyn Fn() + Send + Sync> = on_kill.into();

        // Layer 1: direct evdev reads.
        let direct = open_event_nodes_direct();
        if !direct.is_empty() {
            let n = direct.len();
            let stop = Arc::new(AtomicBool::new(false));
            let join = spawn_evdev_thread(direct, killswitch, on_kill, stop.clone());
            return Ok(Self {
                layer: format!("evdev ({n} input node(s), full coverage)"),
                stop,
                join: Some(join),
                cleanup: None,
            });
        }

        // Layer 2: logind TakeDevice.
        let take_err = match takedevice_nodes() {
            Ok(taken) => {
                let n = taken.len();
                let stop = Arc::new(AtomicBool::new(false));
                let join = spawn_evdev_thread(taken, killswitch, on_kill, stop.clone());
                return Ok(Self {
                    layer: format!("logind-takedevice ({n} input node(s), full coverage)"),
                    stop,
                    join: Some(join),
                    cleanup: None,
                });
            }
            Err(e) => e,
        };

        // Layer 3: XWayland root grab (partial coverage, documented).
        match X11Grab::install() {
            Ok(grab) => {
                let stop = Arc::new(AtomicBool::new(false));
                let stop_clone = stop.clone();
                let grab = Arc::new(grab);
                let grab_loop = grab.clone();
                let join = thread::Builder::new()
                    .name("skyfall-esc-x11".into())
                    .spawn(move || {
                        grab_loop.run_event_loop(&killswitch, on_kill, stop_clone);
                    })
                    .map_err(|e| PlatformError::Hook(format!("failed to spawn esc thread: {e}")))?;
                return Ok(Self {
                    layer: "x11-root-grab (partial: fires only while an X11 window holds keyboard focus)".into(),
                    stop,
                    join: Some(join),
                    cleanup: Some(Box::new(move || grab.uninstall())),
                });
            }
            Err(x_err) => {
                return Err(PlatformError::Hook(format!(
                    "no Esc monitor layer available (direct evdev: permission denied, logind TakeDevice: {take_err}, X11 grab: {x_err}); \
                     add the user to the `input` group, run inside the graphical session, or start XWayland"
                )));
            }
        }
    }

    pub fn layer(&self) -> &str {
        &self.layer
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
        if let Some(cleanup) = self.cleanup.take() {
            cleanup();
        }
    }
}

impl InputMonitor for LinuxInputMonitor {
    fn stop(mut self: Box<Self>) {
        self.shutdown();
    }
}

impl Drop for LinuxInputMonitor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn esc_event_bytes(value: i32) -> [u8; 24] {
        let mut b = [0u8; 24];
        b[16..18].copy_from_slice(&EV_KEY.to_ne_bytes());
        b[18..20].copy_from_slice(&KEY_ESC.to_ne_bytes());
        b[20..24].copy_from_slice(&value.to_ne_bytes());
        b
    }

    #[test]
    fn parses_evdev_escape_presses() {
        let press = esc_event_bytes(1);
        let (t, c, v) = parse_input_event(&press).unwrap();
        assert!(is_escape_press(t, c, v));
        // Key release and auto-repeat are not presses.
        for value in [0, 2] {
            let ev = esc_event_bytes(value);
            let (t, c, v) = parse_input_event(&ev).unwrap();
            assert!(!is_escape_press(t, c, v));
        }
        // Short buffers rejected.
        assert!(parse_input_event(&[0u8; 10]).is_none());
        // Other keys rejected.
        let mut other = esc_event_bytes(1);
        other[18..20].copy_from_slice(&30u16.to_ne_bytes()); // KEY_A
        let (t, c, v) = parse_input_event(&other).unwrap();
        assert!(!is_escape_press(t, c, v));
    }

    #[test]
    fn finds_keysym_in_keyboard_mapping() {
        // min=8, 2 keysyms per keycode: keycode 9 holds Escape.
        let map = vec![0x20u32, 0u32, 0xff1bu32, 0u32, 0x61u32, 0x41u32];
        assert_eq!(find_keycode_for_keysym(&map, 8, 2, 0xff1b), Some(9));
        assert_eq!(find_keycode_for_keysym(&map, 8, 2, 0x61), Some(10));
        assert_eq!(find_keycode_for_keysym(&map, 8, 2, 0xffff), None);
        assert_eq!(find_keycode_for_keysym(&map, 8, 0, 0xff1b), None);
    }

    #[test]
    fn live_esc_monitor_installs_and_reports_layer() {
        let mon = LinuxInputMonitor::start(KillSwitch::default(), Box::new(|| {})).unwrap();
        assert!(!mon.layer().is_empty());
        Box::new(mon).stop();
    }
}
