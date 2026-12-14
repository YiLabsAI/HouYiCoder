//! Lifting the whole-file change a write-style tool reports out of its output
//! and onto the result, bounded, so the model keeps the counts and a client
//! receives the prior and next text to draw an inline diff.

use super::ISOLATE_LARGE_OUTPUT_BYTES;
use houyicoder_context::ToolDiff;
use serde_json::Value;

#[cfg(test)]
mod tests;

/// The private key a write-style tool uses to report its full-text change
/// inside the tool output. It never reaches the model, because the dispatch
/// chokepoint lifts it onto the result and removes it from the output before
/// the output is stored or observed.
const TOOL_DIFF_KEY: &str = "_diff";

/// Split a tool output into the model-facing body and the file change a client
/// renders. A tool that wrote a file carries a full-text diff under the
/// private key; lift it out so the model sees only the bounded body. An output
/// without the key passes through unchanged with no diff.
///
/// The diff rides the event beside the body rather than inside it, so it does
/// not pass through the large-output isolation step. It is capped here at the
/// byte budget that step uses as its order of magnitude, and dropped whole when
/// past it: a multi-megabyte file edit would otherwise store the whole prior
/// and next text on every result, unbounded. The cap sums the raw string
/// bytes, so a diff just under it can serialize somewhat larger once JSON
/// structural bytes and escapes are added; that stays far below the old
/// unbounded size, and the exact figure is not a wire contract. A partial diff
/// would show a wrong change, so an over-budget diff is omitted rather than
/// truncated.
pub(crate) fn split_tool_diff(mut output: Value) -> (Value, Option<ToolDiff>) {
    let Some(map) = output.as_object_mut() else {
        return (output, None);
    };
    let Some(raw) = map.remove(TOOL_DIFF_KEY) else {
        return (output, None);
    };
    let parsed = serde_json::from_value::<ToolDiff>(raw).ok();
    let bounded = parsed.filter(|diff| {
        let size =
            diff.old_text.as_ref().map_or(0, String::len) + diff.new_text.len() + diff.path.len();
        size <= ISOLATE_LARGE_OUTPUT_BYTES
    });
    (output, bounded)
}
