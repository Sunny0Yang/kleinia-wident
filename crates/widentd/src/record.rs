// SPDX-License-Identifier: Apache-2.0
//! Writing a trace of what the daemon handles.
//!
//! Recording turns a live session into a trace that can be replayed later
//! through a later rule set or state machine. The core's thread only queues
//! a record; a writer thread serialises and writes it, so the recording
//! costs the core's thread one queue operation per event.
//!
//! The queue is bounded and the core's thread waits when it is full. A
//! trace with holes proves nothing, so it is better to slow the daemon
//! down for a moment than to drop a record.
//!
//! The records are written in the order of their timestamps. They arrive
//! in the order the core's thread handled them, which is not the same: a
//! reading the worker stamped a millisecond ago waits in the queue while
//! an exit the kernel stamped just now is recorded at once. So the writer
//! holds what it gets for a moment, orders it, and only then writes.
//!
//! A trace may be about some subjects only: what belongs to no subject —
//! the managers, the focus, the audio streams — and what is about the
//! subjects named. A name ending in `*` names every subject whose
//! identifier starts that way, for an application whose scope carries the
//! pid of the process that started it. Such a trace is small enough to keep, and it holds
//! nothing about anybody else's units; replayed, it is the trace of a
//! system that has only those subjects.

use std::collections::HashSet;
use std::io::{self, Write};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::JoinHandle;

use wident_model::{Event, Manager, PressureScope, TaskId};
use wident_testkit::trace::{Record, Writer};

use crate::log::{self, Level};

/// How many records may wait for the disk.
const QUEUE: usize = 256;
/// How long a record is held before it is written, so that records which
/// were stamped earlier but handed over later come first.
const REORDER: Duration = Duration::from_millis(250);

/// Writes the events it is given to a trace file, all of them or those
/// about the subjects named.
pub struct Recorder {
    records: Option<SyncSender<Record>>,
    thread: Option<JoinHandle<()>>,
}

impl Recorder {
    /// Creates or replaces the trace at `path` and starts writing it. The
    /// trace holds what is about the subjects in `subjects`, which are
    /// subject identifiers as the daemon reports them; all of it when none
    /// is named.
    pub fn start(path: &Path, anonymize: bool, subjects: Vec<String>) -> io::Result<Self> {
        let file = std::fs::File::create(path)?;
        let (records, receiver) = mpsc::sync_channel::<Record>(QUEUE);
        let thread = std::thread::Builder::new()
            .name("wident-recorder".to_owned())
            .spawn(move || write(file, receiver, anonymize, Scope::new(subjects)))?;
        Ok(Self {
            records: Some(records),
            thread: Some(thread),
        })
    }

    /// Queues one event observed at `at_us`. Waits when the queue is full.
    pub fn write(&self, at_us: u64, event: &Event) {
        let records = self.records.as_ref().expect("the sender lives as long as the recorder");
        // A closed queue means the writer thread ended, which only a panic
        // of that thread can cause; there is no trace to write to any more,
        // and dropping the recorder says so.
        let _ = records.send(Record { t: at_us, e: event.clone() });
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        // Closing the queue lets the writer flush what it has and end.
        drop(self.records.take());
        if let Some(thread) = self.thread.take() {
            if thread.join().is_err() {
                log::log(Level::Error, "the trace writer ended prematurely; the trace is incomplete");
            }
        }
    }
}

/// What the trace is about.
struct Scope {
    /// The subjects named, by identifier; one ending in `*` names a prefix.
    subjects: Vec<String>,
    /// The cgroups of the subjects named, as their units reported them.
    cgroups: Vec<String>,
    /// Tasks seen in those cgroups, so that what is later told about them
    /// — its GPU counters, its leaving — is kept too.
    tasks: HashSet<TaskId>,
}

impl Scope {
    fn new(subjects: Vec<String>) -> Self {
        Self {
            subjects,
            cgroups: Vec::new(),
            tasks: HashSet::new(),
        }
    }

    /// Whether the subject identifier is one of those named.
    fn named(&self, id: &str) -> bool {
        self.subjects.iter().any(|named| match named.strip_suffix('*') {
            Some(prefix) => id.starts_with(prefix),
            None => named == id,
        })
    }

    /// Whether the event is kept; remembers what later events are tied to.
    fn keeps(&mut self, event: &Event) -> bool {
        if self.subjects.is_empty() {
            return true;
        }
        let named = |manager: &Manager, unit: &str| self.named(&manager.subject_id(unit));
        match event {
            Event::UnitAppeared { manager, unit, cgroup, .. } => {
                if !named(manager, unit) {
                    return false;
                }
                self.cgroups.push(cgroup.clone());
                true
            }
            Event::UnitRemoved { manager, unit } | Event::TaskList { manager, unit, .. } | Event::Sample { manager, unit, .. } => {
                named(manager, unit)
            }
            Event::Pressure { scope } => match scope {
                PressureScope::System { .. } => true,
                PressureScope::Subject { manager, unit, .. } => named(manager, unit),
            },
            Event::TaskSeen { task, cgroup, .. } => {
                let inside = self.cgroup_of(cgroup);
                if inside {
                    self.tasks.insert(*task);
                }
                inside
            }
            Event::TaskGone { task } => self.tasks.remove(task),
            Event::Gpu { task, .. } | Event::GpuGone { task } => self.tasks.contains(task),
            // Everything else belongs to no subject: the managers, the
            // focus and the windows, the audio streams, the agents, the
            // desktop entries and the packages, and the daemon's own state.
            _ => true,
        }
    }

    /// Whether `cgroup` lies in one of the subjects' cgroups: in it, or
    /// below it, which is where systemd puts the tasks of some units.
    fn cgroup_of(&self, cgroup: &str) -> bool {
        self.cgroups.iter().any(|owned| cgroup == owned || cgroup.starts_with(&format!("{}/", owned.trim_end_matches('/'))))
    }
}

/// Takes one record: keeps it when it is in scope, anonymized when that
/// was asked for, among the records held to be written.
fn take(record: Record, pending: &mut Vec<(Record, Instant)>, scope: &mut Scope, anonymize: bool) {
    let mut record = record;
    if !scope.keeps(&record.e) {
        return;
    }
    if anonymize {
        wident_testkit::trace::anonymize(&mut record);
    }
    pending.push((record, Instant::now()));
}

/// What the writer needs to put held records into the trace.
struct Held<'a> {
    writer: Writer<&'a mut std::io::BufWriter<std::fs::File>>,
    /// The timestamp of the last record written.
    last_t: u64,
    /// Records written.
    kept: u64,
    /// Whether a write failure was reported already.
    reported: bool,
}

impl Held<'_> {
    /// Writes everything held, earliest first; a record stamped earlier
    /// than what was written before it is written with that earlier time.
    fn flush(&mut self, pending: &mut Vec<(Record, Instant)>) {
        pending.sort_by_key(|(record, _)| record.t);
        for (record, _) in pending.drain(..) {
            let record = Record { t: record.t.max(self.last_t), e: record.e };
            self.last_t = record.t;
            if let Err(error) = self.writer.write(&record) {
                if !self.reported {
                    log::log_error(Level::Error, "the trace cannot be written; it is incomplete", &error);
                    self.reported = true;
                }
            }
            self.kept += 1;
        }
    }
}

fn write(file: std::fs::File, records: Receiver<Record>, anonymize: bool, mut scope: Scope) {
    let mut buffered = std::io::BufWriter::with_capacity(256 * 1024, file);
    let mut held = Held { writer: Writer::new(&mut buffered), last_t: 0, kept: 0, reported: false };
    let mut pending: Vec<(Record, Instant)> = Vec::new();
    // Whether the queue is closed: nothing more will come, and what is
    // still in it has been taken.
    let mut closed = false;
    while !closed || !pending.is_empty() {
        // Wait for the next record: for as long as it takes while nothing
        // is held, else until the oldest record held has been held for the
        // window, taking in whatever comes meanwhile.
        let next = match pending.first() {
            None => match records.recv() {
                Ok(record) => Some(record),
                Err(_) => {
                    closed = true;
                    None
                }
            },
            Some((_, arrived)) => match records.recv_timeout(REORDER.saturating_sub(arrived.elapsed())) {
                Ok(record) => Some(record),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => {
                    closed = true;
                    None
                }
            },
        };
        match next {
            Some(record) => take(record, &mut pending, &mut scope, anonymize),
            // The wait is over, or the queue closed: write what is held.
            None => {
                for record in records.try_iter() {
                    take(record, &mut pending, &mut scope, anonymize);
                }
                held.flush(&mut pending);
            }
        }
    }
    let buffered = match held.writer.finish() {
        Ok(buffered) => buffered,
        Err(error) => {
            log::log_error(Level::Error, "the trace cannot be written; it is incomplete", &error);
            return;
        }
    };
    if let Err(error) = buffered.flush() {
        log::log_error(Level::Error, "the trace cannot be flushed; it is incomplete", &error);
    }
    log::log(Level::Info, format_args!("the trace holds {} records", held.kept));
}

#[cfg(test)]
mod tests {
    use super::*;
    use wident_model::{CgroupStat, EngineCounters, GpuCounters, Resource, Source, SourceHealth, Window};
    use wident_testkit::trace;

    fn scope(subjects: &[&str]) -> Scope {
        Scope::new(subjects.iter().map(|subject| (*subject).to_owned()).collect())
    }

    fn task(pid: u32) -> TaskId {
        TaskId { pid, start_ticks: 1 }
    }

    fn seen(pid: u32, cgroup: &str) -> Event {
        Event::TaskSeen {
            task: task(pid),
            comm: "work".to_owned(),
            exe: None,
            cgroup: cgroup.to_owned(),
            env: Default::default(),
            cmdline: None,
        }
    }

    fn counters() -> GpuCounters {
        let engine = EngineCounters { active_ns: 0, capacity: 1 };
        GpuCounters { render: engine, decode: engine, compute: engine }
    }

    fn sample(manager: Manager, unit: &str) -> Event {
        Event::Sample {
            manager,
            unit: unit.to_owned(),
            stat: CgroupStat {
                cpu_usage_usec: 0,
                cpu_some_total_usec: 0,
                cpu_full_total_usec: 0,
                io_some_total_usec: 0,
                io_full_total_usec: 0,
                mem_some_total_usec: 0,
                mem_full_total_usec: 0,
                memory_current: None,
                io: None,
            },
            pids: None,
        }
    }

    #[test]
    fn without_a_subject_everything_is_kept() {
        let mut scope = scope(&[]);
        for event in [Event::ManagerUp { manager: Manager::System }, Event::Resync {}, seen(1, "/system.slice/cron.service"), Event::FocusLost { uid: 1000 }] {
            assert!(scope.keeps(&event), "{event:?}");
        }
    }

    #[test]
    fn what_is_about_the_subjects_named_is_kept_and_what_ties_to_it_is_remembered() {
        let mut scope = scope(&["user-1000/build.scope"]);
        let user = Manager::User(1000);
        assert!(!scope.keeps(&Event::UnitAppeared {
            manager: Manager::System,
            unit: "cron.service".to_owned(),
            cgroup: "/system.slice/cron.service".to_owned(),
            main_pid: None,
        }));
        let inside = "/user.slice/user-1000.slice/user@1000.service/app.slice/build.scope";
        assert!(scope.keeps(&Event::UnitAppeared { manager: user, unit: "build.scope".to_owned(), cgroup: inside.to_owned(), main_pid: None }));
        assert!(scope.keeps(&sample(user, "build.scope")));
        assert!(!scope.keeps(&sample(user, "other.scope")));
        // A task in a cgroup below the subject's counts for the subject.
        assert!(scope.keeps(&seen(7, inside)));
        assert!(scope.keeps(&seen(8, &format!("{inside}/nested"))));
        assert!(!scope.keeps(&seen(9, "/user.slice/user-1000.slice/user@1000.service/app.slice/build.scope-ish")));
        assert!(!scope.keeps(&seen(9, "/system.slice/cron.service")));
        assert!(scope.keeps(&Event::Gpu { task: task(7), counters: counters() }));
        assert!(!scope.keeps(&Event::Gpu { task: task(9), counters: counters() }));
        assert!(scope.keeps(&Event::TaskGone { task: task(7) }), "the leaving of a kept task is kept");
        assert!(!scope.keeps(&Event::GpuGone { task: task(7) }), "and once it is gone, nothing more is told about it");
        assert!(scope.keeps(&Event::Pressure {
            scope: PressureScope::Subject { manager: user, unit: "build.scope".to_owned(), resource: Resource::Cpu },
        }));
        assert!(!scope.keeps(&Event::Pressure {
            scope: PressureScope::Subject { manager: user, unit: "other.scope".to_owned(), resource: Resource::Cpu },
        }));
        assert!(scope.keeps(&Event::Pressure { scope: PressureScope::System { resource: Resource::Cpu } }));
    }

    #[test]
    fn a_name_ending_in_a_star_names_every_subject_with_that_start() {
        let mut prefix = scope(&["user-1000/app-flatpak-org.mozilla.firefox-*"]);
        let user = Manager::User(1000);
        assert!(prefix.keeps(&Event::UnitAppeared {
            manager: user,
            unit: "app-flatpak-org.mozilla.firefox-4242.scope".to_owned(),
            cgroup: "/user.slice/user-1000.slice/user@1000.service/app.slice/app-flatpak-org.mozilla.firefox-4242.scope".to_owned(),
            main_pid: None,
        }));
        assert!(prefix.keeps(&sample(user, "app-flatpak-org.mozilla.firefox-4242.scope")));
        assert!(!prefix.keeps(&sample(user, "app-gnome-other-4242.scope")));
        // A star in the middle is no prefix: it is a name like any other.
        let mut literal = scope(&["user-1000/app-*-4242.scope"]);
        assert!(!literal.keeps(&sample(user, "app-gnome-x-4242.scope")));
    }

    #[test]
    fn what_belongs_to_no_subject_is_always_kept() {
        let mut scope = scope(&["cron.service"]);
        for event in [
            Event::ManagerDown { manager: Manager::System },
            Event::Resync {},
            Event::SourceStatus { source: Source::Psi, health: SourceHealth::Ok, detail: String::new() },
            Event::Agents { agents: Vec::new() },
            Event::Focus {
                uid: 1000,
                pid: Some(4242),
                app_id: Some("org.example.App".to_owned()),
                title: None,
                fullscreen: false,
            },
            Event::Windows { uid: 1000, windows: vec![Window { pid: Some(4242), fullscreen: false }] },
            Event::FocusLost { uid: 1000 },
            Event::AudioRemoved { uid: 1000, node: 7 },
            Event::DesktopInfo { entry: None },
            Event::RpmOwner { path: "/usr/bin/x".to_owned(), package: None },
        ] {
            assert!(scope.keeps(&event), "{event:?}");
        }
    }

    #[test]
    fn the_trace_is_in_time_order_however_the_records_arrived() {
        let directory = std::env::temp_dir().join(format!("wident-record-test-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a directory");
        let path = directory.join("trace.jsonl");
        let recorder = Recorder::start(&path, false, Vec::new()).expect("the recorder starts");
        // An exit stamped now by the kernel is handed over before a
        // reading that was stamped two milliseconds earlier and sits in
        // the queue meanwhile; then one stamped before both, far too late
        // to be placed where it says.
        recorder.write(1_000, &Event::Resync {});
        recorder.write(998, &Event::FocusLost { uid: 1000 });
        recorder.write(500, &Event::Resync {});
        for at in 2_000..4_000 {
            recorder.write(at, &Event::Resync {});
        }
        drop(recorder);
        let records = trace::read(&path).expect("the trace reads back");
        std::fs::remove_dir_all(&directory).expect("removed");
        let times: Vec<u64> = records.iter().map(|record| record.t).collect();
        assert_eq!(&times[..3], &[500, 998, 1_000], "earliest first");
        assert!(times.windows(2).all(|pair| pair[0] <= pair[1]), "{times:?}");
        assert_eq!(records[1].e, Event::FocusLost { uid: 1000 });
    }
}
