#!/usr/bin/env python3
"""Regression tests for the identifier naming gate and its shared rules.

Covers the positive and negative cases for rules.identifiers (banned hits,
restricted hits, RFC 430 pseudo-getter shapes, the wire-protocol exception)
and the diff parsing in check_identifier_words.py.

Run: python3 scripts/test_identifier_words.py  (connected to make check).
Exit 0 = pass, 1 = fail.
"""
import sys
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPTS))
from rules.identifiers import (  # noqa: E402
    banned_hits,
    declared_names,
    ends_with_for_lookup,
    ends_with_of,
    has_await_prefix,
    has_get_prefix,
    identifier_words,
    restricted_hits,
)
from rules.vocabulary import BANNED_WORDS, RESTRICTED_WORDS, is_wire_protocol_context  # noqa: E402

import check_identifier_words as gate  # noqa: E402


def _words(name: str) -> set[str]:
    return {w for w, _, _ in banned_hits(name)}


def main() -> int:
    failures: list[str] = []

    # Banned hits.
    if "mint" not in _words("mint_req_id"):
        failures.append("mint should be banned in mint_req_id")
    if "stamp" not in _words("FileStamp"):
        failures.append("stamp should be banned in FileStamp")
    if "heal" not in _words("heal_memory_index"):
        failures.append("heal should be banned in heal_memory_index")
    if "ending" not in _words("EndingClaim"):
        failures.append("ending should be banned in EndingClaim")
    if "contact" not in _words("ParentContact"):
        failures.append("contact should be banned in ParentContact")
    if "surface" not in _words("draw_surface"):
        failures.append("surface should be banned in draw_surface")

    # Clean canonical name has no banned hits.
    if banned_hits("CompletionRoute"):
        failures.append(f"CompletionRoute flagged banned: {banned_hits('CompletionRoute')}")
    if banned_hits("FileFingerprint"):
        failures.append(f"FileFingerprint flagged banned: {banned_hits('FileFingerprint')}")
    if banned_hits("scroll_to_tail"):
        failures.append(f"scroll_to_tail flagged banned: {banned_hits('scroll_to_tail')}")

    # Wire stem: banned outside protocol context, allowed inside it.
    if "wire" not in _words("wire_service"):
        failures.append("wire should be banned in wire_service (DI noun)")
    if "wire" in _words("wire_format"):
        failures.append("wire should be allowed in wire_format (protocol context)")
    if "wire" in _words("to_wire"):
        failures.append("wire should be allowed in to_wire (protocol context)")
    if "wire" in _words("encode_wire_bytes"):
        failures.append("wire should be allowed in encode_wire_bytes (protocol context)")
    if not is_wire_protocol_context("from_wire"):
        failures.append("from_wire should be a wire-protocol context")

    # Restricted words are surfaced, not banned.
    if banned_hits("ChildSlotGuard"):
        failures.append("ChildSlotGuard should have no banned hits")
    restricted = {w for w, _ in restricted_hits("WorkerLease")}
    if "lease" not in restricted:
        failures.append("lease should be restricted in WorkerLease")
    if restricted_hits("ChildSlotGuard"):
        failures.append("ChildSlotGuard should have no restricted hits")

    # RFC 430 pseudo-getter shapes.
    if not has_get_prefix("get_model"):
        failures.append("get_model should trigger the get_ prefix rule")
    if has_get_prefix("model"):
        failures.append("model should not trigger the get_ prefix rule")
    if not ends_with_of("partial_of"):
        failures.append("partial_of should trigger the _of rule")
    if ends_with_of("split_at"):
        failures.append("split_at should not trigger the _of rule")
    if not ends_with_for_lookup("hooks_for"):
        failures.append("hooks_for should trigger the _for lookup rule")
    if ends_with_for_lookup("wait_for"):
        failures.append("wait_for should be whitelisted")
    if ends_with_for_lookup("search_for"):
        failures.append("search_for should be whitelisted")
    if ends_with_for_lookup("wait_for_child"):
        failures.append("wait_for_child does not end in _for and should not trigger")

    # Word splitting.
    if identifier_words("FileStamp") != ["file", "stamp"]:
        failures.append(f"FileStamp split wrong: {identifier_words('FileStamp')}")
    if identifier_words("scroll_to_tail") != ["scroll", "to", "tail"]:
        failures.append(f"scroll_to_tail split wrong: {identifier_words('scroll_to_tail')}")

    # declared_names finds declarations and skips impl and let.
    names = declared_names("fn foo() {}\nstruct Bar;\nlet x = 1;\nimpl Baz {}\nenum Q {}\n")
    if names != ["foo", "Bar", "Q"]:
        failures.append(f"declared_names wrong: {names}")

    # Diff parsing: an added fn with a banned word is reported at its line.
    diff = (
        "diff --git a/crates/x/src/y.rs b/crates/x/src/y.rs\n"
        "index 0000000..1111111 100644\n"
        "--- a/crates/x/src/y.rs\n"
        "+++ b/crates/x/src/y.rs\n"
        "@@ -1,3 +1,5 @@\n"
        " old\n"
        "+fn mint_req_id() -> u64 { 0 }\n"
        "+struct FileStamp { x: u64 }\n"
        " ctx\n"
    )
    added = list(gate._added_declarations(diff))
    names_found = [(p, n) for p, _, n, _ in added]
    if ("crates/x/src/y.rs", "mint_req_id") not in names_found:
        failures.append(f"diff parser missed mint_req_id: {names_found}")
    if ("crates/x/src/y.rs", "FileStamp") not in names_found:
        failures.append(f"diff parser missed FileStamp: {names_found}")

    # The vocabulary mirrors the tiers: banned and restricted are disjoint on
    # the ambiguous-sense words, which live only in restricted.
    for word in ("arm", "narrow", "park", "stash", "land", "claim"):
        if word in BANNED_WORDS:
            failures.append(f"{word} should be restricted, not banned")

    # Compound banned key matched on the whole name, not split on underscore.
    if not banned_hits("pairs_with"):
        failures.append("pairs_with should be banned as a compound key")
    # await_ prefix on a function is banned.
    if not has_await_prefix("await_child"):
        failures.append("await_child should trigger the await_ prefix rule")
    if has_await_prefix("wait_for_child"):
        failures.append("wait_for_child should not trigger the await_ prefix rule")
    # Standard-library _of names are whitelisted.
    if ends_with_of("size_of"):
        failures.append("size_of should be whitelisted, not flagged as _of")
    if not ends_with_of("partial_of"):
        failures.append("partial_of should be flagged as _of")
    # Wire component matching: a substring false negative is closed.
    if "wire" not in _words("auto_wire"):
        failures.append("wire should be banned in auto_wire (not a protocol context)")
    if "wire" in _words("encode_wire_bytes"):
        failures.append("wire should be allowed in encode_wire_bytes (protocol context)")
    # Inflected restricted forms are surfaced.
    if not any(w == "armed" for w, _ in restricted_hits("armed_guard")):
        failures.append("armed should be restricted in armed_guard")
    if not any(w == "claims" for w, _ in restricted_hits("BoundaryClaims")):
        failures.append("claims should be restricted in BoundaryClaims")

    if failures:
        for f in failures:
            print(f"FAIL: {f}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
