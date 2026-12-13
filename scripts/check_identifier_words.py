#!/usr/bin/env python3
"""Incremental identifier naming gate.

Scans Rust declarations ADDED by the current change (working tree relative to
the dev merge-base) for banned jargon and for RFC 430 pseudo-getter shapes.
Exit 1 blocks the commit; exit 0 with restricted-word reminders passes.

Checked on each added declaration (fn, struct, enum, trait, const, static,
type, mod):
  - a word in BANNED_WORDS (vocabulary.py Tier 1) -> ERROR
  - the wire stem outside a wire-protocol context -> ERROR
  - a non-test fn with a get_ prefix (C-GETTER) -> ERROR
  - a name ending in _of (severed pseudo-getter) -> ERROR
  - a fn ending in _for as a pure lookup, except the standard relational
    idioms (wait_for, search_for, poll_for, sleep_for) -> ERROR
  - a word in RESTRICTED_WORDS -> reminder, exit 0

Struct fields and enum variants are not parsed by this revision; the
declaration regex covers the names a reader meets at the module boundary.
"""
import re
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from rules.identifiers import (  # noqa: E402
    DECL_RE,
    banned_hits,
    ends_with_for_lookup,
    ends_with_of,
    has_await_prefix,
    has_get_prefix,
    restricted_hits,
    strip_comments_and_strings,
)


def _diff(base: str) -> str:
    try:
        return subprocess.run(
            ["git", "diff", "-U0", base, "--", "crates"],
            capture_output=True,
            text=True,
            cwd=str(Path(__file__).resolve().parent.parent),
            timeout=60,
        ).stdout
    except (OSError, subprocess.SubprocessError, subprocess.TimeoutExpired):
        return ""


_HUNK = re.compile(r"^@@ -\d+(?:,\d+)? \+(\d+)(?:,\d+)? @@")


def _added_declarations(diff: str):
    """Yield (path, lineno, name, is_fn) for declarations on added lines."""
    path = None
    lineno = 0
    for line in diff.splitlines():
        if line.startswith("+++ b/"):
            path = line[6:]
            lineno = 0
            continue
        if line.startswith("@@"):
            m = _HUNK.match(line)
            if m:
                lineno = int(m.group(1))
            continue
        if line.startswith("+") and not line.startswith("+++"):
            text = strip_comments_and_strings(line[1:])
            for m in DECL_RE.finditer(text):
                keyword = m.group(1)
                name = m.group(2)
                if path is not None:
                    yield path, lineno, name, keyword == "fn"
            lineno += 1
        elif line.startswith("-"):
            continue
        else:
            lineno += 1


def main() -> int:
    try:
        base = subprocess.run(
            ["git", "merge-base", "HEAD", "dev"],
            capture_output=True,
            text=True,
            cwd=str(Path(__file__).resolve().parent.parent),
        ).stdout.strip()
    except (OSError, subprocess.SubprocessError):
        base = ""
    if not base:
        # Not on a dev-based branch or dev absent: nothing incremental to gate.
        print("check_identifier_words: no dev merge-base; skipping")
        return 0
    diff = _diff(base)
    if not diff:
        return 0
    errors: list[str] = []
    reminders: list[str] = []
    seen: set[tuple] = set()
    for path, lineno, name, is_fn in _added_declarations(diff):
        for word, replacement, reason in banned_hits(name):
            key = (path, lineno, name, word)
            if key in seen:
                continue
            seen.add(key)
            errors.append(
                f"{path}:{lineno}: ERROR: banned word '{word}' in '{name}' "
                f"-- {replacement} ({reason})"
            )
        if is_fn and not name.startswith("test_"):
            if has_get_prefix(name):
                errors.append(
                    f"{path}:{lineno}: ERROR: fn '{name}' uses the get_ prefix "
                    f"(RFC 430 C-GETTER); name the field directly"
                )
            if ends_with_of(name):
                errors.append(
                    f"{path}:{lineno}: ERROR: fn '{name}' ends in _of "
                    f"(severed pseudo-getter); name the returned value"
                )
            if ends_with_for_lookup(name):
                errors.append(
                    f"{path}:{lineno}: ERROR: fn '{name}' ends in _for as a "
                    f"lookup; use the field name or a standard relational idiom"
                )
            if has_await_prefix(name):
                errors.append(
                    f"{path}:{lineno}: ERROR: async fn '{name}' uses the "
                    f"await_ prefix; the call site already awaits, so name "
                    f"the action (run, wait_for, recv)"
                )
        for word, contract in restricted_hits(name):
            reminders.append(
                f"{path}:{lineno}: [RestrictedWord] '{word}' in '{name}' "
                f"-- {contract}"
            )
    for line in reminders:
        print(line)
    if errors:
        for line in errors:
            print(line)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
