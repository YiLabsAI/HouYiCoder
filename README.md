<div align="center">

# houyicoder

### Models converge. Engineering compounds.

An AI software engineering system built around any model — enforced
workflow, decoupled runtime, governed extensibility, and verifiable
execution from a single local binary to cloud deployment.

[![CI](https://github.com/YiLabsAI/HouYiCoder/actions/workflows/ci.yml/badge.svg)](https://github.com/YiLabsAI/HouYiCoder/actions/workflows/ci.yml)
[![Coverage](https://codecov.io/gh/YiLabsAI/HouYiCoder/branch/main/graph/badge.svg)](https://codecov.io/gh/YiLabsAI/HouYiCoder)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.96-orange.svg)](rust-toolchain.toml)
[![MCP](https://img.shields.io/badge/MCP-compatible-blue)](https://modelcontextprotocol.io)
[![ACP](https://img.shields.io/badge/ACP-compatible-blue)](https://agentclientprotocol.com)

</div>

The first generation of coding agents traded away fifty years of
software engineering infrastructure for a chat loop. Compiler-grade
symbol navigation, adversarial code review, tamper-evident audit trails,
durable repository knowledge — abandoned, because text in and diffs out
was enough to demo, and raw model capability covered the gap.

That trade stops paying. Models are converging: whichever frontier model
you rent this quarter, everyone rents next quarter. A system prompt can
*request* discipline, but it cannot enforce boundaries, cannot survive a
client crash, and accumulates nothing across sessions.

**houyicoder** puts the engineering in the host system, not the prompt:
design and acceptance criteria before code, independent adversarial
review before commit, OS-level sandboxing and fail-closed permissions
the model cannot talk its way past, a hash-chained log of every action,
and structured memory that compounds in your repository over time.

```mermaid
flowchart LR
    US["Task / Story"] --> DS["Design +<br/>acceptance"] --> A1(["adversarial<br/>audit"]) --> IM["Implement"] --> A2(["deterministic<br/>gates + hooks"]) --> RV(["adversarial<br/>deep-review"]) --> SH["Ship"]
```

---

## Architectural differentiators

### 1. Decoupled Client ↔ Session Host ↔ SessionLog
Most CLI agents entangle terminal UI state directly with the agent loop
in one process heap: close the terminal and the run dies; add an IDE or
cloud mode and you rewrite the product.

houyicoder strictly separates **Frontend Clients** (`tui`, `ACP`), the
**Protocol Client** (`client` with sequence cursors), the **Session
Host** (`service` + `core`), and the **Append-Only SessionLog**
(`session`).
- **One binary locally, cloud-ready by topology:** ships as a single
  zero-dependency Rust binary using an in-memory transport for instant
  local startup, while speaking the exact versioned protocol needed to
  host sessions remotely in the cloud and attach thin clients (Terminal,
  IDE, Editor, Web, CI) from anywhere.
- **Detach, reattach, and crash survival:** launch `--detached` (or
  detach mid-work), survive terminal disconnects or UI crashes, list
  live hosts with `houyi ps`, reattach a TUI or bridge an ACP editor
  via `houyi attach <session-id>`, and `--continue` or `--fork-session`
  from durable logs after a machine reboot.

### 2. Native, governed extensibility — zero-friction ecosystem migration
Where other harnesses bolt capabilities onto unverified plugins sharing
host memory, houyicoder builds extensibility into its governed control
plane: **Skills** (`SKILL.md`), **Custom Subagents**, **Lifecycle
Hooks** (`PreToolUse`, `PostToolUse`, `PostToolUseFailure`), **MCP**
tool servers, and **LSP** language servers all execute behind workspace
trust, capability grants, and OS sandboxes.

Teams migrate from Claude Code and compatible ecosystems **without
rewriting existing assets** — houyicoder natively discovers and loads:
- `.claude/skills/`, `.agents/skills/`, and `.houyicoder/skills/`
- `.claude/agents/` and `.houyicoder/agents/` subagent definitions
- `.claude/settings.json` and `.houyicoder/settings.json` lifecycle hooks
- `CLAUDE.md` and `AGENTS.md` project instructions, `.mcp.json`, and `.lsp.json`

### 3. Enforced SDLC & built-in adversarial review
Every non-trivial change moves through explicit design contracts,
isolated child-agent execution (with optional per-agent git worktrees),
deterministic hook gates, and the compiled-in `deep-review` skill — an
independent adversarial pass that requires concrete counterexample
traces and enforces top-tier open-source naming canons before commit.

### 4. Measured token economy, compiler-grade LSP & kernel isolation
- **Measured context accounting:** `/context` reports session occupancy
  against the model window, measured from the last provider turn or
  estimated locally and labeled as estimated, a category-level local token
  estimate for system instructions, tools, recalled memory, skills, and
  conversation history, the cache-prefix size and provider-reported hit
  rate when available, and the compaction summary. Compaction folds the
  model view only: the raw append-only event log is retained and
  recoverable.
- **Compiler-grade code intelligence:** configured LSP servers answer
  definitions, references, workspace symbols, and call hierarchies with
  compiler precision instead of blind text search.
- **Defense-in-depth security:** canonicalized path checks backed by
  macOS Seatbelt, Linux Landlock, and Windows Job Objects; credentials
  load from OS Keychain (macOS/Windows) or `apiKeyHelper` so plaintext
  API keys never touch disk, and repository configs can never supply
  secret-fetching commands.

---

## Architecture

```mermaid
flowchart TB
    subgraph C["CLIENTS — stateless frontends, attach or detach at any time"]
        direction LR
        TUI["Terminal TUI"] ~~~ IDE["IDE / Editor (ACP)"] ~~~ PIPE["CI & Future GUI / Web"]
    end

    PROTO["VERSIONED PROTOCOL — typed frames + resume cursor · ACP + ACPX over JSON-RPC"]

    subgraph H["SESSION HOST (HARNESS) — in-process locally today, local or cloud daemon by design"]
        direction TB
        subgraph WF["ENGINEERING WORKFLOW"]
            direction LR
            SPEC["Design +<br/>acceptance"] ~~~ IMPL["Implement"] ~~~ REV["Adversarial<br/>deep-review"] ~~~ AGT["Child agents<br/>isolated session · git worktree"]
        end
        subgraph CP["CONTROL PLANE — deterministic, replayable"]
            direction LR
            BUD["Token budget"] ~~~ PRM["Permission gate<br/>workspace trust · fail-closed"] ~~~ EXT["Extension gate<br/>skills · hooks · MCP · LSP"]
        end
        subgraph MP["EXECUTION PLANE — one bounded model step per turn"]
            direction LR
            CTX["Context engine<br/>memory · LSP · skills"] ~~~ RUN["Agent core"] ~~~ TLS["Tools + hooks"]
        end
        subgraph EV["SELF-EVOLUTION"]
            direction LR
            OBS["Measure every turn"] --> RWD["Reward gate"] --> MEM["Durable lesson"]
        end
        WF ==> CP
        CP ==> MP
        MP ==> EV
        EV -.->|"lessons feed the next task"| MP
    end

    LOG["DURABLE STORAGE — append-only SHA-256 hash-chained SessionLog + undo snapshots"]
    SBX["OS SANDBOX — macOS Seatbelt · Linux Landlock · Windows Job Objects"]

    subgraph W["WORKSPACE, ECOSYSTEM & PROVIDERS"]
        direction LR
        FS["Repository + worktrees<br/>.houyicoder · .claude · .agents"] ~~~ SRV["MCP & LSP servers"] ~~~ LLM["Model endpoints<br/>any OpenAI-compatible"]
    end

    C <==> PROTO
    PROTO <==> H
    H <==> LOG
    H ==> SBX
    SBX ==> W
```

## Open standards

| Standard | Role | What it gives you |
|---|---|---|
| **[ACP](https://agentclientprotocol.com)** | Drive the host | Any ACP-compatible editor, IDE, or pipeline connects to houyicoder as its agent backend |
| **ACPX** | Stream rich telemetry | Open extension namespace over ACP (such as token-level streaming deltas); stock ACP clients ignore unknown notifications and keep working |
| **[MCP](https://modelcontextprotocol.io)** | Extend tools | External stdio and HTTP MCP servers register alongside native tools behind the same permission and trust gates |
| **[LSP](https://microsoft.github.io/language-server-protocol/)** | Understand code | Language servers supply symbol definitions, references, implementations, and call hierarchies |
| **Skills (`SKILL.md`)** | Package procedures | Portable, on-demand engineering workflows budgeted and measured like all other context |

## Capabilities

| Area | Capability | Mechanism |
|---|---|---|
| **Workflow & Multi-Agent** | Isolated delegation | Child agents run in their own session and optional git worktree (`--worktree`), inheriting budgets and permission gates |
| | Deterministic hooks | `PreToolUse`, `PostToolUse`, and `PostToolUseFailure` command hooks allow, deny, or amend tool calls |
| | Human-in-the-loop & steering | Per-edit diff approval, scoped directory grants, and live mid-turn steering without aborting the run |
| **Memory & Evolution** | Three-scope structured memory | User, repository-local, and auto-recalled memories with provenance tracking and promote/demote lifecycle |
| | Closed-loop self-evolution | Wasted turns and tool failures are distilled into durable repository lessons recalled on matching future tasks |
| **Observability & Audit** | Hash-chained `SessionLog` | Every event links via SHA-256 `prev_hash`; tampering or truncation is detected on replay |
| | `/trajectory` & redacted `/export` | Inspect turn → event → payload with latency, cache-hit rate, and cost; export shareable records with secrets redacted |

---

## Quick start

Signed installers for macOS, Linux, and Windows are in preparation for
the `1.0.0` release. Build from source today:

```bash
# 1. Build (Rust 1.96, pinned in rust-toolchain.toml)
git clone https://github.com/YiLabsAI/HouYiCoder.git
cd HouYiCoder && cargo build --release

# 2. Configure any OpenAI-compatible endpoint
export OPENAI_API_KEY=sk-...
export OPENAI_BASE_URL=https://api.example.com/v1

# 3. Run in your project
./target/release/houyi --model <model-id>
```

Persist configuration in `~/.houyicoder/settings.json`
(`%USERPROFILE%\.houyicoder\settings.json` on Windows; full reference in
[docs/configuration.md](docs/configuration.md) and JSON Schema in
[docs/settings.schema.json](docs/settings.schema.json)):

```json
{
  "$schema": "https://raw.githubusercontent.com/YiLabsAI/HouYiCoder/main/docs/settings.schema.json",
  "provider": { "base_url": "https://api.example.com/v1" },
  "model": { "id": "<model-id>" },
  "apiKeyHelper": "your-secret-manager read api-key"
}
```

Session, detached-host, import, MCP, and LSP commands:

```bash
houyi                                  # start an interactive TUI session
houyi --continue                       # resume the latest free session in this workspace
houyi --resume <sid> --fork-session    # branch a new session from an existing session ID
houyi import --from claude-code <file> # import an external JSONL transcript into sessions/
houyi --detached                       # start a background session host
houyi ps                               # list live and stale detached hosts
houyi attach <session-id>              # attach a TUI to a detached host (add --acp for stdio ACP bridge)
houyi mcp list                         # list resolved MCP servers across user, project, and env scopes
houyi mcp doctor                       # verify enabled MCP servers with a live handshake
houyi lsp doctor                       # verify enabled language servers with a live handshake
houyi cleanup                          # preview session retention pruning (--apply to execute)
```

Inside the TUI, type `/` to open the command palette: `/context`
inspects token budgets, `/skills` and `/agents` inspect loaded
extensions, `/mcp` and `/lsp` manage servers live, `/trajectory` drills
into turn and event history, and `/status` reports model, sandbox, and
endpoint state.

---

## Engineering quality gates

houyicoder is built by houyicoder under machine-checked architectural
invariants on every commit:

- **Enforced architecture & naming:** crate dependency whitelist,
  directory-module topology, file-size and struct-field ratchets,
  dead-code ratchets, and comment hygiene fail the build on violation.
- **Rendered buffer & real-PTY suites:** unit tests, cross-layer
  protocol integration suites, rendered terminal-cell assertions, and
  real-binary PTY keystroke journeys; cross-path invariants are
  mutation-verified.
- **Dual coverage gates:** workspace line-coverage floor plus a strict
  diff-coverage gate on modified lines.
- **Three-OS CI & supply-chain checks:** Linux, macOS, and Windows CI
  matrices plus `cargo deny` license and RUSTSEC advisory audits.

```bash
make check   # commit gate: fmt, clippy (-D warnings), structure rules, unit tests, diff coverage
make verify  # full gate: adds PTY, OS sandbox, and cross-layer integration suites
```

## Terminal notes

**iTerm2 (macOS)**: for mouse-wheel transcript scrolling, open
Preferences → Profiles → [profile] → Terminal, **uncheck** "Save lines
to scrollback in alternate screen mode", and **check** "Mouse
Reporting". Ghostty and other modern terminals work without extra
configuration. Keyboard scrolling: `PageUp` / `PageDown`, `End` to
return to the latest output.

## Contributing

Start with [CONTRIBUTING.md](CONTRIBUTING.md); engineering, testing,
naming, and commit standards live in [AGENTS.md](AGENTS.md). Open an
[issue](https://github.com/YiLabsAI/HouYiCoder/issues) for bug reports
or a [discussion](https://github.com/YiLabsAI/HouYiCoder/discussions)
for architecture and roadmap discussions.

## License

[MIT](LICENSE)
