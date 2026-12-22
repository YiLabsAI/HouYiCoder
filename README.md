<div align="center">

# houyicoder

### CLI composability. Editor control points. Host-enforced engineering.

A decoupled Rust coding agent where session continuity, capability permissions, OS sandboxing, and token economics are enforced by the host runtime rather than requested in a prompt.

[![CI](https://github.com/YiLabsAI/HouYiCoder/actions/workflows/ci.yml/badge.svg)](https://github.com/YiLabsAI/HouYiCoder/actions/workflows/ci.yml)
[![Coverage](https://codecov.io/gh/YiLabsAI/HouYiCoder/branch/main/graph/badge.svg)](https://codecov.io/gh/YiLabsAI/HouYiCoder)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.96-orange.svg)](rust-toolchain.toml)
[![MCP](https://img.shields.io/badge/MCP-compatible-blue)](https://modelcontextprotocol.io)
[![ACP](https://img.shields.io/badge/ACP-compatible-blue)](https://agentclientprotocol.com)
[![Agent Skills](https://img.shields.io/badge/Agent_Skills-SKILL.md-blue)](https://agentskills.io)

</div>

---

## Why houyicoder

Most coding agents couple terminal rendering, tool execution, and conversation state inside a single loop, relying on prompt instructions for safety and treating context windows as append-until-full buffers. **houyicoder** separates the deterministic control plane from the model plane and pairs Unix CLI reach with structural control points normally reserved for an IDE:

| Capability | What it means in practice |
|---|---|
| **Decoupled Session-Host Topology** | Stateless frontends (`tui`, `ACP` editors, CI runners) speak a sequenced JSON-RPC protocol to the Rust session host over in-memory channels locally or background sockets (`houyi --detached`). Survive terminal crashes or SSH drops, inspect hosts with `houyi ps`, reattach a TUI or editor via `houyi attach <sid>`, and branch timelines with `--fork-session`. |
| **Continuous Execution Control** | Query compiler-exact definitions, references, and call hierarchies via LSP, inspect syntax-colored word-level diffs, promote a blocking foreground command or subagent to the background mid-run (`b` to detach, `s` to stop), and steer an active turn without discarding the warm KV cache. |
| **Pareto-Optimal Token & Cache Engine** | Frozen session-epoch headers, cross-turn reasoning retention, between-turn warm-prefix idle compaction, source-time build-log shaping, content-addressed (`CAS`) demand paging, and durable overflow recovery keep bandwidth and TTFT low while driving cache reuse toward the information-theoretic ceiling. |
| **Kernel-Fenced Governance & Memory** | Shell AST and interpreter effect analysis pairs with **macOS Seatbelt**, **Linux Landlock**, and **Windows Job Objects** — routine workspace work flows without prompts, reversible deletes use a cancellable L1 countdown, and privilege, credentials, or unfenced egress require L2 confirmation. Built-in `deep-review` and three-scope (`user`, `project`, `auto`) memory compound lessons across runs. |

---

## Quick Start

Signed installers for macOS, Linux, and Windows are planned for the `1.0.0` release. Build from source with Rust `1.96` (pinned in [rust-toolchain.toml](rust-toolchain.toml)):

```bash
git clone https://github.com/YiLabsAI/HouYiCoder.git
cd HouYiCoder && cargo build --release

export OPENAI_API_KEY=sk-...
export OPENAI_BASE_URL=https://api.example.com/v1

./target/release/houyi --model <model-id>
```

Persist configuration in `~/.houyicoder/settings.json` (`%USERPROFILE%\.houyicoder\settings.json` on Windows — see [docs/configuration.md](docs/configuration.md) and [docs/settings.schema.json](docs/settings.schema.json)). Credentials can resolve from macOS Keychain, Windows Credential Manager, or `apiKeyHelper` so plaintext API keys never sit on disk:

```json
{
  "$schema": "https://raw.githubusercontent.com/YiLabsAI/HouYiCoder/main/docs/settings.schema.json",
  "provider": { "base_url": "https://api.example.com/v1" },
  "model": { "id": "<model-id>" },
  "apiKeyHelper": "your-secret-manager read api-key"
}
```

Common CLI workflows:

```bash
houyi                                  # start an interactive TUI session
houyi --continue                       # resume the latest free session in this workspace
houyi --resume <sid> --fork-session    # branch a new session from an existing session ID
houyi --detached                       # start a background session host
houyi ps                               # list live and recoverable detached hosts
houyi attach <session-id>              # attach a TUI to a host (pass --acp for editor stdio bridge)
houyi import --from claude-code <file> # import an external JSONL session log
houyi mcp doctor                       # handshake-verify enabled MCP servers
houyi lsp doctor                       # handshake-verify enabled language servers
houyi cleanup                          # preview session retention pruning (pass --apply to delete)
```

Inside the TUI, press `/` to open `/context` (measured occupancy, category estimates, compaction thresholds), `/trajectory` (three-level turn, Gantt waterfall, and redacted payload inspector), `/tasks` (live foreground and background commands), `/agents` (subagent fleet), `/skills`, `/memory`, `/permissions`, `/sandbox`, `/mcp`, `/lsp`, and `/status`.

**Zero-rewrite ecosystem compatibility** — houyicoder natively discovers existing repository assets across `.houyicoder/`, `.claude/`, and `.agents/`:
- Skills (`SKILL.md`), subagent definitions, and `PreToolUse` / `PostToolUse` / `PostToolUseFailure` command hooks
- `AGENTS.md` and `CLAUDE.md` project instructions, `.mcp.json` tool servers, and `.lsp.json` language servers

---

## Architecture

Across 20 workspace crates, houyicoder enforces a strict **One Host, Many Guests** boundary: frontends, MCP servers, LSP servers, and command hooks never share the host heap, and every state transition is recorded to a tamper-evident, SHA-256 hash-chained `SessionLog`.

```mermaid
flowchart TB
    subgraph C["STATELESS CLIENTS — attach, detach, or switch frontends mid-run"]
        direction LR
        TUI["Terminal TUI<br/>diffs · tasks · trajectory"] ~~~ IDE["Editors & IDEs<br/>native ACP"] ~~~ PIPE["Headless CI &<br/>Remote Clients"]
    end

    PROTO["VERSIONED WIRE PROTOCOL — sequenced frames + resume cursors · ACP + ACPX over JSON-RPC"]

    subgraph H["RUST SESSION HOST — deterministic control plane"]
        direction TB
        subgraph WF["WORKFLOW & ISOLATED FLEET"]
            direction LR
            SPEC["Spec &<br/>Acceptance"] ~~~ IMPL["Worktree-Isolated<br/>Child Agents"] ~~~ REV["Adversarial<br/>deep-review"]
        end
        subgraph CP["CONTROL PLANE"]
            direction LR
            PRM["Two-Tier Permission Gate<br/>AST effect scan · workspace trust"] ~~~ BUD["Cache-Liveness &<br/>Compaction Economy"] ~~~ EXT["Governed Extension Gate<br/>Skills · Hooks · MCP · LSP"]
        end
        subgraph MP["EXECUTION PLANE"]
            direction LR
            CTX["Demand-Paged Context<br/>CAS · Memory · LSP · Skills"] ~~~ RUN["Streaming Agent Core<br/>live steering · task promotion"] ~~~ TLS["Guarded Tool &<br/>Hook Dispatch"]
        end
        subgraph EV["SELF-EVOLUTION"]
            direction LR
            OBS["Per-Step Telemetry<br/>TTFT · cache ledger · outcomes"] --> RWD["Failure & Waste<br/>Distillation"] --> MEM["Three-Scope<br/>Durable Memory"]
        end
        WF ==> CP
        CP ==> MP
        MP ==> EV
        EV -.->|"recalled rules & lessons"| CTX
    end

    LOG["IMMUTABLE STORAGE — SHA-256 hash-chained SessionLog + CAS block store + file undo transactions"]
    SBX["ISOLATION SUBSTRATE — macOS Seatbelt · Linux Landlock · Windows Job Objects"]

    subgraph W["WORKSPACE & OUT-OF-PROCESS SERVERS"]
        direction LR
        FS["Repository & Git Worktrees<br/>.houyicoder · .claude · .agents"] ~~~ SRV["MCP & LSP<br/>Out-of-Process Servers"]
    end

    LLM["MODEL ENDPOINTS — any OpenAI-compatible chat completions API"]

    C <==> PROTO
    PROTO <==> H
    H <==> LOG
    H ==> SBX
    SBX ==> W
    H <==>|"HTTPS, streamed"| LLM
```

### Systems Design Highlights

- **Elastic context & non-bricking overflow recovery:** small and standard windows scale compaction thresholds proportionally while large (`1M`) windows cruise inside a low-latency working band backed by full-window safety headroom. Model windows resolve from `/v1/models` metadata, catalog rules, or rejected-request inference, and oversized single inputs or tool blocks fold durably into head/tail previews paged via `conversation_search` so a session never bricks at the limit.
- **Warm-prefix between-turn compaction:** when a completed turn crosses the economy threshold, summarization runs in the background over the warm prefix while the input prompt stays unlocked, avoiding cold side-prompts and next-turn stalls.
- **Worktree-isolated multi-agent fleet & file undo:** child agents execute in isolated sessions (with seeded cache state across resumes and optional git worktrees), and structured file edits record prepared/committed snapshots inspectable and restorable via `/sandbox`.
- **Adversarial `deep-review` & failure distillation:** compiled-in review enforces twelve engineering concerns, OSS naming canons, and `file:line` counterexample traces before commit, while tool failures and user corrections distill into durable repository rules.

---

## Open Standards

houyicoder builds on vendor-neutral specifications rather than proprietary lock-in. MCP, Agent Skills, and AGENTS.md are hosted by the [Agentic AI Foundation (AAIF)](https://aaif.io) under the Linux Foundation.

| Standard | Role | Implementation |
|---|---|---|
| **[ACP](https://agentclientprotocol.com)** | Client ↔ Agent protocol | Any ACP-compatible editor, IDE, or automation pipeline drives `houyi` as its native backend |
| **ACPX** | Streaming telemetry | Backward-compatible ACP extension notifications for token-level deltas and live tool progress |
| **[MCP](https://modelcontextprotocol.io)** | Tool connectivity | AAIF standard connecting stdio and HTTP MCP servers behind workspace trust and permission gates |
| **[Agent Skills (`SKILL.md`)](https://agentskills.io)** | Procedural workflows | [AAIF open standard](https://aaif.io/projects/agent-skills) ([spec](https://agentskills.io/specification)) with progressive disclosure — compact metadata at startup, full `SKILL.md` body and `scripts/` or `references/` loaded on demand under token budgets |
| **[LSP](https://microsoft.github.io/language-server-protocol/)** | Code intelligence | Language servers provide symbol definitions, references, diagnostics, and call hierarchies |
| **[`AGENTS.md`](https://agents.md)** | Repository instructions | AAIF project-instruction standard loaded alongside `CLAUDE.md` with edits guarded by the permission gate |

---

## Engineering Quality Gates

Every commit in this repository is enforced by deterministic structural, behavioral, and performance checks:

- **Architecture & naming ratchets:** crate dependency whitelists, directory-module topology rules, file-size and struct-field ratchets, dead-code ratchets, and plain-English comment lints.
- **Rendered buffer & PTY suites:** unit tests, wire-protocol integration suites, rendered terminal-cell assertions across `Safe`, `Portable`, and `Rich` glyph grades, and real-binary PTY keystroke journeys.
- **Coverage, supply-chain & live cache benchmarks:** workspace line-coverage floor (85%), modified-line diff coverage, Linux/macOS/Windows CI matrices, `cargo deny` license and RUSTSEC checks, and reproducible prompt-cache / TTFT benchmarks.

```bash
make check            # pre-commit gate: fmt, clippy (-D warnings), structure rules, unit suite, diff coverage
make check-full       # pre-push gate: adds workspace coverage floor, all-feature lint, and cross-target checks
make verify           # release gate: adds PTY journeys, native OS sandbox suites, and ACP cross-decode
make benchmark cache  # live endpoint benchmark: steady-state cache reuse, child resume, and long-session TTFT
```

## Terminal Notes

**Glyph detection**: On macOS, Ghostty, WezTerm, iTerm2, Apple Terminal, Kitty, Alacritty, and the VS Code terminal select rich Unicode glyphs, while other interactive UTF-8 sessions such as tmux or SSH select the emoji-free portable set. On Windows, modern terminals select portable while legacy conhost stays on ASCII even under Git Bash with UTF-8 variables. On Linux and WSL, interactive UTF-8 terminals select portable. Unknown non-UTF-8 terminals default to ASCII (`Safe`). Override at any time with `HOUYICODER_GLYPHS=rich|portable|safe` (`console` is accepted as an alias for `portable`).

**iTerm2 (macOS)**: for mouse-wheel transcript scrolling, open Preferences → Profiles → [profile] → Terminal, **uncheck** "Save lines to scrollback in alternate screen mode", and **check** "Mouse Reporting". Keyboard scrolling (`PageUp`, `PageDown`, `Home`, `End`) works everywhere.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) and [AGENTS.md](AGENTS.md) for architecture rules, naming canons, testing standards, and commit conventions. Open an [issue](https://github.com/YiLabsAI/HouYiCoder/issues) for bugs or a [discussion](https://github.com/YiLabsAI/HouYiCoder/discussions) for design proposals.

## License

[MIT](LICENSE)
