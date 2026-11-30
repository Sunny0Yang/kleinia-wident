// SPDX-License-Identifier: Apache-2.0
//! Identity through the engine: what a subject is known to be once its unit
//! appeared, its tasks were seen and its desktop entry and package were
//! looked up. The names are the ones the kleinia image really runs.

mod support;

use support::{changed, commands, id, task, task_seen, unit_appeared, Driver};
use wident_core::identity;
use wident_core::Output;
use wident_model::{Command, DesktopEntry, Event, Manager};

const USER: Manager = Manager::User(1000);
const SYSTEM: Manager = Manager::System;
const APP_SLICE: &str = "/user.slice/user-1000.slice/user@1000.service/app.slice";
const USER_SLICE: &str = "/user.slice/user-1000.slice/user@1000.service";
const SYSTEM_SLICE: &str = "/system.slice";

/// A unit appeared under its manager, in the slice its kind lives in.
fn appeared(manager: Manager, unit: &str) -> (Driver, String, Vec<Output>) {
    let mut driver = Driver::new();
    let cgroup = match manager {
        Manager::System => format!("{SYSTEM_SLICE}/{unit}"),
        Manager::User(_) if unit.starts_with("app-") => format!("{APP_SLICE}/{unit}"),
        Manager::User(_) => format!("{USER_SLICE}/{unit}"),
    };
    let outputs = driver.feed(0, unit_appeared(manager, unit, &cgroup));
    (driver, cgroup, outputs)
}

fn lookups(outputs: &[Output]) -> Vec<String> {
    commands(outputs)
        .iter()
        .filter_map(|command| match command {
            Command::LookupDesktop { desktop_id } => Some(desktop_id.clone()),
            _ => None,
        })
        .collect()
}

/// The packages asked for.
fn rpm_lookups(outputs: &[Output]) -> Vec<String> {
    commands(outputs)
        .iter()
        .filter_map(|command| match command {
            Command::LookupRpm { path } => Some(path.clone()),
            _ => None,
        })
        .collect()
}

fn entry(desktop_id: &str, categories: &[&str], workload: Option<&str>) -> DesktopEntry {
    DesktopEntry {
        desktop_id: desktop_id.to_owned(),
        categories: categories.iter().map(|category| (*category).to_owned()).collect(),
        workload: workload.map(str::to_owned),
    }
}

#[test]
fn a_gnome_scope_tries_its_desktop_entry_with_and_without_the_prefix() {
    let (mut driver, _, outputs) = appeared(USER, "app-gnome-org.gnome.SettingsDaemon.DiskUtilityNotify-3517.scope");
    let id = id(USER, "app-gnome-org.gnome.SettingsDaemon.DiskUtilityNotify-3517.scope");
    assert_eq!(lookups(&outputs), ["gnome-org.gnome.SettingsDaemon.DiskUtilityNotify"]);
    assert_eq!(driver.profile(&id)["identity"]["desktop_id"], serde_json::Value::Null);

    // The prefixed id is not installed: the next candidate is asked for.
    let outputs = driver.feed(1, Event::DesktopInfo { entry: None });
    assert_eq!(lookups(&outputs), ["org.gnome.SettingsDaemon.DiskUtilityNotify"]);

    let outputs = driver.feed(2, Event::DesktopInfo {
        entry: Some(entry(
            "org.gnome.SettingsDaemon.DiskUtilityNotify",
            &["Utility", "X-GNOME-Settings-Panel"],
            None,
        )),
    });
    assert!(lookups(&outputs).is_empty(), "no further candidate");
    assert_eq!(changed(&outputs), [id.as_str()]);
    let profile = driver.profile(&id);
    assert_eq!(profile["identity"]["desktop_id"], "org.gnome.SettingsDaemon.DiskUtilityNotify");
    assert_eq!(
        profile["identity"]["desktop_categories"],
        serde_json::json!(["Utility", "X-GNOME-Settings-Panel"])
    );
    assert_eq!(profile["identity"]["launch"], "user-app");
    assert_eq!(profile["identity"]["flatpak_id"], serde_json::Value::Null);
}

#[test]
fn an_escaped_scope_name_is_decided_by_its_unescaped_candidates() {
    let unit = "app-gnome-org.gnome.Evolution\\x2dalarm\\x2dnotify-1234.scope";
    let (mut driver, _, outputs) = appeared(USER, unit);
    assert_eq!(lookups(&outputs), ["gnome-org.gnome.Evolution-alarm-notify"]);
    let outputs = driver.feed(1, Event::DesktopInfo { entry: None });
    assert_eq!(lookups(&outputs), ["org.gnome.Evolution-alarm-notify"]);
    let outputs = driver.feed(2, Event::DesktopInfo {
        entry: Some(entry("org.gnome.Evolution-alarm-notify", &["GNOME", "GTK", "Utility"], None)),
    });
    assert_eq!(changed(&outputs), [id(USER, unit).as_str()]);
    assert_eq!(
        driver.profile(&id(USER, unit))["identity"]["desktop_id"],
        "org.gnome.Evolution-alarm-notify"
    );
}

#[test]
fn a_scope_with_a_single_candidate_stops_after_it() {
    let unit = "app-zcode-1382139.scope";
    let (mut driver, _, outputs) = appeared(USER, unit);
    assert_eq!(lookups(&outputs), ["zcode"]);
    let outputs = driver.feed(1, Event::DesktopInfo { entry: None });
    assert!(lookups(&outputs).is_empty(), "there is no second candidate");
    assert!(changed(&outputs).is_empty(), "nothing about the profile changed");
    assert_eq!(driver.profile(&id(USER, unit))["identity"]["desktop_id"], serde_json::Value::Null);
}

#[test]
fn a_flatpak_scope_is_known_from_its_name() {
    let unit = "app-flatpak-org.mozilla.firefox-4242.scope";
    let (mut driver, _, outputs) = appeared(USER, unit);
    assert_eq!(lookups(&outputs), ["org.mozilla.firefox"]);
    let profile = driver.profile(&id(USER, unit));
    assert_eq!(profile["identity"]["launch"], "flatpak");
    assert_eq!(profile["identity"]["flatpak_id"], "org.mozilla.firefox");

    // A Flatpak id in the environment of a task counts for a plain scope too.
    let plain = "app-gnome-launcher-4243.scope";
    let outputs = driver.feed(
        1,
        unit_appeared(USER, plain, &format!("{APP_SLICE}/{plain}")),
    );
    // Only the first candidate is asked for; the second one follows when
    // the first turns out not to be installed.
    assert_eq!(lookups(&outputs), ["gnome-launcher"]);
    let outputs = driver.feed(
        2,
        task(7, 1, "firefox", Some("/app/bin/firefox"), &format!("{APP_SLICE}/{plain}"), &[("FLATPAK_ID", "org.mozilla.firefox")], None),
    );
    assert!(changed(&outputs).contains(&id(USER, plain).as_str()));
    assert_eq!(driver.profile(&id(USER, plain))["identity"]["flatpak_id"], "org.mozilla.firefox");
    assert_eq!(driver.profile(&id(USER, plain))["identity"]["launch"], "user-app");
}

#[test]
fn a_desktop_entry_is_looked_up_once_and_shared_by_every_subject() {
    let (mut driver, _, outputs) = appeared(USER, "app-gnome-org.gnome.Nautilus-100.scope");
    assert_eq!(lookups(&outputs), ["gnome-org.gnome.Nautilus"]);
    driver.feed(1, Event::DesktopInfo { entry: None });
    driver.feed(2, Event::DesktopInfo {
        entry: Some(entry("org.gnome.Nautilus", &["Utility"], None)),
    });

    let outputs = driver.feed(3, unit_appeared(USER, "app-gnome-org.gnome.Nautilus-200.scope", &format!("{APP_SLICE}/app-gnome-org.gnome.Nautilus-200.scope")));
    assert!(lookups(&outputs).is_empty(), "the answer is cached");
    assert_eq!(
        driver.profile(&id(USER, "app-gnome-org.gnome.Nautilus-200.scope"))["identity"]["desktop_id"],
        "org.gnome.Nautilus"
    );
}

#[test]
fn the_workload_a_desktop_entry_declares_is_the_scenario_at_once() {
    let unit = "app-gnome-org.example.Editor-50.scope";
    let (mut driver, _, outputs) = appeared(USER, unit);
    assert_eq!(lookups(&outputs), ["gnome-org.example.Editor"]);
    driver.feed(1, Event::DesktopInfo { entry: None });
    // A workload that is a declared scenario is published without a wait.
    let outputs = driver.feed(2, Event::DesktopInfo {
        entry: Some(entry("org.example.Editor", &["Utility"], Some("video-call"))),
    });
    assert_eq!(changed(&outputs), [id(USER, unit).as_str()]);
    let profile = driver.profile(&id(USER, unit));
    assert_eq!(profile["scenario"], "video-call");
    assert_eq!(
        profile["evidence"],
        serde_json::json!([{
            "kind": "name",
            "rule": "desktop/org.example.Editor",
            "confidence": 1.0,
            "lanes": ["scenario"]
        }])
    );

    // A workload that names no declared scenario is not one.
    let other = "app-gnome-org.example.Player-51.scope";
    driver.feed(3, unit_appeared(USER, other, &format!("{APP_SLICE}/{other}")));
    driver.feed(4, Event::DesktopInfo {
        entry: Some(entry("gnome-org.example.Player", &["AudioVideo"], Some("no-such-scenario"))),
    });
    assert_eq!(driver.profile(&id(USER, other))["scenario"], serde_json::Value::Null);
}

#[test]
fn a_negative_answer_belongs_to_the_lookup_that_waited_longest() {
    let (mut driver, _, first) = appeared(USER, "app-gnome-org.gnome.Nautilus-100.scope");
    assert_eq!(lookups(&first), ["gnome-org.gnome.Nautilus"]);
    let second = driver.feed(1, unit_appeared(USER, "app-gnome-org.example.Terminal-101.scope", &format!("{APP_SLICE}/app-gnome-org.example.Terminal-101.scope")));
    assert_eq!(lookups(&second), ["gnome-org.example.Terminal"]);

    // The first negative answer retires the older question, the second the
    // younger one, whichever subject they belong to.
    let outputs = driver.feed(2, Event::DesktopInfo { entry: None });
    assert_eq!(lookups(&outputs), ["org.gnome.Nautilus"]);
    let outputs = driver.feed(3, Event::DesktopInfo { entry: None });
    assert_eq!(lookups(&outputs), ["org.example.Terminal"]);
    // With both subjects out of candidates there is nothing left to ask for.
    let outputs = driver.feed(4, Event::DesktopInfo { entry: None });
    assert!(lookups(&outputs).is_empty());
    let outputs = driver.feed(5, Event::DesktopInfo { entry: None });
    assert!(lookups(&outputs).is_empty());
    // No lookup is outstanding: a negative answer changes nothing.
    let outputs = driver.feed(6, Event::DesktopInfo { entry: None });
    assert!(outputs.is_empty());
    assert_eq!(driver.profile(&id(USER, "app-gnome-org.gnome.Nautilus-100.scope"))["identity"]["desktop_id"], serde_json::Value::Null);
}

#[test]
fn units_of_the_kleinia_image_get_their_launch_class() {
    let session = "/user.slice/user-1000.slice/session-6.scope";
    let cases: [(Manager, &str, &str, &str); 12] = [
        (SYSTEM, "postgresql-14.service", "/system.slice/postgresql-14.service", "system-service"),
        (SYSTEM, "cron.service", "/system.slice/cron.service", "system-service"),
        (SYSTEM, "init.scope", "/init.scope", "system-service"),
        (SYSTEM, "session-6.scope", session, "session"),
        (SYSTEM, "docker-9f2c3a.scope", "/system.slice/docker-9f2c3a.scope", "container"),
        (SYSTEM, "machine-qemu\\x2d1\\x2dwin11.scope", "/machine.slice/machine-qemu\\x2d1\\x2dwin11.scope", "vm"),
        (USER, "pipewire.service", "/user.slice/user-1000.slice/user@1000.service/pipewire.service", "user-service"),
        (USER, "ptyxis-spawn-f1c5f8f3-a2e8-408c-89d1-5c6585add787.scope", "/user.slice/user-1000.slice/user@1000.service/app.slice/ptyxis-spawn-f1c5f8f3-a2e8-408c-89d1-5c6585add787.scope", "session"),
        (USER, "app-gnome-cs2-4242.scope", "/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-cs2-4242.scope", "user-app"),
        (USER, "app-flatpak-org.mozilla.firefox-4242.scope", "/user.slice/user-1000.slice/user@1000.service/app.slice/app-flatpak-org.mozilla.firefox-4242.scope", "flatpak"),
        (USER, "podman-pause-91078c81.scope", "/user.slice/user-1000.slice/user@1000.service/podman-pause-91078c81.scope", "container"),
        (USER, "dbus-:1.2-org.freedesktop.portal.IBus@0.service", "/user.slice/user-1000.slice/user@1000.service/dbus-:1.2-org.freedesktop.portal.IBus@0.service", "user-service"),
    ];
    let mut driver = Driver::new();
    for (manager, unit, cgroup, launch) in cases {
        driver.feed(0, unit_appeared(manager, unit, cgroup));
        assert_eq!(driver.profile(&id(manager, unit))["identity"]["launch"], launch, "{unit}");
        assert_eq!(identity::launch_class(manager, unit, cgroup).as_str(), launch, "{unit}");
    }
}

#[test]
fn a_task_that_runs_in_a_container_makes_its_subject_one() {
    let (mut driver, cgroup, _) = appeared(SYSTEM, "toolbox-container.service");
    assert_eq!(driver.profile(&id(SYSTEM, "toolbox-container.service"))["identity"]["launch"], "system-service");
    let outputs = driver.feed(1, task(10, 5, "toolbox", Some("/usr/bin/toolbox"), &cgroup, &[("container", "toolbox")], None));
    assert_eq!(changed(&outputs), ["toolbox-container.service"]);
    assert_eq!(driver.profile("toolbox-container.service")["identity"]["launch"], "container");

    // A virtual machine stays one whatever a task's environment says.
    let (mut driver, cgroup, _) = appeared(SYSTEM, "machine-qemu\\x2d1\\x2dwin11.scope");
    driver.feed(1, task(11, 5, "qemu-system-x86", Some("/usr/bin/qemu-system-x86_64"), &cgroup, &[("podman_runtime", "crun")], None));
    assert_eq!(driver.profile(&id(SYSTEM, "machine-qemu\\x2d1\\x2dwin11.scope"))["identity"]["launch"], "vm");
}

#[test]
fn a_malformed_escape_is_reported_with_its_place_and_hides_only_the_name() {
    let unit = "app-gnome-org.exa\\xmple-1.scope";
    let error = identity::parse_app_scope(unit).expect_err("a malformed escape is refused");
    assert_eq!(
        error.to_string(),
        "unit name \"app-gnome-org.exa\\\\xmple-1.scope\": the escape at byte 17 is not a backslash followed by x and two hexadecimal digits"
    );

    // The unit is still a subject; only its application identity is missing.
    let (driver, _, outputs) = appeared(USER, unit);
    assert!(lookups(&outputs).is_empty(), "no candidate can be read from the name");
    let profile = driver.profile(&id(USER, unit));
    assert_eq!(profile["identity"]["launch"], "user-app");
    assert_eq!(profile["identity"]["desktop_id"], serde_json::Value::Null);
    assert_eq!(profile["identity"]["flatpak_id"], serde_json::Value::Null);
}

#[test]
fn a_unit_without_a_cgroup_is_not_a_subject() {
    let mut driver = Driver::new();
    let outputs = driver.feed(
        0,
        Event::UnitAppeared {
            manager: SYSTEM,
            unit: "oneshot.service".to_owned(),
            cgroup: String::new(),
            main_pid: Some(0),
        },
    );
    assert!(outputs.is_empty());
    assert!(driver.engine.subjects().is_empty());
    // Nothing belongs to a unit without a cgroup, and a task without one
    // belongs to nobody.
    driver.feed(1, task_seen(1, 1, "systemd", ""));
    assert_eq!(driver.engine.counts().tasks, 0);
}

#[test]
fn the_package_is_looked_up_for_the_main_executable_of_a_user_subject() {
    let unit = "pipewire.service";
    let (mut driver, cgroup, outputs) = appeared(USER, unit);
    assert!(commands(&outputs).iter().all(|command| !matches!(command, Command::LookupRpm { .. })));

    // No task of the main pid yet: the task seen first names the package.
    let outputs = driver.feed(1, task_seen(900, 5, "pipewire", &cgroup));
    assert_eq!(rpm_lookups(&outputs), ["/usr/bin/pipewire"]);
    assert_eq!(driver.profile(&id(USER, unit))["identity"]["rpm"], serde_json::Value::Null);
    let outputs = driver.feed(2, Event::RpmOwner {
        path: "/usr/bin/pipewire".to_owned(),
        package: Some("pipewire".to_owned()),
    });
    assert_eq!(changed(&outputs), [id(USER, unit).as_str()]);
    assert_eq!(driver.profile(&id(USER, unit))["identity"]["rpm"], "pipewire");

    // The task of the main pid shows up with another executable: the
    // package is asked for again, and until it is answered none is known.
    let outputs = driver.feed(3, Event::UnitRemoved {
        manager: USER,
        unit: unit.to_owned(),
    });
    assert!(outputs.iter().any(|output| matches!(output, Output::SubjectRemoved { .. })));
    let outputs = driver.feed(
        4,
        Event::UnitAppeared {
            manager: USER,
            unit: unit.to_owned(),
            cgroup: cgroup.clone(),
            main_pid: Some(432),
        },
    );
    assert!(commands(&outputs).iter().all(|command| !matches!(command, Command::LookupRpm { .. })));
    let outputs = driver.feed(5, task(900, 5, "pipewire", Some("/usr/bin/pipewire"), &cgroup, &[], None));
    assert!(commands(&outputs).iter().all(|command| !matches!(command, Command::LookupRpm { .. })), "cached");
    assert_eq!(driver.profile(&id(USER, unit))["identity"]["rpm"], "pipewire");
    let outputs = driver.feed(6, task(432, 9, "pipewire", Some("/usr/libexec/pipewire"), &cgroup, &[], None));
    assert_eq!(rpm_lookups(&outputs), ["/usr/libexec/pipewire"]);
    assert_eq!(driver.profile(&id(USER, unit))["identity"]["rpm"], serde_json::Value::Null);
    let outputs = driver.feed(7, Event::RpmOwner {
        path: "/usr/libexec/pipewire".to_owned(),
        package: None,
    });
    assert!(changed(&outputs).is_empty(), "no package was known before either");
    let outputs = driver.feed(8, task(433, 9, "pipewire-pulse", Some("/usr/bin/pipewire-pulse"), &cgroup, &[], None));
    assert!(rpm_lookups(&outputs).is_empty(), "the main pid still decides");
    // A task without an executable is passed over for the main pid.
    let outputs = driver.feed(9, task(434, 9, "kthread", None, &cgroup, &[], None));
    assert!(rpm_lookups(&outputs).is_empty());
}

#[test]
fn a_subject_of_the_system_manager_is_not_looked_up_in_the_package_database() {
    let (mut driver, cgroup, outputs) = appeared(SYSTEM, "postgresql-14.service");
    assert!(commands(&outputs).iter().all(|command| !matches!(command, Command::LookupRpm { .. })));
    driver.feed(1, task_seen(771, 5, "postgres", &cgroup));
    assert!(driver.engine.source_status().is_empty());
    assert_eq!(driver.profile("postgresql-14.service")["identity"]["rpm"], serde_json::Value::Null);
}

#[test]
fn the_launcher_pid_of_a_scope_names_the_package_when_the_launcher_is_a_task() {
    let unit = "app-gnome-org.example.Editor-6001.scope";
    let (mut driver, cgroup, _) = appeared(USER, unit);
    let outputs = driver.feed(1, task_seen(7000, 5, "editor-helper", &cgroup));
    assert_eq!(rpm_lookups(&outputs), ["/usr/bin/editor-helper"]);
    driver.feed(2, Event::RpmOwner {
        path: "/usr/bin/editor-helper".to_owned(),
        package: Some("editor".to_owned()),
    });
    // The launcher itself is seen: its executable takes over.
    let outputs = driver.feed(3, task_seen(6001, 4, "editor", &cgroup));
    assert_eq!(rpm_lookups(&outputs), ["/usr/bin/editor"]);
    let outputs = driver.feed(4, Event::RpmOwner {
        path: "/usr/bin/editor".to_owned(),
        package: Some("editor-base".to_owned()),
    });
    assert_eq!(changed(&outputs), [id(USER, unit).as_str()]);
    assert_eq!(driver.profile(&id(USER, unit))["identity"]["rpm"], "editor-base");
}

#[test]
fn executables_and_names_are_sorted_cut_and_counted() {
    let unit = "session-2.scope";
    let (mut driver, cgroup, _) = appeared(SYSTEM, unit);
    for pid in 1..=20u32 {
        driver.feed(u64::from(pid), task(pid, 1, &format!("tool-{pid:02}"), Some(&format!("/bin/tool-{pid:02}")), &cgroup, &[], Some(&format!("tool-{pid:02} --secret-argument"))));
    }
    let profile = driver.profile(unit);
    let identity = &profile["identity"];
    assert_eq!(identity["exe"].as_array().expect("list").len(), 16);
    assert_eq!(identity["exe_count"], 20);
    assert_eq!(identity["names"].as_array().expect("list").len(), 16);
    assert_eq!(identity["names_count"], 20);
    assert_eq!(identity["names"][0], "tool-01");
    assert_eq!(identity["names"][15], "tool-16");
    assert_eq!(identity["exe"][15], "/bin/tool-16");
    // Nothing volatile reaches a consumer through a change output.
    assert!(
        !driver.trace.is_empty() && driver.profiles.iter().all(|(_, profile)| !profile.to_string().contains("--secret-argument")),
        "a command line never reaches a profile"
    );
}
