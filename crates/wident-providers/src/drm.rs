// SPDX-License-Identifier: Apache-2.0
//! GPU engine counters of one task, read from the info of its DRM
//! descriptors.
//!
//! # How a task's GPU use shows in `/proc`
//!
//! Every descriptor of a task that refers to a device under `/dev/dri/` has
//! an entry `/proc/<pid>/fdinfo/<n>`, in which the driver states for each
//! engine class how many nanoseconds the engine spent on the work of the
//! descriptor's client. The lines that matter here are:
//!
//! * `drm-driver: <name>`, which every such entry has and by which it is
//!   told apart from the entry of a descriptor that is not a DRM one;
//! * `drm-client-id: <id>`, the client the descriptor belongs to;
//! * `drm-engine-<engine>: <nanoseconds> ns`, the busy time of one engine;
//! * `drm-engine-capacity-<engine>: <n>`, how many identical engines the
//!   class stands for. The line is left out when there is one.
//!
//! The counters belong to the client, not to the descriptor: two descriptors
//! that are copies of one another, by `dup` or through `fork`, show the same
//! client and the same numbers. The busy-time lines are there whether or not
//! the engine did any work; the `drm-cycles-*` lines are not part of this
//! module's reading at all, and their absence means nothing.
//!
//! # Two steps
//!
//! * [`discover`] walks the descriptor table of a task once and returns
//!   which descriptors are DRM descriptors and which client each belongs
//!   to. The walk costs one `readlink` per descriptor, so the daemon issues
//!   it rarely.
//! * [`sample`] reads the info of those descriptors only, one read each,
//!   and combines them into the [`GpuCounters`] of the task.
//!
//! # How descriptors are combined
//!
//! Descriptors with the same client id are one client and are counted once.
//! A descriptor without a client id is a client of its own. The busy times
//! of different clients are added up. The capacity of a class is a property
//! of the hardware and not of the client, so it is the largest value any
//! descriptor reported for the class, and one when none did: adding it up
//! would make the utilisation shrink with every descriptor a task has open.
//!
//! # Engine names
//!
//! An engine is named by the text between `drm-engine-` and the first dot.
//! The names are the drivers' own, and they are put into three classes:
//!
//! * `render`, `3d` and `gfx` are rendering engines;
//! * `video` and `decode` are video decode engines;
//! * `compute` are compute engines;
//! * every other name, such as `copy`, `blit`, `encode` or `video-enhance`,
//!   is left out.
//!
//! # Counters need not grow
//!
//! A driver may report a smaller busy time than it did before. Nothing here
//! holds on to an earlier larger value: the core does, until a larger one
//! arrives.
//!
//! # Counted reads
//!
//! The descriptor info is read through the [`ReadMeter`]. Listing the
//! descriptor table and resolving a descriptor's target are not file reads
//! and are not part of the meter's figures.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::PathBuf;

use wident_model::{EngineCounters, GpuCounters};

use crate::fs::ReadMeter;

/// Most descriptors one scan of a descriptor table looks at: sixteen times
/// what a process may have open by default. A process that raised its limit
/// far beyond that gets no GPU accounting and is told so, rather than a
/// scan that costs as much as the rest of the daemon put together.
const SCAN_LIMIT: usize = 16_384;
/// Where the device nodes of DRM devices live.
const DEVICE_DIRECTORY: &[u8] = b"/dev/dri/";
/// Counters of a descriptor that did no work on any engine.
const NO_WORK: GpuCounters = GpuCounters {
    render: EngineCounters {
        active_ns: 0,
        capacity: 1,
    },
    decode: EngineCounters {
        active_ns: 0,
        capacity: 1,
    },
    compute: EngineCounters {
        active_ns: 0,
        capacity: 1,
    },
};

/// One DRM descriptor of a task, as a scan found it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrmFd {
    /// The descriptor number.
    pub fd: u32,
    /// The DRM client the descriptor belongs to, as the driver states it.
    /// `None` when the driver states none.
    pub client: Option<u64>,
}

/// The DRM descriptors of one task, as a scan found them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrmFds {
    /// The task the descriptors belong to.
    pub pid: u32,
    /// The DRM descriptors, by number.
    pub fds: Vec<DrmFd>,
    /// When the scan ran, microseconds of `CLOCK_MONOTONIC`.
    pub scanned_us: u64,
}

/// What the info of one descriptor states about GPU engines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FdInfo {
    /// The DRM client the descriptor belongs to, as the info states it.
    /// `None` when the info states none.
    pub client: Option<u64>,
    /// Busy time and capacity of each engine class, as the info states
    /// them. A class the info does not mention was busy for no time on one
    /// engine.
    pub engines: GpuCounters,
}

/// Why the DRM descriptors of a task could not be found or read.
#[derive(Debug)]
pub enum DrmError {
    /// The descriptor table of the task could not be listed.
    List {
        /// The pid that was asked for.
        pid: u32,
        /// What the system reported.
        source: io::Error,
    },
    /// An entry of the descriptor table has a name that is not a descriptor
    /// number.
    Name {
        /// The pid that was asked for.
        pid: u32,
        /// The name of the entry.
        name: OsString,
    },
    /// The target of a descriptor could not be read, although the descriptor
    /// was not just closed.
    Link {
        /// The pid that was asked for.
        pid: u32,
        /// The descriptor whose target could not be read.
        fd: u32,
        /// What the system reported.
        source: io::Error,
    },
    /// The info of a descriptor could not be read, although the descriptor
    /// was not just closed.
    Read {
        /// The pid that was asked for.
        pid: u32,
        /// The descriptor whose info could not be read.
        fd: u32,
        /// What the system reported.
        source: io::Error,
    },
    /// The task has more descriptors than one scan looks at. Nothing is
    /// known about its DRM descriptors then, not even whether it has any.
    TooManyDescriptors {
        /// The pid that was asked for.
        pid: u32,
        /// The number of descriptors one scan looks at.
        limit: usize,
    },
    /// The descriptors belong to another task than the one they should be
    /// read for.
    ForeignTask {
        /// The pid the descriptors were found for.
        expected: u32,
        /// The pid that was asked for.
        given: u32,
    },
}

impl DrmError {
    /// Whether the task, or the descriptor entry concerned, no longer
    /// exists, which is the case for exactly two system errors: `ESRCH`, no
    /// task has that number, and `ENOENT`, an entry below `/proc/<pid>` that
    /// is not there any more. A missing permission, an entry with a name
    /// that is not a number, a task with too many descriptors and a mix-up
    /// of tasks are not a task that is gone.
    pub fn is_gone(&self) -> bool {
        let source = match self {
            Self::List { source, .. }
            | Self::Link { source, .. }
            | Self::Read { source, .. } => source,
            _ => return false,
        };
        matches!(
            source.raw_os_error(),
            Some(libc::ESRCH) | Some(libc::ENOENT)
        )
    }
}

impl fmt::Display for DrmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::List { pid, source } => {
                write!(f, "listing /proc/{pid}/fd: {source}")
            }
            Self::Name { pid, name } => {
                write!(f, "/proc/{pid}/fd holds the entry {name:?}, which is no descriptor number")
            }
            Self::Link { pid, fd, source } => {
                write!(f, "reading the target of /proc/{pid}/fd/{fd}: {source}")
            }
            Self::Read { pid, fd, source } => {
                write!(f, "reading /proc/{pid}/fdinfo/{fd}: {source}")
            }
            Self::TooManyDescriptors { pid, limit } => write!(
                f,
                "pid {pid} has more than the {limit} descriptors one scan looks at"
            ),
            Self::ForeignTask { expected, given } => write!(
                f,
                "the descriptors were found for pid {expected} but asked for pid {given}"
            ),
        }
    }
}

impl std::error::Error for DrmError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::List { source, .. }
            | Self::Link { source, .. }
            | Self::Read { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Finds the DRM descriptors of the thread group `pid`.
///
/// A task without DRM descriptors gives an empty list. A descriptor that is
/// closed while it is looked at is left out, and a task that goes away
/// while its table is walked ends up with an empty list as well. A task
/// with more descriptors than one scan looks at is the error
/// [`DrmError::TooManyDescriptors`], because a list that stops halfway
/// would silently miss descriptors.
pub fn discover(pid: u32, meter: &ReadMeter, now_us: u64) -> Result<DrmFds, DrmError> {
    let directory = PathBuf::from(format!("/proc/{pid}/fd"));
    let entries = std::fs::read_dir(&directory)
        .map_err(|source| DrmError::List { pid, source })?;
    let mut scanned = 0usize;
    let mut fds = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| DrmError::List { pid, source })?;
        scanned += 1;
        if scanned > SCAN_LIMIT {
            return Err(DrmError::TooManyDescriptors {
                pid,
                limit: SCAN_LIMIT,
            });
        }
        let name = entry.file_name();
        let fd = fd_number(&name).ok_or_else(|| DrmError::Name {
            pid,
            name: name.clone(),
        })?;
        let target = match std::fs::read_link(entry.path()) {
            Ok(target) => target,
            Err(error) if error.raw_os_error() == Some(libc::ENOENT) => continue,
            Err(source) => return Err(DrmError::Link { pid, fd, source }),
        };
        if !target.as_os_str().as_encoded_bytes().starts_with(DEVICE_DIRECTORY) {
            continue;
        }
        let Some(text) = read_info(meter, pid, fd)? else {
            continue;
        };
        if !is_drm_info(&text) {
            continue;
        }
        fds.push(DrmFd {
            fd,
            client: parse_fdinfo(&text).client,
        });
    }
    fds.sort_unstable_by_key(|drm_fd| drm_fd.fd);
    Ok(DrmFds {
        pid,
        fds,
        scanned_us: now_us,
    })
}

/// Reads the engine counters of the DRM descriptors a scan found for the
/// thread group `pid`.
///
/// A descriptor that is closed since the scan is left out, so is a
/// descriptor whose number the task gave to something that is not a DRM
/// descriptor. When nothing is left, the result is `Ok(None)`: the task no
/// longer uses a GPU. The descriptors must be the ones found for `pid`.
pub fn sample(
    pid: u32,
    fds: &DrmFds,
    meter: &ReadMeter,
) -> Result<Option<GpuCounters>, DrmError> {
    if fds.pid != pid {
        return Err(DrmError::ForeignTask {
            expected: fds.pid,
            given: pid,
        });
    }
    let mut snapshots = Vec::with_capacity(fds.fds.len());
    for drm_fd in &fds.fds {
        let Some(text) = read_info(meter, pid, drm_fd.fd)? else {
            continue;
        };
        if !is_drm_info(&text) {
            continue;
        }
        snapshots.push(parse_fdinfo(&text));
    }
    Ok(combine(&snapshots))
}

/// Reads the info of descriptor `fd` of the task `pid` through the meter.
/// `None` means the entry is not there, which is the case once the descriptor
/// is closed.
fn read_info(meter: &ReadMeter, pid: u32, fd: u32) -> Result<Option<Vec<u8>>, DrmError> {
    let path = PathBuf::from(format!("/proc/{pid}/fdinfo/{fd}"));
    match meter.read_small(&path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.raw_os_error() == Some(libc::ENOENT) => Ok(None),
        Err(source) => Err(DrmError::Read { pid, fd, source }),
    }
}

/// The descriptor number an entry of `/proc/<pid>/fd` is named by, or `None`
/// for a name that is not a decimal number.
fn fd_number(name: &std::ffi::OsStr) -> Option<u32> {
    let text = name.to_str()?;
    text.bytes().all(|byte| byte.is_ascii_digit())
        .then(|| text.parse().ok())
        .flatten()
}

/// Whether an info is that of a DRM descriptor, which it says with a
/// `drm-driver` line.
fn is_drm_info(text: &[u8]) -> bool {
    text.split(|&byte| byte == b'\n')
        .any(|line| line.starts_with(b"drm-driver:"))
}

/// The three classes of engines this module keeps apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Render,
    Decode,
    Compute,
}

/// The class an engine name belongs to, or `None` for a name that is left
/// out. The name is what follows `drm-engine-` up to the first dot.
fn engine_class(name: &[u8]) -> Option<Class> {
    let base = match name.iter().position(|&byte| byte == b'.') {
        Some(dot) => &name[..dot],
        None => name,
    };
    match base {
        b"render" | b"3d" | b"gfx" => Some(Class::Render),
        b"video" | b"decode" => Some(Class::Decode),
        b"compute" => Some(Class::Compute),
        _ => None,
    }
}

/// The number a value starts with, after any whitespace. `None` when it does
/// not start with digits or when the digits do not fit.
fn leading_number(value: &[u8]) -> Option<u64> {
    let start = value
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(value.len());
    let end = value[start..]
        .iter()
        .position(|byte| !byte.is_ascii_digit())
        .map_or(value.len(), |at| start + at);
    std::str::from_utf8(&value[start..end])
        .ok()?
        .parse()
        .ok()
}

/// The counters of one class inside an [`FdInfo`].
fn counters(info: &mut FdInfo, class: Class) -> &mut EngineCounters {
    match class {
        Class::Render => &mut info.engines.render,
        Class::Decode => &mut info.engines.decode,
        Class::Compute => &mut info.engines.compute,
    }
}

/// Reads what the info of one descriptor states about GPU engines.
///
/// Every line is `key`, a colon and a value. Only the four DRM keys listed
/// in the module documentation are read; every other line is ignored, and so
/// is a value that does not start with a number. Two engines of one class in
/// one descriptor have their busy times added and their largest capacity
/// kept. No input makes this function panic.
pub fn parse_fdinfo(text: &[u8]) -> FdInfo {
    let mut info = FdInfo {
        client: None,
        engines: NO_WORK,
    };
    for line in text.split(|&byte| byte == b'\n') {
        let Some(colon) = line.iter().position(|&byte| byte == b':') else {
            continue;
        };
        let (key, value) = (&line[..colon], &line[colon + 1..]);
        if key == b"drm-client-id" {
            info.client = leading_number(value);
        } else if let Some(engine) = key.strip_prefix(b"drm-engine-capacity-") {
            if let (Some(class), Some(capacity)) =
                (engine_class(engine), leading_number(value))
            {
                if let Ok(capacity) = u32::try_from(capacity) {
                    let counter = counters(&mut info, class);
                    counter.capacity = counter.capacity.max(capacity);
                }
            }
        } else if let Some(engine) = key.strip_prefix(b"drm-engine-") {
            if let (Some(class), Some(active_ns)) = (engine_class(engine), leading_number(value)) {
                let counter = counters(&mut info, class);
                counter.active_ns = counter.active_ns.saturating_add(active_ns);
            }
        }
    }
    info
}

/// Busy time and capacity of the three engine classes while they are being
/// combined.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Sums {
    render: EngineSum,
    decode: EngineSum,
    compute: EngineSum,
}

/// Busy time and capacity of one engine class while it is being combined.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct EngineSum {
    active_ns: u64,
    capacity: u32,
}

impl EngineSum {
    fn of(counter: EngineCounters) -> Self {
        Self {
            active_ns: counter.active_ns,
            capacity: counter.capacity,
        }
    }

    /// Takes in a reading of the same client through a copy of the same
    /// descriptor. Both describe one counter read an instant apart, so the
    /// larger reading stands.
    fn same_client(&mut self, other: Self) {
        self.active_ns = self.active_ns.max(other.active_ns);
        self.capacity = self.capacity.max(other.capacity);
    }

    /// Takes in the reading of another client.
    fn another_client(&mut self, other: Self) {
        self.active_ns = self.active_ns.saturating_add(other.active_ns);
        self.capacity = self.capacity.max(other.capacity);
    }

    fn to_counter(self) -> EngineCounters {
        EngineCounters {
            active_ns: self.active_ns,
            capacity: self.capacity.max(1),
        }
    }
}

impl Sums {
    fn of(counters: GpuCounters) -> Self {
        Self {
            render: EngineSum::of(counters.render),
            decode: EngineSum::of(counters.decode),
            compute: EngineSum::of(counters.compute),
        }
    }

    fn combine(&mut self, other: Self, same_client: bool) {
        let pairs = [
            (&mut self.render, other.render),
            (&mut self.decode, other.decode),
            (&mut self.compute, other.compute),
        ];
        for (mine, theirs) in pairs {
            if same_client {
                mine.same_client(theirs);
            } else {
                mine.another_client(theirs);
            }
        }
    }

    fn to_counters(self) -> GpuCounters {
        GpuCounters {
            render: self.render.to_counter(),
            decode: self.decode.to_counter(),
            compute: self.compute.to_counter(),
        }
    }
}

/// Combines what the descriptors of one task state into the counters of the
/// task, or `None` when there is no descriptor to combine.
///
/// Snapshots with the same client id are one client and count once;
/// snapshots without a client id each are a client of their own. Busy times
/// of different clients are added; the capacity of a class is the largest
/// one any snapshot states, and one when none does. Sums that would not fit
/// stay at the largest value that does. No input makes this function panic.
pub fn combine(snapshots: &[FdInfo]) -> Option<GpuCounters> {
    let mut total: Option<Sums> = None;
    let mut clients: BTreeMap<u64, Sums> = BTreeMap::new();
    for snapshot in snapshots {
        let sums = Sums::of(snapshot.engines);
        match snapshot.client {
            Some(id) => clients.entry(id).or_default().combine(sums, true),
            None => total
                .get_or_insert_with(Sums::default)
                .combine(sums, false),
        };
    }
    for sums in clients.into_values() {
        total
            .get_or_insert_with(Sums::default)
            .combine(sums, false);
    }
    total.map(Sums::to_counters)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// Real `/proc/<pid>/fdinfo/<n>` of a client of an Intel i915 GPU that
    /// had rendered before and was idle when it was read.
    const I915_IDLE: &[u8] = include_bytes!("../../../tests/fixtures/drm/i915-idle.txt");

    /// A client of a discrete GPU: busy on three classes, two of which have
    /// more than one engine.
    const BUSY: &[u8] = b"pos:\t0\n\
        flags:\t02104002\n\
        mnt_id:\t565\n\
        ino:\t923\n\
        drm-driver:\tamdgpu\n\
        drm-client-id:\t77\n\
        drm-pdev:\t0000:03:00.0\n\
        drm-total-vram0:\t8388608 KiB\n\
        drm-total-system0:\t16777216 KiB\n\
        drm-engine-gfx:\t5000000 ns\n\
        drm-engine-cycles-gfx:\t123456\n\
        drm-engine-capacity-gfx:\t2\n\
        drm-total-cycles-gfx:\t654321\n\
        drm-engine-maxfreq-gfx:\t2500MHz\n\
        drm-engine-compute:\t2500000 ns\n\
        drm-engine-cycles-compute:\t999\n\
        drm-engine-capacity-compute:\t4\n\
        drm-engine-decode:\t1000000 ns\n\
        drm-engine-capacity-decode:\t1\n\
        drm-engine-encode:\t7 ns\n\
        drm-engine-dma_blit:\t9 ns\n";

    /// Counters from the busy time and capacity of each class.
    fn gpu(render: (u64, u32), decode: (u64, u32), compute: (u64, u32)) -> GpuCounters {
        let engine = |(active_ns, capacity)| EngineCounters {
            active_ns,
            capacity,
        };
        GpuCounters {
            render: engine(render),
            decode: engine(decode),
            compute: engine(compute),
        }
    }

    fn info(client: Option<u64>, counters: GpuCounters) -> FdInfo {
        FdInfo {
            client,
            engines: counters,
        }
    }

    #[test]
    fn the_real_i915_info_of_an_idle_engine_is_read() {
        let info = parse_fdinfo(I915_IDLE);
        assert_eq!(info.client, Some(3035));
        // Render had worked before; copy and video were at zero,
        // video-enhance is not a class, and there is no capacity line because
        // each class is one engine.
        assert_eq!(
            info.engines,
            gpu((2_787_897_942_323, 1), (0, 1), (0, 1))
        );
        assert_eq!(combine(&[info]), Some(info.engines));
    }

    #[test]
    fn busy_times_and_capacities_are_read_from_a_busy_client() {
        let info = parse_fdinfo(BUSY);
        assert_eq!(info.client, Some(77));
        assert_eq!(
            info.engines,
            gpu((5_000_000, 2), (1_000_000, 1), (2_500_000, 4))
        );
    }

    #[test]
    fn cycles_and_memory_lines_are_ignored() {
        let only_ignored = b"drm-total-vram0:\t8388608 KiB\n\
            drm-cycles-gfx:\t123\n\
            drm-total-cycles-gfx:\t654321\n\
            drm-maxfreq-gfx:\t2500MHz\n";
        assert_eq!(parse_fdinfo(only_ignored), info(None, NO_WORK));
        assert!(!is_drm_info(only_ignored));
    }

    #[test]
    fn the_same_client_on_two_descriptors_is_counted_once() {
        // A copy of the descriptor, read an instant later: the busy time has
        // grown a little.
        let first = parse_fdinfo(BUSY);
        let later = std::str::from_utf8(BUSY)
            .expect("the sample is text")
            .replace("5000000 ns", "5000012 ns");
        let copy = parse_fdinfo(later.as_bytes());
        assert_eq!(copy.client, first.client);
        assert_eq!(
            combine(&[first, copy, first]),
            Some(gpu((5_000_012, 2), (1_000_000, 1), (2_500_000, 4)))
        );
    }

    #[test]
    fn clients_are_added_up_and_the_largest_capacity_stands() {
        let a = info(
            Some(77),
            gpu((5_000_000, 2), (0, 1), (2_500_000, 4)),
        );
        let b = info(
            Some(78),
            gpu((3_000_000, 2), (1_000_000, 2), (0, 1)),
        );
        assert_eq!(
            combine(&[a, b]),
            Some(gpu((8_000_000, 2), (1_000_000, 2), (2_500_000, 4)))
        );
        // The order of the snapshots does not matter.
        assert_eq!(combine(&[b, a]), combine(&[a, b]));
    }

    #[test]
    fn descriptors_without_a_client_id_are_each_a_client() {
        let a = info(None, gpu((5_000_000, 1), (0, 1), (0, 1)));
        let b = info(None, gpu((3_000_000, 1), (0, 1), (0, 1)));
        assert_eq!(
            combine(&[a, b, a]),
            Some(gpu((13_000_000, 1), (0, 1), (0, 1)))
        );
    }

    #[test]
    fn without_snapshots_there_are_no_counters() {
        assert_eq!(combine(&[]), None);
        assert_eq!(
            combine(&[info(Some(1), NO_WORK)]),
            Some(gpu((0, 1), (0, 1), (0, 1)))
        );
    }

    #[test]
    fn sums_that_would_not_fit_stay_at_the_largest_value() {
        let huge = gpu((u64::MAX, 1), (u64::MAX, 1), (u64::MAX, 1));
        assert_eq!(
            combine(&[info(Some(1), huge), info(Some(2), huge)]),
            Some(huge)
        );
    }

    #[test]
    fn two_engines_of_one_class_in_one_descriptor_are_added() {
        let mut two_render_engines = BUSY.to_vec();
        two_render_engines.extend_from_slice(b"drm-engine-3d:\t5000000 ns\n");
        assert_eq!(
            parse_fdinfo(&two_render_engines).engines.render.active_ns,
            10_000_000
        );
    }

    #[test]
    fn engine_names_are_put_into_classes() {
        let line = |engine: &str| format!("drm-engine-{engine}:\t42 ns\n");
        for engine in ["render", "3d", "gfx", "render.0", "3d.rcs", "gfx.x.y"] {
            let info = parse_fdinfo(line(engine).as_bytes());
            assert_eq!(info.engines, gpu((42, 1), (0, 1), (0, 1)), "{engine}");
        }
        for engine in ["video", "decode", "video.huc", "decode.1"] {
            let info = parse_fdinfo(line(engine).as_bytes());
            assert_eq!(info.engines, gpu((0, 1), (42, 1), (0, 1)), "{engine}");
        }
        for engine in ["compute", "compute.3"] {
            let info = parse_fdinfo(line(engine).as_bytes());
            assert_eq!(info.engines, gpu((0, 1), (0, 1), (42, 1)), "{engine}");
        }
        for engine in [
            "copy",
            "blit",
            "dma_blit",
            "encode",
            "video-enhance",
            "video-enhance.0",
            "enhance",
            "renders",
            "compute0",
            "",
        ] {
            let info = parse_fdinfo(line(engine).as_bytes());
            assert_eq!(info.engines, NO_WORK, "{engine}");
        }
    }

    #[test]
    fn unknown_lines_and_values_without_a_number_are_ignored() {
        let odd = b"pos:\t0\n\
            flags:\t02104002\n\
            drm-driver:\ti915\n\
            drm-client-id:\tnot-a-number\n\
            drm-client-name:\tmy client\n\
            drm-engine-render:\tbusy ns\n\
            drm-engine-render:\t-5 ns\n\
            drm-engine-render:\t\n\
            drm-engine-capacity-render:\t0\n\
            drm-engine-capacity-render:\t99999999999999999999\n\
            drm-engine-copy: 0 ns\n\
            no colon here\n\
            drm-engine-video:\t17 ns\n";
        let info = parse_fdinfo(odd);
        assert_eq!(info.client, None);
        assert_eq!(info.engines, gpu((0, 1), (17, 1), (0, 1)));
        assert!(is_drm_info(odd));
    }

    #[test]
    fn the_last_client_id_line_is_the_one_that_counts() {
        let twice = b"drm-client-id:\t5\ndrm-client-id:\t6\n";
        assert_eq!(parse_fdinfo(twice).client, Some(6));
    }

    #[test]
    fn a_capacity_of_zero_is_replaced_by_one() {
        let mut snapshot = parse_fdinfo(BUSY);
        snapshot.engines.compute.capacity = 0;
        assert_eq!(
            combine(&[snapshot]).expect("one snapshot"),
            gpu((5_000_000, 2), (1_000_000, 1), (2_500_000, 1))
        );
    }

    #[test]
    fn being_gone_is_decided_by_the_error_number_alone() {
        for errno in [libc::ESRCH, libc::ENOENT] {
            let list = DrmError::List {
                pid: 42,
                source: io::Error::from_raw_os_error(errno),
            };
            let link = DrmError::Link {
                pid: 42,
                fd: 7,
                source: io::Error::from_raw_os_error(errno),
            };
            let read = DrmError::Read {
                pid: 42,
                fd: 7,
                source: io::Error::from_raw_os_error(errno),
            };
            for error in [&list, &link, &read] {
                assert!(error.is_gone(), "{error}");
            }
        }
        for errno in [libc::EACCES, libc::EPERM, libc::EMFILE, libc::EIO, libc::EINVAL] {
            let read = DrmError::Read {
                pid: 42,
                fd: 7,
                source: io::Error::from_raw_os_error(errno),
            };
            let list = DrmError::List {
                pid: 42,
                source: io::Error::from_raw_os_error(errno),
            };
            assert!(!read.is_gone(), "{read}");
            assert!(!list.is_gone(), "{list}");
        }
        let name = DrmError::Name {
            pid: 42,
            name: "stderr".into(),
        };
        let many = DrmError::TooManyDescriptors {
            pid: 42,
            limit: SCAN_LIMIT,
        };
        let foreign = DrmError::ForeignTask {
            expected: 42,
            given: 43,
        };
        for error in [&name, &many, &foreign] {
            assert!(!error.is_gone(), "{error}");
            assert!(std::error::Error::source(error).is_none());
        }
    }

    #[test]
    fn error_messages_name_the_pid_the_descriptor_and_the_reason() {
        let error = DrmError::Read {
            pid: 42,
            fd: 7,
            source: io::Error::from_raw_os_error(libc::EIO),
        };
        assert_eq!(
            error.to_string(),
            "reading /proc/42/fdinfo/7: Input/output error (os error 5)"
        );
        let error = DrmError::TooManyDescriptors {
            pid: 42,
            limit: SCAN_LIMIT,
        };
        assert_eq!(
            error.to_string(),
            "pid 42 has more than the 16384 descriptors one scan looks at"
        );
    }

    #[test]
    fn this_process_has_no_drm_descriptors() {
        let meter = ReadMeter::new();
        let found = discover(std::process::id(), &meter, 1_234_567).expect("own descriptor table");
        assert_eq!(found.pid, std::process::id());
        assert!(found.fds.is_empty());
        assert_eq!(found.scanned_us, 1_234_567);
        assert_eq!(meter.reads(), 0, "no descriptor info is read without a DRM descriptor");
        assert!(matches!(sample(std::process::id(), &found, &meter), Ok(None)));
    }

    #[test]
    fn a_vanished_task_has_no_descriptor_table() {
        let meter = ReadMeter::new();
        let error = discover(u32::MAX, &meter, 0).expect_err("no such task");
        assert!(error.is_gone(), "{error}");
        assert_eq!(
            std::error::Error::source(&error)
                .and_then(|source| source.downcast_ref::<io::Error>())
                .and_then(io::Error::raw_os_error),
            Some(libc::ENOENT)
        );
    }

    #[test]
    fn descriptors_of_another_task_are_refused() {
        let meter = ReadMeter::new();
        let found = DrmFds {
            pid: std::process::id(),
            fds: Vec::new(),
            scanned_us: 0,
        };
        let error = sample(std::process::id() + 1, &found, &meter).expect_err("another task");
        assert!(
            matches!(
                error,
                DrmError::ForeignTask { expected, given }
                    if expected == std::process::id() && given == std::process::id() + 1
            ),
            "{error}"
        );
        assert!(!error.is_gone());
    }

    #[test]
    fn only_decimal_names_are_descriptor_numbers() {
        use std::ffi::OsStr;
        assert_eq!(fd_number(OsStr::new("0")), Some(0));
        assert_eq!(fd_number(OsStr::new("42")), Some(42));
        for name in ["", "-1", "+1", " 1", "1 ", "0x10", "4294967296", "fd", "1."] {
            assert_eq!(fd_number(OsStr::new(name)), None, "{name:?}");
        }
    }

    proptest! {
        #[test]
        fn arbitrary_bytes_never_panic(text in proptest::collection::vec(any::<u8>(), 0..400)) {
            let _ = is_drm_info(&text);
            let _ = parse_fdinfo(&text);
        }

        #[test]
        fn every_capacity_is_at_least_one(text in proptest::collection::vec(any::<u8>(), 0..400)) {
            let info = parse_fdinfo(&text);
            prop_assert!(info.engines.render.capacity >= 1);
            prop_assert!(info.engines.decode.capacity >= 1);
            prop_assert!(info.engines.compute.capacity >= 1);
        }

        #[test]
        fn arbitrary_snapshots_combine_without_panic(
            client in proptest::option::of(any::<u64>()),
            active_ns in any::<u64>(),
            capacity in any::<u32>(),
            count in 0usize..8,
        ) {
            let engines = gpu(
                (active_ns, capacity),
                (active_ns, capacity),
                (active_ns, capacity),
            );
            let snapshots = vec![info(client, engines); count];
            let combined = combine(&snapshots);
            if count == 0 {
                prop_assert_eq!(combined, None);
            } else {
                let combined = combined.expect("snapshots there are");
                prop_assert!(combined.render.capacity >= 1);
                prop_assert!(combined.decode.capacity >= 1);
                prop_assert!(combined.compute.capacity >= 1);
                // Every snapshot states the same busy time, and no way of
                // combining makes it smaller.
                prop_assert!(combined.render.active_ns >= active_ns);
                prop_assert!(combined.decode.active_ns >= active_ns);
                prop_assert!(combined.compute.active_ns >= active_ns);
            }
        }

        #[test]
        fn one_client_counts_once_however_many_copies(
            id in any::<u64>(),
            active_ns in any::<u64>(),
            copies in 1usize..8,
        ) {
            let snapshot = info(
                Some(id),
                gpu((active_ns, 1), (active_ns, 1), (active_ns, 1)),
            );
            let snapshots = vec![snapshot; copies];
            prop_assert_eq!(combine(&snapshots), Some(snapshot.engines));
        }
    }
}
