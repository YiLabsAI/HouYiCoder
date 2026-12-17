"""Shared test helper declarations and the local-copy detector.

The service and TUI test suites each own one support module that declares
the helpers every test file used to copy: a stub runner, a frame decoder,
and a key constructor. A new local copy of the same declaration is refused
at write time (hook_rust.py) and counted by the structure report.

Only test files are checked, comments and string literals are ignored, and
the patterns match free functions with the helper's signature shape, so a
transport trait method named recv_frame is never flagged.
"""
from __future__ import annotations

import re

from rules.identifiers import strip_comments_and_strings
from rules.paths import is_test_file

# (name, declaration pattern, owning support module). The patterns span the
# declaration across whitespace runs so a wrapped return type still matches,
# and reject a self receiver so impl methods stay outside the rule.
SHARED_HELPERS = (
    (
        "stub_runner",
        re.compile(
            r"\bfn\s+(?:r#)?stub_runner(?:<[^>]*>)?\s*\("
            r"\s*(?!&?\s*(?:mut\s+)?self\b)[^)]*\)"
        ),
        "crates/houyicoder-service/src/server/test_support.rs",
    ),
    (
        "recv_frame",
        re.compile(
            r"\bfn\s+(?:r#)?recv_frame\s*\(\s*(?!&?\s*(?:mut\s+)?self\b)"
            r"(?:\w+\s*:\s*)?&mut\s+(?:[\w:]+::)?mpsc::Receiver<String>"
            r"\s*,?\s*\)\s*->\s*ServerFrame"
        ),
        "crates/houyicoder-service/src/server/test_support.rs",
    ),
    (
        "key",
        re.compile(
            r"\bfn\s+(?:r#)?key(?:<[^>]*>)?\s*\("
            r"\s*(?!&?\s*(?:mut\s+)?self\b)[^)]*KeyCode[^)]*\)"
            r"\s*->\s*KeyEvent"
        ),
        "crates/houyicoder-tui/src/test_harness.rs",
    ),
)

# Files allowed to declare a shared helper: the support modules themselves
# and the integration test common module.
_HELPER_SUPPORT_MODULES = (
    "tests/common/mod.rs",
    "crates/houyicoder-service/src/server/test_support.rs",
    "crates/houyicoder-tui/src/test_harness.rs",
)


def _posix(path: str) -> str:
    return str(path).replace("\\", "/")


def owns_shared_helpers(path: str) -> bool:
    """Whether path is a support module that declares shared test helpers."""
    posix = _posix(path)
    return any(posix.endswith(module) for module in _HELPER_SUPPORT_MODULES)


def _normalize(signature: str) -> str:
    return re.sub(r"\s+", " ", signature).strip()


def _helper_matches(text: str):
    """Yield (name, normalized signature, line) for shared helper copies."""
    stripped = strip_comments_and_strings(text)
    for name, pattern, _owner in SHARED_HELPERS:
        for match in pattern.finditer(stripped):
            line = stripped.count("\n", 0, match.start()) + 1
            yield name, _normalize(match.group(0)), line


def shared_helper_signatures(text: str) -> set[str]:
    """Normalized shared helper declarations already present in text."""
    return {signature for _name, signature, _line in _helper_matches(text)}


def helper_copies_in(text: str) -> list[tuple[str, str]]:
    """Return (name, normalized signature) for each shared helper copy."""
    return [(name, signature) for name, signature, _line in _helper_matches(text)]


def duplicate_helper_violations(path: str, chunk: str, existing_signatures):
    """Yield (rule, declaration) for new shared helper copies in chunk.

    Only test files are checked, and a declaration whose normalized signature
    already exists on disk is skipped so untouched local copies do not block
    edits elsewhere in their file; those files migrate when touched.
    """
    posix = _posix(path)
    index = posix.find("crates/")
    rel = posix[index:] if index >= 0 else posix
    if not is_test_file(rel) or owns_shared_helpers(posix):
        return
    known = existing_signatures or set()
    for name, signature, _line in _helper_matches(chunk):
        if signature in known:
            continue
        yield (
            f"duplicate test helper '{name}' copies the shared one; "
            "import it from the crate support module "
            "(integration tests: tests/common/mod.rs)",
            signature[:80],
        )
