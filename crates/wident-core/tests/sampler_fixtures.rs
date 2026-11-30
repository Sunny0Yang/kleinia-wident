// SPDX-License-Identifier: Apache-2.0
//! The sampler against readings of the kleinia kernel: the cgroup fixtures
//! are read like the provider reads a cgroup, and their counters are turned
//! into levels over the interval that really passed between two readings.

mod support;

use support::{axis, fixture, id, sample, unit_appeared, Driver, Growth, SECOND, UNKNOWN};
use wident_core::sampler::{self, Cores, Direction, Growth as MemoryGrowth, Pattern, Pressure, Rate};
use wident_model::{CgroupStat, Manager};
use wident_rules::RuleSet;

const SYSTEM: Manager = Manager::System;
const USER: Manager = Manager::User(1000);
const SESSION: &str = "/user.slice/user-1000.slice/session-20.scope";

fn thresholds() -> wident_rules::Thresholds {
    *RuleSet::builtin().0.thresholds()
}

/// A reading with more of everything that grows: `cpu_usec` of CPU time,
/// `memory` bytes of memory, `read` bytes read in `requests` requests.
fn grew(base: CgroupStat, cpu_usec: u64, memory: u64, read: u64, requests: u64) -> CgroupStat {
    CgroupStat {
        cpu_usage_usec: base.cpu_usage_usec + cpu_usec,
        memory_current: base.memory_current.map(|current| current + memory),
        io: base.io.map(|io| wident_model::IoStat {
            rbytes: io.rbytes + read,
            rios: io.rios + requests,
            ..io
        }),
        ..base
    }
}

#[test]
fn the_busy_session_is_quantised_over_the_interval_that_really_passed() {
    let before = fixture("kleinia-session-busy/a");
    let after = fixture("kleinia-session-busy/b");
    assert_eq!(before.cpu_usage_usec, 489_024);
    assert_eq!(after.cpu_usage_usec, 1_164_447);
    assert_eq!(
        (before.memory_current, after.memory_current),
        (Some(165_310_464), Some(318_509_056))
    );
    // The shell's buffered writes had not reached storage between the two
    // readings, so the storage counters are the same.
    assert_eq!(before.io, after.io);
    assert!(!sampler::counters_regressed(&before, &after));

    let at = |milliseconds: u64| sampler::levels(&before, &after, milliseconds * 1000, &thresholds()).expect("rates");

    let second = at(1000);
    assert_eq!(second.cpu_cores, Cores::Single, "0.68 cores on average");
    assert_eq!(second.io_rate, Some(Rate::Unused));
    assert_eq!((second.io_direction, second.io_pattern), (None, None));
    assert_eq!(second.mem_growth, Some(MemoryGrowth::Fast), "153 MB/s");
    assert_eq!(
        (second.pressure_cpu, second.pressure_memory, second.pressure_io),
        (Pressure::Unused, Pressure::Unused, Pressure::Unused)
    );
    assert!(second.is_active());

    // The same counters over a shorter interval are a heavier load, and
    // over a long one almost none.
    assert_eq!(at(500).cpu_cores, Cores::Single, "1.35 cores");
    assert_eq!(at(100).cpu_cores, Cores::Multi, "6.75 cores");
    assert_eq!(at(10_000).cpu_cores, Cores::Single, "0.068 cores");
    let very_long = at(100_000);
    assert_eq!(very_long.cpu_cores, Cores::Unused, "0.007 cores");
    assert_eq!(very_long.mem_growth, Some(MemoryGrowth::Unused), "1.5 MB/s");
    assert!(!very_long.is_active());

    // Read backwards, the counters went down: that is not a rate.
    assert!(sampler::counters_regressed(&after, &before));
}

#[test]
fn the_idle_session_is_idle_over_a_second_and_busy_over_a_tenth() {
    let before = fixture("kleinia-session-idle/a");
    let after = fixture("kleinia-session-idle/b");
    assert_eq!(after.cpu_usage_usec - before.cpu_usage_usec, 9_190);
    let at = |milliseconds: u64| sampler::levels(&before, &after, milliseconds * 1000, &thresholds()).expect("rates");

    let second = at(1000);
    assert_eq!(second.cpu_cores, Cores::Unused, "0.009 cores is below the threshold");
    assert_eq!(second.io_rate, Some(Rate::Unused));
    assert_eq!(second.mem_growth, Some(MemoryGrowth::Unused));
    assert!(!second.is_active());
    // 9 ms of CPU time in 100 ms is a tenth of a core.
    assert_eq!(at(100).cpu_cores, Cores::Single);
    assert!(at(100).is_active());
}

#[test]
fn readings_closer_than_the_minimum_interval_say_nothing() {
    let before = fixture("kleinia-session-busy/a");
    let after = fixture("kleinia-session-busy/b");
    assert_eq!(sampler::levels(&before, &after, 0, &thresholds()), None);
    assert_eq!(
        sampler::levels(&before, &after, sampler::MIN_INTERVAL_US - 1, &thresholds()),
        None
    );
    let just = sampler::levels(&before, &after, sampler::MIN_INTERVAL_US, &thresholds()).expect("rates");
    assert_eq!(just.cpu_cores, Cores::Multi);
}

#[test]
fn a_service_that_moved_nothing_is_not_active() {
    let before = fixture("kleinia-system-service/a");
    let after = fixture("kleinia-system-service/b");
    assert_eq!(before, after, "the two readings of systemd-resolved are the same");
    let levels = sampler::levels(&before, &after, 1000 * 1000, &thresholds()).expect("rates");
    assert_eq!(levels.cpu_cores, Cores::Unused);
    assert_eq!(levels.io_rate, Some(Rate::Unused));
    assert_eq!(levels.mem_growth, Some(MemoryGrowth::Unused));
    assert_eq!(
        (levels.pressure_cpu, levels.pressure_memory, levels.pressure_io),
        (Pressure::Unused, Pressure::Unused, Pressure::Unused)
    );
    assert!(!levels.is_active());
}

#[test]
fn an_app_scope_with_an_empty_io_stat_has_storage_counters_that_are_zero() {
    let base = fixture("kleinia-app-scope");
    assert_eq!(base.cpu_usage_usec, 4_203);
    assert_eq!(base.memory_current, Some(0));
    assert_eq!(
        base.io,
        Some(wident_model::IoStat {
            rbytes: 0,
            wbytes: 0,
            rios: 0,
            wios: 0
        }),
        "an empty io.stat is a present file with zero counters"
    );
    assert_eq!(
        (base.cpu_some_total_usec, base.io_some_total_usec),
        (35_935, 0)
    );

    // Half a second later: a quarter core, 2 MB read in 40 requests of 50 KiB.
    let later = grew(base, 250_000, 0, 2_000_000, 40);
    let levels = sampler::levels(&base, &later, 500 * 1000, &thresholds()).expect("rates");
    assert_eq!(levels.cpu_cores, Cores::Single);
    assert_eq!(levels.io_rate, Some(Rate::Light), "4 MB/s");
    assert_eq!(levels.io_direction, Some(Direction::Read));
    assert_eq!(levels.io_pattern, Some(Pattern::Random), "50 KiB per request");
    assert_eq!(levels.mem_growth, Some(MemoryGrowth::Unused));
    assert!(levels.is_active());
}

#[test]
fn a_cgroup_without_io_stat_has_no_io_attributes_but_a_judged_memory() {
    let base = fixture("host-scope-without-io-stat");
    assert_eq!(base.io, None);
    assert_eq!(base.memory_current, Some(2_278_481_920));
    assert_eq!(base.cpu_usage_usec, 1_185_936_826);

    // A second later the scope grew by 50 MB and did nothing else.
    let later = grew(base, 0, 50_000_000, 0, 0);
    let levels = sampler::levels(&base, &later, 1000 * 1000, &thresholds()).expect("rates");
    assert_eq!(levels.io_rate, None, "no io.stat, no io.rate");
    assert_eq!(levels.io_direction, None);
    assert_eq!(levels.io_pattern, None);
    assert_eq!(levels.mem_growth, Some(MemoryGrowth::Fast), "the memory is judged regardless");
    assert_eq!(levels.cpu_cores, Cores::Unused);
    // The pressure files exist even where the io controller is off.
    assert_eq!(levels.pressure_io, Pressure::Unused);
    assert!(!levels.is_active());

    // Through the engine: the memory lane gets a value, the IO lane does
    // not.
    let unit = "app-zcode-1382139.scope";
    let mut driver = Driver::manual();
    driver.feed(0, unit_appeared(USER, unit, "/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service/app.slice/app-zcode-1382139.scope"));
    driver.feed(0, sample(USER, unit, base));
    driver.feed(1000, sample(USER, unit, later));
    driver.feed(2001, sample(USER, unit, grew(later, 0, 50_000_000, 0, 0)));
    let profile = driver.profile(&id(USER, unit));
    assert_eq!(axis(&profile, "mem"), "growing");
    assert_eq!(axis(&profile, "io"), UNKNOWN, "no IO evidence at all");
    assert_eq!(axis(&profile, "cpu"), "idle", "the CPU was read twice and did nothing");
}

#[test]
fn a_reading_too_close_to_the_previous_one_moves_neither_the_baseline_nor_the_levels() {
    let base = fixture("kleinia-session-busy/a");
    let later = fixture("kleinia-session-busy/b");
    let mut driver = Driver::manual();
    driver.feed(0, unit_appeared(SYSTEM, "session-20.scope", SESSION));
    driver.feed(0, sample(SYSTEM, "session-20.scope", base));
    // 50 ms later the counters of a whole second are already there.
    driver.feed(50, sample(SYSTEM, "session-20.scope", later));
    let profile = driver.profile("session-20.scope");
    assert_eq!(axis(&profile, "cpu"), UNKNOWN, "too close for a rate");

    // A second after the first reading: measured against that one, not
    // against the reading 50 ms later, which would have left no CPU time.
    driver.feed(1000, sample(SYSTEM, "session-20.scope", later));
    // A reading of the same kind a second later lets the rules settle.
    let again = grew(later, 500_000, 100_000_000, 0, 0);
    driver.feed(2001, sample(SYSTEM, "session-20.scope", again));
    let profile = driver.profile("session-20.scope");
    assert_eq!(axis(&profile, "cpu"), "background", "0.68 cores is a single core");
    assert_eq!(axis(&profile, "io"), "none");
    assert_eq!(axis(&profile, "mem"), "growing");
}

#[test]
fn counters_that_went_down_reset_the_baseline() {
    let base = fixture("kleinia-session-busy/a");
    let later = fixture("kleinia-session-busy/b");
    let mut driver = Driver::manual();
    driver.feed(0, unit_appeared(SYSTEM, "session-20.scope", SESSION));
    driver.feed(0, sample(SYSTEM, "session-20.scope", base));
    driver.feed(1000, sample(SYSTEM, "session-20.scope", later));
    driver.feed(2001, sample(SYSTEM, "session-20.scope", grew(later, 500_000, 100_000_000, 0, 0)));
    let before = driver.profile("session-20.scope");
    assert_eq!(axis(&before, "cpu"), "background");
    assert_eq!(axis(&before, "mem"), "growing");

    // The cgroup was recreated: every counter starts over, far below the
    // last reading.
    let fresh = CgroupStat {
        cpu_usage_usec: 1_000,
        cpu_some_total_usec: 10,
        cpu_full_total_usec: 5,
        io_some_total_usec: 20,
        io_full_total_usec: 10,
        mem_some_total_usec: 0,
        mem_full_total_usec: 0,
        memory_current: Some(1_000_000),
        io: Some(wident_model::IoStat {
            rbytes: 0,
            wbytes: 0,
            rios: 0,
            wios: 0,
        }),
    };
    driver.feed(3000, sample(SYSTEM, "session-20.scope", fresh));
    let after = driver.profile("session-20.scope");
    assert_eq!(axis(&after, "cpu"), "background", "the reading says nothing and the levels stay");
    assert_eq!(axis(&after, "mem"), "growing");

    // The recreated cgroup keeps three cores busy. Measured from the fresh
    // baseline that is a multi-core load; measured from the old one it
    // would be a counter that went down on every reading.
    driver.feed(4000, sample(SYSTEM, "session-20.scope", grew(fresh, 3_000_000, 0, 0, 0)));
    driver.feed(6001, sample(SYSTEM, "session-20.scope", grew(fresh, 9_000_000, 0, 0, 0)));
    let profile = driver.profile("session-20.scope");
    assert_eq!(axis(&profile, "cpu"), "throughput");
    assert_eq!(profile["scenario"], "batch-compute", "multi-core and not focused is batch work");
    assert_eq!(profile["axes"]["cpu"]["source"], "io.kleinia.core/batch-multicore");
}

#[test]
fn a_service_that_shows_no_activity_falls_asleep_with_idle_axes() {
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(SYSTEM, "postgresql-14.service", "/system.slice/postgresql-14.service"));
    driver.feed(0, unit_appeared(SYSTEM, "cron.service", "/system.slice/cron.service"));
    assert!(driver.engine.next_deadline_us().is_some(), "both are sampling");

    driver.advance(5 * SECOND);
    for unit in ["postgresql-14.service", "cron.service"] {
        let profile = driver.profile(unit);
        assert_eq!(axis(&profile, "cpu"), "idle", "{unit}");
        assert_eq!(axis(&profile, "io"), "none", "{unit}");
        assert_eq!(axis(&profile, "mem"), "stable", "{unit}");
        assert_eq!(profile["axes"]["cpu"]["source"], "io.kleinia.core/cpu-idle");
    }
    assert_eq!(driver.engine.next_deadline_us(), None, "an idle system needs no timer");
    assert_eq!(driver.engine.system_state(5 * SECOND * 1000).subjects, 2);
}

#[test]
fn an_active_subject_ramps_up_its_interval_and_settles_on_the_heartbeat() {
    let mut driver = Driver::new();
    driver.growing(SYSTEM, "session-20.scope", Growth::cores(1.0));
    driver.feed(0, unit_appeared(SYSTEM, "session-20.scope", SESSION));
    let until_next = |driver: &Driver| driver.engine.next_deadline_us().expect("an active subject keeps a timer") / 1000;

    // Every sample doubles the interval until the ceiling is reached.
    assert_eq!(until_next(&driver), 100);
    driver.advance(100);
    assert_eq!(until_next(&driver), 300);
    driver.advance(300);
    assert_eq!(until_next(&driver), 700);
    driver.advance(700);
    // The rules that match have dwelt for a second at 1100 ms, before the
    // ramp's next reading at 1500 ms: the reading is asked for then.
    assert_eq!(until_next(&driver), 1100);
    driver.advance(1100);
    assert_eq!(axis(&driver.profile("session-20.scope"), "cpu"), "background");
    // The ramp goes on from there.
    assert_eq!(until_next(&driver), 2700);
    driver.advance(2700);
    assert_eq!(until_next(&driver), 4700);
    // The last step of the ramp reaches the ceiling, which ends the ramp.
    driver.advance(4700);
    let profile = driver.profile("session-20.scope");
    assert_eq!(axis(&profile, "cpu"), "background");
    assert_eq!(axis(&profile, "io"), "none");
    assert_eq!(axis(&profile, "mem"), "stable");
    assert_eq!(profile["axes"]["cpu"]["stable_ms"], 3600);
    // The conclusions are settled: the heartbeat takes over.
    assert_eq!(until_next(&driver), 9700);
    driver.advance(9700);
    assert_eq!(until_next(&driver), 14_700);
}

#[test]
fn a_subject_whose_conclusions_never_settle_is_sampled_at_the_undecided_interval() {
    // Every other reading reports eight seconds of CPU time more than the
    // one before, whatever the interval: the load alternates between
    // nothing and many cores, so no rule's conditions ever hold long enough.
    let mut readings = 0_u64;
    let mut usage_usec = 0_u64;
    let mut driver = Driver::new();
    driver.counters(SYSTEM, "session-20.scope", move |_| {
        readings += 1;
        if readings % 2 == 0 {
            usage_usec += 8_000_000;
        }
        CgroupStat {
            cpu_usage_usec: usage_usec,
            ..Growth::STILL.stat(0)
        }
    });
    driver.feed(0, unit_appeared(SYSTEM, "session-20.scope", SESSION));
    let until_next = |driver: &Driver| driver.engine.next_deadline_us().expect("the subject keeps sampling") / 1000;

    // The ramp runs its course, switching between idle and busy samples.
    // A rule that matches at one reading pulls the next reading to the end
    // of its dwell when that comes first: the rules that always match end
    // their dwell at 1100 ms, and each CPU rule a second after it began.
    for moment in [100, 300, 500, 900, 1100, 1900, 2700, 3700, 4700, 5700, 6700] {
        assert_eq!(until_next(&driver), moment);
        driver.advance(moment);
    }
    // Out of the ramp: nothing is settled on the CPU lane, so every reading
    // is followed up in 500 ms.
    for moment in [7200, 7700, 8200, 8700, 9200, 9700] {
        assert_eq!(until_next(&driver), moment);
        driver.advance(moment);
    }

    // Nothing was published the whole time, and the subject never sleeps.
    let profile = driver.profile("session-20.scope");
    assert_eq!(axis(&profile, "cpu"), UNKNOWN);
    assert_eq!(axis(&profile, "io"), "none", "the storage counters do not move at all");
    assert_eq!(axis(&profile, "mem"), "stable");
}
