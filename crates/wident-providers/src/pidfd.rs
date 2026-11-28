// SPDX-License-Identifier: Apache-2.0
//! Exit notification through pid file descriptors.
//!
//! A pid file descriptor is a handle on one thread group. A [`PidfdWatch`]
//! opens one per watched pid and registers each in a single `epoll`
//! instance, so the daemon's event loop waits on one descriptor,
//! [`PidfdWatch::fd`], for any number of watched thread groups. At most one
//! watch is armed for a pid at any time.
//!
//! A watch reports nothing until it is registered. [`PidfdWatch::watch`]
//! opens and registers in one step; a caller that has to write its own
//! tables between the two, so that a report always finds the process known,
//! takes [`PidfdWatch::open`] and [`PidfdWatch::arm`] apart.
//!
//! # What a report means
//!
//! The pid file descriptor of a thread group becomes readable once the last
//! thread of the group has ended, whether or not the parent has reaped the
//! group by then. It is the kernel's own answer to “is this thread group
//! over”, which no `/proc` file states as plainly: a thread-group leader can
//! be a zombie long before its group is over, and the process-events
//! connector announces the end of every single thread.
//!
//! # No race with a recycled pid
//!
//! While a pid file descriptor is open the kernel keeps the pid number to
//! itself: no new process can get that number. The id that
//! [`PidfdWatch::drain`] reports therefore belongs to the thread group that
//! was opened back then and never to a later process with the same number.
//! The reservation ends when the last descriptor of the pid is closed, which
//! [`PidfdWatch::drain`] and [`PidfdWatch::unwatch`] do as they take the
//! watch out; from then on the number can be handed out again. A report says
//! only that the thread group opened back then has ended; what that thread
//! group was is for the caller to have noted when it asked for the watch.
//!
//! # Taking a watch out
//!
//! A watch that is taken out is first removed from the `epoll` instance;
//! its descriptor is closed after that. The order matters. A closed
//! descriptor stays in an `epoll` instance until the last reference to it is
//! gone, and a process that is being started holds one from its `fork` to
//! its `exec`. Closed first, a readable descriptor would go on being
//! reported until then, and the event loop would turn on nothing.
//!
//! # Permission
//!
//! Opening a pid file descriptor needs none: every user may open one for
//! every thread group of the system, and watching says nothing about any of
//! them beyond when they end.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};

/// How many readable watches one wait returns at most.
const EVENTS_PER_WAIT: usize = 64;

/// Identifies one watched thread group within one [`PidfdWatch`].
///
/// Ids only grow: every watch a [`PidfdWatch`] arms has a larger id than the
/// one before it, and the same [`PidfdWatch`] never hands out an id twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WatchId(u64);

/// Why watching failed, or why the watch could not say what ended.
#[derive(Debug)]
pub enum PidfdError {
    /// The `epoll` instance could not be created.
    CreateEpoll {
        /// What the system reported.
        source: io::Error,
    },
    /// The pid file descriptor could not be opened, although a thread group
    /// exists under that number. Running out of descriptors is reported
    /// here.
    Open {
        /// The pid that was to be watched.
        pid: u32,
        /// What the system reported.
        source: io::Error,
    },
    /// The pid file descriptor could not be registered with the `epoll`
    /// instance. It has been closed again; nothing is watched.
    Register {
        /// The pid that was to be watched.
        pid: u32,
        /// What the system reported.
        source: io::Error,
    },
    /// The pid file descriptor of a watch could not be removed from the
    /// `epoll` instance. The watch is left armed.
    Unregister {
        /// The watch that was to be taken out.
        id: WatchId,
        /// What the system reported.
        source: io::Error,
    },
    /// Waiting on the `epoll` instance failed.
    Wait {
        /// What the system reported.
        source: io::Error,
    },
    /// The `epoll` instance reported a watch that is not armed. A watch is
    /// removed from the instance before it is taken out, and the ids the
    /// instance reports come from this watch alone, so this cannot happen
    /// unless its bookkeeping is broken.
    Unknown {
        /// The id that was reported.
        id: WatchId,
    },
    /// The `epoll` instance reported a watch without saying it is readable.
    /// A pid file descriptor only ever reports readability, so this cannot
    /// happen. The watch is left armed.
    NotReadable {
        /// The id that was reported.
        id: WatchId,
        /// The event bits that were reported.
        events: u32,
    },
    /// The watch to take out is not armed: it was never created by this
    /// watch, or it has already been reported or taken out.
    NotArmed {
        /// The id that was given.
        id: WatchId,
    },
}

impl fmt::Display for PidfdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CreateEpoll { source } => write!(f, "creating the epoll instance: {source}"),
            Self::Open { pid, source } => {
                write!(f, "opening a pid file descriptor of pid {pid}: {source}")
            }
            Self::Register { pid, source } => write!(
                f,
                "registering the pid file descriptor of pid {pid} with the epoll instance: {source}"
            ),
            Self::Unregister { id, source } => write!(
                f,
                "removing the pid file descriptor of watch {id:?} from the epoll instance: {source}"
            ),
            Self::Wait { source } => write!(f, "waiting for ended thread groups: {source}"),
            Self::Unknown { id } => write!(f, "epoll reported watch {id:?}, which is not armed"),
            Self::NotReadable { id, events } => write!(
                f,
                "epoll reported watch {id:?} without readability, event bits {events:#x}"
            ),
            Self::NotArmed { id } => write!(f, "watch {id:?} is not armed"),
        }
    }
}

impl std::error::Error for PidfdError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::CreateEpoll { source }
            | Self::Open { source, .. }
            | Self::Register { source, .. }
            | Self::Unregister { source, .. }
            | Self::Wait { source } => Some(source),
            _ => None,
        }
    }
}

/// A watch that is still armed.
struct Armed {
    /// The watched thread group, so that a pid can be looked up without
    /// opening a descriptor.
    pid: u32,
    pidfd: OwnedFd,
    /// Whether the descriptor is in the `epoll` instance: only then does
    /// the watch report the end of the group.
    registered: bool,
}

/// Watches thread groups for their end with pid file descriptors.
pub struct PidfdWatch {
    epoll: OwnedFd,
    /// The armed watches, by id.
    armed: BTreeMap<WatchId, Armed>,
    /// The watch armed for a pid. A pid is watched at most once at a time.
    by_pid: BTreeMap<u32, WatchId>,
    /// Id of the next watch that gets armed.
    next: u64,
}

impl PidfdWatch {
    /// A watch with nothing armed.
    pub fn new() -> Result<Self, PidfdError> {
        // SAFETY: the call takes a number and only creates a descriptor.
        let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if fd < 0 {
            return Err(PidfdError::CreateEpoll {
                source: io::Error::last_os_error(),
            });
        }
        // SAFETY: `epoll_create1` has just returned this descriptor and
        // nothing else owns it; `fd` is not `-1` here, and `OwnedFd` closes
        // it exactly once.
        Ok(Self {
            epoll: unsafe { OwnedFd::from_raw_fd(fd) },
            armed: BTreeMap::new(),
            by_pid: BTreeMap::new(),
            next: 1,
        })
    }

    /// The `epoll` descriptor to wait for. It is readable while at least one
    /// watched thread group has ended and has not been taken out by
    /// [`PidfdWatch::drain`].
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.epoll.as_fd()
    }

    /// The id of the watch armed for the thread group `pid`, or `None` when
    /// none is. Nothing is opened and nothing changes.
    pub fn is_watched(&self, pid: u32) -> Option<WatchId> {
        self.by_pid.get(&pid).copied()
    }

    /// Watches the thread group `pid`.
    ///
    /// The result is `None` when no thread group exists under that number:
    /// none exists, the number is that of a thread which is not the leader
    /// of its group, or the number cannot be a pid at all. When the pid is
    /// watched already, the result is the id of that watch and nothing is
    /// opened: the pid number cannot have been handed to another thread
    /// group while the first watch holds its descriptor. In every other
    /// failure the result is an error and nothing is watched.
    pub fn watch(&mut self, pid: u32) -> Result<Option<WatchId>, PidfdError> {
        let Some(id) = self.open(pid)? else {
            return Ok(None);
        };
        if let Err(error) = self.arm(id) {
            // Nothing is watched: the descriptor goes, and with it the
            // reservation of the pid.
            let _ = self.unwatch(id);
            return Err(error);
        }
        Ok(Some(id))
    }

    /// Does what [`PidfdWatch::watch`] does up to the descriptor: the pid
    /// file descriptor is opened, the pid number is reserved and the id of
    /// the watch is handed out, and the watch does not report anything until
    /// [`PidfdWatch::arm`] registers it. A caller that notes the process in
    /// its own tables after this and before that is never told of a process
    /// it has not noted.
    ///
    /// The result is `None` when no thread group exists under that number,
    /// as with [`PidfdWatch::watch`].
    pub fn open(&mut self, pid: u32) -> Result<Option<WatchId>, PidfdError> {
        if let Some(id) = self.by_pid.get(&pid) {
            return Ok(Some(*id));
        }
        let pidfd = match open_pidfd(pid) {
            Ok(pidfd) => pidfd,
            Err(error) if no_thread_group(&error) => return Ok(None),
            Err(source) => return Err(PidfdError::Open { pid, source }),
        };
        let id = WatchId(self.next);
        self.next += 1;
        self.by_pid.insert(pid, id);
        self.armed.insert(id, Armed {
            pid,
            pidfd,
            registered: false,
        });
        Ok(Some(id))
    }

    /// Registers a watch opened by [`PidfdWatch::open`] with the `epoll`
    /// instance: from here on the end of its thread group is reported. A
    /// watch registered already is left as it is.
    ///
    /// The id must be one this watch handed out and did not take out since.
    pub fn arm(&mut self, id: WatchId) -> Result<(), PidfdError> {
        let armed = self.armed.get_mut(&id).ok_or(PidfdError::NotArmed { id })?;
        if armed.registered {
            return Ok(());
        }
        let mut interest = libc::epoll_event {
            events: libc::EPOLLIN as u32,
            u64: id.0,
        };
        // SAFETY: `interest` is a fully initialised `epoll_event` that lives
        // for the call, and the call only reads it; the three other
        // arguments are numbers.
        let registered = unsafe {
            libc::epoll_ctl(
                self.epoll.as_raw_fd(),
                libc::EPOLL_CTL_ADD,
                armed.pidfd.as_raw_fd(),
                &mut interest,
            )
        };
        if registered < 0 {
            return Err(PidfdError::Register {
                pid: armed.pid,
                source: io::Error::last_os_error(),
            });
        }
        armed.registered = true;
        Ok(())
    }

    /// The ids of the watched thread groups that have ended, in no
    /// particular order, each one once, without taking any of them out: a
    /// group is reported again by every later call until
    /// [`PidfdWatch::drain`] or [`PidfdWatch::unwatch`] takes its watch out.
    /// That lets the caller pass over a watch it cannot deal with yet and
    /// lose nothing.
    pub fn ready(&mut self) -> Result<Vec<WatchId>, PidfdError> {
        let mut events = [libc::epoll_event {
            events: 0,
            u64: 0,
        }; EVENTS_PER_WAIT];
        loop {
            // SAFETY: `events` is a live array of `events.len()` `epoll_event`
            // values, which is what the count says, and the call only writes
            // into it.
            let ready = unsafe {
                libc::epoll_wait(
                    self.epoll.as_raw_fd(),
                    events.as_mut_ptr(),
                    events.len() as libc::c_int,
                    0,
                )
            };
            if ready < 0 {
                let source = io::Error::last_os_error();
                if source.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(PidfdError::Wait { source });
            }
            // One call, so that a group still armed is not listed twice.
            return events[..ready as usize]
                .iter()
                .map(|event| {
                    let id = WatchId(event.u64);
                    if event.events & libc::EPOLLIN as u32 == 0 {
                        Err(PidfdError::NotReadable { id, events: event.events })
                    } else {
                        Ok(id)
                    }
                })
                .collect();
        }
    }

    /// Takes out every watched thread group that has ended and returns their
    /// ids, in no particular order. Each id is returned exactly once.
    ///
    /// Taking a watch out removes its pid file descriptor from the `epoll`
    /// instance and closes it; see the module documentation for why it is
    /// removed first.
    ///
    /// An error ends the call where it happens. The ids taken out before it
    /// in the same call are not returned, and the watch an error names stays
    /// armed, so that it is reported again by the next call or can be taken
    /// out with [`PidfdWatch::unwatch`]. No such error can happen while the
    /// kernel and this watch behave.
    pub fn drain(&mut self) -> Result<Vec<WatchId>, PidfdError> {
        let mut ended = Vec::new();
        loop {
            let ready = self.ready()?;
            if ready.is_empty() {
                return Ok(ended);
            }
            for id in &ready {
                let pidfd = self.take_out(*id, PidfdError::Unknown { id: *id })?;
                drop(pidfd);
                ended.push(*id);
            }
        }
    }

    /// Takes a watch out before its thread group has ended, registered or
    /// only opened. Its id is not reported afterwards, and the pid number is
    /// no longer reserved.
    ///
    /// The id must be one this watch handed out and did not take out since:
    /// one that [`PidfdWatch::drain`] already returned is not.
    pub fn unwatch(&mut self, id: WatchId) -> Result<(), PidfdError> {
        let pidfd = self.take_out(id, PidfdError::NotArmed { id })?;
        drop(pidfd);
        Ok(())
    }

    /// Takes the watch `id` out of both tables and hands out its descriptor
    /// to be closed. A watch that is not armed gives the error `missing`.
    ///
    /// The descriptor is removed from the `epoll` instance before anything
    /// else happens to it, so that it cannot be reported again, whatever
    /// other process still holds a copy of it.
    fn take_out(&mut self, id: WatchId, missing: PidfdError) -> Result<OwnedFd, PidfdError> {
        let (fd, registered) = match self.armed.get(&id) {
            Some(armed) => (armed.pidfd.as_raw_fd(), armed.registered),
            None => return Err(missing),
        };
        if registered {
            // SAFETY: removing an interest takes no event, so the null pointer
            // is right for it; the three other arguments are numbers.
            let removed = unsafe {
                libc::epoll_ctl(
                    self.epoll.as_raw_fd(),
                    libc::EPOLL_CTL_DEL,
                    fd,
                    std::ptr::null_mut(),
                )
            };
            if removed < 0 {
                return Err(PidfdError::Unregister {
                    id,
                    source: io::Error::last_os_error(),
                });
            }
        }
        let Some(armed) = self.armed.remove(&id) else {
            return Err(missing);
        };
        self.by_pid.remove(&armed.pid);
        Ok(armed.pidfd)
    }
}

/// The flag of `pidfd_open` that makes the descriptor close on exec.
/// Kernels before 6.9 refuse it.
const PIDFD_CLOEXEC: libc::c_uint = 1;

/// Opens the pid file descriptor of the thread group `pid`, close on exec.
///
/// The libc crate has no wrapper for this call, so it is made through the
/// generic entry with the system's number for it. The descriptor is close
/// on exec, so that nothing the daemon starts — `rpm`, once in a while —
/// inherits a handle on every process the daemon tracks. Only the thread
/// that opens these starts a process, so marking the flag by hand on a
/// kernel that refuses it has no window in which a child could inherit the
/// descriptor.
pub(crate) fn open_pidfd(pid: u32) -> io::Result<OwnedFd> {
    // SAFETY: the number is that of `pidfd_open`, which takes a pid and a
    // flags word and nothing else; the two arguments are exactly those.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, PIDFD_CLOEXEC) };
    let refused = fd < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL);
    let fd = if refused {
        // SAFETY: as above, with the flags word every kernel takes.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0 as libc::c_uint) };
        if fd >= 0 {
            // SAFETY: `fcntl` with `F_SETFD` only sets a flag of this one
            // descriptor, which the call above just created.
            unsafe {
                libc::fcntl(fd as libc::c_int, libc::F_SETFD, libc::FD_CLOEXEC);
            }
        }
        fd
    } else {
        fd
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call has just returned a new descriptor and nothing else
    // owns it; `fd` is not negative here, and `OwnedFd` closes it once.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

/// Whether a failed `pidfd_open` means that no thread group exists under the
/// number:
///
/// * `ESRCH`: no task has that number;
/// * `ENOENT`: the number is that of a thread which is not the leader of its
///   group;
/// * `EINVAL`: the number cannot be a pid, being zero or beyond what a pid
///   can be.
///
/// The flags are always zero, so `EINVAL` cannot come from them.
pub(crate) fn no_thread_group(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ESRCH) | Some(libc::ENOENT) | Some(libc::EINVAL)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::{Read, Write};
    use std::process::{Child, Command, Stdio};
    use std::sync::{Arc, Barrier, mpsc};
    use std::time::{Duration, Instant};

    /// Environment variable that makes the test binary run the descriptor
    /// exhaustion in the process it is set in. The value names the process
    /// that set it, so it can only ever be meant for the child it was set
    /// for.
    const EXHAUST_MARKER: &str = "WIDENT_TEST_PIDFD_EXHAUST_DESCRIPTORS";

    /// A `sleep` process this test may end whenever it likes.
    struct Sleeper(Child);

    impl Sleeper {
        fn spawn() -> Self {
            let child = Command::new("sleep")
                .arg("30")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("sleep can be started");
            Self(child)
        }

        fn pid(&self) -> u32 {
            self.0.id()
        }

        /// Ends the process and waits until it is reaped, so that the kernel
        /// has ended its thread group.
        fn end(&mut self) {
            self.0.kill().expect("sleep can be killed");
            self.0.wait().expect("sleep can be waited for");
        }
    }

    impl Drop for Sleeper {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// A child of this process that was forked and never runs a program.
    /// From its `fork` until it is released it holds a copy of every
    /// descriptor this process had at that moment, which is what a process
    /// that is being started does until its `exec`.
    struct ForkedHolder {
        /// The child writes one byte to it once it exists.
        ready: File,
        /// Writing one byte to it lets the child go.
        release: File,
        /// The child, until it has been waited for.
        pid: Option<libc::pid_t>,
    }

    impl ForkedHolder {
        fn spawn() -> Self {
            let mut ready = [0; 2];
            let mut release = [0; 2];
            // SAFETY: each call writes two descriptors into an array that
            // holds two.
            assert_eq!(
                unsafe { libc::pipe2(ready.as_mut_ptr(), libc::O_CLOEXEC) },
                0
            );
            assert_eq!(
                unsafe { libc::pipe2(release.as_mut_ptr(), libc::O_CLOEXEC) },
                0
            );

            // SAFETY: the child runs nothing after the fork but `write`,
            // `poll` and `_exit`, which a forked process of a program with
            // several threads may call, and it leaves with `_exit`, so that
            // nothing of this process is torn down a second time.
            let pid = unsafe { libc::fork() };
            if pid == 0 {
                let byte = b"x";
                // SAFETY: the byte lives in memory for the call, and the
                // descriptor is the writing end of the pipe.
                unsafe { libc::write(ready[1], byte.as_ptr().cast(), 1) };
                let mut waiting = libc::pollfd {
                    fd: release[0],
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: `waiting` is one `pollfd` that lives for the call,
                // as the count says. After ten seconds the child leaves by
                // itself, whatever became of this process.
                unsafe { libc::poll(&mut waiting, 1, 10_000) };
                // SAFETY: the call ends the child at once, which is its
                // purpose here.
                unsafe { libc::_exit(0) };
            }
            assert!(pid > 0, "forking the holder gave pid {pid}");

            // SAFETY: each descriptor was just returned by `pipe2` and
            // nothing else owns it; `OwnedFd` and `File` close each once.
            let unused_ends = unsafe {
                (
                    OwnedFd::from_raw_fd(ready[1]),
                    OwnedFd::from_raw_fd(release[0]),
                )
            };
            drop(unused_ends);
            let (ready, release) = unsafe {
                (
                    File::from_raw_fd(ready[0]),
                    File::from_raw_fd(release[1]),
                )
            };
            Self {
                ready,
                release,
                pid: Some(pid),
            }
        }

        /// Waits until the child exists and holds its copies.
        fn wait_until_holding(&mut self) {
            let mut byte = [0u8; 1];
            self.ready.read_exact(&mut byte).expect("the child says it exists");
        }

        /// Lets the child go and waits for it.
        fn release(mut self) {
            self.let_go();
            self.reap();
        }

        fn let_go(&mut self) {
            let _ = self.release.write_all(b"go");
        }

        /// Ends the child if it still exists and waits for it, once.
        fn reap(&mut self) {
            let Some(pid) = self.pid.take() else {
                return;
            };
            // SAFETY: the calls take the pid of a child of this process and
            // only write into a status word.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                let mut status = 0;
                libc::waitpid(pid, &mut status, 0);
            }
        }
    }

    impl Drop for ForkedHolder {
        fn drop(&mut self) {
            self.let_go();
            self.reap();
        }
    }

    /// Whether the `epoll` descriptor of the watch is readable now.
    fn readable(watch: &PidfdWatch) -> bool {
        let mut waiting = libc::pollfd {
            fd: watch.fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `waiting` is one `pollfd` that lives for the call, as the
        // count says, and the call only writes into it.
        unsafe { libc::poll(&mut waiting, 1, 0) > 0 }
    }

    /// Calls `drain` until it returns something, for at most five seconds.
    fn drain_eventually(watch: &mut PidfdWatch) -> Vec<WatchId> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let ended = watch.drain().expect("draining works");
            if !ended.is_empty() || Instant::now() >= deadline {
                return ended;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn errno_of(error: &PidfdError) -> Option<i32> {
        std::error::Error::source(error)
            .and_then(|source| source.downcast_ref::<io::Error>())
            .and_then(io::Error::raw_os_error)
    }

    #[test]
    fn a_running_thread_group_is_not_reported() {
        let sleeper = Sleeper::spawn();
        let mut watch = PidfdWatch::new().expect("epoll instance");
        assert!(
            watch
                .watch(sleeper.pid())
                .expect("the process exists")
                .is_some()
        );
        assert!(watch.drain().expect("draining works").is_empty());
        assert!(!readable(&watch));
    }

    #[test]
    fn an_ended_thread_group_is_reported_exactly_once() {
        let mut sleeper = Sleeper::spawn();
        let mut watch = PidfdWatch::new().expect("epoll instance");
        let id = watch
            .watch(sleeper.pid())
            .expect("the process exists")
            .expect("the process exists");
        assert!(watch.drain().expect("draining works").is_empty());

        sleeper.end();
        assert_eq!(drain_eventually(&mut watch), vec![id]);
        assert!(watch.drain().expect("draining works").is_empty());
        assert!(watch.drain().expect("draining works").is_empty());
        assert!(!readable(&watch), "nothing is left to wait for");
    }

    #[test]
    fn an_ended_thread_group_that_was_not_reaped_is_reported() {
        // The process ends by itself and stays a zombie, because nothing
        // waits for it before the watch reports it.
        let mut child = Command::new("sleep")
            .arg("0.1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("sleep can be started");
        let stat = format!("/proc/{}/stat", child.id());
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let is_zombie = std::fs::read(&stat).ok().is_some_and(|text| {
                text.iter()
                    .rposition(|&byte| byte == b')')
                    .is_some_and(|close| text.get(close + 2) == Some(&b'Z'))
            });
            if is_zombie || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }

        let mut watch = PidfdWatch::new().expect("epoll instance");
        let id = watch
            .watch(child.id())
            .expect("the zombie still has its pid")
            .expect("the zombie still has its pid");
        assert_eq!(watch.drain().expect("draining works"), vec![id]);
        child.wait().expect("the zombie can be reaped");
    }

    #[test]
    fn an_opened_watch_reports_nothing_until_it_is_registered() {
        // The process ends by itself and stays a zombie, because nothing
        // waits for it before the watch reports it.
        let mut child = Command::new("sleep")
            .arg("0.1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("sleep can be started");
        let stat = format!("/proc/{}/stat", child.id());
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let is_zombie = std::fs::read(&stat).ok().is_some_and(|text| {
                text.iter()
                    .rposition(|&byte| byte == b')')
                    .is_some_and(|close| text.get(close + 2) == Some(&b'Z'))
            });
            if is_zombie || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }

        let mut watch = PidfdWatch::new().expect("epoll instance");
        let id = watch
            .open(child.id())
            .expect("the zombie still has its pid")
            .expect("the zombie still has its pid");
        // Opened, the descriptor is there and the pid is reserved; the end
        // is not reported yet.
        assert_eq!(watch.is_watched(child.id()), Some(id));
        assert!(watch.ready().expect("looking works").is_empty());
        assert!(matches!(watch.open(child.id()), Ok(Some(again)) if again == id));
        watch.arm(id).expect("the watch was handed out");
        watch.arm(id).expect("registering twice is allowed");
        assert_eq!(watch.ready().expect("looking works"), vec![id]);
        watch.unwatch(id).expect("it is armed");
        assert!(watch.ready().expect("looking works").is_empty());
        assert!(watch.arm(id).is_err(), "a watch taken out cannot be registered");
        child.wait().expect("the zombie can be reaped");
    }

    #[test]
    fn a_watch_that_stays_armed_is_reported_again_until_it_is_taken_out() {
        // The process ends by itself and stays a zombie, because nothing
        // waits for it before the watch reports it.
        let mut child = Command::new("sleep")
            .arg("0.1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("sleep can be started");
        let stat = format!("/proc/{}/stat", child.id());
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let is_zombie = std::fs::read(&stat).ok().is_some_and(|text| {
                text.iter()
                    .rposition(|&byte| byte == b')')
                    .is_some_and(|close| text.get(close + 2) == Some(&b'Z'))
            });
            if is_zombie || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }

        let mut watch = PidfdWatch::new().expect("epoll instance");
        let id = watch
            .watch(child.id())
            .expect("the zombie still has its pid")
            .expect("the zombie still has its pid");
        // Looked at twice and taken out by neither: the end is not lost.
        assert_eq!(watch.ready().expect("looking works"), vec![id]);
        assert_eq!(watch.ready().expect("looking works"), vec![id]);
        assert_eq!(watch.is_watched(child.id()), Some(id), "it stays armed");
        watch.unwatch(id).expect("it is armed");
        assert!(watch.ready().expect("looking works").is_empty());
        assert_eq!(watch.is_watched(child.id()), None);
        child.wait().expect("the zombie can be reaped");
    }

    #[test]
    fn a_taken_out_watch_is_not_reported_while_a_forked_process_holds_its_descriptor() {
        let mut sleeper = Sleeper::spawn();
        let mut watch = PidfdWatch::new().expect("epoll instance");
        let id = watch
            .watch(sleeper.pid())
            .expect("the process exists")
            .expect("the process exists");
        // From its fork on, the child holds a copy of the descriptor of the
        // watch, so closing it here does not make it go away.
        let mut holder = ForkedHolder::spawn();
        holder.wait_until_holding();

        sleeper.end();
        assert_eq!(drain_eventually(&mut watch), vec![id]);
        assert_eq!(watch.is_watched(sleeper.pid()), None);

        assert!(
            watch.drain().expect("draining works").is_empty(),
            "a watch that was taken out is not reported again"
        );
        assert!(
            !readable(&watch),
            "and nothing is left for the event loop to turn on"
        );
        holder.release();
    }

    #[test]
    fn a_watch_that_was_taken_out_reports_nothing() {
        let mut sleeper = Sleeper::spawn();
        let mut watch = PidfdWatch::new().expect("epoll instance");
        let id = watch
            .watch(sleeper.pid())
            .expect("the process exists")
            .expect("the process exists");
        watch.unwatch(id).expect("the watch is armed");
        assert_eq!(watch.is_watched(sleeper.pid()), None);

        sleeper.end();
        std::thread::sleep(Duration::from_millis(50));
        assert!(watch.drain().expect("draining works").is_empty());
        assert!(
            matches!(watch.unwatch(id), Err(PidfdError::NotArmed { id: got }) if got == id),
            "a watch cannot be taken out twice"
        );
    }

    #[test]
    fn every_ended_thread_group_of_one_drain_is_reported() {
        let mut sleepers = [Sleeper::spawn(), Sleeper::spawn(), Sleeper::spawn()];
        let mut watch = PidfdWatch::new().expect("epoll instance");
        let ids: Vec<WatchId> = sleepers
            .iter()
            .map(|sleeper| {
                watch
                    .watch(sleeper.pid())
                    .expect("the process exists")
                    .expect("the process exists")
            })
            .collect();
        assert!(
            ids.windows(2).all(|pair| pair[0] < pair[1]),
            "ids grow: {ids:?}"
        );
        for (sleeper, id) in sleepers.iter().zip(ids.iter().copied()) {
            assert_eq!(watch.is_watched(sleeper.pid()), Some(id));
        }

        sleepers[2].end();
        sleepers[0].end();
        let mut ended = drain_eventually(&mut watch);
        ended.sort_unstable();
        assert_eq!(ended, [ids[0], ids[2]]);
        assert_eq!(watch.is_watched(sleepers[2].pid()), None);
        assert_eq!(watch.is_watched(sleepers[0].pid()), None);
        assert_eq!(watch.is_watched(sleepers[1].pid()), Some(ids[1]));

        sleepers[1].end();
        assert_eq!(drain_eventually(&mut watch), vec![ids[1]]);
    }

    #[test]
    fn a_pid_that_is_already_watched_keeps_its_one_watch() {
        let mut sleeper = Sleeper::spawn();
        let mut watch = PidfdWatch::new().expect("epoll instance");
        let first = watch
            .watch(sleeper.pid())
            .expect("the process exists")
            .expect("the process exists");
        for _ in 0..2 {
            assert!(
                matches!(watch.watch(sleeper.pid()), Ok(Some(got)) if got == first),
                "the watch that is already armed is handed back"
            );
            assert_eq!(watch.is_watched(sleeper.pid()), Some(first));
        }

        sleeper.end();
        // A second watch would be a second report.
        assert_eq!(
            drain_eventually(&mut watch),
            vec![first],
            "the one watch is reported once"
        );
        assert_eq!(watch.is_watched(sleeper.pid()), None);
    }

    #[test]
    fn asking_whether_a_pid_is_watched_changes_nothing() {
        let sleeper = Sleeper::spawn();
        let mut watch = PidfdWatch::new().expect("epoll instance");
        assert_eq!(watch.is_watched(sleeper.pid()), None);
        assert_eq!(watch.is_watched(std::process::id()), None);
        assert_eq!(watch.is_watched(0), None);

        let id = watch.watch(sleeper.pid()).expect("the process exists");
        assert_eq!(watch.is_watched(sleeper.pid()), id);
        assert_eq!(watch.is_watched(std::process::id()), None);
        assert!(!readable(&watch));
    }

    #[test]
    fn numbers_that_are_no_thread_group_have_no_watch() {
        let mut watch = PidfdWatch::new().expect("epoll instance");
        // Zero and the largest number cannot be a pid; the largest positive
        // one is far beyond the largest pid the kernel hands out, which is
        // below two to the twenty-second.
        for pid in [0, u32::MAX, i32::MAX as u32] {
            assert!(matches!(watch.watch(pid), Ok(None)), "pid {pid}");
            assert_eq!(watch.is_watched(pid), None, "pid {pid}");
        }
    }

    #[test]
    fn a_thread_that_is_no_leader_has_no_watch() {
        let (sender, receiver) = mpsc::channel();
        let gate = Arc::new(Barrier::new(2));
        let workers_gate = Arc::clone(&gate);
        let worker = std::thread::spawn(move || {
            sender.send(thread_id()).expect("the test listens");
            workers_gate.wait();
        });
        let tid = receiver.recv().expect("the thread reports its id");

        let mut watch = PidfdWatch::new().expect("epoll instance");
        assert!(matches!(watch.watch(tid), Ok(None)));
        assert!(
            watch
                .watch(std::process::id())
                .expect("this process exists")
                .is_some()
        );

        gate.wait();
        worker.join().expect("the thread ends");
    }

    #[test]
    fn an_id_that_was_never_handed_out_cannot_be_taken_out() {
        let mut watch = PidfdWatch::new().expect("epoll instance");
        let error = watch.unwatch(WatchId(1)).expect_err("nothing was watched");
        assert!(
            matches!(error, PidfdError::NotArmed { id: WatchId(1) }),
            "{error}"
        );
        assert!(error.to_string().contains("is not armed"), "{error}");
    }

    #[test]
    fn error_messages_name_the_watch_the_pid_and_the_system_error() {
        let error = PidfdError::Open {
            pid: 4242,
            source: io::Error::from_raw_os_error(libc::EMFILE),
        };
        assert_eq!(
            error.to_string(),
            "opening a pid file descriptor of pid 4242: Too many open files (os error 24)"
        );
        assert_eq!(errno_of(&error), Some(libc::EMFILE));
        let error = PidfdError::NotReadable {
            id: WatchId(7),
            events: 8,
        };
        assert!(error.to_string().contains("WatchId(7)"), "{error}");
        assert!(error.to_string().contains("0x8"), "{error}");
        let error = PidfdError::Unknown { id: WatchId(9) };
        assert_eq!(
            error.to_string(),
            "epoll reported watch WatchId(9), which is not armed"
        );
        let error = PidfdError::Unregister {
            id: WatchId(3),
            source: io::Error::from_raw_os_error(libc::ENOENT),
        };
        assert!(
            error
                .to_string()
                .contains("removing the pid file descriptor of watch WatchId(3)"),
            "{error}"
        );
    }

    /// The id of the calling thread, as the kernel numbers it.
    fn thread_id() -> u32 {
        // SAFETY: the call takes nothing and only returns a number.
        unsafe { libc::gettid() as u32 }
    }

    /// The pid of the parent of this process.
    fn parent_pid() -> u32 {
        // SAFETY: the call takes nothing and only returns a number.
        unsafe { libc::getppid() as u32 }
    }

    /// Runs in a process of its own, because it lowers the descriptor limit
    /// of the process it runs in: watches fail with an error once the limit
    /// is reached, and an `epoll` instance cannot be created either.
    fn exhaust_descriptors() {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `limit` is an `rlimit` that lives for the call, and the
        // call only writes into it.
        let read = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) };
        assert_eq!(read, 0);

        // The smallest limit that still hands out five descriptor numbers:
        // one for the `epoll` instance and four for pid file descriptors.
        // The numbers in use are read first; the descriptor of the listing
        // itself is one more that becomes free right after.
        let used: Vec<u32> = std::fs::read_dir("/proc/self/fd")
            .map(|entries| {
                entries
                    .filter_map(|entry| entry.ok())
                    .filter_map(|entry| entry.file_name().into_string().ok())
                    .filter_map(|name| name.parse().ok())
                    .collect()
            })
            .unwrap_or_default();
        let mut new_limit = 0u32;
        let mut free = 0usize;
        while free < 5 {
            if !used.contains(&new_limit) {
                free += 1;
            }
            new_limit += 1;
        }
        limit.rlim_cur = new_limit as libc::rlim_t;
        assert!(limit.rlim_cur <= limit.rlim_max);

        // More processes to watch than descriptors for them.
        let mut sleepers: Vec<Sleeper> = (0..8).map(|_| Sleeper::spawn()).collect();
        // SAFETY: `limit` is by now fully initialised, and the call only
        // reads it.
        let set = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) };
        assert_eq!(set, 0);

        let mut watch = PidfdWatch::new().expect("the epoll descriptor fits");
        let mut watches: Vec<(u32, WatchId)> = Vec::new();
        let mut failure = None;
        for sleeper in &sleepers {
            match watch.watch(sleeper.pid()) {
                Ok(Some(id)) => watches.push((sleeper.pid(), id)),
                Ok(None) => panic!("the watched process exists"),
                Err(error) => {
                    failure = Some((sleeper.pid(), error));
                    break;
                }
            }
        }
        let (refused, error) = failure.expect("the descriptors run out before the processes do");
        assert!(
            matches!(error, PidfdError::Open { pid, .. } if pid == refused),
            "{error}"
        );
        assert_eq!(errno_of(&error), Some(libc::EMFILE), "{error}");
        assert!(
            error.to_string().contains("Too many open files"),
            "{error}"
        );
        assert!(
            (2..=5).contains(&watches.len()),
            "a few watches fit before the limit: {}",
            watches.len()
        );
        assert!(watch.drain().expect("draining works").is_empty());
        for (pid, id) in &watches {
            assert_eq!(watch.is_watched(*pid), Some(*id));
        }

        // Taking a watch out frees one descriptor, which the next watch takes.
        let (freed, freed_id) = watches[0];
        watch.unwatch(freed_id).expect("the first watch is armed");
        assert_eq!(watch.is_watched(freed), None);
        let again = watch
            .watch(refused)
            .expect("the process exists")
            .expect("the process exists");
        assert!(again > watches[watches.len() - 1].1, "ids keep growing");

        // With every descriptor in use, an epoll instance is out of reach.
        let Err(error) = PidfdWatch::new() else {
            panic!("no descriptor is left for an epoll instance");
        };
        assert!(
            matches!(error, PidfdError::CreateEpoll { .. }),
            "{error}"
        );
        assert_eq!(errno_of(&error), Some(libc::EMFILE), "{error}");

        // The watch that exists keeps working and reports every thread group
        // that is still armed.
        assert!(watch.drain().expect("draining works").is_empty());
        for sleeper in &mut sleepers {
            sleeper.end();
        }
        let mut ended = drain_eventually(&mut watch);
        ended.sort_unstable();
        let mut armed: Vec<WatchId> = watches[1..].iter().map(|(_, id)| *id).collect();
        armed.push(again);
        armed.sort_unstable();
        assert_eq!(ended, armed);
    }

    #[test]
    fn running_out_of_descriptors_is_an_error() {
        let meant_for = format!("child of {}", parent_pid());
        if std::env::var(EXHAUST_MARKER).ok().as_deref() == Some(meant_for.as_str()) {
            exhaust_descriptors();
            return;
        }

        let status = Command::new(std::env::current_exe().expect("the test binary has a path"))
            .args([
                "--exact",
                "pidfd::tests::running_out_of_descriptors_is_an_error",
                "--nocapture",
            ])
            .env(EXHAUST_MARKER, format!("child of {}", std::process::id()))
            .status()
            .expect("the test binary runs again");
        assert!(
            status.success(),
            "the child that ran out of descriptors failed"
        );
    }
}
