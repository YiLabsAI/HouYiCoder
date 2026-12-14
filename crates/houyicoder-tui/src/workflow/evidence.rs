//! Data-record types for the evidence and audit prototype that stay in the
//! TUI crate: the diff data (per-diff section focus plus approve/reject) and the stub
//! result and artifact records for each capability pane. The pure-domain
//! evidence types (Divergence, SpecClause, DiffSection, DiffSectionEvidence, ReviewFinding,
//! AuditEntry, Verdict, audit_entry) live in the protocol's frontend types
//! and are re-exported here so existing crate-internal paths keep resolving.

pub use houyicoder_protocol::frontend::{
    AuditEntry, DiffSection, DiffSectionEvidence, Divergence, ReviewFinding, SpecClause, Verdict,
    audit_entry,
};

/// Side-by-side diff data: the list of sections (each a claim with evidence) and
/// which diff section is currently focused for per-diff section approval.
#[derive(Debug, Clone)]
pub struct DiffData {
    pub path: String,
    pub sections: Vec<DiffSection>,
    pub focus: usize,
}

impl DiffData {
    /// The currently focused diff section, if any.
    pub fn current(&self) -> Option<&DiffSection> {
        self.sections.get(self.focus)
    }

    /// Move focus up, wrapping around.
    pub fn focus_up(&mut self) {
        if self.sections.is_empty() {
            return;
        }
        self.focus = (self.focus + self.sections.len() - 1) % self.sections.len();
    }

    /// Move focus down, wrapping around.
    pub fn focus_down(&mut self) {
        if self.sections.is_empty() {
            return;
        }
        self.focus = (self.focus + 1) % self.sections.len();
    }

    /// Approve the focused diff section (stub: sets approved). Returns true on change.
    pub fn approve_focused(&mut self) -> bool {
        let Some(h) = self.sections.get_mut(self.focus) else {
            return false;
        };
        if h.approved == Verdict::Approved {
            return false;
        }
        h.approved = Verdict::Approved;
        true
    }

    /// Reject the focused diff section (stub: sets rejected). Returns true on change.
    pub fn reject_focused(&mut self) -> bool {
        let Some(h) = self.sections.get_mut(self.focus) else {
            return false;
        };
        if h.approved == Verdict::Rejected {
            return false;
        }
        h.approved = Verdict::Rejected;
        true
    }

    /// Advance focus to the next still-pending diff section, searching forward and
    /// wrapping. Used after a successful approve so that pressing a repeatedly
    /// walks through every pending change in order instead of sticking on the
    /// just-approved one. No-op when every diff section is already resolved (the
    /// caller handles the all-approved stage transition).
    pub fn focus_next_pending(&mut self) {
        let n = self.sections.len();
        if n == 0 {
            return;
        }
        for step in 1..=n {
            let idx = (self.focus + step) % n;
            if self.sections[idx].approved == Verdict::Pending {
                self.focus = idx;
                return;
            }
        }
    }
}

/// A spec artifact from the guided design flow.
#[derive(Debug, Clone)]
pub struct SpecArtifact {
    pub id: String,
    pub title: String,
    pub acceptance: Vec<String>,
    pub contract: Vec<String>,
    pub test_plan: Vec<String>,
    pub approved: bool,
}

/// A plan artifact from the guided plan flow.
#[derive(Debug, Clone)]
pub struct PlanArtifact {
    pub id: String,
    pub steps: Vec<String>,
    pub approved: bool,
}

/// Verify result from Z3 / tests / eval.
#[derive(Debug, Clone)]
pub struct VerifyResult {
    pub checks: Vec<String>,
    pub passed: bool,
}

/// A code graph query result (impact set).
#[derive(Debug, Clone)]
pub struct GraphResult {
    pub query: String,
    pub impact: Vec<String>,
}

/// A memory entry shown in the memory pane.
#[derive(Debug, Clone)]
pub struct MemoryEntry {
    pub topic: String,
    pub summary: String,
    /// Lowercase storage scope label (user / project / auto) — which root
    /// the topic lives in. Drives the pane scope filter.
    pub scope: String,
    /// Lowercase provenance source label (user / feedback / project /
    /// reference) — what the memory is. Shown as a per-row tag.
    pub source: String,
    /// Last modification time in seconds since the Unix epoch.
    pub mtime_secs: u64,
    /// Whether the entry resides in the archive directory rather than the
    /// active store.
    pub archived: bool,
}

/// One agent in the multi-agent fleet.
#[derive(Debug, Clone)]
pub struct AgentStatus {
    pub name: String,
    pub role: String,
    pub state: String,
}

/// One console dashboard todo (PR / MR / issue / CI stub). Kept for the slim
/// work-inbox column on the console screen.
#[derive(Debug, Clone)]
pub struct ConsoleTodo {
    pub kind: String,
    pub title: String,
    pub state: String,
}

#[cfg(test)]
mod tests;
