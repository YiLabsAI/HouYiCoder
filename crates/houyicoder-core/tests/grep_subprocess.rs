//! Subprocess lifecycle tests for GrepTool: cancel-on-interrupt and kill-on-drop.
//! Runs on Unix platforms, where mkfifo and nonblocking fifo opens exist.

#![cfg(unix)]

use std::env::temp_dir;
use std::fs::{create_dir_all, remove_dir_all};
use std::io;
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
use tokio::net::unix::pipe::{OpenOptions, Sender};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const PROBE_STEP: Duration = Duration::from_millis(5);
/// Raw error code for ENXIO: a nonblocking fifo writer open with no reader.
const ENXIO: i32 = 6;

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

fn open_fifo_writer(fifo: &Path) -> io::Result<Sender> {
    OpenOptions::new().open_sender(fifo)
}

/// Wait until the grep process has opened the fifo read end and is blocked
/// reading. The open writer is returned and held so the reader never sees EOF.
async fn wait_for_reader(fifo: &Path) -> Sender {
    let started = Instant::now();
    loop {
        match open_fifo_writer(fifo) {
            Ok(sender) => return sender,
            Err(_) if started.elapsed() < PROBE_TIMEOUT => {
                sleep(PROBE_STEP).await;
            }
            Err(err) => panic!("no reader opened {}: {err}", fifo.display()),
        }
    }
}

/// Wait until no process holds the fifo read end. A writer open fails with
/// ENXIO once the last reader closes its descriptor.
async fn wait_for_no_reader(fifo: &Path) {
    let started = Instant::now();
    loop {
        match open_fifo_writer(fifo) {
            Err(err) => {
                assert_eq!(
                    err.raw_os_error(),
                    Some(ENXIO),
                    "probe on {} failed for another reason: {err}",
                    fifo.display()
                );
                return;
            }
            Ok(sender) => {
                drop(sender);
                assert!(
                    started.elapsed() < PROBE_TIMEOUT,
                    "a reader still holds {}",
                    fifo.display()
                );
                sleep(PROBE_STEP).await;
            }
        }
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
    reason = "test scaffolding creating the fifo the grep process blocks on"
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
    let _writer = wait_for_reader(&fifo).await;
    let started = Instant::now();
    token.cancel();
    let res = timeout(PROBE_TIMEOUT, handle).await;
    let elapsed = started.elapsed();
    assert!(
        elapsed < PROBE_TIMEOUT,
        "execute did not resolve promptly after cancel: {elapsed:?}"
    );
    let inner = res.expect("execute did not resolve before the timeout");
    let err = inner
        .expect("execute task panicked")
        .expect_err("expected interrupted error");
    assert!(err.to_string().contains("interrupted"), "{err}");
    wait_for_no_reader(&fifo).await;
    remove_dir_all(&dir).ok();
}

#[expect(
    clippy::disallowed_methods,
    reason = "test scaffolding creating the fifo the grep process blocks on"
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
    let ctx = ToolCtx::new("c1").with_cancel(token);
    let handle = tokio::spawn(async move {
        tool.execute(ctx, json!({"pattern": "match", "path": query_path}))
            .await
    });
    let _writer = wait_for_reader(&fifo).await;
    handle.abort();
    let finished = timeout(PROBE_TIMEOUT, handle)
        .await
        .expect("aborted task did not finish before the timeout");
    match finished {
        Err(err) => assert!(err.is_cancelled(), "expected cancellation: {err}"),
        Ok(_) => panic!("an aborted task must not return a result"),
    }
    wait_for_no_reader(&fifo).await;
    remove_dir_all(&dir).ok();
}
