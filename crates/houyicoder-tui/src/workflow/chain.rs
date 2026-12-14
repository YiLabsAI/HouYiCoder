//! Guided-chain review and approval state on App: resetting the chain to a
//! fresh draft, moving a clause's divergence status, and the all-sections-
//! approved gate. Split from App so the chain's working state is one cohesive
//! unit rather than scattered App methods.

use crate::evidence::{Divergence, Verdict};
use crate::state::App;

impl App {
    /// Reset the guided-chain working state to a fresh draft: sections back to
    /// Pending, findings back to Pending, audit trail cleared, clause statuses
    /// reset, artifact approvals cleared, replaying off. The stage and its
    /// history belong to Workflow, which resets them itself.
    pub fn reset_chain_state(&mut self) {
        for h in &mut self.workflow.diff.sections {
            h.approved = Verdict::Pending;
        }
        self.workflow.diff.focus = 0;
        for f in &mut self.workflow.review.findings {
            f.signoff = Verdict::Pending;
        }
        self.workflow.review.focus = 0;
        self.workflow.review.audit_trail.clear();
        for c in &mut self.workflow.spec_clauses {
            c.status = Divergence::Unimplemented;
        }
        self.workflow.spec_artifact.approved = false;
        self.workflow.plan_artifact.approved = false;
        self.workflow.replaying = false;
    }

    /// Move a spec clause to a new divergence status by clause id. No-op when
    /// the clause id is not found.
    pub fn set_clause_status(&mut self, clause_id: &str, status: Divergence) {
        if let Some(c) = self
            .workflow
            .spec_clauses
            .iter_mut()
            .find(|c| c.id == clause_id)
        {
            c.status = status;
        }
    }

    /// True when every diff diff section has been approved (none still pending or
    /// rejected). Used to auto-advance from Implementing to Verify (review
    /// pane).
    pub fn all_sections_approved(&self) -> bool {
        !self.workflow.diff.sections.is_empty()
            && self
                .workflow
                .diff
                .sections
                .iter()
                .all(|h| h.approved == Verdict::Approved)
    }
}

#[cfg(test)]
mod tests;
