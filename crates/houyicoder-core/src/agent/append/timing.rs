//! Durable model-step timing events: time to first token and decode time.

use houyicoder_context::{SessionEvent, SessionId};
use houyicoder_protocol::llm::{CompletionRequest, LlmEvent};

use super::{RunError, Runner};
use crate::agent::append::new_event;
use std::io::{self, Write};
use std::time::Duration;
use std::time::Instant;

/// A sink that counts the bytes a serializer writes without allocating a
/// buffer, so the request body size is measured at zero allocation cost.
struct ByteCounter(usize);

impl Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The time a stream spent inside its reasoning blocks and its output blocks.
///
/// A block is measured from the event that opens it to the event that closes
/// it, so what a figure says is what the provider marked, not a share of the
/// total estimated from text or tokens. An output block is a reply's text or a
/// tool call's argument stream; both are the model producing output, and a call
/// that answers with a tool alone has no text block to measure. Tool calls
/// streaming at the same time are one span from the first opener to the last
/// closer, so overlapping output is counted once. A block the call ended
/// inside is left out: an unfinished span is unknown, and zero would be a
/// measurement.
#[derive(Default)]
pub(crate) struct BlockSpans {
    open_reasoning: Option<Instant>,
    open_text: Option<Instant>,
    open_tool_input: Option<Instant>,
    tool_inputs_open: usize,
    reasoning_ms: u64,
    response_ms: u64,
    closed_reasoning: bool,
    closed_output: bool,
}

/// Whether an event marks the model's output beginning to arrive: a reply or
/// reasoning delta, the opening of a tool call's arguments or a fragment of
/// them, or the call itself when a provider publishes one without fragments.
/// Time to first token is read at the first such event, so a turn the model
/// answers with a tool call alone is timed from the moment its arguments start
/// arriving rather than from the closed stream that carries the call.
pub(crate) fn is_first_output(ev: &LlmEvent) -> bool {
    matches!(
        ev,
        LlmEvent::TextDelta { .. }
            | LlmEvent::ReasoningDelta { .. }
            | LlmEvent::ToolInputStart { .. }
            | LlmEvent::ToolInputDelta { .. }
            | LlmEvent::ToolCall { .. }
    )
}

impl BlockSpans {
    /// Note an event, reading the clock now.
    pub(crate) fn note(&mut self, ev: &LlmEvent) {
        self.note_at(ev, Instant::now());
    }

    /// Note an event at a given instant, so a test can state exact spans.
    pub(crate) fn note_at(&mut self, ev: &LlmEvent, now: Instant) {
        match ev {
            LlmEvent::ReasoningStart { .. } => {
                self.open_reasoning = Some(now);
            }
            LlmEvent::ReasoningEnd { .. } => {
                if let Some(started) = self.open_reasoning.take() {
                    // Measured against the instant the caller passed, so a test
                    // states exact spans and the stream measures real ones.
                    self.reasoning_ms += now.saturating_duration_since(started).as_millis() as u64;
                    self.closed_reasoning = true;
                }
            }
            LlmEvent::TextStart { .. } => {
                self.open_text = Some(now);
            }
            LlmEvent::TextEnd { .. } => {
                if let Some(started) = self.open_text.take() {
                    self.response_ms += now.saturating_duration_since(started).as_millis() as u64;
                    self.closed_output = true;
                }
            }
            LlmEvent::ToolInputStart { .. } => {
                self.open_tool_input = self.open_tool_input.or(Some(now));
                self.tool_inputs_open += 1;
            }
            LlmEvent::ToolInputEnd { .. } => {
                self.tool_inputs_open = self.tool_inputs_open.saturating_sub(1);
                if self.tool_inputs_open == 0
                    && let Some(started) = self.open_tool_input.take()
                {
                    self.response_ms += now.saturating_duration_since(started).as_millis() as u64;
                    self.closed_output = true;
                }
            }
            _ => {}
        }
    }

    /// The reasoning time, when a block was closed.
    pub(crate) fn reasoning_ms(&self) -> Option<u64> {
        self.closed_reasoning.then_some(self.reasoning_ms)
    }

    /// The output time, when an output block was closed.
    pub(crate) fn response_ms(&self) -> Option<u64> {
        self.closed_output.then_some(self.response_ms)
    }
}

/// The request-side figures of one model step: what the host spent preparing
/// the request, the wait for its first response event, and the body size.
#[derive(Clone, Copy)]
pub(crate) struct RequestTiming {
    pub(crate) prepare_ms: Option<u64>,
    pub(crate) headers_ms: Option<u64>,
    pub(crate) request_bytes: Option<u64>,
}

/// Request-side timing for one model step. Started at the turn's beginning,
/// it notes the request leaving and the first response event, measuring the
/// host's own preparation on the first attempt only. A compaction the turn
/// triggers restarts it, so a summarizer round trip is not counted as the
/// request's preparation.
pub(crate) struct RequestClock {
    started: Instant,
    sent_at: Option<Instant>,
    prepare_ms: Option<u64>,
    headers_ms: Option<u64>,
    request_bytes: Option<u64>,
}

impl RequestClock {
    /// Start the clock at the turn's beginning.
    pub(crate) fn start() -> Self {
        Self {
            started: Instant::now(),
            sent_at: None,
            prepare_ms: None,
            headers_ms: None,
            request_bytes: None,
        }
    }

    /// Note the request sent. Preparation is measured once, on the first
    /// attempt; the wait and the body size describe the attempt that left, so
    /// a retry clears the previous attempt's header wait.
    pub(crate) fn note_sent(&mut self, request: &CompletionRequest) {
        // The body is serialized for its size before the clock speaks: that
        // work is preparation, and it must not land in the header wait. The
        // counter writes to a sink that only sums, so no buffer is built.
        let bytes = {
            let mut counter = ByteCounter(0);
            serde_json::to_writer(&mut counter, request)
                .ok()
                .map(|()| counter.0 as u64)
        };
        let now = Instant::now();
        if self.prepare_ms.is_none() {
            self.prepare_ms = Some(now.saturating_duration_since(self.started).as_millis() as u64);
        }
        self.sent_at = Some(now);
        self.headers_ms = None;
        self.request_bytes = bytes;
    }

    /// Note the first response event arriving.
    pub(crate) fn first_event(&mut self) {
        if self.headers_ms.is_none() {
            self.headers_ms = self.sent_at.map(|at| at.elapsed().as_millis() as u64);
        }
    }

    /// The figures measured so far.
    pub(crate) fn timing(&self) -> RequestTiming {
        RequestTiming {
            prepare_ms: self.prepare_ms,
            headers_ms: self.headers_ms,
            request_bytes: self.request_bytes,
        }
    }
}

/// The measured fields of one model-step timing record. A struct rather than
/// a long parameter list keeps the call sites named at the field.
pub(crate) struct ModelStepTimingFields {
    pub(crate) total_ms: u64,
    pub(crate) ttft_ms: Option<u64>,
    pub(crate) decode_ms: Option<u64>,
    pub(crate) reasoning_ms: Option<u64>,
    pub(crate) response_ms: Option<u64>,
    pub(crate) request: RequestTiming,
}

impl Runner {
    /// Append model step timing for latency analysis.
    ///
    /// The split is what the provider's own stream marked: how long it spent
    /// inside reasoning blocks and inside output blocks. A block the call ended
    /// inside is not counted, so an absent figure is unknown rather than zero.
    pub(crate) async fn append_model_step_timing(
        &self,
        session: SessionId,
        timing: ModelStepTimingFields,
    ) -> Result<(), RunError> {
        let (turn, step) = match self.observability.lock() {
            Ok(ol) => ol.turn_coords(),
            Err(_) => (0, 0),
        };
        // The turn's own work is measured where the drive legs run, which
        // includes the tool calls between steps. Reasoning time is a separate
        // figure the turn shows beside that work, so it is summed here from the
        // step that measured it rather than assumed from the leg's length.
        if let Some(ms) = timing.reasoning_ms
            && let Ok(mut turn) = self.user_turn.lock()
        {
            turn.add_reasoning(Duration::from_millis(ms));
        }
        self.store
            .append(new_event(
                session,
                SessionEvent::ModelStepTiming {
                    turn,
                    step,
                    total_ms: timing.total_ms,
                    ttft_ms: timing.ttft_ms,
                    decode_ms: timing.decode_ms,
                    reasoning_ms: timing.reasoning_ms,
                    response_ms: timing.response_ms,
                    prepare_ms: timing.request.prepare_ms,
                    headers_ms: timing.request.headers_ms,
                    request_bytes: timing.request.request_bytes,
                },
            ))
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
