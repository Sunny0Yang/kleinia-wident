// SPDX-License-Identifier: Apache-2.0
//! Where a source hands over what it observed.

use std::sync::Arc;

use wident_model::Event;

/// Receives the events of the sources.
///
/// `at_us` is the monotonic microsecond at which the source observed the
/// event, not the moment it is handed over: a source that reads several
/// files for one sample stamps the sample once, and the process-events
/// connector passes on the kernel's own timestamp.
pub trait EventSink: Send + Sync {
    /// Hands over one event.
    fn emit(&self, at_us: u64, event: Event);
}

impl<F: Fn(u64, Event) + Send + Sync> EventSink for F {
    fn emit(&self, at_us: u64, event: Event) {
        self(at_us, event)
    }
}

/// A sink shared between threads.
pub type SharedSink = Arc<dyn EventSink>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn a_closure_is_a_sink_and_keeps_its_timestamp() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorder = Arc::clone(&seen);
        let sink: Arc<dyn EventSink> =
            Arc::new(move |at_us, event| recorder.lock().unwrap().push((at_us, event)));
        sink.emit(42, Event::Resync {});
        assert_eq!(*seen.lock().unwrap(), [(42, Event::Resync {})]);
    }
}
