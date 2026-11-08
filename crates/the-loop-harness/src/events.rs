//! Agent events (spec §10) — canonical types live in the-loop-types; the
//! harness adds the bounded buffer runtimes push into.

pub use the_loop_types::{AgentEvent, RiskLevel, SubagentStatus, TaskStatus};

/// Bounded ring buffer (last N events, spec §10).
#[derive(Debug, Clone, Default)]
pub struct EventBuffer {
    events: Vec<AgentEvent>,
    cap: usize,
}

impl EventBuffer {
    pub fn new(cap: usize) -> Self {
        Self {
            events: Vec::with_capacity(cap),
            cap,
        }
    }

    pub fn push(&mut self, event: AgentEvent) {
        if self.events.len() >= self.cap {
            self.events.remove(0);
        }
        self.events.push(event);
    }

    pub fn events(&self) -> &[AgentEvent] {
        &self.events
    }
}
