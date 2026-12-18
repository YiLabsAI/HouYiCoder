"""Standard systems-engineering vocabulary for naming gates.

Single source for the canon, the hard-banned jargon, and the restricted
terms that require proof. The deep-review skill (vocabulary.md v1.0) is the
authoritative human-readable canon; this module is its machine-readable mirror
so the commit-message lint, the write-time hook, and the check-time
identifier gate read one set of words instead of three parallel lists that
drift.

A word is matched after splitting an identifier into snake_case and
camelCase tokens, so the keys are lowercase stems (mint, stamp, glance).
Phrase rules that are not single words (the await_ prefix on async
functions, the get_ prefix, the _of and _for pseudo-getter suffixes) live in
scripts/rules/identifiers.py and the identifier gate, not here.
"""

# Canonical nouns, verbs, and suffixes drawn from standard open-source
# codebases (Rust std, rustc, cargo, tokio, ripgrep, Go std, Linux,
# Kubernetes). A new identifier whose words are all in this set is not flagged
# as unfamiliar by report_structure_facts.py. This is a floor, not a ceiling:
# a word absent here is a signal for review, not a ban.
CANON_WORDS: frozenset[str] = frozenset({
    # lifecycle
    "start", "stop", "open", "close", "spawn", "join", "abort", "shutdown",
    "restart", "init", "initialize", "begin", "finish", "complete", "end",
    # ownership and synchronization
    "acquire", "release", "lock", "unlock", "register", "unregister",
    "attach", "detach", "enter", "exit", "enable", "disable", "suspend",
    "resume", "schedule", "cancel", "reserve", "reservation",
    # data and state
    "new", "build", "next", "allocate", "read", "write", "load", "save",
    "get", "set", "insert", "remove", "push", "pop", "take", "replace",
    "clear", "reset", "flush", "apply", "merge", "reduce", "aggregate",
    "filter", "restrict", "parse", "format", "render", "encode", "decode",
    "resolve", "validate", "check", "classify", "stabilize", "rebuild",
    "repair", "prune", "compact", "cache", "split", "join", "sort", "map",
    "collect", "fold", "chain", "zip", "enumerate", "into", "from", "as",
    "with", "by", "at",
    # nouns: synchronization and ownership
    "guard", "permit", "lease", "lock", "mutex", "rwlock", "once", "cell",
    "handle", "token", "credential", "secret", "key",
    "channel", "sender", "receiver", "queue", "stream", "bus",
    "outcome", "output", "report", "exit", "status",
    "sandbox", "policy", "rule", "scope", "grant", "permission", "decision",
    "store", "index", "cache", "log", "journal", "catalog", "registry",
    "snapshot", "descriptor", "summary", "metadata", "entry", "record",
    "fingerprint", "checksum", "digest", "revision", "generation",
    "builder", "config", "options", "spec", "plan",
    # ui and terminal
    "view", "pane", "row", "column", "cell", "line", "span", "style",
    "layout", "cursor", "selection", "scroll", "viewport", "footer",
    "transcript", "badge", "tag", "label",
    # process and io
    "process", "thread", "task", "runner", "server", "client", "endpoint",
    "session", "connection", "socket", "pipe", "fd", "signal",
    # common qualifiers
    "active", "running", "pending", "idle", "ready", "stale", "fresh",
    "local", "remote", "inner", "outer", "head", "tail", "front", "back",
    "first", "last", "next", "prev", "current", "previous",
    "count", "size", "len", "cap", "capacity", "limit", "budget",
    "default", "fallback", "primary", "secondary",
})


# Tier 1 hard-banned jargon and metaphors. Each entry maps the banned stem to
# (replacement_hint, reason). Reject in all new or renamed identifiers, types,
# modules, wire keys, CLI flags, env vars, and commit messages.
#
# Words that ALSO have a legitimate strict-systems sense (arm, narrow, park,
# stash, land, claim) are NOT here: they live in RESTRICTED_WORDS because a
# machine gate cannot tell the banned sense from the valid one, so they are
# surfaced as reminders for the naming audit instead of hard errors.
BANNED_WORDS: dict[str, tuple[str, str]] = {
    "mint": ("next or allocate", "coinage metaphor"),
    "minted": ("allocated", "coinage metaphor"),
    "minting": ("allocating", "coinage metaphor"),
    "stamp": ("fingerprint or record", "ambiguous identity metaphor"),
    "stamped": ("recorded", "ambiguous identity metaphor"),
    "glance": ("inspect or classify", "literary verb"),
    "steady": ("stabilize", "literary verb"),
    "settle": ("complete or flush or apply", "vague catch-all verb"),
    "settled": ("complete or applied", "vague catch-all verb"),
    "retire": ("release or stop", "euphemism for stopping"),
    "retired": ("released or stopped", "euphemism for stopping"),
    "retirement": ("release or stop", "euphemism for stopping"),
    "nudge": ("hint or reminder", "colloquialism"),
    "heal": ("repair or rebuild", "biological metaphor"),
    "seam": ("boundary or interface", "legacy-code jargon"),
    "seams": ("boundaries or interfaces", "legacy-code jargon"),
    "pill": ("badge or tag", "visual slang"),
    "pills": ("badges or tags", "visual slang"),
    "plumb": ("pass or connect", "slang"),
    "plumbed": ("passed or connected", "slang"),
    "plumbing": ("passing or connecting", "slang"),
    "surface": ("view or client or endpoint", "overused abstraction"),
    "surfaces": ("views or clients or endpoints", "overused abstraction"),
    "ending": ("outcome or completion", "unidiomatic result noun"),
    "contact": ("channel or handle", "anthropomorphic conduit word"),
    "ceilinged": ("bounded or capped", "non-standard coined participle"),
    "synthetic": ("derived or stub", "pretentious for a stub or derived value"),
    "arbitrate": ("resolve or decide", "pretentious verb"),
    "hunk": ("change or changed lines", "patch-format jargon in user-facing text"),
    "pairs_with": ("matches", "pretentious phrasing"),
    "wired": ("registered or connected", "slang verb for dependency injection"),
    "wiring": ("registering or connecting", "slang verb for dependency injection"),
}

# The wire stem is banned as a verb or dependency-injection noun (use register,
# connect, install, assemble) but allowed as an adjective or noun for the
# serialized wire protocol. The identifier gate applies this exception: a name
# that is exactly or begins/ends with the protocol forms below is not flagged.
# As a commit-message prose word, "wire" the noun is allowed (wire protocol);
# only the verb forms wired and wiring are banned there.
WIRE_PROTOCOL_CONTEXTS: frozenset[str] = frozenset({
    "to_wire", "from_wire", "wire_format", "wire_bytes", "wire_codec",
    "wire_type", "wire_field", "wire_message",
    "wire_event_kind", "wire_verdict_kind", "wire_error_kind",
    "wire_error_reason", "wire_destination_to_scope",
    "render_trajectory_wire", "render_permission_rules_wire",
    "accumulate_wire_state", "acp_wire", "obs_wire",
    "wire_session", "wire_event", "wire_decision", "wire_id", "wire_rule",
})


def is_wire_protocol_context(name: str) -> bool:
    """Whether a name uses the wire stem in its valid serialized-protocol sense.

    A name carries the protocol sense when one of the protocol compounds
    (wire_format, to_wire, wire_bytes, and so on) appears as a contiguous run
    of whole underscore-separated components, or when a PascalCase DTO alias
    begins with Wire followed by an uppercase type stem (WireSessionId,
    WireRiskTier). Dependency-injection verbs and nouns (wire_service,
    auto_wire, wired, wiring) do not match.
    """
    if name.lower() == "wire":
        return True
    if name.startswith("Wire") and len(name) > 4 and name[4].isupper():
        return True
    parts = name.lower().split("_")
    for token in WIRE_PROTOCOL_CONTEXTS:
        token_parts = token.split("_")
        for i in range(len(parts) - len(token_parts) + 1):
            if parts[i : i + len(token_parts)] == token_parts:
                return True
    return False


# Tier 2 restricted terms. Valid only when their strict systems definition
# holds; using them outside that definition is a major review finding. The
# gate prints a reminder so the author records the contract in the deep-review
# naming audit rather than silently passing.
RESTRICTED_WORDS: dict[str, str] = {
    "lease": "TTL or process-liveness-bounded ownership only; an RAII drop is a Guard or Permit",
    "fence": "OS-kernel sandbox barrier only (Landlock, Seatbelt, Job Object); never UI or RPC context",
    "containment": "OS sandbox isolation only; never a UI view model or approval context",
    "fold": "functional accumulator reduction only; UI collapse uses collapse or expand",
    "folded": "reduced by fold only; UI collapse uses collapsed",
    "tail": "trailing lines or elements of a sequence only; never a shutdown handle",
    "probe": "active capability or liveness probing only; never a lock-acquisition enum",
    "drain": "emptying a queue or buffer only",
    "wake": "Waker or event-loop wakeup only",
    "reap": "crash or parent-death recovery of child processes or worktrees only",
    "orphan": "crash or parent-death recovery only",
    "claim": "authn or JWT claim only; a mutex is a Lock, a once-slot is Once or Cell",
    "claims": "authn or JWT claims only; a mutex is a Lock, a once-slot is Once or Cell",
    "credential": "authentication secret material only; never a non-auth handle or token",
    "park": "std::thread::park only; otherwise use suspend, hold, defer, or queue",
    "parked": "std::thread::park only; otherwise use suspended, held, deferred, or queued",
    "arm": "schedule or enable for lifecycle, branch for match; hardware-trigger metaphor otherwise",
    "armed": "scheduled or enabled for lifecycle; hardware-trigger metaphor otherwise",
    "narrow": "restrict, filter, or limit; collides with UI width otherwise",
    "stash": "git stash only; otherwise use cache, save, or buffer",
    "land": "apply, complete, or arrive; VCS slang otherwise",
    "landed": "applied, complete, or arrived; VCS slang otherwise",
    "pin": "std::pin::Pin or a version or dependency pin only; UI layout uses fixed or locked",
    "pinned": "std::pin::Pin or a version or dependency pin only; UI layout uses fixed or locked",
    "align": "memory or layout alignment only; for equality use matches or equals",
    "inflight": "networking or RPC prose only; in Rust identifiers use active, running, or pending",
}


# UI copy canon for the terminal client, mirroring the "UI copy canon"
# section of AGENTS.md. The UI copy gate reads these lists instead of
# carrying its own copy, so the canon and the gate cannot drift.
#
# Forbidden in hand-written key hints outside the navigation module: the
# "key to action" bridge form. The typed hint component renders "key action"
# directly, so a migration keeps the action words out of ad-hoc literals.
UI_HINT_FORBIDDEN_SUBSTRINGS: tuple[str, ...] = (
    " to select",
    " to close",
    " to back",
    " to kill",
)

# Forbidden in user-visible terminal copy (matched case-insensitively,
# including the regular verb inflections). Internal identifiers, wire method
# names, and protocol fields are exempt through the checker's identifier rule.
UI_FORBIDDEN_WORDS: tuple[str, ...] = ("kill", "abort", "ended")

# Forbidden lowercase chord spellings in user-visible terminal copy. Key
# names are capitalized in hints (Ctrl+O, Shift+Tab).
UI_LOWERCASE_CHORD_PREFIXES: tuple[str, ...] = ("ctrl+", "shift+")
