//! The conversation recall tool. The model calls it to recall detail a
//! compaction folded out of the assembled context, or that a tool kept beyond
//! what the model read. The transcript modes read the durable log page by page:
//! a keyword query answers short snippets, a turn range answers bounded rows,
//! and a match in the folded span bumps the recall meter the compaction path
//! reads. The results mode answers from the stored-result catalog.

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::agent::append::new_event;
use crate::agent::skill_body::frame_untrusted_body;
use houyicoder_api::result_catalog::ResultCatalog;
use houyicoder_api::session::{SessionLog, TrajectoryPosition};
use houyicoder_api::tool::{Tool, ToolCtx};
use houyicoder_async::PFut;
use houyicoder_context::{
    ContextRecallMode, Disposition, EventId, SessionEvent, SessionId, SessionLogEntry,
};
use houyicoder_protocol::extension::ToolError;
use serde::Deserialize;
use serde_json::{Value, json};

use super::results::SessionResultCatalog;

mod call_result;
mod render;
mod stored;

use render::{
    format_search_results, format_stats, format_turn_rows, snippet_window, turn_row_text,
};

/// Records one page read asks for while the transcript is walked.
const TRANSCRIPT_PAGE: usize = 512;

/// The most matches one query reports. Past this the output counts the rest
/// rather than holding them, so a query that matches everywhere stays bounded.
const MAX_MATCHES: usize = 64;

/// The most turn rows one range listing returns.
const MAX_TURN_ROWS: usize = 40;

/// The conversation recall tool. Holds a shared session-log handle, the
/// recall meter the compaction path reads, and the catalog it answers
/// stored-result requests from, so the tool and the runner observe one log
/// and one meter.
pub struct ConversationSearchTool {
    store: Arc<dyn SessionLog>,
    recall_meter: Arc<AtomicU32>,
    catalog: Arc<dyn ResultCatalog>,
}

impl ConversationSearchTool {
    /// Construct with a shared session-log handle and a recall meter the
    /// compaction path reads. The composition root passes the same store the
    /// runner holds and the same meter the compaction path reads. The tool
    /// folds its own index unless the host installs one with with_catalog.
    pub fn new(store: Arc<dyn SessionLog>, recall_meter: Arc<AtomicU32>) -> Self {
        Self {
            catalog: Arc::new(SessionResultCatalog::new(Arc::clone(&store))),
            store,
            recall_meter,
        }
    }

    /// Answer from an index the host also holds, so a session's stored
    /// results are folded once rather than once per reader.
    pub fn with_catalog(mut self, catalog: Arc<dyn ResultCatalog>) -> Self {
        self.catalog = catalog;
        self
    }
}

#[derive(Debug, Deserialize)]
struct SearchInput {
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    turns: Option<TurnRange>,
    #[serde(default)]
    stats: Option<bool>,
    #[serde(default)]
    results: Option<stored::Request>,
    /// The call whose tool result to read verbatim, for a result the live
    /// request carries as a folded stub.
    #[serde(default)]
    call_id: Option<String>,
    /// The event whose user input or embedded resource to read verbatim, for
    /// an oversized item the live request carries as a folded stub.
    #[serde(default)]
    event_id: Option<String>,
    /// First character of the result to return.
    #[serde(default)]
    offset: Option<usize>,
    /// Characters to return, at most eight thousand.
    #[serde(default)]
    len: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
struct TurnRange {
    start: usize,
    end: usize,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    len: Option<usize>,
}

impl Tool for ConversationSearchTool {
    fn name(&self) -> &str {
        "conversation_search"
    }

    fn description(&self) -> &str {
        "Search the conversation history since the last clear (including \
         detail a compaction folded out of the live view) by keyword, or \
         retrieve a range of turns. A tool result that named kept output is \
         readable here too: list what was kept, read a window of one stream, \
         or search inside it. A folded tool result or user input is readable \
         verbatim by call_id or event_id, paged with offset and len. Use this \
         to recall compacted or truncated detail without re-reading the whole \
         transcript."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Substring search query (case-insensitive). Returns up to 10 matches with surrounding context."
                },
                "turns": {
                    "type": "object",
                    "properties": {
                        "start": {"type": "integer", "description": "Start index (inclusive)."},
                        "end": {"type": "integer", "description": "End index (exclusive)."},
                        "offset": {"type": "integer", "description": "Characters to skip at the start of each row's text."},
                        "len": {"type": "integer", "description": "Characters of each row's text to return, at most eight thousand."}
                    },
                    "required": ["start", "end"],
                    "description": "Retrieve text-bearing events by index range, or read a text window of them with offset and len."
                },
                "stats": {
                    "type": "boolean",
                    "description": "Return conversation statistics (event count, folded count, has summary)."
                },
                "results": {
                    "type": "object",
                    "properties": {
                        "op": {
                            "type": "string",
                            "enum": ["list", "search", "read", "stats"],
                            "description": "Which stored-result request to run."
                        },
                        "query": {
                            "type": "string",
                            "minLength": 1,
                            "description": "Text to find when op is search. This is text inside the stored output, not the transcript query."
                        },
                        "id": {
                            "type": "string",
                            "description": "Result id, as listed, for read or for a search inside one result."
                        },
                        "tool": {
                            "type": "string",
                            "description": "Only list results of this tool."
                        },
                        "offset": {
                            "type": "integer",
                            "description": "Byte offset to start reading at."
                        },
                        "len": {
                            "type": "integer",
                            "description": "Bytes to read, at most 8000."
                        },
                        "line": {
                            "type": "integer",
                            "description": "First line to read, counting from one."
                        },
                        "count": {
                            "type": "integer",
                            "description": "Lines to read, at most 200."
                        },
                        "cursor": {
                            "type": "string",
                            "description": "The cursor a previous page returned, to continue from."
                        },
                        "limit": {
                            "type": "integer",
                            "description": "Results per page, at most 20."
                        }
                    },
                    "required": ["op"]
                },
                "call_id": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Tool call id whose result to read verbatim. Use for a result the request shows as a folded stub. Page with offset and len, in characters."
                },
                "event_id": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Event id whose recorded transcript text to read verbatim. Use for an oversized item the request shows as a folded stub. Page with offset and len, in characters."
                },
                "offset": {
                    "type": "integer",
                    "description": "First character to read when call_id or event_id names content."
                },
                "len": {
                    "type": "integer",
                    "description": "Characters to read when call_id or event_id names content, at most 8000."
                }
            },
            "additionalProperties": false
        })
    }

    fn execute(&self, ctx: ToolCtx, input: Value) -> PFut<'_, Result<Value, ToolError>> {
        Box::pin(async move {
            let params: SearchInput = serde_json::from_value(input)
                .map_err(|e| ToolError::InvalidInput(format!("conversation_search: {e}")))?;
            let session = ctx.session_id.ok_or_else(|| {
                ToolError::Failed(
                    "conversation_search: no session bound to this dispatch".to_string(),
                )
            })?;
            let families = usize::from(params.query.is_some())
                + usize::from(params.turns.is_some())
                + usize::from(params.stats.is_some())
                + usize::from(params.results.is_some())
                + usize::from(params.call_id.is_some())
                + usize::from(params.event_id.is_some());
            if families > 1 {
                // The request families answer different questions, and
                // quietly preferring one would drop the other without saying
                // so.
                return Err(ToolError::InvalidInput(
                    "conversation_search: ask for one of query, turns, stats, results, call_id or event_id, not several"
                        .to_string(),
                ));
            }
            if let Some(call_id) = params.call_id.as_deref() {
                return self
                    .read_call_result(session, call_id, params.offset, params.len)
                    .await;
            }
            if let Some(event_id) = params.event_id.as_deref() {
                return self
                    .read_event_text(session, event_id, params.offset, params.len)
                    .await;
            }
            if let Some(request) = params.results {
                let output = stored::serve(&*self.catalog, session, request, &*self.store).await?;
                record_context_recall(
                    &*self.store,
                    session,
                    ContextRecallMode::Stored,
                    None,
                    output.len(),
                )
                .await;
                return Ok(json!({ "result": output }));
            }
            if let Some(q) = params.query.as_ref()
                && q.trim().is_empty()
            {
                // An empty query is not a search with no hits: it would match
                // every text event and count the whole folded span as recalled,
                // so it is refused rather than answered.
                return Err(ToolError::InvalidInput(
                    "conversation_search: a query search needs a non-empty query".to_string(),
                ));
            }
            let recall_mode = if params.turns.is_some() {
                Some(ContextRecallMode::Turns)
            } else if params.query.is_some() {
                Some(ContextRecallMode::Query)
            } else {
                None
            };
            let folded = folded_event_ids(&self.store, session).await;
            let scan = scan_transcript(&self.store, session, params.query, params.turns, folded)?;
            if scan.folded_matches > 0 {
                self.recall_meter
                    .fetch_add(scan.folded_matches as u32, Ordering::Relaxed);
            }
            let output = scan.render(params.stats == Some(true));
            if let Some(mode) = recall_mode {
                let matches = match mode {
                    ContextRecallMode::Turns => Some(scan.compacted_rows),
                    _ => Some(scan.folded_matches as u32),
                };
                record_context_recall(&*self.store, session, mode, matches, output.len()).await;
            }
            Ok(json!({ "result": output }))
        })
    }
    fn is_read_only(&self) -> bool {
        true
    }
    fn is_destructive(&self) -> bool {
        false
    }
    fn requires_approval(&self) -> bool {
        false
    }
}

/// Append the durable record of one recall answer. A failed append is
/// diagnostic only: the answer reached the model, so the missing record
/// cannot fail the call.
pub(super) async fn record_context_recall(
    store: &dyn SessionLog,
    session: SessionId,
    mode: ContextRecallMode,
    compacted_matches: Option<u32>,
    bytes: usize,
) {
    let event = SessionEvent::ContextRecall {
        mode,
        compacted_matches,
        bytes: bytes.min(u32::MAX as usize) as u32,
    };
    if let Err(error) = store.append(new_event(session, event)).await {
        tracing::warn!(%error, "context recall could not be recorded");
    }
}

/// What one walk of the transcript collected.
struct TranscriptScan {
    query: Option<String>,
    folded: HashSet<EventId>,
    events: usize,
    text_events: usize,
    summary: bool,
    folded_matches: usize,
    compacted_rows: u32,
    matches: Vec<SearchMatch>,
    dropped_matches: usize,
    turns: Option<TurnRange>,
    rows: Vec<TurnRow>,
    dropped_rows: usize,
    /// Log bytes the walk passed over without reading, because the record
    /// holding them was wider than one read.
    skipped_bytes: u64,
}

/// One row a turn listing shows.
struct TurnRow {
    index: usize,
    role: &'static str,
    text: String,
}

impl TranscriptScan {
    fn new(query: Option<String>, folded: HashSet<EventId>, turns: Option<TurnRange>) -> Self {
        Self {
            query,
            folded,
            events: 0,
            text_events: 0,
            summary: false,
            folded_matches: 0,
            compacted_rows: 0,
            matches: Vec::new(),
            dropped_matches: 0,
            turns,
            rows: Vec::new(),
            dropped_rows: 0,
            skipped_bytes: 0,
        }
    }

    /// Fold one log record into what the request answers with.
    fn absorb(&mut self, event: &SessionLogEntry) {
        self.events += 1;
        if matches!(event.event, SessionEvent::Summary { .. }) {
            self.summary = true;
        }
        let Some((role, text)) = transcript_item(event) else {
            return;
        };
        let index = self.text_events;
        self.text_events += 1;
        if let Some(query) = &self.query
            && let Some(snippet) = snippet_window(&text, query)
        {
            if self.folded.contains(&event.id) {
                self.folded_matches += 1;
            }
            if self.matches.len() < MAX_MATCHES {
                self.matches.push(SearchMatch {
                    index,
                    role,
                    snippet,
                });
            } else {
                self.dropped_matches += 1;
            }
        }
        if let Some(range) = &self.turns
            && index >= range.start
            && index < range.end
        {
            if self.folded.contains(&event.id) {
                self.compacted_rows += 1;
            }
            if self.rows.len() < MAX_TURN_ROWS {
                self.rows.push(TurnRow {
                    index,
                    role,
                    text: turn_row_text(&text, range),
                });
            } else {
                self.dropped_rows += 1;
            }
        }
    }

    fn render(&self, stats: bool) -> String {
        let mut output = String::new();
        if stats {
            output.push_str(&format_stats(
                self.events,
                self.text_events,
                self.folded.len(),
                self.summary,
            ));
        }
        if let Some(query) = &self.query {
            output.push_str(&format_search_results(
                query,
                &self.matches,
                self.folded_matches,
                self.dropped_matches,
                self.skipped_bytes > 0,
            ));
        }
        if let Some(range) = &self.turns {
            output.push_str(&format_turn_rows(range, &self.rows, self.dropped_rows));
        }
        if self.skipped_bytes > 0 {
            output.push_str(&format!(
                "\nThe walk passed over {} bytes of records it could not read, \
                 so this answer may be missing events.\n",
                self.skipped_bytes
            ));
        }
        if output.is_empty() {
            output.push_str(
                "Provide a query (string) to search, a turns range \
                 {start, end} to retrieve events, stats: true for \
                 conversation statistics, results: {op} for output a \
                 tool kept beyond what you read, or call_id / event_id for one \
                 folded result or input.",
            );
        }
        output
    }
}

/// Walk the session's log page by page and collect what the request asks for.
///
/// A page is released as the next is read, so a long session costs one page of
/// memory plus the rows the answer reports, rather than a copy of the log.
fn scan_transcript(
    store: &Arc<dyn SessionLog>,
    session: SessionId,
    query: Option<String>,
    turns: Option<TurnRange>,
    folded: HashSet<EventId>,
) -> Result<TranscriptScan, ToolError> {
    // The caller guards an empty query upstream, so a None here is a request
    // that never named a query (turns or stats mode), not a blank one.
    let query = query
        .filter(|q| !q.trim().is_empty())
        .map(|q| q.to_lowercase());
    let mut scan = TranscriptScan::new(query, folded, turns);
    let mut position = TrajectoryPosition::start();
    loop {
        let page = store
            .trajectory_page(session, position, TRANSCRIPT_PAGE)
            .map_err(|e| ToolError::Failed(format!("conversation_search: read: {e}")))?;
        // A page that advances without holding a record is a record the walk
        // passed over, not the end of the log, so the walk goes on from where
        // the page stopped and remembers the bytes it could not read.
        let moved = page.next != position;
        position = page.next;
        scan.skipped_bytes += page.skipped_bytes;
        for event in &page.events {
            scan.absorb(event);
        }
        if !moved {
            break;
        }
    }
    Ok(scan)
}

/// One keyword match: its index among the text-bearing events, the label it
/// renders under, and a context snippet around the hit.
struct SearchMatch {
    index: usize,
    role: &'static str,
    snippet: String,
}

/// Collect the event ids the current manifest marks Summarized, the span the
/// assembled context no longer shows verbatim. Empty when no compaction has
/// run; the tool counts keyword matches landing in it as the recall signal.
async fn folded_event_ids(store: &Arc<dyn SessionLog>, session: SessionId) -> HashSet<EventId> {
    let Ok(view) = store.current_view(session).await else {
        return HashSet::new();
    };
    let Some(manifest) = view.manifest.as_ref() else {
        return HashSet::new();
    };
    manifest
        .plan
        .iter()
        .filter(|g| g.disposition == Disposition::Summarized)
        .flat_map(|g| g.event_ids.iter().cloned())
        .collect()
}

/// Turn listing row index for an event, or None when it produces no row.
pub(crate) fn turn_row_index(events: &[SessionLogEntry], target: EventId) -> Option<usize> {
    let mut index = 0;
    for entry in events {
        if transcript_item(entry).is_some() {
            if entry.id == target {
                return Some(index);
            }
            index += 1;
        } else if entry.id == target {
            return None;
        }
    }
    None
}

/// The label and text one event contributes to the search surface: the label
/// its hit or turn row renders under, and the text the search reads. Both come
/// from one exhaustive match, so a label can never disagree with the text it
/// names, and an event added later cannot reach the surface under a wildcard
/// label with nothing behind it. The text is borrowed where the event already
/// holds it, and built for the two that always compose one: a tool call
/// renders its input and a tool result renders its output. An assistant
/// message builds one only when it joins non-empty thinking.
///
/// An untrusted skill body enters framed by the same wrapper the assembled
/// context gives it, so the model reads one shape of text whichever path
/// serves it. The wrapper's words join the searchable text: a query on the
/// marker matches every untrusted body, and a query on the body's own words
/// still returns its snippet inside the frame.
///
/// None for events with nothing to recall. Deltas are subsumed by the
/// authoritative message; usage, boundaries, permission, worktree, and turn
/// markers are run bookkeeping. Child-completion notices, subagent return
/// summaries, and hook reasons also carry text, and are left out on purpose:
/// they are notices about the run rather than turns of the conversation.
fn transcript_item(event: &SessionLogEntry) -> Option<(&'static str, Cow<'_, str>)> {
    let (role, text): (&'static str, Cow<'_, str>) = match &event.event {
        SessionEvent::UserInput { text }
        | SessionEvent::MidTurnInput { text, .. }
        | SessionEvent::MetaUser { text } => ("User", Cow::Borrowed(text.as_str())),
        SessionEvent::MemoryRecall { text, .. } => ("Memory", Cow::Borrowed(text.as_str())),
        SessionEvent::SkillListing { text, .. } => ("Skill", Cow::Borrowed(text.as_str())),
        SessionEvent::SkillBody {
            skill_name,
            content,
            untrusted,
            ..
        } => (
            "Skill",
            if *untrusted {
                Cow::Owned(frame_untrusted_body(skill_name, content, true))
            } else {
                Cow::Borrowed(content.as_str())
            },
        ),
        SessionEvent::AssistantMessage { text, thinking } => (
            "Assistant",
            match thinking.as_deref().filter(|t| !t.is_empty()) {
                Some(t) if text.is_empty() => Cow::Borrowed(t),
                Some(t) => Cow::Owned(format!("{text}\n{t}")),
                None => Cow::Borrowed(text.as_str()),
            },
        ),
        SessionEvent::ToolCall {
            call_id,
            tool,
            input,
        } => ("Assistant", Cow::Owned(format!("[{tool}] {call_id}\n{input}"))),
        // The call id joins the searchable text, so a folded stub's hint can
        // name it and the model can find the call by that name.
        SessionEvent::ToolResult {
            call_id, output, ..
        } => ("Tool", Cow::Owned(format!("[{call_id}] {output}"))),
        SessionEvent::Reasoning { text } => ("Reasoning", Cow::Borrowed(text.as_str())),
        SessionEvent::Summary { text } => ("Summary", Cow::Borrowed(text.as_str())),
        SessionEvent::RewardObservation { .. }
        | SessionEvent::Unknown
        | SessionEvent::AssistantTextDelta { .. }
        | SessionEvent::CompactionBoundary { .. }
        | SessionEvent::CacheBreak { .. }
        | SessionEvent::ContextRecall { .. }
        | SessionEvent::PermissionAsked { .. }
        | SessionEvent::PermissionDecision { .. }
        | SessionEvent::TurnStarted { .. }
        | SessionEvent::TurnUsage { .. }
        | SessionEvent::PromptFingerprint(_)
        | SessionEvent::HookSignal { .. }
        | SessionEvent::TurnAborted { .. }
        | SessionEvent::TruncationVerdict { .. }
        | SessionEvent::WorktreeEnter { .. }
        | SessionEvent::WorktreeExit { .. }
        | SessionEvent::SubagentSpawn { .. }
        | SessionEvent::SubagentReturn { .. }
        | SessionEvent::ChildDelegated { .. }
        | SessionEvent::RunCompleted { .. }
        | SessionEvent::NotificationInjected { .. }
        | SessionEvent::ModelStepTiming { .. }
        | SessionEvent::CacheDecisions { .. }
        | SessionEvent::PayloadFolds { .. }
        | SessionEvent::CasModelView { .. }
        | SessionEvent::CasRead { .. }
        // A recap is a summary the host wrote about the run, not a turn of
        // it; it is also excluded from model context, so recalling it as
        // conversation would feed the model its own second-hand account.
        | SessionEvent::RecapAttempt { .. }
        | SessionEvent::AwayRecap { .. }
        | SessionEvent::ContextCleared { .. } => return None,
    };
    if text.is_empty() {
        None
    } else {
        Some((role, text))
    }
}

#[cfg(test)]
mod tests;
