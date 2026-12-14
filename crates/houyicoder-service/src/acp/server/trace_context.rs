//! The turn-scoped W3C trace context. An inbound prompt may carry a
//! traceparent in its meta bag; binding it to the turn lets every southbound
//! request this turn makes derive a child span under the same trace id, so one
//! client request and the work it triggers share a single trace. A prompt with
//! no usable context gets a fresh root, so the chain always starts somewhere.

use std::collections::hash_map::DefaultHasher;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use houyicoder_protocol::acp_wire::Meta;
use houyicoder_protocol::telemetry::TraceParent;
use houyicoder_protocol::telemetry::W3cTraceContext;

/// The trace context bound to one turn.
#[derive(Debug, Clone)]
pub struct TurnTrace {
    context: W3cTraceContext,
}

impl TurnTrace {
    /// Bind a turn to the context the client sent, or build a root when the
    /// prompt carried none. A malformed traceparent is treated the same as an
    /// absent one: the turn still gets a valid root rather than failing.
    pub fn from_meta(meta: Option<&Meta>) -> Self {
        match W3cTraceContext::from_meta(meta) {
            Some(context) => Self { context },
            None => Self::root(),
        }
    }

    /// Build a root context with a random trace id and span id. The sampled bit
    /// is set so a downstream exporter records the chain by default.
    pub fn root() -> Self {
        loop {
            let trace_id = next_bytes::<16>();
            let span_id = next_bytes::<8>();
            if let Some(trace_parent) = TraceParent::new(0, trace_id, span_id, 0x01) {
                return Self {
                    context: W3cTraceContext::new(trace_parent, None, None),
                };
            }
        }
    }

    /// The bound context.
    pub fn context(&self) -> &W3cTraceContext {
        &self.context
    }

    /// The full traceparent string, for a log line or a span field.
    pub fn trace_parent(&self) -> TraceParent {
        self.context.trace_parent()
    }

    /// Derive a child context for one southbound request. The span id is a
    /// deterministic function of the seed, so two calls seeded with different
    /// request ids carry different span ids under the same trace id.
    pub fn child(&self, seed: u64) -> Option<W3cTraceContext> {
        self.context.child_with(span_from_seed(seed))
    }

    /// A tracing span carrying the traceparent, so a log subscriber that reads
    /// span fields ties the turn's records to the inbound trace.
    pub fn span(&self) -> tracing::Span {
        tracing::debug_span!("acp_turn", traceparent = %self.context.trace_parent())
    }
}

/// Fill N random bytes, mixing a fresh OS-seeded hasher with a process-wide
/// counter so two calls never draw the same word.
fn next_bytes<const N: usize>() -> [u8; N] {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seed = RandomState::new();
    let mut out = [0u8; N];
    let mut written = 0;
    while written < N {
        let mut hasher = seed.build_hasher();
        hasher.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
        let word = hasher.finish().to_le_bytes();
        let take = (N - written).min(word.len());
        out[written..written + take].copy_from_slice(&word[..take]);
        written += take;
    }
    out
}

/// Expand a seed into a non-zero 64-bit span id. A zero id is invalid on the
/// wire, so a seed that hashes to zero is nudged to one.
fn span_from_seed(seed: u64) -> [u8; 8] {
    let mut hasher = DefaultHasher::new();
    hasher.write_u64(seed);
    let word = hasher.finish().to_be_bytes();
    if word.iter().all(|b| *b == 0) {
        let mut nudged = word;
        nudged[7] = 1;
        return nudged;
    }
    word
}

#[cfg(test)]
mod tests;
