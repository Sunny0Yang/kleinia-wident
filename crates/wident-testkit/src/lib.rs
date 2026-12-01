// SPDX-License-Identifier: Apache-2.0
//! wident-testkit — replay and measurement for wident.
//!
//! The core is deterministic, so the cheapest and most reproducible test of
//! a change to the rules or to the state machine is to replay recorded
//! observations through it and compare what gets published with the truth:
//!
//! * [`trace`] is the recorded form of the observations: JSON Lines, one
//!   event per line, stamped with the monotonic microsecond it was seen at.
//! * [`labels`] is the truth: what each subject's axes, scenario and
//!   attention were during which interval.
//! * [`replay`] drives the core with a trace and records what it published.
//! * [`metrics`] turns a replay against the labels into accuracy, latency
//!   and flip figures.
//! * [`expected`] freezes the profiles at the middle of each labelled
//!   interval, to catch regressions.
//! * [`scripted`] writes synthetic event streams, for tests that need no
//!   recording.
//!
//! Nothing here touches the system.

pub mod expected;
pub mod labels;
pub mod metrics;
pub mod replay;
pub mod scripted;
pub mod trace;

pub use metrics::Metrics;

#[cfg(test)]
pub(crate) mod scratch {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A path under the temporary directory that no other call in this
    /// process returns, so that tests running in parallel cannot delete
    /// each other's files.
    pub fn path(tag: &str) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let index = NEXT.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("wident-testkit-{}-{index}.{tag}", std::process::id()))
    }
}
