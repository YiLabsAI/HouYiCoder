//! Real-binary PTY journeys for the expanded block gesture: a click inside
//! an expanded reasoning body collapses it and brings its receipt row back
//! into view, and the expand chord scopes to the blocks on screen instead of
//! reaching past the viewport edge to the newest block in the transcript.
//!
//! Run via make suite ui (builds the bin first) or
//! cargo test --test ui_all ui_block_click:: -- --ignored after cargo build --bin houyi.

#![allow(clippy::unwrap_in_result)]

use std::thread;
use std::time::{Duration, Instant};

use crate::common::{Key, PtySession, RENDER_TIMEOUT, pty_session_scripted};

fn screen_rows(s: &PtySession) -> Vec<String> {
    s.screen().contents().lines().map(str::to_string).collect()
}

fn wait_until(s: &PtySession, timeout: Duration, pred: impl Fn(&PtySession) -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred(s) {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    pred(s)
}

/// Left-button press and release at a screen position, one-based for the
/// terminal protocol.
fn click(s: &mut PtySession, col: u16, row: u16) {
    let seq = format!(
        "\x1b[<0;{};{}M\x1b[<0;{};{}m",
        col + 1,
        row + 1,
        col + 1,
        row + 1
    );
    s.send_bytes(seq.as_bytes());
}

/// Clicking a visible line of an expanded reasoning body collapses the block
/// and returns the viewport to its receipt row even after the body scrolled
/// the receipt above the top of the screen.
#[test]
#[ignore]
fn test_thought_body_click() {
    let think = (0..40)
        .map(|i| format!("THINKLINE {i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    let script = serde_json::json!([[
        {"type": "Reasoning", "text": think},
        {"type": "Text", "text": "done"}
    ]])
    .to_string();
    let mut s = pty_session_scripted(&script);
    s.send_str("go");
    s.send_key(&Key::Enter);
    assert!(
        s.wait_for_screen("done", RENDER_TIMEOUT),
        "the turn should end:\n{}",
        s.screen().contents()
    );
    // The receipt is visible at the tail, so the chord expands the block.
    s.send_key(&Key::Ctrl('o'));
    assert!(
        wait_until(&s, RENDER_TIMEOUT, |s| {
            s.screen().contents().contains("THINKLINE")
        }),
        "the reasoning body should expand into view:\n{}",
        s.screen().contents()
    );
    // Scroll to the bottom of the expanded body: the receipt row leaves the
    // viewport and the tail of the reasoning fills the screen.
    s.send_key(&Key::End);
    assert!(
        wait_until(&s, RENDER_TIMEOUT, |s| {
            s.screen().contents().contains("THINKLINE 39")
        }),
        "the reasoning body should scroll to its end:\n{}",
        s.screen().contents()
    );
    let rows = screen_rows(&s);
    assert!(
        !rows.iter().any(|line| line.contains("Thought for")),
        "the receipt row has scrolled above the viewport:\n{}",
        rows.join("\n")
    );
    let body: Vec<(usize, &String)> = rows
        .iter()
        .enumerate()
        .filter(|(_, line)| line.contains("THINKLINE"))
        .collect();
    assert!(
        body.len() > 2,
        "the expanded body fills several rows:\n{}",
        rows.join("\n")
    );
    let (row, _) = body[body.len() / 2];
    click(&mut s, 10, row as u16);
    assert!(
        wait_until(&s, RENDER_TIMEOUT, |s| {
            let text = s.screen().contents();
            text.contains("Thought for") && !text.contains("THINKLINE")
        }),
        "the click should collapse the block:\n{}",
        s.screen().contents()
    );
    let rows = screen_rows(&s);
    assert!(
        rows.iter().any(|line| line.contains("Thought for")),
        "the receipt row returns to the screen:\n{}",
        rows.join("\n")
    );
}

/// With the transcript parked above the tail, the expand chord acts on the
/// visible tool group instead of the newest reasoning block below the fold.
#[test]
#[ignore]
fn test_ctrl_o_scopes() {
    let filler = (0..40)
        .map(|i| format!("FILLERLINE {i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    let script = serde_json::json!([
        [
            {"type": "ToolCall", "id": "c1", "name": "bash", "input": {"command": "echo FOLDCMDA"}},
            {"type": "ToolCall", "id": "c2", "name": "bash", "input": {"command": "echo FOLDCMDB"}}
        ],
        [{"type": "Text", "text": format!("first done\n{filler}")}],
        [
            {"type": "Reasoning", "text": "REASONBOTTOM hidden body"},
            {"type": "Text", "text": "second done"}
        ]
    ])
    .to_string();
    let mut s = pty_session_scripted(&script);
    s.send_str("one");
    s.send_key(&Key::Enter);
    assert!(
        s.wait_for_screen("FILLERLINE 39", RENDER_TIMEOUT),
        "the first turn should complete:\n{}",
        s.screen().contents()
    );
    s.send_str("two");
    s.send_key(&Key::Enter);
    assert!(
        s.wait_for_screen("second done", RENDER_TIMEOUT),
        "the second turn should complete:\n{}",
        s.screen().contents()
    );
    for _ in 0..5 {
        s.send_key(&Key::PageUp);
    }
    assert!(
        wait_until(&s, RENDER_TIMEOUT, |s| {
            s.screen().contents().contains("FILLERLINE 01")
        }),
        "the scrolled view should show the transcript head:\n{}",
        s.screen().contents()
    );
    let rows = screen_rows(&s);
    assert!(
        !rows.iter().any(|line| line.contains("Thought for")),
        "the reasoning receipt is below the fold:\n{}",
        rows.join("\n")
    );
    s.send_key(&Key::Ctrl('o'));
    assert!(
        wait_until(&s, RENDER_TIMEOUT, |s| {
            s.screen().contents().contains("FOLDCMDA")
        }),
        "the visible tool group should expand:\n{}",
        s.screen().contents()
    );
    let rows = screen_rows(&s);
    assert!(
        !s.screen().contents().contains("REASONBOTTOM"),
        "the off-screen reasoning block stays collapsed:\n{}",
        rows.join("\n")
    );
}
