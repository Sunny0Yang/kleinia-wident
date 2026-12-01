// SPDX-License-Identifier: Apache-2.0
//! Synthetic event streams.
//!
//! A [`Script`] builds the records of a trace without touching a system:
//! the clock is moved with [`Script::advance_ms`] and events are emitted at
//! the clock's time. Tests that need a unit appearing, a sample arriving
//! and a timer firing write the three down in order instead of recording
//! them.

use wident_model::Event;

use crate::trace::Record;

/// A trace under construction.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Script {
    now_us: u64,
    records: Vec<Record>,
}

impl Script {
    /// An empty script at time zero.
    pub fn new() -> Self {
        Self::default()
    }

    /// The time the script stands at.
    pub fn now_us(&self) -> u64 {
        self.now_us
    }

    /// Moves the clock forward by whole milliseconds.
    pub fn advance_ms(&mut self, ms: u64) -> &mut Self {
        self.now_us += ms * 1_000;
        self
    }

    /// Moves the clock forward by microseconds.
    pub fn advance_us(&mut self, us: u64) -> &mut Self {
        self.now_us += us;
        self
    }

    /// Emits an event at the clock's time.
    pub fn emit(&mut self, event: Event) -> &mut Self {
        self.records.push(Record { t: self.now_us, e: event });
        self
    }

    /// Moves the clock forward and then emits an event.
    pub fn then_ms(&mut self, ms: u64, event: Event) -> &mut Self {
        self.advance_ms(ms);
        self.emit(event)
    }

    /// The records so far.
    pub fn records(&self) -> &[Record] {
        &self.records
    }

    /// Hands over the records.
    pub fn into_records(self) -> Vec<Record> {
        self.records
    }

    /// The time of the last record; zero for an empty script.
    pub fn end_us(&self) -> u64 {
        self.now_us
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wident_model::Manager;

    #[test]
    fn events_are_stamped_with_the_clock_and_never_go_back() {
        let mut script = Script::new();
        script.emit(Event::ManagerUp { manager: Manager::System });
        script.advance_ms(1500).emit(Event::Resync {}).emit(Event::FocusLost { uid: 1000 });
        script.then_ms(0, Event::Resync {}).advance_us(250).emit(Event::Resync {});
        let times: Vec<u64> = script.records().iter().map(|record| record.t).collect();
        assert_eq!(times, [0, 1_500_000, 1_500_000, 1_500_000, 1_500_250]);
        assert_eq!(script.now_us(), 1_500_250);
        assert_eq!(script.end_us(), script.now_us());
        assert_eq!(script.clone().into_records().len(), script.records().len());
        assert!(Script::new().records().is_empty());
    }
}
