//! What the session froze, and what the prefix digested.
//!
//! The system prompt has two halves that live outside the conversation: the
//! project memory the cwd walk-up found (plus the date line), and the tool
//! schemas. Both are frozen for the session and digested per assembly, so a
//! cache break can name which half moved instead of reporting an unknown.

use std::collections::hash_map::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;
use std::path::Path;
use std::sync::atomic::Ordering;

use houyicoder_protocol::llm::ToolDef;

use super::super::ContextBuilder;
use super::FrozenPrompt;
use super::SystemPrompt;
use super::date::now_millis;

/// Per-section digests of the system prompt in prefix order. Comparing them
/// lets a cache break name the earliest section whose bytes moved instead of
/// reporting an undifferentiated system-prompt change.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SystemPromptHashes {
    pub(crate) static_prefix: u64,
    pub(crate) active_rules: u64,
    pub(crate) memory_index: u64,
    pub(crate) project_context: u64,
    pub(crate) agent_directory: u64,
    pub(crate) mcp_instructions: u64,
    pub(crate) working_directory: u64,
    pub(crate) date_line: u64,
}

impl SystemPromptHashes {
    /// Digest an optional section body; presence vs absence carries a distinct
    /// discriminant so an empty or omitted section is never confused with a
    /// populated one.
    pub(crate) fn digest_section(section: Option<&str>) -> u64 {
        let mut hasher = DefaultHasher::new();
        section.hash(&mut hasher);
        hasher.finish()
    }

    /// The section digests in their persisted slot order, for storing beside
    /// a turn. The slots are fixed by section identity, not prompt layout, so
    /// a prompt reorder keeps old logs readable under the same mapping.
    pub(crate) fn to_array(self) -> [u64; 8] {
        [
            self.static_prefix,
            self.active_rules,
            self.memory_index,
            self.project_context,
            self.agent_directory,
            self.mcp_instructions,
            self.working_directory,
            self.date_line,
        ]
    }

    /// Rebuild section digests persisted in the fixed slot order.
    pub(crate) fn from_array(values: [u64; 8]) -> Self {
        Self {
            static_prefix: values[0],
            active_rules: values[1],
            memory_index: values[2],
            project_context: values[3],
            agent_directory: values[4],
            mcp_instructions: values[5],
            working_directory: values[6],
            date_line: values[7],
        }
    }

    /// Name the earliest section in prefix order whose digest differs from
    /// previous, or the generic system-prompt cause when only outer framing moved.
    pub(crate) fn diff_cause(self, previous: Self) -> &'static str {
        if self.static_prefix != previous.static_prefix {
            "system-static-changed"
        } else if self.project_context != previous.project_context {
            "system-project-context-changed"
        } else if self.active_rules != previous.active_rules {
            "system-active-rules-changed"
        } else if self.memory_index != previous.memory_index {
            "system-memory-index-changed"
        } else if self.agent_directory != previous.agent_directory {
            "system-agent-directory-changed"
        } else if self.mcp_instructions != previous.mcp_instructions {
            "system-mcp-instructions-changed"
        } else if self.working_directory != previous.working_directory {
            "system-working-directory-changed"
        } else if self.date_line != previous.date_line {
            "system-date-changed"
        } else {
            "system-prompt-changed"
        }
    }
}

/// A digest of the two halves of the cached prefix plus per-section system
/// digests. Equality means the bytes the provider saw last turn are the bytes
/// it will see now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PromptHash {
    pub(crate) system: u64,
    pub(crate) sections: SystemPromptHashes,
    pub(crate) tools: u64,
}

/// A stable digest of one prefix half. Not a security hash: it only has to
/// change when the bytes change, so a cache break can name the half that
/// moved.
fn digest(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

impl ContextBuilder {
    /// The session's frozen prompt inputs, read once and held until an
    /// explicit boundary.
    ///
    /// The project memory and the date line live outside the conversation, so
    /// re-reading them every turn lets a worktree switch or midnight rewrite
    /// the prompt prefix and invalidate the whole cached context. They are
    /// frozen here and refreshed only by reset_frozen_prompt.
    pub(crate) fn frozen_prompt(&self, cwd: &Path) -> FrozenPrompt {
        let epoch_ms = self.epoch_start_ms();
        let Ok(mut slot) = self.frozen_prompt.lock() else {
            return FrozenPrompt::read_at(cwd, epoch_ms);
        };
        slot.get_or_insert_with(|| FrozenPrompt::read_at(cwd, epoch_ms))
            .clone()
    }

    /// Set the session epoch's wall-clock start. The date line derives from
    /// this instant, so a resumed session renders the same line its previous
    /// process sent. A clear moves the epoch to the clear instant.
    pub(crate) fn set_epoch_start_ms(&self, ms: u64) {
        self.epoch_start_ms.store(ms, Ordering::Relaxed);
    }

    /// The epoch start, or the current clock when the session has not set
    /// one yet. The first caller pins it, so a later reset (compaction) reads
    /// the date at this instant rather than at the reset's clock.
    pub(crate) fn epoch_start_ms(&self) -> u64 {
        let current = self.epoch_start_ms.load(Ordering::Relaxed);
        if current != 0 {
            return current;
        }
        let now = now_millis();
        match self
            .epoch_start_ms
            .compare_exchange(0, now, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => now,
            Err(existing) => existing,
        }
    }

    /// Release the frozen prompt inputs so the next assembly re-reads the
    /// project memory and the date. Called at a boundary the user chose, where
    /// the cache is being rebuilt anyway.
    pub fn reset_frozen_prompt(&self) {
        if let Ok(mut slot) = self.frozen_prompt.lock() {
            *slot = None;
        }
    }

    /// Digest the prefix this assembly produced, so a later cache break can
    /// name which half or section of it moved.
    pub(crate) fn record_prompt_hash(&self, prompt: &SystemPrompt, tool_defs: &[ToolDef]) {
        let hash = PromptHash {
            system: digest(&prompt.text),
            sections: prompt.section_hashes,
            tools: tool_defs.iter().fold(0u64, |acc, td| {
                acc.wrapping_mul(31)
                    .wrapping_add(digest(&serde_json::to_string(td).unwrap_or_default()))
            }),
        };
        if let Ok(mut slot) = self.prompt_hash.lock() {
            *slot = Some(hash);
        }
    }

    /// The prefix the last assembly produced, or None before the first one.
    pub(crate) fn prompt_hash(&self) -> Option<PromptHash> {
        self.prompt_hash.lock().ok().and_then(|g| *g)
    }
}
