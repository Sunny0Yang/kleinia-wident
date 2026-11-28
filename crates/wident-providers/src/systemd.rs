// SPDX-License-Identifier: Apache-2.0
//! systemd managers: which units exist and own a cgroup.
//!
//! A subject is a unit, and only its manager knows which cgroup a unit owns:
//! systemd escapes some characters in unit names and none in cgroup paths,
//! so the two do not correspond one to one. Nothing is derived from a path
//! here. The manager is asked, and everything it says is pushed:
//!
//! * `ListUnits` once, for the units that already run;
//! * `ControlGroup` and `MainPID` of a unit, read from the unit object when
//!   its start job completes;
//! * the `JobRemoved` and `UnitRemoved` signals for everything that follows.
//!
//! Nothing is polled. `Subscribe` is what makes a manager emit `UnitRemoved`.
//! When it is refused, the watch goes on with the jobs alone and reports the
//! loss: a unit that is unloaded without a stop job is then not noticed.
//!
//! Every way a watch ends means the same thing to the core, so the watch
//! itself announces it: [`ManagerDown`](wident_model::Event::ManagerDown) is
//! the last event of every watch, whether it was stopped, lost the manager
//! or failed.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::task::Poll;

use futures_lite::Stream;
use wident_model::{Event, Manager};
use zbus::zvariant::OwnedObjectPath;

use crate::clock::Clock;
use crate::sink::SharedSink;

/// One entry of `ListUnits`: name, description, load state, active state,
/// sub state, following, object path, job id, job type, job object path.
type UnitElement = (
    String,
    String,
    String,
    String,
    String,
    String,
    OwnedObjectPath,
    u32,
    String,
    OwnedObjectPath,
);

#[zbus::proxy(
    interface = "org.freedesktop.systemd1.Manager",
    default_service = "org.freedesktop.systemd1",
    default_path = "/org/freedesktop/systemd1",
    gen_blocking = false
)]
trait SystemdManager {
    /// Asks the manager to emit `UnitNew` and `UnitRemoved`.
    fn subscribe(&self) -> zbus::Result<()>;

    /// Every unit the manager has loaded.
    fn list_units(&self) -> zbus::Result<Vec<UnitElement>>;

    /// The object path of a unit.
    fn get_unit(&self, name: &str) -> zbus::Result<OwnedObjectPath>;

    /// A job of the manager ended: its id, the job's object path, the unit
    /// it was for, and how it ended (`done`, `failed`, `canceled`, …).
    #[zbus(signal)]
    fn job_removed(&self, id: u32, job: OwnedObjectPath, unit: &str, result: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    fn unit_removed(&self, id: &str, path: OwnedObjectPath) -> zbus::Result<()>;
}

/// The interface systemd gives the units that start processes themselves.
#[zbus::proxy(interface = "org.freedesktop.systemd1.Service", gen_blocking = false)]
trait SystemdService {
    /// The cgroup of the service; empty when it owns none.
    #[zbus(property)]
    fn control_group(&self) -> zbus::Result<String>;

    /// The main process of the service; 0 while it has none.
    #[zbus(property, name = "MainPID")]
    fn main_pid(&self) -> zbus::Result<u32>;
}

/// The interface systemd gives the units that take over processes started
/// by somebody else.
#[zbus::proxy(interface = "org.freedesktop.systemd1.Scope", gen_blocking = false)]
trait SystemdScope {
    /// The cgroup of the scope; empty when it owns none.
    #[zbus(property)]
    fn control_group(&self) -> zbus::Result<String>;
}

/// Why a manager cannot be watched.
#[derive(Debug)]
pub enum SystemdError {
    /// The D-Bus exchange with the manager failed.
    Bus(zbus::Error),
    /// The manager stopped answering: the user logged out or the connection
    /// was lost.
    Lost {
        /// What was seen last.
        detail: String,
    },
}

impl fmt::Display for SystemdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bus(error) => write!(f, "the systemd manager cannot be reached: {error}"),
            Self::Lost { detail } => write!(f, "the systemd manager stopped answering: {detail}"),
        }
    }
}

impl std::error::Error for SystemdError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Bus(error) => Some(error),
            Self::Lost { .. } => None,
        }
    }
}

/// Whether the manager reported that there is no such unit any more. A unit
/// that ended between two calls looks exactly like this, whatever the
/// answer is called and however it arrives: systemd names the unit, a bus
/// daemon that already forgot the object names the object or the method,
/// and a manager that left — whose disappearance the client library
/// reports in its own form — names nobody.
fn is_unknown_unit(error: &zbus::Error) -> bool {
    match error {
        zbus::Error::MethodError(name, _, _) => matches!(
            name.as_str(),
            "org.freedesktop.systemd1.NoSuchUnit"
                | "org.freedesktop.DBus.Error.NameHasNoOwner"
                | "org.freedesktop.DBus.Error.UnknownObject"
                | "org.freedesktop.DBus.Error.UnknownMethod"
        ),
        zbus::Error::FDO(error) => matches!(
            **error,
            zbus::fdo::Error::NameHasNoOwner(_)
                | zbus::fdo::Error::UnknownObject(_)
                | zbus::fdo::Error::UnknownMethod(_)
        ),
        _ => false,
    }
}

/// Whether a unit of that name can own processes.
pub fn owns_processes(unit: &str) -> bool {
    unit.ends_with(".service") || unit.ends_with(".scope")
}

/// What the watcher reported about the units of a manager: the cgroup of
/// every unit it reported as up.
#[derive(Default)]
struct Reported(BTreeMap<String, String>);

impl Reported {
    /// Notes that the unit is up with `cgroup`; `true` if that is news,
    /// which a unit reported with another cgroup before also is.
    fn up(&mut self, unit: &str, cgroup: &str) -> bool {
        self.0.insert(unit.to_owned(), cgroup.to_owned()).as_deref() != Some(cgroup)
    }

    /// Forgets the unit; `true` if it was reported as up.
    fn down(&mut self, unit: &str) -> bool {
        self.0.remove(unit).is_some()
    }
}

/// Watches one manager until `stop` yields or the manager is lost, and
/// reports what it sees, each event stamped by `clock`.
///
/// Whatever the outcome, the manager is reported as gone when the watching
/// ends: nothing is observed from then on, and what was reported before
/// belongs to a manager that is no longer followed.
///
/// `ready` is called once the manager answered, its signals are followed
/// and the units it has were reported: a caller may take it as "everything
/// this manager has was seen".
pub async fn watch(
    connection: zbus::Connection,
    manager: Manager,
    sink: SharedSink,
    clock: Arc<dyn Clock>,
    stop: async_channel::Receiver<()>,
    ready: impl FnOnce(),
) -> Result<(), SystemdError> {
    let result = run(&connection, manager, &sink, &clock, stop, ready).await;
    sink.emit(clock.now_us(), Event::ManagerDown { manager });
    result
}

async fn run(
    connection: &zbus::Connection,
    manager: Manager,
    sink: &SharedSink,
    clock: &Arc<dyn Clock>,
    stop: async_channel::Receiver<()>,
    ready: impl FnOnce(),
) -> Result<(), SystemdError> {
    let systemd = SystemdManagerProxy::new(connection).await.map_err(SystemdError::Bus)?;
    // Without the manager's signals a unit that is unloaded without a stop
    // job is never reported as gone. A manager that refuses them cannot be
    // watched, and is tried again later.
    systemd.subscribe().await.map_err(SystemdError::Bus)?;
    // The signals are followed before the units are listed, so that no
    // change falls between the two.
    let jobs = systemd.receive_job_removed().await.map_err(SystemdError::Bus)?;
    let removals = systemd.receive_unit_removed().await.map_err(SystemdError::Bus)?;
    let report = |event| sink.emit(clock.now_us(), event);

    let units = systemd.list_units().await.map_err(SystemdError::Bus)?;
    report(Event::ManagerUp { manager });
    let mut reported = Reported::default();
    for unit in units {
        // A oneshot service that finished is "active" as well and owns no
        // cgroup any more; reading the cgroup sorts that out.
        if unit.3 != "active" || !owns_processes(&unit.0) {
            continue;
        }
        if let Some(event) = appeared(connection, manager, &unit.0, &unit.6).await? {
            let Event::UnitAppeared { cgroup, .. } = &event else {
                unreachable!("a unit that appears is reported as appeared")
            };
            reported.up(&unit.0, cgroup);
            report(event);
        }
    }
    ready();

    let mut jobs = Box::pin(jobs);
    let mut removals = Box::pin(removals);
    let mut stop = Box::pin(stop);

    loop {
        // The three things worth waiting for are polled together, so that
        // whichever comes first is handled first.
        let next = futures_lite::future::poll_fn(|cx| {
            if let Poll::Ready(item) = jobs.as_mut().poll_next(cx) {
                return Poll::Ready(item.map(|signal| Either::Job(signal.into())));
            }
            if let Poll::Ready(item) = removals.as_mut().poll_next(cx) {
                return Poll::Ready(item.map(|signal| Either::Removal(signal.into())));
            }
            // A message and a closed channel both mean stop: closing is
            // what dropping the owner of the watch amounts to.
            if let Poll::Ready(_) = stop.as_mut().poll_next(cx) {
                return Poll::Ready(Some(Either::Stopped));
            }
            Poll::Pending
        })
        .await;
        match next {
            Some(Either::Job(message)) => {
                let (_id, _job, unit, _result): (u32, OwnedObjectPath, String, String) =
                    message.body().deserialize().map_err(SystemdError::Bus)?;
                if !owns_processes(&unit) {
                    continue;
                }
                // What the job was is not told by the signal, and it does not
                // matter: the unit's cgroup does. A job that ended left the
                // unit with a cgroup or without one, and that is what is
                // reported — once, when it differs from what was reported.
                let path = match systemd.get_unit(&unit).await {
                    Ok(path) => Some(path),
                    // A unit that finished at once (a oneshot job, a scope
                    // whose process already exited) is unloaded again
                    // before it can be looked up: it is down.
                    Err(error) if is_unknown_unit(&error) => None,
                    Err(error) => return Err(SystemdError::Bus(error)),
                };
                let now = match path {
                    Some(path) => appeared(connection, manager, &unit, &path).await?,
                    None => None,
                };
                match now {
                    Some(event) => {
                        let Event::UnitAppeared { cgroup, .. } = &event else {
                            unreachable!("a unit that appears is reported as appeared")
                        };
                        if reported.up(&unit, cgroup) {
                            report(event);
                        }
                    }
                    None => {
                        if reported.down(&unit) {
                            report(Event::UnitRemoved { manager, unit });
                        }
                    }
                }
            }
            Some(Either::Removal(message)) => {
                let (unit, _path): (String, OwnedObjectPath) =
                    message.body().deserialize().map_err(SystemdError::Bus)?;
                if owns_processes(&unit) && reported.down(&unit) {
                    report(Event::UnitRemoved { manager, unit });
                }
            }
            Some(Either::Stopped) => return Ok(()),
            // A signal stream that ends means the connection is gone.
            None => {
                return Err(SystemdError::Lost {
                    detail: "the signal stream of the manager ended".to_owned(),
                })
            }
        }
    }
}

/// What the next thing to handle was.
enum Either {
    /// A `JobRemoved` signal.
    Job(zbus::Message),
    /// A `UnitRemoved` signal.
    Removal(zbus::Message),
    /// The watch was asked to stop.
    Stopped,
}

/// Reads the cgroup and the main process of a unit and turns them into the
/// event; `None` when the unit owns no cgroup or is already gone.
///
/// The cgroup is told by the interface of the unit's kind — `Service` or
/// `Scope` — not by the one every kind shares. A scope has no main process:
/// its processes were started by somebody else and moved into it.
async fn appeared(
    connection: &zbus::Connection,
    manager: Manager,
    unit: &str,
    path: &OwnedObjectPath,
) -> Result<Option<Event>, SystemdError> {
    if !unit.ends_with(".service") {
        let proxy = scope(connection, path).await?;
        let cgroup = cgroup_of(proxy.control_group()).await?;
        return Ok(cgroup.filter(|cgroup| !cgroup.is_empty()).map(|cgroup| Event::UnitAppeared {
            manager,
            unit: unit.to_owned(),
            cgroup,
            main_pid: None,
        }));
    }
    let proxy = service(connection, path).await?;
    let cgroup = cgroup_of(proxy.control_group()).await?;
    let main_pid = match proxy.main_pid().await {
        Ok(main_pid) => main_pid,
        Err(error) if is_unknown_unit(&error) => return Ok(None),
        Err(error) => return Err(SystemdError::Bus(error)),
    };
    Ok(cgroup.filter(|cgroup| !cgroup.is_empty()).map(|cgroup| Event::UnitAppeared {
        manager,
        unit: unit.to_owned(),
        cgroup,
        main_pid: (main_pid != 0).then_some(main_pid),
    }))
}

/// The cgroup a property read answers with; `None` when the unit is gone.
async fn cgroup_of(read: impl Future<Output = Result<String, zbus::Error>>) -> Result<Option<String>, SystemdError> {
    match read.await {
        Ok(cgroup) => Ok(Some(cgroup)),
        Err(error) if is_unknown_unit(&error) => Ok(None),
        Err(error) => Err(SystemdError::Bus(error)),
    }
}

/// A service's object, asked freshly every time: a cached property would
/// tell what was true when the cache was filled.
async fn service(connection: &zbus::Connection, path: &OwnedObjectPath) -> Result<SystemdServiceProxy<'static>, SystemdError> {
    SystemdServiceProxy::builder(connection)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .destination("org.freedesktop.systemd1")
        .map_err(SystemdError::Bus)?
        .path(path.clone())
        .map_err(SystemdError::Bus)?
        .build()
        .await
        .map_err(SystemdError::Bus)
}

/// A scope's object, asked freshly every time.
async fn scope(connection: &zbus::Connection, path: &OwnedObjectPath) -> Result<SystemdScopeProxy<'static>, SystemdError> {
    SystemdScopeProxy::builder(connection)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .destination("org.freedesktop.systemd1")
        .map_err(SystemdError::Bus)?
        .path(path.clone())
        .map_err(SystemdError::Bus)?
        .build()
        .await
        .map_err(SystemdError::Bus)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_services_and_scopes_own_processes() {
        for unit in ["docker.service", "app-gnome-x-42.scope", "session-2.scope", "init.scope", "user@1000.service"] {
            assert!(owns_processes(unit), "{unit}");
        }
        for unit in ["user.slice", "app.slice", "multi-user.target", "systemd-journald.socket", "tmp.mount", "systemd-tmpfiles-setup.timer"] {
            assert!(!owns_processes(unit), "{unit}");
        }
    }

    #[test]
    fn only_an_answer_that_names_a_missing_unit_or_manager_means_gone() {
        use zbus::fdo::Error as Fdo;
        let answer = |error: Fdo| zbus::Error::from(error);
        let text = || "x".to_owned();
        for error in [
            answer(Fdo::NameHasNoOwner(text())),
            answer(Fdo::UnknownObject(text())),
            answer(Fdo::UnknownMethod(text())),
            zbus::Error::MethodError(
                "org.freedesktop.systemd1.NoSuchUnit".try_into().expect("an error name"),
                None,
                zbus::Message::method_call("/", "M").expect("a message").build(&()).expect("a message"),
            ),
        ] {
            assert!(is_unknown_unit(&error), "{error}");
        }
        // Anything else is a manager that is there and fails: a refusal, a
        // malformed call, no answer.
        for error in [
            answer(Fdo::AccessDenied(text())),
            answer(Fdo::InvalidArgs(text())),
            answer(Fdo::NoReply(text())),
            answer(Fdo::TimedOut(text())),
        ] {
            assert!(!is_unknown_unit(&error), "{error}");
        }
    }

    /// What a watcher reported, taken as it comes.
    #[derive(Default)]
    struct Collected(std::sync::Mutex<Vec<Event>>);

    impl crate::sink::EventSink for Collected {
        fn emit(&self, _at_us: u64, event: Event) {
            self.0.lock().expect("not poisoned").push(event);
        }
    }

    /// Watches `manager` on `connection` until it has reported its units and
    /// a moment has passed, and returns what it reported. The watcher is
    /// asked to stop once it is ready, so that the watching ends the way
    /// the daemon ends it.
    async fn watch_a_moment(connection: zbus::Connection, manager: Manager) -> (Result<(), SystemdError>, Vec<Event>) {
        let collected = Arc::new(Collected::default());
        let (stop, stopped) = async_channel::bounded::<()>(1);
        let stopper = connection.clone();
        let outcome = watch(
            connection,
            manager,
            collected.clone(),
            Arc::new(crate::clock::MonotonicClock),
            stopped,
            move || {
                stopper
                    .executor()
                    .spawn(
                        async move {
                            async_io::Timer::after(std::time::Duration::from_millis(300)).await;
                            let _ = stop.try_send(());
                        },
                        "test-stop-the-watch",
                    )
                    .detach();
            },
        )
        .await;
        let events = collected.0.lock().expect("not poisoned").clone();
        (outcome, events)
    }

    /// What the units a watcher reported look like: the cgroups are paths,
    /// the units are the kinds that own processes, and a main process is
    /// a process.
    fn check_units(events: &[Event], manager: Manager, under: &str) -> usize {
        assert!(events.contains(&Event::ManagerUp { manager }), "{events:?}");
        let appeared: Vec<&Event> = events.iter().filter(|event| matches!(event, Event::UnitAppeared { .. })).collect();
        assert!(!appeared.is_empty(), "a manager has units that own processes: {events:?}");
        for event in events {
            let Event::UnitAppeared { manager: seen, unit, cgroup, main_pid } = event else {
                continue;
            };
            assert_eq!(*seen, manager);
            assert!(unit.ends_with(".service") || unit.ends_with(".scope"), "{unit}");
            assert!(cgroup.starts_with(under), "{unit}: {cgroup}");
            assert!(main_pid.map_or(true, |pid| pid > 1), "{unit}: {main_pid:?}");
        }
        appeared.len()
    }

    #[test]
    #[ignore = "needs the system bus with a systemd manager (any Linux host)"]
    fn live_the_system_manager_is_watched_and_its_units_reported_with_cgroups() {
        let (outcome, events) = zbus::block_on(async {
            let connection = zbus::Connection::system().await.expect("the system bus");
            watch_a_moment(connection, Manager::System).await
        });
        outcome.expect("the system manager is watched");
        assert!(check_units(&events, Manager::System, "/") > 0);
        // The last event says the manager is gone, because nothing is
        // watched any more.
        assert!(matches!(events.last(), Some(Event::ManagerDown { manager: Manager::System })), "{events:?}");
    }

    #[test]
    #[ignore = "needs a session bus with a user manager and systemd-run (any logged-in desktop user)"]
    fn live_a_unit_that_starts_and_ends_is_reported_once_each_and_the_watch_stays() {
        let uid = unsafe { libc::getuid() };
        let scope = format!("wident-live-{}.scope", std::process::id());
        let (outcome, events) = zbus::block_on(async {
            let connection = zbus::Connection::session().await.expect("the session bus");
            let collected = Arc::new(Collected::default());
            let (stop, stopped) = async_channel::bounded::<()>(1);
            let started = connection.clone();
            let name = scope.clone();
            let outcome = watch(
                connection,
                Manager::User(uid),
                collected.clone(),
                Arc::new(crate::clock::MonotonicClock),
                stopped,
                move || {
                    // Once the manager's units are listed, a scope of our
                    // own starts and ends: a start job and a stop job.
                    std::thread::spawn(move || {
                        let _ = std::process::Command::new("systemd-run")
                            .args(["--user", "--scope", "--quiet", "--unit", name.trim_end_matches(".scope"), "sleep", "1"])
                            .status();
                    });
                    started
                        .executor()
                        .spawn(
                            async move {
                                async_io::Timer::after(std::time::Duration::from_millis(2500)).await;
                                let _ = stop.try_send(());
                            },
                            "test-stop-the-watch",
                        )
                        .detach();
                },
            )
            .await;
            let events = collected.0.lock().expect("not poisoned").clone();
            (outcome, events)
        });
        outcome.expect("the user manager is watched to the end");
        let ups = events.iter().filter(|event| matches!(event, Event::ManagerUp { .. })).count();
        assert_eq!(ups, 1, "the manager is reported up once: the watch is not started over");
        let appeared: Vec<bool> = events.iter().map(|event| matches!(event, Event::UnitAppeared { unit, .. } if *unit == scope)).collect();
        let removed: Vec<bool> = events.iter().map(|event| matches!(event, Event::UnitRemoved { unit, .. } if *unit == scope)).collect();
        assert_eq!(appeared.iter().filter(|seen| **seen).count(), 1, "the scope is reported appeared once: {events:?}");
        assert_eq!(removed.iter().filter(|seen| **seen).count(), 1, "the scope is reported removed once: {events:?}");
        let first = appeared.iter().position(|seen| *seen).expect("appeared");
        let last = removed.iter().position(|seen| *seen).expect("removed");
        assert!(first < last, "it appears before it is removed");
        // Nothing else was reported again for the jobs of the scope.
        let mut counted = std::collections::BTreeMap::new();
        for event in &events {
            if let Event::UnitAppeared { unit, .. } = event {
                *counted.entry(unit.clone()).or_insert(0usize) += 1;
            }
        }
        let twice: Vec<&String> = counted.iter().filter(|(_, times)| **times > 1).map(|(unit, _)| unit).collect();
        assert!(twice.is_empty(), "no unit is reported appeared twice: {twice:?}");
    }

    #[test]
    #[ignore = "needs a session bus with a user manager (any logged-in desktop user)"]
    fn live_the_user_manager_is_watched_and_its_units_reported_with_cgroups() {
        let uid = unsafe { libc::getuid() };
        let (outcome, events) = zbus::block_on(async {
            let connection = zbus::Connection::session().await.expect("the session bus");
            watch_a_moment(connection, Manager::User(uid)).await
        });
        outcome.expect("the user manager is watched");
        let under = format!("/user.slice/user-{uid}.slice/");
        check_units(&events, Manager::User(uid), &under);
    }

    #[test]
    fn errors_say_what_happened() {
        let error = SystemdError::Lost {
            detail: "the signal stream of the manager ended".to_owned(),
        };
        assert_eq!(
            error.to_string(),
            "the systemd manager stopped answering: the signal stream of the manager ended"
        );
        assert!(std::error::Error::source(&error).is_none());
    }
}
