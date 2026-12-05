//! The only source of time in snowmock.
//!
//! Snowflake behaviour depends on time everywhere: Time Travel retention, task
//! schedules, resource-monitor resets, `ACCOUNT_USAGE` latency. Every crate reads
//! time through a [`Clock`], so tests can move time forward with a
//! [`VirtualClock`] instead of sleeping. Reading the system clock directly is
//! forbidden by `clippy.toml` (`disallowed-methods`).

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

/// Microseconds since the Unix epoch, UTC.
///
/// Microsecond precision matches what snowmock stores for `TIMESTAMP_*`
/// metadata such as table-version commit times.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(i64);

impl Timestamp {
    /// Builds a timestamp from microseconds since the Unix epoch.
    #[must_use]
    pub const fn from_micros(micros: i64) -> Self {
        Self(micros)
    }

    /// Microseconds since the Unix epoch.
    #[must_use]
    pub const fn as_micros(self) -> i64 {
        self.0
    }

    /// Returns this timestamp moved by `micros` (negative moves backwards).
    #[must_use]
    pub const fn add_micros(self, micros: i64) -> Self {
        Self(self.0.saturating_add(micros))
    }
}

/// A source of the current time.
pub trait Clock: Send + Sync + std::fmt::Debug {
    /// The current time according to this clock.
    fn now(&self) -> Timestamp;
}

/// The real wall clock. Used by the server unless a virtual clock is configured.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    #[allow(clippy::disallowed_methods)] // the one allowed place to read the system clock
    fn now(&self) -> Timestamp {
        let elapsed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        Timestamp(i64::try_from(elapsed.as_micros()).unwrap_or(i64::MAX))
    }
}

/// A clock that only moves when told to.
///
/// Cloning shares the same underlying time, so one handle can be given to the
/// server while a test keeps another to advance it
/// (`SYSTEM$SNOWMOCK_ADVANCE_TIME` uses this).
#[derive(Debug, Clone)]
pub struct VirtualClock {
    micros: Arc<AtomicI64>,
}

impl VirtualClock {
    /// Creates a virtual clock that starts at `start`.
    #[must_use]
    pub fn starting_at(start: Timestamp) -> Self {
        Self {
            micros: Arc::new(AtomicI64::new(start.as_micros())),
        }
    }

    /// Moves time forward (or backward, for negative values) by `micros`.
    pub fn advance_micros(&self, micros: i64) {
        self.micros.fetch_add(micros, Ordering::SeqCst);
    }

    /// Sets the clock to an exact time.
    pub fn set(&self, to: Timestamp) {
        self.micros.store(to.as_micros(), Ordering::SeqCst);
    }
}

impl Clock for VirtualClock {
    fn now(&self) -> Timestamp {
        Timestamp(self.micros.load(Ordering::SeqCst))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY_MICROS: i64 = 86_400 * 1_000_000;

    #[test]
    fn virtual_clock_only_moves_when_told() {
        let clock = VirtualClock::starting_at(Timestamp::from_micros(0));
        assert_eq!(clock.now(), Timestamp::from_micros(0));
        clock.advance_micros(31 * DAY_MICROS);
        assert_eq!(clock.now().as_micros(), 31 * DAY_MICROS);
    }

    #[test]
    fn clones_share_time() {
        let a = VirtualClock::starting_at(Timestamp::from_micros(10));
        let b = a.clone();
        a.advance_micros(5);
        assert_eq!(b.now(), Timestamp::from_micros(15));
        b.set(Timestamp::from_micros(1));
        assert_eq!(a.now(), Timestamp::from_micros(1));
    }

    #[test]
    fn system_clock_is_after_2020() {
        // 2020-01-01T00:00:00Z in microseconds.
        assert!(SystemClock.now().as_micros() > 1_577_836_800_000_000);
    }
}
