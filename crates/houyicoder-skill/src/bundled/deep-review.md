---
name: deep-review
description: Run an adversarial code, architecture, and top-tier naming review on a diff or PR
when_to_use: Use before committing behavior or API changes, when marking a feature complete, or when reviewing a branch or pull request. Skip only for pure formatting or single-typo fixes.
argument-hint: "[git-diff-range or scope]"
user-invocable: true
version: "1.0"
---

# Deep Review (v1.0)

The adversarial engineering judgment layer above static linters and compilers. Do not re-check what deterministic gates already enforce; spend review budget on architecture, world-class naming, concurrency and cancellation hazards, contract invariants, and test discrimination.

Three layers:
- **Core** (this document): twelve universal concerns applied to every language and repository, including the embedded Top-Tier Naming Canon.
- **Triggered checklists** (this document): deep checklists (`T`, `U`, `C`) activated when the diff touches telemetry, user-facing views, or persisted/wire contracts. Non-triggered checklists cost one line: `N/A - not triggered`.
- **Project overlay**: read the repository's `AGENTS.md` or `CONTRIBUTING.md` (and any `vocabulary.md` / `overlays/<project>.md` if running from a custom skill directory) for house rules and gate commands. Overlays tighten the core; they never relax it.

## Method

1. **Load project rules** (`AGENTS.md` / `CONTRIBUTING.md` in the repository root).
2. **Read the full diff, drafted commit message, and design doc** (`git diff --cached` per commit, or `git diff <base>..HEAD` holistic). Review the commit message as a first-class artifact of the change.
3. **Audit every new or renamed name first (Concern 2)** before reading implementation bodies - authorial familiarity blinds reviewers once they trace control flow. Build the **Naming audit** table up front.
4. **Determine triggered checklists** (`T`, `U`, `C`) from `git diff --name-only` and added lines; record the triggering `file:line` or symbol.
5. **Run the project's gates and discriminating tests** (including interactive/PTY and cross-target checks when lifecycle, key routing, or platform code changes, `cargo deny check advisories licenses bans` for dependency or advisory changes, and the `Safe`, `Portable`, and `Rich` glyph grades for TUI output that renders glyph-set-dependent cells).
6. **Try to break the code (Concern 4)** with concrete counterexamples traced to `file:line`, then walk the remaining concerns.
7. **Emit the structured report** (see Output format). Verify - do not silently perform - delivery-doc updates.

## Severity

- **blocker** - wrong behavior, data loss, race/deadlock, cancellation leak, security/sandbox bypass, broken backward compatibility, missing regression test, failed item in a triggered checklist, or **a bad name on a public type/trait/module, wire field, config key, CLI flag, or env var**. Fix before commit.
- **major** - ownership/encapsulation erosion, **any internal identifier, doc term, or commit verb violating the naming canon**, bare `bool` parameter obscuring call sites, non-discriminating test, or narration-style commit message. Fix in this change unless an explicit tracked follow-up is approved.
- **minor** - local prose polish or minor simplification; fix when cheap.

## Effort bound

- Trace causality one hop past the diff (the producer of a consumed event, the caller of a changed signature, the reader of a written format). Deeper hops are listed under **Unverified**, never silently assumed.
- Triggered checklists audit only the files/symbols that triggered them and their direct counterparts.
- **Release-range scaling.** A small or medium diff audits every added or renamed declaration inline in the mandatory Naming audit table. A release range with more than 500 added declarations requires an automated full vocabulary scan over the whole range: run `python3 scripts/report_structure_facts.py --base <release-base>` (or the repository's equivalent identifier scanner) and add one Naming audit row for every `unfamiliar` and `restricted` word it reports. A sampled audit may not claim zero defects across the range; state the scan command, its count, and every hit it produced.

---

## The twelve concerns

### 1. Design, boundaries, and encapsulation
- Implementation matches the design doc; undocumented deviations are findings.
- Single responsibility per module and type. A local fix fanning out across unrelated modules, a new field on central `App`/`Runner` state, or a parameter threaded through >=3 callers is an encapsulation defect.
- Reject mechanical file splits created only to duck a line-count gate (`foo_part2`, history-named modules) and one-line pass-through shims with no abstraction value.
- **Minimal visibility**: every `pub` or `pub(crate)` item has an actual external caller; internal helpers stay private.
- **Self-documenting signatures**: replace bare `bool` parameters at multi-argument call sites (`load(path, true, false)`) with two-variant domain enums or options structs.
- Suppressions (`allow`, `expect`, `ignore`) require an invariant reason, never convenience.

### 2. World-class naming (Top-Tier OSS Canon)
Code in Rust `std`, `rustc`, `cargo`, `tokio`, `ripgrep`, Go `std`, Linux, and Kubernetes is **predictably boring**: every identifier states what the thing **is** or **does** in standard systems vocabulary - never a metaphor, literary verb, visual nickname, or stitched compound coined to dodge a word check.

#### 2.1 Positive Role Canon (Suffixes Are Mechanical Contracts)
If a type lacks the mechanism, the suffix is a defect:
- `*Guard` - RAII value whose `Drop` releases a lock, slot, or state (`MutexGuard`, `SlotGuard`). Never call a drop guard `*Lease`, `*Claim`, or `*Fence`.
- `*Permit` - counted capacity token from a limiter/semaphore, movable across tasks (`OwnedSemaphorePermit`). Never `*Admission` or `*Ticket`.
- `*Lease` - TTL- or process-liveness-bounded exclusive ownership ONLY (cross-process file lock, heartbeated lease). Never use for plain in-memory guards.
- `*Lock` / `*Mutex` / `*RwLock` - mutual exclusion (`SessionLock`). Never `*Claim` / `*Claims`.
- `*Once` / `*Cell` - single-assignment synchronization slot (`OnceLock`). Never `*Claim` or `*Binding`.
- `*Handle` / `*Handles` - controller/reference to await, signal, or shut down a task, child process, or actor (`JoinHandle`, `ShutdownHandles`). Never `*Credential`, `*Contact`, or `*Tail`.
- `*Token` - cooperative cancellation or typed capability marker (`CancellationToken`).
- `*Credential` / `*Secret` - authentication identity or secret material ONLY (API key, keychain item, cert). Calling a task handle or cancel token `*Credential` is a **major/blocker** domain collision.
- `*Channel` / `*Sender` / `*Receiver` / `*Queue` / `*Stream` / `*Bus` - typed message conduits. Never `*Contact`, `*Link`, or `*Wire`.
- `*Outcome` / `*Output` / `*Report` / `*ExitStatus` - completed operation result (`CommandOutcome`, `CommandReport`). Never `*Ending`.
- `*Sandbox` / `*Policy` / `*Rule` / `*Scope` / `*Grant` / `*Permission` / `*Decision` - access control and isolation. Reserve `*Fence` strictly for OS-kernel/hardware barriers, never UI view-models (`CardFence` -> `SandboxSummary`) or RPC contexts (`PermissionFence` -> `ApprovalContext`).
- `*Store` / `*Index` / `*Cache` / `*Log` / `*Journal` / `*Catalog` / `*Registry` - storage and lookup. Reject `*Ledger`, `*Roster`, `*Dossier`, `*Shelf`.
- `*Descriptor` (durable identity & recovery config) vs `*LogEntry` / `*Event` (append-only fact) vs `*Snapshot` (point-in-time state copy) vs `*Summary` (condensed view) vs `*Metadata`.
- `*Fingerprint` / `*Checksum` / `*Digest` / `*Revision` / `*Generation` - content hash or `(mtime, size)` stat identity (`cargo` `Fingerprint`). Never `*Stamp`.
- `*Builder` / `*Config` (static/persisted settings) / `*Options` (per-call parameters) / `*Spec` / `*Plan` / `*Error` / `*ErrorKind`.
- UI terms: `View`, `Pane`, `Row`, `Column`, `Cell`, `Line`, `Span`, `Style`, `Layout`, `Cursor`, `Selection`, `Scroll`, `Viewport`, `Footer`, `Transcript`, `Badge`.

#### 2.2 Canonical Verbs, Symmetry, and Banned Jargon
- **Plain verbs only**: `new`, `with_*`, `from_*`, `as_*`, `to_*`, `into_*`, `build`, `next` / `allocate`, `open`/`close`, `start`/`stop`, `acquire`/`release`, `register`/`unregister`, `attach`/`detach`, `enter`/`exit`, `lock`/`unlock`, `enable`/`disable`, `suspend`/`resume`, `schedule`/`cancel`, `read`/`write`, `load`/`save`, `get`/`set`, `insert`/`remove`, `take`/`replace`, `clear`/`reset`, `flush`, `complete`, `apply`, `merge`, `reduce`/`aggregate`, `collapse`/`expand` (UI), `filter`, `restrict`, `parse`, `format`, `render`, `encode`/`decode`, `resolve`, `validate`, `check`, `classify`, `stabilize`, `rebuild`, `repair`, `prune`, `compact`, `cache`.
- **Paired symmetry**: opposite operations must use standard antonym pairs (`acquire`/`release`, never `admit`/`release`, `claim`/`drop`, `arm`/`cancel`, or `park`/`pump`).
- **Hard-banned verbs & metaphors** (reject in identifiers, comments, UI copy, and commits):
  - `mint` (-> `next`, `allocate`, `new`)
  - `stamp` (-> `fingerprint`, `record`, `set`, `timestamp`)
  - `glance` (-> `is_read_only`, `inspect`, `classify`)
  - `steady` as verb (-> `stabilize`)
  - `settle` (-> concrete action: `complete`, `flush`, `apply`, `resolve`)
  - `retire` / `retirement` (-> `release`, `stop`, `finish`)
  - `nudge` (-> `hint`, `reminder`, `prompt`)
  - `heal` (-> `repair`, `rebuild`)
  - `wire` / `wired` / `wiring` as verb or DI noun (-> `register`, `connect`, `install`, `assemble`; `wire` allowed only for serialized wire protocol)
  - `plumb` / `plumbing` (-> `pass`, `forward`, `connect`)
  - `arm` as verb or match branch (-> `schedule`, `enable`; `branch` for `match`)
  - `narrow` as verb (-> `restrict`, `filter`, `limit`)
  - `land` / `landed` for state/scroll/I/O (-> `apply`, `complete`, `arrive`, `scroll_to`)
  - `park` / `parked` outside OS thread park (-> `suspend`, `hold`, `defer`)
  - `stash` outside Git stash (-> `cache`, `save`, `buffer`)
  - `seam` (-> `boundary`, `interface`, `trait`), `pill` (-> `badge`, `tag`), `surface`/`surfaces` (-> `view`, `pane`, `client`, `endpoint`, `API`), `ending` as result noun (-> `outcome`, `completion`), `contact` as conduit (-> `channel`, `sender`), `claim` as lock/once (-> `lock`, `guard`, `once`), `tail` for non-tail handles (-> `handles`, `tasks`), `hunk` in user-facing UI (-> `change`, `changed lines`), `synthetic` (-> `derived`, `stub`), `ceilinged`/coined participles, and `await_*` prefixes on async functions.
- **No polysemy**: never overload `fold` for both data reduction (`Iterator::fold`) and collapsible UI rows (`collapse`/`expand`).

#### 2.3 API Shape Guidelines (Rust RFC 430 / Go / K8s)
- **C-GETTER**: omit `get_` (`fn model(&self)`) and omit `_of` / `_for` on pure lookups (`registry.hooks(name)`, `row.scroll_offset()`, not `hooks_for`, `scroll_row_of`).
- **Idiomatic prepositions**: relational prepositions matching `std` (`split_at`, `read_at`, `open_at`, `sort_by`, `max_by_key`, `with_capacity`, `from_str`, `write_to`, `wait_for`, `search_for`) are valid; severed clauses (`test_deny_read_and`) and `_of` pseudo-getters (`partial_of`) are defects.
- **C-CONV**: `as_*` (O(1) borrowed view), `to_*` (allocating/converting, zero side effects), `into_*` (consuming `self`).
- **No module stutter & no variant-as-verb**: inside `mcp::client`, write `Client`, not `McpClient`; write `record_provenance`, not `stamp_spawned_by`.

#### 2.4 Mandatory Naming Verification
Every added or renamed symbol and the commit subject verb must pass all three tests in **Output Section 3**:
1. **Cold-Reader Test**: placed in a `tokio`, `cargo`, or `ripgrep` PR with zero comments, is its role unmistakable in 2 seconds?
2. **Zero-Metaphor Test**: is every word literal technical English rather than a metaphor or euphemism?
3. **Single-Term Test**: does it reuse the repository's canonical word for this concept rather than introducing a competing synonym?
**A review verdict without the Naming audit table is invalid.**

### 3. Prose: comments and commit message
- **Comments**: module docs state single responsibility and invariants; public docs state contracts, errors, and panics; inline comments explain *why* a non-obvious decision holds. Reject control-flow narration, split history, and banned metaphors.
- **Commit message**: written for external open-source readers:
  - Subject: `type(scope): <plain imperative verb> <behavior change>` (<=72 chars, mandatory scope, zero literary verbs).
  - Body: paragraph 1 states the problem and root cause; paragraph 2 states how the mechanism behaves now. Name behavior and invariants, never file names, symbol names, internal task IDs, or backticks.

### 4. Correctness - try to break it
Assume the diff is wrong and construct inputs that break it. Trace at least three counterexamples to exact `file:line` outcomes:
1. **Tie and boundary**: simultaneous events (completion vs timeout/cancellation, user toggle vs background write) and boundary values (`0`, `1`, empty, exact cap, `cap + 1`, `u64::MAX`, multi-byte UTF-8 boundary). Which branch wins? Is work dropped or double-applied?
2. **Drop or unwind mid-flight**: caller dropped at *any* `.await` point (`tokio::select!` branch loss, Esc, disconnect, timeout) or panic. Is every lock, slot, temp file, child process, and state flag restored by an RAII `Drop` guard rather than post-`await` cleanup?
3. **Wrong or stale identity**: when multiple entities coexist (parent vs child session, old vs reconnected client, generation `N` vs `N+1`, symlink vs canonical path), pass the wrong/stale ID. Is it rejected before mutating state?
**A correctness verdict without the traced counterexamples is invalid.**

### 5. Concurrency, cancellation safety, and lifecycle
- Lock ordering; zero locks held across `.await`; `tokio::select!` branches audited for cancellation safety (no lost channel item or partial read when another branch wins).
- Read-modify-write serialized behind one atomic store call (never split across `read()` + `write()`). Atomic temp files carry per-writer uniqueness (PID + thread/counter).
- Every spawned task/process has bounded queues (backpressure) and deterministic shutdown/join when its owner exits. Zero blocking I/O or `thread::sleep` on async workers.

### 6. Error handling and recovery
- No silently swallowed `Result`/`Option` on fallible I/O, locks, or IPC without a documented invariant.
- Library boundaries return typed errors, never `Box<dyn Error>` or unstructured strings.
- Partial failures leave durable and in-memory state recoverable (no half-written JSON, no wedged flag, no leaked lock).
- Actionable errors reach the user; developer diagnostics go to the structured log.

### 7. Security and isolation
- Every tool, process, file, and network operation passes through permission and sandbox chokepoints; paths are canonicalized before boundary comparison (blocking symlink and `..` traversal).
- Repository-controlled configs cannot execute commands or redirect credentials before workspace trust is granted, and never supply secret-source commands.
- Untrusted inputs enter prompts under explicit untrusted framing; secrets are redacted from logs, exports, and error messages.

### 8. Performance and resource bounds
- Zero per-frame, per-token, or per-turn disk/network/stat loops; zero O(N^2) scans or repeated full-buffer clones over growing histories.
- Bounded resident windows; large outputs page or spill rather than cloning megabytes through wire messages.

### 9. Compatibility and dependencies
- Wire DTOs, persisted logs, settings keys, CLI flags, and public APIs preserve backward compatibility or state an explicit migration (Checklist `C`).
- New external dependencies justify why std cannot serve, license, maintenance health, transitive weight, advisory status, and release age.
- The supply-chain gate `cargo deny check advisories licenses bans` exits 0 for any dependency change and before a release.

### 10. Cross-platform portability
- Paths built with `Path`/`PathBuf`; comparisons normalize separators and strip Windows `\\?\` verbatim prefixes consistently (`dunce`).
- User home resolution respects `USERPROFILE` on Windows and `HOME` on Unix, never falling back to `.` or shared `/tmp` for authority files.
- Unix sockets respect `SUN_LEN` (~104 bytes on macOS); file locks and `set_times` respect Windows handle rules; `#[cfg]` gates cover imports, helpers, and tests together.

### 11. Test discrimination
- Identify why prior tests missed the bug (if a bug fix).
- Behavioral and UI tests assert **visible rendered output or observable wire/disk effects**, never internal fields alone.
- Tests cover boundaries (empty, zero, cap, wide UTF-8, error/cancel) and match the process/concurrency guarantee.
- Mutation check: reverting each critical fix line turns the discriminating test red.

### 12. Documentation and reference integrity
- Zero stale symbol, path, or flag references left in doc comments, README, CLI `--help`, design docs, or tests.

---

## Triggered checklists

Report every item with `file:line` evidence when triggered; a blanket "pass" is invalid.

| Checklist | Triggers when diff touches | Required evidence |
|-----------|----------------------------|-------------------|
| **T - Telemetry & timing** | Stream decoders, SSE/chunks, TTFT, timers/durations, token usage, cache-hit accounting, histograms | Producer `file:line` -> consumer `file:line` per metric + stream-shape coverage |
| **U - User-facing view & interaction** | TUI/UI views, panes, tables, wrapping, formatters, CLI output, key routing, user-visible strings | Rendered-buffer/PTY assertion per state + key-grammar consistency |
| **C - Contract & persisted format** | `#[derive(Serialize, Deserialize)]`, wire frames, session JSONL, `settings.json`, CLI flags, public signatures | Old-payload round-trip test or explicit breaking migration note |

### T - Telemetry & timing
- **T1 Causality**: timers start/stop when the phase actually begins/ends, not at stream finalization.
- **T2 Stream shapes**: text-only, reasoning-then-text, tool-call-only, and mid-stream cancel/retry are each tested or listed under Unverified.
- **T3 Unknown != zero**: unreported metrics stay `None`/unknown rather than `0`; partial aggregates are marked partial.
- **T4 Discriminating overview**: summary rows carry the metric needed to choose what to inspect.

### U - User-facing view & interaction
- **U1 Interaction contract**: preserve layout, styling, focus, scroll, Esc-returns-one-level, Enter-opens, Up/Down navigation, and reconnect behavior.
- **U2 Empty, zero, unknown**: explicit empty state, neutral zero styling, dash/`unknown` for missing values.
- **U3 Extremes & alignment**: enumerate narrowest and widest formatted outputs; align by display width (CJK/emoji-safe), keeping ellipsis and column gaps.
- **U4 Overflow & reachability**: long lines wrap; tall bodies scroll with standard keys; high-signal facts sit above unbounded text.
- **U5 Cross-view consistency**: shared labels, units, and sort order across views of the same entity.
- **U6 Human copy**: zero raw JSON, prompt tags, internal enum names, or banned jargon (`hunk`, `pill`, `seam`, `surface`) in UI strings.
- **U7 Constrained terminals**: narrow widths (80 cols), resize redraw, alternate-screen safety (zero stray stdout/stderr writes).
- **U8 Glyph grades**: arrows, selection markers, and other glyph-set-dependent cells are asserted in Safe, Portable, and Rich grades; run the focused PTY tests with `HOUYICODER_GLYPHS=safe`, `HOUYICODER_GLYPHS=portable`, and `HOUYICODER_GLYPHS=rich`.

### C - Contract & persisted format
- **C1 Backward read**: old payloads, logs, and `settings.json` deserialize cleanly (`#[serde(default)]` preserves old meaning).
- **C2 Forward safety**: unknown variants/fields degrade predictably without clobbering on save.
- **C3 Single definition**: producer and consumer share one typed definition.
- **C4 Migration stated**: any intentional break names its migration and diagnostic.

---

## Output format (mandatory)

Findings first; boilerplate last. Omitting **Section 3 (Naming audit)** or **Section 4 (Counterexamples traced)** invalidates the review.

1. **Verdict** - `COMMITTABLE` or `NOT COMMITTABLE` (`blockers: N, majors: N, minors: N`).
2. **Findings** - ordered by severity (`[blocker]`, `[major]`, `[minor]`), each with `Concern #`, `file:line`, failing input or reasoning, and concrete fix (exact replacement name for naming findings).
3. **Naming audit (Concern 2 - mandatory)**:
   - Markdown table covering every added or renamed symbol (types, traits, modules, files, functions, variants, non-trivial fields, config/wire keys, CLI flags, env vars) plus the drafted commit subject verb:
     `| Symbol / Verb | Kind & file:line | Plain-English Role | OSS Canon / Precedent | Verdict |`
   - If zero declarations were added or renamed, state `0 new/renamed declarations` and still audit the commit subject verb and any new prose terms.
   - **Release-range scaling:** a small or medium diff lists every added or renamed declaration inline. A release range with more than 500 added declarations runs the repository's automated vocabulary scan over the whole range and lists one row per reported `unfamiliar` or `restricted` word; a sampled audit may not claim zero defects for the full range.
4. **Counterexamples traced (Concern 4 - mandatory)** - each adversarial input (tie/boundary, mid-await drop/cancel, wrong/stale identity) traced to its `file:line` outcome, including cases that held.
5. **Triggered checklists** - per-item verdict + `file:line` evidence for each triggered checklist; one `N/A - not triggered` line for others.
6. **Commands run** - gates and tests executed with results; anything skipped with reason.
7. **Clean concerns** - one line listing concern numbers reviewed with zero findings.
8. **Unverified** - assumptions and items outside the one-hop effort bound.
