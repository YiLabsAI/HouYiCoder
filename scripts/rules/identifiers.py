"""Shared Rust declaration extraction and identifier-word splitting.

One source for the declaration regex, the snake_case / camelCase tokenizer,
and the comment/string stripper, used by report_structure_facts.py,
check_identifier_words.py, and scan_naming_debt.py so the scans cannot diverge.
"""
import re

from rules.vocabulary import BANNED_WORDS, RESTRICTED_WORDS, is_wire_protocol_context

# Keywords that introduce a new name, plus the name. The keyword is group 1
# and the name group 2, so a caller can tell a function from a type. impl is
# excluded (it names an existing trait or type). let is excluded as too noisy
# (locals). The regex does not care about the prefixes (pub, pub(crate),
# async, const, unsafe, extern "C") because the keyword and name are captured
# after them.
DECL_RE = re.compile(
    r"\b(fn|struct|enum|trait|const(?!\s+fn\b)|static|type|mod)\s+([A-Za-z_][A-Za-z0-9_]*)"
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

# Declaration names that appear inside a line comment or string literal are
# not real declarations. Strip both before matching so a comment that names a
# banned function is not counted as declaring one, and a string that carries
# a declaration-shaped word is not read as code.
_LINE_COMMENT = re.compile(r"//.*$", re.MULTILINE)
_BLOCK_COMMENT = re.compile(r"/\*.*?\*/", re.DOTALL)
_STRING = re.compile(r'"(?:[^"\\]|\\.)*"')
_CHAR = re.compile(r"'(?:[^'\\]|\\.)'")


def strip_comments_and_strings(text: str) -> str:
    """Remove comments and string/char literals from rust source.

    A declaration-shaped word inside a comment or string is data, not a
    declaration, so the scans that match declarations strip it first. Strings
    are removed before line comments so a URL inside a string does not
    truncate the line at its slashes. This is a lexical approximation and is
    line-scoped: it does not strip a block comment that spans lines, parse
    raw strings, or handle nested block comments. A caller that scans one
    line at a time sees a multi-line block comment only on its first and last
    lines.
    """
    text = _BLOCK_COMMENT.sub(" ", text)
    text = _STRING.sub('""', text)
    text = _CHAR.sub("''", text)
    text = _LINE_COMMENT.sub(" ", text)
    return text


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
    return [m.group(2) for m in DECL_RE.finditer(text)]


def declared_functions(text: str) -> list[str]:
    """Function names introduced by fn declarations, whatever the prefixes.

    A function is told apart from a type or module by the captured keyword, so
    pub fn, pub(crate) async fn, const fn, unsafe fn, and extern "C" fn are all
    recognized without inspecting the text before the keyword.
    """
    return [m.group(2) for m in DECL_RE.finditer(text) if m.group(1) == "fn"]


def declared_items(text: str) -> list[tuple[str, str]]:
    """(keyword, name) for every declaration in a block of rust source."""
    return [(m.group(1), m.group(2)) for m in DECL_RE.finditer(text)]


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