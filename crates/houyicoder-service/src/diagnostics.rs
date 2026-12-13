//! The diagnostic sink: a file-backed tracing subscriber with a filter that
//! can be changed while the process runs.
//!
//! Three sinks carry a message, and the choice between them is a design
//! decision. A message the user must know about, or can act on, belongs in
//! the transcript as a system line. A message only a developer can use
//! belongs here. A print macro is correct only where no alternate screen is
//! up, such as argument parsing.
//!
//! The destination is a file and nothing else. The TUI runs in the
//! terminal's alternate screen, which does not capture stdout or stderr, so
//! the terminal paints a write at wherever the cursor sits -- during a
//! session that is inside the input box. install takes a path rather than a
//! writer so a caller cannot hand this module the terminal; the restriction
//! is carried by the signature, not by a comment asking the next reader to
//! be careful.
//!
//! One subscriber serves every crate that uses the tracing macros. That is
//! the point of installing it here rather than per crate: a filter change
//! reaches the engine, the sandbox and the permission gate at once. Two
//! hand-rolled loggers preceded this one, each with its own switch, and a
//! switch flipped at runtime reached only one of them -- so the log looked
//! healthy while the half a reader most needed was silently absent.

use std::backtrace::Backtrace;
#[cfg(test)]
use std::env::temp_dir;
use std::fmt::Display;
use std::fmt::Formatter;
use std::fs::File;
use std::fs::OpenOptions;
use std::fs::create_dir_all;
#[cfg(test)]
use std::fs::remove_dir_all;
use std::io;
use std::io::Write;
use std::panic::PanicHookInfo;
use std::path::Path;
use std::path::PathBuf;
use std::process::id;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::subscriber::set_global_default;
use tracing_subscriber::filter::{LevelFilter, Targets};
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::prelude::*;
use tracing_subscriber::reload::Layer;
use tracing_subscriber::{Registry, fmt, reload};

/// The handle stored at install time, if install was called in this process.
///
/// The subscriber itself is process-wide (tracing's default), so its control
/// surface is process-wide too. Storing the handle here is not a new hidden
/// global: it is the control for a global that already exists. A caller that
/// did not install a sink (the loader binary, a test) reads None, and a
/// /debug wire request against a server with no sink returns an error rather
/// than silently succeeding.
static HANDLE: OnceLock<Option<DiagnosticsHandle>> = OnceLock::new();

/// Why installing the diagnostic sink failed. Install is filesystem-free: the
/// log file opens lazily on the first written event, so the only failure a
/// caller can hit at install is a second install. The File variant remains for
/// the test-only eager open helper.
#[derive(Debug)]
pub enum InstallError {
    /// The log file could not be created at the requested path (the test-only
    /// eager open helper reports this; install does not).
    File(std::io::Error),
    /// A global subscriber was already installed in this process.
    AlreadyInstalled,
}

impl Display for InstallError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File(e) => write!(f, "could not open the diagnostic log: {e}"),
            Self::AlreadyInstalled => {
                write!(f, "a diagnostic subscriber is already installed")
            }
        }
    }
}

impl std::error::Error for InstallError {}

/// The runtime control surface for the diagnostic sink.
///
/// Deliberately narrow: a level and an off switch. It exposes no way to
/// redirect the sink, because the only safe destination was fixed when the
/// sink was installed.
#[derive(Clone)]
pub struct DiagnosticsHandle {
    inner: reload::Handle<Targets, Registry>,
    path: PathBuf,
}

impl DiagnosticsHandle {
    /// The file the sink writes to. Fixed at install time; a /debug reply
    /// carries it so the user is told where to look.
    pub fn path(&self) -> Option<PathBuf> {
        Some(self.path.clone())
    }

    /// Raise or lower the level every crate logs at, effective immediately
    /// and without a restart. This is what a debug command drives.
    ///
    /// The error case is a dropped subscriber, which cannot happen while the
    /// process holds the global default; it is returned rather than ignored
    /// so a future caller that stores a handle past teardown learns about it.
    pub fn set_level(&self, level: LevelFilter) -> Result<(), reload::Error> {
        self.inner
            .modify(|filter| *filter = Targets::new().with_default(level))
    }

    /// Stop recording. Events are discarded at the macro call site, so a
    /// disabled sink costs the caller a filter check and no formatting.
    pub fn disable(&self) -> Result<(), reload::Error> {
        self.set_level(LevelFilter::OFF)
    }
}

#[cfg(test)]
fn open_log_file(path: &Path) -> Result<File, InstallError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        create_dir_all(parent).map_err(InstallError::File)?;
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(InstallError::File)
}

/// The first failure the sink hit opening or writing its file. Stored so a
/// caller can report that the log is unusable instead of believing the level
/// change took effect. None until a write fails.
static SINK_ERROR: OnceLock<Mutex<Option<String>>> = OnceLock::new();

fn record_sink_error(message: String) {
    let slot = SINK_ERROR.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = slot.lock()
        && guard.is_none()
    {
        *guard = Some(message);
    }
}

/// The first error the diagnostic sink hit, if any. /debug reads this so a
/// user is told the log is unwritable rather than shown a path that never
/// receives an event.
pub fn sink_error() -> Option<String> {
    SINK_ERROR
        .get()
        .and_then(|slot| slot.lock().ok())
        .and_then(|guard| guard.clone())
}

/// A log destination that opens its file on the first written event rather
/// than at install time. The directory and file are created lazily, so a
/// process that never enables the debug level leaves the filesystem
/// untouched. Each event line carries the writing process id, so a log shared
/// by concurrent processes can be attributed. A record is assembled into one
/// buffer and written with a single append so two processes cannot interleave
/// a prefix and a body.
struct LazyLogFile {
    path: PathBuf,
    file: Mutex<Option<File>>,
}

impl LazyLogFile {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            file: Mutex::new(None),
        }
    }

    fn write_event(&self, buf: &[u8]) -> io::Result<usize> {
        let result = self.write_record(buf);
        if let Err(e) = &result {
            record_sink_error(e.to_string());
        }
        result
    }

    fn write_record(&self, buf: &[u8]) -> io::Result<usize> {
        let mut guard = self
            .file
            .lock()
            .map_err(|_| io::Error::other("diagnostic sink lock poisoned"))?;
        if guard.is_none() {
            if let Some(parent) = self.path.parent()
                && !parent.as_os_str().is_empty()
            {
                create_dir_all(parent)?;
            }
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)?;
            *guard = Some(file);
        }
        let Some(file) = guard.as_mut() else {
            return Err(io::Error::other("diagnostic sink file missing"));
        };
        let mut line = Vec::with_capacity(buf.len() + 24);
        write!(line, "[pid {}] ", id())?;
        line.extend_from_slice(buf);
        file.write_all(&line)?;
        Ok(buf.len())
    }
}

impl<'a> MakeWriter<'a> for LazyLogFile {
    type Writer = LazyLogWriter<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        LazyLogWriter(self)
    }
}

struct LazyLogWriter<'a>(&'a LazyLogFile);

impl Write for LazyLogWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write_event(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Compose the subscriber and its control handle, without claiming the
/// process-wide subscriber slot.
///
/// Separate from install because claiming that slot is a one-time global act:
/// a test that performs it fixes the behaviour of every other test in the
/// same binary and can never undo it. Composition holds the decisions worth
/// asserting -- which filters, in what order, to which writer -- so it stays
/// reachable on its own and a test drives it as a scoped default instead.
///
/// Starts disabled, so a normal run pays a filter check per call site and no
/// formatting. ANSI colouring is off because the destination is a file read
/// with a pager or a grep, where escape sequences are noise.
#[cfg(test)]
fn build(
    file: File,
    path: PathBuf,
) -> (
    impl tracing::Subscriber + Send + Sync + 'static,
    DiagnosticsHandle,
) {
    let (filter, handle) = Layer::new(Targets::new().with_default(LevelFilter::OFF));
    // The filter is layered directly onto the registry, ahead of the format
    // layer. Both orders filter identically, because a Targets added as a
    // layer is a global filter rather than a per-layer one, but this order
    // keeps the reload handle parameterised by Registry alone. With the
    // format layer first the handle's type carries that layer too, which
    // would put a writer type in the signature of every function passing
    // the handle around.
    let subscriber = tracing_subscriber::registry()
        .with(filter)
        .with(fmt::layer().with_writer(Mutex::new(file)).with_ansi(false));
    (
        subscriber,
        DiagnosticsHandle {
            inner: handle,
            path,
        },
    )
}

/// Compose the subscriber with a lazy file destination. The file is not
/// opened here, so install never creates a directory or an empty log.
fn build_lazy(
    path: PathBuf,
) -> (
    impl tracing::Subscriber + Send + Sync + 'static,
    DiagnosticsHandle,
) {
    let (filter, handle) = Layer::new(Targets::new().with_default(LevelFilter::OFF));
    let subscriber = tracing_subscriber::registry().with(filter).with(
        fmt::layer()
            .with_writer(LazyLogFile::new(path.clone()))
            .with_ansi(false),
    );
    (
        subscriber,
        DiagnosticsHandle {
            inner: handle,
            path,
        },
    )
}

/// Install the process-wide diagnostic sink, writing to path, and return the
/// handle that changes its level later. The file is opened lazily on the
/// first event, so a process that never enables the level leaves no file.
pub fn install(path: &Path) -> Result<DiagnosticsHandle, InstallError> {
    let (subscriber, handle) = build_lazy(path.to_path_buf());
    set_global_default(subscriber).map_err(|_| InstallError::AlreadyInstalled)?;
    // Store the handle for callers that did not receive it directly (the
    // composition root's start_local_server reads it via handle()). set
    // returns Err if already set; a second install is already an error
    // above, so the Err here is impossible in practice and dropped.
    if HANDLE.set(Some(handle.clone())).is_err() {
        // Already set: a prior install won. Keep the first one.
    }
    Ok(handle)
}

/// The handle stored at install time, if install was called in this process.
/// None when no sink was installed (the loader binary, a test). A server
/// constructed without a handle rejects the /debug wire command rather than
/// silently accepting it.
pub fn handle() -> Option<DiagnosticsHandle> {
    HANDLE.get().and_then(|h| h.as_ref().cloned())
}

/// The path the sink was installed at, if any. The /debug reply carries this
/// so the user is told where the file is rather than guessing. Read from the
/// stored handle's current filter state — the path is fixed at install time,
/// so this is stable, but reading it through the handle keeps the source of
/// truth in one place.
pub fn installed_path() -> Option<PathBuf> {
    HANDLE.get().and_then(|h| h.as_ref()).and_then(|h| h.path())
}

/// Record a fatal panic to the installed diagnostic log file, if one exists,
/// regardless of the current filter level.
pub fn record_panic(info: &PanicHookInfo<'_>) {
    let Some(path) = installed_path() else {
        return;
    };
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        drop(create_dir_all(parent));
    }
    let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) else {
        return;
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let thread = thread::current();
    let thread_name = thread.name().unwrap_or("unnamed");
    let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
        *s
    } else if let Some(s) = info.payload().downcast_ref::<String>() {
        s.as_str()
    } else {
        "non-string panic payload"
    };
    let location = info
        .location()
        .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
        .unwrap_or_else(|| "unknown location".to_string());
    let backtrace = Backtrace::capture();
    // One contiguous write so a panic record cannot be split by a concurrent
    // writer appending an event line.
    let record = format!(
        "[pid {}] [{now}] FATAL panic in thread '{thread_name}' at {location}: {payload}\n{backtrace}\n",
        id()
    );
    drop(file.write_all(record.as_bytes()));
    drop(file.flush());
}

/// A handle whose subscriber was dropped, so set_level fails. Production
/// keeps the subscriber for the process lifetime; tests use this to drive
/// the failure path of a level change after teardown.
#[cfg(test)]
pub(crate) fn disconnected_handle() -> DiagnosticsHandle {
    let path = temp_dir()
        .join(format!("houyi-diag-disconnected-{}", id()))
        .join("debug.log");
    let file = open_log_file(&path).expect("open the throwaway log");
    let (subscriber, handle) = build(file, path.clone());
    drop(subscriber);
    drop(remove_dir_all(path.parent().expect("log parent")));
    handle
}

#[cfg(test)]
mod tests;
