// SPDX-License-Identifier: Apache-2.0
//! Identity: what the name of a unit, its cgroup and the processes it runs
//! say about the workload inside it.
//!
//! Everything here is a pure function of its arguments. The launch class
//! follows from the unit name, the manager that owns the unit and the cgroup
//! path, never from behaviour. The name of an application scope is the only
//! place a desktop-entry id can be learned before a task is even seen, so it
//! is parsed here. What the tasks contribute — their executables, names,
//! command lines and the few environment variables the core keeps — is
//! collected by [`TaskIdentity`] and written into the attribute view a rule
//! is matched against.
//!
//! A subject that cannot be attributed to a desktop entry keeps whatever its
//! name alone says; nothing here guesses beyond the name.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use wident_model::{key, Launch, Manager};
use wident_rules::View;

/// What the name of an application scope says about the application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppScope {
    /// Pid of the launcher that started the scope, the trailing number of
    /// the unit name.
    pub launcher_pid: u32,
    /// Flatpak application id, when the scope is the one Flatpak started.
    pub flatpak_id: Option<String>,
    /// Desktop-entry ids the application may be installed under, most likely
    /// first. An id containing `/` names an entry in a subdirectory.
    pub desktop_candidates: Vec<String>,
}

/// Why a unit name cannot be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NameError {
    /// A backslash is not followed by `x` and two hexadecimal digits.
    /// `position` is the byte offset of the backslash.
    BadEscape {
        /// The name that was being read.
        name: String,
        /// Byte offset of the offending backslash.
        position: usize,
    },
    /// The bytes the escapes stand for are not valid UTF-8.
    NotUtf8 {
        /// The name that was being read.
        name: String,
    },
}

impl fmt::Display for NameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadEscape { name, position } => write!(
                f,
                "unit name {name:?}: the escape at byte {position} is not a backslash \
                 followed by x and two hexadecimal digits"
            ),
            Self::NotUtf8 { name } => {
                write!(f, "unit name {name:?}: its escapes do not spell valid UTF-8")
            }
        }
    }
}

impl std::error::Error for NameError {}

impl NameError {
    /// The same error, reported against the whole unit name `name` instead
    /// of the part of it that was being read; `offset` is where that part
    /// begins inside `name`.
    fn within(self, name: &str, offset: usize) -> Self {
        match self {
            Self::BadEscape { position, .. } => Self::BadEscape {
                name: name.to_owned(),
                position: offset + position,
            },
            Self::NotUtf8 { .. } => Self::NotUtf8 {
                name: name.to_owned(),
            },
        }
    }
}

/// The prefix and the suffix every application scope name has.
const APP_PREFIX: &str = "app-";
const SCOPE_SUFFIX: &str = ".scope";
/// What separates the Flatpak application id in the middle of a scope name.
const FLATPAK_PREFIX: &str = "flatpak-";
/// Scope names a virtual machine is started under.
const VM_PREFIX: &str = "machine-qemu";
/// Scope names a container runtime starts its containers under.
const CONTAINER_PREFIXES: [&str; 9] = [
    "docker-",
    "libpod-",
    "podman-",
    "machine-docker",
    "machine-libpod",
    "machine-lxc",
    "containerd-",
    "crio-",
    "machine-cr-",
];
/// The cgroup slice libvirt and the container tools place their machines in.
const MACHINE_SLICE: &str = "/machine.slice";
/// The session scope prefix.
const SESSION_PREFIX: &str = "session-";

/// The launch class of a unit: derived from the unit name, the manager that
/// owns it and the cgroup path.
///
/// * A `.service` of the system manager is a [`Launch::SystemService`]; one
///   of a user manager is a [`Launch::UserService`].
/// * A `.scope` named `machine-qemu*` is a [`Launch::Vm`]. A `.scope` named
///   after one of the container runtimes, or whose cgroup lies under
///   `/machine.slice`, is a [`Launch::Container`].
/// * Any other scope of the system manager is a [`Launch::Session`] when its
///   name starts with `session-` and a [`Launch::SystemService`] otherwise.
/// * Any other scope of a user manager is a [`Launch::Flatpak`] when its
///   name starts with `app-flatpak-`, a [`Launch::UserApp`] when it starts
///   with `app-`, and a [`Launch::Session`] otherwise.
/// * A unit of any other type counts as what its manager starts by default.
pub fn launch_class(manager: Manager, unit: &str, cgroup: &str) -> Launch {
    let scope = unit.strip_suffix(SCOPE_SUFFIX);
    if scope.is_some_and(|name| name.starts_with(VM_PREFIX)) {
        return Launch::Vm;
    }
    if scope.is_some_and(|name| {
        CONTAINER_PREFIXES.iter().any(|prefix| name.starts_with(prefix))
            || cgroup_contains(MACHINE_SLICE, cgroup)
    }) {
        return Launch::Container;
    }
    if unit.ends_with(".service") {
        return match manager {
            Manager::System => Launch::SystemService,
            Manager::User(_) => Launch::UserService,
        };
    }
    match manager {
        Manager::System if unit.starts_with(SESSION_PREFIX) => Launch::Session,
        Manager::System => Launch::SystemService,
        Manager::User(_) if unit.starts_with("app-flatpak-") => Launch::Flatpak,
        Manager::User(_) if unit.starts_with(APP_PREFIX) => Launch::UserApp,
        Manager::User(_) => Launch::Session,
    }
}

/// The launch class once the tasks are known: a task whose environment says
/// it runs inside a container (`container` or `podman_runtime` is set) makes
/// the subject a [`Launch::Container`], unless the name already established
/// that it is a virtual machine or a Flatpak, which are never containers in
/// this sense.
pub fn launch_with_environment(launch: Launch, container_environment: bool) -> Launch {
    match (container_environment, launch) {
        (true, Launch::Vm | Launch::Flatpak) | (false, _) => launch,
        (true, _) => Launch::Container,
    }
}

/// Whether `cgroup` is `parent` itself or lies below it. Paths are compared
/// directory component by directory component, so `/a/b` contains `/a/b/c`
/// and `/a/b/`, but not `/a/bc`; empty components are ignored, which makes
/// `/` and `""` the root that contains everything.
pub fn cgroup_contains(parent: &str, cgroup: &str) -> bool {
    let depth = components(parent).count();
    components(cgroup)
        .zip(components(parent))
        .take_while(|(actual, expected)| actual == expected)
        .count()
        == depth
}

/// Number of directory components of a cgroup path.
pub fn cgroup_depth(cgroup: &str) -> usize {
    components(cgroup).count()
}

fn components(path: &str) -> impl Iterator<Item = &str> {
    path.split('/').filter(|part| !part.is_empty())
}

/// Reads the name of an application scope.
///
/// The name has the form `app-<middle>-<launcher pid>.scope`. The launcher
/// pid is the last hyphen followed by digits only. A middle that starts with
/// `flatpak-` carries a Flatpak application id in the rest, which is also the
/// desktop-entry id of the application. Any other middle yields two
/// desktop-entry candidates in this order: the whole middle, then — when it
/// contains a hyphen — the middle without everything up to its first hyphen,
/// which is how the `gnome-` of a GNOME-launched application is skipped.
/// Escapes of the form `\x2d` are turned back into the characters they stand
/// for.
///
/// `Ok(None)` when the name is not of this form, which includes the template
/// spelling `app-<middle>@<instance>.scope` and a name without a middle.
/// `Err` when an escape is malformed or does not spell valid UTF-8; the
/// error then names the unit and the offset inside it.
pub fn parse_app_scope(unit: &str) -> Result<Option<AppScope>, NameError> {
    let Some(body) = unit.strip_prefix(APP_PREFIX).and_then(|rest| rest.strip_suffix(SCOPE_SUFFIX)) else {
        return Ok(None);
    };
    let Some((middle, pid)) = body.rsplit_once('-') else {
        return Ok(None);
    };
    if pid.is_empty() || !pid.bytes().all(|byte| byte.is_ascii_digit()) {
        return Ok(None);
    }
    let Ok(launcher_pid) = pid.parse::<u32>() else {
        return Ok(None);
    };
    // The instance of a template unit is not part of any desktop-entry id.
    if middle.contains('@') {
        return Ok(None);
    }
    // The middle begins right behind the prefix; that is where its offsets
    // differ from the unit name's.
    let middle = unescape(middle).map_err(|error| error.within(unit, APP_PREFIX.len()))?;
    if let Some(flatpak_id) = middle.strip_prefix(FLATPAK_PREFIX) {
        if flatpak_id.is_empty() {
            return Ok(None);
        }
        return Ok(Some(AppScope {
            launcher_pid,
            flatpak_id: Some(flatpak_id.to_owned()),
            desktop_candidates: vec![flatpak_id.to_owned()],
        }));
    }
    if middle.is_empty() {
        return Ok(None);
    }
    let mut desktop_candidates = vec![middle.clone()];
    if let Some((_, rest)) = middle.split_once('-') {
        if !rest.is_empty() {
            desktop_candidates.push(rest.to_owned());
        }
    }
    Ok(Some(AppScope {
        launcher_pid,
        flatpak_id: None,
        desktop_candidates,
    }))
}

/// Turns the escapes of a systemd unit name back into characters: `\x`
/// followed by two hexadecimal digits stands for one byte. Any other
/// backslash is an error, as it is for systemd.
pub fn unescape(name: &str) -> Result<String, NameError> {
    let bytes = name.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\' {
            let byte = match bytes.get(index + 1..index + 4) {
                Some([b'x', high, low]) => hex(*high).zip(hex(*low)).map(|(high, low)| high * 16 + low),
                _ => None,
            };
            let Some(byte) = byte else {
                return Err(NameError::BadEscape {
                    name: name.to_owned(),
                    position: index,
                });
            };
            out.push(byte);
            index += 4;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).map_err(|_| NameError::NotUtf8 {
        name: name.to_owned(),
    })
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// What the tasks of one subject contribute to its identity.
///
/// A subject has as many tasks as it wants; every one of them adds its
/// process name, its executable path, its command line and the environment
/// variables that identify a workload. The values are sets: a subject whose
/// tasks disagree carries every value.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TaskIdentity {
    exe: BTreeSet<String>,
    comm: BTreeSet<String>,
    cmdline: BTreeSet<String>,
    flatpak_ids: BTreeSet<String>,
    steam_appids: BTreeSet<String>,
    gamemode: BTreeSet<String>,
    container_environment: bool,
}

impl TaskIdentity {
    /// An empty identity.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds one task. `exe` and `cmdline` are absent for kernel threads and
    /// when they cannot be read; an environment variable that is set to an
    /// empty string is not an id and is skipped.
    pub fn observe(
        &mut self,
        comm: &str,
        exe: Option<&str>,
        env: &BTreeMap<String, String>,
        cmdline: Option<&str>,
    ) {
        self.comm.insert(comm.to_owned());
        if let Some(exe) = exe.filter(|exe| !exe.is_empty()) {
            self.exe.insert(exe.to_owned());
        }
        if let Some(cmdline) = cmdline {
            self.cmdline.insert(cmdline.to_owned());
        }
        for (name, values) in [
            ("FLATPAK_ID", &mut self.flatpak_ids),
            ("SteamAppId", &mut self.steam_appids),
        ] {
            if let Some(value) = env.get(name).filter(|value| !value.is_empty()) {
                values.insert(value.clone());
            }
        }
        // GameMode is asked to run a command; the variable exists exactly for
        // processes started through it, whatever the command is.
        if let Some(value) = env.get("GAMEMODERUNEXEC") {
            self.gamemode.insert(value.clone());
        }
        self.container_environment |=
            env.contains_key("container") || env.contains_key("podman_runtime");
    }

    /// The Flatpak application id the tasks carry, when they carry one.
    pub fn flatpak_id(&self) -> Option<&str> {
        self.flatpak_ids.first().map(String::as_str)
    }

    /// The `SteamAppId` the tasks carry, when they carry one.
    pub fn steam_appid(&self) -> Option<&str> {
        self.steam_appids.first().map(String::as_str)
    }

    /// Whether a task's environment says it runs inside a container.
    pub fn in_container(&self) -> bool {
        self.container_environment
    }

    /// Distinct executable paths, sorted.
    pub fn exe(&self) -> &BTreeSet<String> {
        &self.exe
    }

    /// Distinct process names, sorted.
    pub fn comm(&self) -> &BTreeSet<String> {
        &self.comm
    }

    /// Writes every attribute into `view`; an attribute with no value is
    /// left absent.
    pub fn write(&self, view: &mut View) {
        view.set(key::EXE, self.exe.iter().cloned());
        view.set(key::COMM, self.comm.iter().cloned());
        view.set(key::CMDLINE, self.cmdline.iter().cloned());
        view.set(key::FLATPAK_ID, self.flatpak_ids.iter().cloned());
        view.set(key::STEAM_APPID, self.steam_appids.iter().cloned());
        view.set(key::GAMEMODE, self.gamemode.iter().cloned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(unit: &str) -> AppScope {
        parse_app_scope(unit).expect("the name reads").expect("it is an application scope")
    }

    fn candidates(unit: &str) -> Vec<String> {
        scope(unit).desktop_candidates
    }

    #[test]
    fn a_gnome_scope_names_the_desktop_entry_with_and_without_its_prefix() {
        let parsed = scope("app-gnome-org.gnome.SettingsDaemon.DiskUtilityNotify-3517.scope");
        assert_eq!(parsed.launcher_pid, 3517);
        assert_eq!(parsed.flatpak_id, None);
        assert_eq!(
            parsed.desktop_candidates,
            [
                "gnome-org.gnome.SettingsDaemon.DiskUtilityNotify",
                "org.gnome.SettingsDaemon.DiskUtilityNotify",
            ]
        );
    }

    #[test]
    fn escapes_are_turned_back_into_characters() {
        let parsed = scope("app-gnome-org.gnome.Evolution\\x2dalarm\\x2dnotify-1234.scope");
        assert_eq!(parsed.launcher_pid, 1234);
        assert_eq!(
            parsed.desktop_candidates,
            ["gnome-org.gnome.Evolution-alarm-notify", "org.gnome.Evolution-alarm-notify"]
        );
        // An escaped hyphen is part of the id, never the separator in front
        // of the launcher pid: without a raw one there is no launcher.
        assert_eq!(parse_app_scope("app-gnome-org.gnome.Evolution\\x2dalarm\\x2dnotify.scope"), Ok(None));
        assert_eq!(parse_app_scope("app-gnome-org.gnome.Evolution\\x2dalarm\\x2dnotify-1\\x2d2.scope"), Ok(None));
        assert_eq!(scope("app-gnome-org.gnome.Evolution\\x2dalarm\\x2dnotify-12.scope").launcher_pid, 12);
    }

    #[test]
    fn a_scope_without_a_hyphen_in_its_middle_has_one_candidate() {
        let parsed = scope("app-zcode-1382139.scope");
        assert_eq!(parsed.launcher_pid, 1382139);
        assert_eq!(parsed.flatpak_id, None);
        assert_eq!(parsed.desktop_candidates, ["zcode"]);
    }

    #[test]
    fn a_flatpak_scope_carries_its_application_id() {
        let parsed = scope("app-flatpak-org.mozilla.firefox-4242.scope");
        assert_eq!(parsed.launcher_pid, 4242);
        assert_eq!(parsed.flatpak_id.as_deref(), Some("org.mozilla.firefox"));
        assert_eq!(parsed.desktop_candidates, ["org.mozilla.firefox"]);
    }

    #[test]
    fn a_slash_in_an_id_names_an_entry_in_a_subdirectory() {
        assert_eq!(
            candidates("app-gnome-kde4\\x2fdolphin-12.scope"),
            ["gnome-kde4/dolphin", "kde4/dolphin"]
        );
        assert_eq!(unescape("a\\x3ab\\x5cc").expect("valid escapes"), "a:b\\c");
        assert_eq!(unescape("plain-name.scope").expect("nothing to decode"), "plain-name.scope");
    }

    #[test]
    fn names_that_are_not_application_scopes_are_not_parsed() {
        for unit in [
            "session-2.scope",
            "init.scope",
            "postgresql-14.service",
            "app-gnome-org.gnome.Terminal.slice@default-1234.scope",
            "app.scope",
            "app-foo.scope",
            "app-foo-bar.scope",
            "app-foo-x.scope",
            "app-foo-99999999999.scope",
            "app-flatpak--4242.scope",
            "app--4242.scope",
        ] {
            assert_eq!(parse_app_scope(unit), Ok(None), "{unit}");
        }
    }

    #[test]
    fn a_malformed_escape_is_an_error_that_names_the_place() {
        for unit in [
            "app-gnome-org.exa\\xmple-1.scope",
            "app-gnome-org.example\\2dextra-1.scope",
            "app-gnome-org.example\\-1.scope",
            "app-gnome-org.exa\\X2ample-1.scope",
            "app-gnome-org.exa\\x2-1.scope",
        ] {
            let error = parse_app_scope(unit).expect_err("a malformed escape is refused");
            let position = unit.find('\\').expect("the name has a backslash");
            assert_eq!(
                error,
                NameError::BadEscape {
                    name: unit.to_owned(),
                    position
                }
            );
            let text = error.to_string();
            assert!(text.contains(&format!("{unit:?}")), "{text}");
            assert!(text.contains(&format!("byte {position}")), "{text}");
        }
        assert_eq!(
            unescape("a\\xffb").expect_err("not UTF-8"),
            NameError::NotUtf8 {
                name: "a\\xffb".to_owned()
            }
        );
        assert_eq!(
            parse_app_scope("app-org.exa\\xffmple-1.scope"),
            Err(NameError::NotUtf8 {
                name: "app-org.exa\\xffmple-1.scope".to_owned()
            })
        );
    }

    #[test]
    fn the_launch_class_follows_the_name_the_manager_and_the_cgroup() {
        const USER: Manager = Manager::User(1000);
        const SYSTEM: Manager = Manager::System;
        const FLATPAK: &str =
            "/user.slice/user-1000.slice/user@1000.service/app.slice/app-flatpak-org.mozilla.firefox-4242.scope";
        const APP: &str = "/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-cs2-4242.scope";
        const PTYXIS: &str = concat!(
            "/user.slice/user-1000.slice/user@1000.service/app.slice/",
            "ptyxis-spawn-f1c5f8f3-a2e8-408c-89d1-5c6585add787.scope"
        );
        const UNSPECIFIC: &str = "/unspecific";
        let cases: [(Manager, &str, &str, Launch); 13] = [
            (USER, "app-flatpak-org.mozilla.firefox-4242.scope", FLATPAK, Launch::Flatpak),
            (SYSTEM, "docker-9f2c.scope", "/system.slice/docker-9f2c.scope", Launch::Container),
            (SYSTEM, "containerd-abc.scope", UNSPECIFIC, Launch::Container),
            (SYSTEM, "podman-pause-91078c81.scope", "/machine.slice/libpod-91078c81.scope", Launch::Container),
            (SYSTEM, "whatever.scope", "/machine.slice/whatever.scope", Launch::Container),
            (
                SYSTEM,
                "machine-qemu\\x2d1\\x2dwin11.scope",
                "/machine.slice/machine-qemu\\x2d1\\x2dwin11.scope",
                Launch::Vm,
            ),
            (SYSTEM, "postgresql-14.service", "/system.slice/postgresql-14.service", Launch::SystemService),
            (SYSTEM, "session-6.scope", "/user.slice/user-1000.slice/session-6.scope", Launch::Session),
            (SYSTEM, "init.scope", "/init.scope", Launch::SystemService),
            (USER, "ptyxis-spawn-f1c5f8f3-a2e8-408c-89d1-5c6585add787.scope", PTYXIS, Launch::Session),
            (USER, "pipewire.service", UNSPECIFIC, Launch::UserService),
            (USER, "app-gnome-cs2-4242.scope", APP, Launch::UserApp),
            (USER, "gnome-shell\\x2dwayland.service", UNSPECIFIC, Launch::UserService),
        ];
        for (manager, unit, cgroup, expected) in cases {
            assert_eq!(launch_class(manager, unit, cgroup), expected, "{unit}");
        }
        // A machine slice does not make a service a container, and a unit of
        // another type counts as what its manager starts by default.
        assert_eq!(
            launch_class(SYSTEM, "docker.service", "/machine.slice/docker.service"),
            Launch::SystemService
        );
        assert_eq!(
            launch_class(SYSTEM, "system-cups.slice", "/machine.slice/system-cups.slice"),
            Launch::SystemService
        );
        assert_eq!(
            launch_class(USER, "app.slice", "/user.slice/user-1000.slice/user@1000.service/app.slice"),
            Launch::Session
        );
        assert_eq!(launch_class(USER, "machine-qemu\\x2d1.scope", UNSPECIFIC), Launch::Vm);
    }

    #[test]
    fn a_container_environment_turns_a_subject_into_a_container() {
        for (before, expected) in [
            (Launch::SystemService, Launch::Container),
            (Launch::UserService, Launch::Container),
            (Launch::Session, Launch::Container),
            (Launch::UserApp, Launch::Container),
            (Launch::Vm, Launch::Vm),
            (Launch::Flatpak, Launch::Flatpak),
            (Launch::Container, Launch::Container),
        ] {
            assert_eq!(launch_with_environment(before, true), expected, "{before:?}");
            assert_eq!(launch_with_environment(before, false), before, "{before:?}");
        }
    }

    #[test]
    fn cgroups_are_compared_component_by_component() {
        assert!(cgroup_contains("/a/b", "/a/b"));
        assert!(cgroup_contains("/a/b", "/a/b/c/d"));
        assert!(!cgroup_contains("/a/b/", "/a/bc/d"));
        assert!(!cgroup_contains("/a/b", "/a/bc"));
        assert!(!cgroup_contains("/a/b/c", "/a/b"));
        assert!(cgroup_contains("/", "/anything"));
        assert!(cgroup_contains("", "/anything"));
        assert!(cgroup_contains("/machine.slice", "/machine.slice/machine-qemu\\x2d1.scope"));
        assert_eq!(cgroup_depth("/system.slice/docker-9f2c.scope/inner"), 3);
        assert_eq!(cgroup_depth("/"), 0);
    }

    #[test]
    fn task_identity_collects_names_and_whitelisted_variables() {
        let mut identity = TaskIdentity::new();
        assert_eq!(identity.exe(), &BTreeSet::new());
        identity.observe(
            "nautilus",
            Some("/usr/bin/nautilus"),
            &BTreeMap::from([("FLATPAK_ID".to_owned(), "org.gnome.Nautilus".to_owned())]),
            Some("nautilus --new-window"),
        );
        identity.observe(
            "cs2",
            Some("/games/steam/cs2"),
            &BTreeMap::from([
                ("SteamAppId".to_owned(), "730".to_owned()),
                ("SteamGameId".to_owned(), "730".to_owned()),
                ("GAMEMODERUNEXEC".to_owned(), "cs2 -v".to_owned()),
                ("PATH".to_owned(), "/usr/bin".to_owned()),
            ]),
            None,
        );
        identity.observe("kworker", None, &BTreeMap::new(), None);
        identity.observe(
            "crun",
            Some("/usr/bin/crun"),
            &BTreeMap::from([("SteamAppId".to_owned(), String::new()), ("container".to_owned(), "podman".to_owned())]),
            None,
        );

        assert_eq!(identity.flatpak_id(), Some("org.gnome.Nautilus"));
        assert_eq!(identity.steam_appid(), Some("730"));
        assert!(identity.in_container());
        let names = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect::<BTreeSet<_>>();
        assert_eq!(identity.comm(), &names(&["crun", "cs2", "kworker", "nautilus"]));
        assert_eq!(identity.exe(), &names(&["/games/steam/cs2", "/usr/bin/crun", "/usr/bin/nautilus"]));

        let mut view = View::new();
        identity.write(&mut view);
        assert_eq!(view.get(key::CMDLINE), &BTreeSet::from(["nautilus --new-window".to_owned()]));
        assert_eq!(view.get(key::GAMEMODE), &BTreeSet::from(["cs2 -v".to_owned()]));
        assert!(view.get(key::WORKLOAD).is_empty(), "nothing is invented");

        // No container variable, no GameMode: both attributes stay absent.
        let mut plain = TaskIdentity::new();
        plain.observe("sh", None, &BTreeMap::from([("GAMEMODERUNEXEC".to_owned(), String::new())]), None);
        assert!(!plain.in_container());
        let mut view = View::new();
        plain.write(&mut view);
        assert_eq!(view.get(key::GAMEMODE), &BTreeSet::from([String::new()]));
        assert!(view.get(key::STEAM_APPID).is_empty());
        assert!(view.get(key::EXE).is_empty());
    }
}
