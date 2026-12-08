//! The per-assembly index retention reads.
//!
//! Assembly asks three questions of every tool result: how many assistant
//! rounds followed it, whether a later answered call replaced the resource it
//! touched, and where its own call and its late results sit. Answering each by
//! scanning the event slice made assembly quadratic in the transcript; this
//! index answers all three from one forward and one backward pass.

use std::collections::{HashMap, HashSet};

use houyicoder_context::{SessionEvent, SessionLogEntry};
use serde_json::Value;

/// A read call's line window: offset, limit, and byte cap.
type ReadRange = (Option<String>, Option<String>, Option<String>);

/// A resource key for supersession: a later tool call for the same resource
/// supersedes the earlier result. The key is the file path for file tools and
/// the command for bash. None when the call has no comparable key, so two
/// unrelated calls never mark each other superseded.
fn resource_key(tool: &str, input: &Value) -> Option<String> {
    match tool {
        "read" | "write" | "edit" | "multiedit" => input
            .get("path")
            .and_then(|v| v.as_str())
            .map(|p| p.to_string()),
        "bash" => input
            .get("command")
            .and_then(|v| v.as_str())
            .map(|c| c.to_string()),
        _ => None,
    }
}

/// A mutating tool changes the resource, so its result supersedes any prior
/// result for that resource (a prior read is now stale). A read is not a
/// mutation: a read after an edit does not supersede the edit.
fn is_mutation(tool: &str) -> bool {
    matches!(tool, "write" | "edit" | "multiedit")
}

/// Extract a range parameter as a normalized string so numeric and string
/// representations compare equal.
fn range_field(input: &Value, key: &str) -> Option<String> {
    match input.get(key)? {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        v => Some(v.to_string()),
    }
}

/// The line-window and byte-cap parameters of a read call. None in all three
/// positions means an unbounded full-file read.
fn read_range(input: &Value) -> ReadRange {
    let limit = range_field(input, "limit").or_else(|| range_field(input, "context"));
    (
        range_field(input, "offset"),
        limit,
        range_field(input, "max_bytes"),
    )
}

/// The answered calls that touched one resource after a given position:
/// enough to decide whether any of them replaced an earlier result.
#[derive(Default)]
struct LaterCalls<'a> {
    mutated: bool,
    full_read: bool,
    read_ranges: HashSet<ReadRange>,
    tools: HashSet<&'a str>,
}

/// Tool calls and results by id, assistant-round age, and supersession, all
/// read from one pass over the assembled event slice.
pub(crate) struct RetentionIndex<'a> {
    events: &'a [SessionLogEntry],
    /// Call positions by call id, in log order.
    calls: HashMap<&'a str, Vec<usize>>,
    /// Result positions by call id, in log order.
    results: HashMap<&'a str, Vec<usize>>,
    /// Assistant rounds after each position.
    assistant_after: Vec<u32>,
    /// Whether the result at each position was replaced by a later answer.
    superseded: Vec<bool>,
}

impl<'a> RetentionIndex<'a> {
    /// Index a slice in one forward and one backward pass.
    pub(crate) fn new(events: &'a [SessionLogEntry]) -> Self {
        let mut calls: HashMap<&str, Vec<usize>> = HashMap::new();
        let mut results: HashMap<&str, Vec<usize>> = HashMap::new();
        for (i, entry) in events.iter().enumerate() {
            match &entry.event {
                SessionEvent::ToolCall { call_id, .. } => {
                    calls.entry(call_id.as_str()).or_default().push(i);
                }
                SessionEvent::ToolResult { call_id, .. } => {
                    results.entry(call_id.as_str()).or_default().push(i);
                }
                _ => {}
            }
        }

        let mut assistant_after = vec![0u32; events.len()];
        let mut seen: u32 = 0;
        for (i, entry) in events.iter().enumerate().rev() {
            assistant_after[i] = seen;
            if matches!(entry.event, SessionEvent::AssistantMessage { .. }) {
                seen = seen.saturating_add(1);
            }
        }

        // Backward: a result is superseded when an answered call after it
        // touched the same resource; the per-key summary of those later calls
        // is built as the pass crosses them.
        let mut superseded = vec![false; events.len()];
        let mut later: HashMap<String, LaterCalls<'a>> = HashMap::new();
        let mut answered: HashSet<&str> = HashSet::new();
        for i in (0..events.len()).rev() {
            match &events[i].event {
                SessionEvent::ToolResult { call_id, .. } => {
                    if let Some((tool, input)) = own_call(&calls, events, call_id, i)
                        && let Some(key) = resource_key(tool, input)
                    {
                        superseded[i] = later.get(&key).is_some_and(|seen| {
                            seen.mutated
                                || if tool == "read" {
                                    seen.full_read || seen.read_ranges.contains(&read_range(input))
                                } else {
                                    seen.tools.contains(tool)
                                }
                        });
                    }
                    answered.insert(call_id.as_str());
                }
                SessionEvent::ToolCall {
                    call_id,
                    tool,
                    input,
                } => {
                    if answered.contains(call_id.as_str())
                        && let Some(key) = resource_key(tool, input)
                    {
                        let entry = later.entry(key).or_default();
                        if is_mutation(tool) {
                            entry.mutated = true;
                        }
                        if tool == "read" {
                            let range = read_range(input);
                            if range == (None, None, None) {
                                entry.full_read = true;
                            }
                            entry.read_ranges.insert(range);
                        }
                        entry.tools.insert(tool.as_str());
                    }
                }
                _ => {}
            }
        }

        Self {
            events,
            calls,
            results,
            assistant_after,
            superseded,
        }
    }

    /// The assistant rounds after a position: the age unit retention uses.
    pub(crate) fn assistant_after(&self, i: usize) -> u32 {
        self.assistant_after.get(i).copied().unwrap_or(0)
    }

    /// Whether a later answered call replaced the result at a position.
    pub(crate) fn is_superseded(&self, i: usize) -> bool {
        self.superseded.get(i).copied().unwrap_or(false)
    }

    /// The tool name of the call a result at a position answers.
    pub(crate) fn call_tool(&self, call_id: &str, before: usize) -> Option<&'a str> {
        own_call(&self.calls, self.events, call_id, before).map(|(tool, _)| tool)
    }

    /// The first result for a call at or after a position.
    pub(crate) fn first_result(&self, call_id: &str, from: usize) -> Option<(usize, &'a Value)> {
        let positions = self.results.get(call_id)?;
        let at = positions.partition_point(|&p| p < from);
        let index = *positions.get(at)?;
        let SessionEvent::ToolResult { output, .. } = &self.events[index].event else {
            return None;
        };
        Some((index, output))
    }
}

/// The call a result answers: the last call with its id before the result.
fn own_call<'a>(
    calls: &HashMap<&str, Vec<usize>>,
    events: &'a [SessionLogEntry],
    call_id: &str,
    before: usize,
) -> Option<(&'a str, &'a Value)> {
    let positions = calls.get(call_id)?;
    let at = positions.partition_point(|&p| p < before);
    let index = *positions.get(at.checked_sub(1)?)?;
    let SessionEvent::ToolCall { tool, input, .. } = &events[index].event else {
        return None;
    };
    Some((tool.as_str(), input))
}
