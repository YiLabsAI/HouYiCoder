<div align="center">

# houyicoder

### CLI composability. Editor control points. Host-enforced engineering.

A Rust software engineering harness built for engineers who want the speed, SSH reach, and scriptability of a Unix CLI alongside compiler-grade code intelligence, granular diff and approval controls, a cache-aware token economy, and OS-sandboxed execution.

[![CI](https://github.com/YiLabsAI/HouYiCoder/actions/workflows/ci.yml/badge.svg)](https://github.com/YiLabsAI/HouYiCoder/actions/workflows/ci.yml)
[![Coverage](https://codecov.io/gh/YiLabsAI/HouYiCoder/branch/main/graph/badge.svg)](https://codecov.io/gh/YiLabsAI/HouYiCoder)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.96-orange.svg)](rust-toolchain.toml)
[![MCP](https://img.shields.io/badge/MCP-compatible-blue)](https://modelcontextprotocol.io)
[![ACP](https://img.shields.io/badge/ACP-compatible-blue)](https://agentclientprotocol.com)
[![Agent Skills](https://img.shields.io/badge/Agent_Skills-SKILL.md-blue)](https://agentskills.io)

</div>

---

## Design Premise

Coding tools usually force a trade-off between two shapes. Terminal CLIs compose cleanly over SSH, tmux, and CI, yet reduce interaction to scrolling text and blind regex search. GUI editor forks provide structural navigation and visual review, yet tie execution to a local window heap and cannot run headless or survive disconnects. Both often rely on system prompts to ask a stochastic model to respect boundaries, remember repository rules, and audit its own work.

**houyicoder** puts those guarantees in the Rust host instead of the prompt, pairing terminal ergonomics with editor-level structural control:

- **CLI reach with editor control points:** inspect compiler-exact definitions, references, and call hierarchies via LSP, review syntax-colored word-level diffs, govern execution with two-tier risk-calibrated approvals, promote blocking foreground commands to the background mid-run (`b` to detach, `s` to stop), and steer an active turn without aborting it.
- **Control plane separated from model plane:** workspace trust, symlink-safe path canonicalization, OS kernel write fences, token budgets, and deterministic lifecycle hooks execute in Rust outside model control.
- **First-class token and cache mechanics:** byte-stable prompt prefixes, cross-turn reasoning retention, shared-prefix forked compaction that reuses warm conversation prefixes, source-time output shaping, and content-addressed demand paging treat context and TTFT as explicit systems budgets.

```mermaid
flowchart LR
    US["Task / Spec"] --> DS["Design +<br/>Acceptance"] --> A1(["Adversarial<br/>Audit"]) --> IM["Isolated<br/>Implementation"] --> A2(["Deterministic<br/>Hooks + Gates"]) --> RV(["Adversarial<br/>deep-review"]) --> SH["Verified<br/>Ship"]
```

---

## Core Architecture

### 1. One Host, Many Guests
Rather than entangling terminal state with the agent loop in one process, houyicoder separates stateless frontends (`tui`, `ACP` editors, headless runners), the sequenced protocol client (`client`), the session host (`service` + `core`), and the append-only store (`session`) across 21 Rust crates.
- **In-process locally, daemon-ready by protocol:** runs as a single binary over an in-memory transport for zero-setup local work, or as a background host (`houyi --detached`) speaking versioned JSON-RPC with sequence-cursor resume.
- **Crash and disconnect survival:** detach at any time, inspect live hosts via `houyi ps`, reattach a TUI or attach an ACP editor via `houyi attach <session-id>`, and `--continue` or `--fork-session` from durable logs.
- **Process-isolated extensions:** MCP servers, LSP language servers, and lifecycle command hooks run out-of-process behind workspace trust and capability gates, never inside the host heap.

### 2. Interactive Control & Observability
- **Compiler-grade LSP intelligence:** configured language servers resolve definitions, references, implementations, workspace symbols, and incoming/outgoing call hierarchies directly for the agent.
- **Risk-calibrated two-tier permissions:** shell AST and script-interpreter analysis pairs with the OS write fence so safe reads and bounded workspace edits flow cleanly, reversible workspace deletions use a cancellable L1 countdown, and privilege, credential, or unfenced network actions require explicit L2 confirmation.
- **Three-level `/trajectory` & `/context`:** drill from turn-level cost and cache summaries into a viewport-scaled Gantt waterfall with TTFT, throughput, and miss-cause attribution, down to raw redacted payloads. `/context` tracks measured window occupancy, category breakdowns, and compaction thresholds live.

### 3. Cache-Liveness & Demand-Paged Context
- **Byte-stable prefix & liveness state:** frozen session headers, deterministic tool schemas, and generation-tracked retention keep prefixes stable across steps and log exact shortfall causes whenever a miss occurs.
- **Shared-prefix forked compaction:** summarization forks off the warm conversation prefix instead of sending an uncached side prompt, reusing the warm prefix while preserving the active request and recent turns verbatim.
- **Output shaping & CAS demand paging:** verbose build and test logs enter model context as compact deterministic summaries while every raw byte is stored in a content-addressed block store (CAS) for on-demand byte-range paging via `conversation_search`.

### 4. Adversarial Review, Compounding Memory & Kernel Security
- **Built-in `deep-review`:** compiled-in adversarial review workflow requiring a twelve-concern audit, OSS naming verification, and concrete `file:line` counterexample traces before commit.
- **Three-scope structured memory:** `user`, `project`, and `auto` memories with provenance, recall tracking, and failure distillation — compatible out of the box with `.houyicoder/`, `.claude/`, and `.agents/` skills, `.houyicoder/` and `.claude/` subagents and hooks, and `AGENTS.md`, `CLAUDE.md`, `.mcp.json`, and `.lsp.json`.
- **Three-OS sandboxing & keychain secrets:** enforced by **macOS Seatbelt**, **Linux Landlock**, and **Windows Job Objects**, with credentials loaded from macOS Keychain, Windows Credential Manager, or `apiKeyHelper` so API keys never need to sit on disk in plaintext.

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

---

## Open Standards

houyicoder builds on open specifications rather than proprietary lock-in. MCP, Agent Skills, and AGENTS.md are hosted by the [Agentic AI Foundation (AAIF)](https://aaif.io) under the Linux Foundation.

| Standard | Role | Implementation |
|---|---|---|
| **[ACP](https://agentclientprotocol.com)** | Client ↔ Agent protocol | Any ACP-compatible editor, IDE, or automation pipeline drives `houyi` as its agent backend |
| **ACPX** | Streaming telemetry | Backward-compatible ACP extension notifications for token-level deltas and live tool state |
| **[MCP](https://modelcontextprotocol.io)** | Tool connectivity | AAIF standard connecting stdio and HTTP MCP servers behind workspace trust and permission gates |
| **[Agent Skills (`SKILL.md`)](https://agentskills.io)** | Procedural workflows | [AAIF open standard](https://aaif.io/projects/agent-skills) ([spec](https://agentskills.io/specification)) with progressive disclosure — compact metadata at startup, full `SKILL.md` body and `scripts/` or `references/` loaded on demand under token budgets |
| **[LSP](https://microsoft.github.io/language-server-protocol/)** | Code intelligence | Language servers provide symbol definitions, references, diagnostics, and call hierarchies |
| **[`AGENTS.md`](https://agents.md)** | Repository instructions | AAIF project-instruction standard loaded alongside `CLAUDE.md` with edits guarded by the permission gate |

---

## Capabilities

| Domain | Capability | Mechanism |
|---|---|---|
| **Interactive Control** | Live task & child-agent control | Foreground shell commands and subagents appear live in `/tasks` and `/agents` with `b` to background and `s` to stop |
| | Mid-turn steering & queueing | Send steering instructions into an active turn or queue follow-ups without dropping the warm KV cache |
| | Word-diff & scoped approvals | Syntax-highlighted diffs, directory capability grants, and L1 countdown vs L2 confirmation tiers |
| **Multi-Agent & Safety** | Worktree-isolated delegation | Child agents execute in isolated sessions and optional git worktrees with serialized merges |
| | File undo transactions | Structured file edits record prepared/committed snapshots for `/sandbox` inspection and restore |
| **Observability & Audit** | Hash-chained `SessionLog` | Every event links via SHA-256 `prev_hash` so truncation or tampering is detected on load |
| | `/trajectory` & redacted `/export` | Inspect turns, viewport-scaled waterfalls, and raw payloads, or export transcripts with secrets redacted |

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

Persist configuration in `~/.houyicoder/settings.json` (`%USERPROFILE%\.houyicoder\settings.json` on Windows — see [docs/configuration.md](docs/configuration.md) and [docs/settings.schema.json](docs/settings.schema.json)):

```json
{
  "$schema": "https://raw.githubusercontent.com/YiLabsAI/HouYiCoder/main/docs/settings.schema.json",
  "provider": { "base_url": "https://api.example.com/v1" },
  "model": { "id": "<model-id>" },
  "apiKeyHelper": "your-secret-manager read api-key"
}
```

Common CLI commands:

```bash
houyi                                  # start an interactive TUI session
houyi --continue                       # resume the latest free session in this workspace
houyi --resume <sid> --fork-session    # fork a new session from an existing session ID
houyi import --from claude-code <file> # import an external JSONL transcript
houyi --detached                       # start a background session host
houyi ps                               # list live and recoverable detached hosts
houyi attach <session-id>              # attach a TUI to a host (pass --acp for editor stdio bridge)
houyi mcp doctor                       # handshake-verify enabled MCP servers
houyi lsp doctor                       # handshake-verify enabled language servers
houyi cleanup                          # preview session retention pruning (pass --apply to delete)
```

Inside the TUI, press `/` to open `/context`, `/trajectory`, `/tasks`, `/agents`, `/skills`, `/memory`, `/permissions`, `/sandbox`, `/mcp`, `/lsp`, and `/status`.

---

## Engineering Quality Gates

Every commit in this repository is checked by deterministic structural and behavioral gates:

- **Architecture & naming ratchets:** crate dependency whitelists, directory-module rules, file-size and struct-field ratchets, dead-code ratchets, and plain-English comment lints.
- **Rendered buffer & PTY suites:** unit tests, wire-protocol integration suites, rendered terminal-cell assertions across `Safe`, `Console`, and `Rich` glyph grades, and real-binary PTY keystroke journeys.
- **Coverage & cross-OS gates:** workspace line-coverage floor (85%), modified-line diff coverage, Linux/macOS/Windows CI matrices, and `cargo deny` license and RUSTSEC checks.

```bash
make check       # pre-commit gate: fmt, clippy (-D warnings), structure rules, unit suite, diff coverage
make check-full  # pre-push gate: adds workspace coverage floor, all-feature lint, and cross-target checks
make verify      # full gate: adds PTY journeys, native OS sandbox suites, and ACP cross-decode
```

## Terminal Notes

**Glyph detection**: Ghostty, WezTerm, iTerm2, Apple Terminal, Kitty, Alacritty, and the VS Code terminal select rich Unicode glyphs automatically on macOS and Linux, while Windows Terminal selects console Unicode glyphs on Windows. Unrecognized terminals default to portable ASCII (`Safe`). Override at any time with `HOUYICODER_GLYPHS=rich|console|safe`.

**iTerm2 (macOS)**: for mouse-wheel transcript scrolling, open Preferences → Profiles → [profile] → Terminal, **uncheck** "Save lines to scrollback in alternate screen mode", and **check** "Mouse Reporting". Keyboard scrolling (`PageUp`, `PageDown`, `Home`, `End`) works everywhere.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) and [AGENTS.md](AGENTS.md) for architecture rules, naming canons, testing standards, and commit conventions. Open an [issue](https://github.com/YiLabsAI/HouYiCoder/issues) for bugs or a [discussion](https://github.com/YiLabsAI/HouYiCoder/discussions) for design proposals.

## License

[MIT](LICENSE)
