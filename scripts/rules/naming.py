"""Shared naming rules — single source for test-name limits (check_rust_naming
gate + hook_rust write-time hook).

Constants only: each caller applies them in its own scan context. Keeping
the limits here means the check-time gate and write-time hook agree without
a parallel wordlist to drift.
"""
import re

# Test-name limits shared by check_rust_naming (check-time gate) and
# hook_rust (write-time hook). <=4 underscores (5 words fragments the name);
# <=50 chars (trim, move detail into a doc).
TEST_UNDERSCORE_CAP = 4
TEST_NAME_LEN_HARD = 50

# Function words that cannot end a name: they take a complement, so a name
# ending in one is a severed phrase, not a name. A test called
# test_mandatory_deny_read_and is missing its object; test_inner_half_open_after
# is missing what it comes after. These arise from trimming a too-long name by
# dropping trailing segments, which satisfies the underscore cap while
# destroying the sentence -- the cap counts separators and cannot see that the
# clause no longer closes. Renaming for the behavior is the fix; cutting the
# last word is not. Shared so the check-time gate and the write-time hook's
# shortening example agree on what a closed phrase is.
DANGLING_TAIL_WORDS = frozenset(
    {
        "a", "an", "the", "and", "or", "but", "not", "no", "as", "than", "that",
        "if", "when", "then", "after", "before", "with", "without", "from",
        "to", "into", "of", "on", "at", "for", "in", "by", "is", "are", "was",
        "were", "be", "been", "has", "have", "do", "does", "can", "must",
        "should", "will", "it", "its",
    }
)

# Jargon blocklist for test fn + file names. "mid-run" is ad-hoc jargon (not a
# standard term); block so names use descriptive vocabulary (during_run,
# concurrent, control plane). "in-flight" is a standard distributed-systems
# term and is NOT blocked.
JARGON = re.compile(r"mid[-_]?run", re.IGNORECASE)

# Module file-name suffixes that hide what the module owns. A file inside a
# pipeline directory does not need to say "stage" again; an abbreviation
# ("bench") or an academic term ("corpus") leaves the reader guessing. Each
# suffix carries the reason it is rejected, so the error names the actual
# problem instead of one generic sentence that fits only the first entry.
BANNED_MODULE_SUFFIXES: dict[str, str] = {
    "_stage": "the enclosing directory already says what stage it holds",
    "_bench": "an abbreviation; name the benchmark",
    "_corpus": "an academic term; name the data the file holds",
}

# Top-level module whitelist for the four core crates (002 §6.3–§6.4).
# Shared by check_rust_naming (check-time) and hook_rust (write-time).
ALLOWED_TOP_MODULES: dict[str, frozenset[str]] = {
    "crates/houyicoder-tui/src": frozenset({
        "lib", "app", "command", "composition", "input", "keys", "session",
        "transcript", "ui", "view", "workflow", "bench_api", "frame_timing",
        "test_harness",
    }),
    "crates/houyicoder-core/src": frozenset({
        "lib", "agent", "observability", "provider", "snapshot",
    }),
    "crates/houyicoder-core/src/agent": frozenset({
        "append", "builder", "compaction", "context", "exports", "hook",
        "inference", "memory", "multi_agent", "runner_config", "skill",
        "status", "tests", "tools", "turn", "worktree",
    }),
    "crates/houyicoder-service/src": frozenset({
        "lib", "acp", "agent_registry", "child_process", "composition", "consent",
        "diagnostics", "lifecycle", "local_ipc", "lsp", "mcp", "protocol_adapter",
        "sandbox_policy", "server", "turn_events",
    }),
    "crates/houyicoder-cli/src": frozenset({
        "main", "acp", "cli_args", "composition", "detach", "export_view",
        "local_host", "lsp", "mcp", "session", "tests", "trajectory",
    }),
}

# Exact legacy production mod.rs paths under crates/*/src/ (pinned by path,
# not count, so deleting one cannot license creating another).
ALLOWED_MOD_RS: frozenset[str] = frozenset({
    "crates/houyicoder-core/src/observability/mod.rs",
    "crates/houyicoder-protocol/src/acp_wire/mod.rs",
    "crates/houyicoder-protocol/src/frontend/mod.rs",
    "crates/houyicoder-skill/src/disclose/mod.rs",
})
