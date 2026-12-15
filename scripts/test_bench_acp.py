#!/usr/bin/env python3
"""Tests for the ACP benchmark's session isolation."""

import os
import sys

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

from scripts.bench_acp import isolated_env


def test_isolated_env_covers_sessions_dir():
    base = {"PATH": "/usr/bin", "HOME": "/tmp/fake"}
    env = isolated_env(base, "/tmp/bench-sessions")
    assert env["HOUYICODER_SESSIONS_DIR"] == "/tmp/bench-sessions"
    assert env["PATH"] == "/usr/bin"
    assert env["HOME"] == "/tmp/fake"


def test_isolated_env_preserves_creds():
    base = {"PATH": "/usr/bin", "OPENAI_API_KEY": "sk-test"}
    env = isolated_env(base, "/tmp/bench-sessions")
    assert env["OPENAI_API_KEY"] == "sk-test"


def test_bench_handshake_pty_accepts_env():
    import inspect
    from scripts.bench_acp import bench_handshake_pty

    sig = inspect.signature(bench_handshake_pty)
    assert "env" in sig.parameters
    assert sig.parameters["env"].default is None


if __name__ == "__main__":
    test_isolated_env_covers_sessions_dir()
    test_isolated_env_preserves_creds()
    test_bench_handshake_pty_accepts_env()
    print("bench_acp tests: 3 passed")
