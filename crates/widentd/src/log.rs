// SPDX-License-Identifier: Apache-2.0
//! Logging to the standard error stream.
//!
//! systemd reads the standard streams and turns a leading `<N>` into the
//! journal priority, so every line starts with one and needs no logging
//! framework. The levels are the ones the journal knows.

use std::sync::atomic::{AtomicU8, Ordering};

/// Journal priorities the daemon uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// 3: something failed and the daemon cannot do its job.
    Error = 3,
    /// 4: something failed and the daemon carries on with less.
    Warning = 4,
    /// 6: what the daemon decided, once per event of note.
    Info = 6,
    /// 7: every step, for development.
    Debug = 7,
}

static VERBOSITY: AtomicU8 = AtomicU8::new(Level::Info as u8);

/// Enables debug lines.
pub fn set_debug(enabled: bool) {
    VERBOSITY.store(if enabled { Level::Debug } else { Level::Info } as u8, Ordering::Relaxed);
}

/// Writes one line if `level` is at or above the configured verbosity.
pub fn log(level: Level, message: impl std::fmt::Display) {
    if (level as u8) > VERBOSITY.load(Ordering::Relaxed) {
        return;
    }
    eprintln!("<{}>widentd: {message}", level as u8);
}

/// An error, with the chain of causes on one line.
pub fn log_error(level: Level, what: &str, error: &dyn std::fmt::Display) {
    log(level, format_args!("{what}: {error}"));
}
