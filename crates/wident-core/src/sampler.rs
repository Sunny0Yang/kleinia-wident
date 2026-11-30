// SPDX-License-Identifier: Apache-2.0
//! Turning counters into the levels rules are written against.
//!
//! A rule never carries a number: it combines quantised facts such as
//! `cpu.cores: multi` or `gpu.render: busy`. This module does the
//! quantising, from two readings of the same counters and the time that
//! passed between them.
//!
//! * Cgroup counters are monotonic until the cgroup is recreated.
//!   [`counters_regressed`] tells that case apart, and [`levels`] turns the
//!   difference between two readings into attribute values. Memory use is
//!   the exception: it is a gauge that may fall, so it is not a counter.
//! * A reading less than [`MIN_INTERVAL_US`] after the previous one says
//!   nothing: the difference is too small to be a rate.
//! * GPU counters are summed over a task's DRM clients and need not be
//!   monotonic. [`EngineTrack`] keeps the largest value seen and derives the
//!   utilisation of an engine class from a growth of at least
//!   [`MIN_GPU_DELTA_NS`].
//!
//! Nothing here reads a file or a clock: every function takes what it needs
//! as an argument.

use wident_model::{key, CgroupStat, GpuCounters, GpuUsage, IoStat};
use wident_rules::{Thresholds, View};

/// Shortest interval between two readings of which a rate is computed, in
/// microseconds.
pub const MIN_INTERVAL_US: u64 = 100_000;

/// Smallest growth of a GPU engine counter that is turned into a
/// utilisation, in nanoseconds.
pub const MIN_GPU_DELTA_NS: u64 = 100_000_000;

/// `cpu.cores`: average number of cores a subject kept busy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cores {
    /// Below `cpu_idle_cores`: no measurable CPU time.
    Unused,
    /// Between the two thresholds.
    Single,
    /// From `cpu_multi_cores`.
    Multi,
}

/// `io.rate`: bytes moved to and from storage per second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rate {
    /// Below `io_light_mb_s`: no measurable IO.
    Unused,
    /// Between the two thresholds.
    Light,
    /// From `io_heavy_mb_s`.
    Heavy,
}

/// `io.direction`: where the bytes went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// More than `io_direction_share` of the bytes were read.
    Read,
    /// More than `io_direction_share` of the bytes were written.
    Write,
    /// Neither direction dominates.
    Mixed,
}

/// `io.pattern`: average storage request size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pattern {
    /// From `io_sequential_kib` per request.
    Sequential,
    /// Below `io_sequential_kib` per request.
    Random,
}

/// `mem.growth`: how fast memory use rises.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Growth {
    /// Below `mem_grow_mb_s`, which includes falling memory use.
    Unused,
    /// From `mem_grow_mb_s`.
    Fast,
}

/// `pressure.cpu`, `pressure.memory` and `pressure.io`: share of the
/// interval during which some task was stalled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pressure {
    /// Below `psi_some_pct`.
    Unused,
    /// From `psi_some_pct`.
    Partial,
    /// From `psi_high_pct`.
    High,
}

/// `gpu.render`, `gpu.decode` and `gpu.compute`: how busy an engine class
/// was for the subject.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuLevel {
    /// Below `gpu_active`.
    Idle,
    /// From `gpu_active`.
    Active,
    /// From `gpu_busy`.
    Busy,
}

macro_rules! wire_spelling {
    ($($ty:ident { $($variant:ident => $text:literal),+ $(,)? })*) => {$(
        impl $ty {
            /// The value a rule compares the attribute with.
            pub fn as_str(&self) -> &'static str {
                match self {
                    $(Self::$variant => $text,)+
                }
            }
        }
    )*};
}

wire_spelling! {
    Cores { Unused => "none", Single => "single", Multi => "multi" }
    Rate { Unused => "none", Light => "light", Heavy => "heavy" }
    Direction { Read => "read", Write => "write", Mixed => "mixed" }
    Pattern { Sequential => "sequential", Random => "random" }
    Growth { Unused => "none", Fast => "fast" }
    Pressure { Unused => "none", Partial => "some", High => "high" }
    GpuLevel { Idle => "idle", Active => "active", Busy => "busy" }
}

/// The quantised behaviour of one interval between two readings of a
/// subject's cgroup.
///
/// An attribute is absent when the two readings cannot produce it: IO
/// attributes need `io.stat` in both readings, memory growth needs
/// `memory.current` in both. Pressure comes from the `*.pressure` files,
/// which every cgroup has, whether or not the IO controller is enabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Levels {
    /// `cpu.cores`.
    pub cpu_cores: Cores,
    /// `io.rate`.
    pub io_rate: Option<Rate>,
    /// `io.direction`; present exactly when the rate is light or heavy and
    /// a byte moved.
    pub io_direction: Option<Direction>,
    /// `io.pattern`; present under the same condition as the direction, and
    /// only when a storage request was completed.
    pub io_pattern: Option<Pattern>,
    /// `mem.growth`.
    pub mem_growth: Option<Growth>,
    /// `pressure.cpu`.
    pub pressure_cpu: Pressure,
    /// `pressure.memory`.
    pub pressure_memory: Pressure,
    /// `pressure.io`.
    pub pressure_io: Pressure,
}

/// The three GPU levels of a subject.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuLevels {
    /// `gpu.render`.
    pub render: GpuLevel,
    /// `gpu.decode`.
    pub decode: GpuLevel,
    /// `gpu.compute`.
    pub compute: GpuLevel,
}

/// Whether any monotonic counter went down from `previous` to `current`,
/// which means the cgroup was recreated or a counter wrapped.
///
/// `memory.current` is left out on purpose: memory use is a gauge and
/// falling is its normal behaviour. Counters that only one of the readings
/// has are left out as well, since there is nothing to compare.
pub fn counters_regressed(previous: &CgroupStat, current: &CgroupStat) -> bool {
    previous.cpu_usage_usec > current.cpu_usage_usec
        || previous.cpu_some_total_usec > current.cpu_some_total_usec
        || previous.cpu_full_total_usec > current.cpu_full_total_usec
        || previous.io_some_total_usec > current.io_some_total_usec
        || previous.io_full_total_usec > current.io_full_total_usec
        || previous.mem_some_total_usec > current.mem_some_total_usec
        || previous.mem_full_total_usec > current.mem_full_total_usec
        || match (previous.io, current.io) {
            (Some(before), Some(after)) => {
                before.rbytes > after.rbytes
                    || before.wbytes > after.wbytes
                    || before.rios > after.rios
                    || before.wios > after.wios
            }
            _ => false,
        }
}

/// Quantises the interval from `previous` to `current`, which lasted
/// `elapsed_us`. `None` when the interval is shorter than
/// [`MIN_INTERVAL_US`], because the difference between the readings is too
/// small to be a rate.
///
/// The caller makes sure that no counter went down; a counter that did
/// would make every difference meaningless.
pub fn levels(
    previous: &CgroupStat,
    current: &CgroupStat,
    elapsed_us: u64,
    thresholds: &Thresholds,
) -> Option<Levels> {
    if elapsed_us < MIN_INTERVAL_US {
        return None;
    }
    let elapsed = elapsed_us as f64;
    let growth = |before: u64, after: u64| after.saturating_sub(before) as f64 / elapsed;

    // Microseconds of CPU time per microsecond: the average busy cores.
    let cores = growth(previous.cpu_usage_usec, current.cpu_usage_usec);
    let cpu_cores = if cores < thresholds.cpu_idle_cores {
        Cores::Unused
    } else if cores >= thresholds.cpu_multi_cores {
        Cores::Multi
    } else {
        Cores::Single
    };

    let pressure = |before: u64, after: u64| {
        let share = growth(before, after) * 100.0;
        if share < thresholds.psi_some_pct {
            Pressure::Unused
        } else if share >= thresholds.psi_high_pct {
            Pressure::High
        } else {
            Pressure::Partial
        }
    };

    let io = match (previous.io, current.io) {
        (Some(before), Some(after)) => io_levels(before, after, elapsed, thresholds),
        _ => None,
    };
    let mem_growth = match (previous.memory_current, current.memory_current) {
        (Some(before), Some(after)) => Some({
            // Bytes per microsecond are megabytes per second.
            if growth(before, after) >= thresholds.mem_grow_mb_s {
                Growth::Fast
            } else {
                Growth::Unused
            }
        }),
        _ => None,
    };

    Some(Levels {
        cpu_cores,
        io_rate: io.map(|(rate, _, _)| rate),
        io_direction: io.and_then(|(_, direction, _)| direction),
        io_pattern: io.and_then(|(_, _, pattern)| pattern),
        mem_growth,
        pressure_cpu: pressure(previous.cpu_some_total_usec, current.cpu_some_total_usec),
        pressure_memory: pressure(previous.mem_some_total_usec, current.mem_some_total_usec),
        pressure_io: pressure(previous.io_some_total_usec, current.io_some_total_usec),
    })
}

/// Rate, direction and request size of the IO of one interval. Direction and
/// pattern are `None` when the rate is `none` or no byte moved: they
/// describe the kind of IO a subject does, and without IO there is no kind.
/// The pattern is `None` as well when no storage request was completed,
/// since there is no request to take a size from.
fn io_levels(
    before: IoStat,
    after: IoStat,
    elapsed: f64,
    thresholds: &Thresholds,
) -> Option<(Rate, Option<Direction>, Option<Pattern>)> {
    let read = after.rbytes.saturating_sub(before.rbytes);
    let written = after.wbytes.saturating_sub(before.wbytes);
    let bytes = read.saturating_add(written);
    let requests = after
        .rios
        .saturating_sub(before.rios)
        .saturating_add(after.wios.saturating_sub(before.wios));
    // Bytes per microsecond are megabytes per second.
    let megabytes_per_second = bytes as f64 / elapsed;
    let rate = if megabytes_per_second < thresholds.io_light_mb_s {
        Rate::Unused
    } else if megabytes_per_second >= thresholds.io_heavy_mb_s {
        Rate::Heavy
    } else {
        Rate::Light
    };
    if rate == Rate::Unused || bytes == 0 {
        return Some((rate, None, None));
    }
    let read_share = read as f64 / bytes as f64;
    let direction = if read_share > thresholds.io_direction_share {
        Direction::Read
    } else if 1.0 - read_share > thresholds.io_direction_share {
        Direction::Write
    } else {
        Direction::Mixed
    };
    let pattern = (requests > 0).then(|| {
        let kib_per_request = bytes as f64 / requests as f64 / 1024.0;
        if kib_per_request >= thresholds.io_sequential_kib {
            Pattern::Sequential
        } else {
            Pattern::Random
        }
    });
    Some((rate, Some(direction), pattern))
}

impl Levels {
    /// Whether the subject showed any activity in the interval: it kept a
    /// core busy, moved bytes to or from storage, or was stalled on a
    /// resource.
    pub fn is_active(&self) -> bool {
        self.cpu_cores != Cores::Unused
            || self.io_rate.is_some_and(|rate| rate != Rate::Unused)
            || self.pressure_cpu != Pressure::Unused
            || self.pressure_memory != Pressure::Unused
            || self.pressure_io != Pressure::Unused
    }

    /// Writes every level into `view`; attributes the readings could not
    /// produce stay absent.
    pub fn write(&self, view: &mut View) {
        view.set(key::CPU_CORES, [self.cpu_cores.as_str()]);
        match self.io_rate {
            Some(rate) => {
                view.set(key::IO_RATE, [rate.as_str()]);
                view.set(key::IO_DIRECTION, self.io_direction.map(|value| value.as_str()));
                view.set(key::IO_PATTERN, self.io_pattern.map(|value| value.as_str()));
            }
            None => {
                view.remove(key::IO_RATE);
                view.remove(key::IO_DIRECTION);
                view.remove(key::IO_PATTERN);
            }
        }
        view.set(key::MEM_GROWTH, self.mem_growth.map(|value| value.as_str()));
        view.set(key::PRESSURE_CPU, [self.pressure_cpu.as_str()]);
        view.set(key::PRESSURE_MEMORY, [self.pressure_memory.as_str()]);
        view.set(key::PRESSURE_IO, [self.pressure_io.as_str()]);
    }
}

impl GpuLevels {
    /// Quantises the summed utilisation of a subject.
    pub fn of(usage: &GpuUsage, thresholds: &Thresholds) -> Self {
        Self {
            render: gpu_level(usage.render, thresholds),
            decode: gpu_level(usage.decode, thresholds),
            compute: gpu_level(usage.compute, thresholds),
        }
    }

    /// Writes the three levels into `view`.
    pub fn write(&self, view: &mut View) {
        view.set(key::GPU_RENDER, [self.render.as_str()]);
        view.set(key::GPU_DECODE, [self.decode.as_str()]);
        view.set(key::GPU_COMPUTE, [self.compute.as_str()]);
    }
}

/// The level of one engine class at a utilisation from `0.0` to `1.0`.
pub fn gpu_level(usage: f64, thresholds: &Thresholds) -> GpuLevel {
    if usage < thresholds.gpu_active {
        GpuLevel::Idle
    } else if usage < thresholds.gpu_busy {
        GpuLevel::Active
    } else {
        GpuLevel::Busy
    }
}

/// The utilisation of one engine class for one task.
///
/// The first reading only sets the baseline. Each later reading whose
/// counter grew by at least [`MIN_GPU_DELTA_NS`] sets the utilisation to the
/// growth divided by the interval and the number of engines of the class,
/// cut to `0.0..=1.0`. A smaller growth changes nothing, so that it is
/// counted with a later reading instead of being lost. A counter that went
/// down reports `0.0` and leaves the baseline at the largest value seen,
/// from which the next counted reading has to grow again.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EngineTrack {
    largest_ns: u64,
    at_us: Option<u64>,
    usage: f64,
}

impl EngineTrack {
    /// A track that has seen no reading.
    pub fn new() -> Self {
        Self {
            largest_ns: 0,
            at_us: None,
            usage: 0.0,
        }
    }

    /// Whether a baseline exists, which means the task held DRM file
    /// descriptors at the last reading.
    pub fn holds_fds(&self) -> bool {
        self.at_us.is_some()
    }

    /// The utilisation of the last counted reading.
    pub fn usage(&self) -> f64 {
        self.usage
    }

    /// Records a reading of `active_ns` nanoseconds for `capacity` identical
    /// engines, taken at `now_us`.
    ///
    /// A reading at the same microsecond as the baseline has no interval to
    /// divide by, and a capacity of `0` has no share to compute; both change
    /// nothing and are not made the new baseline.
    pub fn observe(&mut self, active_ns: u64, capacity: u32, now_us: u64) {
        let Some(at_us) = self.at_us else {
            self.largest_ns = active_ns;
            self.at_us = Some(now_us);
            return;
        };
        if active_ns < self.largest_ns {
            self.usage = 0.0;
            return;
        }
        let growth_ns = active_ns - self.largest_ns;
        if growth_ns < MIN_GPU_DELTA_NS || capacity == 0 || now_us <= at_us {
            return;
        }
        let interval_ns = (now_us - at_us) as f64 * 1000.0;
        self.usage = (growth_ns as f64 / interval_ns / f64::from(capacity)).clamp(0.0, 1.0);
        self.largest_ns = active_ns;
        self.at_us = Some(now_us);
    }

    /// Forgets the baseline and the utilisation, for a task that no longer
    /// holds DRM file descriptors.
    pub fn release(&mut self) {
        self.largest_ns = 0;
        self.at_us = None;
        self.usage = 0.0;
    }
}

impl Default for EngineTrack {
    fn default() -> Self {
        Self::new()
    }
}

/// The three engine classes of one task.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GpuTrack {
    /// Rendering engines.
    pub render: EngineTrack,
    /// Video decode engines.
    pub decode: EngineTrack,
    /// Compute engines.
    pub compute: EngineTrack,
}

impl GpuTrack {
    /// A track that has seen no reading.
    pub fn new() -> Self {
        Self {
            render: EngineTrack::new(),
            decode: EngineTrack::new(),
            compute: EngineTrack::new(),
        }
    }

    /// Whether the task held DRM file descriptors at the last reading.
    pub fn holds_fds(&self) -> bool {
        self.render.holds_fds()
    }

    /// The utilisation of each engine class.
    pub fn usage(&self) -> GpuUsage {
        GpuUsage {
            render: self.render.usage(),
            decode: self.decode.usage(),
            compute: self.compute.usage(),
        }
    }

    /// Records one reading taken at `now_us`.
    pub fn observe(&mut self, counters: &GpuCounters, now_us: u64) {
        let GpuCounters {
            render,
            decode,
            compute,
        } = *counters;
        self.render.observe(render.active_ns, render.capacity, now_us);
        self.decode.observe(decode.active_ns, decode.capacity, now_us);
        self.compute.observe(compute.active_ns, compute.capacity, now_us);
    }

    /// Forgets everything, for a task that no longer holds DRM file
    /// descriptors.
    pub fn release(&mut self) {
        self.render.release();
        self.decode.release();
        self.compute.release();
    }
}

impl Default for GpuTrack {
    fn default() -> Self {
        Self::new()
    }
}

/// Sums utilisation over tasks and cuts every class to `1.0`: a subject
/// cannot be busier than its engines.
pub fn sum_usage(usages: impl IntoIterator<Item = GpuUsage>) -> GpuUsage {
    let mut total = GpuUsage {
        render: 0.0,
        decode: 0.0,
        compute: 0.0,
    };
    for usage in usages {
        total.render += usage.render;
        total.decode += usage.decode;
        total.compute += usage.compute;
    }
    total.render = total.render.min(1.0);
    total.decode = total.decode.min(1.0);
    total.compute = total.compute.min(1.0);
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use wident_model::EngineCounters;
    use wident_rules::RuleSet;

    fn thresholds() -> Thresholds {
        *RuleSet::builtin().0.thresholds()
    }

    fn stat(usage_usec: u64, memory_current: Option<u64>, io: Option<IoStat>) -> CgroupStat {
        CgroupStat {
            cpu_usage_usec: usage_usec,
            cpu_some_total_usec: 0,
            cpu_full_total_usec: 0,
            io_some_total_usec: 0,
            io_full_total_usec: 0,
            mem_some_total_usec: 0,
            mem_full_total_usec: 0,
            memory_current,
            io,
        }
    }

    fn io(rbytes: u64, wbytes: u64, rios: u64, wios: u64) -> IoStat {
        IoStat {
            rbytes,
            wbytes,
            rios,
            wios,
        }
    }

    /// One second in the unit of a timestamp.
    const SECOND: u64 = 1_000_000;
    /// One second in the unit of a GPU counter.
    const SECOND_NS: u64 = 1_000_000_000;

    #[test]
    fn rates_follow_the_interval_that_really_passed() {
        let before = stat(0, Some(0), Some(io(0, 0, 0, 0)));
        // Two cores busy, 40 MB written in requests of about 100 KiB.
        let after = stat(4 * SECOND, Some(0), Some(io(0, 40_000_000, 0, 400)));
        let whole = levels(&before, &after, 2 * SECOND, &thresholds()).expect("rates");
        assert_eq!(whole.cpu_cores, Cores::Multi);
        assert_eq!(whole.io_rate, Some(Rate::Heavy));
        assert_eq!(whole.io_direction, Some(Direction::Write));
        assert_eq!(whole.io_pattern, Some(Pattern::Sequential));
        assert_eq!(whole.mem_growth, Some(Growth::Unused));
        assert!(whole.is_active());

        // The same counters read 4 s later describe half the load.
        let half = levels(&before, &after, 4 * SECOND, &thresholds()).expect("rates");
        assert_eq!(half.cpu_cores, Cores::Single);
        assert_eq!(half.io_rate, Some(Rate::Heavy));
        // Read 8 s later, a quarter.
        let quarter = levels(&before, &after, 8 * SECOND, &thresholds()).expect("rates");
        assert_eq!(quarter.io_rate, Some(Rate::Light));
        assert_eq!(quarter.io_direction, Some(Direction::Write));
    }

    #[test]
    fn thresholds_are_lower_bounds() {
        let t = thresholds();
        let classify = |cores: f64| {
            levels(
                &stat(0, None, None),
                &stat((cores * 1000.0 * 1_000_000.0) as u64, None, None),
                1000 * SECOND,
                &t,
            )
            .expect("rates")
            .cpu_cores
        };
        assert_eq!(classify(0.009), Cores::Unused);
        assert_eq!(classify(0.010), Cores::Single);
        assert_eq!(classify(1.999), Cores::Single);
        assert_eq!(classify(2.0), Cores::Multi);

        let rate = |megabytes: f64| {
            levels(
                &stat(0, None, Some(io(0, 0, 0, 0))),
                &stat(0, None, Some(io(0, (megabytes * 1_000_000.0) as u64, 1, 0))),
                SECOND,
                &t,
            )
            .expect("rates")
            .io_rate
        };
        assert_eq!(rate(0.999), Some(Rate::Unused));
        assert_eq!(rate(1.0), Some(Rate::Light));
        assert_eq!(rate(9.999), Some(Rate::Light));
        assert_eq!(rate(10.0), Some(Rate::Heavy));
    }

    #[test]
    fn direction_needs_a_dominant_share_and_pattern_a_request_size() {
        let t = thresholds();
        let kind = |read: u64, written: u64, requests: u64| {
            let quantised = levels(
                &stat(0, None, Some(io(0, 0, 0, 0))),
                &stat(0, None, Some(io(read, written, requests, 0))),
                SECOND,
                &t,
            )
            .expect("rates");
            (quantised.io_direction, quantised.io_pattern)
        };
        // 40 MB/s in each direction is mixed.
        assert_eq!(kind(40_000_000, 40_000_000, 800), (Some(Direction::Mixed), Some(Pattern::Sequential)));
        // 34 of 40 is 85 %.
        assert_eq!(kind(34_000_000, 6_000_000, 400), (Some(Direction::Read), Some(Pattern::Sequential)));
        assert_eq!(kind(6_000_000, 34_000_000, 400), (Some(Direction::Write), Some(Pattern::Sequential)));
        // Exactly the share is not above it.
        assert_eq!(kind(32_000_000, 8_000_000, 400), (Some(Direction::Mixed), Some(Pattern::Sequential)));
        // 10 MB in 2000 requests of 4 KiB: heavy and random.
        assert_eq!(kind(10_000_000, 0, 2000), (Some(Direction::Read), Some(Pattern::Random)));
        // 63 KiB per request is random, 64 KiB is sequential.
        assert_eq!(kind(63 * 1024 * 400, 0, 400).1, Some(Pattern::Random));
        assert_eq!(kind(64 * 1024 * 400, 0, 400).1, Some(Pattern::Sequential));
        // IO without a completed request has a direction but no request size.
        assert_eq!(kind(2_000_000, 0, 0), (Some(Direction::Read), None));
    }

    #[test]
    fn io_without_a_rate_has_no_kind() {
        let t = thresholds();
        let mut view = View::new();
        for bytes in [0, 500_000] {
            let quantised = levels(
                &stat(0, None, Some(io(0, 0, 0, 0))),
                &stat(0, None, Some(io(bytes, 0, 1, 0))),
                SECOND,
                &t,
            )
            .expect("rates");
            assert_eq!(quantised.io_rate, Some(Rate::Unused));
            assert_eq!((quantised.io_direction, quantised.io_pattern), (None, None));
            quantised.write(&mut view);
            assert_eq!(view.get(key::IO_RATE).first().map(String::as_str), Some("none"));
            assert!(view.get(key::IO_DIRECTION).is_empty());
            assert!(view.get(key::IO_PATTERN).is_empty());
        }
    }

    #[test]
    fn pressure_and_memory_growth_are_shares_and_slopes() {
        let t = thresholds();
        let before = stat(0, Some(0), None);
        let mut after = before;
        // 0.9 % stalled on CPU, 1 % on memory, 10 % on IO.
        after.cpu_some_total_usec = 9_000;
        after.mem_some_total_usec = 10_000;
        after.io_some_total_usec = 100_000;
        // 10 MB in a second: growing.
        after.memory_current = Some(10_000_000);
        let rising = levels(&before, &after, SECOND, &t).expect("rates");
        assert_eq!(rising.pressure_cpu, Pressure::Unused);
        assert_eq!(rising.pressure_memory, Pressure::Partial);
        assert_eq!(rising.pressure_io, Pressure::High);
        assert_eq!(rising.mem_growth, Some(Growth::Fast));
        assert!(rising.is_active(), "stalled counts as activity");

        // Memory that falls is not growing.
        let falling = levels(&after, &before, SECOND, &t).expect("rates");
        assert_eq!(falling.mem_growth, Some(Growth::Unused));
        assert_eq!(falling.pressure_cpu, Pressure::Unused);
    }

    #[test]
    fn readings_closer_than_the_minimum_interval_produce_nothing() {
        let before = stat(0, Some(0), Some(io(0, 0, 0, 0)));
        let after = stat(SECOND, Some(0), Some(io(0, 0, 0, 0)));
        assert_eq!(levels(&before, &after, MIN_INTERVAL_US - 1, &thresholds()), None);
        assert_eq!(levels(&before, &after, 0, &thresholds()), None);
        let just = levels(&before, &after, MIN_INTERVAL_US, &thresholds()).expect("rates");
        assert_eq!(just.cpu_cores, Cores::Multi);
    }

    #[test]
    fn attributes_are_absent_where_the_readings_cannot_produce_them() {
        let t = thresholds();
        let before = stat(0, None, None);
        let after = stat(0, None, None);
        let bare = levels(&before, &after, SECOND, &t).expect("rates");
        assert_eq!(bare.io_rate, None);
        assert_eq!(bare.mem_growth, None);
        assert_eq!(bare.pressure_io, Pressure::Unused);
        assert!(!bare.is_active());

        // io.stat appearing between two readings is not a regression.
        assert!(!counters_regressed(&before, &after));
        let mut view = View::new();
        bare.write(&mut view);
        assert!(view.get(key::IO_RATE).is_empty());
        assert!(view.get(key::MEM_GROWTH).is_empty());
        assert_eq!(view.get(key::CPU_CORES).first().map(String::as_str), Some("none"));
        assert_eq!(view.get(key::PRESSURE_MEMORY).first().map(String::as_str), Some("none"));

        let full = levels(
            &stat(0, Some(0), Some(io(0, 0, 0, 0))),
            &stat(3 * SECOND, Some(20_000_000), Some(io(50_000_000, 0, 100, 0))),
            SECOND,
            &t,
        )
        .expect("rates");
        let mut view = View::new();
        full.write(&mut view);
        assert_eq!(view.get(key::CPU_CORES).first().map(String::as_str), Some("multi"));
        assert_eq!(view.get(key::IO_RATE).first().map(String::as_str), Some("heavy"));
        assert_eq!(view.get(key::IO_DIRECTION).first().map(String::as_str), Some("read"));
        assert_eq!(view.get(key::IO_PATTERN).first().map(String::as_str), Some("sequential"));
        assert_eq!(view.get(key::MEM_GROWTH).first().map(String::as_str), Some("fast"));
    }

    #[test]
    fn a_counter_that_went_down_is_a_regression_except_for_memory() {
        let base = stat(1_000, Some(5_000), Some(io(1_000, 1_000, 10, 10)));
        assert!(!counters_regressed(&base, &stat(1_000, Some(0), Some(io(1_000, 1_000, 10, 10)))));
        assert!(counters_regressed(&base, &stat(999, Some(5_000), Some(io(1_000, 1_000, 10, 10)))));
        let mut rolled = base;
        rolled.io = Some(io(1_000, 1_000, 10, 9));
        assert!(counters_regressed(&base, &rolled));
        let mut busy = base;
        busy.cpu_some_total_usec = 50;
        busy.mem_full_total_usec = 7;
        assert!(!counters_regressed(&base, &busy), "a counter that grew is fine");
        let mut stalled = busy;
        stalled.cpu_some_total_usec = 49;
        assert!(counters_regressed(&busy, &stalled));
        let mut wrapped = stalled;
        wrapped.io = None;
        assert!(counters_regressed(&busy, &wrapped), "the other counters still went down");
    }

    #[test]
    fn gpu_levels_are_quantised_from_the_summed_utilisation() {
        let t = thresholds();
        let usage = |render: f64| GpuUsage {
            render,
            decode: 0.1,
            compute: 0.0,
        };
        let level = |render: f64| GpuLevels::of(&usage(render), &t).render;
        assert_eq!(level(0.0), GpuLevel::Idle);
        assert_eq!(level(0.049), GpuLevel::Idle);
        assert_eq!(level(0.05), GpuLevel::Active);
        assert_eq!(level(0.249), GpuLevel::Active);
        assert_eq!(level(0.25), GpuLevel::Busy);
        assert_eq!(level(1.0), GpuLevel::Busy);

        let mut view = View::new();
        GpuLevels::of(&usage(0.9), &t).write(&mut view);
        assert_eq!(view.get(key::GPU_RENDER).first().map(String::as_str), Some("busy"));
        assert_eq!(view.get(key::GPU_DECODE).first().map(String::as_str), Some("active"));
        assert_eq!(view.get(key::GPU_COMPUTE).first().map(String::as_str), Some("idle"));
    }

    #[test]
    fn a_gpu_engine_is_a_share_of_the_interval_and_the_engines() {
        let mut track = EngineTrack::new();
        assert!(!track.holds_fds());
        // The first reading is only a baseline.
        track.observe(7 * SECOND_NS, 1, 0);
        assert!(track.holds_fds());
        assert_eq!(track.usage(), 0.0);
        // 500 ms of work in a second on one engine.
        track.observe(7 * SECOND_NS + 500_000_000, 1, SECOND);
        assert_eq!(track.usage(), 0.5);
        // The same work on four engines is a quarter of the capacity.
        track.observe(8 * SECOND_NS, 4, 2 * SECOND);
        assert_eq!(track.usage(), 0.125);
        // More work than the interval on one engine is cut to 1.0.
        track.observe(12 * SECOND_NS, 1, 3 * SECOND);
        assert_eq!(track.usage(), 1.0);
    }

    #[test]
    fn a_small_gpu_growth_is_kept_for_the_next_reading() {
        let mut track = EngineTrack::new();
        track.observe(0, 1, 0);
        track.observe(40_000_000, 1, SECOND);
        assert_eq!(track.usage(), 0.0, "40 ms change nothing");
        track.observe(120_000_000, 1, 2 * SECOND);
        // The 120 ms counted were measured over the two seconds since the
        // baseline, not over the last second alone.
        assert!((track.usage() - 0.06).abs() < 1e-9);
        track.observe(120_000_000 + MIN_GPU_DELTA_NS - 1, 1, 3 * SECOND);
        assert!((track.usage() - 0.06).abs() < 1e-9);
    }

    #[test]
    fn a_gpu_counter_that_went_down_reports_zero_and_keeps_its_largest_value() {
        let mut track = EngineTrack::new();
        track.observe(SECOND_NS, 1, 0);
        track.observe(2 * SECOND_NS, 1, SECOND);
        assert_eq!(track.usage(), 1.0);
        // A client closed and the sum fell: this reading is idle.
        track.observe(500_000_000, 1, 2 * SECOND);
        assert_eq!(track.usage(), 0.0);
        // The baseline is still the largest value seen, so the counter has
        // to grow past it before anything is counted again.
        track.observe(900_000_000, 1, 3 * SECOND);
        assert_eq!(track.usage(), 0.0);
        track.observe(3 * SECOND_NS, 1, 2 * SECOND);
        assert_eq!(track.usage(), 1.0);
    }

    #[test]
    fn a_reading_at_the_same_microsecond_or_without_capacity_changes_nothing() {
        let mut track = EngineTrack::new();
        track.observe(0, 1, 5 * SECOND);
        track.observe(SECOND_NS, 1, 5 * SECOND);
        assert_eq!(track.usage(), 0.0, "no interval to divide by");
        track.observe(0, 0, 9 * SECOND);
        track.observe(4 * SECOND_NS, 0, 9 * SECOND + 1);
        assert_eq!(track.usage(), 0.0, "no capacity to share");

        // The baseline stayed where it was set, 5 s in: 5 s of work over the
        // 5 s since then, on two engines.
        track.observe(5 * SECOND_NS, 2, 10 * SECOND);
        assert_eq!(track.usage(), 0.5);
    }

    #[test]
    fn a_released_track_starts_over() {
        let mut track = EngineTrack::new();
        track.observe(0, 1, 0);
        track.observe(2 * SECOND_NS, 1, SECOND);
        assert_eq!(track.usage(), 1.0);
        track.release();
        assert!(!track.holds_fds());
        assert_eq!(track.usage(), 0.0);
        track.observe(9 * SECOND_NS, 1, 2 * SECOND);
        assert_eq!(track.usage(), 0.0, "a first reading is only a baseline");
    }

    #[test]
    fn a_track_covers_the_three_engine_classes() {
        let counters = |render: u64, decode: u64, compute: u64| {
            let engine = |active_ns| EngineCounters {
                active_ns,
                capacity: 1,
            };
            GpuCounters {
                render: engine(render),
                decode: engine(decode),
                compute: engine(compute),
            }
        };
        let mut track = GpuTrack::new();
        assert!(!track.holds_fds());
        track.observe(&counters(0, 0, 0), 0);
        assert!(track.holds_fds());
        track.observe(&counters(500_000_000, 0, 100_000_000), SECOND);
        assert_eq!(
            track.usage(),
            GpuUsage {
                render: 0.5,
                decode: 0.0,
                compute: 0.1
            }
        );
        track.release();
        assert!(!track.holds_fds());
        assert_eq!(
            track.usage(),
            GpuUsage {
                render: 0.0,
                decode: 0.0,
                compute: 0.0
            }
        );
    }

    #[test]
    fn utilisation_is_summed_over_tasks_and_cut_at_one() {
        let usage = |render: f64| GpuUsage {
            render,
            decode: render,
            compute: 0.0,
        };
        let total = sum_usage([usage(0.6), usage(0.6), usage(0.0)]);
        assert_eq!(total.render, 1.0);
        assert_eq!(total.decode, 1.0);
        assert_eq!(total.compute, 0.0);
        assert_eq!(sum_usage([usage(0.25), usage(0.25)]).render, 0.5);
        assert_eq!(sum_usage(Vec::new()).render, 0.0);
    }

    #[test]
    fn the_builtin_thresholds_are_what_the_tests_assume() {
        let t = thresholds();
        assert_eq!((t.cpu_idle_cores, t.cpu_multi_cores), (0.01, 2.0));
        assert_eq!((t.io_light_mb_s, t.io_heavy_mb_s, t.io_direction_share), (1.0, 10.0, 0.8));
        assert_eq!(t.io_sequential_kib, 64.0);
        assert_eq!(t.mem_grow_mb_s, 10.0);
        assert_eq!((t.gpu_active, t.gpu_busy), (0.05, 0.25));
        assert_eq!((t.psi_some_pct, t.psi_high_pct), (1.0, 10.0));
    }
}
