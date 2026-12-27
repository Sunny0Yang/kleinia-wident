// SPDX-License-Identifier: Apache-2.0
//! Driving the core with a clock that only moves when told to.
//!
//! In a replay nothing waits: events are handled at the time they were
//! observed, and the timers of the core fire in deadline order up to that
//! time. The result is the same as if the observations had arrived live,
//! because the core sees nothing but the events and the times.
//!
//! Commands the core issues go nowhere in a replay: the answers are already
//! in the trace. Timers still pending when the last record has been handled
//! stay pending, because the trace says nothing about the time after it.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use wident_core::{Engine, Output};
use wident_model::{Event, Profile, SystemState};
use wident_rules::RuleSet;

use crate::metrics::{Published, SubjectTimeline, Timeline};
use crate::trace::{Record, TraceError};

/// The most timer firings one replay may produce. A core that keeps
/// re-arming a timer without end is broken and would hang the replay for
/// good.
pub const MAX_STEPS: usize = 1_000_000;

/// The core armed timers without end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Runaway {
    /// The time the replay was advancing to.
    pub until_us: u64,
    /// How many timers had fired when it gave up.
    pub steps: usize,
}

impl fmt::Display for Runaway {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "more than {} timers fired before {} us: the core re-arms a timer without end",
            self.steps, self.until_us
        )
    }
}

impl std::error::Error for Runaway {}

/// One thing the core produced, with the time it was produced at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    /// Monotonic microsecond.
    pub at_us: u64,
    /// What the core produced: a command for the sources, or a change.
    pub output: Output,
}

/// The core under a clock that is moved explicitly.
pub struct Driver {
    engine: Engine,
    now_us: u64,
    /// When the first record was handled: where the labels count from.
    first_us: Option<u64>,
    steps: Vec<Step>,
    timers_fired: u64,
    published: Vec<(u64, String, Profile)>,
    /// The subjects the core took away, with the time.
    removals: Vec<(u64, String)>,
    system: Vec<(u64, SystemState)>,
}

impl Driver {
    /// A driver with a fresh core driven by `rules`, at time zero.
    pub fn new(rules: RuleSet) -> Self {
        Self {
            engine: Engine::new(rules),
            now_us: 0,
            first_us: None,
            steps: Vec::new(),
            timers_fired: 0,
            published: Vec::new(),
            removals: Vec::new(),
            system: Vec::new(),
        }
    }

    /// The core.
    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    /// The time the clock stands at.
    pub fn now_us(&self) -> u64 {
        self.now_us
    }

    /// When the first record was handled; `None` when none was.
    pub fn first_us(&self) -> Option<u64> {
        self.first_us
    }

    /// How many core timers have fired so far.
    pub fn timers_fired(&self) -> u64 {
        self.timers_fired
    }

    /// Everything the core produced since the last call.
    pub fn take_steps(&mut self) -> Vec<Step> {
        std::mem::take(&mut self.steps)
    }

    /// Moves the clock to `until_us`, firing every core timer that is due
    /// by then, in deadline order. An earlier time than the clock's is
    /// ignored: the clock never goes back.
    pub fn advance_to(&mut self, until_us: u64) -> Result<(), Runaway> {
        let until = until_us.max(self.now_us);
        let mut rounds = 0usize;
        while let Some(deadline) = self.engine.next_deadline_us() {
            if deadline > until {
                break;
            }
            let now = deadline.max(self.now_us);
            let (count, outputs) = self.engine.due_timers(now);
            self.now_us = now;
            self.timers_fired += count as u64;
            self.collect(now, outputs);
            rounds += 1;
            if rounds > MAX_STEPS {
                return Err(Runaway { until_us: until, steps: rounds });
            }
        }
        self.now_us = until;
        Ok(())
    }

    /// Handles one event observed at `at_us`. The clock first moves to the
    /// event; an event that is older than the clock is handled at the
    /// clock's time.
    pub fn handle(&mut self, at_us: u64, event: Event) -> Result<(), Runaway> {
        self.first_us.get_or_insert(at_us);
        let at = at_us.max(self.now_us);
        self.advance_to(at)?;
        let outputs = self.engine.handle(at, event);
        self.collect(at, outputs);
        Ok(())
    }

    /// Everything published, in time order: the time, the subject and the
    /// profile in force from then on.
    pub fn published(&self) -> &[(u64, String, Profile)] {
        &self.published
    }

    /// Every change of the system-wide state, with its time.
    pub fn system_changes(&self) -> &[(u64, SystemState)] {
        &self.system
    }

    fn collect(&mut self, at_us: u64, outputs: Vec<Output>) {
        for output in outputs {
            match &output {
                Output::ProfileChanged { unit } => {
                    if let Some(profile) = self.engine.profile(unit) {
                        self.published.push((at_us, unit.clone(), profile));
                    }
                }
                Output::SystemChanged => {
                    self.system.push((at_us, self.engine.system_state(at_us)));
                }
                Output::SubjectRemoved { unit } => {
                    self.removals.push((at_us, unit.clone()));
                }
                Output::Command(_) => {}
            }
            self.steps.push(Step { at_us, output });
        }
    }
}

/// What a replay published.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Replay {
    /// Per subject timeline.
    pub timeline: Timeline,
    /// System-wide state changes, in time order.
    pub system: Vec<(u64, SystemState)>,
    /// How many things the core produced.
    pub steps: usize,
    /// How many core timers fired.
    pub timers_fired: u64,
    by_unit: BTreeMap<String, Vec<(u64, String, Profile)>>,
}

impl Replay {
    /// Collects what a driver published.
    fn from_driver(driver: Driver) -> Self {
        let mut by_unit: BTreeMap<String, Vec<(u64, String, Profile)>> = BTreeMap::new();
        // The labels count from the first record of the trace, as the format
        // says: from the moment the daemon was started to observe, not
        // from the moment it first published something.
        let base_us = driver.first_us.unwrap_or(0);
        for entry in driver.published {
            by_unit.entry(entry.1.clone()).or_default().push(entry);
        }
        // A removal ends what was in force: from then on nothing is
        // published for the subject, which is how the daemon answers for
        // a subject that is gone, until a coming-back begins a new state.
        // What was published and when the subject was taken away are
        // merged into one timeline per subject.
        let mut states: BTreeMap<String, Vec<(u64, Option<Published>)>> = by_unit
            .iter()
            .map(|(unit, profiles)| {
                (
                    unit.clone(),
                    profiles.iter().map(|(at, _, profile)| (*at, Some(Published::of(profile)))).collect(),
                )
            })
            .collect();
        for (at_us, unit) in &driver.removals {
            states.entry(unit.clone()).or_default().push((*at_us, None));
        }
        for timeline in states.values_mut() {
            timeline.sort_unstable_by_key(|(at_us, _)| *at_us);
        }
        let subjects = states.into_iter().map(|(unit, states)| (unit, SubjectTimeline { states })).collect();
        Replay {
            timeline: Timeline { base_us, end_us: driver.now_us, subjects },
            system: driver.system,
            steps: driver.steps.len(),
            timers_fired: driver.timers_fired,
            by_unit,
        }
    }

    /// Every profile published for `unit`, in time order.
    pub fn profiles_of(&self, unit: &str) -> &[(u64, String, Profile)] {
        self.by_unit.get(unit).map_or(&[], Vec::as_slice)
    }

    /// The profile in force for `unit` at `at_us`; `None` before the first
    /// one was published, after the subject was taken away, and in the
    /// gap of a subject that came back under the same name.
    pub fn profile_at(&self, unit: &str, at_us: u64) -> Option<&Profile> {
        // Nothing is in force exactly when the timeline has no state for
        // the moment, which is what its `None` states mark.
        if self.timeline.subjects.get(unit).and_then(|subject| subject.at(at_us)).is_none() {
            return None;
        }
        let profiles = self.profiles_of(unit);
        let index = profiles.partition_point(|(at, _, _)| *at <= at_us);
        index.checked_sub(1).map(|index| &profiles[index].2)
    }

    /// A replay reduced to what was published, for tests and for the
    /// expected files: `entries` are the publications in time order.
    pub fn from_publication(
        base_us: u64,
        end_us: u64,
        entries: Vec<(u64, String, Profile)>,
    ) -> Self {
        let driver = Driver {
            engine: Engine::new(RuleSet::builtin().0),
            now_us: end_us,
            first_us: Some(base_us),
            steps: Vec::new(),
            timers_fired: 0,
            published: entries,
            removals: Vec::new(),
            system: Vec::new(),
        };
        let mut replay = Self::from_driver(driver);
        replay.timeline.base_us = base_us;
        replay
    }

    /// The subjects anything was published for.
    pub fn subjects(&self) -> impl Iterator<Item = &str> {
        self.by_unit.keys().map(String::as_str)
    }
}

/// Replays records through a fresh core.
pub fn replay(records: &[Record], rules: &RuleSet) -> Result<Replay, Runaway> {
    let mut driver = Driver::new(rules.clone());
    for record in records {
        driver.handle(record.t, record.e.clone())?;
    }
    Ok(Replay::from_driver(driver))
}

/// Why a trace file cannot be replayed.
#[derive(Debug)]
pub struct ReplayError {
    path: String,
    failure: ReplayFailure,
}

/// What stopped a replay.
#[derive(Debug)]
enum ReplayFailure {
    /// The trace could not be read.
    Trace(TraceError),
    /// The core armed timers without end.
    Runaway(Runaway),
}

impl fmt::Display for ReplayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.failure {
            ReplayFailure::Trace(error) => write!(f, "{error}"),
            ReplayFailure::Runaway(error) => write!(f, "{}: {error}", self.path),
        }
    }
}

impl std::error::Error for ReplayError {}

/// Replays a trace file through a fresh core.
pub fn replay_file(path: &Path, rules: &RuleSet) -> Result<Replay, ReplayError> {
    let records = crate::trace::read(path).map_err(|error| ReplayError {
        path: path.display().to_string(),
        failure: ReplayFailure::Trace(error),
    })?;
    replay(&records, rules).map_err(|error| ReplayError {
        path: path.display().to_string(),
        failure: ReplayFailure::Runaway(error),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use wident_model::Manager;

    #[test]
    fn a_subject_that_is_taken_away_publishes_nothing_any_more() {
        let mut driver = Driver::new(RuleSet::builtin().0);
        driver
            .handle(
                1_000_000,
                Event::UnitAppeared {
                    manager: Manager::User(1000),
                    unit: "app-wident-test.scope".to_owned(),
                    cgroup: "user.slice/user-1000.slice/user@1000.service/app.slice/app-wident-test.scope".to_owned(),
                    main_pid: Some(4242),
                },
            )
            .expect("handled");
        driver
            .handle(
                2_000_000,
                Event::UnitRemoved {
                    manager: Manager::User(1000),
                    unit: "app-wident-test.scope".to_owned(),
                },
            )
            .expect("handled");
        let replay = Replay::from_driver(driver);
        let unit = "user-1000/app-wident-test.scope";
        assert_eq!(replay.profile_at(unit, 999_999), None, "nothing before the subject appeared");
        assert!(replay.profile_at(unit, 1_500_000).is_some(), "the subject is served while it is there");
        assert_eq!(replay.profile_at(unit, 2_000_000), None, "from the removal on nothing is in force");
        assert!(replay.timeline.subjects[unit].at(3_000_000).is_none());
    }
}
