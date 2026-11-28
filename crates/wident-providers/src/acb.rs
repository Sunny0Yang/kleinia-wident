// SPDX-License-Identifier: Apache-2.0
//! agentfs: the agents the kernel has published and the tasks in them.
//!
//! agentfs shows every published agent as one directory with two files of
//! interest here: `status`, about ten lines of `key: value`, and `members`,
//! one line of a pid, a tab and the process name per member. Membership is
//! inherited across `fork`, so an agent owns whole trees of processes. The
//! file system announces nothing; the daemon calls [`read_agents`] at its
//! own cadence.
//!
//! The tree is found through the mount table of the calling process: the
//! mount point of the file system type `agentfs` is its root. Which
//! directory that is, and whether it is mounted at all, is decided by
//! whoever mounts it; nothing here reads an environment variable.
//!
//! Reading races with publication. An agent that is unpublished while it is
//! being read loses its files under the read, which is not an error: the
//! agent is skipped. An agent whose file is complete but not in the
//! documented form is an error that names the agent and the line.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use wident_model::{AgentClass, AgentInfo};

use crate::fs::{ReadMeter, SMALL_LIMIT};

/// The mount table of the calling process.
const MOUNTS: &str = "/proc/self/mounts";

/// Largest `members` file that is read. A line is a pid, a tab and at most
/// the fifteen bytes of a process name, so this leaves room for more than
/// a hundred thousand members of one agent.
pub const MEMBERS_LIMIT: usize = 4 * 1024 * 1024;

/// Why agentfs could not be read.
#[derive(Debug)]
pub enum AcbError {
    /// The mount table could not be read.
    Mounts {
        /// The error.
        source: io::Error,
    },
    /// A line of the mount table is not as the kernel writes it.
    MountLine {
        /// Line, counted from `1`.
        line: usize,
        /// What is wrong.
        reason: &'static str,
    },
    /// agentfs is mounted at more than one place, which leaves undecided
    /// which tree is the one to read.
    MultipleMounts {
        /// Every mount point, in table order.
        mounts: Vec<PathBuf>,
    },
    /// The root of the tree could not be listed.
    List {
        /// The directory that was being listed.
        path: PathBuf,
        /// The error.
        source: io::Error,
    },
    /// A file of an agent could not be read for a reason other than the
    /// agent having been unpublished meanwhile.
    Read {
        /// The file.
        path: PathBuf,
        /// The error.
        source: io::Error,
    },
    /// A file of an agent has at least as many bytes as the limit, so it
    /// was not read whole.
    TooLarge {
        /// The file.
        path: PathBuf,
        /// The limit in bytes.
        limit: usize,
    },
    /// The `status` of an agent is not in the documented form.
    Status {
        /// Name of the agent directory the file was read from; `None` when
        /// text was parsed without a file behind it.
        agent: Option<String>,
        /// What is wrong.
        fault: StatusFault,
    },
    /// The `members` of an agent is not in the documented form.
    Members {
        /// Name of the agent directory the file was read from; `None` when
        /// text was parsed without a file behind it.
        agent: Option<String>,
        /// Line the fault is on, counted from `1`.
        line: usize,
        /// What is wrong.
        fault: MembersFault,
    },
}

impl fmt::Display for AcbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Mounts { source } => write!(f, "cannot read {MOUNTS}: {source}"),
            Self::MountLine { line, reason } => {
                write!(f, "line {line} of {MOUNTS}: {reason}")
            }
            Self::MultipleMounts { mounts } => {
                f.write_str("agentfs is mounted more than once")?;
                for mount in mounts {
                    write!(f, ", {}", mount.display())?;
                }
                Ok(())
            }
            Self::List { path, source } => write!(f, "cannot list {}: {source}", path.display()),
            Self::Read { path, source } => write!(f, "cannot read {}: {source}", path.display()),
            Self::TooLarge { path, limit } => {
                write!(f, "{} has {limit} bytes or more", path.display())
            }
            Self::Status { agent, fault } => match agent {
                Some(agent) => write!(f, "status of agent {agent:?}: {fault}"),
                None => write!(f, "status: {fault}"),
            },
            Self::Members { agent, line, fault } => match agent {
                Some(agent) => write!(f, "members of agent {agent:?}, line {line}: {fault}"),
                None => write!(f, "members, line {line}: {fault}"),
            },
        }
    }
}

impl std::error::Error for AcbError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Mounts { source } | Self::List { source, .. } | Self::Read { source, .. } => {
                Some(source)
            }
            Self::MountLine { .. }
            | Self::MultipleMounts { .. }
            | Self::TooLarge { .. }
            | Self::Status { .. }
            | Self::Members { .. } => None,
        }
    }
}

impl AcbError {
    /// Whether the error means that agentfs went away under the read: the
    /// mount point could not be listed, or a file of an agent could not be
    /// read, because it no longer exists.
    ///
    /// Only this case is `true`. A fault in the content of a file, a file
    /// too long to be read whole, a mount table that does not add up and
    /// any other error, including one of permission, are `false`: there the
    /// file system is still there and the answer is not known.
    ///
    /// A file system that is not mounted at all is not an error;
    /// [`mount_point`] answers `Ok(None)` for it.
    pub fn is_gone(&self) -> bool {
        match self {
            Self::List { source, .. } | Self::Read { source, .. } => {
                source.kind() == io::ErrorKind::NotFound
            }
            Self::Mounts { .. }
            | Self::MountLine { .. }
            | Self::MultipleMounts { .. }
            | Self::TooLarge { .. }
            | Self::Status { .. }
            | Self::Members { .. } => false,
        }
    }

    /// The same fault, naming the agent directory whose file was being
    /// read. Faults of another kind are returned as they are.
    fn in_agent(self, agent: &OsStr) -> Self {
        match self {
            Self::Status { fault, .. } => Self::Status {
                agent: Some(agent.to_string_lossy().into_owned()),
                fault,
            },
            Self::Members { line, fault, .. } => Self::Members {
                agent: Some(agent.to_string_lossy().into_owned()),
                line,
                fault,
            },
            other => other,
        }
    }
}

/// What is wrong with the `status` of an agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusFault {
    /// The file is not valid UTF-8.
    NotUtf8,
    /// The line is neither `key: value` nor empty.
    BadLine {
        /// Line, counted from `1`.
        line: usize,
    },
    /// The key appears twice.
    Duplicate {
        /// The key.
        key: &'static str,
        /// Line of the second occurrence.
        line: usize,
    },
    /// The key is missing, so the file is not the `status` of an agent.
    Missing {
        /// The key.
        key: &'static str,
    },
    /// The key has a value outside the documented ones: a `name` that is
    /// empty, a `class` that is neither `sys` nor `app`, a `state` that is
    /// neither `running` nor `dead`, or a `members` that is not a number.
    BadValue {
        /// The key.
        key: &'static str,
        /// Line, counted from `1`.
        line: usize,
        /// The value as it stands in the file.
        text: String,
    },
}

impl fmt::Display for StatusFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotUtf8 => f.write_str("not valid UTF-8"),
            Self::BadLine { line } => {
                write!(f, "line {line} is neither `key: value` nor empty")
            }
            Self::Duplicate { key, line } => write!(f, "line {line}: {key} appears twice"),
            Self::Missing { key } => write!(f, "{key} is missing"),
            Self::BadValue { key, line, text } => {
                write!(f, "line {line}: {key}: {text:?} is not a documented value")
            }
        }
    }
}

/// What is wrong with the `members` of an agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MembersFault {
    /// A NUL byte, which no pid and no process name can contain.
    NulByte,
    /// Text that does not begin a member stands before the first member.
    BeforeFirstMember,
    /// The number before the tab is too large for a thread-group id.
    BadPid,
}

impl fmt::Display for MembersFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NulByte => f.write_str("a NUL byte"),
            Self::BeforeFirstMember => f.write_str("text before the first member"),
            Self::BadPid => f.write_str("the number before the tab is too large"),
        }
    }
}

/// What the `status` of an agent says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentStatus {
    /// Agent name.
    pub name: String,
    /// Agent class.
    pub class: AgentClass,
    /// Whether the state is `running` rather than `dead`.
    pub running: bool,
    /// Number of members the kernel counted when it wrote the file.
    pub member_count: u32,
}

/// Takes an [`AgentStatus`] out of the `status` file of an agent.
///
/// The file is UTF-8 text of `key: value` lines. Whitespace around lines,
/// keys and values is ignored and empty lines are skipped. The keys `name`,
/// `class`, `state` and `members` must be present exactly once and have one
/// of the documented values; every other key is ignored, so a kernel that
/// adds one is still read.
pub fn parse_status(text: &[u8]) -> Result<AgentStatus, AcbError> {
    let status = |fault| AcbError::Status { agent: None, fault };
    let content = std::str::from_utf8(text).map_err(|_| status(StatusFault::NotUtf8))?;
    // The value of each of the four keys, with the line it is on.
    let mut name = None;
    let mut class = None;
    let mut state = None;
    let mut members = None;
    for (index, raw) in content.lines().enumerate() {
        let line_number = index + 1;
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            return Err(status(StatusFault::BadLine { line: line_number }));
        };
        let key = key.trim();
        if key.is_empty() {
            return Err(status(StatusFault::BadLine { line: line_number }));
        }
        // The place the value goes, and the key as a constant for errors.
        let (slot, key) = match key {
            "name" => (&mut name, "name"),
            "class" => (&mut class, "class"),
            "state" => (&mut state, "state"),
            "members" => (&mut members, "members"),
            _ => continue,
        };
        if slot.is_some() {
            return Err(status(StatusFault::Duplicate { key, line: line_number }));
        }
        *slot = Some((value.trim(), line_number));
    }
    let bad = |key, line: usize, text: &str| {
        status(StatusFault::BadValue { key, line, text: text.to_owned() })
    };

    let (text, line) = value_of(name, "name")?;
    if text.is_empty() {
        return Err(bad("name", line, text));
    }
    let name = text.to_owned();

    let (text, line) = value_of(class, "class")?;
    let class = AgentClass::parse(text).ok_or_else(|| bad("class", line, text))?;

    let (text, line) = value_of(state, "state")?;
    let running = match text {
        "running" => true,
        "dead" => false,
        other => return Err(bad("state", line, other)),
    };

    let (text, line) = value_of(members, "members")?;
    let member_count = text.parse().map_err(|_| bad("members", line, text))?;

    Ok(AgentStatus { name, class, running, member_count })
}

/// The value of a key that must be present.
fn value_of<'a>(
    slot: Option<(&'a str, usize)>,
    key: &'static str,
) -> Result<(&'a str, usize), AcbError> {
    slot.ok_or_else(|| AcbError::Status { agent: None, fault: StatusFault::Missing { key } })
}

/// Takes the thread-group ids out of the `members` file of an agent.
///
/// A member begins with its pid, a decimal number, followed by a tab; the
/// rest of the line is the process name. A process name may itself contain
/// tabs and line breaks, so everything after the first tab of a member is
/// ignored up to the next line that begins with a number and a tab. The
/// consequence is accepted: a process name with a line break followed by a
/// number and a tab reads as one more member. Blank lines are skipped, and
/// an empty file is an agent without members.
pub fn parse_members(text: &[u8]) -> Result<Vec<u32>, AcbError> {
    let members = |line: usize, fault| AcbError::Members { agent: None, line, fault };
    let mut pids = Vec::new();
    let mut begun = false;
    for (index, line) in text.split(|&byte| byte == b'\n').enumerate() {
        let line_number = index + 1;
        if line.is_empty() {
            continue;
        }
        if line.contains(&0) {
            return Err(members(line_number, MembersFault::NulByte));
        }
        let digits = line.iter().take_while(|byte| byte.is_ascii_digit()).count();
        if digits > 0 && line.get(digits) == Some(&b'\t') {
            let pid = std::str::from_utf8(&line[..digits])
                .ok()
                .and_then(|digits| digits.parse().ok());
            let Some(pid) = pid else {
                return Err(members(line_number, MembersFault::BadPid));
            };
            pids.push(pid);
            begun = true;
        } else if !begun {
            return Err(members(line_number, MembersFault::BeforeFirstMember));
        }
    }
    Ok(pids)
}

/// Mount point of agentfs in the mount namespace of the calling process, or
/// `None` when it is not mounted there. The mount table is read whole: cut
/// short it could neither prove nor disprove that agentfs is mounted.
pub fn mount_point(meter: &ReadMeter) -> Result<Option<PathBuf>, AcbError> {
    let table = meter
        .read(Path::new(MOUNTS), usize::MAX)
        .map_err(|source| AcbError::Mounts { source })?;
    parse_mounts(&table)
}

/// Finds agentfs in a mount table as `/proc/self/mounts` holds it.
///
/// A line names a device, a mount point, a file system type, options and
/// two numbers, separated by blanks; blanks inside a field are written as a
/// backslash and three octal digits, which are turned back into the byte
/// they stand for. The mount point of the line whose file system type is
/// `agentfs` is returned. A line with fewer than three fields, or with a
/// backslash in that mount point that starts no such escape, is an error,
/// and so is more than one `agentfs` line.
pub fn parse_mounts(table: &[u8]) -> Result<Option<PathBuf>, AcbError> {
    let mut mounts = Vec::new();
    for (index, line) in table.split(|&byte| byte == b'\n').enumerate() {
        let line_number = index + 1;
        if line.iter().all(|byte| byte.is_ascii_whitespace()) {
            continue;
        }
        let mut fields = line
            .split(|byte: &u8| byte.is_ascii_whitespace())
            .filter(|field| !field.is_empty());
        let (_device, point, kind) = match (fields.next(), fields.next(), fields.next()) {
            (Some(device), Some(point), Some(kind)) => (device, point, kind),
            _ => {
                return Err(AcbError::MountLine {
                    line: line_number,
                    reason: "fewer than three fields",
                })
            }
        };
        if kind != "agentfs".as_bytes() {
            continue;
        }
        let point = unescape(point).map_err(|()| AcbError::MountLine {
            line: line_number,
            reason: "a backslash in the mount point is not followed by three octal digits",
        })?;
        mounts.push(PathBuf::from(OsString::from_vec(point)));
    }
    match mounts.len() {
        0 => Ok(None),
        1 => Ok(mounts.pop()),
        _ => Err(AcbError::MultipleMounts { mounts }),
    }
}

/// Turns the escapes of one field of the mount table back into bytes. A
/// backslash that is not followed by three octal digits that name a byte is
/// an error, because the kernel writes no other backslash.
fn unescape(field: &[u8]) -> Result<Vec<u8>, ()> {
    let mut bytes = Vec::with_capacity(field.len());
    let mut index = 0;
    while let Some(&byte) = field.get(index) {
        if byte != b'\\' {
            bytes.push(byte);
            index += 1;
            continue;
        }
        let value = field
            .get(index + 1..index + 4)
            .filter(|digits| digits.iter().all(|digit| (b'0'..=b'7').contains(digit)))
            .map(|digits| {
                digits
                    .iter()
                    .fold(0u32, |value, digit| value * 8 + u32::from(digit - b'0'))
            })
            .filter(|value| *value <= 0o377)
            .ok_or(())?;
        bytes.push(value as u8);
        index += 4;
    }
    Ok(bytes)
}

/// Every running agent below `root`, by name.
///
/// Each directory directly below `root` is one agent; its `status` and
/// `members` are read in that order. Only agents whose state is `running`
/// are returned, sorted by name, and the pids of each are in the order of
/// its `members` file. An entry that is not a directory is skipped, and so
/// is an agent whose `status` or `members` is gone when it is read: an
/// agent is unpublished by removing its directory, which can happen
/// between the listing and either read. Every other failure is an error
/// that names the file and, for a fault in the content, the agent.
pub fn read_agents(root: &Path, meter: &ReadMeter) -> Result<Vec<AgentInfo>, AcbError> {
    let mut names = Vec::new();
    let entries =
        fs::read_dir(root).map_err(|source| AcbError::List { path: root.to_owned(), source })?;
    for entry in entries {
        let entry = entry.map_err(|source| AcbError::List { path: root.to_owned(), source })?;
        let is_dir = match entry.file_type() {
            Ok(kind) => kind.is_dir(),
            Err(source) if source.kind() == io::ErrorKind::NotFound => continue,
            Err(source) => {
                return Err(AcbError::List { path: root.join(entry.file_name()), source })
            }
        };
        if is_dir {
            names.push(entry.file_name());
        }
    }
    names.sort();
    let mut running = Vec::new();
    for name in names {
        let dir = root.join(&name);
        let read = |file: &'static str, limit: usize| -> Result<Vec<u8>, AcbError> {
            let path = dir.join(file);
            let text = meter.read(&path, limit).map_err(|source| AcbError::Read {
                path: path.clone(),
                source,
            })?;
            if text.len() >= limit {
                return Err(AcbError::TooLarge { path, limit });
            }
            Ok(text)
        };
        let status = match read("status", SMALL_LIMIT) {
            Ok(text) => text,
            // Published and gone again before it was read.
            Err(error) if error.is_gone() => continue,
            Err(error) => return Err(error),
        };
        let status = parse_status(&status).map_err(|error| error.in_agent(&name))?;
        if !status.running {
            continue;
        }
        let members = match read("members", MEMBERS_LIMIT) {
            Ok(text) => text,
            Err(error) if error.is_gone() => continue,
            Err(error) => return Err(error),
        };
        let pids = parse_members(&members).map_err(|error| error.in_agent(&name))?;
        running.push(AgentInfo { name: status.name, class: status.class, pids });
    }
    Ok(running)
}
