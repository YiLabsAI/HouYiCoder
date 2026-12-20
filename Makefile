# Fail on any pipeline command that exits non-zero, not just the last.
# Without this, piping make output masks failures behind a green exit code.
SHELL := /bin/bash -o pipefail

.PHONY: help install setup-hooks \
        format fmt-check lint typecheck \
        test suite benchmark test-cov \
        unit integration all ui sandbox live reward tui history cache \
        quick-check check check-full \
        check-deps check-stderr \
        deny clean


CARGO ?= cargo

help:
	@echo "houyicoder development commands"
	@echo "=============================="
	@echo ""
	@echo "Setup:"
	@echo "  make install          Install stable Rust toolchain + rustfmt + clippy"
	@echo ""
	@echo "Development:"
	@echo "  make quick-check      Fast checks (fmt-check + clippy, no tests)"
	@echo "  make check            Full pre-commit gate (fmt + clippy + comments + naming +"
	@echo "                        file-size + dep-graph + stderr + unit tests + diff-cov)"
	@echo "  make check-full       Pre-push: check + coverage + all-features + cross-target"
	@echo "  make format           Auto-format (cargo fmt)"
	@echo "  make fmt-check        Verify formatting (--check)"
	@echo "  make lint             Clippy with -D warnings"
	@echo "  make typecheck        cargo check (Rust type check)"
	@echo ""
	@echo "Correctness tests (scope):"
	@echo "  make test             Unit + integration tests (default = all)"
	@echo "  make test unit        Inline unit tests (--lib --bins)"
	@echo "  make test integration Integration test binaries"
	@echo "  make test-cov         Coverage gates (workspace unit total + diff-cov)"
	@echo "  (NEXTEST=1 selects cargo-nextest)"
	@echo ""
	@echo "Capability suites (runtime environment):"
	@echo "  make suite ui         Real-binary PTY interaction tests"
	@echo "  make suite sandbox    Kernel sandbox tests (macOS)"
	@echo "  make suite live       Real provider and MCP tests"
	@echo ""
	@echo "Benchmarks (evaluation workload):"
	@echo "  make benchmark reward Reward-loop ON/OFF comparison with a real provider"
	@echo "  make benchmark cache  Live prompt-cache hit rate, agentic scenarios, long-session TTFT"
	@echo "  make benchmark ttft   Live A/B TTFT comparison folded vs unfolded context"
	@echo "  make benchmark ttft-cas  Live A/B TTFT comparison inline vs CAS-isolated outputs"
	@echo ""
	@echo "  make check-deps       Layering dep-graph assertion (binding; exits 1 on runtime-dep violation)"
	@echo "  make check-stderr     Console-write assertion (binding; print macros must not reach the TUI screen)"
	@echo ""
	@echo "Other:"
	@echo "  make deny             cargo-deny (license/advisory) if installed"
	@echo "  make clean            cargo clean"
install:
	rustup toolchain install stable
	rustup component add rustfmt clippy rust-src

setup-nextest:
	@./scripts/ensure_nextest.sh

setup-hooks:
	@bash scripts/hooks/install.sh

format:
	$(CARGO) fmt --all

fmt-check:
	$(CARGO) fmt --all -- --check

lint:
	$(CARGO) clippy --workspace --all-targets -- -D warnings

typecheck:
	$(CARGO) check --workspace --all-targets

# Correctness scope. Capability-dependent suites and benchmarks have
# separate entry points so unlike dimensions are not mixed as categories.
test:
	@./scripts/test.sh $(filter-out $@,$(MAKECMDGOALS))

unit integration all:
	@if [[ " $(MAKECMDGOALS) " != *" test "* ]]; then \
		echo "use: make test $@" >&2; exit 2; \
	fi

suite:
	@./scripts/suite.sh $(filter-out $@,$(MAKECMDGOALS))

ui sandbox live:
	@if [[ " $(MAKECMDGOALS) " != *" suite "* ]]; then \
		echo "use: make suite $@" >&2; exit 2; \
	fi

benchmark:
	@./scripts/benchmark.sh $(filter-out $@,$(MAKECMDGOALS))

tui reward history cache:
	@if [[ " $(MAKECMDGOALS) " != *" benchmark "* ]]; then \
		echo "use: make benchmark $@" >&2; exit 2; \
	fi

test-cov:
	@./scripts/check_coverage.sh
	@python3 scripts/check_diff_coverage.py

quick-check:
	@./scripts/quick_check.sh

check:
	@./scripts/check_code.sh

# Full gate: make check + the workspace coverage total + the all-features
# lint + the cross-target compile. One instrumented unit-suite pass, whose
# lcov the diff gate in make check reuses rather than compiling a second
# instrumented build. Integration tests are deliberately outside the number:
# they validate end-to-end journeys, which are reviewed as story coverage
# rather than as a line percentage. The cross-target pass keeps a push from
# carrying a cfg-gated module that only the other platforms' CI compiles,
# which the macOS gate cannot see; it is here rather than in make check
# because it compiles the whole workspace for another target and would
# multiply every commit's gate time. Feature-gated targets and optional
# feature warnings stay dark under the default gate, so the all-features
# lint runs here as well; the feature-gated protocol suite runs in make
# verify with the other integration suites. When target is not writable
# (a fenced checkout), one shell redirects the plain and instrumented caches
# to a worktree-specific directory so coverage, clippy, and the cross-target
# pass agree. Run before a merge or push.
check-full: check
	@if ! mkdir -p target 2>/dev/null || [ ! -w target ]; then \
		_BUILD_ROOT="$${TMPDIR:-/tmp}/houyi-gate-target-$$(printf '%s' "$$PWD" | cksum | awk '{print $$1}')"; \
		mkdir -p "$$_BUILD_ROOT" || exit 1; \
		export CARGO_TARGET_DIR="$${CARGO_TARGET_DIR:-$$_BUILD_ROOT}"; \
		export HOUYICODER_COV_DIR="$${HOUYICODER_COV_DIR:-$$_BUILD_ROOT/cov}"; \
	fi; \
	./scripts/check_coverage.sh && \
	$(CARGO) clippy --workspace --all-targets --all-features --no-deps -- -D warnings && \
	python3 scripts/check_cross_target.py

# Verify combines deterministic gates with ignored PTY and sandbox suites.
# Real-provider tests, expected-failure reproductions, and benchmarks remain
# explicit so verification never consumes network credentials or model tokens.
NEXTEST_VERIFY_FILTER := -E 'not(test(/bug_repro/)) and not(binary(/live_agent/)) and not(binary(/openai_compat_real/)) and not(binary(/mcp_codegraph_live/)) and not(binary(/lsp_rust_analyzer_live/)) and not(binary(/reward_bench/)) and not(binary(/reward_baseline/)) and not(binary(/recall_benchmark/)) and not(binary(/cache_hit_rate/)) and not(binary(/ttft_ab/)) and not(binary(/ttft_cas/)) and not(test(/frame_timing_benchmark/)) and not(binary(/measure_history/)) and not(test(/test_scan_state_baseline/))'
# Per-crate discovery: nextest's list phase spawns every test binary in
# parallel and -j does not gate it, so a workspace-wide run deadlocks in
# macOS 26.6.2 _dyld_start. Running -p per crate bounds each discovery
# wave to that crate's binaries. Live-provider crates are excluded (their
# ignored tests are filtered out anyway).
NEXTEST_VERIFY_CRATES := houyicoder-tui houyicoder-service houyicoder-sandbox houyicoder-permission houyicoder-cli houyicoder-core
# Parallel-safety: fresh_temp_dir retries on AlreadyExists (nextest gives each
# test its own process, so the per-process SEQ counter restarts at 0; an
# OS-recycled pid could mint a path matching a leftover dir). No --retries
# needed; a consistent failure still surfaces. -j 3 caps concurrent
# houyi-binary spawns (each PTY test spawns the bin).
# A group can contribute no ignored test at all once the filter is applied:
# the filter excludes the reward baseline binary, and that binary holds the
# only ignored test in its crate. An empty group is not a gate failure, so it
# warns and the run continues; nextest's default is to fail it.
verify: check-full
	@./scripts/ensure_nextest.sh
	@echo "▶ Building the houyi bin (the PTY tests spawn it via a hardcoded path;"
	@echo "  cargo test does not build the plain bin target, only the test binaries)."
	@$(CARGO) build --bin houyi
	@echo "▶ Building all test binaries once (per-crate nextest reuses them)."
	@$(CARGO) build --tests --workspace
	@echo "▶ Running non-ignored integration and bin suites..."
	@CARGO=$(CARGO) python3 scripts/run_tests.py --integration
	@echo "▶ Running the feature-gated ACP protocol suite..."
	@HOUYICODER_FAST_TOKENS=1 HOUYICODER_SANDBOX_NO_ENFORCE=1 \
		$(CARGO) test -p houyicoder-service --features acp-cross-decode --no-fail-fast \
		--lib --test acp_drop_in --test acp_equivalence --test acp_server_probes --test acpx_cross_decode
	@echo "▶ Running ignored suites per crate (package-group discovery)."
	@start=$$(date +%s); status=0; \
	nested_sandbox=0; \
	if ! sandbox-exec -p '(version 1)(allow default)' /usr/bin/true >/dev/null 2>&1; then \
		nested_sandbox=1; \
		printf "\033[1;33m⚠ kernel refuses to nest a second seatbelt here, so the sandbox crate's ignored suite is skipped; run it from a plain terminal to cover it\033[0m\n"; \
	fi; \
	for crate in $(NEXTEST_VERIFY_CRATES); do \
		if [ "$$crate" = "houyicoder-sandbox" ] && [ "$$nested_sandbox" = "1" ]; then \
			echo "  $$crate (skipped: cannot nest sandbox-exec)"; \
			continue; \
		fi; \
		echo "  $$crate"; \
		$(CARGO) nextest run -p $$crate --run-ignored only -j 3 --no-tests=warn $(NEXTEST_VERIFY_FILTER) || status=$$?; \
	done; \
	end=$$(date +%s); total=$$((end - start)); \
	warn_budget=$${VERIFY_BUDGET_WARN:-60}; \
	if [ $$total -gt $$warn_budget ]; then \
		printf "\033[1;33m⚠ verify ignored-suite %ds over %ds budget — prune slow tests (sleep→events, shared fixtures) or raise VERIFY_BUDGET_WARN\033[0m\n" $$total $$warn_budget; \
	fi; \
	[ $$status -eq 0 ] || exit $$status
	@echo "▶ Checking the cfg-gated crates compile for their other targets..."
	@python3 scripts/check_cross_target.py
	@echo "▶ Running doc-stale detection..."
	@if [ -f scripts/check_doc_stale.py ]; then python3 scripts/check_doc_stale.py || true; fi
	@echo "▶ Running structure-facts report (for deep review)..."
	@python3 scripts/report_structure_facts.py || true
	@echo "✓ verify passed: deterministic tests + coverage + ignored suites + docs"

# Layering dependency-graph assertion. Joins the blocking check gate once
# the full migration completes.
check-deps:
	@python3 scripts/check_dep_graph.py

# Console-write assertion: a print macro under the alternate screen lands in
# the input box (where the cursor sits). Runs inside make check; this target
# is for reading the remaining migration stock on its own.
check-stderr:
	@python3 scripts/check_stderr.py

## review: L3 structure facts + the review checklist (no tests, ~2s).
## Run before claiming done: the facts are on the table, the questions
## are in the output. Judgment is yours.
review:
	@echo "▶ Structure Facts (L3 report-only)"
	@python3 scripts/report_structure_facts.py
	@echo ""
	@echo "Review the facts against these questions (judgment is yours):"
	@echo "  1. allow/expect: designed byproduct (shrinking) or substitute (growing)?"
	@echo "  2. new trait/helper: designed-first (>=2 call sites) or post-hoc extraction?"
	@echo "  3. cross-file duplication: enum match sites + clone top pairs checked?"
	@echo "  4. expect(reason=) reasons match the code? (false reason = hidden debt)"
	@echo "  5. struct fields: single concern-domain or mixed?"
	@echo "  6. naming: new words = new concepts or synonyms? describe what, not who-uses."
	@echo "  7. test files touched: single behavior-domain, name predicts contents?"
	@echo "Then the risk axes: correctness / safety / concurrency / compat /"
	@echo "robustness / observability / perf / operability / cognitive load / tests."

deny:
	@if command -v cargo-deny >/dev/null 2>&1; then \
		$(CARGO) deny check advisories licenses bans; \
	else \
		echo "cargo-deny not installed — run: cargo install cargo-deny"; \
	fi

clean:
	$(CARGO) clean
