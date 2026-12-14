//! The importer: the load report it produces and the chain it rebuilds.

use super::*;
use std::env::temp_dir;
use std::error::Error;
use std::fs::File;
use std::fs::create_dir_all;
use std::fs::read_to_string;
use std::fs::write;
use std::io::BufRead;
use std::io::BufReader;
use std::path::Path;
use std::path::PathBuf;
use std::process::id;
use std::sync::atomic::{AtomicU64, Ordering};

fn write_cc_log(path: &Path, lines: &[&str]) {
    write(path, lines.join("\n") + "\n").unwrap();
}

#[test]
fn test_import_produces_sessions() {
    let tmp = tempfile_dir();
    let cc = tmp.join("cc.jsonl");
    write_cc_log(
        &cc,
        &[
            r#"{"type":"user","isMeta":false,"sessionId":"11111111-1111-1111-1111-111111111111","cwd":"/repo","timestamp":"2026-08-02T15:38:23.123Z","message":{"role":"user","content":"hi"}}"#,
            r#"{"type":"assistant","isMeta":false,"sessionId":"11111111-1111-1111-1111-111111111111","cwd":"/repo","timestamp":"2026-08-02T15:38:24.000Z","message":{"role":"assistant","model":"glm-5.2","content":[{"type":"text","text":"hello back"}]}}"#,
            r#"{"type":"mode","sessionId":"11111111-1111-1111-1111-111111111111"}"#,
        ],
    );
    let out = tmp.join("sessions");
    let summary = import_transcript(&cc, &out, "claude-code").expect("import");

    // Output log + descriptor exist.
    let sid = "11111111-1111-1111-1111-111111111111";
    let log = out.join(sid).join("log.jsonl");
    let descriptor = out.join(sid).join("session.json");
    assert!(log.exists(), "log.jsonl written");
    assert!(descriptor.exists(), "session.json written");
    assert_eq!(summary.events, 2, "user + assistant events (mode skipped)");

    // Descriptor carries the model + cwd + imported provenance.
    let sc: serde_json::Value =
        serde_json::from_str(&read_to_string(&descriptor).unwrap()).unwrap();
    assert_eq!(sc["model"], "glm-5.2");
    assert_eq!(sc["cwd"], "/repo");
    assert_eq!(sc["provenance"]["source_format"], "claude-code");

    // Chain verifies: each line's prev_hash = SHA-256 of the previous
    // line's bytes (the first is null).
    let lines: Vec<String> = BufRead::lines(BufReader::new(File::open(&log).unwrap()))
        .map(|l| l.unwrap())
        .collect();
    let mut prev: Option<PrevHash> = None;
    for line in &lines {
        let ev: houyicoder_context::SessionLogEntry = serde_json::from_str(line).unwrap();
        assert_eq!(ev.prev_hash, prev, "chain links at {}", line.len());
        let mut h = Sha256::new();
        h.update(line.as_bytes());
        let b: [u8; 32] = h.finalize().as_slice().try_into().unwrap();
        prev = Some(PrevHash(b));
    }
}

#[test]
fn test_import_missing_file() {
    let tmp = tempfile_dir();
    let out = tmp.join("sessions");
    let err = import_transcript(&tmp.join("nope.jsonl"), &out, "claude-code").unwrap_err();
    assert!(matches!(err, ImportError::TranscriptNotFound));
}

#[test]
fn test_import_no_session_id() {
    let tmp = tempfile_dir();
    let cc = tmp.join("empty.jsonl");
    write(&cc, r#"{"type":"user","message":{"content":"hi"}}"#).unwrap();
    let out = tmp.join("sessions");
    let err = import_transcript(&cc, &out, "claude-code").unwrap_err();
    assert!(matches!(err, ImportError::NoSessionId));
}

fn tempfile_dir() -> PathBuf {
    let mut p = temp_dir();
    p.push(format!("houyi-import-test-{}", id()));
    p.push(format!("{}", random_suffix()));
    create_dir_all(&p).unwrap();
    p
}

fn random_suffix() -> u64 {
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::SeqCst)
}

/// Every error variant renders a non-empty message.
#[test]
fn test_import_error_displays() {
    let cases = [
        ImportError::TranscriptNotFound,
        ImportError::NoSessionId,
        ImportError::InvalidSessionId("bad".into()),
        ImportError::Read("io".into()),
        ImportError::Write("io".into()),
        ImportError::Parse("json".into()),
    ];
    for err in &cases {
        assert!(!err.to_string().is_empty(), "error renders: {err:?}");
    }
    let boxed: Box<dyn Error> = Box::new(ImportError::TranscriptNotFound);
    assert!(!boxed.to_string().is_empty());
}
