//! The wall clock behind every freshness, expiry, queue and schedule
//! decision the server makes. A normal build reads the system clock and
//! nothing else. The `sim-clock` feature, which only the fleet
//! simulation's dev-dependency enables, adds [`freeze`]: the simulation
//! sets the clock to a simulated instant, so a test can walk a server
//! through days of catalog windows, sweeps and six-hour bounds without
//! waiting for them.
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(feature = "sim-clock")]
static FROZEN_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(i64::MIN);

/// The current wall-clock time.
pub fn now() -> SystemTime {
    #[cfg(feature = "sim-clock")]
    {
        let frozen = FROZEN_MS.load(std::sync::atomic::Ordering::SeqCst);
        if frozen != i64::MIN {
            return UNIX_EPOCH + Duration::from_millis(frozen.max(0) as u64);
        }
    }
    SystemTime::now()
}

/// [`now`] in UTC Unix milliseconds; 0 before the epoch.
pub fn unix_ms() -> i64 {
    since_epoch()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

/// [`now`] in UTC Unix seconds; 0 before the epoch.
pub fn unix_secs() -> i64 {
    since_epoch()
        .and_then(|elapsed| i64::try_from(elapsed.as_secs()).ok())
        .unwrap_or(0)
}

fn since_epoch() -> Option<Duration> {
    now().duration_since(UNIX_EPOCH).ok()
}

/// Sets the clock to `unix_ms` until [`thaw`]. The setting is process-wide,
/// so only a test binary that owns the whole process may use it.
#[cfg(feature = "sim-clock")]
pub fn freeze(unix_ms: i64) {
    FROZEN_MS.store(unix_ms, std::sync::atomic::Ordering::SeqCst);
}

/// Returns the clock to the system clock.
#[cfg(feature = "sim-clock")]
pub fn thaw() {
    FROZEN_MS.store(i64::MIN, std::sync::atomic::Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_clock_reads_the_system_clock() {
        let before = std::time::SystemTime::now();
        let now = super::now();
        assert!(now >= before);
        assert!(super::unix_ms() >= super::unix_secs() * 1000);
    }
}
