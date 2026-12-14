#!/usr/bin/env python3
"""Incremental identifier naming gate.

Scans Rust code ADDED by the current change (working tree relative to the dev
merge-base) for banned jargon and for RFC 430 pseudo-getter shapes. Exit 1
blocks the commit; exit 0 with restricted-word reminders passes.

Checked on added lines:
  - every identifier token in production .rs files (declarations, enum
    variants, struct fields, generic parameters, and local bindings) and every
    declaration in test .rs files against BANNED_WORDS -> ERROR
  - the wire stem outside a wire-protocol context -> ERROR
  - a non-test fn with a get_ prefix (C-GETTER) -> ERROR
  - a fn ending in _of (severed pseudo-getter) -> ERROR
  - a fn ending in _for as a pure lookup, except the standard relational
    idioms (wait_for, search_for, poll_for, sleep_for) -> ERROR
  - an async/plain fn starting with await_ -> ERROR
  - a declaration word in RESTRICTED_WORDS -> reminder, exit 0
"""
import re
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from rules.identifiers import (  # noqa: E402
    DECL_RE,
    TOKEN_RE,
    banned_hits,
    ends_with_for_lookup,
    ends_with_of,
    has_await_prefix,
    has_get_prefix,
    restricted_hits,
    strip_comments_and_strings,
)
from rules.paths import is_test_file  # noqa: E402

REPO_ROOT = Path(__file__).resolve().parent.parent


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


def _clean_file_lines(path: str, file_cache: dict[str, list[str] | None]) -> list[str] | None:
    if path not in file_cache:
        full = REPO_ROOT / path
        if full.is_file():
            try:
                src = full.read_text(encoding="utf-8")
                file_cache[path] = strip_comments_and_strings(src).splitlines()
            except OSError:
                file_cache[path] = None
        else:
            file_cache[path] = None
    return file_cache[path]


def _added_clean_lines(diff: str):
    """Yield (path, lineno, clean_text) for added lines, using whole-file
    comment and multi-line string stripping when the file exists on disk."""
    file_cache: dict[str, list[str] | None] = {}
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
            if path is not None and path.endswith(".rs"):
                clean_lines = _clean_file_lines(path, file_cache)
                if clean_lines is not None and 1 <= lineno <= len(clean_lines):
                    text = clean_lines[lineno - 1]
                else:
                    text = strip_comments_and_strings(line[1:])
                yield path, lineno, text
            lineno += 1
        elif line.startswith("-"):
            continue
        else:
            lineno += 1


def _added_declarations(diff: str):
    """Yield (path, lineno, name, is_fn) for declarations on added lines."""
    for path, lineno, text in _added_clean_lines(diff):
        for m in DECL_RE.finditer(text):
            yield path, lineno, m.group(2), m.group(1) == "fn"


def _added_production_tokens(diff: str):
    """Yield (path, lineno, token) for every identifier token on added lines of
    production .rs files (covers enum variants, struct fields, type parameters,
    and local bindings)."""
    for path, lineno, text in _added_clean_lines(diff):
        if is_test_file(path):
            continue
        for m in TOKEN_RE.finditer(text):
            yield path, lineno, m.group(0)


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
    for path, lineno, token in _added_production_tokens(diff):
        for word, replacement, reason in banned_hits(token):
            key = (path, lineno, token, word)
            if key in seen:
                continue
            seen.add(key)
            errors.append(
                f"{path}:{lineno}: ERROR: banned word '{word}' in '{token}' "
                f"-- {replacement} ({reason})"
            )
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
