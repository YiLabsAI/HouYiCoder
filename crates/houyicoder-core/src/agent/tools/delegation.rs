//! The delegation tool: the model-facing entry for sub-agent delegation.
//! The tool resolves the requested type against the registry and surfaces a
//! denial distinctly from an unknown type before any spawn.
//!
//! The available-agent directory is injected into the parent system prompt as
//! a deterministic section, NOT into this description: a dynamic list embedded
//! in the tool schema busts the prompt cache on every registry change. The
//! description carries only a pointer to that section.

use std::sync::Arc;

use houyicoder_api::spawn::SpawnFailure;
use houyicoder_api::tool::{Tool, ToolCtx};
use houyicoder_async::PFut;
use houyicoder_protocol::extension::ToolError;
use serde_json::{Value, json};

#[cfg(test)]
use crate::agent::multi_agent::registry::BuiltInRegistry;
#[cfg(test)]
use crate::agent::multi_agent::registry::built_in_all;
use crate::agent::multi_agent::registry::{AgentError, AgentRegistry, ResolveCtx};
#[cfg(test)]
use houyicoder_api::spawn::AgentIdentity;
use houyicoder_api::spawn::BackgroundLaunch;
use houyicoder_api::spawn::SpawnArgs;
#[cfg(test)]
use houyicoder_api::spawn::SpawnHandle;
use houyicoder_api::spawn::SpawnOutcome;
#[cfg(test)]
use houyicoder_protocol::llm::Usage;

/// The model-facing delegation tool. Resolves the requested type against
/// the registry; never holds the runner.
pub struct DelegationTool {
    registry: Arc<dyn AgentRegistry>,
}

impl DelegationTool {
    pub fn new(registry: Arc<dyn AgentRegistry>) -> Self {
        Self { registry }
    }
}

/// The tool name a model delegation is issued through. Shared with the fold
/// that reads the child usage back out of its result, so a rename cannot leave
/// one side matching a name the other no longer uses.
pub(crate) const NAME: &str = "agent";

const DESCRIPTION: &str = "\
Launch a new agent to delegate a sub-task. Use a specialized agent type when one fits; otherwise the general-purpose agent handles research, search, and multi-step execution.

Available agent types and their when-to-use are listed in your system context (the agent directory section), not here — a dynamic list in this description would bust the tool-schema prompt cache on every registry change.

## Writing the prompt
Brief the agent like a smart colleague who just walked into the room with no prior context:
- Explain what you're trying to accomplish and why.
- Describe what you've already learned or ruled out.
- Give enough context about the surrounding problem for the agent to act autonomously.
- State the output format you need (e.g. \"report in under 200 words\", \"return only the file paths\").
- Hand over exact commands for lookups; hand over the question for investigations.
**Never delegate understanding.** Do not write \"based on your findings, fix the bug\" — synthesize the findings yourself, then delegate the concrete fix.

## Don't peek
The tool result carries the child's summary. Do not read or tail the child's transcript mid-flight unless the user explicitly asks for a progress check — pulling the child's tool noise back into your context wastes tokens and derails the child.

## Don't race
After launching you know nothing about what the child found. Never fabricate or predict the child's results in any format before the tool result returns.

## When NOT to use
- For a single quick lookup you can do faster yourself.
- When the task needs context only you hold and cannot be conveyed in a prompt.
- To break a large task into pieces you should instead do in one turn.

## Foreground or background
By default the child runs in the foreground: this call returns the child's answer inside the current turn, so use it when your next step needs what the child finds.
Set run_in_background to true only when the work is independent of what you do next AND does not judge code you are about to modify. Read-only background children still read the shared tree as it moves, so reviews or verification over edits you are making must run in the foreground. Writing children cannot run in the background on the shared tree: keep them in the foreground or pass isolation \"worktree\" (which branches from HEAD and does not see uncommitted edits). Once a child is in the background, do not poll it, sleep on it, or read its transcript to check progress — keep working or answer the user, and you will be told when it ends.

Input: {description: short 3-5 word label, prompt: the task, subagent_type?: agent type (defaults to general-purpose), isolation?: \"none\" | \"worktree\" (default none), run_in_background?: boolean (default false), resume?: child session id to continue, timeout_secs?: wall-clock ceiling}.";

impl Tool for DelegationTool {
    fn name(&self) -> &str {
        NAME
    }
    fn description(&self) -> &str {
        DESCRIPTION
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "description": {
                    "type": "string",
                    "description": "A short (3-5 word) description of the task"
                },
                "prompt": {
                    "type": "string",
                    "description": "The task for the agent to perform"
                },
                "subagent_type": {
                    "type": "string",
                    "description": "The type of specialized agent to use; defaults to general-purpose"
                },
                // A background child is offered only because the fleet strip
                // can stop one: the model must never start work the user has
                // no way to end.
                "run_in_background": {
                    "type": "boolean",
                    "description": "Run this agent in the background. The call returns at once with the child session id, and the child's ending reaches you as a notification on a later turn."
                },
                "isolation": {
                    "type": "string",
                    "enum": ["none", "worktree"],
                    "description": "Where the child runs; \"none\" shares the parent tree, \"worktree\" uses a per-child fence. Defaults to none."
                },
                "resume": {
                    "type": "string",
                    "description": "A child session id to continue instead of starting a new child. Its earlier turns are already on disk, so this appends to that conversation rather than paying for the same work twice."
                },
                "timeout_secs": {
                    "type": "integer",
                    "description": "Optional wall-clock ceiling in seconds (floored at 3600s; use only to extend longer runs)."
                }
            },
            "required": ["description", "prompt"]
        })
    }
    fn execute(&self, ctx: ToolCtx, input: Value) -> PFut<'_, Result<Value, ToolError>> {
        let registry = Arc::clone(&self.registry);
        Box::pin(async move {
            // Default to the workhorse when the model omits the type, so a
            // plain delegation does not have to name a type.
            let subagent_type = input
                .get("subagent_type")
                .and_then(|v| v.as_str())
                .unwrap_or("general-purpose")
                .to_string();
            let resolve_ctx = ResolveCtx::default().with_denied(ctx.denied_agents.iter().cloned());
            // Resolve here for the deny check + a fast, useful error; the
            // runtime re-resolves to materialize the child (same registry).
            // The resolved def also carries the badge color surfaced in the
            // tool result so the TUI can color the teammate header + fold
            // summary without a second lookup.
            let def = registry
                .resolve(&subagent_type, &resolve_ctx)
                .map_err(|e| ToolError::Failed(resolve_err_msg(e)))?;
            let prompt = input
                .get("prompt")
                .and_then(|v| v.as_str())
                .ok_or_else(|| ToolError::InvalidInput("agent: prompt (string) required".into()))?
                .to_string();
            let summary = input
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or(&subagent_type)
                .to_string();
            let run_in_background = input
                .get("run_in_background")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let isolation = input
                .get("isolation")
                .and_then(|v| v.as_str())
                .unwrap_or("none")
                .to_string();
            let mut args = SpawnArgs::new(subagent_type.clone(), prompt, summary);
            args.isolation = isolation;
            args.run_in_background = run_in_background;
            args.resume = input
                .get("resume")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            args.timeout_secs = delegation_ceiling(&input);
            args.trace = ctx.trace;
            let Some(handle) = ctx.spawn_handle.as_ref() else {
                return Err(ToolError::Failed(
                    "agent: no spawn port wired on this dispatch".into(),
                ));
            };
            match handle.spawn(&ctx, args).await {
                Ok(outcome) => Ok(build_tool_result(
                    outcome,
                    def.color.as_deref(),
                    &subagent_type,
                )),
                Err(failure) => Err(ToolError::Failed(spawn_failure_msg(failure))),
            }
        })
    }
    fn is_destructive(&self) -> bool {
        false
    }
    fn is_read_only(&self) -> bool {
        // The child bears its own mutations; the parent tool only orchestrates.
        true
    }
    fn can_run_concurrently(&self, input: &Value) -> bool {
        let isolation = input
            .get("isolation")
            .and_then(|v| v.as_str())
            .unwrap_or("none");
        if isolation == "worktree" {
            return true;
        }
        let subagent_type = input
            .get("subagent_type")
            .and_then(|v| v.as_str())
            .unwrap_or("general-purpose");
        self.registry
            .resolve(subagent_type, &ResolveCtx::default())
            .is_ok_and(|def| def.read_only)
    }
    fn requires_approval(&self) -> bool {
        // Permission is enforced via the Agent(x) deny rule at resolve time,
        // not an Ask gate on every call.
        false
    }
}

/// Minimum wall-clock ceiling honored when a caller passes timeout_secs so a
/// model estimate cannot cut a healthy long-running delegation short.
const MIN_DELEGATION_CEILING_SECS: u64 = 3600;

/// The wall-clock ceiling this call asks for, floored at the default 3600s
/// safety ceiling so a model estimate only extends longer runs.
fn delegation_ceiling(input: &serde_json::Value) -> Option<u64> {
    input
        .get("timeout_secs")
        .and_then(|v| v.as_u64())
        .filter(|secs| *secs > 0)
        .map(|secs| secs.max(MIN_DELEGATION_CEILING_SECS))
}

/// Surface a resolve error as the message the model sees: an unknown type
/// lists the registered set so the model can retry; a denial says so by name.
fn resolve_err_msg(e: AgentError) -> String {
    match e {
        AgentError::NotFound {
            requested,
            available,
        } => format!(
            "agent: type {requested:?} is not registered; available types: {}",
            available.join(", "),
        ),
        AgentError::PermissionDenied { denied_type } => {
            format!("agent: type {denied_type:?} is denied by a permission rule")
        }
    }
}

/// Map a spawn rejection to a message. A budget or capability denial is
/// policy; recursion or fence failure is a wiring/depth issue; a boundary the
/// store refused is an unwritable session directory; unknown agent is a rare
/// registry race the model can retry.
fn spawn_failure_msg(f: SpawnFailure) -> String {
    match f {
        SpawnFailure::BudgetExceeded => "agent: spawn rejected: token budget exceeded".into(),
        SpawnFailure::CapabilityDenied => {
            "agent: spawn rejected: capability denied (or background spawn unsupported)".into()
        }
        SpawnFailure::Recursive => "agent: spawn rejected: recursion depth cap reached".into(),
        SpawnFailure::FenceFail => "agent: spawn rejected: worktree fence failed".into(),
        // The boundary that can fail holds three records: the child's own, the
        // parent's spawn, and the parent's return. Naming one of them would
        // name a file rather than the cause, and all three have the same fix.
        SpawnFailure::BoundaryWriteFailed => {
            "agent: spawn rejected: the delegation could not be recorded".into()
        }
        SpawnFailure::UnknownAgent => "agent: spawn rejected: type no longer registered".into(),
        SpawnFailure::ConcurrencySaturated => {
            "agent: spawn rejected: concurrent-spawn cap saturated, retry next turn".into()
        }
        SpawnFailure::SharedTreeWriter => {
            "agent: spawn rejected: this child can write into the shared tree, so it cannot run \
             in the background; start it without run_in_background, or pass isolation worktree \
             on this call so its edits stay separate"
                .into()
        }
        SpawnFailure::ShuttingDown => {
            "agent: spawn rejected: the session host is shutting down".into()
        }
        SpawnFailure::ConstructionFailed => {
            "agent: spawn rejected: the child failed to start".into()
        }
        SpawnFailure::TimedOut { secs } => format!(
            "agent: the delegation hit its {secs}s ceiling and was stopped; \
             report what it produced and re-delegate with a longer ceiling \
             or a narrower task"
        ),
        SpawnFailure::InvalidResumeTarget { reason } => format!(
            "agent: spawn rejected: cannot resume that session: {reason}; \
             resume needs the child session id of a delegation this session \
             started, and a child still running cannot be continued"
        ),
        SpawnFailure::ExternalFailed { reason } => {
            format!("agent: the external child failed: {reason}")
        }
    }
}

/// Build the tool_result JSON from a spawn outcome. A foreground outcome
/// carries the child's summary text, session id (the result ref for
/// follow-up), terminal status, and usage; an empty summary gets a placeholder
/// so the parent does not read an empty summary as a finished answer, and a
/// summary past the two-thousand-token inline budget keeps its head and tail
/// with a spill pointer naming the child. A background outcome carries no
/// usage or terminal status; its content says the result arrives later as a
/// turn-boundary notification.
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

fn build_tool_result(outcome: SpawnOutcome, color: Option<&str>, subagent_type: &str) -> Value {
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
    // own field, so the child's answer stays verbatim. One-shot readers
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
    // The badge color is surfaced so the TUI can color the teammate header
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
        // A future retrieval seam: a pointer the model could use to fetch the
        // child transcript without re-running the child. No reader exists
        // today, so it is not a live path — kept on the envelope so a later
        // retrieval tool can wire it without a wire change.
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
/// ending instead.
pub(crate) fn orphaned_result(child: &str, status: &str, summary: &str) -> Value {
    build_tool_result(
        SpawnOutcome::foreground_without_usage(child, status, summary),
        None,
        "general-purpose",
    )
}

#[cfg(test)]
mod tests;
