#!/usr/bin/env python3
"""UI copy gate for the terminal client.

Scans production string literals under crates/houyicoder-tui/src and enforces
the UI copy canon recorded in AGENTS.md:

- outside the shared navigation module, a literal may not carry a
  hand-written "key to action" hint; hints go through the typed key-hint
  component so key names, glyph grades, and action words stay canonical;
- a literal may not spell a modifier chord in lowercase (ctrl+, shift+);
- user-visible copy may not use the banned words (kill, abort, ended) or
  their regular verb inflections. Single-token literals carrying an
  identifier separator (underscore, slash, colon, dot, hyphen, hash) are
  internal identifiers, wire method names, or protocol fields and are
  exempt; a bare word is not. Test files are not scanned.

Vocabulary lives in scripts/rules/vocabulary.py so the gate, the write-time
hook, and future checkers read one list.

Exit 0 when clean, 1 when any violation is reported.
"""
import re
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from rules.vocabulary import (  # noqa: E402
    UI_FORBIDDEN_WORDS,
    UI_HINT_FORBIDDEN_SUBSTRINGS,
    UI_LOWERCASE_CHORD_PREFIXES,
)

REPO = Path(__file__).resolve().parent.parent
UI_SRC = REPO / "crates" / "houyicoder-tui" / "src"
NAVIGATION_REL = "view/navigation.rs"

_IDENTIFIER_SHAPE = re.compile(r"^[A-Za-z0-9_./:#-]+$")
_IDENTIFIER_SEPARATORS = ("_", "/", ":", ".", "-", "#")
_WORD_PATTERNS = {
    word: re.compile(rf"(?i)\b{re.escape(word)}(?:s|es|ed|d|ing)?\b")
    for word in UI_FORBIDDEN_WORDS
}


def is_test_path(path: Path) -> bool:
    parts = path.parts
    if "tests" in parts:
        return True
    name = path.name
    return name == "tests.rs" or name.endswith("_tests.rs") or name == "test_harness.rs"


def string_literals(text: str) -> list[tuple[int, str]]:
    """Yield (line number, literal content) for every string literal.

    Comments and character literals are skipped so a quote inside prose or a
    char does not start a bogus string. Raw strings are read as one literal.
    """
    literals: list[tuple[int, str]] = []
    i = 0
    line = 1
    n = len(text)
    while i < n:
        c = text[i]
        if c == "\n":
            line += 1
            i += 1
            continue
        if c == "/" and i + 1 < n and text[i + 1] == "/":
            while i < n and text[i] != "\n":
                i += 1
            continue
        if c == "/" and i + 1 < n and text[i + 1] == "*":
            depth = 1
            i += 2
            while i < n and depth:
                if text[i] == "\n":
                    line += 1
                if text.startswith("/*", i):
                    depth += 1
                    i += 2
                elif text.startswith("*/", i):
                    depth -= 1
                    i += 2
                else:
                    i += 1
            continue
        if c in ("r", "b"):
            j = i + 1
            hashes = 0
            while j < n and text[j] == "#":
                hashes += 1
                j += 1
            if j < n and text[j] == '"':
                start_line = line
                j += 1
                start = j
                closing = '"' + "#" * hashes
                while j < n and not text.startswith(closing, j):
                    if text[j] == "\n":
                        line += 1
                    j += 1
                literals.append((start_line, text[start:j]))
                i = j + len(closing)
                continue
        if c == '"':
            start_line = line
            i += 1
            start = i
            buf: list[str] = []
            while i < n and text[i] != '"':
                if text[i] == "\\" and i + 1 < n:
                    buf.append(text[i])
                    buf.append(text[i + 1])
                    if text[i + 1] == "\n":
                        line += 1
                    i += 2
                    continue
                if text[i] == "\n":
                    line += 1
                buf.append(text[i])
                i += 1
            literals.append((start_line, "".join(buf)))
            i += 1
            continue
        if c == "'":
            # Char literal versus lifetime. A char holds one character or an
            # escape; anything else is a lifetime and skipped as one quote.
            if i + 2 < n and text[i + 1] == "\\":
                j = i + 2
                while j < n and text[j] != "'":
                    j += 1
                i = j + 1
                continue
            if i + 2 < n and text[i + 2] == "'":
                i += 3
                continue
            i += 1
            continue
        i += 1
    return literals


def literal_violations(rel_path: str, line: int, literal: str) -> list[str]:
    """Return the violation messages for one string literal in one file."""
    problems: list[str] = []
    stripped = literal.strip()
    is_identifier = (
        bool(stripped)
        and " " not in stripped
        and bool(_IDENTIFIER_SHAPE.match(stripped))
        and any(sep in stripped for sep in _IDENTIFIER_SEPARATORS)
    )
    if rel_path != NAVIGATION_REL:
        for phrase in UI_HINT_FORBIDDEN_SUBSTRINGS:
            if phrase in literal:
                problems.append(f"hand-written key hint contains {phrase!r}")
    for prefix in UI_LOWERCASE_CHORD_PREFIXES:
        if prefix in literal:
            problems.append(f"lowercase chord spelling {prefix!r}")
    if not is_identifier:
        for word, pattern in _WORD_PATTERNS.items():
            if pattern.search(literal):
                problems.append(f"banned UI word {word!r}")
    return problems


def scan_source(text: str, rel_path: str) -> list[tuple[int, str, str]]:
    """Return (line, literal, problem) triples for one source file."""
    found: list[tuple[int, str, str]] = []
    for line, literal in string_literals(text):
        for problem in literal_violations(rel_path, line, literal):
            found.append((line, literal, problem))
    return found


def scan_tree(root: Path) -> list[tuple[Path, int, str, str]]:
    violations: list[tuple[Path, int, str, str]] = []
    for rs in sorted(root.rglob("*.rs")):
        if is_test_path(rs):
            continue
        rel = rs.relative_to(root).as_posix()
        try:
            text = rs.read_text(encoding="utf-8")
        except OSError:
            continue
        for line, literal, problem in scan_source(text, rel):
            violations.append((rs, line, literal, problem))
    return violations


def main(argv: list[str]) -> int:
    root = Path(argv[1]) if len(argv) > 1 else UI_SRC
    violations = scan_tree(root)
    if not violations:
        return 0
    for path, line, literal, problem in violations:
        try:
            shown = path.relative_to(REPO)
        except ValueError:
            shown = path
        print(f"{shown}:{line}: {problem}: {literal!r}")
    print(f"{len(violations)} UI copy violation(s).")
    return 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
