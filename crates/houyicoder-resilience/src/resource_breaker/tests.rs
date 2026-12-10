//! The resource breaker: thresholds, windowed CPU proration, the single-probe
//! lease, recovery, and the refusal text. Time is injected as an Instant into
//! the pure inner, so no test sleeps.

use super::*;

fn config() -> ResourceBreakerConfig {
    ResourceBreakerConfig::default()
}

fn end_clean(b: &ResourceBreaker, cpu_secs: u64) {
    b.record(SpawnEvent::End {
        cpu_secs,
        proc_count: 1,
        exceeded_budget: false,
        wall_elapsed: Duration::from_secs(1),
        probe: None,
    });
}

/// Drive the breaker's virtual clock by producing a refusal snapshot at a
/// chosen instant. Tests exercise the pure inner directly so the cool-down can
/// be crossed without touching the wall clock.
fn inner(config: ResourceBreakerConfig) -> ResourceInner {
    ResourceInner::new(&config)
}

#[test]
fn test_config_default_industrial() {
    let c = ResourceBreakerConfig::default();
    assert_eq!(c.aggregate_cpu_budget_secs, 600);
    assert_eq!(c.cpu_window, Duration::from_secs(60));
    assert_eq!(c.in_flight_proc_cap, 200);
    assert_eq!(c.per_cmd_fail_threshold, 3);
    assert_eq!(c.cool_down, Duration::from_secs(30));
}

#[test]
fn test_clean_cmds_dont_trip() {
    let b = ResourceBreaker::new(config());
    for _ in 0..10 {
        b.record(SpawnEvent::Start { proc_count: 1 });
        end_clean(&b, 5);
    }
    assert_eq!(b.state(), BreakerState::Closed);
    assert!(b.trip_reason().is_none());
}

#[test]
fn test_aggregate_cpu_trips() {
    let b = ResourceBreaker::new(ResourceBreakerConfig {
        aggregate_cpu_budget_secs: 10,
        ..config()
    });
    b.record(SpawnEvent::Start { proc_count: 1 });
    end_clean(&b, 11);
    assert_eq!(b.state(), BreakerState::Open);
    assert!(matches!(
        b.trip_reason(),
        Some(TripReason::AggregateCpuExceeded {
            used: 11,
            budget: 10
        })
    ));
}

#[test]
fn test_active_procs_trip() {
    let b = ResourceBreaker::new(ResourceBreakerConfig {
        in_flight_proc_cap: 5,
        ..config()
    });
    b.record(SpawnEvent::Start { proc_count: 6 });
    assert_eq!(b.state(), BreakerState::Open);
    assert!(matches!(
        b.trip_reason(),
        Some(TripReason::InFlightProcsExceeded { count: 6, cap: 5 })
    ));
}

#[test]
fn test_consecutive_per_cmd_fail() {
    let b = ResourceBreaker::new(config());
    for _ in 0..2 {
        b.record(SpawnEvent::Start { proc_count: 1 });
        b.record(SpawnEvent::End {
            cpu_secs: 1,
            proc_count: 1,
            exceeded_budget: true,
            wall_elapsed: Duration::from_secs(1),
            probe: None,
        });
        assert_eq!(b.state(), BreakerState::Closed);
    }
    b.record(SpawnEvent::Start { proc_count: 1 });
    b.record(SpawnEvent::End {
        cpu_secs: 1,
        proc_count: 1,
        exceeded_budget: true,
        wall_elapsed: Duration::from_secs(1),
        probe: None,
    });
    assert_eq!(b.state(), BreakerState::Open);
    assert!(matches!(
        b.trip_reason(),
        Some(TripReason::PerCmdBudgetExceeded {
            consecutive: 3,
            threshold: 3
        })
    ));
}

#[test]
fn test_success_resets_consecutive() {
    let b = ResourceBreaker::new(config());
    for _ in 0..2 {
        b.record(SpawnEvent::End {
            cpu_secs: 1,
            proc_count: 1,
            exceeded_budget: true,
            wall_elapsed: Duration::from_secs(1),
            probe: None,
        });
    }
    end_clean(&b, 1);
    b.record(SpawnEvent::End {
        cpu_secs: 1,
        proc_count: 1,
        exceeded_budget: true,
        wall_elapsed: Duration::from_secs(1),
        probe: None,
    });
    assert_eq!(b.state(), BreakerState::Closed);
}

#[test]
fn test_open_rejects_acquire() {
    let b = ResourceBreaker::new(ResourceBreakerConfig {
        aggregate_cpu_budget_secs: 1,
        ..config()
    });
    end_clean(&b, 2);
    assert!(b.try_acquire().is_err());
}

#[test]
fn test_cpu_trip_recovers_cleanly() {
    let cfg = ResourceBreakerConfig {
        aggregate_cpu_budget_secs: 10,
        ..config()
    };
    let mut state = inner(cfg.clone());
    let t0 = Instant::now();
    state.record_at(
        t0,
        SpawnEvent::End {
            cpu_secs: 20,
            proc_count: 1,
            exceeded_budget: false,
            wall_elapsed: Duration::from_secs(1),
            probe: None,
        },
    );
    assert_eq!(state.machine.state, BreakerState::Open);

    // Cross the cool-down, then run one clean probe.
    let after_cool = t0 + cfg.cool_down + Duration::from_secs(1);
    let permit = state.try_acquire_at(after_cool).expect("probe admitted");
    assert_eq!(state.machine.state, BreakerState::HalfOpen);
    state.record_at(
        after_cool,
        SpawnEvent::End {
            cpu_secs: 3,
            proc_count: 1,
            exceeded_budget: false,
            wall_elapsed: Duration::from_secs(1),
            probe: permit.probe_generation(),
        },
    );

    assert_eq!(state.machine.state, BreakerState::Closed);
    assert!(state.last_trip_reason.is_none());
    // Every later acquire passes: recovery is not a one-shot window.
    for _ in 0..5 {
        assert!(state.try_acquire_at(after_cool).is_ok());
    }
}

#[test]
fn test_superseded_probe_end_ignored() {
    let cfg = ResourceBreakerConfig {
        aggregate_cpu_budget_secs: 10,
        ..config()
    };
    let mut state = inner(cfg.clone());
    let t0 = Instant::now();
    state.record_at(
        t0,
        SpawnEvent::End {
            cpu_secs: 20,
            proc_count: 1,
            exceeded_budget: false,
            wall_elapsed: Duration::from_secs(1),
            probe: None,
        },
    );
    // Probe A is admitted but never reports; its lease expires, so probe B is
    // admitted a cool-down later. A's late End must not be read as B's result.
    let probe_a = t0 + cfg.cool_down + Duration::from_secs(1);
    let permit_a = state.try_acquire_at(probe_a).expect("probe A admitted");
    let probe_b = probe_a + cfg.cool_down + Duration::from_secs(1);
    let _permit_b = state.try_acquire_at(probe_b).expect("probe B admitted");
    state.record_at(
        probe_b,
        SpawnEvent::End {
            cpu_secs: 1,
            proc_count: 1,
            exceeded_budget: false,
            wall_elapsed: Duration::from_secs(1),
            probe: permit_a.probe_generation(),
        },
    );
    assert_eq!(
        state.machine.state,
        BreakerState::HalfOpen,
        "a superseded probe's late End does not close the breaker"
    );
}

#[test]
fn test_long_build_prorates_window() {
    // Eight-plus minutes of a many-core build killed by hand: 700 CPU seconds
    // over 600 wall seconds is only a 60s window's worth of ~70.
    assert_eq!(
        effective_cpu_secs(700, Duration::from_secs(600), Duration::from_secs(60)),
        70
    );
    let b = ResourceBreaker::new(config());
    b.record(SpawnEvent::End {
        cpu_secs: 700,
        proc_count: 1,
        exceeded_budget: false,
        wall_elapsed: Duration::from_secs(600),
        probe: None,
    });
    assert_eq!(b.state(), BreakerState::Closed);

    // A tree that saturates the cores inside one window counts in full and
    // trips immediately.
    let b = ResourceBreaker::new(config());
    b.record(SpawnEvent::End {
        cpu_secs: 650,
        proc_count: 1,
        exceeded_budget: false,
        wall_elapsed: Duration::from_secs(40),
        probe: None,
    });
    assert_eq!(b.state(), BreakerState::Open);
    assert!(matches!(
        b.trip_reason(),
        Some(TripReason::AggregateCpuExceeded {
            used: 650,
            budget: 600
        })
    ));
}

#[test]
fn test_cpu_window_evicts_old() {
    let cfg = ResourceBreakerConfig {
        aggregate_cpu_budget_secs: 100,
        ..config()
    };
    let mut state = inner(cfg);
    let t0 = Instant::now();
    // 60 CPU seconds at t0, then another 60 late enough that the first sample
    // has slid out of the 60s window before the second lands.
    state.record_at(
        t0,
        SpawnEvent::End {
            cpu_secs: 60,
            proc_count: 1,
            exceeded_budget: false,
            wall_elapsed: Duration::from_secs(1),
            probe: None,
        },
    );
    assert_eq!(state.machine.state, BreakerState::Closed);
    let later = t0 + Duration::from_secs(61);
    state.record_at(
        later,
        SpawnEvent::End {
            cpu_secs: 60,
            proc_count: 1,
            exceeded_budget: false,
            wall_elapsed: Duration::from_secs(1),
            probe: None,
        },
    );
    assert_eq!(state.machine.state, BreakerState::Closed);
    assert_eq!(state.window_cpu(), 60);
}

#[test]
fn test_open_error_names_cooldown() {
    let error = ResourceBreakerOpen {
        reason: Some(TripReason::AggregateCpuExceeded {
            used: 620,
            budget: 600,
        }),
        cool_down_remaining: Some(Duration::from_millis(23_400)),
    };
    let text = error.to_string();
    assert!(text.contains("AggregateCpuExceeded"), "{text}");
    assert!(text.contains("used 620s / budget 600s"), "{text}");
    assert!(text.contains("cool-down 24s remaining"), "{text}");
    assert!(text.contains("do not poll with shell commands"), "{text}");
}

#[test]
fn test_probe_trip_names_percmd() {
    // A probe whose single command overran its own budget while its windowed
    // CPU stays under the aggregate budget must name the per-command cause.
    // Reporting AggregateCpuExceeded with used far below budget would read as
    // a contradiction in the refusal text.
    let cfg = ResourceBreakerConfig {
        aggregate_cpu_budget_secs: 600,
        per_cmd_fail_threshold: 1,
        ..config()
    };
    let mut state = inner(cfg.clone());
    let t0 = Instant::now();
    state.trip(
        t0,
        TripReason::AggregateCpuExceeded {
            used: 700,
            budget: 600,
        },
    );
    let after_cool = t0 + cfg.cool_down + Duration::from_secs(1);
    let permit = state.try_acquire_at(after_cool).expect("probe admitted");
    // The probe ran 480s of wall clock and burned 400 CPU seconds, so its
    // windowed share is one eighth: about 50s, far under the 600s budget. Its
    // own budget was exceeded, so it fails the probe.
    state.record_at(
        after_cool,
        SpawnEvent::End {
            cpu_secs: 400,
            proc_count: 1,
            exceeded_budget: true,
            wall_elapsed: Duration::from_secs(480),
            probe: permit.probe_generation(),
        },
    );
    let reason = state.last_trip_reason.expect("probe failure trips");
    match reason {
        TripReason::PerCmdBudgetExceeded { .. } => {}
        other => panic!("a per-command overrun must name PerCmdBudgetExceeded, got {other:?}"),
    }
}

#[test]
fn test_probe_trip_names_aggregate() {
    // A probe clean by its own budget but whose windowed CPU still crosses
    // the aggregate budget must name the aggregate cause.
    let cfg = ResourceBreakerConfig {
        aggregate_cpu_budget_secs: 10,
        ..config()
    };
    let mut state = inner(cfg.clone());
    let t0 = Instant::now();
    state.trip(
        t0,
        TripReason::AggregateCpuExceeded {
            used: 20,
            budget: 10,
        },
    );
    let after_cool = t0 + cfg.cool_down + Duration::from_secs(1);
    let permit = state.try_acquire_at(after_cool).expect("probe admitted");
    state.record_at(
        after_cool,
        SpawnEvent::End {
            cpu_secs: 20,
            proc_count: 1,
            exceeded_budget: false,
            wall_elapsed: Duration::from_secs(1),
            probe: permit.probe_generation(),
        },
    );
    let reason = state.last_trip_reason.expect("probe failure trips");
    match reason {
        TripReason::AggregateCpuExceeded { used, budget } => {
            assert_eq!(used, 20);
            assert_eq!(budget, 10);
        }
        other => panic!("a window overrun must name AggregateCpuExceeded, got {other:?}"),
    }
}

#[test]
fn test_cancelled_probe_releases_lease() {
    let cfg = ResourceBreakerConfig {
        aggregate_cpu_budget_secs: 10,
        ..config()
    };
    let mut state = inner(cfg.clone());
    let t0 = Instant::now();
    state.record_at(
        t0,
        SpawnEvent::End {
            cpu_secs: 20,
            proc_count: 1,
            exceeded_budget: false,
            wall_elapsed: Duration::from_secs(1),
            probe: None,
        },
    );
    let after_cool = t0 + cfg.cool_down + Duration::from_secs(1);
    let permit = state.try_acquire_at(after_cool).expect("probe admitted");
    // The probe is cancelled, not failed: it must hand the lease back so the
    // very next acquire can probe again rather than wait out another cool-down.
    state.record_at(
        after_cool,
        SpawnEvent::Cancel {
            cpu_secs: 1,
            proc_count: 1,
            wall_elapsed: Duration::from_secs(1),
            probe: permit.probe_generation(),
        },
    );
    assert_eq!(state.machine.state, BreakerState::HalfOpen);
    assert!(state.try_acquire_at(after_cool).is_ok());
}

#[test]
fn test_open_ignores_straggler_success() {
    let cfg = ResourceBreakerConfig {
        aggregate_cpu_budget_secs: 10,
        ..config()
    };
    let mut state = inner(cfg);
    let t0 = Instant::now();
    state.record_at(
        t0,
        SpawnEvent::End {
            cpu_secs: 20,
            proc_count: 1,
            exceeded_budget: false,
            wall_elapsed: Duration::from_secs(1),
            probe: None,
        },
    );
    assert_eq!(state.machine.state, BreakerState::Open);
    // A background command that started before the trip now ends cleanly.
    state.record_at(
        t0 + Duration::from_secs(1),
        SpawnEvent::End {
            cpu_secs: 1,
            proc_count: 1,
            exceeded_budget: false,
            wall_elapsed: Duration::from_secs(2),
            probe: None,
        },
    );
    assert_eq!(state.machine.state, BreakerState::Open);
    assert!(
        state
            .machine
            .cool_down_remaining(t0 + Duration::from_secs(1))
            .is_some()
    );
}

#[test]
fn test_half_open_ignores_straggler() {
    let cfg = ResourceBreakerConfig {
        aggregate_cpu_budget_secs: 10,
        ..config()
    };
    let mut state = inner(cfg.clone());
    let t0 = Instant::now();
    state.record_at(
        t0,
        SpawnEvent::End {
            cpu_secs: 20,
            proc_count: 1,
            exceeded_budget: false,
            wall_elapsed: Duration::from_secs(1),
            probe: None,
        },
    );
    let after_cool = t0 + cfg.cool_down + Duration::from_secs(1);
    // The probe is admitted and starts running.
    let permit = state.try_acquire_at(after_cool).expect("probe admitted");
    assert_eq!(state.machine.state, BreakerState::HalfOpen);
    // A background command that started before the trip ends cleanly while the
    // probe is still running. It is a straggler, not the probe, so it must not
    // close the breaker and must not free the lease.
    state.record_at(
        after_cool,
        SpawnEvent::End {
            cpu_secs: 1,
            proc_count: 1,
            exceeded_budget: false,
            wall_elapsed: Duration::from_secs(2),
            probe: None,
        },
    );
    assert_eq!(state.machine.state, BreakerState::HalfOpen);
    assert!(
        state.try_acquire_at(after_cool).is_err(),
        "the live probe still holds the lease"
    );
    // A straggler that is user-cancelled, not the probe cancelled, must leave
    // the live probe's lease alone too.
    state.record_at(
        after_cool,
        SpawnEvent::Cancel {
            cpu_secs: 1,
            proc_count: 1,
            wall_elapsed: Duration::from_secs(1),
            probe: None,
        },
    );
    assert!(
        state.try_acquire_at(after_cool).is_err(),
        "a straggler cancel does not free the probe lease"
    );
    // The real probe finishes clean and closes the breaker.
    state.record_at(
        after_cool,
        SpawnEvent::End {
            cpu_secs: 2,
            proc_count: 1,
            exceeded_budget: false,
            wall_elapsed: Duration::from_secs(1),
            probe: permit.probe_generation(),
        },
    );
    assert_eq!(state.machine.state, BreakerState::Closed);
}

#[test]
fn test_trip_clears_cmd_fails() {
    let cfg = ResourceBreakerConfig {
        in_flight_proc_cap: 5,
        ..config()
    };
    let mut state = inner(cfg.clone());
    let t0 = Instant::now();
    // Two per-command budget exceedances short of the threshold of three.
    for _ in 0..2 {
        state.record_at(
            t0,
            SpawnEvent::End {
                cpu_secs: 1,
                proc_count: 1,
                exceeded_budget: true,
                wall_elapsed: Duration::from_secs(1),
                probe: None,
            },
        );
    }
    assert_eq!(state.machine.state, BreakerState::Closed);
    // An unrelated trip boundary (here the in-flight cap) must drop the count.
    state.record_at(t0, SpawnEvent::Start { proc_count: 6 });
    assert_eq!(state.machine.state, BreakerState::Open);
    assert_eq!(state.consecutive_cmd_fails, 0);

    // Recover with a clean probe, then a single over-budget command must not
    // trip: the two earlier failures must not have carried across the trip.
    let after_cool = t0 + cfg.cool_down + Duration::from_secs(1);
    let permit = state.try_acquire_at(after_cool).expect("probe admitted");
    state.record_at(
        after_cool,
        SpawnEvent::End {
            cpu_secs: 1,
            proc_count: 1,
            exceeded_budget: false,
            wall_elapsed: Duration::from_secs(1),
            probe: permit.probe_generation(),
        },
    );
    assert_eq!(state.machine.state, BreakerState::Closed);
    state.record_at(
        after_cool,
        SpawnEvent::End {
            cpu_secs: 1,
            proc_count: 1,
            exceeded_budget: true,
            wall_elapsed: Duration::from_secs(1),
            probe: None,
        },
    );
    assert_eq!(state.machine.state, BreakerState::Closed);
}
