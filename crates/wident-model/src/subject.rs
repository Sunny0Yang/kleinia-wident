// SPDX-License-Identifier: Apache-2.0
//! Subject addressing: which systemd manager owns a unit, and how a subject
//! is named on the wire.
//!
//! A unit name is only unique within its manager. The system manager and the
//! manager of every logged-in user each have their own `foo.service`. The
//! wire identifier of a subject therefore carries the manager:
//!
//! * system manager: the unit name unchanged, e.g. `docker.service`;
//! * user manager: `user-<uid>/<unit name>`, e.g.
//!   `user-1000/app-gnome-org.gnome.Nautilus-4242.scope`.
//!
//! The split is unambiguous because `/` is the one character a unit name can
//! never contain: systemd's unit name alphabet is ASCII letters, digits, `:`,
//! `-`, `_`, `.` and `\`, and a slash is written as the escape `\x2f`. The
//! colon, by contrast, does occur (`dbus-:1.2-org.example.Service@0.service`).

use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The systemd manager that owns a unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Manager {
    /// PID 1's manager, reached on the system bus.
    System,
    /// The manager of a logged-in user, reached on that user's session bus.
    User(u32),
}

impl Manager {
    /// Wire spelling: `system` or `user@<uid>`.
    pub fn as_str(&self) -> String {
        match self {
            Self::System => "system".to_owned(),
            Self::User(uid) => format!("user@{uid}"),
        }
    }

    /// Parses the wire spelling produced by [`Manager::as_str`].
    pub fn parse(text: &str) -> Option<Self> {
        if text == "system" {
            return Some(Self::System);
        }
        text.strip_prefix("user@")
            .and_then(|rest| rest.parse::<u32>().ok())
            .map(Self::User)
    }

    /// The subject identifier of a unit owned by this manager.
    pub fn subject_id(&self, unit: &str) -> String {
        match self {
            Self::System => unit.to_owned(),
            Self::User(uid) => format!("user-{uid}/{unit}"),
        }
    }

    /// Splits a subject identifier into its manager and unit name. `None`
    /// when the identifier is not of either documented form.
    pub fn split_subject_id(id: &str) -> Option<(Self, String)> {
        match id.split_once('/') {
            None if !id.is_empty() => Some((Self::System, id.to_owned())),
            Some((head, unit)) if !unit.is_empty() => {
                let uid = head.strip_prefix("user-")?.parse::<u32>().ok()?;
                Some((Self::User(uid), unit.to_owned()))
            }
            _ => None,
        }
    }

    /// `/run/user/<uid>` of a user manager; not meaningful for the system
    /// manager, which yields `None`.
    pub fn runtime_dir(&self) -> Option<PathBuf> {
        match self {
            Self::System => None,
            Self::User(uid) => Some(PathBuf::from(format!("/run/user/{uid}"))),
        }
    }
}

impl fmt::Display for Manager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.as_str())
    }
}

impl Serialize for Manager {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.as_str())
    }
}

impl<'de> Deserialize<'de> for Manager {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "unknown manager {text:?}: expected \"system\" or \"user@<uid>\""
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_spelling_round_trips() {
        for manager in [Manager::System, Manager::User(0), Manager::User(1000)] {
            assert_eq!(Manager::parse(&manager.as_str()), Some(manager));
        }
        assert_eq!(Manager::User(1000).as_str(), "user@1000");
    }

    #[test]
    fn foreign_manager_spellings_are_rejected() {
        for bad in ["", "System", "user@", "user@x", "user@1000@1", "user-1000", "session"] {
            assert_eq!(Manager::parse(bad), None, "{bad:?} must not parse");
        }
        assert!(serde_json::from_str::<Manager>("\"root\"").is_err());
    }

    #[test]
    fn subject_ids_split_unambiguously() {
        assert_eq!(
            Manager::split_subject_id("user-1000/app-gnome-org.gnome.Nautilus-4242.scope"),
            Some((
                Manager::User(1000),
                "app-gnome-org.gnome.Nautilus-4242.scope".to_owned()
            ))
        );
        assert_eq!(
            Manager::split_subject_id("init.scope"),
            Some((Manager::System, "init.scope".to_owned()))
        );
        // A colon is legal inside a unit name and must not be mistaken for
        // a separator.
        let dbus_activated = "dbus-:1.2-org.example.Service@0.service";
        assert_eq!(
            Manager::split_subject_id(dbus_activated),
            Some((Manager::System, dbus_activated.to_owned()))
        );
        assert_eq!(
            Manager::User(1000).subject_id(dbus_activated),
            format!("user-1000/{dbus_activated}")
        );
        // A slash without the user prefix, a non-numeric uid, an empty unit
        // and an empty identifier are all malformed.
        for bad in ["session-1.scope/", "/x.scope", "user-x/y.scope", "user-1000/", ""] {
            assert_eq!(Manager::split_subject_id(bad), None, "{bad:?} must not split");
        }
    }

    #[test]
    fn runtime_dir_belongs_to_users_only() {
        assert_eq!(Manager::System.runtime_dir(), None);
        assert_eq!(
            Manager::User(1000).runtime_dir(),
            Some(PathBuf::from("/run/user/1000"))
        );
    }
}
