#!/usr/bin/env python3
"""Regression tests for commit_msg_lint.py.

Pins two behaviors the product-name arm introduced:
  - COMPARISON framing ("surpasses") in the commit body is blocked, even
    with no product wordlist (COMPARISON is tracked, so the test is
    clone-safe).
  - The scissors line and the commented diff block below it are stripped
    before linting, so a commit that erases a product name from a .rs
    comment is not tripped by its own removed line (git commit -v appends
    the diff).

Run: python3 scripts/test_commit_msg_lint.py  (wired into make check).
Exit 0 = pass, 1 = fail.
"""
import subprocess
import sys
import tempfile
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "commit_msg_lint.py"


BT = chr(96)


def _lint(msg: str) -> int:
    with tempfile.NamedTemporaryFile("w", suffix=".txt", delete=False) as tf:
        tf.write(msg)
        path = tf.name
    try:
        return subprocess.run(
            ["python3", str(SCRIPT), path],
            capture_output=True,
            text=True,
        ).returncode
    finally:
        Path(path).unlink(missing_ok=True)


def main() -> int:
    failures = []

    # COMPARISON in the body is blocked without a wordlist (tracked rule).
    if _lint("feat(x): do the thing\n\nThis surpasses the baseline.\n") == 0:
        failures.append("surpasses in body should block, did not")

    # A clean message passes.
    if _lint("feat(x): do the thing\n\nThe delegation stays inline.\n") != 0:
        failures.append("clean message was blocked")

    # Scissors line + commented diff below are stripped: the lint must NOT
    # scan the diff. A .rs comment line in the diff that contains
    # "surpasses" must not trip the commit gate. The scissors line matches
    # the real git commit -v format (dashes on both sides of >8).
    msg_with_diff = (
        "feat(x): do the thing\n"
        "\n"
        "The delegation stays inline.\n"
        "\n"
        "# ------------------------ >8 ------------------------\n"
        "diff --git a/f.rs b/f.rs\n"
        "-// this layout surpasses the older one\n"
        "+// the layout is inline\n"
    )
    if _lint(msg_with_diff) != 0:
        failures.append(
            "scissors-stripped message with a surpasses line in the diff "
            "was blocked - the diff below the scissors must be ignored"
        )

    # Subject with a codename is still blocked (the scissors strip does not
    # remove the subject).
    if _lint("feat(S26): do the thing\n\nbody\n") == 0:
        failures.append("codename S26 in subject should block, did not")

    # CJK in the body is blocked (English-only commit log). The body ban
    # reuses has_cjk so it catches Han/Hangul/Kana/full-width punctuation.
    if _lint("feat(x): do the thing\n\n这是中文翻译 body\n") == 0:
        failures.append("CJK in body should block, did not")

    # Non-CJK non-ASCII punctuation in the body is allowed (em-dash, curly
    # quotes) so legit English prose is not a false positive.
    if _lint("feat(x): do the thing\n\nThe body uses an em-dash — here.\n") != 0:
        failures.append("em-dash in body was blocked (false positive)")

    # Backticks, file names, and banned vocabulary are blocked.
    if _lint(f"fix(tui): update the footer\n\nCalls {BT}foo{BT} in bar.rs.\n") == 0:
        failures.append("backticks / file name in body should block, did not")
    if _lint("fix(tui): wire the footer pill seam\n") == 0:
        failures.append("banned jargon (wire/pill/seam) should block, did not")
    # Words mirrored from the shared vocabulary tier (stamp, heal) are blocked
    # in commit prose, proving the lint reads one source with the identifier gate.
    if _lint("fix(x): stamp the file heal the index\n") == 0:
        failures.append("shared-vocabulary banned words (stamp/heal) should block")

    # Generator and model attribution trailers are blocked, in the body and
    # in the subject. A plain "generated" word in prose must still pass.
    attribution_bodies = [
        "Generated with a scaffolding tool.\n",
        "Co-Authored-By: someone <someone@example.com>\n",
        "Signed-off-by: build-bot <bot@example.com>\n",
    ]
    for body in attribution_bodies:
        if _lint(f"feat(x): do the thing\n\n{body}") == 0:
            failures.append(f"attribution trailer should block, did not: {body!r}")
    if _lint("feat(x): generated docs refresh\n") != 0:
        failures.append("the word generated in a subject was blocked (false positive)")
    if _lint("feat(x): do the thing\n\nSigned-off-by: a human <human@example.com>\n") != 0:
        failures.append("a human sign-off was blocked (false positive)")

    if failures:
        for f in failures:
            print(f"FAIL: {f}", file=sys.stderr)
        print(f"\n[commit-msg-tests] {len(failures)} failure(s).", file=sys.stderr)
        return 1
    print("[commit-msg-tests] ok")
    return 0


if __name__ == "__main__":
    sys.exit(main())
