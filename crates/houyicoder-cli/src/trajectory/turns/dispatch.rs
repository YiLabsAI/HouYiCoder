//! Routing durable events into the turn they belong to.
//!
//! The builder owns one turn's state; this module owns which event goes to it,
//! and which events open or close a turn.

use std::collections::HashSet;

use houyicoder_context::{
    CompactionOrigin, HookEventKind, HookVerdictKind, SessionEvent, SessionLogEntry,
};
use houyicoder_tui::state::TrajectoryTurnKey;
use houyicoder_tui::view::relative_time::format_span_ms;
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
            duration_ms,
            origin,
        } => {
            let boundary = CompactedBoundary {
                checkpoint_id: checkpoint.to_string(),
                pre_tokens: *pre_tokens,
                post_tokens: *post_tokens,
                at_secs: ev.ts / 1000,
                duration_ms: *duration_ms,
                count: 1,
                idle: matches!(origin, Some(CompactionOrigin::Idle)),
            };
            if builder.is_open() && builder.step_active() {
                builder.add_compaction(boundary.clone());
                builder.pending_compaction = Some((boundary, true));
            } else {
                if builder.is_open() {
                    builder.pending_compaction = Some((boundary.clone(), false));
                }
                // Merge consecutive between-turn compactions into one
                // separator so two manual compacts in one gap do not stack.
                // Only truly adjacent events merge, so a step that opened and
                // closed between them keeps each compaction its own line.
                if previous_was_compaction
                    && let Some(TurnBoundary::Compacted(existing)) = pending_boundary.last_mut()
                {
                    merge_compaction(existing, boundary);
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
        // A child session's log opens with the record naming its parent. It
        // belongs to no turn, so it must not open one ahead of the first prompt.
        event if event.is_lineage_record() => {}
        _ => return false,
    }
    true
}

/// Fold one between-turn compaction into the separator already holding an
/// adjacent one: the latest checkpoint and token counts win, the pass count
/// rises, and measured durations add because both passes ran in this gap.
fn merge_compaction(existing: &mut CompactedBoundary, boundary: CompactedBoundary) {
    existing.idle = existing.idle && boundary.idle;
    existing.post_tokens = boundary.post_tokens;
    existing.checkpoint_id = boundary.checkpoint_id;
    existing.at_secs = boundary.at_secs;
    existing.duration_ms = match (existing.duration_ms, boundary.duration_ms) {
        (Some(total), Some(span)) => Some(total + span),
        _ => None,
    };
    existing.count += 1;
}

/// Fold an event that belongs to the turn already open.
pub(in crate::trajectory) fn apply_turn_content(
    builder: &mut TurnBuilder,
    ev: &SessionLogEntry,
    calls: &CallIndex,
    spawned: &HashSet<String>,
) {
    if apply_tool_content(builder, ev, calls, spawned) {
        return;
    }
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
        SessionEvent::SubagentSpawn {
            child_session_id,
            subagent_type,
            prompt_summary,
            ..
        } => builder.begin_agent(child_session_id, subagent_type, prompt_summary, ev.ts),
        SessionEvent::SubagentReturn { .. } => builder.apply_subagent_return(ev),
        SessionEvent::MemoryRecall {
            text,
            keys,
            bytes,
            duration_ms,
            ..
        } => push_memory_recall(builder, text, keys, *bytes, *duration_ms, ev.ts),
        SessionEvent::HookSignal {
            event: HookEventKind::PreToolUse,
            verdict: HookVerdictKind::Deny,
            hook_name,
            tool_name: Some(_),
            ..
        } => {
            // The call's own result row says it was blocked and why; the
            // hook that blocked it joins that row rather than adding one.
            builder.touch(ev.ts);
            builder.pending_block = Some(hook_name.clone());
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
            builder.push_compaction_record(text, ev.ts);
        }
        // The agent loop attributes a sharp drop in cache reuse to compaction,
        // a model switch, or an unknown cause. It is a fact about this turn's
        // prefix, so the turn timeline states it where the drop happened
        // rather than leaving the reader to infer it from the token counts.
        SessionEvent::CacheBreak {
            cause,
            prev_input_tokens,
            input_tokens,
            cache_read_tokens,
            shortfall_tokens,
            idle_ms,
            folded_payloads,
        } => push_cache_break(
            builder,
            CacheBreakFacts {
                cause,
                prev_input_tokens: *prev_input_tokens,
                input_tokens: *input_tokens,
                cache_read_tokens: *cache_read_tokens,
                shortfall_tokens: *shortfall_tokens,
                idle_ms: *idle_ms,
                folded_payloads: *folded_payloads,
            },
            ev.ts,
        ),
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

/// Fold a tool call, its result, and the permission records around it into the
/// turn. Returns true when the event belonged to this group.
fn apply_tool_content(
    builder: &mut TurnBuilder,
    ev: &SessionLogEntry,
    calls: &CallIndex,
    spawned: &HashSet<String>,
) -> bool {
    match &ev.event {
        // A delegation's own tool call is represented by its Agent record;
        // showing the tool as well would draw the same work twice. It is still
        // a call the model made, so it is counted like every other.
        SessionEvent::ToolCall {
            call_id,
            tool,
            input,
        } => {
            if spawned.contains(call_id) {
                builder.count_delegation_call(tool, ev.ts);
            } else {
                builder.begin_tool(call_id, tool, input, ev.ts);
            }
        }
        SessionEvent::ToolResult {
            call_id,
            output,
            duration_ms,
            started_at_ms,
            ..
        } => {
            if !spawned.contains(call_id) {
                let failed = result_failed(output, call_id, calls);
                builder.finish_tool(call_id, output, *duration_ms, *started_at_ms, failed, ev.ts);
            }
        }
        SessionEvent::PermissionAsked { .. } | SessionEvent::PermissionDecision { .. } => {
            builder.apply_permission(&ev.event, ev.ts);
        }
        _ => return false,
    }
    true
}

/// Append the record for a memory recall: the row states how many memories
/// came back, their size, and a preview of the keys; the keys themselves
/// belong to the drill-down.
fn push_memory_recall(
    builder: &mut TurnBuilder,
    text: &str,
    keys: &[String],
    bytes: u32,
    duration_ms: Option<u64>,
    ts: u64,
) {
    builder.touch(ts);
    let summary = if keys.is_empty() {
        "recalled 0 memories".to_string()
    } else {
        let count = keys.len();
        let noun = if count == 1 { "memory" } else { "memories" };
        let mut shown = keys.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
        if count > 3 {
            shown.push_str(&format!(", +{} more", count - 3));
        }
        if bytes > 0 {
            format!("recalled {count} {noun} ({}) · {shown}", fmt_bytes(bytes))
        } else {
            format!("recalled {count} {noun} · {shown}")
        }
    };
    let mut record = builder.record(TrajectoryRecordKind::Memory, None, summary, ts);
    if let Some(ms) = duration_ms {
        record.start_ms = builder.offset(ts.saturating_sub(ms));
        record.duration_ms = ms;
        record.duration_measured = true;
    }
    let index = builder.push(record);
    if !keys.is_empty() {
        builder.set_input(index, keys.join("\n"));
    }
    let content = strip_reminder_wrapper(text);
    if !content.is_empty() {
        builder.set_output(index, content.to_string());
    }
}

/// Strip the outer system-reminder tags a recall payload arrives wrapped in,
/// so the detail view reads as the recalled content rather than as framing.
fn strip_reminder_wrapper(text: &str) -> &str {
    let trimmed = text.trim();
    let inner = trimmed
        .strip_prefix("<system-reminder>")
        .and_then(|rest| rest.strip_suffix("</system-reminder>"));
    inner.map(str::trim).unwrap_or(trimmed)
}

/// The durable cache-break fields plus the neighbours' fallback when an older
/// log wrote the cause alone.
struct CacheBreakFacts<'a> {
    cause: &'a str,
    prev_input_tokens: Option<u64>,
    input_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    shortfall_tokens: Option<u64>,
    idle_ms: Option<u64>,
    folded_payloads: Option<u32>,
}

/// A cache-break row: the one-line reason, then the measured tokens and the
/// effect the cause has on the next request.
fn push_cache_break(builder: &mut TurnBuilder, facts: CacheBreakFacts<'_>, ts: u64) {
    let prev_input = facts.prev_input_tokens.or(builder.prev_call_input);
    let input = facts.input_tokens.or(builder.last_call_input);
    let cache_read = facts.cache_read_tokens.or(builder.last_call_cache_read);
    let uncached = input.zip(cache_read).map(|(i, c)| i.saturating_sub(c));
    let cause_label = cache_cause_label(facts.cause);
    let mut summary = format!("cache miss · {cause_label}");
    if let Some(uncached) = uncached {
        summary.push_str(&format!(" · {uncached} uncached"));
    }
    match facts.cause {
        "payload-fold" => {
            if let (Some(prev), Some(cur)) = (prev_input, input) {
                summary.push_str(&format!(" · input {prev} -> {cur}"));
            }
        }
        "ttl-expired" => {
            if let Some(idle) = facts.idle_ms {
                summary.push_str(&format!(" · {} idle", format_span_ms(idle)));
            }
        }
        _ => {}
    }
    let record = builder.record(
        TrajectoryRecordKind::Cache,
        Some(cause_label.to_string()),
        summary,
        ts,
    );
    let mut tokens = Vec::new();
    if let Some(cur) = input {
        tokens.push(format!("{cur} input"));
    }
    if let Some(cached) = cache_read {
        let share = input
            .filter(|i| *i > 0)
            .map(|i| format!(" ({:.1}%)", 100.0 * cached as f64 / i as f64));
        tokens.push(format!("{cached} cached{}", share.unwrap_or_default()));
    }
    if let Some(uncached) = uncached {
        tokens.push(format!("{uncached} uncached"));
    }
    if let Some(shortfall) = facts.shortfall_tokens {
        tokens.push(format!("{shortfall} shortfall"));
    }
    if let Some(folded) = facts.folded_payloads {
        tokens.push(format!("{folded} payloads folded"));
    }
    let effect = cache_break_effect(facts.cause);
    let index = builder.push(record);
    builder.set_input(index, tokens.join(" · "));
    builder.set_output(index, effect.to_string());
}

/// A cause token as the row reads it: hyphens become word breaks.
fn cache_cause_label(cause: &str) -> String {
    match cause {
        "compact" => "compaction".to_string(),
        other => other.replace('-', " "),
    }
}

/// What a cache break of this cause means for the request that follows.
fn cache_break_effect(cause: &str) -> &'static str {
    match cause {
        "compact" => "compaction rewrote the prefix; the next request re-sends it",
        "model-switch" => "the model changed, so its cache does not hold the previous prefix",
        "payload-fold" => "folded payloads replaced inline content, so the prefix changed once",
        "ttl-expired" => "the provider cache expired while the session sat idle",
        "retention-demoted" => "a retention decision dropped part of the cached prefix",
        "turn-reasoning-strip" => {
            "historical reasoning was stripped, so the cached prefix changed once"
        }
        "tools-changed" => "the tool schemas changed, so the cached prefix no longer matches",
        _ => "the provider reused less of the prefix than the previous call",
    }
}

/// Fold a hook verdict into the turn.
///
/// A bare Allow is derivable from absence and carries no signal. A Deny
/// blocks work and is drawn as a blocked error row; a Deny before a tool call
/// is folded into that call's row instead, before this is reached. Every
/// other verdict is a control-flow signal that did not fail, an observation,
/// an injection, or a request for the user, so it becomes a neutral hook
/// record.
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
