//! The boundary a long-running command crosses when it outlives its tool call.
//!
//! A tool call answers its model turn, so a command still running when the
//! foreground budget runs out has nowhere left to report. This module holds
//! the contract between the two sides: the tail a running command keeps for
//! display, the bounded answer a finished run produces, and the port a host
//! implements to take ownership of a run the foreground gives up.

use std::collections::VecDeque;
use std::fmt;
use std::mem::take;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use houyicoder_async::{CancellationToken, PFut};
use houyicoder_context::SessionId;
use houyicoder_platform::host::text::{OutputEncoding, StreamDecoder};
use houyicoder_protocol::capture_record::CaptureStopReason;
use houyicoder_protocol::frontend::BackgroundTaskId;
use houyicoder_protocol::frontend::tasks::BackgroundTaskStatus;
use serde_json::Value;
use std::time::Duration;

use crate::capture::{CaptureStop, CaptureVerdict, CapturedStream, RawOutputReceiver};

/// Default maximum active background commands one session runs concurrently.
pub const MAX_RUNNING_BACKGROUND_TASKS: usize = 8;

/// Maximum combined raw output bytes a command without a dedicated capture
/// store may emit before being stopped.
pub const MAX_BACKGROUND_OUTPUT_BYTES: u64 = 64 * 1024 * 1024;

/// Output lines the tail keeps: enough for a reader to see progress, few
/// enough that the preview never outweighs the transcript row it sits under.
const TAIL_LINES: usize = 5;

/// Characters kept from one tail line. A build tool that writes a single very
/// long line (a compiler error with a full path and source quote) must not
/// push the other lines out of the window.
const TAIL_LINE_CHARS: usize = 200;

/// Characters buffered for a line no newline has ended yet. A command that
/// writes without newlines still yields tail lines rather than an unbounded
/// buffer.
const TAIL_PARTIAL_CHARS: usize = 4096;

#[derive(Default)]
struct TailState {
    lines: VecDeque<String>,
    partial: String,
    /// Characters in partial, carried as it grows. Counting the whole string
    /// per character would make a long line cost its own length squared.
    partial_chars: usize,
    /// Independent decoders keep a partial code unit on one stream from being
    /// completed by bytes arriving on the other.
    stdout: StreamDecoder,
    stderr: StreamDecoder,
}

/// A bounded window over the most recent lines a command printed.
///
/// The tail serves the running row and is not a record: it keeps the
/// last few lines, each shortened, and a reader that arrives late sees only
/// that window. Everything a command printed that matters is in the capture,
/// not here.
#[derive(Clone, Default)]
pub struct CommandTail {
    state: Arc<Mutex<TailState>>,
}

impl CommandTail {
    /// An empty tail.
    pub fn new() -> Self {
        Self::default()
    }

    /// A tail whose two output streams use the declared encoding.
    #[must_use]
    pub fn with_encoding(encoding: OutputEncoding) -> Self {
        Self {
            state: Arc::new(Mutex::new(TailState {
                stdout: StreamDecoder::new(encoding),
                stderr: StreamDecoder::new(encoding),
                ..TailState::default()
            })),
        }
    }

    /// Add one UTF-8 chunk of standard output.
    pub fn push_bytes(&self, bytes: &[u8]) {
        self.push_encoded(CapturedStream::Stdout, bytes);
    }

    /// Add one chunk from the named stream. Lines are split across chunk
    /// boundaries, and each stream's decoder retains incomplete code units
    /// until the rest arrives.
    pub fn push_encoded(&self, stream: CapturedStream, bytes: &[u8]) {
        let mut state = self.state.lock().expect("command tail lock");
        let decoder = match stream {
            CapturedStream::Stdout => &mut state.stdout,
            CapturedStream::Stderr => &mut state.stderr,
        };
        let text = decoder.push(bytes);
        Self::push_text(&mut state, &text);
    }

    fn push_text(state: &mut TailState, text: &str) {
        for ch in text.chars() {
            match ch {
                '\n' => {
                    let line = take(&mut state.partial);
                    state.partial_chars = 0;
                    Self::push_line(state, line);
                }
                // A carriage return redraws the line it returns to. Dropping
                // it keeps a progress bar from becoming a stream of fragments.
                '\r' => {}
                ch => {
                    state.partial.push(ch);
                    state.partial_chars += 1;
                    if state.partial_chars >= TAIL_PARTIAL_CHARS {
                        let line = take(&mut state.partial);
                        state.partial_chars = 0;
                        Self::push_line(state, line);
                    }
                }
            }
        }
    }

    fn push_line(state: &mut TailState, line: String) {
        let line: String = if line.chars().count() > TAIL_LINE_CHARS {
            line.chars().take(TAIL_LINE_CHARS).collect()
        } else {
            line
        };
        state.lines.push_back(line);
        while state.lines.len() > TAIL_LINES {
            state.lines.pop_front();
        }
    }

    /// Flush each decoder's buffered trailing unit into the window.
    ///
    /// The last chunk of a stream can cut a character in half: UTF-8 keeps
    /// the leading bytes, UTF-16 keeps an odd byte or an unpaired high surrogate.
    /// At end of stream those bytes never gain a partner, so they are decoded
    /// once here and the window ends with the character the command printed
    /// rather than dropping it.
    pub fn finish(&self) {
        let mut state = self.state.lock().expect("command tail lock");
        let stdout = state.stdout.finish();
        let stderr = state.stderr.finish();
        Self::push_text(&mut state, &stdout);
        Self::push_text(&mut state, &stderr);
    }

    /// The lines the window holds right now, oldest first, including a line
    /// no newline has ended yet. A partial line is shortened to the same cap
    /// as a finished one, so a snapshot never carries a line longer than the
    /// row that shows it.
    pub fn snapshot(&self) -> Vec<String> {
        let state = self.state.lock().expect("command tail lock");
        let mut lines: Vec<String> = state.lines.iter().cloned().collect();
        if !state.partial.is_empty() {
            let partial = if state.partial.chars().count() > TAIL_LINE_CHARS {
                state.partial.chars().take(TAIL_LINE_CHARS).collect()
            } else {
                state.partial.clone()
            };
            lines.push(partial);
        }
        if lines.len() > TAIL_LINES {
            lines.drain(..lines.len() - TAIL_LINES);
        }
        lines
    }
}

#[derive(Default)]
struct ReceiverByteState {
    stdout_bytes: u64,
    stderr_bytes: u64,
    stop: Option<CaptureStop>,
}

/// A raw-output receiver that feeds a tail and passes every chunk on to the
/// capture, enforcing a fallback byte ceiling when no capture store is present.
pub struct TailingReceiver {
    tail: CommandTail,
    capture: Option<Arc<dyn RawOutputReceiver>>,
    max_bytes: u64,
    bytes: Mutex<ReceiverByteState>,
}

impl TailingReceiver {
    /// Wrap the capture receiver, if the host supplied one.
    pub fn new(tail: CommandTail, capture: Option<Arc<dyn RawOutputReceiver>>) -> Self {
        Self::with_byte_limit(tail, capture, MAX_BACKGROUND_OUTPUT_BYTES)
    }

    /// Wrap the capture receiver with an explicit fallback byte limit used
    /// when no capture store is attached.
    #[must_use]
    pub fn with_byte_limit(
        tail: CommandTail,
        capture: Option<Arc<dyn RawOutputReceiver>>,
        max_bytes: u64,
    ) -> Self {
        Self {
            tail,
            capture,
            max_bytes,
            bytes: Mutex::new(ReceiverByteState::default()),
        }
    }

    /// The byte-limit stop triggered by this receiver when no capture store
    /// handled the stream.
    pub fn fallback_stop(&self) -> Option<CaptureStop> {
        self.bytes.lock().expect("receiver byte lock").stop.clone()
    }
}

impl RawOutputReceiver for TailingReceiver {
    fn receive(&self, stream: CapturedStream, bytes: &[u8]) -> CaptureVerdict {
        self.tail.push_encoded(stream, bytes);
        if let Some(capture) = &self.capture {
            return capture.receive(stream, bytes);
        }
        let mut state = self.bytes.lock().expect("receiver byte lock");
        if let Some(stop) = &state.stop {
            return CaptureVerdict::Stop(stop.clone());
        }
        let len = bytes.len() as u64;
        match stream {
            CapturedStream::Stdout => state.stdout_bytes = state.stdout_bytes.saturating_add(len),
            CapturedStream::Stderr => state.stderr_bytes = state.stderr_bytes.saturating_add(len),
        }
        if state.stdout_bytes.saturating_add(state.stderr_bytes) > self.max_bytes {
            let stop = CaptureStop {
                reason: CaptureStopReason::ByteBudget,
                stdout_bytes: state.stdout_bytes,
                stderr_bytes: state.stderr_bytes,
            };
            state.stop = Some(stop.clone());
            return CaptureVerdict::Stop(stop);
        }
        CaptureVerdict::Continue
    }

    fn end_of_stream(&self) {
        self.tail.finish();
        if let Some(capture) = &self.capture {
            capture.end_of_stream();
        }
    }
}

/// What a finished command produced, reduced to what the call's readers need.
///
/// The foreground answer and the notification a detached run produces are
/// built from this same value, so a command that ends inside the budget and
/// one that ends after the background move cannot report different endings for
/// the same exit status.
pub struct CommandCompletion {
    /// The process exit status. None when the command was stopped before it
    /// ended, or when a signal ended it.
    pub exit_code: Option<i32>,
    /// Standard output, bounded the way a tool result is.
    pub stdout: String,
    /// Standard error, bounded the way a tool result is, with the call's own
    /// notices folded in.
    pub stderr: String,
    /// Set when the command reached its own wall-clock budget.
    pub timed_out: bool,
    /// Set when the command never produced a normal result: the execution
    /// backend refused or failed. The text is the reason.
    pub error: Option<String>,
    /// The capture reference naming the stored raw streams, when they were
    /// kept. The answer that ends the tool call carries it, and so does the
    /// notification a run that outlived its tool call leaves for the next
    /// turn: the stored bytes are read back through it, so a copy that
    /// nothing names is released at the next reclaim.
    pub capture: Option<Value>,
}

impl CommandCompletion {
    /// Whether the command exited with a zero status.
    pub fn is_success(&self) -> bool {
        self.exit_code == Some(0)
    }
}

/// One command run passed to a host to finish after the tool call ended.
pub struct DetachedCommand {
    /// The command as issued, for the task row and the completion notice.
    pub command: String,
    /// When the command started, before the foreground budget elapsed. The
    /// host measures the run from here, so a task that finishes just after
    /// the background move does not report a duration shorter than the wait the user
    /// already watched.
    pub started_at: Instant,
    /// The most recent output lines, shared with the running command.
    pub tail: CommandTail,
    /// The run's body. It resolves when the command ends, holding everything
    /// the completion notice needs. Dropping it ends the command.
    pub completion: PFut<'static, CommandCompletion>,
}

impl fmt::Debug for DetachedCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DetachedCommand")
            .field("command", &self.command)
            .field("started_at", &self.started_at)
            .finish_non_exhaustive()
    }
}

/// Summary of one active background task reported during admission checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningTaskSummary {
    /// Assigned task identifier.
    pub id: BackgroundTaskId,
    /// Whole seconds elapsed since the command started.
    pub elapsed_secs: u64,
    /// Bounded first line of the command.
    pub command: String,
}

/// Why a background command registry refused to admit a new run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackgroundRefusal {
    /// Active running tasks already occupy every slot.
    CapacityFull {
        /// Configured active limit.
        limit: usize,
        /// Tasks currently occupying the slots.
        running: Vec<RunningTaskSummary>,
    },
    /// An active task is already running the same normalized command.
    DuplicateCommand {
        /// Existing running task.
        existing: RunningTaskSummary,
    },
}

impl fmt::Display for BackgroundRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CapacityFull { limit, running } => {
                let items: Vec<String> = running
                    .iter()
                    .map(|t| format!("{} ({}s): {}", t.id.label(), t.elapsed_secs, t.command))
                    .collect();
                write!(
                    f,
                    "background command slots full ({limit}/{limit} running: {}); wait for a task notification or stop a stale task before starting another",
                    items.join(", ")
                )
            }
            Self::DuplicateCommand { existing } => write!(
                f,
                "task {} is already running the same command ({}s elapsed: {}); wait for its completion notification instead of starting a duplicate",
                existing.id.label(),
                existing.elapsed_secs,
                existing.command
            ),
        }
    }
}

/// A running command whose tool call still waits for it in the foreground.
///
/// The host keeps a row for it so a client can move it to the background
/// instead of waiting out the budget. Dropping the guard removes the row
/// unless the registry already took the row over, which it decides.
pub struct ForegroundRowGuard {
    /// The number the tasks pane shows.
    pub id: BackgroundTaskId,
    /// Fires when a client asks to move this task to the background, so the
    /// tool call stops waiting and the row keeps running on its own.
    pub detach: CancellationToken,
    /// Fires when a client stops the row, ending the foreground call.
    pub cancel: CancellationToken,
    release: Option<Box<dyn FnOnce() + Send + Sync>>,
}

impl ForegroundRowGuard {
    /// Build a guard whose drop runs the registry's removal step.
    pub fn new(
        id: BackgroundTaskId,
        detach: CancellationToken,
        cancel: CancellationToken,
        release: impl FnOnce() + Send + Sync + 'static,
    ) -> Self {
        Self {
            id,
            detach,
            cancel,
            release: Some(Box::new(release)),
        }
    }
}

impl Drop for ForegroundRowGuard {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            release();
        }
    }
}

/// Outcome when handing a detached command to the host registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchedTask {
    /// Assigned task number.
    pub id: BackgroundTaskId,
    /// Active sibling running the same normalized command, when the launch
    /// kept both alive rather than dropping work already started.
    pub duplicate: Option<RunningTaskSummary>,
    /// Active sibling running a different Cargo or Make build command in the
    /// same target directory, surfaced as a non-blocking lock hint.
    pub build_lock_sibling: Option<RunningTaskSummary>,
}

/// A host that keeps commands running after the tool call that started them.
///
/// The engine passes the run over exactly once and never polls it again, so
/// the host owns the command's ending: it reports the final state to the
/// frontend and notifies the model at its next turn boundary.
pub trait BackgroundCommandLauncher: Send + Sync {
    /// Check whether an explicit background command can be admitted before
    /// starting a subprocess.
    fn check_admission(&self, command: &str) -> Result<(), BackgroundRefusal>;

    /// Atomically check active capacity and take ownership of a running
    /// command, returning the command untouched on refusal so the caller may
    /// finish it in the foreground without losing work.
    fn try_launch(
        &self,
        command: DetachedCommand,
        reject_duplicate: bool,
    ) -> Result<LaunchedTask, (DetachedCommand, BackgroundRefusal)>;

    /// Take ownership of a still-running command unconditionally and return
    /// the number the host assigned it.
    fn launch(&self, command: DetachedCommand) -> BackgroundTaskId;

    /// Register a command whose tool call still waits for it, so a client can
    /// move it to the background. The tail is the same live window the tool
    /// reports progress from, so the row's detail shows output as it arrives.
    /// The default reports no row, which keeps a launcher that does not track
    /// foreground work unchanged.
    fn register_foreground(
        &self,
        _command: String,
        _started_at: Instant,
        _tail: CommandTail,
    ) -> Option<ForegroundRowGuard> {
        None
    }

    /// Atomically check active capacity and take ownership of an already
    /// registered foreground command under its existing task number, returning
    /// the command untouched on refusal so the caller may finish waiting in
    /// the foreground without losing work or the row the pane already shows.
    fn try_launch_foreground(
        &self,
        _id: BackgroundTaskId,
        command: DetachedCommand,
    ) -> Result<LaunchedTask, (DetachedCommand, BackgroundRefusal)> {
        self.try_launch(command, false)
    }

    /// Move a registered foreground command into the background under the
    /// same number, taking over the completion future that was waiting on it.
    ///
    /// The error carries the command back because the completion future
    /// cannot be rebuilt. A launcher that never registered a foreground row
    /// has nothing to keep, so it returns the command and the caller ends the
    /// wait rather than waiting on a row nobody tracks.
    fn detach_foreground(
        &self,
        _id: BackgroundTaskId,
        command: DetachedCommand,
    ) -> Result<BackgroundTaskId, DetachedCommand> {
        Err(command)
    }

    /// Whether this registry currently holds any active background command.
    fn has_active_tasks(&self) -> bool {
        false
    }
}

/// Whether reading a background command's output returns immediately or waits
/// up to a bounded timeout for the command to finish.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundOutputWait {
    /// Return the current snapshot immediately.
    Immediate,
    /// Block up to this duration until the command reaches a terminal state.
    UntilComplete(Duration),
}

/// Snapshot of a background shell command returned to tools reading its output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundTaskSnapshotView {
    /// Session-scoped background task identifier.
    pub id: BackgroundTaskId,
    /// Lifecycle state of the command at snapshot time.
    pub status: BackgroundTaskStatus,
    /// Full command line launched into the background.
    pub command: String,
    /// Process exit code once the command has finished.
    pub exit_code: Option<i32>,
    /// Retained stdout output.
    pub stdout: String,
    /// Retained stderr output.
    pub stderr: String,
    /// Recent interleaved output lines.
    pub tail: Vec<String>,
    /// Elapsed milliseconds since launch (or total runtime when finished).
    pub elapsed_ms: u64,
}

/// What stopping a background command reported, so a caller tells a stop that
/// took effect from one that found nothing to stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundTaskStopOutcome {
    /// The command was running and is now stopped.
    Stopped,
    /// The command had already ended (finished, killed, or timed out).
    AlreadyEnded,
    /// The id names no command in this session's registry.
    NotOwned,
}

/// The focused port a tool uses to stop a background command its own session
/// started. Distinct from BackgroundCommandLauncher, which starts them; a
/// session's registry implements both. The stop carries the session so a tool
/// can never reach another session's command: the registry refuses any id not
/// its own.
pub trait BackgroundTaskControl: Send + Sync {
    /// Stop the running command in the given session's registry, reporting
    /// whether it stopped, had already ended, or was not that session's.
    fn stop(&self, session: SessionId, id: BackgroundTaskId) -> BackgroundTaskStopOutcome;

    /// Read a background command's status and output under the requested wait
    /// mode.
    fn read_output(
        &self,
        _session: SessionId,
        _id: BackgroundTaskId,
        _wait: BackgroundOutputWait,
    ) -> PFut<'_, Option<BackgroundTaskSnapshotView>> {
        Box::pin(async { None })
    }
}

#[cfg(test)]
mod tests;
