// SPDX-License-Identifier: Apache-2.0
//! Tests of loading, merging and evaluating rule packs.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use proptest::prelude::*;
use wident_model::{CpuNeed, IoNeed, MemNeed};

use super::*;

/// A private directory that removes itself.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "wident-rules-test-{}-{tag}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("scratch directory is created");
        Self(dir)
    }

    fn write(&self, name: &str, text: &str) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, text).expect("file is written");
        path
    }

    fn load(&self) -> (RuleSet, Vec<RejectedPack>) {
        RuleSet::load(&[self.0.clone()])
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Loads each `(file name, pack)` pair as its own file in one directory.
fn load_packs(packs: &[(&str, &str)]) -> (RuleSet, Vec<RejectedPack>) {
    let scratch = Scratch::new("packs");
    for (name, text) in packs {
        scratch.write(name, text);
    }
    scratch.load()
}

/// Everything about a rule set except where its packs came from.
fn fingerprint(set: &RuleSet) -> String {
    let mut text = String::new();
    for pack in set.packs() {
        text.push_str(&format!("pack {} {}\n", pack.id, pack.builtin));
    }
    text.push_str(&format!("thresholds {:?}\n", set.thresholds()));
    text.push_str(&format!("timing {:?}\n", set.timing()));
    for scenario in &set.scenarios {
        text.push_str(&format!("scenario {scenario:?}\n"));
    }
    for profile in &set.profiles {
        text.push_str(&format!("profile {profile:?}\n"));
    }
    for rule in &set.apps {
        text.push_str(&format!("app {rule:?}\n"));
    }
    for rule in &set.fallbacks {
        text.push_str(&format!("fallback {rule:?}\n"));
    }
    text
}

fn shipped() -> RuleSet {
    let (set, rejected) = RuleSet::load(&[PathBuf::from(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../rules.d"),
    )]);
    assert!(rejected.is_empty(), "{rejected:#?}");
    set
}

/// The best hit that declares a lane.
fn lane<'a>(hits: &'a [Hit], name: &str) -> Option<&'a Hit> {
    hits.iter().find(|hit| match name {
        "cpu" => hit.needs.cpu.is_some(),
        "io" => hit.needs.io.is_some(),
        "mem" => hit.needs.mem.is_some(),
        "scenario" => hit.scenario.is_some(),
        _ => unreachable!(),
    })
}

fn view(pairs: &[(&str, &[&str])]) -> View {
    pairs.iter().copied().map(|(key, values)| (key, values.to_vec())).collect()
}

const APP_RULE: &str = r#"{"schema":1,"id":"p.a","apps":[
  {"id":"r","match":{"desktop_id":"org.example.App"},"cpu":"background","confidence":0.5}
]}"#;

#[test]
fn the_builtin_core_pack_loads_cleanly_and_defines_every_number() {
    let (set, rejected) = RuleSet::builtin();
    assert!(rejected.is_empty(), "{rejected:#?}");
    assert!(set.builtin_only());
    assert_eq!(set.packs().len(), 1);
    assert!(set.packs()[0].builtin);
    assert_eq!(set.packs()[0].id, "io.kleinia.core");

    let thresholds = set.thresholds();
    for value in [
        thresholds.cpu_idle_cores,
        thresholds.cpu_multi_cores,
        thresholds.io_light_mb_s,
        thresholds.io_heavy_mb_s,
        thresholds.io_direction_share,
        thresholds.io_sequential_kib,
        thresholds.mem_grow_mb_s,
        thresholds.gpu_active,
        thresholds.gpu_busy,
        thresholds.psi_some_pct,
        thresholds.psi_high_pct,
    ] {
        assert!(value.is_finite() && value > 0.0);
    }
    let timing = set.timing();
    for value in [
        timing.new_unit_step_ms,
        timing.new_unit_max_ms,
        timing.undecided_ms,
        timing.heartbeat_ms,
        timing.gpu_refresh_ms,
        timing.system_dwell_ms,
        timing.psi_window_ms,
        timing.psi_threshold_us,
    ] {
        assert!(value > 0);
    }
    assert_eq!(timing.psi_window_ms % 2000, 0);
    assert!(set.scenarios().any(|name| name == "batch-compute"));
}

#[test]
fn the_shipped_packs_load_cleanly_without_conflicts() {
    let set = shipped();
    let ids: Vec<&str> = set.packs().iter().map(|pack| pack.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "io.kleinia.core",
            "io.kleinia.apps.dev",
            "io.kleinia.apps.games",
            "io.kleinia.apps.media",
            "io.kleinia.apps.system",
        ],
        "the on-disk core pack takes the place of the built-in one"
    );
    assert!(!set.packs()[0].builtin);
    assert!(set.packs()[0].path.ends_with("rules.d/00-core.json"));
    assert!(!set.builtin_only());
    assert!(set.conflicts().is_empty(), "{:#?}", set.conflicts());
    for name in [
        "game", "video-call", "video-playback", "audio-playback", "build", "inference",
        "backup-transfer", "batch-compute", "virtual-machine",
    ] {
        assert!(set.has_scenario(name), "{name} must be declared");
    }
}

#[test]
fn files_load_in_byte_order_of_their_names() {
    let scratch = Scratch::new("order");
    let pack = |id: &str| {
        format!(
            r#"{{"schema":1,"id":"p.{id}","scenarios":[{{"id":"{id}"}}]}}"#
        )
    };
    scratch.write("10-b.json", &pack("b"));
    scratch.write("9-a.json", &pack("a"));
    scratch.write("z.json", &pack("z"));
    scratch.write("notes.txt", "not a pack");
    std::fs::create_dir(scratch.0.join("dir.json")).expect("directory is created");
    let (set, rejected) = scratch.load();
    assert!(rejected.is_empty(), "{rejected:#?}");
    let ids: Vec<&str> = set.packs().iter().map(|pack| pack.id.as_str()).collect();
    assert_eq!(ids, ["io.kleinia.core", "p.b", "p.a", "p.z"]);
    let names: Vec<&str> = set.scenarios().collect();
    assert_eq!(names, ["batch-compute", "video-call", "audio-playback", "video-playback", "game", "b", "a", "z"]);
}

#[test]
fn a_later_pack_replaces_a_rule_whole_and_appends_new_ones() {
    let (set, rejected) = load_packs(&[
        ("10.json", APP_RULE),
        (
            "20.json",
            r#"{"schema":1,"id":"p.b","apps":[
              {"id":"r","match":{"desktop_id":"org.example.App"},"scenario":"interactive","confidence":0.9},
              {"id":"s","match":{"unit":"x.service"},"cpu":"throughput","confidence":0.8}
            ],
            "scenarios":[{"id":"interactive"}]}"#,
        ),
    ]);
    assert!(rejected.is_empty(), "{rejected:#?}");
    let names: Vec<(&str, &str)> =
        set.apps.iter().map(|rule| (rule.reference.as_str(), scenario_of(rule))).collect();
    assert_eq!(
        names,
        [("p.b/r", "interactive"), ("p.b/s", "")],
        "the replaced rule is gone and the replacement sits where it was loaded"
    );
    let hit = set.match_name(&view(&[("desktop_id", &["org.example.App"])])).winner.expect("matches");
    assert_eq!(hit.reference, "p.b/r");
    assert_eq!(hit.scenario.as_deref(), Some("interactive"));
    assert_eq!(hit.needs.cpu, None, "the replacement declares no cpu need");
}

/// The scenario a name rule concludes.
fn scenario_of(rule: &NameRule) -> &str {
    rule.effects.scenario.as_deref().unwrap_or("")
}

#[test]
fn an_equally_specific_later_rule_wins_and_the_loser_is_reported() {
    let (set, rejected) = load_packs(&[
        (
            "10.json",
            r#"{"schema":1,"id":"p.a","apps":[{"id":"first","match":{"comm":"gcc"},"cpu":"throughput","confidence":0.5}]}"#,
        ),
        (
            "20.json",
            r#"{"schema":1,"id":"p.b","apps":[{"id":"second","match":{"comm":"gcc"},"cpu":"interactive","confidence":0.5}]}"#,
        ),
    ]);
    assert!(rejected.is_empty(), "{rejected:#?}");
    let matched = set.match_name(&view(&[("comm", &["gcc"])]));
    assert_eq!(matched.winner.expect("matches").reference, "p.b/second");
    assert_eq!(matched.lost, ["p.a/first"]);
    assert_eq!(
        set.conflicts(),
        [Conflict {
            first: "p.a/first".to_owned(),
            second: "p.b/second".to_owned(),
            key: "comm".to_owned(),
            value: "gcc".to_owned(),
        }]
    );
}

#[test]
fn specificity_decides_between_name_rules_whatever_the_load_order() {
    let (set, rejected) = load_packs(&[
        (
            "10.json",
            r#"{"schema":1,"id":"p.a","apps":[
              {"id":"by-category","match":{"desktop_category":"Game"},"cpu":"background","confidence":0.9},
              {"id":"by-unit","match":{"unit":"x.service"},"cpu":"background","confidence":0.9}
            ],"scenarios":[],"profiles":[]}"#,
        ),
        (
            "20.json",
            r#"{"schema":1,"id":"p.b","apps":[
              {"id":"by-name","match":{"desktop_id":"org.example.Game"},"cpu":"interactive","confidence":0.5},
              {"id":"by-exe","match":{"exe":"/usr/bin/x"},"cpu":"interactive","confidence":0.5}
            ]}"#,
        ),
    ]);
    assert!(rejected.is_empty(), "{rejected:#?}");
    let matched = set.match_name(&view(&[
        ("desktop_id", &["org.example.Game"]),
        ("desktop_category", &["Game"]),
    ]));
    let hit = matched.winner.expect("matches");
    assert_eq!(hit.reference, "p.b/by-name");
    assert_eq!(hit.specificity, Some(key::IDENTITY.iter().position(|k| *k == "desktop_id").unwrap()));
    assert!(matched.lost.is_empty(), "a less specific rule is not a conflict");

    // A rule mixing a specific and a weak key ranks by its most specific key.
    let (set, rejected) = load_packs(&[
        (
            "10.json",
            r#"{"schema":1,"id":"p.a","apps":[
              {"id":"weak","match":{"desktop_id":"org.example.Game"},"cpu":"background","confidence":0.9},
              {"id":"mixed","match":{"launch":"user-app","steam_appid":"730"},"cpu":"interactive","confidence":0.5}
            ]}"#,
        ),
    ]);
    assert!(rejected.is_empty());
    assert_eq!(
        set.match_name(&view(&[("desktop_id", &["org.example.Game"]), ("steam_appid", &["730"]), ("launch", &["user-app"])]))
            .winner
            .expect("matches")
            .reference,
        "p.a/mixed"
    );
}

#[test]
fn override_sections_replace_whole_arrays() {
    let (set, rejected) = load_packs(&[
        (
            "10.json",
            r#"{"schema":1,"id":"p.a","fallbacks":[
              {"id":"old","match":{"cpu.cores":"none"},"cpu":"idle","confidence":0.9}
            ],"scenarios":[{"id":"mine"}],
            "profiles":[{"id":"old","cpu":"idle"}]}"#,
        ),
        (
            "20.json",
            r#"{"schema":1,"id":"p.b",
              "override.fallbacks":[{"id":"new","match":{"cpu.cores":"none"},"cpu":"background","confidence":0.4}],
              "fallbacks":[{"id":"added","match":{"cpu.cores":"single"},"cpu":"interactive","confidence":0.4}],
              "override.scenarios":[{"id":"mine"},{"id":"yours"}],
              "override.profiles":[{"id":"old","cpu":"throughput"}],
              "override.apps":[{"id":"uses","match":{"comm":"x"},"profile":"old","scenario":"mine","confidence":0.5}]}"#,
        ),
    ]);
    assert!(rejected.is_empty(), "{rejected:#?}");
    let hits = set.fallback_hits(&view(&[("cpu.cores", &["none"])]));
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].reference, "p.b/new");
    let names: Vec<&str> = set.scenarios().collect();
    assert_eq!(names, ["mine", "yours"], "the definitions of the core pack are gone");
    let uses = set.match_name(&view(&[("comm", &["x"])])).winner.expect("matches");
    assert_eq!(uses.needs.cpu, Some(CpuNeed::Throughput));
    assert_eq!(uses.scenario.as_deref(), Some("mine"));
    assert_eq!(set.profile_needs("old"), Some(Needs { cpu: Some(CpuNeed::Throughput), io: None, mem: None }));
    assert!(set.profile_needs("interactive").is_none());
}

#[test]
fn declaring_a_known_scenario_keeps_its_definition_and_redefining_replaces_it() {
    let definition = view(&[("audio.role", &["Communication"])]);
    let (set, rejected) = load_packs(&[
        ("10.json", r#"{"schema":1,"id":"p.a","scenarios":[{"id":"video-call"}]}"#),
    ]);
    assert!(rejected.is_empty(), "{rejected:#?}");
    assert_eq!(
        set.scenario_hits(&definition)[0].reference,
        "io.kleinia.core/video-call",
        "a bare declaration of a defined name changes nothing"
    );

    let (set, rejected) = load_packs(&[
        (
            "10.json",
            r#"{"schema":1,"id":"p.a","scenarios":[{"id":"video-call","match":{"audio.role":"Phone"},"cpu":"realtime","confidence":0.7}]}"#,
        ),
    ]);
    assert!(rejected.is_empty(), "{rejected:#?}");
    let hits = set.scenario_hits(&definition);
    assert!(hits.is_empty(), "the redefinition dropped the Communication evidence: {hits:?}");
    let hits = set.scenario_hits(&view(&[("audio.role", &["Phone"])]));
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].reference, "p.a/video-call");
    assert_eq!(hits[0].needs.cpu, Some(CpuNeed::Realtime));
}

#[test]
fn profiles_resolve_through_extends_and_names_are_followed_lazily() {
    let (set, rejected) = load_packs(&[
        (
            "10.json",
            r#"{"schema":1,"id":"p.a","profiles":[{"id":"base","cpu":"background","io":"none"}],
              "apps":[{"id":"r","match":{"comm":"x"},"profile":"base","confidence":0.5}]}"#,
        ),
        (
            "20.json",
            r#"{"schema":1,"id":"p.b","profiles":[
              {"id":"base","extends":"interactive","mem":"streaming"}]}"#,
        ),
    ]);
    assert!(rejected.is_empty(), "{rejected:#?}");
    let hit = set.match_name(&view(&[("comm", &["x"])])).winner.expect("matches");
    assert_eq!(
        hit.needs,
        Needs {
            cpu: Some(CpuNeed::Interactive),
            io: Some(IoNeed::Latency),
            mem: Some(MemNeed::Streaming)
        },
        "a rule follows the latest definition of the profile it names"
    );
}

#[test]
fn undefined_references_and_cycles_are_refused() {
    let (set, rejected) = load_packs(&[
        (
            "10.json",
            r#"{"schema":1,"id":"p.a","apps":[
              {"id":"r","match":{"comm":"x"},"scenario":"nowhere","confidence":0.5},
              {"id":"s","match":{"comm":"y"},"profile":"nowhere","confidence":0.5}
            ]}"#,
        ),
    ]);
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0].pack, "p.a");
    assert!(rejected[0].reason.contains("scenario \"nowhere\" is not declared"), "{}", rejected[0].reason);
    assert!(rejected[0].reason.contains("profile \"nowhere\" is not declared"), "{}", rejected[0].reason);
    assert_eq!(set.packs().len(), 1, "only the built-in core pack remains");

    let (_, rejected) = load_packs(&[
        (
            "10.json",
            r#"{"schema":1,"id":"p.cycles",
              "override.profiles":[{"id":"a","extends":"b","cpu":"idle"},{"id":"b","extends":"a","io":"none"}]}"#,
        ),
    ]);
    assert_eq!(rejected.len(), 1);
    assert!(rejected[0].reason.contains("cycle of extends"), "{}", rejected[0].reason);

    let (_, rejected) = load_packs(&[
        (
            "10.json",
            r#"{"schema":1,"id":"p.dangling","override.profiles":[{"id":"a","extends":"gone","cpu":"idle"}]}"#,
        ),
    ]);
    assert_eq!(rejected.len(), 1);
    assert!(rejected[0].reason.contains("\"gone\", which is not declared"), "{}", rejected[0].reason);
}

#[test]
fn a_refused_pack_leaves_no_trace() {
    let (set, rejected) = load_packs(&[
        ("10.json", APP_RULE),
        (
            "20.json",
            r#"{"schema":1,"id":"p.b","apps":[
              {"id":"r","match":{"desktop_id":"org.example.App"},"cpu":"throughput","confidence":0.9},
              {"id":"broken","match":{"comm":"x"},"confidence":0.9}
            ]}"#,
        ),
    ]);
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0].pack, "p.b");
    assert!(rejected[0].reason.contains("declares no scenario, profile or need"), "{}", rejected[0].reason);
    let hit = set.match_name(&view(&[("desktop_id", &["org.example.App"])])).winner.expect("matches");
    assert_eq!(hit.reference, "p.a/r");
    assert_eq!(hit.needs.cpu, Some(CpuNeed::Background), "the rule the pack meant to replace is intact");
}

#[test]
fn values_outside_the_axis_vocabularies_are_refused() {
    for (pack, needle) in [
        (r#"{"schema":1,"id":"p.a","apps":[{"id":"r","match":{"comm":"x"},"cpu":"turbo","confidence":0.5}]}"#, "unknown variant `turbo`"),
        (r#"{"schema":1,"id":"p.a","apps":[{"id":"r","match":{"comm":"x"},"io":"stream_read","confidence":0.5}]}"#, "unknown variant `stream_read`"),
        (r#"{"schema":1,"id":"p.a","profiles":[{"id":"p","mem":"unknown"}]}"#, "unknown variant `unknown`"),
        (r#"{"schema":1,"id":"p.a","profiles":[{"id":"p","mem":"stable"}],"cpu":1}"#, "unknown field `cpu`"),
        (r#"{"schema":2,"id":"p.a"}"#, "schema is 2"),
        (r#"{"schema":1,"id":"p.a","fallbacks":[{"id":"r","match":{"comm":"x"},"dwell_ms":-5,"cpu":"idle","confidence":0.5}]}"#, "invalid value"),
    ] {
        let (set, rejected) = load_packs(&[("10.json", pack)]);
        assert_eq!(rejected.len(), 1, "{pack}");
        assert_eq!(rejected[0].pack, "p.a", "the id is reported even when a rule is malformed");
        assert!(rejected[0].reason.contains(needle), "{}", rejected[0].reason);
        assert_eq!(set.packs().len(), 1);
    }
    let (_, rejected) = load_packs(&[("10.json", "{not json")]);
    assert_eq!(rejected[0].pack, "<unparsed>");
    assert!(rejected[0].path.ends_with("/10.json"), "{}", rejected[0].path);
}

#[test]
fn incomplete_rules_are_refused_with_their_position() {
    let (packs, rejected) = load_packs(&[
        (
            "10.json",
            r#"{"schema":1,"id":"p.a","apps":[
              {"id":"no-conditions","cpu":"idle","confidence":0.5},
              {"id":"no-effect","match":{"comm":"x"},"confidence":0.5},
              {"id":"no-confidence","match":{"comm":"x"},"cpu":"idle"},
              {"id":"bad-confidence","match":{"comm":"x"},"cpu":"idle","confidence":1.5},
              {"id":"Bad-Id","match":{"comm":"x"},"cpu":"idle","confidence":0.5},
              {"id":"empty-object","match":{},"cpu":"idle","confidence":0.5},
              {"id":"empty-alternative","match_any":[{}],"cpu":"idle","confidence":0.5}
            ],
            "fallbacks":[{"id":"f","match":{"attention":"focused"},"confidence":0.5}],
            "scenarios":[{"id":"s","cpu":"idle"},{"id":"t","match":{"audio.role":"Music"},"confidence":0.5}],
            "profiles":[{"id":"p"}]}"#,
        ),
    ]);
    assert!(packs.packs().len() == 1);
    assert_eq!(rejected.len(), 1);
    let reason = &rejected[0].reason;
    for needle in [
        "apps[0] rule \"no-conditions\": needs a non-empty match object",
        "apps[1] rule \"no-effect\": declares no scenario, profile or need",
        "apps[2] rule \"no-confidence\": declares an effect but no confidence",
        "apps[3] rule \"bad-confidence\": confidence must be a number from 0 to 1",
        "apps[4] rule \"Bad-Id\": the id is not a valid name",
        "apps[5] rule \"empty-object\": needs a non-empty match object",
        "apps[6] rule \"empty-alternative\": a match_any alternative without conditions",
        "fallbacks[0] rule \"f\": declares no scenario, profile or need",
        "scenarios[0] \"s\": declares needs or a profile but has no conditions",
        "scenarios[1] \"t\": OK-MARKER",
        "profiles[0] \"p\": neither extends a profile nor declares a need",
    ] {
        if needle.ends_with("OK-MARKER") {
            assert!(!reason.contains("scenarios[1] \"t\""), "a scenario definition without effects is complete: {reason}");
        } else {
            assert!(reason.contains(needle), "{needle}\n{reason}");
        }
    }
}

#[test]
fn name_rules_may_only_test_identity_attributes() {
    let (_, rejected) = load_packs(&[
        (
            "10.json",
            r#"{"schema":1,"id":"p.a","apps":[
              {"id":"r","match":{"comm":"x","attention":"focused"},"cpu":"interactive","confidence":0.5},
              {"id":"s","match":{"no_such_key":"x"},"cpu":"interactive","confidence":0.5},
              {"id":"t","match":{"comm":"~a("},"cpu":"interactive","confidence":0.5}
            ]}"#,
        ),
    ]);
    assert_eq!(rejected.len(), 1);
    let reason = &rejected[0].reason;
    assert!(reason.contains("attribute \"attention\" is not an identity attribute"), "{reason}");
    assert!(reason.contains("unknown attribute \"no_such_key\""), "{reason}");
    assert!(reason.contains("value [\"~a(\"]"), "{reason}");
    assert!(reason.contains("Unmatched ("), "{reason}");

    // Behaviour rules and scenario definitions may use any attribute.
    let (_, rejected) = load_packs(&[
        (
            "10.json",
            r#"{"schema":1,"id":"p.a","fallbacks":[
              {"id":"r","match":{"comm":"x","attention":"focused"},"cpu":"interactive","confidence":0.5}
            ],"scenarios":[{"id":"s","match":{"cpu.cores":"multi"},"confidence":0.5}]}"#,
        ),
    ]);
    assert!(rejected.is_empty(), "{rejected:#?}");
}

#[test]
fn paired_thresholds_must_keep_their_order() {
    for (thresholds, needle) in [
        (r#""thresholds":{"cpu_idle_cores":4}"#, "threshold cpu_idle_cores must be below the threshold above it"),
        (r#""thresholds":{"gpu_active":0.4}"#, "threshold gpu_active must be below the threshold above it"),
        (r#""thresholds":{"io_heavy_mb_s":0}"#, "threshold io_heavy_mb_s must be a positive number"),
        (r#""thresholds":{"gpu_busy":1.5}"#, "threshold gpu_busy must not exceed 1"),
        (r#""thresholds":{"psi_high_pct":0.5}"#, "threshold psi_some_pct must be below the threshold above it"),
        (r#""timing":{"psi_window_ms":1000}"#, "timing psi_window_ms must be a multiple of 2000"),
        (r#""timing":{"psi_threshold_us":3000000}"#, "timing psi_threshold_us must not exceed the pressure window"),
        (r#""timing":{"new_unit_step_ms":5000}"#, "timing new_unit_step_ms must not exceed new_unit_max_ms"),
    ] {
        let pack = format!(r#"{{"schema":1,"id":"p.t",{thresholds}}}"#);
        let (set, rejected) = load_packs(&[("10.json", &pack)]);
        assert_eq!(rejected.len(), 1, "{pack}");
        assert!(rejected[0].reason.contains(needle), "{}", rejected[0].reason);
        assert_eq!(set.thresholds().gpu_active, RuleSet::builtin().0.thresholds().gpu_active);
    }

    let (set, rejected) = load_packs(&[
        ("10.json", r#"{"schema":1,"id":"p.t","thresholds":{"gpu_active":0.1},"timing":{"heartbeat_ms":9000}}"#),
    ]);
    assert!(rejected.is_empty(), "{rejected:#?}");
    assert_eq!(set.thresholds().gpu_active, 0.1);
    assert_eq!(set.timing().heartbeat_ms, 9000);
    assert_eq!(set.timing().undecided_ms, RuleSet::builtin().0.timing().undecided_ms);
}

#[test]
fn behaviour_hits_are_ordered_by_confidence_then_conditions_then_reference() {
    let (set, rejected) = load_packs(&[
        (
            "10.json",
            r#"{"schema":1,"id":"p.b","fallbacks":[
              {"id":"b","match":{"cpu.cores":"single"},"cpu":"background","confidence":0.5},
              {"id":"a","match":{"cpu.cores":"single"},"cpu":"idle","confidence":0.5},
              {"id":"c","match":{"cpu.cores":"single","attention":"focused"},"cpu":"interactive","confidence":0.5},
              {"id":"d","match":{"cpu.cores":"single"},"cpu":"throughput","confidence":0.9}
            ]}"#,
        ),
    ]);
    assert!(rejected.is_empty(), "{rejected:#?}");
    let hits = set.fallback_hits(&view(&[("cpu.cores", &["single"]), ("attention", &["focused"])]));
    let order: Vec<(&str, usize)> = hits
        .iter()
        .map(|hit| (hit.reference.rsplit('/').next().unwrap(), hit.conditions))
        .collect();
    assert_eq!(order, [("d", 1), ("focused-interactive", 1), ("c", 2), ("a", 1), ("b", 1)]);
    assert_eq!(lane(&hits, "cpu").map(|hit| hit.needs.cpu), Some(Some(CpuNeed::Throughput)));
    assert_eq!(hits[0].dwell_ms, Some(RuleSet::builtin().0.timing().fallback_dwell_ms));
    assert_eq!(hits[0].specificity, None);
}

#[test]
fn there_is_one_hit_per_active_scenario_definition_its_best_detector() {
    let (set, rejected) = load_packs(&[
        (
            "10.json",
            r#"{"schema":1,"id":"p.s",
              "override.scenarios":[
                {"id":"batch-compute"},
                {"id":"low","match_any":[{"audio.role":"Music"},{"audio.role":"Podcast"}],"confidence":0.5,"dwell_ms":2500},
                {"id":"high","match":{"audio.role":"Music"},"confidence":0.9},
                {"id":"silent"}
              ]}"#,
        ),
    ]);
    assert!(rejected.is_empty(), "{rejected:#?}");
    let hits = set.scenario_hits(&view(&[("audio.role", &["Music"])]));
    let order: Vec<(&str, Option<u64>)> = hits
        .iter()
        .map(|hit| (hit.scenario.as_deref().unwrap(), hit.dwell_ms))
        .collect();
    assert_eq!(order, [("high", Some(1000)), ("low", Some(2500))]);
    assert_eq!(hits[0].confidence, 0.9);
    let hits = set.scenario_hits(&view(&[("audio.role", &["Podcast"])]));
    assert_eq!(hits.iter().map(|hit| hit.scenario.as_deref().unwrap()).collect::<Vec<_>>(), ["low"]);
    assert!(set.scenario_hits(&View::new()).is_empty());
}

#[test]
fn conflicts_decidable_without_a_subject_are_reported() {
    let (set, rejected) = load_packs(&[
        (
            "10.json",
            r#"{"schema":1,"id":"p.a","apps":[
              {"id":"one","match":{"desktop_id":["org.example.A","org.example.B"]},"cpu":"idle","confidence":0.5}
            ]}"#,
        ),
        (
            "20.json",
            r#"{"schema":1,"id":"p.b","apps":[
              {"id":"two","match":{"desktop_id":"org.example.B"},"cpu":"realtime","confidence":0.5},
              {"id":"regex","match":{"desktop_id":"~org\\.example"},"cpu":"idle","confidence":0.5},
              {"id":"other-key","match":{"flatpak_id":"org.example.B"},"cpu":"idle","confidence":0.5}
            ]}"#,
        ),
    ]);
    assert!(rejected.is_empty(), "{rejected:#?}");
    assert_eq!(
        set.conflicts(),
        [
            Conflict {
                first: "p.a/one".to_owned(),
                second: "p.b/regex".to_owned(),
                key: "desktop_id".to_owned(),
                value: "org.example.A".to_owned(),
            },
            Conflict {
                first: "p.a/one".to_owned(),
                second: "p.b/two".to_owned(),
                key: "desktop_id".to_owned(),
                value: "org.example.B".to_owned(),
            },
            Conflict {
                first: "p.b/two".to_owned(),
                second: "p.b/regex".to_owned(),
                key: "desktop_id".to_owned(),
                value: "org.example.B".to_owned(),
            },
        ],
        "a literal that satisfies the other rule's pattern is a decidable clash, one witness per pair of rules; another attribute of the same rank is not a clash"
    );
}

#[test]
fn identity_view_refuses_other_attributes_and_empty_lookups() {
    let keys = BTreeMap::from([
        ("desktop_id".to_owned(), "org.gnome.Nautilus".to_owned()),
        ("exe".to_owned(), String::new()),
    ]);
    let view = identity_view(&keys).expect("identity keys");
    assert_eq!(view.get("desktop_id"), &std::collections::BTreeSet::from(["org.gnome.Nautilus".to_owned()]));
    assert!(view.get("exe").is_empty());

    let error = identity_view(&BTreeMap::from([("attention".to_owned(), "focused".to_owned())]))
        .expect_err("behaviour attribute");
    assert!(matches!(&error, ResolveError::UnknownAttribute(attribute) if attribute == "attention"));
    assert!(error.to_string().contains("attention"));
    assert_eq!(
        identity_view(&BTreeMap::from([("comm".to_owned(), String::new())])).expect_err("all empty"),
        ResolveError::NoIdentity
    );
}

#[test]
fn the_shipped_rules_classify_the_calibration_points() {
    let rules = shipped();
    let name = |pairs: &[(&str, &[&str])]| -> Option<Hit> { rules.match_name(&view(pairs)).winner };
    let best = |pairs: &[(&str, &[&str])], lane_name: &str| -> Option<Hit> {
        lane(&rules.fallback_hits(&view(pairs)), lane_name).cloned()
    };
    let scenario = |pairs: &[(&str, &[&str])]| -> Option<String> {
        rules
            .scenario_hits(&view(pairs))
            .first()
            .and_then(|hit| hit.scenario.clone())
    };

    // Name-first: identity alone settles these.
    assert_eq!(name(&[("steam_appid", &["730"])]).unwrap().scenario.as_deref(), Some("game"));
    assert_eq!(name(&[("gamemode", &["/usr/bin/some-game"])]).unwrap().scenario.as_deref(), Some("game"));
    assert_eq!(name(&[("desktop_category", &["Game"])]).unwrap().scenario.as_deref(), Some("game"));
    let build = name(&[("comm", &["gcc"])]).unwrap();
    assert_eq!((build.scenario.as_deref(), build.needs.cpu, build.needs.io), (Some("build"), Some(CpuNeed::Throughput), Some(IoNeed::Latency)));
    assert_eq!(name(&[("comm", &["cargo"])]).unwrap().reference, "io.kleinia.apps.dev/build-tools");
    assert_eq!(name(&[("comm", &["ollama"])]).unwrap().scenario.as_deref(), Some("inference"));
    assert_eq!(name(&[("comm", &["vllm"])]).unwrap().scenario.as_deref(), Some("inference"));
    assert_eq!(
        name(&[("comm", &["python3"]), ("cmdline", &["/usr/bin/python3 -m llama.cpp.server"])]).unwrap().reference,
        "io.kleinia.apps.dev/inference-engines"
    );
    assert!(name(&[("comm", &["python3"])]).is_none(), "the command line alone carries no rule");
    assert!(name(&[("comm", &["python3"]), ("cmdline", &["python3 train.py"])]).is_none());
    let transfer = name(&[("comm", &["rsync"])]).unwrap();
    assert_eq!((transfer.scenario.as_deref(), transfer.needs.cpu), (Some("backup-transfer"), Some(CpuNeed::Background)));
    assert_eq!(name(&[("comm", &["borg"])]).unwrap().scenario.as_deref(), Some("backup-transfer"));
    let vm = name(&[("comm", &["qemu-system-x86_64"]), ("launch", &["session"])]).unwrap();
    assert_eq!((vm.scenario.as_deref(), vm.needs.cpu), (Some("virtual-machine"), Some(CpuNeed::Interactive)));
    assert_eq!(name(&[("launch", &["vm"])]).unwrap().scenario.as_deref(), Some("virtual-machine"));
    assert_eq!(name(&[("agent_class", &["sys"])]).unwrap().needs.cpu, Some(CpuNeed::Background));
    assert_eq!(name(&[("agent_class", &["app"])]).unwrap().needs.cpu, Some(CpuNeed::Interactive));
    assert_eq!(
        name(&[("desktop_id", &["io.github.celluloid_player.Celluloid"])]).unwrap().scenario.as_deref(),
        Some("video-playback")
    );
    assert_eq!(name(&[("desktop_id", &["us.zoom.Zoom"])]).unwrap().scenario.as_deref(), Some("video-call"));

    // Nothing is known: abstain everywhere.
    assert!(name(&[]).is_none());
    assert!(rules.fallback_hits(&View::new()).is_empty());
    assert!(rules.scenario_hits(&View::new()).is_empty());
    // Identity without a rule says nothing about needs either.
    assert!(name(&[("launch", &["system-service"])]).is_none());
    assert!(name(&[("launch", &["container"])]).is_none());

    // Device evidence defines scenarios whatever the identity is.
    assert_eq!(scenario(&[("audio.role", &["Communication"])]).as_deref(), Some("video-call"));
    assert_eq!(scenario(&[("audio.role", &["Phone"])]).as_deref(), Some("video-call"));
    assert_eq!(scenario(&[("audio.role", &["Music"])]).as_deref(), Some("audio-playback"));
    assert_eq!(scenario(&[("gpu.decode", &["active"])]).as_deref(), Some("video-playback"));
    assert_eq!(scenario(&[("audio.role", &["Movie"])]).as_deref(), Some("video-playback"));
    assert_eq!(scenario(&[("audio.role", &["Game"]), ("gpu.render", &["active"])]).as_deref(), Some("game"));
    assert_eq!(scenario(&[("fullscreen", &["true"]), ("gpu.render", &["busy"])]).as_deref(), Some("game"));
    // A fullscreen video does not have the render load of a game.
    assert_eq!(scenario(&[("fullscreen", &["true"]), ("gpu.render", &["active"]), ("gpu.decode", &["active"])]).as_deref(), Some("video-playback"));

    // Behaviour fills what identity leaves open.
    assert_eq!(best(&[("attention", &["focused"])], "cpu").unwrap().needs.cpu, Some(CpuNeed::Interactive));
    assert_eq!(best(&[("attention", &["visible"])], "cpu").unwrap().needs.cpu, Some(CpuNeed::Interactive));
    // A focused application that is idle for a moment stays interactive.
    let idle_and_focused = best(&[("attention", &["focused"]), ("cpu.cores", &["none"])], "cpu").unwrap();
    assert_eq!(idle_and_focused.needs.cpu, Some(CpuNeed::Interactive));
    assert_eq!(best(&[("attention", &["background"]), ("cpu.cores", &["none"])], "cpu").unwrap().needs.cpu, Some(CpuNeed::Idle));
    assert_eq!(best(&[("cpu.cores", &["none"])], "cpu").unwrap().needs.cpu, Some(CpuNeed::Idle));
    assert_eq!(best(&[("attention", &["background"]), ("cpu.cores", &["single"])], "cpu").unwrap().needs.cpu, Some(CpuNeed::Background));
    let batch = best(&[("cpu.cores", &["multi"])], "cpu").unwrap();
    assert_eq!((batch.needs.cpu, batch.scenario.as_deref()), (Some(CpuNeed::Throughput), Some("batch-compute")));
    assert_eq!(best(&[("attention", &["focused"]), ("cpu.cores", &["multi"])], "scenario"), None);

    assert_eq!(best(&[("io.rate", &["none"])], "io").unwrap().needs.io, Some(IoNeed::None));
    let stream = best(
        &[("io.rate", &["heavy"]), ("io.pattern", &["sequential"]), ("io.direction", &["read"]), ("attention", &["background"])],
        "io",
    )
    .unwrap();
    assert_eq!(stream.needs.io, Some(IoNeed::StreamRead));
    assert_eq!(stream.dwell_ms, Some(2000));
    assert_eq!(
        best(&[("io.rate", &["heavy"]), ("io.pattern", &["sequential"]), ("io.direction", &["write"]), ("cpu.cores", &["single"])], "io")
            .unwrap()
            .needs
            .io,
        Some(IoNeed::StreamWrite)
    );
    // A random reader is never a stream, and neither is a stream-shaped load on a focused multi-core subject.
    assert_eq!(best(&[("io.rate", &["heavy"]), ("io.pattern", &["random"]), ("attention", &["background"])], "io").unwrap().needs.io, Some(IoNeed::Latency));
    assert_eq!(
        best(&[("io.rate", &["heavy"]), ("io.pattern", &["sequential"]), ("io.direction", &["read"]), ("attention", &["focused"]), ("cpu.cores", &["multi"])], "io")
            .unwrap()
            .needs
            .io,
        Some(IoNeed::Latency)
    );
    assert_eq!(
        best(&[("io.rate", &["heavy"]), ("io.direction", &["mixed"]), ("attention", &["background"])], "io").unwrap().needs.io,
        Some(IoNeed::Mixed)
    );
    // Without byte accounting, pressure alone still says latency.
    assert_eq!(best(&[("pressure.io", &["some"]), ("attention", &["background"])], "io").unwrap().needs.io, Some(IoNeed::Latency));
    assert_eq!(best(&[("io.rate", &["light"])], "io").unwrap().needs.io, Some(IoNeed::Latency));

    assert_eq!(best(&[("mem.growth", &["none"])], "mem").unwrap().needs.mem, Some(MemNeed::Stable));
    assert_eq!(best(&[("mem.growth", &["fast"])], "mem").unwrap().needs.mem, Some(MemNeed::Growing));
    assert_eq!(best(&[("mem.growth", &["none"]), ("io.rate", &["heavy"])], "mem").unwrap().needs.mem, Some(MemNeed::Streaming));
    // Before the first difference no level exists, so nothing is claimed.
    assert_eq!(best(&[], "mem"), None);
    assert_eq!(best(&[], "io"), None);
    assert_eq!(best(&[], "cpu"), None);
}

proptest! {
    #[test]
    fn packs_load_the_same_whatever_the_order_they_are_created_in(
        names in prop::collection::vec("[a-z][a-z0-9]{0,5}", 1..8),
        reverse in any::<bool>(),
    ) {
        let names: Vec<String> = {
            let mut unique = names;
            unique.sort();
            unique.dedup();
            unique
        };
        let pack = |name: &str| {
            format!(r#"{{"schema":1,"id":"p.{name}","scenarios":[{{"id":"s.{name}"}}]}}"#)
        };
        let first = Scratch::new("order-a");
        let second = Scratch::new("order-b");
        let mut reversed = names.clone();
        if reverse {
            reversed.reverse();
        }
        for name in &names {
            first.write(&format!("{name}.json"), &pack(name));
        }
        for name in &reversed {
            second.write(&format!("{name}.json"), &pack(name));
        }
        let (a, rejected_a) = first.load();
        let (b, rejected_b) = second.load();
        prop_assert!(rejected_a.is_empty() && rejected_b.is_empty());
        prop_assert_eq!(fingerprint(&a), fingerprint(&b));
        let loaded: Vec<String> = a.packs().iter().map(|pack| pack.id.clone()).collect();
        let mut expected: Vec<String> = names.iter().map(|name| format!("p.{name}")).collect();
        expected.sort();
        prop_assert_eq!(&loaded[1..], &expected[..]);
    }

    #[test]
    fn arbitrary_bytes_are_refused_with_a_reason_and_never_panic(bytes in prop::collection::vec(any::<u8>(), 0..4096)) {
        let scratch = Scratch::new("bytes");
        scratch.write("pack.json", "");
        std::fs::write(scratch.0.join("pack.json"), &bytes).expect("written");
        let (set, rejected) = scratch.load();
        prop_assert_eq!(rejected.len(), 1, "random bytes are never a pack");
        prop_assert!(!rejected[0].reason.is_empty());
        prop_assert!(rejected[0].reason.contains("not a rule pack"));
        prop_assert_eq!(&rejected[0].path, &scratch.0.join("pack.json").display().to_string());
        prop_assert_eq!(set.packs().len(), 1, "the built-in core pack is untouched");
        prop_assert_eq!(fingerprint(&set), fingerprint(&RuleSet::builtin().0));
    }
}
