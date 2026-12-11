//! Routing durable events into the turn they belong to.
//!
//! The builder owns one turn's state; this module owns which event goes to it,
//! and which events open or close a turn.

use std::collections::HashSet;

use houyicoder_context::{HookVerdictKind, SessionEvent, SessionLogEntry};
use houyicoder_tui::state::TrajectoryTurnKey;
use houyicoder_tui::view::trajectory_pane::{
    CompactedBoundary, ModelSwitchBoundary, TrajectoryRecord, TrajectoryRecordKind, TrajectoryTurn,
    TurnBoundary,
};

use super::super::view::{CallIndex, fmt_bytes, preview, result_failed};
use super::TurnBuilder;
use std::mem::take;

/// Open or close turns. Returns true when the event was a turn boundary, so
/// the caller does not also fold it in as turn content.
///
/// A user input opens a turn. The model-call boundary that follows stays inside
/// it, so a prompt that needs several round trips is still one turn.
#[expect(
    clippy::too_many_arguments,
    reason = "the router writes to each piece of page state it threads; grouping them would move the state boundary for one call"
)]
pub(in crate::trajectory) fn apply_turn_boundary(
    builder: &mut TurnBuilder,
    ev: &SessionLogEntry,
    turns: &mut Vec<TrajectoryTurn>,
    n: &mut usize,
    pending_boundary: &mut Vec<TurnBoundary>,
    last_usage: &mut Option<(String, u64)>,
    records: &mut Vec<(TrajectoryTurnKey, Vec<TrajectoryRecord>)>,
    previous_was_compaction: bool,
) -> bool {
    match &ev.event {
        SessionEvent::ContextCleared { prior_turn } => {
            pending_boundary.push(TurnBoundary::ContextCleared {
                prior_turn: *prior_turn,
                at_secs: ev.ts / 1000,
            });
        }
        SessionEvent::CompactionBoundary {
            checkpoint,
            pre_tokens,
            post_tokens,
        } => {
            let boundary = CompactedBoundary {
                checkpoint_id: checkpoint.to_string(),
                pre_tokens: *pre_tokens,
                post_tokens: *post_tokens,
                at_secs: ev.ts / 1000,
                count: 1,
            };
            if builder.is_open() && builder.step_active() {
                builder.push_compaction(boundary.clone());
                builder.pending_compaction = Some(boundary);
            } else {
                // Merge consecutive between-turn compactions into one
                // separator so two manual compacts in one gap do not stack.
                // Only truly adjacent events merge: a step that opened and
                // closed between them keeps each compaction its own line.
                if previous_was_compaction
                    && let Some(TurnBoundary::Compacted(existing)) = pending_boundary.last_mut()
                {
                    existing.post_tokens = boundary.post_tokens;
                    existing.checkpoint_id = boundary.checkpoint_id;
                    existing.at_secs = boundary.at_secs;
                    existing.count += 1;
                } else {
                    pending_boundary.push(TurnBoundary::Compacted(Box::new(boundary)));
                }
            }
        }
        // A compaction pass is not a turn call: it neither switches the turn's
        // model nor advances the last in-turn usage a boundary reads.
        SessionEvent::TurnUsage {
            compaction: true, ..
        } => return false,
        SessionEvent::TurnUsage { model, .. } => {
            if !model.is_empty() {
                if let Some((prev, _)) = last_usage.as_ref()
                    && prev != model
                {
                    let boundary = TurnBoundary::ModelSwitch(Box::new(ModelSwitchBoundary {
                        from: prev.clone(),
                        to: model.clone(),
                        at_secs: ev.ts / 1000,
                    }));
                    if !builder.is_open() {
                        pending_boundary.push(boundary);
                    } else if !builder.has_usage() {
                        // The turn's first usage: the switch happened between
                        // turns, so it belongs above this one. A later usage is
                        // a switch inside the turn, which its own model records
                        // already show.
                        builder.boundary_before.push(boundary);
                    }
                }
                *last_usage = Some((model.clone(), ev.ts));
            }
            return false;
        }
        SessionEvent::UserInput { text } => {
            if builder.is_open()
                && let Some(entry) = builder.flush(turns, *n)
            {
                records.push(entry);
            }
            *n += 1;
            builder.reset(ev, text.clone(), take(pending_boundary));
            let record = builder.record(TrajectoryRecordKind::Context, None, preview(text), ev.ts);
            let index = builder.push(record);
            builder.set_input(index, text.clone());
        }
        SessionEvent::MidTurnInput { text, .. } => {
            builder.touch(ev.ts);
            let summary = format!("User update: {}", preview(text));
            let record = builder.record(
                TrajectoryRecordKind::Context,
                Some("User update".into()),
                summary,
                ev.ts,
            );
            let index = builder.push(record);
            builder.set_input(index, text.clone());
        }
        SessionEvent::TurnStarted { .. } => {
            // A log that opens mid-run has model calls before any user input;
            // open a turn so those records have a home.
            if !builder.is_open() {
                *n += 1;
                builder.reset(ev, String::new(), take(pending_boundary));
            }
            builder.open_model_call(None, ev.ts);
            builder.set_step_active(true);
        }
        _ => return false,
    }
    true
}

/// Fold an event that belongs to the turn already open.
pub(in crate::trajectory) fn apply_turn_content(
    builder: &mut TurnBuilder,
    ev: &SessionLogEntry,
    calls: &CallIndex,
    spawned: &HashSet<String>,
) {
    match &ev.event {
        SessionEvent::ModelStepTiming {
            total_ms,
            ttft_ms,
            decode_ms,
            reasoning_ms,
            response_ms,
            ..
        } => builder.attach_timing(
            *total_ms,
            *ttft_ms,
            *decode_ms,
            *reasoning_ms,
            *response_ms,
            ev.ts,
        ),
        SessionEvent::TurnUsage { .. } => builder.apply_usage(&ev.event, ev.ts),
        SessionEvent::AssistantMessage { text, thinking } => {
            builder.attach_assistant(text, thinking, ev.ts);
        }
        SessionEvent::Reasoning { text } => builder.attach_reasoning(text, ev.ts),
        // A delegation's own tool call is represented by its Agent record;
        // showing the tool as well would count the same work twice.
        SessionEvent::ToolCall {
            call_id,
            tool,
            input,
        } => {
            if !spawned.contains(call_id) {
                builder.begin_tool(call_id, tool, input, ev.ts);
            }
        }
        SessionEvent::ToolResult {
            call_id,
            output,
            duration_ms,
        } => {
            if spawned.contains(call_id) {
                return;
            }
            let failed = result_failed(output, call_id, calls);
            builder.finish_tool(call_id, output, *duration_ms, failed, ev.ts);
        }
        SessionEvent::SubagentSpawn {
            child_session_id,
            subagent_type,
            prompt_summary,
            ..
        } => builder.begin_agent(child_session_id, subagent_type, prompt_summary, ev.ts),
        SessionEvent::SubagentReturn { .. } => builder.apply_subagent_return(ev),
        SessionEvent::MemoryRecall { keys, bytes, .. } => {
            builder.touch(ev.ts);
            // The row names the recall and its count; the size and the keys
            // themselves belong to the drill-down, where there is room for
            // them.
            let summary = if keys.is_empty() {
                "Recall".to_string()
            } else {
                format!("Recall {} items", keys.len())
            };
            let record = builder.record(TrajectoryRecordKind::Memory, None, summary, ev.ts);
            let index = builder.push(record);
            // A log written before the size was recorded carries zero, which
            // is an absent measurement rather than an empty recall.
            if *bytes > 0 {
                builder.set_input(index, format!("{} injected", fmt_bytes(*bytes)));
            }
            builder.set_output(index, keys.join("\n"));
        }
        SessionEvent::HookSignal {
            verdict,
            reason,
            hook_name,
            ..
        } => apply_hook_signal(builder, verdict, reason, hook_name, ev.ts),
        SessionEvent::TurnAborted { reason } => {
            builder.success = false;
            builder.set_step_active(false);
            builder.push_signal(TrajectoryRecordKind::Error, None, reason, ev.ts);
        }
        SessionEvent::Summary { text } => {
            let summary = compaction_summary(builder, text);
            builder.push_signal(TrajectoryRecordKind::Compaction, None, &summary, ev.ts);
        }
        // The agent loop attributes a sharp drop in cache reuse to compaction,
        // a model switch, or an unknown cause. It is a fact about this turn's
        // prefix, so the turn timeline states it where the drop happened
        // rather than leaving the reader to infer it from the token counts.
        SessionEvent::CacheBreak { cause } => {
            builder.push_signal(
                TrajectoryRecordKind::Cache,
                None,
                &format!("cache break: {cause}"),
                ev.ts,
            );
        }
        SessionEvent::RunCompleted { ms, .. } => {
            if let Some(ms) = ms {
                builder.run_completed_ms = *ms;
            }
            builder.set_step_active(false);
        }
        SessionEvent::CasModelView {
            assembly_id, views, ..
        } => builder.apply_model_view(*assembly_id, views, ev.ts),
        SessionEvent::CasRead { reads } => builder.push_reads(reads, ev.ts),
        _ => {}
    }
}

/// Fold a hook verdict into the turn.
///
/// A bare Allow is derivable from absence and carries no signal. A Deny is a
/// failure and is drawn as one. Every other verdict is a control-flow signal
/// that did not fail — an observation, an injection, a request for the user —
/// so it becomes a neutral hook record rather than a red error.
fn apply_hook_signal(
    builder: &mut TurnBuilder,
    verdict: &HookVerdictKind,
    reason: &str,
    hook_name: &str,
    ts: u64,
) {
    let kind = match verdict {
        HookVerdictKind::Allow => return,
        HookVerdictKind::Deny => TrajectoryRecordKind::Error,
        _ => TrajectoryRecordKind::Hook,
    };
    let name = if hook_name.is_empty() {
        "hook".to_string()
    } else {
        hook_name.to_string()
    };
    builder.push_hook(
        kind,
        Some(name),
        format!("{verdict:?} {}", preview(reason)),
        reason,
        ts,
    );
}

/// Build the summary text for a compaction record, enriching it with the
/// token bracket from the pending compaction boundary if one is stashed.
fn compaction_summary(builder: &mut TurnBuilder, text: &str) -> String {
    if let Some(c) = builder.pending_compaction.take() {
        format!(
            "{} → {} · {}",
            format_token_count(c.pre_tokens),
            format_token_count(c.post_tokens),
            text
        )
    } else {
        text.to_string()
    }
}

/// Format a token count the same way the TUI does, so the Level 1 timeline
/// and the Level 1 header agree. Zero reads as a question mark.
fn format_token_count(tokens: u64) -> String {
    if tokens == 0 {
        return "?".into();
    }
    if tokens >= 1_000_000 {
        let s = format!("{:.1}m", tokens as f64 / 1_000_000.0);
        s.replacen(".0", "", 1)
    } else if tokens >= 1000 {
        let s = format!("{:.1}k", tokens as f64 / 1000.0);
        s.replacen(".0", "", 1)
    } else {
        tokens.to_string()
    }
}
