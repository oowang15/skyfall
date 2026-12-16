//! Shared Win32 helpers: per-monitor DPI awareness, hidden process spawning,
//! display enumeration, cursor/idle queries, and top-level window inspection.

#![cfg(windows)]

use std::ffi::OsStr;
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::sync::Once;

use skyfall_core::platform::{DisplayGeometry, PlatformError, WindowInfo};
use windows::core::{BOOL, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW};
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, GetAncestor, GetClassNameW, GetCursorPos, GetForegroundWindow, GetWindowRect,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible,
    WindowFromPoint, GA_ROOT, MONITORINFOF_PRIMARY,
};

/// Marks our own injected events in `dwExtraInfo` so the low-level input hook ignores them.
pub const OUR_TAG: usize = 0x05C7_D1FE;

/// `CREATE_NO_WINDOW`: prevents any spawned child process from flashing a console window.
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static DPI_INIT: Once = Once::new();

pub fn ensure_dpi_aware() {
    DPI_INIT.call_once(|| unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    });
}

/// Construct a `std::process::Command` that runs hidden with no console window (`CREATE_NO_WINDOW`).
pub fn hidden_command<S: AsRef<OsStr>>(program: S) -> Command {
    let mut cmd = Command::new(program);
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

pub fn desktop_idle_seconds() -> Result<f64, PlatformError> {
    let mut info = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    let ok = unsafe { GetLastInputInfo(&mut info) }.as_bool();
    if !ok {
        return Err(PlatformError::Os("GetLastInputInfo failed".into()));
    }
    let tick = unsafe { GetTickCount() };
    let elapsed_ms = tick.wrapping_sub(info.dwTime);
    Ok(elapsed_ms as f64 / 1000.0)
}

pub fn cursor_position() -> Result<(f64, f64), PlatformError> {
    ensure_dpi_aware();
    let mut pt = POINT::default();
    unsafe { GetCursorPos(&mut pt) }.map_err(|e| PlatformError::Os(format!("GetCursorPos: {e}")))?;
    Ok((pt.x as f64, pt.y as f64))
}

unsafe extern "system" fn enum_monitor_cb(
    hmon: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let out = unsafe { &mut *(lparam.0 as *mut Vec<DisplayGeometry>) };
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    if unsafe { GetMonitorInfoW(hmon, &mut info.monitorInfo as *mut _ as *mut _) }.as_bool() {
        let r = info.monitorInfo.rcMonitor;
        let device_end = info
            .szDevice
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(info.szDevice.len());
        let dev_str = String::from_utf16_lossy(&info.szDevice[..device_end]);
        let display_id = dev_str
            .chars()
            .rev()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>()
            .chars()
            .rev()
            .collect::<String>()
            .parse::<u32>()
            .unwrap_or((out.len() + 1) as u32);
        out.push(DisplayGeometry {
            display_id,
            x: r.left as f64,
            y: r.top as f64,
            width: (r.right - r.left) as f64,
            height: (r.bottom - r.top) as f64,
            scale: 1.0,
            is_main: (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
        });
    }
    BOOL(1)
}

pub fn list_displays() -> Result<Vec<DisplayGeometry>, PlatformError> {
    ensure_dpi_aware();
    let mut out: Vec<DisplayGeometry> = Vec::new();
    let ok = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(enum_monitor_cb),
            LPARAM(&mut out as *mut Vec<DisplayGeometry> as isize),
        )
    }
    .as_bool();
    if !ok {
        return Err(PlatformError::Os("EnumDisplayMonitors failed".into()));
    }
    out.sort_by(|a, b| {
        (!a.is_main)
            .cmp(&(!b.is_main))
            .then_with(|| a.x.total_cmp(&b.x))
            .then_with(|| a.y.total_cmp(&b.y))
    });
    Ok(out)
}

pub fn process_name_for_pid(pid: u32) -> (String, String) {
    if pid == 0 {
        return (String::new(), String::new());
    }
    let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return (String::new(), String::new());
    };
    let mut buf = vec![0u16; 1024];
    let mut len = buf.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len) };
    let _ = unsafe { CloseHandle(handle) };
    if ok.is_ok() && len > 0 {
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        let base = full
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or("")
            .to_string();
        (base, full)
    } else {
        (String::new(), String::new())
    }
}

unsafe extern "system" fn enum_child_pid_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = unsafe { &mut *(lparam.0 as *mut (u32, u32)) };
    let mut cpid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut cpid)) };
    if cpid != 0 && cpid != state.0 {
        state.1 = cpid;
        return BOOL(0);
    }
    BOOL(1)
}

fn resolve_uwp_child_pid(hwnd: HWND, host_pid: u32) -> u32 {
    let mut state = (host_pid, host_pid);
    let _ = unsafe { EnumChildWindows(Some(hwnd), Some(enum_child_pid_cb), LPARAM(&mut state as *mut _ as isize)) };
    state.1
}

pub fn window_info(hwnd: HWND) -> Option<WindowInfo> {
    ensure_dpi_aware();
    if hwnd.0.is_null() || !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return None;
    }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    let (mut proc_name, mut proc_path) = process_name_for_pid(pid);
    if proc_name.eq_ignore_ascii_case("ApplicationFrameHost.exe") {
        let real_pid = resolve_uwp_child_pid(hwnd, pid);
        if real_pid != pid {
            let (rn, rp) = process_name_for_pid(real_pid);
            if !rn.is_empty() {
                pid = real_pid;
                proc_name = rn;
                proc_path = rp;
            }
        }
    }

    let tlen = unsafe { GetWindowTextLengthW(hwnd) };
    let title = if tlen > 0 {
        let mut tbuf = vec![0u16; (tlen + 1) as usize];
        let got = unsafe { GetWindowTextW(hwnd, &mut tbuf) };
        String::from_utf16_lossy(&tbuf[..got.max(0) as usize])
    } else {
        String::new()
    };

    let mut cbuf = vec![0u16; 256];
    let clen = unsafe { GetClassNameW(hwnd, &mut cbuf) };
    let class_name = String::from_utf16_lossy(&cbuf[..clen.max(0) as usize]);

    let mut rect = RECT::default();
    let got_dwm = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rect as *mut RECT as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
    }
    .is_ok();
    if !got_dwm {
        let _ = unsafe { GetWindowRect(hwnd, &mut rect) };
    }

    let mut cloaked_val: u32 = 0;
    let cloaked = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked_val as *mut u32 as *mut _,
            std::mem::size_of::<u32>() as u32,
        )
    }
    .is_ok()
        && cloaked_val != 0;

    let visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
    let minimized = unsafe { IsIconic(hwnd) }.as_bool();

    Some(WindowInfo {
        hwnd: hwnd.0 as usize as u64,
        pid,
        process_name: proc_name,
        process_path: proc_path,
        title,
        class_name,
        rect: [rect.left, rect.top, rect.right, rect.bottom],
        visible,
        minimized,
        cloaked,
    })
}

unsafe extern "system" fn enum_windows_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let out = unsafe { &mut *(lparam.0 as *mut Vec<WindowInfo>) };
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() || unsafe { IsIconic(hwnd) }.as_bool() {
        return BOOL(1);
    }
    if let Some(info) = window_info(hwnd) {
        if !info.cloaked && info.rect[2] > info.rect[0] && info.rect[3] > info.rect[1] {
            out.push(info);
        }
    }
    BOOL(1)
}

pub fn list_visible_windows() -> Result<Vec<WindowInfo>, PlatformError> {
    ensure_dpi_aware();
    let mut out: Vec<WindowInfo> = Vec::new();
    let _ = unsafe { EnumWindows(Some(enum_windows_cb), LPARAM(&mut out as *mut Vec<WindowInfo> as isize)) };
    Ok(out)
}

pub fn foreground_window() -> Option<WindowInfo> {
    let hwnd = unsafe { GetForegroundWindow() };
    window_info(hwnd)
}

pub fn window_at_point(x: f64, y: f64) -> Option<WindowInfo> {
    ensure_dpi_aware();
    let pt = POINT {
        x: x.round() as i32,
        y: y.round() as i32,
    };
    let hwnd = unsafe { WindowFromPoint(pt) };
    if hwnd.0.is_null() {
        return None;
    }
    let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
    window_info(if root.0.is_null() { hwnd } else { root })
}
