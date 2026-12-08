//! The per-child tool-count baseline a fold keeps so a resumed child's later
//! return counts only the growth since its prior leg.

use std::collections::HashMap;

/// Tracks each child's last cumulative tool counts, so a resumed child's later
/// return counts only the growth since. A child return carries the child's
/// cumulative tool calls and failures (the parent log folds them whole), so a
/// fold that adds every return double-counts the legs a resume already
/// reported.
///
/// The fresh-leg path (a count below the prior) is a safety net for the restore
/// path: the live fold never resets the child's counts on a context clear, so
/// the cumulative is monotonic in live operation.
#[derive(Clone, Default, Debug)]
pub struct ChildCountBaseline {
    baselines: HashMap<String, (u32, u32)>,
}

impl ChildCountBaseline {
    /// Record the return's cumulative tool counts for this child and return
    /// the per-leg growth. A first return reports the full cumulative; one
    /// whose count fell below the prior (a reset) is a fresh leg.
    pub fn record(&mut self, child: &str, calls: u32, failures: u32) -> (usize, usize) {
        let prior = self.baselines.get(child).copied();
        let delta = match prior {
            Some((prior_calls, prior_failures))
                if calls >= prior_calls && failures >= prior_failures =>
            {
                (
                    (calls - prior_calls) as usize,
                    (failures - prior_failures) as usize,
                )
            }
            _ => (calls as usize, failures as usize),
        };
        self.baselines.insert(child.to_string(), (calls, failures));
        delta
    }
}
