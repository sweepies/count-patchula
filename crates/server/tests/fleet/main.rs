//! The offline fleet simulation of today's server: a fleet of synthetic
//! repositories and scripted upstreams, walked through simulated days,
//! with an oracle that fails the run when the server's settled answer
//! stays different from a fresh lookup for longer than today's bounds
//! allow. See `docs/src/content/docs/internals/http-testing.md`.
//!
//! The simulation freezes the process-wide clock, so it lives in its own
//! test binary, and its tests take turns.
mod fleet;
mod rng;
mod sim;
mod world;

use std::time::Duration;

static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn knob(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .map(|value| {
            value
                .parse()
                .unwrap_or_else(|_| panic!("{name} must be a number"))
        })
        .unwrap_or(default)
}

/// The small configuration CI runs on every change: the oracle must hold,
/// and the counters only need to look like a server at work.
#[tokio::test(start_paused = true)]
async fn a_small_fleet_stays_within_todays_bounds() {
    let _turn = TURN.lock().await;
    let outcome = sim::run(sim::Config {
        size: fleet::Size {
            repos: 12,
            packages: 40,
            heavy: 60,
        },
        days: 1,
        seed: 7,
        latency: Duration::from_millis(100),
        transcript: true,
    })
    .await;
    let summary = sim::summary(&outcome);
    eprintln!("{summary}");
    assert!(outcome.violations.is_empty(), "{summary}");
    let day = &outcome.days[0];
    assert!(day.sweeps >= 24, "{summary}");
    assert!(
        day.runs.get("complete").copied().unwrap_or(0) > 0,
        "{summary}"
    );
    assert!(day.quiet > 0, "the quiet check skips someone: {summary}");
    assert!(day.requests.values().sum::<u64>() > 0, "{summary}");
    assert!(outcome.checks.0 > 0 && outcome.checks.1 > 0, "{summary}");
    for event in sim::Event::ALL {
        assert!(
            outcome.staleness.contains_key(event.name()),
            "{} was never absorbed: {summary}",
            event.name()
        );
    }
    patchula_testkit::transcripts::check(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/transcripts.tsv"),
    );
}

/// The benchmark: `mise run benchmarks:fleet` sets the knobs and prints
/// the summary tables.
#[tokio::test(start_paused = true)]
#[ignore = "a benchmark; run it with `mise run benchmarks:fleet`"]
async fn fleet_benchmark() {
    let _turn = TURN.lock().await;
    let outcome = sim::run(sim::Config {
        size: fleet::Size {
            repos: knob("FLEET_REPOS", 100) as usize,
            packages: knob("FLEET_PACKAGES", 500) as usize,
            heavy: knob("FLEET_HEAVY", 300) as usize,
        },
        days: knob("FLEET_DAYS", 2) as u32,
        seed: knob("FLEET_SEED", 1),
        latency: Duration::from_millis(knob("FLEET_LATENCY_MS", 100)),
        transcript: false,
    })
    .await;
    println!("{}", sim::summary(&outcome));
    assert!(
        outcome.violations.is_empty(),
        "the oracle found differences past their bounds"
    );
}
