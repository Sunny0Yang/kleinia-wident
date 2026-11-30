// SPDX-License-Identifier: Apache-2.0
//! The system-wide dominant scenario: the scenario of the subject that has
//! the focus, once it has been the focused subject and that scenario has
//! been published for the system dwell time without interruption.

mod support;

use support::{audio, audio_removed, focus, id, system_changes, task, task_seen, unit_appeared, Driver, MS};
use wident_model::{AudioDirection, AudioState, Event, Manager};

const USER: Manager = Manager::User(1000);
const APP_SLICE: &str = "/user.slice/user-1000.slice/user@1000.service/app.slice";
const GAME: &str = "app-gnome-cs2-4242.scope";
const TERMINAL: &str = "app-gnome-org.example.Terminal-4243.scope";

/// The game and a terminal, both known by name, and nothing focused.
fn two_subjects() -> Driver {
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(USER, GAME, &format!("{APP_SLICE}/{GAME}")));
    driver.feed(0, unit_appeared(USER, TERMINAL, &format!("{APP_SLICE}/{TERMINAL}")));
    driver.feed(1, task(4242, 9, "cs2", Some("/games/cs2"), &format!("{APP_SLICE}/{GAME}"), &[("SteamAppId", "730")], None));
    // `rsync` is a transfer tool, whose default scenario is a backup.
    driver.feed(2, task_seen(4243, 9, "rsync", &format!("{APP_SLICE}/{TERMINAL}")));
    assert_eq!(driver.profile(&id(USER, GAME))["scenario"], "game");
    assert_eq!(driver.profile(&id(USER, TERMINAL))["scenario"], "backup-transfer");
    driver
}

fn dominant(driver: &Driver, now_ms: u64) -> serde_json::Value {
    driver.state(now_ms)["dominant"].clone()
}

#[test]
fn the_scenario_of_the_focused_subject_becomes_dominant_after_three_seconds() {
    let mut driver = two_subjects();
    // Nothing has focus, so nothing can be dominant.
    assert_eq!(dominant(&driver, 2), serde_json::Value::Null);
    assert_eq!(driver.state(2)["focus"], serde_json::Value::Null);

    // The user starts playing.
    let outputs = driver.feed(100, focus(1000, 4242, true));
    assert_eq!(system_changes(&outputs), 1, "the focused subject is part of the system-wide state");
    assert_eq!(driver.state(100)["focus"], id(USER, GAME));
    assert_eq!(dominant(&driver, 100), serde_json::Value::Null, "not yet");

    // Both subjects settle; the only timer left waits for the dwell.
    let outputs = driver.advance(2000);
    assert_eq!(system_changes(&outputs), 0);
    assert_eq!(driver.engine.next_deadline_us(), Some(3100 * MS));
    let (fired, outputs) = driver.engine.due_timers(3100 * MS - 1);
    assert_eq!((fired, system_changes(&outputs)), (0, 0));
    let outputs = driver.advance(3099);
    assert_eq!(system_changes(&outputs), 0);
    assert_eq!(dominant(&driver, 3099), serde_json::Value::Null);

    let outputs = driver.advance(3100);
    assert_eq!(system_changes(&outputs), 1, "announced once");
    assert_eq!(
        dominant(&driver, 3100),
        serde_json::json!({"scenario": "game", "unit": id(USER, GAME), "stable_ms": 3099})
    );
    // It stays: announcing it again is not a change.
    let outputs = driver.advance(3400);
    assert_eq!(system_changes(&outputs), 0);
}

#[test]
fn a_change_of_focus_starts_the_dwell_over() {
    let mut driver = two_subjects();
    driver.feed(100, focus(1000, 4242, true));
    driver.advance(3100);
    assert_eq!(dominant(&driver, 3100)["scenario"], "game");

    // The user switches to the terminal at 3.9 s: the game is no longer
    // what the system is busy with, and the terminal has not been focused
    // long enough.
    let outputs = driver.feed(3900, focus(1000, 4243, false));
    assert_eq!(system_changes(&outputs), 1);
    assert_eq!(driver.state(3900)["focus"], id(USER, TERMINAL));
    assert_eq!(dominant(&driver, 3900), serde_json::Value::Null);
    let outputs = driver.advance(5900);
    assert_eq!(system_changes(&outputs), 0);
    assert_eq!(driver.engine.next_deadline_us(), Some(6900 * MS), "three seconds after the switch, not after the first focus");

    let outputs = driver.advance(6899);
    assert_eq!(system_changes(&outputs), 0);
    let outputs = driver.advance(6900);
    assert_eq!(system_changes(&outputs), 1);
    assert_eq!(
        dominant(&driver, 6900),
        serde_json::json!({"scenario": "backup-transfer", "unit": id(USER, TERMINAL), "stable_ms": 6898})
    );
}

#[test]
fn a_change_of_scenario_under_a_steady_focus_starts_the_dwell_over() {
    let mut driver = two_subjects();
    driver.feed(100, focus(1000, 4243, false));
    driver.advance(3100);
    assert_eq!(dominant(&driver, 3100)["scenario"], "backup-transfer");

    // The terminal starts a Steam game at 4 s. A name rule decides at once,
    // so the scenario changes now; the dominant one ends with it and the
    // dwell starts over.
    let outputs = driver.feed(4000, task(4243, 9, "cs2", Some("/games/cs2"), &format!("{APP_SLICE}/{TERMINAL}"), &[("SteamAppId", "730")], None));
    assert_eq!(system_changes(&outputs), 1);
    assert_eq!(driver.profile(&id(USER, TERMINAL))["scenario"], "game");
    assert_eq!(axis_of(&driver, "cpu"), "interactive");
    assert_eq!(dominant(&driver, 4000), serde_json::Value::Null, "the scenario has not been published for long enough");

    let outputs = driver.advance(6999);
    assert_eq!(system_changes(&outputs), 0);
    let outputs = driver.advance(7000);
    assert_eq!(system_changes(&outputs), 1);
    assert_eq!(
        dominant(&driver, 7000),
        serde_json::json!({"scenario": "game", "unit": id(USER, TERMINAL), "stable_ms": 3000})
    );
}

fn axis_of(driver: &Driver, lane: &str) -> serde_json::Value {
    driver.profile(&id(USER, TERMINAL))["axes"][lane]["value"].clone()
}

#[test]
fn losing_the_last_focus_ends_the_dominant_scenario_and_its_timer() {
    let mut driver = two_subjects();
    driver.feed(100, focus(1000, 4242, true));
    driver.advance(3100);
    assert_eq!(dominant(&driver, 3100)["scenario"], "game");

    // The focus source of the session goes away.
    let outputs = driver.feed(3500, Event::FocusLost { uid: 1000 });
    assert_eq!(system_changes(&outputs), 1);
    assert_eq!(driver.state(3500)["focus"], serde_json::Value::Null);
    assert_eq!(dominant(&driver, 3500), serde_json::Value::Null);
    // Attention is unknown again and the subjects settle; then nothing is
    // left to wait for.
    driver.advance(4000);
    assert_eq!(driver.engine.next_deadline_us(), None, "no timer waits for a dominant scenario any more");
    let outputs = driver.advance(9000);
    assert_eq!(system_changes(&outputs), 0);
}

#[test]
fn a_subject_that_ends_while_it_is_dominant_ends_the_dominant_scenario() {
    let mut driver = two_subjects();
    driver.feed(100, focus(1000, 4242, true));
    driver.advance(3100);
    assert_eq!(dominant(&driver, 3100)["scenario"], "game");

    let outputs = driver.feed(3300, Event::UnitRemoved {
        manager: USER,
        unit: GAME.to_owned(),
    });
    assert_eq!(system_changes(&outputs), 1);
    assert_eq!(driver.state(3300)["focus"], serde_json::Value::Null);
    assert_eq!(dominant(&driver, 3300), serde_json::Value::Null);
}

#[test]
fn a_scenario_that_is_not_published_yet_counts_from_its_publication() {
    let unit = "app-gnome-zoom-6001.scope";
    let cgroup = format!("{APP_SLICE}/{unit}");
    let id = id(USER, unit);
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(USER, unit, &cgroup));
    driver.feed(1, task_seen(6001, 9, "zoom", &cgroup));
    // No name rule knows the process. The user looks at it at 100 ms.
    driver.feed(100, focus(1000, 6001, false));
    assert_eq!(driver.state(100)["focus"], id);
    // The subject settles and sleeps; it has a scenario of none.
    driver.advance(1400);
    assert_eq!(driver.profile(&id)["scenario"], serde_json::Value::Null);
    assert_eq!(dominant(&driver, 1400), serde_json::Value::Null);
    assert_eq!(driver.engine.next_deadline_us(), None, "without a scenario nothing can become dominant, so no timer waits for it");

    // A call starts at 1500 ms: the definition has to hold for a second
    // before the scenario is published.
    driver.feed(1500, audio(1, 6001, AudioDirection::Capture, true, Some("Communication"), AudioState::Running));
    let outputs = driver.advance(2499);
    assert_eq!(system_changes(&outputs), 0);
    assert_eq!(driver.profile(&id)["scenario"], serde_json::Value::Null);
    let outputs = driver.advance(2500);
    assert_eq!(system_changes(&outputs), 0, "the scenario is published now, which is not a change of the system-wide state yet");
    assert_eq!(driver.profile(&id)["scenario"], "video-call");
    // The dwell counts from the publication, so the timer waits for 5500 ms.
    assert_eq!(driver.engine.next_deadline_us(), Some(5500 * MS));
    let outputs = driver.advance(5499);
    assert_eq!(system_changes(&outputs), 0);
    let outputs = driver.advance(5500);
    assert_eq!(system_changes(&outputs), 1);
    assert_eq!(
        dominant(&driver, 5500),
        serde_json::json!({"scenario": "video-call", "unit": id, "stable_ms": 3000})
    );

    // The call ends at 5.7 s. Leaving a scenario is not urgent: the quiet
    // period passes first, and only then does the dominant scenario end.
    let outputs = driver.feed(5700, audio_removed(1));
    assert_eq!(system_changes(&outputs), 0);
    assert_eq!(driver.profile(&id)["scenario"], "video-call");
    let outputs = driver.advance(8699);
    assert_eq!(system_changes(&outputs), 0);
    assert_eq!(driver.profile(&id)["scenario"], "video-call");
    let outputs = driver.advance(8700);
    assert_eq!(system_changes(&outputs), 1);
    assert_eq!(driver.profile(&id)["scenario"], serde_json::Value::Null);
    assert_eq!(dominant(&driver, 8700), serde_json::Value::Null);
    driver.advance(8800);
    assert_eq!(driver.engine.next_deadline_us(), None);
}

#[test]
fn the_focus_of_the_most_recent_session_decides() {
    let mut driver = two_subjects();
    // Two users are logged in; the system follows whoever changed the focus
    // last.
    driver.feed(100, focus(1000, 4242, true));
    driver.feed(200, focus(1001, 4243, false));
    assert_eq!(driver.state(200)["focus"], id(USER, TERMINAL));
    let outputs = driver.advance(3200);
    assert_eq!(system_changes(&outputs), 1);
    assert_eq!(dominant(&driver, 3200)["scenario"], "backup-transfer");

    // The second user's focus source goes away: the first user's focus is
    // what remains, and its dwell starts now.
    let outputs = driver.feed(4000, Event::FocusLost { uid: 1001 });
    assert_eq!(system_changes(&outputs), 1);
    assert_eq!(driver.state(4000)["focus"], id(USER, GAME));
    assert_eq!(dominant(&driver, 4000), serde_json::Value::Null);
    let outputs = driver.advance(6999);
    assert_eq!(system_changes(&outputs), 0);
    let outputs = driver.advance(7000);
    assert_eq!(system_changes(&outputs), 1);
    assert_eq!(dominant(&driver, 7000)["scenario"], "game");
    // The first user's subject is focused by its own session throughout.
    assert_eq!(driver.profile(&id(USER, GAME))["attention"]["state"], "focused");
}

#[test]
fn a_system_wide_trigger_and_a_task_event_change_nothing_on_their_own() {
    let mut driver = two_subjects();
    driver.feed(100, focus(1000, 4242, true));
    driver.advance(3100);
    let before = driver.state(3100);
    let outputs = driver.feed(3200, Event::Pressure {
        scope: wident_model::PressureScope::System {
            resource: wident_model::Resource::Cpu,
        },
    });
    assert_eq!(system_changes(&outputs), 0);
    let outputs = driver.feed(3300, task_seen(9999, 1, "unknown", "/nowhere"));
    assert_eq!(system_changes(&outputs), 0);
    // Nothing changed but the ages, which grow with the time asked for.
    let without_ages = |state: &serde_json::Value| {
        let mut state = state.clone();
        state["dominant"]["stable_ms"] = 0.into();
        state
    };
    assert_eq!(without_ages(&driver.state(3300)), without_ages(&before));
    // The scenario of the game has been published since 1 ms.
    assert_eq!(driver.state(3300)["dominant"]["stable_ms"], 3299);
}
