//! Hard target and capture exclusions enforced across all backends, gate, CLI, and MCP.
//!
//! Rules:
//! 1. KakaoTalk: unconditionally refused as a target and always masked out of capture.
//! 2. UnrealEditor: refused while `ue-editor.lock` exists.
//! 3. Aside / Chrome: refused unless an explicit allow flag (`allow_browser`) is passed.
//! 4. Password managers: excluded from targets and always masked out of capture.

use std::path::{Path, PathBuf};

use regex::Regex;
use std::sync::OnceLock;

use crate::platform::{PlatformError, WindowInfo};

pub const DEFAULT_UE_LOCK_FILENAME: &str = "ue-editor.lock";

const KAKAOTALK_PROCESSES: &[&str] = &["kakaotalk", "kakaotalkupdate"];
const KAKAOTALK_CLASS_PREFIXES: &[&str] = &["eva_window", "eva_vh_", "kakaotalk"];
const UNREAL_PROCESSES: &[&str] = &[
    "unrealeditor",
    "ue4editor",
    "ue5editor",
    "unrealfrontend",
    "unrealinsights",
    "unrealversionselector",
];
const ASIDE_CHROME_PROCESSES: &[&str] = &["aside", "aside-daemon", "chrome"];
const PASSWORD_MANAGER_PROCESSES: &[&str] = &[
    "1password",
    "1password-browser-support",
    "bitwarden",
    "keepass",
    "keepassxc",
    "lastpass",
    "dashlane",
    "enpass",
    "roboform",
    "nordpass",
    "protonpass",
    "authy",
    "credentialuibroker",
];

fn pw_title_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:1password|bitwarden|keepassxc?|lastpass|dashlane|enpass|roboform|nordpass|proton\s*pass)\b|credential\s+dialog|windows\s+security",
        )
        .expect("valid regex")
    })
}

fn stem(name: &str) -> String {
    let base = name
        .trim()
        .to_lowercase()
        .replace('\\', "/");
    let leaf = base.rsplit('/').next().unwrap_or("");
    let mut s = leaf.to_string();
    for ext in [".exe", ".app", ".lnk", ".bat", ".cmd"] {
        if let Some(stripped) = s.strip_suffix(ext) {
            s = stripped.to_string();
            break;
        }
    }
    s.trim().to_string()
}

pub fn is_kakaotalk(process_name: &str, title: &str, class_name: &str, app_name: &str) -> bool {
    for cand in [process_name, app_name] {
        let s = stem(cand);
        if KAKAOTALK_PROCESSES.contains(&s.as_str()) || s.contains("kakaotalk") || s.contains("카카오톡") {
            return true;
        }
    }
    let cls = class_name.trim().to_lowercase();
    if KAKAOTALK_CLASS_PREFIXES.iter().any(|p| cls.starts_with(p)) {
        return true;
    }
    for text in [title, app_name] {
        let low = text.to_lowercase();
        if low.contains("kakaotalk") || low.contains("카카오톡") {
            return true;
        }
    }
    false
}

pub fn is_unreal_editor(process_name: &str, title: &str, class_name: &str, app_name: &str) -> bool {
    for cand in [process_name, app_name] {
        let s = stem(cand);
        if UNREAL_PROCESSES.contains(&s.as_str()) || s.starts_with("unrealeditor") {
            return true;
        }
    }
    for text in [title, app_name, class_name] {
        let low = text.to_lowercase();
        if low.contains("unreal editor") || low.contains("unrealeditor") {
            return true;
        }
    }
    false
}

pub fn is_aside_or_chrome(process_name: &str, title: &str, _class_name: &str, app_name: &str) -> bool {
    for cand in [process_name, app_name] {
        let s = stem(cand);
        if ASIDE_CHROME_PROCESSES.contains(&s.as_str()) {
            return true;
        }
    }
    for (idx, text) in [title, app_name].into_iter().enumerate() {
        let low = text.trim().to_lowercase();
        if low.is_empty() {
            continue;
        }
        if low == "aside" || low == "chrome" || low == "google chrome" {
            return true;
        }
        if low.contains("google chrome") || low.ends_with(" - aside") || low.ends_with(" - chrome") {
            return true;
        }
        // App name passed to `open` or `--target-app`
        if idx == 1 && (low.contains("aside") || low.contains("chrome")) {
            return true;
        }
    }
    false
}

pub fn is_password_manager(process_name: &str, title: &str, class_name: &str, app_name: &str) -> bool {
    for cand in [process_name, app_name] {
        let s = stem(cand);
        if PASSWORD_MANAGER_PROCESSES.contains(&s.as_str()) {
            return true;
        }
    }
    for text in [title, app_name, class_name] {
        if !text.is_empty() && pw_title_re().is_match(text) {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone)]
pub struct ExclusionPolicy {
    pub allow_browser: bool,
    pub ue_lock_paths: Vec<PathBuf>,
    pub extra_capture_excludes: Vec<String>,
}

impl ExclusionPolicy {
    pub fn from_env(allow_browser: bool, extra_capture_excludes: Vec<String>) -> Self {
        let env_allow = std::env::var("SKYFALL_ALLOW_BROWSER")
            .or_else(|_| std::env::var("FREEFALL_ALLOW_BROWSER"))
            .map(|v| matches!(v.trim().to_lowercase().as_str(), "1" | "true" | "yes"))
            .unwrap_or(false);
        let ue_paths = resolve_ue_lock_paths();
        Self {
            allow_browser: allow_browser || env_allow,
            ue_lock_paths: ue_paths,
            extra_capture_excludes,
        }
    }

    pub fn active_ue_lock(&self) -> Option<&Path> {
        self.ue_lock_paths.iter().map(|p| p.as_path()).find(|p| p.exists())
    }

    pub fn check_target(
        &self,
        process_name: &str,
        title: &str,
        class_name: &str,
        app_name: &str,
    ) -> Result<(), PlatformError> {
        if is_kakaotalk(process_name, title, class_name, app_name) {
            return Err(PlatformError::Excluded {
                rule: "kakaotalk".into(),
                reason: "KakaoTalk is unconditionally excluded from UI automation".into(),
            });
        }
        if is_password_manager(process_name, title, class_name, app_name) {
            return Err(PlatformError::Excluded {
                rule: "password_manager".into(),
                reason: "Password managers and credential dialogs are excluded from UI automation".into(),
            });
        }
        if is_unreal_editor(process_name, title, class_name, app_name) {
            if let Some(lock) = self.active_ue_lock() {
                return Err(PlatformError::Excluded {
                    rule: "unreal_editor_lock".into(),
                    reason: format!("UnrealEditor is refused while {} exists", lock.display()),
                });
            }
        }
        if is_aside_or_chrome(process_name, title, class_name, app_name) && !self.allow_browser {
            return Err(PlatformError::Excluded {
                rule: "aside_chrome".into(),
                reason: "Aside/Chrome windows are refused without explicit allow flag (--allow-browser / allow_browser=true)".into(),
            });
        }
        Ok(())
    }

    pub fn check_window(&self, win: &WindowInfo, app_name: &str) -> Result<(), PlatformError> {
        self.check_target(&win.process_name, &win.title, &win.class_name, app_name)
    }
}

pub fn resolve_ue_lock_paths() -> Vec<PathBuf> {
    if let Ok(raw) = std::env::var("SKYFALL_UE_LOCK_PATH").or_else(|_| std::env::var("FREEFALL_UE_LOCK_PATH")) {
        let sep = if cfg!(windows) { ';' } else { ':' };
        let parsed: Vec<PathBuf> = raw
            .split(sep)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .collect();
        if !parsed.is_empty() {
            return parsed;
        }
    }
    if let Some(home) = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
    {
        return vec![home.join(".config").join("skyfall").join(DEFAULT_UE_LOCK_FILENAME)];
    }
    Vec::new()
}

pub fn should_mask_in_capture(win: &WindowInfo, extra_excludes: &[String]) -> bool {
    if is_kakaotalk(&win.process_name, &win.title, &win.class_name, "") {
        return true;
    }
    if is_password_manager(&win.process_name, &win.title, &win.class_name, "") {
        return true;
    }
    let p_low = win.process_name.to_lowercase();
    let p_stem = stem(&win.process_name);
    let t_low = win.title.to_lowercase();
    let c_low = win.class_name.to_lowercase();
    for raw in extra_excludes {
        let needle = raw.trim().to_lowercase();
        if needle.is_empty() {
            continue;
        }
        let n_stem = stem(&needle);
        if needle == p_low || n_stem == p_stem || p_low.contains(&needle) || t_low.contains(&needle) || c_low.contains(&needle) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_win(proc_name: &str, title: &str, class_name: &str) -> WindowInfo {
        WindowInfo {
            hwnd: 1,
            pid: 100,
            process_name: proc_name.into(),
            process_path: format!("C:\\App\\{proc_name}"),
            title: title.into(),
            class_name: class_name.into(),
            rect: [0, 0, 100, 100],
            visible: true,
            minimized: false,
            cloaked: false,
        }
    }

    #[test]
    fn kakaotalk_always_refused_even_with_allow_browser() {
        let pol = ExclusionPolicy {
            allow_browser: true,
            ue_lock_paths: vec![],
            extra_capture_excludes: vec![],
        };
        for (p, t, c, a) in [
            ("KakaoTalk.exe", "", "", ""),
            ("", "카카오톡", "", ""),
            ("", "", "EVA_Window_Dblclk", ""),
            ("", "", "", "KakaoTalk"),
        ] {
            let err = pol.check_target(p, t, c, a).unwrap_err();
            assert!(matches!(err, PlatformError::Excluded { ref rule, .. } if rule == "kakaotalk"));
        }
        assert!(should_mask_in_capture(&mk_win("KakaoTalk.exe", "카카오톡", "EVA_Window_Dblclk"), &[]));
    }

    #[test]
    fn unreal_editor_blocked_only_when_lock_exists() {
        let dir = std::env::temp_dir().join(format!("skyfall-ue-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let lock = dir.join("ue-editor.lock");
        let pol = ExclusionPolicy {
            allow_browser: false,
            ue_lock_paths: vec![lock.clone()],
            extra_capture_excludes: vec![],
        };
        assert!(pol.check_target("UnrealEditor.exe", "Game - Unreal Editor", "", "").is_ok());

        std::fs::write(&lock, "locked").unwrap();
        let err = pol.check_target("UnrealEditor.exe", "Game - Unreal Editor", "", "").unwrap_err();
        assert!(matches!(err, PlatformError::Excluded { ref rule, .. } if rule == "unreal_editor_lock"));

        std::fs::remove_file(&lock).unwrap();
        assert!(pol.check_target("UnrealEditor.exe", "Game - Unreal Editor", "", "").is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn aside_and_chrome_require_explicit_allow_flag() {
        let blocked = ExclusionPolicy {
            allow_browser: false,
            ue_lock_paths: vec![],
            extra_capture_excludes: vec![],
        };
        let allowed = ExclusionPolicy {
            allow_browser: true,
            ue_lock_paths: vec![],
            extra_capture_excludes: vec![],
        };
        for (p, t, a) in [
            ("Aside.exe", "New Tab - Aside", ""),
            ("chrome.exe", "Docs - Google Chrome", ""),
            ("", "", "Aside"),
            ("", "", "Google Chrome"),
        ] {
            let err = blocked.check_target(p, t, "", a).unwrap_err();
            assert!(matches!(err, PlatformError::Excluded { ref rule, .. } if rule == "aside_chrome"));
            assert!(allowed.check_target(p, t, "", a).is_ok());
        }
    }

    #[test]
    fn password_managers_excluded_and_masked() {
        let pol = ExclusionPolicy {
            allow_browser: true,
            ue_lock_paths: vec![],
            extra_capture_excludes: vec![],
        };
        for proc_name in ["1Password.exe", "Bitwarden.exe", "KeePassXC.exe", "CredentialUIBroker.exe"] {
            let err = pol.check_target(proc_name, "", "", "").unwrap_err();
            assert!(matches!(err, PlatformError::Excluded { ref rule, .. } if rule == "password_manager"));
            assert!(should_mask_in_capture(&mk_win(proc_name, "", ""), &[]));
        }
        assert!(!should_mask_in_capture(&mk_win("Notepad.exe", "Untitled - Notepad", "Notepad"), &[]));
    }
}
