// SPDX-License-Identifier: Apache-2.0
//! The monotonic clock.
//!
//! Every timestamp in wident is microseconds of `CLOCK_MONOTONIC`. It is the
//! clock the kernel stamps process events with, it does not jump when the
//! wall clock is corrected, and a replayed trace can drive the same numbers
//! through a virtual implementation of [`Clock`].

use std::sync::Arc;

/// The time source a source reads when it observes something.
pub trait Clock: Send + Sync {
    /// Microseconds of `CLOCK_MONOTONIC` now.
    fn now_us(&self) -> u64;
}

/// The system's monotonic clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct MonotonicClock;

impl Clock for MonotonicClock {
    fn now_us(&self) -> u64 {
        monotonic_us()
    }
}

/// Microseconds of `CLOCK_MONOTONIC` now.
pub fn monotonic_us() -> u64 {
    // SAFETY: `clock_gettime` only writes into the provided structure.
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now);
    }
    now.tv_sec as u64 * 1_000_000 + now.tv_nsec as u64 / 1_000
}

/// A clock that is shared between threads.
pub fn shared(clock: impl Clock + 'static) -> Arc<dyn Clock> {
    Arc::new(clock)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_never_goes_backwards() {
        let clock = MonotonicClock;
        let first = clock.now_us();
        let mut last = first;
        for _ in 0..1000 {
            let now = clock.now_us();
            assert!(now >= last);
            last = now;
        }
        assert!(last - first < 1_000_000, "a thousand reads take far less than a second");
    }
}
