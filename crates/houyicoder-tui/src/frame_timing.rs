//! Frame render timing workload. Ignored by default; run it via
//! make benchmark tui. Raw per-frame durations and percentile summaries
//! land under target/measurements/tui.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ratatui::{Terminal, backend::TestBackend};

use crate::composition::app as default_app;
use crate::records::{TeammateView, ToolOutcome, TranscriptLine};
use crate::state::{App, Screen};
use crate::transcript::rows::NamedRows;
use crate::view::draw;
use std::env::consts::ARCH;
use std::env::consts::OS;
use std::env::var;
use std::fs::create_dir_all;
use std::fs::write;
use std::path::Path;

const SIZES: &[(u16, u16)] = &[(40, 16), (80, 24), (160, 48)];
const SCALES: &[usize] = &[100, 1000, 10000];
const WARMUP: usize = 50;
const SAMPLES: usize = 300;
/// How many large diff rows the big-diff workload holds; a history long enough
/// that scrolling moves new diff rows into the viewport.
const DIFF_ROWS: usize = 400;

struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 16
    }
}

fn word(lcg: &mut Lcg, len: usize) -> String {
    (0..len)
        .map(|_| char::from(b'a' + (lcg.next() % 26) as u8))
        .collect()
}

fn synth_lines(n: usize, seed: u64) -> Vec<TranscriptLine> {
    let mut lcg = Lcg(seed);
    let mut lines = Vec::with_capacity(n);
    for i in 0..n {
        match lcg.next() % 10 {
            0..=1 => lines.push(TranscriptLine::User(format!(
                "user task {}: {} {} {}",
                i,
                word(&mut lcg, 8),
                word(&mut lcg, 6),
                word(&mut lcg, 10)
            ))),
            2..=4 => lines.push(TranscriptLine::Agent(format!(
                "answer {}: {} {} {} {}",
                i,
                word(&mut lcg, 12),
                word(&mut lcg, 8),
                word(&mut lcg, 14),
                word(&mut lcg, 6)
            ))),
            5 => lines.push(TranscriptLine::Thinking {
                text: format!("reasoning {}: {}", i, word(&mut lcg, 20)),
            }),
            6..=7 => lines.push(TranscriptLine::Tool {
                name: "Read".into(),
                tool: "read".into(),
                status: word(&mut lcg, 5),
                invocation: format!("src/{}.rs", word(&mut lcg, 6)),
                outcome: if lcg.next().is_multiple_of(4) {
                    ToolOutcome::Error
                } else {
                    ToolOutcome::Success
                },
                call_id: format!("call-{i}"),
                background_task: None,
                body: format!(
                    "{} {}\n{}",
                    word(&mut lcg, 10),
                    word(&mut lcg, 30),
                    word(&mut lcg, 20)
                ),
                is_diff: lcg.next().is_multiple_of(3),
            }),
            _ => lines.push(TranscriptLine::System(format!(
                "system {}: {}",
                i,
                word(&mut lcg, 10)
            ))),
        }
    }
    lines
}

/// A transcript of large diffs: each result row carries a unified diff body of
/// many change sections of real Rust code, the shape that makes the lazy
/// per-viewport highlight and the two-generation render cache earn their keep.
/// The body opens with the summary line the diff planner expects before any
/// change section, so the rows colour as a structured diff rather than falling
/// back to plain text. Scrolling such a history moves new diff rows through the
/// viewport, which is the workload this measures.
fn large_diff_lines(n: usize) -> Vec<TranscriptLine> {
    let mut lines = Vec::with_capacity(n);
    for i in 0..n {
        let mut body = String::from("Added 8 lines, removed 8 lines\n");
        for h in 0..4u32 {
            let start = h * 20 + 1;
            body.push_str(&format!(
                "@@ -{start},8 +{start},9 @@ fn handler_{h}(input: &str) -> usize {{\n"
            ));
            for l in 0..8u32 {
                body.push_str(&format!(
                    "     let value_{l}: usize = compute(&input, {l});\n"
                ));
            }
            body.push_str("-    let old = legacy_call(&input);\n");
            body.push_str("+    let new = modern_call(&input, \"delta\")?;\n");
        }
        lines.push(TranscriptLine::Tool {
            name: "result".into(),
            tool: "edit".into(),
            status: "ok".into(),
            invocation: format!("src/mod_{i}.rs"),
            outcome: ToolOutcome::Success,
            call_id: format!("diff-{i}"),
            background_task: None,
            body,
            is_diff: true,
        });
    }
    lines
}

fn corpus_hash() -> String {
    // FNV-1a over the rendered parameters: stable across toolchains, unlike
    // the std default hasher, so the corpus id keeps comparing across runs.
    // Both constants are the FNV-1a 64 spec's offset basis and prime.
    let text = format!("{SIZES:?}{SCALES:?}{WARMUP}{SAMPLES}{DIFF_ROWS}");
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn percentile(samples: &[Duration], pct: f64) -> Duration {
    let mut sorted: Vec<Duration> = samples.to_vec();
    sorted.sort();
    let idx = ((sorted.len() as f64 - 1.0) * pct).round() as usize;
    sorted[idx]
}

fn git_sha() -> String {
    var("HOUYI_GIT_SHA").unwrap_or_else(|_| "unknown".into())
}

fn run_id() -> String {
    // The dispatcher passes a readable date-sha id; a bare cargo run falls
    // back to the epoch second so repeat runs never overwrite each other.
    var("HOUYI_BENCH_RUN_ID").unwrap_or_else(|_| {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_secs();
        format!("{ts}-unknown")
    })
}

fn render(app: &App, area: (u16, u16)) -> Duration {
    let backend = TestBackend::new(area.0, area.1);
    let mut term = Terminal::new(backend).expect("backend");
    let start = Instant::now();
    draw(&mut term.get_frame(), app);
    start.elapsed()
}

fn record(
    run_dir: &Path,
    scenario: &str,
    area: (u16, u16),
    scale: usize,
    durations: &[Duration],
    rebuilds: u64,
) {
    let p50 = percentile(durations, 0.50);
    let p95 = percentile(durations, 0.95);
    let p99 = percentile(durations, 0.99);
    let max = durations.iter().copied().max().unwrap_or_default();
    println!(
        "{scenario:10} {area:?} scale={scale:5} n={} p50={p50:?} p95={p95:?} p99={p99:?} max={max:?} rebuilds={rebuilds}",
        durations.len()
    );
    let stem = format!("{scenario}-{}x{}-{}", area.0, area.1, scale);
    let raw: String = durations
        .iter()
        .map(|d| format!("{}\n", d.as_micros()))
        .collect();
    write(run_dir.join(format!("{stem}.durations_us.txt")), raw).expect("write raw durations");
    let row = format!(
        "{scenario},{},{},{},{},{},{},{},{},{}\n",
        area.0,
        area.1,
        scale,
        durations.len(),
        p50.as_micros(),
        p95.as_micros(),
        p99.as_micros(),
        max.as_micros(),
        rebuilds
    );
    write(run_dir.join(format!("{stem}.csv")), row).expect("write summary");
}

/// Counts frames that rebuilt the transcript row cache. The cache rebuilds
/// exactly when it does not already hold the key the frame will build, so the
/// count is read from the cache rather than from a counter beside it.
struct RebuildWatch {
    count: u64,
}

impl RebuildWatch {
    fn new() -> Self {
        Self { count: 0 }
    }

    /// Call before the frame: whether this frame will rebuild.
    fn before_frame(&mut self, app: &App, width: u16) {
        if app.ui.renderer.slots.rebuilds_for(app, width) {
            self.count += 1;
        }
    }
}

#[test]
#[ignore = "measurement workload; run via make benchmark tui"]
#[expect(clippy::too_many_lines, reason = "flat sweep is easier to audit")]
fn test_frame_timing_benchmark() {
    let sha = git_sha();
    let run_dir = Path::new("target/measurements/tui").join(run_id());
    create_dir_all(&run_dir).expect("measurements dir");
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    write(
        run_dir.join("meta.txt"),
        format!(
            "sha={sha}\nprofile={profile}\nos={}\ncpu={}\ncorpus_hash={}\nsizes={SIZES:?}\nscales={SCALES:?}\nwarmup={WARMUP}\nsamples={SAMPLES}\n",
            OS,
            ARCH,
            corpus_hash()
        ),
    )
    .expect("meta");

    for &scale in SCALES {
        let lines = synth_lines(scale, 0xC0FFEE);
        for &area in SIZES {
            // Idle: redraw the same history; the cache should not rebuild.
            let mut app = default_app();
            app.ui.navigation.screen = Screen::Working;
            app.sessions.current.transcript = lines.clone().into();
            app.sessions.current.transcript.bump_revision();
            render(&app, area);
            let mut durations = Vec::with_capacity(SAMPLES);
            for _ in 0..WARMUP {
                render(&app, area);
            }
            let mut watch = RebuildWatch::new();
            for _ in 0..SAMPLES {
                watch.before_frame(&app, area.0);
                durations.push(render(&app, area));
            }
            record(&run_dir, "idle", area, scale, &durations, watch.count);

            // Streaming at realistic token rates.
            for rate in [100usize, 500, 2000] {
                let per_frame = (rate / 60).max(1);
                let mut app = default_app();
                app.ui.navigation.screen = Screen::Working;
                app.sessions.current.transcript = lines.clone().into();
                app.sessions.current.transcript.bump_revision();
                let mut lcg = Lcg(0xFEED + rate as u64);
                render(&app, area);
                let mut watch = RebuildWatch::new();
                let mut durations = Vec::with_capacity(100);
                for i in 0..100 {
                    for t in 0..per_frame {
                        app.sessions
                            .current
                            .transcript
                            .push(TranscriptLine::Agent(format!(
                                "tok {i}-{t}: {} {}",
                                word(&mut lcg, 8),
                                word(&mut lcg, 12)
                            )));
                    }
                    app.sessions.current.transcript.bump_revision();
                    watch.before_frame(&app, area.0);
                    durations.push(render(&app, area));
                }
                record(
                    &run_dir,
                    &format!("stream@{rate}tokps"),
                    area,
                    scale,
                    &durations,
                    watch.count,
                );
            }

            // Search: a frozen snapshot view.
            let mut app = default_app();
            app.ui.navigation.screen = Screen::Working;
            app.sessions.current.transcript = lines.clone().into();
            app.ui
                .transcript_view
                .replace_corpus_rows(NamedRows::from_lines(lines.clone()));
            app.sessions.current.transcript.bump_revision();
            render(&app, area);
            let mut durations = Vec::with_capacity(100);
            for _ in 0..WARMUP.min(10) {
                render(&app, area);
            }
            let mut watch = RebuildWatch::new();
            for _ in 0..100 {
                watch.before_frame(&app, area.0);
                durations.push(render(&app, area));
            }
            record(&run_dir, "search", area, scale, &durations, watch.count);
        }
    }

    // Startup: time App construction over a synthetic history plus the first
    // frame. Disk load and service spawn are out of scope here.
    for &scale in SCALES {
        let lines = synth_lines(scale, 0xBEEF);
        let mut durations = Vec::with_capacity(20);
        let mut rebuilds = 0u64;
        for _ in 0..20 {
            let start = Instant::now();
            let mut app = default_app();
            app.ui.navigation.screen = Screen::Working;
            app.sessions.current.transcript = lines.clone().into();
            app.sessions.current.transcript.bump_revision();
            let mut watch = RebuildWatch::new();
            watch.before_frame(&app, 80);
            render(&app, (80, 24));
            rebuilds += watch.count;
            durations.push(start.elapsed());
        }
        record(&run_dir, "startup", (80, 24), scale, &durations, rebuilds);
    }

    // Resize: cycling sizes. Width is part of the cache key, so each frame
    // invalidates on its own; the version bump keeps the loop uniform with
    // the streaming scenarios.
    let lines = synth_lines(1000, 0x5EED);
    let mut app = default_app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.transcript = lines.clone().into();
    app.sessions.current.transcript.bump_revision();
    render(&app, (80, 24));
    let mut watch = RebuildWatch::new();
    let mut durations = Vec::with_capacity(150);
    for i in 0..150 {
        let area = SIZES[i % SIZES.len()];
        app.sessions.current.transcript.bump_revision();
        watch.before_frame(&app, area.0);
        durations.push(render(&app, area));
    }
    record(&run_dir, "resize", (80, 24), 1000, &durations, watch.count);

    // Fold: toggling an expanded tool-result group between frames.
    let mut watch = RebuildWatch::new();
    let mut durations = Vec::with_capacity(100);
    for i in 0..100usize {
        // Even frames expand a group, the next odd frame collapses the same
        // one, so the expanded set truly toggles instead of only growing.
        let call_id = format!("call-{}", 6 + ((i / 2) % 200));
        app.ui.transcript_view.toggle_result(call_id);
        app.sessions.current.transcript.bump_revision();
        watch.before_frame(&app, 80);
        durations.push(render(&app, (80, 24)));
    }
    record(&run_dir, "fold", (80, 24), 1000, &durations, watch.count);

    // Parent/child: a teammate view with its own child transcript.
    let mut app = default_app();
    app.ui.navigation.screen = Screen::Working;
    app.ui.teammate_view = Some(TeammateView {
        child_sid: "c1".into(),
        ..Default::default()
    });
    app.ui.teammate_view.as_mut().unwrap().transcript = synth_lines(1000, 0xFADE);
    app.sessions.current.transcript = synth_lines(1000, 0xC0FFEE).into();
    app.sessions.current.transcript.bump_revision();
    render(&app, (80, 24));
    let mut watch = RebuildWatch::new();
    let mut durations = Vec::with_capacity(100);
    for _ in 0..100 {
        watch.before_frame(&app, 80);
        durations.push(render(&app, (80, 24)));
    }
    record(
        &run_dir,
        "parent-child",
        (80, 24),
        1000,
        &durations,
        watch.count,
    );

    // Large diff: a history of large diffs of real Rust code, tool groups open
    // so each change section colours. One record scrolls a line at a time so
    // new diff rows enter the viewport and the lazy highlight runs; the other
    // is a completed screen streamed upon while scrolled back, the talking case.
    let diff_lines = large_diff_lines(DIFF_ROWS);
    let mut app = default_app();
    app.ui.navigation.screen = Screen::Working;
    app.ui.verbose = true;
    app.sessions.current.transcript = diff_lines.clone().into();
    app.sessions
        .current
        .transcript
        .current_turn_mut()
        .line_index = diff_lines.len();
    app.sessions.current.transcript.bump_revision();
    render(&app, (160, 48));
    // A structured diff colours rows through the render cache; zero runs means
    // the corpus parsed as plain text and the whole workload measured nothing.
    assert!(
        app.ui.renderer.lines.borrow().diff_colour_runs() > 0,
        "the large-diff corpus must colour at least one diff block"
    );

    // diff-scroll: a line at a time, so new diff rows cross into view.
    let mut watch = RebuildWatch::new();
    let mut durations = Vec::with_capacity(100);
    for _ in 0..100 {
        app.scroll_transcript_line_up(1);
        watch.before_frame(&app, 160);
        durations.push(render(&app, (160, 48)));
        assert!(
            app.ui
                .renderer
                .slots
                .holds_prefix(&app.ui.renderer.slots.prefix_key(&app, 160)),
            "the frozen prefix of diff rows is reused across stream appends"
        );
    }
    record(
        &run_dir,
        "diff-scroll",
        (160, 48),
        diff_lines.len(),
        &durations,
        watch.count,
    );

    // diff-stream: scrolled back into the diff history, an answer streams in
    // below while the viewport stays parked. The stored diff rows are reused;
    // only the live tail changes.
    let mut app = default_app();
    app.ui.navigation.screen = Screen::Working;
    app.ui.verbose = true;
    app.sessions.current.transcript = diff_lines.clone().into();
    app.sessions.current.transcript.bump_revision();
    render(&app, (160, 48));
    // The stream case's history must colour its diff rows too: a corpus or
    // planner regression here would otherwise time a plain-text screen. Each
    // diff case asserts its own colour so one cannot mask the other.
    assert!(
        app.ui.renderer.lines.borrow().diff_colour_runs() > 0,
        "the diff-stream history must colour at least one diff block"
    );
    for _ in 0..40 {
        app.scroll_transcript_line_up(1);
    }
    let mut lcg = Lcg(0xD1FF);
    let mut watch = RebuildWatch::new();
    let mut durations = Vec::with_capacity(100);
    for i in 0..100 {
        app.sessions
            .current
            .transcript
            .push(TranscriptLine::Agent(format!(
                "tok {i}: {} {}",
                word(&mut lcg, 8),
                word(&mut lcg, 12)
            )));
        app.sessions.current.transcript.bump_revision();
        watch.before_frame(&app, 160);
        durations.push(render(&app, (160, 48)));
    }
    record(
        &run_dir,
        "diff-stream",
        (160, 48),
        diff_lines.len(),
        &durations,
        watch.count,
    );

    println!("raw samples: {}", run_dir.display());
}
