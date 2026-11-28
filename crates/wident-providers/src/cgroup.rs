// SPDX-License-Identifier: Apache-2.0
//! Cgroup v2 files: resource counters and task lists.
//!
//! A subject is a cgroup, and the kernel keeps the subject's resource
//! accounting in a handful of small files in its directory. One sample reads
//! six of them:
//!
//! * `cpu.stat` for the CPU time consumed;
//! * `cpu.pressure`, `io.pressure` and `memory.pressure` for the total time
//!   tasks were stalled on each resource;
//! * `memory.current` for the memory in use;
//! * `io.stat` for bytes and requests submitted to storage, a file that
//!   exists only where the `io` controller is enabled.
//!
//! `cgroup.procs` is read on its own, when a task list is asked for, never
//! as part of a sample. Counters are returned exactly as read; turning them
//! into rates is the core's job, because that is where the previous sample
//! lives.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use wident_model::{CgroupStat, IoStat};

use crate::fs::ReadMeter;

/// Why a cgroup could not be read.
#[derive(Debug)]
pub enum CgroupError {
    /// A file could not be read for a reason other than being absent.
    Io(io::Error),
    /// The cgroup directory is gone: its unit ended while it was read.
    Gone(PathBuf),
    /// A file every cgroup has is missing, which means the kernel or the
    /// mount is not what the daemon was built for.
    Missing {
        /// The file that is missing.
        file: &'static str,
        /// The directory it was expected in.
        dir: PathBuf,
    },
    /// A file does not have the format the kernel documents.
    Malformed {
        /// The file.
        file: &'static str,
        /// What is wrong with its content.
        reason: String,
    },
    /// No cgroup v2 filesystem is mounted.
    NoCgroup2,
    /// A cgroup path that cannot name a directory.
    BadPath(String),
}

impl fmt::Display for CgroupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "read failed: {error}"),
            Self::Gone(dir) => write!(f, "the cgroup {} is gone", dir.display()),
            Self::Missing { file, dir } => {
                write!(f, "{} is missing from {}", file, dir.display())
            }
            Self::Malformed { file, reason } => write!(f, "{file} is malformed: {reason}"),
            Self::NoCgroup2 => write!(f, "no cgroup v2 filesystem is mounted"),
            Self::BadPath(path) => write!(f, "not a cgroup path: {path:?}"),
        }
    }
}

impl std::error::Error for CgroupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Gone(_)
            | Self::Missing { .. }
            | Self::Malformed { .. }
            | Self::NoCgroup2
            | Self::BadPath(_) => None,
        }
    }
}

impl From<io::Error> for CgroupError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// The files one sample reads, in the order they are read.
pub const SAMPLE_FILES: [&str; 6] = [
    "cpu.stat",
    "cpu.pressure",
    "io.pressure",
    "memory.pressure",
    "memory.current",
    "io.stat",
];

/// The mount point of the cgroup v2 filesystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CgroupRoot(PathBuf);

impl CgroupRoot {
    /// Mount point as a path.
    pub fn path(&self) -> &Path {
        &self.0
    }

    /// Directory of one cgroup, given by its path as in `/proc/<pid>/cgroup`
    /// (`/` for the root cgroup).
    pub fn dir_of(&self, cgroup: &str) -> Result<PathBuf, CgroupError> {
        if !cgroup.starts_with('/') || cgroup.split('/').any(|part| part == "..") {
            return Err(CgroupError::BadPath(cgroup.to_owned()));
        }
        Ok(self.0.join(cgroup.trim_start_matches('/')))
    }
}

/// Finds the mount point of the cgroup v2 filesystem in the mount table.
pub fn locate_root(meter: &ReadMeter) -> Result<CgroupRoot, CgroupError> {
    let table = meter.read_small(Path::new("/proc/self/mountinfo"))?;
    parse_mountinfo(&table)
        .map(CgroupRoot)
        .ok_or(CgroupError::NoCgroup2)
}

/// The mount point of the first `cgroup2` entry of a mount table.
pub fn parse_mountinfo(table: &[u8]) -> Option<PathBuf> {
    let text = String::from_utf8_lossy(table);
    for line in text.lines() {
        // Fields: id parent major:minor root mountpoint options [optional...]
        // - fstype source superoptions. The separator "-" ends the optional
        // fields, so the file system type follows it.
        let fields: Vec<&str> = line.split(' ').collect();
        let Some(separator) = fields.iter().position(|field| *field == "-") else {
            continue;
        };
        match fields.get(separator + 1) {
            Some(kind) if *kind == "cgroup2" => {
                return fields.get(4).map(|point| PathBuf::from(unescape_mount(point)));
            }
            _ => {}
        }
    }
    None
}

/// Turns the escape sequences of the mount table back into characters: a
/// backslash followed by three octal digits stands for one byte.
pub fn unescape_mount(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let escaped = bytes
            .get(index..index + 4)
            .filter(|part| part[0] == b'\\')
            .map(|part| &part[1..]);
        match escaped.and_then(|digits| std::str::from_utf8(digits).ok()) {
            Some(digits) if !digits.is_empty() => {
                match u8::from_str_radix(digits, 8) {
                    Ok(value) => {
                        out.push(value);
                        index += 4;
                    }
                    Err(_) => {
                        out.push(bytes[index]);
                        index += 1;
                    }
                }
            }
            _ => {
                out.push(bytes[index]);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// One reading of a cgroup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reading {
    /// The counters, exactly as read.
    pub stat: CgroupStat,
    /// The thread-group ids listed by `cgroup.procs`, when it was read.
    pub pids: Option<Vec<u32>>,
    /// Whether `io.stat` exists for this cgroup.
    pub io_stat_present: bool,
}

/// Reads one sample of the cgroup in `dir`. `with_pids` adds a reading of
/// `cgroup.procs`; it is meant for the cases in which the process-events
/// stream cannot be trusted, not for regular sampling.
pub fn read_sample(meter: &ReadMeter, dir: &Path, with_pids: bool) -> Result<Reading, CgroupError> {
    let read = |file: &'static str| read_file(meter, dir, file);
    let cpu = parse_cpu_stat(&read("cpu.stat")?)?;
    let cpu_pressure = parse_pressure(&read("cpu.pressure")?)?;
    let io_pressure = parse_pressure(&read("io.pressure")?)?;
    let mem_pressure = parse_pressure(&read("memory.pressure")?)?;
    let memory_current = read("memory.current")?;
    let memory_current = parse_u64(&String::from_utf8_lossy(&memory_current), "memory.current")?;

    // The io controller is not enabled everywhere; an absent io.stat is a
    // fact to report, not an error.
    let io = match meter.read_small(&dir.join("io.stat")) {
        Ok(text) => Some(parse_io_stat(&text)?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(CgroupError::Io(error)),
    };

    let pids = match with_pids {
        true => Some(parse_procs(&read("cgroup.procs")?)?),
        false => None,
    };

    Ok(Reading {
        stat: CgroupStat {
            cpu_usage_usec: cpu.usage_usec,
            cpu_some_total_usec: cpu_pressure.some_total_usec,
            cpu_full_total_usec: cpu_pressure.full_total_usec,
            io_some_total_usec: io_pressure.some_total_usec,
            io_full_total_usec: io_pressure.full_total_usec,
            mem_some_total_usec: mem_pressure.some_total_usec,
            mem_full_total_usec: mem_pressure.full_total_usec,
            memory_current: Some(memory_current),
            io,
        },
        pids,
        io_stat_present: io.is_some(),
    })
}

/// Reads `cgroup.procs` of the cgroup in `dir`.
pub fn read_procs(meter: &ReadMeter, dir: &Path) -> Result<Vec<u32>, CgroupError> {
    parse_procs(&read_file(meter, dir, "cgroup.procs")?)
}

fn read_file(meter: &ReadMeter, dir: &Path, file: &'static str) -> Result<Vec<u8>, CgroupError> {
    let path = dir.join(file);
    match meter.read_small(&path) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // A file is missing either because the cgroup ended or because
            // the kernel does not have the file; which one it is decides
            // whether the caller should try again.
            match std::fs::symlink_metadata(dir) {
                Ok(_) => Err(CgroupError::Missing { file, dir: dir.to_owned() }),
                Err(gone) if gone.kind() == io::ErrorKind::NotFound => Err(CgroupError::Gone(dir.to_owned())),
                Err(gone) => Err(CgroupError::Io(gone)),
            }
        }
        Err(error) => Err(CgroupError::Io(error)),
    }
}

/// The `cpu.stat` counters wident needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuStat {
    /// CPU time consumed by the cgroup.
    pub usage_usec: u64,
}

/// Parses `cpu.stat`.
pub fn parse_cpu_stat(text: &[u8]) -> Result<CpuStat, CgroupError> {
    let mut usage_usec = None;
    for line in lines(text) {
        let mut fields = line.split_ascii_whitespace();
        match (fields.next(), fields.next()) {
            (Some("usage_usec"), Some(value)) => {
                usage_usec = Some(parse_u64(value, "cpu.stat")?);
            }
            _ => {}
        }
    }
    usage_usec
        .map(|usage_usec| CpuStat { usage_usec })
        .ok_or_else(|| malformed("cpu.stat", "no usage_usec line"))
}

/// The `total=` counters of a pressure file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PressureTotals {
    /// Total time some task was stalled.
    pub some_total_usec: u64,
    /// Total time every non-idle task was stalled at once.
    pub full_total_usec: u64,
}

/// Parses a `*.pressure` file.
pub fn parse_pressure(text: &[u8]) -> Result<PressureTotals, CgroupError> {
    let mut totals = PressureTotals::default();
    let mut seen = [false; 2];
    for line in lines(text) {
        let mut fields = line.split_ascii_whitespace();
        let which = fields.next();
        let total = fields
            .find_map(|field| field.strip_prefix("total=").map(|value| value))
            .ok_or_else(|| malformed("*.pressure", "a line without total="))?;
        let value = parse_u64(total, "*.pressure")?;
        match which {
            Some("some") => {
                totals.some_total_usec = value;
                seen[0] = true;
            }
            Some("full") => {
                totals.full_total_usec = value;
                seen[1] = true;
            }
            _ => return Err(malformed("*.pressure", "a line that is neither some nor full")),
        }
    }
    if seen[0] && seen[1] {
        Ok(totals)
    } else {
        Err(malformed("*.pressure", "some and full lines are both required"))
    }
}

/// Parses `io.stat`, summing every device.
pub fn parse_io_stat(text: &[u8]) -> Result<IoStat, CgroupError> {
    let mut total = IoStat {
        rbytes: 0,
        wbytes: 0,
        rios: 0,
        wios: 0,
    };
    for line in lines(text) {
        let mut fields = line.split_ascii_whitespace();
        let device = fields.next().ok_or_else(|| malformed("io.stat", "an empty line"))?;
        if !device.contains(':') {
            return Err(malformed("io.stat", "a line without a device"));
        }
        for field in fields {
            let (key, value) = field.split_once('=').ok_or_else(|| malformed("io.stat", "a field without ="))?;
            let value = parse_u64(value, "io.stat")?;
            match key {
                "rbytes" => total.rbytes += value,
                "wbytes" => total.wbytes += value,
                "rios" => total.rios += value,
                "wios" => total.wios += value,
                // discard and latency fields are not needed.
                _ => {}
            }
        }
    }
    Ok(total)
}

/// Parses `cgroup.procs`.
pub fn parse_procs(text: &[u8]) -> Result<Vec<u32>, CgroupError> {
    lines(text)
        .iter()
        .map(|line| {
            line.parse::<u32>()
                .map_err(|_| malformed("cgroup.procs", "a line that is not a pid"))
        })
        .collect()
}

fn parse_u64(text: &str, file: &'static str) -> Result<u64, CgroupError> {
    text.trim()
        .parse::<u64>()
        .map_err(|_| malformed(file, "a value that is not an unsigned number"))
}

/// The non-empty lines of a kernel file.
fn lines(text: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(text)
        .lines()
        .map(|line| line.trim_end().to_owned())
        .filter(|line| !line.is_empty())
        .collect()
}

fn malformed(file: &'static str, reason: &str) -> CgroupError {
    CgroupError::Malformed {
        file,
        reason: reason.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_dir(relative: &str) -> PathBuf {
        PathBuf::from(format!(
            "{}/../../tests/fixtures/cgroup/{relative}",
            env!("CARGO_MANIFEST_DIR")
        ))
    }

    #[test]
    fn a_sample_of_the_kleinia_kernel_reads_as_six_files() {
        let meter = ReadMeter::new();
        let reading = read_sample(&meter, &fixture_dir("kleinia-session-busy/a"), false)
            .expect("sample reads");
        assert_eq!(meter.snapshot(), (6, meter.bytes()));
        assert!(reading.io_stat_present);
        assert_eq!(reading.stat.cpu_usage_usec, 489_024);
        assert_eq!(reading.stat.cpu_some_total_usec, 1355);
        assert_eq!(reading.stat.cpu_full_total_usec, 1254);
        assert_eq!(reading.stat.io_some_total_usec, 14_874);
        assert_eq!(reading.stat.memory_current, Some(165_310_464));
        assert!(reading.pids.is_none());
    }

    #[test]
    fn rates_follow_the_real_interval_between_two_samples() {
        let a = read_sample(&ReadMeter::new(), &fixture_dir("kleinia-session-busy/a"), false)
            .expect("a");
        let b = read_sample(&ReadMeter::new(), &fixture_dir("kleinia-session-busy/b"), false)
            .expect("b");
        let d_usage = b.stat.cpu_usage_usec - a.stat.cpu_usage_usec;
        // The two readings are about a second apart; the shell ran a writer.
        assert!(d_usage > 400_000, "cpu time grew by {d_usage}");
        assert_eq!(b.stat.io, a.stat.io, "buffered writes reach storage later");

        let a = read_sample(&ReadMeter::new(), &fixture_dir("kleinia-session-idle/a"), false)
            .expect("a");
        let b = read_sample(&ReadMeter::new(), &fixture_dir("kleinia-session-idle/b"), false)
            .expect("b");
        assert!(b.stat.cpu_usage_usec - a.stat.cpu_usage_usec < 100_000);
        assert_eq!(b.stat.io, a.stat.io);
    }

    #[test]
    fn a_cgroup_without_io_stat_reports_the_absence() {
        let meter = ReadMeter::new();
        let reading = read_sample(&meter, &fixture_dir("host-scope-without-io-stat"), false)
            .expect("sample reads");
        assert_eq!(reading.stat.io, None);
        assert!(!reading.io_stat_present);
        assert_eq!(meter.reads(), 5, "a file that cannot be opened is not a read");
    }

    #[test]
    fn the_task_list_is_read_only_on_request() {
        let dir = fixture_dir("kleinia-system-service/b");
        let meter = ReadMeter::new();
        let reading = read_sample(&meter, &dir, true).expect("sample reads");
        assert_eq!(reading.pids, Some(vec![771]));
        assert_eq!(meter.reads(), 7);
        assert_eq!(read_procs(&meter, &dir).expect("procs"), [771]);
        assert_eq!(meter.reads(), 8);
    }

    #[test]
    fn parsers_report_what_is_wrong_with_a_file() {
        assert_eq!(parse_cpu_stat(b"usage_usec 42\nuser_usec 7\n").expect("cpu.stat").usage_usec, 42);
        assert!(matches!(parse_cpu_stat(b"user_usec 7\n"), Err(CgroupError::Malformed { file: "cpu.stat", .. })));
        assert!(matches!(parse_cpu_stat(b"usage_usec x\n"), Err(CgroupError::Malformed { file: "cpu.stat", .. })));
        let pressure = parse_pressure(b"some avg10=0.00 avg60=0.00 avg300=0.00 total=4879\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=4879\n").expect("pressure");
        assert_eq!((pressure.some_total_usec, pressure.full_total_usec), (4879, 4879));
        assert!(matches!(parse_pressure(b"some avg10=0.00\nfull avg10=0.00\n"), Err(CgroupError::Malformed { .. })));
        assert!(matches!(parse_pressure(b"some avg10=0.00 total=1\n"), Err(CgroupError::Malformed { .. })));
        let io = parse_io_stat(b"253:0 rbytes=450560 wbytes=0 rios=10 wios=0 dbytes=0 dios=0\n8:0 rbytes=5 wbytes=7 rios=1 wios=2 d64=1\n").expect("io.stat");
        assert_eq!(io, IoStat { rbytes: 450_565, wbytes: 7, rios: 11, wios: 2 });
        assert!(matches!(parse_io_stat(b"253:0 rbytes=x\n"), Err(CgroupError::Malformed { file: "io.stat", .. })));
        assert!(matches!(parse_io_stat(b"rbytes=1\n"), Err(CgroupError::Malformed { .. })));
        assert_eq!(parse_io_stat(b"").expect("empty io.stat"), IoStat { rbytes: 0, wbytes: 0, rios: 0, wios: 0 });
        assert_eq!(parse_procs(b"3517\n").expect("procs"), [3517]);
        assert!(matches!(parse_procs(b"3517\nx\n"), Err(CgroupError::Malformed { file: "cgroup.procs", .. })));
    }

    #[test]
    fn the_mount_table_is_searched_for_cgroup2() {
        let table = b"25 1 0:22 / /sys rw,nosuid,nodev,noexec,relatime shared:7 - sysfs sysfs rw\n\
                      30 1 0:26 / /sys/fs/cgroup rw,nosuid,nodev,noexec,relatime shared:9 - cgroup2 cgroup2 rw,nsdelegate,memory_recursiveprot\n";
        assert_eq!(parse_mountinfo(table), Some(PathBuf::from("/sys/fs/cgroup")));
        assert_eq!(parse_mountinfo(b"1 0 0:1 / / rw - ext4 /dev/vda rw\n"), None);
        assert_eq!(parse_mountinfo(b""), None);
        assert_eq!(unescape_mount("/mnt/with\\040space"), "/mnt/with space");
        assert_eq!(unescape_mount("/mnt/a\\011b\\134c"), "/mnt/a\tb\\c");
        assert_eq!(unescape_mount("/plain"), "/plain");
    }

    #[test]
    fn a_directory_that_disappeared_is_gone_not_missing() {
        let scratch = std::env::temp_dir().join(format!("wident-cgroup-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(&scratch).expect("scratch");
        let reading = read_sample(&ReadMeter::new(), &scratch, false);
        let _ = std::fs::remove_dir_all(&scratch);
        match reading {
            Err(CgroupError::Gone(dir)) => panic!("the directory still exists: {}", dir.display()),
            Err(CgroupError::Missing { file, .. }) => assert_eq!(file, "cpu.stat"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn cgroup_paths_cannot_escape_the_root() {
        let root = CgroupRoot(PathBuf::from("/sys/fs/cgroup"));
        assert_eq!(root.dir_of("/").expect("root"), PathBuf::from("/sys/fs/cgroup"));
        assert_eq!(
            root.dir_of("/system.slice/docker.service").expect("path"),
            PathBuf::from("/sys/fs/cgroup/system.slice/docker.service")
        );
        for bad in ["system.slice/x.service", "/../etc", "/a/../.."] {
            assert!(matches!(root.dir_of(bad), Err(CgroupError::BadPath(_))), "{bad}");
        }
    }

    #[test]
    fn the_host_mount_table_is_read_and_parsed() {
        let root = locate_root(&ReadMeter::new()).expect("the host has cgroup v2");
        assert!(root.path().is_absolute());
        assert!(std::fs::symlink_metadata(root.path()).expect("mounted").is_dir());
    }
}
