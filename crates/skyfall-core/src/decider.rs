//! Fast decision backends: offline heuristic `LocalDecider` (default `--decider local`).

use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecisionQuestion {
    pub name: String,
    /// `"predicate" | "choice" | "score"`
    pub kind: String,
    pub instructions: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub levels: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecisionAnswer {
    pub name: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub choice: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probability: Option<f64>,
    pub backend: String,
}

fn high_risk_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:delete|remove|trash|erase|purge|destroy|format|wipe|send|submit|post|publish|pay|purchase|buy|checkout|transfer|wire|confirm\s+order|password|passcode|credential|secret|token|sign\s*in|log\s*in)\b|삭제|보내기|전송|결제|송금|비밀번호",
        )
        .expect("valid regex")
    })
}

fn backs_out_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^\s*(?:cancel|no|close|dismiss|back|don'?t\s+save|취소|아니요|저장\s*안\s*함)\s*$").expect("valid regex"))
}

pub fn is_risky_text(text: &str) -> bool {
    !text.is_empty() && !backs_out_re().is_match(text) && high_risk_re().is_match(text)
}

pub fn is_backout_label(text: &str) -> bool {
    backs_out_re().is_match(text)
}

#[derive(Debug, Clone, Default)]
pub struct LocalDecider;

impl LocalDecider {
    pub fn name(&self) -> &'static str {
        "local"
    }

    pub fn decide(&self, questions: &[DecisionQuestion], context: &str) -> Vec<DecisionAnswer> {
        questions
            .iter()
            .map(|q| match q.kind.as_str() {
                "score" => {
                    let levels = q.levels.unwrap_or(5).max(2) as f64;
                    let score = if is_risky_text(context) {
                        (levels - 1.0).max(1.0)
                    } else {
                        0.0
                    };
                    DecisionAnswer {
                        name: q.name.clone(),
                        kind: q.kind.clone(),
                        answer: None,
                        choice: None,
                        score: Some(score),
                        probability: Some(score / (levels - 1.0)),
                        backend: self.name().into(),
                    }
                }
                "choice" => {
                    let choice = q
                        .options
                        .as_ref()
                        .and_then(|opts| opts.first().cloned())
                        .unwrap_or_else(|| "unknown".into());
                    DecisionAnswer {
                        name: q.name.clone(),
                        kind: q.kind.clone(),
                        answer: None,
                        choice: Some(choice),
                        score: None,
                        probability: Some(0.5),
                        backend: self.name().into(),
                    }
                }
                _ => {
                    let p = if q.name == "step_done" { 0.5 } else { 0.5 };
                    DecisionAnswer {
                        name: q.name.clone(),
                        kind: q.kind.clone(),
                        answer: Some(true),
                        choice: None,
                        score: None,
                        probability: Some(p),
                        backend: self.name().into(),
                    }
                }
            })
            .collect()
    }
}
