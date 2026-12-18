#!/usr/bin/env python3
"""Regression tests for the UI copy gate (check_ui_copy.py).

Every exemption is paired with a positive control that must still fire, so a
scanner that silently returns nothing cannot pass the not-flagged checks.

Run: python3 scripts/test_ui_copy.py  (wired into make check as a script
test). Exit 0 = pass, 1 = fail.
"""
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from check_ui_copy import (  # noqa: E402
    literal_violations,
    scan_source,
    string_literals,
)


def main() -> int:
    failures: list[str] = []

    def expect(cond: bool, msg: str) -> None:
        if not cond:
            failures.append(msg)

    # String scanner: comments, chars, escapes, and raw strings.
    src = '''
// "comment literal" is ignored
/* "block comment" is ignored */
const A: &str = "real literal";
const Q: char = '"';
const R: &str = r#"raw "quoted" text"#;
const E: &str = "escaped \\" quote";
'''
    found = [lit for _, lit in string_literals(src)]
    expect("real literal" in found, f"plain literal missed: {found}")
    expect(all("comment" not in lit for lit in found), f"comment leaked: {found}")
    expect(any("raw" in lit for lit in found), f"raw literal missed: {found}")
    expect(any('escaped \\" quote' in lit for lit in found), f"escape missed: {found}")

    # Hand-written hint outside navigation fires; navigation is exempt.
    hint = literal_violations("view/palette.rs", 1, "Up/Down to select")
    expect(any("hand-written key hint" in p for p in hint), f"hint not flagged: {hint}")
    nav_hint = literal_violations("view/navigation.rs", 1, "Up/Down to select")
    expect(
        not any("hand-written key hint" in p for p in nav_hint),
        f"navigation should be exempt from the hint arm: {nav_hint}",
    )
    # Positive control: navigation still enforces the banned-word arm.
    nav_word = literal_violations("view/navigation.rs", 1, "task ended")
    expect(any("banned UI word" in p for p in nav_word), f"navigation word missed: {nav_word}")

    # Banned words are case-insensitive and cover regular inflections.
    for literal in (
        "task kill action",
        "or Esc to abort",
        "task ended",
        "Task Ended",
        "Killed after 3s",
        "operation aborted",
    ):
        hits = literal_violations("view/status.rs", 1, literal)
        expect(any("banned UI word" in p for p in hits), f"{literal!r} should flag: {hits}")
    # Bare words are user-visible copy, not identifiers.
    for literal in ("kill", "ended", "abort"):
        hits = literal_violations("view/status.rs", 1, literal)
        expect(any("banned UI word" in p for p in hits), f"bare {literal!r} should flag: {hits}")
    # Identifier-shaped literals carrying a separator stay exempt.
    for literal in ("session/kill_all", "kill-agents-confirm", "abort_run"):
        hits = literal_violations("session/connection/driver.rs", 1, literal)
        expect(not hits, f"identifier {literal!r} should be exempt: {hits}")
    expect(
        not literal_violations("transcript/git_operation.rs", 1, "amended commit"),
        "substring of amended should not match ended",
    )
    expect(
        not literal_violations("view/status.rs", 1, "succeeded in 4s"),
        "clean copy should pass",
    )

    # Lowercase chord spellings fire; capitalized key names pass.
    lower = literal_violations("view/status.rs", 1, "ctrl+o expand/collapse")
    expect(any("lowercase chord" in p for p in lower), f"lowercase ctrl+ missed: {lower}")
    lower_shift = literal_violations("view/status.rs", 1, "shift+tab to cycle")
    expect(any("lowercase chord" in p for p in lower_shift), f"lowercase shift+ missed: {lower_shift}")
    titled = literal_violations("view/navigation.rs", 1, "Ctrl+O toggle")
    expect(not titled, f"capitalized chord should pass: {titled}")

    # End-to-end scan of a source string.
    end = scan_source('let s = "Enter to close";', "view/trust.rs")
    expect(len(end) == 1, f"expected one end-to-end hit: {end}")

    if failures:
        for failure in failures:
            print(f"FAIL: {failure}")
        return 1
    print("test_ui_copy: all checks passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
