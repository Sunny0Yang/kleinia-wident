// SPDX-License-Identifier: Apache-2.0
//! How the three layers of a rule set fill the lanes of a subject through
//! the engine: behaviour rules, scenario definitions and name rules, in the
//! order the core consults them, and what the evidence of a profile says
//! about it.

mod support;

use support::{agents, axis, audio, audio_removed, changed, focus, id, sample, task, task_seen, unit_appeared, Driver, Growth, UNKNOWN};
use wident_model::{AudioDirection, AudioState, CgroupStat, Event, Manager};
use wident_rules::RuleSet;

const SYSTEM: Manager = Manager::System;
const USER: Manager = Manager::User(1000);
const SESSION: &str = "session-2.scope";
const SESSION_CGROUP: &str = "/user.slice/user-1000.slice/session-2.scope";
const APP_SLICE: &str = "/user.slice/user-1000.slice/user@1000.service/app.slice";

/// Heavy IO in both directions of large requests, a single core, and a
/// share of the time stalled on IO.
const MIXED_IO: Growth = Growth {
    cores: 1.0,
    read_mb_s: 20.0,
    write_mb_s: 20.0,
    request_bytes: 128 * 1024,
    mem_mb_s: 0.0,
    cpu_stall_pct: 0.0,
    io_stall_pct: 2.0,
    mem_stall_pct: 0.0,
};

fn source(profile: &serde_json::Value, lane: &str) -> String {
    profile["axes"][lane]["source"].as_str().unwrap_or("unknown").to_owned()
}

fn scenario(profile: &serde_json::Value) -> serde_json::Value {
    profile["scenario"].clone()
}

#[test]
fn of_the_behaviour_rules_that_held_long_enough_the_best_one_names_the_lane() {
    let mut driver = Driver::new();
    driver.growing(SYSTEM, SESSION, MIXED_IO);
    driver.feed(0, unit_appeared(SYSTEM, SESSION, SESSION_CGROUP));

    // Three behaviour rules match the IO from the first reading on:
    // `io-latency` (0.2) and `io-pressure-latency` (0.5) after one second,
    // `io-mixed` (0.5, two conditions) after two. One second in, the more
    // confident of the two that are ready is published.
    driver.advance(1500);
    let profile = driver.profile(SESSION);
    assert_eq!(axis(&profile, "io"), "latency");
    assert_eq!(source(&profile, "io"), "io.kleinia.core/io-pressure-latency");
    assert_eq!(profile["axes"]["io"]["confidence"], 0.5);
    assert_eq!(
        profile["evidence"],
        serde_json::json!([
            {"kind": "fallback", "rule": "io.kleinia.core/cpu-background", "confidence": 0.5, "lanes": ["cpu"]},
            {"kind": "fallback", "rule": "io.kleinia.core/io-pressure-latency", "confidence": 0.5, "lanes": ["io"]},
            {"kind": "fallback", "rule": "io.kleinia.core/mem-streaming", "confidence": 0.6, "lanes": ["mem"]}
        ])
    );

    // `io-mixed` has now held long enough. It is as confident as the rule
    // in print and matched more conditions, so it outranks it; being lateral
    // to the published value it still has to wait the quiet period.
    driver.advance(3100);
    assert_eq!(axis(&driver.profile(SESSION), "io"), "latency");
    driver.advance(6100);
    let profile = driver.profile(SESSION);
    assert_eq!(axis(&profile, "io"), "mixed");
    assert_eq!(source(&profile, "io"), "io.kleinia.core/io-mixed");
    assert_eq!(
        profile["evidence"].as_array().expect("list").len(),
        3,
        "one entry per published lane: {}",
        profile["evidence"]
    );
}

#[test]
fn a_name_rule_outranks_the_behaviour_on_every_lane_it_declares() {
    let mut driver = Driver::new();
    driver.growing(SYSTEM, SESSION, Growth::cores(1.0));
    driver.feed(0, unit_appeared(SYSTEM, SESSION, SESSION_CGROUP));
    driver.advance(1500);
    // Behaviour alone: a single core of a subject nobody looks at.
    assert_eq!(axis(&driver.profile(SESSION), "cpu"), "background");

    // A build tool shows up: the name rule decides every lane at once.
    let outputs = driver.feed(2000, task_seen(5001, 7, "make", SESSION_CGROUP));
    assert_eq!(changed(&outputs), [SESSION]);
    let profile = driver.profile(SESSION);
    assert_eq!(axis(&profile, "cpu"), "throughput");
    assert_eq!(axis(&profile, "io"), "latency");
    assert_eq!(axis(&profile, "mem"), "stable");
    assert_eq!(scenario(&profile), "build");
    assert_eq!(
        profile["evidence"],
        serde_json::json!([{
            "kind": "name",
            "rule": "io.kleinia.apps.dev/build-tools",
            "confidence": 0.9,
            "lanes": ["cpu", "io", "mem", "scenario"]
        }])
    );
    assert_eq!(profile["identity"]["names"], serde_json::json!(["make"]));

    // The user looks at it and it starts streaming: behaviour that would
    // say `interactive` or `stream-read` changes nothing the name rule owns.
    driver.feed(2100, focus(1000, 5001, false));
    driver.growing(SYSTEM, SESSION, Growth {
        read_mb_s: 40.0,
        request_bytes: 1024 * 1024,
        ..Growth::cores(1.0)
    });
    driver.feed(2200, agents(wident_model::AgentClass::App, &[5001]));
    driver.advance(12_000);
    let profile = driver.profile(SESSION);
    assert_eq!(axis(&profile, "cpu"), "throughput");
    assert_eq!(axis(&profile, "io"), "latency");
    assert_eq!(axis(&profile, "mem"), "stable");
    assert_eq!(scenario(&profile), "build");
    assert_eq!(profile["attention"]["state"], "focused");
}

#[test]
fn a_scenario_definition_fills_only_the_lanes_the_name_rule_left_open() {
    let unit = "app-gnome-org.example.Backup-7000.scope";
    let cgroup = format!("{APP_SLICE}/{unit}");
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(USER, unit, &cgroup));
    driver.feed(1, task_seen(7000, 3, "rsync", &cgroup));
    // `transfer-tools` declares the scenario and the CPU need.
    let profile = driver.profile(&id(USER, unit));
    assert_eq!(axis(&profile, "cpu"), "background");
    assert_eq!(scenario(&profile), "backup-transfer");
    assert_eq!(axis(&profile, "io"), UNKNOWN);

    // A video call starts: its definition would call the subject
    // `video-call` and keep it `interactive`, but the name rule owns the
    // scenario and the CPU lane. The IO lane is open, so the definition
    // fills that.
    driver.feed(
        2,
        audio(1, 7000, AudioDirection::Capture, true, Some("Communication"), AudioState::Running),
    );
    driver.advance(1500);
    let profile = driver.profile(&id(USER, unit));
    assert_eq!(scenario(&profile), "backup-transfer");
    assert_eq!(axis(&profile, "cpu"), "background");
    assert_eq!(axis(&profile, "io"), "latency");
    assert_eq!(source(&profile, "io"), "io.kleinia.core/video-call");
    assert_eq!(profile["axes"]["io"]["confidence"], 0.9);
    // Memory was left to the behaviour rules.
    assert_eq!(axis(&profile, "mem"), "stable");
    assert_eq!(
        profile["evidence"],
        serde_json::json!([
            {"kind": "name", "rule": "io.kleinia.apps.dev/transfer-tools", "confidence": 0.8, "lanes": ["cpu", "scenario"]},
            {"kind": "scenario", "rule": "io.kleinia.core/video-call", "confidence": 0.9, "lanes": ["io"]},
            {"kind": "fallback", "rule": "io.kleinia.core/mem-stable", "confidence": 0.5, "lanes": ["mem"]}
        ])
    );
}

#[test]
fn a_scenario_definition_decides_every_lane_when_no_name_rule_matches() {
    let unit = "app-gnome-zoom-6001.scope";
    let cgroup = format!("{APP_SLICE}/{unit}");
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(USER, unit, &cgroup));
    driver.feed(1, task_seen(6001, 3, "zoom", &cgroup));
    assert_eq!(scenario(&driver.profile(&id(USER, unit))), serde_json::Value::Null);

    // The definition has to hold for its dwell time of one second.
    driver.feed(
        2,
        audio(1, 6001, AudioDirection::Capture, true, Some("Communication"), AudioState::Running),
    );
    assert_eq!(scenario(&driver.profile(&id(USER, unit))), serde_json::Value::Null);
    driver.advance(1001);
    assert_eq!(scenario(&driver.profile(&id(USER, unit))), serde_json::Value::Null, "not yet a second");
    // Before the next reading: the behaviour has not had one since the
    // definition settled, so nothing of it is published yet.
    driver.advance(1099);
    let profile = driver.profile(&id(USER, unit));
    assert_eq!(scenario(&profile), "video-call");
    assert_eq!(axis(&profile, "cpu"), "interactive");
    assert_eq!(axis(&profile, "io"), "latency");
    assert_eq!(axis(&profile, "mem"), UNKNOWN, "the definition declares no memory need");
    assert_eq!(
        profile["evidence"],
        serde_json::json!([{
            "kind": "scenario",
            "rule": "io.kleinia.core/video-call",
            "confidence": 0.9,
            "lanes": ["cpu", "io", "scenario"]
        }])
    );

    // The call ends: the scenario and the needs it brought leave after the
    // quiet period, and what the behaviour rules see takes over.
    driver.feed(2000, audio_removed(1));
    assert_eq!(scenario(&driver.profile(&id(USER, unit))), "video-call");
    driver.advance(4999);
    assert_eq!(scenario(&driver.profile(&id(USER, unit))), "video-call");
    driver.advance(5000);
    let profile = driver.profile(&id(USER, unit));
    assert_eq!(scenario(&profile), serde_json::Value::Null);
    assert_eq!(axis(&profile, "cpu"), "idle");
    assert_eq!(axis(&profile, "io"), "none");
    assert_eq!(axis(&profile, "mem"), "stable");
    assert!(profile["evidence"].as_array().expect("list").iter().all(|entry| entry["kind"] == "fallback"));
}

/// A reading with `usage_usec` of CPU time and nothing else.
fn cpu(usage_usec: u64) -> CgroupStat {
    CgroupStat {
        cpu_usage_usec: usage_usec,
        ..Growth::STILL.stat(0)
    }
}

#[test]
fn a_rule_that_stopped_matching_before_it_dwelt_long_enough_starts_over() {
    let mut driver = Driver::manual();
    driver.feed(0, unit_appeared(SYSTEM, SESSION, SESSION_CGROUP));
    driver.feed(0, sample(SYSTEM, SESSION, cpu(0)));

    // Three cores for half a second: `batch-multicore` matches and has to
    // hold for the fallback dwell, one second.
    driver.feed(1000, sample(SYSTEM, SESSION, cpu(3_000_000)));
    assert_eq!(axis(&driver.profile(SESSION), "cpu"), UNKNOWN);
    // A single core for the next half second: the rule does not match any
    // more, and the time it had held counts for nothing.
    driver.feed(1500, sample(SYSTEM, SESSION, cpu(3_500_000)));
    assert_eq!(axis(&driver.profile(SESSION), "cpu"), UNKNOWN);
    // Five cores again: the dwell starts over here.
    driver.feed(2000, sample(SYSTEM, SESSION, cpu(6_000_000)));
    assert_eq!(
        axis(&driver.profile(SESSION), "cpu"),
        UNKNOWN,
        "a second since the rule first matched, but not in a row"
    );
    driver.feed(2500, sample(SYSTEM, SESSION, cpu(8_500_000)));
    assert_eq!(axis(&driver.profile(SESSION), "cpu"), UNKNOWN, "half a second in a row");
    driver.feed(2999, sample(SYSTEM, SESSION, cpu(10_995_000)));
    assert_eq!(axis(&driver.profile(SESSION), "cpu"), UNKNOWN, "one millisecond short");
    driver.feed(3000, sample(SYSTEM, SESSION, cpu(11_000_000)));
    let profile = driver.profile(SESSION);
    assert_eq!(axis(&profile, "cpu"), "throughput");
    assert_eq!(scenario(&profile), "batch-compute");
    assert_eq!(source(&profile, "cpu"), "io.kleinia.core/batch-multicore");
}

#[test]
fn a_name_rule_that_stops_matching_loses_its_lanes_after_the_quiet_period() {
    let unit = "app-gnome-play-4242.scope";
    let cgroup = format!("{APP_SLICE}/{unit}");
    let id = id(USER, unit);
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(USER, unit, &cgroup));
    driver.feed(1, task(4242, 9, "play", Some("/games/play"), &cgroup, &[("SteamAppId", "730")], None));
    let profile = driver.profile(&id);
    assert_eq!(axis(&profile, "cpu"), "interactive");
    assert_eq!(axis(&profile, "io"), "latency");
    assert_eq!(scenario(&profile), "game");
    assert_eq!(source(&profile, "cpu"), "io.kleinia.apps.games/steam-game");
    // The first reading is the baseline, two idle readings after it settle
    // everything; then the subject needs no timer.
    driver.advance(201);
    assert_eq!(driver.engine.next_deadline_us(), None, "nothing moves and everything is settled");

    // The process is gone: behaviour alone says the subject is idle, which
    // is less urgent than what the name rule said.
    let outputs = driver.feed(2000, Event::TaskGone {
        task: wident_model::TaskId {
            pid: 4242,
            start_ticks: 9,
        },
    });
    // The Steam AppID the task carried is gone with it; the lanes are not.
    assert_eq!(changed(&outputs), [id.as_str()]);
    assert_eq!(driver.profile(&id)["identity"]["steam_appid"], serde_json::Value::Null);
    let profile = driver.profile(&id);
    assert_eq!(axis(&profile, "cpu"), "interactive");
    assert_eq!(scenario(&profile), "game");
    assert_eq!(driver.engine.next_deadline_us(), Some(2_100_000), "the subject is sampled again");

    let outputs = driver.advance(4999);
    assert!(changed(&outputs).is_empty(), "nothing is published during the quiet period");
    let profile = driver.profile(&id);
    assert_eq!(axis(&profile, "cpu"), "interactive");
    assert_eq!(scenario(&profile), "game");
    let outputs = driver.advance(5000);
    assert_eq!(changed(&outputs), [id.as_str()]);
    let profile = driver.profile(&id);
    assert_eq!(axis(&profile, "cpu"), "idle");
    assert_eq!(axis(&profile, "io"), "none");
    assert_eq!(axis(&profile, "mem"), "stable", "the same value from another rule is no change");
    assert_eq!(scenario(&profile), serde_json::Value::Null);
    assert_eq!(source(&profile, "cpu"), "io.kleinia.core/cpu-idle");
}

#[test]
fn a_clash_of_name_rules_is_recorded_with_the_rule_that_lost() {
    let unit = "session-2.scope";
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(SYSTEM, unit, SESSION_CGROUP));
    // `cargo` is a build tool, and the command line names llama.cpp, which
    // is what the inference engines rule also looks for. Both rules match
    // with the same specificity: the later-loaded one is used.
    driver.feed(
        1,
        task(
            8000,
            4,
            "cargo",
            Some("/usr/bin/cargo"),
            SESSION_CGROUP,
            &[],
            Some("cargo build --manifest-path ../llama.cpp/bindings/Cargo.toml"),
        ),
    );
    let profile = driver.profile(unit);
    assert_eq!(scenario(&profile), "inference");
    assert_eq!(axis(&profile, "cpu"), UNKNOWN, "the winner declares no CPU need");
    assert_eq!(
        profile["evidence"],
        serde_json::json!([
            {"kind": "name", "rule": "io.kleinia.apps.dev/inference-engines", "confidence": 0.9, "lanes": ["scenario"]},
            {"kind": "conflict", "rule": "io.kleinia.apps.dev/build-tools", "confidence": 0.0, "lanes": []}
        ])
    );
    assert!(!profile.to_string().contains("llama.cpp"), "the command line itself stays private");

    // Without the command line there is no second reading and no clash.
    let outputs = driver.feed(
        2,
        task(8000, 4, "cargo", Some("/usr/bin/cargo"), SESSION_CGROUP, &[], Some("cargo build")),
    );
    assert_eq!(changed(&outputs), [unit]);
    let profile = driver.profile(unit);
    assert_eq!(scenario(&profile), "build");
    assert_eq!(axis(&profile, "cpu"), "throughput");
    assert_eq!(
        profile["evidence"],
        serde_json::json!([{
            "kind": "name",
            "rule": "io.kleinia.apps.dev/build-tools",
            "confidence": 0.9,
            "lanes": ["cpu", "io", "mem", "scenario"]
        }])
    );
}

#[test]
fn the_rule_set_of_the_repository_is_what_these_tests_assume() {
    let rules = RuleSet::load(&[std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../rules.d")]).0;
    for scenario in ["batch-compute", "video-call", "game", "build", "inference", "backup-transfer", "virtual-machine"] {
        assert!(rules.has_scenario(scenario), "{scenario} is declared");
    }
    assert!(!rules.has_scenario("no-such-scenario"));
    assert_eq!(
        rules.profile_needs("build"),
        Some(wident_rules::Needs {
            cpu: Some(wident_model::CpuNeed::Throughput),
            io: Some(wident_model::IoNeed::Latency),
            mem: Some(wident_model::MemNeed::Stable)
        })
    );
    assert_eq!(rules.timing().quiet_ms, 3000);
    assert_eq!(rules.timing().cooldown_ms, 2000);
}

#[test]
fn evidence_that_stopped_asserting_a_value_for_the_quiet_period_ends_it_even_if_it_comes_back() {
    let unit = "app-gnome-zoom-6001.scope";
    let cgroup = format!("{APP_SLICE}/{unit}");
    let id = id(USER, unit);
    let scenario = |driver: &Driver| driver.profile(&id)["scenario"].clone();
    let microphone = |node| audio(node, 6001, AudioDirection::Capture, true, Some("Communication"), AudioState::Running);
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(USER, unit, &cgroup));
    driver.feed(1, task_seen(6001, 3, "zoom", &cgroup));
    driver.feed(2, microphone(1));
    driver.advance(1500);
    assert_eq!(scenario(&driver), "video-call");

    // The microphone goes away at 2 s. A new one with the same role opens
    // at 4.3 s, but a definition counts only once it has held for a second,
    // which is after the quiet period of leaving is over.
    driver.feed(2000, audio_removed(1));
    driver.feed(4300, microphone(2));
    assert_eq!(scenario(&driver), "video-call", "the quiet period of leaving is not over");
    driver.advance(4900);
    assert_eq!(scenario(&driver), "video-call");

    // Three seconds after the first stream went away, no definition had
    // asserted the scenario for long enough: the lane publishes none.
    driver.advance(5000);
    assert_eq!(scenario(&driver), serde_json::Value::Null);
    // What the behaviour rules saw all along takes the lanes the definition
    // held: an idle subject without IO.
    assert_eq!(axis(&driver.profile(&id), "io"), "none");
    assert_eq!(axis(&driver.profile(&id), "cpu"), "idle");

    // The new stream has held for a second: coming back from none is a first
    // conclusion and takes effect at once.
    driver.advance(5299);
    assert_eq!(scenario(&driver), serde_json::Value::Null);
    driver.advance(5300);
    assert_eq!(scenario(&driver), "video-call");
    assert_eq!(axis(&driver.profile(&id), "io"), "latency");
    assert_eq!(axis(&driver.profile(&id), "cpu"), "interactive");
    // Five announcements in all: the new subject, the scenario with the
    // memory need, the end, and the return.
    assert_eq!(driver.profiles.iter().filter(|(subject, _)| subject == &id).count(), 5);
}
