//! ResourceBreaker: aggregate resource circuit breaker for running processes.
//! Trips Open when the sliding-window CPU claim exceeds budget, the running
//! process count exceeds its cap, or one command exceeds its per-cmd budget N
//! consecutive times, then rejects new starts for the cool-down. Every state,
//! counter, and the CPU window live under one mutex, so a status read and the
//! enforcement decision see the same instant and never tear. A command's CPU
//! is prorated by how long it ran, so a slow multi-core build does not count
//! as one window's slam.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::time::Instant;

use crate::Admit;
use crate::BreakerConfig;
use crate::BreakerInner;
use crate::BreakerState;
use std::error::Error;
use std::fmt::Display;
use std::fmt::Formatter;

/// Trip reason for observability + TUI status.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::enum_variant_names,
    reason = "breaker state names follow the circuit-breaker convention"
)]
pub enum TripReason {
    /// Aggregate spawned CPU seconds exceeded the budget.
    AggregateCpuExceeded { used: u64, budget: u64 },
    /// In-flight spawned process count exceeded the cap.
    InFlightProcsExceeded { count: u32, cap: u32 },
    /// A single command exceeded its per-cmd budget N consecutive times.
    PerCmdBudgetExceeded { consecutive: u32, threshold: u32 },
}

impl Display for TripReason {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AggregateCpuExceeded { used, budget } => {
                write!(f, "AggregateCpuExceeded (used {used}s / budget {budget}s)")
            }
            Self::InFlightProcsExceeded { count, cap } => {
                write!(f, "InFlightProcsExceeded (count {count} / cap {cap})")
            }
            Self::PerCmdBudgetExceeded {
                consecutive,
                threshold,
            } => {
                write!(
                    f,
                    "PerCmdBudgetExceeded ({consecutive} consecutive / threshold {threshold})"
                )
            }
        }
    }
}

/// A permit for one spawn. It carries the probe generation when this call is
/// the single recovery probe, so its later end or cancel can be read as the
/// probe result rather than a straggler's. A caller that drops the permit
/// without recording an end leaks the probe lease until its time bound
/// elapses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpawnPermit {
    probe: Option<u64>,
}

impl SpawnPermit {
    /// Whether this call is the HalfOpen recovery probe.
    pub fn is_probe(&self) -> bool {
        self.probe.is_some()
    }

    /// The probe generation, when this call is the probe. Pass it back on the
    /// End or Cancel so an end from a superseded probe is ignored.
    pub fn probe_generation(&self) -> Option<u64> {
        self.probe
    }
}

/// A process lifecycle event the breaker aggregates. The variant says what is
/// starting or ending, so one record call replaces per-event method names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnEvent {
    /// One or more spawned processes began; counts toward the in-flight cap.
    Start { proc_count: u32 },
    /// A spawned command finished with its CPU usage and budget outcome.
    End {
        /// CPU seconds this command's process tree consumed.
        cpu_secs: u64,
        /// How many in-flight procs to release (mirrors the Start proc_count).
        proc_count: u32,
        /// Whether the command exceeded its per-cmd budget (e.g. wall timeout).
        exceeded_budget: bool,
        /// Wall-clock time the command ran. A command that ran longer than
        /// the CPU window did not spend its whole lifetime total inside that
        /// window, so its figure is prorated by the overlap.
        wall_elapsed: Duration,
        /// The probe generation when this command is the HalfOpen recovery
        /// probe, else None. Only the live probe's End may close or re-trip
        /// the breaker; a straggler's End, or a superseded probe's late End,
        /// says nothing about recovery.
        probe: Option<u64>,
    },
    /// A process was cancelled before it finished, so it carries no
    /// verdict. A cancelled live probe hands its lease back; a cancelled
    /// straggler does not touch the lease. Either way its CPU only files as
    /// a backstop when the breaker is Closed, and never counts as a failure.
    Cancel {
        /// CPU seconds the tree had burned when it was torn down.
        cpu_secs: u64,
        /// How many in-flight procs to release.
        proc_count: u32,
        /// Wall-clock time the command ran before the cancel.
        wall_elapsed: Duration,
        /// The probe generation when this command is the HalfOpen recovery
        /// probe, else None.
        probe: Option<u64>,
    },
}

/// Config for the aggregate resource breaker. Defaults are industrial-grade:
/// 600s of windowed CPU (ten cores held at full load for one full window
/// before it trips), 200 in-flight procs (fork-bomb backstop at the aggregate
/// level), 3 consecutive per-cmd budget exceed (consecutive-failure breaker
/// pattern), 30s cool-down.
#[derive(Debug, Clone)]
pub struct ResourceBreakerConfig {
    /// Max CPU seconds attributable to the sliding window.
    pub aggregate_cpu_budget_secs: u64,
    /// Length of the sliding window the CPU budget applies over.
    pub cpu_window: Duration,
    /// Max concurrent spawned processes (aggregate fork-bomb backstop).
    pub in_flight_proc_cap: u32,
    /// Consecutive per-cmd budget exceed before tripping.
    pub per_cmd_fail_threshold: u32,
    /// Cool-down before HalfOpen.
    pub cool_down: Duration,
}

impl Default for ResourceBreakerConfig {
    fn default() -> Self {
        Self {
            aggregate_cpu_budget_secs: 600,
            cpu_window: Duration::from_secs(60),
            in_flight_proc_cap: 200,
            per_cmd_fail_threshold: 3,
            cool_down: Duration::from_secs(30),
        }
    }
}

/// One consistent view of the breaker for status rendering and refusal
/// messages. Produced under a single lock, so the state, its cause, and the
/// remaining cool-down cannot disagree with each other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BreakerSnapshot {
    /// Closed, Open, or HalfOpen.
    pub state: BreakerState,
    /// The reason for the current (or most recent, until recovery) trip.
    pub trip_reason: Option<TripReason>,
    /// Remaining cool-down when Open and not yet elapsed; None otherwise.
    pub cool_down_remaining: Option<Duration>,
}

/// The error returned when the breaker refuses a spawn. Carries the cause and
/// the remaining cool-down so the message can tell a model what happened and
/// what to do instead of polling.
#[derive(Debug)]
pub struct ResourceBreakerOpen {
    /// Why the breaker tripped, when a cause was recorded.
    pub reason: Option<TripReason>,
    /// Remaining cool-down when Open; None when the refusal came from the
    /// probe lease or the cool-down had already elapsed.
    pub cool_down_remaining: Option<Duration>,
}

impl Display for ResourceBreakerOpen {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let cause = match &self.reason {
            Some(reason) => reason.to_string(),
            None => "resource budget exceeded".to_string(),
        };
        let mut message = format!("resource breaker open ({cause}");
        if let Some(remaining) = self.cool_down_remaining {
            let secs = remaining.as_secs_f64().ceil().max(1.0) as u64;
            message.push_str(&format!("; cool-down {secs}s remaining"));
        } else {
            message.push_str("; recovery probe running");
        }
        // The model has no sleep tool that is not itself a shell spawn, so a
        // bare countdown invites it to poll with bash on the next turn. Name
        // the alternative in the message the model actually reads.
        message.push_str(
            ". do not poll with shell commands during the cool-down; use non-shell tools, or finish the turn and tell the user",
        );
        message.push(')');
        f.write_str(&message)
    }
}

impl Error for ResourceBreakerOpen {}

/// The state one mutex guards: the pure breaker machine plus every aggregate
/// counter and the CPU window. Keeping them together makes a snapshot atomic.
struct ResourceInner {
    machine: BreakerInner,
    cpu_window: Duration,
    cpu_budget: u64,
    in_flight_cap: u32,
    per_cmd_threshold: u32,
    /// Windowed CPU samples, keyed by the instant the command ended.
    cpu_samples: VecDeque<(Instant, u64)>,
    in_flight_procs: u32,
    consecutive_cmd_fails: u32,
    last_trip_reason: Option<TripReason>,
}

impl ResourceInner {
    fn new(config: &ResourceBreakerConfig) -> Self {
        Self {
            // failure_threshold 1 because every caller of record_failure here
            // has already decided the aggregate crossed its limit.
            machine: BreakerInner::new(BreakerConfig {
                failure_threshold: 1,
                cool_down: config.cool_down,
            }),
            cpu_window: config.cpu_window,
            cpu_budget: config.aggregate_cpu_budget_secs,
            in_flight_cap: config.in_flight_proc_cap,
            per_cmd_threshold: config.per_cmd_fail_threshold,
            cpu_samples: VecDeque::new(),
            in_flight_procs: 0,
            consecutive_cmd_fails: 0,
            last_trip_reason: None,
        }
    }

    /// Drop samples that ended before the window opening.
    fn prune(&mut self, now: Instant) {
        let Some(cutoff) = now.checked_sub(self.cpu_window) else {
            return;
        };
        while let Some((at, _)) = self.cpu_samples.front() {
            if *at < cutoff {
                self.cpu_samples.pop_front();
            } else {
                break;
            }
        }
    }

    fn window_cpu(&self) -> u64 {
        self.cpu_samples.iter().map(|(_, cpu)| *cpu).sum()
    }

    fn refusal(&self, now: Instant) -> ResourceBreakerOpen {
        ResourceBreakerOpen {
            reason: self.last_trip_reason.clone(),
            cool_down_remaining: self.machine.cool_down_remaining(now),
        }
    }

    fn try_acquire_at(&mut self, now: Instant) -> Result<SpawnPermit, ResourceBreakerOpen> {
        self.prune(now);
        match self.machine.admit(now) {
            Admit::Refused => Err(self.refusal(now)),
            Admit::Probe(generation) => Ok(SpawnPermit {
                probe: Some(generation),
            }),
            Admit::Normal => Ok(SpawnPermit { probe: None }),
        }
    }

    fn snapshot_at(&mut self, now: Instant) -> BreakerSnapshot {
        self.prune(now);
        BreakerSnapshot {
            state: self.machine.state,
            trip_reason: self.last_trip_reason.clone(),
            cool_down_remaining: self.machine.cool_down_remaining(now),
        }
    }

    fn record_at(&mut self, now: Instant, event: SpawnEvent) {
        match event {
            SpawnEvent::Start { proc_count } => {
                self.in_flight_procs = self.in_flight_procs.saturating_add(proc_count);
                if self.in_flight_procs > self.in_flight_cap {
                    self.trip(
                        now,
                        TripReason::InFlightProcsExceeded {
                            count: self.in_flight_procs,
                            cap: self.in_flight_cap,
                        },
                    );
                }
            }
            SpawnEvent::End {
                cpu_secs,
                proc_count,
                exceeded_budget,
                wall_elapsed,
                probe,
            } => {
                self.in_flight_procs = self.in_flight_procs.saturating_sub(proc_count);
                let effective = effective_cpu_secs(cpu_secs, wall_elapsed, self.cpu_window);
                match self.machine.state {
                    // A command that started before the trip and ends inside
                    // the cool-down is a straggler: release its slot and stop
                    // there. Its ending says nothing about whether the load
                    // recovered, and must not close, extend, or re-trip the
                    // breaker the trip already decided.
                    BreakerState::Open => {}
                    // Only the live probe decides recovery. A straggler's
                    // End landing during HalfOpen is ignored, exactly as it is
                    // while Open, and so is a late End from a probe that was
                    // superseded after its lease expired. Without this
                    // identity check a background command finishing while the
                    // probe runs would be read as the probe result and could
                    // close the breaker on the wrong call.
                    BreakerState::HalfOpen if self.machine.is_live_probe(probe) => {
                        self.end_probe(now, effective, exceeded_budget);
                    }
                    BreakerState::HalfOpen => {}
                    BreakerState::Closed => {
                        if exceeded_budget {
                            self.consecutive_cmd_fails =
                                self.consecutive_cmd_fails.saturating_add(1);
                            if self.consecutive_cmd_fails >= self.per_cmd_threshold {
                                self.trip(
                                    now,
                                    TripReason::PerCmdBudgetExceeded {
                                        consecutive: self.consecutive_cmd_fails,
                                        threshold: self.per_cmd_threshold,
                                    },
                                );
                                return;
                            }
                        } else {
                            self.consecutive_cmd_fails = 0;
                        }
                        self.file_window_cpu(now, effective);
                    }
                }
            }
            SpawnEvent::Cancel {
                cpu_secs,
                proc_count,
                wall_elapsed,
                probe,
            } => {
                // A user cancel is not a budget failure, so it never bumps the
                // consecutive counter. Its burned CPU only files as a backstop
                // while Closed. A cancelled probe hands its lease back so the
                // next caller can probe; a cancelled straggler leaves the live
                // probe's lease alone.
                self.in_flight_procs = self.in_flight_procs.saturating_sub(proc_count);
                let effective = effective_cpu_secs(cpu_secs, wall_elapsed, self.cpu_window);
                match self.machine.state {
                    BreakerState::Open => {}
                    BreakerState::HalfOpen if self.machine.is_live_probe(probe) => {
                        self.machine.abandon_probe();
                    }
                    BreakerState::HalfOpen => {}
                    BreakerState::Closed => self.file_window_cpu(now, effective),
                }
            }
        }
    }

    /// File a finished command's effective CPU into the sliding window and
    /// trip if the window total crosses the budget. Only the Closed path files
    /// a sample, so a success here is already the steady state.
    fn file_window_cpu(&mut self, now: Instant, effective: u64) {
        self.cpu_samples.push_back((now, effective));
        self.prune(now);
        let used = self.window_cpu();
        if used > self.cpu_budget {
            self.trip(
                now,
                TripReason::AggregateCpuExceeded {
                    used,
                    budget: self.cpu_budget,
                },
            );
        }
    }

    fn trip(&mut self, now: Instant, reason: TripReason) {
        self.last_trip_reason = Some(reason);
        self.machine.record_failure(now);
        // A trip is a hard boundary. The per-command failure count must not
        // carry across it, or a couple of over-budget commands before a trip
        // would make the next single failure trip again after recovery.
        self.consecutive_cmd_fails = 0;
    }

    /// The single HalfOpen probe returned. A probe that ran clean and stayed
    /// inside the budget proves recovery: close the breaker, clear the cause,
    /// and drop the old window so a stale total cannot re-trip later. A probe
    /// that overran the budget proves the opposite, so it re-opens. A probe
    /// cancelled mid-flight hands the slot back without a verdict, so the next
    /// caller probes again.
    fn end_probe(&mut self, now: Instant, effective: u64, exceeded_budget: bool) {
        // The probe already had its single chance. Any budget signal fails it,
        // but the cause must match what happened: a command that overran its
        // own budget is a per-command overrun, not an aggregate one, even when
        // proration folds its window share under the aggregate budget.
        if exceeded_budget {
            self.consecutive_cmd_fails = self.consecutive_cmd_fails.saturating_add(1);
            self.trip(
                now,
                TripReason::PerCmdBudgetExceeded {
                    consecutive: self.consecutive_cmd_fails,
                    threshold: self.per_cmd_threshold,
                },
            );
            return;
        }
        if effective > self.cpu_budget {
            self.trip(
                now,
                TripReason::AggregateCpuExceeded {
                    used: effective,
                    budget: self.cpu_budget,
                },
            );
            return;
        }
        self.machine.record_success();
        self.cpu_samples.clear();
        self.last_trip_reason = None;
        self.consecutive_cmd_fails = 0;
    }
}

/// The CPU seconds a finished command contributes to the window. A command
/// that ran longer than one window earns at most the window's worth, scaled
/// by the fraction of the window it overlapped: a hand-killed long build must
/// not dump its lifetime total into the last minute. A command that ran
/// inside one window is counted in full, which is the runaway shape this
/// breaker exists to catch.
fn effective_cpu_secs(cpu_secs: u64, wall_elapsed: Duration, window: Duration) -> u64 {
    if wall_elapsed > window && window > Duration::ZERO {
        let scaled = (cpu_secs as f64) * (window.as_secs_f64() / wall_elapsed.as_secs_f64());
        scaled.ceil() as u64
    } else {
        cpu_secs
    }
}

/// Aggregate resource circuit breaker. Share across tasks via
/// Arc<ResourceBreaker>. Open/Closed/HalfOpen plus every counter live under
/// one mutex, so try_acquire and snapshot each see a single consistent state.
pub struct ResourceBreaker {
    inner: Mutex<ResourceInner>,
}

impl ResourceBreaker {
    /// Create with config.
    pub fn new(config: ResourceBreakerConfig) -> Self {
        Self {
            inner: Mutex::new(ResourceInner::new(&config)),
        }
    }

    fn with_inner<T>(&self, read: impl FnOnce(&mut ResourceInner) -> T) -> T {
        let mut inner = self.inner.lock().expect("resource breaker mutex");
        read(&mut inner)
    }

    /// Check whether a new spawn is allowed. Returns a permit carrying whether
    /// this call is the single HalfOpen probe, or an error if the breaker is
    /// Open (cool-down active) or its probe is in flight. Call before spawning,
    /// and pass the probe flag back on the End or Cancel event.
    pub fn try_acquire(&self) -> Result<SpawnPermit, ResourceBreakerOpen> {
        self.with_inner(|inner| inner.try_acquire_at(Instant::now()))
    }

    /// Record a spawn lifecycle event. Start increments in-flight procs
    /// (trips immediately if the cap is exceeded). End releases in-flight,
    /// files the command's prorated CPU in the window (trips if the window
    /// total is over budget), and tracks consecutive per-cmd budget
    /// exceedance (trips after N). A clean End from the HalfOpen probe
    /// recovers the breaker and clears the window.
    pub fn record(&self, event: SpawnEvent) {
        self.with_inner(|inner| inner.record_at(Instant::now(), event));
    }

    /// Current breaker state (Closed / Open / HalfOpen).
    pub fn state(&self) -> BreakerState {
        self.snapshot().state
    }

    /// The last trip reason (for TUI status + event emission). None if never
    /// tripped or has recovered.
    pub fn trip_reason(&self) -> Option<TripReason> {
        self.snapshot().trip_reason
    }

    /// Remaining cool-down when Open; None when Closed / HalfOpen / past the
    /// cool-down. Read-only: reading it does not probe.
    pub fn cool_down_remaining(&self) -> Option<Duration> {
        self.snapshot().cool_down_remaining
    }

    /// One atomic view of state, cause, and cool-down. Reading them through
    /// separate calls could combine a fresh state with a stale cause.
    pub fn snapshot(&self) -> BreakerSnapshot {
        self.with_inner(|inner| inner.snapshot_at(Instant::now()))
    }

    /// Wrap in Arc for sharing across tasks.
    pub fn shared(self) -> Arc<Self> {
        Arc::new(self)
    }
}

#[cfg(test)]
mod tests;
