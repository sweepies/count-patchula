//! The offline fleet simulation of today's server: a fleet of synthetic
//! repositories and scripted upstreams, walked through simulated days,
//! with an oracle that fails the run when the server's settled answer
//! stays different from a fresh lookup for longer than today's bounds
//! allow. See `docs/src/content/docs/internals/http-testing.md`.
//!
//! The simulation freezes the process-wide clock, so it lives in its own
//! test binary. It runs only on demand, through `mise run benchmarks:fleet`;
//! the normal suite runs the oracle's own unit tests and the poller's
//! scenarios, which take turns with the clock.
mod capture;
mod fleet;
mod rng;
mod scenarios;
mod sim;
mod world;

use std::time::Duration;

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

/// The benchmark: `mise run benchmarks:fleet` sets the knobs and prints
/// the summary tables.
#[tokio::test(start_paused = true)]
#[ignore = "a benchmark; run it with `mise run benchmarks:fleet`"]
async fn fleet_benchmark() {
    // The scenarios freeze the same clock.
    let _turn = scenarios::TURN.lock().await;
    // Off unless asked: its cold runs are uncounted and only cost time.
    let differential = knob("FLEET_DIFFERENTIAL", 0) != 0;
    let was = patchula_server::testing::enable_differential(differential);
    let capture = capture::Capture::default();
    let _subscriber = {
        use tracing_subscriber::layer::SubscriberExt;
        tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()))
    };
    let outcome = sim::run(
        sim::Config {
            size: fleet::Size {
                repos: knob("FLEET_REPOS", 100) as usize,
                installations: knob("FLEET_INSTALLATIONS", 1).max(1) as usize,
                packages: knob("FLEET_PACKAGES", 500) as usize,
                heavy: knob("FLEET_HEAVY", 300) as usize,
            },
            days: knob("FLEET_DAYS", 2) as u32,
            seed: knob("FLEET_SEED", 1),
            latency: Duration::from_millis(knob("FLEET_LATENCY_MS", 100)),
            mirrors: knob("FLEET_MIRRORS", 1) as usize,
            pushes: knob("FLEET_PUSHES_PCT", 50) as f64 / 100.0,
            github: knob("FLEET_GITHUB_PCT", 100) as f64 / 100.0,
            threads: match knob("FLEET_THREADS", 0) {
                0 => std::thread::available_parallelism().map_or(1, usize::from),
                threads => threads as usize,
            },
        },
        capture,
    )
    .await;
    patchula_server::testing::enable_differential(was);
    println!("{}", sim::summary(&outcome));
    assert!(
        outcome.violations.is_empty(),
        "the oracle found differences past their bounds"
    );
}
