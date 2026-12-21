//! The session log's event vocabulary: every variant a durable record can
//! carry and its compatibility contract with older logs.

use serde::{Deserialize, Serialize};

use super::PromptFingerprintFields;
use super::cas::CachedBlockDecision;
use super::cas::CachedModelView;
use super::cas::CachedRead;
use super::diff::ToolDiff;
use super::recap::RecapSource;
use super::recap::RecapUsage;
use super::verdicts::PermissionVerdict;
use super::verdicts::RunCompletionStatus;
use super::verdicts::TruncationSignal;
use super::{CompactionOrigin, ContextRecallMode, MemoryRecallOrigin, measured_by_default};
use crate::hook_types::{HookErrorKind, HookEventKind, HookVerdictKind};
use crate::ids::AgentId;
use crate::ids::{CheckpointId, EventId};

/// The payload of a SessionLogEntry. Tagged for JSONL. ToolResult carries call_id
/// linking to the ToolCall it answers — the pair invariant. PermissionDecision
/// carries the call_id of the tool call the verdict answers, closing the audit
/// gap where a verdict lived only in the transient transcript.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum SessionEvent {
    UserInput {
        text: String,
    },
    /// A logical turn boundary appended at the model-call entry, so every
    /// turn carries one even without a TurnUsage. Readers group turns on
    /// this, not on UserInput; old logs have none and group on UserInput.
    /// call_in_turn is 0 at the boundary; the step index lives on TurnUsage.
    #[serde(rename = "TurnStarted")]
    TurnStarted {
        #[serde(default)]
        turn: u32,
        #[serde(default)]
        call_in_turn: u32,
    },
    /// A user-role message the runner injects for control purposes (e.g. the
    /// "resume directly" nudge after a token-cap truncation), not authored by
    /// the human. Reaches the model like UserInput, but hosts skip it when
    /// folding to the readable transcript so the user never sees the nudge.
    #[serde(rename = "MetaUser")]
    MetaUser {
        text: String,
    },
    /// A user message the human queued while a run was in flight, drained +
    /// appended at the next turn boundary.
    /// The durable text is the user's bare input (the transcript shows it
    /// verbatim, like UserInput). The model input assembly wraps it with a
    /// framing note so the model reads it as a mid-work interjection
    /// ("continue your current task and address it"), not a fresh
    /// instruction that drops the in-flight task.
    #[serde(rename = "MidTurnInput")]
    MidTurnInput {
        text: String,
        /// Frontend queue identity when this input originated there. Absent
        /// for legacy logs and internal steering messages.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pending_input_id: Option<u64>,
    },
    /// A per-turn recall of memory entries the runner injects as a user-role
    /// system-reminder attachment at the conversation tail, not authored by
    /// the human. The keys field carries the injected memory file stems so the
    /// next turn recall can dedup-scan the transcript. The checkpoint
    /// planner disposes this as Summarized so compaction folds it out of the
    /// assembled context, which makes injected-key scanning naturally reset with
    /// no explicit clear.
    #[serde(rename = "MemoryRecall")]
    MemoryRecall {
        text: String,
        #[serde(default)]
        keys: Vec<String>,
        /// The recall payload size in bytes (text.len()), recorded inline so
        /// the self-evolution loop can query per-turn recall cost from the
        /// durable log without re-reading + re-measuring the text — the
        /// recall footprint is a cost dimension (how much memory context the
        /// runner attaches each turn). Old logs deserialize to 0.
        #[serde(default)]
        bytes: u32,
        /// How long the recall step took, in milliseconds, measured from the
        /// start of candidate selection through rendering the payload that is
        /// appended with this event. Old logs carry none and deserialize to
        /// absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        /// Which recall path wrote the event; older logs carry none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<MemoryRecallOrigin>,
    },
    /// A per-turn skill listing injected as a user-role attachment, carrying
    /// descriptions only; bodies load on demand. Compaction folds it as
    /// Summarized, and a turn skips injecting it while a listing survives, so
    /// it re-surfaces after compaction with no provider-side clear.
    #[serde(rename = "SkillListing")]
    SkillListing {
        text: String,
        /// Payload size in bytes (text.len()), inline for cost queries. Old
        /// logs deserialize to 0.
        #[serde(default)]
        bytes: u32,
        /// Fingerprint of the announced descriptor set; a surviving listing
        /// with the current hash skips re-announce. 0 in old logs.
        #[serde(default)]
        content_hash: u64,
    },
    /// An invoked skill's body, appended beside the directive the model
    /// reads. It is excluded from the folded span and revived after
    /// compaction, so guidance survives a boundary. untrusted marks bodies
    /// the assembly must frame; agent_id is None on the host and set when a
    /// forked child invoked.
    #[serde(rename = "SkillBody")]
    SkillBody {
        skill_name: String,
        content: String,
        #[serde(default)]
        agent_id: Option<AgentId>,
        #[serde(default)]
        untrusted: bool,
    },
    AssistantMessage {
        text: String,
        /// Reasoning text that preceded this assistant message, if any. The
        /// raw Reasoning events stay in the log for replay fidelity; this
        /// field gives a reader a single-source view of the thinking attached
        /// to the message so a host can render a collapsed block
        /// without scanning for sibling Reasoning events. None when the
        /// model emitted no reasoning.
        #[serde(default)]
        thinking: Option<String>,
    },
    /// One streamed chunk of an assistant message, kept for live display and
    /// mid-stream resumability. The authoritative AssistantMessage lands at
    /// turn end and subsumes it, so assembly skips deltas.
    AssistantTextDelta {
        text: String,
    },
    ToolCall {
        /// The id the matching ToolResult answers. A model-issued call carries
        /// the provider's id (for example toolu_01...); a command the user
        /// typed carries one the host derives from the log entry that
        /// recorded it. Unique within the log, and not an EventId.
        call_id: String,
        tool: String,
        input: serde_json::Value,
    },
    ToolResult {
        /// The call_id this result answers (matches a ToolCall.call_id).
        call_id: String,
        output: serde_json::Value,
        /// Wall-clock duration of the tool call this result answers, in ms.
        /// Inline, not in a separate file, so /trajectory's latency dimension
        /// survives
        /// resume + export + the self-evolution loop's re-reads; old logs
        /// deserialize to 0. Zero when the host did not time the call.
        #[serde(default)]
        duration_ms: u64,
        /// Wall-clock start of the tool call in epoch milliseconds. Absent on
        /// logs written before it was recorded and for results that never ran.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        started_at_ms: Option<u64>,
        /// The file change a write-style tool produced, when it carried one.
        /// Absent for a non-file call and for old logs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diff: Option<ToolDiff>,
    },
    /// Per-turn LLM usage and model for the trajectory cost and cache views.
    /// Primitive fields keep the context crate a leaf. turn and call_in_turn
    /// let a reader group retries without deriving turn boundaries; old logs
    /// deserialize with zeros and false.
    #[serde(rename = "TurnUsage")]
    TurnUsage {
        #[serde(default)]
        turn: u32,
        #[serde(default)]
        call_in_turn: u32,
        #[serde(default)]
        input_tokens: u64,
        #[serde(default)]
        output_tokens: u64,
        #[serde(default)]
        cache_read_input_tokens: u64,
        #[serde(default)]
        cache_write_input_tokens: u64,
        #[serde(default)]
        reasoning_tokens: u64,
        #[serde(default)]
        model: String,
        /// True when this call was a length-recovery continuation, so retry cost
        /// is isolable per call. False for the terminal call and old logs.
        #[serde(default)]
        recovery: bool,
        /// The effort level actually sent, or None when no effort parameter
        /// was sent or the log predates the field. A string keeps the context
        /// crate a serde-only leaf; unknown is None, never a fake default.
        #[serde(default)]
        effort: Option<String>,
        /// Whether this call's endpoint reported the inclusive input total.
        /// A tally rebuilt from the log treats an unreported count as unknown,
        /// not zero. False for old logs; the next two default the same way.
        #[serde(default)]
        input_reported: bool,
        /// Whether this call's endpoint reported the cache-read count.
        #[serde(default)]
        cache_read_reported: bool,
        /// Whether this call's endpoint reported the cache-write count.
        #[serde(default)]
        cache_write_reported: bool,
        /// Whether the build wrote the block-store view record. False on an old
        /// log, where a reader reports the model view as unknown.
        #[serde(default)]
        cas_recorded: bool,
        /// True for a compaction pass's spend: it joins the session account
        /// and stays out of per-turn figures. False on older logs.
        #[serde(default)]
        compaction: bool,
    },
    /// The request-prefix digests the last model call carried: whole system
    /// prompt, per-section digests, and tool schema set. Written beside
    /// TurnUsage so a reopened session names an upgraded prompt or tool change.
    #[serde(rename = "PromptFingerprint")]
    PromptFingerprint(PromptFingerprintFields),
    /// A reward-loop observation: redundant + blind-retry counts flagged this
    /// batch. Durable so a later dream can scan cross-session reward trends
    /// from the trajectory log without re-deriving from the in-memory tracker
    /// (which is process-scoped and lost on exit). Old logs deserialize to 0.
    #[serde(rename = "RewardObservation")]
    RewardObservation {
        #[serde(default)]
        redundant: u32,
        #[serde(default)]
        retry_after_error: u32,
    },
    /// A hook signal recorded for audit and self-evolution, covering every
    /// verdict except a bare Allow, which absence implies. verdict is the
    /// effective result; a fault carries Deny with its cause in error
    /// separately. Names attribute the signal; coordinates are optional.
    #[serde(rename = "HookSignal")]
    HookSignal {
        #[serde(default)]
        event: HookEventKind,
        #[serde(default)]
        verdict: HookVerdictKind,
        #[serde(default)]
        error: Option<HookErrorKind>,
        #[serde(default)]
        reason: String,
        #[serde(default)]
        hook_name: String,
        #[serde(default)]
        tool_name: Option<String>,
        #[serde(default)]
        triggered_event: Option<HookEventKind>,
        #[serde(default)]
        turn: Option<u32>,
        #[serde(default)]
        call_in_turn: Option<u32>,
    },
    Reasoning {
        text: String,
    },
    /// Marks a context boundary; the checkpoint holds the plan + summary.
    /// The token counts bracket the fold in full-request terms: the last
    /// provider measurement when one exists, else the assembled prompt, tools,
    /// memory, and selected transcript before and after. Old logs carry the
    /// transcript-only estimate under the same fields and still deserialize;
    /// a log without counts reads zero. The duration is how long the
    /// compaction ran; old logs carry none and the field is omitted when
    /// serialising. The origin names the path that requested the pass; old
    /// logs carry none and the field is omitted when serialising.
    CompactionBoundary {
        checkpoint: CheckpointId,
        #[serde(default)]
        pre_tokens: u64,
        #[serde(default)]
        post_tokens: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<CompactionOrigin>,
    },
    /// A compaction summary of the Summarized events (raw events stay in log).
    Summary {
        text: String,
    },
    /// An approval card shown to the user; call_id names the ToolCall it asks
    /// about. A card answered is followed by PermissionDecision; one cancelled
    /// or abandoned leaves the ask as the only audit record. Nothing acts on it.
    PermissionAsked {
        call_id: String,
        tool: String,
        /// The autonomy level of the ask (glance / confirm), absent in logs
        /// written before tiers were recorded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tier: Option<String>,
    },
    /// A durable permission verdict: the human approved or denied a tool call.
    /// call_id links to the ToolCall the verdict answers. scope is the lifetime
    /// the answer kept (once / session / workspace), so the audit trail records
    /// not just the yes/no but how far the consent reaches. This event
    /// is audit-only: readers skip it (the approval popup + its resolution
    /// are already visible in the transcript; this is the durable record).
    PermissionDecision {
        call_id: String,
        tool: String,
        verdict: PermissionVerdict,
        scope: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        validator: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// The autonomy level of the ask this verdict answers (glance /
        /// confirm). Absent in older logs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tier: Option<String>,
        /// How the call was resolved: a human answer or an automatic countdown
        /// the glance level allowed. Absent in older logs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resolution: Option<String>,
    },
    /// A turn interrupted mid-flight (crash or forced abort) about to be
    /// re-driven from the log. Lands first in the recovery turn so a replay
    /// sees the boundary and never joins partial deltas to regenerated text;
    /// readers show it as a visible notice.
    TurnAborted {
        /// A human-readable reason: process crash, forced abort, etc.
        reason: String,
    },
    /// The terminal record of one turn: answered, handed off, or stopped.
    /// ms sums the drive legs where those loops ran, excluding waits between
    /// them; a turn that ended without a loop carries no duration.
    #[serde(rename = "RunCompleted")]
    RunCompleted {
        #[serde(default)]
        ms: Option<u64>,
        /// How the turn ended. Absent in old logs, where the result is unstated.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<RunCompletionStatus>,
        /// Time spent inside model calls that streamed reasoning. Absent when
        /// no step reported it and in older logs; never substitute the turn.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_ms: Option<u64>,
        /// When the turn ended, in Unix epoch milliseconds. Absent in old logs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        completed_at_ms: Option<u64>,
    },
    /// The per-turn truncation verdict. Persisted so the session log carries
    /// trajectory-grade data: every completed turn and every recovery
    /// iteration records whether the provider cut the reply at the token cap,
    /// which signal detected it, the raw and normalized finish reason, the
    /// token counts (server-reported and self-counted), and how many recovery
    /// attempts the drive loop made. Three emission points: when recovery
    /// fires (recovery_fired true), when recovery is exhausted, and on a
    /// clean success — so a replay sees one verdict per turn plus one per
    /// recovery iteration.
    TruncationVerdict {
        /// The provider's finish_reason before dialect normalization
        /// (max_tokens, MAX_TOKENS, length, stop) — the raw dialect the
        /// provider spoke, preserved so trajectory analysis can see which
        /// gateway spelling triggered the cut.
        raw_finish_reason: Option<String>,
        /// The finish_reason after dialect normalization (length / stop / ...).
        normalized_reason: Option<String>,
        /// Which silent-truncation signal fired, or None when the provider
        /// signaled the cap-cut directly.
        signal: TruncationSignal,
        /// Server-reported output tokens for the turn. Zero when the provider
        /// did not report usage (common for streaming proxies).
        server_output_tokens: u32,
        /// Self-counted output tokens via the shared Tokenizer. Cross-checks
        /// the server count and covers the case where the proxy omitted usage.
        self_count_output_tokens: u32,
        /// The per-step output cap the request ran under. A retried turn that
        /// escalated records a larger value on its later verdicts than its
        /// first, so this is the cap for the step, not a constant per turn.
        max_output_tokens: u32,
        /// How many length-recovery attempts the drive loop made so far.
        recovery_attempts: u32,
        /// Whether this verdict records a recovery that fired (true) or a
        /// terminal state (false — recovery exhausted or clean success).
        recovery_fired: bool,
    },
    /// A worktree session began (EnterWorktree). The cwd + sandbox fence
    /// narrowed to the worktree path at this point; a replay that consumes
    /// the event re-narrows to restore the execution environment (resume
    /// consumption is a separate, deferred task — the record lands now so
    /// the log is reproducible, never silent on the switch).
    #[serde(rename = "WorktreeEnter")]
    WorktreeEnter {
        slug: String,
        path: String,
        branch: String,
        /// The HEAD commit at enter (baseline for change-counting on exit).
        head_commit: Option<String>,
    },
    /// A worktree session ended (ExitWorktree). action is keep (worktree +
    /// branch preserved), remove (both deleted), remove-incomplete (the
    /// directory was deleted and the branch with its creation record was
    /// kept), or cleanup-pending (the registration is gone and the directory
    /// with its branch was kept, recorded so a later removal finishes it). A
    /// replay re-narrows then restores, mirroring enter.
    #[serde(rename = "WorktreeExit")]
    WorktreeExit {
        action: String,
        path: String,
    },
    /// A prompt-cache break at the agent loop (after a provider response).
    /// Carries the attributed cause: "compact", "model-switch", a per-section
    /// system-prompt cause ("system-static-changed", "system-active-rules-changed",
    /// "system-memory-index-changed", "system-project-context-changed",
    /// "system-agent-directory-changed", "system-mcp-instructions-changed",
    /// "system-date-changed", "system-prompt-changed"), "tools-changed",
    /// "retention-demoted", "turn-reasoning-strip", "ttl-expired", or
    /// "unknown". Recorded when cache_read falls below the shared prefix
    /// min(prev, current) input. A resumed session compares against the
    /// persisted PromptFingerprint, so a post-upgrade prompt or tool change is
    /// named; with no fingerprint only an idle gap can be attributed.
    CacheBreak {
        cause: String,
        /// Previous call's reported input tokens, the baseline compared against.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prev_input_tokens: Option<u64>,
        /// Current call's reported input tokens.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_tokens: Option<u64>,
        /// Current call's reported cache-read tokens.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_read_tokens: Option<u64>,
        /// Expected shared prefix minus the current cache read, in tokens.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shortfall_tokens: Option<u64>,
        /// Idle gap before the call, present only for an expired TTL.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        idle_ms: Option<u64>,
        /// Distinct inline payloads folded on this turn, present only when one folded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        folded_payloads: Option<u32>,
    },
    /// One conversation search answer and how much it recalled. compacted
    /// matches counts folded query hits for a query, folded rows in range for
    /// turns, and 1 or 0 for a stored call read; catalog requests and a
    /// missing-result notice omit it.
    ContextRecall {
        mode: ContextRecallMode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        compacted_matches: Option<u32>,
        /// Size in bytes of the answer the model received.
        #[serde(default)]
        bytes: u32,
    },
    /// The frozen per-block retention decisions the assembly used, recorded
    /// whenever they change. A resumed session restores them so its first
    /// request reuses the bytes the previous process sent. The model name
    /// lets a reader discard a map written before a model switch.
    #[serde(rename = "CacheDecisions")]
    CacheDecisions {
        #[serde(default)]
        decisions: Vec<CachedBlockDecision>,
        #[serde(default)]
        model: String,
    },
    /// The inline payloads a fold batch replaced, recorded before the
    /// request that carried the stubs. A resumed session restores them
    /// additively: a later block-decision map states block tiers only.
    /// The model name lets a reader discard rows from an older model.
    #[serde(rename = "PayloadFolds")]
    PayloadFolds {
        #[serde(default)]
        folds: Vec<CachedBlockDecision>,
        #[serde(default)]
        model: String,
    },
    /// The forms one assembly carried from the block store. Written once the
    /// turn's usage lands, so a replay states what the request carried
    /// without re-running the retention decisions. The unit names what the
    /// token figures count in, so a reader labels a byte count as one.
    #[serde(rename = "CasModelView")]
    CasModelView {
        #[serde(default)]
        assembly_id: u64,
        #[serde(default)]
        views: Vec<CachedModelView>,
        #[serde(default)]
        estimate_unit: String,
    },
    /// Reads of stored results this session issued, written by the reader at
    /// the read so the record names the session that asked. It lands before
    /// the tool result that answers the read, because the bytes are in hand
    /// first and the answer is assembled after. The log states what the model
    /// read, not only what the request carried.
    #[serde(rename = "CasRead")]
    CasRead {
        #[serde(default)]
        reads: Vec<CachedRead>,
    },
    /// A parent runner spawned a sub-agent. The durable boundary so a parent
    /// log replay reconstructs the spawn and its config; the child's turns live
    /// in the child's own sidechain log. Fields are wire-stable primitives. The
    /// runtime serializes its typed isolation and policy to strings at append.
    #[serde(rename = "SubagentSpawn")]
    SubagentSpawn {
        child_session_id: String,
        subagent_type: String,
        #[serde(default)]
        prompt_summary: String,
        #[serde(default)]
        isolation: String,
        #[serde(default)]
        policy: String,
        /// What initiated the spawn. The string model: plus a call id marks a
        /// delegation; system: plus a hook name marks a service or gate. Empty on
        /// older events, where a reader attributes the spawn to the nearest unclaimed call.
        #[serde(default)]
        trigger_source: String,
        /// Whether the child runs in the background or blocks the parent; read
        /// at spawn so replay never infers it from result and return order.
        #[serde(default)]
        run_in_background: bool,
    },
    /// A spawned sub-agent returned. The status string drives retry policy
    /// (timeout retries, killed does not); summary is the inline result the
    /// parent model reads; result_ref points at the child log for the full
    /// transcript; the usage fields mirror TurnUsage so the parent can
    /// reattribute the child's token cost without importing the provider
    /// Usage type (keeps context a leaf). The three reported flags mirror
    /// UsageProvenance for the same leaf reason: the parent folds the child's
    /// cache-account completeness into its own rather than re-deriving it.
    #[serde(rename = "SubagentReturn")]
    SubagentReturn {
        child_session_id: String,
        status: String,
        #[serde(default)]
        summary: String,
        #[serde(default)]
        result_ref: String,
        #[serde(default)]
        input_tokens: u64,
        #[serde(default)]
        output_tokens: u64,
        #[serde(default)]
        cache_read_input_tokens: u64,
        #[serde(default)]
        cache_write_input_tokens: u64,
        #[serde(default)]
        reasoning_tokens: u64,
        /// Whether the child's endpoint reported the inclusive input total.
        /// Defaults to false so a log that predates the field reads as unknown
        /// rather than as a complete zero; the other two flags default the
        /// same way.
        #[serde(default)]
        input_reported: bool,
        /// Whether the child's endpoint reported the cache-read count.
        #[serde(default)]
        cache_read_reported: bool,
        /// Whether the child's endpoint reported the cache-write count.
        #[serde(default)]
        cache_write_reported: bool,
        /// Tool calls executed inside the child session across its full
        /// trajectory, or 0 on logs that predate this field.
        #[serde(default)]
        tool_calls: u32,
        /// Semantic tool failures inside the child session across its full
        /// trajectory.
        #[serde(default)]
        tool_failures: u32,
        /// Wall-clock span of the child session in milliseconds.
        #[serde(default)]
        duration_ms: u64,
        /// Whether the writer measured the child's tool counts and span. A
        /// return written for a child whose log could not be read carries
        /// zeroes it did not measure, and a reader counts those as unknown
        /// rather than as a child that ran no tools. Defaults to true: a
        /// return written before the field existed carried the figures its
        /// writer measured, so an absent field must not discard them.
        #[serde(default = "measured_by_default")]
        ledger_measured: bool,
        /// Whether a restart scan wrote this return for a delegation an
        /// earlier host left open. Neither the status nor the summary can say
        /// so: both carry text that a live ending or the child's own answer
        /// can also produce, and only this flag records who wrote the
        /// boundary.
        #[serde(default)]
        orphaned: bool,
        /// Watchdog or budget axis that stopped this child, or None when it
        /// ended normally.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cut_axis: Option<String>,
        /// Whether the child entered a tool-disabled soft wrap-up turn.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        soft_wrapped: Option<bool>,
        /// When soft wrap-up ran, whether non-empty assistant output was
        /// recovered before termination.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wrap_rescued: Option<bool>,
        /// Effective token spend weighted by the active cost model.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effective_tokens: Option<u64>,
    },
    /// This session was delegated to by the named parent: the child side of
    /// the delegation boundary, written as the child session's first durable
    /// record. The parent records the same act as SubagentSpawn; the child
    /// carries it in its own log so its lineage outlives a missing descriptor.
    #[serde(rename = "ChildDelegated")]
    ChildDelegated {
        parent_session_id: String,
        subagent_type: String,
    },
    /// A sub-agent notification injected into the parent's context at a turn
    /// boundary. child_session_id pins which child finished; summary is the
    /// text the parent model reads (subagent type + terminal status + the
    /// child's own result line) so the parent can act on the result without
    /// re-reading the child transcript. turn + order are best-effort anchors
    /// for replay ordering; the event-log order is authoritative (as with
    /// SubagentReturn), so a zero is acceptable when the caller lacks the
    /// counters. topic names why the notification exists, in the vocabulary of
    /// NotificationTopic; child_session_id names what produced it, which is a
    /// child session for a subagent and a task number for a background command.
    #[serde(rename = "NotificationInjected")]
    NotificationInjected {
        child_session_id: String,
        turn: u32,
        order: u32,
        topic: String,
        #[serde(default)]
        summary: String,
        /// The stored raw output the summary names, when the producer kept
        /// any above the model's bound. The reclaim pass reads the addresses
        /// from the durable record, so a block named only by a value that
        /// never reached the log would be released while the summary still
        /// points the model at it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        capture: Option<serde_json::Value>,
    },
    /// Timing for one model call, recorded by the agent loop for latency
    /// analysis. The round-trip index is 1-based, matching TurnUsage. ttft and
    /// decode are absent when the stream produced no first token (an aborted
    /// or failed call), and total is the whole request wall time either way.
    #[serde(rename = "ModelStepTiming")]
    ModelStepTiming {
        turn: u32,
        step: u32,
        total_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ttft_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decode_ms: Option<u64>,
        /// Time the stream spent inside its reasoning blocks, summed over the
        /// blocks it closed. None when it closed none (the provider sent no
        /// reasoning, or the call ended inside one): an unfinished block is not
        /// a measurement, and zero would claim the model thought for no time.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_ms: Option<u64>,
        /// Time the stream spent inside its output blocks (reply text and tool
        /// call arguments), summed the same way.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response_ms: Option<u64>,
        /// Time the host spent preparing the request before it left.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prepare_ms: Option<u64>,
        /// Time from sending the request to its first response event.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        headers_ms: Option<u64>,
        /// The serialized size of the request body in bytes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_bytes: Option<u64>,
    },
    /// Recorded when the user clears the conversation context. prior_turn is
    /// the model-call turn count at the moment of the clear, so a replay can
    /// place the boundary without re-deriving it from event order.
    #[serde(rename = "ContextCleared")]
    ContextCleared {
        prior_turn: u32,
    },
    /// Written before a recap request leaves the host, so a crash cannot cause
    /// the same work to be summarized and billed twice on the next start. The
    /// pair of ids is the dedup key: the last user event the attempt is about
    /// and the event its input snapshot ended at. An attempt with no later
    /// AwayRecap has an outcome this log cannot state — not a failure.
    #[serde(rename = "RecapAttempt")]
    RecapAttempt {
        last_user_event: EventId,
        as_of_event: EventId,
        source: RecapSource,
        model: String,
    },
    /// A recap the host wrote while the user was away, or when an idle session
    /// was reopened: a bounded model summary of where the work stands. The text
    /// is display-only — model input assembly skips it, so it can never act as
    /// a user instruction or as evidence that work finished.
    #[serde(rename = "AwayRecap")]
    AwayRecap {
        text: String,
        last_user_event: EventId,
        as_of_event: EventId,
        source: RecapSource,
        model: String,
        /// Absent when the endpoint reported nothing about the request.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<RecapUsage>,
    },
    /// An event kind this build does not know (written by a newer version).
    /// Lets an old binary read a newer log instead of failing the whole
    /// session read on one unrecognized line. A truly corrupt line also
    /// deserializes to Unknown rather than raising Corrupt, so callers
    /// should count Unknown events and surface the count.
    #[serde(other)]
    Unknown,
}
