//! Level 2 of the trajectory pane: the whole body of one record.
//!
//! The record is chosen a level up, so the keys here move the view over one
//! record's body rather than a cursor. Everything a Level 1 row could only
//! preview — the full model id, the measured split, the thinking, the tool
//! input and output — is read here.

use super::detail::{draw_drill_gone, outcome_color};
use super::filter::visible_indices;
use super::*;
use crate::redaction::redact;

/// Level 2: the full detail of the record selected at Level 1. The record is
/// chosen a level up, so the keys here move the view over one record's whole
/// body rather than a cursor: the full thinking text, tool input, and tool
/// output, wrapped to the pane instead of cut off at its right edge.
#[cfg(test)]
pub(super) fn draw_event_detail(
    turn: &TrajectoryTurn,
    detail: &TrajectoryDetailView,
    cursor: usize,
    area: Rect,
    offset: usize,
) -> PaneSections {
    let (header, body, footer, window) = draw_event_detail_resolved(
        &TrajectoryPaneState::default(),
        turn,
        detail,
        cursor,
        RecordBodyRead::Unavailable,
        area,
        offset,
    );
    (header, body.to_vec(), footer, window)
}

/// Level 2 for the record the level-1 cursor opened, reading its full body
/// from the log when the turn's detail deferred it.
pub(super) fn draw_record_level(
    app: &App,
    area: Rect,
    active_log: Option<&Arc<dyn TrajectoryLog>>,
    drill: Option<&TrajectoryDrill>,
    turn: Option<&TrajectoryTurn>,
    detail: &TrajectoryDetailView,
    cursor: usize,
) -> SharedSections {
    let Some(turn) = turn else {
        return shared(draw_drill_gone());
    };
    let orig_idx = app.ui.panes.trajectory.detail_record().unwrap_or(cursor);
    let fetched = drill.and_then(|d| {
        let ev = detail.records.get(orig_idx)?;
        if !ev.body_deferred {
            return None;
        }
        let log = active_log?;
        log.request_record(&d.key, orig_idx);
        Some(log.record(&d.key, orig_idx))
    });
    draw_event_detail_resolved(
        &app.ui.panes.trajectory,
        turn,
        detail,
        orig_idx,
        fetched.unwrap_or(RecordBodyRead::Unavailable),
        area,
        app.ui.panes.trajectory.detail_offset(),
    )
}

/// Level 2 with an optional lazily fetched full record when the level-1 turn
/// deferred heavy payloads.
pub(super) fn draw_event_detail_resolved(
    pane: &TrajectoryPaneState,
    _turn: &TrajectoryTurn,
    detail: &TrajectoryDetailView,
    cursor: usize,
    fetched: RecordBodyRead,
    area: Rect,
    offset: usize,
) -> SharedSections {
    // The body belongs to the reader, so it is drawn from the offset the pane
    // holds: a redraw that arrives while they read must not take the view back
    // to the top.
    let window = BodyScroll::Offset(offset);
    let mut header = Vec::new();
    match detail.state {
        TrajectoryDetailState::Loading => {
            return shared(record_read_status(
                "  reading this turn's records...",
                Color::DarkGray,
                window,
            ));
        }
        TrajectoryDetailState::Failed => {
            return shared(record_read_status(
                "  could not read this turn's records",
                Color::Red,
                window,
            ));
        }
        TrajectoryDetailState::Stale | TrajectoryDetailState::Unavailable => {
            return shared(draw_drill_gone());
        }
        TrajectoryDetailState::Ready => {}
    }
    let idx = cursor.min(detail.records.len().saturating_sub(1));
    let Some(summary_ev) = detail.records.get(idx) else {
        return (header, Arc::default(), vec![], window);
    };
    if summary_ev.body_deferred && matches!(fetched, RecordBodyRead::Pending) {
        return shared(record_read_status(
            "  reading this record...",
            Color::DarkGray,
            window,
        ));
    }
    let ev = match &fetched {
        RecordBodyRead::Ready(record) => record,
        _ => summary_ev,
    };
    // The detail names the model by the same real id the rows above use, with
    // only a gateway route dropped.
    let name = if ev.kind == TrajectoryRecordKind::Model {
        format!(" {}", display_model_id(ev.name.as_deref().unwrap_or("")))
    } else {
        ev.name
            .as_deref()
            .map(|n| format!(" {n}"))
            .unwrap_or_default()
    };
    // The model-call ordinal belongs to the record's own identity, so it is
    // stated here rather than competing with the row's reading order.
    let model_calls: Vec<usize> = detail
        .records
        .iter()
        .enumerate()
        .filter(|(_, r)| r.kind == TrajectoryRecordKind::Model)
        .map(|(i, _)| i)
        .collect();
    let call_of = model_calls.iter().position(|i| *i == idx).map(|p| p + 1);
    header.push(detail_header_line(
        ev,
        name.trim_start(),
        idx,
        detail,
        call_of,
        model_calls.len(),
        area.width,
    ));
    if summary_ev.body_deferred && matches!(fetched, RecordBodyRead::Unavailable) {
        header.push(line(vec![sp(
            "  full record body unavailable",
            Color::Yellow,
        )]));
    }
    // The four stages stay fixed above the body: they answer at a glance which
    // of capture, save, model view, and read lost the output, and a reader
    // scrolling the output must not have to come back for them.
    if let Some(stages) = storage_stages(ev, area.width) {
        header.push(stages);
    }
    header.push(blank());
    let body = pane.record_body(ev, area.width, || event_body(ev, area.width));
    let visible_count = visible_indices(&detail.records, pane.record_filter()).len();
    let mut hints = vec![(KeyLabel::UpDown, ActionLabel::Scroll)];
    if visible_count > 1 {
        hints.push((KeyLabel::LeftRight, ActionLabel::PrevNext));
    }
    hints.push((KeyLabel::Esc, ActionLabel::Back));
    let footer = vec![blank(), key_hint(&hints)];
    (header, body, footer, window)
}

/// The columns the level-two header keeps free for its summary before the
/// record's name may take any of them.
const MIN_SUMMARY_ROOM: usize = 8;

/// The level-two header line: the record's identity, its summary fitted to
/// what the fixed parts leave on this width, its measured span, its outcome
/// word when it did not finish cleanly, and its place among the turn's records.
fn detail_header_line(
    ev: &TrajectoryRecord,
    name: &str,
    idx: usize,
    detail: &TrajectoryDetailView,
    call_of: Option<usize>,
    model_total: usize,
    width: u16,
) -> Line<'static> {
    let duration_label = record_duration_label(ev);
    let duration_text = if duration_label.is_empty() {
        String::new()
    } else {
        format!("  {duration_label}")
    };
    // Every non-Ok outcome keeps a leading space before its word so it never
    // touches the text before it. A clean record carries nothing, keeping the
    // routine header quiet.
    let status_text = ev
        .outcome
        .status_label()
        .map(|label| format!(" {label}"))
        .unwrap_or_default();
    let record_full = format!("  · Record {} of {}", idx + 1, detail.records.len());
    let record_short = format!("  · {}/{}", idx + 1, detail.records.len());
    let model_full = call_of.map(|n| {
        // A detail read can stop at a byte budget, so the loaded records may be
        // the turn's beginning. The total is then a floor, not the count.
        let total = if detail.truncated {
            format!("{model_total}+")
        } else {
            model_total.to_string()
        };
        format!(" · model call {n} of {total}")
    });
    let label = ev.kind.label();
    let target = width as usize;
    // A zero width is the unconstrained test area, which keeps the full name
    // and the historical summary budget.
    let (kind_text, summary_room, record_text, model_text) = if width == 0 {
        let kind_text = if name.is_empty() {
            format!(" {label} ")
        } else {
            format!(" {label} {name} ")
        };
        (kind_text, 48, record_full, model_full)
    } else {
        let base_kind_w = UnicodeWidthStr::width(label) + 2;
        let fixed_base = UnicodeWidthStr::width(duration_text.as_str())
            + UnicodeWidthStr::width(status_text.as_str());
        let full_suffix = fixed_base
            + UnicodeWidthStr::width(record_full.as_str())
            + model_full
                .as_deref()
                .map(UnicodeWidthStr::width)
                .unwrap_or(0);
        let (record_text, model_text) = if base_kind_w + full_suffix + MIN_SUMMARY_ROOM > target {
            let full_record_suffix = fixed_base + UnicodeWidthStr::width(record_full.as_str());
            if base_kind_w + full_record_suffix + MIN_SUMMARY_ROOM > target {
                (record_short, None)
            } else {
                (record_full, None)
            }
        } else {
            (record_full, model_full)
        };
        let suffix_w = fixed_base
            + UnicodeWidthStr::width(record_text.as_str())
            + model_text
                .as_deref()
                .map(UnicodeWidthStr::width)
                .unwrap_or(0);
        let name_room = target.saturating_sub(base_kind_w + suffix_w + MIN_SUMMARY_ROOM + 1);
        let kind_text = if name.is_empty() || name_room == 0 {
            format!(" {label} ")
        } else {
            format!(" {label} {} ", truncate_width(name, name_room))
        };
        let fixed_w = UnicodeWidthStr::width(kind_text.as_str()) + suffix_w;
        let summary_room = target.saturating_sub(fixed_w);
        (kind_text, summary_room, record_text, model_text)
    };
    let mut ev_head = vec![
        sp(kind_text, Color::Cyan),
        sp(truncate_width(&ev.summary, summary_room), Color::White),
    ];
    if !duration_text.is_empty() {
        ev_head.push(sp(duration_text, Color::Gray));
    }
    if !status_text.is_empty() {
        ev_head.push(sp(status_text, outcome_color(ev.outcome)));
    }
    ev_head.push(sp(record_text, Color::DarkGray));
    if let Some(model_text) = model_text {
        ev_head.push(sp(model_text, Color::DarkGray));
    }
    if width > 0 {
        ev_head = truncate_spans(ev_head, target);
    }
    line(ev_head)
}

fn record_read_status(message: &'static str, color: Color, window: BodyScroll) -> PaneSections {
    (
        vec![],
        vec![line(vec![sp(message, color)])],
        vec![blank(), key_hint(&[(KeyLabel::Esc, ActionLabel::Back)])],
        window,
    )
}

/// The body of one record: what it acted on, what it measured, and the prose it
/// produced, each as its own block.
///
/// Every field the record carries is rendered by presence rather than through a
/// table naming the fields of each record type: such a table would hide a fold
/// that emits fewer fields than the pane reads, leaving a record that could be
/// drilled into showing an empty body. Secrets are redacted here because the
/// pane is read by a person — over a screen share, in a recording, in
/// scrollback — while the log keeps its full fidelity.
///
/// What the record acted on comes first, then its measurements, then the long
/// prose: a hundred-line body ahead of the latency and the usage would push
/// them off the pane, and the reader would scroll past the text to reach the
/// numbers the text is read for.
fn event_body(ev: &TrajectoryRecord, width: u16) -> Vec<Line<'static>> {
    let mut body = Vec::new();
    // Wrap a field to the pane so a logical line wider than it is read in full
    // instead of being cut off at the right edge, and indent the rows it wraps
    // into under the value column, so a second row does not read as another
    // field.
    let push_field = |body: &mut Vec<Line<'static>>, label: &str, text: &str, color: Color| {
        let prefix = format!(" {label}: ");
        let indent = " ".repeat(UnicodeWidthStr::width(prefix.as_str()));
        let avail = (width as usize).saturating_sub(indent.len());
        let mut first = true;
        for logical in text.split('\n') {
            for row in wrap_line(logical, avail) {
                let lead = if first {
                    prefix.clone()
                } else {
                    indent.clone()
                };
                body.push(line(vec![sp(lead, Color::DarkGray), sp(row, color)]));
                first = false;
            }
        }
    };
    let (input_label, output_label) = match ev.kind {
        TrajectoryRecordKind::Memory => ("keys", "content"),
        TrajectoryRecordKind::Cache => ("tokens", "effect"),
        _ => ("input", "output"),
    };
    if let Some(prior) = &ev.model_switch_from {
        push_field(&mut body, "switched from", prior, Color::Gray);
        body.push(blank());
    }
    if ev.kind == TrajectoryRecordKind::Cache
        && let Some(cause) = &ev.name
    {
        push_field(&mut body, "cause", cause, Color::Cyan);
        body.push(blank());
    }
    if let Some(input) = &ev.input {
        push_field(&mut body, input_label, &redact(input), Color::Gray);
        body.push(blank());
    }
    let before_facts = body.len();
    push_storage(&mut body, ev, &push_field);
    push_model_facts(&mut body, ev, &push_field);
    // A record whose log carries no measurement is not left with a blank where
    // facts would have been.
    if body.len() > before_facts {
        body.push(blank());
    }
    if let Some(thinking) = &ev.thinking {
        push_field(&mut body, "thinking", &redact(thinking), Color::Gray);
        body.push(blank());
    }
    if let Some(output) = &ev.output {
        push_field(
            &mut body,
            output_label,
            &redact(output),
            outcome_color(ev.outcome),
        );
        body.push(blank());
    }
    body
}

/// The four stages one stored result passes through, drawn as one fixed header
/// line: what the host captured, whether it was saved, how the model view
/// carried it, and who read it back.
///
/// A stage the log has no evidence for reads unknown rather than being left
/// out, so a gap stays visible instead of the line merely getting shorter. The
/// assembly named here is the durable record of the request that carried that
/// view; nothing durable states what a request still running is assembling, and
/// the two must not be read as one.
fn storage_stages(ev: &TrajectoryRecord, width: u16) -> Option<Line<'static>> {
    let stored = ev.storage.as_ref()?;
    if !stored.has_capture_evidence() {
        return None;
    }
    let captured = match stored.raw_bytes {
        Some(raw) => format!("captured {}", format_byte_size(raw)),
        None => "captured unknown".to_string(),
    };
    let saved = if stored.save_failed {
        "save failed".to_string()
    } else if let Some(stop) = &stored.stopped {
        format!("saved, stopped at {stop}")
    } else if stored.raw_bytes.is_some() {
        "saved".to_string()
    } else {
        "save unknown".to_string()
    };
    let view = match stored.block.as_ref() {
        Some(block) => {
            let mut text = format!("{} {}", block.short(), format_byte_size(block.bytes));
            if let Some(form) = stored.form {
                text.push(' ');
                text.push_str(form.label());
            }
            if let Some(id) = stored.assembly_id {
                text.push_str(&format!(" in assembly {id}"));
            }
            // A zero timestamp is not a time the log ever wrote: it reads as
            // no recorded moment, the same as an absent one.
            if let Some(at) = stored.assembly_at_ms.filter(|at| *at > 0) {
                let when = relative_time(now_epoch_secs(), at / 1000);
                text.push_str(&format!(", {when}"));
            }
            text
        }
        None => "unknown".to_string(),
    };
    let text = format!(
        " {captured} → {saved} → model view {view} → read {}",
        read_count(stored)
    );
    let label = " storage: ";
    let room = (width as usize).saturating_sub(UnicodeWidthStr::width(label));
    Some(line(vec![
        sp(label, Color::DarkGray),
        sp(truncate_width(&text, room), Color::Cyan),
    ]))
}

/// How many reads this turn recorded of a result, split by who made them. A
/// reader this build does not know is counted in neither, so it is named on
/// its own rather than folded into model or UI.
fn read_count(stored: &StorageFact) -> String {
    if stored.reads.is_empty() {
        return "none this turn".to_string();
    }
    let model = stored
        .reads
        .iter()
        .filter(|read| read.actor == ReadActor::Model)
        .count();
    let ui = stored
        .reads
        .iter()
        .filter(|read| read.actor == ReadActor::Ui)
        .count();
    let unknown = stored.reads.len() - model - ui;
    let mut text = format!("{} (model {model}, UI {ui}", stored.reads.len());
    if unknown > 0 {
        text.push_str(&format!(", unknown {unknown}"));
    }
    text.push(')');
    text
}

/// The storage field of a stored result, or the facts of a read row. A part
/// the log does not record stays absent rather than printing a zero.
fn push_storage(
    body: &mut Vec<Line<'static>>,
    ev: &TrajectoryRecord,
    push_field: &impl Fn(&mut Vec<Line<'static>>, &str, &str, Color),
) {
    let Some(stored) = ev.storage.as_ref().filter(|stored| !stored.is_empty()) else {
        return;
    };
    // A read row accounts for its own read; the capture stages belong to the
    // result it addressed.
    if ev.kind == TrajectoryRecordKind::Storage {
        let text = stored
            .reads
            .first()
            .map(read_facts)
            .unwrap_or_else(|| "no read recorded".to_string());
        push_field(body, "read", &text, Color::Cyan);
        return;
    }
    let mut parts = Vec::new();
    match stored.block.as_ref() {
        Some(block) => parts.push(format!(
            "CAS block {} ({})",
            block.short(),
            format_byte_size(block.bytes)
        )),
        None => parts.push("no model-view block".to_string()),
    }
    if let Some(raw) = stored.raw_bytes {
        parts.push(format!("{} raw", format_byte_size(raw)));
    }
    if let Some(form) = stored.form {
        parts.push(format!("tier: {}", form.label()));
    }
    if stored.save_failed {
        parts.push("raw output not kept".to_string());
    }
    if let Some(stop) = &stored.stopped {
        parts.push(format!("stopped: {stop}"));
    }
    push_field(body, "storage", &parts.join(" · "), Color::Cyan);
}

/// One read as the fields the log recorded it with.
fn read_facts(read: &StorageRead) -> String {
    let mut parts = vec![read.result_id.clone()];
    if let Some(block) = &read.block {
        parts.push(format!("CAS {}", short_address(block)));
    }
    parts.push(format!("by {}", read.actor.label()));
    match read.outcome {
        ReadOutcome::Failed => parts.push("failed".to_string()),
        ReadOutcome::Unknown => parts.push("outcome unknown".to_string()),
        ReadOutcome::Read if read.start > 0 => parts.push(format!(
            "{} from byte {}",
            format_byte_size(read.bytes),
            read.start
        )),
        ReadOutcome::Read => parts.push(format_byte_size(read.bytes)),
    }
    parts.join(" · ")
}

/// The latency split, provider usage, and retry count of a model call or
/// delegated child. Each part is rendered only when the log recorded it: an
/// unmeasured value stays absent rather than appearing as a zero.
fn push_model_facts(
    body: &mut Vec<Line<'static>>,
    ev: &TrajectoryRecord,
    push_field: &impl Fn(&mut Vec<Line<'static>>, &str, &str, Color),
) {
    if let Some(timing) = &ev.timing {
        // Every span here reads the way the session header and the Level 1 rows
        // read one: the same span shown twice must not read as two numbers.
        let mut parts = vec![format!("total {}", format_span_ms(timing.total_ms))];
        if let Some(ttft) = timing.ttft_ms {
            parts.push(format!("TTFT {}", format_span_ms(ttft)));
        }
        if let Some(decode) = timing.decode_ms {
            parts.push(format!("decode {}", format_span_ms(decode)));
        }
        // The split the provider's own blocks measured. A span the stream never
        // closed stays absent rather than reading as no time.
        if let Some(thinking) = timing.reasoning_ms {
            parts.push(format!("thinking {}", format_span_ms(thinking)));
        }
        if let Some(response) = timing.response_ms {
            parts.push(format!("generating {}", format_span_ms(response)));
        }
        push_field(body, "timing", &parts.join(" · "), Color::Gray);
        // The rate the call decoded at, from its own output and decode span.
        if let (Some(decode_ms), Some(out)) =
            (timing.decode_ms, ev.usage.as_ref().and_then(|u| u.output))
            && decode_ms > 0
            && out > 0
        {
            push_field(
                body,
                "speed",
                &format!("{:.1} tok/s", out as f64 / (decode_ms as f64 / 1000.0)),
                Color::Gray,
            );
        }
    }
    if let Some(usage) = &ev.usage {
        // A breakdown count the call's endpoint did not report and the log left
        // at zero is unknown rather than a measured zero, so it stays off the
        // line.
        let thinking = usage.reasoning.filter(|r| *r > 0);
        let output = usage.output.filter(|v| *v > 0).map(|v| match thinking {
            Some(share) => format!("output {v} (thinking {share})"),
            None => format!("output {v}"),
        });
        let parts: Vec<String> = [
            usage
                .input
                .filter(|v| count_visible(*v, usage.provenance.input_reported))
                .map(|v| format!("input {v}")),
            usage
                .cache_read
                .filter(|v| count_visible(*v, usage.provenance.cache_read_reported))
                .map(|v| match usage.input.filter(|input| *input > 0) {
                    // The share is what a reader compares across calls; the
                    // raw count alone does not say whether the prefix held.
                    Some(input) => {
                        format!("cache read {v} ({:.1}%)", (v as f64 / input as f64) * 100.0)
                    }
                    None => format!("cache read {v}"),
                }),
            usage
                .cache_write
                .filter(|v| count_visible(*v, usage.provenance.cache_write_reported))
                .map(|v| format!("cache write {v}")),
            // The output total carries no report flag on the durable record, so
            // a zero cannot be told from an omitted count: it stays off the
            // line, while a count above zero stands on its own as a floor.
            // Thinking tokens are a component of that total, so their share
            // rides on the same line rather than reading as a second count.
            output.or_else(|| thinking.map(|share| format!("thinking {share}"))),
        ]
        .into_iter()
        .flatten()
        .collect();
        if !parts.is_empty() {
            push_field(body, "tokens", &parts.join(" · "), Color::Gray);
        }
    }
    if ev.retries > 0 {
        push_field(
            body,
            "retries",
            &format!("{} length recovery", ev.retries),
            Color::Gray,
        );
    }
}
