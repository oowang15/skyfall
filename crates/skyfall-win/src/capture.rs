//! Windows DXGI Desktop Duplication capture backend with GDI fallback and per-app window masking.
//!
//! Captures changed frames via `IDXGIOutputDuplication::AcquireNextFrame` (reusing the last
//! surface on `DXGI_ERROR_WAIT_TIMEOUT`), masks KakaoTalk, password managers, and any
//! `--exclude-app` windows to solid black, and downscales to `max_edge`.

#![cfg(windows)]

use std::time::Duration;

use skyfall_core::capture::{downscale_rgb, mask_rgb_excluded_windows};
use skyfall_core::platform::{CaptureBackend, DisplayGeometry, PlatformError, RawCapture};
use windows::core::Interface;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIOutput1, IDXGIOutputDuplication, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_NOT_FOUND,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits, ReleaseDC,
    SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, SRCCOPY,
};

use crate::win32::{ensure_dpi_aware, list_visible_windows};

struct DxgiSession {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    dupl: IDXGIOutputDuplication,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    last_rgb: Option<(Vec<u8>, u32, u32)>,
    display_key: (u32, i32, i32, i32, i32),
}

impl DxgiSession {
    fn open(display: &DisplayGeometry) -> Result<Self, PlatformError> {
        ensure_dpi_aware();
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .map_err(|e| PlatformError::Capture(format!("D3D11CreateDevice: {e}")))?;

        let device = device.ok_or_else(|| PlatformError::Capture("no D3D11 device".into()))?;
        let context = context.ok_or_else(|| PlatformError::Capture("no D3D11 context".into()))?;
        let dxgi_dev: IDXGIDevice = device
            .cast()
            .map_err(|e| PlatformError::Capture(format!("IDXGIDevice cast: {e}")))?;
        let adapter = unsafe { dxgi_dev.GetAdapter() }
            .map_err(|e| PlatformError::Capture(format!("GetAdapter: {e}")))?;

        let want = (
            display.x.round() as i32,
            display.y.round() as i32,
            display.width.round() as i32,
            display.height.round() as i32,
        );

        let mut chosen: Option<IDXGIOutput1> = None;
        let mut idx = 0u32;
        loop {
            match unsafe { adapter.EnumOutputs(idx) } {
                Ok(out) => {
                    if let Ok(desc) = unsafe { out.GetDesc() } {
                        let r = desc.DesktopCoordinates;
                        if (r.left, r.top, r.right - r.left, r.bottom - r.top) == want {
                            chosen = out.cast().ok();
                            break;
                        }
                    }
                    idx += 1;
                }
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(_) => break,
            }
        }

        let output1 = chosen.ok_or_else(|| {
            PlatformError::Capture(format!(
                "DXGI output not found for display {} ({:?})",
                display.display_id, want
            ))
        })?;
        let dupl = unsafe { output1.DuplicateOutput(&device) }
            .map_err(|e| PlatformError::Capture(format!("DuplicateOutput: {e}")))?;

        Ok(Self {
            device,
            context,
            dupl,
            staging: None,
            last_rgb: None,
            display_key: (display.display_id, want.0, want.1, want.2, want.3),
        })
    }

    fn ensure_staging(&mut self, desc: &D3D11_TEXTURE2D_DESC) -> Result<ID3D11Texture2D, PlatformError> {
        if let Some((ref tex, w, h)) = self.staging {
            if w == desc.Width && h == desc.Height {
                return Ok(tex.clone());
            }
        }
        let mut sdesc = *desc;
        sdesc.MipLevels = 1;
        sdesc.ArraySize = 1;
        sdesc.SampleDesc.Count = 1;
        sdesc.SampleDesc.Quality = 0;
        sdesc.Usage = D3D11_USAGE_STAGING;
        sdesc.BindFlags = 0;
        sdesc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        sdesc.MiscFlags = 0;

        let mut staging: Option<ID3D11Texture2D> = None;
        unsafe { self.device.CreateTexture2D(&sdesc, None, Some(&mut staging)) }
            .map_err(|e| PlatformError::Capture(format!("CreateTexture2D staging: {e}")))?;
        let tex = staging.ok_or_else(|| PlatformError::Capture("null staging texture".into()))?;
        self.staging = Some((tex.clone(), desc.Width, desc.Height));
        Ok(tex)
    }

    fn grab_raw(&mut self) -> Result<(Vec<u8>, u32, u32), PlatformError> {
        let attempts = if self.last_rgb.is_none() { 5 } else { 1 };
        for attempt in 0..attempts {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            let timeout_ms = if self.last_rgb.is_none() { 150 } else { 50 };
            let res = unsafe { self.dupl.AcquireNextFrame(timeout_ms, &mut info, &mut resource) };
            match res {
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    if let Some((ref rgb, w, h)) = self.last_rgb {
                        return Ok((rgb.clone(), w, h));
                    }
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                }
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                    return Err(PlatformError::Capture("DXGI_ERROR_ACCESS_LOST".into()));
                }
                Err(e) => {
                    return Err(PlatformError::Capture(format!("AcquireNextFrame: {e}")));
                }
                Ok(()) => {}
            }

            let read_result = (|| -> Result<(Vec<u8>, u32, u32), PlatformError> {
                let res_obj = resource.ok_or_else(|| PlatformError::Capture("null desktop resource".into()))?;
                let tex: ID3D11Texture2D = res_obj
                    .cast()
                    .map_err(|e| PlatformError::Capture(format!("ID3D11Texture2D cast: {e}")))?;
                let mut tdesc = D3D11_TEXTURE2D_DESC::default();
                unsafe { tex.GetDesc(&mut tdesc) };
                let staging = self.ensure_staging(&tdesc)?;
                unsafe { self.context.CopyResource(&staging, &tex) };

                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                unsafe { self.context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
                    .map_err(|e| PlatformError::Capture(format!("Map staging: {e}")))?;

                let w = tdesc.Width as usize;
                let h = tdesc.Height as usize;
                let pitch = mapped.RowPitch as usize;
                let mut rgb = vec![0u8; w * h * 3];
                if !mapped.pData.is_null() && pitch >= w * 4 {
                    let src_len = pitch * h.saturating_sub(1) + w * 4;
                    let src = unsafe { std::slice::from_raw_parts(mapped.pData as *const u8, src_len) };
                    for y in 0..h {
                        let srow = &src[y * pitch..y * pitch + w * 4];
                        let drow = &mut rgb[y * w * 3..(y + 1) * w * 3];
                        for x in 0..w {
                            drow[x * 3] = srow[x * 4 + 2]; // R
                            drow[x * 3 + 1] = srow[x * 4 + 1]; // G
                            drow[x * 3 + 2] = srow[x * 4]; // B
                        }
                    }
                }
                unsafe { self.context.Unmap(&staging, 0) };
                Ok((rgb, tdesc.Width, tdesc.Height))
            })();

            let _ = unsafe { self.dupl.ReleaseFrame() };
            let (rgb, w, h) = read_result?;

            // Initial AcquireNextFrame right after DuplicateOutput may return an empty black frame.
            if self.last_rgb.is_none()
                && info.LastPresentTime == 0
                && attempt + 1 < attempts
                && rgb.iter().all(|&b| b == 0)
            {
                std::thread::sleep(Duration::from_millis(30));
                continue;
            }
            self.last_rgb = Some((rgb.clone(), w, h));
            return Ok((rgb, w, h));
        }

        if let Some((ref rgb, w, h)) = self.last_rgb {
            return Ok((rgb.clone(), w, h));
        }
        Err(PlatformError::Capture("DXGI timed out waiting for first frame".into()))
    }
}

fn grab_gdi_fallback(display: &DisplayGeometry) -> Result<(Vec<u8>, u32, u32), PlatformError> {
    ensure_dpi_aware();
    let w = display.width.round().max(1.0) as i32;
    let h = display.height.round().max(1.0) as i32;
    let x = display.x.round() as i32;
    let y = display.y.round() as i32;

    unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return Err(PlatformError::Capture("GetDC(NULL) failed".into()));
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        let bmp = CreateCompatibleBitmap(screen_dc, w, h);
        let old = SelectObject(mem_dc, bmp.into());
        let blt = BitBlt(mem_dc, 0, 0, w, h, Some(screen_dc), x, y, SRCCOPY);
        let mut bi = BITMAPINFO::default();
        bi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        };
        let mut bgra = vec![0u8; (w as usize) * (h as usize) * 4];
        let lines = GetDIBits(
            mem_dc,
            bmp,
            0,
            h as u32,
            Some(bgra.as_mut_ptr() as *mut _),
            &mut bi,
            DIB_RGB_COLORS,
        );
        SelectObject(mem_dc, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);

        if blt.is_err() || lines == 0 {
            return Err(PlatformError::Capture("GDI BitBlt/GetDIBits failed".into()));
        }
        let mut rgb = vec![0u8; (w as usize) * (h as usize) * 3];
        for i in 0..(w as usize * h as usize) {
            rgb[i * 3] = bgra[i * 4 + 2];
            rgb[i * 3 + 1] = bgra[i * 4 + 1];
            rgb[i * 3 + 2] = bgra[i * 4];
        }
        Ok((rgb, w as u32, h as u32))
    }
}

pub struct DxgiCaptureBackend {
    session: Option<DxgiSession>,
}

impl Default for DxgiCaptureBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl DxgiCaptureBackend {
    pub fn new() -> Self {
        Self { session: None }
    }
}

impl CaptureBackend for DxgiCaptureBackend {
    fn name(&self) -> &str {
        "dxgi"
    }

    fn grab(
        &mut self,
        display: &DisplayGeometry,
        max_edge: u32,
        extra_excludes: &[String],
    ) -> Result<RawCapture, PlatformError> {
        let want_key = (
            display.display_id,
            display.x.round() as i32,
            display.y.round() as i32,
            display.width.round() as i32,
            display.height.round() as i32,
        );

        let mut backend_name = "dxgi";
        let mut raw_opt: Option<(Vec<u8>, u32, u32)> = None;

        for attempt in 0..2 {
            let need_open = self
                .session
                .as_ref()
                .map(|s| s.display_key != want_key)
                .unwrap_or(true);
            if need_open {
                self.session = DxgiSession::open(display).ok();
            }
            if let Some(ref mut sess) = self.session {
                match sess.grab_raw() {
                    Ok(img) => {
                        raw_opt = Some(img);
                        break;
                    }
                    Err(PlatformError::Capture(msg)) if msg.contains("ACCESS_LOST") && attempt == 0 => {
                        self.session = None;
                        continue;
                    }
                    Err(_) => {
                        self.session = None;
                        break;
                    }
                }
            } else {
                break;
            }
        }

        let (mut rgb, w, h) = match raw_opt {
            Some(v) => v,
            None => {
                backend_name = "gdi-fallback";
                grab_gdi_fallback(display)?
            }
        };

        // ALWAYS mask KakaoTalk, password managers, and user-excluded windows before downscaling.
        let windows = list_visible_windows().unwrap_or_default();
        let masked_windows = mask_rgb_excluded_windows(&mut rgb, w, h, display, &windows, extra_excludes);
        let (scaled_rgb, sw, sh) = downscale_rgb(rgb, w, h, max_edge);

        Ok(RawCapture {
            width: sw,
            height: sh,
            rgb: scaled_rgb,
            backend: backend_name.into(),
            masked_windows,
        })
    }
}
