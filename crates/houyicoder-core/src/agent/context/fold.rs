//! Compact stand-ins for inline payloads.
//!
//! A tool result, a call's arguments, or a large user input lives inline in the
//! event log, below the size that externalizes it. Once a payload is old enough
//! or an oversized verbatim item must be folded to recover from an overflow,
//! the assembly carries a folded form with its head, tail, size, and how to
//! read the rest. The log keeps the full payload, so nothing is lost.

//! Folding happens only inside a fold window, opened when the provider's
//! cache already lost the prefix or when context pressure pays for the one
//! rewrite. The planner folds every eligible payload at once and records the
//! decisions, so later assemblies reproduce the same bytes.

use serde_json::{Map, Value};

/// Inline results larger than this (serialized bytes) are worth folding.
/// Set above the folded form's own size so every fold is a net saving.
pub(crate) const FOLD_RESULT_MIN_BYTES: u64 = 768;

/// Call arguments larger than this are worth folding.
pub(crate) const FOLD_ARGS_MIN_BYTES: u64 = 1_024;

/// The most recent assistant rounds are never folded, whatever the age
/// signals say: the model is still working inside them.
pub(crate) const FOLD_PROTECTED_TURNS: u32 = 20;

/// A superseded payload may fold this many rounds back: a later answered call
/// already replaced it, so the content is known stale.
pub(crate) const FOLD_SUPERSEDED_TURNS: u32 = 6;

/// Characters of head and tail kept in a folded form. Small enough that
/// the two edges plus the JSON shell stay well under the minimum payload
/// size, so no fold ever makes the request larger.
const FOLD_EDGE_CHARS: usize = 150;

/// Decision-key prefixes for a folded result, a folded call's arguments, and a
/// folded user input.
const RESULT_PREFIX: &str = "result:";
const ARGS_PREFIX: &str = "args:";
const USER_PREFIX: &str = "user:";

/// The durable label a fold decision carries.
pub(crate) const FOLD_LABEL: &str = "fold";

/// Which inline payload a fold decision names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PayloadKind {
    /// A tool result's output.
    Result,
    /// A mutating call's arguments.
    Arguments,
    /// A user input folded when a single event is too large to send verbatim.
    UserInput,
}

impl PayloadKind {
    /// The decision key for this payload. Tool payloads key on the call id,
    /// and a user input keys on its event id, which is the id recall uses.
    pub(crate) fn key(self, id: &str) -> String {
        match self {
            Self::Result => format!("{RESULT_PREFIX}{id}"),
            Self::Arguments => format!("{ARGS_PREFIX}{id}"),
            Self::UserInput => format!("{USER_PREFIX}{id}"),
        }
    }

    /// The smallest payload worth folding, in serialized bytes.
    pub(crate) fn min_bytes(self) -> u64 {
        match self {
            Self::Result => FOLD_RESULT_MIN_BYTES,
            Self::Arguments => FOLD_ARGS_MIN_BYTES,
            Self::UserInput => FOLD_RESULT_MIN_BYTES,
        }
    }
}

/// The compact folded form for a user input. It names the event so the model
/// can page the full text back through conversation_search, and keeps the
/// head and tail so the opening request and closing words stay visible.
pub(crate) fn folded_user_input(event_id: &str, bytes: u64, text: &str) -> String {
    let head = edge(text, false);
    let tail = edge(text, true);
    let mut folded = format!("[folded user input: {bytes} bytes; event_id {event_id}]\n{head}");
    if !tail.is_empty() {
        folded.push_str("\n...\n");
        folded.push_str(&tail);
    }
    folded.push_str(&format!(
        "\n[read the full input with conversation_search using event_id {event_id}]"
    ));
    folded
}

/// The compact folded form for a tool result. It names the tool and the
/// call so the model can ask for the content again, and keeps the head and
/// tail so the shape of the answer stays visible.
pub(crate) fn folded_result(tool: &str, call_id: &str, bytes: u64, output: &Value) -> Value {
    let text = output.to_string();
    serde_json::json!({
        "folded": true,
        "tool": tool,
        "call_id": call_id,
        "bytes": bytes,
        "head": edge(&text, false),
        "tail": edge(&text, true),
        "hint": "folded out of the request to save room; read it again with conversation_search using this call_id",
    })
}

/// The size above which one argument field is replaced by its folded note.
const FOLD_FIELD_MAX_BYTES: usize = 256;

/// The compact folded form for a call's arguments. An object input keeps its
/// top-level field names and value types so the model sees the real
/// parameter names and a strict tool schema still serializes; over-long
/// string values become a note that names the original call, while arrays
/// and nested objects keep their shape with long string leaves folded. A
/// non-object input falls back to one hint field.
pub(crate) fn folded_args(event_id: &str, bytes: u64, input: &Value) -> Value {
    let note = |bytes: usize| {
        format!(
            "[folded {bytes} bytes, read original via conversation_search with event_id {event_id}]"
        )
    };
    if let Some(object) = input.as_object() {
        let mut out = Map::new();
        for (name, value) in object {
            out.insert(name.clone(), fold_value(value, &note));
        }
        return Value::Object(out);
    }
    serde_json::json!({
        "hint": note(bytes as usize),
    })
}

/// Fold one argument value while keeping its JSON type: a long string
/// becomes the note, and arrays and objects keep their elements with long
/// string leaves folded.
fn fold_value(value: &Value, note: &dyn Fn(usize) -> String) -> Value {
    match value {
        Value::String(_) => {
            let size = value.to_string().len();
            if size > FOLD_FIELD_MAX_BYTES {
                Value::String(note(size))
            } else {
                value.clone()
            }
        }
        Value::Array(items) => {
            Value::Array(items.iter().map(|item| fold_value(item, note)).collect())
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| (key.clone(), fold_value(item, note)))
                .collect(),
        ),
        _ => value.clone(),
    }
}

/// The first or last FOLD_EDGE_CHARS of a payload, cut on a character
/// boundary.
fn edge(text: &str, tail: bool) -> String {
    let chars = text.chars().count();
    if chars <= FOLD_EDGE_CHARS * 2 {
        // The whole text fits one preview window. Returning it for both
        // head and tail would duplicate it and bloat the folded form, so only
        // the head carries it; the tail stays empty.
        if tail {
            return String::new();
        }
        return text.to_string();
    }
    if tail {
        text.chars().skip(chars - FOLD_EDGE_CHARS).collect()
    } else {
        text.chars().take(FOLD_EDGE_CHARS).collect()
    }
}

#[cfg(test)]
mod tests;
