//! Esc-twice kill switch (two Esc presses within 1 second stop everything).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug)]
struct Inner {
    stopped: bool,
    reason: Option<String>,
    last_escape: Option<Instant>,
    window: Duration,
}

#[derive(Debug, Clone)]
pub struct KillSwitch {
    inner: Arc<Mutex<Inner>>,
}

impl Default for KillSwitch {
    fn default() -> Self {
        Self::new(Duration::from_secs(1))
    }
}

impl KillSwitch {
    pub fn new(window: Duration) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                stopped: false,
                reason: None,
                last_escape: None,
                window,
            })),
        }
    }

    pub fn is_stopped(&self) -> bool {
        self.inner.lock().unwrap().stopped
    }

    pub fn reason(&self) -> Option<String> {
        self.inner.lock().unwrap().reason.clone()
    }

    pub fn trigger(&self, reason: impl Into<String>) -> bool {
        let mut g = self.inner.lock().unwrap();
        if g.stopped {
            return false;
        }
        g.stopped = true;
        g.reason = Some(reason.into());
        true
    }

    pub fn reset(&self) {
        let mut g = self.inner.lock().unwrap();
        g.stopped = false;
        g.reason = None;
        g.last_escape = None;
    }

    /// Record an Esc key-down at `now`. Returns `true` on the second Esc within the window.
    pub fn on_escape_at(&self, now: Instant) -> bool {
        let mut g = self.inner.lock().unwrap();
        if g.stopped {
            return false;
        }
        if let Some(prev) = g.last_escape {
            if now.saturating_duration_since(prev) <= g.window {
                g.stopped = true;
                g.reason = Some("Esc pressed twice".into());
                return true;
            }
        }
        g.last_escape = Some(now);
        false
    }

    pub fn on_escape(&self) -> bool {
        self.on_escape_at(Instant::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn esc_twice_within_window_triggers_stop() {
        let ks = KillSwitch::new(Duration::from_secs(1));
        let t0 = Instant::now();
        assert!(!ks.on_escape_at(t0));
        assert!(!ks.is_stopped());
        assert!(ks.on_escape_at(t0 + Duration::from_millis(450)));
        assert!(ks.is_stopped());
        assert_eq!(ks.reason().as_deref(), Some("Esc pressed twice"));
    }

    #[test]
    fn esc_outside_window_does_not_trigger() {
        let ks = KillSwitch::new(Duration::from_secs(1));
        let t0 = Instant::now();
        assert!(!ks.on_escape_at(t0));
        assert!(!ks.on_escape_at(t0 + Duration::from_millis(1500)));
        assert!(!ks.is_stopped());
    }
}
