//! The turn-scoped W3C trace context. When an inbound prompt carries a usable
//! traceparent, binding it to the turn lets every southbound request this turn
//! makes derive a child span under the same trace id, so one client request and
//! the work it triggers share a single trace. A prompt with no usable context
//! binds nothing, so an untraced turn emits no traceparent of its own.

use houyicoder_protocol::acp_wire::Meta;
use houyicoder_protocol::telemetry::TraceParent;
use houyicoder_protocol::telemetry::W3cTraceContext;

/// The trace context bound to one turn.
#[derive(Debug, Clone)]
pub struct TurnTrace {
    context: W3cTraceContext,
}

impl TurnTrace {
    /// Bind a turn to the context the client sent. A malformed or absent
    /// traceparent yields None, so the turn runs untraced rather than under a
    /// fabricated id the client cannot correlate.
    pub fn from_meta(meta: Option<&Meta>) -> Option<Self> {
        W3cTraceContext::from_meta(meta).map(|context| Self { context })
    }

    /// The bound context, read by the trace propagation tests.
    #[cfg(test)]
    pub fn context(&self) -> &W3cTraceContext {
        &self.context
    }

    /// The full traceparent string, for a log line or a span field.
    pub fn trace_parent(&self) -> TraceParent {
        self.context.trace_parent()
    }

    /// Derive a child context with the seed the trace propagation tests pick.
    /// The span id is a deterministic function of the seed, so two calls with
    /// different seeds carry different span ids under the same trace id.
    #[cfg(test)]
    pub fn child(&self, seed: u64) -> Option<W3cTraceContext> {
        self.context.child_from_seed(seed)
    }

    /// A tracing span carrying the traceparent, for the trace propagation
    /// tests.
    #[cfg(test)]
    pub fn span(&self) -> tracing::Span {
        tracing::debug_span!("acp_turn", traceparent = %self.context.trace_parent())
    }
}

#[cfg(test)]
mod tests;
