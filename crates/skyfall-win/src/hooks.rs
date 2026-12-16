//! Global listen-only Esc-twice input hook (`WH_KEYBOARD_LL` + `WH_MOUSE_LL`).
//!
//! Never modifies or swallows user input (`CallNextHookEx` is always called).
//! Live mode refuses to start if either hook fails to install.

#![cfg(windows)]

use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use skyfall_core::killswitch::KillSwitch;
use skyfall_core::platform::{InputMonitor, PlatformError};
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, PeekMessageW, PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx,
    KBDLLHOOKSTRUCT, MSG, PM_NOREMOVE, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_QUIT, WM_SYSKEYDOWN,
};

use crate::win32::OUR_TAG;

const VK_ESCAPE: u32 = 0x1B;

struct HookContext {
    killswitch: KillSwitch,
    on_kill: Box<dyn Fn() + Send + Sync>,
}

static HOOK_CTX: Mutex<Option<Arc<HookContext>>> = Mutex::new(None);

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && (wparam.0 as u32 == WM_KEYDOWN || wparam.0 as u32 == WM_SYSKEYDOWN) {
        let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        if kb.dwExtraInfo != OUR_TAG && kb.vkCode == VK_ESCAPE {
            if let Ok(guard) = HOOK_CTX.lock() {
                if let Some(ctx) = guard.as_ref().cloned() {
                    drop(guard);
                    if ctx.killswitch.on_escape() {
                        (ctx.on_kill)();
                    }
                }
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

pub struct WindowsInputMonitor {
    thread_id: u32,
    join: Option<JoinHandle<()>>,
}

impl WindowsInputMonitor {
    pub fn start(
        killswitch: KillSwitch,
        on_kill: Box<dyn Fn() + Send + Sync>,
    ) -> Result<Self, PlatformError> {
        let ctx = Arc::new(HookContext { killswitch, on_kill });
        *HOOK_CTX.lock().unwrap() = Some(ctx);

        let (tx, rx) = mpsc::sync_channel::<Result<u32, String>>(1);
        let join = thread::Builder::new()
            .name("skyfall-esc-hook".into())
            .spawn(move || {
                // Force creation of thread message queue before another thread can post WM_QUIT.
                let mut msg = MSG::default();
                let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE) };

                let hmod = unsafe { GetModuleHandleW(None) }.ok().map(Into::into);
                let h_kb = match unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), hmod, 0) } {
                    Ok(h) => h,
                    Err(e) => {
                        let _ = tx.send(Err(format!("SetWindowsHookExW(WH_KEYBOARD_LL) failed: {e}")));
                        return;
                    }
                };
                let h_mouse = match unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), hmod, 0) } {
                    Ok(h) => h,
                    Err(e) => {
                        let _ = unsafe { UnhookWindowsHookEx(h_kb) };
                        let _ = tx.send(Err(format!("SetWindowsHookExW(WH_MOUSE_LL) failed: {e}")));
                        return;
                    }
                };

                let tid = unsafe { GetCurrentThreadId() };
                let _ = tx.send(Ok(tid));

                loop {
                    let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
                    if ret.0 <= 0 {
                        break;
                    }
                }

                let _ = unsafe { UnhookWindowsHookEx(h_mouse) };
                let _ = unsafe { UnhookWindowsHookEx(h_kb) };
            })
            .map_err(|e| PlatformError::Hook(format!("failed to spawn hook thread: {e}")))?;

        match rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(thread_id)) => Ok(Self {
                thread_id,
                join: Some(join),
            }),
            Ok(Err(err)) => {
                let _ = join.join();
                *HOOK_CTX.lock().unwrap() = None;
                Err(PlatformError::Hook(err))
            }
            Err(_) => {
                *HOOK_CTX.lock().unwrap() = None;
                Err(PlatformError::Hook("timed out waiting for Windows input hooks to install".into()))
            }
        }
    }
}

impl InputMonitor for WindowsInputMonitor {
    fn stop(mut self: Box<Self>) {
        if self.thread_id != 0 {
            let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
        *HOOK_CTX.lock().unwrap() = None;
    }
}

impl Drop for WindowsInputMonitor {
    fn drop(&mut self) {
        if self.thread_id != 0 {
            let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
            self.thread_id = 0;
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}
