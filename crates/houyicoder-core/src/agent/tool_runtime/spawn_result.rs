//! The model-facing envelopes for delegated work: the reply a delegation
//! returns, the bounded child summary both delivery paths share, and the
//! answer a reconciliation pass writes for an orphaned child.

use houyicoder_api::spawn::{BackgroundLaunch, SpawnOutcome};
use serde_json::{Value, json};

/// Bound a child summary to the inline budget, shared by the delegation
/// result and the background completion notice. The head and the tail are
/// kept — the head names what the child set out to find, the tail carries
/// its conclusions — each cut at a newline so no line arrives half-spoken,
/// and the middle names the task id so the model pages the rest through
/// task_output instead of receiving it whole.
pub fn bound_child_summary(content: &str, child_id: &str) -> String {
    const MAX_SUMMARY_CHARS: usize = 8_000;
    const HEAD_CHARS: usize = 2_500;
    const TAIL_CHARS: usize = 5_000;
    let total = content.chars().count();
    if total <= MAX_SUMMARY_CHARS {
        return content.to_string();
    }
    let head: String = content.chars().take(HEAD_CHARS).collect();
    let head = match head.rfind('\n') {
        Some(at) => head[..=at].to_string(),
        None => head,
    };
    let tail_start = total.saturating_sub(TAIL_CHARS);
    let tail: String = content.chars().skip(tail_start).collect();
    let tail = match tail.find('\n') {
        Some(at) => tail[at + 1..].to_string(),
        None => tail,
    };
    let omitted = total - head.chars().count() - tail.chars().count();
    format!(
        "{head}[summary truncated to fit the 2k-token budget; \
         {omitted} chars omitted; call task_output with \
         task_id=\"{child_id}\" and offset/limit to read the full output]\n{tail}",
    )
}

/// Build the tool_result JSON from a spawn outcome. A foreground outcome
/// carries the child's summary text, session id (the result ref for
/// follow-up), terminal status, and usage; an empty summary gets a placeholder
/// so the parent does not read an empty summary as a finished answer, and a
/// summary past the two-thousand-token inline budget keeps its head and tail
/// with a spill pointer naming the child. A background outcome carries no
/// usage or terminal status; its content says the result arrives later as a
/// turn-boundary notification.
pub(crate) fn build_tool_result(
    outcome: SpawnOutcome,
    color: Option<&str>,
    subagent_type: &str,
) -> Value {
    let usage = outcome.usage;
    let background = outcome.background;
    let status = outcome.status.clone().unwrap_or_default();
    let child = outcome.child_session_id.clone();
    let result_ref = outcome.result_ref.unwrap_or_default();
    let mut content = outcome.summary.unwrap_or_default();
    match background {
        // A direct background launch or a reader hand-over has no summary of its
        // own. Say the result arrives later so the model does not read an empty
        // result as done.
        Some(BackgroundLaunch::Requested | BackgroundLaunch::HandedOver) => {
            content = "Launched in the background; the result arrives as a \
                       notification on your next turn."
                .into();
        }
        // A foreground delegation the wait budget sent to the background: the
        // summary carries the instruction the model must read, so keep it. An
        // empty one still gets a launch sentence rather than empty content.
        Some(BackgroundLaunch::OutlivedWait) if content.is_empty() => {
            content = "Running in the background; the result arrives as a \
                       notification on your next turn."
                .into();
        }
        Some(BackgroundLaunch::OutlivedWait) => {}
        None if content.is_empty() => {
            content = "(Subagent returned no output.)".into();
        }
        None => {}
    }
    // The inline summary is bounded to roughly two thousand tokens so a long
    // child report cannot crowd the parent's context; the shared bound also
    // governs the background completion notice, so both delivery paths hold
    // the same budget.
    let content = bound_child_summary(&content, &child);
    // A finished child a caller can continue: the envelope names how, in its
    // own field, so the child's answer stays whole. One-shot readers
    // (explore, plan) exist to hand back a report and be dropped, so they
    // carry no continuation hint; every other terminal result does. A
    // background launch is not finished, so its result says nothing here.
    let continuation = if background.is_none() {
        let completed_one_shot =
            matches!(subagent_type, "explore" | "plan") && status == "completed";
        let terminal = !status.is_empty() && status != "running";
        (terminal && !completed_one_shot && !content.is_empty()).then(|| {
            format!(
                "To continue this agent's work, call agent with resume=\"{child}\" \
                 or send_message with to=\"{child}\"; to read its full output, \
                 call task_output with task_id=\"{child}\"."
            )
        })
    } else {
        None
    };
    // The badge color is included so the TUI can color the teammate header
    // and the inline fold-group summary without a registry lookup. Null
    // (not omitted) when the agent has no color, so the TUI distinguishes
    // unset from a default.
    let color = match color {
        Some(c) => Value::String(c.to_string()),
        None => Value::Null,
    };
    let mut result = json!({
        "status": status,
        "content": content,
        "agentId": child,
        // A future retrieval link: a pointer the model could use to fetch the
        // child transcript without re-running the child. No reader exists
        // today, so it is not a live path — kept on the envelope so a later
        // retrieval tool can read it without a protocol change.
        "result_ref": result_ref,
        "color": color,
    });
    // The continuation hint is written only when it exists, so readers that
    // distinguish an absent field from a null do not see a null.
    if let Some(text) = continuation {
        result["continuation"] = Value::String(text);
    }
    // A background child has no measured usage yet. Omitting the field keeps
    // unknown distinct from a measured zero for a reader that later sums it.
    if let Some(usage) = usage {
        result["usage"] = json!({
            "input_tokens": usage.input_tokens,
            "output_tokens": usage.output_tokens,
            "cache_read_input_tokens": usage.cache_read_input_tokens,
            "cache_write_input_tokens": usage.cache_write_input_tokens,
            "reasoning_tokens": usage.reasoning_tokens,
        });
    }
    result
}

/// The model-facing result for a delegation whose boundary a reconciliation
/// pass closed. The envelope is the one a foreground return builds, so every
/// reader sees one shape; usage is left out because this envelope carries no
/// figures, and the return the pass writes in the parent log records what the
/// child's own log measured.
///
/// The call did run a child, so the result carries no not-run marker and the
/// failure fold counts it as a completed call; the status word carries the
/// final state instead.
pub(crate) fn orphaned_result(child: &str, status: &str, summary: &str) -> Value {
    build_tool_result(
        SpawnOutcome::foreground_without_usage(child, status, summary),
        None,
        "general-purpose",
    )
}
