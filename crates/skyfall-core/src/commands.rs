//! Command-line protocol parser matching Freefall's streaming one-command-per-line grammar.

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const MAX_TYPE_CHARS: usize = 2000;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ParseError {
    #[error("empty or comment line")]
    Empty,
    #[error("unknown command verb: {0}")]
    UnknownVerb(String),
    #[error("invalid arguments for {0}: {1}")]
    BadArgs(String, String),
    #[error("unterminated string literal")]
    UnterminatedString,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Command {
    Move { x: i32, y: i32 },
    Click { x: i32, y: i32, button: MouseButton, count: u8 },
    Double { x: i32, y: i32 },
    Drag { x1: i32, y1: i32, x2: i32, y2: i32 },
    Scroll { x: i32, y: i32, dx: i32, dy: i32 },
    Type { text: String },
    Press { keys: Vec<String> },
    Hold { key: String, button: Option<MouseButton> },
    Release { key: String },
    Wait { ms: u64 },
    Inspect { x: i32, y: i32, w: i32, h: i32 },
    Say { text: String },
    Done { summary: String },
    Note { text: String },
    TaskAdd { title: String },
    TaskActivate { id: u64 },
    TaskDone { id: u64 },
    Open { target: String },
    ElPress { n: u32 },
    ElFocus { n: u32 },
    ElType { n: u32, text: String },
}

impl Command {
    pub fn raw(&self) -> String {
        match self {
            Command::Move { x, y } => format!("move {x} {y}"),
            Command::Click { x, y, button, count } => {
                let b = match button {
                    MouseButton::Left => "left",
                    MouseButton::Right => "right",
                    MouseButton::Middle => "middle",
                };
                if *count > 1 {
                    format!("click {x} {y} {b} x{count}")
                } else {
                    format!("click {x} {y} {b}")
                }
            }
            Command::Double { x, y } => format!("double {x} {y}"),
            Command::Drag { x1, y1, x2, y2 } => format!("drag {x1} {y1} {x2} {y2}"),
            Command::Scroll { x, y, dx, dy } => format!("scroll {x} {y} {dx} {dy}"),
            Command::Type { text } => format!("type {}", quote(text)),
            Command::Press { keys } => format!("press {}", keys.join("+")),
            Command::Hold { key, button } => match button {
                Some(MouseButton::Left) => "hold mouse left".into(),
                Some(MouseButton::Right) => "hold mouse right".into(),
                Some(MouseButton::Middle) => "hold mouse middle".into(),
                None => format!("hold {key}"),
            },
            Command::Release { key } => format!("release {key}"),
            Command::Wait { ms } => format!("wait {ms}"),
            Command::Inspect { x, y, w, h } => format!("inspect {x} {y} {w} {h}"),
            Command::Say { text } => format!("say {}", quote(text)),
            Command::Done { summary } => format!("done {}", quote(summary)),
            Command::Note { text } => format!("note {}", quote(text)),
            Command::TaskAdd { title } => format!("task add {}", quote(title)),
            Command::TaskActivate { id } => format!("task activate {id}"),
            Command::TaskDone { id } => format!("task done {id}"),
            Command::Open { target } => format!("open {}", quote(target)),
            Command::ElPress { n } => format!("press #{n}"),
            Command::ElFocus { n } => format!("focus #{n}"),
            Command::ElType { n, text } => format!("type #{n} {}", quote(text)),
        }
    }

    pub fn is_mutating(&self) -> bool {
        matches!(
            self,
            Command::Click { .. }
                | Command::Double { .. }
                | Command::Drag { .. }
                | Command::Scroll { .. }
                | Command::Type { .. }
                | Command::Press { .. }
                | Command::Hold { .. }
                | Command::Release { .. }
                | Command::Open { .. }
                | Command::ElPress { .. }
                | Command::ElType { .. }
        )
    }
}

pub fn quote(s: &str) -> String {
    let escaped = s
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t");
    format!("\"{escaped}\"")
}

pub fn normalize_key(raw: &str, windows_keys: bool) -> String {
    let low = raw.trim().to_lowercase();
    match low.as_str() {
        "ctrl" | "ctl" | "control" => "control".into(),
        "rctrl" | "rightctrl" | "rightcontrol" => "rightcontrol".into(),
        "alt" | "opt" | "option" => "option".into(),
        "ralt" | "rightalt" | "rightoption" => "rightoption".into(),
        "win" | "windows" | "super" | "meta" | "command" | "cmd" => "cmd".into(),
        "rwin" | "rightwin" | "rightcmd" => "rightcmd".into(),
        "enter" | "return" | "ret" => "return".into(),
        "esc" | "escape" => "escape".into(),
        "bs" | "bksp" | "backspace" => "delete".into(),
        "del" | "delete" => {
            if windows_keys {
                "forwarddelete".into()
            } else {
                "delete".into()
            }
        }
        "forwarddelete" | "fwddelete" => "forwarddelete".into(),
        "pgup" | "pageup" => "pageup".into(),
        "pgdn" | "pagedown" => "pagedown".into(),
        "spc" | "spacebar" | "space" => "space".into(),
        other => other.into(),
    }
}

fn parse_quoted_str(s: &str) -> Result<(String, &str), ParseError> {
    let trimmed = s.trim_start();
    if let Some(rest) = trimmed.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.char_indices();
        while let Some((idx, ch)) = chars.next() {
            if ch == '\\' {
                if let Some((_, next)) = chars.next() {
                    match next {
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        other => {
                            out.push('\\');
                            out.push(other);
                        }
                    }
                } else {
                    return Err(ParseError::UnterminatedString);
                }
            } else if ch == '"' {
                return Ok((out, &rest[idx + 1..]));
            } else {
                out.push(ch);
            }
        }
        Err(ParseError::UnterminatedString)
    } else {
        Ok((trimmed.trim().to_string(), ""))
    }
}

fn parse_i32(tok: Option<&str>, verb: &str, name: &str) -> Result<i32, ParseError> {
    let raw = tok.ok_or_else(|| ParseError::BadArgs(verb.into(), format!("missing {name}")))?;
    raw.parse::<f64>()
        .map(|v| v.round() as i32)
        .map_err(|_| ParseError::BadArgs(verb.into(), format!("invalid {name}: {raw}")))
}

fn parse_el_id(tok: &str, verb: &str) -> Result<u32, ParseError> {
    let digits = tok
        .strip_prefix('#')
        .ok_or_else(|| ParseError::BadArgs(verb.into(), format!("expected #N, got {tok}")))?;
    let n: u32 = digits
        .parse()
        .map_err(|_| ParseError::BadArgs(verb.into(), format!("invalid element id {tok}")))?;
    if n == 0 {
        return Err(ParseError::BadArgs(verb.into(), "element id must be >= 1".into()));
    }
    Ok(n)
}

pub fn parse_line(raw: &str, windows_keys: bool) -> Result<Command, ParseError> {
    let line = raw.trim();
    if line.is_empty() || line.starts_with('#') || line.starts_with("//") || line.starts_with("```") {
        return Err(ParseError::Empty);
    }
    let (verb_raw, rest) = match line.split_once(char::is_whitespace) {
        Some((v, r)) => (v, r.trim()),
        None => (line, ""),
    };
    let verb = verb_raw.to_lowercase();
    match verb.as_str() {
        "move" => {
            let mut it = rest.split_whitespace();
            let x = parse_i32(it.next(), "move", "x")?;
            let y = parse_i32(it.next(), "move", "y")?;
            Ok(Command::Move { x, y })
        }
        "click" => {
            let mut it = rest.split_whitespace();
            let x = parse_i32(it.next(), "click", "x")?;
            let y = parse_i32(it.next(), "click", "y")?;
            let mut button = MouseButton::Left;
            let mut count = 1u8;
            for tok in it {
                match tok.to_lowercase().as_str() {
                    "left" => button = MouseButton::Left,
                    "right" => button = MouseButton::Right,
                    "middle" => button = MouseButton::Middle,
                    s if s.starts_with('x') => {
                        count = s[1..]
                            .parse::<u8>()
                            .map_err(|_| ParseError::BadArgs("click".into(), format!("invalid count {tok}")))?
                            .clamp(1, 5);
                    }
                    other => return Err(ParseError::BadArgs("click".into(), format!("unexpected token {other}"))),
                }
            }
            Ok(Command::Click { x, y, button, count })
        }
        "double" => {
            let mut it = rest.split_whitespace();
            let x = parse_i32(it.next(), "double", "x")?;
            let y = parse_i32(it.next(), "double", "y")?;
            Ok(Command::Double { x, y })
        }
        "drag" => {
            let mut it = rest.split_whitespace();
            let x1 = parse_i32(it.next(), "drag", "x1")?;
            let y1 = parse_i32(it.next(), "drag", "y1")?;
            let x2 = parse_i32(it.next(), "drag", "x2")?;
            let y2 = parse_i32(it.next(), "drag", "y2")?;
            Ok(Command::Drag { x1, y1, x2, y2 })
        }
        "scroll" => {
            let mut it = rest.split_whitespace();
            let x = parse_i32(it.next(), "scroll", "x")?;
            let y = parse_i32(it.next(), "scroll", "y")?;
            let dx = parse_i32(it.next(), "scroll", "dx")?;
            let dy = parse_i32(it.next(), "scroll", "dy")?;
            Ok(Command::Scroll { x, y, dx, dy })
        }
        "type" => {
            if rest.starts_with('#') {
                let (el_tok, text_part) = rest
                    .split_once(char::is_whitespace)
                    .ok_or_else(|| ParseError::BadArgs("type".into(), "missing text after #N".into()))?;
                let n = parse_el_id(el_tok, "type")?;
                let (text, _) = parse_quoted_str(text_part)?;
                if text.chars().count() > MAX_TYPE_CHARS {
                    return Err(ParseError::BadArgs("type".into(), format!("exceeds {MAX_TYPE_CHARS} chars")));
                }
                Ok(Command::ElType { n, text })
            } else {
                let (text, _) = parse_quoted_str(rest)?;
                if text.is_empty() {
                    return Err(ParseError::BadArgs("type".into(), "empty text".into()));
                }
                if text.chars().count() > MAX_TYPE_CHARS {
                    return Err(ParseError::BadArgs("type".into(), format!("exceeds {MAX_TYPE_CHARS} chars")));
                }
                Ok(Command::Type { text })
            }
        }
        "press" => {
            if rest.starts_with('#') {
                let tok = rest.split_whitespace().next().unwrap_or("");
                let n = parse_el_id(tok, "press")?;
                return Ok(Command::ElPress { n });
            }
            let combo = rest
                .split_whitespace()
                .next()
                .ok_or_else(|| ParseError::BadArgs("press".into(), "missing key".into()))?;
            let keys: Vec<String> = combo
                .split('+')
                .filter(|k| !k.is_empty())
                .map(|k| normalize_key(k, windows_keys))
                .collect();
            if keys.is_empty() {
                return Err(ParseError::BadArgs("press".into(), "empty key combo".into()));
            }
            Ok(Command::Press { keys })
        }
        "focus" => {
            let tok = rest
                .split_whitespace()
                .next()
                .ok_or_else(|| ParseError::BadArgs("focus".into(), "missing #N".into()))?;
            let n = parse_el_id(tok, "focus")?;
            Ok(Command::ElFocus { n })
        }
        "hold" => {
            let mut it = rest.split_whitespace();
            let first = it
                .next()
                .ok_or_else(|| ParseError::BadArgs("hold".into(), "missing key or mouse".into()))?
                .to_lowercase();
            if first == "mouse" {
                let btn = match it.next().unwrap_or("left").to_lowercase().as_str() {
                    "left" => MouseButton::Left,
                    "right" => MouseButton::Right,
                    "middle" => MouseButton::Middle,
                    other => return Err(ParseError::BadArgs("hold".into(), format!("invalid button {other}"))),
                };
                Ok(Command::Hold {
                    key: "mouse".into(),
                    button: Some(btn),
                })
            } else {
                Ok(Command::Hold {
                    key: normalize_key(&first, windows_keys),
                    button: None,
                })
            }
        }
        "release" => {
            let first = rest
                .split_whitespace()
                .next()
                .ok_or_else(|| ParseError::BadArgs("release".into(), "missing key".into()))?;
            let key = if first.eq_ignore_ascii_case("all") {
                "all".into()
            } else if first.eq_ignore_ascii_case("mouse") {
                "mouse".into()
            } else {
                normalize_key(first, windows_keys)
            };
            Ok(Command::Release { key })
        }
        "wait" => {
            let ms: u64 = rest
                .split_whitespace()
                .next()
                .ok_or_else(|| ParseError::BadArgs("wait".into(), "missing ms".into()))?
                .parse()
                .map_err(|_| ParseError::BadArgs("wait".into(), format!("invalid ms: {rest}")))?;
            Ok(Command::Wait { ms: ms.min(30_000) })
        }
        "inspect" => {
            let mut it = rest.split_whitespace();
            let x = parse_i32(it.next(), "inspect", "x")?;
            let y = parse_i32(it.next(), "inspect", "y")?;
            let w = parse_i32(it.next(), "inspect", "w")?;
            let h = parse_i32(it.next(), "inspect", "h")?;
            Ok(Command::Inspect { x, y, w, h })
        }
        "say" => {
            let (text, _) = parse_quoted_str(rest)?;
            Ok(Command::Say { text })
        }
        "done" => {
            let (summary, _) = if rest.is_empty() {
                (String::new(), "")
            } else {
                parse_quoted_str(rest)?
            };
            Ok(Command::Done { summary })
        }
        "note" => {
            let (text, _) = parse_quoted_str(rest)?;
            Ok(Command::Note { text })
        }
        "open" => {
            let (target, _) = parse_quoted_str(rest)?;
            if target.is_empty() {
                return Err(ParseError::BadArgs("open".into(), "empty target".into()));
            }
            Ok(Command::Open { target })
        }
        "task" => {
            let (sub, tail) = rest
                .split_once(char::is_whitespace)
                .ok_or_else(|| ParseError::BadArgs("task".into(), "expected add|activate|done".into()))?;
            match sub.to_lowercase().as_str() {
                "add" => {
                    let (title, _) = parse_quoted_str(tail)?;
                    Ok(Command::TaskAdd { title })
                }
                "activate" => {
                    let id = tail
                        .trim()
                        .parse::<u64>()
                        .map_err(|_| ParseError::BadArgs("task activate".into(), tail.into()))?;
                    Ok(Command::TaskActivate { id })
                }
                "done" => {
                    let id = tail
                        .trim()
                        .parse::<u64>()
                        .map_err(|_| ParseError::BadArgs("task done".into(), tail.into()))?;
                    Ok(Command::TaskDone { id })
                }
                other => Err(ParseError::BadArgs("task".into(), format!("unknown subcommand {other}"))),
            }
        }
        _ => Err(ParseError::UnknownVerb(verb)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_coordinates_elements_and_keys() {
        assert_eq!(
            parse_line("click 412 230 right x2", true).unwrap(),
            Command::Click {
                x: 412,
                y: 230,
                button: MouseButton::Right,
                count: 2
            }
        );
        assert_eq!(
            parse_line("press ctrl+shift+delete", true).unwrap(),
            Command::Press {
                keys: vec!["control".into(), "shift".into(), "forwarddelete".into()]
            }
        );
        assert_eq!(
            parse_line("press backspace", true).unwrap(),
            Command::Press {
                keys: vec!["delete".into()]
            }
        );
        assert_eq!(parse_line("press #3", true).unwrap(), Command::ElPress { n: 3 });
        assert_eq!(parse_line("focus #1", true).unwrap(), Command::ElFocus { n: 1 });
        assert_eq!(
            parse_line(r#"type #2 "hello \"world\"""#, true).unwrap(),
            Command::ElType {
                n: 2,
                text: r#"hello "world""#.into()
            }
        );
        assert_eq!(
            parse_line(r#"open "Notepad""#, true).unwrap(),
            Command::Open {
                target: "Notepad".into()
            }
        );
        assert_eq!(
            parse_line(r#"done "Typed hello""#, true).unwrap(),
            Command::Done {
                summary: "Typed hello".into()
            }
        );
    }

    #[test]
    fn rejects_invalid_or_empty_lines() {
        assert_eq!(parse_line("   # comment", true).unwrap_err(), ParseError::Empty);
        assert!(matches!(parse_line("bogus 1 2", true), Err(ParseError::UnknownVerb(_))));
        assert!(matches!(parse_line(r#"type "unterminated"#, true), Err(ParseError::UnterminatedString)));
        assert!(matches!(parse_line("press #0", true), Err(ParseError::BadArgs(_, _))));
    }
}
