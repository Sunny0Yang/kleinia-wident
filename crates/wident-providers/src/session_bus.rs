// SPDX-License-Identifier: Apache-2.0
//! The D-Bus session bus of a logged-in user, reached from the root service.
//!
//! dbus-broker, which provides the user buses on the target image, accepts a
//! connection to a user's bus only from that user: the broker compares the
//! credentials of the peer with the owner of the bus and resets every other
//! connection while it is still authenticating, root included. No bus policy
//! is involved, so no policy file can change it.
//!
//! The kernel fixes the credentials of a Unix socket's peer when `connect`
//! is called, and they stay fixed when the descriptor is handed to another
//! process. That is what makes the relay work: a child drops to the user's
//! identity, connects, and passes the connected descriptor back with
//! `SCM_RIGHTS`. The daemon then speaks D-Bus on a descriptor the broker
//! has already accepted as the user's, and authenticates as that user (see
//! [`SessionBus::connection`]).
//!
//! # The child stays
//!
//! The broker tells everybody who asks what process and user a connection
//! belongs to, by the credentials it saw at `connect`, and a user's systemd
//! manager asks for every call, to know who is calling. So the process
//! those credentials name has to exist for as long as the connection is
//! used: after handing the descriptor over, the child waits until the
//! daemon closes its end of the pair between them, and only then exits.
//! [`SessionBus`] holds that end, and letting it go is what ends the child.
//!
//! # The child
//!
//! Dropping to another user needs `CAP_SETUID` and `CAP_SETGID`; nothing
//! else is involved. The child is a fork of a multi-threaded process, so
//! between `fork` and the exit it runs nothing but direct system calls: no
//! allocation, no lock, no destructor, no unwinding. The fork copies every
//! descriptor, among them the daemon's own sockets and the pairs of other
//! relays going on at the same time; the first thing the child does is
//! close all of them but its end of its own pair, so that it holds nothing
//! of the daemon and keeps no other relay's child waiting.
//!
//! # Protocol over the socket pair
//!
//! * Success: one tag byte, with the connected descriptor attached.
//! * Failure: five bytes, the failing step followed by the error number as
//!   a little-endian 32-bit integer.

use std::ffi::CString;
use std::fmt;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use zbus::connection::Builder;

/// Step of the relay that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayStep {
    /// Clearing the supplementary groups failed.
    SetGroups,
    /// Dropping the group id failed.
    SetGid,
    /// Dropping the user id failed.
    SetUid,
    /// Creating the socket failed.
    Socket,
    /// Connecting to the bus socket failed.
    Connect,
    /// Passing the descriptor back failed.
    Send,
    /// The child ended without handing over a descriptor or a reason.
    NoReport,
}

impl RelayStep {
    fn code(self) -> u8 {
        match self {
            Self::SetGroups => 1,
            Self::SetGid => 2,
            Self::SetUid => 3,
            Self::Socket => 4,
            Self::Connect => 5,
            Self::Send => 6,
            Self::NoReport => 0,
        }
    }

    fn from_code(code: u8) -> Self {
        match code {
            1 => Self::SetGroups,
            2 => Self::SetGid,
            3 => Self::SetUid,
            4 => Self::Socket,
            5 => Self::Connect,
            6 => Self::Send,
            _ => Self::NoReport,
        }
    }
}

impl fmt::Display for RelayStep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::SetGroups => "clearing the supplementary groups",
            Self::SetGid => "dropping the group id",
            Self::SetUid => "dropping the user id",
            Self::Socket => "creating the socket",
            Self::Connect => "connecting to the bus socket",
            Self::Send => "passing the descriptor back",
            Self::NoReport => "handing over the result",
        };
        f.write_str(text)
    }
}

/// Why a user's session bus could not be reached.
#[derive(Debug)]
pub enum SessionBusError {
    /// A system call of the daemon itself failed.
    Io(io::Error),
    /// The bus socket path cannot be used: it contains a NUL byte or is
    /// longer than a Unix socket address allows.
    BadPath(PathBuf),
    /// The de-privileged child failed; `errno` is the error number it ran
    /// into, zero when the step has none.
    Relay {
        /// The user the bus belongs to.
        uid: u32,
        /// The step that failed.
        step: RelayStep,
        /// The error number of the failed system call.
        errno: i32,
    },
    /// The D-Bus handshake on the relayed socket failed.
    Handshake(zbus::Error),
}

impl fmt::Display for SessionBusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "system call failed: {error}"),
            Self::BadPath(path) => write!(f, "bus socket path is not usable: {}", path.display()),
            Self::Relay { uid, step, errno } => {
                write!(f, "reaching the session bus of user {uid} failed while {step}")?;
                match *errno {
                    0 => Ok(()),
                    errno => write!(f, " ({errno}: {})", io::Error::from_raw_os_error(errno)),
                }
            }
            Self::Handshake(error) => write!(f, "D-Bus handshake on the relayed socket: {error}"),
        }
    }
}

impl std::error::Error for SessionBusError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Handshake(error) => Some(error),
            Self::BadPath(_) | Self::Relay { .. } => None,
        }
    }
}

impl From<io::Error> for SessionBusError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// A connected session bus of one user, and what keeps its credentials
/// alive.
pub struct SessionBus {
    uid: u32,
    stream: UnixStream,
    /// The daemon's end of the pair with the child. While it is open the
    /// child exists, and with it the process the broker's credentials name.
    held: Option<UnixStream>,
    /// The child, to reap once it ended.
    child: libc::pid_t,
}

impl SessionBus {
    /// Path of the session bus socket of a user.
    pub fn socket_path(uid: u32) -> PathBuf {
        PathBuf::from(format!("/run/user/{uid}/bus"))
    }

    /// Connects to the session bus of `uid` through the relay.
    pub fn connect(uid: u32) -> Result<Self, SessionBusError> {
        let (stream, held, child) = connect_as_user(uid, &Self::socket_path(uid))?;
        Ok(Self { uid, stream, held: Some(held), child })
    }

    /// The user the bus belongs to.
    pub fn uid(&self) -> u32 {
        self.uid
    }

    /// Performs the D-Bus handshake on the relayed socket. The connection
    /// authenticates as the user the socket was accepted for, not as root.
    /// It stays usable for as long as this [`SessionBus`] lives, and what
    /// is built on it no longer.
    pub async fn connection(&self) -> Result<zbus::Connection, SessionBusError> {
        let stream = self.stream.try_clone()?;
        Builder::async_io_unix_stream(stream)
            .user_id(self.uid)
            .build()
            .await
            .map_err(SessionBusError::Handshake)
    }

    /// Lets the child end, and reaps it. The connection made before is
    /// not to be used after this: the broker would name a process that no
    /// longer exists to anybody who asks.
    pub fn release(&mut self) {
        self.let_child_end();
    }

    fn let_child_end(&mut self) {
        if self.held.take().is_some() {
            // SAFETY: `child` is our own child, not waited for before; it
            // ends as soon as it sees the pair closed, which just happened.
            unsafe {
                let mut status = 0;
                libc::waitpid(self.child, &mut status, 0);
            }
        }
    }
}

impl Drop for SessionBus {
    fn drop(&mut self) {
        self.let_child_end();
    }
}

/// Connects to the Unix socket at `path` as user `uid`. Returns the
/// connected socket, the daemon's end of the pair with the child — to keep
/// for as long as the socket is used, see [`SessionBus`] — and the child's
/// pid.
///
/// The child is the user for one `connect` call only. Unless the daemon
/// already runs as that user, it switches to group 65534 and user `uid` with
/// no supplementary groups first, so it holds none of the daemon's
/// privileges while it runs.
pub fn connect_as_user(uid: u32, path: &Path) -> Result<(UnixStream, UnixStream, libc::pid_t), SessionBusError> {
    let c_path = CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| SessionBusError::BadPath(path.to_owned()))?;
    let bytes = c_path.as_bytes();
    let mut address = libc::sockaddr_un {
        sun_family: libc::AF_UNIX as libc::sa_family_t,
        sun_path: [0; 108],
    };
    if bytes.is_empty() || bytes.len() >= address.sun_path.len() {
        return Err(SessionBusError::BadPath(path.to_owned()));
    }
    for (slot, byte) in address.sun_path.iter_mut().zip(c_path.as_bytes_with_nul()) {
        *slot = *byte as libc::c_char;
    }

    let (parent, child) = UnixStream::pair()?;
    // SAFETY: `fork` duplicates the process. The child runs `relay`, which
    // makes direct system calls only, reports, waits for the pair to close,
    // and exits with `_exit`. The parent closes its copy of the child's end
    // at once, so that the child alone holds it: when the parent later
    // closes its own end, that is the end of the pair, and the child sees it.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(io::Error::last_os_error().into());
    }
    if pid == 0 {
        // SAFETY: this is the freshly forked child the functions are written
        // for; `address` and the descriptor are alive on both sides of the
        // fork.
        let exit_code = unsafe {
            close_all_but(child.as_raw_fd());
            match relay(child.as_raw_fd(), uid, &address) {
                None => 0,
                Some((step, errno)) => {
                    report_failure(child.as_raw_fd(), step, errno);
                    1
                }
            }
        };
        // SAFETY: `_exit` ends the forked child at once, without running
        // destructors or atexit handlers inherited from the parent.
        unsafe { libc::_exit(exit_code) };
    }
    drop(child);

    let received = receive(&parent).map_err(SessionBusError::from).and_then(|received| match received {
        Received::Descriptor(fd) => Ok(fd),
        Received::Failure { step, errno } => Err(SessionBusError::Relay { uid, step, errno }),
        Received::Nothing => Err(SessionBusError::Relay { uid, step: RelayStep::NoReport, errno: 0 }),
    });
    match received {
        // The child handed the descriptor over and now waits for the pair
        // to close.
        Ok(fd) => {
            // SAFETY: the descriptor arrived through `SCM_RIGHTS` and is
            // owned by this process alone; `OwnedFd` closes it exactly once.
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            Ok((UnixStream::from(fd), parent, pid))
        }
        // Nothing usable came: the child reports and ends by itself, or
        // ended already. Closing our end ends it if it still waits, and it
        // is reaped so that nothing of it is left behind.
        Err(error) => {
            drop(parent);
            let mut status: libc::c_int = 0;
            loop {
                // SAFETY: `pid` is our own child, not waited for before.
                if unsafe { libc::waitpid(pid, &mut status, 0) } >= 0 {
                    break;
                }
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error.into());
                }
            }
            Err(error)
        }
    }
}

/// What came back over the socket pair.
enum Received {
    /// The connected descriptor.
    Descriptor(libc::c_int),
    /// The step that failed and the error number.
    Failure {
        step: RelayStep,
        errno: i32,
    },
    /// The child ended without reporting anything usable.
    Nothing,
}

/// Buffer for one ancillary message carrying one descriptor. It is an array
/// of `c_ulong` so that the `cmsghdr` inside it is aligned as C expects.
type ControlSpace = [libc::c_ulong; 8];

/// Receives the child's result over the socket pair.
fn receive(parent: &UnixStream) -> Result<Received, SessionBusError> {
    let mut data = [0u8; 5];
    let mut iov = libc::iovec {
        iov_base: data.as_mut_ptr().cast(),
        iov_len: data.len(),
    };
    let mut space: ControlSpace = [0; 8];
    let mut message = libc::msghdr {
        msg_name: std::ptr::null_mut(),
        msg_namelen: 0,
        msg_iov: &mut iov,
        msg_iovlen: 1,
        msg_control: space.as_mut_ptr().cast(),
        msg_controllen: std::mem::size_of::<ControlSpace>(),
        msg_flags: 0,
    };
    let count = loop {
        // SAFETY: every pointer refers to a live buffer of the declared
        // size, and a received descriptor is marked close-on-exec.
        let count =
            unsafe { libc::recvmsg(parent.as_raw_fd(), &mut message, libc::MSG_CMSG_CLOEXEC) };
        if count >= 0 {
            break count as usize;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error.into());
        }
    };
    // SAFETY: `message` was filled by the successful `recvmsg` above and its
    // control buffer is `space`.
    let descriptor = unsafe { attached_descriptor(&message) };
    match (count, descriptor) {
        (5, _) => Ok(Received::Failure {
            step: RelayStep::from_code(data[0]),
            errno: i32::from_le_bytes([data[1], data[2], data[3], data[4]]),
        }),
        (1, Some(descriptor)) => Ok(Received::Descriptor(descriptor)),
        _ => Ok(Received::Nothing),
    }
}

/// # Safety
///
/// `message` must be the result of a successful `recvmsg` whose control
/// buffer is still alive.
unsafe fn attached_descriptor(message: *const libc::msghdr) -> Option<libc::c_int> {
    let payload = libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as u32) as usize;
    let control_end = (*message).msg_control.cast::<u8>().add((*message).msg_controllen);
    let mut header = libc::CMSG_FIRSTHDR(message).cast::<u8>();
    // Walk the list of ancillary messages: each one starts where the
    // previous one ends, and the list stops at the end of the buffer.
    while !header.is_null() && header.add(std::mem::size_of::<libc::cmsghdr>()) <= control_end {
        let current = &*(header.cast::<libc::cmsghdr>());
        if current.cmsg_level == libc::SOL_SOCKET
            && current.cmsg_type == libc::SCM_RIGHTS
            && current.cmsg_len == payload
        {
            return Some((libc::CMSG_DATA(current) as *const libc::c_int).read_unaligned());
        }
        header = header.add(current.cmsg_len);
    }
    None
}

/// Closes every descriptor of the calling process but `keep`, in the
/// three ranges below and above it. A kernel without the call keeps them,
/// which costs nothing here: the child uses only `keep` either way.
///
/// # Safety
///
/// Nothing else in the calling process uses descriptors any more. Only for
/// the freshly forked child.
unsafe fn close_all_but(keep: libc::c_int) {
    let keep = keep as libc::c_uint;
    let ranges = [(3u32, keep.saturating_sub(1)), (keep.saturating_add(1), u32::MAX)];
    for (first, last) in ranges {
        if first <= last {
            // SAFETY: `close_range` only closes descriptors and takes plain numbers.
            libc::syscall(libc::SYS_close_range, first as libc::c_uint, last as libc::c_uint, 0 as libc::c_uint);
        }
    }
}

/// The body of the de-privileged child. Returns `None` once the descriptor
/// has been handed over and the daemon closed its end of the pair, or the
/// step that failed together with its error number.
///
/// # Safety
///
/// Must only run in a freshly forked child: it changes the process identity
/// and uses `address`, which the parent owns.
unsafe fn relay(
    pair: libc::c_int,
    uid: u32,
    address: &libc::sockaddr_un,
) -> Option<(RelayStep, i32)> {
    let failed = |step: RelayStep| Some((step, io::Error::last_os_error().raw_os_error().unwrap_or(0)));
    if libc::geteuid() != uid {
        // Raw system calls rather than the C library wrappers: the wrappers
        // of the set-user-id family coordinate with all threads of the
        // process, which a forked child must not do.
        let denied = libc::syscall(
            libc::SYS_setgroups,
            0 as libc::c_long,
            std::ptr::null::<libc::gid_t>(),
        ) != 0;
        if denied {
            return failed(RelayStep::SetGroups);
        }
        let gid = libc::c_long::from(65534_u32);
        if libc::syscall(libc::SYS_setresgid, gid, gid, gid) != 0 {
            return failed(RelayStep::SetGid);
        }
        let uid = libc::c_long::from(uid);
        if libc::syscall(libc::SYS_setresuid, uid, uid, uid) != 0 {
            return failed(RelayStep::SetUid);
        }
    }
    let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
    if fd < 0 {
        return failed(RelayStep::Socket);
    }
    let connected = libc::connect(
        fd,
        (address as *const libc::sockaddr_un).cast::<libc::sockaddr>(),
        std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
    );
    if connected != 0 {
        let failure = failed(RelayStep::Connect);
        libc::close(fd);
        return failure;
    }
    let sent = send_descriptor(pair, fd);
    libc::close(fd);
    if sent {
        hold(pair);
        None
    } else {
        failed(RelayStep::Send)
    }
}

/// Waits until the other end of the pair is closed. The broker names this
/// process as the one behind the connection, and a user's systemd manager
/// asks for it on every call, so it has to be there for as long as the
/// daemon uses what it handed over.
///
/// # Safety
///
/// `pair` must be an open descriptor of the calling process. Only for use
/// in the forked child.
unsafe fn hold(pair: libc::c_int) {
    let mut byte = [0u8; 1];
    loop {
        // SAFETY: `byte` is a live buffer of one byte.
        if libc::read(pair, byte.as_mut_ptr().cast(), byte.len()) >= 0 {
            return;
        }
        if io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            return;
        }
    }
}

/// # Safety
///
/// `pair` and `fd` must be open descriptors of the calling process. Only
/// for use in the forked child.
unsafe fn send_descriptor(pair: libc::c_int, fd: libc::c_int) -> bool {
    let mut tag = [0u8; 1];
    let mut iov = libc::iovec {
        iov_base: tag.as_mut_ptr().cast(),
        iov_len: tag.len(),
    };
    let mut space: ControlSpace = [0; 8];
    let message = libc::msghdr {
        msg_name: std::ptr::null_mut(),
        msg_namelen: 0,
        msg_iov: &mut iov,
        msg_iovlen: 1,
        msg_control: space.as_mut_ptr().cast(),
        msg_controllen: libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as u32) as usize,
        msg_flags: 0,
    };
    let header = libc::CMSG_FIRSTHDR(&message);
    if header.is_null() {
        return false;
    }
    (*header).cmsg_level = libc::SOL_SOCKET;
    (*header).cmsg_type = libc::SCM_RIGHTS;
    (*header).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as u32) as usize;
    (libc::CMSG_DATA(header) as *mut libc::c_int).write_unaligned(fd);
    libc::sendmsg(pair, &message, 0) == 1
}

/// Writes the failure report of the child.
///
/// # Safety
///
/// `pair` must be an open descriptor of the calling process. Only for use in
/// the forked child.
unsafe fn report_failure(pair: libc::c_int, step: RelayStep, errno: i32) {
    let mut report = [0u8; 5];
    report[0] = step.code();
    report[1..].copy_from_slice(&errno.to_le_bytes());
    let mut written = 0usize;
    while written < report.len() {
        let count = libc::write(pair, report.as_ptr().add(written).cast(), report.len() - written);
        if count < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        written += count as usize;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!("wident-session-bus-{}-{tag}.sock", std::process::id()));
            let _ = std::fs::remove_file(&path);
            Self(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn the_descriptor_comes_back_from_the_child_and_is_usable() {
        let scratch = Scratch::new("peer");
        let listener = UnixListener::bind(&scratch.0).expect("listener binds");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("one connection");
            let mut credentials = libc::ucred {
                pid: 0,
                uid: libc::uid_t::MAX,
                gid: libc::gid_t::MAX,
            };
            let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
            // SAFETY: the option is read into a buffer of the size it asks for.
            let code = unsafe {
                libc::getsockopt(
                    stream.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_PEERCRED,
                    (&mut credentials as *mut libc::ucred).cast(),
                    &mut length,
                )
            };
            assert_eq!(code, 0);
            stream.write_all(&[7]).expect("the socket is usable");
            credentials
        });

        // SAFETY: `getuid` and `getgid` only read the process credentials.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        let (mut stream, held, child) = connect_as_user(uid, &scratch.0).expect("relay succeeds");
        let credentials = server.join().expect("server thread");
        let mut byte = [0u8; 1];
        stream.read_exact(&mut byte).expect("the byte arrives");

        assert_eq!(byte, [7]);
        assert_eq!(credentials.uid, uid, "the caller's own user needs no identity change");
        assert_eq!(credentials.gid, gid);
        assert_ne!(
            credentials.pid,
            std::process::id() as libc::pid_t,
            "the connection was made by the child, not by this process"
        );
        // The descriptor does not leak into anything the daemon starts.
        // SAFETY: `F_GETFD` only reads descriptor flags.
        assert_ne!(unsafe { libc::fcntl(stream.as_raw_fd(), libc::F_GETFD) } & libc::FD_CLOEXEC, 0);
        // The process the connection is named by is the child, and it is
        // there for as long as the daemon keeps its end of the pair.
        assert_eq!(credentials.pid, child);
        // SAFETY: signal 0 checks that a process exists and does nothing else.
        assert_eq!(unsafe { libc::kill(child, 0) }, 0, "the child exists while its end is held");
        drop(held);
        let mut status: libc::c_int = 0;
        // SAFETY: `child` is our own child, not waited for before; it ends
        // once the pair is closed.
        let ended = unsafe { libc::waitpid(child, &mut status, 0) };
        assert_eq!(ended, child, "the child ends once the daemon lets its end go");
    }

    #[test]
    fn a_missing_socket_is_reported_with_step_and_error_number() {
        let scratch = Scratch::new("missing");
        // SAFETY: `getuid` only reads the process credentials.
        let uid = unsafe { libc::getuid() };
        let error = connect_as_user(uid, &scratch.0).expect_err("nothing listens");
        match error {
            SessionBusError::Relay { step: RelayStep::Connect, errno, uid: reported } => {
                assert_eq!(reported, uid);
                assert_eq!(errno, libc::ENOENT);
            }
            error => panic!("wrong error: {error}"),
        }
    }

    #[test]
    fn the_relay_itself_needs_the_privilege_to_change_identity() {
        // User 1 is never the caller: the test runs as an ordinary user or
        // as root, never as the daemon user of another account.
        let scratch = Scratch::new("other-user");
        let error = connect_as_user(1, &scratch.0).expect_err("nothing listens there");
        let expected = if unsafe { libc::geteuid() } == 0 {
            // Root may become any user, so the relay gets as far as the socket.
            (RelayStep::Connect, libc::ENOENT)
        } else {
            (RelayStep::SetGroups, libc::EPERM)
        };
        assert!(
            matches!(
                error,
                SessionBusError::Relay { step, errno, uid: 1 } if (step, errno) == expected
            ),
            "wrong error: {error}"
        );
    }

    #[test]
    fn unusable_paths_are_refused_before_anything_is_forked() {
        let with_nul = Path::new("/run/user/1000/bu\0s");
        let too_long = PathBuf::from(format!("/run/user/1000/{}.sock", "x".repeat(120)));
        for path in [with_nul, too_long.as_path(), Path::new("")] {
            assert!(
                matches!(connect_as_user(0, path), Err(SessionBusError::BadPath(_))),
                "{}",
                path.display()
            );
        }
    }

    #[test]
    fn step_codes_round_trip() {
        for step in [
            RelayStep::SetGroups,
            RelayStep::SetGid,
            RelayStep::SetUid,
            RelayStep::Socket,
            RelayStep::Connect,
            RelayStep::Send,
        ] {
            assert_eq!(RelayStep::from_code(step.code()), step);
        }
        assert_eq!(RelayStep::from_code(0), RelayStep::NoReport);
        assert_eq!(RelayStep::from_code(99), RelayStep::NoReport);
        let error = SessionBusError::Relay {
            uid: 1000,
            step: RelayStep::Connect,
            errno: libc::ENOENT,
        };
        assert_eq!(
            error.to_string(),
            "reaching the session bus of user 1000 failed while connecting to the bus socket \
             (2: No such file or directory (os error 2))"
            .replace("             ", "")
        );
    }
}
