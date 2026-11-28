// SPDX-License-Identifier: Apache-2.0
//! Pressure stall information: triggers that wake the daemon only when a
//! cgroup is actually stalled.
//!
//! A trigger is registered by writing `some <stall> <window>` and a NUL
//! byte to a `*.pressure` file opened for reading and writing; the kernel
//! refuses a text that is not NUL-terminated. It then fires, at most
//! once per window, whenever tasks of that cgroup were stalled for at least
//! `<stall>` microseconds within the window. One descriptor carries one
//! trigger: a second registration on it fails with `EBUSY`, and the trigger
//! disappears when the descriptor is closed. Waiting for the descriptor
//! consumes the firing, so nothing is read back.
//!
//! This is the one place where the daemon writes to the system. It tells the
//! kernel to send a notification and changes no state.
//!
//! # The window
//!
//! The daemon does not hold `CAP_SYS_RESOURCE`, and without it the kernel
//! only accepts windows that are a multiple of two seconds, so that the
//! trigger is served by the averaging the kernel does anyway. Windows of any
//! other length would need that capability and a real-time polling thread
//! inside the kernel; neither is worth it.
//!
//! # Where a trigger may be waited for
//!
//! Every trigger is registered directly with the daemon's `epoll` instance,
//! the single descriptor the event loop waits on. Nesting is forbidden: an
//! `epoll` descriptor that holds triggers must not itself be waited on with
//! `poll` or registered with another `epoll`, because both make the kernel
//! poll the triggers, and polling a trigger takes its event.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use wident_model::{Manager, PressureScope};

use crate::poll::{self, Poller};

/// Shortest window a trigger may have, in milliseconds: the only length an
/// unprivileged process may register.
pub const MIN_WINDOW_MS: u64 = 2_000;
/// Longest window a trigger may have, in milliseconds.
pub const MAX_WINDOW_MS: u64 = 10_000;

/// Why a trigger could not be registered.
#[derive(Debug)]
pub enum PsiError {
    /// The pressure file could not be opened or written.
    Io(io::Error),
    /// The pressure file does not exist: the cgroup ended, or the kernel
    /// has no pressure information there.
    Gone(PathBuf),
    /// The kernel refused the trigger text.
    Refused {
        /// The pressure file.
        path: PathBuf,
        /// The text it refused.
        text: String,
    },
    /// The kernel has pressure information switched off.
    Disabled(PathBuf),
    /// The specification is not one the kernel accepts.
    Invalid {
        /// What is wrong with it.
        reason: String,
    },
}

impl fmt::Display for PsiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "pressure file: {error}"),
            Self::Gone(path) => write!(f, "there is no pressure file at {}", path.display()),
            Self::Refused { path, text } => {
                write!(f, "the kernel refused the trigger {text:?} on {}", path.display())
            }
            Self::Disabled(path) => {
                write!(f, "pressure information is switched off ({})", path.display())
            }
            Self::Invalid { reason } => write!(f, "invalid trigger: {reason}"),
        }
    }
}

impl std::error::Error for PsiError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Gone(_) | Self::Refused { .. } | Self::Disabled(_) | Self::Invalid { .. } => {
                None
            }
        }
    }
}

/// When a trigger fires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TriggerSpec {
    window_ms: u64,
    threshold_us: u64,
}

impl TriggerSpec {
    /// A trigger that fires when the stall time within `window_ms` reaches
    /// `threshold_us` microseconds.
    pub fn new(window_ms: u64, threshold_us: u64) -> Result<Self, PsiError> {
        let invalid = |reason: String| Err(PsiError::Invalid { reason });
        if window_ms == 0 || window_ms % MIN_WINDOW_MS != 0 {
            return invalid(format!("the window must be a multiple of {MIN_WINDOW_MS} ms"));
        }
        if window_ms > MAX_WINDOW_MS {
            return invalid(format!("the window must not exceed {MAX_WINDOW_MS} ms"));
        }
        if threshold_us == 0 || threshold_us > window_ms * 1_000 {
            return invalid("the stall time must be between one microsecond and the window".to_owned());
        }
        Ok(Self { window_ms, threshold_us })
    }

    /// The window in milliseconds.
    pub fn window_ms(&self) -> u64 {
        self.window_ms
    }

    /// The stall time in microseconds.
    pub fn threshold_us(&self) -> u64 {
        self.threshold_us
    }

    /// What is written to the pressure file.
    pub fn text(&self) -> String {
        format!("some {} {}", self.threshold_us, self.window_ms * 1_000)
    }
}

/// One registered trigger.
struct Trigger {
    fd: OwnedFd,
}

/// All triggers of the daemon. Each is registered directly with the
/// daemon's [`Poller`]: an `epoll` descriptor holding pressure triggers must
/// never be waited on through `poll` or another `epoll`, because that makes
/// the kernel poll the triggers and polling a trigger takes its event.
pub struct TriggerSet {
    by_scope: BTreeMap<PressureScope, Trigger>,
}

impl TriggerSet {
    /// An empty set.
    pub fn new() -> Self {
        Self {
            by_scope: BTreeMap::new(),
        }
    }

    /// Number of triggers registered.
    pub fn len(&self) -> usize {
        self.by_scope.len()
    }

    /// Whether no trigger is registered.
    pub fn is_empty(&self) -> bool {
        self.by_scope.is_empty()
    }

    /// The scopes that have a trigger, in scope order.
    pub fn scopes(&self) -> impl Iterator<Item = &PressureScope> {
        self.by_scope.keys()
    }

    /// Registers a trigger and starts waiting for it on `poller`. A scope
    /// that already has one keeps it, whatever its specification.
    pub fn arm(
        &mut self,
        poller: &Poller,
        scope: PressureScope,
        path: &Path,
        spec: &TriggerSpec,
    ) -> Result<(), PsiError> {
        if self.by_scope.contains_key(&scope) {
            return Ok(());
        }
        let fd = register(path, &spec.text())?;
        self.insert(poller, scope, fd).map_err(PsiError::Io)
    }

    /// Keeps a registered trigger and starts waiting for it.
    fn insert(&mut self, poller: &Poller, scope: PressureScope, fd: OwnedFd) -> io::Result<()> {
        // The descriptor number is the key the poller reports, so a firing
        // is mapped back without a second table.
        let key = fd.as_raw_fd() as u64;
        poller.add(fd.as_fd(), key, poll::PRIORITY)?;
        self.by_scope.insert(scope, Trigger { fd });
        Ok(())
    }

    /// The scope of the trigger registered under `key`, if that key is one
    /// of this set's triggers.
    pub fn scope_of(&self, key: u64) -> Option<&PressureScope> {
        self.by_scope
            .iter()
            .find(|(_, trigger)| trigger.fd.as_raw_fd() as u64 == key)
            .map(|(scope, _)| scope)
    }

    /// Removes the trigger of a scope; `true` if there was one.
    pub fn disarm(&mut self, poller: &Poller, scope: &PressureScope) -> bool {
        match self.by_scope.remove(scope) {
            None => false,
            Some(trigger) => {
                // Closing the descriptor removes it from the poller as well;
                // the explicit removal only spares the kernel that work.
                let _ = poller.remove(trigger.fd.as_fd());
                true
            }
        }
    }

    /// Removes every trigger of one subject and returns how many there were.
    pub fn disarm_subject(&mut self, poller: &Poller, manager: &Manager, unit: &str) -> usize {
        let scopes: Vec<PressureScope> = self
            .scopes()
            .filter(|scope| {
                matches!(scope, PressureScope::Subject { manager: m, unit: u, .. } if m == manager && u == unit)
            })
            .cloned()
            .collect();
        let count = scopes.len();
        for scope in &scopes {
            self.disarm(poller, scope);
        }
        count
    }
}

/// Registers a trigger text on a pressure file and returns the descriptor
/// the trigger lives on.
fn register(path: &Path, text: &str) -> Result<OwnedFd, PsiError> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => PsiError::Gone(path.to_owned()),
            _ => PsiError::Io(error),
        })?;
    let mut request = Vec::with_capacity(text.len() + 1);
    request.extend_from_slice(text.as_bytes());
    request.push(0);
    let written = file.write(&request).map_err(|error| match error.raw_os_error() {
        Some(libc::EINVAL) => PsiError::Refused {
            path: path.to_owned(),
            text: text.to_owned(),
        },
        Some(libc::EOPNOTSUPP) => PsiError::Disabled(path.to_owned()),
        _ => PsiError::Io(error),
    })?;
    if written != request.len() {
        return Err(PsiError::Refused {
            path: path.to_owned(),
            text: text.to_owned(),
        });
    }
    // SAFETY: `file` was just opened by this process and is not shared.
    Ok(unsafe { OwnedFd::from_raw_fd(file.into_raw_fd()) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::io::FromRawFd;
    use std::time::Duration;

    use wident_model::Resource;

    fn system(resource: Resource) -> PressureScope {
        PressureScope::System { resource }
    }

    fn subject(unit: &str, resource: Resource) -> PressureScope {
        PressureScope::Subject {
            manager: Manager::System,
            unit: unit.to_owned(),
            resource,
        }
    }

    /// A descriptor that stays quiet, standing in for a trigger.
    fn quiet() -> OwnedFd {
        // SAFETY: a new eventfd is owned by this process alone.
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        assert!(fd >= 0);
        // SAFETY: `fd` was just created.
        unsafe { OwnedFd::from_raw_fd(fd) }
    }

    fn wait(poller: &Poller) -> Vec<poll::Event> {
        let mut seen = Vec::new();
        poller.wait(Some(Duration::from_millis(10)), &mut seen).expect("wait");
        seen
    }

    #[test]
    fn specifications_obey_what_an_unprivileged_process_may_register() {
        let spec = TriggerSpec::new(2_000, 20_000).expect("valid");
        assert_eq!(spec.text(), "some 20000 2000000", "the NUL byte is added by the registration");
        assert_eq!((spec.window_ms(), spec.threshold_us()), (2_000, 20_000));
        assert_eq!(
            TriggerSpec::new(10_000, 10_000_000).expect("upper bound").text(),
            "some 10000000 10000000"
        );
        for (window, stall, needle) in [
            (0, 1, "multiple of 2000 ms"),
            (1_000, 1, "multiple of 2000 ms"),
            (3_000, 1, "multiple of 2000 ms"),
            (12_000, 1, "must not exceed 10000 ms"),
            (2_000, 0, "between one microsecond and the window"),
            (2_000, 2_000_001, "between one microsecond and the window"),
        ] {
            match TriggerSpec::new(window, stall) {
                Err(PsiError::Invalid { reason }) => assert!(reason.contains(needle), "{reason}"),
                other => panic!("({window}, {stall}) must be refused: {other:?}"),
            }
        }
        assert!(matches!(TriggerSpec::new(1_000, 1), Err(PsiError::Invalid { .. })));
    }

    #[test]
    fn every_trigger_is_registered_with_the_poller_and_mapped_by_its_descriptor() {
        let poller = Poller::new().expect("epoll");
        let mut set = TriggerSet::new();
        let scopes = [
            system(Resource::Cpu),
            subject("a.service", Resource::Memory),
            PressureScope::Subject {
                manager: Manager::User(1000),
                unit: "b.scope".to_owned(),
                resource: Resource::Io,
            },
        ];
        for scope in &scopes {
            set.insert(&poller, scope.clone(), quiet()).expect("insert");
        }
        assert_eq!(set.len(), 3);
        assert!(set.scopes().eq(scopes.iter()));
        for scope in &scopes {
            let key = set.by_scope[scope].fd.as_raw_fd() as u64;
            assert_eq!(set.scope_of(key), Some(scope));
        }
        assert_eq!(set.scope_of(u64::MAX), None);
        assert!(wait(&poller).is_empty(), "nothing fired");
    }

    #[test]
    fn disarmed_triggers_are_gone_and_no_longer_waited_for() {
        let poller = Poller::new().expect("epoll");
        let mut set = TriggerSet::new();
        let scope = subject("gone.service", Resource::Memory);
        set.insert(&poller, scope.clone(), quiet()).expect("insert");
        let key = set.by_scope[&scope].fd.as_raw_fd() as u64;

        assert!(set.disarm(&poller, &scope));
        assert!(!set.disarm(&poller, &scope), "disarming twice is harmless");
        assert!(set.is_empty());
        assert_eq!(set.scope_of(key), None);
    }

    #[test]
    fn a_subject_loses_all_its_triggers_at_once() {
        let poller = Poller::new().expect("epoll");
        let mut set = TriggerSet::new();
        let scopes = [
            subject("keep.service", Resource::Cpu),
            subject("drop.service", Resource::Cpu),
            subject("drop.service", Resource::Io),
            system(Resource::Cpu),
        ];
        for scope in &scopes {
            set.insert(&poller, scope.clone(), quiet()).expect("insert");
        }
        assert_eq!(set.disarm_subject(&poller, &Manager::System, "drop.service"), 2);
        assert_eq!(set.len(), 2);
        assert_eq!(set.disarm_subject(&poller, &Manager::System, "drop.service"), 0);
        assert_eq!(set.disarm_subject(&poller, &Manager::User(1000), "keep.service"), 0);
        assert!(set.scopes().eq([&scopes[3], &scopes[0]].into_iter()));
    }

    #[test]
    fn a_missing_pressure_file_is_gone_not_an_error_to_retry() {
        let poller = Poller::new().expect("epoll");
        let mut set = TriggerSet::new();
        let spec = TriggerSpec::new(2_000, 1_000).expect("valid");
        let path = Path::new("/proc/pressure/no-such-resource");
        match set.arm(&poller, system(Resource::Cpu), path, &spec) {
            Err(PsiError::Gone(gone)) => assert_eq!(gone, path),
            other => panic!("unexpected: {other:?}"),
        }
        assert!(set.is_empty());
        assert!(wait(&poller).is_empty());
    }

    #[test]
    #[ignore = "needs the pressure information of the running kernel (any desktop host)"]
    fn live_trigger_fires_under_cpu_contention() {
        let poller = Poller::new().expect("epoll");
        let mut set = TriggerSet::new();
        let spec = TriggerSpec::new(2_000, 20_000).expect("valid");
        let scope = system(Resource::Cpu);
        set.arm(&poller, scope.clone(), Path::new("/proc/pressure/cpu"), &spec)
            .expect("the trigger is registered");

        // More busy loops than cores make every runnable task wait for CPU.
        let cores: usize = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) } as usize;
        let mut load = Vec::new();
        for _ in 0..cores * 2 {
            load.push(
                std::process::Command::new("/bin/sh")
                    .args(["-c", "end=$(( $(date +%s) + 40 )); while [ $(date +%s) -lt $end ]; do :; done"])
                    .spawn()
                    .expect("load starts"),
            );
        }

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut fired = Vec::new();
        while std::time::Instant::now() < deadline {
            let mut seen = Vec::new();
            poller.wait(Some(Duration::from_millis(500)), &mut seen).expect("wait");
            fired.extend(
                seen.iter()
                    .filter(|event| event.priority)
                    .filter_map(|event| set.scope_of(event.key).cloned()),
            );
            if !fired.is_empty() {
                break;
            }
        }
        for mut child in load {
            let _ = child.kill();
            let _ = child.wait();
        }
        assert_eq!(fired, [scope], "no firing within 30 s");
    }

    #[test]
    #[ignore = "needs the pressure information of the running kernel (any desktop host)"]
    fn live_a_text_without_the_nul_byte_is_refused() {
        // A raw write, because `register` always appends the byte: the kernel
        // reads the text up to a NUL, so a text without it is not accepted
        // even when the numbers are valid.
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open("/proc/pressure/cpu")
            .expect("the pressure file opens");
        match file.write(b"some 1000 2000000") {
            Err(error) if error.raw_os_error() == Some(libc::EINVAL) => {}
            other => panic!("a text without the NUL byte must be refused with EINVAL: {other:?}"),
        }
    }

    #[test]
    #[ignore = "needs the pressure information of the running kernel (any desktop host)"]
    fn live_one_descriptor_carries_one_trigger() {
        let path = Path::new("/proc/pressure/cpu");
        let spec = TriggerSpec::new(2_000, 1_000).expect("valid");
        let fd = register(path, &spec.text()).expect("the trigger is registered");
        let mut file = std::fs::File::from(fd);
        match file.write(spec.text().as_bytes()) {
            Err(error) if error.raw_os_error() == Some(libc::EBUSY) => {}
            other => panic!("a second registration must fail with EBUSY: {other:?}"),
        }
    }

    #[test]
    #[ignore = "needs the pressure information of the running kernel (any desktop host)"]
    fn live_the_kernel_refuses_a_window_only_a_privileged_process_may_have() {
        match register(Path::new("/proc/pressure/cpu"), "some 1000 1000000\0") {
            Err(PsiError::Refused { .. }) => {}
            other => panic!("unexpected: {other:?}"),
        }
    }
}
