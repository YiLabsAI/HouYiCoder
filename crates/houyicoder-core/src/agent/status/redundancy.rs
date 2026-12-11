//! Redundant tool-call detection — a harness self-evolution observer.
//!
//! The model sometimes re-issues a tool call whose input matches a prior call
//! with no intervening write to the affected path: a context-loss re-read
//! (compaction dropped the prior result), a cognitive loop, or — strongest
//! signal — two identical calls in one assistant message before either
//! executes. These are reward targets for self-evolution (a prompt/skill
//! nudge), not security gates: the tracker records + logs; a future
//! /trajectory pane surfaces the pattern, a future PreToolUse Feedback can
//! steer the model.
//!
//! Wiring is independent of the user-configurable hook registry: the hook
//! fire points (run_pre_tool_use_gate, fire_post_tool_use) early-return when
//! no hooks are registered, so a tracker hung off them would silently never
//! run in most sessions. Instead the runner calls check_batch / record
//! directly at the same lifecycle points (resolve_turn before the gate;
//! execute_partitioned next to fire_post_tool_use). See the plan's
//! "intentional choice" note: check runs BEFORE the gate, so Deny/Feedback/
//! Ask-removed calls are still checked — the model DID emit a duplicate;
//! the block is downstream and does not erase the cognitive signal.
//!
//! Identity: the tracker assigns a monotonic seq per EXECUTED call (record),
//! not per turn (turn is not threaded into the tool path, and replaying the
//! session log to count a turn is O(n)). "the Nth tool call since the last same-input call" is
//! more actionable than turn distance anyway. check_batch reads self.seq
//! (no mutation); record increments it.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};

use serde_json::Value;

use crate::observability::evolution::{
    REDUNDANCY_INPUT_PREVIEW_CAP, REDUNDANCY_RECORDS_CAP, RedundancyKind, RedundantCall,
};
use crate::observability::truncate_str;
#[cfg(test)]
use std::iter::once;

/// The normalized identity of an avoidable failure: the tool, its target (the
/// file path, the hook rule, or the command's leading shape), and the error
/// class. A run of the same signature with no intervening success is the agent
/// repeating a decision that already failed, which is the reward signal the
/// dream mines. See failure_signature.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FailureSignature {
    pub tool: String,
    pub target: String,
    pub class: String,
}

impl FailureSignature {
    /// How many consecutive same-signature failures read as the agent
    /// repeating an avoidable mistake rather than solving it. Two: a single
    /// failure is often a legitimate first attempt, a repeat with nothing
    /// changed is the learnable pattern.
    pub const COLLISION_THRESHOLD: u32 = 2;
}

/// Cap on the ledger so a very long session does not grow it without bound.
/// LRU-evict (drop a random-ish entry) when exceeded — the ledger is a
/// best-effort recent-calls index, not a complete history. 512 = enough for
/// a typical session's dedup window (most sessions < 500 tool calls);
/// lower = more false negatives on cross-batch redundancy (a call 300 calls
/// ago evicted before a repeat is caught); higher = more memory per process.
const LEDGER_CAP: usize = 512;

/// Tools whose execution changes file/memory state, so a later same-input
/// call after one of these is NOT redundant (the state changed). Tracked via
/// the global last-write seq — coarse (a write to file X exempts a re-read
/// of file Y) but false-negative-safe: it can only miss a redundant flag,
/// never raise a false one. Legacy save_memory and delete_memory are included
/// so resumed historical session logs correctly register state transitions.
const WRITE_TOOLS: &[&str] = &[
    "write",
    "edit",
    "multiedit",
    "memory_write",
    "memory_delete",
    "memory_archive",
    "memory_promote",
    "memory_demote",
    "save_memory",
    "delete_memory",
];

/// The outcome of a prior same-input call, recorded in the ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LastOutcome {
    Success,
    Error,
}

/// One ledger entry: the seq + outcome of the last call with this key.
#[derive(Debug, Clone, Copy)]
struct CallRecord {
    last_seq: u64,
    outcome: LastOutcome,
}

/// In-memory redundant-call detector. Held by the Runner behind a std Mutex
/// (the runner is &self everywhere; lock is held only for brief pure compute
/// + Vec push, never across an await — matches cancel / queued_input).
#[derive(Debug)]
pub struct RedundancyTracker {
    /// Monotonic counter, incremented once per EXECUTED call (record).
    seq: u64,
    /// Monotonic counter of flagged redundant calls (never resets, never
    /// caps). Used by observe_redundancy to compute "how many new flags
    /// landed in this batch" — the ring length saturates at the cap, so
    /// using records.len() as a delta base silently breaks after 256.
    flagged_total: u64,
    /// key -> last call's (seq, outcome). Best-effort recent-calls index.
    ledger: HashMap<u64, CallRecord>,
    /// Seq of the last write-tool call. A call whose last_seq >= this had no
    /// write after it -> redundant; last_seq < this -> state changed -> not.
    last_global_write_seq: u64,
    /// Capped ring of flagged redundant calls for the /trajectory pane.
    records: VecDeque<RedundantCall>,
    /// Count of blind retries: a same-input call re-issued after the prior
    /// same-input call failed, with no intervening write. This is the
    /// reward signal (agent decision: retrying a known-failed call without
    /// changing anything), distinct from fail_count (world state: a command
    /// failed). The dream gate keys on this, not fail_count.
    retry_after_error: u32,
    /// Tool names of recent blind retries, capped like the records ring.
    /// Used by observe_redundancy to append a real-time MetaUser warning
    /// so the agent course-corrects within the current query, not just in
    /// the next query after the dream writes a lesson.
    retry_tools: VecDeque<String>,
    /// The failure signature of the previous executed call, and how many
    /// consecutive calls have carried the same signature. A success, or a
    /// failure whose signature differs, resets the run to one. This counts
    /// same-class avoidable failures even when the inputs are not byte
    /// identical (a re-issued edit with a shifted offset, a hook block on the
    /// same rule), which the byte-equal ledger above cannot see.
    collision_run: Option<FailureSignature>,
    collision_count: u32,
    /// Highest collision count reached this session among signatures that met
    /// the threshold, kept as the reward signal the dream gate keys on. The
    /// running count resets on recovery, so storing the peak lets a burst that
    /// later recovered still arm the gate once.
    collision_peak: u32,
    /// Signatures that reached the collision threshold, with their counts, for
    /// the reward snapshot to render.
    failure_collisions: HashMap<FailureSignature, u32>,
}

impl Default for RedundancyTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl RedundancyTracker {
    pub fn new() -> Self {
        Self {
            seq: 0,
            flagged_total: 0,
            ledger: HashMap::new(),
            last_global_write_seq: 0,
            records: VecDeque::new(),
            retry_after_error: 0,
            retry_tools: VecDeque::new(),
            collision_run: None,
            collision_count: 0,
            collision_peak: 0,
            failure_collisions: HashMap::new(),
        }
    }

    /// Count of blind retries (same-input call after a prior same-input
    /// failure, no intervening write). The reward-dream gate keys on this.
    pub fn retry_after_error(&self) -> u32 {
        self.retry_after_error
    }

    /// Hash a (tool_name, input) pair into a key. input.to_string() is
    /// canonical: the workspace enables serde_json preserve_order nowhere
    /// (see the protocol layer's tool-invocation doc — to_string emits
    /// key-sorted JSON, deterministic regardless of insertion order), so the
    /// same input always hashes the same. std DefaultHasher suffices (not a
    /// hot path, no crypto need, no new dependency).
    fn key_for(tool_name: &str, input: &Value) -> u64 {
        let mut h = DefaultHasher::new();
        tool_name.hash(&mut h);
        input.to_string().hash(&mut h);
        h.finish()
    }

    /// Check a batch for redundant calls BEFORE execution. Carries a
    /// batch-local seen set so two identical calls in one assistant message
    /// (the strongest signal) are flagged — the ledger alone can't catch
    /// them since neither has executed yet. Does NOT mutate the ledger
    /// (record() does, after execution). Non-blocking: records + logs only.
    pub fn check_batch<'a, I>(&mut self, calls: I)
    where
        I: IntoIterator<Item = (&'a str, &'a Value)>,
    {
        let mut seen: HashSet<u64> = HashSet::new();
        for (tool_name, input) in calls {
            let key = Self::key_for(tool_name, input);
            // Same-batch self-repeat: the strongest signal. Even "context
            // loss" can't explain emitting the same call twice in one
            // message — the model has not seen any result yet.
            if seen.contains(&key) {
                self.flag(RedundancyKind::SameBatch, 0, tool_name, input, None);
            } else if let Some(rec) = self.ledger.get(&key) {
                // A prior same-input call exists. Only act when no write has
                // landed since (last_global_write_seq <= rec.last_seq); an
                // intervening write changes state, so a re-call is fresh.
                if self.last_global_write_seq <= rec.last_seq {
                    if rec.outcome == LastOutcome::Success {
                        // Re-issuing a call whose prior result is still valid
                        // is the redundant smell — context-loss re-read or a
                        // cognitive loop. Flag it.
                        let gap = self.seq.saturating_sub(rec.last_seq);
                        self.flag(
                            RedundancyKind::CrossBatch,
                            gap,
                            tool_name,
                            input,
                            Some(rec.last_seq),
                        );
                    } else {
                        // Re-issuing a call that failed last time, still with
                        // no intervening write, is a blind retry. It is not
                        // redundant (the prior failed) but it is the reward
                        // signal reward-dream mines: an agent decision to
                        // retry a known-failed call without changing anything.
                        self.retry_after_error += 1;
                        if self.retry_tools.len() >= REDUNDANCY_RECORDS_CAP {
                            self.retry_tools.pop_front();
                        }
                        self.retry_tools.push_back(tool_name.to_string());
                    }
                }
            }
            seen.insert(key);
        }
    }

    /// Record one EXECUTED call's outcome into the ledger + bump the write
    /// seq if it was a write-tool. Called after the tool returns (next to
    /// fire_post_tool_use). is_error=true (including the Interrupted
    /// fallback result) records as Error, so a
    /// later same-input retry is not flagged — Esc-then-retry is legit.
    pub fn record(&mut self, tool_name: &str, input: &Value, is_error: bool) {
        self.seq += 1;
        let key = Self::key_for(tool_name, input);
        let outcome = if is_error {
            LastOutcome::Error
        } else {
            LastOutcome::Success
        };
        self.ledger.insert(
            key,
            CallRecord {
                last_seq: self.seq,
                outcome,
            },
        );
        if WRITE_TOOLS.contains(&tool_name) {
            self.last_global_write_seq = self.seq;
        }
        // LRU-ish evict: keep the ledger bounded for very long sessions.
        if self.ledger.len() > LEDGER_CAP {
            // Evict the entry with the smallest last_seq (oldest). O(n) but
            // rare (only on overflow) and n is bounded by LEDGER_CAP.
            if let Some(oldest_key) = self
                .ledger
                .iter()
                .min_by_key(|(_, rec)| rec.last_seq)
                .map(|(k, _)| *k)
            {
                self.ledger.remove(&oldest_key);
            }
        }
    }

    /// Record one executed call's failure identity into the collision run.
    /// A success ends the current run. A failure whose signature matches the
    /// previous failure extends it; a different signature starts a new run at
    /// one. When a run reaches the threshold, the signature lands in the
    /// hotspot map and raises the peak, which is what the dream gate reads.
    /// The user's own refusal is not counted: retrying after a deliberate
    /// rejection is a consent decision, not an avoidable mistake.
    pub fn record_failure(
        &mut self,
        tool_name: &str,
        input: &Value,
        outcome: &Value,
        is_error: bool,
    ) {
        if !is_error {
            self.collision_run = None;
            self.collision_count = 0;
            return;
        }
        let Some(sig) = failure_signature(tool_name, input, outcome) else {
            // A refusal the user issued, or an interruption, ends the run: it
            // is not an avoidable mistake the agent can learn around.
            self.collision_run = None;
            self.collision_count = 0;
            return;
        };
        if self.collision_run.as_ref() == Some(&sig) {
            self.collision_count += 1;
        } else {
            self.collision_run = Some(sig.clone());
            self.collision_count = 1;
        }
        if self.collision_count >= FailureSignature::COLLISION_THRESHOLD {
            self.collision_peak = self.collision_peak.max(self.collision_count);
            self.failure_collisions.insert(sig, self.collision_count);
        }
    }

    /// The highest consecutive same-class failure run reached this session. It
    /// only rises, so it is the watermark the reward-dream gate compares.
    pub fn collision_peak(&self) -> u32 {
        self.collision_peak
    }

    /// The signatures that reached the collision threshold, for the
    /// reward snapshot to render into the dream prompt. The peak run length is
    /// the count stored with each signature.
    pub fn failure_collisions(&self) -> &HashMap<FailureSignature, u32> {
        &self.failure_collisions
    }

    /// Build a RedundantCall, cap its preview, push to the ring (drop oldest
    /// on overflow), and emit a tracing line. The durable sink is the log;
    /// the ring is a live buffer for the future /trajectory pane.
    fn flag(
        &mut self,
        kind: RedundancyKind,
        gap: u64,
        tool_name: &str,
        input: &Value,
        last_seq: Option<u64>,
    ) {
        let preview = truncate_str(&input.to_string(), REDUNDANCY_INPUT_PREVIEW_CAP);
        tracing::debug!(tool = tool_name, ?kind, gap, "redundant call flagged");
        let rec = RedundantCall {
            tool: tool_name.to_string(),
            input_preview: preview,
            kind,
            gap,
            last_seq: last_seq.unwrap_or(0),
            prior_ref: None,
        };
        if self.records.len() >= REDUNDANCY_RECORDS_CAP {
            self.records.pop_front();
        }
        self.records.push_back(rec);
        self.flagged_total = self.flagged_total.saturating_add(1);
    }

    /// Monotonic count of all flagged redundant calls (never resets,
    /// never caps). Callers use the delta between two reads to compute
    /// "how many new flags landed in this batch" — the ring length
    /// saturates at the cap, so using records().len() as a delta base
    /// silently breaks after the ring fills.
    pub fn flagged_total(&self) -> u64 {
        self.flagged_total
    }

    /// Snapshot of flagged redundant calls (for the /trajectory pane). Oldest
    /// first. The pane's own sprint consumes this.
    pub fn records(&self) -> &VecDeque<RedundantCall> {
        &self.records
    }

    /// Snapshot of tool names from recent blind retries. Used by
    /// observe_redundancy to append a real-time MetaUser warning per
    /// blind-retry tool so the agent course-corrects within the query.
    pub fn retry_tools(&self) -> &VecDeque<String> {
        &self.retry_tools
    }
}

/// Classify an avoidable failure into a normalized signature, or None when the
/// outcome is not the agent's own avoidable mistake. A user's own refusal
/// (RefusalBy::User) is a consent decision, and an interruption is an external
/// stop, so neither counts toward a collision. A hook refusal and an execution
/// error do count: retrying either unchanged is the learnable pattern.
///
/// The target normalizes away incidental detail so two attempts at the same
/// mistake collide: a write or edit keys on its file path, a hook refusal keys
/// on the hook's own reason (the rule that fired), and any other command keys
/// on its leading word. The error class is the first stable marker in the
/// message, so "No such file" collides with "No such file" but not with the
/// permission rule.
fn failure_signature(tool_name: &str, input: &Value, outcome: &Value) -> Option<FailureSignature> {
    let refused = outcome.get("refused");
    let refused_by = refused
        .and_then(|r| r.get("by"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if refused_by == "user" {
        return None;
    }
    let text = outcome.get("error").and_then(Value::as_str).unwrap_or("");
    // A bare interruption has no learnable content; a refusal the user issued
    // was handled above, and a hook refusal carries its reason in the message.
    if text.contains("interrupted by user") {
        return None;
    }
    let class = error_class(text, refused_by);
    let target = if refused_by == "hook" {
        // The hook's own reason names the rule that fired, so a repeat on the
        // same rule collides regardless of the exact command that tripped it.
        hook_rule_target(text).unwrap_or_else(|| "hook".to_string())
    } else {
        input_target(tool_name, input)
    };
    Some(FailureSignature {
        tool: tool_name.to_string(),
        target,
        class,
    })
}

/// The target a tool acted on: a file path for a write or edit, the leading
/// word for a command, else the tool name. Incidental detail (line offsets,
/// trailing arguments) is dropped so two attempts at the same mistake collide.
fn input_target(tool_name: &str, input: &Value) -> String {
    let obj = input.as_object();
    if let Some(path) = obj
        .and_then(|o| o.get("file_path").or_else(|| o.get("path")))
        .and_then(Value::as_str)
    {
        return path.to_string();
    }
    if let Some(command) = obj.and_then(|o| o.get("command")).and_then(Value::as_str) {
        return command
            .split_whitespace()
            .next()
            .unwrap_or(command)
            .to_string();
    }
    tool_name.to_string()
}

/// The hook rule a refusal names, taken from the reason text after the
/// leading "blocked by hook:" or "hook feedback:" framing. The rule wording is
/// stable across commands, so two blocks on one rule collide. A rule message
/// may quote dynamic detail such as a line count or a byte offset; that
/// detail differs between two attempts at the same rule, so it is normalized
/// away and only the stable rule phrase is kept as the target.
fn hook_rule_target(text: &str) -> Option<String> {
    let rest = text
        .strip_prefix("blocked by hook: ")
        .or_else(|| text.strip_prefix("hook feedback: "))
        .or_else(|| text.strip_prefix("hook asks: "))?;
    Some(normalize_rule_phrase(rest))
}

/// Collapse the dynamic parts of a rule message so two attempts at one rule
/// key the same target. Digits, quoted spans, and parenthesized ranges all
/// vary between attempts (a ten-line block versus a nine-line block), so they
/// are dropped, leaving the rule's own wording.
fn normalize_rule_phrase(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut depth = 0_i32;
    for ch in text.chars() {
        match ch {
            '(' => depth += 1,
            ')' => depth = (depth - 1).max(0),
            '"' | '\'' => {}
            _ if depth > 0 => {}
            c if c.is_ascii_digit() => {}
            c => out.push(c),
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The first stable error marker in a failure message, so same-class failures
/// collide on the class and different classes do not. Falls back to the refusal
/// verdict, then to a generic class.
fn error_class(text: &str, refused_by: &str) -> String {
    const MARKERS: &[&str] = &[
        "comment block too dense",
        "exceeds the cap",
        "test name",
        "deep qualified path",
        "path escapes workspace",
        "path not accessible",
        "No such file",
        "Operation not permitted",
        "Permission denied",
        "not a git repository",
        "merge conflict",
        "unknown field",
        "missing field",
        "did not match",
        "not found in file",
    ];
    for marker in MARKERS {
        if text.contains(marker) {
            return (*marker).to_string();
        }
    }
    if !refused_by.is_empty() {
        return format!("refused:{refused_by}");
    }
    String::from("execution-error")
}

#[cfg(test)]
mod tests;
