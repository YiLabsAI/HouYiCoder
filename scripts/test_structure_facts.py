#!/usr/bin/env python3
"""Regression tests for report_structure_facts base revision resolution."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import report_structure_facts as facts  # noqa: E402


def _resolve_with_git(merge_bases, head, explicit):
    original_merge = facts.merge_base
    original_head = facts.head_commit
    facts.merge_base = lambda reference: merge_bases.get(reference, "")
    facts.head_commit = lambda: head
    try:
        return facts.resolve_base(explicit)
    finally:
        facts.merge_base = original_merge
        facts.head_commit = original_head


def test_base_explicit_wins():
    assert _resolve_with_git({"dev": "def", "@{u}": "up"}, "def", "origin/main") == "origin/main"


def test_base_dev_matches_head_falls_back():
    assert _resolve_with_git({"dev": "abc", "@{u}": "up"}, "abc", None) == "up"


def test_base_dev_ahead_keeps_merge_base():
    assert _resolve_with_git({"dev": "abc", "@{u}": "up"}, "def", None) == "abc"


def test_base_without_upstream_keeps_dev_base():
    assert _resolve_with_git({"dev": "abc"}, "abc", None) == "abc"


def test_base_without_dev_resolves_head():
    assert _resolve_with_git({}, "", None) == "HEAD"


def test_args_base_parses():
    assert facts.parse_args(["--base", "origin/main"]).base == "origin/main"
    assert facts.parse_args([]).base is None


if __name__ == "__main__":
    from test_runner import run

    sys.exit(run("structure-facts", dict(globals())))
