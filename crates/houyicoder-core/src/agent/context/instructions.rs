//! Configured static instructions appended to the system prompt after
//! assembly, with their token cost cached by content hash.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Mutex;

use super::Tokenizer;

/// The configured instructions and the token count of the suffix the request
/// appends. The count is recomputed only when the configured text changes.
pub(super) struct StaticInstructions {
    state: Mutex<(String, Option<(u64, u32)>)>,
}

impl StaticInstructions {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new((String::new(), None)),
        }
    }

    /// Install the configured instructions and drop the stale count.
    pub(super) fn set(&self, instructions: String) {
        match self.state.lock() {
            Ok(mut g) => {
                g.0 = instructions;
                g.1 = None;
            }
            Err(_) => tracing::warn!("static instructions lock poisoned; keeping the old text"),
        }
    }

    /// Token cost of the suffix the request appends after assembly.
    pub(super) fn tokens(&self, tokenizer: &Tokenizer) -> u32 {
        let instructions = match self.state.lock() {
            Ok(g) => g.0.clone(),
            Err(_) => {
                tracing::warn!("static instructions lock poisoned; charging no tokens");
                return 0;
            }
        };
        if instructions.is_empty() {
            return 0;
        }
        let mut hasher = DefaultHasher::new();
        instructions.hash(&mut hasher);
        let key = hasher.finish();
        if let Ok(g) = self.state.lock()
            && let Some((cached_key, count)) = g.1
            && cached_key == key
        {
            return count;
        }
        let count = tokenizer.count(&format!("\n\n{instructions}"));
        if let Ok(mut g) = self.state.lock() {
            g.1 = Some((key, count));
        }
        count
    }
}
