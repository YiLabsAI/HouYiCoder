# houyicoder Development Guidelines

This document is the single source of truth for engineering rules, mirroring
established agent engineering guidelines and translated to Rust + houyicoder's architecture.
CONTRIBUTING.md is intentionally minimal and points here.

## Architectural Principles

Non-negotiable. Violating them requires explicit approval + a migration plan.

### 1. Plan First
Industrial-grade design: plan before implementing. Design docs required for
features touching multiple crates. Before coding, identify the state owner and
expected change radius. A local bug spreading across unrelated modules, a new
field on central App state, or a parameter threaded through several callers is
a design warning: restore encapsulation instead of normalizing the fan-out.
Non-functional targets:

| Metric | Target |
|--------|--------|
| Build (cargo check workspace) | < 30s incremental |
| Test gate (make check) | < 30s warm, < 120s cold (CHECK_BUDGET_WARM/COLD) |
| Clippy | Zero warnings (-D warnings) |
| rustfmt | Zero diffs |

### 2. Type First (Schema First, Rust)
All public boundaries must be explicitly typed.
- No Box<dyn Any> / untyped boundaries; use concrete types or trait objects
  with typed interfaces.
- Protocol types derive serde::Serialize/Deserialize; versioned + backward-
  compatible.
- Capability tokens are typed enums, not strings.

### 3. Data-Driven & Self-Evolving
Metrics drive decisions; new capabilities require measurable eval criteria;
runtime metrics inform optimization, measured by the eval harness.

### 4. Immutable State
Prefer append-only event logs over in-place mutation. State transitions
produce new versions. Critical for checkpoint/restore and replay
(SessionStore).

### 5. Full-Stack Observability
Every critical path traceable end-to-end. OpenTelemetry spans; structured
logs with correlation IDs; metrics exported. **No silent failures** — tool
errors surface with context.

### 6. Security by Default
- unsafe_code = "deny" (workspace lint, enforced in make check).
- No panics in library code — return Result; expect/unwrap only in
  tests or behind a documented invariant.
- Untrusted data (memory recall, file contents, tool/MCP results, graph
  summaries) enters the prompt under an explicit untrusted-data framing.
- Capability-scoped, deny-by-default for all guests.

### 7. Documentation as Code
- /// doc comments required on all public items. Write prose with bare
  identifiers (no backtick markup) -- same rule as // comments, enforced by
  scripts/check_rs_comments.py. Rustdoc renders Markdown structure (lists,
  emphasis) fine, but code identifiers go bare, not in backticks.
- Doctests (/// # Examples) for non-trivial public APIs.
- Crate-level //! docs explain the crate's role + links to design docs.

### 8. Architecture Artifacts
Major features need a design doc with Mermaid diagrams. Required: component
diagram for new crates; sequence diagram for cross-crate flows. The master
architecture diagram MUST be updated when layering changes.

### 9. Dependency Governance
- Minimal dependencies; prefer std over external crates.
- All new deps require review: why (no std/alternative?), license (MIT/
  Apache preferred), maintenance, transitive impact.
- cargo deny check (licenses + RUSTSEC advisories) once wired.
- MSRV declared in rust-toolchain.toml.

### 10. Bug-Driven Testing
Bug fixes follow red-green-refactor: write a failing test that reproduces the
bug, then fix. Before changing UI, record the existing layout, styling, keys,
focus, scrolling, dismissal, and resume contract. Visual fixes assert rendered
cells; terminal cursor or key-order fixes require PTY coverage. An unrelated UX
change discovered only by dogfooding is a missing regression test.

### houyicoder-specific architectural rules (inviolable)
- **One host, many guests.** The Rust daemon holds all trust; every other
  component is a guest via the protocol. Guests never share the host heap.
  No in-process bypass of the protocol (a common pitfall in agent CLIs).
- **No scripting runtime in the host.** Workflows are declarative data;
  TypeScript only compiles to WASM for plugins.
- **Control plane ≠ model plane.** Determinism lives in the control plane;
  the model plane executes one bounded step. Non-deterministic leaves (LLM
  responses, memory recall, graph queries) are snapshot-persisted for replay.
- **Reproducibility = control-plane-flow reproducible + snapshot-replay**,
  not literal re-run.
- **Token is a first-class budget** — explicit, measured, cache-aware.
- **Three regions, three questions.** Everything the terminal shows answers
  exactly one of them, and that answer decides where it lives:

  | Region | Question | Properties |
  |---------|----------|------------|
  | transcript | what happened, and what is the current state of the work | permanent, scrolls, grows |
  | footer | what is happening right now that I may act on this second | pinned, budgeted, self-clearing |
  | pane | what exists / what are my options | on demand, Esc closes |

  Live is not the test for the footer — the todo list is live and belongs in
  the transcript. All three must hold: it clears on its own, a key acts on
  it now, and losing it from view costs the user an action. Queued input and
  running delegations pass; a todo list fails the first two (it stays
  relevant for the whole task and is not keyed), so it renders as transcript
  content whose latest version sits at the tail.

  Consequences, in priority order when they conflict:
  1. **The caret never moves.** Footer rows grow by shrinking the transcript,
     never by pushing the input box. A strip placed below the input violates
     this the moment a child spawns while the user is typing.
  2. **The footer has one budget, not one per strip.** A transcript floor
     applies to their sum; each strip degrades full rows → one summary line →
     a status-bar count before the floor is breached. Queued input outranks
     agent progress: it is the user's own unsent content.
  3. **An affordance degrades with its region.** A per-row marker only
     exists while rows do; a collapsed strip advertises the pane instead. The
     status bar, being the one row that never degrades, carries the count and
     the key hint whenever the footer holds anything live.
  4. **Sibling panes share one interaction grammar.** Reuse typed tab, list,
     detail, and footer components instead of local strings. Up/Down selects or
     scrolls, Enter opens, Esc returns one level, and Esc closes only at the
     root. Tab switching follows one policy across panes; exceptions require an
     explicit product reason and visible hint.
  5. **Committed setting changes write one transcript receipt on the frame the
     pane updates.** Pure navigation, background status polls, and uncommitted
     drafts stay out of the transcript; a setting change that alters session
     behavior or persists to `settings.json` records a receipt line once the
     host confirms it, in the same handler that updates the pane's cached
     state, so the pane row and the transcript never move on different frames.
     The permission mode is the one exception: Shift+Tab cycles it often
     enough that a receipt per press would flood the transcript, and the
     status bar shows it at all times.

## Repository Layout

- crates/ — the workspace: houyicoder-{api, async, cli, client, config,
  context, core, import, memory, permission, platform, protocol, provider,
  resilience, sandbox, service, session, skill, tools, tui}. The tools crate
  owns workspace I/O tools and snapshot recovery; core keeps only the tools
  that read or mutate engine state.
- scripts/ — the gate: check_code.sh (full), quick_check.sh (fmt + clippy),
  plus the per-rule checkers each gate step runs.
- .github/ — CI.

**Policy**: respect crate boundaries; cross-crate changes split into small,
reviewable commits with regression coverage.

## Development Environment

| Tool | Purpose |
|------|---------|
| Rust | stable (pinned via rust-toolchain.toml) |
| Components | rustfmt, clippy, rust-src |
| Format/lint | rustfmt + clippy (workspace lints in Cargo.toml) |
| Type check | cargo check (Rust's type system) |
| Tests | cargo test (or cargo-nextest for speed) |
| Coverage | cargo-llvm-cov (optional) |
| Dep audit | cargo-deny (optional) |

```bash
make install   # stable + rustfmt + clippy
```

## Development Workflow

```bash
make install       # one-time toolchain setup
make quick-check   # fmt-check + clippy (fast, during dev)
make check         # full pre-commit gate (fmt + clippy + typecheck + test)
make check-full    # check + coverage + all-features + cross-target (pre-push)
make verify        # deterministic gates + ignored sandbox and PTY suites
make test unit     # correctness tests selected by scope
make suite ui      # capability suites: ui, sandbox, or live
make benchmark reward # named evaluation workloads
make format        # cargo fmt --all
make lint          # clippy -D warnings
make clean
```

**Always run make check before commit.** Two gate tiers: `make check` is the
commit gate (fast unit suite + diff coverage); `make verify` is the done gate
(adds the ignored cross-layer, PTY, and sandbox suites). A change that touches
cross-layer or interactive behavior is not finished until verify is green —
`make check` alone cannot see those paths.

Key-semantics changes (key rebinding, Esc/Enter/ctrl-key routing, pane-owns-esc
gates) MUST run `make verify`, not just `make check`. The unit layer cannot see
the real crossterm byte dispatch order — the key-routing decision depends on
which branch fires first in the live terminal, and an `#[ignore]` PTY test is the
only layer that pins it. A `make check`-green key change can still regress an
`#[ignore]` behavioral test (the ignored suite is where this class of regression
hides); verify is the gate that catches it.

## Coding Standards

### Formatting & Lint
- cargo fmt --all is authoritative; fmt --check is a gate.
- clippy -- -D warnings is a gate (workspace lints: clippy::all warn,
  unsafe_code deny; too_many_lines / cognitive_complexity warn → deny
  in the gate). Pedantic is NOT enabled as a group — enable individual
  pedantic lints on demand.
- **Process spawn is a chokepoint.** clippy.toml bans
  `std::process::Command::new` and `tokio::process::Command::new` via
  disallowed-methods. Every spawn routes through the ProcessLauncher port so
  the resource fence, wrapper, and audit policy apply uniformly. Pre-existing
  direct spawns are allow-flagged at their call sites as the migration list; a
  NEW direct spawn fails the gate. Test scaffolding that is not an engine
  spawn may allow-flag with a comment saying why.

### Other gates you will hit
Each is a separate step in make check with its own error message; these are
the ones whose fix is not obvious from the message alone.

| Gate | Rule |
|------|------|
| dep-graph | Crate runtime dependencies must match the layering whitelist. A new cross-crate `[dependencies]` edge fails unless the architecture allows that direction. dev-dependencies are exempt (test-only coupling is not a layering violation). |
| comment-block-length | A consecutive in-function `//` block over 12 lines warns; the count is baselined and pinned. Long rationale belongs in a doc comment on the item, not a wall inside the body. |
| dead-code-ratchet | The number of whole-file `#![allow(dead_code)]` suppressions is strict-pinned to a baseline. Both growth and drift fail: narrow the suppression to the specific item, or delete the dead code, rather than blanketing a file. |

### Public surface is declared, not inherited
- No glob re-export (`pub use foo::*`) at a crate root. A glob makes any
  pub item in a submodule crate-public the moment it is written, with no
  line in the diff to review as an API decision, and leaves two public
  paths per type. Re-export by name.
- Prefer a crate root that holds no types: module declarations plus the
  named public surface. A root that carries content is both a file that
  hits the size gate and an API surface, and every edit then negotiates
  with the gate first.
- Modules split on file-size grounds stay private behind the named
  re-exports. Making them pub freezes an incidental layout into public
  contract, so a later re-split becomes a breaking change.
- Inside the crate, import from the defining module (crate::ids::X), not
  through the crate's own facade (crate::X). Routing internal deps through
  the public surface hides the real dependency graph.

### Imports expose dependency intent
- Put domain-type imports at module scope. A qualified path with two or more
  module segments (crate::state::Screen, std::time::UNIX_EPOCH) is imported
  once and written bare at the call site, whether it appears once or many
  times. A qualified path stays qualified when an import would collide or
  pick the wrong item: a name the file defines itself, a local binding or
  parameter of that name, one that two chains share, one the prelude already
  provides, and one a bare `use super::*;` in the same file may already
  provide. The detector lives in scripts/rules/imports.py.
- Do not enforce a mechanical `::` depth limit or create vague aliases; both
  hide rather than clarify ownership.

### Read-modify-write belongs behind one call
- A store trait that exposes read and write separately invites a lost
  update: two callers each write a whole record derived from the state
  they read, and the later write silently reverts the earlier one's
  field. Expose the composed operation (update taking an edit closure)
  and serialize the read and the write inside the impl.
- Make it a required trait method, not a defaulted one. A default that
  composes read and write is non-atomic, so every future impl inherits
  the bug instead of being made to decide.
- A shared temp-file name in an atomic write is the same class, one level
  down: two writers truncate the same tmp, so one can rename a file
  holding the other's half-written bytes. Name it per writer (pid plus a
  counter).

### Code comment style
.rs comments must be plain English prose. Forbidden in code comments:
Chinese characters; backtick-quoted identifiers (write the bare identifier,
no markup); short letter-and-digit labels standing in for a concept, and
numbered stage or phase names — spell out what the thing does instead;
names of other products or tools — comments describe this codebase's own
design, not how it compares to others. Enforced by
scripts/check_rs_comments.py in make check.

Comments have three jobs: module docs state responsibility and invariants;
public docs state contracts; inline comments explain non-obvious decisions.
Delete narration that repeats names or control flow, split/file-size history,
prior implementation stories, and claims that a test "pins" code. A comment
must stand alone: no document path, milestone id, or external pointer. Runtime
artifacts the product reads (MEMORY.md, AGENTS.md) remain valid
domain objects. Missing rationale and excessive comment density are both
review findings.

### Bulk edit protocol
When editing many files via a script (sed or python regex across the tree):
make the edit reversible first, dry-run on one file and review the diff
before applying broadly, and verify after (grep, cargo check, make check).
Prefer targeted edits over blanket regex. Blanket regex without a dry-run is
a known cause of avoidable breakage (mangled indent, leftover residue, hit
string literals).

The reversible form is a temporary commit, not a stash. Inside a worktree the
stash stack is shared with every other checkout of the repository and with
any session running beside this one, so a bare git stash pop can restore
somebody else's work onto this tree. Commit the state first, run the edit,
and git reset --hard back to that commit when the result is wrong.

Prose does not compile, so none of the verifiers above can see a damaged
comment. A regex that rewrites comments can leave a sentence that reads as
nothing, a word the style rules forbid, or a claim that no longer matches the
code underneath it, and cargo check stays green through all three. Read every
line the edit adds, not only the lines it was aimed at.

### Code size & complexity (refactor triggers)
- **Function**: clippy::too_many_lines fires >100 lines → refactor/split.
- **Cognitive complexity**: clippy::cognitive_complexity > 30
  (clippy.toml) → refactor.
- **File**: scripts/check_file_size.py, per .rs file. Production warns ≥500,
  **errors ≥800**; test files warn ≥800, **error ≥2000** (a table-driven test
  file is legitimately longer than the code it covers). 500–800 is the
  refactor band for production: a file in that range is a prompt to refactor
  on SRP grounds at the right time, not a hard chase to stay under 500.
- A threshold mandates responsibility analysis, not mechanical extraction.
  Do not create a file merely to lower a line count. The new module must own a
  coherent state-and-operation boundary, have one reason to change, use a
  stable domain name, and reduce dependency direction or change radius. Moving
  methods while ownership stays in a god object is not a refactor.

### Doc comments
- /// on all public items; Markdown is fine (rustdoc).
- Crate-level //! explains role + design-doc links.

### Error handling
- Validate early at boundaries.
- Return Result; structured error enums per crate (thiserror-style when
  a dep is added).
- No unwrap/expect in non-test library code except behind a documented
  invariant.
- Tool execution failures surface with context, never silent.

### Message delivery destinations
The TUI runs in the terminal's alternate screen, which does not capture
stdout or stderr. A print macro from library code is painted by the
terminal wherever the cursor sits — during a session that is **inside the
input box**. So "I do not want to swallow this error, and I do not want to
propagate it, so eprintln" corrupts the surface the user is typing into.
Choosing the delivery destination is a design decision, not a matter of taste:

| Destination | When | How |
|-------------|------|-----|
| User-visible | The user must know, or can act on it | `UserNoticeEvent` through the runner's user-notice handler; lands in the transcript and survives scrollback |
| Diagnostic | Only a developer can use it | `tracing` macros (`tracing::warn!`, `tracing::debug!`); a file-backed subscriber installed at the composition root, toggled at runtime via the `/debug` wire command. Never the terminal |
| Console | No alternate screen is up: argument parsing, startup failure, a non-TUI binary | A print macro, correct here and only here |

- Enforced by scripts/check_stderr.py: legitimate non-TUI console writes are
  whitelisted per file with exact counts, and runtime console writes are
  rejected.
- Counted per file rather than exempting a file, because both classes share
  files: the cli entry point holds argument parsing and post-alternate-screen
  wiring in one module, and a whole-file exemption would bless exactly the
  call sites that need guarding.
- Test and example targets are exempt by structure (tests/, examples/,
  benches/, *_tests.rs, and the trailing `#[cfg(test)] mod`) — there their
  output IS the product.
- **A best-effort failure still needs a delivery destination.** Silently
  dropping it violates the no-silent-failure rule; eprintln-ing it is not a
  channel, just an unrouted write. Pick user-visible or diagnostic.

### UI copy canon

Terminal copy is one product surface, so sibling panes share one key-hint
grammar and one vocabulary. Enforced by scripts/check_ui_copy.py in make
check; the words live in scripts/rules/vocabulary.py.

- **Key hints are typed.** A hint renders "<key> <action>", with pairs joined
  by " · " and no " to " bridge: `Enter open · Esc back`. Build hints through
  the typed key and action labels in view/navigation.rs
  (`key_hint`, `key_hint_text`, `key_hint_fit`). Hand-written "key to action"
  strings outside that module fail the gate. Other ad-hoc hint forms
  (key=action, a colon or arrow chain) are review findings and are
  migrated to the typed labels as they are found.
- **Standard key names.** Enter, Esc, Tab, Shift+Tab, Tab/Left/Right
  (or Tab/←→), Ctrl+O, Ctrl+C, Ctrl+X, Ctrl+A, PgUp/PgDn, Home/End,
  Enter/t. Letter keys are lowercase (`b`, `s`, `/`) unless the gesture
  uses the shifted letter. Arrows render through the platform GlyphSet:
  `↑↓` and `←→` in rich and console grade, `Up/Down` and `Left/Right` in
  safe grade, and Shift+↑↓ for the shifted pairing.
- **Standard action words.** Use the short verb the key performs: select,
  open, back, close, cancel, confirm, save, scroll, page, filter, search,
  stop, background, toggle, remove, restore, add, run, insert, insert all,
  resume, quit, switch tab, switch scope, adjust, choose, replace, newline,
  rename, keep, drop, next issue, next slow, read again, copy, next, prev,
  approve, reject, replay, restart, reconnect, rework, expand, collapse.
- **Whole pairs drop on narrow screens.** `key_hint_fit` measures rendered
  columns and drops complete key/action pairs from the tail; it never cuts a
  pair in half.
- **State notes use parentheses.** A persistent state with a key that changes
  it reads "auto mode on (Shift+Tab)", not "shift+tab to cycle".
- **Complete sentences are for notifications and system lines only.** A
  toast or notice may say "Press Ctrl+D again to exit"; a hint row uses the
  typed pair grammar.
- **Thinking is one word across measurement views.** In the timeline,
  trajectory detail, /context, and Usage views, model reasoning time and
  reasoning tokens read as thinking; the transcript receipt keeps its own
  Thought for label. The output generation phase stays generating, and the
  output total already includes thinking tokens, so the thinking share rides
  on the output row: `output 1.6k (thinking 412)` in the detail views and
  `4k (1.5k thinking)` on the Usage tab.
- **Banned user-visible words.** TUI copy must not say kill, abort, or ended,
  and must not spell modifier chords in lowercase (`ctrl+`, `shift+`). Use
  stop, cancel, completed, succeeded, failed, timed out. The gate matches
  case-insensitively and covers verb inflections; it exempts single-token
  literals carrying an identifier separator such as internal identifiers,
  wire method names, and protocol fields.

### API stability
- No breaking signature changes without migration notes.
- New params: prefer #[non_exhaustive] + builder.

## Testing

| Category | Description | Tool |
|----------|-------------|------|
| Unit | Fast, deterministic, single module; mock collaborators at boundaries. | cargo test (lib) |
| Integration | Cross-crate real collaboration; local, deterministic. | cargo test (integration tests) |
| Spike | Verification of a load-bearing tech bet (not a feature test). | standalone bins |
| Live | Real providers/network — opt-in, NEVER in default gates. | env-gated |

### Layout policy
- Tests live under each crate's tests/ directory or beside their owner in
  the directory form below. No inline test module and no flat peer remains:
  both ratchets are at zero, so a new one fails the gate.
- One source module → one peer test file, in the directory form:
  foo.rs + foo/tests.rs, declared as `#[cfg(test)] mod tests;`. No
  attribute is needed because a mod declared in foo.rs resolves to
  foo/tests.rs, and the test path mirrors the source path. A flat
  sibling foo_tests.rs is the legacy form: reaching it takes an explicit
  `#[path = "foo_tests.rs"]`, which is the module system being fought on
  every module it covers, and the path no longer says which module the
  test belongs to. Convert a module when you touch it; do not add one.
- Tests with no single source peer (cross-module behavior paths, e.g. a
  gate's decision logic spanning many validators) use a `tests/` directory
  module under the host source file (`gate.rs` + `gate/tests/{domain}.rs`),
  submodules named by behavior domain — not `X_tests.rs` / `X_extra_tests.rs`,
  which imply a source peer that doesn't exist or an overflow split.
- Test directories mirror source structure; no "deep source + shallow test".
- Only integration/ and live/ may break source mirroring.
- Submodules use Rust's first-class directory modules, not a filename-prefix
  simulation: a directory holding both X.rs and X_sub.rs is a flat prefix
  faking a hierarchy. Split to X.rs + X/sub.rs so the path is X::sub (no
  stutter -- X_sub::item repeats the X concept twice) and the file tree
  shows the subsystem. The 2018 form (X.rs + X/) is preferred over mod.rs.
  Enforced by scripts/check_rust_naming.py. Each tests/*.rs under a crate's
  tests/ is exempt: it is its own binary, not a module.
- Flat test peers (`#[path = "..._tests.rs"]`) and inline `#[cfg(test)] mod`
  blocks in production files are also gated by scripts/check_rust_naming.py:
  new ones fail the gate, and converting existing ones ratchets the baseline
  down toward zero.

### Mock the bottom (unit tests)
- Unit tests NEVER hit real external calls: no real LLM/provider HTTP, no
  sandbox-exec spawn, no real network, no heavy lazy init (e.g. the
  ~300ms tiktoken BPE table). A unit test that pays a real-subsystem cost
  is an integration test mislabeled as unit -- move it to tests/.
- A test that drives REAL cross-layer collaboration — a real Runner + Server
  + wire frame I/O + the serve loop, even with the provider mocked — is an
  INTEGRATION test, not a unit test. "No real external call" is the floor;
  no real INTERNAL cross-layer collaboration is the rule. Drive the unit
  under test with mocked collaborators; if the test spins up a real Runner
  or Server or pumps wire frames through a real serve loop, it belongs in
  tests/. Inline `src/*_tests.rs` is for tests that can access private
  items of ONE unit with all collaborators mocked.
- Classification gate before writing: ask "does this test build a real
  Runner/Server or drive a real serve loop / wire dispatch?" If yes →
  tests/ (integration, public API only). If no (pure logic + mocked
  collaborators) → src/ inline. Do not default to src/ inline because it
  is convenient (private access + runs in the gate); the directory follows
  the responsibility, not the convenience.
- Mock at the boundary the harness owns: StubProvider / ScriptProvider for
  the LLM (canned replies), StubTool for tools (no subprocess), a fast
  tokenizer path (HOUYICODER_FAST_TOKENS) so token counting does not load
  the BPE table. The two tokenizer accuracy tests opt out via real().
- A new external dependency in a unit-tested path must come with a mock,
  not a real call. run_tests.py sets HOUYICODER_FAST_TOKENS for the unit
  suite; production never sets it.
- Target: every unit test under ~20ms. A unit test over 20ms is a smell
  (a real call slipped in, or a heavy init is paid per test).

### Assert the visible, not the internal (behavior tests)
- A test for a render/locate/jump/highlight behavior must assert what the user
  SEES (rendered text or cell style), not an internal field (a focus index, a
  scroll offset, an `open` flag). Internal fields are the MEANS; the visible
  output is the END. A means-assertion stays green when the means is correct
  but the end is broken — `focus == newest_match` passes while the screen
  never scrolls to that match.
- Render the app to a test backend and assert on the buffer (text or cell
  styles). The cost is the same as asserting an internal field; the coverage
  is strictly higher.
- A green test has two indistinguishable causes: the code is correct, or the
  test does not exercise the code path. For behavior tests, asserting the
  rendered output is what separates them.

### Mutation-verify cross-path invariant tests
- A test that asserts "two independent paths must agree" (count == render,
  index == render, a truncated form == its full form) is silent when the
  invariant holds for the wrong reason: the corpus never triggers the branch
  where the two paths could diverge, so both return the same value trivially
  and the test passes without testing.
- Before committing such a test, mutation-verify it: revert each coordinated
  site in the implementation ONE AT A TIME, run the test, confirm it reddens.
  Reverting all sites at once only proves "at least one is guarded"; reverting
  each proves each is. Restore after.
- Scope this narrowly: ONLY cross-path invariant tests. A pure
  `fn(input) -> output` test (input maps directly to output, no second path)
  has no silent-agreement surface and does not need this — do not blanket the
  whole suite; the mutate-run-restore cost is wasted where it cannot silently
  pass.

### Flaky tests: widen the window, do not count green runs
- N green runs is not evidence for a test that fails 1 in N. Twenty passes
  against a 1-in-20 flake is a coin flip, and it is the wrong environment
  anyway: the gate runs the ignored suite 8-way parallel, which is where
  the contention that reddens it lives.
- Diagnose by widening the window, then mutate both ways: inject a delay
  at the suspected point, confirm the OLD form reddens deterministically
  and the NEW form passes. That turns a probability into a proof, and it
  tells you which window you actually fixed. Remove the probe after.
- A one-shot filesystem check after a UI sync point is the recurring
  shape. The render does not wait for the durable write, so at the moment
  the text is on screen the directory may not exist, and an atomic publish
  (write tmp, fsync, rename) may be mid-flight. Poll the whole discovery
  including the directory, not just the leaf file; polling one level down
  leaves the same bug one level up.

### Shared test helpers (no duplication)
- Helpers shared across more than one tests/ binary (stub runner, channel
  pair, frame send/recv) live in `crates/<crate>/tests/common/mod.rs`.
  Each binary does `mod common;` + imports them. Cargo treats
  `tests/common/mod.rs` as a helper module (not a separate test binary).
- Do not copy-paste a helper into a second binary; promote it to common
  when the second caller appears.
- Unit-test helpers shared across several modules live in the crate's one
  support module: `crates/houyicoder-service/src/server/test_support.rs`
  owns the stub runner, frame decode, and yield-until wait, and
  `crates/houyicoder-tui/src/test_harness.rs` owns the key constructors and
  the shared pane navigation check. Import from there. A new local copy of
  `stub_runner`, `recv_frame`, or the `KeyCode`-to-`KeyEvent` `key` helper
  is refused at write time in test files (scripts/hook_rust.py via
  scripts/rules/test_helpers.py); comments, strings, production files, and
  declarations already on disk are left alone, so an old copy migrates
  when touched.
- A test that runs a path and asserts nothing is a smoke test, not a
  contract test: record the port call or the rendered change and assert it.
  Test files that approach the 2,000-line hard cap split by behavior domain
  into `tests/<domain>.rs` submodules beside the parent.
  `scripts/report_structure_facts.py` prints the test health census:
  assertion-free test bodies, local copies of shared helpers, and test
  bodies that call sleep directly.

### Naming
- Test fn pattern: `test_<subject>_<behavior>[_<condition>]`. Name what the
  code DOES (behavior), not how it is built (implementation).
- Segment budget: prefer 2-3 segments after `test_` (full name 2-3
  underscores). More than 4 underscores (full name) errors the gate; a name
  at the 4-underscore cap should usually be trimmed further. Push scenario
  detail into a module doc, not the name.
- Behavioral, not implementation-detail: `test_tail_summarizes_older` (what
  it does) over `test_tail_verbatim_older` (how it is stored). Words like
  "verbatim" name an implementation concept; tests name behavior.
- No module-context repetition: `test_write_file_creates_parents`, not
  `test_write_file_executor_creates_parents` (the file path already says
  executor).
- Plain words only, no uncommon/jargon terms (keeps over verbatim; rows
  over chip). If a word needs explaining it is too uncommon for a test name.
- World-class naming: align with established open-source vocabulary. Use
  program-design + distributed-systems terms, not ad-hoc jargon.
  Prefer: control plane / data plane (for command vs execution paths),
  concurrent / interleaved (for "while something runs"), active / pending /
  in-flight (for an ongoing operation — in-flight requests is a standard
  networking/LB term, same tier as active/pending), boundary / collaborator
  (for "the other layer"), transport / framing (for wire I/O). Avoid:
  "mid-run" (ad-hoc; use during_run / concurrent), "wire-it", "the X
  thing". Name the CONCERN in domain terms a reader from any codebase
  recognizes.
- The banned-jargon canon and the RFC 430 C-GETTER rule are machine-enforced.
  scripts/rules/vocabulary.py is the single word source read by the commit
  lint, the write-time hook, and scripts/check_identifier_words.py, which
  gates new declarations against banned jargon and the get_, await_, _of, and
  _for pseudo-getter shapes (standard idioms wait_for, search_for, size_of
  stay).
  scripts/report_structure_facts.py reports unfamiliar and restricted words
  for the naming audit. New identifiers must use plain systems nouns and
  verbs (Guard, Permit, Handle, Outcome, Fingerprint, resolve, acquire,
  release); never mint, stamp, seam, pill, plumb, retire, nudge, heal,
  ending, contact, surface, or coined participles.
- No project-specific prefixes or codenames (e.g. `bug1_`, internal ids);
  describe the behavior.
- Do not encode execution tier in names (no test_smoke_* / test_full_*);
  use #[ignore] / CI selection.
- Length: 40 chars soft warn, 50 hard error (the gate's limits); aim well
  under the warn rather than at the cap.
- Good: `test_write_file_creates_parents`, `test_tail_summarizes_older`,
  `drag_copies_agent_line`. Bad: `test_write_file_executor_creates_parents`,
  `test_vertex_gemini_build_generate_config_ignores_parallel_tool_calls`.
- Enforced by scripts/check_rust_naming.py (detects test fns by #[test] /
  #[tokio::test] attribute, requires the `test_` prefix, supports async fn,
  caps underscores + length, and rejects flat-prefix module pairs) in make
  check. Convention follows an established Test Function Naming standard.
- Types UpperCamelCase, fns snake_case, consts SCREAMING_SNAKE_CASE,
  modules snake_case -- enforced by rustc lints under -D warnings.

### Coverage
- Gate: workspace unit line coverage ≥ 85% and ≥ 85% of the lines a branch
  adds or modifies (scripts/check_diff_coverage.py). Both raise to 90 once
  comfortably green.
- Risk-driven over a fixed count: cover happy path + boundary + error path +
  one dependency-interaction assertion per non-trivial module.
- diff-cov (make check) reads the --lib lcov only; integration tests in
  tests/ do NOT contribute. Moving a test from inline (src/) to tests/
  moves its coverage of production lines OUT of the lib lcov. That is
  correct ratchet behavior: make check passes while no production line
  changed vs HEAD (no diff to gate); the next change to a line whose
  coverage moved to integration is required to bring that line to the diff
  threshold in lib coverage (add a lib test or accept the gate). Do NOT
  revert a correct src/→tests/ move because a future change "would fail
  diff-cov" — that future failure is the gate doing its job (ratcheting
  coverage up on the next edit). Before moving, confirm the production
  lines still have lib coverage if you want them gated at pre-commit;
  otherwise the move is fine + the ratchet handles the rest.

## Collaboration

### Windows verification

CI gates Windows, but a round trip per defect is the wrong loop. Verify
locally: `brew install llvm` (for clang-cl) + `cargo install cargo-xwin`,
then `cargo xwin clippy --target x86_64-pc-windows-msvc --workspace
--all-targets --all-features --no-deps` (and `cargo xwin test` for runtime
defects). xwin fetches the Microsoft CRT and Windows SDK, the sysroot the
TLS stack needs to build from a non-Windows host. Use a separate
`CARGO_TARGET_DIR` so it does not clobber the native build cache. Relocating
imports to module scope -- whether
lifting a function-local use statement to the file top or moving a whole
file -- must re-run the windows check before it lands: the relocation
turns a gate the enclosing cfg block carried for free into a per-line
responsibility, and that is exactly the step that gets forgotten.

Six patterns fail on Windows and cannot be seen on macOS, where
`cfg(unix)` is always true and paths have no backslashes:

- **`format!` building JSON around a path.** A backslash is an invalid JSON
  escape, so the value parses as nothing and the field silently disappears.
  Build with `serde_json::json!` and let the serializer escape.
- **A read-only handle passed to `set_times`.** Windows needs
  `FILE_WRITE_ATTRIBUTES`. Use `OpenOptions::new().write(true)` for files —
  correct on both platforms. Directories need opposite opens (read on Unix,
  since write gives EISDIR; write plus `FILE_FLAG_BACKUP_SEMANTICS` on
  Windows), so a helper that stamps directories must split on `cfg`.
- **`#[cfg(unix)]` on test functions but not their shared helpers**, which
  leaves the helpers dead on Windows. Gate the module instead:
  `#[cfg(all(test, unix))] mod tests`.
- **An unconditional `use` of a type only referenced under `#[cfg(unix)]`**,
  an unused import on Windows. Gate the import to match. When two or more
  imports share one gate, group them under a single `#[cfg(unix)]` on a
  merged use statement rather than repeating the attribute per line: the
  group carries the gate as one decision a reader scans once, and a name
  added to the group is covered without remembering to copy an attribute.
- **String path matching that assumes forward slashes.** Markers or
  patterns carrying `/` do not match Windows paths, which use backslashes
  after canonicalize — the protected-path gate silently skips. Normalize
  `\` to `/` before the match (no-op on Unix). A related sub-case:
  `std::fs::canonicalize` adds a `\\?\` verbatim prefix on Windows that a
  `dunce::canonicalize` path lacks — a substring match between them fails.
  Use `dunce` on both sides.
- **Root-only POSIX paths (`/tmp/x`) as absolute fixtures.** Without a drive
  prefix, `Path::is_absolute()` is `false` on Windows. Derive absolute test
  roots from `std::env::temp_dir()` (canonicalized via `dunce` when matched).

Reference implementations are platform-correct, not portable: copying a
crate's `cfg(windows)` body into a shared helper breaks Unix. Read the cfg
boundary along with the code.

### PR checklist
- [ ] Types updated; serde versions where protocol-facing
- [ ] No breaking public API changes (or migration notes)
- [ ] make check passes
- [ ] New critical paths include OTel spans / structured logs
- [ ] Tool execution respects capability/sandbox boundaries
- [ ] Untrusted data framed in prompts (if touching ContextPlanner)
- [ ] Design doc + Mermaid diagram updated (if layering changed)

## Version Management

Semantic Versioning 2.0.0. Before release: make check green, CHANGELOG
updated, rust-toolchain.toml MSRV current.

## Commit standards (mandatory)

- Atomic commits: one logical change per commit.
- Conventional commits: first line MUST match type(scope): subject
  - Types: feat / fix / docs / refactor / test / chore / style / perf / ci / build
  - Scope is MANDATORY on every commit: feat(tui): ... A subject with no
    scope tells a reader scanning the log nothing about where the change
    landed. A change no single module owns takes a concern scope
    (refactor(naming), ci(hooks), build(deps)); a change spanning a few
    modules takes a comma list (fix(cli,tui)). Dropping the scope is never
    the answer to "which module is this".
  - Subject <= 72 chars, imperative mood (add not added)
  - Body (optional): wrap at 72, explain why not what
- Commit messages are written for external readers, in English. The full
  guide with a reference example is `scripts/rules/commit_guide.txt`; the
  commit gate prints it every time it blocks a commit, so the rules arrive
  when the message is written rather than hundreds of turns earlier.
  Mechanical checks (prefix, scope, length, codes, backticks, file names,
  banned jargon) run in `scripts/commit_msg_lint.py`; judgment (does the
  message explain the problem and the new behavior) belongs to deep-review.
- Linear history: git pull --rebase; squash local WIP before push.
- Enforced by scripts/commit_msg_check.sh (structural: prefix + scope +
  length) plus an optional local style lint the script reads if a gitignored
  wordlist is present. Install via make setup-hooks. The pre-push hook
  re-scans the about-to-be-published range -- published history is
  immutable, so pre-push is the final gate.
- setup-hooks runs scripts/hooks/install.sh, which lays down the pre-push
  chain: a guard already occupying the hook slot moves beside it as
  pre-push.local, where a symlink keeps pointing at its own source, and runs
  first. An occupant that ends by delegating to the repository gate is
  replaced rather than kept, because the chain runs that gate itself and
  keeping both would run it twice per push. Git hands a pre-push hook its ref
  list on stdin once, so the chain captures and replays it: a guard that read
  an empty list would check nothing and still pass. The installer classifies
  every occupant before touching it and verifies what it wrote, because a hook
  slot that looks installed and is not runs no gate at all and reports
  success. The hooks directory belongs to the repository rather than to one
  worktree, so installing from a worktree changes every checkout of it. Both
  scripts carry their own tests in the script-tests gate step.
- A rule that lives only in a reviewer's memory is not enforced: when this
  guide and a standing ruling disagree, the ruling wins and this file is
  corrected in the same commit.
- If you add/rename a major abstraction, update the architecture docs and
  this guide.
