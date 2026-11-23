//! Which labelled sandboxes the reaper may destroy (phase 8).
//!
//! A running session is kept. A finished session is destroyed only after it
//! has been idle past the TTL. A container whose session is unknown (orphan)
//! is destroyed.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionView {
    Unknown,
    Running,
    Terminal,
}

#[derive(Debug, Clone)]
pub struct LabelledSandbox {
    pub session_id: String,
    pub idle_secs: u64,
}

pub fn should_reap(sandbox: &LabelledSandbox, view: SessionView, idle_ttl_secs: u64) -> bool {
    match view {
        SessionView::Running => false,
        SessionView::Unknown => true,
        SessionView::Terminal => sandbox.idle_secs > idle_ttl_secs,
    }
}

/// Session ids to destroy, in the order given.
pub fn reap_ids(
    sandboxes: &[LabelledSandbox],
    view_of: impl Fn(&str) -> SessionView,
    idle_ttl_secs: u64,
) -> Vec<&str> {
    sandboxes
        .iter()
        .filter(|s| should_reap(s, view_of(&s.session_id), idle_ttl_secs))
        .map(|s| s.session_id.as_str())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reaper_removes_orphans() {
        let sandboxes = vec![
            LabelledSandbox {
                session_id: "orphan".into(),
                idle_secs: 1,
            },
            LabelledSandbox {
                session_id: "live".into(),
                idle_secs: 10_000,
            },
            LabelledSandbox {
                session_id: "done".into(),
                idle_secs: 600,
            },
            LabelledSandbox {
                session_id: "done-fresh".into(),
                idle_secs: 10,
            },
        ];
        let ids = reap_ids(
            &sandboxes,
            |id| match id {
                "live" => SessionView::Running,
                "done" | "done-fresh" => SessionView::Terminal,
                _ => SessionView::Unknown,
            },
            300,
        );
        assert_eq!(ids, vec!["orphan", "done"]);
    }
}
