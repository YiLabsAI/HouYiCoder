#!/usr/bin/env python3
"""Regression tests for the comment/commit codename gate (rules.comments.CODENAME
and the patterns check_rs_comments / commit_msg_lint reuse from it).

Pins the single-digit sprint/task gap fix: S1..S9 and T1..T9 used to slip
past the S/T quantifier that required two-plus digits, so a commit body or
.rs comment referencing "S7" landed unchallenged. The tightened quantifier
(one-plus digits) catches them. This test prevents a future widening of the
quantifier from re-opening the gap silently — the gate is the machine
backstop for a rule the model applies unreliably post-compact, so the gate
itself must be guarded.

Run: python3 scripts/test_hook_rust.py  (wired into make check as gate-tests).
Exit 0 = pass, 1 = fail.
"""
import json
import os
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from commit_msg_lint import _ACCEPTANCE_CODES  # noqa: E402
from rules.comments import (  # noqa: E402
    CODENAME,
    COMPARISON,
    OWN_NAME,
    PHASE_REF_BASELINE,
    evaluate_phase_refs,
    phase_ref_count,
)


def _caught(text: str) -> bool:
    return CODENAME.search(text) is not None


def _caught_acceptance(text: str) -> bool:
    return _ACCEPTANCE_CODES.search(text) is not None


def _caught_comparison(text: str) -> bool:
    return COMPARISON.search(text) is not None


def _run_hook(payload: dict) -> int:
    """Drive the gate as the harness does, returning its exit status."""
    return _run_hook_full(payload)[0]


def _run_hook_full(payload: dict) -> tuple[int, str]:
    """Drive the gate as the harness does, returning (exit status, stderr)."""
    import subprocess
    import tempfile

    with tempfile.NamedTemporaryFile("w", suffix=".json", delete=False) as tf:
        json.dump(payload, tf)
        path = tf.name
    try:
        with open(path, "rb") as handle:
            done = subprocess.run(
                [sys.executable, str(Path(__file__).with_name("hook_rust.py"))],
                stdin=handle,
                capture_output=True,
            )
        return done.returncode, done.stderr.decode("utf-8", "replace")
    finally:
        os.unlink(path)


def main() -> int:
    failures = []

    def must_flag(label, text):
        if not _caught(text):
            failures.append(f"expected flag, missed: {label!r} in {text!r}")

    def must_pass(label, text):
        if _caught(text):
            m = CODENAME.search(text)
            failures.append(
                f"unexpected flag of {label!r} (matched {m.group(0)!r}) in {text!r}"
            )

    # Single-digit sprint/task refs — the gap fix. These slipped before.
    must_flag("S9 in parens", "beforeCompact (S9) will reuse the scan")
    must_flag("bare T9", "guards the T9 wiring")
    must_flag("S9-T9 form", "see S9-T9 for the surfaced contract")
    must_flag("P99 bare", "guards the P99 wiring")
    must_flag("P42 in prose", "see P42 for the wiring detail")

    # Multi-digit refs — already caught, stay caught.
    must_flag("S42", "guards the S42 scaffold")
    must_flag("D42", "the D42 stale doc batch")
    must_flag("A42", "the A42 memory fix")
    must_flag("F42", "the F42 timeout")
    must_flag("SEC-42", "the SEC-42 gate")
    must_flag("stage9", "landed in stage9")
    must_flag("B1-99", "the B1-99 family")
    must_flag("Bet Z.9", "Bet Z.9 form")
    must_flag("section §9.9", "see §9.9 of the design")

    # Negatives — legitimate prose that must NOT trip.
    must_pass("step number", "step 1 of the flow")
    must_pass("version 2", "version 2 of the protocol")
    must_pass("HTTP/2", "speak HTTP/2")
    must_pass("no digit after S/T", "the Storage backend")
    must_pass("mid-word S", "the Statistics collector")
    must_pass("plural word", "tests")

    # Own-name ban (separate pattern, same gate family).
    if not OWN_NAME.search("// uses houyicoder-api"):
        failures.append("own-name pattern missed houyicoder-api")

    # Comparison-framing arm — a comment must describe this design, not
    # measure it against another implementation. The euphemism forms are
    # worse than naming a product outright (a reader cannot resolve them),
    # so the gate is the machine backstop for a rule the model applies
    # unreliably. Pin both directions so a future widening cannot re-open
    # the gap silently.
    cmp_flag = [
        ("the reference agent", "the reference agent increments turnCount"),
        ("the reference possessive", "mirrors the reference's taxonomy"),
        ("a reference vendor", "an OpenAI-compatible, a reference vendor, or stub"),
        ("a reference agent SDK", "per a reference agent SDK"),
        ("surpasses the reference", "this surpasses the reference on recall"),
        ("bare surpass point", "this is the surpass point"),
        ("bare surpass surface", "a surpass surface: the linked-worktree manager"),
        ("surpassing it", "surpassing it on three axes"),
        ("surpass annotation", "surpass: no libc dependency"),
        ("the canonical layout", "matches the canonical layout end-to-end"),
        ("a prior project", "unlike a prior project, this crate"),
    ]
    for label, text in cmp_flag:
        if not _caught_comparison(text):
            failures.append(f"expected comparison flag, missed: {label!r} in {text!r}")
    cmp_pass = [
        ("reference implementation", "the reference implementation is generic"),
        ("a reference to X", "a reference to the config layer"),
        ("as a reference", "use the manifest as a reference"),
        ("the referenced block", "the referenced block stays in the CAS"),
        ("reference material", "reference material pulled from external sources"),
        ("mirrors the frontend's", "mirrors the frontend's former always_allow_rule"),
        ("the canonical shape", "the canonical shape of the wire enum"),
        ("canonicalize the path", "canonicalize the path before the probe"),
    ]
    for label, text in cmp_pass:
        if _caught_comparison(text):
            m = COMPARISON.search(text)
            failures.append(
                f"unexpected comparison flag of {label!r} (matched {m.group(0)!r}) in {text!r}"
            )

    # Acceptance/charter internal codes (commit-specific pattern). These are
    # the phase-gate ids, journey ids, hazard ids, and charter version stamps
    # that slipped past CODENAME (D-codes were already caught, but G/U/H/v
    # were not). The author kept leaking them into commit prose, so the gate
    # was extended; pin the extension so a future widening cannot re-open it.
    acc_flag = [
        ("phase gate form", "reconcile G99 to G98"),
        ("journey form", "the U99 failure-reflection loop"),
        ("hazard form", "defer the H99 seatbelt fix"),
        ("charter version", "the v9.9 dimension"),
    ]
    for label, text in acc_flag:
        if not _caught_acceptance(text):
            failures.append(f"expected acceptance-code flag, missed: {label!r} in {text!r}")
    # Legitimate prose must NOT trip the acceptance pattern. "version 2"
    # lacks the v\d.\d form; "H264 codec" is not in this repo's domain but
    # pinned here so a future tightening that catches it is a deliberate call.
    acc_pass = [
        ("version 2 bare", "version 2 of the protocol"),
        ("step 1", "step 1 of the flow"),
    ]
    for label, text in acc_pass:
        if _caught_acceptance(text):
            m = _ACCEPTANCE_CODES.search(text)
            failures.append(
                f"unexpected acceptance-code flag of {label!r} (matched {m.group(0)!r}) in {text!r}"
            )

    # Phase-ref growth-only ratchet. Growth blocks; drift is green; exact
    # baseline is green; the baseline must equal the real count over crates/.
    if evaluate_phase_refs(PHASE_REF_BASELINE + 1) != 1:
        failures.append("phase-ref ratchet: growth must block")
    if evaluate_phase_refs(PHASE_REF_BASELINE - 1) != 0:
        failures.append("phase-ref ratchet: drift must be green (growth-only)")
    if evaluate_phase_refs(PHASE_REF_BASELINE) != 0:
        failures.append("phase-ref ratchet: exact baseline must be green")
    real = len(phase_ref_count(Path("crates")))
    if real != PHASE_REF_BASELINE:
        failures.append(
            f"phase-ref baseline {PHASE_REF_BASELINE} != real count {real}; "
            f"adjust PHASE_REF_BASELINE to match"
        )

    # Payload shapes. This product's PreToolUse context puts the tool in
    # tool_name (lowercase, its own schema keys) and the arguments under
    # input; the external harness shape puts them under tool_input and
    # file_path. Both must gate: a gate that reads only one shape allows
    # every write when the other is wired, with no error to show for it.
    import hook_rust as hr

    bad = "// 中文注释\n"
    case = [
        ("product shape, write", "write", {"path": "/tmp/p.rs", "content": bad}),
        ("product shape, edit", "edit", {"path": "/tmp/p.rs", "new_string": bad}),
        (
            "product shape, multiedit",
            "multiedit",
            {"path": "/tmp/p.rs", "edits": [{"new_string": bad}]},
        ),
        ("harness shape, write", "Write", {"file_path": "/tmp/p.rs", "content": bad}),
        ("harness shape, edit", "Edit", {"file_path": "/tmp/p.rs", "new_string": bad}),
    ]
    for label, tool, args in case:
        container = "input" if "file_path" not in args else "tool_input"
        payload = {"tool_name": tool, container: args}
        normalized = hr._normalize(payload)
        if normalized is None:
            failures.append(f"payload shape unresolved: {label}")
            continue
        got_tool, got_args, got_path = normalized
        if got_tool != tool.lower():
            failures.append(f"{label}: tool read as {got_tool!r}, want {tool.lower()!r}")
        if got_path != "/tmp/p.rs":
            failures.append(f"{label}: path read as {got_path!r}")
        # Content rides in a top-level key except for multiedit, where each
        # edit carries its own new_string.
        if "edits" in args:
            carried = bool(got_args.get("edits"))
        else:
            carried = got_args.get("content", got_args.get("new_string")) is not None
        if not carried:
            failures.append(f"{label}: content not carried through")
    # A covered tool carrying no locatable path is blocked, not allowed; a
    # tool outside the write set is skipped so every other tool is untouched.
    if hr._normalize({"tool_name": "read", "input": {"path": "/x"}}) is not None:
        failures.append("a read payload must not resolve as a write")
    empty = hr._normalize({"tool_name": "write", "input": {}})
    if empty is None or empty[2] != "":
        failures.append("a pathless write must resolve with an empty path to block")

    # Bash heredoc writes to a .rs file: the gate parses the target path and
    # the body out of the command and runs the same rust checks an edit does,
    # so a cat-heredoc cannot bypass the comment and naming rules. A bash
    # command with no .rs heredoc parses to nothing and lets the call through.
    bash_payload = {
        "tool_name": "bash",
        "input": {"command": "cat >> crates/foo/tests.rs <<'RSEOF'\n// 中文注释\nRSEOF"},
    }
    bn = hr._normalize(bash_payload)
    if bn is None or bn[0] != "bash":
        failures.append("a bash payload must resolve so its heredoc is checked")
    else:
        targets = hr._bash_rs_heredocs(bn[1].get("command", ""))
        if len(targets) != 1 or not targets[0][0].endswith("foo/tests.rs"):
            failures.append(f"heredoc target misparsed: {targets!r}")
        elif "中文" not in targets[0][1]:
            failures.append("heredoc body not captured between the delimiters")
        else:
            flagged = list(
                hr._rust_violations(targets[0][0], targets[0][1], set(), set())
            )
            if not any("CJK" in r or "中文" in d for r, d in flagged):
                failures.append("a CJK comment in a bash heredoc body was not flagged")
    # A bash command that writes no .rs heredoc is not a rust write the gate
    # can see, so the parser returns nothing and the call is allowed.
    if hr._bash_rs_heredocs("cargo test --lib"):
        failures.append("a plain bash command must not parse as a .rs heredoc")
    if hr._bash_rs_heredocs("cat >> notes.md <<'EOF'\nhi\nEOF"):
        failures.append("a non-.rs heredoc must not be captured")

    # A scripted edit of a workspace .rs file bypasses the static checks, the
    # file transaction ledger, and the structured diff, so the gate refuses it
    # and names the tools that would have applied all three.
    script_shapes = {
        "python heredoc with write_text": "python3 - <<'PY'\nPath('crates/a.rs').write_text('x')\nPY",
        "python one-liner with write open": "python3 -c \"open('crates/a.rs','w').write('x')\"",
        "python heredoc write open": (
            "python3 - <<'PY'\nopen('crates/a.rs', 'w').write('x')\nPY"
        ),
        "python path open write": "python3 -c \"Path('crates/a.rs').open('w')\"",
        "python rename": (
            "python3 -c \"import os; os.rename('crates/a.rs', 'crates/b.rs')\""
        ),
        "sed in place": "sed -i s/a/b/ crates/a.rs",
        "perl in place": "perl -i -pe 's/a/b/' crates/a.rs",
    }
    for label, command in script_shapes.items():
        if not hr._script_edit_targets(command):
            failures.append(f"a scripted .rs edit was not caught: {label}")

    # Reading through an interpreter, or writing outside the workspace, is not
    # an edit of the tree and must stay allowed, or the gate blocks its own
    # fixtures and every legitimate inspection command.
    allowed_shapes = {
        "python read only": "python3 -c \"print(open('crates/a.rs').read())\"",
        "python read search rust name": (
            "python3 - <<'PY'\n"
            "text = open('wiki/review/bug-log.md', encoding='utf-8').read()\n"
            "print(text.count('test_harness.rs'))\n"
            "PY"
        ),
        "python read explicit mode": "python3 -c \"print(open('notes.md', 'r').read())\"",
        "python read search write word": (
            "python3 -c \"print(open('notes.md').read().count('write_text'))\""
        ),
        "python path read": "python3 -c \"print(Path('notes.md').open('r').read())\"",
        "sed read only": "sed -n 1,5p crates/a.rs",
        "grep quoted sed pattern": "grep -rn '\"sed\\|sed ' crates/a.rs | grep -i allow",
        "grep sed with -iv": "grep -rn 'sed ' crates/a.rs | grep -iv 'in-place\\|sed -i'",
        "python writing a non-rust file": "python3 -c \"open('notes.md','w').write('x')\"",
        "python writing under the temp dir": f"python3 -c \"open('{os.environ.get('TMPDIR','/tmp')}/a.rs','w').write('x')\"",
        "cargo test": "cargo test --lib",
    }
    for label, command in allowed_shapes.items():
        found = hr._script_edit_targets(command)
        if found:
            failures.append(f"a harmless command was refused: {label} -> {found}")

    # The recognizer is only half the gate: the call has to actually exit 2.
    # Driving main() with a real payload is what proves the block arm runs,
    # because a predicate that nobody calls still passes every unit check.
    blocked = _run_hook(
        {"tool_name": "bash", "tool_input": {"command": "sed -i s/a/b/ crates/a.rs"}}
    )
    if blocked != 2:
        failures.append(f"a scripted .rs edit must exit 2, got {blocked}")
    passed = _run_hook(
        {"tool_name": "bash", "tool_input": {"command": "cargo test --lib"}}
    )
    if passed != 0:
        failures.append(f"a plain command must exit 0, got {passed}")

    # The three style refusals name their own threshold, so a caller can fix
    # the block without guessing at the rule. A dense comment run states its
    # span and the counting rule; a deep path states the separator threshold;
    # a long test name states the underscore cap.
    dense_body = "\n".join(
        f"// comment line {i}" for i in range(1, 11)
    )
    dense_payload = {
        "tool_name": "write",
        "input": {"path": "crates/x/src/y.rs", "content": dense_body},
    }
    dense_code, dense_err = _run_hook_full(dense_payload)
    if dense_code != 2:
        failures.append(f"a dense comment block must exit 2, got {dense_code}")
    for needle in (
        "consecutive comment block of 10 lines",
        "lines 1-10",
        "cap of 8",
        "//! lines",
        "/// doc line breaks the run",
    ):
        if needle not in dense_err:
            failures.append(
                f"dense-block refusal should name {needle!r}, got {dense_err!r}"
            )

    deep_body = "fn f() {\n    let _ = crate::state::Screen::Working;\n}\n"
    deep_payload = {
        "tool_name": "write",
        "input": {"path": "crates/x/src/y.rs", "content": deep_body},
    }
    deep_code, deep_err = _run_hook_full(deep_payload)
    if deep_code != 2:
        failures.append(f"a deep qualified path must exit 2, got {deep_code}")
    if "two or more :: separators" not in deep_err:
        failures.append(
            f"deep-path refusal should name the separator threshold, got {deep_err!r}"
        )

    name_body = "#[test]\nfn test_a_b_c_d_e_f() {}\n"
    name_payload = {
        "tool_name": "write",
        "input": {"path": "crates/x/src/y.rs", "content": name_body},
    }
    name_code, name_err = _run_hook_full(name_payload)
    if name_code != 2:
        failures.append(f"a long test name must exit 2, got {name_code}")
    if ">4 underscores" not in name_err:
        failures.append(
            f"test-name refusal should name the underscore cap, got {name_err!r}"
        )
    if "an example that fits: test_a_b_c_d" not in name_err:
        failures.append(
            f"test-name refusal should suggest a shortened name, got {name_err!r}"
        )

    # Product-name arm: fires when a wordlist resolves, skips when absent.
    # Uses a temp wordlist (monkeypatched) so the test does not depend on the
    # real gitignored list being present (a clean clone has none).
    import tempfile

    import rules.comments as rc

    with tempfile.NamedTemporaryFile(
        "w", suffix=".products", delete=False
    ) as tf:
        tf.write("# test wordlist\nTestRival\n")
        tmp = tf.name
    try:
        rc._PRODUCTS_TRIED = False
        rc._PRODUCTS_RE = None
        orig = rc._products_wordlist
        rc._products_wordlist = lambda: Path(tmp)
        try:
            hits = list(rc.line_violations("// the TestRival layout"))
            if not any("product name 'TestRival'" in m for m, _ in hits):
                failures.append(
                    f"product arm should flag 'TestRival' when the wordlist "
                    f"resolves, got {[m for m, _ in hits]}"
                )
            clean = list(rc.line_violations("// plain design note"))
            if any("product name" in m for m, _ in clean):
                failures.append(
                    f"product arm false-positive on a clean comment: "
                    f"{[m for m, _ in clean]}"
                )
        finally:
            rc._products_wordlist = orig
            rc._PRODUCTS_TRIED = False
            rc._PRODUCTS_RE = None
    finally:
        Path(tmp).unlink(missing_ok=True)

    # Banned jargon in a new declaration blocks the write, so a coined name
    # never arrives. A body edit that does not declare the name is left alone.
    jargon_payload = {
        "tool_name": "write",
        "input": {
            "path": "crates/x/src/y.rs",
            "content": "fn mint_req_id() -> u64 { 0 }\n",
        },
    }
    jargon_code, jargon_err = _run_hook_full(jargon_payload)
    if jargon_code != 2:
        failures.append(f"banned jargon declaration must exit 2, got {jargon_code}")
    if "banned jargon 'mint'" not in jargon_err:
        failures.append(
            f"refusal should name the banned word mint, got {jargon_err!r}"
        )
    clean_decl_payload = {
        "tool_name": "write",
        "input": {
            "path": "crates/x/src/y.rs",
            "content": "fn next_request_id() -> u64 { 0 }\n",
        },
    }
    clean_decl_code, _ = _run_hook_full(clean_decl_payload)
    if clean_decl_code != 0:
        failures.append("a clean canonical declaration was blocked")

    # Local copies of shared test helpers are refused at write time; comments,
    # strings, production files, methods, and declarations already on disk
    # stay allowed.
    shadow_payloads = [
        (
            "stub_runner",
            {
                "tool_name": "write",
                "input": {
                    "path": "crates/x/tests/probe.rs",
                    "content": "fn stub_runner() -> Arc<Runner> { unimplemented!() }\n",
                },
            },
        ),
        (
            "stub_runner",
            {
                "tool_name": "write",
                "input": {
                    "path": "crates/x/tests/wrapped.rs",
                    "content": "fn stub_runner\n() -> Runner { unimplemented!() }\n",
                },
            },
        ),
        (
            "recv_frame",
            {
                "tool_name": "write",
                "input": {
                    "path": "crates/x/tests/frames.rs",
                    "content": (
                        "async fn recv_frame(rx: &mut mpsc::Receiver<String>) "
                        "-> ServerFrame { unimplemented!() }\n"
                    ),
                },
            },
        ),
        (
            "recv_frame",
            {
                "tool_name": "write",
                "input": {
                    "path": "crates/x/tests/frames_wrapped.rs",
                    "content": (
                        "async fn recv_frame(\n"
                        "    rx: &mut mpsc::Receiver<String>,\n"
                        ") -> ServerFrame {\n"
                        "    unimplemented!()\n"
                        "}\n"
                    ),
                },
            },
        ),
        (
            "key",
            {
                "tool_name": "write",
                "input": {
                    "path": "crates/x/tests/keys.rs",
                    "content": (
                        "fn key(code: KeyCode) -> KeyEvent "
                        "{ KeyEvent::new(code, KeyModifiers::NONE) }\n"
                    ),
                },
            },
        ),
        (
            "key",
            {
                "tool_name": "write",
                "input": {
                    "path": "crates/x/tests/wrapped_key.rs",
                    "content": (
                        "fn key(code: KeyCode)\n    -> KeyEvent "
                        "{ KeyEvent::new(code, KeyModifiers::NONE) }\n"
                    ),
                },
            },
        ),
        (
            "key",
            {
                "tool_name": "write",
                "input": {
                    "path": "crates/x/tests/mods_key.rs",
                    "content": (
                        "fn key(code: KeyCode, mods: KeyModifiers) -> KeyEvent "
                        "{ KeyEvent::new(code, mods) }\n"
                    ),
                },
            },
        ),
        (
            "key",
            {
                "tool_name": "edit",
                "input": {
                    "path": "crates/x/tests/edited.rs",
                    "old_string": "fn placeholder() {}\n",
                    "new_string": (
                        "fn key(code: KeyCode) -> KeyEvent "
                        "{ KeyEvent::new(code, KeyModifiers::NONE) }\n"
                    ),
                },
            },
        ),
        (
            "recv_frame",
            {
                "tool_name": "multiedit",
                "input": {
                    "path": "crates/x/tests/batched.rs",
                    "edits": [
                        {
                            "old_string": "fn placeholder() {}\n",
                            "new_string": (
                                "async fn recv_frame(rx: &mut mpsc::Receiver<String>) "
                                "-> ServerFrame { unimplemented!() }\n"
                            ),
                        }
                    ],
                },
            },
        ),
        (
            "stub_runner",
            {
                "tool_name": "bash",
                "input": {
                    "command": (
                        "cat >> crates/x/tests/heredoc.rs <<'EOF'\n"
                        "fn stub_runner() -> Arc<Runner> { unimplemented!() }\n"
                        "EOF"
                    ),
                },
            },
        ),
    ]
    for helper, payload in shadow_payloads:
        code, err = _run_hook_full(payload)
        if code != 2:
            failures.append(
                f"duplicate helper {helper} must exit 2, got {code} ({payload['tool_name']})"
            )
        if f"duplicate test helper '{helper}'" not in err:
            failures.append(
                f"refusal should name the shared helper {helper}, got {err!r}"
            )

    allowed_payloads = [
        {
            "tool_name": "write",
            "input": {
                "path": "crates/x/tests/comment.rs",
                "content": "// import fn stub_runner() from the support module\n",
            },
        },
        {
            "tool_name": "write",
            "input": {
                "path": "crates/x/tests/text.rs",
                "content": 'const MSG: &str = "fn stub_runner()";\n',
            },
        },
        {
            "tool_name": "write",
            "input": {
                "path": "crates/houyicoder-client/src/new_transport.rs",
                "content": (
                    "impl Transport for Fake { fn recv_frame(&mut self) "
                    "-> ServerFrame { unimplemented!() } }\n"
                ),
            },
        },
        {
            "tool_name": "write",
            "input": {
                "path": "crates/x/tests/fake_transport.rs",
                "content": (
                    "impl Transport for Fake { fn recv_frame(&mut self) "
                    "-> ServerFrame { unimplemented!() } }\n"
                ),
            },
        },
        {
            "tool_name": "write",
            "input": {
                "path": "crates/houyicoder-tui/src/test_harness.rs",
                "content": (
                    "pub(crate) fn key(code: KeyCode) -> KeyEvent "
                    "{ KeyEvent::new(code, KeyModifiers::NONE) }\n"
                ),
            },
        },
        {
            "tool_name": "write",
            "input": {
                "path": "crates/x/tests/input.rs",
                "content": (
                    "fn key(c: char) -> KeyEvent "
                    "{ KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE) }\n"
                ),
            },
        },
    ]
    for payload in allowed_payloads:
        code, err = _run_hook_full(payload)
        if code != 0:
            failures.append(
                f"allowed write blocked ({payload['input']['path']}): {err!r}"
            )

    with tempfile.TemporaryDirectory() as tmpdir:
        probe = Path(tmpdir) / "crates" / "x" / "tests" / "probe.rs"
        probe.parent.mkdir(parents=True)
        helper_line = (
            "fn key(code: KeyCode) -> KeyEvent "
            "{ KeyEvent::new(code, KeyModifiers::NONE) }"
        )
        probe.write_text(helper_line + "\n")
        code, err = _run_hook_full(
            {
                "tool_name": "write",
                "input": {
                    "path": str(probe),
                    "content": helper_line + "\n// keeps the local helper\n",
                },
            }
        )
        if code != 0:
            failures.append(
                f"pre-existing local helper should not block edits: {err!r}"
            )

    if failures:
        for f in failures:
            print(f"FAIL: {f}", file=sys.stderr)
        print(f"\n[gate-tests] {len(failures)} failure(s).", file=sys.stderr)
        return 1
    print("[gate-tests] ok")
    return 0


if __name__ == "__main__":
    sys.exit(main())
