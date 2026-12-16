//! Windows UI Automation (`IUIAutomation`) Background mode executor.
//!
//! Acts on a single bound target window without moving the mouse cursor or calling `SendInput`.
//! Hard exclusions (KakaoTalk, password managers, locked UnrealEditor, un-allowed Aside/Chrome)
//! are checked before binding, before inspecting UIA, and before every action.
//! Password fields (`CurrentIsPassword == true`) and their subtrees are never read or acted on.

#![cfg(windows)]

use std::time::{Duration, Instant};

use skyfall_core::commands::Command;
use skyfall_core::exclusions::ExclusionPolicy;
use skyfall_core::platform::{
    BackgroundExecutor, ElementTable, ExecOutcome, Frame, PlatformError, UiaElement, WindowInfo,
};
use windows::core::BSTR;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationExpandCollapsePattern,
    IUIAutomationInvokePattern, IUIAutomationLegacyIAccessiblePattern, IUIAutomationSelectionItemPattern,
    IUIAutomationTextPattern, IUIAutomationTogglePattern, IUIAutomationValuePattern, IUIAutomationWindowPattern,
    UIA_ButtonControlTypeId, UIA_CheckBoxControlTypeId, UIA_ComboBoxControlTypeId, UIA_DataItemControlTypeId,
    UIA_DocumentControlTypeId, UIA_EditControlTypeId, UIA_ExpandCollapsePatternId, UIA_HyperlinkControlTypeId,
    UIA_ImageControlTypeId, UIA_InvokePatternId, UIA_LegacyIAccessiblePatternId, UIA_ListItemControlTypeId,
    UIA_MenuItemControlTypeId, UIA_RadioButtonControlTypeId, UIA_SelectionItemPatternId, UIA_SliderControlTypeId,
    UIA_SpinnerControlTypeId, UIA_SplitButtonControlTypeId, UIA_TabItemControlTypeId, UIA_TextControlTypeId,
    UIA_TextPatternId, UIA_TogglePatternId, UIA_TreeItemControlTypeId, UIA_ValuePatternId,
    UIA_WindowControlTypeId, UIA_WindowPatternId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::MapVirtualKeyW;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, GetClassNameW, PostMessageW, WM_CHAR, WM_CLOSE, WM_KEYDOWN, WM_KEYUP,
};

use crate::win32::{cursor_position, ensure_dpi_aware, list_visible_windows, window_info};

const MAX_NODES: usize = 1200;
const MAX_DEPTH: usize = 32;
const MAX_VALUE_CHARS: usize = 2000;

struct LiveNode {
    info: UiaElement,
    control_type: i32,
    elem: IUIAutomationElement,
}

fn role_for_control(ct: i32) -> &'static str {
    if ct == UIA_ButtonControlTypeId.0 as i32 || ct == UIA_SplitButtonControlTypeId.0 as i32 {
        "button"
    } else if ct == UIA_EditControlTypeId.0 as i32 {
        "field"
    } else if ct == UIA_DocumentControlTypeId.0 as i32 {
        "document"
    } else if ct == UIA_CheckBoxControlTypeId.0 as i32 {
        "checkbox"
    } else if ct == UIA_RadioButtonControlTypeId.0 as i32 {
        "radio"
    } else if ct == UIA_ComboBoxControlTypeId.0 as i32 {
        "combobox"
    } else if ct == UIA_HyperlinkControlTypeId.0 as i32 {
        "link"
    } else if ct == UIA_TabItemControlTypeId.0 as i32 {
        "tab"
    } else if ct == UIA_MenuItemControlTypeId.0 as i32 {
        "menuitem"
    } else if ct == UIA_ListItemControlTypeId.0 as i32 || ct == UIA_TreeItemControlTypeId.0 as i32 {
        "row"
    } else if ct == UIA_DataItemControlTypeId.0 as i32 {
        "cell"
    } else if ct == UIA_SliderControlTypeId.0 as i32 || ct == UIA_SpinnerControlTypeId.0 as i32 {
        "slider"
    } else if ct == UIA_TextControlTypeId.0 as i32 {
        "text"
    } else if ct == UIA_ImageControlTypeId.0 as i32 {
        "image"
    } else if ct == UIA_WindowControlTypeId.0 as i32 {
        "window"
    } else {
        "group"
    }
}

fn is_text_control(ct: i32) -> bool {
    ct == UIA_EditControlTypeId.0 as i32
        || ct == UIA_DocumentControlTypeId.0 as i32
        || ct == UIA_ComboBoxControlTypeId.0 as i32
}

fn is_actionable(ct: i32) -> bool {
    ct == UIA_ButtonControlTypeId.0 as i32
        || ct == UIA_SplitButtonControlTypeId.0 as i32
        || ct == UIA_EditControlTypeId.0 as i32
        || ct == UIA_DocumentControlTypeId.0 as i32
        || ct == UIA_CheckBoxControlTypeId.0 as i32
        || ct == UIA_RadioButtonControlTypeId.0 as i32
        || ct == UIA_ComboBoxControlTypeId.0 as i32
        || ct == UIA_HyperlinkControlTypeId.0 as i32
        || ct == UIA_TabItemControlTypeId.0 as i32
        || ct == UIA_MenuItemControlTypeId.0 as i32
        || ct == UIA_ListItemControlTypeId.0 as i32
        || ct == UIA_TreeItemControlTypeId.0 as i32
        || ct == UIA_DataItemControlTypeId.0 as i32
        || ct == UIA_SliderControlTypeId.0 as i32
        || ct == UIA_SpinnerControlTypeId.0 as i32
}

fn find_edit_child_hwnd(parent_hwnd: u64) -> Option<u64> {
    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        let found = unsafe { &mut *(lparam.0 as *mut Option<u64>) };
        let mut buf = [0u16; 128];
        let n = unsafe { GetClassNameW(hwnd, &mut buf) };
        if n > 0 {
            let cls = String::from_utf16_lossy(&buf[..n as usize]).to_lowercase();
            if cls == "richeditd2dpt" || cls == "edit" || cls.contains("richedit") {
                *found = Some(hwnd.0 as usize as u64);
                return windows::core::BOOL(0);
            }
        }
        windows::core::BOOL(1)
    }
    let mut found: Option<u64> = None;
    let _ = unsafe {
        EnumChildWindows(
            Some(HWND(parent_hwnd as usize as *mut _)),
            Some(cb),
            LPARAM(&mut found as *mut _ as isize),
        )
    };
    found
}

fn vk_for_key(key: &str) -> Option<u16> {
    let low = key.to_lowercase();
    if low.len() == 1 {
        let b = low.as_bytes()[0];
        if b.is_ascii_lowercase() {
            return Some(b.to_ascii_uppercase() as u16);
        }
        if b.is_ascii_digit() {
            return Some(b as u16);
        }
    }
    match low.as_str() {
        "return" => Some(0x0D),
        "tab" => Some(0x09),
        "space" => Some(0x20),
        "delete" => Some(0x08),
        "forwarddelete" => Some(0x2E),
        "escape" => Some(0x1B),
        "left" => Some(0x25),
        "up" => Some(0x26),
        "right" => Some(0x27),
        "down" => Some(0x28),
        "home" => Some(0x24),
        "end" => Some(0x23),
        "pageup" => Some(0x21),
        "pagedown" => Some(0x22),
        _ => None,
    }
}

fn is_modifier(key: &str) -> bool {
    matches!(
        key.to_lowercase().as_str(),
        "cmd" | "win" | "rightcmd" | "shift" | "rightshift" | "control" | "ctrl" | "rightcontrol" | "option" | "alt" | "rightoption" | "fn"
    )
}

pub struct WindowsUiaBackground {
    uia: IUIAutomation,
    bound: Option<WindowInfo>,
    nodes: Vec<LiveNode>,
    table_seq: u64,
}

// COM MTA allows using IUIAutomation across threads once initialized on MTA.
unsafe impl Send for WindowsUiaBackground {}

impl WindowsUiaBackground {
    pub fn new() -> Result<Self, PlatformError> {
        ensure_dpi_aware();
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let uia: IUIAutomation = unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }
            .map_err(|e| PlatformError::Accessibility(format!("CoCreateInstance(CUIAutomation): {e}")))?;
        Ok(Self {
            uia,
            bound: None,
            nodes: Vec::new(),
            table_seq: 0,
        })
    }

    fn verify_bound(&self, policy: &ExclusionPolicy) -> Result<WindowInfo, PlatformError> {
        let cur = self
            .bound
            .as_ref()
            .ok_or_else(|| PlatformError::TargetNotFound("no target window bound".into()))?;
        let fresh = window_info(HWND(cur.hwnd as usize as *mut _))
            .ok_or_else(|| PlatformError::TargetNotFound(format!("bound window 0x{:x} closed", cur.hwnd)))?;
        policy.check_window(&fresh, &fresh.process_name)?;
        Ok(fresh)
    }

    fn read_elem_text(elem: &IUIAutomationElement, is_password: bool) -> Option<String> {
        if is_password {
            return None;
        }
        if let Ok(vp) = unsafe { elem.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) } {
            if let Ok(val) = unsafe { vp.CurrentValue() } {
                return Some(val.to_string().chars().take(MAX_VALUE_CHARS).collect());
            }
        }
        if let Ok(tp) = unsafe { elem.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) } {
            if let Ok(range) = unsafe { tp.DocumentRange() } {
                if let Ok(txt) = unsafe { range.GetText(MAX_VALUE_CHARS as i32) } {
                    return Some(txt.to_string());
                }
            }
        }
        None
    }

    fn walk_window(&mut self, hwnd: u64, frame: Option<&Frame>) -> Result<(), PlatformError> {
        self.nodes.clear();
        let root = unsafe { self.uia.ElementFromHandle(HWND(hwnd as usize as *mut _)) }
            .map_err(|e| PlatformError::Accessibility(format!("ElementFromHandle(0x{hwnd:x}): {e}")))?;
        let walker = unsafe { self.uia.ControlViewWalker() }
            .map_err(|e| PlatformError::Accessibility(format!("ControlViewWalker: {e}")))?;

        let mut raw_nodes: Vec<LiveNode> = Vec::new();

        fn visit(
            walker: &windows::Win32::UI::Accessibility::IUIAutomationTreeWalker,
            elem: IUIAutomationElement,
            depth: usize,
            under_password: bool,
            frame: Option<&Frame>,
            out: &mut Vec<LiveNode>,
        ) {
            if out.len() >= MAX_NODES || depth > MAX_DEPTH {
                return;
            }
            let ct = unsafe { elem.CurrentControlType() }.map(|c| c.0 as i32).unwrap_or(0);
            let is_pw = under_password || unsafe { elem.CurrentIsPassword() }.map(|b| b.as_bool()).unwrap_or(true);
            let enabled = unsafe { elem.CurrentIsEnabled() }.map(|b| b.as_bool()).unwrap_or(true);
            let offscreen = unsafe { elem.CurrentIsOffscreen() }.map(|b| b.as_bool()).unwrap_or(false);
            let name = unsafe { elem.CurrentName() }.map(|s| s.to_string()).unwrap_or_default();
            let aid = unsafe { elem.CurrentAutomationId() }
                .map(|s| s.to_string())
                .ok()
                .filter(|s| !s.is_empty());
            let elem_hwnd = unsafe { elem.CurrentNativeWindowHandle() }
                .map(|h| h.0 as usize as u64)
                .unwrap_or(0);
            let r = unsafe { elem.CurrentBoundingRectangle() }.unwrap_or_default();

            let rect = if let Some(f) = frame {
                let dw = f.display.width.max(1.0);
                let dh = f.display.height.max(1.0);
                let sx = f.width as f64 / dw;
                let sy = f.height as f64 / dh;
                [
                    ((r.left as f64 - f.display.x) * sx).round() as i32,
                    ((r.top as f64 - f.display.y) * sy).round() as i32,
                    (((r.right - r.left) as f64) * sx).round().max(0.0) as i32,
                    (((r.bottom - r.top) as f64) * sy).round().max(0.0) as i32,
                ]
            } else {
                [r.left, r.top, (r.right - r.left).max(0), (r.bottom - r.top).max(0)]
            };

            let value = if !is_pw && is_text_control(ct) {
                WindowsUiaBackground::read_elem_text(&elem, false)
            } else {
                None
            };

            if !is_pw && !offscreen {
                out.push(LiveNode {
                    info: UiaElement {
                        n: 0,
                        role: role_for_control(ct).into(),
                        name,
                        automation_id: aid,
                        value,
                        enabled,
                        is_password: false,
                        rect,
                        hwnd: elem_hwnd,
                    },
                    control_type: ct,
                    elem: elem.clone(),
                });
            }

            if is_pw {
                return;
            }

            if let Ok(mut child) = unsafe { walker.GetFirstChildElement(&elem) } {
                loop {
                    if out.len() >= MAX_NODES {
                        break;
                    }
                    visit(walker, child.clone(), depth + 1, false, frame, out);
                    match unsafe { walker.GetNextSiblingElement(&child) } {
                        Ok(next) => child = next,
                        Err(_) => break,
                    }
                }
            }
        }

        visit(&walker, root, 0, false, frame, &mut raw_nodes);

        // Prioritize actionable controls first, then assign 1-based #N numbers.
        raw_nodes.sort_by_key(|n| (!is_actionable(n.control_type), !n.info.enabled));
        raw_nodes.truncate(150);
        for (i, node) in raw_nodes.iter_mut().enumerate() {
            node.info.n = (i + 1) as u32;
        }
        self.nodes = raw_nodes;
        Ok(())
    }

    fn post_wm_char(hwnd: u64, text: &str) -> Result<(), PlatformError> {
        let h = HWND(hwnd as usize as *mut _);
        for unit in text.encode_utf16() {
            unsafe { PostMessageW(Some(h), WM_CHAR, WPARAM(unit as usize), LPARAM(1)) }
                .map_err(|e| PlatformError::Accessibility(format!("PostMessageW(WM_CHAR): {e}")))?;
            std::thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    }

    fn invoke_node(node: &LiveNode) -> Result<&'static str, PlatformError> {
        if node.info.is_password {
            return Err(PlatformError::Accessibility(
                "secure text fields are never invoked".into(),
            ));
        }
        if let Ok(p) = unsafe { node.elem.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) } {
            if unsafe { p.Invoke() }.is_ok() {
                return Ok("uia-invoke");
            }
        }
        if let Ok(p) = unsafe { node.elem.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId) } {
            if unsafe { p.Toggle() }.is_ok() {
                return Ok("uia-toggle");
            }
        }
        if let Ok(p) = unsafe {
            node.elem
                .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
        } {
            if unsafe { p.Select() }.is_ok() {
                return Ok("uia-select");
            }
        }
        if let Ok(p) = unsafe {
            node.elem
                .GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
        } {
            if unsafe { p.Expand() }.is_ok() {
                return Ok("uia-expand");
            }
        }
        if let Ok(p) = unsafe {
            node.elem
                .GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId)
        } {
            if unsafe { p.DoDefaultAction() }.is_ok() {
                return Ok("uia-default-action");
            }
        }
        if is_text_control(node.control_type) {
            unsafe { node.elem.SetFocus() }
                .map_err(|e| PlatformError::Accessibility(format!("SetFocus: {e}")))?;
            return Ok("uia-focus");
        }
        Err(PlatformError::Accessibility(format!(
            "element {:?} ({}) supports no UIA invoke pattern",
            node.info.name, node.info.role
        )))
    }

    fn set_value_node(node: &LiveNode, text: &str, fallback_hwnd: u64) -> Result<&'static str, PlatformError> {
        if node.info.is_password {
            return Err(PlatformError::Accessibility(
                "secure text fields are never typed by element".into(),
            ));
        }
        // 1. Preferred: UIA ValuePattern::SetValue (appends to existing value if readable).
        if let Ok(vp) = unsafe { node.elem.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) } {
            let readonly = unsafe { vp.CurrentIsReadOnly() }.map(|b| b.as_bool()).unwrap_or(true);
            if !readonly {
                let existing = unsafe { vp.CurrentValue() }.map(|v| v.to_string()).unwrap_or_default();
                let combined = format!("{existing}{text}");
                if unsafe { vp.SetValue(&BSTR::from(combined.as_str())) }.is_ok() {
                    return Ok("uia-value");
                }
            }
        }
        // 2. Fallback for Win11 Notepad RichEditD2DPT Document control: post WM_CHAR to control HWND.
        //    Pointer NEVER moves and SendInput is NEVER called.
        let target_hwnd = if node.info.hwnd != 0 {
            node.info.hwnd
        } else if let Some(child) = find_edit_child_hwnd(fallback_hwnd) {
            child
        } else {
            fallback_hwnd
        };
        if target_hwnd != 0 {
            Self::post_wm_char(target_hwnd, text)?;
            return Ok("uia-wm-char");
        }
        Err(PlatformError::Accessibility(format!(
            "element {:?} supports neither ValuePattern nor target HWND",
            node.info.name
        )))
    }

    fn find_primary_text_idx(&self) -> Option<usize> {
        for pref in [
            UIA_DocumentControlTypeId.0 as i32,
            UIA_EditControlTypeId.0 as i32,
            UIA_ComboBoxControlTypeId.0 as i32,
        ] {
            if let Some((i, _)) = self
                .nodes
                .iter()
                .enumerate()
                .find(|(_, n)| n.control_type == pref && n.info.enabled && !n.info.is_password)
            {
                return Some(i);
            }
        }
        None
    }
}

impl BackgroundExecutor for WindowsUiaBackground {
    fn name(&self) -> &str {
        "windows-uia-background"
    }

    fn bind_target(&mut self, target_app: &str, policy: &ExclusionPolicy) -> Result<WindowInfo, PlatformError> {
        // Hard exclusion check BEFORE enumerating windows.
        policy.check_target("", "", "", target_app)?;
        let needle = target_app.trim().to_lowercase();
        let needle_stem = needle.strip_suffix(".exe").unwrap_or(&needle);
        let windows = list_visible_windows()?;
        for win in windows {
            let proc_low = win.process_name.to_lowercase();
            let proc_stem = proc_low.strip_suffix(".exe").unwrap_or(&proc_low);
            let title_low = win.title.to_lowercase();
            if proc_stem == needle_stem || proc_low == needle || title_low.contains(&needle) {
                policy.check_window(&win, target_app)?;
                self.bound = Some(win.clone());
                return Ok(win);
            }
        }
        Err(PlatformError::TargetNotFound(format!(
            "no visible window matching {target_app:?}"
        )))
    }

    fn inspect_elements(&mut self, frame: &Frame) -> Result<ElementTable, PlatformError> {
        let hwnd = self
            .bound
            .as_ref()
            .ok_or_else(|| PlatformError::TargetNotFound("no target window bound".into()))?
            .hwnd;
        self.walk_window(hwnd, Some(frame))?;
        self.table_seq += 1;
        Ok(ElementTable {
            table_id: format!("uia_{}", self.table_seq),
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
        let win = self.verify_bound(policy)?;
        let before_pos = cursor_position().ok();

        if self.nodes.is_empty() {
            self.walk_window(win.hwnd, frame)?;
        }

        let via: String = match cmd {
            Command::ElFocus { n } => {
                let node = self
                    .nodes
                    .iter()
                    .find(|x| x.info.n == *n)
                    .ok_or_else(|| PlatformError::Accessibility(format!("stale_target #{n}")))?;
                unsafe { node.elem.SetFocus() }
                    .map_err(|e| PlatformError::Accessibility(format!("SetFocus: {e}")))?;
                "uia-focus".into()
            }
            Command::ElPress { n } => {
                let node = self
                    .nodes
                    .iter()
                    .find(|x| x.info.n == *n)
                    .ok_or_else(|| PlatformError::Accessibility(format!("stale_target #{n}")))?;
                Self::invoke_node(node)?.into()
            }
            Command::ElType { n, text } => {
                let node = self
                    .nodes
                    .iter()
                    .find(|x| x.info.n == *n)
                    .ok_or_else(|| PlatformError::Accessibility(format!("stale_target #{n}")))?;
                Self::set_value_node(node, text, win.hwnd)?.into()
            }
            Command::Type { text } => {
                self.walk_window(win.hwnd, frame)?;
                let idx = self
                    .find_primary_text_idx()
                    .ok_or_else(|| PlatformError::Accessibility("no editable UIA control found in target".into()))?;
                Self::set_value_node(&self.nodes[idx], text, win.hwnd)?.into()
            }
            Command::Click { x, y, .. } | Command::Double { x, y } => {
                self.walk_window(win.hwnd, frame)?;
                let best = self
                    .nodes
                    .iter()
                    .filter(|n| {
                        let [ex, ey, ew, eh] = n.info.rect;
                        ew > 0 && eh > 0 && *x >= ex && *x <= ex + ew && *y >= ey && *y <= ey + eh
                    })
                    .min_by_key(|n| (n.info.rect[2] as i64) * (n.info.rect[3] as i64))
                    .ok_or_else(|| {
                        PlatformError::Accessibility("off_target_element: no UIA control at coordinates".into())
                    })?;
                Self::invoke_node(best)?.into()
            }
            Command::Press { keys } => {
                if keys.len() != 1 || is_modifier(&keys[0]) {
                    return Err(PlatformError::DriveDisabled(
                        "modifier shortcuts require Drive mode (which is OFF by default)".into(),
                    ));
                }
                let vk = vk_for_key(&keys[0])
                    .ok_or_else(|| PlatformError::Accessibility(format!("unsupported background key {:?}", keys[0])))?;
                let scan = unsafe { MapVirtualKeyW(vk as u32, windows::Win32::UI::Input::KeyboardAndMouse::MAPVK_VK_TO_VSC) } & 0xFF;
                let lp_down = (1u32 | (scan << 16)) as isize;
                let lp_up = (1u32 | (scan << 16) | (1 << 30) | (1 << 31)) as isize;
                let target_h = self
                    .find_primary_text_idx()
                    .and_then(|i| {
                        let h = self.nodes[i].info.hwnd;
                        if h != 0 { Some(h) } else { None }
                    })
                    .unwrap_or(win.hwnd);
                let h = HWND(target_h as usize as *mut _);
                let _ = unsafe { PostMessageW(Some(h), WM_KEYDOWN, WPARAM(vk as usize), LPARAM(lp_down)) };
                let _ = unsafe { PostMessageW(Some(h), WM_KEYUP, WPARAM(vk as usize), LPARAM(lp_up)) };
                "uia-wm-key".into()
            }
            Command::Wait { ms } => {
                std::thread::sleep(Duration::from_millis(*ms));
                "wait".into()
            }
            Command::Move { .. } => "noop-background".into(),
            Command::Open { target } => {
                policy.check_target("", "", "", target)?;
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

        let after_pos = cursor_position().ok();
        let pointer_moved = before_pos.is_some() && after_pos.is_some() && before_pos != after_pos;

        Ok(ExecOutcome {
            via,
            injected: true,
            pointer_moved,
            detail: cmd.raw(),
        })
    }

    fn read_primary_text(&mut self, policy: &ExclusionPolicy) -> Result<String, PlatformError> {
        let win = self.verify_bound(policy)?;
        self.walk_window(win.hwnd, None)?;
        let idx = self
            .find_primary_text_idx()
            .ok_or_else(|| PlatformError::Accessibility("no editable UIA control found for readback".into()))?;
        let text = Self::read_elem_text(&self.nodes[idx].elem, false).unwrap_or_default();
        Ok(text)
    }

    fn close_without_saving(&mut self, policy: &ExclusionPolicy) -> Result<String, PlatformError> {
        let win = self.verify_bound(policy)?;
        let root = unsafe { self.uia.ElementFromHandle(HWND(win.hwnd as usize as *mut _)) }
            .map_err(|e| PlatformError::Accessibility(format!("ElementFromHandle: {e}")))?;

        let mut via = if let Ok(wp) =
            unsafe { root.GetCurrentPatternAs::<IUIAutomationWindowPattern>(UIA_WindowPatternId) }
        {
            if unsafe { wp.Close() }.is_ok() {
                "uia-window-close".to_string()
            } else {
                let _ = unsafe { PostMessageW(Some(HWND(win.hwnd as usize as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0)) };
                "wm-close".to_string()
            }
        } else {
            let _ = unsafe { PostMessageW(Some(HWND(win.hwnd as usize as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0)) };
            "wm-close".to_string()
        };

        // Wait briefly for a save confirmation dialog and invoke "Don't save" / "저장 안 함" via UIA.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(150));
            if window_info(HWND(win.hwnd as usize as *mut _)).is_none() {
                break;
            }
            if self.walk_window(win.hwnd, None).is_ok() {
                if let Some(btn) = self.nodes.iter().find(|n| {
                    (n.control_type == UIA_ButtonControlTypeId.0 as i32
                        || n.control_type == UIA_SplitButtonControlTypeId.0 as i32)
                        && n.info.enabled
                        && {
                            let low = n.info.name.to_lowercase();
                            low.contains("don't save")
                                || low.contains("dont save")
                                || low.contains("저장 안 함")
                                || low.contains("저장안함")
                                || low.contains("discard")
                        }
                }) {
                    if Self::invoke_node(btn).is_ok() {
                        via.push_str("+uia-dont-save");
                        std::thread::sleep(Duration::from_millis(200));
                        break;
                    }
                }
            }
        }
        Ok(via)
    }
}
