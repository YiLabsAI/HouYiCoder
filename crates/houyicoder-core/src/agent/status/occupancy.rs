//! Context occupancy, status snapshot assembly, and session seeding.
//!
//! One occupancy figure serves the status bar, the context pane, and the
//! compaction gate, so a gauge and the gate cannot disagree.

use houyicoder_protocol::frontend::context::force_compact_threshold;
use houyicoder_protocol::frontend::status::OccupancySource;
use houyicoder_protocol::llm::Usage;
use houyicoder_resilience::BreakerState;

use super::StatusSnapshot;
use super::seed::SeedState;
use crate::agent::ContextMeasurement;
use crate::agent::RunError;
use crate::agent::Runner;
use crate::agent::compaction::CompactionSuppression;
use crate::agent::compaction::pre_flight_threshold;
use crate::agent::model_window::resolve_capabilities;
use crate::agent::turn::outcome_counts::ToolOutcomeCounts;
use crate::observability::MetricsView;
use crate::observability::ModelUsage;
use houyicoder_api::session::TrajectoryPages;
use houyicoder_api::session::TrajectoryPosition;
use houyicoder_api::session::last_clear_index;
use houyicoder_context::{CheckpointManifest, SessionEvent, SessionId, SessionLogEntry};

/// The current context occupancy figure and where it came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OccupancyState {
    pub tokens: u32,
    pub source: OccupancySource,
}

/// The compaction figures shown beside the occupancy gauge: the token count
/// at which compaction fires and whether automatic compaction is enabled.
struct ContextBudget {
    tokens: u32,
    auto_compact: bool,
}

/// Combine this assembly's estimate with the last provider measurement.
/// The measured value stays reported while the assembly estimate stays at or
/// below it; once the estimate is larger, the stale measurement no longer
/// covers the assembled request and the estimate is reported as estimated.
pub(crate) fn effective_occupancy(estimated: u32, last: Option<OccupancyState>) -> OccupancyState {
    match last {
        Some(previous)
            if previous.source == OccupancySource::Measured && estimated <= previous.tokens =>
        {
            previous
        }
        _ => OccupancyState {
            tokens: estimated,
            source: OccupancySource::Estimated,
        },
    }
}

/// The compaction budget shown beside the occupancy gauge.
fn budget(
    window: u32,
    max_output_tokens: u32,
    suppression: CompactionSuppression,
) -> ContextBudget {
    if matches!(suppression, CompactionSuppression::Sticky) {
        ContextBudget {
            tokens: pre_flight_threshold(window, max_output_tokens),
            auto_compact: false,
        }
    } else {
        ContextBudget {
            tokens: force_compact_threshold(window),
            auto_compact: true,
        }
    }
}

impl Runner {
    /// Seed the usage tallies, the cached-prefix state, and the prompt epoch
    /// from the session's durable log. The epoch is restored before anything
    /// measures the system prompt, so the frozen date line is the session's
    /// and not the reopen clock's.
    pub fn seed_session_from_log(&self, session: SessionId) {
        let store = self.store.clone();
        let mut state = SeedState::default();
        let mut has_boundary = false;
        for page in TrajectoryPages::new(store.as_ref(), session, TrajectoryPosition::start()) {
            let page = match page {
                Ok(page) => page,
                Err(e) => {
                    tracing::warn!("session seed read of {session} stopped: {e}");
                    break;
                }
            };
            if let Some(index) = last_clear_index(&page.events) {
                state.epoch_ts = Some(page.events[index].ts);
            }
            for entry in &page.events {
                if matches!(&entry.event, SessionEvent::CompactionBoundary { .. }) {
                    has_boundary = true;
                }
                state.fold(entry, &self.cached_prefix, &self.cache_break_baseline);
            }
        }
        let prev_prefix = state.prev_prefix.take();
        if let Some(ts) = state.finish() {
            self.context_builder.set_epoch_start_ms(ts);
        }
        if let Some((prefix, ts)) = prev_prefix
            && let Ok(mut slot) = self.cache_prev_prefix.lock()
        {
            *slot = Some((prefix, ts));
        }
        let static_overhead = if has_boundary {
            self.static_overhead_tokens()
        } else {
            0
        };
        for page in TrajectoryPages::new(store.as_ref(), session, TrajectoryPosition::start()) {
            match page {
                Ok(page) => self.seed_usage_page(&page.events, static_overhead),
                Err(e) => {
                    tracing::warn!("session usage seed read of {session} stopped: {e}");
                    break;
                }
            }
        }
    }

    /// The static context cost outside the conversation: system prompt,
    /// tools, memory, skills, and configured instructions.
    pub(crate) fn static_overhead_tokens(&self) -> u32 {
        let parts = self.assembly_parts();
        self.context_builder
            .measure(&[], None, None, &parts.input())
            .measurement
            .retained_context_tokens()
    }

    /// Fold one page of a session's log into both tallies. Each accumulator is
    /// read under its own lock scope, never nested inside the other: the two
    /// are independent, and a reader of either holds only its own.
    fn seed_usage_page(&self, events: &[SessionLogEntry], static_overhead: u32) {
        match self.usage.lock() {
            Ok(mut g) => g.seed_from_events(events, static_overhead),
            // A poisoned lock means a panic in a writer; the tally stays at
            // zero, which is what a session with no readable turns reports.
            Err(_) => {
                tracing::warn!("usage accumulator lock poisoned; session totals start at zero")
            }
        }
        match self.observability.lock() {
            Ok(mut g) => g.seed_usage_from_events(events),
            Err(_) => {
                tracing::warn!("observability log lock poisoned; per-model totals start at zero")
            }
        }
    }

    /// A cheap point-in-time snapshot of the runner's live state for the host
    /// to render. Reads the breaker (when attached) and the shared usage
    /// accumulator; no await, no channel, safe to call on every dispatch.
    pub fn status_snapshot(&self) -> StatusSnapshot {
        let (breaker_state, breaker_reason, breaker_cool_down) = match &self.breaker {
            Some(b) => {
                // One atomic read: three separate calls could combine a fresh
                // state with a stale cause or a stale cool-down.
                let snapshot = b.snapshot();
                let state = breaker_label(snapshot.state);
                let reason = snapshot.trip_reason.map(|r| format!("{r}"));
                (Some(state), reason, snapshot.cool_down_remaining)
            }
            None => (None, None, None),
        };
        let (cumulative_usage, last_input_tokens, tools, occupancy) = match self.usage.lock() {
            Ok(g) => (
                g.cumulative(),
                g.last_input_tokens(),
                g.tool_counts(),
                g.occupancy(),
            ),
            // A poisoned lock means a panic during a run; report zeros rather
            // than propagate a second panic into the render path.
            Err(_) => (
                Usage::default(),
                0,
                ToolOutcomeCounts {
                    calls: 0,
                    ok: 0,
                    err: 0,
                    refused: 0,
                },
                None,
            ),
        };
        // Read the live model id + the window it resolves to, not the static
        // config/provider-caps values. A /model switch swaps active_model
        // (RwLock) and the next request resolves the new window; status must
        // reflect both so a post-switch /status does not show stale fields.
        let model = self.active_model();
        let resolved_caps = resolve_capabilities(
            &model,
            self.provider.model_capabilities(&model),
            self.catalog_resolver
                .as_deref()
                .and_then(|r| r.catalog_context_window(&model)),
        );
        let budget = budget(
            resolved_caps.context_window,
            resolved_caps.max_output_tokens,
            self.compaction_suppression(),
        );
        let context_budget_tokens = budget.tokens;
        let auto_compact_enabled = budget.auto_compact;
        StatusSnapshot {
            model,
            breaker_state,
            breaker_reason,
            breaker_cool_down,
            cumulative_usage,
            last_input_tokens,
            context_used_tokens: occupancy.map(|state| state.tokens),
            context_window: resolved_caps.context_window,
            context_budget_tokens,
            context_source: occupancy.map(|state| state.source),
            auto_compact_enabled,
            tool_calls: tools.calls,
            tool_success: tools.ok,
            tool_errors: tools.err,
            tool_refused: tools.refused,
        }
    }

    /// Advance the occupancy for one assembled request and return it. The
    /// measured value stays reported while the assembly estimate stays at or
    /// below it; an estimate above it is reported as estimated until the next
    /// provider measurement, and the result is written back so every reader
    /// sees one figure.
    pub(crate) fn record_assembled_occupancy(&self, estimated: u32) -> OccupancyState {
        match self.usage.lock() {
            Ok(mut g) => {
                let state = effective_occupancy(estimated, g.occupancy());
                g.set_occupancy(Some(state));
                state
            }
            Err(_) => {
                tracing::warn!("usage accumulator lock poisoned; occupancy stays an estimate");
                OccupancyState {
                    tokens: estimated,
                    source: OccupancySource::Estimated,
                }
            }
        }
    }

    /// Replace the current occupancy figure.
    pub(crate) fn set_occupancy(&self, state: OccupancyState) {
        if let Ok(mut g) = self.usage.lock() {
            g.set_occupancy(Some(state));
        }
    }

    /// Replace the pre-compaction measured high-water mark with the full
    /// post-compaction estimate: system prompt, tools, configured
    /// instructions, and the compacted tail selected through the new manifest.
    pub(crate) async fn reset_occupancy_after_compaction(
        &self,
        session: SessionId,
        manifest: &CheckpointManifest,
    ) {
        match self.store.current_view(session).await {
            Ok(view) => {
                let parts = self.assembly_parts();
                let assembled = self.context_builder.measure(
                    &view.events,
                    Some(manifest),
                    Some(self.store.backend()),
                    &parts.input(),
                );
                self.set_occupancy(OccupancyState {
                    tokens: assembled.measurement.token_count(),
                    source: OccupancySource::Estimated,
                });
            }
            Err(e) => {
                tracing::warn!("post-compaction occupancy measure failed: {e}");
            }
        }
    }

    /// Per-model token breakdown for the Usage sub-tab's "Usage by model"
    /// section. Sorted by input+output descending so the heaviest model
    /// leads. Returns an empty vec when the observability log is empty or the
    /// lock is poisoned; the render path then degrades to the flat cumulative
    /// tally. The server trims this to the protocol view (no USD, no capability
    /// fields) before sending.
    pub fn by_model_usage(&self) -> Vec<(String, ModelUsage)> {
        let Ok(ol) = self.observability.lock() else {
            return Vec::new();
        };
        let mut entries: Vec<(String, ModelUsage)> = ol.cost().by_model.into_iter().collect();
        entries.sort_by(|a, b| {
            (b.1.input_tokens + b.1.output_tokens).cmp(&(a.1.input_tokens + a.1.output_tokens))
        });
        entries
    }

    /// Reset the cumulative usage tally and the per-model table together. The
    /// host calls this on /clear so the figures reflect the new session only:
    /// the two are read side by side in one panel, so clearing one and not the
    /// other would leave that panel covering two spans.
    pub fn reset_usage(&self) {
        if let Ok(mut g) = self.usage.lock() {
            g.reset();
        }
        if let Ok(mut g) = self.observability.lock() {
            g.reset_usage();
        }
    }

    /// Drop the cached context measurement, so the figure a reader reports
    /// after a clear is absent rather than the size of a context that no longer
    /// exists. The next turn assembles one.
    pub fn reset_measurement(&self) {
        self.context_builder.clear_measurement();
    }

    /// The measurement of the most recent turn. None before this process has
    /// run one. Carries the sections the retention budget reads; the /context
    /// pane measures the session instead.
    pub fn last_measurement(&self) -> Option<ContextMeasurement> {
        self.context_builder.last_measurement()
    }

    /// Measure the session as the store holds it: the system prompt, the
    /// declared tools, the announced skills, the conversation selected through
    /// the session's latest checkpoint manifest, and what its tools and
    /// children cost. /context reads this, so a resumed session reports its
    /// history before a new message is sent and a live one reports the turns
    /// it has run.
    pub async fn session_measurement(
        &self,
        session: SessionId,
    ) -> Result<ContextMeasurement, RunError> {
        let view = self.store.current_view(session).await?;
        let parts = self.assembly_parts();
        let assembled = self.context_builder.measure(
            &view.events,
            view.manifest.as_ref(),
            Some(self.store.backend()),
            &parts.input(),
        );
        Ok(assembled.measurement)
    }
}

/// Map a breaker state to a render label, so the host receives a string and
/// never names the resilience enum.
pub(super) fn breaker_label(state: BreakerState) -> &'static str {
    match state {
        BreakerState::Closed => "Closed",
        BreakerState::Open => "Open",
        BreakerState::HalfOpen => "HalfOpen",
    }
}
