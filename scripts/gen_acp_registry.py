#!/usr/bin/env python3
"""Generate a standard ACP Registry manifest for the houyi agent.

A host that reads a registry (Devin Desktop, the JetBrains ACP chat, and the
VS Code ACP plugin) expects a document with a top-level semantic version and
an agents array. Each agent names its id, name, version, and description plus
a distribution that says how a host launches it. This script emits that
document for the local release binary, folding in the model credentials the
agent reads from the environment so the host inherits them.

The binary distribution is keyed by <os>-<arch> and carries the archive path,
the command, the launch args, and the inherited environment. Zed does not read
a registry; it names the command directly, which this script also prints so one
run yields both shapes.

Usage:
    python3 scripts/gen_acp_registry.py --print
    python3 scripts/gen_acp_registry.py --binary path/to/houyi
    python3 scripts/gen_acp_registry.py --check path/to/acp-registry.json
"""

from __future__ import annotations

import argparse
import json
import os
import pathlib
import platform
import sys

ENV_KEYS = (
    "DASHSCOPE_API_KEY",
    "DASHSCOPE_BASE_URL",
    "OPENAI_API_KEY",
    "OPENAI_BASE_URL",
    "HOUYICODER_API_KEY",
    "HOUYICODER_BASE_URL",
)

AGENT_ID = "houyi"
AGENT_NAME = "Houyi"
AGENT_VERSION = "0.1.0"
AGENT_DESCRIPTION = "houyicoder agent over the Agent Client Protocol"
REGISTRY_VERSION = "1.0.0"
LAUNCH_ARGS = ["--acp"]
DISTRIBUTIONS = ("npx", "uvx", "binary", "websocket")


def platform_key() -> str:
    """The <os>-<arch> key a host matches against, e.g. darwin-aarch64."""
    system = platform.system().lower()
    machine = platform.machine().lower()
    if machine in ("arm64", "aarch64"):
        arch = "aarch64"
    elif machine in ("x86_64", "amd64"):
        arch = "x86_64"
    else:
        arch = machine
    return f"{system}-{arch}"


def collect_env() -> dict:
    """The model credentials the agent reads, copied from this environment."""
    return {key: os.environ[key] for key in ENV_KEYS if os.environ.get(key)}


def build_manifest(binary: pathlib.Path, os_arch: str) -> dict:
    """The registry document a host ingests for this binary."""
    return {
        "version": REGISTRY_VERSION,
        "agents": [
            {
                "id": AGENT_ID,
                "name": AGENT_NAME,
                "version": AGENT_VERSION,
                "description": AGENT_DESCRIPTION,
                "distribution": {
                    "binary": {
                        os_arch: {
                            "archive": str(binary),
                            "cmd": str(binary),
                            "args": list(LAUNCH_ARGS),
                            "env": collect_env(),
                        }
                    }
                },
            }
        ],
    }


def is_semver(value) -> bool:
    if not isinstance(value, str):
        return False
    parts = value.split(".")
    return len(parts) == 3 and all(part.isdigit() for part in parts)


def validate(manifest: dict) -> list:
    """Every schema rule the host's own validator enforces, as a list of
    problems. An empty list means the document is accepted."""
    problems = []
    if not is_semver(manifest.get("version")):
        problems.append("top-level version is not a semantic version string")
    agents = manifest.get("agents")
    if not isinstance(agents, list) or not agents:
        problems.append("agents must be a non-empty array")
        return problems
    for index, agent in enumerate(agents):
        where = f"agents[{index}]"
        for key in ("id", "name", "version", "description"):
            if not isinstance(agent.get(key), str) or not agent.get(key):
                problems.append(f"{where}.{key} must be a non-empty string")
        distribution = agent.get("distribution")
        if not isinstance(distribution, dict):
            problems.append(f"{where}.distribution must be an object")
            continue
        present = [name for name in DISTRIBUTIONS if name in distribution]
        if len(present) != 1:
            problems.append(
                f"{where}.distribution must carry exactly one of "
                + ", ".join(DISTRIBUTIONS)
            )
            continue
        if present[0] != "binary":
            continue
        targets = distribution["binary"]
        if not isinstance(targets, dict) or not targets:
            problems.append(f"{where}.distribution.binary must be a non-empty object")
            continue
        for target, entry in targets.items():
            if "-" not in target:
                problems.append(f"{where}.distribution.binary key {target} is not <os>-<arch>")
            if not isinstance(entry, dict):
                problems.append(f"{where}.distribution.binary.{target} must be an object")
                continue
            for key in ("archive", "cmd"):
                if not isinstance(entry.get(key), str) or not entry.get(key):
                    problems.append(
                        f"{where}.distribution.binary.{target}.{key} must be a non-empty string"
                    )
            if "args" in entry and not (
                isinstance(entry["args"], list)
                and all(isinstance(arg, str) for arg in entry["args"])
            ):
                problems.append(
                    f"{where}.distribution.binary.{target}.args must be string strings"
                )
    return problems


def zed_snippet(binary: pathlib.Path) -> dict:
    """Zed reads agent_servers directly instead of a registry."""
    return {
        "agent_servers": {
            AGENT_NAME: {
                "type": "custom",
                "command": str(binary),
                "args": list(LAUNCH_ARGS),
                "env": collect_env(),
            }
        }
    }


def main(argv: list) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--binary",
        default=str(pathlib.Path(__file__).resolve().parent.parent / "target" / "release" / "houyi"),
        help="the release binary a host launches",
    )
    parser.add_argument(
        "--out",
        default=str(pathlib.Path.home() / ".houyicoder" / "acp-registry.json"),
        help="where to write the manifest",
    )
    parser.add_argument("--os-arch", default=platform_key(), help="binary target key")
    parser.add_argument("--print", action="store_true", help="print instead of writing")
    parser.add_argument(
        "--check",
        metavar="FILE",
        help="validate an existing manifest and exit",
    )
    args = parser.parse_args(argv)

    if args.check:
        manifest = json.loads(pathlib.Path(args.check).read_text())
        problems = validate(manifest)
        for problem in problems:
            print(f"invalid: {problem}", file=sys.stderr)
        return 0 if not problems else 2

    binary = pathlib.Path(args.binary).resolve()
    manifest = build_manifest(binary, args.os_arch)
    problems = validate(manifest)
    if problems:
        for problem in problems:
            print(f"refusing to emit: {problem}", file=sys.stderr)
        return 2
    if not binary.exists():
        print(
            f"note: {binary} does not exist yet; build the release binary or "
            "pass --binary with the real path",
            file=sys.stderr,
        )

    if args.print:
        print(json.dumps(manifest, indent=2))
        print("\n# Zed agent_servers snippet:", file=sys.stderr)
        print(json.dumps(zed_snippet(binary), indent=2), file=sys.stderr)
        return 0

    out = pathlib.Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(manifest, indent=2) + "\n")
    print(f"wrote {out}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
