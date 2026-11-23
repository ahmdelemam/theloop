//! Handoff reset (phase 6, spec §6.2): when compaction has already run three
//! times, or the token estimate crosses the hard limit, replace history with
//! one durable handoff message.

use serde::{Deserialize, Serialize};
use the_loop_types::Message;

use crate::state::{LoopState, TodoItem};

/// Structured handoff written to `handoff.json` and rendered into the new
/// user message. The system prompt and tools stay frozen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextHandoff {
    pub goal: String,
    #[serde(default)]
    pub decisions: Vec<String>,
    #[serde(default)]
    pub files_touched: Vec<String>,
    pub current_state: String,
    #[serde(default)]
    pub open_problems: Vec<String>,
    #[serde(default)]
    pub next_steps: Vec<String>,
    #[serde(default)]
    pub todos: Vec<TodoItem>,
}

impl ContextHandoff {
    pub fn render(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("## Goal\n{}\n", self.goal));
        if !self.decisions.is_empty() {
            out.push_str("\n## Decisions\n");
            for item in &self.decisions {
                out.push_str(&format!("- {item}\n"));
            }
        }
        if !self.files_touched.is_empty() {
            out.push_str("\n## Files\n");
            for item in &self.files_touched {
                out.push_str(&format!("- {item}\n"));
            }
        }
        out.push_str(&format!("\n## Current state\n{}\n", self.current_state));
        if !self.open_problems.is_empty() {
            out.push_str("\n## Open problems\n");
            for item in &self.open_problems {
                out.push_str(&format!("- {item}\n"));
            }
        }
        if !self.next_steps.is_empty() {
            out.push_str("\n## Next steps\n");
            for item in &self.next_steps {
                out.push_str(&format!("- {item}\n"));
            }
        }
        out
    }
}

/// Parse model text as a handoff. Non-JSON text becomes `current_state`.
pub fn parse_handoff(text: &str, st: &LoopState) -> ContextHandoff {
    let trimmed = text.trim();
    if let Ok(handoff) = serde_json::from_str::<ContextHandoff>(trimmed) {
        return handoff;
    }
    if let Some(start) = trimmed.find('{') {
        if let Some(end) = trimmed.rfind('}') {
            if let Ok(handoff) = serde_json::from_str::<ContextHandoff>(&trimmed[start..=end]) {
                return handoff;
            }
        }
    }
    let goal = st
        .messages
        .iter()
        .find(|m| m.role == the_loop_types::Role::User)
        .and_then(|m| m.text())
        .unwrap_or("")
        .to_string();
    ContextHandoff {
        goal,
        decisions: Vec::new(),
        files_touched: Vec::new(),
        current_state: trimmed.to_string(),
        open_problems: Vec::new(),
        next_steps: Vec::new(),
        todos: st.todos.clone(),
    }
}

/// Replace history with the rendered handoff and adopt its todos.
pub fn apply_handoff(st: &mut LoopState, handoff: &ContextHandoff) {
    let text = format!(
        "<handoff>\n{}\n</handoff>\nContinue the task.",
        handoff.render()
    );
    st.todos = handoff.todos.clone();
    st.replace_history(vec![Message::user(text)]);
    st.compaction_count = 0;
}

/// Keep a structured summary plus the last two turns (spec §6.2).
pub fn apply_compaction(st: &mut LoopState, summary: &str) {
    let start = st.turn.saturating_sub(1);
    let tail: Vec<Message> = st
        .messages
        .iter()
        .zip(st.message_turn.iter())
        .filter(|(_, turn)| **turn >= start)
        .map(|(msg, _)| msg.clone())
        .collect();
    let mut next = vec![Message::user(format!(
        "<compaction>\n{summary}\n</compaction>"
    ))];
    next.extend(tail);
    st.compaction_count = st.compaction_count.saturating_add(1);
    st.replace_history(next);
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    #[test]
    fn handoff_reset_clears_messages() {
        let mut st = LoopState::new("sess", "main", Utc::now());
        st.turn = 4;
        st.compaction_count = 3;
        for i in 0..6 {
            st.push(Message::user(format!("message {i}")));
        }
        assert!(st.messages.len() > 1);
        let handoff = ContextHandoff {
            goal: "ship the feature".into(),
            decisions: vec!["use waves".into()],
            files_touched: vec!["src/lib.rs".into()],
            current_state: "waves land, merge remains".into(),
            open_problems: vec![],
            next_steps: vec!["merge writers".into()],
            todos: vec![TodoItem {
                text: "merge writers".into(),
                status: "in_progress".into(),
            }],
        };
        apply_handoff(&mut st, &handoff);
        assert_eq!(st.messages.len(), 1);
        let text = st.messages[0].text().unwrap();
        assert!(text.contains("<handoff>"));
        assert!(text.contains("ship the feature"));
        assert!(text.contains("Continue the task."));
        assert_eq!(st.todos.len(), 1);
        assert_eq!(st.compaction_count, 0);
        assert_eq!(st.history_head, 4);
    }
}
