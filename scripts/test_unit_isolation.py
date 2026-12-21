#!/usr/bin/env python3
"""Tests for the unit-test isolation gate.

Each rule is exercised in both directions over a throwaway tree: a clean
layout passes, and the shape the rule forbids fails. The scan also runs over
the real tree, so a rule that stops matching (a renamed helper, a moved
module) shows up here rather than in a commit that silently passes.

The helper-module case is the regression this file exists for: a
#[cfg(test)] module carries no test-shaped file name, so a scan that
filtered by name never read it, and the host assembly came back there.
"""

import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "scripts"))

from test_runner import run  # noqa: E402
import check_unit_isolation as gate  # noqa: E402


def probe(
    name: str, body: str, crate: str = "houyicoder-tui", dev_deps: tuple[str, ...] = ()
) -> tuple[list[str], dict]:
    """Scan a throwaway tree holding one src/ file with this body."""
    with tempfile.TemporaryDirectory() as raw:
        root = Path(raw)
        path = root / "crates" / crate / "src" / name
        path.parent.mkdir(parents=True)
        path.write_text(body, encoding="utf-8")
        if dev_deps:
            manifest = root / "crates" / crate / "Cargo.toml"
            lines = ["[dev-dependencies]"]
            lines.extend(f'{dep} = {{ path = "../{dep}" }}' for dep in dev_deps)
            manifest.write_text("\n".join(lines) + "\n", encoding="utf-8")
        return gate.scan(root)


def test_clean_tree_passes() -> None:
    """The committed tree is inside the pinned stock."""
    hard, counts = gate.scan()
    assert not hard, f"the tree carries a hard violation: {hard}"
    pinned = gate.baseline()
    for key, found in counts.items():
        assert not gate.growth(pinned.get(key, {}), found), (
            f"{key} grew past the pin: {found}"
        )


def test_helper_module_is_scanned() -> None:
    """A cfg(test) helper module is read even though its name is not a test."""
    _, counts = probe(
        "test_harness.rs", "use houyicoder_service::server::Server;\n"
    )
    assert counts["host_in_src"].get("houyicoder-tui") == 1, counts


def test_host_assembly_fails() -> None:
    """A non-owner src/ file that assembles the host fails outright."""
    hard, _ = probe(
        "test_harness.rs",
        "use houyicoder_service::composition::{build_runner, BuildRunnerOptions};\n"
        "fn f() { let _ = build_runner(BuildRunnerOptions::default()); }\n",
    )
    assert any("assembles the host runner" in item for item in hard), hard


def test_start_local_server_fails() -> None:
    """A non-owner src/ file that pairs a server fails outright."""
    hard, _ = probe("tests.rs", "fn f() { start_local_server(); }\n")
    assert any("pairs a server" in item for item in hard), hard


def test_owner_may_assemble() -> None:
    """The composition root and the binary entry own the assembly."""
    hard, _ = probe(
        "tests.rs",
        "fn f() { let _ = houyicoder_service::composition::build_runner(); }\n",
        crate="houyicoder-service",
    )
    assert hard == [], hard


def test_local_build_runner_helper_passes() -> None:
    """A crate-local helper of that name is not the host assembly."""
    hard, _ = probe("tests.rs", "fn build_runner() {} fn f() { build_runner(); }\n")
    assert hard == [], hard


def test_wiremock_counts() -> None:
    """A src/ file that imports the local-endpoint stub is counted."""
    _, counts = probe("tests.rs", "fn f() { let _ = wiremock::MockServer::start(); }\n")
    assert counts["wiremock_in_src"].get("houyicoder-tui") == 1, counts


def test_ambient_settings_counts() -> None:
    """A business src/ file that reads the ambient settings path is counted."""
    _, counts = probe(
        "handler.rs",
        "fn f() { let _ = houyicoder_config::settings_path(); }\n",
    )
    assert counts["ambient_settings_files"].get("houyicoder-tui") == 1, counts


def test_ambient_settings_owners_pass() -> None:
    """The definer, the CLI root, and the service composition root may read it."""
    for crate in ("houyicoder-config", "houyicoder-cli"):
        _, counts = probe("root.rs", "fn f() { let _ = config_home(); }\n", crate=crate)
        assert counts["ambient_settings_files"] == {}, (crate, counts)
    _, counts = probe(
        "composition.rs",
        "fn f() { let _ = houyicoder_config::settings_path(); }\n",
        crate="houyicoder-service",
    )
    assert counts["ambient_settings_files"] == {}, counts


def test_command_spawn_counts() -> None:
    """A src/ test file calling Command::new is counted against the spawn ratchet."""
    _, counts = probe("tests.rs", 'fn f() { let _ = Command::new("git"); }\n')
    assert counts["command_spawn_in_src"].get("houyicoder-tui") == 1, counts


def test_prod_command_spawn_ignored() -> None:
    """A production src/ file calling Command::new is not counted as a unit-test spawn."""
    _, counts = probe("launcher.rs", 'fn f() { let _ = Command::new("sh"); }\n')
    assert counts["command_spawn_in_src"] == {}, counts


def test_fsync_disk_counts_and_skips_fast_policy() -> None:
    """LocalFileBackend::new without SyncPolicy::None is counted outside memory."""
    _, slow = probe("tests.rs", "fn f() { let _ = LocalFileBackend::new(p); }\n")
    assert slow["fsync_disk_in_unit_tests"].get("houyicoder-tui") == 1, slow
    _, fast = probe(
        "tests.rs",
        "fn f() { let _ = LocalFileBackend::new(p).with_sync_policy(SyncPolicy::None); }\n",
    )
    assert fast["fsync_disk_in_unit_tests"] == {}, fast


def test_dev_dependency_allowed_in_test_file() -> None:
    """A src/ test file may name a crate declared in dev-dependencies."""
    body = "fn f() { let _ = houyicoder_tools::TodoWriteTool::new(log); }\n"
    _, test = probe("tests.rs", body, crate="houyicoder-core", dev_deps=("houyicoder-tools",))
    assert test["cross_layer_files"] == {}, test
    _, prod = probe("handler.rs", body, crate="houyicoder-core", dev_deps=("houyicoder-tools",))
    assert prod["cross_layer_files"].get("houyicoder-core") == 1, prod


def test_growth_reads_the_cap() -> None:
    """A count at the cap is not growth; one past it is."""
    assert gate.growth({"a": 2}, {"a": 2}) == {}
    assert gate.growth({"a": 2}, {"a": 3}) == {"a": (3, 2)}


if __name__ == "__main__":
    raise SystemExit(run("unit-isolation", globals()))
