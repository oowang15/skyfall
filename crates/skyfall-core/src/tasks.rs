//! Thread-safe task list tracking queued, active, done, and stopped tasks.

use std::sync::{Arc, Mutex};

use chrono::Utc;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskRecord {
    pub id: u64,
    pub title: String,
    pub status: String, // queued | active | done | stopped | error
    pub mode: String,
    pub created_at: String,
    pub updated_at: String,
    pub notes: Vec<String>,
}

#[derive(Debug, Default)]
struct Inner {
    next_id: u64,
    tasks: Vec<TaskRecord>,
}

#[derive(Debug, Clone, Default)]
pub struct TaskStore {
    inner: Arc<Mutex<Inner>>,
}

impl TaskStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&self, title: impl Into<String>, mode: impl Into<String>, activate: bool) -> TaskRecord {
        let mut g = self.inner.lock().unwrap();
        g.next_id += 1;
        let now = Utc::now().to_rfc3339();
        if activate {
            for t in &mut g.tasks {
                if t.status == "active" {
                    t.status = "queued".into();
                    t.updated_at = now.clone();
                }
            }
        }
        let rec = TaskRecord {
            id: g.next_id,
            title: title.into(),
            status: if activate { "active".into() } else { "queued".into() },
            mode: mode.into(),
            created_at: now.clone(),
            updated_at: now,
            notes: Vec::new(),
        };
        g.tasks.push(rec.clone());
        rec
    }

    pub fn get(&self, id: u64) -> Option<TaskRecord> {
        self.inner.lock().unwrap().tasks.iter().find(|t| t.id == id).cloned()
    }

    pub fn list(&self) -> Vec<TaskRecord> {
        self.inner.lock().unwrap().tasks.clone()
    }

    pub fn note(&self, id: u64, text: impl Into<String>) {
        let mut g = self.inner.lock().unwrap();
        if let Some(t) = g.tasks.iter_mut().find(|t| t.id == id) {
            t.notes.push(text.into());
            t.updated_at = Utc::now().to_rfc3339();
        }
    }

    pub fn set_status(&self, id: u64, status: impl Into<String>) {
        let mut g = self.inner.lock().unwrap();
        if let Some(t) = g.tasks.iter_mut().find(|t| t.id == id) {
            t.status = status.into();
            t.updated_at = Utc::now().to_rfc3339();
        }
    }
}
