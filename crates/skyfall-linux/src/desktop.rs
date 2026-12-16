//! Linux desktop queries: displays (Mutter DisplayConfig), idle time (Mutter IdleMonitor),
//! and cursor position (read-only XQueryPointer via XWayland when present).
//!
//! All calls are read-only. DisplayConfig/IdleMonitor need no consent and no extra
//! permissions (same-user session bus). Cursor position needs an XWayland server with a
//! readable Xauth cookie; when absent, `cursor_position` returns an honest error instead
//! of a fabricated position.

#![cfg(target_os = "linux")]

use std::collections::HashMap;

use skyfall_core::platform::{DisplayGeometry, PlatformError};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::OwnedValue;

fn bus_err(ctx: &str, e: impl std::fmt::Display) -> PlatformError {
    PlatformError::Os(format!("{ctx}: {e}"))
}

// Mutter GetCurrentState shapes (observed on GNOME 50):
//   monitors: a((ssss) a(siiddada{sv}) a{sv})
//   logical:  a(iidub a(ssss) a{sv})
type DbusMode = (String, i32, i32, f64, f64, Vec<f64>, HashMap<String, OwnedValue>);
type DbusMonitor = (
    (String, String, String, String),
    Vec<DbusMode>,
    HashMap<String, OwnedValue>,
);
type DbusLogical = (
    i32,
    i32,
    f64,
    u32,
    bool,
    Vec<(String, String, String, String)>,
    HashMap<String, OwnedValue>,
);

/// One logical monitor in original `GetCurrentState` order.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LogicalRaw {
    pub x: i32,
    pub y: i32,
    pub scale: f64,
    pub primary: bool,
    pub connectors: Vec<String>,
}

pub(crate) fn parse_logical_monitors(logical: &[DbusLogical]) -> Vec<LogicalRaw> {
    logical
        .iter()
        .map(|(x, y, scale, _transform, primary, attached, _props)| LogicalRaw {
            x: *x,
            y: *y,
            scale: if *scale > 0.0 { *scale } else { 1.0 },
            primary: *primary,
            connectors: attached.iter().map(|(c, _, _, _)| c.clone()).collect(),
        })
        .collect()
}

fn dict_is_current(props: &HashMap<String, OwnedValue>) -> bool {
    props
        .iter()
        .any(|(k, v)| k == "is-current" && bool::try_from(v).unwrap_or(false))
}

/// Current physical mode per connector: `(connector, width_px, height_px)`.
/// The current mode carries `"is-current"` in its properties; without a marker the
/// first mode wins.
pub(crate) fn parse_physical_modes(monitors: &[DbusMonitor]) -> Vec<(String, i32, i32)> {
    let mut out = Vec::new();
    for ((connector, _vendor, _product, _serial), modes, mon_props) in monitors {
        let mut fallback: Option<(i32, i32)> = None;
        let mut current: Option<(i32, i32)> = None;
        for (_id, w, h, _rate, _pref, _scales, props) in modes {
            if *w <= 0 || *h <= 0 {
                continue;
            }
            fallback.get_or_insert((*w, *h));
            if dict_is_current(props) || dict_is_current(mon_props) {
                current = Some((*w, *h));
                break;
            }
        }
        if let Some((w, h)) = current.or(fallback) {
            out.push((connector.clone(), w, h));
        }
    }
    out
}

/// Combine logical monitors with physical modes into display geometries.
/// Logical size = physical pixels / scale; main display sorts first.
pub(crate) fn combine_displays(
    logical: &[LogicalRaw],
    phys: &[(String, i32, i32)],
) -> Vec<DisplayGeometry> {
    let mut out: Vec<DisplayGeometry> = logical
        .iter()
        .enumerate()
        .map(|(idx, l)| {
            let extent = l
                .connectors
                .iter()
                .find_map(|c| phys.iter().find(|(p, _, _)| p == c));
            let (w, h) = extent
                .map(|(_, pw, ph)| (*pw as f64 / l.scale, *ph as f64 / l.scale))
                .unwrap_or((0.0, 0.0));
            DisplayGeometry {
                display_id: (idx as u32) + 1,
                x: l.x as f64,
                y: l.y as f64,
                width: w,
                height: h,
                scale: l.scale,
                is_main: l.primary,
            }
        })
        .collect();
    out.sort_by(|a, b| {
        (!a.is_main)
            .cmp(&(!b.is_main))
            .then_with(|| a.x.total_cmp(&b.x))
            .then_with(|| a.y.total_cmp(&b.y))
    });
    out
}

pub fn list_displays() -> Result<Vec<DisplayGeometry>, PlatformError> {
    let conn = Connection::session().map_err(|e| bus_err("D-Bus session bus unavailable", e))?;
    let proxy = Proxy::new(
        &conn,
        "org.gnome.Mutter.DisplayConfig",
        "/org/gnome/Mutter/DisplayConfig",
        "org.gnome.Mutter.DisplayConfig",
    )
    .map_err(|e| bus_err("DisplayConfig proxy", e))?;
    let (_serial, monitors, logical, _props): (
        u32,
        Vec<DbusMonitor>,
        Vec<DbusLogical>,
        HashMap<String, OwnedValue>,
    ) = proxy
        .call("GetCurrentState", &())
        .map_err(|e| bus_err("DisplayConfig.GetCurrentState", e))?;
    let raw = parse_logical_monitors(&logical);
    if raw.is_empty() {
        return Err(PlatformError::Os("DisplayConfig returned no logical monitors".into()));
    }
    let phys = parse_physical_modes(&monitors);
    let displays = combine_displays(&raw, &phys);
    if displays.iter().any(|d| d.width <= 0.0 || d.height <= 0.0) {
        return Err(PlatformError::Os(
            "DisplayConfig returned unusable geometry (no current mode for a logical monitor)".into(),
        ));
    }
    Ok(displays)
}

pub fn desktop_idle_seconds() -> Result<f64, PlatformError> {
    let conn = Connection::session().map_err(|e| bus_err("D-Bus session bus unavailable", e))?;
    let proxy = Proxy::new(
        &conn,
        "org.gnome.Mutter.IdleMonitor",
        "/org/gnome/Mutter/IdleMonitor/Core",
        "org.gnome.Mutter.IdleMonitor",
    )
    .map_err(|e| bus_err("IdleMonitor proxy", e))?;
    let ms: u64 = proxy
        .call("GetIdletime", &())
        .map_err(|e| bus_err("IdleMonitor.GetIdletime", e))?;
    Ok(ms as f64 / 1000.0)
}

pub fn cursor_position() -> Result<(f64, f64), PlatformError> {
    use x11rb::connection::Connection as _;
    let (conn, screen_num) = x11rb::connect(None).map_err(|e| {
        PlatformError::Os(format!(
            "XWayland unavailable for cursor query ({e}); Wayland exposes no global cursor position API"
        ))
    })?;
    let screen = conn.setup().roots.get(screen_num).ok_or_else(|| {
        PlatformError::Os(format!("X screen {screen_num} missing from XWayland setup"))
    })?;
    let reply = x11rb::protocol::xproto::query_pointer(&conn, screen.root)
        .map_err(|e| PlatformError::Os(format!("XQueryPointer: {e}")))?
        .reply()
        .map_err(|e| PlatformError::Os(format!("XQueryPointer reply: {e}")))?;
    Ok((reply.root_x as f64, reply.root_y as f64))
}

/// No Wayland protocol exposes the focused window to clients; GNOME offers no D-Bus
/// equivalent either. Returns `None` so Drive-mode guards treat focus as unknown.
pub fn foreground_window() -> Option<skyfall_core::platform::WindowInfo> {
    None
}

/// Same constraint as [`foreground_window`]: no global hit-testing API on Wayland.
pub fn window_at_point(_x: f64, _y: f64) -> Option<skyfall_core::platform::WindowInfo> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn logical(entries: Vec<(i32, i32, f64, bool, Vec<&str>)>) -> Vec<DbusLogical> {
        entries
            .into_iter()
            .map(|(x, y, scale, primary, conns)| {
                (
                    x,
                    y,
                    scale,
                    0u32,
                    primary,
                    conns
                        .into_iter()
                        .map(|c| (c.to_string(), String::new(), String::new(), String::new()))
                        .collect(),
                    HashMap::new(),
                )
            })
            .collect()
    }

    #[test]
    fn parses_logical_monitors_with_connectors() {
        let raw = parse_logical_monitors(&logical(vec![
            (1920, 0, 1.0, false, vec!["HDMI-1"]),
            (0, 0, 2.0, true, vec!["eDP-1"]),
        ]));
        assert_eq!(raw.len(), 2);
        assert_eq!(raw[0].connectors, vec!["HDMI-1".to_string()]);
        assert_eq!((raw[1].x, raw[1].scale, raw[1].primary), (0, 2.0, true));
    }

    #[test]
    fn combines_physical_modes_into_logical_sizes() {
        let raw = vec![
            LogicalRaw {
                x: 0,
                y: 0,
                scale: 2.0,
                primary: true,
                connectors: vec!["eDP-1".into()],
            },
            LogicalRaw {
                x: 1920,
                y: 0,
                scale: 1.0,
                primary: false,
                connectors: vec!["HDMI-1".into()],
            },
        ];
        let phys = vec![("eDP-1".into(), 3840, 2160), ("HDMI-1".into(), 1920, 1080)];
        let displays = combine_displays(&raw, &phys);
        assert_eq!(displays.len(), 2);
        assert!(displays[0].is_main);
        assert_eq!((displays[0].width, displays[0].height), (1920.0, 1080.0));
        assert_eq!((displays[1].width, displays[1].height), (1920.0, 1080.0));
    }

    #[test]
    fn live_displays_listed() {
        let displays = list_displays().unwrap();
        assert!(!displays.is_empty());
        assert!(displays.iter().any(|d| d.is_main));
        assert!(displays.iter().all(|d| d.width > 0.0 && d.height > 0.0));
    }

    #[test]
    fn live_idle_seconds_nonnegative() {
        assert!(desktop_idle_seconds().unwrap() >= 0.0);
    }

    #[test]
    fn live_cursor_position_queried() {
        let (x, y) = cursor_position().unwrap();
        assert!(x >= 0.0 && y >= 0.0);
    }
}
