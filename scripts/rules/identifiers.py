"""Shared Rust declaration extraction and identifier-word splitting.

One source for the declaration regex and the snake_case / camelCase tokenizer,
used by report_structure_facts.py (unfamiliar-word report) and
check_identifier_words.py (banned-word gate) so the two scans cannot diverge.
"""
import re

from rules.vocabulary import BANNED_WORDS, RESTRICTED_WORDS, is_wire_protocol_context

# Keywords that introduce a new name. impl is excluded (it names an existing
# trait or type). let is excluded as too noisy (locals).
DECL_RE = re.compile(
    r"\b(?:fn|struct|enum|trait|const|static|type|mod)\s+([A-Za-z_][A-Za-z0-9_]*)"
)

# Standard-library relational idioms that end in _for and are not severed
# pseudo-getters. A pure lookup named foo_for is banned; wait_for and its
# kin are kept.
_FOR_WHITELIST: frozenset[str] = frozenset({
    "wait_for", "search_for", "poll_for", "sleep_for",
})

# Standard-library _of names that are not severed pseudo-getters. A new
# declaration reusing them is not flagged.
_OF_WHITELIST: frozenset[str] = frozenset({
    "size_of", "align_of", "offset_of",
})


def identifier_words(name: str) -> list[str]:
    """Split a snake_case or camelCase identifier into lowercase words of
    length >= 2 with at least one alpha (keeps base64, drops i, x, 1)."""
    raw = name.replace("_", " ")
    spaced = re.sub(r"([a-z])([A-Z])", r"\1 \2", raw)
    return [
        w.lower()
        for w in spaced.split()
        if len(w) >= 2 and any(c.isalpha() for c in w)
    ]


def declared_names(text: str) -> list[str]:
    """Names introduced by declaration keywords in a block of rust source."""
    return [m.group(1) for m in DECL_RE.finditer(text)]


def banned_hits(name: str) -> list[tuple[str, str, str]]:
    """Banned jargon words found in an identifier: (word, replacement, reason).

    A compound key like pairs_with is checked against the whole name first,
    because the tokenizer splits on underscores and would otherwise miss it.
    The wire stem is banned as a verb or dependency-injection noun but allowed
    in its serialized-protocol sense, so a name in a wire-protocol context is
    not flagged for it.
    """
    hits: list[tuple[str, str, str]] = []
    lowered = name.lower()
    entry = BANNED_WORDS.get(lowered)
    if entry is not None:
        replacement, reason = entry
        hits.append((lowered, replacement, reason))
    words = identifier_words(name)
    for w in words:
        e = BANNED_WORDS.get(w)
        if e is not None:
            replacement, reason = e
            hits.append((w, replacement, reason))
    if "wire" in words and not is_wire_protocol_context(name):
        hits.append((
            "wire",
            "register or connect or install",
            "slang verb or dependency-injection noun; allowed only as a "
            "wire-protocol adjective or noun",
        ))
    return hits


def restricted_hits(name: str) -> list[tuple[str, str]]:
    """Restricted words found in an identifier: (word, contract)."""
    words = identifier_words(name)
    return [(w, RESTRICTED_WORDS[w]) for w in words if w in RESTRICTED_WORDS]


def has_get_prefix(name: str) -> bool:
    """Whether a function name uses the C-GETTER get_ prefix (RFC 430).

    A getter takes the receiver and returns a field; the standard idiom is the
    field name itself (fn model), not fn get_model. Test helpers start with
    test_ and are handled by the test-name gate.
    """
    return name.startswith("get_")


def ends_with_of(name: str) -> bool:
    """Whether a name ends with the severed _of pseudo-getter suffix.

    Standard-library names (size_of, align_of, offset_of) are whitelisted.
    """
    if not name.endswith("_of"):
        return False
    return name not in _OF_WHITELIST


def has_await_prefix(name: str) -> bool:
    """Whether an async function name uses the redundant await_ prefix.

    The call site already awaits, so await_foo is banned (RFC 430 and
    vocabulary.md Tier 1); use run_foo, wait_for_foo, or recv_foo.
    """
    return name.startswith("await_")


def ends_with_for_lookup(name: str) -> bool:
    """Whether a name ends with _for as a severed lookup pseudo-getter.

    Standard relational idioms (wait_for, search_for, poll_for, sleep_for) are
    whitelisted and not flagged.
    """
    if not name.endswith("_for"):
        return False
    return name not in _FOR_WHITELIST
