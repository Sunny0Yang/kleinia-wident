// SPDX-License-Identifier: Apache-2.0
//! Reporting a signal source as degraded, as not there, and as recovered.
//!
//! A source is degraded while something keeps it from delivering what it
//! should, and not there when the system it runs on has nothing to deliver:
//! a kernel without pressure information, a machine without agentfs. Both
//! are causes, and every cause is noted under a key that names it — what
//! is wrong and, when a cause belongs to one user, which user. A key never
//! holds anything that changes from one occurrence to the next, such as a
//! pid: a cause is forgotten by its key once it stops, and a key that
//! cannot be found again would keep the source down for good. A process
//! that exits while it is read and a unit that ends are not causes at all;
//! they are the system changing.
//!
//! What goes over the wire is one text per source: its causes, joined. It
//! is sent when noting or forgetting a cause changes that text, so a cause
//! that stays the same is reported once however often it recurs.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use wident_model::{Event, Source, SourceHealth};
use wident_providers::{clock::Clock, sink::EventSink};

use crate::log::{self, Level};
use crate::queue::Queue;

/// The causes known for one source.
#[derive(Default)]
struct Causes {
    /// Key of each cause → how bad it is and what happened the last time.
    details: BTreeMap<String, (SourceHealth, String)>,
    /// The text sent for this source last; empty when it was reported
    /// healthy.
    sent: String,
}

/// Keeps the causes of every source and reports a source when what is
/// known about it changes.
pub struct Reporter {
    /// The causes, by source.
    causes: Mutex<BTreeMap<&'static str, Causes>>,
    /// How many causes are known. It lets a source that works — the usual
    /// state, checked after every successful read — be forgotten without
    /// taking the lock.
    known: AtomicUsize,
    queue: Arc<Queue>,
    clock: Arc<dyn Clock>,
}

impl Reporter {
    /// A reporter that knows of no cause and reports through `queue`,
    /// stamped by `clock`.
    pub fn new(queue: Arc<Queue>, clock: Arc<dyn Clock>) -> Self {
        Self {
            causes: Mutex::new(BTreeMap::new()),
            known: AtomicUsize::new(0),
            queue,
            clock,
        }
    }

    /// Notes that `source` fails for the cause `key` and reports the source
    /// if that changes what it says about itself.
    ///
    /// `key` names the failure and nothing about the occasion (`"inspect"`,
    /// `"user-1000"`); what happened is `detail`.
    pub fn degrade(&self, source: Source, key: &str, detail: String) {
        self.note(source, key, SourceHealth::Degraded, detail);
    }

    /// Notes that the system has nothing to deliver for `source` under the
    /// cause `key` — nothing the daemon could do would change that — and
    /// reports the source if that changes what it says about itself.
    pub fn missing(&self, source: Source, key: &str, detail: String) {
        self.note(source, key, SourceHealth::Unavailable, detail);
    }

    /// Notes that reading `source` failed and reports the source if that
    /// changes what it says about itself. `kind` names the read
    /// (`"inspect"`, `"arm"`) and `what` says in words which read it is,
    /// without naming the process, the unit or the file it happened to.
    ///
    /// An error that comes down to the daemon not being allowed something
    /// is kept apart, under the key `"permission"`: what this daemon may do
    /// is the same next time whoever it reads, and it must not be forgotten
    /// because another read of the same kind was allowed.
    pub fn failed(&self, source: Source, kind: &str, error: &(dyn std::error::Error + 'static), what: &str) {
        match denied(error) {
            Some(denial) => self.degrade(source, "permission", format!("{what}: the daemon may not ({denial})")),
            None => self.degrade(source, kind, format!("{what}: {error}")),
        }
    }

    /// Forgets the cause `key` of `source`, because it stopped, and reports
    /// the source if that changes what it says about itself.
    pub fn resolve(&self, source: Source, key: &str) {
        if self.known.load(Ordering::Relaxed) == 0 {
            return;
        }
        let (changed, last, text, health) = {
            let mut causes = self.causes.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(known) = causes.get_mut(source.as_str()) else {
                return;
            };
            if known.details.remove(key).is_none() {
                return;
            }
            let text = text_of(known);
            let changed = text != known.sent;
            known.sent = text.clone();
            let last = known.details.is_empty();
            let health = health_of(&known.details);
            // A source without a cause is not kept: nothing is left to
            // forget.
            if last {
                causes.remove(source.as_str());
            }
            self.known.fetch_sub(1, Ordering::Relaxed);
            (changed, last, text, health)
        };
        if last {
            log::log(Level::Info, format_args!("{} is back", source.as_str()));
        }
        if changed {
            self.emit(source, health, text);
        }
    }

    fn note(&self, source: Source, key: &str, health: SourceHealth, detail: String) {
        let (fresh, changed, text, health) = {
            let mut causes = self.causes.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let known = causes.entry(source.as_str()).or_default();
            let fresh = known.details.insert(key.to_owned(), (health, detail.clone())).is_none();
            if fresh {
                self.known.fetch_add(1, Ordering::Relaxed);
            }
            let text = text_of(known);
            let changed = text != known.sent;
            known.sent = text.clone();
            let health = health_of(&known.details);
            (fresh, changed, text, health)
        };
        if fresh {
            log::log(Level::Warning, format_args!("{}: {detail}", source.as_str()));
        }
        if changed {
            self.emit(source, health, text);
        }
    }

    /// Reports the state of a source.
    fn emit(&self, source: Source, health: SourceHealth, detail: String) {
        self.queue.emit(self.clock.now_us(), Event::SourceStatus { source, health, detail });
    }
}

/// The system's own words for refusing a read, when that is what `error`
/// comes down to; it is looked for along the chain of causes.
fn denied(error: &(dyn std::error::Error + 'static)) -> Option<String> {
    let mut cause = Some(error);
    while let Some(error) = cause {
        if let Some(io) = error.downcast_ref::<std::io::Error>() {
            if io.kind() == std::io::ErrorKind::PermissionDenied {
                return Some(io.to_string());
            }
        }
        cause = error.source();
    }
    None
}

/// How bad the causes of a source are, all told: a failure to deliver
/// outranks something the system does not have, which is worth knowing but
/// asks for nothing.
fn health_of(details: &BTreeMap<String, (SourceHealth, String)>) -> SourceHealth {
    if details.values().any(|(health, _)| *health == SourceHealth::Degraded) {
        SourceHealth::Degraded
    } else if details.is_empty() {
        SourceHealth::Ok
    } else {
        SourceHealth::Unavailable
    }
}

/// The text of a source: its causes in key order, joined.
fn text_of(causes: &Causes) -> String {
    causes.details.values().map(|(_, detail)| detail.as_str()).collect::<Vec<_>>().join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use wident_providers::clock::MonotonicClock;

    fn reporter() -> Reporter {
        Reporter::new(Arc::new(Queue::new().expect("a queue")), Arc::new(MonotonicClock))
    }

    /// Every report the reporter sent, in order.
    fn reports(reporter: &Reporter) -> Vec<(SourceHealth, String)> {
        reporter
            .queue
            .drain()
            .events
            .into_iter()
            .map(|(_, event)| {
                let Event::SourceStatus { health, detail, .. } = event else {
                    panic!("a source was reported, nothing else: {event:?}");
                };
                (health, detail)
            })
            .collect()
    }

    #[test]
    fn a_cause_is_reported_once_however_often_it_recurs() {
        let reporter = reporter();
        for _ in 0..3 {
            reporter.degrade(Source::Procconn, "inspect", "a process cannot be read".to_owned());
        }
        assert_eq!(reports(&reporter), [(SourceHealth::Degraded, "a process cannot be read".to_owned())]);
    }

    #[test]
    fn another_outcome_of_the_same_cause_is_reported_and_nothing_else_is() {
        let reporter = reporter();
        reporter.degrade(Source::Systemd, "user-1000", "user 1000: refused".to_owned());
        assert_eq!(reports(&reporter).len(), 1);
        reporter.degrade(Source::Systemd, "user-1000", "user 1000: refused".to_owned());
        assert!(reports(&reporter).is_empty(), "the same cause again says nothing new");
        reporter.degrade(Source::Systemd, "user-1000", "user 1000: gone".to_owned());
        assert_eq!(reports(&reporter), [(SourceHealth::Degraded, "user 1000: gone".to_owned())]);
        // Another user is another cause, however it turns out.
        reporter.degrade(Source::Systemd, "user-1001", "user 1001: refused".to_owned());
        assert_eq!(
            reports(&reporter),
            [(SourceHealth::Degraded, "user 1000: gone; user 1001: refused".to_owned())]
        );
    }

    #[test]
    fn causes_are_joined_and_forgotten_one_by_one() {
        let reporter = reporter();
        reporter.missing(Source::Pipewire, "kernel", "the kernel has no PipeWire".to_owned());
        assert_eq!(
            reports(&reporter),
            [(SourceHealth::Unavailable, "the kernel has no PipeWire".to_owned())]
        );
        reporter.degrade(Source::Pipewire, "user-1000", "user 1000: no socket".to_owned());
        assert_eq!(
            reports(&reporter),
            [(SourceHealth::Degraded, "the kernel has no PipeWire; user 1000: no socket".to_owned())],
            "a failure outranks what is merely not there"
        );
        reporter.resolve(Source::Pipewire, "user-1000");
        assert_eq!(
            reports(&reporter),
            [(SourceHealth::Unavailable, "the kernel has no PipeWire".to_owned())]
        );
        reporter.resolve(Source::Pipewire, "kernel");
        assert_eq!(reports(&reporter), [(SourceHealth::Ok, String::new())]);
    }

    #[test]
    fn forgetting_what_was_never_noted_says_nothing() {
        let reporter = reporter();
        reporter.resolve(Source::Drm, "read");
        reporter.degrade(Source::Drm, "scan", "cannot be listed".to_owned());
        assert_eq!(reports(&reporter).len(), 1);
        reporter.resolve(Source::Drm, "read");
        reporter.resolve(Source::Drm, "scan");
        assert_eq!(reports(&reporter).len(), 1);
        reporter.resolve(Source::Drm, "scan");
        assert!(reports(&reporter).is_empty(), "the source is not known any more");
    }

    #[test]
    fn a_refusal_is_kept_apart_and_never_forgotten_by_an_allowed_read() {
        let reporter = reporter();
        let refused = wident_providers::psi::PsiError::Io(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        reporter.failed(Source::Psi, "arm", &refused, "a cgroup pressure trigger cannot be registered");
        assert_eq!(
            reports(&reporter),
            [(
                SourceHealth::Degraded,
                "a cgroup pressure trigger cannot be registered: the daemon may not (permission denied)".to_owned(),
            )]
        );
        // Another trigger is registered fine: that says nothing about the
        // one that was refused, and nothing is reported.
        reporter.resolve(Source::Psi, "arm");
        assert!(reports(&reporter).is_empty());
        reporter.resolve(Source::Psi, "permission");
        assert_eq!(reports(&reporter), [(SourceHealth::Ok, String::new())]);

        let failed = wident_providers::psi::PsiError::Io(std::io::Error::other("torn"));
        reporter.failed(Source::Psi, "arm", &failed, "a cgroup pressure trigger cannot be registered");
        assert_eq!(
            reports(&reporter),
            [(
                SourceHealth::Degraded,
                "a cgroup pressure trigger cannot be registered: pressure file: torn".to_owned(),
            )]
        );
    }

    #[test]
    fn two_sources_do_not_mix() {
        let reporter = reporter();
        reporter.degrade(Source::Psi, "cpu", "no cpu pressure".to_owned());
        reporter.degrade(Source::Drm, "read", "unreadable".to_owned());
        reporter.resolve(Source::Psi, "cpu");
        assert_eq!(
            reports(&reporter),
            [
                (SourceHealth::Degraded, "no cpu pressure".to_owned()),
                (SourceHealth::Degraded, "unreadable".to_owned()),
                (SourceHealth::Ok, String::new()),
            ]
        );
    }
}
