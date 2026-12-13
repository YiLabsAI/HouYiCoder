#!/usr/bin/env python3
"""Scan all production Rust declarations for banned jargon, restricted words,
and RFC 430 pseudo-getter shapes. The output feeds the rename inventory the
architecture review approves before a batch refactor.

Unlike check_identifier_words.py, which gates only new declarations, this
script scans the whole tree so pre-existing debt is visible. Exit 0 always;
the report goes to stdout.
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
)


def _grep_declarations() -> list[tuple[str, int, str, str]]:
    """Yield (path, lineno, name, line_text) for every declaration in crates."""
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
        for m in DECL_RE.finditer(text):
            name = m.group(1)
            results.append((path, int(lineno_s), name, text.strip()))
    return results


def main() -> int:
    decls = _grep_declarations()
    if not decls:
        print("scan_naming_debt: no declarations found (git grep unavailable)")
        return 0

    banned = []
    restricted = []
    rfc430 = []

    for path, lineno, name, text in decls:
        for word, replacement, reason in banned_hits(name):
            banned.append((path, lineno, name, word, replacement, reason))
        for word, contract in restricted_hits(name):
            restricted.append((path, lineno, name, word, contract))
        is_fn = text.lstrip().startswith("fn ")
        if is_fn and not name.startswith("test_"):
            if has_get_prefix(name):
                rfc430.append((path, lineno, name, "get_ prefix"))
            if ends_with_of(name):
                rfc430.append((path, lineno, name, "_of suffix"))
            if ends_with_for_lookup(name):
                rfc430.append((path, lineno, name, "_for lookup"))
            if has_await_prefix(name):
                rfc430.append((path, lineno, name, "await_ prefix"))

    print("=== Naming Debt Inventory (pre-existing) ===")
    print()
    print(f"Banned jargon ({len(banned)} hits):")
    for path, lineno, name, word, replacement, reason in banned[:50]:
        print(f"  {path}:{lineno} {name} -- {word} ({reason}) -> {replacement}")
    if len(banned) > 50:
        print(f"  ... and {len(banned) - 50} more")
    print()
    print(f"Restricted words ({len(restricted)} hits):")
    for path, lineno, name, word, contract in restricted[:50]:
        print(f"  {path}:{lineno} {name} -- {word} ({contract})")
    if len(restricted) > 50:
        print(f"  ... and {len(restricted) - 50} more")
    print()
    print(f"RFC 430 violations ({len(rfc430)} hits):")
    for path, lineno, name, rule in rfc430[:50]:
        print(f"  {path}:{lineno} {name} -- {rule}")
    if len(rfc430) > 50:
        print(f"  ... and {len(rfc430) - 50} more")
    return 0


if __name__ == "__main__":
    sys.exit(main())
