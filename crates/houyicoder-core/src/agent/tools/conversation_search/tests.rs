//! Tests for the conversation recall tool: the label and text each event
//! contributes to the search surface, the index space both views share, the
//! recall meter, and the statistics view.

use super::*;
use crate::agent::tool_runtime::turn_index::transcript_item;
use houyicoder_api::session::TrajectoryHead;
use houyicoder_api::session::TrajectoryPage;
use houyicoder_api::session::TrajectoryPosition;
use houyicoder_context::CheckpointId;
use houyicoder_context::{
    CachedBlockDecision, CheckpointManifest, ContextBackend, ContextError, ContextSnapshot,
    EventId, RecapSource, SessionId, SessionLogEntry, TurnGroup,
};
use houyicoder_memory::InMemoryBackend;
use houyicoder_protocol::block_ref::BLOCK_REF_KEY;
use houyicoder_protocol::extension::ToolError;
use houyicoder_session::SessionStore;
use serde_json::Map;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

/// An in-memory session log the tool tests drive directly. Records events
/// in a Vec; current_view returns the manifest the test sets, so the
/// folded-id path is exercisable without a real backend.
struct InMemoryLog {
    events: Mutex<Vec<SessionLogEntry>>,
    manifest: Mutex<Option<CheckpointManifest>>,
    /// Page reads left to answer with a gap before they answer records.
    gaps: AtomicUsize,
}

/// The bytes a gap page reports as passed over.
const GAP_BYTES: u64 = 4096;

impl InMemoryLog {
    fn new() -> Self {
        Self {
            events: Mutex::new(Vec::new()),
            manifest: Mutex::new(None),
            gaps: AtomicUsize::new(0),
        }
    }

    /// Answer the next page reads with a gap: no record, a position the walk
    /// reached, and the bytes it passed over.
    fn gap(&self, pages: usize) {
        self.gaps.store(pages, Ordering::SeqCst);
    }
    fn push(&self, ev: SessionLogEntry) {
        self.events.lock().unwrap().push(ev);
    }
    fn set_manifest(&self, m: CheckpointManifest) {
        *self.manifest.lock().unwrap() = Some(m);
    }
}

impl SessionLog for InMemoryLog {
    fn append(&self, event: SessionLogEntry) -> PFut<'_, Result<EventId, ContextError>> {
        let id = event.id;
        self.events.lock().unwrap().push(event);
        Box::pin(async move { Ok(id) })
    }
    /// This double is driven by one test thread, so reading the log and
    /// pushing to it in sequence is the same serial step a store takes under
    /// its append lock.
    fn append_if<'a>(
        &'a self,
        event: SessionLogEntry,
        allow: &'a (dyn Fn(&[SessionLogEntry]) -> bool + Send + Sync),
    ) -> PFut<'a, Result<Option<EventId>, ContextError>> {
        Box::pin(async move {
            let mut events = self.events.lock().unwrap();
            if !allow(&events) {
                return Ok(None);
            }
            let id = event.id;
            events.push(event);
            Ok(Some(id))
        })
    }
    fn replay(&self, _session: SessionId) -> PFut<'_, Result<Vec<SessionLogEntry>, ContextError>> {
        let events = self.events.lock().unwrap().clone();
        Box::pin(async move { Ok(events) })
    }
    fn current_view(&self, session: SessionId) -> PFut<'_, Result<ContextSnapshot, ContextError>> {
        let events = self.events.lock().unwrap().clone();
        let manifest = self.manifest.lock().unwrap().clone();
        Box::pin(async move {
            Ok(ContextSnapshot {
                session,
                events,
                last_checkpoint: manifest.as_ref().map(|m| m.id),
                rewind_points: Vec::new(),
                manifest,
            })
        })
    }
    fn trajectory_tail(&self, _session: SessionId) -> Vec<SessionLogEntry> {
        self.events.lock().unwrap().clone()
    }
    /// This double keeps every record in memory, so the oldest one it holds is
    /// the session's first.
    fn replay_starts_at(&self, _session: SessionId) -> Result<Option<usize>, ContextError> {
        Ok((!self.events.lock().unwrap().is_empty()).then_some(0))
    }
    /// This double keeps a session's records in memory and logs no streamed
    /// rows, so every record is durable and an ordinal is an index into them.
    fn trajectory_page(
        &self,
        _session: SessionId,
        from: TrajectoryPosition,
        limit: usize,
    ) -> Result<TrajectoryPage, ContextError> {
        let gaps = self.gaps.load(Ordering::SeqCst);
        if gaps > 0 {
            self.gaps.store(gaps - 1, Ordering::SeqCst);
            return Ok(TrajectoryPage {
                events: Vec::new(),
                next: TrajectoryPosition {
                    index: from.index,
                    byte_offset: Some(GAP_BYTES),
                },
                skipped_bytes: GAP_BYTES,
            });
        }
        let events = self.events.lock().unwrap();
        let events: Vec<SessionLogEntry> = events
            .iter()
            .skip(from.index)
            .take(limit)
            .cloned()
            .collect();
        let next = from.index + events.len();
        Ok(TrajectoryPage {
            events,
            next: TrajectoryPosition {
                index: next,
                byte_offset: None,
            },
            skipped_bytes: 0,
        })
    }
    fn trajectory_head(&self, session: SessionId) -> TrajectoryHead {
        // This double keeps no summary; the store that appends maintains one.
        let _ = session;
        TrajectoryHead::default()
    }
    fn reset_trajectory(&self, _session: SessionId) {}
    fn write_checkpoint(
        &self,
        manifest: CheckpointManifest,
    ) -> PFut<'_, Result<CheckpointId, ContextError>> {
        let id = manifest.id;
        *self.manifest.lock().unwrap() = Some(manifest);
        Box::pin(async move { Ok(id) })
    }
    fn read_checkpoint(
        &self,
        _id: CheckpointId,
    ) -> PFut<'_, Result<CheckpointManifest, ContextError>> {
        let m = self.manifest.lock().unwrap().clone();
        Box::pin(async move { m.ok_or(ContextError::NotFound) })
    }
    fn list_checkpoints(
        &self,
        _session: SessionId,
    ) -> PFut<'_, Result<Vec<CheckpointId>, ContextError>> {
        Box::pin(async move { Ok(Vec::new()) })
    }
    fn backend(&self) -> &dyn ContextBackend {
        unreachable!("tool tests do not touch the backend")
    }
}

fn make_event(event: SessionEvent) -> SessionLogEntry {
    SessionLogEntry {
        id: EventId::new(),
        session: SessionId::new(),
        ts: 0,
        prev_hash: None,
        event,
    }
}

fn make_session() -> SessionId {
    SessionId::new()
}

/// This test log implements only the log state methods, so the trait supplies
/// the body and answers with the tail of that log state.
#[test]
fn test_default_last_id_tail() {
    let log = InMemoryLog::new();
    let s = make_session();
    assert_eq!(log.last_trajectory_id(s), None, "no events, no id");
    log.push(make_event(SessionEvent::UserInput { text: "a".into() }));
    let e2 = make_event(SessionEvent::Reasoning { text: "b".into() });
    let last = e2.id;
    log.push(e2);
    assert_eq!(
        log.last_trajectory_id(s),
        Some(last),
        "the default answers the snapshot tail"
    );
}

fn make_manifest_summarized(ids: Vec<EventId>) -> CheckpointManifest {
    let anchor = ids.first().copied().unwrap_or_else(EventId::new);
    let last = ids.last().copied().unwrap_or_else(EventId::new);
    CheckpointManifest {
        id: CheckpointId::new(),
        session: SessionId::new(),
        last_event: last,
        summary: Some("folded".to_string()),
        plan: vec![TurnGroup {
            turn_id: anchor,
            disposition: Disposition::Summarized,
            event_ids: ids,
        }],
        ts: 0,
    }
}

/// Build the tool + a ctx bound to a session, with an event log preloaded.
fn harness(
    events: Vec<SessionLogEntry>,
    manifest: Option<CheckpointManifest>,
) -> (ConversationSearchTool, ToolCtx, Arc<AtomicU32>) {
    let log = Arc::new(InMemoryLog::new());
    for ev in events {
        log.push(ev);
    }
    if let Some(m) = manifest {
        log.set_manifest(m);
    }
    let meter = Arc::new(AtomicU32::new(0));
    let tool = ConversationSearchTool::new(log, Arc::clone(&meter));
    let ctx = ToolCtx::new("call_1").with_session(make_session());
    (tool, ctx, meter)
}

#[tokio::test]
async fn test_recalls_compacted_detail_keyword() {
    // A folded UserInput + a verbatim AssistantMessage. Searching the
    // folded keyword lands a match in the Summarized span — the recall
    // meter bumps, proving the tool recalls compacted detail.
    let folded = make_event(SessionEvent::UserInput {
        text: "remember the migration plan".to_string(),
    });
    let folded_id = folded.id;
    let verbatim = make_event(SessionEvent::AssistantMessage {
        text: "ok".to_string(),
        thinking: None,
    });
    let manifest = make_manifest_summarized(vec![folded_id]);
    let (tool, ctx, meter) = harness(vec![folded, verbatim], Some(manifest));
    let out = tool
        .execute(ctx, json!({"query": "migration"}))
        .await
        .unwrap();
    let text = out.to_string();
    assert!(text.contains("migration plan"), "snippet present: {text}");
    assert!(
        text.contains("1 in compacted detail"),
        "folded-match count shown: {text}"
    );
    assert_eq!(meter.load(Ordering::Relaxed), 1, "recall meter bumped");
}

#[tokio::test]
async fn test_no_session_returns_error() {
    // Without a session bound, the tool cannot replay — fail with a
    // clear error rather than a panic.
    let log = Arc::new(InMemoryLog::new());
    let meter = Arc::new(AtomicU32::new(0));
    let tool = ConversationSearchTool::new(log, meter);
    let ctx = ToolCtx::new("call_1"); // no with_session
    let err = tool.execute(ctx, json!({"query": "x"})).await.unwrap_err();
    match err {
        ToolError::Failed(_) => {}
        other => panic!("expected Failed, got {other:?}"),
    }
}

#[tokio::test]
async fn test_search_filters_turn_range() {
    // A turns range returns only events in [start, end); events outside
    // the range are absent from the output.
    let e0 = make_event(SessionEvent::UserInput {
        text: "zero".to_string(),
    });
    let e1 = make_event(SessionEvent::UserInput {
        text: "one".to_string(),
    });
    let e2 = make_event(SessionEvent::UserInput {
        text: "two".to_string(),
    });
    let e3 = make_event(SessionEvent::UserInput {
        text: "three".to_string(),
    });
    let (tool, ctx, _meter) = harness(vec![e0, e1, e2, e3], None);
    let out = tool
        .execute(ctx, json!({"turns": {"start": 1, "end": 3}}))
        .await
        .unwrap();
    let text = out.to_string();
    assert!(text.contains("one"), "range includes one: {text}");
    assert!(text.contains("two"), "range includes two: {text}");
    assert!(!text.contains("zero"), "range excludes zero: {text}");
    assert!(!text.contains("three"), "range excludes three: {text}");
}

#[tokio::test]
async fn test_query_reports_no_results() {
    let e = make_event(SessionEvent::UserInput {
        text: "hello".to_string(),
    });
    let (tool, ctx, _meter) = harness(vec![e], None);
    let out = tool
        .execute(ctx, json!({"query": "nonexistent"}))
        .await
        .unwrap();
    assert!(out.to_string().contains("No results found"));
}

/// An empty query is refused rather than answered as a search that matched
/// nothing, since a blank substring would match every text event.
#[tokio::test]
async fn test_empty_query_refused() {
    let e = make_event(SessionEvent::UserInput {
        text: "hello".to_string(),
    });
    let (tool, ctx, _meter) = harness(vec![e], None);
    for blank in ["", "   ", "\t\n"] {
        let err = tool
            .execute(ctx.clone(), json!({"query": blank}))
            .await
            .expect_err("an empty query is an invalid request");
        assert!(
            err.to_string().contains("non-empty query"),
            "a blank query ({blank:?}) is refused: {err}"
        );
    }
}

/// A page that moves without holding a record is a record the walk passed
/// over, not the end of the log. The match stored after it is still found, and
/// the answer says bytes were left unread rather than reporting nothing.
#[tokio::test]
async fn test_scan_continues_past_gap() {
    let log = Arc::new(InMemoryLog::new());
    log.push(make_event(SessionEvent::UserInput {
        text: "alpha".to_string(),
    }));
    log.push(make_event(SessionEvent::UserInput {
        text: "the needle".to_string(),
    }));
    log.gap(1);
    let meter = Arc::new(AtomicU32::new(0));
    let tool = ConversationSearchTool::new(log, Arc::clone(&meter));
    let ctx = ToolCtx::new("call_1").with_session(make_session());
    let out = tool
        .execute(ctx, json!({"query": "needle"}))
        .await
        .expect("the search answers");
    let text = out.to_string();
    assert!(
        text.contains("the needle"),
        "the match past the gap is found: {text}"
    );
    assert!(
        text.contains("passed over"),
        "the bytes the walk could not read are reported: {text}"
    );
}

/// A blank query is no query. An empty substring matches every text, so
/// without the guard the tool would report every event as a hit and count
/// the whole folded span as recalled. Whitespace matches nothing on this
/// text, so it is the second input that holds the empty-substring rule.
#[tokio::test]
async fn test_blank_query_refused() {
    for query in ["", "   "] {
        let folded = make_event(SessionEvent::UserInput {
            text: "alpha beta".to_string(),
        });
        let folded_id = folded.id;
        let manifest = make_manifest_summarized(vec![folded_id]);
        let (tool, ctx, _meter) = harness(vec![folded], Some(manifest));
        let err = tool
            .execute(ctx, json!({"query": query}))
            .await
            .expect_err("a blank query is an invalid request");
        assert!(
            err.to_string().contains("non-empty query"),
            "a blank query ({query:?}) is refused: {err}"
        );
    }
}

#[tokio::test]
async fn test_stats_reports_counts() {
    let e0 = make_event(SessionEvent::UserInput {
        text: "a".to_string(),
    });
    let e1 = make_event(SessionEvent::Summary {
        text: "sum".to_string(),
    });
    let folded_id = e0.id;
    let manifest = make_manifest_summarized(vec![folded_id]);
    let (tool, ctx, _meter) = harness(vec![e0, e1], Some(manifest));
    let out = tool.execute(ctx, json!({"stats": true})).await.unwrap();
    let text = out.to_string();
    assert!(text.contains("Total events: 2"), "{text}");
    assert!(text.contains("Folded (compacted) events: 1"), "{text}");
    assert!(text.contains("Has summary: true"), "{text}");
}

/// The results mode answers from the stored-result catalog: a session that
/// kept nothing lists nothing, and the reply says so rather than reading as an
/// empty transcript search.
#[tokio::test]
async fn test_results_list_when_empty() {
    let (tool, ctx, _meter) = harness(Vec::new(), None);
    let out = tool
        .execute(ctx, json!({"results": {"op": "list"}}))
        .await
        .unwrap();
    let text = out.to_string();
    assert!(text.contains("Stored results"), "{text}");
    assert!(text.contains("Nothing is kept"), "{text}");
}

/// A read of a name the session never issued fails with the reason, so the
/// model retries with a listed name instead of reading an empty window as
/// content that is gone.
#[tokio::test]
async fn test_results_read_unknown_fails() {
    let (tool, ctx, _meter) = harness(Vec::new(), None);
    let error = tool
        .execute(
            ctx,
            json!({"results": {"op": "read", "id": "call-9:stdout"}}),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, ToolError::Failed(_)), "{error:?}");
}

/// A search of stored output is reachable from the schema: the text it looks
/// for sits inside the results object, where a caller following the schema
/// finds it.
#[test]
fn test_results_search_declared() {
    let (tool, _ctx, _meter) = harness(Vec::new(), None);
    let schema = tool.input_schema();
    let query = &schema["properties"]["results"]["properties"]["query"];
    assert_eq!(
        query["type"], "string",
        "the nested request declares the text to search for"
    );
}

/// A search request built from that schema answers with the match: the nested
/// query reaches the catalog and its hits come back as text.
#[tokio::test]
async fn test_results_search_answers() {
    let log: Arc<dyn SessionLog> = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let session = SessionId::new();
    let hash = pollster::block_on(
        log.backend()
            .block_put(b"the needle sits in the haystack".to_vec()),
    )
    .expect("the block is stored")
    .0;
    let mut marker = Map::new();
    marker.insert(BLOCK_REF_KEY.to_string(), json!(hash));
    let mut output = Map::new();
    output.insert("stdout".to_string(), Value::Object(marker));
    pollster::block_on(log.append(SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 1,
        prev_hash: None,
        event: SessionEvent::ToolResult {
            call_id: "call-1".to_string(),
            output: Value::Object(output),
            duration_ms: 3,
            started_at_ms: None,
            diff: None,
        },
    }))
    .expect("the result is logged");

    let meter = Arc::new(AtomicU32::new(0));
    let tool = ConversationSearchTool::new(log, meter);
    let ctx = ToolCtx::new("call_1").with_session(session);
    let out = tool
        .execute(ctx, json!({"results": {"op": "search", "query": "needle"}}))
        .await
        .expect("the stored search answers");
    let text = out.to_string();
    assert!(text.contains("needle"), "the match is reported: {text}");
}

#[tokio::test]
async fn test_verbatim_match_skips_meter() {
    // A match in the verbatim (non-folded) span is not a recall of
    // compacted detail — the meter must stay zero.
    let folded = make_event(SessionEvent::UserInput {
        text: "folded".to_string(),
    });
    let folded_id = folded.id;
    let verbatim = make_event(SessionEvent::AssistantMessage {
        text: "verbatim gem".to_string(),
        thinking: None,
    });
    let manifest = make_manifest_summarized(vec![folded_id]);
    let (tool, ctx, meter) = harness(vec![folded, verbatim], Some(manifest));
    let out = tool.execute(ctx, json!({"query": "gem"})).await.unwrap();
    assert!(out.to_string().contains("verbatim gem"));
    assert_eq!(
        meter.load(Ordering::Relaxed),
        0,
        "verbatim match not a recall"
    );
}

/// An Unknown event, written by a newer binary, carries no searchable text,
/// so transcript_item answers None rather than indexing garbage.
#[test]
fn test_search_text_unknown_none() {
    let e = make_event(SessionEvent::Unknown);
    assert!(transcript_item(&e).is_none());
}

/// A skill body is an item of the conversation in its own right, so it is
/// labelled as one. The label comes from the same match as the text, so a row
/// names what the model read rather than the channel it arrived on.
#[tokio::test]
async fn test_skill_body_labelled_skill() {
    let body = make_event(SessionEvent::SkillBody {
        skill_name: "demo".to_string(),
        content: "run the drills".to_string(),
        agent_id: None,
        untrusted: false,
    });
    let (tool, ctx, _meter) = harness(vec![body], None);
    let out = tool.execute(ctx, json!({"query": "drills"})).await.unwrap();
    let text = out.to_string();
    assert!(text.contains("[0] Skill:"), "hit labelled a skill: {text}");
    assert!(!text.contains("System"), "no catch-all label: {text}");
}

/// A log holding events with no transcript text still lists turns over a
/// dense index space: the indices number the text-bearing events, and
/// every heading printed carries a body. A row numbered after a spawn or
/// return event would mean the listing had counted an event it cannot show.
#[tokio::test]
async fn test_turn_rows_dense_index() {
    let e0 = make_event(SessionEvent::UserInput {
        text: "alpha".to_string(),
    });
    let spawn = make_event(SessionEvent::SubagentSpawn {
        child_session_id: "child_1".to_string(),
        subagent_type: "explore".to_string(),
        prompt_summary: "look around".to_string(),
        isolation: "worktree".to_string(),
        policy: "auto".to_string(),
        trigger_source: "model:call_1".to_string(),
        run_in_background: false,
    });
    let e1 = make_event(SessionEvent::UserInput {
        text: "beta".to_string(),
    });
    let (tool, ctx, _meter) = harness(vec![e0, spawn, e1], None);
    let out = tool
        .execute(ctx, json!({"turns": {"start": 0, "end": 2}}))
        .await
        .unwrap();
    let text = out.to_string();
    assert!(text.contains("[0] User:"), "first row numbered: {text}");
    assert!(text.contains("[1] User:"), "second row dense: {text}");
    assert!(!text.contains("[2]"), "no row for the spawn: {text}");
    assert!(!text.contains("explore"), "spawn not listed: {text}");
    // A heading immediately followed by a blank line is the artifact this
    // pins: a row printed for an event that had nothing to show. The output
    // is read as JSON, so a real blank line reaches this string as the two
    // characters backslash-n repeated.
    assert!(
        !text.contains(":**\\n\\n"),
        "every heading carries a body: {text}"
    );
}

/// One table pins each text-bearing event to the label it renders under and
/// the text the search reads, so an event added later cannot quietly join the
/// surface under a borrowed label.
#[test]
fn test_transcript_item_labels() {
    let cases: Vec<(SessionEvent, (&str, &str))> = vec![
        (SessionEvent::UserInput { text: "u".into() }, ("User", "u")),
        (SessionEvent::MetaUser { text: "n".into() }, ("User", "n")),
        (
            SessionEvent::MidTurnInput {
                text: "m".into(),
                pending_input_id: None,
            },
            ("User", "m"),
        ),
        (
            SessionEvent::MemoryRecall {
                text: "r".into(),
                keys: Vec::new(),
                bytes: 1,
                duration_ms: None,
                origin: None,
            },
            ("Memory", "r"),
        ),
        (
            SessionEvent::SkillListing {
                text: "l".into(),
                bytes: 1,
                content_hash: 0,
            },
            ("Skill", "l"),
        ),
        (
            SessionEvent::SkillBody {
                skill_name: "s".into(),
                content: "b".into(),
                agent_id: None,
                untrusted: false,
            },
            ("Skill", "b"),
        ),
        (
            SessionEvent::AssistantMessage {
                text: "a".into(),
                thinking: None,
            },
            ("Assistant", "a"),
        ),
        (
            SessionEvent::AssistantMessage {
                text: "a".into(),
                thinking: Some("t".into()),
            },
            ("Assistant", "a\nt"),
        ),
        (
            SessionEvent::AssistantMessage {
                text: String::new(),
                thinking: Some("t".into()),
            },
            ("Assistant", "t"),
        ),
        (
            SessionEvent::ToolCall {
                call_id: "call_1".into(),
                tool: "glob".into(),
                input: json!({"pattern": "*.rs"}),
            },
            ("Assistant", "[glob] call_1\n{\"pattern\":\"*.rs\"}"),
        ),
        (
            SessionEvent::ToolResult {
                call_id: "call_1".into(),
                output: json!("found"),
                duration_ms: 3,
                started_at_ms: None,
                diff: None,
            },
            ("Tool", "[call_1] \"found\""),
        ),
        (
            SessionEvent::Reasoning { text: "k".into() },
            ("Reasoning", "k"),
        ),
        (SessionEvent::Summary { text: "z".into() }, ("Summary", "z")),
    ];
    for (event, (role, text)) in cases {
        let entry = make_event(event);
        let (got_role, got_text) = transcript_item(&entry).expect("a text item");
        assert_eq!(got_role, role, "label for {text}");
        assert_eq!(got_text, text);
    }
}

/// The other side of the same table: an event with nothing to recall, and an
/// event whose text is empty, are both no item at all.
#[test]
fn test_transcript_item_empty_textless() {
    let cases = vec![
        SessionEvent::UserInput {
            text: String::new(),
        },
        SessionEvent::Unknown,
        SessionEvent::AssistantTextDelta { text: "d".into() },
        SessionEvent::TurnStarted {
            turn: 1,
            call_in_turn: 0,
        },
        SessionEvent::AssistantMessage {
            text: String::new(),
            thinking: Some(String::new()),
        },
        // A recap is the host's second-hand account of the run, excluded from
        // model context; recalling it would feed the model that account back
        // as if it were conversation.
        SessionEvent::AwayRecap {
            text: "recap text".into(),
            last_user_event: EventId::new(),
            as_of_event: EventId::new(),
            source: RecapSource::Away,
            model: "fast-1".into(),
            usage: None,
        },
        SessionEvent::RecapAttempt {
            last_user_event: EventId::new(),
            as_of_event: EventId::new(),
            source: RecapSource::Away,
            model: "fast-1".into(),
        },
    ];
    for event in cases {
        assert!(transcript_item(&make_event(event)).is_none(), "no item");
    }
}

/// A query the text does not contain is no snippet at all, which is what
/// makes the window one decision with the search rather than a second guess
/// after it.
#[test]
fn test_snippet_miss_is_none() {
    assert!(snippet_window("alpha beta", "gamma").is_none());
    assert_eq!(
        snippet_window("alpha beta", "beta").as_deref(),
        Some("alpha beta")
    );
}

/// A hit past a char whose lowercase form is longer than the char itself
/// still cuts a snippet out of the original: the dotted capital I maps to
/// two code points, so an offset from the lowercase copy runs ahead of the
/// text it has to address. The match is reported in the case the text holds,
/// which is what makes the search case-insensitive rather than the output.
/// The stretch behind the hit is repeated ahead of it, so a window that
/// runs past the copy offset lands at the tail of the text and drops the
/// match instead of merely ending early.
#[test]
fn test_snippet_longer_mapping() {
    let text = format!("{}NEEDLE{}", "İ".repeat(60), "İ".repeat(60));
    let snippet = snippet_window(&text, "needle").expect("a hit");
    assert!(
        snippet.contains("NEEDLE"),
        "hit served as written: {snippet}"
    );
    assert!(
        snippet.starts_with("...İ"),
        "the window edge starts a whole char: {snippet}"
    );
}

/// The same mapping the other way: the Kelvin sign is three bytes in the text
/// and one in its lowercase form, so an offset from the copy falls behind the
/// char that carries it and the window drifts off the hit.
#[test]
fn test_snippet_shorter_mapping() {
    let text = format!("{}NEEDLE{}", "\u{212A}".repeat(60), "\u{212A}".repeat(60));
    let snippet = snippet_window(&text, "needle").expect("a hit");
    assert!(
        snippet.contains("NEEDLE"),
        "hit served as written: {snippet}"
    );
    assert!(
        snippet.starts_with("...\u{212A}"),
        "the window edge starts a whole char: {snippet}"
    );
}

/// A hit at the head of a text that runs on in wide characters cuts its
/// trailing edge at a char boundary rather than through a multi-byte char,
/// and marks the cut.
#[test]
fn test_snippet_wide_tail() {
    let text = format!("needle{}", "中".repeat(60));
    let snippet = snippet_window(&text, "needle").expect("a hit");
    assert!(
        snippet.starts_with("needle中"),
        "the window edge ends a whole char: {snippet}"
    );
    assert!(
        snippet.ends_with("..."),
        "the cut tail is marked: {snippet}"
    );
}

/// A hit with wide characters on both sides is reported whole. A wide char
/// occupies more bytes in the copy than the one budgeted per char, so a
/// walk that counts characters rather than bytes reaches the copy offset
/// long after the hit and cuts its window from the tail of the text.
#[test]
fn test_snippet_wide_both_sides() {
    let text = format!("{}needle{}", "中".repeat(60), "中".repeat(60));
    let snippet = snippet_window(&text, "needle").expect("a hit");
    assert!(snippet.contains("needle"), "hit served: {snippet}");
    assert!(
        snippet.starts_with("...中"),
        "the window edge starts a whole char: {snippet}"
    );
}

/// The turn listing walks a log that still holds untranslatable events: a
/// text-less event takes no index and prints no heading, and a body past the
/// cap truncates instead of re-injecting the whole folded block it came from.
#[test]
fn test_turn_listing_skips_textless() {
    let prompt = make_event(SessionEvent::UserInput {
        text: "alpha".to_string(),
    });
    let spawn = make_event(SessionEvent::SubagentSpawn {
        child_session_id: "child_1".to_string(),
        subagent_type: "explore".to_string(),
        prompt_summary: "look around".to_string(),
        isolation: "worktree".to_string(),
        policy: "auto".to_string(),
        trigger_source: "model:call_1".to_string(),
        run_in_background: false,
    });
    let long = make_event(SessionEvent::Summary {
        text: "s".repeat(1200),
    });
    let mut scan = TranscriptScan::new(
        None,
        HashSet::new(),
        Some(TurnRange {
            start: 0,
            end: 3,
            ..Default::default()
        }),
    );
    for event in [&prompt, &spawn, &long] {
        scan.absorb(event);
    }
    let out = scan.render(false);
    assert!(out.contains("**[0] User:**"), "{out}");
    assert!(out.contains("**[1] Summary:**"), "index stays dense: {out}");
    assert!(!out.contains("look around"), "spawn not listed: {out}");
    assert!(out.contains("... (truncated)"), "long body caps: {out}");
    assert!(!out.contains(&"s".repeat(1200)), "whole body absent: {out}");
}

/// An untrusted skill body reaches the recall output framed by the same
/// wrapper the assembled context gives it: the model reads one shape of text
/// whichever path serves it. A query into the body's own words returns the
/// snippet inside the frame, so the marker travels with every hit.
#[tokio::test]
async fn test_untrusted_body_recall_framed() {
    let body = make_event(SessionEvent::SkillBody {
        skill_name: "demo".to_string(),
        content: "run the drills".to_string(),
        agent_id: None,
        untrusted: true,
    });
    let (tool, ctx, _meter) = harness(vec![body], None);
    let out = tool.execute(ctx, json!({"query": "drills"})).await.unwrap();
    let text = out.to_string();
    assert!(
        text.contains("<untrusted_skill"),
        "the recall output frames the untrusted body: {text}"
    );
    assert!(
        text.contains("</untrusted_skill>"),
        "the frame closes after the body: {text}"
    );
    assert!(
        text.contains("run the drills"),
        "the hit still shows the matched words inside the frame: {text}"
    );
}

/// A search that matches more events than the answer holds reports the ones
/// it dropped as a count, so a reader knows the list is not the whole set.
#[test]
fn test_search_counts_dropped_matches() {
    let mut scan = TranscriptScan::new(Some("xylophone".to_string()), HashSet::new(), None);
    for _ in 0..70 {
        scan.absorb(&make_event(SessionEvent::UserInput {
            text: "a xylophone here".to_string(),
        }));
    }
    let out = scan.render(false);
    assert!(out.starts_with("## Search Results"), "{out}");
    assert!(out.contains("Found 70 matches"), "{out}");
    assert!(out.contains("... and 60 more results"), "{out}");
}

/// A turns window returns characters at the requested offset, so a long row
/// the default listing clips stays readable from the middle.
#[tokio::test]
async fn test_turns_window_reads_middle() {
    let body = format!("{}MIDDLE-TOKEN{}", "a".repeat(2_000), "b".repeat(2_000));
    let user = make_event(SessionEvent::UserInput { text: body });
    let (tool, ctx, _meter) = harness(vec![user], None);
    let out = tool
        .execute(
            ctx,
            json!({"turns": {"start": 0, "end": 1, "offset": 1990, "len": 100}}),
        )
        .await
        .unwrap();
    let text = out.to_string();
    assert!(
        text.contains("MIDDLE-TOKEN"),
        "window reaches the middle: {text}"
    );
    assert!(
        text.contains("continue with offset 2090"),
        "window names the next offset: {text}"
    );
}

/// A turn listing over a range longer than it holds reports how many events
/// it left out, so the range is still visible as a range.
#[test]
fn test_turn_listing_counts_dropped() {
    let mut scan = TranscriptScan::new(
        None,
        HashSet::new(),
        Some(TurnRange {
            start: 0,
            end: 45,
            ..Default::default()
        }),
    );
    for n in 0..45 {
        scan.absorb(&make_event(SessionEvent::UserInput {
            text: format!("row {n}"),
        }));
    }
    let out = scan.render(false);
    assert!(out.contains("## Turns 0-45"), "{out}");
    assert!(
        out.contains("**[39] User:**"),
        "the cap still lists rows: {out}"
    );
    assert!(out.contains("... and 5 more events in that range"), "{out}");
}

/// Each recall mode appends one context recall record whose match count and
/// byte size agree with the answer the model received.
#[tokio::test]
async fn test_records_context_recall() {
    let folded = make_event(SessionEvent::UserInput {
        text: "remember the fold detail".to_string(),
    });
    let folded_id = folded.id;
    let kept = make_event(SessionEvent::AssistantMessage {
        text: "ok".to_string(),
        thinking: None,
    });
    let log = Arc::new(InMemoryLog::new());
    log.push(folded);
    log.push(kept);
    log.set_manifest(make_manifest_summarized(vec![folded_id]));
    let meter = Arc::new(AtomicU32::new(0));
    let store: Arc<dyn SessionLog> = log.clone();
    let tool = ConversationSearchTool::new(store, Arc::clone(&meter));
    let ctx = ToolCtx::new("call_1").with_session(make_session());
    let query = tool
        .execute(ctx.clone(), json!({ "query": "fold" }))
        .await
        .expect("query");
    let turns = tool
        .execute(ctx.clone(), json!({ "turns": { "start": 0, "end": 2 } }))
        .await
        .expect("turns");
    let results = tool
        .execute(ctx, json!({ "results": { "op": "list" } }))
        .await
        .expect("results");
    let recalls = recorded_recalls(&log);
    let text = |out: &Value| out["result"].as_str().expect("text").len();
    assert_eq!(
        recalls,
        vec![
            (ContextRecallMode::Query, Some(1), text(&query)),
            (ContextRecallMode::Turns, Some(1), text(&turns)),
            (ContextRecallMode::Stored, None, text(&results)),
        ]
    );
}

/// A call result read records its recall for a found result and for the
/// missing-result notice, and a folded result counts as one compacted match.
#[tokio::test]
async fn test_call_recall_recorded() {
    let events = vec![
        make_event(SessionEvent::ToolResult {
            call_id: "big".into(),
            output: json!({"stdout": "x".repeat(9_000)}),
            duration_ms: 1,
            started_at_ms: None,
            diff: None,
        }),
        make_event(SessionEvent::PayloadFolds {
            folds: vec![CachedBlockDecision {
                block_ref: "result:big".into(),
                decision: "fold".into(),
            }],
            model: "test".into(),
        }),
    ];
    let log = Arc::new(InMemoryLog::new());
    for event in events {
        log.push(event);
    }
    let meter = Arc::new(AtomicU32::new(0));
    let store: Arc<dyn SessionLog> = log.clone();
    let tool = ConversationSearchTool::new(store, Arc::clone(&meter));
    let ctx = ToolCtx::new("call_1").with_session(make_session());
    let found = tool
        .execute(ctx.clone(), json!({ "call_id": "big" }))
        .await
        .expect("found");
    let found_len = found["result"]["text"].as_str().expect("text").len();
    let missing = tool
        .execute(ctx, json!({ "call_id": "missing" }))
        .await
        .expect("missing");
    let missing_len = missing["result"].as_str().expect("notice").len();
    assert_eq!(
        recorded_recalls(&log),
        vec![
            (ContextRecallMode::Stored, Some(1), found_len),
            (ContextRecallMode::Stored, None, missing_len),
        ]
    );
}

/// Every context recall event in a test log, in append order.
fn recorded_recalls(log: &Arc<InMemoryLog>) -> Vec<(ContextRecallMode, Option<u32>, usize)> {
    log.events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|entry| match &entry.event {
            SessionEvent::ContextRecall {
                mode,
                compacted_matches,
                bytes,
            } => Some((*mode, *compacted_matches, *bytes as usize)),
            _ => None,
        })
        .collect()
}

/// A folded result is readable again by its call id: the full logged output,
/// paged by characters, so a stub never costs the model the content.
#[tokio::test]
async fn test_call_id_reads_result() {
    let long = "x".repeat(9_000);
    let events = vec![
        make_event(SessionEvent::ToolResult {
            call_id: "big".into(),
            output: json!({"stdout": long}),
            duration_ms: 1,
            started_at_ms: None,
            diff: None,
        }),
        make_event(SessionEvent::PayloadFolds {
            folds: vec![CachedBlockDecision {
                block_ref: "result:big".into(),
                decision: "fold".into(),
            }],
            model: "test".into(),
        }),
    ];
    let (tool, ctx, meter) = harness(events, None);
    let first = tool
        .execute(ctx.clone(), json!({"call_id": "big"}))
        .await
        .expect("the read answers");
    assert_eq!(
        meter.load(Ordering::Relaxed),
        1,
        "reading a folded result counts as a recall"
    );
    let first = &first["result"];
    assert_eq!(first["offset"], 0);
    assert_eq!(first["total"], 9_013, "the whole logged result");
    assert_eq!(
        first["text"].as_str().expect("text").chars().count(),
        8_000,
        "the first page is bounded"
    );
    let second = tool
        .execute(ctx, json!({"call_id": "big", "offset": 8_000}))
        .await
        .expect("the read answers");
    assert_eq!(
        second["result"]["text"]
            .as_str()
            .expect("text")
            .chars()
            .count(),
        1_013,
        "the second page carries the rest"
    );
    let missing = tool
        .execute(
            ToolCtx::new("call_2").with_session(make_session()),
            json!({"call_id": "absent"}),
        )
        .await
        .expect("the read answers");
    assert!(
        missing["result"]
            .as_str()
            .is_some_and(|text| text.contains("absent")),
        "a missing call is reported, not guessed: {missing}"
    );
}

/// A folded user input is readable again by its event id, paged by
/// characters, and the read counts as a recall against the folded span.
#[tokio::test]
async fn test_event_id_recall() {
    let long = format!("HEAD{}TAIL_MARKER", "x".repeat(9_000));
    let event = make_event(SessionEvent::UserInput { text: long.clone() });
    let event_id = event.id.to_string();
    let events = vec![
        event,
        make_event(SessionEvent::PayloadFolds {
            folds: vec![CachedBlockDecision {
                block_ref: format!("user:{event_id}"),
                decision: "fold".into(),
            }],
            model: "test".into(),
        }),
    ];
    let (tool, ctx, meter) = harness(events, None);
    let tail_offset = long.chars().count() - "TAIL_MARKER".len();
    let out = tool
        .execute(
            ctx.clone(),
            json!({"event_id": event_id, "offset": tail_offset, "len": 200}),
        )
        .await
        .expect("the read answers");
    let result = &out["result"];
    assert_eq!(result["event_id"], event_id);
    assert_eq!(result["offset"], tail_offset);
    assert_eq!(result["total"], long.chars().count());
    assert_eq!(result["text"], "TAIL_MARKER");
    assert_eq!(meter.load(Ordering::Relaxed), 1, "a folded read counts");
    let missing = tool
        .execute(ctx, json!({"event_id": "absent"}))
        .await
        .expect("the read answers");
    assert!(
        missing["result"]
            .as_str()
            .is_some_and(|text| text.contains("absent")),
        "a missing event is reported, not guessed: {missing}"
    );
}

/// A folded call's arguments read back through the event id named in its hint,
/// and the read counts as a recall against the arguments fold.
#[tokio::test]
async fn test_event_id_reads_call() {
    let input = json!({"command": format!("echo {}", "x".repeat(9_000))});
    let event = make_event(SessionEvent::ToolCall {
        call_id: "call-big".into(),
        tool: "bash".into(),
        input,
    });
    let event_id = event.id.to_string();
    let events = vec![
        event,
        make_event(SessionEvent::PayloadFolds {
            folds: vec![CachedBlockDecision {
                block_ref: "args:call-big".into(),
                decision: "fold".into(),
            }],
            model: "test".into(),
        }),
    ];
    let (tool, ctx, meter) = harness(events, None);
    let out = tool
        .execute(ctx, json!({"event_id": event_id}))
        .await
        .expect("the read answers");
    let text = out["result"]["text"].as_str().expect("text field");
    assert!(
        text.contains("[bash] call-big") && text.contains("echo "),
        "the arguments are readable: {text}"
    );
    assert_eq!(meter.load(Ordering::Relaxed), 1, "a folded read counts");
}

/// A keyword query finds a call by its id, so the folded stub's own text
/// leads back to the result.
#[tokio::test]
async fn test_call_id_searchable() {
    let events = vec![make_event(SessionEvent::ToolResult {
        call_id: "toolu_abc".into(),
        output: json!({"line": "needle"}),
        duration_ms: 1,
        started_at_ms: None,
        diff: None,
    })];
    let (tool, ctx, _meter) = harness(events, None);
    let out = tool
        .execute(ctx, json!({"query": "toolu_abc"}))
        .await
        .expect("the search answers");
    let text = out.to_string();
    assert!(
        text.contains("toolu_abc"),
        "the call id is part of the searchable text: {text}"
    );
}
