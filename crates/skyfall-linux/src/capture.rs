//! Screenshot-portal capture backend with per-app window masking.
//!
//! Captures through `org.freedesktop.portal.Desktop.Screenshot` (the official still-image
//! portal), crops the full-stage shot to the target display, masks KakaoTalk, password
//! managers, and any `--exclude-app` windows to solid black, and downscales to `max_edge`.
//!
//! Portal consent note (verified on Ubuntu 26.04 / GNOME 50 Wayland):
//! - Direct `org.gnome.Shell.Screenshot` returns `AccessDenied` ("Screenshot is not
//!   allowed") for normal apps, so capture must go through `org.freedesktop.portal.Screenshot`.
//! - On the first capture from an unsandboxed app, GNOME Shell shows a **one-time**
//!   system access consent dialog (`"Allow Apps to Take Screenshots?"` — Deny / Allow)
//!   until permission is recorded in `org.freedesktop.impl.portal.PermissionStore`
//!   (`table="screenshot"`, `id="screenshot"`). Skyfall never auto-accepts this dialog;
//!   if it is open and unanswered, the portal blocks and Skyfall times out cleanly.

#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use skyfall_core::capture::{downscale_rgb, mask_rgb_excluded_windows};
use skyfall_core::platform::{CaptureBackend, DisplayGeometry, PlatformError, RawCapture};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

use crate::atspi::list_windows;

static SHOT_SEQ: AtomicU64 = AtomicU64::new(0);

/// Decode `%XX` escapes in `file://` URIs (plus `+` stays literal, per RFC 3986 paths).
pub(crate) fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn uri_to_path(uri: &str) -> Option<String> {
    let stripped = uri.strip_prefix("file://")?;
    // file://host/path: drop a non-empty host (localhost mounts only make sense locally).
    let path = match stripped.find('/') {
        Some(0) => stripped.to_string(),
        Some(i) => stripped[i..].to_string(),
        None => return None,
    };
    Some(percent_decode(&path))
}

/// Crop `rgb` (`fw` x `fh` full-stage pixels) to the display rect, given the stage origin
/// and the pixel scale of the screenshot relative to logical units.
pub(crate) fn crop_to_display(
    rgb: &[u8],
    fw: u32,
    fh: u32,
    stage_x: f64,
    stage_y: f64,
    pixel_scale: f64,
    display: &DisplayGeometry,
) -> Option<(Vec<u8>, u32, u32)> {
    if fw == 0 || fh == 0 || rgb.len() != (fw as usize) * (fh as usize) * 3 {
        return None;
    }
    let x0 = (((display.x - stage_x) * pixel_scale).round() as i64).clamp(0, fw as i64) as u32;
    let y0 = (((display.y - stage_y) * pixel_scale).round() as i64).clamp(0, fh as i64) as u32;
    let x1 = (((display.x + display.width - stage_x) * pixel_scale).round() as i64)
        .clamp(0, fw as i64) as u32;
    let y1 = (((display.y + display.height - stage_y) * pixel_scale).round() as i64)
        .clamp(0, fh as i64) as u32;
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let (cw, ch) = (x1 - x0, y1 - y0);
    let mut out = vec![0u8; (cw as usize) * (ch as usize) * 3];
    for row in 0..ch {
        let src_start = (((y0 + row) * fw + x0) as usize) * 3;
        let dst_start = ((row * cw) as usize) * 3;
        out[dst_start..dst_start + (cw as usize) * 3]
            .copy_from_slice(&rgb[src_start..src_start + (cw as usize) * 3]);
    }
    Some((out, cw, ch))
}

fn escape_sender(unique: &str) -> String {
    unique
        .trim_start_matches(':')
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

fn own_unique_name(conn: &Connection) -> Result<String, PlatformError> {
    if let Some(name) = conn.unique_name() {
        return Ok(name.to_string());
    }
    // Fallback: resolve our pid back to a bus name.
    let proxy = Proxy::new(
        conn,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    )
    .map_err(|e| PlatformError::Capture(format!("DBus proxy: {e}")))?;
    let names: Vec<String> = proxy
        .call("ListNames", &())
        .map_err(|e| PlatformError::Capture(format!("DBus.ListNames: {e}")))?;
    let pid = std::process::id();
    names
        .into_iter()
        .find(|n| {
            n.starts_with(':')
                && proxy.call("GetConnectionUnixProcessID", n).ok() == Some(pid)
        })
        .ok_or_else(|| PlatformError::Capture("cannot determine own D-Bus name".into()))
}

/// Call the Screenshot portal and wait for its `Response`, returning the PNG file path.
///
/// The entire D-Bus interaction (including `Screenshot` invocation and `Response` wait)
/// runs inside a timeout-bounded helper thread because `xdg-desktop-portal` blocks
/// incoming calls while a system access consent dialog is open on GNOME Shell.
fn portal_screenshot_path_inner() -> Result<String, PlatformError> {
    let conn = Connection::session()
        .map_err(|e| PlatformError::Capture(format!("D-Bus session bus unavailable: {e}")))?;
    let seq = SHOT_SEQ.fetch_add(1, Ordering::Relaxed);
    let token = format!("skyfall{}_{}", std::process::id(), seq);
    let sender = escape_sender(&own_unique_name(&conn)?);
    let request_path = format!("/org/freedesktop/portal/desktop/request/{sender}/{token}");

    // Subscribe BEFORE calling so the Response can never race us.
    let req_proxy = Proxy::new(
        &conn,
        "org.freedesktop.portal.Desktop",
        request_path.clone(),
        "org.freedesktop.portal.Request",
    )
    .map_err(|e| PlatformError::Capture(format!("portal Request proxy: {e}")))?;
    let mut response_iter = req_proxy
        .receive_signal("Response")
        .map_err(|e| PlatformError::Capture(format!("portal Response subscribe: {e}")))?;

    let desktop = Proxy::new(
        &conn,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Screenshot",
    )
    .map_err(|e| PlatformError::Capture(format!("portal Screenshot proxy: {e}")))?;
    let mut options = HashMap::new();
    options.insert(
        "handle_token".to_string(),
        OwnedValue::from(zbus::zvariant::Str::from(token.as_str())),
    );
    let handle: OwnedObjectPath = desktop
        .call("Screenshot", &("", options))
        .map_err(|e| PlatformError::Capture(format!("portal Screenshot call: {e}")))?;
    if handle.as_str() != request_path {
        // The portal ignored our token; keep waiting on the subscribed path anyway —
        // portal implementations document the token-derived path as authoritative.
    }

    let msg = response_iter
        .next()
        .ok_or_else(|| PlatformError::Capture("portal Screenshot response stream ended".into()))?;
    let (response, mut results): (u32, HashMap<String, OwnedValue>) = msg
        .body()
        .deserialize()
        .map_err(|e| PlatformError::Capture(format!("portal Screenshot response decode: {e}")))?;
    if response == 1 {
        return Err(PlatformError::Capture(
            "portal Screenshot cancelled by user (response=1; one-time consent dialog denied/dismissed)".into(),
        ));
    }
    if response != 0 {
        return Err(PlatformError::Capture(format!(
            "portal Screenshot refused (response={response}; check GNOME screenshot portal permission)"
        )));
    }
    let uri = results
        .remove("uri")
        .and_then(|v| String::try_from(v).ok())
        .ok_or_else(|| PlatformError::Capture("portal Screenshot returned no uri".into()))?;
    uri_to_path(&uri)
        .ok_or_else(|| PlatformError::Capture(format!("portal Screenshot uri not a file: {uri}")))
}

fn portal_screenshot_timeout() -> std::time::Duration {
    let secs = std::env::var("SKYFALL_PORTAL_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&s| (1..=120).contains(&s))
        .unwrap_or(15);
    std::time::Duration::from_secs(secs)
}

fn portal_screenshot_path() -> Result<String, PlatformError> {
    let timeout = portal_screenshot_timeout();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("skyfall-portal-shot".into())
        .spawn(move || {
            let res = portal_screenshot_path_inner();
            let _ = tx.send(res);
        })
        .map_err(|e| PlatformError::Capture(format!("spawn portal wait thread: {e}")))?;
    rx.recv_timeout(timeout).map_err(|_| {
        PlatformError::Capture(format!(
            "portal Screenshot timed out after {} s (check if GNOME is showing the one-time 'Allow Apps to Take Screenshots?' consent dialog; never auto-accept)",
            timeout.as_secs()
        ))
    })?
}

fn portal_grab_stage() -> Result<(u32, u32, Vec<u8>), PlatformError> {
    let path = portal_screenshot_path()?;
    let img =
        image::open(&path).map_err(|e| PlatformError::Capture(format!("decoding portal screenshot: {e}")))?;
    // Never litter the user's Pictures directory with per-turn screenshots.
    let _ = std::fs::remove_file(&path);
    let rgb = img.to_rgb8();
    let (w, h) = (rgb.width(), rgb.height());
    if w == 0 || h == 0 {
        return Err(PlatformError::Capture("portal screenshot decoded to an empty image".into()));
    }
    Ok((w, h, rgb.into_raw()))
}

pub struct PortalScreenshotCapture;

impl Default for PortalScreenshotCapture {
    fn default() -> Self {
        Self::new()
    }
}

impl PortalScreenshotCapture {
    pub fn new() -> Self {
        Self
    }
}

impl CaptureBackend for PortalScreenshotCapture {
    fn name(&self) -> &str {
        "portal-screenshot"
    }

    fn grab(
        &mut self,
        display: &DisplayGeometry,
        max_edge: u32,
        extra_excludes: &[String],
    ) -> Result<RawCapture, PlatformError> {
        let (fw, fh, full) = portal_grab_stage()?;
        let displays = crate::desktop::list_displays().unwrap_or_default();
        let sx = displays.iter().map(|d| d.x).fold(f64::INFINITY, f64::min);
        let sy = displays.iter().map(|d| d.y).fold(f64::INFINITY, f64::min);
        let ex = displays
            .iter()
            .map(|d| d.x + d.width)
            .fold(f64::NEG_INFINITY, f64::max);
        let ey = displays
            .iter()
            .map(|d| d.y + d.height)
            .fold(f64::NEG_INFINITY, f64::max);
        let (mut rgb, iw, ih) = if sx.is_finite() && ex > sx && ey > sy {
            let pixel_scale =
                (fw as f64 / (ex - sx).max(1.0) + fh as f64 / (ey - sy).max(1.0)) / 2.0;
            crop_to_display(&full, fw, fh, sx, sy, pixel_scale.max(0.25), display).unwrap_or((full, fw, fh))
        } else {
            (full, fw, fh)
        };

        // ALWAYS mask KakaoTalk, password managers, and user-excluded windows before downscaling.
        let windows = list_windows().unwrap_or_default();
        let buf_display = DisplayGeometry {
            display_id: display.display_id,
            x: display.x,
            y: display.y,
            width: iw as f64,
            height: ih as f64,
            scale: display.scale,
            is_main: display.is_main,
        };
        let masked_windows =
            mask_rgb_excluded_windows(&mut rgb, iw, ih, &buf_display, &windows, extra_excludes);
        let (scaled_rgb, sw, sh) = downscale_rgb(rgb, iw, ih, max_edge);

        Ok(RawCapture {
            width: sw,
            height: sh,
            rgb: scaled_rgb,
            backend: "portal-screenshot".into(),
            masked_windows,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_file_uris() {
        assert_eq!(
            uri_to_path("file:///tmp/shot%20a.png").as_deref(),
            Some("/tmp/shot a.png")
        );
        assert_eq!(uri_to_path("file:///x.png").as_deref(), Some("/x.png"));
        assert!(uri_to_path("http://x/y.png").is_none());
        assert_eq!(percent_decode("a%2Fb%25c"), "a/b%c");
    }

    #[test]
    fn escapes_bus_senders_for_request_paths() {
        assert_eq!(escape_sender(":1.234"), "1_234");
        assert_eq!(escape_sender("org.foo.Bar"), "org_foo_Bar");
    }

    #[test]
    fn crops_full_stage_to_display_rect() {
        let fw = 4u32;
        let fh = 2u32;
        let mut rgb = vec![0u8; (fw * fh * 3) as usize];
        for y in 0..fh {
            for x in 0..fw {
                let i = ((y * fw + x) * 3) as usize;
                rgb[i] = (x * 10 + y) as u8;
            }
        }
        let display = DisplayGeometry {
            display_id: 1,
            x: 2.0,
            y: 0.0,
            width: 2.0,
            height: 2.0,
            scale: 1.0,
            is_main: true,
        };
        let (cropped, cw, ch) = crop_to_display(&rgb, fw, fh, 0.0, 0.0, 1.0, &display).unwrap();
        assert_eq!((cw, ch), (2, 2));
        assert_eq!(cropped[0], 20);
        assert_eq!(cropped[3], 30);
    }

    #[test]
    fn crop_rejects_mismatched_buffers() {
        let display = DisplayGeometry {
            display_id: 1,
            x: 0.0,
            y: 0.0,
            width: 2.0,
            height: 2.0,
            scale: 1.0,
            is_main: true,
        };
        assert!(crop_to_display(&vec![0u8; 10], 4, 2, 0.0, 0.0, 1.0, &display).is_none());
        assert!(crop_to_display(&vec![0u8; 24], 4, 2, 100.0, 0.0, 1.0, &display).is_none());
    }

    #[test]
    #[ignore = "requires interactive GNOME one-time portal consent (Allow Apps to Take Screenshots?)"]
    fn live_portal_grab_returns_pixels() {
        let displays = crate::desktop::list_displays().unwrap();
        let mut cap = PortalScreenshotCapture::new();
        assert_eq!(cap.name(), "portal-screenshot");
        let raw = cap.grab(&displays[0], 640, &[]).unwrap();
        assert!(raw.width > 0 && raw.height > 0);
        assert_eq!(raw.rgb.len(), (raw.width * raw.height * 3) as usize);
        assert!(!raw.rgb.iter().all(|&b| b == 0));
        assert_eq!(raw.backend, "portal-screenshot");
    }
}
