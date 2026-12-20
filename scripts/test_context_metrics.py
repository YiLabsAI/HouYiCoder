#!/usr/bin/env python3
"""Regression tests for report_context_metrics: each metric group on
derived logs, plus CLI JSON output, text rendering, and a missing-file error."""

import contextlib
import io
import json
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from report_context_metrics import (  # noqa: E402
    analyze,
    bash_command_succeeded,
    collect_steps,
    discover_child_logs,
    estimate_tokens,
    format_report,
    has_background_ampersand,
    main,
    strip_trailing_null_redirect,
)


def _usage(turn, input_tokens, cache_read, output=100, **extra):
    event = {
        "type": "TurnUsage",
        "turn": turn,
        "input_tokens": input_tokens,
        "output_tokens": output,
        "cache_read_input_tokens": cache_read,
        "model": "deepseek-v4.1-flash-1214",
        "recovery": False,
        "compaction": False,
        "cache_read_reported": True,
    }
    event.update(extra)
    return event


def _write_log(directory, events):
    path = Path(directory) / "log.jsonl"
    with open(path, "w", encoding="utf-8") as handle:
        for index, event in enumerate(events):
            handle.write(json.dumps({"ts": 1000 + index, "event": event}) + "\n")
    return str(path)


def test_normal_steps_exclude_breaks():
    events = [
        _usage(1, 10000, 9000),
        # Cache read above the previous input clamps to 1.0 instead of
        # inflating the mean.
        _usage(2, 12000, 10001),
        _usage(3, 14000, 2000),
        {"type": "CacheBreak", "cause": "payload-fold"},
        _usage(4, 16000, 13000),
    ]
    cache = analyze(events)["cache"]
    assert cache["normal_prefix_reuse_steps"] == 2
    assert abs(cache["normal_prefix_reuse_mean"] - (1.0 + 13000 / 14000) / 2) < 1e-9
    assert cache["miss_tokens"]["active_fold"] == 10000
    assert cache["miss_counts"]["active_fold"] == 1
    assert cache["policy_miss_tokens"] == 10000
    assert cache["avoidable_miss_tokens"] == 0
    assert abs(cache["hit_rate_ceiling"] - (1 - 6999 / 52000)) < 1e-9
    assert abs(cache["ceiling_gap"] - 11000 / 52000) < 1e-9


def test_miss_sources_split():
    events = [
        _usage(1, 20000, 19000),
        _usage(2, 30000, 1000),
        {"type": "CacheBreak", "cause": "payload-fold"},
        _usage(2, 31000, 1000),
        {"type": "CacheBreak", "cause": "unknown"},
        _usage(3, 32000, 2000),
        {"type": "CacheBreak", "cause": "ttl-expired"},
        _usage(4, 20000, 5000),
        {"type": "CacheBreak", "cause": "compact"},
        {"type": "CompactionBoundary", "duration_ms": 250},
        _usage(5, 40000, 5000),
        _usage(6, 40000, 5000),
        {"type": "CacheBreak", "cause": "system-prompt-changed"},
    ]
    cache = analyze(events)["cache"]
    assert cache["miss_tokens"]["active_fold"] == 19000
    assert cache["miss_tokens"]["secondary_invalidation"] == 29000
    assert cache["miss_tokens"]["idle_expired"] == 29000
    assert cache["miss_tokens"]["compaction_summary"] == 0
    assert cache["miss_tokens"]["compaction_first_call"] == 30000
    assert cache["miss_tokens"]["prefix_changed"] == 35000


def test_recovery_break_not_attached():
    events = [
        _usage(1, 10000, 9000),
        _usage(2, 12000, 10000),
        _usage(2, 50000, 500, recovery=True),
        {"type": "CacheBreak", "cause": "payload-fold"},
        _usage(3, 13000, 12000),
    ]
    cache = analyze(events)["cache"]
    # The main steps stay break-free and contribute to steady-state reuse.
    assert cache["normal_prefix_reuse_steps"] == 2
    assert cache["miss_tokens"]["active_fold"] == 0


def test_unreported_cache_read_skips_miss():
    missing_flag = [
        _usage(1, 20000, 19000),
        {"type": "TurnUsage", "turn": 2, "input_tokens": 30000, "output_tokens": 10,
         "cache_read_input_tokens": 0, "model": "x"},
    ]
    explicit_false = [
        _usage(1, 20000, 19000),
        _usage(2, 30000, 0, cache_read_reported=False),
    ]
    missing_cache = analyze(missing_flag)["cache"]
    false_cache = analyze(explicit_false)["cache"]
    assert sum(missing_cache["miss_tokens"].values()) == 0
    assert sum(false_cache["miss_tokens"].values()) == 0
    # Unreported steps stay out of both hit-rate and reuse denominators.
    for cache in (missing_cache, false_cache):
        assert abs(cache["main_loop_hit_rate"] - 19000 / 20000) < 1e-9
        assert cache["normal_prefix_reuse_steps"] == 0
        assert cache["reported_steps"] == 1
        assert cache["all_inclusive_input"] == 20000
    text = format_report(["log.jsonl"], analyze(missing_flag))
    assert "reported 1/2 steps" in text
    assert "reported 1/2 main steps" in text
    reported = [
        _usage(1, 10000, 9000),
        _usage(2, 12000, 10001),
        _usage(3, 14000, 0, cache_read_reported=False),
    ]
    reuse_cache = analyze(reported)["cache"]
    assert reuse_cache["normal_prefix_reuse_steps"] == 1
    assert abs(reuse_cache["main_loop_hit_rate"] - 19001 / 22000) < 1e-9


def test_cost_counts_recovery_and_compaction():
    events = [
        _usage(1, 100000, 80000, output=1000),
        _usage(2, 100000, 0, output=1000),
        _usage(3, 100000, 0, output=1000, recovery=True),
        _usage(4, 1000, 0, output=100, compaction=True),
    ]
    cost = analyze(events)["cost"]
    # Cached: 20000*1 + 80000*0.1 + 1000*3 = 31000. Uncached: 103000 each.
    # Compaction: 1000 + 300 = 1300. Total 238300 over input-only 301000.
    assert abs(cost["models"]["deepseek-v4.1-flash-1214"]["cost"] - (31000 + 103000 + 103000 + 1300)) < 1e-6
    assert abs(cost["effective_ratio"] - 238300 / 301000) < 1e-6


def test_latency_buckets_and_breaks():
    events = [
        {"type": "ModelStepTiming", "total_ms": 100, "ttft_ms": 50, "decode_ms": 50, "request_bytes": 50000},
        _usage(1, 60000, 59000, output=100),
        {"type": "ModelStepTiming", "total_ms": 200, "ttft_ms": 100, "decode_ms": 100, "request_bytes": 80000},
        _usage(2, 150000, 5000, output=200),
        {"type": "CacheBreak", "cause": "ttl-expired"},
        {"type": "ModelStepTiming", "total_ms": 300, "ttft_ms": 150, "decode_ms": 150, "request_bytes": 120000},
        _usage(3, 300000, 30000, output=300),
    ]
    latency = analyze(events)["latency"]
    assert latency["request_bytes_total_mb"] == (50000 + 80000 + 120000) / (1024 * 1024)
    buckets = latency["buckets"]
    # Buckets split on input tokens, not request bytes: step 2 carries 80 KB
    # but 150k tokens, and step 3 carries 120 KB but 300k tokens.
    assert buckets["<100k"]["steps"] == 1
    assert buckets["100k-220k"]["steps"] == 1
    assert buckets[">220k"]["steps"] == 1
    # The broken step is step 2, so its own timing (TTFT 100) fills the bucket.
    assert buckets["cache_break"]["steps"] == 1
    assert buckets["cache_break"]["ttft_p50"] == 100
    assert buckets["<100k"]["ttft_p50"] == 50
    assert buckets["<100k"]["tok_s_p50"] == 2000
    assert buckets["100k-220k"]["ttft_p50"] == 100
    assert buckets[">220k"]["ttft_p50"] == 150


def test_secondary_after_active_break():
    events = [
        {"type": "TurnStarted", "turn": 1},
        _usage(1, 200000, 199000),
        _usage(2, 180000, 170000),
        _usage(3, 120000, 40000),
        {"type": "CacheBreak", "cause": "payload-fold"},
        _usage(4, 122000, 80000),
        {"type": "CacheBreak", "cause": "retention-demoted"},
        _usage(5, 250000, 240000),
        _usage(6, 130000, 90000),
        {"type": "CacheBreak", "cause": "retention-demoted"},
    ]
    cache = analyze(events)["cache"]
    assert cache["miss_tokens"]["active_fold"] == 80000
    # Step 4 follows the fold with retention-demoted, so it is a secondary
    # invalidation, not an outside prefix change.
    assert cache["miss_tokens"]["secondary_invalidation"] == 40000
    assert cache["miss_counts"]["secondary_invalidation"] == 1
    # Step 6 has no active break right before it, so its demotion stays an
    # ordinary prefix change.
    assert cache["miss_tokens"]["prefix_changed"] == 40000
    assert cache["miss_tokens"]["new_append"] == 0
    assert cache["policy_miss_tokens"] == 120000
    assert cache["avoidable_miss_tokens"] == 40000


def test_secondary_after_idle_break():
    events = [
        {"type": "TurnStarted", "turn": 1},
        _usage(1, 200000, 199000),
        _usage(2, 150000, 100000),
        {"type": "CacheBreak", "cause": "ttl-expired"},
        _usage(3, 152000, 110000),
        {"type": "CacheBreak", "cause": "retention-demoted"},
    ]
    cache = analyze(events)["cache"]
    assert cache["miss_tokens"]["idle_expired"] == 50000
    assert cache["miss_tokens"]["secondary_invalidation"] == 40000
    assert cache["miss_tokens"]["prefix_changed"] == 0


def test_turn_tracking_without_turn_field():
    events = [
        {"type": "UserInput"},
        {"type": "TurnStarted"},
        _usage(None, 200000, 199000),
        _usage(None, 150000, 100000),
        {"type": "CacheBreak", "cause": "payload-fold"},
        _usage(None, 152000, 110000),
        {"type": "CacheBreak", "cause": "retention-demoted"},
        {"type": "UserInput"},
        {"type": "TurnStarted"},
        _usage(None, 160000, 159000),
    ]
    for event in events:
        if event.get("type") == "TurnUsage":
            event.pop("turn", None)
    steps = collect_steps(events)
    assert [step.turn for step in steps] == [1, 1, 1, 2]
    cache = analyze(events)["cache"]
    assert cache["miss_tokens"]["active_fold"] == 50000
    assert cache["miss_tokens"]["secondary_invalidation"] == 40000


def test_hit_rates_include_compaction_calls():
    events = [
        {"type": "TurnStarted", "turn": 1},
        _usage(1, 10000, 9000),
        _usage(2, 10000, 9500),
        {
            "type": "TurnUsage",
            "turn": 3,
            "call_in_turn": 0,
            "input_tokens": 50000,
            "output_tokens": 1000,
            "cache_read_input_tokens": 0,
            "model": "deepseek-v4.1-flash-1214",
            "recovery": False,
            "compaction": True,
            "cache_read_reported": True,
        },
    ]
    cache = analyze(events)["cache"]
    assert abs(cache["main_loop_hit_rate"] - 18500 / 20000) < 1e-9
    assert abs(cache["all_inclusive_hit_rate"] - 18500 / 70000) < 1e-9
    assert cache["all_inclusive_input"] == 70000
    assert cache["all_inclusive_cache_read"] == 18500
    assert cache["miss_tokens"]["compaction_summary"] == 50000
    assert cache["miss_counts"]["compaction_summary"] == 0
    assert cache["compaction_calls"] == 1
    assert cache["compaction_summary_hit_rate"] == 0.0
    assert cache["policy_miss_tokens"] == 50000
    assert cache["avoidable_miss_tokens"] == 0
    text = format_report(["log.jsonl"], analyze(events))
    assert (
        "compaction_summary: 50000 tokens (0 steps, 1 compaction calls)" in text
    )
    assert "compaction summary hit rate: 0.00% (0 / 50000 input tokens)" in text
    legacy = [
        {"type": "TurnUsage", "turn": 1, "input_tokens": 50000, "output_tokens": 10,
         "cache_read_input_tokens": 0, "model": "x", "compaction": True},
    ]
    old_cache = analyze(legacy)["cache"]
    assert old_cache["compaction_reported_calls"] == 0
    assert old_cache["compaction_summary_hit_rate"] is None
    assert old_cache["miss_tokens"]["compaction_summary"] == 0
    old_text = format_report(["log.jsonl"], analyze(legacy))
    assert "reported 0/1 compaction calls" in old_text
    assert "compaction_summary: n/a (0 reported of 1 compaction calls)" in old_text


def test_bash_command_chain_queries():
    assert bash_command_succeeded("cd /work && sed -n '1,20p' a.rs && grep -n \"x\" b.rs", 1, True)
    assert bash_command_succeeded("cd /work && grep -rn foo crates/ 2>/dev/null", 1, True)
    assert bash_command_succeeded("grep -rn foo crates/ 2>/dev/null", 1, True)
    assert bash_command_succeeded("cd /work && echo hi &>/dev/null && grep pat f", 1, True)
    assert bash_command_succeeded("cd /work && grep pat f < data", 1, True)
    assert bash_command_succeeded("cd /work && grep pat f > out", 1, True)
    assert bash_command_succeeded("cd /work && grep pat f 2>&1", 1, True)
    assert bash_command_succeeded("cd /work && git diff --exit-code", 1, True)
    assert not bash_command_succeeded("cd /missing && grep pat file", 1, False)
    assert not bash_command_succeeded("cd /work && grep pat file &", 1, True)
    assert not bash_command_succeeded("cd /work && sed -n '1,2p' a.rs && rm b", 1, True)
    assert not bash_command_succeeded("cd $DIR && grep pat file", 1, True)
    assert not bash_command_succeeded("cd /work && grep '[' file", 2, True)
    assert strip_trailing_null_redirect("foo 12>/dev/null") == "foo 12"
    assert strip_trailing_null_redirect("foo2>/dev/null") == "foo2"
    assert strip_trailing_null_redirect("grep pat f 2>/dev/null") == "grep pat f"
    assert not has_background_ampersand("echo hi &>/dev/null")
    assert not has_background_ampersand("echo hi >&2")
    assert has_background_ampersand("echo hi &")


def test_bash_chain_requires_safe_stages():
    for command in (
        "cd . && false && grep x README.md",
        "grep a f1 && grep b f2",
        "echo hi && test -f f && grep x f",
        "ls src && [ -d x ] && grep pat f",
        "cd /work && rg pat && grep x f",
        "cat f && diff a b && grep x f",
        "cd /work && cargo check && grep x f",
        "cd /work && python3 script.py && grep x f",
        "echo hi & false && grep x f",
        "cat missing 2>/dev/null && grep x f",
        "sed -n '1q1' f && grep x f",
        "sed -e '1q1' f && grep x f",
        "sed -ne'1q1' f && grep x f",
        "sed -f script.sed f && grep x f",
        "echo hi 2>/dev/null > /nonexistent/f && grep x f",
    ):
        assert not bash_command_succeeded(command, 1, True), command
    for command in (
        "cd /dir && sed -n '1,20p' a.rs && grep -n \"x\" b.rs 2>/dev/null",
        "git status --short && GIT_PAGER=cat git log --oneline -3 && grep pat f",
        "GIT_PAGER=cat git log --oneline && grep pat f",
        "sed --quiet '1,20p' f && grep pat f",
        "true && pwd && echo hi && printf x && grep pat f",
        "echo hi 2>&1 && grep pat f",
        "cat f && head -1 f && tail -1 f && wc -l f && nl f && stat f && grep pat f",
        "ls src && cd sub && grep pat f",
        "false ; grep pat f",
    ):
        assert bash_command_succeeded(command, 1, True), command


def test_reuse_counts_recall_rerun_and_args():
    events = [
        {"type": "TurnStarted", "turn": 1},
        {"type": "ToolCall", "call_id": "a", "tool": "bash", "input": {"command": "ls"}},
        {"type": "ToolResult", "call_id": "a", "duration_ms": 10, "output": {"stdout": "x" * 400, "success": True}},
        {"type": "PayloadFolds", "folds": [{"block_ref": "result:a", "decision": "fold"}]},
        {"type": "TurnStarted", "turn": 2},
        {"type": "ToolCall", "call_id": "w", "tool": "write", "input": {"path": "f", "content": "y" * 800}},
        {"type": "PayloadFolds", "folds": [{"block_ref": "args:w", "decision": "fold"}]},
        {"type": "ToolResult", "call_id": "w", "duration_ms": 10, "output": {"bytes": 10, "success": True}},
        {"type": "ToolCall", "call_id": "r", "tool": "conversation_search", "input": {"call_id": "a"}},
        {"type": "TurnStarted", "turn": 3},
        {"type": "ToolCall", "call_id": "e", "tool": "bash", "input": {"command": "git status"}},
        {"type": "ToolResult", "call_id": "e", "duration_ms": 10, "output": {"stdout": "z" * 200, "success": True}},
        {"type": "PayloadFolds", "folds": [{"block_ref": "result:e", "decision": "fold"}]},
        {"type": "ToolCall", "call_id": "e2", "tool": "bash", "input": {"command": "git status"}},
        {"type": "CompactionBoundary", "duration_ms": 50},
        {"type": "ContextRecall"},
        _usage(3, 10000, 9000),
    ]
    reuse = analyze(events)["reuse"]
    assert reuse["folded_payloads"] == 3
    expected_tokens = (
        estimate_tokens({"stdout": "x" * 400, "success": True})
        + estimate_tokens({"path": "f", "content": "y" * 800})
        + estimate_tokens({"stdout": "z" * 200, "success": True})
    )
    assert reuse["folded_tokens"] == expected_tokens
    assert reuse["folded_recalled"] == 1
    assert reuse["folded_reran"] == 1
    assert reuse["folded_recall_rate"] == 1 / 3
    assert reuse["folded_rerun_rate"] == 1 / 3
    assert reuse["original_residency_integral"] == expected_tokens
    # Folded through turn 3: a for 3 turns, w for 2, e for 1.
    assert reuse["folded_savings_integral"] == (
        estimate_tokens({"stdout": "x" * 400, "success": True}) * 3
        + estimate_tokens({"path": "f", "content": "y" * 800}) * 2
        + estimate_tokens({"stdout": "z" * 200, "success": True}) * 1
    )
    assert reuse["compaction_window_recalls"] == 1
    assert reuse["per_compaction_recalls"] == [1]


def test_recall_requires_search_call():
    events = [
        {"type": "ToolCall", "call_id": "q", "tool": "bash", "input": {"command": "ls"}},
        {"type": "ToolResult", "call_id": "q", "duration_ms": 1, "output": {"stdout": "x", "success": True}},
        {"type": "PayloadFolds", "folds": [{"block_ref": "result:q", "decision": "fold"}]},
        {"type": "ToolCall", "call_id": "other", "tool": "bash", "input": {"command": "echo query"}},
        {"type": "ToolResult", "call_id": "other", "duration_ms": 1, "output": {"stdout": "query", "success": True}},
    ]
    reuse = analyze(events)["reuse"]
    assert reuse["folded_payloads"] == 1
    assert reuse["folded_recalled"] == 0
    assert reuse["folded_reran"] == 0
    events.append({"type": "ToolCall", "call_id": "s", "tool": "conversation_search", "input": {"call_id": "q"}})
    recalled = analyze(events)["reuse"]
    assert recalled["folded_recalled"] == 1
    assert recalled["folded_reran"] == 0


def test_reuse_separates_residency_periods():
    events = [
        {"type": "TurnStarted", "turn": 1},
        {"type": "ToolCall", "call_id": "a", "tool": "bash", "input": {"command": "ls"}},
        {"type": "ToolResult", "call_id": "a", "duration_ms": 1,
         "output": {"stdout": "data", "success": True}},
        {"type": "TurnStarted", "turn": 2},
        {"type": "TurnStarted", "turn": 3},
        {"type": "PayloadFolds", "folds": [{"block_ref": "result:a", "decision": "fold"}]},
        {"type": "TurnStarted", "turn": 4},
        _usage(4, 10000, 9000),
    ]
    reuse = analyze(events)["reuse"]
    tokens = estimate_tokens({"stdout": "data", "success": True})
    assert reuse["original_residency_integral"] == tokens * 2
    assert reuse["folded_savings_integral"] == tokens * 2


def test_reuse_tracks_turns_without_stated_numbers():
    events = [
        {"type": "UserInput"},
        {"type": "ToolCall", "call_id": "a", "tool": "bash", "input": {"command": "ls"}},
        {"type": "ToolResult", "call_id": "a", "duration_ms": 1,
         "output": {"stdout": "data", "success": True}},
        {"type": "TurnStarted"},
        {"type": "UserInput"},
        {"type": "TurnStarted"},
        {"type": "PayloadFolds", "folds": [{"block_ref": "result:a", "decision": "fold"}]},
        {"type": "UserInput"},
        {"type": "TurnStarted"},
        _usage(None, 10000, 9000),
    ]
    reuse = analyze(events)["reuse"]
    tokens = estimate_tokens({"stdout": "data", "success": True})
    assert reuse["original_residency_integral"] == tokens
    assert reuse["folded_savings_integral"] == tokens * 2


def test_legacy_ref_counts_as_result():
    events = [
        {"type": "TurnStarted", "turn": 1},
        {"type": "ToolCall", "call_id": "legacy", "tool": "bash", "input": {"command": "ls"}},
        {"type": "ToolResult", "call_id": "legacy", "duration_ms": 1, "output": {"stdout": "data", "success": True}},
        {"type": "PayloadFolds", "folds": [{"block_ref": "legacy", "decision": "fold"}]},
    ]
    reuse = analyze(events)["reuse"]
    assert reuse["folded_payloads"] == 1
    assert reuse["folded_tokens"] == estimate_tokens({"stdout": "data", "success": True})


def test_health_splits_time_and_failures():
    events = [
        {"type": "ModelStepTiming", "total_ms": 500},
        {"type": "CompactionBoundary", "duration_ms": 250},
        {"type": "ToolCall", "call_id": "ok", "tool": "bash", "input": {"command": "true"}},
        {"type": "ToolResult", "call_id": "ok", "duration_ms": 70, "output": {"exit_code": 0, "success": True}},
        {"type": "ToolCall", "call_id": "grep", "tool": "bash", "input": {"command": "grep needle file"}},
        {"type": "ToolResult", "call_id": "grep", "duration_ms": 10, "output": {"exit_code": 1, "success": False}},
        {"type": "ToolCall", "call_id": "quiet", "tool": "bash", "input": {"command": "git -C repo diff --quiet"}},
        {"type": "ToolResult", "call_id": "quiet", "duration_ms": 10, "output": {"exit_code": 1, "success": False}},
        {"type": "ToolCall", "call_id": "chain", "tool": "bash", "input": {"command": "cat missing && grep needle missing"}},
        {"type": "ToolResult", "call_id": "chain", "duration_ms": 10,
         "output": {"exit_code": 1, "success": False, "stderr": ""}},
        {"type": "ToolCall", "call_id": "env", "tool": "bash", "input": {"command": "FOO=1 grep absent file"}},
        {"type": "ToolResult", "call_id": "env", "duration_ms": 10, "output": {"exit_code": 1, "success": False}},
        {"type": "ToolCall", "call_id": "refused", "tool": "bash", "input": {"command": "rm x"}},
        {"type": "ToolResult", "call_id": "refused", "duration_ms": 0,
         "output": {"success": False, "not_run": True}},
        {"type": "ToolCall", "call_id": "bad", "tool": "bash", "input": {"command": "cat absent"}},
        {"type": "ToolResult", "call_id": "bad", "duration_ms": 20,
         "output": {"success": False, "exit_code": 2}},
        {"ts": 100, "type": "PermissionAsked", "call_id": "p"},
        {"ts": 175, "type": "PermissionDecision", "call_id": "p", "validator": "protected_path"},
    ]
    health = analyze(events)["health"]
    assert health["model_ms"] == 500
    assert health["tool_ms"] == 130
    assert health["compaction_ms"] == 250
    assert health["permission_wait_ms"] == 75
    assert health["tool_calls"] == 7
    assert health["tool_failures"] == 1
    assert health["tool_failure_rate"] == 1 / 7
    assert health["permission_validators"] == {"protected_path": 1}


def test_text_report_marks_unknown():
    text = format_report(["empty.jsonl"], analyze([]))
    assert "main-loop steps: 0" in text
    assert "new_append: n/a" in text
    assert "avoidable misses total: n/a" in text
    assert "folded payloads: 0 (n/a tokens)" in text
    populated = format_report(
        ["log.jsonl"],
        analyze(
            [
                _usage(1, 10000, 9000),
                _usage(2, 30000, 1000),
                {"type": "CacheBreak", "cause": "system-prompt-changed"},
            ]
        ),
    )
    assert "prefix_changed: 9000 tokens" in populated
    assert "compaction-window recalls" in populated
    assert "tool failures: n/a (0 of 0)" in populated


def test_cli_reports_json_and_missing_file():
    with tempfile.TemporaryDirectory() as directory:
        path = _write_log(directory, [_usage(1, 10000, 9000), _usage(2, 12000, 10000)])
        out = Path(directory) / "report.json"
        with open(out, "w", encoding="utf-8") as handle:
            saved, sys.stdout = sys.stdout, handle
            try:
                code = main([path, "--json"])
            finally:
                sys.stdout = saved
        assert code == 0
        data = json.loads(out.read_text())
        assert data["cache"]["steps"] == 2
        errors = io.StringIO()
        with contextlib.redirect_stderr(errors):
            missing = main([str(Path(directory) / "absent.jsonl")])
        assert missing == 1
        assert "missing session log" in errors.getvalue()


def test_avoidable_ceiling_split():
    events = [
        _usage(1, 10000, 9000),
        _usage(2, 12000, 10001),
        _usage(3, 14000, 2000),
        {"type": "CacheBreak", "cause": "unknown"},
        _usage(4, 16000, 3000),
    ]
    cache = analyze(events)["cache"]
    assert cache["policy_miss_tokens"] == 0
    assert cache["avoidable_miss_tokens"] == 21000
    assert cache["first_seen_tokens"] == 6999
    assert abs(cache["main_loop_hit_rate"] - 24001 / 52000) < 1e-9
    assert abs(cache["hit_rate_ceiling"] - (1 - 6999 / 52000)) < 1e-9
    assert abs(cache["ceiling_gap"] - 21000 / 52000) < 1e-9
    report = analyze(events)
    assert report["all_sessions"]["sessions"] == 1
    assert report["all_sessions"]["ceiling_gap"] == cache["ceiling_gap"]


def test_child_resume_discovered():
    with tempfile.TemporaryDirectory() as root:
        sessions = Path(root) / "sessions"
        parent_dir = sessions / "parent-session"
        child_dir = sessions / "child-session"
        parent_dir.mkdir(parents=True)
        child_dir.mkdir(parents=True)
        parent_events = [
            {"type": "SubagentSpawn", "child_session_id": "child-session"},
            _usage(1, 10000, 9000),
        ]
        with open(parent_dir / "log.jsonl", "w", encoding="utf-8") as handle:
            handle.write(json.dumps({"session": "parent-session", "event": parent_events[0]}) + "\n")
            handle.write(json.dumps({"session": "parent-session", "event": parent_events[1]}) + "\n")
        child_events = [
            {"type": "ChildDelegated", "parent_session_id": "parent-session", "subagent_type": "general-purpose"},
            {"type": "UserInput", "text": "first run"},
            {"type": "TurnStarted", "turn": 1},
            _usage(1, 50000, 10000),
            _usage(1, 52000, 50000),
            {"type": "RunCompleted"},
            {"type": "UserInput", "text": "resume"},
            {"type": "TurnStarted", "turn": 1},
            _usage(1, 55000, 20000),
        ]
        with open(child_dir / "log.jsonl", "w", encoding="utf-8") as handle:
            for index, event in enumerate(child_events):
                handle.write(json.dumps({"ts": 1000 + index, "event": event}) + "\n")
        parent_path = str(parent_dir / "log.jsonl")
        out = Path(root) / "report.json"
        with open(out, "w", encoding="utf-8") as handle:
            saved, sys.stdout = sys.stdout, handle
            try:
                code = main([parent_path, "--json"])
            finally:
                sys.stdout = saved
        assert code == 0
        report = json.loads(out.read_text())
        assert report["all_sessions"]["sessions"] == 2
        assert report["all_sessions"]["child_resume_shortfall"] == 32000
        assert report["all_sessions"]["avoidable_miss_tokens"] == 32000
        assert report["cache"]["child_resume_shortfall"] == 0
        text = format_report([parent_path], report)
        assert "Parent Main-Loop hit_rate_ceiling" in text
        assert "All-Sessions hit_rate_ceiling" in text
        assert "All-Sessions child_resume_shortfall: 32000 tokens" in text


def test_discover_child_by_parent():
    with tempfile.TemporaryDirectory() as root:
        sessions = Path(root) / "sessions"
        parent_dir = sessions / "parent-session"
        child_dir = sessions / "child-session"
        other_dir = sessions / "other-child"
        for directory in (parent_dir, child_dir, other_dir):
            directory.mkdir(parents=True)
        parent_log = parent_dir / "log.jsonl"
        parent_log.write_text(
            json.dumps({"session": "parent-session", "event": {"type": "UserInput", "text": "hi"}}) + "\n",
            encoding="utf-8",
        )
        (child_dir / "log.jsonl").write_text(
            json.dumps(
                {
                    "session": "child-session",
                    "event": {"type": "ChildDelegated", "parent_session_id": "parent-session"},
                }
            )
            + "\n",
            encoding="utf-8",
        )
        (other_dir / "log.jsonl").write_text(
            json.dumps(
                {
                    "session": "other-child",
                    "event": {"type": "ChildDelegated", "parent_session_id": "other-session"},
                }
            )
            + "\n",
            encoding="utf-8",
        )
        found = discover_child_logs(str(parent_log), [{"type": "UserInput"}])
        assert found == [str(child_dir / "log.jsonl")]


def test_child_resume_turn_reset():
    events = [
        {"type": "ChildDelegated", "parent_session_id": "parent"},
        {"type": "TurnStarted", "turn": 2},
        _usage(2, 50000, 10000),
        {"type": "TurnStarted", "turn": 1},
        _usage(1, 52000, 10000),
    ]
    cache = analyze(events)["cache"]
    assert cache["child_resume_shortfall"] == 40000
    assert cache["avoidable_miss_tokens"] == 40000


def test_parent_completion_not_resume():
    events = [
        {"type": "UserInput", "text": "hi"},
        {"type": "TurnStarted", "turn": 1},
        _usage(1, 50000, 10000),
        {"type": "RunCompleted"},
        _usage(2, 52000, 20000),
    ]
    cache = analyze(events)["cache"]
    assert cache["child_resume_shortfall"] == 0
    assert cache["miss_tokens"]["new_append"] == 30000


def test_child_resume_before_policy():
    events = [
        {"type": "ChildDelegated", "parent_session_id": "parent"},
        {"type": "TurnStarted", "turn": 1},
        _usage(1, 50000, 10000),
        {"type": "RunCompleted"},
        {"type": "CompactionBoundary"},
        {"type": "TurnStarted", "turn": 1},
        _usage(1, 50100, 49900),
        {"type": "CacheBreak", "cause": "payload-fold"},
    ]
    cache = analyze(events)["cache"]
    assert cache["child_resume_shortfall"] == 100
    assert cache["policy_miss_tokens"] == 0
    assert cache["avoidable_miss_tokens"] == 100
    assert cache["miss_counts"]["new_append"] == 1


def test_reasoning_strip_is_prefix_change():
    events = [
        {"type": "TurnStarted", "turn": 1},
        _usage(1, 200000, 199000),
        _usage(2, 150000, 60000),
        {"type": "CacheBreak", "cause": "turn-reasoning-strip"},
    ]
    cache = analyze(events)["cache"]
    assert cache["miss_tokens"]["prefix_changed"] == 90000
    assert cache["miss_counts"]["prefix_changed"] == 1


if __name__ == "__main__":
    from test_runner import run

    sys.exit(run("context-metrics", dict(globals())))
