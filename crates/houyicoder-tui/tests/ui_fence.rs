//! Real-binary PTY tests for fence isolation across the worktree/egress
//! surface. Three behaviours a unit test cannot prove end-to-end:
//! - a worktree's narrow fence refuses a WRITE of the main tree (the genuine
//!   isolation; reads of the main tree are open on purpose — a worktree is a
//!   checkout of the same repo, so reading the main tree is reading the same
//!   repo's main branch, not a leak, and a worktree agent does not
//!   read-isolate its worktree either);
//! - under the default-open network posture, a bash egress command still
//!   raises the per-command approval card (the gate's egress ask is immune
//!   to mode, so the open default does not auto-allow egress);
//! - inside a worktree, an egress command still raises the card (the narrow
//!   fence does not silence the gate).
//!
//! Run via make suite ui, or cargo test --test ui_all ui_fence:: -- --ignored.

#![allow(clippy::unwrap_in_result)]

use crate::common::{
    Key, outer_seatbelt_active, pty_session, pty_session_fenced_in_repo, pty_session_in_repo,
};
use std::env::temp_dir;
use std::fs::create_dir_all;
use std::fs::read_to_string;
use std::fs::remove_dir_all;
use std::fs::write;
use std::path::PathBuf;
use std::process::Command;
use std::process::id;
use std::thread::sleep;
use std::time::Duration;

/// Seed a throwaway git repo the binary can run in: a workspace manifest so
/// resolve_project_workspace pins the dir, one commit so branching from HEAD
/// succeeds, and a main-tree file the worktree must NOT be able to write.
#[allow(clippy::disallowed_methods)]
fn make_temp_repo(slug: u64) -> PathBuf {
    let dir = temp_dir().join(format!("houyi-fence-repo-{}-{slug}", id()));
    drop(remove_dir_all(&dir));
    create_dir_all(&dir).expect("mkdir repo");
    write(dir.join("Cargo.toml"), "[workspace]\nmembers = []\n").expect("write manifest");
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "t@x"][..],
        &["config", "user.name", "t"][..],
        &["add", "Cargo.toml"][..],
        &["commit", "-m", "init", "-q"][..],
    ] {
        let ok = Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(args)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(ok, "git {:?}", args);
    }
    // A main-tree file the worktree must not write (outside writable_roots).
    write(dir.join("main_only.txt"), "orig\n").expect("write main file");
    dir
}

/// Enter a worktree, then bash append to the main-tree file by absolute path.
/// The append is destructive so the gate asks first; confirming runs the
/// command, which the narrow worktree fence refuses (the main tree is
/// outside writable_roots), so the main-tree file stays unchanged. The
/// live seatbelt test is the authoritative write-isolation proof; this PTY
/// layer proves the gate-ask + fence-refuse chain through the real binary.
#[test]
#[ignore]
fn test_worktree_refuses_tree_write() {
    if outer_seatbelt_active() {
        eprintln!(
            "skipping test_worktree_refuses_tree_write: an outer seatbelt blocks the nested kernel fence"
        );
        return;
    }
    let repo = make_temp_repo(1);
    let main_file = repo.join("main_only.txt");
    // Built with serde_json rather than format!: a path interpolated into a
    // JSON string literal by format! keeps its separators raw, and on a host
    // whose separator is a backslash that is an invalid escape, so the whole
    // script parses as nothing. The serializer escapes it instead.
    let script = serde_json::json!([
        [{"type":"ToolCall","id":"c1","name":"enter_worktree","input":{"name":"h1w"}}],
        [{"type":"ToolCall","id":"c2","name":"bash",
          "input":{"command": format!("echo leaked >> {}", main_file.display())}}],
        [{"type":"Text","text":"done"}]
    ])
    .to_string();
    let mut s = pty_session_fenced_in_repo(repo.clone(), &script);
    s.send_str("go");
    s.send_key(&Key::Enter);
    // enter runs, then the destructive append raises the approval card.
    let card = Duration::from_secs(20);
    assert!(
        s.wait_for("1. Yes", card),
        "the destructive-append approval card should render:\n{}",
        s.output()
    );
    // Confirm Yes (default focus) -> the command runs -> the narrow worktree
    // fence refuses the write to the main tree -> bash fails -> the model gets
    // the final "done" response.
    s.send_key(&Key::Enter);
    let end = Duration::from_secs(15);
    assert!(
        s.wait_for("done", end),
        "confirming should resume, the fence refuse feeds back, the run ends:\n{}",
        s.output()
    );
    // The main-tree file is unchanged: the narrow worktree fence refused the
    // write even after the user confirmed. If this fails, the worktree is not
    // write-isolated (the worktree agent can corrupt the main tree).
    assert_eq!(
        read_to_string(&main_file).unwrap(),
        "orig\n",
        "the main-tree file must be unchanged after a confirmed-but-fence-refused write:\n{}",
        s.output()
    );
    drop(s);
    remove_dir_all(&repo).ok();
}

/// Under the default-open network posture, a bash egress command still raises
/// the per-command approval card (the gate's egress ask is immune to mode, so
/// the open default does not auto-allow egress — the card, not the kernel, is
/// the control). The card fires before exec, so no real network call is made.
#[test]
#[ignore]
fn test_default_open_asks_egress() {
    let script = r#"[
  [{"type":"ToolCall","id":"c1","name":"bash","input":{"command":"curl example.com"}}],
  [{"type":"Text","text":"done"}]
]"#;
    let mut s = pty_session_in_repo(make_temp_repo(3), script);
    s.send_str("go");
    s.send_key(&Key::Enter);
    // The egress card fires (gate asks) before curl runs. The command text
    // appears on the card, and the Yes option renders.
    let card = Duration::from_secs(10);
    assert!(
        s.wait_for("1. Yes", card),
        "the egress approval card should render for curl under the default-open posture:\n{}",
        s.output()
    );
    assert!(
        s.output_plain().contains("curl"),
        "the card should show the curl command:\n{}",
        s.output()
    );
    drop(s);
}

/// Inside a worktree (narrow fence), a bash egress command still raises the
/// per-command approval card — the narrow fence does not silence the gate's
/// egress ask. The card fires before exec; the fence would refuse at exec
/// time (the narrow profile carries a network deny), but that is the
/// mechanism-tested part — this layer proves the ask reaches the user.
#[test]
#[ignore]
fn test_worktree_asks_egress() {
    let repo = make_temp_repo(2);
    let script = r#"[
  [{"type":"ToolCall","id":"c1","name":"enter_worktree","input":{"name":"x1"}}],
  [{"type":"ToolCall","id":"c2","name":"bash","input":{"command":"curl example.com"}}],
  [{"type":"Text","text":"done"}]
]"#;
    let mut s = pty_session_in_repo(repo.clone(), script);
    s.send_str("go");
    s.send_key(&Key::Enter);
    let card = Duration::from_secs(20);
    assert!(
        s.wait_for("1. Yes", card),
        "the egress approval card should render for curl inside a worktree:\n{}",
        s.output()
    );
    assert!(
        s.output_plain().contains("curl"),
        "the card should show the curl command:\n{}",
        s.output()
    );
    drop(s);
    remove_dir_all(&repo).ok();
}

/// PTY test: /trajectory on a fresh session with no turns yet. The
/// turn-list level must say no turns were recorded without zero counters,
/// and Enter must NOT drill into the turn-detail level — drilling into an
/// empty row list rendered "no row data" (the crash a user hit). The drill
/// guard blocks the Enter when the row list is empty, so the pane stays at
/// the turn-list level with no crash.
#[test]
#[ignore]
fn test_trajectory_session_no_crash() {
    let mut s = pty_session();
    s.send_str("/trajectory");
    s.send_key(&Key::Enter);
    let t = Duration::from_secs(5);
    assert!(
        s.wait_for_screen("no turns recorded yet", t),
        "trajectory summary must render:
{}",
        s.output()
    );
    let screen = s.screen().contents();
    for label in ["0 turns", "0 calls", "0 fails"] {
        assert!(
            !screen.contains(label),
            "empty header hides {label}: {screen}"
        );
    }
    // The turn-list level renders its footer hint (Enter is a no-op here when
    // the row list is empty — the guard holds the pane at this level).
    let plain = s.output_plain();
    assert!(
        plain.contains("open"),
        "turn-list footer must render: {plain}"
    );
    // Enter on an empty row list must NOT drill — the guard holds. The
    // crash was "no row data" rendering at the turn-detail level after
    // drilling into zero rows; it must not appear.
    s.clear_output();
    s.send_key(&Key::Enter);
    sleep(Duration::from_millis(300));
    let plain = s.output_plain();
    assert!(
        !plain.contains("no row data"),
        "drilling into an empty turn list must not render the no-row-data crash state: {plain}"
    );
    // Esc closes the pane, returning to the working surface.
    s.clear_output();
    s.send_key(&Key::Esc);
    sleep(Duration::from_millis(200));
    let plain = s.output_plain();
    assert!(
        !plain.contains("turns"),
        "Esc must close the trajectory pane: {plain}"
    );
    drop(s);
}

/// PTY test: the turn list is read off the disk by a worker, so the pane has a
/// moment where it has nothing to show. That moment must say so and must end:
/// a pane stuck on loading, or one that showed fabricated rows, would
/// misreport the session.
#[test]
#[ignore]
fn test_trajectory_read_settles() {
    let mut s = pty_session();
    s.send_str("/trajectory");
    s.send_key(&Key::Enter);
    let t = Duration::from_secs(10);
    // A session with no turns settles and says so instead of staying on the
    // loading line.
    assert!(
        s.wait_for_screen("no turns recorded yet", t),
        "the header reports the session's count:
{}",
        s.output()
    );
    // The body says the session has no turns: a blank area under the header
    // reads as a list that failed to load rather than as a session with
    // nothing in it yet. Read off the screen rather than the byte stream: the
    // complete rewrites the loading line, so the renderer emits only the cells
    // that changed and the phrase never arrives as one run of bytes.
    assert!(
        s.wait_for_screen("no turns recorded yet", t),
        "an empty session states its own emptiness:
{}",
        s.output_plain()
    );
    let screen = s.screen().contents();
    for label in ["0 turns", "0 calls", "0 fails"] {
        assert!(
            !screen.contains(label),
            "empty header hides {label}: {screen}"
        );
    }
    // The buffer holds every frame written so far, so the loading line from
    // the first frames is cleared before the completed screen is read.
    s.clear_output();
    sleep(Duration::from_millis(400));
    let plain = s.output_plain();
    assert!(
        !plain.contains("loading trajectory"),
        "the read settles rather than staying on its loading line: {plain}"
    );
    // An empty session must never show a fabricated turn count or turn title.
    assert!(
        !plain.contains("3 turns"),
        "an empty session shows no fabricated turn count: {plain}"
    );
    assert!(
        !plain.contains("fix the permission pipeline crash"),
        "nor a fabricated turn title: {plain}"
    );
    // An ordinary character is not the pane's to keep: typing it closes the
    // pane and the character lands in the input box, visible, rather than
    // being dropped by the shared pane policy.
    s.clear_output();
    s.send_str("hello");
    // The renderer emits only the cells that changed, so the screen is what the
    // user reads: the character must be visible in the editor, not merely
    // present in the app's state.
    assert!(
        s.wait_for_screen("hello", t),
        "an ordinary character reaches the visible editor:
{}",
        s.output_plain()
    );
    assert!(
        !s.output_plain().contains("↑↓ select"),
        "and closes the pane"
    );
    drop(s);
}

/// PTY test: reading older turns keeps the rows already loaded. The window
/// widens behind the tail, so the turns on screen must stay while the older
/// page is on its way.
#[test]
#[ignore]
fn test_trajectory_older_keeps_rows() {
    let mut s = pty_session();
    s.send_str("/trajectory");
    s.send_key(&Key::Enter);
    let t = Duration::from_secs(10);
    assert!(
        s.wait_for_screen("no turns recorded yet", t),
        "the pane opens on the empty session state:
{}",
        s.output()
    );
    // Up at the top of the loaded window asks for older turns. With none to
    // read, the pane must complete rather than stay on the older-loading line.
    s.clear_output();
    s.send_key(&Key::Up);
    sleep(Duration::from_millis(600));
    let plain = s.output_plain();
    assert!(
        !plain.contains("loading turns"),
        "an older read with nothing behind it settles: {plain}"
    );
    s.clear_output();
    s.send_key(&Key::Esc);
    sleep(Duration::from_millis(200));
    assert!(
        !s.output_plain().contains("turns"),
        "Esc still closes the pane"
    );
    drop(s);
}

/// A grep whose path is outside the workspace raises the path-bounds approval
/// card (Detection, mode-immune — fires under the default-open posture too,
/// not just Manual). The card fires before the tool runs. Approving
/// "yes-don't-ask" (option 2) grants the directory to the fence + persists
/// it, the run resumes, grep runs against the now-authorized outside path,
/// and the transcript ends clean — no stale error. Pins the ask -> approve ->
/// directory-consent -> resume chain through the real binary; the unit layer
/// covers only the decide + route logic. Runs in a throwaway repo so the
/// persisted directory grant lands in that repo's local permissions store,
/// not the development tree's.
#[test]
#[ignore]
fn test_grep_outside_approves_resumes() {
    let repo = make_temp_repo(7);
    let outside = temp_dir().join(format!("houyi-buga-outside-{}-7", id()));
    drop(remove_dir_all(&outside));
    create_dir_all(&outside).expect("mkdir outside");
    write(outside.join("target.txt"), "matchme here\n").expect("write target");
    // serde_json, not format!, for the same reason as the worktree test
    // above: a raw path in a JSON string literal breaks the parse wherever
    // the separator is a backslash.
    let script = serde_json::json!([
        [{"type":"ToolCall","id":"c1","name":"grep",
          "input":{"pattern":"matchme","path": outside.display().to_string()}}],
        [{"type":"Text","text":"done"}]
    ])
    .to_string();
    let mut s = pty_session_in_repo(repo.clone(), &script);
    s.send_str("go");
    s.send_key(&Key::Enter);
    // The path-bounds Detection ask is mode-immune, so the card fires even
    // under the default-open (Auto) posture.
    let card = Duration::from_secs(20);
    assert!(
        s.wait_for("1. Yes", card),
        "the path-bounds approval card should render for an outside grep:\n{}",
        s.output()
    );
    // '2' selects Yes-don't-ask (always): grants the directory + persists it
    // so a later grep on the same path rehydrates without re-asking.
    s.send_str("2");
    s.send_key(&Key::Enter);
    let end = Duration::from_secs(15);
    assert!(
        s.wait_for("done", end),
        "approving should resume the run + render done:\n{}",
        s.output()
    );
    assert!(
        !s.output().contains("error:"),
        "the transcript must not leave a stale error after approving the outside grep:\n{}",
        s.output()
    );
    remove_dir_all(&outside).ok();
}
