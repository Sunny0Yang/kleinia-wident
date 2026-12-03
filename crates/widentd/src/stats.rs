// SPDX-License-Identifier: Apache-2.0
//! What the daemon costs and what it did.
//!
//! The figures answer two questions. What did it cost: its own CPU time,
//! the context switches of the thread that owns the core, the core timers
//! that fired, the files it read, and how many readings of a cgroup it
//! took with the files they cost. What did it do: how many events of
//! each source it handled, how many signals it sent and what it refused or
//! could not use.
//!
//! The first group is taken from the kernel's accounting of the process, so
//! it can be crossed against what a tracing tool sees from the outside.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use wident_model::{Event, SCHEMA_VERSION};
use wident_providers::ReadMeter;

/// The counters, shared between every thread of the daemon.
#[derive(Debug)]
pub struct Stats {
    start_us: u64,
    main_thread: libc::pid_t,
    timers_fired: AtomicU64,
    events_total: AtomicU64,
    events_by_source: Mutex<BTreeMap<&'static str, u64>>,
    signals_emitted: AtomicU64,
    commands: AtomicU64,
    procconn_gaps: AtomicU64,
    samples: AtomicU64,
    sample_file_reads: AtomicU64,
}

impl Stats {
    /// Counters at zero, with the daemon's uptime running from `start_us`.
    pub fn start(start_us: u64) -> Self {
        // SAFETY: `gettid` only reads the caller's thread id.
        let main_thread = unsafe { libc::gettid() };
        Self {
            start_us,
            main_thread,
            timers_fired: AtomicU64::new(0),
            events_total: AtomicU64::new(0),
            events_by_source: Mutex::new(BTreeMap::new()),
            signals_emitted: AtomicU64::new(0),
            commands: AtomicU64::new(0),
            procconn_gaps: AtomicU64::new(0),
            samples: AtomicU64::new(0),
            sample_file_reads: AtomicU64::new(0),
        }
    }

    /// Counts one event handled by the core.
    pub fn count_event(&self, event: &Event) {
        self.events_total.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut sources) = self.events_by_source.lock() {
            *sources.entry(event.source().as_str()).or_insert(0) += 1;
        }
    }

    /// Counts the core timers that fired.
    pub fn count_timers(&self, fired: usize) {
        self.timers_fired.fetch_add(fired as u64, Ordering::Relaxed);
    }

    /// Counts one signal sent.
    pub fn count_signal(&self) {
        self.signals_emitted.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts one command handed to the sources.
    pub fn count_command(&self) {
        self.commands.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts one loss of process events.
    pub fn count_gap(&self) {
        self.procconn_gaps.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts one reading of a cgroup and the `file_reads` files it took.
    pub fn count_sample(&self, file_reads: u64) {
        self.samples.fetch_add(1, Ordering::Relaxed);
        self.sample_file_reads.fetch_add(file_reads, Ordering::Relaxed);
    }

    /// The figures as of `now_us`.
    pub fn snapshot(&self, now_us: u64, meter: &ReadMeter) -> Snapshot {
        let events_by_source = self
            .events_by_source
            .lock()
            .map(|sources| sources.iter().map(|(source, count)| (source.to_string(), *count)).collect())
            .unwrap_or_default();
        Snapshot {
            process_cpu_time_us: process_cpu_time_us(),
            voluntary_ctxt_switches: voluntary_ctxt_switches(self.main_thread),
            timers_fired: self.timers_fired.load(Ordering::Relaxed),
            file_reads: meter.reads(),
            file_read_bytes: meter.bytes(),
            events_total: self.events_total.load(Ordering::Relaxed),
            events_by_source,
            signals_emitted: self.signals_emitted.load(Ordering::Relaxed),
            commands: self.commands.load(Ordering::Relaxed),
            procconn_gaps: self.procconn_gaps.load(Ordering::Relaxed),
            samples: self.samples.load(Ordering::Relaxed),
            sample_file_reads: self.sample_file_reads.load(Ordering::Relaxed),
            uptime_us: now_us.saturating_sub(self.start_us),
            schema_version: SCHEMA_VERSION,
        }
    }
}

/// The figures at one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// CPU time the whole process used, user and system.
    pub process_cpu_time_us: u64,
    /// Voluntary context switches of the thread that owns the core: each one
    /// is a wait that ended, so this is how often the daemon had something
    /// to do.
    pub voluntary_ctxt_switches: u64,
    /// Core timers that fired.
    pub timers_fired: u64,
    /// Files read through the meter.
    pub file_reads: u64,
    /// Bytes read through the meter.
    pub file_read_bytes: u64,
    /// Events handled.
    pub events_total: u64,
    /// Events handled per source.
    pub events_by_source: BTreeMap<String, u64>,
    /// D-Bus signals sent.
    pub signals_emitted: u64,
    /// Commands handed to the sources.
    pub commands: u64,
    /// Times process events were lost.
    pub procconn_gaps: u64,
    /// Readings of a cgroup taken.
    pub samples: u64,
    /// Files read by those readings.
    pub sample_file_reads: u64,
    /// Time since the daemon started.
    pub uptime_us: u64,
    /// The profile schema version.
    pub schema_version: u32,
}

/// CPU time of the process so far, from the kernel's accounting.
fn process_cpu_time_us() -> u64 {
    // SAFETY: `getrusage` only writes into the provided structure.
    let mut usage = unsafe { std::mem::zeroed::<libc::rusage>() };
    // SAFETY: as above.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) } != 0 {
        return 0;
    }
    (usage.ru_utime.tv_sec + usage.ru_stime.tv_sec) as u64 * 1_000_000
        + (usage.ru_utime.tv_usec + usage.ru_stime.tv_usec) as u64
}

/// Voluntary context switches of one thread of this process.
fn voluntary_ctxt_switches(tid: libc::pid_t) -> u64 {
    let status = std::fs::read_to_string(format!("/proc/self/task/{tid}/status")).unwrap_or_default();
    status
        .lines()
        .find_map(|line| line.strip_prefix("voluntary_ctxt_switches:"))
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use wident_model::{Manager, Resource};

    #[test]
    fn events_are_counted_in_total_and_per_source() {
        let stats = Stats::start(1_000);
        stats.count_event(&Event::ManagerUp { manager: Manager::System });
        stats.count_event(&Event::UnitRemoved { manager: Manager::System, unit: "a".to_owned() });
        stats.count_event(&Event::Pressure {
            scope: wident_model::PressureScope::System { resource: Resource::Cpu },
        });
        let snapshot = stats.snapshot(2_000, &ReadMeter::new());
        assert_eq!(snapshot.events_total, 3);
        assert_eq!(
            snapshot.events_by_source,
            [("psi".to_owned(), 1), ("systemd".to_owned(), 2)].into_iter().collect()
        );
        assert_eq!(snapshot.uptime_us, 1_000);
    }

    #[test]
    fn the_cost_figures_come_from_the_kernel() {
        let stats = Stats::start(0);
        let meter = ReadMeter::new();
        meter.read_small(std::path::Path::new("/proc/self/status")).expect("read");
        let before = stats.snapshot(0, &meter);
        let until = std::time::Instant::now() + Duration::from_millis(20);
        while std::time::Instant::now() < until {
            std::hint::spin_loop();
        }
        meter.read_small(std::path::Path::new("/proc/self/status")).expect("read");
        let after = stats.snapshot(1, &meter);
        assert!(after.process_cpu_time_us > before.process_cpu_time_us, "busy waiting is CPU time");
        assert_eq!((after.file_reads, after.file_reads - before.file_reads), (2, 1));
        assert!(after.file_read_bytes > before.file_read_bytes);
        assert_eq!((after.timers_fired, after.signals_emitted, after.commands, after.procconn_gaps), (0, 0, 0, 0));
    }

    #[test]
    fn counters_move_only_when_told_to() {
        let stats = Stats::start(0);
        stats.count_timers(3);
        stats.count_signal();
        stats.count_signal();
        stats.count_command();
        stats.count_gap();
        let snapshot = stats.snapshot(0, &ReadMeter::new());
        assert_eq!(
            (snapshot.timers_fired, snapshot.signals_emitted, snapshot.commands, snapshot.procconn_gaps),
            (3, 2, 1, 1)
        );
    }

    #[test]
    fn a_reading_counts_itself_and_its_files() {
        let stats = Stats::start(0);
        stats.count_sample(6);
        stats.count_sample(6);
        stats.count_sample(7);
        let snapshot = stats.snapshot(0, &ReadMeter::new());
        assert_eq!((snapshot.samples, snapshot.sample_file_reads), (3, 19));
    }
}
