//! W3C Trace Context propagated across an agent's outbound boundaries.
//!
//! A client and agent that both understand the traceparent header can tie the
//! frames of one turn to one distributed trace. The value travels in the
//! _meta bag so a peer that ignores it drops a field rather than a method, and
//! the same carrier rides both the ACP and the MCP request shapes.

use std::collections::hash_map::DefaultHasher;
use std::error::Error;
use std::fmt;
use std::hash::{Hash, Hasher};

use serde_json::Map;
use serde_json::Value;

/// The meta key the trace context travels under.
pub const TRACEPARENT_KEY: &str = "traceparent";
/// The meta key for the vendor-specific trace state companion.
pub const TRACESTATE_KEY: &str = "tracestate";
/// The meta key for the W3C baggage companion.
pub const BAGGAGE_KEY: &str = "baggage";

/// A parsed W3C traceparent: version, 128-bit trace id, 64-bit parent id, and
/// the trace flags. The ids stay raw bytes so a caller can hand them to an
/// exporter without re-parsing, and format back to the header on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TraceParent {
    version: u8,
    trace_id: [u8; 16],
    parent_id: [u8; 8],
    flags: u8,
}

/// Why a traceparent string did not parse. Each carries the concrete fault so
/// a caller logging a dropped context says which field was wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TraceParentError {
    /// The string did not split into version, trace id, parent id, flags.
    Shape,
    /// A field was not the required pair of hex digits long.
    Length,
    /// A field held a character outside the hex alphabet.
    Hex,
    /// Version ff is reserved and must never be emitted or accepted.
    ReservedVersion,
    /// A trace id or parent id of all zeros is invalid per the spec.
    ZeroId,
}

impl fmt::Display for TraceParentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::Shape => "traceparent does not have four dash-separated fields",
            Self::Length => "traceparent field has the wrong hex length",
            Self::Hex => "traceparent field holds a non-hex character",
            Self::ReservedVersion => "traceparent version ff is reserved",
            Self::ZeroId => "traceparent trace or parent id is all zeros",
        };
        f.write_str(text)
    }
}

impl Error for TraceParentError {}

impl TraceParent {
    /// Parse the W3C header form version-traceid-parentid-flags. Version 00 is
    /// the fixed format; ff is reserved; a future version that appends fields
    /// is rejected here because its layout is not known yet.
    pub fn parse(raw: &str) -> Result<Self, TraceParentError> {
        let mut parts = raw.split('-');
        let version = parts.next().ok_or(TraceParentError::Shape)?;
        let trace = parts.next().ok_or(TraceParentError::Shape)?;
        let parent = parts.next().ok_or(TraceParentError::Shape)?;
        let flags = parts.next().ok_or(TraceParentError::Shape)?;
        if parts.next().is_some() {
            return Err(TraceParentError::Shape);
        }
        if version.len() != 2 || trace.len() != 32 || parent.len() != 16 || flags.len() != 2 {
            return Err(TraceParentError::Length);
        }
        let version = u8::from_str_radix(version, 16).map_err(|_| TraceParentError::Hex)?;
        if version == 0xff {
            return Err(TraceParentError::ReservedVersion);
        }
        let trace_id = hex_array::<16>(trace)?;
        let parent_id = hex_array::<8>(parent)?;
        let flags = u8::from_str_radix(flags, 16).map_err(|_| TraceParentError::Hex)?;
        if trace_id.iter().all(|b| *b == 0) || parent_id.iter().all(|b| *b == 0) {
            return Err(TraceParentError::ZeroId);
        }
        Ok(Self {
            version,
            trace_id,
            parent_id,
            flags,
        })
    }

    /// The 128-bit trace id.
    pub fn trace_id(&self) -> [u8; 16] {
        self.trace_id
    }

    /// The 64-bit id of the span that emitted this header.
    pub fn parent_id(&self) -> [u8; 8] {
        self.parent_id
    }

    /// Whether the sampled bit is set.
    pub fn sampled(&self) -> bool {
        self.flags & 0x01 == 0x01
    }

    /// Read a traceparent out of a _meta bag, dropping a malformed one rather
    /// than failing the frame it rides on.
    pub fn from_meta(meta: Option<&Map<String, Value>>) -> Option<Self> {
        let raw = meta?.get(TRACEPARENT_KEY)?.as_str()?;
        Self::parse(raw).ok()
    }

    /// Write this traceparent into a _meta bag under the header key.
    pub fn insert_into(&self, meta: &mut Map<String, Value>) {
        meta.insert(TRACEPARENT_KEY.to_string(), Value::String(self.to_string()));
    }

    /// Build a traceparent from raw parts, rejecting the same shapes parse
    /// rejects so a caller minting or deriving one cannot emit an invalid
    /// header. Returns None on a reserved version or an all-zero id.
    pub fn new(version: u8, trace_id: [u8; 16], parent_id: [u8; 8], flags: u8) -> Option<Self> {
        if version == 0xff || trace_id.iter().all(|b| *b == 0) || parent_id.iter().all(|b| *b == 0)
        {
            return None;
        }
        Some(Self {
            version,
            trace_id,
            parent_id,
            flags,
        })
    }

    /// Derive a child header: same version, trace id, and flags, with the given
    /// span id as the new parent. A zero span id yields None rather than an
    /// invalid header, so a caller checks the derivation rather than emitting
    /// one the peer will drop.
    pub fn child_with(&self, span_id: [u8; 8]) -> Option<Self> {
        Self::new(self.version, self.trace_id, span_id, self.flags)
    }

    /// Derive a child header whose span id is a deterministic function of the
    /// seed, so two southbound requests seeded by their own request ids carry
    /// distinct spans under the one trace id. A seed that hashes to all zeros
    /// is nudged to a valid id rather than dropped.
    pub fn child_from_seed(&self, seed: u64) -> Option<Self> {
        self.child_with(span_from_seed(seed))
    }
}

/// The full inbound trace context: the validated traceparent plus the two
/// companion headers that travel beside it. A peer that understands only the
/// traceparent still sees one trace id across the chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct W3cTraceContext {
    trace_parent: TraceParent,
    trace_state: Option<String>,
    baggage: Option<String>,
}

impl W3cTraceContext {
    /// Wrap a validated traceparent with its companion headers.
    pub fn new(
        trace_parent: TraceParent,
        trace_state: Option<String>,
        baggage: Option<String>,
    ) -> Self {
        Self {
            trace_parent,
            trace_state,
            baggage,
        }
    }

    /// Read the whole context out of a _meta bag. A malformed or absent
    /// traceparent yields None; the companions alone are not a trace.
    pub fn from_meta(meta: Option<&Map<String, Value>>) -> Option<Self> {
        let trace_parent = TraceParent::from_meta(meta)?;
        let trace_state = meta
            .and_then(|m| m.get(TRACESTATE_KEY))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let baggage = meta
            .and_then(|m| m.get(BAGGAGE_KEY))
            .and_then(Value::as_str)
            .map(str::to_owned);
        Some(Self {
            trace_parent,
            trace_state,
            baggage,
        })
    }

    /// The validated traceparent.
    pub fn trace_parent(&self) -> TraceParent {
        self.trace_parent
    }

    /// The trace state companion, if the peer sent one.
    pub fn trace_state(&self) -> Option<&str> {
        self.trace_state.as_deref()
    }

    /// The baggage companion, if the peer sent one.
    pub fn baggage(&self) -> Option<&str> {
        self.baggage.as_deref()
    }

    /// Derive a child context under the same trace id: a fresh parent span id,
    /// with the same companions carried forward.
    pub fn child_with(&self, span_id: [u8; 8]) -> Option<Self> {
        Some(Self {
            trace_parent: self.trace_parent.child_with(span_id)?,
            trace_state: self.trace_state.clone(),
            baggage: self.baggage.clone(),
        })
    }

    /// Derive a child context whose span id is a deterministic function of the
    /// seed, with the companions carried forward.
    pub fn child_from_seed(&self, seed: u64) -> Option<Self> {
        self.child_with(span_from_seed(seed))
    }

    /// Write the whole context into a _meta bag under the three header keys.
    pub fn insert_into(&self, meta: &mut Map<String, Value>) {
        self.trace_parent.insert_into(meta);
        if let Some(state) = &self.trace_state {
            meta.insert(TRACESTATE_KEY.to_string(), Value::String(state.clone()));
        }
        if let Some(baggage) = &self.baggage {
            meta.insert(BAGGAGE_KEY.to_string(), Value::String(baggage.clone()));
        }
    }
}

impl fmt::Display for TraceParent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:02x}-{}-{}-{:02x}",
            self.version,
            encode_hex(&self.trace_id),
            encode_hex(&self.parent_id),
            self.flags
        )
    }
}

fn hex_array<const N: usize>(raw: &str) -> Result<[u8; N], TraceParentError> {
    let bytes = raw.as_bytes();
    let mut out = [0u8; N];
    for (index, slot) in out.iter_mut().enumerate() {
        let hi = hex_nibble(bytes[index * 2])?;
        let lo = hex_nibble(bytes[index * 2 + 1])?;
        *slot = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_nibble(byte: u8) -> Result<u8, TraceParentError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(TraceParentError::Hex),
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from_digit(u32::from(byte >> 4), 16).unwrap_or('0'));
        out.push(char::from_digit(u32::from(byte & 0x0f), 16).unwrap_or('0'));
    }
    out
}

/// Expand a seed into a non-zero 64-bit span id. A zero id is invalid on the
/// wire, so a seed that hashes to zero is nudged to one.
fn span_from_seed(seed: u64) -> [u8; 8] {
    let mut hasher = DefaultHasher::new();
    seed.hash(&mut hasher);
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
