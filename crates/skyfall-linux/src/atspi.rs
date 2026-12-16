//! AT-SPI Background mode executor (the Linux analogue of UIA).
//!
//! Acts on a single bound target window by driving its accessibility tree: text is set
//! through `EditableText` and controls are triggered through `Action`, so the pointer
//! never moves and no keystrokes are injected. Hard exclusions (KakaoTalk, password
//! managers, locked UnrealEditor, un-allowed Aside/Chrome) are checked before binding,
//! before inspecting, and before every action. Password fields and their subtrees are
//! never read or acted on.

#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

use skyfall_core::commands::Command;
use skyfall_core::exclusions::ExclusionPolicy;
use skyfall_core::platform::{
    BackgroundExecutor, ElementTable, ExecOutcome, Frame, PlatformError, UiaElement, WindowInfo,
};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{ObjectPath, OwnedObjectPath};

const ATSPI_BUS_NAME: &str = "org.a11y.Bus";
const ATSPI_BUS_PATH: &str = "/org/a11y/bus";
const REGISTRY_BUS: &str = "org.a11y.atspi.Registry";
const REGISTRY_ROOT_PATH: &str = "/org/a11y/atspi/accessible/root";
const IFACE_ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const IFACE_COMPONENT: &str = "org.a11y.atspi.Component";
const IFACE_TEXT: &str = "org.a11y.atspi.Text";
const IFACE_EDITABLE_TEXT: &str = "org.a11y.atspi.EditableText";
const IFACE_ACTION: &str = "org.a11y.atspi.Action";
const IFACE_GTK_ACTIONS: &str = "org.gtk.Actions";

const COORD_SCREEN: u32 = 0;

// AtspiStateType ordinals (at-spi2-core; verified against the live registry in tests).
const STATE_DEFUNCT: u32 = 6;
const STATE_ICONIFIED: u32 = 15;
const STATE_SENSITIVE: u32 = 24;
const STATE_SHOWING: u32 = 25;
const STATE_VISIBLE: u32 = 30;

/// `GetState` returns a bitmask array: word `i` holds states `32*i..32*i+31`.
/// (Verified against the live registry: a visible window reports `0x4300_0000`,
/// i.e. bits SENSITIVE|TRANSIENT|VISIBLE.)
pub(crate) fn states_contains(states: &[u32], bit: u32) -> bool {
    states
        .get((bit / 32) as usize)
        .map(|w| w & (1 << (bit % 32)) != 0)
        .unwrap_or(false)
}

const MAX_NODES: usize = 1200;
const MAX_DEPTH: usize = 32;
const MAX_VALUE_CHARS: usize = 2000;

fn acc_err(ctx: &str, e: impl std::fmt::Display) -> PlatformError {
    PlatformError::Accessibility(format!("{ctx}: {e}"))
}

/// Lowercase AT-SPI role name mapped onto Skyfall's shared role vocabulary.
pub(crate) fn role_for_atspi(role_name: &str) -> &'static str {
    match role_name.trim().to_lowercase().as_str() {
        "push button" | "toggle button" | "button" | "check menu item" | "radio menu item"
        | "tear off menu item" => "button",
        "document" | "document frame" | "document spreadsheet" | "document text" => "document",
        "text" | "entry" | "paragraph" | "terminal" | "text box" | "password text" => "field",
        "check box" => "checkbox",
        "radio button" => "radio",
        "combo box" => "combobox",
        "link" => "link",
        "page tab" => "tab",
        "menu item" | "menu" => "menuitem",
        "list item" | "tree item" | "table row" | "row header" => "row",
        "table cell" | "column header" => "cell",
        "slider" | "spin button" | "scroll bar" => "slider",
        "label" | "static" | "caption" | "heading" | "status bar" | "tool tip" => "text",
        "icon" | "image" | "animation" | "canvas" | "chart" => "image",
        "frame" | "dialog" | "window" | "alert" | "file chooser" | "font chooser"
        | "color chooser" => "window",
        _ => "group",
    }
}

pub(crate) fn is_password_role(role_name: &str) -> bool {
    role_name.trim().eq_ignore_ascii_case("password text")
}

fn is_text_role(role: &str) -> bool {
    matches!(role, "field" | "document" | "combobox")
}

fn is_actionable_role(role: &str) -> bool {
    matches!(
        role,
        "button" | "field" | "document" | "checkbox" | "radio" | "combobox" | "link" | "tab"
            | "menuitem" | "row" | "cell" | "slider"
    )
}

/// A live accessible reference: its owning bus name plus object path.
/// Empty bus names inherit the parent's connection (registry convention).
#[derive(Debug, Clone)]
pub(crate) struct AccRef {
    pub bus: String,
    pub path: OwnedObjectPath,
}

impl AccRef {
    fn proxy<'a>(&self, conn: &'a Connection, iface: &'static str) -> Result<Proxy<'a>, PlatformError> {
        Proxy::new(conn, self.bus.clone(), self.path.clone(), iface)
            .map_err(|e| acc_err("AT-SPI proxy", e))
    }
}

pub(crate) struct AtspiConn {
    pub conn: Connection,
}

impl AtspiConn {
    pub fn open() -> Result<Self, PlatformError> {
        let session =
            Connection::session().map_err(|e| acc_err("D-Bus session bus unavailable", e))?;
        let bus_proxy = Proxy::new(&session, ATSPI_BUS_NAME, ATSPI_BUS_PATH, ATSPI_BUS_NAME)
            .map_err(|e| acc_err("org.a11y.Bus proxy", e))?;
        let address: String = bus_proxy
            .call("GetAddress", &())
            .map_err(|e| acc_err("org.a11y.Bus.GetAddress (is at-spi2-registryd running?)", e))?;
        let addr = address
            .parse::<zbus::Address>()
            .map_err(|e| acc_err("parsing AT-SPI bus address", e))?;
        let conn = zbus::blocking::connection::Builder::address(addr)
            .map_err(|e| acc_err("AT-SPI connection builder", e))?
            .build()
            .map_err(|e| acc_err("connecting to AT-SPI bus", e))?;
        Ok(Self { conn })
    }

    fn root(&self) -> Result<Proxy<'_>, PlatformError> {
        Proxy::new(&self.conn, REGISTRY_BUS, REGISTRY_ROOT_PATH, IFACE_ACCESSIBLE)
            .map_err(|e| acc_err("AT-SPI registry root", e))
    }

    pub(crate) fn child_refs(&self, acc: &AccRef) -> Result<Vec<AccRef>, PlatformError> {
        let proxy = acc.proxy(&self.conn, IFACE_ACCESSIBLE)?;
        let kids: Vec<(String, OwnedObjectPath)> = proxy
            .call("GetChildren", &())
            .map_err(|e| acc_err("Accessible.GetChildren", e))?;
        Ok(kids
            .into_iter()
            .map(|(bus, path)| AccRef {
                bus: if bus.is_empty() { acc.bus.clone() } else { bus },
                path,
            })
            .collect())
    }

    pub(crate) fn name(&self, acc: &AccRef) -> String {
        acc.proxy(&self.conn, IFACE_ACCESSIBLE)
            .ok()
            .and_then(|p| {
                let name: Result<String, _> = p.get_property("Name");
                name.ok()
            })
            .unwrap_or_default()
    }

    pub(crate) fn role_name(&self, acc: &AccRef) -> String {
        acc.proxy(&self.conn, IFACE_ACCESSIBLE)
            .ok()
            .and_then(|p| p.call("GetRoleName", &()).ok())
            .unwrap_or_default()
    }

    pub(crate) fn states(&self, acc: &AccRef) -> Vec<u32> {
        acc.proxy(&self.conn, IFACE_ACCESSIBLE)
            .ok()
            .and_then(|p| p.call("GetState", &()).ok())
            .unwrap_or_default()
    }

    pub(crate) fn interfaces(&self, acc: &AccRef) -> Vec<String> {
        acc.proxy(&self.conn, IFACE_ACCESSIBLE)
            .ok()
            .and_then(|p| p.call("GetInterfaces", &()).ok())
            .unwrap_or_default()
    }

    /// Screen-relative `(x, y, w, h)`; `None` when the accessible has no Component iface.
    pub(crate) fn extents(&self, acc: &AccRef) -> Option<(i32, i32, i32, i32)> {
        let proxy = acc.proxy(&self.conn, IFACE_COMPONENT).ok()?;
        proxy.call("GetExtents", &COORD_SCREEN).ok()
    }

    pub(crate) fn pid_for_bus(&self, bus: &str) -> Option<u32> {
        let proxy = Proxy::new(
            &self.conn,
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
        )
        .ok()?;
        proxy.call("GetConnectionUnixProcessID", &bus.to_string()).ok()
    }

    /// Application nodes directly under the registry root.
    pub(crate) fn applications(&self) -> Result<Vec<AccRef>, PlatformError> {
        let root_proxy = self.root()?;
        let kids: Vec<(String, OwnedObjectPath)> = root_proxy
            .call("GetChildren", &())
            .map_err(|e| acc_err("registry root GetChildren", e))?;
        Ok(kids
            .into_iter()
            .filter(|(bus, _)| !bus.is_empty())
            .map(|(bus, path)| AccRef { bus, path })
            .collect())
    }
}

pub(crate) fn process_name_for_pid(pid: u32) -> (String, String) {
    if pid == 0 {
        return (String::new(), String::new());
    }
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let exe = std::fs::read_link(format!("/proc/{pid}/exe"))
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    if comm.is_empty() && exe.is_empty() {
        return (String::new(), String::new());
    }
    let base = exe
        .rsplit('/')
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    let name = if comm.is_empty() { base.clone() } else { comm };
    (name, exe)
}

fn synth_hwnd(app_bus: &str, path: &str) -> u64 {
    let mut h = DefaultHasher::new();
    app_bus.hash(&mut h);
    path.hash(&mut h);
    h.finish().max(1)
}

fn is_window_role(role_name: &str) -> bool {
    matches!(
        role_name.trim().to_lowercase().as_str(),
        "frame" | "dialog" | "window" | "alert" | "file chooser" | "font chooser" | "color chooser"
    )
}

/// A top-level window plus the references needed to drive it.
#[derive(Debug, Clone)]
pub(crate) struct FoundWindow {
    pub info: WindowInfo,
    pub app_bus: String,
    pub app_name: String,
    pub win_ref: AccRef,
}

pub(crate) fn list_windows_full(conn: &AtspiConn) -> Result<Vec<FoundWindow>, PlatformError> {
    let mut out = Vec::new();
    for app in conn.applications()? {
        let app_name = conn.name(&app);
        let pid = conn.pid_for_bus(&app.bus).unwrap_or(0);
        let (mut proc_name, proc_path) = process_name_for_pid(pid);
        if proc_name.is_empty() {
            proc_name = app_name.clone();
        }
        let Ok(children) = conn.child_refs(&app) else {
            continue;
        };
        for (idx, child) in children.iter().enumerate() {
            let role = conn.role_name(child);
            if !is_window_role(&role) {
                continue;
            }
            let states = conn.states(child);
            if states_contains(&states, STATE_DEFUNCT) {
                continue;
            }
            if states_contains(&states, STATE_ICONIFIED) {
                continue;
            }
            if !(states_contains(&states, STATE_VISIBLE) || states_contains(&states, STATE_SHOWING)) {
                continue;
            }
            let (x, y, w, h) = conn.extents(child).unwrap_or((0, 0, 0, 0));
            if w <= 0 || h <= 0 {
                continue;
            }
            let title = conn.name(child);
            let path_str = child.path.to_string();
            out.push(FoundWindow {
                info: WindowInfo {
                    hwnd: synth_hwnd(&app.bus, &format!("{path_str}#{idx}")),
                    pid,
                    process_name: proc_name.clone(),
                    process_path: proc_path.clone(),
                    title,
                    class_name: role,
                    rect: [x, y, x + w, y + h],
                    visible: true,
                    minimized: false,
                    cloaked: false,
                },
                app_bus: app.bus.clone(),
                app_name: app_name.clone(),
                win_ref: child.clone(),
            });
        }
    }
    Ok(out)
}

/// Visible top-level windows across all AT-SPI applications.
pub fn list_windows() -> Result<Vec<WindowInfo>, PlatformError> {
    let conn = AtspiConn::open()?;
    Ok(list_windows_full(&conn)?
        .into_iter()
        .map(|w| w.info)
        .collect())
}

/// Resolve a session-bus unique name for `pid` by scanning connections.
pub(crate) fn session_bus_for_pid(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    let conn = Connection::session().ok()?;
    let proxy = Proxy::new(&conn, "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus").ok()?;
    let names: Vec<String> = proxy.call("ListNames", &()).ok()?;
    names.into_iter().find(|n| {
        n.starts_with(':')
            && proxy.call("GetConnectionUnixProcessID", n).ok() == Some(pid)
    })
}

/// Find an object path serving `interface` on `bus` by walking from `/` (depth <= 3).
pub(crate) fn find_interface_path(bus: &str, interface: &str) -> Option<OwnedObjectPath> {
    let conn = Connection::session().ok()?;
    let mut stack: Vec<(String, u8)> = vec![("/".to_string(), 0)];
    let mut seen = std::collections::HashSet::new();
    while let Some((path, depth)) = stack.pop() {
        if !seen.insert(path.clone()) || depth > 3 {
            continue;
        }
        let proxy = Proxy::new(
            &conn,
            bus.to_string(),
            path.clone(),
            "org.freedesktop.DBus.Introspectable",
        )
        .ok()?;
        let xml: String = proxy.call("Introspect", &()).ok()?;
        if xml.contains(&format!("name=\"{interface}\"")) {
            let objpath: ObjectPath<'_> = path.as_str().try_into().ok()?;
            return Some(OwnedObjectPath::from(objpath));
        }
        if depth == 3 {
            continue;
        }
        for child in introspect_children(&xml) {
            let full = if path == "/" {
                format!("/{child}")
            } else {
                format!("{path}/{child}")
            };
            stack.push((full, depth + 1));
        }
    }
    None
}

/// Parse `<node name="..."/>` children from introspection XML (no XML parser needed).
pub(crate) fn introspect_children(xml: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<node") {
        rest = &rest[start + 5..];
        let Some(end) = rest.find('>') else { break };
        let tag = &rest[..end];
        if let Some(ns) = tag.find("name=\"") {
            let Some(qe) = tag[ns + 6..].find('"') else {
                rest = &rest[end + 1..];
                continue;
            };
            let name = &tag[ns + 6..ns + 6 + qe];
            if !name.is_empty() && !name.contains('/') {
                out.push(name.to_string());
            }
        }
        rest = &rest[end + 1..];
    }
    out
}

struct LiveNode {
    info: UiaElement,
    role: String,
    acc: AccRef,
}

#[derive(Debug, Clone)]
struct BoundTarget {
    info: WindowInfo,
    app_bus: String,
    win_ref: AccRef,
}

/// Scale a screen rect into frame-pixel `[x, y, w, h]` (same formula as the UIA backend).
pub(crate) fn scale_rect_to_frame(
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    frame: Option<&Frame>,
) -> [i32; 4] {
    if let Some(f) = frame {
        let dw = f.display.width.max(1.0);
        let dh = f.display.height.max(1.0);
        let sx = f.width as f64 / dw;
        let sy = f.height as f64 / dh;
        [
            ((x as f64 - f.display.x) * sx).round() as i32,
            ((y as f64 - f.display.y) * sy).round() as i32,
            ((w as f64) * sx).round().max(0.0) as i32,
            ((h as f64) * sy).round().max(0.0) as i32,
        ]
    } else {
        [x, y, w.max(0), h.max(0)]
    }
}

fn is_modifier(key: &str) -> bool {
    matches!(
        key.to_lowercase().as_str(),
        "cmd" | "win" | "rightcmd" | "shift" | "rightshift" | "control" | "ctrl" | "rightcontrol"
            | "option" | "alt" | "rightoption" | "fn"
    )
}

pub struct LinuxAtspiBackground {
    conn: AtspiConn,
    bound: Option<BoundTarget>,
    nodes: Vec<LiveNode>,
    table_seq: u64,
}

// The blocking zbus connection is only touched from the calling thread; the executor is
// driven from one thread at a time (same contract as the UIA backend).
unsafe impl Send for LinuxAtspiBackground {}

impl LinuxAtspiBackground {
    pub fn new() -> Result<Self, PlatformError> {
        Ok(Self {
            conn: AtspiConn::open()?,
            bound: None,
            nodes: Vec::new(),
            table_seq: 0,
        })
    }

    fn verify_bound(&self, policy: &ExclusionPolicy) -> Result<BoundTarget, PlatformError> {
        let cur = self
            .bound
            .as_ref()
            .ok_or_else(|| PlatformError::TargetNotFound("no target window bound".into()))?;
        let fresh = list_windows_full(&self.conn)?
            .into_iter()
            .find(|w| w.info.hwnd == cur.info.hwnd)
            .ok_or_else(|| {
                PlatformError::TargetNotFound(format!("bound window 0x{:x} closed", cur.info.hwnd))
            })?;
        policy.check_window(&fresh.info, &fresh.app_name)?;
        Ok(BoundTarget {
            info: fresh.info,
            app_bus: fresh.app_bus,
            win_ref: fresh.win_ref,
        })
    }

    fn read_node_text(&self, node: &LiveNode) -> Option<String> {
        if node.info.is_password {
            return None;
        }
        let proxy = node.acc.proxy(&self.conn.conn, IFACE_TEXT).ok()?;
        let text: String = proxy.call("GetText", &(0i32, -1i32)).ok()?;
        Some(text.chars().take(MAX_VALUE_CHARS).collect())
    }

    fn walk_window(&mut self, target: &BoundTarget, frame: Option<&Frame>) -> Result<(), PlatformError> {
        let mut raw_nodes: Vec<LiveNode> = Vec::new();
        self.visit(&target.win_ref, 0, false, frame, &mut raw_nodes);
        // Prioritize actionable controls first, then assign 1-based #N numbers.
        raw_nodes.sort_by_key(|n| (!is_actionable_role(&n.role), !n.info.enabled));
        raw_nodes.truncate(150);
        for (i, node) in raw_nodes.iter_mut().enumerate() {
            node.info.n = (i + 1) as u32;
        }
        self.nodes = raw_nodes;
        Ok(())
    }

    fn visit(
        &self,
        acc: &AccRef,
        depth: usize,
        under_password: bool,
        frame: Option<&Frame>,
        out: &mut Vec<LiveNode>,
    ) {
        if out.len() >= MAX_NODES || depth > MAX_DEPTH {
            return;
        }
        let role_name = self.conn.role_name(acc);
        let is_pw = under_password || is_password_role(&role_name);
        let states = self.conn.states(acc);
        if states_contains(&states, STATE_DEFUNCT) {
            return;
        }
        let enabled = states_contains(&states, STATE_SENSITIVE);
        let offscreen = !(states_contains(&states, STATE_SHOWING) || states_contains(&states, STATE_VISIBLE));
        let name = if is_pw { String::new() } else { self.conn.name(acc) };
        let role = role_for_atspi(&role_name).to_string();
        let (x, y, w, h) = self.conn.extents(acc).unwrap_or((0, 0, 0, 0));
        let rect = scale_rect_to_frame(x, y, w, h, frame);

        let value = if !is_pw && is_text_role(&role) {
            let tmp = LiveNode {
                info: UiaElement {
                    n: 0,
                    role: role.clone(),
                    name: String::new(),
                    automation_id: None,
                    value: None,
                    enabled,
                    is_password: false,
                    rect,
                    hwnd: 0,
                },
                role: role.clone(),
                acc: acc.clone(),
            };
            self.read_node_text(&tmp)
        } else {
            None
        };

        if !is_pw && !offscreen {
            out.push(LiveNode {
                info: UiaElement {
                    n: 0,
                    role: role.clone(),
                    name,
                    automation_id: None,
                    value,
                    enabled,
                    is_password: false,
                    rect,
                    hwnd: 0,
                },
                role,
                acc: acc.clone(),
            });
        }

        if is_pw {
            return;
        }
        let Ok(children) = self.conn.child_refs(acc) else {
            return;
        };
        for child in children {
            if out.len() >= MAX_NODES {
                break;
            }
            self.visit(&child, depth + 1, false, frame, out);
        }
    }

    fn invoke_node(&self, node: &LiveNode) -> Result<String, PlatformError> {
        if node.info.is_password {
            return Err(PlatformError::Accessibility("secure text fields are never invoked".into()));
        }
        let proxy = node
            .acc
            .proxy(&self.conn.conn, IFACE_ACTION)
            .map_err(|_| PlatformError::Accessibility(format!(
                "element {:?} ({}) has no Action interface",
                node.info.name, node.info.role
            )))?;
        let count: i32 = proxy
            .get_property("NActions")
            .map_err(|_| PlatformError::Accessibility(format!(
                "element {:?} ({}) exposes no actions",
                node.info.name, node.info.role
            )))?;
        let mut names: Vec<(i32, String)> = Vec::new();
        for i in 0..count.max(0) {
            if let Ok(name) = proxy.call("GetName", &i) {
                names.push((i, name));
            }
        }
        let preferred = ["click", "press", "toggle", "check", "select", "expand", "activate", "jump"];
        let chosen = preferred
            .iter()
            .find_map(|want| names.iter().find(|(_, n)| n.eq_ignore_ascii_case(want)))
            .or_else(|| names.first());
        let Some((idx, name)) = chosen else {
            // Text controls without actions: focusing them is the meaningful "press".
            if is_text_role(&node.role) {
                return self.focus_node(node);
            }
            return Err(PlatformError::Accessibility(format!(
                "element {:?} ({}) supports no invokable action",
                node.info.name, node.info.role
            )));
        };
        let done: bool = proxy
            .call("DoAction", idx)
            .map_err(|e| acc_err("Action.DoAction", e))?;
        if !done {
            return Err(PlatformError::Accessibility(format!(
                "action {name:?} on {:?} reported failure",
                node.info.name
            )));
        }
        Ok(format!("atspi-{}", sanitize_action(name)))
    }

    fn focus_node(&self, node: &LiveNode) -> Result<String, PlatformError> {
        let proxy = node.acc.proxy(&self.conn.conn, IFACE_COMPONENT).map_err(|e| {
            PlatformError::Accessibility(format!("element {:?} cannot take focus: {e}", node.info.name))
        })?;
        let done: bool = proxy
            .call("GrabFocus", &())
            .map_err(|e| acc_err("Component.GrabFocus", e))?;
        if !done {
            return Err(PlatformError::Accessibility(format!(
                "element {:?} refused focus",
                node.info.name
            )));
        }
        Ok("atspi-focus".to_string())
    }

    fn set_value_node(&self, node: &LiveNode, text: &str) -> Result<String, PlatformError> {
        if node.info.is_password {
            return Err(PlatformError::Accessibility("secure text fields are never typed by element".into()));
        }
        let ifaces = self.conn.interfaces(&node.acc);
        if !ifaces.iter().any(|i| i == IFACE_EDITABLE_TEXT) {
            return Err(PlatformError::Accessibility(format!(
                "element {:?} ({}) is not editable through AT-SPI",
                node.info.name, node.info.role
            )));
        }
        // Append like the UIA backend: read the current value, then set the combination.
        let existing = self.read_node_text(node).unwrap_or_default();
        let combined = format!("{existing}{text}");
        let proxy = node.acc.proxy(&self.conn.conn, IFACE_EDITABLE_TEXT)?;
        let done: bool = proxy
            .call("SetTextContents", &combined)
            .map_err(|e| acc_err("EditableText.SetTextContents", e))?;
        if !done {
            return Err(PlatformError::Accessibility(format!(
                "EditableText refused new contents on {:?}",
                node.info.name
            )));
        }
        Ok("atspi-value".to_string())
    }

    /// Insert `text` at the caret of the primary editable node (for Return/Tab keys).
    fn insert_at_caret(&self, node: &LiveNode, text: &str) -> Result<String, PlatformError> {
        let ifaces = self.conn.interfaces(&node.acc);
        if !ifaces.iter().any(|i| i == IFACE_EDITABLE_TEXT) {
            return Err(PlatformError::Accessibility(format!(
                "element {:?} is not editable through AT-SPI",
                node.info.name
            )));
        }
        let current = self.read_node_text(node).unwrap_or_default();
        let caret = self.caret_offset(node).unwrap_or(current.chars().count() as i32).max(0) as usize;
        let mut chars: Vec<char> = current.chars().collect();
        let at = caret.min(chars.len());
        for (i, ch) in text.chars().enumerate() {
            chars.insert(at + i, ch);
        }
        let combined: String = chars.into_iter().collect();
        let proxy = node.acc.proxy(&self.conn.conn, IFACE_EDITABLE_TEXT)?;
        let done: bool = proxy
            .call("SetTextContents", &combined)
            .map_err(|e| acc_err("EditableText.SetTextContents", e))?;
        if !done {
            return Err(PlatformError::Accessibility("EditableText refused inserted text".into()));
        }
        let _ = self.set_caret_offset(node, (at + text.chars().count()) as i32);
        Ok("atspi-insert".to_string())
    }

    fn caret_offset(&self, node: &LiveNode) -> Option<i32> {
        let proxy = node.acc.proxy(&self.conn.conn, IFACE_TEXT).ok()?;
        proxy.get_property("CaretOffset").ok()
    }

    fn set_caret_offset(&self, node: &LiveNode, offset: i32) -> Option<bool> {
        let proxy = node.acc.proxy(&self.conn.conn, IFACE_TEXT).ok()?;
        proxy.call("SetCaretOffset", &offset).ok()
    }

    fn move_caret(&self, node: &LiveNode, delta: i32) -> Result<String, PlatformError> {
        let current = self.read_node_text(node).unwrap_or_default();
        let len = current.chars().count() as i32;
        let caret = self.caret_offset(node).unwrap_or(len).clamp(0, len);
        let next = (caret + delta).clamp(0, len);
        self.set_caret_offset(node, next);
        Ok("atspi-caret".to_string())
    }

    fn find_primary_text_idx(&self) -> Option<usize> {
        for pref in ["document", "field", "combobox"] {
            if let Some((i, _)) = self
                .nodes
                .iter()
                .enumerate()
                .find(|(_, n)| n.role == pref && n.info.enabled && !n.info.is_password)
            {
                return Some(i);
            }
        }
        None
    }

    fn node_at_point(&self, x: i32, y: i32) -> Option<&LiveNode> {
        self.nodes
            .iter()
            .filter(|n| {
                let [ex, ey, ew, eh] = n.info.rect;
                ew > 0 && eh > 0 && x >= ex && x <= ex + ew && y >= ey && y <= ey + eh
            })
            .min_by_key(|n| (n.info.rect[2] as i64) * (n.info.rect[3] as i64))
    }
}

fn sanitize_action(name: &str) -> String {
    let clean: String = name
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let clean = clean.trim_matches('-').to_string();
    if clean.is_empty() {
        "action".to_string()
    } else {
        clean
    }
}

impl BackgroundExecutor for LinuxAtspiBackground {
    fn name(&self) -> &str {
        "linux-atspi-background"
    }

    fn bind_target(&mut self, target_app: &str, policy: &ExclusionPolicy) -> Result<WindowInfo, PlatformError> {
        // Hard exclusion check BEFORE enumerating windows.
        policy.check_target("", "", "", target_app)?;
        let needle = target_app.trim().to_lowercase();
        let windows = list_windows_full(&self.conn)?;
        for win in windows {
            let proc_low = win.info.process_name.to_lowercase();
            let app_low = win.app_name.to_lowercase();
            let title_low = win.info.title.to_lowercase();
            if proc_low == needle || app_low == needle || title_low.contains(&needle) || app_low.contains(&needle) {
                policy.check_window(&win.info, target_app)?;
                let info = win.info.clone();
                self.bound = Some(BoundTarget {
                    info: info.clone(),
                    app_bus: win.app_bus,
                    win_ref: win.win_ref,
                });
                return Ok(info);
            }
        }
        Err(PlatformError::TargetNotFound(format!(
            "no visible window matching {target_app:?}"
        )))
    }

    fn inspect_elements(&mut self, frame: &Frame) -> Result<ElementTable, PlatformError> {
        let target = self
            .bound
            .as_ref()
            .ok_or_else(|| PlatformError::TargetNotFound("no target window bound".into()))?
            .clone();
        self.walk_window(&target, Some(frame))?;
        self.table_seq += 1;
        Ok(ElementTable {
            table_id: format!("atspi_{}", self.table_seq),
            frame_seq: frame.seq,
            width: frame.width,
            height: frame.height,
            elements: self.nodes.iter().map(|n| n.info.clone()).collect(),
        })
    }

    fn execute_command(
        &mut self,
        cmd: &Command,
        frame: Option<&Frame>,
        _table: Option<&ElementTable>,
        policy: &ExclusionPolicy,
    ) -> Result<ExecOutcome, PlatformError> {
        let target = self.verify_bound(policy)?;
        let before_pos = crate::desktop::cursor_position().ok();

        if self.nodes.is_empty() {
            self.walk_window(&target, frame)?;
        }

        let via: String = match cmd {
            Command::ElFocus { n } => {
                let node = self
                    .nodes
                    .iter()
                    .find(|x| x.info.n == *n)
                    .ok_or_else(|| PlatformError::Accessibility(format!("stale_target #{n}")))?;
                self.focus_node(node)?
            }
            Command::ElPress { n } => {
                let node = self
                    .nodes
                    .iter()
                    .find(|x| x.info.n == *n)
                    .ok_or_else(|| PlatformError::Accessibility(format!("stale_target #{n}")))?;
                self.invoke_node(node)?
            }
            Command::ElType { n, text } => {
                let node = self
                    .nodes
                    .iter()
                    .find(|x| x.info.n == *n)
                    .ok_or_else(|| PlatformError::Accessibility(format!("stale_target #{n}")))?;
                self.set_value_node(node, text)?
            }
            Command::Type { text } => {
                self.walk_window(&target, frame)?;
                let idx = self
                    .find_primary_text_idx()
                    .ok_or_else(|| PlatformError::Accessibility("no editable AT-SPI control found in target".into()))?;
                let node = &self.nodes[idx];
                // Reborrow dance: clone the small identity parts to end the borrow.
                let acc = node.acc.clone();
                let name = node.info.name.clone();
                let role = node.role.clone();
                let tmp = LiveNode {
                    info: UiaElement {
                        n: 0,
                        role: role.clone(),
                        name,
                        automation_id: None,
                        value: None,
                        enabled: true,
                        is_password: false,
                        rect: [0, 0, 0, 0],
                        hwnd: 0,
                    },
                    role,
                    acc,
                };
                self.set_value_node(&tmp, text)?
            }
            Command::Click { x, y, .. } | Command::Double { x, y } => {
                self.walk_window(&target, frame)?;
                let found = self.node_at_point(*x, *y).ok_or_else(|| {
                    PlatformError::Accessibility("off_target_element: no AT-SPI control at coordinates".into())
                })?;
                let acc = found.acc.clone();
                let name = found.info.name.clone();
                let role = found.role.clone();
                let tmp = LiveNode {
                    info: UiaElement {
                        n: 0,
                        role: role.clone(),
                        name,
                        automation_id: None,
                        value: None,
                        enabled: true,
                        is_password: false,
                        rect: [0, 0, 0, 0],
                        hwnd: 0,
                    },
                    role,
                    acc,
                };
                self.invoke_node(&tmp)?
            }
            Command::Press { keys } => {
                if keys.len() != 1 || is_modifier(&keys[0]) {
                    return Err(PlatformError::DriveDisabled(
                        "modifier shortcuts require Drive mode (which is OFF by default)".into(),
                    ));
                }
                self.walk_window(&target, frame)?;
                let idx = self.find_primary_text_idx().ok_or_else(|| {
                    PlatformError::Accessibility("no editable AT-SPI control found in target".into())
                })?;
                let acc = self.nodes[idx].acc.clone();
                let tmp = LiveNode {
                    info: UiaElement {
                        n: 0,
                        role: "field".into(),
                        name: String::new(),
                        automation_id: None,
                        value: None,
                        enabled: true,
                        is_password: false,
                        rect: [0, 0, 0, 0],
                        hwnd: 0,
                    },
                    role: "field".into(),
                    acc,
                };
                match keys[0].to_lowercase().as_str() {
                    // Wayland offers no key synthesis to background clients; these text
                    // keys are honored through EditableText/caret operations instead.
                    "return" => self.insert_at_caret(&tmp, "\n")?,
                    "tab" => self.insert_at_caret(&tmp, "\t")?,
                    "left" => self.move_caret(&tmp, -1)?,
                    "right" => self.move_caret(&tmp, 1)?,
                    other => {
                        return Err(PlatformError::DriveDisabled(format!(
                            "background key {other:?} needs Drive mode (OFF); supported: return, tab, left, right"
                        )));
                    }
                }
            }
            Command::Wait { ms } => {
                std::thread::sleep(Duration::from_millis(*ms));
                "wait".into()
            }
            Command::Move { .. } => "noop-background".into(),
            Command::Open { target: open_target } => {
                policy.check_target("", "", "", open_target)?;
                return Err(PlatformError::Accessibility(
                    "off_target_app: background session is bound to one target window".into(),
                ));
            }
            other => {
                return Err(PlatformError::DriveDisabled(format!(
                    "{} is not supported in Background mode (Drive mode is OFF)",
                    other.raw()
                )));
            }
        };

        let after_pos = crate::desktop::cursor_position().ok();
        let pointer_moved = before_pos.is_some() && after_pos.is_some() && before_pos != after_pos;

        Ok(ExecOutcome {
            via,
            injected: true,
            pointer_moved,
            detail: cmd.raw(),
        })
    }

    fn read_primary_text(&mut self, policy: &ExclusionPolicy) -> Result<String, PlatformError> {
        let target = self.verify_bound(policy)?;
        self.walk_window(&target, None)?;
        let idx = self
            .find_primary_text_idx()
            .ok_or_else(|| PlatformError::Accessibility("no editable AT-SPI control found for readback".into()))?;
        let text = self.read_node_text(&self.nodes[idx]).unwrap_or_default();
        Ok(text)
    }

    fn close_without_saving(&mut self, policy: &ExclusionPolicy) -> Result<String, PlatformError> {
        let target = self.verify_bound(policy)?;
        let mut via = String::new();

        // 1. Ask GTK applications to quit through their own actions (no signals, no kill).
        //    `org.gtk.Actions.Activate` signature is `(s action_name, av parameter, a{sv} platform_data)`.
        let mut quit_ok = false;
        if let Some(bus) = session_bus_for_pid(target.info.pid) {
            if let Some(path) = find_interface_path(&bus, IFACE_GTK_ACTIONS) {
                if let Ok(conn) = Connection::session() {
                    if let Ok(proxy) = Proxy::new(&conn, bus, path, IFACE_GTK_ACTIONS) {
                        let no_param: Vec<zbus::zvariant::Value> = Vec::new();
                        let empty: HashMap<String, zbus::zvariant::Value> = HashMap::new();
                        let res: Result<(), zbus::Error> =
                            proxy.call("Activate", &("quit", &no_param, &empty));
                        if res.is_ok() {
                            quit_ok = true;
                            via = "atspi-app-quit".to_string();
                        }
                    }
                }
            }
        }
        // 2. Fallback: invoke a "close" action or a headerbar Close button exposed in AT-SPI.
        if !quit_ok {
            self.walk_window(&target, None)?;
            let closer = self
                .nodes
                .iter()
                .find(|n| {
                    let proxy = n.acc.proxy(&self.conn.conn, IFACE_ACTION);
                    let Ok(proxy) = proxy else { return false };
                    let Ok(count) = proxy.get_property::<i32>("NActions") else { return false };
                    (0..count.max(0)).any(|i| {
                        proxy
                            .call("GetName", &(i,))
                            .map(|s: String| s.eq_ignore_ascii_case("close"))
                            .unwrap_or(false)
                    })
                })
                .or_else(|| {
                    self.nodes.iter().find(|n| {
                        n.role == "button" && n.info.enabled && {
                            let low = n.info.name.trim().to_lowercase();
                            low == "close" || low == "닫기"
                        }
                    })
                });
            if let Some(node) = closer {
                let acc = node.acc.clone();
                let tmp = LiveNode {
                    info: node.info.clone(),
                    role: node.role.clone(),
                    acc,
                };
                if self.invoke_node(&tmp).is_ok() {
                    quit_ok = true;
                    via = "atspi-close-action".to_string();
                }
            }
        }
        if !quit_ok {
            return Err(PlatformError::Accessibility(
                "target exposes neither org.gtk.Actions quit nor a close action".into(),
            ));
        }

        // 3. Wait briefly for a save confirmation dialog and invoke Discard via AT-SPI.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(150));
            let wins = list_windows_full(&self.conn).unwrap_or_default();
            if !wins.iter().any(|w| w.info.hwnd == target.info.hwnd) {
                break;
            }
            // Re-walk the app's windows (the dialog may be a new top-level window).
            let mut discarded = false;
            for win in wins.iter().filter(|w| w.app_bus == target.app_bus) {
                let dlg = BoundTarget {
                    info: win.info.clone(),
                    app_bus: win.app_bus.clone(),
                    win_ref: win.win_ref.clone(),
                };
                if self.walk_window(&dlg, None).is_err() {
                    continue;
                }
                let btn = self.nodes.iter().find(|n| {
                    (n.role == "button" || n.role == "menuitem") && n.info.enabled && {
                        let low = n.info.name.to_lowercase();
                        low.contains("discard")
                            || low.contains("don't save")
                            || low.contains("dont save")
                            || low.contains("close without")
                            || low.contains("저장 안 함")
                            || low.contains("저장안함")
                            || low == "버리기"
                            || low == "닫기"
                    }
                });
                if let Some(btn) = btn {
                    let acc = btn.acc.clone();
                    let tmp = LiveNode {
                        info: btn.info.clone(),
                        role: btn.role.clone(),
                        acc,
                    };
                    if self.invoke_node(&tmp).is_ok() {
                        via.push_str("+atspi-discard");
                        std::thread::sleep(Duration::from_millis(200));
                        discarded = true;
                        break;
                    }
                }
            }
            if discarded {
                break;
            }
        }
        Ok(via)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_mapping_covers_common_widgets() {
        assert_eq!(role_for_atspi("push button"), "button");
        assert_eq!(role_for_atspi("toggle button"), "button");
        assert_eq!(role_for_atspi("text"), "field");
        assert_eq!(role_for_atspi("entry"), "field");
        assert_eq!(role_for_atspi("document frame"), "document");
        assert_eq!(role_for_atspi("check box"), "checkbox");
        assert_eq!(role_for_atspi("radio button"), "radio");
        assert_eq!(role_for_atspi("combo box"), "combobox");
        assert_eq!(role_for_atspi("link"), "link");
        assert_eq!(role_for_atspi("page tab"), "tab");
        assert_eq!(role_for_atspi("menu item"), "menuitem");
        assert_eq!(role_for_atspi("list item"), "row");
        assert_eq!(role_for_atspi("tree item"), "row");
        assert_eq!(role_for_atspi("table cell"), "cell");
        assert_eq!(role_for_atspi("slider"), "slider");
        assert_eq!(role_for_atspi("spin button"), "slider");
        assert_eq!(role_for_atspi("label"), "text");
        assert_eq!(role_for_atspi("image"), "image");
        assert_eq!(role_for_atspi("frame"), "window");
        assert_eq!(role_for_atspi("dialog"), "window");
        assert_eq!(role_for_atspi("password text"), "field");
        assert!(is_password_role("password text"));
        assert!(!is_password_role("text"));
        assert_eq!(role_for_atspi("filler"), "group");
        assert_eq!(role_for_atspi("panel"), "group");
    }

    #[test]
    fn action_names_sanitized_for_via() {
        assert_eq!(sanitize_action("click"), "click");
        assert_eq!(sanitize_action("  Press Here! "), "press-here");
        assert_eq!(sanitize_action("---"), "action");
    }

    #[test]
    fn scales_rects_into_frame_coordinates() {
        let frame = Frame {
            seq: 1,
            jpeg: Vec::new(),
            width: 640,
            height: 360,
            t_sec: 0.0,
            display: skyfall_core::platform::DisplayGeometry {
                display_id: 1,
                x: 0.0,
                y: 0.0,
                width: 1280.0,
                height: 720.0,
                scale: 1.0,
                is_main: true,
            },
            changed: true,
            diff: 0.0,
            backend: "test".into(),
            masked_windows: 0,
            grab_ms: 0.0,
            encode_ms: 0.0,
        };
        assert_eq!(scale_rect_to_frame(100, 100, 200, 100, Some(&frame)), [50, 50, 100, 50]);
        assert_eq!(scale_rect_to_frame(100, 100, 200, 100, None), [100, 100, 200, 100]);
    }

    #[test]
    fn parses_introspection_children() {
        let xml = "<node><node name=\"foo\"/><node name=\"bar-baz\"/><node name=\"with/slash\"/></node>";
        assert_eq!(introspect_children(xml), vec!["foo".to_string(), "bar-baz".to_string()]);
        assert!(introspect_children("<node></node>").is_empty());
    }

    #[test]
    fn live_registry_lists_applications() {
        let conn = AtspiConn::open().unwrap();
        let apps = conn.applications().unwrap();
        assert!(!apps.is_empty());
    }

    #[test]
    fn state_bitmask_decode() {
        // Observed live encodings: stage 0x43001900, frame 0x43000100, dialog 0x43200102.
        assert!(states_contains(&[0x4300_1900, 0], STATE_VISIBLE));
        assert!(states_contains(&[0x4300_1900, 0], STATE_SHOWING));
        assert!(states_contains(&[0x4320_0102, 0], STATE_SHOWING));
        assert!(states_contains(&[0x4300_0100, 0], STATE_SENSITIVE));
        assert!(!states_contains(&[0x4300_0100, 0], STATE_DEFUNCT));
        assert!(!states_contains(&[], STATE_VISIBLE));
    }

    #[test]
    fn live_windows_report_visible_or_showing() {
        // Every listed window must carry the VISIBLE or SHOWING bit (our listing filter).
        let wins = list_windows().unwrap();
        assert!(!wins.is_empty());
        let conn = AtspiConn::open().unwrap();
        let full = list_windows_full(&conn).unwrap();
        for w in &full {
            let states = conn.states(&w.win_ref);
            assert!(
                states_contains(&states, STATE_VISIBLE) || states_contains(&states, STATE_SHOWING),
                "window {:?} states {states:?} lack VISIBLE/SHOWING",
                w.info.title
            );
        }
    }

    #[test]
    fn live_bind_refuses_excluded_targets() {
        let mut ex = LinuxAtspiBackground::new().unwrap();
        let pol = ExclusionPolicy {
            allow_browser: false,
            ue_lock_paths: vec![],
            extra_capture_excludes: vec![],
        };
        assert!(matches!(
            ex.bind_target("KakaoTalk", &pol),
            Err(PlatformError::Excluded { ref rule, .. }) if rule == "kakaotalk"
        ));
        assert!(matches!(
            ex.bind_target("Aside", &pol),
            Err(PlatformError::Excluded { ref rule, .. }) if rule == "aside_chrome"
        ));
        assert!(matches!(
            ex.bind_target("no-such-app-skyfall-probe-xyz", &pol),
            Err(PlatformError::TargetNotFound(_))
        ));
    }

    #[test]
    #[ignore = "live throwaway gnome-text-editor AT-SPI background roundtrip (pointer never moves)"]
    fn live_atspi_text_editor_background_roundtrip() {
        use std::process::{Command as ProcCommand, Stdio};

        let child = ProcCommand::new("gnome-text-editor")
            .args(["--standalone", "--new-window"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn gnome-text-editor --standalone --new-window");

        struct KillOnDrop(std::process::Child);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut guard = KillOnDrop(child);

        let mut bg = LinuxAtspiBackground::new().unwrap();
        let pol = ExclusionPolicy {
            allow_browser: false,
            ue_lock_paths: vec![],
            extra_capture_excludes: vec![],
        };

        // Wait up to 8s for gnome-text-editor to expose its window on AT-SPI.
        let mut bound = None;
        for _ in 0..40 {
            if let Ok(info) = bg.bind_target("gnome-text-editor", &pol) {
                bound = Some(info);
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let info = bound.expect("gnome-text-editor window never appeared in AT-SPI");
        println!(
            "BOUND pid={} proc={:?} title={:?} rect={:?}",
            info.pid, info.process_name, info.title, info.rect
        );

        let before_ptr = crate::desktop::cursor_position().unwrap();
        let cmd = skyfall_core::commands::parse_line(r#"type "hello from skyfall linux""#, false).unwrap();
        let outcome = bg.execute_command(&cmd, None, None, &pol).unwrap();
        let after_ptr = crate::desktop::cursor_position().unwrap();
        println!(
            "EXEC via={} injected={} pointer_moved={} before={:?} after={:?}",
            outcome.via, outcome.injected, outcome.pointer_moved, before_ptr, after_ptr
        );
        assert!(outcome.injected);
        assert!(!outcome.pointer_moved);
        assert_eq!(before_ptr, after_ptr);

        let readback = bg.read_primary_text(&pol).unwrap();
        println!("READBACK={readback:?}");
        assert_eq!(readback, "hello from skyfall linux");

        let close_via = bg.close_without_saving(&pol).unwrap();
        let after_close_ptr = crate::desktop::cursor_position().unwrap();
        println!("CLOSE via={close_via:?} after_close_ptr={after_close_ptr:?}");
        assert_eq!(before_ptr, after_close_ptr);

        // Wait up to 4s for the standalone process to exit cleanly on its own.
        let mut exited = false;
        for _ in 0..20 {
            if let Ok(Some(st)) = guard.0.try_wait() {
                println!("CHILD_EXITED status={st}");
                exited = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        assert!(exited, "gnome-text-editor did not exit after close_without_saving({close_via})");
    }
}

