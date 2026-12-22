//! Time, injectable: every timer in the crate (the resize debounce, frame
//! coalescing, the resize settle, viewer pacing fences, the resync gate,
//! the OSC 5377 notice limits) reads a [`Clock`] instead of the wall clock,
//! so tests drive them with a [`ManualClock`] and never sleep.

use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

/// A source of monotonic time.
pub trait Clock: Send + Sync + 'static {
    /// The current instant.
    fn now(&self) -> Instant;
}

/// The real monotonic clock ([`Instant::now`]).
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// A clock that moves only when told to ([`ManualClock::advance`]). Clones
/// share the same time.
#[derive(Debug, Clone)]
pub struct ManualClock {
    inner: Arc<Mutex<Instant>>,
}

impl ManualClock {
    /// A clock that starts at the current instant and stands still.
    pub fn new() -> ManualClock {
        ManualClock { inner: Arc::new(Mutex::new(Instant::now())) }
    }

    /// Move the clock forward by `by`.
    pub fn advance(&self, by: Duration) {
        let mut t = self.inner.lock();
        *t += by;
    }
}

impl Default for ManualClock {
    fn default() -> Self {
        ManualClock::new()
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Instant {
        *self.inner.lock()
    }
}

/// A shared clock, as the crate's types hold it.
pub type SharedClock = Arc<dyn Clock>;

/// The default shared clock: [`SystemClock`].
pub fn system() -> SharedClock {
    Arc::new(SystemClock)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_clock_moves_only_when_advanced_and_clones_share_it() {
        let c = ManualClock::new();
        let t0 = c.now();
        assert_eq!(c.now(), t0);
        let c2 = c.clone();
        c2.advance(Duration::from_millis(120));
        assert_eq!(c.now() - t0, Duration::from_millis(120));
    }
}
