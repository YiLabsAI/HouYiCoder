#!/usr/bin/env python3
"""Run the test suite with a wall-clock gate + terse (dot) output.

make check runs the UNIT suite (cargo test --lib) before every commit, so
the suite must stay fast; a slow test (a forgotten sleep, a real-network
call, or a per-test heavy lazy init like the BPE tokenizer) gates the repo.

Output is terse by default: libtest --format terse prints dots + a per-
binary summary, not one line per test (which floods the screen and pushes
earlier output out of scrollback). Set NEXTEST=1 to use cargo-nextest
instead (one line per test with per-test timing) when you need per-test
detail or want a single test crash to not abort the rest.

cargo test is the default over nextest on purpose: nextest isolates each
test in its own process, so a per-test lazy init (the tiktoken BPE table,
~300ms) is paid per test; cargo test shares the process, paying it once
per binary. For a suite with a heavy OnceLock that path is faster and the
output is the terse dot form.

Scopes:
  (default)       unit suite (--lib)
  --integration   non-ignored integration and bin targets (--bins + default tests)
  --full          whole workspace (--workspace, including doc tests)

The unit-gate timeout is GATE_SECS; over CHECK_BUDGET_WARN is a warning
signal -- prune slow steps or raise CHECK_BUDGET_WARN. The gate covers test
EXECUTION only on plain cargo runs: the test binaries are compiled in a
separate, ungated pass first, so a cold build cannot trip a ceiling meant
to catch a slow test.
"""
import atexit
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from cov_lcov import cov_env, cov_target_dir, lcov_path


def changed_crates():
    """Crates with .rs changes vs HEAD (staged + unstaged), for scoping the
    coverage pass. Empty on a clean tree (no diff -> no cov needed). Bin-only
    crates (no src/lib.rs) are dropped: cargo llvm-cov --lib --package errors
    on a crate with no library target, so a change confined to a bin-only
    crate (e.g. the cli bin) would break the gate. Those crates' coverage is
    measured by the whole-workspace make verify pass instead."""
    try:
        out = subprocess.run(
            ["git", "diff", "--name-only", "HEAD", "--", "crates/"],
            capture_output=True, text=True, check=False,
        ).stdout
    except FileNotFoundError:
        return []
    names = set()
    for line in out.splitlines():
        parts = line.split("/")
        if len(parts) >= 2 and parts[0] == "crates":
            names.add(parts[1])
    with_lib = [
        n for n in sorted(names)
        if os.path.exists(os.path.join("crates", n, "src", "lib.rs"))
    ]
    return with_lib


def drop_stale_profraw(cov_dir: str) -> None:
    """Delete raw coverage samples left by earlier runs."""
    if not os.path.isdir(cov_dir):
        return
    for root, _dirs, files in os.walk(cov_dir):
        for name in files:
            if name.endswith(".profraw"):
                try:
                    os.remove(os.path.join(root, name))
                except OSError:
                    pass


def start_process_group(cmd: list[str], env: dict[str, str]) -> subprocess.Popen[str]:
    """Launch cargo in its own process group so timeout cleanup reaps grandchildren."""
    kwargs: dict[str, object] = {
        "env": env,
        "stdout": subprocess.PIPE,
        "stderr": subprocess.STDOUT,
        "text": True,
        "stdin": subprocess.DEVNULL,
    }
    if os.name == "nt":
        # CREATE_NEW_PROCESS_GROUP isolates console signals; taskkill /T walks the tree either way.
        kwargs["creationflags"] = getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0)
    else:
        kwargs["start_new_session"] = True
    return subprocess.Popen(cmd, **kwargs)  # type: ignore[arg-type]


def kill_process_tree(
    proc: subprocess.Popen[str],
    os_name: str | None = None,
    runner=subprocess.run,
    killpg_fn=None,
    getpgid_fn=None,
) -> None:
    """Terminate the cargo process and every descendant it started."""
    platform_name = os.name if os_name is None else os_name
    if platform_name == "nt":
        try:
            runner(
                ["taskkill", "/PID", str(proc.pid), "/T", "/F"],
                capture_output=True,
                check=False,
            )
        except OSError:
            proc.kill()
        return
    killpg = getattr(os, "killpg", None) if killpg_fn is None else killpg_fn
    getpgid = getattr(os, "getpgid", None) if getpgid_fn is None else getpgid_fn
    if killpg is not None and getpgid is not None:
        try:
            killpg(getpgid(proc.pid), signal.SIGKILL)
            return
        except OSError:
            pass
    try:
        proc.kill()
    except OSError:
        pass


def parse_test_output(stdout: str) -> tuple[int, int, int, list[str], list[tuple[str, float]]]:
    """Extract aggregate test counts, failure lines, and per-binary durations."""
    passed = failed = ignored = 0
    failures: list[str] = []
    timings: list[tuple[str, float]] = []
    current_target = "unknown"
    in_failures = False
    running_re = re.compile(r"^Running\s+(?:unittests\s+)?(.+?)\s+\((.+)\)$")
    doctest_re = re.compile(r"^Doc-tests\s+(.+)$")
    res_re = re.compile(
        r"test result: \w+\.\s+(\d+) passed;\s+(\d+) failed;\s+(\d+) ignored"
        r"(?:;\s+\d+ measured;\s+\d+ filtered out;\s+finished in\s+([0-9.]+)s)?"
    )
    for line in stdout.splitlines():
        s = line.strip()
        rm = running_re.match(s)
        if rm:
            target_path = Path(rm.group(2)).name
            # Strip trailing cargo content-hash (e.g. houyicoder_service-abc123.exe -> houyicoder_service)
            stem = target_path[:-4] if target_path.endswith(".exe") else target_path
            current_target = stem.rsplit("-", 1)[0] if "-" in stem else stem
            continue
        dm = doctest_re.match(s)
        if dm:
            current_target = f"doc:{dm.group(1)}"
            continue
        m = res_re.search(s)
        if m:
            passed += int(m.group(1))
            failed += int(m.group(2))
            ignored += int(m.group(3))
            if m.group(4) is not None:
                timings.append((current_target, float(m.group(4))))
            in_failures = False
            continue
        if s == "failures:":
            in_failures = True
            continue
        if in_failures and s and not s.startswith("----"):
            failures.append(s)
    return passed, failed, ignored, failures, timings


def integration_target_args(cargo_bin: str = "cargo", metadata_runner=subprocess.run) -> list[str]:
    """Resolve non-feature-gated integration test and bin flags.

    Cargo's `--tests` flag includes every `lib` unit suite, and `--test '*'`
    errors on targets that declare `required-features`. Selecting `--bins`
    plus each default `test` target keeps `--integration` free of redundant
    `--lib` and empty `--doc` passes. Target names are unique across gated
    and non-gated crates in this workspace.
    """
    try:
        out = metadata_runner(
            [cargo_bin, "metadata", "--no-deps", "--format-version", "1"],
            capture_output=True,
            text=True,
            check=True,
        ).stdout
        data = json.loads(out)
    except (OSError, subprocess.SubprocessError, ValueError):
        return ["--tests", "--bins"]
    args = ["--bins"]
    seen: set[str] = set()
    for pkg in data.get("packages", []):
        for target in pkg.get("targets", []):
            if "test" in target.get("kind", []) and not target.get("required-features"):
                name = target["name"]
                if name not in seen:
                    seen.add(name)
                    args.extend(["--test", name])
    return args


def build_commands(
    integration: bool,
    full: bool,
    use_nextest: bool,
    use_cov: bool,
    force_full_cov: bool,
    crates: list[str],
    cov_dir: str,
    lcov_out: str,
    cargo_bin: str | None = None,
    target_args: list[str] | None = None,
) -> tuple[list[str] | None, list[str], str]:
    """Build optional pre-compile command, gated test command, and scope label."""
    cargo = cargo_bin or os.environ.get("CARGO", "cargo")
    if integration:
        resolved = (
            integration_target_args(cargo_bin=cargo)
            if target_args is None
            else target_args
        )
        pre_cmd = [cargo, "test", "--workspace", *resolved, "--no-run"]
        if use_nextest:
            return None, [cargo, "nextest", "run", "--workspace", *resolved], "integration targets"
        cmd = [cargo, "test", "--workspace", *resolved, "--no-fail-fast", "--", "--format", "terse"]
        return pre_cmd, cmd, "integration targets"

    if use_nextest:
        cmd = [cargo, "nextest", "run", "--workspace"]
        if not full:
            cmd.append("--lib")
        return None, cmd, "full workspace" if full else "changed crates only; full suite runs at push"

    if use_cov and (full or force_full_cov):
        drop_stale_profraw(cov_dir)
        cmd = [
            cargo, "llvm-cov", "--no-clean", "--no-cfg-coverage", "--workspace",
            "--lcov", "--output-path", lcov_out,
        ]
        if not full:
            cmd.append("--lib")
        cmd += ["--", "--format", "terse"]
        return None, cmd, "full workspace"

    if use_cov and crates and not full:
        drop_stale_profraw(cov_dir)
        cmd = [cargo, "llvm-cov", "--lib", "--no-clean", "--no-cfg-coverage"]
        for c in crates:
            cmd += ["--package", c]
        cmd += ["--lcov", "--output-path", lcov_out, "--", "--format", "terse"]
        return None, cmd, "changed crates only; full suite runs at push"

    pre_cmd = [cargo, "test", "--workspace", "--no-run"]
    cmd = [cargo, "test", "--workspace", "--no-fail-fast"]
    if not full:
        pre_cmd.append("--lib")
        cmd.append("--lib")
    cmd += ["--", "--format", "terse"]
    label = "full workspace" if full else "changed crates only; full suite runs at push"
    return pre_cmd, cmd, label


def resolve_gates(heavy: bool, has_pre_cmd: bool, env_gate: str | None) -> tuple[float, float]:
    """Return (subprocess_timeout, test_exec_gate).

    When a pre-compile pass runs ungated, the subprocess timeout equals the
    test execution gate. When compile and execution share one command (such
    as cargo llvm-cov), allow cold compilation up to 120s unless GATE_SECS
    was explicitly pinned, while keeping the 25s unit execution ceiling on
    parsed test durations.
    """
    exec_gate = float(env_gate) if env_gate is not None else (120.0 if heavy else 25.0)
    cmd_timeout = exec_gate if (has_pre_cmd or env_gate is not None) else max(exec_gate, 120.0)
    return cmd_timeout, exec_gate


def check_exec_gate(
    timings: list[tuple[str, float]], exec_gate: float, suite_kind: str
) -> bool:
    """Enforce the execution ceiling against parsed binary durations."""
    if not timings:
        return True
    total_exec = sum(secs for _, secs in timings)
    if total_exec > exec_gate:
        print(
            f"error: test execution {total_exec:.2f}s exceeded {exec_gate:g}s gate "
            f"(running {suite_kind} suite)",
            file=sys.stderr,
        )
        return False
    return True


def main() -> int:
    integration = "--integration" in sys.argv
    full = "--full" in sys.argv
    heavy = full or integration
    use_nextest = os.environ.get("NEXTEST") == "1"
    use_cov = shutil.which("cargo-llvm-cov") is not None and not use_nextest and not integration
    cov_dir = cov_target_dir()
    lcov_out = lcov_path(cov_dir)
    force_full_cov = os.environ.get("FULL_COV") == "1"
    crates = [] if (force_full_cov or integration) else changed_crates()

    pre_cmd, cmd, scope = build_commands(
        integration=integration,
        full=full,
        use_nextest=use_nextest,
        use_cov=use_cov,
        force_full_cov=force_full_cov,
        crates=crates,
        cov_dir=cov_dir,
        lcov_out=lcov_out,
    )
    gate, exec_gate = resolve_gates(heavy, pre_cmd is not None, os.environ.get("GATE_SECS"))

    runtime_dir = Path(tempfile.mkdtemp(prefix="houyi-runtime-"))
    atexit.register(shutil.rmtree, runtime_dir, ignore_errors=True)
    config_dir = Path(tempfile.mkdtemp(prefix="houyi-config-"))
    atexit.register(shutil.rmtree, config_dir, ignore_errors=True)
    env = {
        **os.environ,
        "HOUYICODER_FAST_TOKENS": "1",
        "HOUYICODER_SANDBOX_NO_ENFORCE": "1",
        "HOUYICODER_RUNTIME_DIR": str(runtime_dir),
        "HOUYICODER_CONFIG_HOME": str(config_dir),
    }
    env.pop("HOUYICODER_MCP_SERVERS", None)
    for var in (
        "TERM",
        "TERM_PROGRAM",
        "TERM_PROGRAM_VERSION",
        "TMUX",
        "WT_SESSION",
        "WezTerm",
        "GHOSTTY_RESOURCES_DIR",
    ):
        env.pop(var, None)
    if use_cov:
        env = cov_env(cov_dir, env)

    compile_secs: float | None = None
    if pre_cmd is not None:
        compile_start = time.monotonic()
        pre = subprocess.run(
            pre_cmd,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            check=False,
        )
        compile_secs = time.monotonic() - compile_start
        if pre.returncode != 0:
            lines = [line.rstrip() for line in (pre.stdout or "").splitlines()]
            for line in lines[-30:]:
                print(line, file=sys.stderr)
            print(
                f"test pre-compile failed (exit {pre.returncode}, compile={compile_secs:.2f}s)",
                file=sys.stderr,
            )
            return pre.returncode

    exec_start = time.monotonic()
    proc = start_process_group(cmd, env)
    try:
        out, _ = proc.communicate(timeout=gate)
    except subprocess.TimeoutExpired:
        kill_process_tree(proc)
        out, _ = proc.communicate()
        suite_kind = "integration" if integration else ("full" if full else "unit")
        print(f"error: tests exceeded {gate:g}s gate", file=sys.stderr)
        print("       (a slow test blocks every commit; mock external calls,", file=sys.stderr)
        print("        or a per-test lazy init is paid per process under nextest)", file=sys.stderr)
        print(f"       (running {suite_kind} suite)", file=sys.stderr)
        return 1
    exec_secs = time.monotonic() - exec_start

    result = subprocess.CompletedProcess(args=cmd, returncode=proc.returncode, stdout=out)
    passed, failed, ignored, failures, timings = parse_test_output(result.stdout)
    build_failed = result.returncode != 0 and failed == 0
    status = "ok" if failed == 0 and not build_failed else "FAILED"
    timing_note = (
        f"compile={compile_secs:.2f}s exec={exec_secs:.2f}s"
        if compile_secs is not None
        else f"elapsed={exec_secs:.2f}s"
    )
    print(
        f"test result: {status}. {passed} passed; {failed} failed; "
        f"{ignored} ignored ({scope}; {timing_note})"
    )
    slow = sorted((t for t in timings if t[1] >= 0.5), key=lambda t: t[1], reverse=True)[:5]
    if slow:
        summary = ", ".join(f"{name}={secs:.2f}s" for name, secs in slow)
        print(f"slowest binaries: {summary}")
    for f in failures:
        print(f)
    if result.returncode != 0 and failed == 0:
        lines = [line.rstrip() for line in result.stdout.splitlines()]
        tail = [line for line in lines if line.strip()][-15:]
        print(
            f"test run failed (exit {result.returncode}) with no failing test: "
            "the build or the compiler wrapper failed, so the tests above are not "
            "a verdict on the change.",
            file=sys.stderr,
        )
        for line in tail:
            print(f"  {line}", file=sys.stderr)
    if result.returncode == 0 and pre_cmd is None:
        suite_kind = "integration" if integration else ("full" if full else "unit")
        if not check_exec_gate(timings, exec_gate, suite_kind):
            return 1
    return result.returncode


if __name__ == "__main__":
    sys.exit(main())
