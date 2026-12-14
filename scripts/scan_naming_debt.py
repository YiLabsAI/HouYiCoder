#!/usr/bin/env python3
"""Scan production Rust declarations for banned jargon, restricted words, and
RFC 430 pseudo-getter shapes. The output feeds the rename inventory the
architecture review approves before a batch refactor.

Unlike check_identifier_words.py, which gates only new declarations, this
script scans the whole tree so pre-existing debt is visible. It excludes test
files and reports each hit's visibility and repository-wide reference count so
the inventory can be prioritized. Exit 0 always; the report goes to stdout.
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
_ATTRIBUTE = re.compile(r"#\[[^\]]*\]")


def _production_rs_files() -> list[str]:
    try:
        out = subprocess.run(
            ["git", "ls-tree", "-r", "--name-only", "HEAD", "crates"],
            capture_output=True,
            text=True,
            cwd=str(REPO_ROOT),
            timeout=60,
        ).stdout.splitlines()
    except (OSError, subprocess.SubprocessError, subprocess.TimeoutExpired):
        return []
    return [p for p in out if p.endswith(".rs") and not is_test_file(p)]


def _scan_banned_tokens(paths: list[str]) -> list[tuple[str, int, str, str, str, str]]:
    """Yield (path, lineno, token, word, replacement, reason) across every
    identifier token in production .rs files (declarations, enum variants,
    struct fields, generic parameters, and local bindings)."""
    hits: list[tuple[str, int, str, str, str, str]] = []
    seen: set[tuple[str, int, str, str]] = set()
    for rel in paths:
        try:
            src = (REPO_ROOT / rel).read_text(encoding="utf-8")
        except OSError:
            continue
        clean = strip_comments_and_strings(src)
        for lineno, line in enumerate(clean.splitlines(), 1):
            for m in TOKEN_RE.finditer(line):
                token = m.group(0)
                for word, replacement, reason in banned_hits(token):
                    key = (rel, lineno, token, word)
                    if key not in seen:
                        seen.add(key)
                        hits.append((rel, lineno, token, word, replacement, reason))
    return hits


def _grep_declarations() -> list[tuple[str, int, str, str, str, str]]:
    """Yield (path, lineno, keyword, name, visibility, line_text)."""
    try:
        out = subprocess.run(
            ["git", "grep", "-n", "-I", "-P", DECL_RE.pattern, "--", "crates"],
            capture_output=True,
            text=True,
            cwd=str(Path(__file__).resolve().parent.parent),
            timeout=120,
        ).stdout
    except (OSError, subprocess.SubprocessError, subprocess.TimeoutExpired):
        return []
    results = []
    for line in out.splitlines():
        parts = line.split(":", 2)
        if len(parts) < 3:
            continue
        path, lineno_s, text = parts
        if is_test_file(path):
            continue
        stripped_line = strip_comments_and_strings(text)
        for m in DECL_RE.finditer(stripped_line):
            prefix = text[: m.start(1)]
            results.append(
                (path, int(lineno_s), m.group(1), m.group(2), _visibility(prefix), text)
            )
    return results


def _visibility(prefix: str) -> str:
    """The declared item's visibility from the text before its keyword.

    Attributes and comments are removed first, so `#[inline] pub fn` and
    `/* note */ pub fn` read as pub. `pub(self)` is private and `pub(in path)`
    is path-restricted.
    """
    cleaned = _ATTRIBUTE.sub(" ", prefix)
    cleaned = strip_comments_and_strings(cleaned).strip()
    if "pub(self)" in cleaned:
        return "private"
    if "pub(in " in cleaned:
        return "pub(in path)"
    if cleaned.endswith("pub(crate)") or cleaned.endswith("pub(super)"):
        return "pub(crate)"
    if cleaned.endswith("pub"):
        return "pub"
    return "private"


def _reference_count(name: str) -> int | None:
    """How many times a name appears across the crates, or None on failure.

    A failed lookup is unknown, not zero: printing zero would read as "no
    references" and skew the rename priority.
    """
    try:
        out = subprocess.run(
            ["git", "grep", "-c", "-w", "-I", "--", name, "crates"],
            capture_output=True,
            text=True,
            cwd=str(Path(__file__).resolve().parent.parent),
            timeout=60,
        ).stdout
    except (OSError, subprocess.SubprocessError, subprocess.TimeoutExpired):
        return None
    total = 0
    for line in out.splitlines():
        parts = line.rsplit(":", 1)
        if len(parts) == 2 and parts[1].isdigit():
            total += int(parts[1])
    return total


def main() -> int:
    decls = _grep_declarations()
    if not decls:
        print("scan_naming_debt: no declarations found (git grep unavailable)")
        return 0

    banned = _scan_banned_tokens(_production_rs_files())
    restricted = []
    rfc430 = []

    for path, lineno, keyword, name, visibility, _text in decls:
        for word, contract in restricted_hits(name):
            restricted.append(
                (path, lineno, name, visibility, word, contract)
            )
        if keyword == "fn" and not name.startswith("test_"):
            rule = None
            if has_get_prefix(name):
                rule = "get_ prefix"
            elif ends_with_of(name):
                rule = "_of suffix"
            elif ends_with_for_lookup(name):
                rule = "_for lookup"
            elif has_await_prefix(name):
                rule = "await_ prefix"
            if rule:
                rfc430.append((path, lineno, name, visibility, rule))

    print("=== Naming Debt Inventory (pre-existing production code) ===")
    print()
    print(f"Banned jargon ({len(banned)} hits):")
    for path, lineno, name, word, replacement, reason in banned[:80]:
        count = _reference_count(name)
        refs = "unknown" if count is None else str(count)
        print(
            f"  {path}:{lineno} {name} -- {word} ({reason}) "
            f"-> {replacement} [refs={refs}]"
        )
    if len(banned) > 80:
        print(f"  ... and {len(banned) - 80} more")
    print()
    print(f"Restricted words ({len(restricted)} hits):")
    for path, lineno, name, visibility, word, contract in restricted[:80]:
        count = _reference_count(name)
        refs = "unknown" if count is None else str(count)
        print(
            f"  {path}:{lineno} {visibility} {name} -- {word} ({contract}) "
            f"[refs={refs}]"
        )
    if len(restricted) > 80:
        print(f"  ... and {len(restricted) - 80} more")
    print()
    print(f"RFC 430 violations ({len(rfc430)} hits):")
    for path, lineno, name, visibility, rule in rfc430[:80]:
        count = _reference_count(name)
        refs = "unknown" if count is None else str(count)
        print(f"  {path}:{lineno} {visibility} {name} -- {rule} [refs={refs}]")
    if len(rfc430) > 80:
        print(f"  ... and {len(rfc430) - 80} more")
    return 0


if __name__ == "__main__":
    sys.exit(main())