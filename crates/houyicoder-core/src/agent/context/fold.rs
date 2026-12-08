//! Compact stand-ins for inline tool payloads.
//!
//! A tool result or a call's arguments lives inline in the event log, below
//! the size that externalizes it. Once a payload is old enough, the assembly
//! carries a stub with its head, tail, size, and how to read the rest; the
//! log keeps the full payload.

//! Folding happens only inside a fold window, opened when the provider's
//! cache already lost the prefix or when context pressure pays for the one
//! rewrite. The planner folds every eligible payload at once and records the
//! decisions, so later assemblies reproduce the same bytes.

use serde_json::Value;

/// Inline results larger than this (serialized bytes) are worth folding.
pub(crate) const FOLD_RESULT_MIN_BYTES: u64 = 512;

/// Call arguments larger than this are worth folding.
pub(crate) const FOLD_ARGS_MIN_BYTES: u64 = 1_024;

/// The most recent assistant rounds are never folded, whatever the age
/// signals say: the model is still working inside them.
pub(crate) const FOLD_PROTECTED_TURNS: u32 = 20;

/// A superseded payload may fold this many rounds back: a later answered call
/// already replaced it, so the content is known stale.
pub(crate) const FOLD_SUPERSEDED_TURNS: u32 = 6;

/// Characters of head and tail kept in a folded stub.
const FOLD_EDGE_CHARS: usize = 600;

/// The bytes a stub keeps, so a reclaim estimate counts the net reduction
/// rather than the whole payload.
pub(crate) const FOLD_STUB_EDGE_BYTES: u64 = (FOLD_EDGE_CHARS * 2) as u64;

/// Decision-key prefixes: a folded result and a folded call's arguments.
const RESULT_PREFIX: &str = "result:";
const ARGS_PREFIX: &str = "args:";

/// Whether a decision key names a fold rather than a block_ref.
pub(crate) fn is_fold_key(key: &str) -> bool {
    key.starts_with(RESULT_PREFIX) || key.starts_with(ARGS_PREFIX)
}

/// Which inline payload a fold decision names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PayloadKind {
    /// A tool result's output.
    Result,
    /// A mutating call's arguments.
    Arguments,
}

impl PayloadKind {
    /// The decision key for this payload.
    pub(crate) fn key(self, call_id: &str) -> String {
        match self {
            Self::Result => format!("{RESULT_PREFIX}{call_id}"),
            Self::Arguments => format!("{ARGS_PREFIX}{call_id}"),
        }
    }

    /// The smallest payload worth folding, in serialized bytes.
    pub(crate) fn min_bytes(self) -> u64 {
        match self {
            Self::Result => FOLD_RESULT_MIN_BYTES,
            Self::Arguments => FOLD_ARGS_MIN_BYTES,
        }
    }
}

/// Whether a payload may fold: big enough to buy room, outside the protected
/// rounds, and either old enough or superseded.
pub(crate) fn eligible(
    kind: PayloadKind,
    tool: &str,
    bytes: u64,
    age_in_turns: u32,
    is_superseded: bool,
) -> bool {
    let old_enough = age_in_turns >= FOLD_PROTECTED_TURNS;
    let stale = is_superseded && age_in_turns >= FOLD_SUPERSEDED_TURNS;
    if bytes < kind.min_bytes() || !(old_enough || stale) {
        return false;
    }
    match kind {
        PayloadKind::Result => true,
        PayloadKind::Arguments => is_mutation(tool),
    }
}

/// The mutating tools whose arguments a fold may replace.
fn is_mutation(tool: &str) -> bool {
    matches!(tool, "write" | "edit" | "multiedit")
}

/// The compact stand-in for a folded tool result. The stub names the tool and
/// the call so the model can ask for the content again, and keeps the head and
/// tail so the shape of the answer stays visible.
pub(crate) fn result_stub(tool: &str, call_id: &str, bytes: u64, output: &Value) -> Value {
    let text = output.to_string();
    serde_json::json!({
        "folded": true,
        "tool": tool,
        "call_id": call_id,
        "bytes": bytes,
        "head": edge(&text, false),
        "tail": edge(&text, true),
        "hint": "this result was folded out of the request to save room; search the conversation for this call to read it in full",
    })
}

/// The compact stand-in for folded call arguments.
pub(crate) fn args_stub(tool: &str, call_id: &str, bytes: u64, input: &Value) -> Value {
    let text = input.to_string();
    serde_json::json!({
        "folded": true,
        "tool": tool,
        "call_id": call_id,
        "bytes": bytes,
        "head": edge(&text, false),
        "tail": edge(&text, true),
        "hint": "these arguments were folded out of the request to save room; the call's result records what it changed",
    })
}

/// The first or last FOLD_EDGE_CHARS of a payload, cut on a character
/// boundary.
fn edge(text: &str, tail: bool) -> String {
    let chars = text.chars().count();
    if chars <= FOLD_EDGE_CHARS * 2 {
        return text.to_string();
    }
    if tail {
        text.chars().skip(chars - FOLD_EDGE_CHARS).collect()
    } else {
        text.chars().take(FOLD_EDGE_CHARS).collect()
    }
}
