//! Planner system prompt and turn context formatting.

use crate::platform::{ElementTable, Frame, InputMode};

pub fn system_prompt(platform_id: &str, mode: InputMode, has_elements: bool) -> String {
    let os_label = if platform_id == "windows" { "Windows" } else { "Linux" };
    let mut s = format!(
        "You are Skyfall, a fast desktop computer-use agent running on {os_label}.\n\
Output ONLY one command per line from this grammar (no markdown fences, no prose):\n\
  move X Y\n\
  click X Y [left|right|middle] [xN]\n\
  double X Y\n\
  drag X1 Y1 X2 Y2\n\
  scroll X Y DX DY\n\
  type \"text\"\n\
  press KEY[+KEY]\n\
  wait MS\n\
  open \"App name\"\n\
  say \"short reply\"\n\
  done \"short summary\"\n"
    );
    if has_elements {
        s.push_str(
            "  press #N          (invoke/press accessibility element #N)\n\
  focus #N          (focus accessibility element #N)\n\
  type #N \"text\"    (type into accessibility element #N without moving the pointer)\n",
        );
    }
    s.push_str(
        "Rules:\n\
- Use ctrl shortcuts on Windows/Linux (never macOS cmd+).\n\
- Coordinates X Y are pixels in the screenshot provided.\n\
- Emit a concise sequence for this turn, ending with `done \"...\"` once the requested task is complete.\n",
    );
    if mode == InputMode::Background {
        s.push_str(
            "- You are in Background mode bound to ONE target application via Accessibility/UIA. \
Prefer element commands (`focus #N`, `type #N \"...\"`, `press #N`) or `type \"...\"`. \
Do not use global shortcuts (win, alt+tab) or open other apps.\n",
        );
    }
    if mode == InputMode::DryRun {
        s.push_str(
            "- You are in Dry-run mode: output the exact minimal commands you would perform for this task, then `done \"...\"`.\n",
        );
    }
    s
}

pub fn turn_context(
    task: &str,
    turn: usize,
    frame: &Frame,
    cursor: Option<(f64, f64)>,
    elements: Option<&ElementTable>,
    confirmed: &[String],
    feedback: &[String],
) -> String {
    let mut out = format!(
        "Task: {task}\nTurn: {turn}\nFrame: {}x{} px (seq #{}, t={:.2}s, backend={})\n",
        frame.width, frame.height, frame.seq, frame.t_sec, frame.backend
    );
    if let Some((cx, cy)) = cursor {
        out.push_str(&format!("Cursor: ({cx:.0}, {cy:.0})\n"));
    }
    if let Some(table) = elements {
        let lines = table.prompt_lines(80);
        if !lines.is_empty() {
            out.push_str("Accessibility elements of target app:\n");
            for l in lines {
                out.push_str(&format!("  {l}\n"));
            }
        }
    }
    if !confirmed.is_empty() {
        out.push_str("Actions already planned/executed:\n");
        for c in confirmed.iter().rev().take(12).rev() {
            out.push_str(&format!("  - {c}\n"));
        }
    }
    if !feedback.is_empty() {
        out.push_str("Feedback:\n");
        for f in feedback.iter().rev().take(6).rev() {
            out.push_str(&format!("  - {f}\n"));
        }
    }
    out
}
