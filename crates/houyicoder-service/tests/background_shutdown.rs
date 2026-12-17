//! A host shutdown ends a running background command's whole process group
//! before returning, so no orphaned sleep survives the session lock release.
#![cfg(unix)]
#![allow(clippy::disallowed_methods)] // test scaffolding spawns a real shell

use houyicoder_api::background::{
    BackgroundCommandLauncher, CommandCompletion, CommandTail, DetachedCommand,
};
use houyicoder_service::composition::background_tasks::BackgroundTasks;
use houyicoder_service::composition::host_lifecycle::HostLifecycle;
use std::env::temp_dir;
use std::fs;
use std::future::pending;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio, id};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::time::sleep;

/// Kills the child's process group on drop, mirroring the guard a real shell
/// run holds so cancellation removes both the shell and its grandchild.
struct SleepGroupGuard {
    pgid: i32,
    child: Child,
    pidfile: PathBuf,
}

fn sh_succeeds(script: &str) -> bool {
    Command::new("sh")
        .args(["-c", script])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

impl Drop for SleepGroupGuard {
    fn drop(&mut self) {
        let _ = sh_succeeds(&format!("kill -KILL -- -{}", self.pgid));
        drop(self.child.kill());
        drop(self.child.wait());
        drop(fs::remove_file(&self.pidfile));
    }
}

/// Best-effort cleanup for a failed mutation check: the runtime may never
/// drop the completion future, so the test kills the group itself.
struct ProcessGroupGuard {
    pgid: i32,
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        let _ = sh_succeeds(&format!("kill -KILL -- -{}", self.pgid));
    }
}

fn alive(pid: i32) -> bool {
    sh_succeeds(&format!("kill -0 -- {pid}"))
}

fn group_alive(pgid: i32) -> bool {
    sh_succeeds(&format!("kill -0 -- -{pgid}"))
}

fn pidfile_path() -> PathBuf {
    temp_dir().join(format!("hy-bg-shutdown-{}.pid", id()))
}

async fn wait_for_grandchild(path: &Path) -> i32 {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let pid = fs::read_to_string(path)
            .ok()
            .and_then(|text| text.trim().parse::<i32>().ok());
        if let Some(pid) = pid {
            return pid;
        }
        assert!(
            Instant::now() < deadline,
            "the background shell never reported its grandchild pid"
        );
        sleep(Duration::from_millis(10)).await;
    }
}

/// A background shell with a grandchild sleep is still running when the host
/// shuts down; begin_shutdown waits for the cancelled run future to drop its
/// guard, so both the shell and the grandchild group are confirmed gone within
/// the half-second horizon and the wait stays inside the budget.
#[tokio::test]
async fn test_shutdown_ends_sleep_tree() {
    let pidfile = pidfile_path();
    drop(fs::remove_file(&pidfile));
    let child = Command::new("sh")
        .arg("-c")
        .arg("sleep 30 & echo $! > \"$1\"; wait")
        .arg("sh")
        .arg(&pidfile)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .expect("spawn the background shell");
    let pgid = i32::try_from(child.id()).expect("child pid fits in i32");
    let group = SleepGroupGuard {
        pgid,
        child,
        pidfile: pidfile.clone(),
    };
    let cleanup = ProcessGroupGuard { pgid };
    let grandchild = wait_for_grandchild(&pidfile).await;
    assert!(alive(pgid), "the shell is running before shutdown");
    assert!(alive(grandchild), "the grandchild sleep is running");

    let mut host = HostLifecycle::new();
    let tasks = Arc::new(BackgroundTasks::new());
    host.track_background_tasks(Arc::clone(&tasks));
    let id = tasks.launch(DetachedCommand {
        command: "sleep 30".into(),
        started_at: Instant::now(),
        tail: CommandTail::new(),
        completion: Box::pin(async move {
            let _hold = group;
            pending::<CommandCompletion>().await
        }),
    });

    let start = Instant::now();
    let report = host.begin_shutdown().await;
    let shutdown_elapsed = start.elapsed();
    assert_eq!(report.panic_count(), 0, "the host tasks stopped cleanly");
    let detail = tasks.detail(id).expect("the task record stays");
    assert!(
        detail.status.is_terminal(),
        "shutdown returned before the completion watcher finished: {:?}",
        detail.status
    );

    let deadline = start + Duration::from_millis(500);
    while alive(pgid) || alive(grandchild) || group_alive(pgid) {
        assert!(
            Instant::now() < deadline,
            "shutdown left the background process group alive"
        );
        sleep(Duration::from_millis(10)).await;
    }
    let total = start.elapsed();
    drop(cleanup);
    assert!(
        shutdown_elapsed < Duration::from_millis(500),
        "shutdown waited {shutdown_elapsed:?} for the background task"
    );
    assert!(
        total < Duration::from_millis(500),
        "shutdown plus process group check took {total:?}"
    );
}
