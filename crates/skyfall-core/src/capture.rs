//! Change-gating, excluded-window masking, downscaling, and JPEG encoding for capture frames.

use std::io::Cursor;

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{ImageBuffer, Rgb, RgbImage};

use crate::exclusions::should_mask_in_capture;
use crate::platform::{DisplayGeometry, WindowInfo};

pub fn fit_size(w: u32, h: u32, max_edge: u32) -> (u32, u32) {
    let long = w.max(h);
    if max_edge == 0 || long <= max_edge {
        return (w.max(1), h.max(1));
    }
    let scale = max_edge as f64 / long as f64;
    (((w as f64 * scale).round() as u32).max(1), ((h as f64 * scale).round() as u32).max(1))
}

/// Mask out all visible excluded windows (KakaoTalk, password managers, extra_excludes)
/// in-place on an RGB8 buffer representing `display`. Returns the number of windows masked.
pub fn mask_rgb_excluded_windows(
    rgb: &mut [u8],
    width: u32,
    height: u32,
    display: &DisplayGeometry,
    windows: &[WindowInfo],
    extra_excludes: &[String],
) -> usize {
    if width == 0 || height == 0 || display.width <= 0.0 || display.height <= 0.0 {
        return 0;
    }
    let sx = width as f64 / display.width;
    let sy = height as f64 / display.height;
    let dx = display.x;
    let dy = display.y;
    let dw = display.width;
    let dh = display.height;

    let mut masked_count = 0usize;
    for win in windows {
        if !should_mask_in_capture(win, extra_excludes) {
            continue;
        }
        let [wl, wt, wr, wb] = win.rect;
        let cl = dx.max(wl as f64);
        let ct = dy.max(wt as f64);
        let cr = (dx + dw).min(wr as f64);
        let cb = (dy + dh).min(wb as f64);
        if cr <= cl || cb <= ct {
            continue;
        }
        let x0 = (((cl - dx) * sx).floor().max(0.0) as u32).min(width);
        let y0 = (((ct - dy) * sy).floor().max(0.0) as u32).min(height);
        let x1 = (((cr - dx) * sx).ceil().max(0.0) as u32).min(width);
        let y1 = (((cb - dy) * sy).ceil().max(0.0) as u32).min(height);
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        masked_count += 1;
        for y in y0..y1 {
            let row_start = (y as usize * width as usize + x0 as usize) * 3;
            let row_end = (y as usize * width as usize + x1 as usize) * 3;
            if row_end <= rgb.len() {
                rgb[row_start..row_end].fill(0);
            }
        }
    }
    masked_count
}

pub fn downscale_rgb(rgb: Vec<u8>, width: u32, height: u32, max_edge: u32) -> (Vec<u8>, u32, u32) {
    let (tw, th) = fit_size(width, height, max_edge);
    if (tw, th) == (width, height) {
        return (rgb, width, height);
    }
    let Some(img): Option<RgbImage> = ImageBuffer::from_raw(width, height, rgb) else {
        return (vec![0u8; (tw * th * 3) as usize], tw, th);
    };
    let resized = image::imageops::resize(&img, tw, th, FilterType::Triangle);
    (resized.into_raw(), tw, th)
}

pub fn encode_jpeg(rgb: &[u8], width: u32, height: u32, quality: u8) -> Result<Vec<u8>, String> {
    let mut out = Cursor::new(Vec::new());
    let mut enc = JpegEncoder::new_with_quality(&mut out, quality.clamp(10, 98));
    enc.encode(rgb, width, height, image::ExtendedColorType::Rgb8)
        .map_err(|e| format!("jpeg encode failed: {e}"))?;
    Ok(out.into_inner())
}

fn gray_thumb(rgb: &[u8], width: u32, height: u32) -> Vec<u8> {
    let Some(img): Option<RgbImage> = ImageBuffer::from_raw(width, height, rgb.to_vec()) else {
        return Vec::new();
    };
    let small = image::imageops::resize(&img, 64, 36, FilterType::Nearest);
    small
        .pixels()
        .map(|Rgb([r, g, b])| ((77u32 * *r as u32 + 150u32 * *g as u32 + 29u32 * *b as u32) >> 8) as u8)
        .collect()
}

/// Drops identical frames unless the heartbeat interval has elapsed.
#[derive(Debug)]
pub struct ChangeGate {
    pub threshold: f64,
    pub heartbeat_s: f64,
    prev_thumb: Option<Vec<u8>>,
    last_kept_t: f64,
}

impl ChangeGate {
    pub fn new(threshold: f64, heartbeat_s: f64) -> Self {
        Self {
            threshold,
            heartbeat_s,
            prev_thumb: None,
            last_kept_t: f64::NEG_INFINITY,
        }
    }

    /// Returns `(keep, changed, diff_score)`.
    pub fn check(&mut self, rgb: &[u8], width: u32, height: u32, t_sec: f64) -> (bool, bool, f64) {
        let thumb = gray_thumb(rgb, width, height);
        let Some(prev) = &self.prev_thumb else {
            self.prev_thumb = Some(thumb);
            self.last_kept_t = t_sec;
            return (true, true, 255.0);
        };
        if prev.len() != thumb.len() || thumb.is_empty() {
            self.prev_thumb = Some(thumb);
            self.last_kept_t = t_sec;
            return (true, true, 255.0);
        }
        let total: u64 = prev
            .iter()
            .zip(thumb.iter())
            .map(|(&a, &b)| (a as i32 - b as i32).unsigned_abs() as u64)
            .sum();
        let diff = total as f64 / thumb.len() as f64;
        let changed = diff >= self.threshold;
        let heartbeat = (t_sec - self.last_kept_t) >= self.heartbeat_s;
        if changed || heartbeat {
            self.prev_thumb = Some(thumb);
            self.last_kept_t = t_sec;
            (true, changed, diff)
        } else {
            (false, false, diff)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_kakaotalk_and_password_manager_rects_to_black() {
        let disp = DisplayGeometry {
            display_id: 1,
            x: 0.0,
            y: 0.0,
            width: 200.0,
            height: 100.0,
            scale: 1.0,
            is_main: true,
        };
        let mut rgb = vec![180u8; 200 * 100 * 3];
        let wins = vec![
            WindowInfo {
                hwnd: 1,
                pid: 10,
                process_name: "KakaoTalk.exe".into(),
                process_path: String::new(),
                title: "카카오톡".into(),
                class_name: "EVA_Window_Dblclk".into(),
                rect: [10, 10, 40, 40],
                visible: true,
                minimized: false,
                cloaked: false,
            },
            WindowInfo {
                hwnd: 2,
                pid: 11,
                process_name: "1Password.exe".into(),
                process_path: String::new(),
                title: "1Password".into(),
                class_name: String::new(),
                rect: [60, 10, 90, 40],
                visible: true,
                minimized: false,
                cloaked: false,
            },
            WindowInfo {
                hwnd: 3,
                pid: 12,
                process_name: "Notepad.exe".into(),
                process_path: String::new(),
                title: "Untitled - Notepad".into(),
                class_name: "Notepad".into(),
                rect: [120, 10, 160, 40],
                visible: true,
                minimized: false,
                cloaked: false,
            },
        ];
        let count = mask_rgb_excluded_windows(&mut rgb, 200, 100, &disp, &wins, &[]);
        assert_eq!(count, 2);
        // Inside KakaoTalk (20,20) -> black
        let k_idx = (20 * 200 + 20) * 3;
        assert_eq!(&rgb[k_idx..k_idx + 3], &[0, 0, 0]);
        // Inside 1Password (70,20) -> black
        let p_idx = (20 * 200 + 70) * 3;
        assert_eq!(&rgb[p_idx..p_idx + 3], &[0, 0, 0]);
        // Inside Notepad (140,20) -> untouched
        let n_idx = (20 * 200 + 140) * 3;
        assert_eq!(&rgb[n_idx..n_idx + 3], &[180, 180, 180]);
    }

    #[test]
    fn change_gate_keeps_changed_and_drops_identical_frames() {
        let mut gate = ChangeGate::new(1.5, 10.0);
        let img_a = vec![50u8; 64 * 36 * 3];
        let img_b = vec![200u8; 64 * 36 * 3];
        assert!(gate.check(&img_a, 64, 36, 0.0).0);
        assert!(!gate.check(&img_a, 64, 36, 1.0).0);
        assert!(gate.check(&img_b, 64, 36, 1.5).0);
        assert!(gate.check(&img_b, 64, 36, 12.0).0); // heartbeat
    }
}
