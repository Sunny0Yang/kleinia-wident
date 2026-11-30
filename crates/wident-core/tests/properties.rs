// SPDX-License-Identifier: Apache-2.0
//! Properties that hold for any sequence of events, checked on randomly
//! generated streams:
//!
//! * Every lane of every subject publishes a value of its vocabulary, or
//!   none; a scenario is one the rule set declares, or none.
//! * A published value changes only together with a `ProfileChanged` output
//!   for its subject, and the age of a value never shrinks while no such
//!   output announced the subject. (Between two looks a lane may well change
//!   and change back, and comes back young; that is announced each time.)
//! * No timer is due before the moment the engine is at.
//! * Nothing a window title or a command line contained reaches a profile.
//! * The engine does not panic, and the same stream gives the same outputs
//!   twice.

mod support;

use std::collections::BTreeMap;

use proptest::prelude::*;
use support::{key_values, Driver, Growth, MS};
use wident_model::{
    AgentClass, AgentInfo, AudioDirection, AudioState, CgroupStat, DesktopEntry, EngineCounters, Event,
    GpuCounters, IoStat, Manager, PressureScope, Resource, Source, SourceHealth, TaskId, Window,
};

/// Text that only ever appears in a window title or a command line.
const SECRET: &str = "s3cr3t-marker";

/// The values an axis may publish, by axis.
const AXES: [(&str, &[&str]); 3] = [
    ("cpu", &["idle", "background", "throughput", "interactive", "realtime", "unknown"]),
    ("io", &["none", "latency", "stream-read", "stream-write", "mixed", "unknown"]),
    ("mem", &["stable", "streaming", "growing", "unknown"]),
];

const LAUNCHES: [&str; 7] = [
    "system-service",
    "user-service",
    "user-app",
    "flatpak",
    "container",
    "vm",
    "session",
];

const ATTENTION: [&str; 4] = ["focused", "visible", "background", "unknown"];

fn manager() -> impl Strategy<Value = Manager> {
    prop_oneof![Just(Manager::System), (990u32..=1002).prop_map(Manager::User)]
}

/// Names of the kleinia image, and names that are almost like them.
fn unit() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("session-2.scope".to_owned()),
        Just("postgresql-14.service".to_owned()),
        Just("init.scope".to_owned()),
        Just("docker-9f2c.scope".to_owned()),
        Just("machine-qemu\\x2d1\\x2dwin11.scope".to_owned()),
        Just("app-gnome-cs2-4242.scope".to_owned()),
        Just("app-flatpak-org.mozilla.firefox-4242.scope".to_owned()),
        Just("app-gnome-org.gnome.Evolution\\x2dalarm\\x2dnotify-1234.scope".to_owned()),
        "[a-z]{1,8}[.-][a-z0-9]{1,8}\\.(service|scope)",
        // Backslashes that are no escape at all.
        "app-[a-z\\\\]{1,10}-[0-9]{1,6}\\.scope",
    ]
}

fn cgroup() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("/system.slice/session-2.scope".to_owned()),
        Just("/system.slice/postgresql-14.service".to_owned()),
        Just("/user.slice/user-1000.slice/session-2.scope".to_owned()),
        Just("/user.slice/user-1000.slice/session-2.scope/inner".to_owned()),
        Just("/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-cs2-4242.scope".to_owned()),
        Just("/machine.slice/docker-9f2c.scope".to_owned()),
        Just(String::new()),
        Just("/".to_owned()),
        "/[a-z0-9._-]{0,10}(/[a-z0-9._-]{0,8}){0,3}",
    ]
}

/// Paths that are executables of the kleinia image, and paths that are
/// nearly like them.
fn path() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("/usr/bin/make".to_owned()),
        Just("/games/cs2".to_owned()),
        Just("/usr/bin/zoom".to_owned()),
        Just("/opt/solver/bin".to_owned()),
        "/opt/[a-z0-9./-]{0,16}",
    ]
}

fn task_id() -> impl Strategy<Value = TaskId> {
    (0u32..14, 0u64..4).prop_map(|(pid, start_ticks)| TaskId {
        pid,
        start_ticks,
    })
}

fn pids() -> impl Strategy<Value = Vec<u32>> {
    prop::collection::vec(0u32..14, 0..5)
}

fn env() -> impl Strategy<Value = BTreeMap<String, String>> {
    const VARIABLES: [(&str, &str); 9] = [
        ("SteamAppId", "730"),
        ("SteamAppId", ""),
        ("SteamGameId", "730"),
        ("FLATPAK_ID", "org.mozilla.firefox"),
        ("FLATPAK_ID", "org.example.app"),
        ("GAMEMODERUNEXEC", "cs2 -v"),
        ("container", "podman"),
        ("podman_runtime", "crun"),
        ("PATH", "/usr/bin"),
    ];
    prop::collection::vec(0..VARIABLES.len(), 0..4).prop_map(|choices| {
        choices
            .into_iter()
            .map(|index| (VARIABLES[index].0.to_owned(), VARIABLES[index].1.to_owned()))
            .collect()
    })
}

/// A reading whose counters grow or shrink a little from reading to reading.
fn stat() -> impl Strategy<Value = CgroupStat> {
    (
        any::<Option<u8>>(),
        0u64..3000,
        prop::option::of((0u64..2000, 0u64..2000, 0u64..2000, 0u64..2000)),
        any::<bool>(),
    )
        .prop_map(|(seed, growth, io, memory)| {
            let seed = u64::from(seed.unwrap_or(0)) * 3;
            CgroupStat {
                cpu_usage_usec: seed * 1_000_000 + growth * 997,
                cpu_some_total_usec: seed * 1_000 + growth,
                cpu_full_total_usec: seed * 500,
                io_some_total_usec: seed * 700 + growth,
                io_full_total_usec: seed * 300,
                mem_some_total_usec: seed * 400,
                mem_full_total_usec: seed * 200,
                memory_current: memory.then_some(seed * 50_000_000 + growth * 111_111),
                io: io.map(|(read, written, read_requests, write_requests)| IoStat {
                    rbytes: seed * 80_000_000 + read * 40_000_000,
                    wbytes: seed * 10_000_000 + written * 20_000_000,
                    rios: seed * 100 + read_requests * 500,
                    wios: seed * 50 + write_requests * 200,
                }),
            }
        })
}

fn engine_counters() -> impl Strategy<Value = EngineCounters> {
    (0u64..6_000_000_000, 0u32..4).prop_map(|(active_ns, capacity)| EngineCounters {
        active_ns,
        capacity,
    })
}

fn role() -> impl Strategy<Value = Option<String>> {
    prop::option::of(prop_oneof![
        Just("Communication".to_owned()),
        Just("Phone".to_owned()),
        Just("Music".to_owned()),
        Just("Game".to_owned()),
        Just("Movie".to_owned()),
        "[A-Za-z]{0,8}",
    ])
}

fn app_id() -> impl Strategy<Value = Option<String>> {
    prop::option::of(prop_oneof![
        Just("org.mozilla.firefox".to_owned()),
        Just("cs2".to_owned()),
        "org\\.[a-z.]{0,12}",
    ])
}

fn resource() -> impl Strategy<Value = Resource> {
    prop_oneof![Just(Resource::Cpu), Just(Resource::Memory), Just(Resource::Io)]
}

fn class() -> impl Strategy<Value = AgentClass> {
    prop_oneof![Just(AgentClass::App), Just(AgentClass::Sys)]
}

fn direction() -> impl Strategy<Value = AudioDirection> {
    prop_oneof![Just(AudioDirection::Playback), Just(AudioDirection::Capture)]
}

fn audio_state() -> impl Strategy<Value = AudioState> {
    prop_oneof![Just(AudioState::Running), Just(AudioState::Idle), Just(AudioState::Suspended)]
}

fn source() -> impl Strategy<Value = Source> {
    prop_oneof![
        Just(Source::Systemd),
        Just(Source::Procconn),
        Just(Source::Cgroup),
        Just(Source::Drm),
        Just(Source::Focus),
        Just(Source::Pipewire),
        Just(Source::Acb),
    ]
}

fn health() -> impl Strategy<Value = SourceHealth> {
    prop_oneof![Just(SourceHealth::Ok), Just(SourceHealth::Degraded), Just(SourceHealth::Unavailable)]
}

/// A load a cgroup may carry: its counters grow with time the way a real
/// workload's do, by contrast with the little jumps of [`stat`].
fn growth() -> impl Strategy<Value = Load> {
    let rate = prop_oneof![Just(0.0), Just(0.5), Just(5.0), Just(20.0), Just(50.0), Just(100.0)];
    let stall = prop_oneof![Just(0.0), Just(0.5), Just(5.0), Just(20.0)];
    (
        prop_oneof![Just(0.0), Just(0.005), Just(0.5), Just(1.5), Just(3.0), Just(6.0)],
        rate,
        prop_oneof![Just(0.0), Just(0.5), Just(5.0), Just(30.0)],
        prop_oneof![Just(512), Just(4096), Just(64 * 1024), Just(128 * 1024), Just(1024 * 1024)],
        prop_oneof![Just(-20.0), Just(0.0), Just(2.0), Just(30.0)],
        stall,
        prop_oneof![Just(0.0), Just(0.5), Just(5.0), Just(20.0)],
        prop_oneof![Just(0.0), Just(0.5), Just(5.0), Just(20.0)],
        // Whether the cgroup has an io.stat at all, and whether its
        // readings follow this load instead of jumping at random.
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(
            |(
                cores,
                read_mb_s,
                write_mb_s,
                request_bytes,
                mem_mb_s,
                cpu_stall_pct,
                io_stall_pct,
                mem_stall_pct,
                io_present,
                followed,
            )| Load {
                growth: Growth {
                    cores,
                    read_mb_s,
                    write_mb_s,
                    request_bytes,
                    mem_mb_s,
                    cpu_stall_pct,
                    io_stall_pct,
                    mem_stall_pct,
                },
                io_present,
                followed,
            },
        )
}

/// A load, and whether the cgroup it describes has an `io.stat`.
#[derive(Debug, Clone, Copy)]
struct Load {
    growth: Growth,
    io_present: bool,
    followed: bool,
}

impl Load {
    /// The reading of a cgroup that carried the load since time zero.
    fn stat(&self, at_us: u64) -> CgroupStat {
        let mut stat = self.growth.stat(at_us);
        if !self.io_present {
            stat.io = None;
        }
        stat
    }
}

/// One event of any kind the sources report.
fn event() -> impl Strategy<Value = Event> {
    prop_oneof![
        2 => manager().prop_map(|manager| Event::ManagerUp { manager }),
        1 => manager().prop_map(|manager| Event::ManagerDown { manager }),
        6 => (manager(), unit(), cgroup(), any::<Option<u32>>()).prop_map(
            |(manager, unit, cgroup, main_pid)| Event::UnitAppeared { manager, unit, cgroup, main_pid }
        ),
        2 => (manager(), unit()).prop_map(|(manager, unit)| Event::UnitRemoved { manager, unit }),
        4 => (manager(), unit(), pids()).prop_map(|(manager, unit, pids)| Event::TaskList { manager, unit, pids }),
        12 => (task_id(), "[a-z-]{1,8}", prop::option::of(path()), cgroup(), env(), prop::option::of(prop_oneof![
            Just(format!("{SECRET} on the command line")),
            Just("make -j16".to_owned()),
            "[a-z -]{0,20}",
        ]))
            .prop_map(|(task, comm, exe, cgroup, env, cmdline)| Event::TaskSeen {
                task,
                comm,
                exe,
                cgroup,
                env,
                cmdline,
            }),
        5 => task_id().prop_map(|task| Event::TaskGone { task }),
        9 => (manager(), unit(), stat(), prop::option::of(pids())).prop_map(|(manager, unit, stat, pids)| Event::Sample {
            manager,
            unit,
            stat,
            pids,
        }),
        6 => (task_id(), engine_counters(), engine_counters(), engine_counters()).prop_map(
            |(task, render, decode, compute)| Event::Gpu {
                task,
                counters: GpuCounters {
                    render,
                    decode,
                    compute,
                },
            }
        ),
        3 => task_id().prop_map(|task| Event::GpuGone { task }),
        7 => (0u32..=1002, prop::option::of(0u32..14), app_id(), prop::option::of(prop_oneof![
            Just(format!("{SECRET} in a window title")),
            "[a-z ]{0,12}",
        ]), any::<bool>())
            .prop_map(|(uid, pid, app_id, title, fullscreen)| Event::Focus {
                uid,
                pid,
                app_id,
                title,
                fullscreen,
            }),
        3 => (0u32..=1002, prop::collection::vec((prop::option::of(0u32..14), any::<bool>()), 0..4)).prop_map(
            |(uid, windows)| Event::Windows {
                uid,
                windows: windows
                    .into_iter()
                    .map(|(pid, fullscreen)| Window { pid, fullscreen })
                    .collect(),
            }
        ),
        2 => (0u32..=1002).prop_map(|uid| Event::FocusLost { uid }),
        6 => (0u32..8, 0u32..=1002, prop::option::of(0u32..14), app_id(), role(), role(), any::<bool>(), direction(), audio_state(), prop_oneof![
            Just("Stream/Output/Audio".to_owned()),
            Just("Stream/Input/Audio".to_owned()),
            Just("Stream/Output/Video".to_owned()),
        ])
            .prop_map(
                |(node, uid, pid, app_id, role, category, live, direction, state, media_class)| Event::Audio {
                    node,
                    media_class,
                    uid,
                    pid,
                    app_id,
                    role,
                    category,
                    live,
                    direction,
                    state,
                }
            ),
        2 => (0u32..8, 0u32..=1002).prop_map(|(node, uid)| Event::AudioRemoved { uid, node }),
        2 => prop::collection::vec((class(), pids()), 0..3).prop_map(|agents| Event::Agents {
            agents: agents
                .into_iter()
                .enumerate()
                .map(|(index, (class, pids))| AgentInfo {
                    name: format!("agent-{index}"),
                    class,
                    pids,
                })
                .collect(),
        }),
        1 => Just(Event::Resync {}),
        3 => prop_oneof![
            resource().prop_map(|resource| PressureScope::System { resource }),
            (manager(), unit(), resource()).prop_map(|(manager, unit, resource)| PressureScope::Subject { manager, unit, resource }),
        ]
            .prop_map(|scope| Event::Pressure { scope }),
        2 => prop::option::of((prop_oneof![
            Just("cs2".to_owned()),
            Just("zoom".to_owned()),
            Just("org.mozilla.firefox".to_owned()),
            "[a-z.]{0,10}",
        ], prop::collection::vec("[A-Za-z-]{0,10}", 0..3), prop::option::of(prop_oneof![
            Just("game".to_owned()),
            Just("video-call".to_owned()),
            Just("no-such-scenario".to_owned()),
        ])))
            .prop_map(|entry| Event::DesktopInfo {
                entry: entry.map(|(desktop_id, categories, workload)| DesktopEntry {
                    desktop_id,
                    categories,
                    workload,
                }),
            }),
        2 => (path(), prop::option::of("[a-z0-9-]{0,10}")).prop_map(|(path, package)| {
            Event::RpmOwner { path, package }
        }),
        1 => (source(), health(), "[a-z ]{0,16}").prop_map(|(source, health, detail)| {
            Event::SourceStatus { source, health, detail }
        }),
    ]
}

/// A load and a stream of up to sixty events over a minute, each with its
/// moment. Every cgroup carries the load; where a sample follows it, its
/// reading is what the load makes of the moment.
fn stream() -> impl Strategy<Value = (Load, Vec<(u64, Event)>)> {
    (growth(), prop::collection::vec((0u32..1200, any::<bool>(), event()), 1..60)).prop_map(
        |(load, events)| {
            let mut now = 0;
            let stream = events
                .into_iter()
                .map(|(later, follows, event)| {
                    now += u64::from(later);
                    let event = match event {
                        Event::Sample {
                            manager,
                            unit,
                            pids,
                            ..
                        } if load.followed && follows => Event::Sample {
                            manager,
                            unit,
                            stat: load.stat(now * MS),
                            pids,
                        },
                        event => event,
                    };
                    (now, event)
                })
                .collect();
            (load, stream)
        },
    )
}

/// What a subject published when it was last looked at.
#[derive(Default)]
struct Published {
    lanes: [Option<(String, u64)>; 3],
    key: Option<(serde_json::Value, u64)>,
    /// How many `ProfileChanged` outputs the subject had had by then.
    announced: usize,
}

/// Plays a stream and checks the properties after every event and every
/// batch of timers. Returns the driver, with everything that came out.
fn play(load: Load, stream: &[(u64, Event)]) -> Result<Driver, TestCaseError> {
    let rules = support::rules();
    let scenarios: Vec<&str> = rules.scenarios().collect();
    let mut driver = Driver::new();
    let mut remembered: BTreeMap<String, Published> = BTreeMap::new();
    let mut timer_sweeps = 0_u64;

    let check = |driver: &Driver, remembered: &mut BTreeMap<String, Published>| -> Result<(), TestCaseError> {
        let subjects = driver.engine.subjects();
        prop_assert!(subjects.windows(2).all(|pair| pair[0] < pair[1]), "sorted and unique: {subjects:?}");
        prop_assert_eq!(driver.engine.counts().subjects, subjects.len());
        if let Some(deadline) = driver.engine.next_deadline_us() {
            prop_assert!(deadline >= driver.now_us(), "a timer is due at {deadline} before now {}", driver.now_us());
        }
        for unit in subjects {
            let profile = driver.profile(&unit);
            let text = profile.to_string();
            prop_assert!(!text.contains(SECRET), "private text reached the profile of {unit}");
            prop_assert_eq!(profile["schema"].as_u64(), Some(u64::from(wident_model::SCHEMA_VERSION)));
            prop_assert_eq!(profile["unit"].as_str(), Some(unit.as_str()));
            prop_assert!(LAUNCHES.contains(&profile["identity"]["launch"].as_str().unwrap_or("")));
            prop_assert!(ATTENTION.contains(&profile["attention"]["state"].as_str().unwrap_or("")));
            let published = remembered.entry(unit.clone()).or_default();
            let announced = driver.profiles.iter().filter(|(subject, _)| subject == &unit).count();
            // A value may only change, and only be published again, together
            // with an announcement of the subject.
            let announced_since = announced != published.announced;
            published.announced = announced;
            for (index, (lane, vocabulary)) in AXES.iter().enumerate() {
                let value = profile["axes"][lane]["value"].as_str().unwrap_or("");
                prop_assert!(vocabulary.contains(&value), "{lane} published {value:?}");
                let age = profile["axes"][lane]["stable_ms"].as_u64().unwrap_or(0);
                if let Some((last, last_age)) = &published.lanes[index] {
                    if !announced_since {
                        prop_assert_eq!(value, last, "{}: {} changed without a ProfileChanged output", unit, lane);
                        prop_assert!(age >= *last_age, "{unit}: {lane} is {value} and nothing was announced, but its age went from {last_age} to {age}");
                    }
                }
                published.lanes[index] = Some((value.to_owned(), age));
            }
            let scenario = &profile["scenario"];
            prop_assert!(
                scenario.is_null() || scenario.as_str().is_some_and(|name| scenarios.contains(&name)),
                "{unit}: scenario {scenario} is none of {:?}",
                scenarios
            );
            let key = key_values(&profile);
            let age = profile["stable_ms"].as_u64().unwrap_or(0);
            if let Some((last, last_age)) = &published.key {
                if !announced_since {
                    prop_assert_eq!(&key, last, "{}: published values changed without a ProfileChanged output", unit);
                    prop_assert!(age >= *last_age, "{unit}: nothing was announced, but the age of the published values went from {last_age} to {age}");
                }
            }
            published.key = Some((key, age));
        }
        let state = driver.state(driver.now_ms());
        prop_assert!(!state.to_string().contains(SECRET));
        Ok(())
    };

    let reset = |remembered: &mut BTreeMap<String, Published>, event: &Event| match event {
        // A unit that appears again is a new subject: what it published
        // before says nothing about its ages now.
        Event::UnitAppeared { manager, unit, .. } | Event::UnitRemoved { manager, unit, .. } => {
            remembered.remove(&manager.subject_id(unit));
        }
        Event::ManagerDown { manager } => {
            let prefix = match manager {
                Manager::System => String::new(),
                Manager::User(uid) => format!("user-{uid}/"),
            };
            let ended: Vec<String> = if prefix.is_empty() {
                remembered.keys().filter(|id| !id.contains('/')).cloned().collect()
            } else {
                remembered.keys().filter(|id| id.starts_with(&prefix)).cloned().collect()
            };
            for id in ended {
                remembered.remove(&id);
            }
        }
        _ => {}
    };

    for (at, event) in stream {
        // Some of the time the timers run first, as a driver that is late
        // would let them.
        let now = *at;
        if timer_sweeps % 3 == 0 && now > 0 {
            driver.advance(now.saturating_sub(1));
            check(&driver, &mut remembered)?;
        }
        timer_sweeps += 1;
        reset(&mut remembered, event);
        // The cgroup the unit appeared with carries the load, so the
        // samples the cadence asks for report it as well.
        if let (true, Event::UnitAppeared { manager, unit, .. }) = (load.followed, event) {
            driver.counters(*manager, unit, move |at_us| load.stat(at_us));
        }
        driver.feed(now, event.clone());
        check(&driver, &mut remembered)?;
    }
    driver.advance(stream.last().map(|(at, _)| at + 30_000).unwrap_or(30_000));
    check(&driver, &mut remembered)?;
    Ok(driver)
}

proptest! {
    // 256 cases, and nothing written to disk: a failing case is reported
    // with its shrunk input and leaves no file behind.
    #![proptest_config(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn any_event_stream_keeps_the_engine_consistent((load, stream) in stream()) {
        let first = play(load, &stream)?;
        // The same stream again: what comes out is the same.
        let second = play(load, &stream)?;
        prop_assert_eq!(&first.trace, &second.trace);
        prop_assert_eq!(&first.profiles, &second.profiles);
        prop_assert_eq!(&first.engine.subjects(), &second.engine.subjects());
        prop_assert_eq!(first.engine.next_deadline_us(), second.engine.next_deadline_us());
        prop_assert_eq!(first.engine.system_state(first.now_us()), second.engine.system_state(second.now_us()));
        for unit in first.engine.subjects() {
            prop_assert_eq!(first.engine.profile(&unit), second.engine.profile(&unit), "{}", unit);
        }
    }
}
