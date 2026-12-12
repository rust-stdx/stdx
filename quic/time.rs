//! Deterministic time for the sans-IO core.

use core::{ops::Add, time::Duration};

/// A monotonic timestamp in microseconds since an arbitrary runtime-chosen
/// origin.
///
/// The core never reads a clock; every entry point receives one of these.
/// Microseconds are fine-grained enough for QUIC timers and avoid a `std`
/// dependency.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Instant(u64);

impl Instant {
    /// The zero instant.
    pub const ZERO: Self = Self(0);

    /// Creates an instant from a microsecond timestamp.
    pub const fn from_micros(micros: u64) -> Self {
        Self(micros)
    }

    /// Returns the microsecond timestamp.
    pub const fn to_micros(self) -> u64 {
        self.0
    }

    /// Returns the duration since `earlier`, saturating at zero.
    pub const fn duration_since(self, earlier: Self) -> Duration {
        Duration::from_micros(self.0.saturating_sub(earlier.0))
    }

    /// Adds a duration, saturating at `u64::MAX` microseconds.
    pub fn saturating_add(self, duration: Duration) -> Self {
        let micros = u64::try_from(duration.as_micros()).unwrap_or(u64::MAX);
        Self(self.0.saturating_add(micros))
    }

    /// Returns the duration since `earlier`, saturating at zero.
    pub const fn saturating_sub(self, earlier: Self) -> Duration {
        self.duration_since(earlier)
    }

    /// Returns the earlier of two instants.
    pub const fn min(self, other: Self) -> Self {
        if self.0 < other.0 { self } else { other }
    }

    /// Returns the later of two instants.
    pub const fn max(self, other: Self) -> Self {
        if self.0 > other.0 { self } else { other }
    }
}

impl Add<Duration> for Instant {
    type Output = Self;

    fn add(self, rhs: Duration) -> Self {
        self.saturating_add(rhs)
    }
}

impl core::fmt::Display for Instant {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}us", self.0)
    }
}
