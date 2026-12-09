//! Ecosystem skill loading: a skill in the .claude/skills/ directory is
//! discovered, listed, and invocable via the @skill: activation prefix.
//! Proves the cross-ecosystem compatibility path works end-to-end.

use crate::common::{
    self, Key, RENDER_TIMEOUT, fresh_temp_dir, pty_session_with_home, run_skill_command,
};
use houyicoder_platform::desktop::glyphs::detect_glyph_set;
use std::fs::create_dir_all;
use std::fs::write;
use std::thread::sleep;
use std::time::{Duration, Instant};

/// Build a PTY session with a temp HOME (containing a .claude/skills/
/// ecosystem skill) and a temp workspace (containing a native skill).
fn ecosystem_session() -> common::PtySession {
    let home = fresh_temp_dir("eco-home");
    let repo = fresh_temp_dir("eco-repo");
    let eco_dir = home.join(".claude").join("skills").join("mock-eco");
    create_dir_all(&eco_dir).unwrap();
    write(
        eco_dir.join("SKILL.md"),
        "---\nname: mock-eco\ndescription: an ecosystem skill\n---\neco body\n",
    )
    .unwrap();
    let native_dir = home.join(".houyicoder").join("skills").join("mock-native");
    create_dir_all(&native_dir).unwrap();
    write(
        native_dir.join("SKILL.md"),
        "---\nname: mock-native\ndescription: a native skill\n---\nnative body\n",
    )
    .unwrap();
    let script = r#"[[{"type":"Text","text":"eco-done"}]]"#;
    pty_session_with_home(repo, home, script)
}

/// Both ecosystem and native skills are discovered and appear in the
/// /skills listing.
#[test]
#[ignore]
fn test_ecosystem_skill_discovered() {
    let mut s = ecosystem_session();
    s.wait_for("let's build", RENDER_TIMEOUT);
    common::run_slash_command(&mut s, "skills");
    assert!(
        s.wait_for("mock-eco", RENDER_TIMEOUT),
        "ecosystem skill discovered: {}",
        s.output()
    );
    assert!(
        s.output().contains("mock-native"),
        "native skill discovered: {}",
        s.output()
    );
    drop(s);
}

/// @skill:mock-eco activates the ecosystem skill — the stub provider
/// responds, proving the skill was resolved (not refused as unknown).
#[test]
#[ignore]
fn test_ecosystem_skill_invoke() {
    let mut s = ecosystem_session();
    run_skill_command(&mut s, "mock-eco");
    assert!(
        s.wait_for("eco-done", RENDER_TIMEOUT),
        "ecosystem skill invoked (stub replied): {}",
        s.output()
    );
    assert!(
        s.output().contains("@skill:mock-eco"),
        "user echo has skill prefix: {}",
        s.output()
    );
    drop(s);
}

/// A session whose only skill carries a description longer than the pane, so
/// the detail has to wrap it rather than stop at the right edge.
fn long_description_session() -> common::PtySession {
    let home = fresh_temp_dir("wrap-home");
    let repo = fresh_temp_dir("wrap-repo");
    let dir = home.join(".houyicoder").join("skills").join("mock-long");
    create_dir_all(&dir).unwrap();
    // Long enough that an unwrapped row clips the tail at any harness width,
    // so the assertion cannot pass on a clipped row.
    let filler = "wrap ".repeat(usize::from(common::COLS));
    write(
        dir.join("SKILL.md"),
        format!("---\nname: mock-long\ndescription: {filler}zzwrap-tail\n---\nlong body\n"),
    )
    .unwrap();
    let script = r#"[[{"type":"Text","text":"wrap-done"}]]"#;
    pty_session_with_home(repo, home, script)
}

/// The detail wraps a description longer than the pane instead of clipping it
/// at the right edge, so the tail of the text stays readable. A row clipped at
/// the edge drops its tail entirely, so the tail token is what separates a
/// wrapped row from a clipped one.
#[test]
#[ignore]
fn test_long_skill_description_wraps() {
    let mut s = long_description_session();
    s.wait_for("let's build", RENDER_TIMEOUT);
    common::run_slash_command(&mut s, "skills");
    assert!(
        s.wait_for_screen("- mock-long:", RENDER_TIMEOUT),
        "the skill is listed:\n{}",
        s.screen().contents()
    );
    // Managed bundled skills (e.g. skillify) sort ahead of User skills, so step
    // down to mock-long rather than assuming it sits at cursor 0.
    let cursor = detect_glyph_set().picker_cursor().trim();
    for _ in 0..8 {
        if s.screen()
            .contents()
            .lines()
            .any(|l| l.contains("- mock-long:") && l.trim_start().starts_with(cursor))
        {
            break;
        }
        let before = s.screen().contents();
        s.send_key(&Key::Down);
        let deadline = Instant::now() + RENDER_TIMEOUT;
        while Instant::now() < deadline && s.screen().contents() == before {
            sleep(Duration::from_millis(5));
        }
    }
    assert!(
        s.screen()
            .contents()
            .lines()
            .any(|l| l.contains("- mock-long:") && l.trim_start().starts_with(cursor)),
        "mock-long must be selected before opening:\n{}",
        s.screen().contents()
    );
    s.send_key(&Key::Enter);
    assert!(
        s.wait_for_screen("zzwrap-tail", RENDER_TIMEOUT),
        "the description tail renders past the pane edge:\n{}",
        s.screen().contents()
    );
    drop(s);
}
