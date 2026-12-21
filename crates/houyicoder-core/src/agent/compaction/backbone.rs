//! The re-derivable compaction backbone: a structured block derived from the
//! session event log + the workspace at compact time, placed after the LLM
//! summary with the backbone authoritative on conflict (derived > recalled).
//! The LLM summarizer path runs unchanged (v1 is add-only: the backbone is
//! added, the LLM is not shrunk).
//!
//! Three-layer derivation (log > watermarked workspace > non-rederivable):
//! (a) Log-rederivable (preferred, never drifts): the file-touch set is read
//!     off edit/read/write tool calls; test results off bash tool results; the
//!     todo snapshot off the newest successful todo_write result. The log never
//!     mutates, so re-deriving from the same log yields the same backbone
//!     (the log_rederivable_no_staleness invariant).
//! (b) Workspace-rederivable (next-best, watermarked): the git revision + a
//!     hash of the dirty-tree porcelain come from the live workspace, which is
//!     mutable, so a derivation watermark (the last folded event id + the git
//!     rev + the dirty-tree hash) is recorded so the backbone is refutable +
//!     reproducible.
//! (c) Non-rederivable (intent, decisions, rejected approaches, preferences,
//!     open problems) stays with the LLM summary — v1 does not shrink that
//!     path.
//!
//! Conflict rate (a free measurement under v1's add-only coexistence): the
//! LLM summary may fabricate a touched file (recall a path that was never touched). The merge counts those
//! fabrications against the backbone's ground-truth file set, producing a per-
//! compact conflict rate that is the v2 signal for shrinking the LLM path.

use std::collections::HashSet;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;

use houyicoder_context::{EventId, SessionEvent, SessionLogEntry};
use houyicoder_protocol::todo::{TodoEntry, TodoListResult, TodoStatus, is_todo_result};

use crate::agent::tool_runtime::turn_index::turn_row_index;
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::process::Command;
use std::sync::RwLock;

/// A host-side workspace probe for the derivation watermark. The git rev +
/// dirty-tree hash come from the live workspace, which is mutable, so the
/// backbone records them as a watermark (the snapshot is point-in-time). Both
/// methods are best-effort: None when the cwd is not a git repo or git is
/// unavailable, so a probe failure never fails a compaction.
pub trait WorkspaceProbe: Send + Sync {
    /// The current git revision (HEAD), or None when not a git repo.
    fn git_rev(&self) -> Option<String>;
    /// A hash of the dirty-tree porcelain (git status --porcelain), or None.
    fn dirty_tree_hash(&self) -> Option<String>;
}

/// A workspace probe that runs host-side git against a shared cwd handle so a
/// worktree switch propagates. Matches the host-side git probe pattern (not a
/// sandboxed tool run): the spawn is allowed here as it is for the worktree
/// controller's git probing, because the backbone is a compaction-internal
/// read, not an agent-driven command.
pub struct GitWorkspaceProbe {
    cwd: Arc<RwLock<PathBuf>>,
}

impl GitWorkspaceProbe {
    /// Construct with the runner's shared cwd handle so a worktree switch is
    /// visible at the next probe.
    pub fn new(cwd: Arc<RwLock<PathBuf>>) -> Self {
        Self { cwd }
    }

    /// Host-side git probing (not a sandboxed tool run), so the spawn-
    /// chokepoint rule is allowed here as it is for the worktree controller's
    /// git probing — the backbone is a compaction-internal read, not an
    /// agent-driven command.
    #[expect(clippy::disallowed_methods, reason = "infra spawn, not model-driven")]
    fn run_git(&self, args: &[&str]) -> Option<String> {
        let cwd = self.cwd.read().ok()?;
        let out = Command::new("git")
            .arg("-C")
            .arg(cwd.as_os_str())
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", "")
            .stdin(Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }
}

impl WorkspaceProbe for GitWorkspaceProbe {
    fn git_rev(&self) -> Option<String> {
        self.run_git(&["rev-parse", "HEAD"])
            .filter(|s| !s.is_empty())
    }

    fn dirty_tree_hash(&self) -> Option<String> {
        let porcelain = self.run_git(&["status", "--porcelain"])?;
        if porcelain.is_empty() {
            // A clean tree: hash the empty string so a clean + a dirty tree
            // never collide, and two clean trees agree.
            return Some(format!("{:x}", md5_empty()));
        }
        Some(format!("{:x}", simple_hash(&porcelain)))
    }
}

/// A test probe returning fixed values so the watermark path is exercisable
/// without a real git repo.
pub struct StubWorkspaceProbe {
    pub rev: Option<String>,
    pub hash: Option<String>,
}

impl WorkspaceProbe for StubWorkspaceProbe {
    fn git_rev(&self) -> Option<String> {
        self.rev.clone()
    }
    fn dirty_tree_hash(&self) -> Option<String> {
        self.hash.clone()
    }
}

/// Largest active task request preserved in full. A longer request keeps its
/// head and tail within the same total budget.
const ACTIVE_REQUEST_VERBATIM_BYTES: usize = 32_768;

/// Bytes kept from each end of an oversized active task request.
const ACTIVE_REQUEST_HEAD_BYTES: usize = 16_384;

/// Heading that opens the derived-from-log block in a merged summary.
const BACKBONE_HEADER: &str = "--- derived-from-log (authoritative) ---";

/// The re-derivable backbone carried alongside the LLM summary.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct CompactBackbone {
    /// The newest user request when this compaction folds it, preserved so
    /// the original task stays in the summary block after the folded span is
    /// replaced. An oversized request keeps its head and tail with a search
    /// hint naming the omitted middle.
    pub active_task_request: Option<String>,
    /// File paths touched by read/write/edit/multiedit tool calls in the
    /// folded span, sorted + deduped. Read-only discovery tools (glob/grep)
    /// are excluded; bash command text is not parsed in v1.
    pub file_touch_set: Vec<String>,
    /// Test runs detected from bash commands + their results.
    pub test_results: Vec<TestResult>,
    /// The last todo_write snapshot re-derived from the log up to the last
    /// folded event, or None when no successful todo_write fired by then.
    pub todo_snapshot: Option<Vec<TodoLine>>,
    /// The event the todo snapshot was read from, when one is present.
    pub todo_snapshot_event: Option<EventId>,
    /// The derivation watermark: the last folded event id (log anchor) + the
    /// workspace revision + dirty-tree hash (point-in-time, mutable source).
    pub derivation: BackboneDerivation,
}

/// The watermark making the workspace-rederivable part refutable + reproducible.
#[derive(Debug, Clone, PartialEq)]
pub struct BackboneDerivation {
    /// The last folded event id — the log anchor (immutable source).
    pub last_folded_event_id: EventId,
    /// The git revision at compact time, or None when no probe / not a repo.
    pub workspace_revision: Option<String>,
    /// A hash of the dirty-tree porcelain, or None when no probe.
    pub dirty_tree_hash: Option<String>,
}

/// One test run re-derived from a bash tool call + its result.
#[derive(Debug, Clone, PartialEq)]
pub struct TestResult {
    pub command: String,
    pub outcome: TestOutcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestOutcome {
    Pass,
    Fail,
    Unknown,
}

/// One todo line re-derived from the newest successful todo_write result.
#[derive(Debug, Clone, PartialEq)]
pub struct TodoLine {
    pub id: String,
    pub content: String,
    pub status: String,
    pub active_form: Option<String>,
}

/// Derive the backbone from the folded (Summarized) events. A pure function of
/// the events + the probe: re-deriving from the same log yields the same
/// backbone (the no-drift invariant). The probe contributes only the
/// workspace watermark; None probe ⇒ the watermark fields are None (layer a
/// only).
pub fn derive_backbone(
    events: &[SessionLogEntry],
    folded_ids: &HashSet<EventId>,
    probe: Option<&dyn WorkspaceProbe>,
) -> CompactBackbone {
    let folded: Vec<&SessionLogEntry> = events
        .iter()
        .filter(|e| folded_ids.contains(&e.id))
        .collect();

    let mut file_touch_set: Vec<String> = Vec::new();
    let mut test_results: Vec<TestResult> = Vec::new();
    let (last_todo, todo_snapshot_event) = latest_todo_snapshot(events, folded_ids);

    // Pair ToolCall ↔ ToolResult by call_id so a bash test run can read its
    // own exit code + stdout.
    let mut results_by_call: HashMap<&str, &SessionLogEntry> = HashMap::new();
    for ev in &folded {
        if let SessionEvent::ToolResult { call_id, .. } = &ev.event {
            results_by_call.insert(call_id.as_str(), ev);
        }
    }

    for ev in &folded {
        let SessionEvent::ToolCall {
            call_id,
            tool,
            input,
        } = &ev.event
        else {
            continue;
        };
        match tool.as_str() {
            "read" | "write" | "edit" | "multiedit" => {
                if let Some(path) = input.get("path").and_then(|v| v.as_str()) {
                    let path = path.to_string();
                    if !file_touch_set.contains(&path) {
                        file_touch_set.push(path);
                    }
                }
            }
            "bash" => {
                if let Some(cmd) = input.get("command").and_then(|v| v.as_str())
                    && let Some(test_cmd) = extract_test_command(cmd)
                {
                    let outcome = results_by_call
                        .get(call_id.as_str())
                        .map(|r| test_outcome(r))
                        .unwrap_or(TestOutcome::Unknown);
                    test_results.push(TestResult {
                        command: test_cmd,
                        outcome,
                    });
                }
            }
            _ => {}
        }
    }

    file_touch_set.sort();
    file_touch_set.dedup();

    // Retain only the most recent test commands, truncated to a single line and capped.
    let mut clean_tests: Vec<TestResult> = Vec::new();
    for t in test_results.into_iter().rev() {
        let first_line = t.command.lines().next().unwrap_or("").trim();
        let cmd = if first_line.chars().count() > 120 {
            format!("{}…", first_line.chars().take(120).collect::<String>())
        } else {
            first_line.to_string()
        };
        clean_tests.push(TestResult {
            command: cmd,
            outcome: t.outcome,
        });
        if clean_tests.len() >= 20 {
            break;
        }
    }
    clean_tests.reverse();
    let test_results = clean_tests;

    let last_folded_event_id = folded.last().map(|e| e.id).unwrap_or_default();
    let (workspace_revision, dirty_tree_hash) = match probe {
        Some(p) => (p.git_rev(), p.dirty_tree_hash()),
        None => (None, None),
    };
    let active_task_request = latest_active_request(events, folded_ids);

    CompactBackbone {
        active_task_request,
        file_touch_set,
        test_results,
        todo_snapshot: last_todo,
        todo_snapshot_event,
        derivation: BackboneDerivation {
            last_folded_event_id,
            workspace_revision,
            dirty_tree_hash,
        },
    }
}

/// The newest non-empty user request in the log when this compaction folds
/// it, clipped to the verbatim budget on UTF-8 boundaries with a hint naming
/// the omitted middle and the turn window that returns it.
fn latest_active_request(
    events: &[SessionLogEntry],
    folded_ids: &HashSet<EventId>,
) -> Option<String> {
    let (position, entry, text) =
        events
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, entry)| match &entry.event {
                SessionEvent::UserInput { text } if !text.is_empty() => {
                    Some((index, entry, text.as_str()))
                }
                _ => None,
            })?;
    if !folded_ids.contains(&entry.id) {
        return None;
    }
    if text.len() <= ACTIVE_REQUEST_VERBATIM_BYTES {
        return Some(text.to_string());
    }
    let head_end = text.floor_char_boundary(ACTIVE_REQUEST_HEAD_BYTES);
    let tail_start = text.ceil_char_boundary(text.len() - ACTIVE_REQUEST_HEAD_BYTES);
    let omitted = text.len() - head_end - (text.len() - tail_start);
    let head_chars = text[..head_end].chars().count();
    let hint = match turn_row_index(&events[..=position], entry.id) {
        Some(row) => format!(
            "[... {omitted} bytes omitted from the middle of this request; retrieve \
             them with conversation_search turns start={row} end={} offset={head_chars}]",
            row + 1
        ),
        None => format!(
            "[... {omitted} bytes omitted from the middle of this request; search \
             the conversation with conversation_search]"
        ),
    };
    Some(format!(
        "{}\n\n{hint}\n\n{}",
        &text[..head_end],
        &text[tail_start..]
    ))
}

/// Render the backbone as a structured text block labeled derived-from-log,
/// placed after the LLM narrative. The label marks it authoritative on
/// conflict: a fabricated path in the LLM summary does not appear here.
pub fn render_backbone_block(b: &CompactBackbone) -> String {
    let mut out = String::new();
    out.push_str(BACKBONE_HEADER);
    out.push('\n');
    if let Some(request) = &b.active_task_request {
        out.push_str("Active task request:\n");
        out.push_str(request);
        if !request.ends_with('\n') {
            out.push('\n');
        }
    }
    if !b.file_touch_set.is_empty() {
        out.push_str("Files touched:\n");
        for p in b.file_touch_set.iter().take(50) {
            out.push_str(&format!("- {p}\n"));
        }
        if b.file_touch_set.len() > 50 {
            out.push_str(&format!(
                "- ... and {} more files\n",
                b.file_touch_set.len() - 50
            ));
        }
    }
    if !b.test_results.is_empty() {
        out.push_str("Test results:\n");
        for t in &b.test_results {
            out.push_str(&format!("- [{}] {}\n", t.outcome.label(), t.command));
        }
    }
    if let Some(todos) = &b.todo_snapshot {
        match b.todo_snapshot_event {
            Some(id) => out.push_str(&format!("Todo snapshot: as of event {id}\n")),
            None => out.push_str("Todo snapshot:\n"),
        }
        for line in todos {
            let id = if line.id.is_empty() {
                String::new()
            } else {
                format!("(id {}) ", line.id)
            };
            let active = line
                .active_form
                .as_ref()
                .map(|form| format!(" · {form}"))
                .unwrap_or_default();
            out.push_str(&format!(
                "- [{}] {}{}{}\n",
                line.status, id, line.content, active
            ));
        }
        if todos
            .iter()
            .any(|t| t.status == "pending" || t.status == "in_progress")
        {
            out.push_str(
                "Continuation: Pending todo items remain above. Continue working from \
                 where the session left off without asking the user for confirmation or \
                 stopping for a status recap.\n",
            );
        }
    }
    out.push_str(&format!(
        "Derivation: event={} rev={} dirty={}\n",
        b.derivation.last_folded_event_id,
        b.derivation.workspace_revision.as_deref().unwrap_or("none"),
        b.derivation.dirty_tree_hash.as_deref().unwrap_or("none"),
    ));
    out
}

/// The conflict-rate measurement: file paths the LLM summary mentions that are
/// NOT in the backbone's ground-truth file-touch set (fabrications). v1 counts
/// fabrications only; omissions are not errors (the LLM may legitimately elide
/// a touched file). The rate is fabrications over the file-touch-set size so a
/// large fabrication against a small backbone scores high.
#[derive(Debug, Clone)]
pub struct ConflictRate {
    pub rederivable_files: usize,
    pub llm_fabrications: usize,
    pub rate: f64,
}

/// Return the narrative part of a summary, dropping a derived-from-log block
/// appended at the end by an earlier compaction so a merge replaces it instead
/// of stacking a second copy. Narrative text that only quotes the heading is
/// kept because a complete block ends on the derivation line.
pub(super) fn strip_backbone_block(summary: &str) -> &str {
    let Some(pos) = summary.rfind(BACKBONE_HEADER) else {
        return summary;
    };
    let head = &summary[..pos];
    let block = &summary[pos..];
    let separated = head.is_empty() || head.ends_with("\n\n");
    let complete = block
        .lines()
        .last()
        .is_some_and(|line| line.starts_with("Derivation: "));
    if separated && complete {
        head.trim_end()
    } else {
        summary
    }
}

/// Merge the LLM summary with the backbone block + measure the conflict rate.
/// The merged text places the backbone block after the LLM narrative; the
/// backbone is labeled authoritative, so on conflict (the LLM fabricated a
/// touched file) the backbone's real set wins.
pub fn merge_summary(llm_summary: &str, backbone: &CompactBackbone) -> (String, ConflictRate) {
    let mentioned = path_like_tokens(llm_summary);
    let touch_set: HashSet<&str> = backbone.file_touch_set.iter().map(|s| s.as_str()).collect();
    let fabrications: Vec<String> = mentioned
        .into_iter()
        .filter(|m| !touch_set.contains(m.as_str()))
        .collect();
    let rederivable_files = backbone.file_touch_set.len();
    let rate = if rederivable_files == 0 {
        if fabrications.is_empty() { 0.0 } else { 1.0 }
    } else {
        fabrications.len() as f64 / rederivable_files as f64
    };
    let block = render_backbone_block(backbone);
    let merged = if llm_summary.is_empty() {
        block
    } else {
        format!("{llm_summary}\n\n{block}")
    };
    (
        merged,
        ConflictRate {
            rederivable_files,
            llm_fabrications: fabrications.len(),
            rate,
        },
    )
}

impl TestOutcome {
    fn label(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::Unknown => "unknown",
        }
    }
}

/// Extract the test-invoking line from a bash command, ignoring search or print
/// commands that merely mention a test runner name inside an argument.
fn extract_test_command(command: &str) -> Option<String> {
    const RUNNERS: [&str; 9] = [
        "cargo test",
        "cargo nextest",
        "pytest",
        "npm test",
        "npm run test",
        "jest",
        "make test",
        "make check",
        "make verify",
    ];
    command.lines().map(str::trim).find_map(|line| {
        let lower = line.to_lowercase();
        let has_runner = RUNNERS.iter().any(|r| lower.contains(r));
        let is_search = lower.starts_with("grep ")
            || lower.starts_with("rg ")
            || lower.starts_with("echo ")
            || (lower.contains("grep ") && !lower.contains("cargo test"));
        (has_runner && !is_search).then(|| line.to_string())
    })
}

/// Infer a test outcome from the bash ToolResult: Fail on a non-zero exit or a
/// FAILED marker in stdout; Pass on a zero exit with no FAILED; Unknown
/// otherwise.
fn test_outcome(result: &SessionLogEntry) -> TestOutcome {
    let SessionEvent::ToolResult { output, .. } = &result.event else {
        return TestOutcome::Unknown;
    };
    let exit_code = output.get("exit_code").and_then(|v| v.as_i64());
    let stdout = output.get("stdout").and_then(|v| v.as_str()).unwrap_or("");
    let failed = stdout.to_lowercase().contains("failed");
    match exit_code {
        Some(0) if !failed => TestOutcome::Pass,
        Some(0) => TestOutcome::Fail,
        Some(_) => TestOutcome::Fail,
        None => {
            if failed {
                TestOutcome::Fail
            } else {
                TestOutcome::Unknown
            }
        }
    }
}

/// The newest successful checklist up to the last folded event, plus the
/// event it came from. The todo write may sit before the folded span; the
/// snapshot reads the whole log up to the compaction boundary rather than
/// only the folded events.
fn latest_todo_snapshot(
    events: &[SessionLogEntry],
    folded_ids: &HashSet<EventId>,
) -> (Option<Vec<TodoLine>>, Option<EventId>) {
    let boundary = events
        .iter()
        .rposition(|entry| folded_ids.contains(&entry.id));
    let Some(boundary) = boundary else {
        return (None, None);
    };
    let mut inputs: HashMap<&str, &serde_json::Value> = HashMap::new();
    let mut snapshot: Option<(Vec<TodoLine>, EventId)> = None;
    for entry in &events[..=boundary] {
        match &entry.event {
            SessionEvent::ToolCall {
                call_id,
                tool,
                input,
            } if tool == "todo_write" => {
                inputs.insert(call_id.as_str(), input);
            }
            SessionEvent::ToolResult {
                call_id, output, ..
            } => {
                let Some(input) = inputs.get(call_id.as_str()).copied() else {
                    continue;
                };
                if !is_todo_result(output) {
                    continue;
                }
                let Ok(result) = serde_json::from_value::<TodoListResult>(output.clone()) else {
                    continue;
                };
                let entries = match result.committed_entries() {
                    Some(entries) if !entries.is_empty() => entries.to_vec(),
                    Some(_) => {
                        snapshot = Some((Vec::new(), entry.id));
                        continue;
                    }
                    None => legacy_entries_from_input(input),
                };
                let lines: Vec<TodoLine> = entries.iter().map(todo_line).collect();
                if lines.is_empty() {
                    snapshot = None;
                } else {
                    snapshot = Some((lines, entry.id));
                }
            }
            _ => {}
        }
    }
    match snapshot {
        Some((lines, id)) if !lines.is_empty() => (Some(lines), Some(id)),
        _ => (None, None),
    }
}

fn todo_line(entry: &TodoEntry) -> TodoLine {
    TodoLine {
        id: entry.id.clone(),
        content: entry.content.clone(),
        status: entry.status.as_str().to_string(),
        active_form: entry.active_form.clone(),
    }
}

fn legacy_entries_from_input(input: &serde_json::Value) -> Vec<TodoEntry> {
    let Some(items) = input.get("todos").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let content = item.get("content").and_then(|v| v.as_str())?.to_string();
            Some(TodoEntry {
                id: item
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                content,
                status: item
                    .get("status")
                    .and_then(|v| v.as_str())
                    .map(TodoStatus::from_snake)
                    .unwrap_or_default(),
                active_form: item
                    .get("activeForm")
                    .or_else(|| item.get("active_form"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
            })
        })
        .collect()
}

/// Extract file-path-like tokens from free text: runs of word/dash/dot/slash
/// characters that end in a short alphanumeric extension (e.g. real.rs,
/// src/foo.toml). Catches the paths an LLM summary would name; misses pure
/// prose (no false fabrications from narrative).
fn path_like_tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for tok in text.split_whitespace() {
        let trimmed = tok.trim_matches(|c: char| {
            !c.is_alphanumeric() && c != '/' && c != '.' && c != '-' && c != '_'
        });
        if is_path_like(trimmed) {
            out.push(trimmed.to_string());
        }
    }
    out
}

fn is_path_like(s: &str) -> bool {
    // Must contain a dot-extension (alpha-only, 1-5 chars) so prose like
    // "section" does not match, OR contain a slash (a directory path).
    let has_slash = s.contains('/');
    let has_ext = {
        let dot = match s.rfind('.') {
            Some(i) => i,
            None => false as usize,
        };
        if dot == 0 {
            false
        } else {
            let ext = &s[dot + 1..];
            !ext.is_empty() && ext.len() <= 5 && ext.chars().all(|c| c.is_ascii_alphanumeric())
        }
    };
    (has_slash || has_ext) && s.chars().any(|c| c.is_alphanumeric()) && s.len() <= 256
}

/// A stable, cheap string hash for the dirty-tree porcelain (the value only
/// needs to agree across re-derivation of the same porcelain, not be
/// cryptographically strong).
fn simple_hash(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

fn md5_empty() -> u64 {
    simple_hash("")
}

#[cfg(test)]
mod tests;
