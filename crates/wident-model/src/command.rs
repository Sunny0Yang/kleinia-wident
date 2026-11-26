// SPDX-License-Identifier: Apache-2.0
//! Commands: the only way the pure core asks the outside world for data.
//!
//! The core reacts to every event with zero or more commands. A command is
//! either a request whose answer arrives later as an event, or a request to
//! arm a pressure trigger. Commands are never serialized: a replayed trace
//! already contains the answers, so a replay simply drops them.

use super::event::{PressureScope, TaskId};
use super::Manager;

/// A request the core issues to the signal sources.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Read `cgroup.procs` of a unit; answered by
    /// [`Event::TaskList`](super::Event::TaskList).
    ListTasks {
        /// Manager owning the unit.
        manager: Manager,
        /// Unit name.
        unit: String,
    },
    /// Identify processes that are not in the task table yet. For each pid
    /// the source opens a pid file descriptor first, so the pid cannot be
    /// recycled while it is being examined, and then reports
    /// [`Event::TaskSeen`](super::Event::TaskSeen). A pid that no longer
    /// exists is silently skipped.
    InspectPids {
        /// Thread-group ids to examine.
        pids: Vec<u32>,
    },
    /// Read the cgroup counters of a unit; answered by
    /// [`Event::Sample`](super::Event::Sample).
    Sample {
        /// Manager owning the unit.
        manager: Manager,
        /// Unit name.
        unit: String,
    },
    /// Read the DRM file-descriptor info of tasks known to hold one;
    /// answered by [`Event::Gpu`](super::Event::Gpu) or
    /// [`Event::GpuGone`](super::Event::GpuGone).
    SampleGpu {
        /// Tasks to read.
        tasks: Vec<TaskId>,
    },
    /// Find out which DRM file descriptors a task holds now; answered like
    /// [`Command::SampleGpu`]. This walks the task's descriptor table and is
    /// therefore issued rarely.
    RefreshGpuFds {
        /// Tasks to scan.
        tasks: Vec<TaskId>,
    },
    /// Arm a pressure trigger; every firing is reported as
    /// [`Event::Pressure`](super::Event::Pressure). Arming a scope that is
    /// already armed does nothing.
    WatchPressure {
        /// Trigger to arm.
        scope: PressureScope,
    },
    /// Disarm a pressure trigger.
    UnwatchPressure {
        /// Trigger to disarm.
        scope: PressureScope,
    },
    /// Look up a desktop entry; answered by
    /// [`Event::DesktopInfo`](super::Event::DesktopInfo).
    LookupDesktop {
        /// Desktop-entry id without the `.desktop` suffix.
        desktop_id: String,
    },
    /// Look up the package owning a file; answered by
    /// [`Event::RpmOwner`](super::Event::RpmOwner).
    LookupRpm {
        /// Absolute path of the file.
        path: String,
    },
}

impl Command {
    /// Short name for logs and statistics.
    pub fn name(&self) -> &'static str {
        match self {
            Self::ListTasks { .. } => "list_tasks",
            Self::InspectPids { .. } => "inspect_pids",
            Self::Sample { .. } => "sample",
            Self::SampleGpu { .. } => "sample_gpu",
            Self::RefreshGpuFds { .. } => "refresh_gpu_fds",
            Self::WatchPressure { .. } => "watch_pressure",
            Self::UnwatchPressure { .. } => "unwatch_pressure",
            Self::LookupDesktop { .. } => "lookup_desktop",
            Self::LookupRpm { .. } => "lookup_rpm",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_names_are_unique_and_snake_case() {
        let commands = [
            Command::ListTasks { manager: Manager::System, unit: String::new() },
            Command::InspectPids { pids: vec![] },
            Command::Sample { manager: Manager::System, unit: String::new() },
            Command::SampleGpu { tasks: vec![] },
            Command::RefreshGpuFds { tasks: vec![] },
            Command::WatchPressure {
                scope: PressureScope::System { resource: super::super::Resource::Cpu },
            },
            Command::UnwatchPressure {
                scope: PressureScope::System { resource: super::super::Resource::Cpu },
            },
            Command::LookupDesktop { desktop_id: String::new() },
            Command::LookupRpm { path: String::new() },
        ];
        let mut names: Vec<&str> = commands.iter().map(Command::name).collect();
        names.sort_unstable();
        let count = names.len();
        names.dedup();
        assert_eq!(names.len(), count);
        assert!(names.iter().all(|name| name.chars().all(|c| c.is_ascii_lowercase() || c == '_')));
    }
}
