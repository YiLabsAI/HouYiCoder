#!/usr/bin/env python3
"""Report cache, cost, latency, reuse, and health metrics from session logs.

Reads JSONL session logs and prints five groups measured from the durable
events: prompt-cache stability and misses, effective input cost, request
transport and latency buckets, folded-payload reuse and recalls, and task
health guardrails. With no path, the most recently modified log under
~/.houyicoder/sessions is used.
"""

from __future__ import annotations

import argparse
import glob
import json
import math
import os
import sys
from collections import Counter, defaultdict
from dataclasses import dataclass
from typing import Any, Iterable

CACHE_PCT_DIVISOR = 10
MIN_MISS_TOKENS = 4096
RECALL_WINDOW_STEPS = 10
TOKENS_100K = 100_000
TOKENS_220K = 220_000

# Relative per-token rates: (uncached input, cache read, output). A model
# family absent from the table uses the default, so every log yields a
# comparable ratio. Absolute dollars are out of scope; the ratio is the metric.
DEFAULT_RATES = (1.0, 0.1, 3.0)
MODEL_RATES = {
    "flash": (1.0, 0.1, 3.0),
    "pro": (1.0, 0.1, 5.0),
    "opus": (1.0, 0.1, 5.0),
}

MISS_SOURCES = (
    "new_append",
    "active_fold",
    "secondary_invalidation",
    "compaction_summary",
    "compaction_first_call",
    "idle_expired",
    "prefix_changed",
    "unknown_cause",
)

# Misses bought deliberately to keep the working band light. Every other
# source is a defect or external loss and counts as an avoidable miss.
POLICY_MISS_SOURCES = (
    "active_fold",
    "secondary_invalidation",
    "compaction_summary",
    "compaction_first_call",
)

PREFIX_CHANGE_CAUSES = {
    "model-switch",
    "tools-changed",
    "retention-demoted",
    "turn-reasoning-strip",
    "system-static-changed",
    "system-active-rules-changed",
    "system-memory-index-changed",
    "system-project-context-changed",
    "system-agent-directory-changed",
    "system-mcp-instructions-changed",
    "system-date-changed",
    "system-prompt-changed",
}

# A break on the step right after one of these is a secondary invalidation of
# the same prefix, not a fresh independent cause.
ACTIVE_BREAK_CAUSES = {"payload-fold", "ttl-expired"}
SECONDARY_BREAK_CAUSES = {None, "payload-fold", "retention-demoted", "turn-reasoning-strip", "unknown"}


def load_events(path: str) -> list[dict[str, Any]]:
    events: list[dict[str, Any]] = []
    with open(path, encoding="utf-8") as handle:
        for line in handle:
            line = line.strip()
            if not line:
                continue
            try:
                record = json.loads(line)
            except json.JSONDecodeError:
                continue
            event = record.get("event", record)
            if not isinstance(event, dict):
                continue
            event = dict(event)
            if event.get("_ts") is None:
                event["_ts"] = record.get("ts")
            events.append(event)
    return events


def percentile(values: list[float], pct: float) -> float | None:
    if not values:
        return None
    ordered = sorted(values)
    index = max(0, math.ceil(pct / 100.0 * len(ordered)) - 1)
    return ordered[min(index, len(ordered) - 1)]


def mean(values: list[float]) -> float | None:
    return sum(values) / len(values) if values else None


def format_ratio(ratio: float | None) -> str:
    return "n/a" if ratio is None else f"{ratio * 100.0:.2f}%"


def format_number(value: float | None, digits: int = 1) -> str:
    return "n/a" if value is None else f"{value:.{digits}f}"


def model_rates(model: str) -> tuple[float, float, float]:
    lowered = model.lower()
    for key, rate in MODEL_RATES.items():
        if key in lowered:
            return rate
    return DEFAULT_RATES


def event_timestamp(event: dict[str, Any]) -> Any:
    timestamp = event.get("_ts")
    return timestamp if timestamp is not None else event.get("ts")


@dataclass
class UsageStep:
    index: int
    event: dict[str, Any]
    cache_read: int
    input: int
    turn: int = 0
    cause: str | None = None
    after_compaction: bool = False


def is_main_usage(event: dict[str, Any]) -> bool:
    return (
        event.get("type") == "TurnUsage"
        and not event.get("recovery")
        and not event.get("compaction")
    )


def collect_steps(events: list[dict[str, Any]]) -> list[UsageStep]:
    """Main-loop usage steps in order, with cause and compaction placement.

    A CacheBreak is appended right after the call that re-prefilled, so its
    cause is attached to the step recorded by the immediately preceding
    TurnUsage, even when that call itself was skipped (recovery or
    compaction). The first step after a compaction boundary is tagged so a
    miss with no cause field is classified into the compaction bucket.
    """
    steps: list[UsageStep] = []
    last_recorded: UsageStep | None = None
    awaiting_first = False
    turns = TurnTracker()
    for index, event in enumerate(events):
        turn = turns.advance(event)
        kind = event.get("type")
        if kind == "CompactionBoundary":
            awaiting_first = True
            last_recorded = None
        elif kind == "TurnUsage":
            if is_main_usage(event):
                step = UsageStep(
                    index=index,
                    event=event,
                    input=int(event.get("input_tokens", 0)),
                    cache_read=int(event.get("cache_read_input_tokens", 0)),
                    turn=turn,
                    after_compaction=awaiting_first,
                )
                steps.append(step)
                last_recorded = step
                awaiting_first = False
            else:
                last_recorded = None
        elif kind == "CacheBreak":
            if last_recorded is not None and last_recorded.cause is None:
                last_recorded.cause = str(event.get("cause", "unknown"))
    return steps


def classify_miss(step: UsageStep, cause: str | None, prev_active_break: bool) -> str:
    """Name the source of a miss.

    A break on the step immediately after an active fold or an idle expiry is
    a secondary invalidation: the cache was just rewritten, and the next call
    still missed because retention dropped or the rewrite repeated. The check
    runs before the prefix-change table so a retention-demoted break right
    after an active fold is attributed to the fold, not to an outside change.
    """
    if cause is None and step.after_compaction:
        return "compaction_first_call"
    if prev_active_break and cause in SECONDARY_BREAK_CAUSES:
        return "secondary_invalidation"
    if cause is None:
        return "new_append"
    if cause == "payload-fold":
        return "active_fold"
    if cause == "ttl-expired":
        return "idle_expired"
    if cause == "compact":
        return "compaction_first_call"
    if cause in PREFIX_CHANGE_CAUSES:
        return "prefix_changed"
    return "unknown_cause"


def resumed_step_indices(
    steps: list[UsageStep], events: list[dict[str, Any]]
) -> set[int]:
    """Main-loop steps that open a resumed run in a child session.

    A RunCompleted between two main-loop steps ends the prior run, so the
    next call is the resumed run's first call. A turn counter resets to one
    after a prior turn above one without RunCompleted also marks a resume.
    """
    step_by_index = {step.index: step for step in steps}
    resumed: set[int] = set()
    completed = False
    seen_step = False
    previous_turn: int | None = None
    for index, event in enumerate(events):
        if event.get("type") == "RunCompleted":
            completed = True
        step = step_by_index.get(index)
        if step is None:
            continue
        reset_turn = previous_turn is not None and previous_turn > 1 and step.turn == 1
        if seen_step and (completed or reset_turn):
            resumed.add(index)
        seen_step = True
        completed = False
        previous_turn = step.turn
    return resumed


def cache_metrics(
    steps: list[UsageStep],
    events: list[dict[str, Any]],
    resume_indices: set[int] | None = None,
) -> dict[str, Any]:
    resumed = resume_indices or set()
    total_input = sum(step.input for step in steps)
    total_cache = sum(step.cache_read for step in steps)
    compaction_input = 0
    compaction_cache = 0
    compaction_calls = 0
    compaction_reported_calls = 0
    for event in events:
        if event.get("type") == "TurnUsage" and event.get("compaction"):
            compaction_calls += 1
            if event.get("cache_read_reported") is True:
                compaction_reported_calls += 1
                compaction_input += int(event.get("input_tokens", 0))
                compaction_cache += int(event.get("cache_read_input_tokens", 0))
    uncached = [float(step.input - step.cache_read) for step in steps]
    normal_reuse: list[float] = []
    miss_tokens: Counter[str] = Counter()
    miss_counts: Counter[str] = Counter()
    reported_steps = 0
    reported_input = 0
    reported_cache = 0
    first_seen_tokens = 0
    prev_reported_input = 0
    child_resume_shortfall = 0
    prev: UsageStep | None = None
    for step in steps:
        reported = step.event.get("cache_read_reported") is True
        if reported:
            reported_steps += 1
            reported_input += step.input
            reported_cache += step.cache_read
            cacheable = min(step.input, max(prev_reported_input, step.cache_read))
            first_seen_tokens += max(0, step.input - cacheable)
            prev_reported_input = step.input
        cause = step.cause
        if prev is not None:
            expected = min(prev.input, step.input)
            shortfall = max(0, expected - step.cache_read)
            threshold = max(MIN_MISS_TOKENS, expected // CACHE_PCT_DIVISOR)
            # A normal step has no recorded break and no compaction in front of
            # it; only reported readings measure steady-state prefix reuse.
            if expected > 0 and cause is None and not step.after_compaction and reported:
                normal_reuse.append(min(1.0, step.cache_read / expected))
            prev_active_break = prev.cause in ACTIVE_BREAK_CAUSES
            # An old log without the reported flag says nothing about cache
            # reads, so it cannot contribute a miss. Resume detection runs
            # before cause classification because a child runner without its
            # log seed reports the loss as a payload fold or prefix break,
            # so classifying that first call as policy would hide the seeding
            # defect. Any positive shortfall counts because that defect can
            # sit below the noise threshold.
            if reported and step.index in resumed:
                child_resume_shortfall += shortfall
                if shortfall > 0:
                    miss_tokens["new_append"] += shortfall
                    miss_counts["new_append"] += 1
            elif reported and shortfall > threshold:
                source = classify_miss(step, cause, prev_active_break)
                miss_tokens[source] += shortfall
                miss_counts[source] += 1
        prev = step
    # Compaction summary calls are billed model calls outside the main loop.
    # Their uncached input belongs to the compaction miss source in the
    # all-inclusive view.
    compaction_uncached = max(0, compaction_input - compaction_cache)
    if compaction_uncached > 0:
        miss_tokens["compaction_summary"] += compaction_uncached
    all_input = reported_input + compaction_input
    all_cache = reported_cache + compaction_cache
    actual_hit_rate = reported_cache / reported_input if reported_input else None
    hit_rate_ceiling = (
        1.0 - first_seen_tokens / reported_input if reported_input else None
    )
    ceiling_gap = (
        hit_rate_ceiling - actual_hit_rate
        if hit_rate_ceiling is not None and actual_hit_rate is not None
        else None
    )
    policy_miss_tokens = sum(miss_tokens[source] for source in POLICY_MISS_SOURCES)
    avoidable_miss_tokens = sum(
        miss_tokens[source]
        for source in MISS_SOURCES
        if source not in POLICY_MISS_SOURCES
    )
    return {
        "steps": len(steps),
        "total_input": total_input,
        "total_cache_read": total_cache,
        "main_loop_hit_rate": actual_hit_rate,
        "first_seen_tokens": first_seen_tokens,
        "hit_rate_ceiling": hit_rate_ceiling,
        "ceiling_gap": ceiling_gap,
        "reported_steps": reported_steps,
        "reported_input": reported_input,
        "reported_cache_read": reported_cache,
        "all_inclusive_input": all_input,
        "all_inclusive_cache_read": all_cache,
        "all_inclusive_hit_rate": all_cache / all_input if all_input else None,
        "compaction_input": compaction_input,
        "compaction_cache_read": compaction_cache,
        "compaction_reported_calls": compaction_reported_calls,
        "compaction_summary_hit_rate": (
            compaction_cache / compaction_input if compaction_input else None
        ),
        "normal_prefix_reuse_mean": mean(normal_reuse),
        "normal_prefix_reuse_p50": percentile(normal_reuse, 50),
        "normal_prefix_reuse_steps": len(normal_reuse),
        "uncached_p50": percentile(uncached, 50),
        "uncached_p95": percentile(uncached, 95),
        "miss_tokens": {k: miss_tokens[k] for k in MISS_SOURCES},
        "miss_counts": {k: miss_counts[k] for k in MISS_SOURCES},
        "compaction_calls": compaction_calls,
        "policy_miss_tokens": policy_miss_tokens,
        "avoidable_miss_tokens": avoidable_miss_tokens,
        "child_resume_shortfall": child_resume_shortfall,
    }


def combine_all_sessions(
    parent_cache: dict[str, Any],
    child_caches: list[dict[str, Any]],
) -> dict[str, Any]:
    """Aggregate the parent and child sessions on the same ceiling basis."""
    caches = [parent_cache, *child_caches]
    reported_input = sum(cache["reported_input"] for cache in caches)
    reported_cache = sum(cache["reported_cache_read"] for cache in caches)
    first_seen = sum(cache["first_seen_tokens"] for cache in caches)
    actual = reported_cache / reported_input if reported_input else None
    ceiling = 1.0 - first_seen / reported_input if reported_input else None
    gap = ceiling - actual if ceiling is not None and actual is not None else None
    return {
        "sessions": len(caches),
        "steps": sum(cache["steps"] for cache in caches),
        "reported_steps": sum(cache["reported_steps"] for cache in caches),
        "input_tokens": reported_input,
        "cache_read_tokens": reported_cache,
        "actual_hit_rate": actual,
        "first_seen_tokens": first_seen,
        "hit_rate_ceiling": ceiling,
        "ceiling_gap": gap,
        "policy_miss_tokens": sum(
            cache["policy_miss_tokens"] for cache in caches
        ),
        "avoidable_miss_tokens": sum(
            cache["avoidable_miss_tokens"] for cache in caches
        ),
        "child_resume_shortfall": sum(
            cache["child_resume_shortfall"] for cache in caches
        ),
    }


def cost_metrics(events: list[dict[str, Any]]) -> dict[str, Any]:
    """Effective cost across every billed model call, recovery and compaction included."""
    per_model: dict[str, dict[str, float]] = defaultdict(
        lambda: {"input": 0.0, "cache_read": 0.0, "output": 0.0, "cost": 0.0, "baseline": 0.0}
    )
    for event in events:
        if event.get("type") != "TurnUsage":
            continue
        model = str(event.get("model", "unknown"))
        input_rate, cache_rate, output_rate = model_rates(model)
        input_tokens = float(event.get("input_tokens", 0))
        cache_read = float(event.get("cache_read_input_tokens", 0))
        output = float(event.get("output_tokens", 0))
        bucket = per_model[model]
        bucket["input"] += input_tokens
        bucket["cache_read"] += cache_read
        bucket["output"] += output
        bucket["cost"] += (
            max(0.0, input_tokens - cache_read) * input_rate
            + cache_read * cache_rate
            + output * output_rate
        )
        bucket["baseline"] += input_tokens * input_rate
    total_cost = sum(values["cost"] for values in per_model.values())
    total_baseline = sum(values["baseline"] for values in per_model.values())
    models = {}
    for model, values in per_model.items():
        models[model] = {
            "input": values["input"],
            "cache_read": values["cache_read"],
            "output": values["output"],
            "cost": values["cost"],
            "baseline": values["baseline"],
            "ratio": values["cost"] / values["baseline"] if values["baseline"] else None,
        }
    return {
        "models": models,
        "effective_ratio": total_cost / total_baseline if total_baseline else None,
    }


def latency_metrics(events: list[dict[str, Any]], steps: list[UsageStep]) -> dict[str, Any]:
    """Pair each model step timing with the usage record it produced.

    Timing and usage are appended back to back for one model call. The
    latency buckets split on the call's input token count, not on request
    bytes, which run roughly four times larger and would misplace every
    ordinary call into the top bucket. A step carrying a recorded cache
    break is bucketed under cache_break as well as its size bucket.
    """
    broken_steps = {step.index for step in steps if step.cause is not None}
    pairs: list[tuple[dict[str, Any], dict[str, Any], bool]] = []
    pending: dict[str, Any] | None = None
    for index, event in enumerate(events):
        kind = event.get("type")
        if kind == "ModelStepTiming":
            pending = event
        elif kind == "TurnUsage" and pending is not None:
            if is_main_usage(event):
                pairs.append((pending, event, index in broken_steps))
            pending = None
    request_bytes = [
        float(timing.get("request_bytes", 0)) for timing, _, _ in pairs if timing.get("request_bytes")
    ]
    buckets: dict[str, dict[str, list[float]]] = {
        "<100k": {"ttft": [], "tok_s": []},
        "100k-220k": {"ttft": [], "tok_s": []},
        ">220k": {"ttft": [], "tok_s": []},
        "cache_break": {"ttft": [], "tok_s": []},
    }
    for timing, usage, broke in pairs:
        size = float(usage.get("input_tokens", 0))
        key = "<100k" if size < TOKENS_100K else "100k-220k" if size <= TOKENS_220K else ">220k"
        targets = [key] + (["cache_break"] if broke else [])
        ttft = timing.get("ttft_ms")
        decode_ms = timing.get("decode_ms")
        output = float(usage.get("output_tokens", 0))
        rate = output / (decode_ms / 1000.0) if decode_ms and decode_ms > 0 else None
        for target in targets:
            if ttft is not None:
                buckets[target]["ttft"].append(float(ttft))
            if rate is not None:
                buckets[target]["tok_s"].append(rate)
    summary = {}
    for key, values in buckets.items():
        summary[key] = {
            "steps": max(len(values["ttft"]), len(values["tok_s"])),
            "ttft_p50": percentile(values["ttft"], 50),
            "ttft_p95": percentile(values["ttft"], 95),
            "tok_s_p50": percentile(values["tok_s"], 50),
            "tok_s_p95": percentile(values["tok_s"], 95),
        }
    return {
        "request_bytes_total_mb": sum(request_bytes) / (1024.0 * 1024.0),
        "request_bytes_p50_kb": (
            percentile(request_bytes, 50) / 1024.0 if request_bytes else None
        ),
        "request_bytes_p95_kb": (
            percentile(request_bytes, 95) / 1024.0 if request_bytes else None
        ),
        "buckets": summary,
    }


class TurnTracker:
    """Turn numbers in the same sequence collect_steps uses.

    UserInput opens a turn, TurnStarted takes its stated turn when present and
    otherwise advances a new turn, and TurnUsage adopts its stated turn. The
    floor of one keeps legacy logs without turn markers on turn one.
    """

    def __init__(self) -> None:
        self.turn = 0
        self.input_open = False

    def advance(self, event: dict[str, Any]) -> int:
        kind = event.get("type")
        if kind == "UserInput":
            if not self.input_open:
                self.input_open = True
                self.turn += 1
        elif kind == "TurnStarted":
            stated = event.get("turn")
            if isinstance(stated, int):
                self.turn = stated
            elif not self.input_open:
                self.turn += 1
            self.input_open = False
        elif kind == "TurnUsage":
            stated = event.get("turn")
            if isinstance(stated, int):
                self.turn = stated
        return max(1, self.turn)


def fold_entries(events: list[dict[str, Any]]) -> list[tuple[int, int, str, str, str]]:
    """Folded payloads as (event index, turn, block ref, call id, payload kind).

    Turn comes from the event's own turn when stated and otherwise from the
    shared turn tracker, since a fold record may carry no turn of its own.
    Each block ref stands for one folded payload: a call whose arguments and
    result are both folded yields two entries.
    """
    entries: list[tuple[int, int, str, str, str]] = []
    seen: set[str] = set()
    turns = TurnTracker()
    for index, event in enumerate(events):
        current = turns.advance(event)
        if event.get("type") != "PayloadFolds":
            continue
        stated = event.get("turn")
        fold_turn = stated if isinstance(stated, int) else current
        for fold in event.get("folds", []):
            if not isinstance(fold, dict) or fold.get("decision") != "fold":
                continue
            ref = str(fold.get("block_ref", ""))
            if not ref or ref in seen:
                continue
            seen.add(ref)
            payload_kind, _, call_id = ref.partition(":")
            if not call_id:
                call_id = payload_kind
                payload_kind = "result"
            entries.append((index, fold_turn, ref, call_id, payload_kind))
    return entries


def has_later_call(events: list[dict[str, Any]], start: int, predicate: Any) -> bool:
    for index in range(start + 1, len(events)):
        event = events[index]
        if event.get("type") == "ToolCall" and predicate(event):
            return True
    return False


def recalled_by_search(events: list[dict[str, Any]], start: int, call_id: str) -> bool:
    """Whether conversation_search retrieved the folded call by its call id."""
    return has_later_call(
        events,
        start,
        lambda event: event.get("tool") == "conversation_search"
        and isinstance(event.get("input"), dict)
        and event["input"].get("call_id") == call_id,
    )


def estimate_tokens(value: Any) -> int:
    payload = json.dumps(value, ensure_ascii=False)
    return max(1, len(payload.encode("utf-8")) // 4)


def reuse_metrics(events: list[dict[str, Any]], steps: list[UsageStep]) -> dict[str, Any]:
    """Folded payload reuse, recalling and rerunning, and residency integrals.

    Counts are folded payload entries: the args and result of one call fold
    separately and each is an entry. The folded_recalled, folded_reran,
    folded_recall_rate, folded_rerun_rate, original_residency_integral, and
    folded_savings_integral fields replace the old combined retrieved, stale,
    and residency keys. The original integral counts turns before the fold
    with a one-turn floor and the savings integral counts the fold turn
    through the last turn; a payload folded in its creation turn counts one
    turn in each.
    """
    calls: dict[str, tuple[str, Any]] = {}
    call_turns: dict[str, int] = {}
    arg_tokens: dict[str, int] = {}
    result_tokens: dict[str, int] = {}
    turns = TurnTracker()
    for event in events:
        current = turns.advance(event)
        kind = event.get("type")
        if kind == "ToolCall":
            call_id = str(event.get("call_id", ""))
            payload = event.get("input", {})
            calls[call_id] = (str(event.get("tool", "")), payload)
            call_turns[call_id] = current
            arg_tokens[call_id] = estimate_tokens(payload)
        elif kind == "ToolResult":
            call_id = str(event.get("call_id", ""))
            result_tokens[call_id] = estimate_tokens(event.get("output", ""))
    last_turn = max((step.turn for step in steps), default=0)
    folded = fold_entries(events)
    folded_recalled = 0
    folded_reran = 0
    original_residency = 0
    savings_integral = 0
    folded_tokens = 0
    for index, fold_turn, _, call_id, payload_kind in folded:
        recalled = recalled_by_search(events, index, call_id)
        reran = False
        original = calls.get(call_id)
        if original is not None:
            tool, payload = original
            reran = has_later_call(
                events,
                index,
                lambda event, tool=tool, payload=payload: event.get("tool") == tool
                and event.get("input") == payload,
            )
        if recalled:
            folded_recalled += 1
        if reran:
            folded_reran += 1
        tokens = (arg_tokens if payload_kind == "args" else result_tokens).get(call_id, 0)
        fold_value = fold_turn
        created_value = call_turns.get(call_id, fold_value)
        original_turns = max(1, fold_value - created_value)
        saved_turns = max(1, last_turn - fold_value + 1) if last_turn else 1
        folded_tokens += tokens
        original_residency += tokens * original_turns
        savings_integral += tokens * saved_turns
    recalls = sum(1 for event in events if event.get("type") == "ContextRecall")
    boundaries = [i for i, e in enumerate(events) if e.get("type") == "CompactionBoundary"]
    per_compaction = [0 for _ in boundaries]
    for index, event in enumerate(events):
        if event.get("type") != "ContextRecall":
            continue
        preceding = [position for position, boundary in enumerate(boundaries) if boundary < index]
        if not preceding:
            continue
        slot = preceding[-1]
        steps_since = sum(
            1
            for inner in events[boundaries[slot] + 1 : index]
            if is_main_usage(inner)
        )
        if steps_since <= RECALL_WINDOW_STEPS:
            per_compaction[slot] += 1
    return {
        "folded_payloads": len(folded),
        "folded_tokens": folded_tokens if folded else None,
        "folded_recalled": folded_recalled,
        "folded_reran": folded_reran,
        "folded_recall_rate": folded_recalled / len(folded) if folded else None,
        "folded_rerun_rate": folded_reran / len(folded) if folded else None,
        "original_residency_integral": original_residency if folded else None,
        "folded_savings_integral": savings_integral if folded else None,
        "context_recalls": recalls,
        "compaction_window_recalls": sum(per_compaction),
        "per_compaction_recalls": per_compaction,
    }


def strip_trailing_null_redirect(stage: str) -> str:
    """Drop a trailing null redirect so a query stage keeps its command word.

    The digit form only matches a standalone descriptor: a descriptor digit
    glued to a word is part of that word, not a redirect.
    """
    trimmed = stage.strip()
    for suffix in ("2>/dev/null", ">/dev/null"):
        if trimmed.endswith(suffix):
            head = trimmed[: -len(suffix)]
            last = head[-1:]
            glued = suffix.startswith("2") and (last.isalnum() or last == "_")
            stripped = head.rstrip()
            if not glued and stripped and not stripped.endswith(("|", "&", ";", "<", ">")):
                return stripped
    return trimmed


def single_command_words(command: str) -> list[str] | None:
    """Words of a plain single command, or None for a chain or pipeline.

    Mirrors the canonical rule: a pipe or an and-or-semicolon separator yields
    None, while a redirect stays part of the line and does not by itself
    refuse it.
    """
    stage = strip_trailing_null_redirect(command)
    if any(token in stage for token in ("|", ";", "&&", "||")):
        return None
    words = stage.split()
    while words and "=" in words[0] and not words[0].startswith(("-", "=")):
        name = words[0].split("=", 1)[0]
        if not name.isidentifier():
            break
        words = words[1:]
    return words or None


def split_top_level_stages(command: str) -> list[str] | None:
    """Split on double-ampersand and semicolons outside quotes; None on newline or open quote."""
    stages: list[str] = []
    start = 0
    in_single = False
    in_double = False
    index = 0
    while index < len(command):
        char = command[index]
        if char == "'" and not in_double:
            in_single = not in_single
        elif char == '"' and not in_single:
            in_double = not in_double
        elif char == "\n" and not in_single and not in_double:
            return None
        elif (
            char == "&"
            and not in_single
            and not in_double
            and command[index + 1 : index + 2] == "&"
        ):
            stages.append(command[start:index])
            index += 2
            start = index
            continue
        elif char == ";" and not in_single and not in_double:
            stages.append(command[start:index])
            start = index + 1
        index += 1
    if in_single or in_double:
        return None
    stages.append(command[start:])
    return stages


def split_chain_stages(command: str) -> list[tuple[str | None, str]] | None:
    """Split stages with the separator before each stage; None on newline or open quote."""
    stages: list[tuple[str | None, str]] = []
    start = 0
    op: str | None = None
    in_single = False
    in_double = False
    index = 0
    while index < len(command):
        char = command[index]
        if char == "'" and not in_double:
            in_single = not in_single
        elif char == '"' and not in_single:
            in_double = not in_double
        elif char == "\n" and not in_single and not in_double:
            return None
        elif (
            char == "&"
            and not in_single
            and not in_double
            and command[index + 1 : index + 2] == "&"
        ):
            stages.append((op, command[start:index]))
            op = "&&"
            index += 2
            start = index
            continue
        elif char == ";" and not in_single and not in_double:
            stages.append((op, command[start:index]))
            op = ";"
            start = index + 1
        index += 1
    if in_single or in_double:
        return None
    stages.append((op, command[start:]))
    return stages


def has_top_level_pipe(command: str) -> bool:
    in_single = False
    in_double = False
    for char in command:
        if char == "'" and not in_double:
            in_single = not in_single
        elif char == '"' and not in_single:
            in_double = not in_double
        elif char == "|" and not in_single and not in_double:
            return True
    return False


def has_background_ampersand(command: str) -> bool:
    in_single = False
    in_double = False
    for index, char in enumerate(command):
        if char == "'" and not in_double:
            in_single = not in_single
        elif char == '"' and not in_single:
            in_double = not in_double
        elif char == "&" and not in_single and not in_double:
            prev = command[index - 1] if index > 0 else ""
            nxt = command[index + 1] if index + 1 < len(command) else ""
            if prev != "&" and nxt != "&" and prev not in (">", "<") and nxt != ">":
                return True
    return False


def is_literal_dir(word: str) -> bool:
    if len(word) >= 2 and word[0] == "'" and word[-1] == "'":
        inner = word[1:-1]
        return bool(inner) and "'" not in inner
    if len(word) >= 2 and word[0] == '"' and word[-1] == '"':
        inner = word[1:-1]
        return bool(inner) and not any(mark in inner for mark in ('"', "$", "`", "\\"))
    return bool(word) and not any(
        mark in word for mark in ("$", "`", ">", "<", "(", ")", '"', "'", ";", "|", "&")
    )


def literal_cd_dir(stage: str) -> str | None:
    """The directory word when the stage is exactly cd with one literal token."""
    trimmed = stage.strip()
    if not trimmed.startswith("cd") or len(trimmed) <= 2 or not trimmed[2].isspace():
        return None
    rest = trimmed[2:].strip()
    if not rest:
        return None
    if rest[0] in "\"'":
        quote = rest[0]
        end = rest.find(quote, 1)
        if end < 0 or rest[end + 1 :].strip():
            return None
        word = rest[: end + 1]
    else:
        if any(char.isspace() for char in rest):
            return None
        word = rest
    return word if is_literal_dir(word) else None


def command_after_cd(command: str) -> str | None:
    """The chain after a leading literal cd, when that cd is proven successful."""
    trimmed = command.strip()
    split_at = -1
    in_single = False
    in_double = False
    index = 0
    while index + 1 < len(trimmed):
        char = trimmed[index]
        if char == "'" and not in_double:
            in_single = not in_single
        elif char == '"' and not in_single:
            in_double = not in_double
        elif char == "&" and not in_single and not in_double and trimmed[index + 1] == "&":
            split_at = index
            break
        index += 1
    if split_at < 0 or literal_cd_dir(trimmed[:split_at]) is None:
        return None
    tail = trimmed[split_at + 2 :].strip()
    if not tail or "\n" in tail or has_background_ampersand(tail):
        return None
    return tail


def git_diff_reports_change(words: list[str]) -> bool:
    rest = words[1:]
    position = 0
    subcommand = None
    while position < len(rest):
        word = rest[position]
        if word in ("-C", "-c", "--git-dir", "--work-tree", "--namespace", "--exec-path"):
            position += 2
            continue
        if word.startswith("-"):
            position += 1
            continue
        subcommand = word
        position += 1
        break
    return subcommand == "diff" and any(
        word in ("--exit-code", "--quiet") for word in rest[position:]
    )


def exit_is_semantic_success(words: list[str], exit_code: int) -> bool:
    if exit_code != 1 or not words:
        return False
    word = words[0]
    if word in ("grep", "rg", "diff"):
        return True
    if word == "git":
        return git_diff_reports_change(words)
    return False


READ_ONLY_STAGE_WORDS = frozenset(
    {
        "true",
        "pwd",
        "echo",
        "printf",
        "cat",
        "head",
        "tail",
        "wc",
        "nl",
        "ls",
        "stat",
    }
)


def git_status_or_log(words: list[str]) -> bool:
    """Whether a git invocation selects status or log after global options."""
    rest = words[1:]
    position = 0
    while position < len(rest):
        word = rest[position]
        if word in ("-C", "-c", "--git-dir", "--work-tree", "--namespace", "--exec-path"):
            position += 2
            continue
        if word.startswith("-"):
            position += 1
            continue
        return word in ("status", "log")
    return False


def has_shell_redirect(command: str) -> bool:
    """Whether a command carries an unquoted redirection operator."""
    in_single = False
    in_double = False
    for char in command:
        if char == "'" and not in_double:
            in_single = not in_single
        elif char == '"' and not in_single:
            in_double = not in_double
        elif char in ("<", ">") and not in_single and not in_double:
            return True
    return False


def redirects_only_to_null_or_dup(command: str) -> bool:
    """Whether every unquoted redirect target is /dev/null or a descriptor dup."""
    in_single = False
    in_double = False
    index = 0
    while index < len(command):
        char = command[index]
        if char == "'" and not in_double:
            in_single = not in_single
            index += 1
        elif char == '"' and not in_single:
            in_double = not in_double
            index += 1
        elif char in ("<", ">") and not in_single and not in_double:
            cursor = index + 1
            if cursor < len(command) and command[cursor] in ("<", ">"):
                cursor += 1
            while cursor < len(command) and command[cursor].isspace():
                cursor += 1
            start = cursor
            while cursor < len(command) and not command[cursor].isspace() and command[cursor] not in (";", "|", "<", ">"):
                cursor += 1
            target = command[start:cursor]
            if target not in ("/dev/null", "&1", "&2"):
                return False
            index = cursor
        else:
            index += 1
    return True


def sed_display_only(words: list[str]) -> bool:
    """Whether sed carries a display script with no quit or in-place flag."""
    words = words[1:]
    script_seen = False
    index = 0
    while index < len(words):
        word = words[index]
        index += 1
        if word.startswith("--"):
            long = word[2:]
            if long.startswith("expression="):
                script = long[len("expression=") :]
                if "q" in script or "Q" in script:
                    return False
                script_seen = True
            elif long == "expression":
                if index >= len(words):
                    return False
                script = words[index]
                index += 1
                if "q" in script or "Q" in script:
                    return False
                script_seen = True
            elif long == "file" or long.startswith("file=") or long == "in-place" or long.startswith("in-place="):
                return False
            elif long not in ("quiet", "silent", "posix", "separate", "unbuffered", "null-data"):
                return False
            continue
        if word.startswith("-") and len(word) > 1:
            flags = word[1:]
            flag_index = 0
            while flag_index < len(flags):
                flag = flags[flag_index]
                flag_index += 1
                if flag == "e":
                    rest = flags[flag_index:]
                    if rest:
                        script = rest
                    else:
                        if index >= len(words):
                            return False
                        script = words[index]
                        index += 1
                    if "q" in script or "Q" in script:
                        return False
                    script_seen = True
                    break
                if flag in ("f", "i"):
                    return False
                if flag not in ("n", "E", "r", "u", "s", "z"):
                    return False
            continue
        if not script_seen:
            if "q" in word or "Q" in word:
                return False
            script_seen = True
    return script_seen


def is_read_only_stage(stage: str) -> bool:
    """Whether a stage is an allowlisted read-only stage before a && query."""
    trimmed = stage.strip()
    if has_background_ampersand(trimmed):
        return False
    if literal_cd_dir(trimmed) is not None:
        return True
    words = single_command_words(trimmed)
    if words is None:
        return False
    word = words[0]
    if has_shell_redirect(trimmed) and not (
        word in ("echo", "printf") and redirects_only_to_null_or_dup(trimmed)
    ):
        return False
    if word in READ_ONLY_STAGE_WORDS:
        return True
    if word == "sed":
        return sed_display_only(words)
    return word == "git" and git_status_or_log(words)


def chain_stages_are_read_only(stages: list[tuple[str | None, str]]) -> bool:
    """Whether the contiguous && run ending at the query has safe stages."""
    index = len(stages) - 1
    while index > 0 and stages[index][0] == "&&":
        if not is_read_only_stage(stages[index - 1][1]):
            return False
        index -= 1
    return True


def contains_dynamic_cd_stage(command: str) -> bool:
    """Whether a stage is a cd that is not one literal directory."""
    stages = split_top_level_stages(command)
    if stages is None:
        return True
    return any(
        stage.strip().split()[:1] == ["cd"] and literal_cd_dir(stage) is None
        for stage in stages
    )


def trailing_query_succeeded(command: str, exit_code: int) -> bool:
    if has_top_level_pipe(command) or contains_dynamic_cd_stage(command):
        return False
    stages = split_chain_stages(command)
    if stages is None or len(stages) < 2:
        return False
    tail = stages[-1][1].strip()
    if not tail or has_background_ampersand(tail):
        return False
    if not chain_stages_are_read_only(stages):
        return False
    words = single_command_words(tail)
    return words is not None and exit_is_semantic_success(words, exit_code)


def bash_command_succeeded(command: str, exit_code: int, stderr_empty: bool) -> bool:
    """Mirror the canonical bash success rule for semantic exits.

    A plain single command is judged by its own first word after a trailing
    null redirect is dropped. A chain without a pipeline is judged by its
    trailing query only when stderr is empty, since empty stderr is the
    evidence the earlier stages did not fail. A leading literal cd is
    stripped first, matching the Rust rule this report summarizes.
    """
    if exit_code == 0:
        return True
    plain = single_command_words(command)
    if plain is not None:
        return exit_is_semantic_success(plain, exit_code)
    if not stderr_empty:
        return False
    tail = command_after_cd(command)
    if tail is not None:
        tail_words = single_command_words(tail)
        if tail_words is not None:
            return exit_is_semantic_success(tail_words, exit_code)
        return trailing_query_succeeded(tail, exit_code)
    return trailing_query_succeeded(command, exit_code)


def tool_result_failed(output: Any, tool_name: str, call_input: Any) -> bool:
    """Follow the canonical failure rule, including bash semantic exits.

    A refusal or a not-run marker is never a failure. Otherwise an error key
    or success false is a failure, except that a bash call exiting 1 from
    grep, rg, diff, or a git diff reporting a change is the command stating
    its result. Compound and quoted shell forms that the canonical rule
    inspects are approximated by the single-command and trailing-stage
    checks above.
    """
    if not isinstance(output, dict):
        return False
    if output.get("not_run") is True or output.get("refused") is not None:
        return False
    has_error = output.get("error") is not None
    success_false = output.get("success") is False
    if not has_error and not success_false:
        return False
    if tool_name == "bash" and not has_error:
        exit_code = output.get("exit_code")
        command = ""
        if isinstance(call_input, dict) and isinstance(call_input.get("command"), str):
            command = call_input["command"]
        stderr_empty = isinstance(output.get("stderr"), str) and output.get("stderr") == ""
        if isinstance(exit_code, int) and bash_command_succeeded(command, exit_code, stderr_empty):
            return False
    return True


def health_metrics(events: list[dict[str, Any]]) -> dict[str, Any]:
    calls: dict[str, tuple[str, Any]] = {}
    for event in events:
        if event.get("type") == "ToolCall":
            calls[str(event.get("call_id", ""))] = (
                str(event.get("tool", "")),
                event.get("input", {}),
            )
    model_ms = 0
    tool_ms = 0
    compaction_ms = 0
    tool_calls = 0
    tool_failures = 0
    asked: dict[str, Any] = {}
    permission_wait_ms = 0
    validators: Counter[str] = Counter()
    for event in events:
        kind = event.get("type")
        if kind == "ModelStepTiming":
            model_ms += int(event.get("total_ms", 0) or 0)
        elif kind == "CompactionBoundary":
            compaction_ms += int(event.get("duration_ms", 0) or 0)
        elif kind == "ToolResult":
            tool_calls += 1
            tool_ms += int(event.get("duration_ms", 0) or 0)
            tool_name, call_input = calls.get(str(event.get("call_id", "")), ("", None))
            if tool_result_failed(event.get("output"), tool_name, call_input):
                tool_failures += 1
        elif kind == "PermissionAsked":
            call_id = str(event.get("call_id", ""))
            if call_id:
                asked[call_id] = event_timestamp(event)
        elif kind == "PermissionDecision":
            validator = str(event.get("validator") or "unknown")
            validators[validator] += 1
            start = asked.pop(str(event.get("call_id", "")), None)
            now = event_timestamp(event)
            if isinstance(start, (int, float)) and isinstance(now, (int, float)) and now >= start:
                permission_wait_ms += int(now - start)
    return {
        "model_ms": model_ms,
        "tool_ms": tool_ms,
        "compaction_ms": compaction_ms,
        "permission_wait_ms": permission_wait_ms,
        "tool_calls": tool_calls,
        "tool_failures": tool_failures,
        "tool_failure_rate": tool_failures / tool_calls if tool_calls else None,
        "permission_validators": dict(validators),
    }


def analyze(
    events: list[dict[str, Any]],
    child_sessions: list[list[dict[str, Any]]] | None = None,
) -> dict[str, Any]:
    steps = collect_steps(events)
    is_child = any(event.get("type") == "ChildDelegated" for event in events)
    resume_indices = resumed_step_indices(steps, events) if is_child else set()
    cache = cache_metrics(steps, events, resume_indices)
    child_caches: list[dict[str, Any]] = []
    for child_events in child_sessions or []:
        child_steps = collect_steps(child_events)
        child_resume = resumed_step_indices(child_steps, child_events)
        child_caches.append(cache_metrics(child_steps, child_events, child_resume))
    all_sessions = combine_all_sessions(cache, child_caches)
    return {
        "cache": cache,
        "all_sessions": all_sessions,
        "cost": cost_metrics(events),
        "latency": latency_metrics(events, steps),
        "reuse": reuse_metrics(events, steps),
        "health": health_metrics(events),
    }


def default_log_path() -> str | None:
    candidates = glob.glob(os.path.expanduser("~/.houyicoder/sessions/*/log.jsonl"))
    if not candidates:
        return None
    return max(candidates, key=os.path.getmtime)


def first_event(path: str) -> dict[str, Any] | None:
    with open(path, encoding="utf-8") as handle:
        for line in handle:
            line = line.strip()
            if not line:
                continue
            try:
                record = json.loads(line)
            except json.JSONDecodeError:
                continue
            event = record.get("event", record)
            return event if isinstance(event, dict) else None
    return None


def session_id_in_log(path: str) -> str | None:
    with open(path, encoding="utf-8") as handle:
        for line in handle:
            line = line.strip()
            if not line:
                continue
            try:
                record = json.loads(line)
            except json.JSONDecodeError:
                continue
            if isinstance(record, dict) and isinstance(record.get("session"), str):
                return record["session"]
            return None
    return None


def discover_child_logs(
    parent_path: str, parent_events: list[dict[str, Any]]
) -> list[str]:
    """Find sibling session logs whose ChildDelegated names this parent."""
    parent = os.path.abspath(parent_path)
    parent_dir = os.path.dirname(parent)
    session_id = session_id_in_log(parent)
    parent_id = session_id or os.path.basename(parent_dir)
    direct_ids = {
        str(event.get("child_session_id"))
        for event in parent_events
        if event.get("child_session_id")
    }
    roots = os.path.dirname(parent_dir)
    candidates: set[str] = set()
    for child_id in direct_ids:
        candidate = os.path.join(roots, child_id, "log.jsonl")
        if os.path.isfile(candidate):
            candidates.add(os.path.abspath(candidate))
    if not candidates and session_id is not None:
        for candidate in glob.glob(os.path.join(roots, "*", "log.jsonl")):
            if os.path.isfile(candidate):
                candidates.add(os.path.abspath(candidate))
    children: list[str] = []
    for candidate in sorted(candidates):
        if candidate == parent:
            continue
        first = first_event(candidate)
        if first is None or first.get("type") != "ChildDelegated":
            continue
        if str(first.get("parent_session_id")) != parent_id:
            continue
        children.append(candidate)
    return children


def format_report(paths: list[str], report: dict[str, Any]) -> str:
    cache = report["cache"]
    cost = report["cost"]
    latency = report["latency"]
    reuse = report["reuse"]
    health = report["health"]
    out: list[str] = []
    out.append(f"session logs: {len(paths)}")
    out.append(f"main-loop steps: {cache['steps']}")
    out.append("")
    out.append("== 1. Cache stability and hit ==")
    out.append(
        f"normal-step prefix reuse: mean {format_ratio(cache['normal_prefix_reuse_mean'])} "
        f"p50 {format_ratio(cache['normal_prefix_reuse_p50'])} "
        f"({cache['normal_prefix_reuse_steps']} steps)"
    )
    reported_note = (
        f", reported {cache['reported_steps']}/{cache['steps']} steps"
        if cache["reported_steps"] < cache["steps"]
        else ""
    )
    out.append(
        f"token hit rate: main-loop {format_ratio(cache['main_loop_hit_rate'])} "
        f"({cache['reported_cache_read']} / {cache['reported_input']} input tokens"
        f"{reported_note})"
    )
    all_note_parts = []
    if cache["reported_steps"] < cache["steps"]:
        all_note_parts.append(f"reported {cache['reported_steps']}/{cache['steps']} main steps")
    if cache["compaction_reported_calls"] < cache["compaction_calls"]:
        all_note_parts.append(
            f"reported {cache['compaction_reported_calls']}/{cache['compaction_calls']} compaction calls"
        )
    all_note = f", {'; '.join(all_note_parts)}" if all_note_parts else ""
    out.append(
        f"token hit rate: all-inclusive {format_ratio(cache['all_inclusive_hit_rate'])} "
        f"({cache['all_inclusive_cache_read']} / {cache['all_inclusive_input']} input tokens, "
        f"includes compaction calls{all_note})"
    )
    out.append(
        f"Parent Main-Loop hit_rate_ceiling: {format_ratio(cache['hit_rate_ceiling'])} "
        f"ceiling_gap: {format_ratio(cache['ceiling_gap'])} "
        f"(first_seen_tokens {cache['first_seen_tokens']})"
    )
    all_sessions = report.get("all_sessions")
    if all_sessions is not None:
        out.append(
            f"All-Sessions token hit rate: {format_ratio(all_sessions['actual_hit_rate'])} "
            f"({all_sessions['cache_read_tokens']} / {all_sessions['input_tokens']} input tokens, "
            f"{all_sessions['sessions']} sessions)"
        )
        out.append(
            f"All-Sessions hit_rate_ceiling: {format_ratio(all_sessions['hit_rate_ceiling'])} "
            f"ceiling_gap: {format_ratio(all_sessions['ceiling_gap'])} "
            f"(first_seen_tokens {all_sessions['first_seen_tokens']})"
        )
    compaction_note = (
        f", reported {cache['compaction_reported_calls']}/{cache['compaction_calls']} compaction calls"
        if cache["compaction_reported_calls"] < cache["compaction_calls"]
        else ""
    )
    out.append(
        f"compaction summary hit rate: {format_ratio(cache['compaction_summary_hit_rate'])} "
        f"({cache['compaction_cache_read']} / {cache['compaction_input']} input tokens"
        f"{compaction_note})"
    )
    out.append(
        f"new uncached tokens per step: p50 {format_number(cache['uncached_p50'], 0)} "
        f"p95 {format_number(cache['uncached_p95'], 0)}"
    )
    out.append("miss sources:")
    for source in MISS_SOURCES:
        tokens = cache["miss_tokens"][source]
        steps = cache["miss_counts"][source]
        if source == "compaction_summary" and cache["compaction_calls"] > 0:
            if cache["compaction_reported_calls"] == 0:
                out.append(
                    f"  {source}: n/a "
                    f"(0 reported of {cache['compaction_calls']} compaction calls)"
                )
            elif cache["compaction_reported_calls"] < cache["compaction_calls"]:
                out.append(
                    f"  {source}: {tokens} tokens "
                    f"({steps} steps, {cache['compaction_reported_calls']}/"
                    f"{cache['compaction_calls']} reported compaction calls)"
                )
            else:
                out.append(
                    f"  {source}: {tokens} tokens "
                    f"({steps} steps, {cache['compaction_calls']} compaction calls)"
                )
        elif steps == 0:
            out.append(f"  {source}: n/a")
        else:
            out.append(f"  {source}: {tokens} tokens ({steps} steps)")
    if cache["steps"] == 0:
        out.append("policy_miss_tokens: n/a")
        out.append("avoidable misses total: n/a")
    else:
        out.append(f"policy_miss_tokens: {cache['policy_miss_tokens']} tokens")
        out.append(f"avoidable misses total: {cache['avoidable_miss_tokens']} tokens")
    if all_sessions is not None:
        out.append(
            f"All-Sessions child_resume_shortfall: {all_sessions['child_resume_shortfall']} tokens"
        )
        out.append(
            f"All-Sessions policy_miss_tokens: {all_sessions['policy_miss_tokens']} tokens"
        )
        out.append(
            f"All-Sessions avoidable_miss_tokens: {all_sessions['avoidable_miss_tokens']} tokens"
        )
    out.append("")
    out.append("== 2. Effective cost factor ==")
    for model, values in sorted(cost["models"].items()):
        out.append(
            f"  {model}: ratio {format_number(values['ratio'], 3)} "
            f"(cost {format_number(values['cost'], 1)} vs uncached-input {format_number(values['baseline'], 1)}, "
            f"input {int(values['input'])}, output {int(values['output'])})"
        )
    out.append(f"overall effective ratio: {format_number(cost['effective_ratio'], 3)}")
    out.append("")
    out.append("== 3. Transport and latency buckets ==")
    out.append(
        f"request bytes: total {format_number(latency['request_bytes_total_mb'], 1)} MB, "
        f"p50 {format_number(latency['request_bytes_p50_kb'], 1)} KB, "
        f"p95 {format_number(latency['request_bytes_p95_kb'], 1)} KB"
    )
    for name, bucket in latency["buckets"].items():
        out.append(
            f"  {name}: steps {bucket['steps']}, "
            f"TTFT p50 {format_number(bucket['ttft_p50'], 0)} ms / p95 {format_number(bucket['ttft_p95'], 0)} ms, "
            f"decode p50 {format_number(bucket['tok_s_p50'], 1)} / p95 {format_number(bucket['tok_s_p95'], 1)} tok/s"
        )
    out.append("")
    out.append("== 4. Context reuse and compaction-window recalls ==")
    out.append(
        f"folded payloads: {reuse['folded_payloads']} "
        f"({format_number(reuse['folded_tokens'], 0)} tokens)"
    )
    out.append(
        f"folded recalls: {reuse['folded_recalled']} of {reuse['folded_payloads']} payloads "
        f"(rate {format_number(reuse['folded_recall_rate'], 3)})"
    )
    out.append(
        f"folded reruns: {reuse['folded_reran']} of {reuse['folded_payloads']} payloads "
        f"(rate {format_number(reuse['folded_rerun_rate'], 3)})"
    )
    out.append(
        f"original residency integral: {format_number(reuse['original_residency_integral'], 0)} tokens*turns "
        "(creation to fold)"
    )
    out.append(
        f"folded savings integral: {format_number(reuse['folded_savings_integral'], 0)} tokens*turns "
        f"(fold to end)"
    )
    out.append(
        f"context recalls: {reuse['context_recalls']} total, "
        f"{reuse['compaction_window_recalls']} within {RECALL_WINDOW_STEPS} steps of a compaction "
        f"{reuse['per_compaction_recalls']}"
    )
    out.append("")
    out.append("== 5. Task health guardrails ==")
    out.append(
        f"time: model {health['model_ms']} ms, tool {health['tool_ms']} ms, "
        f"compaction {health['compaction_ms']} ms, permission wait {health['permission_wait_ms']} ms"
    )
    out.append(
        f"tool failures: {format_number(health['tool_failure_rate'], 4)} "
        f"({health['tool_failures']} of {health['tool_calls']})"
    )
    validators = ", ".join(
        f"{name} {count}" for name, count in sorted(health["permission_validators"].items())
    )
    out.append(f"permission asks by validator: {validators or 'none'}")
    return "\n".join(out)


def main(argv: Iterable[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("logs", nargs="*", help="session log.jsonl paths")
    parser.add_argument("--json", action="store_true", help="print the report as JSON")
    args = parser.parse_args(list(argv) if argv is not None else None)
    paths = list(args.logs)
    if not paths:
        latest = default_log_path()
        if latest is None:
            print("no session log found under ~/.houyicoder/sessions", file=sys.stderr)
            return 1
        paths = [latest]
    loaded: list[tuple[str, list[dict[str, Any]]]] = []
    for path in paths:
        if not os.path.isfile(path):
            print(f"missing session log: {path}", file=sys.stderr)
            return 1
        loaded.append((path, load_events(path)))
    events: list[dict[str, Any]] = []
    for _, parent_events in loaded:
        events.extend(parent_events)
    child_sessions: list[list[dict[str, Any]]] = []
    child_paths: list[str] = []
    seen_paths = {os.path.abspath(path) for path in paths}
    for path, parent_events in loaded:
        for child_path in discover_child_logs(path, parent_events):
            if child_path in seen_paths:
                continue
            seen_paths.add(child_path)
            child_paths.append(child_path)
            child_sessions.append(load_events(child_path))
    report = analyze(events, child_sessions)
    if args.json:
        print(json.dumps(report, indent=2, sort_keys=True))
    else:
        print(format_report([*paths, *child_paths], report))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
