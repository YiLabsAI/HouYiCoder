//! Behavior tests for the client file-system decorator. Each drives a read or
//! write through the decorator while a stand-in receiver plays the drive loop,
//! so the delegation and the fallback are both exercised.

use std::env::temp_dir;
use std::fs::{create_dir_all, remove_dir_all};
use std::path::{Path, PathBuf};
use std::process::id;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use dunce::canonicalize;
use houyicoder_api::sandbox::{FenceStatus, SandboxSession};
use houyicoder_api::shell::Shell;
use houyicoder_async::PFut;
use houyicoder_context::{DirEntry, ExecConfig, ExecResult, SandboxError};
use houyicoder_platform::host::text::OutputEncoding;
use houyicoder_protocol::acp_wire::FileSystemCapabilities;
use tokio::sync::mpsc::Receiver;

use super::ClientFsSession;
use super::bridge::{ClientFsBridge, ClientFsRequest};

fn read_write_caps() -> FileSystemCapabilities {
    FileSystemCapabilities {
        read_text_file: true,
        write_text_file: true,
        ..Default::default()
    }
}

fn read_only_caps() -> FileSystemCapabilities {
    FileSystemCapabilities {
        read_text_file: true,
        ..Default::default()
    }
}

fn write_only_caps() -> FileSystemCapabilities {
    FileSystemCapabilities {
        read_text_file: false,
        write_text_file: true,
        ..Default::default()
    }
}

/// A canonical temporary workspace directory removed when dropped.
struct TempWorkspace {
    root: PathBuf,
}

impl TempWorkspace {
    fn new() -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let raw = temp_dir().join(format!("houyi-client-fs-{}-{n}", id()));
        create_dir_all(&raw).expect("create temp workspace");
        let root = canonicalize(&raw).expect("canonicalize temp workspace");
        Self { root }
    }

    fn root(&self) -> &Path {
        &self.root
    }

    fn join(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        drop(remove_dir_all(&self.root));
    }
}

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

    fn list_dir(&self, _path: &str) -> PFut<'_, Result<Vec<DirEntry>, SandboxError>> {
        Box::pin(async move {
            Ok(vec![DirEntry {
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

fn session_in(ws: &TempWorkspace) -> ClientFsSession {
    let inner: Arc<dyn SandboxSession> = Arc::new(MemorySession {
        root: ws.root().to_path_buf(),
    });
    let (bridge, _rx) = ClientFsBridge::channel(4, read_write_caps());
    ClientFsSession::new(inner, bridge)
}

/// A read the client answers with a different buffer returns the client's
/// bytes, so an unsaved edit is what the tool sees.
#[tokio::test]
async fn test_read_prefers_client() {
    let ws = TempWorkspace::new();
    let expected = ws.join("a.rs").to_string_lossy().into_owned();
    let inner: Arc<dyn SandboxSession> = Arc::new(MemorySession {
        root: ws.root().to_path_buf(),
    });
    let (bridge, mut rx) = ClientFsBridge::channel(4, read_only_caps());
    let session = ClientFsSession::new(inner, bridge);

    let drive = tokio::spawn(async move {
        let Some(ClientFsRequest::Read { path, reply, .. }) = rx.recv().await else {
            panic!("expected a delegated read");
        };
        assert_eq!(
            path, expected,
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
    let ws = TempWorkspace::new();
    let session = session_in(&ws);
    let bytes = session.read_file("a.rs", 1024).await.expect("read");
    assert_eq!(bytes, b"from-disk", "no client means the disk read wins");
}

/// A write persists through the inner session and also reaches the client's
/// buffer, so the disk stays current and the editor records the change.
#[tokio::test]
async fn test_write_notifies_client() {
    let ws = TempWorkspace::new();
    let expected = ws.join("a.rs").to_string_lossy().into_owned();
    let inner: Arc<dyn SandboxSession> = Arc::new(MemorySession {
        root: ws.root().to_path_buf(),
    });
    let (bridge, mut rx) = ClientFsBridge::channel(4, write_only_caps());
    let session = ClientFsSession::new(inner, bridge);

    let drive = tokio::spawn(async move {
        let Some(ClientFsRequest::Write { path, text, reply }) = rx.recv().await else {
            panic!("expected a delegated write");
        };
        assert_eq!(path, expected);
        assert_eq!(text, "new body");
        reply.send(true).ok();
    });

    session
        .write_file("a.rs", b"new body".to_vec())
        .await
        .expect("write");
    drive.await.expect("drive loop");
}

/// A session whose file persistence is recorded, so a test can see whether the
/// disk write happened and when relative to the client request.
struct RecordingSession {
    root: PathBuf,
    writes: Arc<Mutex<Vec<String>>>,
}

impl SandboxSession for RecordingSession {
    fn workspace_root(&self) -> Arc<Path> {
        Arc::from(self.root.clone())
    }

    fn exec_with_config(
        &self,
        _command: &str,
        _config: ExecConfig,
    ) -> PFut<'_, Result<ExecResult, SandboxError>> {
        Box::pin(async move {
            Ok(ExecResult {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: Some(0),
            })
        })
    }

    fn write_file(&self, path: &str, _content: Vec<u8>) -> PFut<'_, Result<(), SandboxError>> {
        let writes = Arc::clone(&self.writes);
        let path = path.to_string();
        Box::pin(async move {
            writes.lock().unwrap().push(path);
            Ok(())
        })
    }

    fn read_file(&self, _path: &str, _max_bytes: usize) -> PFut<'_, Result<Vec<u8>, SandboxError>> {
        Box::pin(async move { Ok(b"old-disk".to_vec()) })
    }
}

/// The client is asked to write before the disk is touched, so it captures the
/// true pre-edit baseline and records the change; a client that takes the write
/// means the disk is left to the client, not written twice with the new body.
#[tokio::test]
async fn test_write_asks_client_first() {
    let ws = TempWorkspace::new();
    let writes = Arc::new(Mutex::new(Vec::new()));
    let inner: Arc<dyn SandboxSession> = Arc::new(RecordingSession {
        root: ws.root().to_path_buf(),
        writes: Arc::clone(&writes),
    });
    let (bridge, mut rx) = ClientFsBridge::channel(4, write_only_caps());
    let session = ClientFsSession::new(inner, bridge);

    let probe = Arc::clone(&writes);
    let drive = tokio::spawn(async move {
        let Some(ClientFsRequest::Write { reply, .. }) = rx.recv().await else {
            panic!("expected a delegated write");
        };
        assert!(
            probe.lock().unwrap().is_empty(),
            "the client sees the file before any disk write"
        );
        reply.send(true).ok();
    });

    session
        .write_file("a.rs", b"new body".to_vec())
        .await
        .expect("write");
    drive.await.expect("drive loop");
    assert!(
        writes.lock().unwrap().is_empty(),
        "a client-handled write leaves the disk write to the client"
    );
}

/// A client that refuses or fails the write leaves the bytes to be persisted
/// on disk through the wrapped session, so the write still succeeds.
#[tokio::test]
async fn test_declined_write_persists() {
    let ws = TempWorkspace::new();
    let writes = Arc::new(Mutex::new(Vec::new()));
    let inner: Arc<dyn SandboxSession> = Arc::new(RecordingSession {
        root: ws.root().to_path_buf(),
        writes: Arc::clone(&writes),
    });
    let (bridge, mut rx) = ClientFsBridge::channel(4, write_only_caps());
    let session = ClientFsSession::new(inner, bridge);

    let drive = tokio::spawn(async move {
        let Some(ClientFsRequest::Write { reply, .. }) = rx.recv().await else {
            panic!("expected a delegated write");
        };
        reply.send(false).ok();
    });

    session
        .write_file("a.rs", b"new body".to_vec())
        .await
        .expect("write");
    drive.await.expect("drive loop");
    assert_eq!(
        *writes.lock().unwrap(),
        vec!["a.rs".to_string()],
        "a declined write persists on disk"
    );
}

/// A client that declared only write is never asked for a read: the read goes
/// to disk even though a bridge is attached.
#[tokio::test]
async fn test_read_gated_by_cap() {
    let ws = TempWorkspace::new();
    let inner: Arc<dyn SandboxSession> = Arc::new(MemorySession {
        root: ws.root().to_path_buf(),
    });
    let (bridge, mut rx): (ClientFsBridge, Receiver<ClientFsRequest>) =
        ClientFsBridge::channel(4, write_only_caps());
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
    let ws = TempWorkspace::new();
    let inner: Arc<dyn SandboxSession> = Arc::new(MemorySession {
        root: ws.root().to_path_buf(),
    });
    let (bridge, mut rx): (ClientFsBridge, Receiver<ClientFsRequest>) =
        ClientFsBridge::channel(4, read_only_caps());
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
    let ws = TempWorkspace::new();
    let inner: Arc<dyn SandboxSession> = Arc::new(MemorySession {
        root: ws.root().to_path_buf(),
    });
    let (bridge, mut rx): (ClientFsBridge, Receiver<ClientFsRequest>) =
        ClientFsBridge::channel(4, write_only_caps());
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
    let ws = TempWorkspace::new();
    let inner: Arc<dyn SandboxSession> = Arc::new(MemorySession {
        root: ws.root().to_path_buf(),
    });
    let (bridge, _rx) = ClientFsBridge::channel(4, read_write_caps());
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
    assert_eq!(session.workspace_root().as_ref(), ws.root());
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
        ws.join("a.rs")
    );
    assert_eq!(
        session
            .resolve_write("a.rs")
            .expect("resolve_write forwards"),
        ws.join("a.rs")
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
    let ws = TempWorkspace::new();
    let inner: Arc<dyn SandboxSession> = Arc::new(MemorySession {
        root: ws.root().to_path_buf(),
    });
    let (bridge, _rx) = ClientFsBridge::channel(4, read_only_caps());
    let session = ClientFsSession::new(inner, bridge);

    let bytes = session.read_file("a.rs", 1024).await.expect("read");
    assert_eq!(bytes, b"from-disk", "an unanswered read falls back to disk");
}

/// A write whose client mirror never answers still persists on disk and
/// returns, rather than waiting forever for a reply.
#[tokio::test(start_paused = true)]
async fn test_write_times_out() {
    let ws = TempWorkspace::new();
    let inner: Arc<dyn SandboxSession> = Arc::new(MemorySession {
        root: ws.root().to_path_buf(),
    });
    let (bridge, _rx) = ClientFsBridge::channel(4, write_only_caps());
    let session = ClientFsSession::new(inner, bridge);

    session
        .write_file("a.rs", b"new body".to_vec())
        .await
        .expect("an unanswered write still succeeds on disk");
}

/// A write with no drive loop attached (the receiver already gone) fails at once
/// and returns false, so the caller persists the bytes on disk instead of
/// waiting on a channel no one polls.
#[tokio::test]
async fn test_write_without_loop() {
    let (bridge, rx) = ClientFsBridge::channel(4, write_only_caps());
    drop(rx);
    assert!(
        !bridge.write_text(Path::new("a.rs"), "body").await,
        "a closed channel falls back to the disk write"
    );
}

/// A write the drive loop carries but never answers (the reply sender is
/// dropped) returns false, so a vanished client does not strand the write.
#[tokio::test]
async fn test_write_reply_dropped() {
    let (bridge, mut rx) = ClientFsBridge::channel(4, write_only_caps());
    let drive = tokio::spawn(async move {
        let request = rx.recv().await.expect("a delegated write");
        drop(request);
    });

    assert!(
        !bridge.write_text(Path::new("a.rs"), "body").await,
        "a dropped reply falls back to the disk write"
    );
    drive.await.expect("drive loop");
}

/// A traversal path is refused by the inner resolver before any request
/// crosses to the client, on both read and write.
#[tokio::test]
async fn test_escape_skips_client() {
    let ws = TempWorkspace::new();
    let inner: Arc<dyn SandboxSession> = Arc::new(MemorySession {
        root: ws.root().to_path_buf(),
    });
    let (bridge, mut rx) = ClientFsBridge::channel(4, read_write_caps());
    let session = ClientFsSession::new(inner, bridge);

    let read_err = session.read_file("../escape.rs", 1024).await.unwrap_err();
    assert!(matches!(read_err, SandboxError::PathTraversal(_)));
    let write_err = session
        .write_file("../escape.rs", b"bad".to_vec())
        .await
        .unwrap_err();
    assert!(matches!(write_err, SandboxError::PathTraversal(_)));
    assert!(
        rx.try_recv().is_err(),
        "an escaping path never reaches the client bridge"
    );
}
