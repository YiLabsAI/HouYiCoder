//! Fold summary + classification + slots tests. Split from fold.rs so that
//! file stays under the file-size gate; the cases live here, not the
//! production code.

use super::*;

use super::notice::NoticeLine;
use crate::toggle_hint::ToggleHint;

use crate::view::line_wrap::wrap_line;
use houyicoder_platform::desktop::glyphs::detect_glyph_set;
use ratatui::style::Modifier;
use unicode_width::UnicodeWidthStr;

#[test]
fn test_classify_bash_search() {
    assert_eq!(classify_bash("grep -r foo ."), BashKind::Search);
    assert_eq!(classify_bash("rg 'pattern' src/"), BashKind::Search);
}

#[test]
fn test_classify_bash_read() {
    assert_eq!(classify_bash("cat README.md"), BashKind::Read);
    assert_eq!(classify_bash("tail -n 50 log.txt"), BashKind::Read);
}

#[test]
fn test_classify_bash_list() {
    assert_eq!(classify_bash("ls -la"), BashKind::List);
    assert_eq!(classify_bash("tree src/"), BashKind::List);
    assert_eq!(classify_bash("find . -type f"), BashKind::Search);
}

#[test]
fn test_classify_bash_plain() {
    assert_eq!(classify_bash("npm run build"), BashKind::Bash);
    assert_eq!(classify_bash("echo hello && make check"), BashKind::Bash);
}

#[test]
fn test_classify_bash_pipeline_first() {
    // A search piped into a reader is still a search: every segment is on
    // the allowlist and search outranks read.
    assert_eq!(classify_bash("find . -type f | wc -l"), BashKind::Search);
    assert_eq!(classify_bash("grep foo bar | head"), BashKind::Search);
}

#[test]
fn test_classify_bash_whitelist() {
    assert_eq!(
        classify_bash("pwd; git branch --show-current; git status --short | head -10"),
        BashKind::Bash
    );
    assert_eq!(
        classify_bash("python3 - <<'PY'\nrg foo\nPY"),
        BashKind::Bash
    );
    assert_eq!(classify_bash("cargo fmt --all && ls"), BashKind::Bash);
    assert_eq!(classify_bash("rg foo crates | head -20"), BashKind::Search);
    assert_eq!(classify_bash("ls a && echo --- && ls b"), BashKind::List);
    assert_eq!(classify_bash("cat a | head -5"), BashKind::Read);
    assert_eq!(classify_bash("cat a > out.txt"), BashKind::Bash);
    assert_eq!(classify_bash("ls a 2>/dev/null"), BashKind::List);
    assert_eq!(classify_bash("echo hi"), BashKind::Bash);
    assert_eq!(classify_bash("ls & rm -rf out"), BashKind::Bash);
    assert_eq!(
        classify_bash("find . -name '*.tmp' -delete"),
        BashKind::Bash
    );
    assert_eq!(classify_bash("find . -exec rm {} +"), BashKind::Bash);
    assert_eq!(classify_bash("sort -o out in"), BashKind::Bash);
    assert_eq!(classify_bash("awk '{print > \"out\"}' in"), BashKind::Bash);
    assert_eq!(classify_bash("cat <(rm x)"), BashKind::Bash);
    assert_eq!(classify_bash("awk '{print $1}' in"), BashKind::Read);
    assert_eq!(classify_bash("sort in"), BashKind::Read);
}

/// Task lookups collapse into the process line; their failure still renders
/// alone through the outcome rule, so an error message stays visible.
#[test]
fn test_task_lookups_collapse() {
    assert!(is_foldable("task_output"));
    assert!(is_foldable("task_list"));
}

#[test]
fn test_accumulate_per_tool() {
    let mut s = ToolStats::default();
    accumulate(&mut s, "bash", &serde_json::json!({"command": "ls -la"}));
    accumulate(
        &mut s,
        "bash",
        &serde_json::json!({"command": "npm run build"}),
    );
    accumulate(&mut s, "read", &serde_json::json!({"file_path": "a.rs"}));
    accumulate(&mut s, "grep", &serde_json::json!({"pattern": "x"}));
    accumulate(&mut s, "edit", &serde_json::json!({"file_path": "b.rs"}));
    accumulate(
        &mut s,
        "todo_write",
        &serde_json::json!({"todos": [{"content": "x"}]}),
    );
    assert_eq!(
        s,
        ToolStats {
            list: 1,
            bash: 1,
            read_paths: ["a.rs"].into_iter().map(str::to_string).collect(),
            read_operations: 0,
            search: 1,
            edit: 1,
            write: 0,
            todo: 1,
            other: 0,
            ..Default::default()
        }
    );
}

#[test]
fn test_render_summary_todo() {
    let s = ToolStats {
        todo: 2,
        ..Default::default()
    };
    assert_eq!(
        render_summary(&s, &[], false, Some(ToggleHint::Expand), 120).plain,
        "  Updated 2 checklists"
    );
    assert_eq!(
        render_summary(&s, &[], true, None, 120).plain,
        format!("{} Updating 2 checklists", detect_glyph_set().tool_marker())
    );
    let s = ToolStats {
        todo: 1,
        ..Default::default()
    };
    assert_eq!(
        render_summary(&s, &[], false, Some(ToggleHint::Expand), 120).plain,
        "  Updated 1 checklist"
    );
}

#[test]
fn test_render_past_tense() {
    let s = ToolStats {
        search: 2,
        read_paths: ["a.rs"].into_iter().map(str::to_string).collect(),
        bash: 3,
        ..Default::default()
    };
    let out = render_summary(&s, &[], false, Some(ToggleHint::Expand), 120);
    assert!(
        out.plain.starts_with("  Searched for 2 patterns"),
        "{:?}",
        out
    );
    assert!(out.plain.contains("read 1 file"), "{:?}", out);
    assert!(out.plain.contains("ran 3 shell commands"), "{:?}", out);
    // The expand marker lives in the styled line (UI chrome), not in plain
    // (plain is the selection/copy source, so chrome must not copy).
    let line_text: String = out.line.spans.iter().map(|s| s.content.as_ref()).collect();
    assert!(
        line_text.contains(detect_glyph_set().expand_mark()),
        "line carries suffix: {:?}",
        out
    );
    let active = render_summary(&s, &[], true, None, 120);
    let active_text: String = active
        .line
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    assert!(
        !active_text.contains(detect_glyph_set().expand_mark()),
        "active bare: {:?}",
        active
    );
}

#[test]
fn test_render_summary_active_tense() {
    let s = ToolStats {
        bash: 1,
        ..Default::default()
    };
    let out = render_summary(&s, &[], true, None, 120);
    assert_eq!(
        out.plain,
        format!(
            "{} Running 1 shell command",
            detect_glyph_set().tool_marker()
        )
    );
}

/// A Write call buckets separately from Edit so the turn summary reads
/// "Wrote N files", not "Edited N files" (a Write creates, not edits).
#[test]
fn test_render_summary_write() {
    let s = ToolStats {
        write: 1,
        ..Default::default()
    };
    assert_eq!(
        render_summary(&s, &[], false, Some(ToggleHint::Expand), 120).plain,
        "  Wrote 1 file"
    );
    assert_eq!(
        render_summary(&s, &[], true, None, 120).plain,
        format!("{} Writing 1 file", detect_glyph_set().tool_marker())
    );
    let s = ToolStats {
        write: 2,
        ..Default::default()
    };
    assert_eq!(
        render_summary(&s, &[], false, Some(ToggleHint::Expand), 120).plain,
        "  Wrote 2 files"
    );
}

#[test]
fn test_render_summary_pluralization() {
    let s = ToolStats {
        list: 2,
        ..Default::default()
    };
    assert_eq!(
        render_summary(&s, &[], false, Some(ToggleHint::Expand), 120).plain,
        "  Listed 2 directories"
    );
    let s = ToolStats {
        list: 1,
        ..Default::default()
    };
    assert_eq!(
        render_summary(&s, &[], false, Some(ToggleHint::Expand), 120).plain,
        "  Listed 1 directory"
    );
}

#[test]
fn test_render_summary_empty() {
    assert_eq!(
        render_summary(
            &ToolStats::default(),
            &[],
            false,
            Some(ToggleHint::Expand),
            120
        )
        .plain,
        ""
    );
}

/// Re-reading the same file counts once (read_paths dedup by path) — a
/// read-path set. Three reads of a.rs → "Read 1 file".
#[test]
fn test_read_dedup_same_path() {
    let mut s = ToolStats::default();
    accumulate_brief(&mut s, "read", "a.rs");
    accumulate_brief(&mut s, "read", "a.rs");
    accumulate_brief(&mut s, "read", "a.rs");
    assert_eq!(s.read_count(), 1);
    assert_eq!(
        render_summary(&s, &[], false, Some(ToggleHint::Expand), 120).plain,
        "  Read 1 file"
    );
}

/// Distinct paths count each; mixed with pathless bash cat calls, the cats
/// render too (read_paths.len() + read_operations, not len-if-nonempty-else-operations).
#[test]
fn test_read_paths_plus_operations() {
    let mut s = ToolStats::default();
    accumulate_brief(&mut s, "read", "a.rs");
    accumulate_brief(&mut s, "read", "b.rs");
    // Two bash cats (no file_path to dedup on) → read_operations.
    accumulate_brief(&mut s, "bash", "cat x.txt");
    accumulate_brief(&mut s, "bash", "cat y.txt");
    assert_eq!(s.read_count(), 4, "2 paths + 2 operations = 4");
    let out = render_summary(&s, &[], false, Some(ToggleHint::Expand), 120);
    assert!(out.plain.contains("Read 4 files"), "{:?}", out);
}

/// The ⎿ hint for a group's last bash call: $ <command> (capped), no
/// leading # comment to prefer.
#[test]
fn test_hint_bash_command() {
    assert_eq!(compute_hint("bash", "ls -la"), Some("$ ls -la".into()));
    assert_eq!(
        compute_hint("bash", "npm run build"),
        Some("$ npm run build".into())
    );
}

/// When the bash command carries a # label comment the model wrote for the
/// human, the hint prefers that label over the raw command — a
/// bash-comment-label extraction.
#[test]
fn test_hint_bash_comment_label() {
    assert_eq!(
        compute_hint("bash", "# list staged files\ngit diff --cached"),
        Some("list staged files".into())
    );
    // No comment → fall back to $ <command>.
    assert_eq!(
        compute_hint("bash", "git status"),
        Some("$ git status".into())
    );
}

/// Read hint is the file path; grep/glob hint quotes the pattern.
#[test]
fn test_hint_paths_and_patterns() {
    assert_eq!(
        compute_hint("read", "src/lib.rs"),
        Some("src/lib.rs".into())
    );
    assert_eq!(compute_hint("grep", "todo"), Some("\"todo\"".into()));
    assert_eq!(compute_hint("glob", "**/*.rs"), Some("\"**/*.rs\"".into()));
    assert_eq!(
        compute_hint("WebFetch", "https://x.io"),
        Some("https://x.io".into())
    );
    // Empty invocation → no hint.
    assert_eq!(compute_hint("read", ""), None);
}

/// A collapsed group with a hint carries the hint on the FoldGroup; the
/// render path pushes a second ⎿ row for it, and fold_aware_rows counts
/// 2 (summary + hint) so the count matches render (clicks route correctly).
#[test]
fn test_group_hint_last_call() {
    let t = vec![
        TranscriptLine::User("hi".into()),
        tool_call("c1", "bash", "ls -la", ToolOutcome::Success),
        tool_result("c1", ToolOutcome::Success),
        tool_call("c2", "read", "a.rs", ToolOutcome::Success),
        tool_result("c2", ToolOutcome::Success),
    ];
    let g = compute_fold_groups(&t, false);
    assert_eq!(g.len(), 1);
    // The last foldable call is the read → hint is its path.
    assert_eq!(g[0].hint.as_deref(), Some("a.rs"));
}

/// The count numbers render bold (so the eye latches onto them) while the
/// verb and noun stay dim. Pin so a future span reorder can't silently drop
/// the bold modifier from the count span.
#[test]
fn test_summary_count_bold() {
    let s = ToolStats {
        search: 2,
        ..Default::default()
    };
    let out = render_summary(&s, &[], false, Some(ToggleHint::Expand), 120);
    // The "2" is the count span; it must carry BOLD. Other spans are dim only.
    let count_span = out
        .line
        .spans
        .iter()
        .find(|sp| sp.content == "2")
        .expect("a count span for 2");
    assert!(
        count_span.style.add_modifier.contains(Modifier::BOLD),
        "count bold: {:?}",
        count_span
    );
}

fn tool_call(cid: &str, name: &str, brief: &str, oc: ToolOutcome) -> TranscriptLine {
    TranscriptLine::Tool {
        name: name.to_string(),
        tool: name.to_string(),
        status: brief.to_string(),
        invocation: brief.to_string(),
        outcome: oc,
        call_id: cid.to_string(),
        background_task: None,
        body: String::new(),
        is_diff: false,
    }
}

fn tool_result(cid: &str, oc: ToolOutcome) -> TranscriptLine {
    TranscriptLine::Tool {
        name: "result".to_string(),
        tool: "result".to_string(),
        status: String::new(),
        invocation: String::new(),
        outcome: oc,
        call_id: cid.to_string(),
        background_task: None,
        body: String::new(),
        is_diff: false,
    }
}

/// A bash result row carrying a stdout body (git commit/push output lives in
/// stdout, surfaced via extract_body). Used by git-op fold tests.
fn tool_result_body(cid: &str, body: &str, oc: ToolOutcome) -> TranscriptLine {
    TranscriptLine::Tool {
        name: "result".to_string(),
        tool: "result".to_string(),
        status: String::new(),
        invocation: String::new(),
        outcome: oc,
        call_id: cid.to_string(),
        background_task: None,
        body: body.to_string(),
        is_diff: false,
    }
}

/// A git-commit bash call surfaces as "Committed abc123" in the summary,
/// and is NOT counted as a generic bash command (the load-bearing outcome
/// leads; the bash count excludes git-op calls). Pins the G7 fold wiring.
#[test]
fn test_git_commit_surfaces_summary() {
    let t = vec![
        TranscriptLine::User("hi".into()),
        tool_call("c1", "bash", "git commit -m x", ToolOutcome::Success),
        tool_result_body(
            "c1",
            "[main abc1234] x\n 1 file changed",
            ToolOutcome::Success,
        ),
        TranscriptLine::Agent("done".into()),
    ];
    let g = compute_fold_groups(&t, false);
    assert_eq!(g.len(), 1);
    assert_eq!(g[0].stats.bash, 0, "git-op bash not counted as bash");
    assert_eq!(g[0].git_operations.len(), 1, "one git operation detected");
    let out = render_summary(
        &g[0].stats,
        &g[0].git_operations,
        false,
        Some(ToggleHint::Expand),
        120,
    );
    assert!(
        out.plain.contains("Committed abc123"),
        "summary leads with commit: {}",
        out.plain
    );
    assert!(
        !out.plain.contains("shell command"),
        "no bash count: {}",
        out.plain
    );
}

/// A git-push bash call surfaces "Pushed to main"; the branch is parsed
/// from the ref-update line in the result body.
#[test]
fn test_git_push_surfaces_summary() {
    let t = vec![
        TranscriptLine::User("hi".into()),
        tool_call("c1", "bash", "git push", ToolOutcome::Success),
        tool_result_body(
            "c1",
            "To github.com:o/r.git\n   abc..def  main -> main",
            ToolOutcome::Success,
        ),
        TranscriptLine::Agent("done".into()),
    ];
    let g = compute_fold_groups(&t, false);
    let out = render_summary(
        &g[0].stats,
        &g[0].git_operations,
        false,
        Some(ToggleHint::Expand),
        120,
    );
    assert!(
        out.plain.contains("Pushed to main"),
        "push surfaces: {}",
        out.plain
    );
}

/// A git log command (not a git-op to surface) still counts as a bash
/// command — the SHA in its output does not false-match as a commit.
#[test]
fn test_git_log_counts_bash() {
    let t = vec![
        TranscriptLine::User("hi".into()),
        tool_call("c1", "bash", "git log", ToolOutcome::Success),
        tool_result_body("c1", "[main abc1234] old commit", ToolOutcome::Success),
        TranscriptLine::Agent("done".into()),
    ];
    let g = compute_fold_groups(&t, false);
    assert!(
        g[0].git_operations.is_empty(),
        "git log is not a surfaced operation"
    );
    assert_eq!(g[0].stats.bash, 1, "git log counts as a bash command");
    let out = render_summary(
        &g[0].stats,
        &g[0].git_operations,
        false,
        Some(ToggleHint::Expand),
        120,
    );
    assert!(
        out.plain.contains("Ran 1 shell command"),
        "git log is bash: {}",
        out.plain
    );
}

#[test]
fn test_compute_groups_single_turn() {
    let t = vec![
        TranscriptLine::User("hi".into()),
        tool_call("c1", "bash", "ls -la", ToolOutcome::Success),
        tool_result("c1", ToolOutcome::Success),
        tool_call("c2", "read", "a.rs", ToolOutcome::Success),
        tool_result("c2", ToolOutcome::Success),
    ];
    let g = compute_fold_groups(&t, false);
    assert_eq!(g.len(), 1);
    assert_eq!(g[0].start, 1);
    assert_eq!(g[0].end, 5);
    assert_eq!(g[0].stats.list, 1);
    assert_eq!(g[0].stats.read_count(), 1);
    assert!(!g[0].active);
}

#[test]
fn test_compute_groups_error_breaks() {
    let t = vec![
        TranscriptLine::User("hi".into()),
        tool_call("c1", "bash", "ls", ToolOutcome::Success),
        tool_result("c1", ToolOutcome::Success),
        tool_call("c2", "bash", "rm -rf", ToolOutcome::Error),
        tool_result("c2", ToolOutcome::Error),
        tool_call("c3", "read", "b.rs", ToolOutcome::Success),
        tool_result("c3", ToolOutcome::Success),
    ];
    let g = compute_fold_groups(&t, false);
    // Two groups: {c1} and {c3}, with the error call c2 breaking them.
    assert_eq!(g.len(), 2);
    assert_eq!(g[0].start, 1);
    assert_eq!(g[0].end, 3);
    assert_eq!(g[1].start, 5);
    assert_eq!(g[1].end, 7);
}

#[test]
fn test_compute_groups_agent_breaks() {
    let t = vec![
        TranscriptLine::User("hi".into()),
        tool_call("c1", "bash", "ls", ToolOutcome::Success),
        tool_result("c1", ToolOutcome::Success),
        TranscriptLine::Agent("found it".into()),
        tool_call("c2", "read", "b.rs", ToolOutcome::Success),
        tool_result("c2", ToolOutcome::Success),
    ];
    let g = compute_fold_groups(&t, false);
    // Two groups: the Agent line breaks the run.
    assert_eq!(g.len(), 2);
    assert_eq!(g[0].start, 1);
    assert_eq!(g[0].end, 3);
    assert_eq!(g[1].start, 4);
    assert_eq!(g[1].end, 6);
}

#[test]
fn test_compute_groups_active() {
    let t = vec![
        TranscriptLine::User("hi".into()),
        tool_call("c1", "bash", "ls", ToolOutcome::Success),
        tool_result("c1", ToolOutcome::Success),
    ];
    let g = compute_fold_groups(&t, true);
    assert_eq!(g.len(), 1);
    assert!(g[0].active);
    // When not busy, the same group is not active.
    let g2 = compute_fold_groups(&t, false);
    assert!(!g2[0].active);
}

#[test]
fn test_compute_groups_active_last() {
    let t = vec![
        TranscriptLine::User("first".into()),
        tool_call("c1", "bash", "ls", ToolOutcome::Success),
        tool_result("c1", ToolOutcome::Success),
        TranscriptLine::User("second".into()),
        tool_call("c2", "read", "b.rs", ToolOutcome::Success),
        tool_result("c2", ToolOutcome::Success),
    ];
    let g = compute_fold_groups(&t, true);
    assert_eq!(g.len(), 2);
    assert!(!g[0].active, "first turn is not active");
    assert!(g[1].active, "last turn is active");
}

#[test]
fn test_accumulate_brief_matches_accumulate() {
    let mut a = ToolStats::default();
    accumulate(&mut a, "bash", &serde_json::json!({"command": "grep foo"}));
    let mut b = ToolStats::default();
    accumulate_brief(&mut b, "bash", "grep foo");
    assert_eq!(a, b);
}

#[test]
fn test_slots_collapsed_single_turn() {
    let t = vec![
        TranscriptLine::User("hi".into()),
        tool_call("c1", "bash", "ls -la", ToolOutcome::Success),
        tool_result("c1", ToolOutcome::Success),
        tool_call("c2", "read", "a.rs", ToolOutcome::Success),
        tool_result("c2", ToolOutcome::Success),
        TranscriptLine::Agent("done".into()),
    ];
    let expanded = HashSet::new();
    let slots = display_slots(&t, &compute_fold_groups(&t, false), &expanded, false);
    assert_eq!(slots.len(), 3);
    assert!(matches!(slots[0], DisplaySlot::Line(0, _)));
    assert!(matches!(slots[1], DisplaySlot::Summary(_)));
    assert!(matches!(slots[2], DisplaySlot::Line(5, _)));
}

#[test]
fn test_slots_expanded_summary_header() {
    // Expanded group: the Summary stays as a clickable collapse-handle
    // header, then each line.
    let t = vec![
        TranscriptLine::User("hi".into()),
        tool_call("c1", "bash", "ls", ToolOutcome::Success),
        tool_result("c1", ToolOutcome::Success),
        TranscriptLine::Agent("done".into()),
    ];
    let mut expanded = HashSet::new();
    expanded.insert("c1#0".to_string());
    let slots = display_slots(&t, &compute_fold_groups(&t, false), &expanded, false);
    assert_eq!(slots.len(), 5);
    assert!(matches!(slots[0], DisplaySlot::Line(0, _)));
    assert!(matches!(slots[1], DisplaySlot::Summary(_)));
    assert!(matches!(slots[2], DisplaySlot::Line(1, _)));
    assert!(matches!(slots[3], DisplaySlot::Line(2, _)));
    assert!(matches!(slots[4], DisplaySlot::Line(3, _)));
}

#[test]
fn test_slots_active_single_call() {
    let t = vec![
        TranscriptLine::User("hi".into()),
        tool_call("c1", "bash", "ls", ToolOutcome::Success),
        tool_result("c1", ToolOutcome::Success),
    ];
    let expanded = HashSet::new();
    let slots = display_slots(&t, &compute_fold_groups(&t, true), &expanded, false);
    assert_eq!(slots.len(), 3);
    assert!(matches!(slots[0], DisplaySlot::Line(0, _)));
    assert!(matches!(slots[1], DisplaySlot::Line(1, _)));
    assert!(matches!(slots[2], DisplaySlot::Line(2, _)));
}

#[test]
fn test_slots_active_multi_call() {
    // Active (in-flight) multi-call group: show each call directly — active
    // groups stay expanded, not buried behind a "Running N
    // commands" summary; we show each call + its folded result as it
    // lands, so the user tracks progress. No Summary header while
    // active; the group collapses to the summary only once completed.
    let t = vec![
        TranscriptLine::User("hi".into()),
        tool_call("c1", "bash", "ls", ToolOutcome::Success),
        tool_result("c1", ToolOutcome::Success),
        tool_call("c2", "bash", "find .", ToolOutcome::Success),
        tool_result("c2", ToolOutcome::Success),
        tool_call("c3", "read", "a.rs", ToolOutcome::Success),
        tool_result("c3", ToolOutcome::Success),
    ];
    let expanded = HashSet::new();
    let slots = display_slots(&t, &compute_fold_groups(&t, true), &expanded, false);
    // Line(0) user + all 6 tool lines (no summary while active).
    assert_eq!(slots.len(), 7);
    assert!(matches!(slots[0], DisplaySlot::Line(0, _)));
    assert!(matches!(slots[1], DisplaySlot::Line(1, _)));
    assert!(matches!(slots[6], DisplaySlot::Line(6, _)));
    // Expanding is a no-op while active (already showing each line).
    let mut exp = HashSet::new();
    exp.insert("c1#0".to_string());
    let slots2 = display_slots(&t, &compute_fold_groups(&t, true), &exp, false);
    assert_eq!(slots2.len(), 7);
}

#[test]
fn test_memory_notice_slots() {
    let notice = TranscriptLine::System(
        "Memory saved by the agent: 2 changes · /memory\n  ⎿  updated alpha · scope: auto\n  ⎿  updated beta · scope: auto"
            .to_string(),
    );
    let t = vec![notice.clone()];
    // Collapsed by default: one NoticeCollapsed slot, keyed by occurrence.
    let slots = display_slots(&t, &compute_fold_groups(&t, false), &HashSet::new(), false);
    assert_eq!(slots.len(), 1);
    assert!(matches!(
        slots[0],
        DisplaySlot::NoticeCollapsed { ref key, idx: 0 } if key == "mg#0"
    ));
    // A non-notice System line is a plain Line, not a fold slot.
    let t2 = vec![TranscriptLine::System("forgot alpha".to_string())];
    let slots = display_slots(
        &t2,
        &compute_fold_groups(&t2, false),
        &HashSet::new(),
        false,
    );
    assert!(matches!(slots[0], DisplaySlot::Line(0, None)));
    // Expanding the key reveals the notice detail as a Line slot.
    let mut expanded = HashSet::new();
    expanded.insert("mg#0".to_string());
    let slots = display_slots(&t, &compute_fold_groups(&t, false), &expanded, false);
    assert!(matches!(
        slots[0],
        DisplaySlot::NoticeExpanded { ref key, idx: 0 } if key == "mg#0"
    ));
}

/// A notice's summary trails the toggle that matches the state it is in: a
/// collapsed row offers expand, an open row offers collapse.
#[test]
fn test_notice_summary_toggle() {
    let set = detect_glyph_set();
    let summary = "Memory saved by the agent: 2 changes · /memory";
    let text = format!(
        "{summary}\n  {}  updated alpha · scope: auto",
        set.result_gutter()
    );
    let texts =
        |rows: Vec<NoticeLine>| -> Vec<String> { rows.into_iter().map(|row| row.text).collect() };
    assert_eq!(
        texts(notice_lines(&text, false, 200)),
        vec![format!(
            "{} {summary}{}",
            set.notice_marker(),
            set.expand_mark()
        )]
    );
    assert_eq!(
        texts(notice_lines(&text, true, 200)),
        vec![
            format!("{} {summary}{}", set.notice_marker(), set.collapse_mark()),
            format!("  {}  updated alpha · scope: auto", set.result_gutter()),
        ]
    );
}

/// A notice slot pointed at a line that is not a notice counts one row: the
/// slot walk never pairs them, and a defensive count must not invent rows.
#[test]
fn test_notice_slot_rows_fallback() {
    let slot = DisplaySlot::NoticeCollapsed {
        key: "mg#0".to_string(),
        idx: 0,
    };
    let line = TranscriptLine::Agent("a reply".to_string());
    assert_eq!(notice_slot_rows(&slot, &line, 40), 1);
}

/// Every row the notice publishes fits one terminal line at any width. The
/// draw pass slices its row list by the count, so a row that draws as two
/// lines shifts every row below it and clips the transcript tail.
#[test]
fn test_notice_rows_fit_width() {
    let text = "Memory saved by the agent: 2 changes · /memory\n  ⎿  updated alpha · scope: auto\n  ⎿  deleted a-key-that-outgrows-the-pane · scope: auto";
    for expanded in [false, true] {
        for width in [16usize, 24, 40, 80] {
            for row in notice_lines(text, expanded, width) {
                assert_eq!(
                    wrap_line(&row.text, width).len(),
                    1,
                    "row {:?} outgrows width {width}",
                    row.text
                );
            }
        }
    }
}

#[test]
fn test_notice_shape_matches() {
    assert!(is_memory_notice(&TranscriptLine::System(
        "Memory saved by the agent: 2 changes · /memory".to_string()
    )));
    assert!(is_memory_notice(&TranscriptLine::System(
        "Memory extracted in background: 1 change · /memory\n  ⎿  created alpha · scope: project"
            .to_string()
    )));
    assert!(!is_memory_notice(&TranscriptLine::System(
        "forgot alpha".to_string()
    )));
    assert!(!is_memory_notice(&TranscriptLine::System(
        "memory: no such key".to_string()
    )));
    assert!(!is_memory_notice(&TranscriptLine::System(
        "a toggle line".to_string()
    )));
    assert!(!is_memory_notice(&TranscriptLine::Agent(
        "Memory files".to_string()
    )));
}

/// A git verb appearing inside a grep pattern does not produce an empty
/// git op or skip normal bash counting. The original session command that
/// surfaced the bug.
#[test]
fn test_grep_pattern_bash() {
    let cmd = r#"cd /path && git log --oneline -1; ps -ax | grep -E "check_code|run_tests|git commit" | grep -v grep | wc -l"#;
    let t = vec![
        TranscriptLine::User("hi".into()),
        tool_call("c1", "bash", cmd, ToolOutcome::Success),
        tool_result_body("c1", "1", ToolOutcome::Success),
        TranscriptLine::Agent("done".into()),
    ];
    let g = compute_fold_groups(&t, false);
    assert_eq!(g.len(), 1);
    assert!(
        g[0].git_operations.is_empty(),
        "no git operation from grep pattern"
    );
    assert_eq!(g[0].stats.total(), 1, "counted as one bash command");
    let out = render_summary(
        &g[0].stats,
        &g[0].git_operations,
        false,
        Some(ToggleHint::Expand),
        120,
    );
    assert!(!out.plain.is_empty(), "summary is non-empty");
}

/// A real git push with no ref update (Everything up-to-date) produces no
/// git op and falls back to normal bash counting.
#[test]
fn test_push_noop_bash() {
    let t = vec![
        TranscriptLine::User("hi".into()),
        tool_call("c1", "bash", "git push", ToolOutcome::Success),
        tool_result_body("c1", "Everything up-to-date\n", ToolOutcome::Success),
        TranscriptLine::Agent("done".into()),
    ];
    let g = compute_fold_groups(&t, false);
    assert_eq!(g.len(), 1);
    assert!(
        g[0].git_operations.is_empty(),
        "no git operation from a no-op push"
    );
    assert_eq!(g[0].stats.bash, 1, "counted as bash");
    let out = render_summary(
        &g[0].stats,
        &g[0].git_operations,
        false,
        Some(ToggleHint::Expand),
        120,
    );
    assert!(
        out.plain.contains("shell command"),
        "summary shows bash count: {}",
        out.plain
    );
}

/// A fold group with no stats and no non-empty git ops has no summary.
/// The row counter and renderer both skip it so no blank row appears.
#[test]
fn test_empty_group_no_summary() {
    let g = FoldGroup {
        key: "c1#0".into(),
        call_id: "c1".into(),
        start: 0,
        end: 2,
        stats: ToolStats::default(),
        active: false,
        hint: Some("$ cmd".into()),
        git_operations: vec![GitOperation {
            commit: None,
            push: None,
            branch: None,
            pr: None,
        }],
    };
    assert!(!g.has_summary());
    // A group with stats does have a summary even with an empty git op.
    let mut g2 = g.clone();
    g2.stats.bash = 1;
    assert!(g2.has_summary());
}

/// A summary longer than the pane keeps its trailing toggle hint whole: the
/// counts give way first so the affordance the row promises stays readable.
#[test]
fn test_summary_keeps_toggle_hint() {
    let s = ToolStats {
        search: 2,
        read_paths: (0..12).map(|i| format!("src/module{i}.rs")).collect(),
        edit: 7,
        write: 3,
        bash: 4,
        ..Default::default()
    };
    let out = render_summary(&s, &[], false, Some(ToggleHint::Expand), 56);
    let text: String = out
        .line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    let mark = detect_glyph_set().expand_mark();
    assert!(
        text.ends_with(mark),
        "the affordance survives truncation: {text:?}"
    );
    assert!(
        UnicodeWidthStr::width(text.as_str()) <= 56,
        "the fitted row stays within the pane: {text:?}"
    );
    assert!(
        out.plain.contains("Searched for 2 patterns"),
        "the plain copy text stays complete: {:?}",
        out.plain
    );
    assert!(
        !out.plain.contains(mark),
        "the affordance stays out of the copy text: {:?}",
        out.plain
    );
}

/// A summary whose hint cannot share the pane with its lead drops the hint
/// and stays within the width instead of overflowing.
#[test]
fn test_summary_tight_width() {
    let s = ToolStats {
        search: 2,
        ..Default::default()
    };
    let out = render_summary(&s, &[], false, Some(ToggleHint::Expand), 4);
    let text: String = out
        .line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(
        UnicodeWidthStr::width(text.as_str()) <= 4,
        "the row fits the narrow pane: {text:?}"
    );
    assert!(
        !text.contains(detect_glyph_set().expand_mark()),
        "no room for the hint: {text:?}"
    );
}

mod groups;
