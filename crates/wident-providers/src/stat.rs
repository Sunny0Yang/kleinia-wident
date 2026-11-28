// SPDX-License-Identifier: Apache-2.0
//! The line of `/proc/<pid>/stat`, which tells a process from every other
//! process that ever had its pid.
//!
//! A task is identified by its pid together with its start time in clock
//! ticks since boot. A pid is only reused once its former owner is gone and
//! reaped, so the pair names exactly one process for its whole lifetime.

use std::fmt;
use std::str;

use wident_model::TaskId;

/// The fields of `/proc/<pid>/stat` that identify a thread-group leader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcStat {
    /// Thread-group id, i.e. what userspace calls the pid.
    pub pid: u32,
    /// Process name: the text between the parentheses, at most 15 bytes.
    /// Bytes that are not valid UTF-8 are replaced.
    pub comm: String,
    /// Pid of the parent.
    pub ppid: u32,
    /// Start time in clock ticks since boot.
    pub start_ticks: u64,
}

impl ProcStat {
    /// The identity of the task this line describes.
    pub fn task_id(&self) -> TaskId {
        TaskId {
            pid: self.pid,
            start_ticks: self.start_ticks,
        }
    }
}

/// Why a `/proc/<pid>/stat` line could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatParseError {
    /// No closing parenthesis is there to end the process name.
    NoCommEnd,
    /// The pid in front of the process name is missing or not a number.
    BadPid,
    /// A field after the process name is missing, cut off, or not a number.
    BadField {
        /// Name of the field.
        field: &'static str,
        /// What is wrong with it.
        reason: &'static str,
    },
}

impl fmt::Display for StatParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoCommEnd => write!(f, "no closing parenthesis after the process name"),
            Self::BadPid => write!(f, "the pid in front of the process name is missing or not a number"),
            Self::BadField { field, reason } => {
                write!(f, "field {field:?} after the process name is {reason}")
            }
        }
    }
}

impl std::error::Error for StatParseError {}

/// Parses one `/proc/<pid>/stat` line.
///
/// The process name sits in parentheses and may contain spaces, parentheses
/// and newlines, so the line is split at its *last* closing parenthesis, not
/// at its first. Everything the task identity needs comes before field 23,
/// which is well within the first 512 bytes of the line; a line cut off
/// after that still parses.
pub fn parse_proc_stat(text: &[u8]) -> Result<ProcStat, StatParseError> {
    let close = text
        .iter()
        .rposition(|&byte| byte == b')')
        .ok_or(StatParseError::NoCommEnd)?;
    let open = text
        .iter()
        .position(|&byte| byte == b'(')
        .filter(|&open| open < close)
        .ok_or(StatParseError::NoCommEnd)?;

    let pid = str::from_utf8(&text[..open])
        .ok()
        .and_then(|head| head.trim().parse().ok())
        .ok_or(StatParseError::BadPid)?;
    let comm = String::from_utf8_lossy(&text[open + 1..close]).into_owned();

    let after = str::from_utf8(&text[close + 1..]).map_err(|_| StatParseError::BadField {
        field: "state",
        reason: "not text",
    })?;
    let mut fields = after.split_ascii_whitespace();
    // Field order after the name: state ppid pgrp session tty_nr tpgid
    // flags minflt cminflt majflt cmajflt utime stime cutime cstime priority
    // nice num_threads itrealvalue starttime.
    let mut next = |field: &'static str| {
        fields.next().ok_or(StatParseError::BadField {
            field,
            reason: "missing",
        })
    };
    let _state = next("state")?;
    let ppid = number(next("ppid")?, "ppid")?;
    for skipped in [
        "pgrp", "session", "tty_nr", "tpgid", "flags", "minflt", "cminflt", "majflt", "cmajflt",
        "utime", "stime", "cutime", "cstime", "priority", "nice", "num_threads", "itrealvalue",
    ] {
        next(skipped)?;
    }
    let start_ticks: u64 = number(next("starttime")?, "starttime")?;

    Ok(ProcStat {
        pid,
        comm,
        ppid,
        start_ticks,
    })
}

/// Parses one numeric field.
fn number<T: str::FromStr>(text: &str, field: &'static str) -> Result<T, StatParseError> {
    text.parse().map_err(|_| StatParseError::BadField {
        field,
        reason: "not a number",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real line of the kleinia kernel, read from a shell.
    const REAL: &[u8] = include_bytes!("../../../tests/fixtures/proc/stat.txt");
    /// Two kernel threads of the kleinia kernel; their names contain `/`,
    /// `:` and `-`.
    const KTHREADS: &[u8] = include_bytes!("../../../tests/fixtures/proc/stat-kthreads.txt");

    fn line(comm: &str) -> Vec<u8> {
        let tail = "R 4242 4242 4242 0 -1 4194304 100 0 0 0 0 5 3 0 0 20 0 1 987654321 0 0 0";
        format!("123 ({comm}) {tail} 0 0 0\n").into_bytes()
    }

    #[test]
    fn reads_the_fields_a_task_identity_needs() {
        let stat = parse_proc_stat(REAL).expect("real line parses");
        assert_eq!(stat.pid, 6305);
        assert_eq!(stat.comm, "head");
        assert_eq!(stat.ppid, 6201);
        assert_eq!(stat.start_ticks, 206837);
        assert_eq!(
            stat.task_id(),
            TaskId {
                pid: 6305,
                start_ticks: 206837
            }
        );
    }

    #[test]
    fn splits_at_the_last_closing_parenthesis() {
        for comm in ["kworker/u18:10-btrfs-endio-write", "a b", "a)b", "(x)", "a\nb", ") ("] {
            let stat = parse_proc_stat(&line(comm)).expect(comm);
            assert_eq!(stat.comm, comm);
            assert_eq!(stat.ppid, 4242);
            assert_eq!(stat.start_ticks, 987654321);
        }
    }

    #[test]
    fn kernel_thread_lines_parse_one_per_line() {
        let stats: Vec<ProcStat> = KTHREADS
            .split(|&byte| byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(parse_proc_stat)
            .collect::<Result<_, _>>()
            .expect("every kernel thread line parses");
        assert_eq!(stats.len(), 2);
        assert_eq!(stats[0].comm, "kworker/u18:10-btrfs-endio-write");
        assert_eq!(stats[0].start_ticks, 69);
        assert_eq!(stats[1].comm, "kworker/R-dm_bufio_cache");
        assert_eq!(stats[1].ppid, 2);
        assert_eq!(stats[1].start_ticks, 69);
    }

    #[test]
    fn a_line_cut_at_512_bytes_still_parses() {
        let long = line("a-name-of-fifteen");
        let mut text = long.clone();
        text.extend_from_slice(b" 18446744073709551615".repeat(60).as_slice());
        assert!(text.len() > 512);
        let full = parse_proc_stat(&text).expect("full line parses");
        let cut = parse_proc_stat(&text[..512]).expect("cut line parses");
        assert_eq!(cut, full);
    }

    #[test]
    fn non_utf8_process_names_do_not_fail_the_read() {
        let mut text = line("x");
        text[5] = 0xff;
        let stat = parse_proc_stat(&text).expect("bytes are replaced, not refused");
        assert_eq!(stat.comm, "\u{fffd}");
    }

    #[test]
    fn malformed_lines_name_the_offending_field() {
        let cases: Vec<(Vec<u8>, StatParseError)> = vec![
            (b"".to_vec(), StatParseError::NoCommEnd),
            (b"123 (no close".to_vec(), StatParseError::NoCommEnd),
            (b") only close".to_vec(), StatParseError::NoCommEnd),
            (b"(name) R 1".to_vec(), StatParseError::BadPid),
            (b"abc (name) R 1".to_vec(), StatParseError::BadPid),
            (b"123 (name) R".to_vec(), StatParseError::BadField { field: "ppid", reason: "missing" }),
            (b"123 (name) R x 1".to_vec(), StatParseError::BadField { field: "ppid", reason: "not a number" }),
            (
                format!("123 (name) R 1{}", " 0".repeat(9)).into_bytes(),
                StatParseError::BadField { field: "utime", reason: "missing" },
            ),
            (
                format!("123 (name) R 1{}", " 0".repeat(17)).into_bytes(),
                StatParseError::BadField { field: "starttime", reason: "missing" },
            ),
            (
                format!("123 (name) R 1{} -1", " 0".repeat(17)).into_bytes(),
                StatParseError::BadField { field: "starttime", reason: "not a number" },
            ),
        ];
        for (text, expected) in cases {
            assert_eq!(parse_proc_stat(&text), Err(expected), "{:?}", String::from_utf8_lossy(&text));
        }
    }

    #[test]
    fn arbitrary_bytes_never_panic() {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..20_000 {
            let len = (next() % 160) as usize;
            let text: Vec<u8> = (0..len).map(|_| (next() & 0xff) as u8).collect();
            let _ = parse_proc_stat(&text);
        }
    }
}
