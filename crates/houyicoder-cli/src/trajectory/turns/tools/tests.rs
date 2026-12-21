//! Tests for the one-line summaries of bash records.

use houyicoder_tui::view::trajectory_pane::RecordOutcome;
use serde_json::json;

use super::*;

#[test]
fn test_bash_strips_workspace_cd() {
    let workspace = "/repo";
    assert_eq!(
        compact_cd_prefix_in("$ cd /repo && cargo test", workspace),
        "$ cargo test"
    );
    assert_eq!(
        compact_cd_prefix_in("$ cd \"/repo/\" && cargo test", workspace),
        "$ cargo test"
    );
    assert_eq!(
        compact_cd_prefix_in("$ cd '/repo' && cargo test", workspace),
        "$ cargo test"
    );
}

#[test]
fn test_bash_marks_other_dir() {
    let workspace = "/repo";
    assert_eq!(
        compact_cd_prefix_in("$ cd /repo/sub && cargo test", workspace),
        "$ @sub cargo test"
    );
    assert_eq!(
        compact_cd_prefix_in("$ cd \"/repo/other\" && cargo test", workspace),
        "$ @other cargo test"
    );
    assert_eq!(
        compact_cd_prefix_in("$ cargo test", workspace),
        "$ cargo test"
    );
    assert_eq!(compact_cd_prefix_in("$ cd / && ls", workspace), "$ @/ ls");
}

#[test]
fn test_bash_cd_keeps_failure() {
    let base = format!("$ cd '{}' && cargo test", current_workspace());
    let output = json!({"success": false, "exit_code": 101, "stderr": "assertion failed"});
    let summary = bash_summary(&base, &output, RecordOutcome::Failed, "assertion failed");
    assert_eq!(summary, "$ cargo test → exit 101: assertion failed");
}
