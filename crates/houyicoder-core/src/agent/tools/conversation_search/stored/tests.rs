//! Tests for the answers the recall tool gives about stored results.

use std::sync::Arc;

use houyicoder_api::capture::{CallEnd, CapturedStream, CapturedStreams, ResultCaptureSource};
use houyicoder_api::session::SessionLog;
use houyicoder_context::{
    EventId, ReadActor, ReadOutcome, SessionEvent, SessionId, SessionLogEntry,
};
use houyicoder_memory::InMemoryBackend;
use houyicoder_platform::host::text::OutputEncoding;
use houyicoder_protocol::block_ref::BLOCK_REF_KEY;
use houyicoder_protocol::extension::ToolError;
use houyicoder_protocol::result_catalog::stored_result_id;
use houyicoder_session::SessionStore;
use serde_json::{Map, Value, json};

use super::{Request, serve};
use crate::agent::tool_runtime::result_capture::SessionResultCapture;
use crate::agent::tool_runtime::results::SessionResultCatalog;

fn store() -> Arc<dyn SessionLog> {
    Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())))
}

fn entry(session: SessionId, event: SessionEvent) -> SessionLogEntry {
    SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 1,
        prev_hash: None,
        event,
    }
}

/// Publish one call's output through a real capture and log the call and the
/// result that names it, which is what the fold reads.
fn seed(
    log: &Arc<dyn SessionLog>,
    session: SessionId,
    call_id: &str,
    tool: &str,
    stdout: &[u8],
    stderr: &[u8],
) {
    let source = SessionResultCapture::new(Arc::clone(log));
    let capture = source
        .begin(session, call_id, tool, OutputEncoding::Utf8)
        .expect("a capture source starts a capture");
    capture.receive(CapturedStream::Stdout, stdout);
    capture.receive(CapturedStream::Stderr, stderr);
    let published: CapturedStreams = pollster::block_on(capture.finish(CallEnd::Exited(Some(0))))
        .expect("finish succeeds")
        .expect("output is published");
    let call = entry(
        session,
        SessionEvent::ToolCall {
            call_id: call_id.to_string(),
            tool: tool.to_string(),
            input: json!({}),
        },
    );
    pollster::block_on(log.append(call)).expect("the call is logged");
    let result = entry(
        session,
        SessionEvent::ToolResult {
            call_id: call_id.to_string(),
            output: json!({"raw_capture": {"record": {"block_ref": published.record.0}}}),
            duration_ms: 3,
            started_at_ms: None,
            diff: None,
        },
    );
    pollster::block_on(log.append(result)).expect("the result is logged");
}

/// Store bytes directly and log the result that names them under one field, or
/// as the whole output when no field is named.
fn seed_block(log: &Arc<dyn SessionLog>, session: SessionId, bytes: &[u8], field: Option<&str>) {
    let hash = pollster::block_on(log.backend().block_put(bytes.to_vec()))
        .expect("a block is stored")
        .0;
    let mut marker = Map::new();
    marker.insert(BLOCK_REF_KEY.to_string(), json!(hash));
    let mut output = Map::new();
    match field {
        Some(field) => output.insert(field.to_string(), Value::Object(marker)),
        None => output.insert(BLOCK_REF_KEY.to_string(), json!(hash)),
    };
    let result = entry(
        session,
        SessionEvent::ToolResult {
            call_id: "call-1".to_string(),
            output: Value::Object(output),
            duration_ms: 3,
            started_at_ms: None,
            diff: None,
        },
    );
    pollster::block_on(log.append(result)).expect("the result is logged");
}

/// Log a result whose field names a block that was never stored, so the fold
/// meets a record it cannot read.
fn seed_missing_block(log: &Arc<dyn SessionLog>, session: SessionId) {
    let mut marker = Map::new();
    marker.insert(BLOCK_REF_KEY.to_string(), json!("0".repeat(64)));
    let mut output = Map::new();
    output.insert("captured".to_string(), Value::Object(marker));
    let result = entry(
        session,
        SessionEvent::ToolResult {
            call_id: "call-1".to_string(),
            output: Value::Object(output),
            duration_ms: 3,
            started_at_ms: None,
            diff: None,
        },
    );
    pollster::block_on(log.append(result)).expect("the result is logged");
}

/// Answer one request the way the tool does, from the request text.
async fn ask(
    catalog: &SessionResultCatalog,
    log: &dyn SessionLog,
    session: SessionId,
    request: Value,
) -> Result<String, ToolError> {
    let request: Request = serde_json::from_value(request).expect("the request parses");
    serve(catalog, session, request, log).await
}

/// The read records the session log holds, in append order.
async fn reads(log: &dyn SessionLog, session: SessionId) -> Vec<houyicoder_context::CachedRead> {
    log.replay(session)
        .await
        .expect("the log replays")
        .into_iter()
        .flat_map(|entry| match entry.event {
            SessionEvent::CasRead { reads } => reads,
            _ => Vec::new(),
        })
        .collect()
}

/// One captured call with both streams plus its log record, so the tests below
/// each start from a session that kept something.
fn seeded(stdout: &[u8], stderr: &[u8]) -> (Arc<dyn SessionLog>, SessionId) {
    let log = store();
    let session = SessionId::new();
    seed(&log, session, "call-1", "bash", stdout, stderr);
    (log, session)
}

/// A listing names each stream of the call that kept it, says what the call
/// was and how much it kept, and a filter that matches nothing says so rather
/// than answering with an empty list.
#[tokio::test]
async fn test_list_names_each_stream() {
    let (log, session) = seeded(b"out", b"err");
    let catalog = SessionResultCatalog::new(Arc::clone(&log));
    let all = ask(&catalog, &*log, session, json!({"op": "list"}))
        .await
        .expect("the listing answers");
    assert!(
        all.contains("call-1:stdout | bash | stdout | 3 B | complete, exit 0"),
        "{all}"
    );
    assert!(all.contains("call-1:stderr | bash | stderr | 3 B"), "{all}");
    let other = ask(
        &catalog,
        &*log,
        session,
        json!({"op": "list", "tool": "edit"}),
    )
    .await
    .expect("the filtered listing answers");
    assert!(
        other.contains("Nothing this session kept matches that filter."),
        "{other}"
    );
}

/// A session that kept nothing says exactly that, so an empty listing is not
/// confused with a filter that matched nothing.
#[tokio::test]
async fn test_list_reports_nothing_kept() {
    let log = store();
    let session = SessionId::new();
    let catalog = SessionResultCatalog::new(Arc::clone(&log));
    let answer = ask(&catalog, &*log, session, json!({"op": "list"}))
        .await
        .expect("the listing answers");
    assert!(
        answer.contains("Nothing is kept beyond what the transcript shows."),
        "{answer}"
    );
}

/// A listing over a log the fold could not read whole answers for the part it
/// read, rather than claiming nothing was kept.
#[tokio::test]
async fn test_empty_list_names_unread() {
    let log = store();
    let session = SessionId::new();
    seed_missing_block(&log, session);
    let catalog = SessionResultCatalog::new(Arc::clone(&log));
    let answer = ask(&catalog, &*log, session, json!({"op": "list"}))
        .await
        .expect("the listing answers");
    assert!(
        answer.contains(
            "Nothing is kept in the part of the log this session could read; some of it was not read."
        ),
        "{answer}"
    );
}

/// A page that holds every readable row and still cannot answer for the whole
/// log says part of it was unread, rather than naming rows that do not exist.
#[tokio::test]
async fn test_list_page_reports_unread() {
    let log = store();
    let session = SessionId::new();
    seed_block(&log, session, b"kept", Some("captured"));
    seed_missing_block(&log, session);
    let catalog = SessionResultCatalog::new(Arc::clone(&log));
    let answer = ask(&catalog, &*log, session, json!({"op": "list"}))
        .await
        .expect("the listing answers");
    assert!(answer.contains("field captured"), "{answer}");
    assert!(
        answer.contains("Part of the log was not read, so results kept there are not listed."),
        "{answer}"
    );
    assert!(
        !answer.contains("more than this page covers"),
        "no row is left to page through: {answer}"
    );
}

/// A page says the log holds more and hands back the cursor that reaches it;
/// asking again from that cursor answers the rows after the page.
#[tokio::test]
async fn test_list_pages_with_cursor() {
    let log = store();
    let session = SessionId::new();
    for call in ["call-1", "call-2", "call-3"] {
        seed(&log, session, call, "bash", b"out", b"");
    }
    let catalog = SessionResultCatalog::new(Arc::clone(&log));
    let first = ask(&catalog, &*log, session, json!({"op": "list", "limit": 1}))
        .await
        .expect("the listing answers");
    assert!(first.contains("call-1:stdout"), "{first}");
    assert!(first.contains("Continue with cursor:"), "{first}");
    let cursor = first
        .lines()
        .find_map(|line| line.strip_prefix("Continue with cursor: "))
        .expect("the page names its cursor")
        .to_string();
    let second = ask(
        &catalog,
        &*log,
        session,
        json!({"op": "list", "limit": 1, "cursor": cursor}),
    )
    .await
    .expect("the continuation answers");
    assert!(second.contains("call-2:stdout"), "{second}");
    assert!(
        !second.contains("call-1:stdout"),
        "the page continues: {second}"
    );
}

/// A read answers the window it covered and where it sits in the whole stream,
/// and names the cursor that continues it.
#[tokio::test]
async fn test_read_serves_text() {
    let (log, session) = seeded(b"abcdefg", b"");
    let catalog = SessionResultCatalog::new(Arc::clone(&log));
    let answer = ask(
        &catalog,
        &*log,
        session,
        json!({"op": "read", "id": "call-1:stdout", "offset": 0, "len": 4}),
    )
    .await
    .expect("the read answers");
    assert!(answer.contains("bytes 0-4 of 7"), "{answer}");
    assert!(answer.contains("abcd"), "{answer}");
    assert!(answer.contains("Continues with cursor:"), "{answer}");
    let capped = ask(
        &catalog,
        &*log,
        session,
        json!({"op": "read", "id": "call-1:stdout", "len": 9000}),
    )
    .await
    .expect("the read answers");
    assert!(capped.contains("bytes 0-7 of 7"), "{capped}");
}

/// A read that names a line takes the line count it was given, so a caller
/// reading source output asks in the unit it was written in.
#[tokio::test]
async fn test_read_line_range_default() {
    let (log, session) = seeded(b"first\nsecond\nthird\n", b"");
    let catalog = SessionResultCatalog::new(Arc::clone(&log));
    let answer = ask(
        &catalog,
        &*log,
        session,
        json!({"op": "read", "id": "call-1:stdout", "line": 1}),
    )
    .await
    .expect("the line read answers");
    assert!(answer.contains("first\nsecond\nthird\n"), "{answer}");
}

/// A search inside a result reports each match with its offset and the words
/// around it, and a search that finds nothing says so.
#[tokio::test]
async fn test_search_reports_matches() {
    let (log, session) = seeded(b"a needle here", b"");
    let catalog = SessionResultCatalog::new(Arc::clone(&log));
    let found = ask(
        &catalog,
        &*log,
        session,
        json!({"op": "search", "query": "needle", "id": "call-1:stdout"}),
    )
    .await
    .expect("the search answers");
    assert!(found.contains("Matches in stored output (1)"), "{found}");
    assert!(found.contains("a needle here"), "{found}");
    let none = ask(
        &catalog,
        &*log,
        session,
        json!({"op": "search", "query": "absent", "id": "call-1:stdout"}),
    )
    .await
    .expect("the search answers");
    assert!(none.contains("No match in the stored output."), "{none}");
}

/// An empty query is refused rather than answered as no match, since a blank
/// substring would match every byte of every kept stream.
#[tokio::test]
async fn test_search_empty_query_refused() {
    let (log, session) = seeded(b"a needle here", b"");
    let catalog = SessionResultCatalog::new(Arc::clone(&log));
    for blank in ["", "   "] {
        let err = ask(
            &catalog,
            &*log,
            session,
            json!({"op": "search", "query": blank, "id": "call-1:stdout"}),
        )
        .await
        .expect_err("an empty query is an invalid request");
        assert!(
            err.to_string().contains("non-empty query"),
            "a blank query ({blank:?}) is refused: {err}"
        );
    }
}

/// A search whose page filled up says the scan stopped and how to continue,
/// so a reader does not take a full page for the whole answer.
#[tokio::test]
async fn test_search_partial_says_more() {
    let (log, session) = seeded(
        b"needle needle needle needle needle needle needle needle needle needle needle needle",
        b"",
    );
    let catalog = SessionResultCatalog::new(Arc::clone(&log));
    let page = ask(
        &catalog,
        &*log,
        session,
        json!({"op": "search", "query": "needle", "id": "call-1:stdout"}),
    )
    .await
    .expect("the search answers");
    assert!(page.contains("Matches in stored output (10)"), "{page}");
    assert!(page.contains("The scan stopped at its budget"), "{page}");
    assert!(page.contains("Continue with cursor:"), "{page}");
}

/// The aggregate reports what the session kept, in the same terms the listing
/// uses, so a reader can size the whole before paging it.
#[tokio::test]
async fn test_stats_reports_totals() {
    let (log, session) = seeded(b"abc", b"z");
    let catalog = SessionResultCatalog::new(Arc::clone(&log));
    let stats = ask(&catalog, &*log, session, json!({"op": "stats"}))
        .await
        .expect("the aggregate answers");
    assert!(stats.contains("- results: 1"), "{stats}");
    assert!(
        stats.contains("- streams: 2 (2 complete, 0 truncated, 0 unknown)"),
        "{stats}"
    );
    assert!(stats.contains("- stdout: 3 B"), "{stats}");
    assert!(stats.contains("stderr: 1 B"), "{stats}");
    assert!(stats.contains("- kept between "), "{stats}");
}

/// A result the fold could not read is counted as unreadable and makes the
/// figures a floor, rather than vanishing as a result never kept.
#[tokio::test]
async fn test_stats_reports_unreadable() {
    let log = store();
    let session = SessionId::new();
    seed_missing_block(&log, session);
    let catalog = SessionResultCatalog::new(Arc::clone(&log));
    let stats = ask(&catalog, &*log, session, json!({"op": "stats"}))
        .await
        .expect("the aggregate answers");
    assert!(
        stats.contains("- unreadable: 1 results, 0 log bytes"),
        "{stats}"
    );
    assert!(stats.contains("the figures are a floor"), "{stats}");
}

/// A stored field whose block states no size is counted and named, so the byte
/// totals are not read as a complete measure of what the session kept.
#[tokio::test]
async fn test_stats_reports_unmeasured() {
    let log = store();
    let session = SessionId::new();
    seed_block(&log, session, br#""kept text""#, Some("captured"));
    let catalog = SessionResultCatalog::new(Arc::clone(&log));
    let stats = ask(&catalog, &*log, session, json!({"op": "stats"}))
        .await
        .expect("the aggregate answers");
    assert!(
        stats.contains("- 1 stored stream states no size, so their bytes are not in the totals"),
        "{stats}"
    );
}

/// A block an earlier path stored is listed under the name it was stored by,
/// and says how much of the stream it kept only when that is known.
#[tokio::test]
async fn test_list_names_stored_shapes() {
    let log = store();
    let session = SessionId::new();
    seed_block(&log, session, br#"{"stdout":"hi"}"#, None);
    let catalog = SessionResultCatalog::new(Arc::clone(&log));
    let whole = ask(&catalog, &*log, session, json!({"op": "list"}))
        .await
        .expect("the listing answers");
    assert!(whole.contains("| whole output | "), "{whole}");
    assert!(
        whole.contains("| 15 B | completeness unknown"),
        "a text block states its size and no completeness: {whole}"
    );

    let log = store();
    let session = SessionId::new();
    seed_block(&log, session, br#""kept text""#, Some("captured"));
    let catalog = SessionResultCatalog::new(Arc::clone(&log));
    let field = ask(&catalog, &*log, session, json!({"op": "list"}))
        .await
        .expect("the listing answers");
    assert!(field.contains("| field captured | "), "{field}");
    assert!(
        field.contains("| size unknown |"),
        "an escaped string states no size: {field}"
    );
}

/// A read the tool answers is written to the session log under the model actor
/// with the window it covered, so the session's read count names what left the
/// store.
#[tokio::test]
async fn test_read_records_range() {
    let (log, session) = seeded(b"abcdefg", b"");
    let catalog = SessionResultCatalog::new(Arc::clone(&log));
    ask(
        &catalog,
        &*log,
        session,
        json!({"op": "read", "id": "call-1:stdout", "offset": 2, "len": 3}),
    )
    .await
    .expect("the read answers");
    let recorded = reads(&*log, session).await;
    assert_eq!(recorded.len(), 1, "one read recorded");
    assert_eq!(recorded[0].result_id, "call-1:stdout");
    assert_eq!(recorded[0].actor, ReadActor::Model);
    assert_eq!(recorded[0].outcome, ReadOutcome::Read);
    assert_eq!(recorded[0].start, 2, "the window it asked for");
    assert_eq!(recorded[0].bytes, 3, "and the bytes it delivered");
}

/// A read of a name the session never kept is recorded as failed, so a reader
/// is not told the store delivered content it could not find.
#[tokio::test]
async fn test_failed_read_marked() {
    let (log, session) = seeded(b"abc", b"");
    let catalog = SessionResultCatalog::new(Arc::clone(&log));
    let answer = ask(
        &catalog,
        &*log,
        session,
        json!({"op": "read", "id": "missing:stdout"}),
    )
    .await;
    assert!(answer.is_err(), "the tool reports the failure");
    let recorded = reads(&*log, session).await;
    assert_eq!(recorded.len(), 1, "the attempt is recorded");
    assert_eq!(recorded[0].outcome, ReadOutcome::Failed);
    assert_eq!(recorded[0].bytes, 0, "nothing was delivered");
}

/// An id issued for one session does not resolve under another: the catalog
/// folds per session, so a read is scoped to the log that issued the id.
#[tokio::test]
async fn test_read_rejects_other_session() {
    let log = store();
    let owner = SessionId::new();
    let other = SessionId::new();
    seed_block(&log, owner, br#"{"stdout":"kept content"}"#, Some("stdout"));
    let event = log
        .replay(owner)
        .await
        .expect("the log replays")
        .into_iter()
        .find_map(|entry| match entry.event {
            SessionEvent::ToolResult { .. } => Some(entry.id.to_string()),
            _ => None,
        })
        .expect("the result is logged");
    let id = stored_result_id(&event, "stdout");
    let catalog = SessionResultCatalog::new(Arc::clone(&log));
    let owned = ask(
        &catalog,
        &*log,
        owner,
        json!({"op": "read", "id": id.as_str()}),
    )
    .await
    .expect("the issuing session reads its own result");
    assert!(owned.contains("kept content"), "{owned}");
    let denied = ask(
        &catalog,
        &*log,
        other,
        json!({"op": "read", "id": id.as_str()}),
    )
    .await;
    assert!(
        denied.is_err(),
        "another session cannot read the id: {denied:?}"
    );
}
