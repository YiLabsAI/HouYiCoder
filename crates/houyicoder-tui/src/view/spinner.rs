//! Live activity spinner row: animated glyph, shimmer and tool-use breathing
//! on the active verb, stall-gradient warning, and static duration and token
//! counters.

use crate::state::App;
use crate::state::enums::LiveBlock;
use crate::view::ERROR_RED_RGB;
use houyicoder_platform::desktop::glyphs::detect_spinner_frames;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use std::f32::consts::TAU;
use std::time::Duration;
use std::time::Instant;

/// The spinner glyph for a point in time, rotating through the frames of the
/// detected glyph grade at 120 ms each. The grade decides the frame set: the
/// safe rotation is ASCII while the portable and rich rotations are symbol
/// sequences, all pinned to one display column by the glyph module's tests.
fn spinner_glyph(elapsed: Duration) -> &'static str {
    let frames = detect_spinner_frames();
    frames[((elapsed.as_millis() / 120) % frames.len() as u128) as usize]
}

/// Build the full spinner row text for one draw: animated glyph, live-phase
/// verb (Thinking while the reasoning block is the active stream — held for
/// a 2-second minimum so a brief burst does not flash and vanish; Working
/// otherwise, including when assistant text has taken over the stream), and
/// the width-gated suffix. The token count is a chars/4 estimate that lerps
/// toward the actual value ~25% of the gap per draw so the meter climbs
/// smoothly instead of jumping.
pub fn spinner_row_text(app: &App, elapsed: Duration, width: u16) -> String {
    let glyph = spinner_glyph(elapsed);
    let prog = app.run_progress();
    if let Some(compacting) = prog.and_then(|p| p.compacting) {
        return compacting_row(
            glyph,
            compacting.started_at.elapsed(),
            compacting.pre_tokens,
            width,
        );
    }
    let reasoning_active = prog.is_some_and(|p| p.live_block == LiveBlock::Thinking);
    let thinking_min_active = prog
        .and_then(|p| p.thinking_started_at)
        .is_some_and(|t| t.elapsed().as_secs() < 2);
    let verb = if reasoning_active || thinking_min_active {
        "Thinking"
    } else {
        "Working"
    };
    let live_chars = prog.map_or(0, |p| {
        p.live_assistant_text.streamed_chars()
            + p.live_reasoning_text.streamed_chars()
            + p.live_tool_input_chars
    });
    let actual_tok = (live_chars / 4) as u32;
    let displayed = app.ui.displayed_tokens.get();
    let tok = if actual_tok > displayed {
        displayed + (actual_tok - displayed).div_ceil(4)
    } else {
        actual_tok
    };
    app.ui.displayed_tokens.set(tok);
    format!(
        "{} {}… ({})",
        glyph,
        verb,
        spinner_suffix_gated(elapsed, tok, width)
    )
}

/// Stall threshold before the red fade-in begins (seconds without a delta).
///
/// The clock measures silence, and a healthy silence has two shapes: the
/// model thinking, and the wait for a reply to start arriving at all. A large
/// context spends several seconds before its first token, so a threshold tuned
/// to the gap between mid-reply deltas turns the row red during a wait that is
/// going exactly as expected. Fifteen seconds is longer than a slow first
/// token and short enough that a genuine hang is still visible.
const STALL_THRESHOLD_SECS: u64 = 15;

/// During reasoning (LiveBlock::Thinking) a slow token cadence is normal —
/// thinking tokens arrive sparsely, unlike the dense deltas of assistant
/// text. The stall gradient must not fire on healthy long thinking, or a
/// model that thinks for 30s reads as "stuck" and turns red. Raise the
/// threshold so reasoning stays calm; a genuine hang still trips the
/// gradient once it exceeds this longer window.
///
/// This stays above the text threshold on purpose. Reasoning is the mode where
/// silence is most expected, so a reasoning row that turned red sooner than a
/// text row would invert the one ordering the two thresholds exist to
/// express.
const STALL_THRESHOLD_REASONING_SECS: u64 = 25;

/// Duration of the red intensity fade-in after the stall threshold (seconds).
const STALL_FADE_SECS: u64 = 2;

/// Dim gray base color for the spinner glyph.
const DIM_GRAY: (u8, u8, u8) = (88, 88, 88);

/// Brighter gray the breathing pulse lerps toward at its peak.
const PULSE_GRAY: (u8, u8, u8) = (160, 160, 160);

/// Compute the stall intensity (0.0 = no stall, 1.0 = full red) from the
/// time since the last delta, against the given threshold. Returns 0.0
/// before the threshold, then ramps linearly to 1.0 over STALL_FADE_SECS
/// using fractional seconds so the fade is smooth, not stepped.
fn stall_intensity_with(last_delta_at: Option<Instant>, threshold_secs: u64) -> f32 {
    let Some(t) = last_delta_at else {
        return 0.0;
    };
    let elapsed = t.elapsed().as_secs_f32();
    let threshold = threshold_secs as f32;
    if elapsed < threshold {
        0.0
    } else {
        ((elapsed - threshold) / STALL_FADE_SECS as f32).min(1.0)
    }
}

/// Stall intensity for the default cadence. This covers both mid-reply gaps
/// and the wait for a reply to begin, so the threshold is set past a slow
/// first token rather than to the gap between deltas.
pub fn stall_intensity(last_delta_at: Option<Instant>) -> f32 {
    stall_intensity_with(last_delta_at, STALL_THRESHOLD_SECS)
}

/// Stall intensity during reasoning. Thinking tokens arrive sparsely, so a
/// slow cadence is healthy, not stuck — push the red gradient out to 10s so
/// long thinking stays calm. A true hang still trips once it exceeds this.
pub fn stall_intensity_reasoning(last_delta_at: Option<Instant>) -> f32 {
    stall_intensity_with(last_delta_at, STALL_THRESHOLD_REASONING_SECS)
}

/// Interpolate between two RGB colors by intensity (0.0 = a, 1.0 = b).
fn lerp_color(a: (u8, u8, u8), b: (u8, u8, u8), t: f32) -> Color {
    let r = a.0 as f32 + (b.0 as f32 - a.0 as f32) * t;
    let g = a.1 as f32 + (b.1 as f32 - a.1 as f32) * t;
    let bl = a.2 as f32 + (b.2 as f32 - a.2 as f32) * t;
    Color::Rgb(r as u8, g as u8, bl as u8)
}

/// Compute the breathing pulse opacity for the tool-use effect. Returns 0.0
/// when no tool is active; otherwise a sine wave oscillating between 0.0 and
/// 0.3 at ~0.8 Hz (a gentle breathing rhythm, not a strobe).
pub fn tool_pulse_opacity(elapsed: Duration, tool_active: bool) -> f32 {
    if !tool_active {
        return 0.0;
    }
    let ms = elapsed.as_millis() as f32;
    let phase = (ms / 1250.0) * TAU;
    (phase.sin() * 0.5 + 0.5) * 0.3
}

/// Format the spinner suffix with progressive width gating. On narrow
/// terminals the token count is dropped first, then the duration. The width
/// parameter is the available terminal width for the spinner row.
pub fn spinner_suffix_gated(elapsed: Duration, tokens: u32, width: u16) -> String {
    let secs = elapsed.as_secs();
    let dur = if secs >= 60 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{}s", secs)
    };
    let tok = if tokens >= 1000 {
        format!("↓ {:.1}k tokens", tokens as f64 / 1000.0)
    } else {
        format!("↓ {} tokens", tokens)
    };
    // Width budget: the glyph + space + verb + ellipsis + parens take ~15
    // chars. The suffix components are: "8s · ↓ 42 tokens" (~18 chars).
    // Below 30 cols: drop tokens. Below 20 cols: drop duration too.
    if width < 20 {
        String::new()
    } else if width < 30 {
        dur
    } else {
        format!("{dur} · {tok}")
    }
}

/// Format the spinner suffix: duration (8m 14s / 14s) + ↓ N tokens (k-suffix
/// for thousands). A down-arrow token meter. Token count is
/// a live chars/4 estimate; authoritative usage lands on Done.
pub fn spinner_suffix(elapsed: Duration, tokens: u32) -> String {
    spinner_suffix_gated(elapsed, tokens, 80)
}

/// Format the compacting suffix: the pre-compaction token count, plus the
/// compaction's own elapsed duration once it has run a full second, without
/// the down-arrow meter. The arrow marks live output being produced;
/// compaction produces none, and the count names the transcript being folded,
/// so the row reads as work rather than a frozen stream. Width gating mirrors
/// the live suffix: drop the count first, then the duration, on a narrow row.
fn compacting_suffix_gated(elapsed: Duration, tokens: u64, width: u16) -> String {
    let secs = elapsed.as_secs();
    let dur = (secs >= 1).then(|| {
        if secs >= 60 {
            format!("{}m {}s", secs / 60, secs % 60)
        } else {
            format!("{secs}s")
        }
    });
    let tok = if tokens >= 1000 {
        format!("{:.1}k tokens", tokens as f64 / 1000.0)
    } else {
        format!("{} tokens", tokens)
    };
    if width < 20 {
        String::new()
    } else if width < 30 {
        dur.unwrap_or_default()
    } else {
        match dur {
            Some(dur) => format!("{dur} · {tok}"),
            None => tok,
        }
    }
}

/// Build the compacting spinner row: the glyph and a Compacting verb with the
/// pre-compaction token count. Empty parentheses are omitted when width
/// gating drops the suffix. Split from the render path so the wording is
/// testable without a running session.
fn compacting_row(glyph: &str, elapsed: Duration, pre_tokens: u64, width: u16) -> String {
    let suffix = compacting_suffix_gated(elapsed, pre_tokens, width);
    if suffix.is_empty() {
        format!("{glyph} Compacting…")
    } else {
        format!("{glyph} Compacting… ({suffix})")
    }
}

/// Shimmer + stall-gradient spinner row. A bright window slides across the
/// verb; the glyph color interpolates from dim gray to error red based on the
/// stall intensity (0.0 to 1.0). When a tool is active, the verb and suffix
/// breathe: their color lerps between dim and a brighter gray on a sine wave.
pub fn spinner_line(
    row: &str,
    elapsed: Duration,
    intensity: f32,
    tool_active: bool,
) -> Line<'static> {
    let dim = Style::new().fg(Color::DarkGray);
    // Glyph base is always the Rgb dim gray so the stall gradient starts from
    // the exact color it lerps from (no ANSI-to-Rgb jump at intensity > 0).
    let glyph_style = Style::new().fg(lerp_color(DIM_GRAY, ERROR_RED_RGB, intensity));
    let bright = Style::new().fg(Color::Cyan);
    // Row shape: "{glyph} {verb}… ({suffix})". Pull the verb out for shimmer.
    let mut chars = row.char_indices();
    let Some((_, glyph)) = chars.next() else {
        return Line::from(Span::styled(row.to_string(), dim));
    };
    let after_glyph = &row[glyph.len_utf8()..];
    let glyph_text = if row.contains("compact: compacting...") {
        spinner_glyph(elapsed).to_string()
    } else {
        glyph.to_string()
    };
    let after_glyph_trim = after_glyph.trim_start();
    let (verb, tail) = match after_glyph_trim.find('…') {
        Some(i) => (&after_glyph_trim[..i], &after_glyph_trim[i..]),
        None => (after_glyph_trim, ""),
    };
    let mut spans: Vec<Span<'static>> = vec![Span::styled(glyph_text, glyph_style)];
    if verb.is_empty() {
        spans.push(Span::styled(tail.to_string(), dim));
        return Line::from(spans);
    }
    spans.push(Span::raw(" ".to_string()));
    // Stall overrides shimmer: when the stream is stalled, both the glyph and
    // the verb fade toward error red without a competing highlight sweep.
    if intensity > 0.0 {
        spans.push(Span::styled(verb.to_string(), glyph_style));
        spans.push(Span::styled(tail.to_string(), dim));
        return Line::from(spans);
    }
    // Tool-use breathing pulse: while a tool runs, the whole verb breathes as
    // one word between dim and brighter gray without a sliding shimmer window.
    // The branch keys on the tool being active rather than on the pulse value:
    // the pulse is a floating-point expression, and gating on it makes the
    // choice of branch depend on whether a sine happens to round to zero. The
    // state the row means to express is "a tool is running", so that is what
    // it tests.
    if tool_active {
        let pulse = tool_pulse_opacity(elapsed, tool_active);
        let body_style = Style::new().fg(lerp_color(DIM_GRAY, PULSE_GRAY, pulse / 0.3));
        spans.push(Span::styled(verb.to_string(), body_style));
        spans.push(Span::styled(tail.to_string(), dim));
        return Line::from(spans);
    }
    // Streaming shimmer: a 3-char highlight sweeps across the verb, followed
    // by a calm pause before the next sweep.
    let vchars: Vec<char> = verb.chars().collect();
    let n = vchars.len();
    let pos = (elapsed.as_millis() / 100) as usize % (n + 12);
    let s_start = pos.min(n);
    let s_end = (s_start + 3).min(n);
    let before: String = vchars[..s_start].iter().collect();
    let mid: String = vchars[s_start..s_end].iter().collect();
    let after: String = vchars[s_end..].iter().collect();
    if !before.is_empty() {
        spans.push(Span::styled(before, dim));
    }
    if !mid.is_empty() {
        spans.push(Span::styled(mid, bright));
    }
    if !after.is_empty() {
        spans.push(Span::styled(after, dim));
    }
    // The elapsed time and token count stay static. They are read every
    // frame, and a figure that breathes with the verb is harder to read the
    // moment the user actually wants it.
    spans.push(Span::styled(tail.to_string(), dim));
    Line::from(spans)
}

#[cfg(test)]
mod tests;
