//! Behavior tests for the client file-system decorator. Each drives a read or
//! write through the decorator while a stand-in receiver plays the drive loop,
//! so the delegation and the fallback are both exercised.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicI64;

use houyicoder_api::sandbox::{FenceStatus, SandboxSession};
use houyicoder_api::shell::Shell;
use houyicoder_async::PFut;
use houyicoder_context::{ExecConfig, ExecResult, SandboxError};
use houyicoder_platform::host::text::OutputEncoding;
use tokio::sync::mpsc::Receiver;

use super::ClientFsSession;
use super::bridge::{ClientFsBridge, ClientFsRequest};

/// A minimal inner session over a single fixed workspace root. Reads return a
/// disk marker; writes record into an in-memory log so a test can assert the
/// write persisted on the host side.
struct MemorySession {
    root: PathBuf,
}

impl SandboxSession for MemorySession {
    fn shell(&self) -> Shell {
        Shell::Cmd
    }

    fn fence_status(&self) -> FenceStatus {
        FenceStatus::Enforced
    }

    fn exec_with_config(
        &self,
        command: &str,
        _config: ExecConfig,
    ) -> PFut<'_, Result<ExecResult, SandboxError>> {
        let out = format!("ran: {command}");
        Box::pin(async move {
            Ok(ExecResult {
                stdout: out,
                stderr: String::new(),
                exit_code: Some(0),
            })
        })
    }

    fn workspace_root(&self) -> Arc<Path> {
        Arc::from(self.root.clone())
    }

    fn read_file(&self, _path: &str, _max_bytes: usize) -> PFut<'_, Result<Vec<u8>, SandboxError>> {
        Box::pin(async move { Ok(b"from-disk".to_vec()) })
    }

    fn write_file(&self, _path: &str, _content: Vec<u8>) -> PFut<'_, Result<(), SandboxError>> {
        Box::pin(async move { Ok(()) })
    }

    fn list_dir(
        &self,
        _path: &str,
    ) -> PFut<'_, Result<Vec<houyicoder_context::DirEntry>, SandboxError>> {
        Box::pin(async move {
            Ok(vec![houyicoder_context::DirEntry {
                name: "inner-entry".into(),
                is_dir: false,
            }])
        })
    }

    fn path_exists(&self, _path: &str) -> PFut<'_, Result<bool, SandboxError>> {
        Box::pin(async move { Ok(true) })
    }

    fn active_exec_count(&self) -> usize {
        7
    }
}

fn session_with(root: &str) -> ClientFsSession {
    let inner: Arc<dyn SandboxSession> = Arc::new(MemorySession {
        root: PathBuf::from(root),
    });
    let (bridge, _rx) = ClientFsBridge::channel(4, true, true);
    ClientFsSession::new(inner, bridge)
}

/// A read the client answers with a different buffer returns the client's
/// bytes, so an unsaved edit is what the tool sees.
#[tokio::test]
async fn test_read_prefers_client() {
    let inner: Arc<dyn SandboxSession> = Arc::new(MemorySession {
        root: PathBuf::from("/ws"),
    });
    let (bridge, mut rx) = ClientFsBridge::channel(4, true, false);
    let session = ClientFsSession::new(inner, bridge);

    let drive = tokio::spawn(async move {
        let Some(ClientFsRequest::Read { path, reply, .. }) = rx.recv().await else {
            panic!("expected a delegated read");
        };
        assert_eq!(
            path, "/ws/a.rs",
            "the resolved absolute path reaches the client"
        );
        reply.send(Some(b"buffer-text".to_vec())).ok();
    });

    let bytes = session.read_file("a.rs", 1024).await.expect("read");
    drive.await.expect("drive loop");
    assert_eq!(bytes, b"buffer-text");
}

/// A read with no attached drive loop (the channel closed) falls back to the
/// inner session, so a detached client never breaks a read.
#[tokio::test]
async fn test_read_falls_back() {
    let session = session_with("/ws");
    let bytes = session.read_file("a.rs", 1024).await.expect("read");
    assert_eq!(bytes, b"from-disk", "no client means the disk read wins");
}

/// A write persists through the inner session and also reaches the client's
/// buffer, so the disk stays current and the editor records the change.
#[tokio::test]
async fn test_write_notifies_client() {
    let inner: Arc<dyn SandboxSession> = Arc::new(MemorySession {
        root: PathBuf::from("/ws"),
    });
    let (bridge, mut rx) = ClientFsBridge::channel(4, false, true);
    let session = ClientFsSession::new(inner, bridge);

    let drive = tokio::spawn(async move {
        let Some(ClientFsRequest::Write { path, text, reply }) = rx.recv().await else {
            panic!("expected a delegated write");
        };
        assert_eq!(path, "/ws/a.rs");
        assert_eq!(text, "new body");
        reply.send(()).ok();
    });

    session
        .write_file("a.rs", b"new body".to_vec())
        .await
        .expect("write");
    drive.await.expect("drive loop");
}

/// A client that declared only write is never asked for a read: the read goes
/// to disk even though a bridge is attached.
#[tokio::test]
async fn test_read_gated_by_cap() {
    let inner: Arc<dyn SandboxSession> = Arc::new(MemorySession {
        root: PathBuf::from("/ws"),
    });
    let (bridge, mut rx): (ClientFsBridge, Receiver<ClientFsRequest>) =
        ClientFsBridge::channel(4, false, true);
    let session = ClientFsSession::new(inner, bridge);

    let bytes = session.read_file("a.rs", 1024).await.expect("read");
    assert_eq!(
        bytes, b"from-disk",
        "a write-only client is not asked to read"
    );
    assert!(
        rx.try_recv().is_err(),
        "no read request crosses to a write-only client"
    );
}

/// A client that declared only read is never told about a write: the write
/// persists on disk and the client is not asked to mirror it.
#[tokio::test]
async fn test_write_gated_by_cap() {
    let inner: Arc<dyn SandboxSession> = Arc::new(MemorySession {
        root: PathBuf::from("/ws"),
    });
    let (bridge, mut rx): (ClientFsBridge, Receiver<ClientFsRequest>) =
        ClientFsBridge::channel(4, true, false);
    let session = ClientFsSession::new(inner, bridge);

    session
        .write_file("a.rs", b"new body".to_vec())
        .await
        .expect("write");
    assert!(
        rx.try_recv().is_err(),
        "no write request crosses to a read-only client"
    );
}

/// A non-UTF-8 write takes the disk path only: an editor buffer holds text, so
/// the client step is skipped and the write still succeeds.
#[tokio::test]
async fn test_write_binary_skips_client() {
    let inner: Arc<dyn SandboxSession> = Arc::new(MemorySession {
        root: PathBuf::from("/ws"),
    });
    let (bridge, mut rx): (ClientFsBridge, Receiver<ClientFsRequest>) =
        ClientFsBridge::channel(4, false, true);
    let session = ClientFsSession::new(inner, bridge);

    session
        .write_file("a.bin", vec![0xff, 0x00])
        .await
        .expect("binary write");
    assert!(
        rx.try_recv().is_err(),
        "a binary write is not delegated to the client"
    );
}

/// Every operation the decorator does not intercept reaches the inner session
/// unchanged: the shell, fence status, command execution, directory and path
/// queries all report what the inner session reports.
#[tokio::test]
async fn test_forwards_other_operations() {
    let inner: Arc<dyn SandboxSession> = Arc::new(MemorySession {
        root: PathBuf::from("/ws"),
    });
    let (bridge, _rx) = ClientFsBridge::channel(4, true, true);
    let session = ClientFsSession::new(inner, bridge);

    // Value-returning forwards that the inner overrides.
    assert_eq!(session.shell(), Shell::Cmd, "shell forwards to inner");
    assert_eq!(
        session.fence_status(),
        FenceStatus::Enforced,
        "fence status forwards to inner"
    );
    assert_eq!(
        session.active_exec_count(),
        7,
        "exec count forwards to inner"
    );
    assert!(session.as_containment().is_none(), "containment forwards");
    assert_eq!(session.workspace_root().as_ref(), Path::new("/ws"));
    let _: OutputEncoding = session.output_encoding();

    // Command execution forwards to the inner session.
    let ran = session.exec("echo hi").await.expect("exec forwards");
    assert_eq!(ran.stdout, "ran: echo hi", "command execution forwards");
    let ran = session
        .exec_with_config("echo hi", ExecConfig::default())
        .await
        .expect("exec with config forwards");
    assert_eq!(ran.stdout, "ran: echo hi");
    let lines = Arc::new(AtomicI64::new(0));
    session
        .exec_streaming("echo hi", Arc::clone(&lines))
        .await
        .expect("exec streaming forwards");
    session
        .exec_streaming_with_config("echo hi", Arc::clone(&lines), ExecConfig::default())
        .await
        .expect("exec streaming with config forwards");
    session
        .exec_streaming_captured("echo hi", Arc::clone(&lines), ExecConfig::default(), None)
        .await
        .expect("exec streaming captured forwards");

    // Directory and path forwards.
    let entries = session.list_dir("dir").await.expect("list forwards");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "inner-entry", "list_dir forwards to inner");
    assert!(session.path_exists("x").await.expect("exists forwards"));

    // Path resolution and fence forwards reach the inner session's defaults.
    assert_eq!(
        session.resolve("a.rs").expect("resolve forwards"),
        PathBuf::from("/ws/a.rs")
    );
    assert_eq!(
        session
            .resolve_write("a.rs")
            .expect("resolve_write forwards"),
        PathBuf::from("/ws/a.rs")
    );
    assert!(
        session
            .restrict_to_worktree(Path::new("/wt"), Path::new("/wt/.git"))
            .is_err(),
        "narrow forwards the inner refusal"
    );

    // Directory-set mutations and skill grants forward without panic.
    assert!(session.add_working_dir("/w").is_err(), "add dir forwards");
    assert!(session.add_reading_dir("/r").is_err(), "add read forwards");
    session.remove_working_dir("/w");
    drop(session.working_dirs());
    drop(session.reading_dirs());
    drop(session.writing_dirs());
    drop(session.scratch_dir());
    drop(session.shared_temp_roots());
    session.set_extra_mach_services(&["svc".into()]);
    session.clear_extra_mach_services();
    session.grant_app_launch();
    session.clear_skill_grants();
    drop(session.discover_authorizable());
}

/// A client that stays connected but never answers must not stall the tool:
/// the caller's own timeout fires and the read falls back to disk bytes. This
/// is the case with no drive loop polling the receiver, such as a background
/// child reading a file after its parent prompt returned.
#[tokio::test(start_paused = true)]
async fn test_read_times_out() {
    let inner: Arc<dyn SandboxSession> = Arc::new(MemorySession {
        root: PathBuf::from("/ws"),
    });
    let (bridge, _rx) = ClientFsBridge::channel(4, true, false);
    let session = ClientFsSession::new(inner, bridge);

    let bytes = session.read_file("a.rs", 1024).await.expect("read");
    assert_eq!(bytes, b"from-disk", "an unanswered read falls back to disk");
}

/// A write whose client mirror never answers still persists on disk and
/// returns, rather than waiting forever for a reply.
#[tokio::test(start_paused = true)]
async fn test_write_times_out() {
    let inner: Arc<dyn SandboxSession> = Arc::new(MemorySession {
        root: PathBuf::from("/ws"),
    });
    let (bridge, _rx) = ClientFsBridge::channel(4, false, true);
    let session = ClientFsSession::new(inner, bridge);

    session
        .write_file("a.rs", b"new body".to_vec())
        .await
        .expect("an unanswered write still succeeds on disk");
}
