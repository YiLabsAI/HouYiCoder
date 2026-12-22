//! Shared pseudo-terminal harness for real-binary interaction tests.
//! It isolates process state, sends key events, and captures terminal output.

use std::env;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use portable_pty::cmdbuilder::CommandBuilder;
use portable_pty::{Child, MasterPty, PtySize};

use futures::channel::mpsc::channel;
use houyicoder_client::{Client, InProcTransport};
use houyicoder_permission::DefaultModeGate;
use houyicoder_platform::desktop::glyphs::{GLYPH_SET_ENV, GlyphSet, detect_glyph_set};
use houyicoder_protocol::frontend::SessionId as WireSessionId;
use houyicoder_service::CancellationToken;
use houyicoder_service::composition::{BuildRunnerOptions, build_runner, fleet_status_relay};
use houyicoder_service::server::{EventSequencer, FrameCarrier, Server};
use houyicoder_tui::agent_message::SessionMessage;
use houyicoder_tui::composition::{FrontendStartup, SessionHandoff, shared_runtime};
use std::env::temp_dir;
use std::sync::mpsc;
use tokio::task::JoinHandle;

/// Hold a session lock from this test process, which is a different process
/// from the binary under test. The returned file keeps the lock until it is
/// dropped.
pub fn hold_session_lock(path: &Path) -> File {
    let lock = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
        .expect("open the session lock");
    lock.lock().expect("hold the session lock");
    lock
}

/// A real TUI process with writable input and accumulated terminal output.
/// Drop stops the child; the reader exits when the pseudo-terminal closes.
pub struct PtySession {
    _child: Box<dyn Child + Send + Sync>,
    writer: Box<dyn Write + Send>,
    output: Arc<Mutex<Vec<u8>>>,
    screen: Arc<Mutex<Parser>>,
    _reader: thread::JoinHandle<()>,
    /// Held so the window size can change while the session runs; the child
    /// reads the change as a resize event, which is what a real terminal
    /// sends.
    master: Box<dyn MasterPty + Send>,
    sessions_dir: PathBuf,
    /// A temp home the harness created (not caller-provided); cleaned in Drop
    /// so isolated config roots do not accumulate in /tmp.
    dirs: LaunchDirs,
}

const ROWS: u16 = 24;
/// Wide viewport for stable path and layout assertions.
pub const COLS: u16 = 200;

fn detected_glyph_grade() -> &'static str {
    match detect_glyph_set() {
        GlyphSet::Safe => "safe",
        GlyphSet::Portable => "portable",
        GlyphSet::Rich => "rich",
    }
}

#[derive(Clone)]
struct LaunchOptions {
    rows: u16,
    pretrust: bool,
    /// Environment the child starts with, for a journey that drives a variable
    /// the binary reads once, when it builds the state the journey observes.
    /// Set on the child rather than this process, so a journey cannot affect a
    /// test running beside it. The resident window budget is one of these, and
    /// the config crate names it, so a journey passes that name rather than
    /// spelling it here.
    env: Vec<(String, String)>,
    /// Clear any inherited debug fence bypass so the child runs with its real
    /// kernel fence. A caller that cannot nest a fence inside an outer seatbelt
    /// must skip before launching; this flag only keeps the launch path fenced.
    requires_kernel_fence: bool,
}

impl PtySession {
    /// Launch the real binary with an isolated home, stub provider, and its own
    /// scratch cwd (a case that needs the real checkout passes one explicitly).
    pub fn launch() -> Self {
        Self::launch_inner(None, None, None, None)
    }

    /// Launch from an explicit working directory.
    pub fn launch_in_dir(dir: PathBuf) -> Self {
        Self::launch_inner(None, None, None, Some(dir))
    }

    /// Slow stub streaming so tests can act during a live run.
    pub fn launch_with_stub_delay(ms: u64) -> Self {
        Self::launch_inner(None, Some(ms), None, None)
    }

    /// Like launch_with_stub_delay, but runs in the given repo dir instead of
    /// the workspace root (isolated startup, no project state to delay the
    /// stub).
    pub fn launch_in_repo_with_delay(repo: PathBuf, ms: u64) -> Self {
        Self::launch_inner(None, Some(ms), None, Some(repo))
    }

    /// Launch with a caller-owned home for config and memory assertions.
    pub fn launch_with_home(home: PathBuf) -> Self {
        Self::launch_inner(None, None, Some(home), None)
    }

    /// Run a scripted session with a caller-owned home and any inherited debug
    /// fence bypass removed. Callers must skip when an outer seatbelt prevents
    /// a nested fence.
    #[cfg(target_os = "macos")]
    pub fn launch_fenced_with_home(home: PathBuf, repo: PathBuf, script_json: &str) -> Self {
        let sessions_dir = fresh_temp_dir("sessions");
        Self::launch_impl(
            Some(script_json.to_string()),
            None,
            Some(home),
            Some(repo),
            &[],
            sessions_dir,
            LaunchOptions {
                rows: ROWS,
                pretrust: true,
                env: Vec::new(),
                requires_kernel_fence: true,
            },
        )
    }

    /// Launch without pre-trusting the workspace so startup trust UX can be tested.
    pub fn launch_untrusted(home: PathBuf, cwd: PathBuf) -> Self {
        let sessions_dir = fresh_temp_dir("sessions");
        Self::launch_impl(
            None,
            None,
            Some(home),
            Some(cwd),
            &[],
            sessions_dir,
            LaunchOptions {
                rows: ROWS,
                pretrust: false,
                env: Vec::new(),
                requires_kernel_fence: false,
            },
        )
    }

    /// Run a scripted session in a caller-owned repository fixture.
    pub fn launch_in_repo_with_script(repo: PathBuf, script_json: &str) -> Self {
        Self::launch_inner(Some(script_json.to_string()), None, None, Some(repo))
    }

    /// Run a scripted session in a repository fixture with any inherited debug
    /// fence bypass removed. Callers must skip when an outer seatbelt prevents
    /// a nested fence.
    pub fn launch_fenced_in_repo(repo: PathBuf, script_json: &str) -> Self {
        let sessions_dir = fresh_temp_dir("sessions");
        Self::launch_impl(
            Some(script_json.to_string()),
            None,
            None,
            Some(repo),
            &[],
            sessions_dir,
            LaunchOptions {
                rows: ROWS,
                pretrust: true,
                env: Vec::new(),
                requires_kernel_fence: true,
            },
        )
    }

    fn launch_inner(
        script: Option<String>,
        delay: Option<u64>,
        home: Option<PathBuf>,
        cwd_override: Option<PathBuf>,
    ) -> Self {
        Self::launch_with_args(script, delay, home, cwd_override, &[])
    }

    /// Launch with explicit CLI arguments while retaining test isolation.
    pub fn launch_with_args(
        script: Option<String>,
        delay: Option<u64>,
        home: Option<PathBuf>,
        cwd_override: Option<PathBuf>,
        extra_args: &[String],
    ) -> Self {
        let sessions_dir = fresh_temp_dir("sessions");
        Self::launch_with_sessions_dir(script, delay, home, cwd_override, extra_args, sessions_dir)
    }

    /// Launch with a shared session root for multi-process and resume tests.
    pub fn launch_with_sessions_dir(
        script: Option<String>,
        delay: Option<u64>,
        home: Option<PathBuf>,
        cwd_override: Option<PathBuf>,
        extra_args: &[String],
        sessions_dir: PathBuf,
    ) -> Self {
        Self::launch_with_sessions_dir_env(
            script,
            delay,
            home,
            cwd_override,
            extra_args,
            sessions_dir,
            &[],
        )
    }

    /// Launch with a shared session root and extra environment for the child.
    pub fn launch_with_sessions_dir_env(
        script: Option<String>,
        delay: Option<u64>,
        home: Option<PathBuf>,
        cwd_override: Option<PathBuf>,
        extra_args: &[String],
        sessions_dir: PathBuf,
        env: &[(String, String)],
    ) -> Self {
        Self::launch_impl(
            script,
            delay,
            home,
            cwd_override,
            extra_args,
            sessions_dir,
            LaunchOptions {
                rows: ROWS,
                pretrust: true,
                env: env.to_vec(),
                requires_kernel_fence: false,
            },
        )
    }

    /// Launch with an explicit terminal height.
    pub fn launch_with_sessions_dir_rows(
        script: Option<String>,
        delay: Option<u64>,
        home: Option<PathBuf>,
        cwd_override: Option<PathBuf>,
        extra_args: &[String],
        sessions_dir: PathBuf,
        rows: u16,
    ) -> Self {
        Self::launch_impl(
            script,
            delay,
            home,
            cwd_override,
            extra_args,
            sessions_dir,
            LaunchOptions {
                rows,
                pretrust: true,
                env: Vec::new(),
                requires_kernel_fence: false,
            },
        )
    }

    fn launch_impl(
        script: Option<String>,
        delay: Option<u64>,
        home: Option<PathBuf>,
        cwd_override: Option<PathBuf>,
        extra_args: &[String],
        sessions_dir: PathBuf,
        options: LaunchOptions,
    ) -> Self {
        let bin = houyi_binary_path();
        let dirs = LaunchDirs::resolve(home, cwd_override);
        let home = dirs.home.clone();
        let cwd = dirs.cwd.clone();
        let mut cmd = CommandBuilder::new(&bin);
        cmd.cwd(&cwd);
        for arg in extra_args {
            cmd.arg(arg);
        }
        cmd.env("HOME", &home);
        // Override both home inputs so ambient config cannot enter the fixture.
        cmd.env(
            houyicoder_config::ENV_HOUYICODER_CONFIG_HOME,
            home.join(".houyicoder"),
        );
        let settings = home.join(".houyicoder").join("settings.json");
        if options.pretrust {
            houyicoder_config::persist_project_trust(&settings, &cwd)
                .expect("pre-trust cwd in temp settings");
        }
        // Keep durable session output inside the per-launch fixture.
        cmd.env(
            houyicoder_config::ENV_HOUYICODER_SESSIONS_DIR,
            &sessions_dir,
        );
        // Empty every supported key so tests deterministically select the stub
        // provider and never inherit network credentials.
        cmd.env("DASHSCOPE_API_KEY", "");
        cmd.env("OPENAI_API_KEY", "");
        cmd.env(houyicoder_config::ENV_HOUYICODER_API_KEY, "");
        // Keep unrelated fence diagnostics out of transcript assertions.
        cmd.env(
            houyicoder_config::ENV_HOUYICODER_TEST_SUPPRESS_FENCE_NOTICE,
            "1",
        );
        if let Some(s) = script {
            cmd.env(
                houyicoder_config::ENV_HOUYICODER_TEST_STUB_RESPONSE_SCRIPT,
                s,
            );
        }
        if let Some(ms) = delay {
            cmd.env(
                houyicoder_config::ENV_HOUYICODER_TEST_STUB_DELAY_MS,
                ms.to_string(),
            );
        }
        if options.requires_kernel_fence {
            cmd.env_remove("HOUYICODER_SANDBOX_NO_ENFORCE");
        } else if outer_seatbelt_active() {
            cmd.env("HOUYICODER_SANDBOX_NO_ENFORCE", "1");
        }
        // Pin the child to the grade this test process detected so expectations
        // computed from detect_glyph_set match the child regardless of the
        // pseudo-terminal's own environment.
        if !options.env.iter().any(|(key, _)| key == GLYPH_SET_ENV) {
            cmd.env(GLYPH_SET_ENV, detected_glyph_grade());
        }
        for (key, value) in &options.env {
            cmd.env(key, value);
        }

        let pty_system = portable_pty::native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: options.rows,
                cols: COLS,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("open pty");
        let child = pair.slave.spawn_command(cmd).unwrap_or_else(|e| {
            panic!("spawn {bin:?}: {e}\n  did you run cargo build --bin houyi?")
        });
        // Drop the slave so reads return EOF when the child exits.
        drop(pair.slave);
        let writer = pair.master.take_writer().expect("pty writer");
        let reader = pair.master.try_clone_reader().expect("pty reader clone");
        let output = Arc::new(Mutex::new(Vec::<u8>::with_capacity(64 * 1024)));
        let screen = Arc::new(Mutex::new(Parser::new(options.rows, COLS, 0)));
        let out_buf = output.clone();
        let screen_buf = screen.clone();
        let reader_thread = thread::spawn(move || {
            let mut r = reader;
            let mut buf = [0u8; 4096];
            loop {
                match r.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if let Ok(mut o) = out_buf.lock() {
                            o.extend_from_slice(&buf[..n]);
                        }
                        if let Ok(mut parser) = screen_buf.lock() {
                            parser.process(&buf[..n]);
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            _child: child,
            writer,
            output,
            screen,
            _reader: reader_thread,
            master: pair.master,
            sessions_dir,
            dirs,
        }
    }

    /// Return the isolated session-log root.
    pub fn sessions_dir(&self) -> &Path {
        &self.sessions_dir
    }

    /// The child's OS process id, for measurement tests that sample the
    /// running binary's resource use from outside.
    // Allowed dead: this module is compiled into every test binary, so the
    // ones that sample nothing leave this unused.
    #[allow(dead_code)]
    pub fn child_pid(&self) -> Option<u32> {
        self._child.process_id()
    }

    /// Change the window size, which the child reads as a resize event. The
    /// captured screen is resized with it, so later reads see the new
    /// geometry rather than the one the session started at.
    // Allowed dead: this module is compiled into every test binary, so the
    // ones that keep one window size leave this unused.
    #[allow(dead_code)]
    pub fn resize(&mut self, rows: u16, cols: u16) {
        self.master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("pty resize");
        if let Ok(mut parser) = self.screen.lock() {
            parser.screen_mut().set_size(rows, cols);
        }
    }

    /// Write raw bytes to the PTY master (the binary reads them as crossterm
    /// key events on stdin).
    pub fn send_bytes(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).expect("pty write");
        self.writer.flush().expect("pty flush");
    }

    /// Type a printable string (one Char event per char).
    pub fn send_str(&mut self, s: &str) {
        self.send_bytes(s.as_bytes());
    }

    /// Send a crossterm-style key. Covers the keys the /permissions flows use.
    pub fn send_key(&mut self, key: &Key) {
        let bytes = key.encode();
        self.send_bytes(&bytes);
    }

    /// Kill the process immediately for crash-recovery tests.
    pub fn kill_hard(&mut self) {
        drop(self._child.kill());
    }

    /// Wait until the child exits.
    pub fn wait_for_exit(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self._child.try_wait().ok().flatten().is_some() {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        false
    }

    /// The accumulated raw ANSI output as a lossy UTF-8 string.
    pub fn output(&self) -> String {
        let bytes = self.output.lock().expect("output lock").clone();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// Reconstruct the current visible terminal screen from accumulated output.
    pub fn screen(&self) -> vt100::Screen {
        self.screen.lock().expect("screen lock").screen().clone()
    }

    /// Return accumulated output without terminal escape sequences.
    pub fn output_plain(&self) -> String {
        strip_ansi(&self.output())
    }

    /// Poll until marker appears on the reconstructed terminal screen.
    pub fn wait_for_screen(&mut self, marker: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.screen().contents().contains(marker) {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        self.screen().contents().contains(marker)
    }

    /// Poll until marker appears in the ANSI-stripped output stream.
    ///
    /// These waiters read the byte stream only. The reconstructed screen keeps
    /// its content after clear_output, so falling back to it would let an old
    /// screen satisfy a wait for something the current render never produced.
    /// A case that means to read the live screen waits with wait_for_screen.
    pub fn wait_for_plain(&mut self, marker: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.output_plain().contains(marker) {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        self.output_plain().contains(marker)
    }

    /// Return plain output without whitespace for style-independent matching.
    pub fn output_compact(&self) -> String {
        self.output_plain()
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect()
    }

    /// Poll until the compact (whitespace-stripped) output stream contains the
    /// marker, or timeout elapses. The marker itself must be whitespace-free so
    /// it matches the compacted form (e.g. "ctrl+oexpand/collapse").
    pub fn wait_for_compact(&mut self, marker: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.output_compact().contains(marker) {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        self.output_compact().contains(marker)
    }

    /// Poll until the live screen, with whitespace removed, contains the
    /// marker. The screen form of wait_for_compact, for a row the frame diff
    /// leaves out of the byte stream because its cells did not change.
    pub fn wait_for_screen_compact(&mut self, marker: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let compact = |text: &str| {
            text.chars()
                .filter(|c| !c.is_whitespace())
                .collect::<String>()
        };
        while Instant::now() < deadline {
            if compact(&self.screen().contents()).contains(marker) {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        compact(&self.screen().contents()).contains(marker)
    }

    /// Clear accumulated bytes before an assertion about the current render.
    #[allow(dead_code)]
    pub fn clear_output(&mut self) {
        if let Ok(mut o) = self.output.lock() {
            o.clear();
        }
    }

    /// Poll until marker appears in the raw output stream, or timeout elapses.
    /// Returns true on hit. Replaces sleeps — deterministic on the bytes
    /// arriving, not on a fixed delay. A case that means to read the live
    /// screen waits with wait_for_screen.
    pub fn wait_for(&mut self, marker: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.output().contains(marker) {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        self.output().contains(marker)
    }

    /// Panic with the current screen dump if marker is not in the output.
    pub fn assert_contains(&self, marker: &str) {
        let out = self.output();
        assert!(
            out.contains(marker),
            "expected {marker:?} in the rendered output.\n--- screen dump ---\n{out}"
        );
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        // Kill the process group so spawned descendants cannot outlive the fixture.
        let _kill = self._child.kill();
        #[cfg(unix)]
        {
            if let Some(pid) = self._child.process_id() {
                let _ = kill(Pid::from_raw(-(pid as i32)), Signal::SIGKILL);
            }
        }
        let _wait = self._child.wait();
        for dir in &self.dirs.owned {
            drop(fs::remove_dir_all(dir));
        }
    }
}

/// Terminal key encodings used by interaction journeys.
#[allow(dead_code)]
pub enum Key {
    Char(char),
    Ctrl(char),
    Enter,
    Esc,
    Tab,
    Backtab,
    Backspace,
    Left,
    Right,
    Up,
    Down,
    /// Home / End — the jump-to-first / jump-to-last keys a list pane uses.
    Home,
    End,
    /// Shift+Up / Shift+Down — the fleet-strip row selection keys. Crossterm
    /// emits these as CSI sequences with the Shift modifier byte (2).
    ShiftUp,
    ShiftDown,
    /// PageUp — the transcript page-back key.
    PageUp,
    /// PageDown — the page-forward key a detail body scrolls by.
    PageDown,
}

impl Key {
    fn encode(&self) -> Vec<u8> {
        match self {
            Key::Char(c) => {
                let mut buf = [0u8; 4];
                c.encode_utf8(&mut buf).as_bytes().to_vec()
            }
            // Ctrl+<c> encodes as the control byte c & 0x1f (Ctrl+G = 0x07).
            Key::Ctrl(c) => vec![(*c as u8) & 0x1f],
            Key::Enter => b"\r".to_vec(),
            Key::Esc => b"\x1b".to_vec(),
            Key::Tab => b"\t".to_vec(),
            Key::Backtab => b"\x1b[Z".to_vec(),
            Key::Backspace => b"\x7f".to_vec(),
            // Application arrows — crossterm emits CSI with a trailing modifier
            // byte. The bare CSI form (no modifier) is what an unmodified
            // arrow key produces; the binary's crossterm parser accepts either.
            Key::Left => b"\x1b[D".to_vec(),
            Key::Right => b"\x1b[C".to_vec(),
            Key::Up => b"\x1b[A".to_vec(),
            Key::Down => b"\x1b[B".to_vec(),
            Key::Home => b"\x1b[H".to_vec(),
            Key::End => b"\x1b[F".to_vec(),
            // Shift-modified arrows: CSI ... ;2 <final>. The binary's crossterm
            // parser decodes the modifier byte (2 = Shift) + KeyEventModifiers.
            Key::ShiftUp => b"\x1b[1;2A".to_vec(),
            Key::ShiftDown => b"\x1b[1;2B".to_vec(),
            Key::PageUp => b"\x1b[5~".to_vec(),
            Key::PageDown => b"\x1b[6~".to_vec(),
        }
    }
}

/// Resolve target/<profile>/houyi relative to this crate's manifest dir
/// (the workspace root is two levels above the TUI crate dir). The profile
/// follows the test binary: a release test run measures the release binary,
/// which the caller must have built (cargo build --release --bin houyi) —
/// the measurement benchmark target builds it first.
fn houyi_binary_path() -> PathBuf {
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .and_then(|p| p.parent())
        .map(|root| root.join("target").join(profile).join("houyi"))
        .unwrap_or_else(|| PathBuf::from(format!("target/{profile}/houyi")))
}

/// The home and cwd one launch runs with, plus the directories this harness
/// created and must therefore remove. A path the caller supplied belongs to
/// the caller, so it is never deleted here.
struct LaunchDirs {
    home: PathBuf,
    cwd: PathBuf,
    owned: Vec<PathBuf>,
}

impl LaunchDirs {
    /// Resolve the fixture directories. A test that names no cwd gets its own
    /// scratch workspace rather than the developer's checkout: the binary reads
    /// and writes project state under the cwd, so a shared real workspace lets
    /// one test's snapshot of the repo land in the developer's tree and lets
    /// the developer's accumulated state decide the test's timing.
    fn resolve(home: Option<PathBuf>, cwd: Option<PathBuf>) -> Self {
        let mut owned = Vec::new();
        let home = home.unwrap_or_else(|| {
            let dir = fresh_temp_dir("pty-home");
            owned.push(dir.clone());
            dir
        });
        let cwd = cwd.unwrap_or_else(|| {
            let dir = fresh_temp_dir("pty-ws");
            owned.push(dir.clone());
            dir
        });
        Self { home, cwd, owned }
    }
}

/// Default timeout for a render to arrive after a keystroke. Generous (the
/// binary redraws in well under 100ms; 2s absorbs a cold-cache first render
/// + any PTY scheduling latency).
pub const RENDER_TIMEOUT: Duration = Duration::from_secs(6);

/// How long a replay of a seeded log may take to complete. A healthy run settles
/// in well under a second at the sizes the small fixtures use; the budget is
/// wide because the large ones differ by orders of magnitude, and a completed
/// screen is reached far earlier in every case.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(900);

/// Resident set of the child process in kilobytes, sampled from outside.
/// Starting a child process is the only way to read another process's memory
/// on this platform without a native dependency; this is measurement
/// scaffolding, not an engine command.
#[expect(
    clippy::disallowed_methods,
    reason = "measurement sampling of the child process, not an engine command"
)]
pub fn sample_rss_kb(pid: u32) -> Option<u64> {
    let out = Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

/// Launch over a seeded log and wait for the replay to finish. Returns the
/// session and the launch-to-complete duration.
pub fn launch_and_settle(dir: &Path, fixture: &LargeFixture) -> (PtySession, Duration) {
    launch_and_settle_with(dir, fixture, &[])
}

/// Launch over a seeded log with extra environment for the child, and wait for
/// the replay to finish. Returns the session and the launch-to-complete
/// duration.
pub fn launch_and_settle_with(
    dir: &Path,
    fixture: &LargeFixture,
    env: &[(String, String)],
) -> (PtySession, Duration) {
    let started = Instant::now();
    let mut session = PtySession::launch_with_sessions_dir_env(
        None,
        None,
        None,
        None,
        &["--resume".to_string(), fixture.sid.clone()],
        dir.to_path_buf(),
        env,
    );
    let completed = session.wait_for_screen(&fixture.settle_marker, SETTLE_TIMEOUT);
    assert!(
        completed,
        "replay of {} bytes did not complete within {:?}:\n{}",
        fixture.log_bytes,
        SETTLE_TIMEOUT,
        session.output()
    );
    (session, started.elapsed())
}

/// The scroll status row's line and total values, anchored on the row's SCROLL
/// label so unrelated screen text containing the same words cannot be misread
/// as the status row.
pub fn parse_scroll_status(contents: &str) -> Option<(u64, u64)> {
    let rest = contents.get(contents.find("SCROLL")?..)?;
    let at = rest.find("line ")? + "line ".len();
    let rest = &rest[at..];
    let slash = rest.find('/')?;
    let after = &rest[slash + 1..];
    let end = after
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(after.len());
    if slash == 0 || end == 0 {
        return None;
    }
    Some((
        rest[..slash].trim().parse().ok()?,
        after[..end].parse().ok()?,
    ))
}

/// The scroll view's top line number, from the status row. A value of one at
/// the end of a descent proves the oldest rows were reached, which separates
/// an exhausted log from a read path that stopped answering.
pub fn view_line(contents: &str) -> Option<u64> {
    parse_scroll_status(contents).map(|(line, _)| line)
}

/// The scroll view's total row count, read from the same status row. A landing
/// history read grows it while the visible content stays put, which makes the
/// growth the only external signal that a read landed: rows prepend above a
/// held viewport, so the screen itself does not move.
pub fn view_total(contents: &str) -> Option<u64> {
    parse_scroll_status(contents).map(|(_, total)| total)
}

/// The first screen row, which is what a page-up press moves. Comparing the
/// whole contents each poll would fold rendering jitter in unrelated rows into
/// the change signal.
pub fn top_row(contents: &str) -> &str {
    contents.lines().next().unwrap_or("")
}

/// Strip ANSI escape sequences from a string for content assertions. Covers
/// CSI (ESC [ ... final byte 0x40-0x7E), OSC (ESC ] ... BEL or ST), and bare
/// two-byte escapes (ESC + next). Anything else passes through. A full vte
/// parser is overkill for substring checks; this is enough for the styled
/// spans the renderer emits (SGR color runs).
pub fn strip_ansi(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != 0x1b {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        // ESC ... — drop the escape sequence.
        if i + 1 >= bytes.len() {
            break;
        }
        match bytes[i + 1] {
            b'[' => {
                // CSI: skip until a final byte 0x40-0x7E.
                i += 2;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                i += 1; // consume the final byte
            }
            b']' => {
                // OSC: skip until BEL (0x07) or ST (ESC \).
                i += 2;
                while i < bytes.len() {
                    if bytes[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            }
            _ => {
                // Bare two-byte escape (e.g. ESC c, ESC =). Drop both.
                i += 2;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---- shared flow helpers (used by every ui_* category binary) ----

/// A unique real temp directory for one test run. The server's
/// add_working_dir canonicalizes + checks is_dir, so the added path must
/// exist as a directory; a non-existent path is rejected silently (a real
/// UX gap surfaced by the workspace tests).
///
/// The name carries the process id and a counter within that process: the
/// counter alone restarts at 0 wherever a new process starts, and the OS
/// recycles pids, so a name can still land on a stale leftover directory from
/// an earlier run; create_dir then fails on the existing path and the loop
/// below takes the next name.
pub fn fresh_temp_dir(slug: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    // Retry on collision: a stale leftover dir from a previous run (same pid
    // recycled by the OS, since nextest gives each test its own process so
    // the per-process SEQ restarts at 0) makes create_dir fail with
    // AlreadyExists. Increment n until a free slot lands. This is the root
    // fix for the parallel-run flake --retries used to paper over.
    loop {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let p = env::temp_dir().join(format!("houyi-ui-{slug}-{}-{n}", process::id(),));
        match fs::create_dir(&p) {
            Ok(()) => return p,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => panic!("mkdir temp dir {p:?}: {e}"),
        }
    }
}

/// Poll a file until its contents carry the marker. The durable-write latch
/// for tests whose next step reads what the server flushed: a fixed sleep
/// either races the flush or idles after it already landed.
pub fn wait_file_contains(path: &Path, marker: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if fs::read_to_string(path).is_ok_and(|body| body.contains(marker)) {
            return true;
        }
        if Instant::now() > deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// Seed a throwaway git repo the binary can run in (a workspace manifest so
/// resolve_project_workspace pins the dir). Isolates the project-scope
/// memory root from the developer's real workspace so list scans are not
/// polluted by real entries the test did not save.
#[allow(clippy::disallowed_methods)]
pub fn make_temp_repo(slug: &str) -> PathBuf {
    let dir = fresh_temp_dir(&format!("repo-{slug}"));
    fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = []\n").expect("write manifest");
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "t@x"][..],
        &["config", "user.name", "t"][..],
        &["add", "Cargo.toml"][..],
        &["commit", "-m", "init", "-q"][..],
    ] {
        let ok = Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(args)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(ok, "git {:?}", args);
    }
    dir
}

/// A one-response stub script: plain text only, so a run completes in one
/// step (no tool call, no approval pause). Shared by the resume + status
/// PTY tests. The outer array is the per-call list -- the provider parses
/// Vec<Vec<OutputItem>>, so a bare [{...}] does not parse and the stub
/// silently fails to engage.
pub const ONE_REPLY_SCRIPT: &str = r#"[[{"type":"Text","text":"logged"}]]"#;

/// Write a fixture export file (a legacy-ULID session id + a model + two
/// durable events) the resume path can deserialize. serde ignores the
/// derived-stats fields a full export carries, so this slice round-trips
/// through resume. Shared by the resume + status-provenance PTY tests.
pub fn write_resume_fixture() -> PathBuf {
    let legacy_sid = "01KZ5RDH4DG6YV0EDBX1KSKTRA"; // legacy ULID (pre-change)
    let sid = SessionId::from_display_string(legacy_sid).expect("legacy ULID parses");
    let mk = |kind: SessionEvent| SessionLogEntry {
        id: EventId::new(),
        session: sid,
        ts: 0,
        prev_hash: None,
        event: kind,
    };
    let events = vec![
        mk(SessionEvent::UserInput {
            text: "resumed hello from export".into(),
        }),
        mk(SessionEvent::AssistantMessage {
            text: "resumed reply from export".into(),
            thinking: None,
        }),
    ];
    let doc = serde_json::json!({
        "session_id": legacy_sid,
        "model": "stub-resume-model",
        "trajectory": events,
    });
    let dir = env::temp_dir().join(format!(
        "houyi-resume-fixture-{}-{}",
        process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    fs::create_dir_all(&dir).expect("mkdir fixture dir");
    let path = dir.join("export.json");
    fs::write(&path, serde_json::to_string_pretty(&doc).unwrap()).expect("write fixture");
    path
}

mod seed;
use houyicoder_core::{EventId, SessionEvent, SessionId, SessionLogEntry};
use io::ErrorKind;
#[cfg(unix)]
use nix::sys::signal::{Signal, kill};
#[cfg(unix)]
use nix::unistd::Pid;
#[allow(unused_imports)]
pub use seed::*;
use std::sync::atomic::{AtomicU64, Ordering};
use vt100::Parser;

/// List the session-id dirs (each a sid directory) under a sessions root.
/// Files (the export json, lock files) are filtered out. Shared by the
/// live-export-resume PTY test.
pub fn sid_dirs(root: &Path) -> Vec<PathBuf> {
    fs::read_dir(root)
        .unwrap_or_else(|e| panic!("read sessions root {root:?}: {e}"))
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect()
}

/// Launch the binary + pick local mode (no login, no network ever) → land on
/// the Working screen. Shared by every test.
///
/// The run works in the real workspace root, so it reads the developer's own
/// project scope: right for a test that needs this repository, wrong for a
/// scripted run (pty_session_scripted), whose replies the stub hands out from
/// one counter.
pub fn pty_session() -> PtySession {
    pty_session_inner(PtySession::launch())
}

/// Like pty_session(), but runs the binary in the given dir instead
/// of the workspace root. For tests that assert on the workspace
/// additional-dirs list's empty state: from a linked worktree the startup
/// allow-back adds the main checkout's git dir, so the workspace root's list
/// is never empty.
pub fn pty_session_in_dir(dir: PathBuf) -> PtySession {
    pty_session_inner(PtySession::launch_in_dir(dir))
}

/// Like pty_session, but the stub streams with an inter-chunk delay so
/// a run stays in-flight long enough to drive mid-run keys (dynamic mode
/// switch, mid-run abort, etc.).
pub fn pty_session_slow(ms: u64) -> PtySession {
    pty_session_inner(PtySession::launch_with_stub_delay(ms))
}

/// Like pty_session_slow, but in an isolated temp repo (avoids the
/// workspace root's project state delaying stub delivery past the timeout).
pub fn pty_session_slow_in_repo(repo: PathBuf, ms: u64) -> PtySession {
    pty_session_inner(PtySession::launch_in_repo_with_delay(repo, ms))
}

/// Like pty_session, but overrides HOME so the memory roots + settings
/// file land in a temp dir the test owns, AND seeds a throwaway git repo as
/// the working directory so the project-scope memory root (the workspace
/// cwd's memory dir) is also temp — not the developer's real workspace, whose
/// entries would leak into the test's list_memories scan.
pub fn pty_session_isolated(home: PathBuf) -> PtySession {
    let repo = make_temp_repo("home");
    pty_session_inner(PtySession::launch_with_args(
        None,
        None,
        Some(home),
        Some(repo),
        &[],
    ))
}

/// Like pty_session_isolated, but the stub emits a scripted response sequence
/// so a memory-notice PTY test can drive a real save_memory tool call through
/// the binary and assert the notice renders end-to-end.
pub fn pty_session_scripted_home(script_json: &str, home: PathBuf) -> PtySession {
    let repo = make_temp_repo("home");
    pty_session_inner(PtySession::launch_with_args(
        Some(script_json.to_string()),
        None,
        Some(home),
        Some(repo),
        &[],
    ))
}

/// Like pty_session_scripted_home, but the stub applies an inter-chunk delay
/// to text deltas so a background worker (the memory extractor's fork) stays
/// in flight long enough for the test to act before its notice lands. The
/// delay does not apply to tool-call events, which yield immediately.
pub fn pty_session_slow_scripted_home(ms: u64, script_json: &str, home: PathBuf) -> PtySession {
    let repo = make_temp_repo("home");
    pty_session_inner(PtySession::launch_with_args(
        Some(script_json.to_string()),
        Some(ms),
        Some(home),
        Some(repo),
        &[],
    ))
}

/// Like pty_session, but the stub emits a scripted response sequence
/// (HOUYICODER_TEST_STUB_RESPONSE_SCRIPT) so the run drives real tool calls. Used by the
/// tool-call + permission-flow tests.
///
/// The run's working directory is a fresh throwaway repo, never the
/// developer's workspace: the stub answers every provider call from one
/// counter, so a script only means what the test wrote while the stub is its
/// sole caller. A workspace whose memory store holds entries fires a recall
/// rerank in the background, and that call takes one reply and shifts every
/// later one by a turn.
/// Whether this test process already runs inside an outer kernel seatbelt
/// fence (for example when a developer runs tests from inside a sandboxed
/// session). Scripted UI-only PTY journeys cannot nest sandbox-exec inside one
/// and fall back to the debug-only unfenced flag when an outer fence is active.
pub fn outer_seatbelt_active() -> bool {
    static OUTER: OnceLock<bool> = OnceLock::new();
    *OUTER.get_or_init(|| {
        if !cfg!(target_os = "macos") {
            return false;
        }
        #[allow(clippy::disallowed_methods)]
        Command::new("sandbox-exec")
            .args([
                "-p",
                "(version 1)(deny default)(allow process-exec)(allow file-read*)",
                "/usr/bin/true",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| !status.success())
            .unwrap_or(false)
    })
}

pub fn pty_session_scripted(script_json: &str) -> PtySession {
    let sessions_dir = fresh_temp_dir("sessions");
    pty_session_inner(PtySession::launch_with_sessions_dir(
        Some(script_json.to_string()),
        None,
        None,
        Some(make_temp_repo("scripted")),
        &[],
        sessions_dir,
    ))
}

/// Like pty_session_scripted, but with a custom PTY row count. The
/// /status pane caps at area/2; a 24-row terminal clips the lower fields, so
/// tests that assert on breaker / provenance / tokens / tasks need a taller
/// terminal to admit the full field set.
pub fn pty_session_scripted_rows(script_json: &str, rows: u16) -> PtySession {
    let sessions_dir = fresh_temp_dir("sessions");
    let builder_env = LaunchOptions {
        rows,
        pretrust: true,
        env: Vec::new(),
        requires_kernel_fence: false,
    };
    pty_session_inner(PtySession::launch_impl(
        Some(script_json.to_string()),
        None,
        None,
        Some(make_temp_repo("scripted-rows")),
        &[],
        sessions_dir,
        builder_env,
    ))
}

/// Like pty_session_slow_scripted, but on a shorter terminal. A journey that
/// has to push earlier output out of view needs less streamed text when the
/// screen holds fewer rows, and the stream is what the stub charges delay for.
pub fn pty_session_slow_scripted_rows(ms: u64, script_json: &str, rows: u16) -> PtySession {
    let sessions_dir = fresh_temp_dir("sessions");
    let builder_env = LaunchOptions {
        rows,
        pretrust: true,
        env: Vec::new(),
        requires_kernel_fence: false,
    };
    pty_session_inner(PtySession::launch_impl(
        Some(script_json.to_string()),
        Some(ms),
        None,
        Some(make_temp_repo("scripted-slow-rows")),
        &[],
        sessions_dir,
        builder_env,
    ))
}

/// Like pty_session_scripted, but the binary runs in the given repo
/// dir (a throwaway git repo) instead of the workspace root. Used by the
/// worktree PTY tests so a real linked worktree is created + removed under the
/// temp repo, never the developer workspace. The caller seeds the repo (init +
/// one commit + a workspace manifest) before launching.
pub fn pty_session_in_repo(repo: PathBuf, script_json: &str) -> PtySession {
    pty_session_inner(PtySession::launch_in_repo_with_script(repo, script_json))
}

/// Like pty_session_in_repo, but removes any inherited debug fence bypass.
/// Callers must skip when an outer seatbelt prevents a nested fence.
pub fn pty_session_fenced_in_repo(repo: PathBuf, script_json: &str) -> PtySession {
    pty_session_inner(PtySession::launch_fenced_in_repo(repo, script_json))
}

/// Like pty_session_scripted, but the child starts with extra environment, for
/// a journey that drives a value the binary reads once when it builds the
/// state the journey observes.
pub fn pty_session_scripted_env(script_json: &str, env: &[(String, String)]) -> PtySession {
    let sessions_dir = fresh_temp_dir("sessions");
    pty_session_inner(PtySession::launch_with_sessions_dir_env(
        Some(script_json.to_string()),
        None,
        None,
        Some(make_temp_repo("scripted-env")),
        &[],
        sessions_dir,
        env,
    ))
}

/// Like pty_session_in_repo, but with a custom HOME so the test can
/// populate .claude/skills/ (ecosystem path) before launch.
pub fn pty_session_with_home(repo: PathBuf, home: PathBuf, script_json: &str) -> PtySession {
    pty_session_inner(PtySession::launch_with_args(
        Some(script_json.to_string()),
        None,
        Some(home),
        Some(repo),
        &[],
    ))
}

/// Like pty_session_with_home, but removes any inherited debug fence bypass.
/// Callers must skip when an outer seatbelt prevents a nested fence.
#[cfg(target_os = "macos")]
pub fn pty_session_fenced_with_home(repo: PathBuf, home: PathBuf, script_json: &str) -> PtySession {
    pty_session_inner(PtySession::launch_fenced_with_home(home, repo, script_json))
}

/// Like pty_session_scripted, but the stub streams with an
/// inter-chunk delay so a run stays in-flight long enough to drive mid-run
/// keys and queue-state transitions. Used by the multi-agent Esc tests.
pub fn pty_session_slow_scripted(ms: u64, script_json: &str) -> PtySession {
    let sessions_dir = fresh_temp_dir("sessions");
    pty_session_inner(PtySession::launch_with_sessions_dir(
        Some(script_json.to_string()),
        Some(ms),
        None,
        Some(make_temp_repo("scripted-slow")),
        &[],
        sessions_dir,
    ))
}

fn pty_session_inner(mut s: PtySession) -> PtySession {
    assert!(
        s.wait_for("sign in to houyicoder", RENDER_TIMEOUT),
        "login screen should render; raw output: {:?}",
        s.output()
    );
    // '3' = local mode: skips auth, no network call even if a message is sent.
    s.send_key(&Key::Char('3'));
    // The login screen also renders the input placeholder, so it cannot prove
    // the local-mode key landed. The permission status bar is working-screen
    // only; retry the key once if the login screen is still standing.
    if !s.wait_for("auto mode on", RENDER_TIMEOUT)
        && s.screen().contents().contains("sign in to houyicoder")
    {
        s.send_key(&Key::Char('3'));
    }
    assert!(
        s.wait_for("auto mode on", RENDER_TIMEOUT),
        "working screen should render after local login:\n{}",
        s.output()
    );
    s
}

/// Run a slash command (with optional args) through the real palette path.
/// The palette accepts ascii-graphic chars + the space separator, so an
/// arg-taking command like "permissions git off" lands in the query as-is.
/// When the spaced query matches no palette entry, Enter falls through to
/// the raw-submit branch + ships the typed query as a slash command — so
/// arg-taking local commands are reachable end-to-end.
pub fn run_slash_command(s: &mut PtySession, cmd: &str) {
    s.send_key(&Key::Char('/'));
    // Latch on the effects, not on time: the popover's header proves the
    // slash was consumed by the running loop, and the echoed query proves
    // every character landed before Enter is sent. A command written in one
    // burst after the slash can otherwise be consumed before the popover
    // exists, and the pane it should open never appears.
    let _ = s.wait_for_screen("/ commands", RENDER_TIMEOUT);
    s.send_str(cmd);
    let prefix: String = cmd
        .chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .take(24)
        .collect();
    let _ = s.wait_for_screen(&format!("filter: {prefix}"), RENDER_TIMEOUT);
    s.send_key(&Key::Enter);
}

/// Invoke a skill by typing @skill:name + Enter (the skill activation prefix).
pub fn run_skill_command(s: &mut PtySession, name: &str) {
    s.send_str("@skill:");
    s.send_str(name);
    s.send_key(&Key::Enter);
}

/// Open the /permissions pane via the slash palette (the real path).
pub fn open_permissions(s: &mut PtySession) {
    s.send_key(&Key::Char('/'));
    s.send_str("permissions");
    s.send_key(&Key::Enter);
    assert!(
        s.wait_for("[Allow]", RENDER_TIMEOUT),
        "pane tab header should render"
    );
}

/// Tab to Workspace (default tab is Allow; 3 Rights → Workspace).
pub fn tab_to_workspace(s: &mut PtySession) {
    for _ in 0..3 {
        s.send_key(&Key::Right);
    }
    assert!(
        s.wait_for("[Workspace]", RENDER_TIMEOUT),
        "Workspace tab should be the focused one"
    );
}

/// One session over a real in-process server: the handoff the frontend is
/// wired with, the startup policy, and the serve loop's handle.
pub fn server_backed_handoff() -> (SessionHandoff, FrontendStartup, JoinHandle<()>) {
    let mut options = BuildRunnerOptions::default();
    options.home = Some(local_test_home());
    let bundle = build_runner(options);
    let wire_session = WireSessionId(bundle.session.to_string());
    let (c2s_tx, c2s_rx) = channel(16);
    let (s2c_tx, s2c_rx) = channel(16);
    let event_sequencer = EventSequencer::new();
    let mut runner = bundle.runner;
    event_sequencer.install_on(&mut runner);
    fleet_status_relay::spawn(
        bundle.bus.clone(),
        event_sequencer.clone(),
        shared_runtime().handle().clone(),
        CancellationToken::new(),
    );
    let startup_warnings = runner.drain_startup_warnings();
    let runner = Arc::new(runner);
    let server_io = FrameCarrier::new(s2c_tx, c2s_rx);
    let gate: Arc<DefaultModeGate> = bundle.gate;
    let server = Server::new_with_event_sequencer(runner, bundle.session, gate, event_sequencer)
        .with_settings_path(local_test_settings_path())
        .with_append_notify(bundle.append_notify);
    let serve = shared_runtime().spawn(async move {
        drop(server.serve(server_io).await);
    });
    let client = Client::new(Box::new(InProcTransport::from_halves(c2s_tx, s2c_rx)));
    let (tx, rx) = mpsc::channel::<SessionMessage>();
    let handoff = SessionHandoff {
        client,
        agent_tx: tx,
        agent_rx: rx,
        session: wire_session,
        model: "test-model".to_string(),
        trajectory_log: None,
        export_log: None,
        snapshot: None,
        session_catalog: None,
    };
    let startup = FrontendStartup {
        skip_login: false,
        startup_warnings,
        history_path: temp_history_path(),
    };
    (handoff, startup, serve)
}

/// A unique temp settings path for one in-process server, so a persist
/// writes the temp file instead of the developer's real config.
fn local_test_settings_path() -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    temp_dir().join(format!("houyi-settings-{}-{n}.json", process::id()))
}

/// A unique temp home, so the runner reads and writes user-level state there
/// instead of under the developer's home.
fn local_test_home() -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = temp_dir().join(format!("houyi-home-{}-{n}", process::id()));
    drop(fs::create_dir_all(&dir));
    dir
}

/// A unique prompt-history path, so one test never appends to another's file.
fn temp_history_path() -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    temp_dir().join(format!("houyi-history-{}-{n}.jsonl", process::id()))
}
