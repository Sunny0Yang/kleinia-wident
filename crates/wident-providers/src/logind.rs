// SPDX-License-Identifier: Apache-2.0
//! Login sessions: which users are logged in.
//!
//! A user's session bus exists only while the user has a session. The daemon
//! follows logind to know when to connect to a user's bus and when to let go
//! of it: it lists the sessions once and then takes every `SessionNew` and
//! `SessionRemoved` signal. Nothing is polled.
//!
//! `SessionNew` names a session but not its user, and the session object
//! has no property for it on every systemd (systemd 259 has none), so the
//! list is read again to find the user. A `SessionRemoved` signal arrives
//! when the session object is already on its way out, so the user of a
//! session is remembered when the session appears and looked up from memory
//! when it disappears.

use std::fmt;
use std::pin::Pin;
use std::task::Poll;

use futures_lite::Stream;
use zbus::zvariant::OwnedObjectPath;

/// One login session as logind lists it: id, user id, user name, seat,
/// object path.
type SessionElement = (String, u32, String, String, OwnedObjectPath);

#[zbus::proxy(
    interface = "org.freedesktop.login1.Manager",
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1",
    gen_blocking = false
)]
pub trait LoginManager {
    /// Every session.
    fn list_sessions(&self) -> zbus::Result<Vec<SessionElement>>;

    #[zbus(signal)]
    fn session_new(&self, session_id: &str, path: OwnedObjectPath) -> zbus::Result<()>;

    #[zbus(signal)]
    fn session_removed(&self, session_id: &str, path: OwnedObjectPath) -> zbus::Result<()>;
}

/// Why logind cannot be followed.
#[derive(Debug)]
pub enum LogindError {
    /// The D-Bus exchange with logind failed.
    Bus(zbus::Error),
    /// logind stopped answering: its signal stream ended.
    Lost,
}

impl fmt::Display for LogindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bus(error) => write!(f, "logind cannot be reached: {error}"),
            Self::Lost => write!(f, "logind stopped answering: its signal stream ended"),
        }
    }
}

impl std::error::Error for LogindError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Bus(error) => Some(error),
            Self::Lost => None,
        }
    }
}

impl From<zbus::Error> for LogindError {
    fn from(error: zbus::Error) -> Self {
        Self::Bus(error)
    }
}

/// One login session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    /// Session id, e.g. `2`.
    pub id: String,
    /// The user the session belongs to.
    pub uid: u32,
}

/// What changed in the list of sessions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionChange {
    /// A session appeared.
    Added(Session),
    /// A session ended.
    Removed {
        /// Id of the session that ended.
        id: String,
    },
}

/// Every session there is right now.
pub async fn list_sessions(connection: &zbus::Connection) -> Result<Vec<Session>, LogindError> {
    let logind = LoginManagerProxy::new(connection).await.map_err(LogindError::Bus)?;
    let sessions = logind.list_sessions().await.map_err(LogindError::Bus)?;
    sessions
        .into_iter()
        .map(|(id, uid, ..)| Ok(Session { id, uid }))
        .collect()
}

/// Waits for the next change to the list of sessions. Nothing is returned
/// until a session appears or ends, or logind stops answering. A session
/// that ended before its user could be looked up is no change.
pub async fn next_change(
    connection: &zbus::Connection,
    mut added: Pin<&mut impl Stream<Item = SessionNew>>,
    mut removed: Pin<&mut impl Stream<Item = SessionRemoved>>,
) -> Result<SessionChange, LogindError> {
    loop {
        let change = futures_lite::future::poll_fn(|cx| {
            // A stream that has no signal now is pending, not ended: it has
            // ended only once it says so, and then it keeps saying so.
            match added.as_mut().poll_next(cx) {
                Poll::Ready(Some(signal)) => return Poll::Ready(Some(Either::Added(signal.into()))),
                Poll::Ready(None) => return Poll::Ready(None),
                Poll::Pending => {}
            }
            match removed.as_mut().poll_next(cx) {
                Poll::Ready(Some(signal)) => return Poll::Ready(Some(Either::Removed(signal.into()))),
                Poll::Ready(None) => return Poll::Ready(None),
                Poll::Pending => {}
            }
            Poll::Pending
        })
        .await;
        let (kind, message) = match change {
            Some(Either::Added(message)) => (Kind::Added, message),
            Some(Either::Removed(message)) => (Kind::Removed, message),
            None => return Err(LogindError::Lost),
        };
        let (id, _path): (String, OwnedObjectPath) = message.body().deserialize().map_err(LogindError::Bus)?;
        match kind {
            Kind::Removed => return Ok(SessionChange::Removed { id }),
            Kind::Added => {
                if let Some(session) = list_sessions(connection).await?.into_iter().find(|session| session.id == id) {
                    return Ok(SessionChange::Added(session));
                }
            }
        }
    }
}

/// The streams of the two signals, from one call so that no change is lost
/// between subscribing to the one and to the other.
pub async fn changes(connection: &zbus::Connection) -> Result<(SessionNewStream, SessionRemovedStream), LogindError> {
    let logind = LoginManagerProxy::new(connection).await.map_err(LogindError::Bus)?;
    let added = logind.receive_session_new().await.map_err(LogindError::Bus)?;
    let removed = logind.receive_session_removed().await.map_err(LogindError::Bus)?;
    Ok((added, removed))
}

enum Either {
    Added(zbus::Message),
    Removed(zbus::Message),
}

enum Kind {
    Added,
    Removed,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_say_what_happened() {
        let error = LogindError::Lost;
        assert_eq!(error.to_string(), "logind stopped answering: its signal stream ended");
        assert!(std::error::Error::source(&error).is_none());
    }

    #[test]
    #[ignore = "needs the system bus with logind (any desktop host)"]
    fn live_sessions_match_what_loginctl_lists() {
        let sessions = zbus::block_on(async {
            let connection = zbus::Connection::system().await.expect("system bus");
            list_sessions(&connection).await
        })
        .expect("sessions are listed");
        let listed = std::process::Command::new("loginctl")
            .args(["list-sessions", "--no-legend"])
            .output()
            .expect("loginctl runs");
        let text = String::from_utf8_lossy(&listed.stdout);
        // logind numbers its sessions in order, so they are compared as numbers.
        let mut expected: Vec<u32> = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| line.split_whitespace().next().unwrap_or_default().parse().expect("a session id"))
            .collect();
        expected.sort_unstable();
        let mut ids: Vec<u32> = sessions.iter().map(|session| session.id.parse().expect("a session id")).collect();
        ids.sort_unstable();
        assert!(!ids.is_empty(), "a desktop session is logged in on this host");
        assert_eq!(ids, expected);
        let mine = unsafe { libc::getuid() };
        assert!(sessions.iter().any(|session| session.uid == mine), "{sessions:?}");
    }

    #[test]
    #[ignore = "needs the system bus with logind (any desktop host)"]
    fn nothing_changed_means_waiting_not_losing() {
        use futures_lite::FutureExt;
        // Shorter than the time in which a desktop opens or closes a
        // session for no reason; nothing is touched here, so a change in
        // this time is somebody else's and makes the test inconclusive
        // rather than wrong.
        const QUIET: std::time::Duration = std::time::Duration::from_millis(500);
        zbus::block_on(async {
            let connection = zbus::Connection::system().await.expect("system bus");
            let (added, removed) = changes(&connection).await.expect("signals are followed");
            let (mut added, mut removed) = (Box::pin(added), Box::pin(removed));
            let quiet = async {
                async_io::Timer::after(QUIET).await;
                None
            };
            let early = async {
                Some(match next_change(&connection, added.as_mut(), removed.as_mut()).await {
                    Ok(change) => format!("a change was reported: {change:?}"),
                    Err(error) => format!("logind was given up: {error}"),
                })
            };
            if let Some(ended) = quiet.or(early).await {
                panic!("the wait ended before {QUIET:?} although nothing changed: {ended}");
            }
        });
    }
}
