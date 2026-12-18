use super::*;

/// Whether the result at a position is superseded in this log.
fn superseded(events: &[SessionLogEntry], i: usize) -> bool {
    RetentionIndex::new(events).is_superseded(i)
}

use std::sync::Arc;

use super::Tokenizer;
use crate::agent::cache_liveness::{CACHE_TTL_MS, CacheLivenessRetentionPolicy, CachedPrefixState};
use houyicoder_context::ContextError;
use houyicoder_context::SessionEvent;
use houyicoder_context::{CheckpointId, EventId, SessionId, SessionLogEntry};
use houyicoder_protocol::result_catalog::stored_result_id;
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

/// A backend that counts block_get calls so a test can assert the
/// Summarize and Evict tiers skip the retrieval. block_put stores bytes
/// so a marker with a real hash round-trips when Materialize fires.
struct CountingBackend {
    gets: AtomicUsize,
    store: Mutex<HashMap<String, Vec<u8>>>,
}

impl CountingBackend {
    fn new() -> Self {
        Self {
            gets: 0.into(),
            store: Mutex::new(HashMap::new()),
        }
    }
    fn gets(&self) -> usize {
        self.gets.load(Ordering::Relaxed)
    }
}

impl houyicoder_context::ContextBackend for CountingBackend {
    fn append(
        &self,
        _: houyicoder_context::SessionLogEntry,
    ) -> houyicoder_async::PFut<'_, Result<houyicoder_context::EventId, ContextError>> {
        Box::pin(async move { Err(ContextError::Unsupported) })
    }
    fn read_range(
        &self,
        _: houyicoder_context::SessionId,
        _: Option<houyicoder_context::EventId>,
        _: Option<houyicoder_context::EventId>,
    ) -> houyicoder_async::PFut<'_, Result<Vec<houyicoder_context::SessionLogEntry>, ContextError>>
    {
        Box::pin(async move { Ok(Vec::new()) })
    }
    fn replay(
        &self,
        _: houyicoder_context::SessionId,
    ) -> houyicoder_async::PFut<'_, Result<Vec<houyicoder_context::SessionLogEntry>, ContextError>>
    {
        Box::pin(async move { Ok(Vec::new()) })
    }
    fn write_checkpoint(
        &self,
        _: houyicoder_context::CheckpointManifest,
    ) -> houyicoder_async::PFut<'_, Result<houyicoder_context::CheckpointId, ContextError>> {
        Box::pin(async move { Err(ContextError::Unsupported) })
    }
    fn read_checkpoint(
        &self,
        _: houyicoder_context::CheckpointId,
    ) -> houyicoder_async::PFut<'_, Result<houyicoder_context::CheckpointManifest, ContextError>>
    {
        Box::pin(async move { Err(ContextError::Unsupported) })
    }
    fn list_checkpoints(
        &self,
        _: houyicoder_context::SessionId,
    ) -> houyicoder_async::PFut<'_, Result<Vec<houyicoder_context::CheckpointId>, ContextError>>
    {
        Box::pin(async move { Ok(Vec::new()) })
    }
    fn block_put(
        &self,
        block: Vec<u8>,
    ) -> houyicoder_async::PFut<'_, Result<BlockHash, ContextError>> {
        let mut store = self.store.lock().unwrap();
        let mut hasher = DefaultHasher::new();
        block.hash(&mut hasher);
        let hash = format!("{:016x}", hasher.finish());
        store.insert(hash.clone(), block);
        Box::pin(async move { Ok(BlockHash(hash)) })
    }
    fn block_get(
        &self,
        hash: &BlockHash,
    ) -> houyicoder_async::PFut<'_, Result<Vec<u8>, ContextError>> {
        self.gets.fetch_add(1, Ordering::Relaxed);
        let store = self.store.lock().unwrap();
        let out = store.get(&hash.0).cloned();
        Box::pin(async move { out.ok_or(ContextError::Unsupported) })
    }
}

fn marker_with_preview(hash: &str, preview: &str) -> serde_json::Value {
    serde_json::json!({
        "block_ref": hash,
        "preview": preview,
        "hint": "large output compacted; search the conversation to read it",
    })
}

/// The 3-tier policy must not unconditionally retrieve. Materialize pays
/// the block_get; Summarize serves the preview and skips retrieval; Evict
/// serves the pointer and skips retrieval. A superseded result evicts
/// regardless of age. This is the fix for the prior semantic bug where
/// every block_ref was re-read into the view — zero savings.
#[test]
fn test_rehydrate_3tier_not_unconditional() {
    let backend = CountingBackend::new();
    // Store a real block so Materialize round-trips and the hash resolves.
    let big = serde_json::json!({"out": "x".repeat(300)});
    let hash = pollster::block_on(backend.block_put(serde_json::to_vec(&big).unwrap())).unwrap();
    let marker = marker_with_preview(&hash.0, "first 200 chars...");
    let policy = AgeRetentionPolicy::default();
    let ctx_at = |age| RetentionContext {
        age_in_turns: age,
        is_superseded: false,
        block_ref: None,
        stored_bytes: None,
        logged_result_tokens: None,
        assembly_id: 0,
        mutating: true,
    };

    // Recent (age 0) materializes — block_get fires, full content served.
    let ctx = ctx_at(0);
    let out = materialize_block(
        &marker,
        &EventId::new(),
        Some(&backend as &dyn ContextBackend),
        &policy,
        &ctx,
    );
    assert_eq!(out, big, "recent result materializes in full");
    assert_eq!(backend.gets(), 1, "Materialize paid one block_get");

    // Middle (age 3) summarizes — preview served, no block_get.
    let ctx = ctx_at(3);
    let out = materialize_block(
        &marker,
        &EventId::new(),
        Some(&backend as &dyn ContextBackend),
        &policy,
        &ctx,
    );
    assert!(
        out.get("summarized").is_some(),
        "middle result summarized, got: {out}"
    );
    assert!(out.get("preview").is_some(), "summary carries the preview");
    assert_eq!(
        backend.gets(),
        1,
        "Summarize skipped block_get (still 1, not 2)"
    );

    // Old (age 10) evicts — typed evicted marker, no block_get.
    let ctx = ctx_at(10);
    let out = materialize_block(
        &marker,
        &EventId::new(),
        Some(&backend as &dyn ContextBackend),
        &policy,
        &ctx,
    );
    assert_eq!(
        out.get("evicted").and_then(|v| v.as_bool()),
        Some(true),
        "old result evicts to a typed evicted marker: {out}"
    );
    assert_eq!(
        out.get("block_ref").and_then(|v| v.as_str()),
        Some(hash.0.as_str()),
        "evicted marker still carries the block_ref"
    );
    assert!(
        out.get("preview").is_none(),
        "evicted marker carries no preview"
    );
    assert_eq!(
        backend.gets(),
        1,
        "Evict skipped block_get (still 1, not 2)"
    );

    // Superseded evicts regardless of age — typed evicted marker, no
    // block_get.
    let ctx = RetentionContext {
        age_in_turns: 0,
        is_superseded: true,
        block_ref: None,
        stored_bytes: None,
        logged_result_tokens: None,
        assembly_id: 0,
        mutating: true,
    };
    let out = materialize_block(
        &marker,
        &EventId::new(),
        Some(&backend as &dyn ContextBackend),
        &policy,
        &ctx,
    );
    assert_eq!(
        out.get("evicted").and_then(|v| v.as_bool()),
        Some(true),
        "superseded result evicts even at age 0: {out}"
    );
    assert_eq!(
        backend.gets(),
        1,
        "superseded evicted, no block_get (still 1)"
    );
}

/// A marker without a preview field, under Summarize, falls back to the
/// pointer form rather than paying a retrieval — the preview is the
/// savings, and without it there is nothing to summarize to.
#[test]
fn test_summarize_without_preview_marker() {
    let backend = CountingBackend::new();
    let big = serde_json::json!({"out": "y".repeat(300)});
    let hash = pollster::block_on(backend.block_put(serde_json::to_vec(&big).unwrap())).unwrap();
    let marker_no_preview = serde_json::json!({
        "block_ref": hash.0,
        "hint": "large output compacted; search the conversation to read it",
    });
    let policy = AgeRetentionPolicy::default();
    let ctx = RetentionContext {
        age_in_turns: 3,
        is_superseded: false,
        block_ref: None,
        stored_bytes: None,
        logged_result_tokens: None,
        assembly_id: 0,
        mutating: true,
    };
    let out = materialize_block(
        &marker_no_preview,
        &EventId::new(),
        Some(&backend as &dyn ContextBackend),
        &policy,
        &ctx,
    );
    assert_eq!(
        out.get("block_ref").and_then(|v| v.as_str()),
        Some(hash.0.as_str()),
        "no preview => pointer form keeping the block address: {out}"
    );
    assert!(
        out.get("id").and_then(|v| v.as_str()).is_some(),
        "the pointer names the read: {out}"
    );
    assert_eq!(backend.gets(), 0, "no block_get without a preview");
}

/// A field-level marker (isolate_large_output externalized the largest
/// string field) round-trips through the Materialize tier with the envelope
/// intact: agentId/color/status stay inline, the content field is restored
/// byte-exact. Content is newline + quote dense — the shape that broke the
/// first B2 fix, where escaping grew the serialized bytes past the raw-byte
/// budget. This asserts the round-trip is byte-exact through serde_json.
#[test]
fn test_materialize_field_restores() {
    let backend = CountingBackend::new();
    // Newline + quote dense: every char that serde_json escapes, so a
    // raw-byte budget would under-count and the round-trip would diverge.
    let content = "line with \"quotes\" and \\ backslash\nnext line\n".repeat(400);
    let (marker, _hash) = nested_marker(&content, &backend);
    let ctx = age_ctx(0);
    let out = materialize_block(
        &marker,
        &EventId::new(),
        Some(&backend as &dyn ContextBackend),
        &AgeRetentionPolicy::default(),
        &ctx,
    );
    // Envelope keys preserved across the Materialize tier — the whole point
    // of field-level: agentId survives so the TUI renders the fold-group.
    assert_eq!(out["agentId"].as_str(), Some("child-xyz"));
    assert_eq!(out["color"].as_str(), Some("red"));
    assert_eq!(out["status"].as_str(), Some("completed"));
    // Content field restored byte-exact (Materialize retrieved the block).
    assert_eq!(
        out["content"].as_str(),
        Some(content.as_str()),
        "materialize restores the field content byte-exact through serde_json"
    );
    assert_eq!(
        backend.gets(),
        1,
        "Materialize fires exactly one block_get for the field"
    );
}

/// The Summarize tier (age in the summarize band) keeps the envelope's
/// agentId and replaces only the content field with a summarized marker
/// (preview + block_ref + hint). No block_get fires.
#[test]
fn test_materialize_field_summarize() {
    let backend = CountingBackend::new();
    let content = "summary content with \"quotes\"\n".repeat(400);
    let (marker, _hash) = nested_marker(&content, &backend);
    let ctx = age_ctx(3); // 2 <= age < 6 → Summarize
    let out = materialize_block(
        &marker,
        &EventId::new(),
        Some(&backend as &dyn ContextBackend),
        &AgeRetentionPolicy::default(),
        &ctx,
    );
    assert_eq!(
        out["agentId"].as_str(),
        Some("child-xyz"),
        "envelope survives Summarize"
    );
    assert_eq!(
        out["content"]["summarized"].as_bool(),
        Some(true),
        "content field becomes the summarized marker"
    );
    assert!(
        out["content"]["preview"].is_string(),
        "preview carried into the summarized field"
    );
    assert!(
        out["content"]["block_ref"].is_string(),
        "block_ref kept so the stored result stays addressable"
    );
    assert_eq!(backend.gets(), 0, "Summarize skips the block_get");
}

/// The Evict tier (age >= summarize_turns) keeps the envelope's agentId
/// and replaces only the content field with the evicted pointer. No
/// block_get fires. This is the tier the first B2 fix would have silently
/// broken — agentId lost N turns after the delegation, not immediately.
#[test]
fn test_materialize_field_evict() {
    let backend = CountingBackend::new();
    let content = "evicted content with \"quotes\"\n".repeat(400);
    let (marker, _hash) = nested_marker(&content, &backend);
    let ctx = age_ctx(6); // age >= 6 → Evict
    let out = materialize_block(
        &marker,
        &EventId::new(),
        Some(&backend as &dyn ContextBackend),
        &AgeRetentionPolicy::default(),
        &ctx,
    );
    assert_eq!(
        out["agentId"].as_str(),
        Some("child-xyz"),
        "envelope survives Evict"
    );
    assert_eq!(
        out["content"]["evicted"].as_bool(),
        Some(true),
        "content field becomes the evicted pointer"
    );
    assert!(
        out["content"]["block_ref"].is_string(),
        "block_ref kept on evict"
    );
    assert_eq!(backend.gets(), 0, "Evict skips the block_get");
}

/// A top-level marker (whole-output externalize — blob tools, or old-session
/// logs written before field-level isolation) still whole-replaces: the
/// Materialize tier restores the entire output. Backward compat for resumed
/// sessions whose logs carry the old shape.
#[test]
fn test_materialize_top_level_compat() {
    let backend = CountingBackend::new();
    let original = serde_json::json!({"stdout": "x".repeat(300)});
    let bytes = serde_json::to_vec(&original).unwrap();
    let hash = pollster::block_on(backend.block_put(bytes)).unwrap();
    let marker = serde_json::json!({
        "block_ref": hash.0,
        "preview": "...",
        "hint": "large output compacted; search the conversation to read it",
    });
    let ctx = age_ctx(0);
    let out = materialize_block(
        &marker,
        &EventId::new(),
        Some(&backend as &dyn ContextBackend),
        &AgeRetentionPolicy::default(),
        &ctx,
    );
    assert_eq!(
        out, original,
        "top-level marker whole-replaces with the stored output"
    );
}

/// Pin the CountingBackend no-op stub contract: the six required methods the
/// CAS tests do not exercise return Unsupported or empty. Salvaged from the
/// deleted externalize_output test twin so the contract stays pinned.
#[test]
fn test_counting_backend_noop() {
    let backend = CountingBackend::new();
    let ev = SessionLogEntry {
        id: EventId::new(),
        session: SessionId::new(),
        ts: 0,
        prev_hash: None,
        event: SessionEvent::UserInput { text: "x".into() },
    };
    assert!(pollster::block_on(backend.append(ev.clone())).is_err());
    assert!(
        pollster::block_on(backend.read_range(SessionId::new(), None, None))
            .unwrap()
            .is_empty()
    );
    assert!(
        pollster::block_on(backend.replay(SessionId::new()))
            .unwrap()
            .is_empty()
    );
    assert!(
        pollster::block_on(
            backend.write_checkpoint(houyicoder_context::CheckpointManifest {
                id: CheckpointId::new(),
                session: SessionId::new(),
                last_event: EventId::new(),
                summary: None,
                plan: Vec::new(),
                ts: 0,
            })
        )
        .is_err()
    );
    assert!(pollster::block_on(backend.read_checkpoint(CheckpointId::new())).is_err());
    assert!(
        pollster::block_on(backend.list_checkpoints(SessionId::new()))
            .unwrap()
            .is_empty()
    );
}

/// Build a field-level marker: block_put the content string, nest the
/// marker under the content key, keep the envelope (agentId/color/status/
/// usage) inline. Mirrors what isolate_large_output produces for a
/// structured result with a large content field.
fn nested_marker(content: &str, backend: &CountingBackend) -> (serde_json::Value, String) {
    let content_val = serde_json::json!(content);
    let bytes = serde_json::to_vec(&content_val).unwrap();
    let hash = pollster::block_on(
        <CountingBackend as houyicoder_context::ContextBackend>::block_put(backend, bytes),
    )
    .unwrap();
    let marker = serde_json::json!({
        "status": "completed",
        "content": {
            "block_ref": hash.0,
            "preview": "preview...",
            "data_tag": false,
            "hint": "large output compacted; search the conversation to read it",
        },
        "agentId": "child-xyz",
        "color": "red",
        "usage": {"input_tokens": 100, "output_tokens": 20},
    });
    (marker, hash.0)
}

fn age_ctx(age: u32) -> RetentionContext<'static> {
    RetentionContext {
        age_in_turns: age,
        is_superseded: false,
        block_ref: None,
        stored_bytes: None,
        logged_result_tokens: None,
        assembly_id: 0,
        mutating: true,
    }
}

#[test]
fn test_superseded_file_re_read() {
    fn tc(cid: &str, tool: &str, input: serde_json::Value) -> SessionLogEntry {
        SessionLogEntry {
            id: EventId::new(),
            session: SessionId::new(),
            ts: 0,
            prev_hash: None,
            event: SessionEvent::ToolCall {
                call_id: cid.into(),
                tool: tool.into(),
                input,
            },
        }
    }
    fn tr(cid: &str) -> SessionLogEntry {
        SessionLogEntry {
            id: EventId::new(),
            session: SessionId::new(),
            ts: 1,
            prev_hash: None,
            event: SessionEvent::ToolResult {
                call_id: cid.into(),
                output: serde_json::json!({"ok": true}),
                duration_ms: 0,
                started_at_ms: None,
                diff: None,
            },
        }
    }
    // read a.rs → result; a later read of a.rs supersedes the first.
    let events = vec![
        tc("c1", "read", serde_json::json!({"path": "a.rs"})),
        tr("c1"),
        tc("c2", "read", serde_json::json!({"path": "a.rs"})),
        tr("c2"),
    ];
    assert!(
        superseded(&events, 1),
        "first read superseded by the later read"
    );
    assert!(!superseded(&events, 3), "the latest read is not superseded");
}

#[test]
fn test_ranged_reads_not_superseded() {
    fn tc(cid: &str, tool: &str, input: serde_json::Value) -> SessionLogEntry {
        SessionLogEntry {
            id: EventId::new(),
            session: SessionId::new(),
            ts: 0,
            prev_hash: None,
            event: SessionEvent::ToolCall {
                call_id: cid.into(),
                tool: tool.into(),
                input,
            },
        }
    }
    fn tr(cid: &str) -> SessionLogEntry {
        SessionLogEntry {
            id: EventId::new(),
            session: SessionId::new(),
            ts: 1,
            prev_hash: None,
            event: SessionEvent::ToolResult {
                call_id: cid.into(),
                output: serde_json::json!({"ok": true}),
                duration_ms: 0,
                started_at_ms: None,
                diff: None,
            },
        }
    }
    let disjoint = vec![
        tc(
            "c1",
            "read",
            serde_json::json!({"path": "a.rs", "offset": 740, "context": 30}),
        ),
        tr("c1"),
        tc(
            "c2",
            "read",
            serde_json::json!({"path": "a.rs", "offset": 1, "context": 60}),
        ),
        tr("c2"),
    ];
    assert!(
        !superseded(&disjoint, 1),
        "reading another line range does not supersede the earlier slice"
    );

    let same_slice = vec![
        tc(
            "c1",
            "read",
            serde_json::json!({"path": "a.rs", "offset": "640", "limit": 50}),
        ),
        tr("c1"),
        tc(
            "c2",
            "read",
            serde_json::json!({"path": "a.rs", "offset": 640, "limit": 50}),
        ),
        tr("c2"),
    ];
    assert!(
        superseded(&same_slice, 1),
        "re-reading the identical line range supersedes the earlier slice"
    );

    let full_covers_slice = vec![
        tc(
            "c1",
            "read",
            serde_json::json!({"path": "a.rs", "offset": 170, "context": 15}),
        ),
        tr("c1"),
        tc("c2", "read", serde_json::json!({"path": "a.rs"})),
        tr("c2"),
    ];
    assert!(
        superseded(&full_covers_slice, 1),
        "a later full-file read supersedes an earlier ranged slice"
    );
}

#[test]
fn test_pending_not_superseded() {
    fn tc(cid: &str) -> SessionLogEntry {
        SessionLogEntry {
            id: EventId::new(),
            session: SessionId::new(),
            ts: 0,
            prev_hash: None,
            event: SessionEvent::ToolCall {
                call_id: cid.into(),
                tool: "read".into(),
                input: serde_json::json!({"path": "a.rs"}),
            },
        }
    }
    fn tr(cid: &str) -> SessionLogEntry {
        SessionLogEntry {
            id: EventId::new(),
            session: SessionId::new(),
            ts: 1,
            prev_hash: None,
            event: SessionEvent::ToolResult {
                call_id: cid.into(),
                output: serde_json::json!({"ok": true}),
                duration_ms: 0,
                started_at_ms: None,
                diff: None,
            },
        }
    }
    // A later read is still in flight: its call is in the window but its
    // result is not. The older result is the only readable copy, so it stays.
    let events = vec![tc("c1"), tr("c1"), tc("c2")];
    assert!(
        !superseded(&events, 1),
        "a pending call has not replaced the older result"
    );
}

#[test]
fn test_different_file_not_superseded() {
    fn tc(cid: &str, path: &str) -> SessionLogEntry {
        SessionLogEntry {
            id: EventId::new(),
            session: SessionId::new(),
            ts: 0,
            prev_hash: None,
            event: SessionEvent::ToolCall {
                call_id: cid.into(),
                tool: "read".into(),
                input: serde_json::json!({"path": path}),
            },
        }
    }
    fn tr(cid: &str) -> SessionLogEntry {
        SessionLogEntry {
            id: EventId::new(),
            session: SessionId::new(),
            ts: 1,
            prev_hash: None,
            event: SessionEvent::ToolResult {
                call_id: cid.into(),
                output: serde_json::json!({}),
                duration_ms: 0,
                started_at_ms: None,
                diff: None,
            },
        }
    }
    // read a.rs, then read b.rs — different files, not superseded.
    let events = vec![tc("c1", "a.rs"), tr("c1"), tc("c2", "b.rs"), tr("c2")];
    assert!(!superseded(&events, 1), "different file is not superseded");
}

#[test]
fn test_edit_supersedes_prior_read() {
    fn tc(cid: &str, tool: &str, input: serde_json::Value) -> SessionLogEntry {
        SessionLogEntry {
            id: EventId::new(),
            session: SessionId::new(),
            ts: 0,
            prev_hash: None,
            event: SessionEvent::ToolCall {
                call_id: cid.into(),
                tool: tool.into(),
                input,
            },
        }
    }
    fn tr(cid: &str) -> SessionLogEntry {
        SessionLogEntry {
            id: EventId::new(),
            session: SessionId::new(),
            ts: 1,
            prev_hash: None,
            event: SessionEvent::ToolResult {
                call_id: cid.into(),
                output: serde_json::json!({}),
                duration_ms: 0,
                started_at_ms: None,
                diff: None,
            },
        }
    }
    // read a.rs, then edit a.rs — the edit changes the file, the read is stale.
    let events = vec![
        tc("c1", "read", serde_json::json!({"path": "a.rs"})),
        tr("c1"),
        tc(
            "c2",
            "edit",
            serde_json::json!({"path": "a.rs", "old_string": "x", "new_string": "y"}),
        ),
        tr("c2"),
    ];
    assert!(
        superseded(&events, 1),
        "a later edit of the same file supersedes the read"
    );
}

/// While the cached prefix is live, a block_ref's retention decision is
/// stable across serves — the same block served again at a later age does
/// not demote, so the prefix bytes do not change + the cache does not miss.
#[test]
fn test_holds_decision_while_alive() {
    let backend = CountingBackend::new();
    let big = serde_json::json!({"out": "x".repeat(300)});
    let hash = pollster::block_on(backend.block_put(serde_json::to_vec(&big).unwrap())).unwrap();
    let marker = marker_with_preview(&hash.0, "preview...");
    let state = Arc::new(CachedPrefixState::new());
    state.record_turn(1_000, 800); // cache hit + fresh → live
    let policy = CacheLivenessRetentionPolicy::new(Arc::clone(&state));

    // First serve at age 1 (alive, conservative band): Materialize.
    let ctx = RetentionContext {
        age_in_turns: 1,
        is_superseded: false,
        block_ref: None,
        stored_bytes: None,
        logged_result_tokens: None,
        assembly_id: 1,
        mutating: true,
    };
    let out1 = materialize_block(
        &marker,
        &EventId::new(),
        Some(&backend as &dyn ContextBackend),
        &policy,
        &ctx,
    );
    assert_eq!(out1, big, "age 1 materializes");
    assert_eq!(backend.gets(), 1);

    // Second serve at age 8 while still alive. A fresh age-8 decision
    // would Summarize (8 >= conservative materialize 6), but the stored
    // Materialize holds — the prefix does not change.
    let ctx = RetentionContext {
        age_in_turns: 8,
        is_superseded: false,
        block_ref: None,
        stored_bytes: None,
        logged_result_tokens: None,
        assembly_id: 2,
        mutating: true,
    };
    let out2 = materialize_block(
        &marker,
        &EventId::new(),
        Some(&backend as &dyn ContextBackend),
        &policy,
        &ctx,
    );
    assert_eq!(out2, big, "decision stable: Materialize held at age 8");
}

/// The hold is not expired by the local clock: a block served at age 1 stays
/// Materialize after a gap far past the declared TTL, because the server may
/// still hold the prefix. Only a reported miss ends the hold, and then the
/// next assembly recomputes under the aggressive band.
#[test]
fn test_miss_recomputes_aggressively() {
    let backend = CountingBackend::new();
    let big = serde_json::json!({"out": "x".repeat(300)});
    let hash = pollster::block_on(backend.block_put(serde_json::to_vec(&big).unwrap())).unwrap();
    let marker = marker_with_preview(&hash.0, "preview...");
    let state = Arc::new(CachedPrefixState::new());
    state.record_turn(1_000, 800); // live
    let policy = CacheLivenessRetentionPolicy::new(Arc::clone(&state));

    // Store a Materialize decision at age 1 while alive.
    let ctx = RetentionContext {
        age_in_turns: 1,
        is_superseded: false,
        block_ref: None,
        stored_bytes: None,
        logged_result_tokens: None,
        assembly_id: 1,
        mutating: true,
    };
    let _out = materialize_block(
        &marker,
        &EventId::new(),
        Some(&backend as &dyn ContextBackend),
        &policy,
        &ctx,
    );

    // A long idle gap alone does not expire the hold.
    let later = 1_000 + CACHE_TTL_MS + 5_000;
    let ctx = RetentionContext {
        age_in_turns: 8,
        is_superseded: false,
        block_ref: None,
        stored_bytes: None,
        logged_result_tokens: None,
        assembly_id: 2,
        mutating: true,
    };
    let held = materialize_block(
        &marker,
        &EventId::new(),
        Some(&backend as &dyn ContextBackend),
        &policy,
        &ctx,
    );
    assert_eq!(held, big, "an idle gap does not rewrite the held prefix");
    assert!(
        state.cache_live(),
        "the last reported reading was still a hit"
    );

    // A reported miss ends the hold; the next assembly recomputes.
    state.record_turn(later, 0);
    let ctx = RetentionContext {
        age_in_turns: 8,
        is_superseded: false,
        block_ref: None,
        stored_bytes: None,
        logged_result_tokens: None,
        assembly_id: 3,
        mutating: true,
    };
    let out = materialize_block(
        &marker,
        &EventId::new(),
        Some(&backend as &dyn ContextBackend),
        &policy,
        &ctx,
    );
    assert!(
        out.get("evicted").and_then(|v| v.as_bool()) == Some(true),
        "a reported miss recomputes aggressively: age 8 evicts, got: {out}"
    );
}

/// A test inner policy that always asks to materialize, so the budget wrapper
/// is the only thing that can demote the decision.
struct AlwaysMaterialize;

impl RetentionPolicy for AlwaysMaterialize {
    fn decide(&self, _ctx: &RetentionContext<'_>) -> RetentionDecision {
        RetentionDecision::Materialize
    }
}

fn budget_ctx(id: u64) -> RetentionContext<'static> {
    RetentionContext {
        age_in_turns: 0,
        is_superseded: false,
        block_ref: None,
        stored_bytes: None,
        logged_result_tokens: None,
        assembly_id: id,
        mutating: true,
    }
}

/// Once a turn has materialized its budget in tokens, the next Materialize
/// request demotes to Summarize so the assembled context does not keep growing
/// with retrieved blocks.
#[test]
fn test_budget_demotes_after_quota() {
    let policy = BudgetedRetentionPolicy::new(Arc::new(AlwaysMaterialize), Tokenizer::new());
    policy.set_turn_budget(1);
    let ctx = budget_ctx(1);
    assert_eq!(policy.decide(&ctx), RetentionDecision::Materialize);
    // Any multi-token content past a one-token budget trips the demote under
    // either tokenizer path, so the test does not lean on an exact count.
    policy.record_materialized_content("a", b"hello world");
    assert_eq!(
        policy.decide(&ctx),
        RetentionDecision::Summarize,
        "the budget spent, the next materialize demotes to a preview"
    );
}

/// A new assembly id resets the quota, so each turn starts fresh and a result
/// that was demoted at the end of one turn can materialize in the next.
#[test]
fn test_budget_resets_per_assembly() {
    let policy = BudgetedRetentionPolicy::new(Arc::new(AlwaysMaterialize), Tokenizer::new());
    policy.set_turn_budget(1);
    let ctx = budget_ctx(1);
    assert_eq!(policy.decide(&ctx), RetentionDecision::Materialize);
    policy.record_materialized_content("a", b"hello world");
    assert_eq!(policy.decide(&ctx), RetentionDecision::Summarize);
    let next = budget_ctx(2);
    assert_eq!(
        policy.decide(&next),
        RetentionDecision::Materialize,
        "a new turn resets the quota"
    );
}

/// A zero budget demotes every materialize to a preview, so a turn that cannot
/// afford any retrieval still answers with the marker's inline preview rather
/// than the full bytes.
#[test]
fn test_budget_zero_demotes_all() {
    let policy = BudgetedRetentionPolicy::new(Arc::new(AlwaysMaterialize), Tokenizer::new());
    policy.set_turn_budget(0);
    let ctx = budget_ctx(1);
    assert_eq!(
        policy.decide(&ctx),
        RetentionDecision::Summarize,
        "a zero budget keeps only the preview"
    );
}

/// The pre-check demotes a block whose stored byte length alone would reach
/// the budget, without fetching it. A marker carrying the byte length lets the
/// policy gate before the retrieval.
#[test]
fn test_budget_skips_oversized_block() {
    let policy = BudgetedRetentionPolicy::new(Arc::new(AlwaysMaterialize), Tokenizer::new());
    policy.set_turn_budget(1024);
    let ctx = RetentionContext {
        stored_bytes: Some(2048),
        ..budget_ctx(1)
    };
    assert_eq!(
        policy.decide(&ctx),
        RetentionDecision::Summarize,
        "a block whose stored size reaches the budget is demoted without a fetch"
    );
}

/// The view record describes what a request carries, so only a mutating
/// assembly reports: a measurement of the same block reads it without
/// telling the log that the provider received it.
#[test]
fn test_views_only_on_request() {
    let backend = CountingBackend::new();
    let big = serde_json::json!({"out": "x".repeat(300)});
    let hash = pollster::block_on(backend.block_put(serde_json::to_vec(&big).unwrap())).unwrap();
    let marker = marker_with_preview(&hash.0, "first 200 chars...");
    let views = Arc::new(CasViewState::new("tokens"));
    let mut policy = BudgetedRetentionPolicy::new(Arc::new(AlwaysMaterialize), Tokenizer::new());
    policy.set_cas_views(Arc::clone(&views));

    let measuring = RetentionContext {
        mutating: false,
        ..budget_ctx(3)
    };
    drop(materialize_block(
        &marker,
        &EventId::new(),
        Some(&backend as &dyn ContextBackend),
        &policy,
        &measuring,
    ));
    assert!(
        views.take().is_empty(),
        "a measurement sends nothing, so it records nothing"
    );

    let requesting = budget_ctx(3);
    drop(materialize_block(
        &marker,
        &EventId::new(),
        Some(&backend as &dyn ContextBackend),
        &policy,
        &requesting,
    ));
    let taken = views.take();
    assert_eq!(taken.len(), 1, "one assembly reported");
    assert_eq!(taken[0].0, 3, "under the assembly the request carries");
    assert_eq!(taken[0].1.len(), 1, "one view for the block");
    assert_eq!(taken[0].1[0].block_ref, hash.0);
    assert_eq!(taken[0].1[0].form, ViewForm::Materialize);
    assert!(taken[0].1[0].size > 0, "the carried size is counted");
}

/// A marker with no preview serves the pointer under a summarize decision,
/// so the record names the pointer form rather than the decision that chose
/// it.
#[test]
fn test_pointer_form_recorded() {
    let backend = CountingBackend::new();
    let big = serde_json::json!({"out": "x".repeat(300)});
    let hash = pollster::block_on(backend.block_put(serde_json::to_vec(&big).unwrap())).unwrap();
    let marker = serde_json::json!({ "block_ref": hash.0 });
    let views = Arc::new(CasViewState::new("tokens"));
    let mut policy = BudgetedRetentionPolicy::new(Arc::new(AlwaysMaterialize), Tokenizer::new());
    policy.set_turn_budget(0);
    policy.set_cas_views(Arc::clone(&views));

    let out = materialize_block(
        &marker,
        &EventId::new(),
        Some(&backend as &dyn ContextBackend),
        &policy,
        &budget_ctx(1),
    );
    assert_eq!(
        out.get("block_ref").and_then(|v| v.as_str()),
        Some(hash.0.as_str()),
        "the pointer is what reaches the model: {out}"
    );
    assert!(
        out.get("preview").is_none(),
        "the pointer carries no preview: {out}"
    );
    let taken = views.take();
    assert_eq!(
        taken[0].1[0].form,
        ViewForm::Evict,
        "the record names the form carried, not the decision taken"
    );
}

/// A retention context at one age, for the serving tests.
fn tier_ctx(age: u32) -> RetentionContext<'static> {
    RetentionContext {
        age_in_turns: age,
        is_superseded: false,
        block_ref: None,
        stored_bytes: None,
        logged_result_tokens: None,
        assembly_id: 0,
        mutating: true,
    }
}

/// A summarized block names the catalog id its content reads back by, and
/// the hint carries the exact call, so one read recovers the content
/// without listing first.
#[test]
fn test_summarize_names_read_id() {
    let backend = CountingBackend::new();
    let big = serde_json::json!({"out": "x".repeat(300)});
    let hash = pollster::block_on(backend.block_put(serde_json::to_vec(&big).unwrap())).unwrap();
    let marker = marker_with_preview(&hash.0, "first 200 chars...");
    let event = EventId::new();
    let policy = AgeRetentionPolicy::default();
    let out = materialize_block(
        &marker,
        &event,
        Some(&backend as &dyn ContextBackend),
        &policy,
        &tier_ctx(3),
    );
    let id = stored_result_id(&event.to_string(), "");
    assert_eq!(
        out.get("id").and_then(|v| v.as_str()),
        Some(id.as_str()),
        "the served form names the catalog id its content reads back by: {out}"
    );
    let hint = out
        .get("hint")
        .and_then(|v| v.as_str())
        .expect("the served form carries a hint");
    assert!(
        hint.contains(id.as_str()),
        "the hint names the exact catalog id: {hint}"
    );
    assert!(
        hint.contains("conversation_search"),
        "the hint names the read tool: {hint}"
    );
}

/// An evicted block keeps only the pointer, and the pointer names the read
/// that recovers the content the same way a summary does.
#[test]
fn test_evict_names_read_id() {
    let backend = CountingBackend::new();
    let big = serde_json::json!({"out": "x".repeat(300)});
    let hash = pollster::block_on(backend.block_put(serde_json::to_vec(&big).unwrap())).unwrap();
    let marker = marker_with_preview(&hash.0, "first 200 chars...");
    let event = EventId::new();
    let policy = AgeRetentionPolicy::default();
    let out = materialize_block(
        &marker,
        &event,
        Some(&backend as &dyn ContextBackend),
        &policy,
        &tier_ctx(10),
    );
    let id = stored_result_id(&event.to_string(), "");
    assert_eq!(
        out.get("evicted").and_then(|v| v.as_bool()),
        Some(true),
        "old result evicts: {out}"
    );
    assert_eq!(
        out.get("id").and_then(|v| v.as_str()),
        Some(id.as_str()),
        "the evicted pointer names the catalog id: {out}"
    );
    let hint = out
        .get("hint")
        .and_then(|v| v.as_str())
        .expect("the pointer carries a hint");
    assert!(
        hint.contains("conversation_search") && hint.contains(id.as_str()),
        "the pointer's hint names the exact call: {hint}"
    );
}

/// A field-level marker names the field's own catalog id, and the
/// envelope's other keys stay inline.
#[test]
fn test_field_names_read_id() {
    let backend = CountingBackend::new();
    let big = serde_json::json!("y".repeat(400));
    let hash = pollster::block_on(backend.block_put(serde_json::to_vec(&big).unwrap())).unwrap();
    let output = serde_json::json!({
        "stdout": {
            "block_ref": hash.0,
            "preview": "yyyy...",
            "hint": "large output compacted; search the conversation to read it",
        },
        "exit_code": 1,
    });
    let event = EventId::new();
    let policy = AgeRetentionPolicy::default();
    let out = materialize_block(
        &output,
        &event,
        Some(&backend as &dyn ContextBackend),
        &policy,
        &tier_ctx(3),
    );
    let id = stored_result_id(&event.to_string(), "stdout");
    assert_eq!(
        out["stdout"].get("id").and_then(|v| v.as_str()),
        Some(id.as_str()),
        "the field's served form names its own catalog id: {out}"
    );
    assert_eq!(
        out.get("exit_code").and_then(|v| v.as_i64()),
        Some(1),
        "the envelope's other keys stay inline: {out}"
    );
}

/// An old marker without a preview falls back to the pointer form, and the
/// pointer names the read rather than repeating a hint that does not say
/// how to call it.
#[test]
fn test_old_pointer_names_read() {
    let backend = CountingBackend::new();
    let big = serde_json::json!({"out": "z".repeat(300)});
    let hash = pollster::block_on(backend.block_put(serde_json::to_vec(&big).unwrap())).unwrap();
    let marker = serde_json::json!({
        "block_ref": hash.0,
        "hint": "large output compacted; search the conversation to read it",
    });
    let event = EventId::new();
    let policy = AgeRetentionPolicy::default();
    let out = materialize_block(
        &marker,
        &event,
        Some(&backend as &dyn ContextBackend),
        &policy,
        &tier_ctx(3),
    );
    let id = stored_result_id(&event.to_string(), "");
    assert_eq!(
        out.get("block_ref").and_then(|v| v.as_str()),
        Some(hash.0.as_str()),
        "the pointer keeps the block address: {out}"
    );
    assert_eq!(
        out.get("id").and_then(|v| v.as_str()),
        Some(id.as_str()),
        "the pointer names the catalog id: {out}"
    );
    let hint = out
        .get("hint")
        .and_then(|v| v.as_str())
        .expect("the pointer carries a hint");
    assert!(
        hint.contains("conversation_search") && hint.contains(id.as_str()),
        "the pointer's hint names the exact call: {hint}"
    );
    assert_eq!(backend.gets(), 0, "the pointer pays no retrieval");
}

/// A block the backend cannot read stays an explicit unavailable marker: it
/// names no read call, because a read of the same block cannot work either.
#[test]
fn test_unreadable_block_stays_explicit() {
    let backend = CountingBackend::new();
    let marker = marker_with_preview(&"0".repeat(64), "preview of the lost block");
    let event = EventId::new();
    let policy = AgeRetentionPolicy::default();
    let out = materialize_block(
        &marker,
        &event,
        Some(&backend as &dyn ContextBackend),
        &policy,
        &tier_ctx(0),
    );
    assert_eq!(
        out.get("unavailable").and_then(|v| v.as_bool()),
        Some(true),
        "an unreadable block is typed unavailable: {out}"
    );
    assert!(
        out.get("reason").and_then(|v| v.as_str()).is_some(),
        "the marker says why the content is unreachable: {out}"
    );
    let rendered = out.to_string();
    assert!(
        !rendered.contains("\"op\""),
        "the marker offers no read that cannot work: {out}"
    );
}
