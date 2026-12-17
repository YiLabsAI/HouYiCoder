//! The two ports the registry answers: the tool call that hands a command
//! over, and the frontend that reads and stops the rows.

use super::*;

impl BackgroundTaskControl for BackgroundTasks {
    fn stop(&self, session: SessionId, id: BackgroundTaskId) -> BackgroundTaskStopOutcome {
        self.stop_owned(session, id)
    }

    fn read_output(
        &self,
        session: SessionId,
        id: BackgroundTaskId,
        wait: BackgroundOutputWait,
    ) -> PFut<'_, Option<BackgroundTaskSnapshotView>> {
        Box::pin(async move {
            if self.session != Some(session) {
                return None;
            }
            let (block, timeout) = match wait {
                BackgroundOutputWait::Immediate => (false, Duration::ZERO),
                BackgroundOutputWait::UntilComplete(limit) => (true, limit),
            };
            let deadline = TokioInstant::now() + timeout.min(Duration::from_secs(600));
            loop {
                let notified = self.inner.changed.notified();
                let view = {
                    let table = self.inner.table.lock().expect("background tasks lock");
                    table.tasks.iter().find(|task| task.id == id).map(|record| {
                        BackgroundTaskSnapshotView {
                            id: record.id,
                            status: record.status.clone(),
                            command: record.full_command.clone(),
                            exit_code: record.exit_code,
                            stdout: record.stdout.clone(),
                            stderr: record.stderr.clone(),
                            tail: record.tail.snapshot(),
                            elapsed_ms: elapsed_ms(record),
                        }
                    })
                }?;
                if !block || view.status.is_terminal() || TokioInstant::now() >= deadline {
                    return Some(view);
                }
                tokio::select! {
                    _ = notified => {}
                    _ = sleep_until(deadline) => {}
                }
            }
        })
    }
}

impl BackgroundCommandLauncher for BackgroundTasks {
    fn check_admission(&self, command: &str) -> Result<(), BackgroundRefusal> {
        let table = self.inner.table.lock().expect("background tasks lock");
        judge_launch(&table.tasks, self.max_running, command, true).map(|_| ())
    }

    fn has_active_tasks(&self) -> bool {
        let table = self.inner.table.lock().expect("background tasks lock");
        // A foreground row belongs to a tool call that still holds it, so it
        // is not work this registry owns and must not make the engine think a
        // background task is running.
        table.tasks.iter().any(|task| {
            !task.status.is_terminal() && task.status != BackgroundTaskStatus::Foreground
        })
    }

    fn try_launch(
        &self,
        command: DetachedCommand,
        reject_duplicate: bool,
    ) -> Result<LaunchedTask, (DetachedCommand, BackgroundRefusal)> {
        let mut watchers = self.watchers.lock().expect("background task watchers");
        let outcome = {
            let mut table = self.inner.table.lock().expect("background tasks lock");
            match judge_launch(
                &table.tasks,
                self.max_running,
                &command.command,
                reject_duplicate,
            ) {
                Ok(advisories) => {
                    let id = self.insert_watched(&mut watchers, &mut table, command);
                    Ok((id, advisories))
                }
                Err(refusal) => Err((command, refusal)),
            }
        };
        drop(watchers);
        match outcome {
            Ok((id, advisories)) => Ok(LaunchedTask {
                id,
                duplicate: advisories.duplicate,
                build_lock_sibling: advisories.build_lock_sibling,
            }),
            Err(refused) => Err(refused),
        }
    }

    fn launch(&self, command: DetachedCommand) -> BackgroundTaskId {
        let mut watchers = self.watchers.lock().expect("background task watchers");
        let id = {
            let mut table = self.inner.table.lock().expect("background tasks lock");
            self.insert_watched(&mut watchers, &mut table, command)
        };
        drop(watchers);
        id
    }

    /// Register the row without telling the frontend: a command the tool call
    /// still waits on is not a background task, and the pane reads the list
    /// while it is open. Publishing it would leave the status bar counting a
    /// task that ends with no event the client can use to drop it.
    fn register_foreground(
        &self,
        command: String,
        started_at: Instant,
        tail: CommandTail,
    ) -> Option<ForegroundRowGuard> {
        let detach = CancellationToken::new();
        let cancel = self.inner.shutdown.child_token();
        let id = {
            let mut table = self.inner.table.lock().expect("background tasks lock");
            let id = BackgroundTaskId(table.next_id);
            table.next_id = table.next_id.saturating_add(1);
            table.tasks.push(TaskRecord {
                id,
                command: first_line(&command),
                full_command: bounded_command(&command),
                signature: normalize_command(&command),
                started: started_at,
                ended_at: None,
                status: BackgroundTaskStatus::Foreground,
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
                tail,
                cancel: cancel.clone(),
                detach: Some(detach.clone()),
            });
            id
        };
        let inner = Arc::clone(&self.inner);
        Some(ForegroundRowGuard::new(id, detach, cancel, move || {
            release_row(&inner, id);
        }))
    }

    fn detach_foreground(
        &self,
        id: BackgroundTaskId,
        command: DetachedCommand,
    ) -> Result<BackgroundTaskId, DetachedCommand> {
        let cancel = self.inner.shutdown.child_token();
        let text = command.command.clone();
        let tail = command.tail.clone();
        let completion = command.completion;
        let started_at = command.started_at;
        let mut watchers = self.watchers.lock().expect("background task watchers");
        let moved = {
            let mut table = self.inner.table.lock().expect("background tasks lock");
            promote_foreground(&mut table, id, &text, started_at, &tail, &cancel)
        };
        if !moved {
            drop(watchers);
            return Err(DetachedCommand {
                command: text,
                started_at,
                tail,
                completion,
            });
        }
        self.attach_watcher(
            &mut watchers,
            PendingRun {
                id,
                cancel,
                completion,
                command: text,
                tail,
            },
        );
        drop(watchers);
        Ok(id)
    }

    fn try_launch_foreground(
        &self,
        id: BackgroundTaskId,
        command: DetachedCommand,
    ) -> Result<LaunchedTask, (DetachedCommand, BackgroundRefusal)> {
        let cancel = self.inner.shutdown.child_token();
        let text = command.command.clone();
        let tail = command.tail.clone();
        let completion = command.completion;
        let started_at = command.started_at;
        let mut watchers = self.watchers.lock().expect("background task watchers");
        let outcome = {
            let mut table = self.inner.table.lock().expect("background tasks lock");
            match judge_launch(&table.tasks, self.max_running, &text, false) {
                Ok(advisories)
                    if promote_foreground(&mut table, id, &text, started_at, &tail, &cancel) =>
                {
                    Ok(advisories)
                }
                Ok(_) => Err(BackgroundRefusal::CapacityFull {
                    limit: self.max_running,
                    running: Vec::new(),
                }),
                Err(refusal) => Err(refusal),
            }
        };
        match outcome {
            Ok(advisories) => {
                self.attach_watcher(
                    &mut watchers,
                    PendingRun {
                        id,
                        cancel,
                        completion,
                        command: text,
                        tail,
                    },
                );
                drop(watchers);
                Ok(LaunchedTask {
                    id,
                    duplicate: advisories.duplicate,
                    build_lock_sibling: advisories.build_lock_sibling,
                })
            }
            Err(refusal) => {
                drop(watchers);
                Err((
                    DetachedCommand {
                        command: text,
                        started_at,
                        tail,
                        completion,
                    },
                    refusal,
                ))
            }
        }
    }
}

/// Upgrade an active foreground row in place to Running under its existing id.
/// Returns false when the row already left or was stopped before the move.
fn promote_foreground(
    table: &mut TaskTable,
    id: BackgroundTaskId,
    text: &str,
    started_at: Instant,
    tail: &CommandTail,
    cancel: &CancellationToken,
) -> bool {
    let Some(record) = table.tasks.iter_mut().find(|task| task.id == id) else {
        return false;
    };
    if record.status != BackgroundTaskStatus::Foreground || record.cancel.is_cancelled() {
        return false;
    }
    record.status = BackgroundTaskStatus::Running;
    record.command = first_line(text);
    record.full_command = bounded_command(text);
    record.signature = normalize_command(text);
    record.started = started_at;
    record.tail = tail.clone();
    record.cancel = cancel.clone();
    record.detach = None;
    true
}
