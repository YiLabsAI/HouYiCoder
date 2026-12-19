//! Tests for the command-family classifier.

use super::*;

#[test]
fn test_verification_commands_classify() {
    for command in [
        "cargo test --workspace",
        "cargo check -p core",
        "cargo clippy --all-targets",
        "cargo build --bin houyi",
        "cargo bench",
        "make verify",
        "pytest -q",
        "npm test",
        "pnpm run build",
        "yarn lint",
        "go test ./...",
        "python3 scripts/run_tests.py",
        "python -m pytest -q",
        "cd /work && cargo test",
        "export RUST_LOG=debug; make check",
        "env RUST_LOG=debug cargo test",
        "env -u HOME FOO=1 cargo build",
        "/usr/local/bin/cargo test",
    ] {
        assert_eq!(
            command_family(command),
            Some(CommandFamily::Verification),
            "{command}"
        );
    }
}

#[test]
fn test_retrieval_commands_classify() {
    for command in [
        "sed -n '1,80p' file.rs",
        "grep -rn pattern src",
        "rg pattern",
        "cat Cargo.toml",
        "git log --oneline -20",
        "git diff HEAD~1",
        "git -C /work show HEAD",
        "cd /work && git diff",
        "env PAGER=cat git show HEAD",
    ] {
        assert_eq!(
            command_family(command),
            Some(CommandFamily::Retrieval),
            "{command}"
        );
    }
}

#[test]
fn test_other_commands_refused() {
    for command in [
        "cargo run",
        "ls -la",
        "git status",
        "git commit -m x",
        "python3 -c 'print(1)'",
        "python3 scripts/migrate.py",
        "echo hi",
        "sed -i 's/a/b/' file",
        "sed -n '1p;q' file",
        "cargo test | grep FAILED",
        "cat file | grep x",
        "cd /work || cargo test",
        "cargo test &",
        "env RUST_LOG=debug",
        "cd /work && cargo test && git diff",
        "cargo test 'unbalanced",
    ] {
        assert_eq!(command_family(command), None, "{command}");
    }
}
