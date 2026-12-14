//! Hook-signal recording shared by the Runner's in-loop hook recorder and a
//! service-layer fire point. One recorder, two callers, no divergence.

use houyicoder_api::agent_event::{AgentEventHandlers, UserNoticeEvent};
use houyicoder_api::session::SessionLog;
use houyicoder_context::{HookVerdictKind, SessionEvent, SessionId};

use super::new_event;
use crate::agent::hook::{
    HookEvent, HookVerdict,
    codec::{
        HookOutcome, verdict_on_hook_error, wire_error_kind, wire_error_reason, wire_event_kind,
        wire_verdict_kind,
    },
};
use crate::agent::obs_wire::SharedObservability;

/// Emit a user-visible notice through the configured event handler.
pub(crate) fn emit_user_notice(events: &AgentEventHandlers, message: String) {
    events.emit_user_notice(UserNoticeEvent { message });
}

/// Record hook outcomes and emit user-visible notices for observable failures.
/// Audit persistence remains best-effort so it cannot abort the run.
pub(crate) async fn record_hook_signals(
    store: &dyn SessionLog,
    obs: &SharedObservability,
    events: &AgentEventHandlers,
    session: SessionId,
    event: HookEvent,
    tool_name: Option<&str>,
    outcomes: &[HookOutcome],
) {
    let wire_event = wire_event_kind(event);
    let (turn, call_in_turn) = match obs.lock() {
        Ok(ol) => ol.turn_coords(),
        Err(_) => (0, 0),
    };
    for o in outcomes {
        let (verdict_kind, reason, triggered, error_kind) = match &o.result {
            Ok(HookVerdict::Allow) => continue,
            Ok(HookVerdict::Trigger(ev)) => (
                HookVerdictKind::Trigger,
                String::new(),
                Some(wire_event_kind(*ev)),
                None,
            ),
            Ok(HookVerdict::Deny(r)) => (HookVerdictKind::Deny, r.clone(), None, None),
            Ok(HookVerdict::Feedback(r)) => (HookVerdictKind::Feedback, r.clone(), None, None),
            Ok(HookVerdict::Observe(r)) => {
                emit_user_notice(events, format!("hook {}: {r}", o.hook_name));
                (HookVerdictKind::Observe, r.clone(), None, None)
            }
            Ok(HookVerdict::Inject(r)) => (HookVerdictKind::Inject, r.clone(), None, None),
            Ok(HookVerdict::Ask(r)) => (HookVerdictKind::Ask, r.clone(), None, None),
            Err(e) => {
                emit_user_notice(
                    events,
                    format!("hook {} failed: {}", o.hook_name, wire_error_reason(e)),
                );
                (
                    wire_verdict_kind(&verdict_on_hook_error()),
                    wire_error_reason(e),
                    None,
                    Some(wire_error_kind(e)),
                )
            }
        };
        let signal = SessionEvent::HookSignal {
            event: wire_event,
            verdict: verdict_kind,
            error: error_kind,
            reason,
            hook_name: o.hook_name.clone(),
            tool_name: tool_name.map(str::to_string),
            triggered_event: triggered,
            turn: Some(turn),
            call_in_turn: Some(call_in_turn),
        };
        let _res = store.append(new_event(session, signal)).await;
    }
}
