//! Subprocess lifecycle tests for GrepTool: cancel-on-interrupt and kill-on-drop.
//! Runs on Unix platforms where mkfifo and pgrep exist.

use std::env::temp_dir;
use std::fs::{create_dir_all, remove_dir_all};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio, id};
use std::sync::Arc;
use std::time::{Duration, Instant};

use houyicoder_api::sandbox::SandboxSession;
use houyicoder_api::tool::{Tool, ToolCtx};
use houyicoder_async::PFut;
use houyicoder_context::{ExecConfig, ExecResult, SandboxError};
use houyicoder_core::agent::GrepTool;
use serde_json::json;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

struct StubSession {
    root: PathBuf,
}

impl SandboxSession for StubSession {
    fn exec_with_config(
        &self,
        _command: &str,
        _config: ExecConfig,
    ) -> PFut<'_, Result<ExecResult, SandboxError>> {
        Box::pin(async { Err(SandboxError::Unsupported("test".into())) })
    }

    fn read_file(&self, _path: &str, _max_bytes: usize) -> PFut<'_, Result<Vec<u8>, SandboxError>> {
        Box::pin(async { Err(SandboxError::Unsupported("test".into())) })
    }

    fn write_file(&self, _path: &str, _data: Vec<u8>) -> PFut<'_, Result<(), SandboxError>> {
        Box::pin(async { Err(SandboxError::Unsupported("test".into())) })
    }

    fn list_dir(
        &self,
        _path: &str,
    ) -> PFut<'_, Result<Vec<houyicoder_context::DirEntry>, SandboxError>> {
        Box::pin(async { Err(SandboxError::Unsupported("test".into())) })
    }

    fn path_exists(&self, _path: &str) -> PFut<'_, Result<bool, SandboxError>> {
        Box::pin(async { Ok(false) })
    }

    fn workspace_root(&self) -> Arc<Path> {
        Arc::from(self.root.as_path())
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "test scaffolding probing rg availability"
)]
fn rg_available() -> bool {
    Command::new("rg")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[expect(
    clippy::disallowed_methods,
    reason = "test harness probe checking subprocess termination"
)]
#[tokio::test]
async fn test_grep_cancel_kills_subprocess() {
    if !rg_available() {
        return;
    }
    let dir = temp_dir().join(format!("grep-cancel-{}", id()));
    create_dir_all(&dir).expect("dir");
    let fifo = dir.join("blocker.fifo");
    let mk = Command::new("mkfifo").arg(&fifo).status().expect("mkfifo");
    assert!(mk.success(), "mkfifo failed");
    let fifo_path = fifo.to_string_lossy().into_owned();
    let query_path = fifo_path.clone();
    let session = Arc::new(StubSession { root: dir.clone() });
    let tool = GrepTool::new(session);
    let token = CancellationToken::new();
    let ctx = ToolCtx::new("c1").with_cancel(token.clone());
    let handle = tokio::spawn(async move {
        tool.execute(ctx, json!({"pattern": "match", "path": query_path}))
            .await
    });
    sleep(Duration::from_millis(300)).await;
    let started = Instant::now();
    token.cancel();
    let res = timeout(Duration::from_secs(2), handle).await;
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "execute did not resolve promptly after cancel: {elapsed:?}"
    );
    let inner = res.expect("execute did not resolve within 2s after cancel");
    let err = inner
        .expect("execute task panicked")
        .expect_err("expected interrupted error");
    assert!(err.to_string().contains("interrupted"), "{err}");
    sleep(Duration::from_millis(300)).await;
    let out = Command::new("pgrep")
        .args(["-f", &fifo_path])
        .output()
        .expect("pgrep");
    assert!(
        out.stdout.is_empty(),
        "orphan rg still running for {}: {}",
        fifo.display(),
        String::from_utf8_lossy(&out.stdout)
    );
    remove_dir_all(&dir).ok();
}

#[expect(
    clippy::disallowed_methods,
    reason = "test harness probe checking subprocess termination"
)]
#[tokio::test]
async fn test_grep_drop_kills_subprocess() {
    if !rg_available() {
        return;
    }
    let dir = temp_dir().join(format!("grep-drop-{}", id()));
    create_dir_all(&dir).expect("dir");
    let fifo = dir.join("dropper.fifo");
    let mk = Command::new("mkfifo").arg(&fifo).status().expect("mkfifo");
    assert!(mk.success(), "mkfifo failed");
    let fifo_path = fifo.to_string_lossy().into_owned();
    let query_path = fifo_path.clone();
    let session = Arc::new(StubSession { root: dir.clone() });
    let tool = GrepTool::new(session);
    let token = CancellationToken::new();
    let ctx = ToolCtx::new("c1").with_cancel(token.clone());
    let handle = tokio::spawn(async move {
        tool.execute(ctx, json!({"pattern": "match", "path": query_path}))
            .await
    });

    // Confirm that rg actually spawned and is actively blocking on the FIFO.
    let probe_start = Instant::now();
    let mut spawned = false;
    while probe_start.elapsed() < Duration::from_secs(2) {
        let out = Command::new("pgrep")
            .args(["-f", &fifo_path])
            .output()
            .expect("pgrep");
        if !out.stdout.is_empty() {
            spawned = true;
            break;
        }
        sleep(Duration::from_millis(20)).await;
    }
    assert!(spawned, "rg process did not appear before timeout");

    // Aborting the join handle drops the future mid-execution.
    handle.abort();

    sleep(Duration::from_millis(300)).await;
    let out = Command::new("pgrep")
        .args(["-f", &fifo_path])
        .output()
        .expect("pgrep");
    assert!(
        out.stdout.is_empty(),
        "orphan rg survived future drop for {}: {}",
        fifo.display(),
        String::from_utf8_lossy(&out.stdout)
    );
    remove_dir_all(&dir).ok();
}
