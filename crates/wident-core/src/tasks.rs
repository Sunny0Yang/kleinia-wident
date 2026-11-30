// SPDX-License-Identifier: Apache-2.0
//! Thread-group leaders: their identity and the table the core keeps about
//! them.
//!
//! A task is identified by its pid together with its start time in clock
//! ticks since boot. A pid is only reused once its former owner is gone and
//! reaped, so the pair names exactly one process for its whole lifetime. The
//! core therefore never acts on a bare pid: everything it stores, and every
//! request it issues, carries both numbers.
//!
//! The core only keeps tasks it can attribute to a subject. Every task in
//! [`TaskTable`] names that subject in [`Task::subject`], and the subject
//! lists the task back, so the two never disagree about who owns what.

use std::collections::BTreeMap;

use wident_model::TaskId;

/// What the core knows about one thread-group leader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Task {
    /// Identity: pid and start time.
    pub(crate) id: TaskId,
    /// Process name, at most 15 bytes.
    pub(crate) comm: String,
    /// Target of `/proc/<pid>/exe`.
    pub(crate) exe: Option<String>,
    /// Cgroup path as it appears in `/proc/<pid>/cgroup`.
    pub(crate) cgroup: String,
    /// The whitelisted variables found in the task's environment.
    pub(crate) env: BTreeMap<String, String>,
    /// Command line, held for matching only.
    pub(crate) cmdline: Option<String>,
    /// Identifier of the subject the task belongs to.
    pub(crate) subject: String,
    /// When the core first saw the task. The number grows with every task
    /// that is added, so the smallest one names the task seen first.
    pub(crate) first_seen: u64,
}

/// Every task the core tracks, by identity and by pid.
///
/// There is at most one task per pid: a pid names one process at a time, and
/// the start time only tells that process apart from an earlier one that
/// had the same pid. A task that replaces another with the same pid takes
/// its place; the core reports the replaced one back so that it can be
/// detached from its subject.
#[derive(Debug, Default, Clone)]
pub(crate) struct TaskTable {
    tasks: BTreeMap<TaskId, Task>,
    by_pid: BTreeMap<u32, TaskId>,
}

impl TaskTable {
    /// Number of tracked tasks.
    pub(crate) fn len(&self) -> usize {
        self.tasks.len()
    }

    /// The task with that identity.
    pub(crate) fn get(&self, id: &TaskId) -> Option<&Task> {
        self.tasks.get(id)
    }

    /// The task that has that pid, whatever its start time.
    pub(crate) fn with_pid(&self, pid: u32) -> Option<&Task> {
        self.by_pid.get(&pid).and_then(|id| self.tasks.get(id))
    }

    /// Adds a task. The task with the same pid that was in the table before,
    /// if any, is removed and returned.
    pub(crate) fn insert(&mut self, task: Task) -> Option<Task> {
        let replaced = self.remove_pid(task.id.pid);
        self.by_pid.insert(task.id.pid, task.id);
        self.tasks.insert(task.id, task);
        replaced
    }

    /// Removes the task with that identity.
    pub(crate) fn remove(&mut self, id: &TaskId) -> Option<Task> {
        let task = self.tasks.remove(id)?;
        self.by_pid.remove(&task.id.pid);
        Some(task)
    }

    /// Removes the task that has that pid, whatever its start time.
    pub(crate) fn remove_pid(&mut self, pid: u32) -> Option<Task> {
        let id = self.by_pid.remove(&pid)?;
        self.tasks.remove(&id)
    }
}

#[cfg(test)]
mod task_table_tests {
    use super::*;

    fn task(pid: u32, start_ticks: u64, subject: &str, first_seen: u64) -> Task {
        Task {
            id: TaskId {
                pid,
                start_ticks,
            },
            comm: format!("process-{pid}"),
            exe: Some(format!("/usr/bin/process-{pid}")),
            cgroup: format!("/system.slice/{subject}"),
            env: BTreeMap::new(),
            cmdline: None,
            subject: subject.to_owned(),
            first_seen,
        }
    }

    #[test]
    fn a_pid_names_one_task_at_a_time() {
        let mut table = TaskTable::default();
        assert_eq!(table.len(), 0);
        assert_eq!(table.insert(task(10, 1, "a.service", 0)), None);
        assert_eq!(table.insert(task(11, 5, "b.service", 1)), None);
        assert_eq!(table.len(), 2);
        assert_eq!(table.with_pid(10).map(|task| task.id.start_ticks), Some(1));
        assert_eq!(table.with_pid(12), None);

        // The pid was reused: the new task takes its place and the old one
        // is handed back.
        let replaced = table.insert(task(10, 9, "c.service", 2)).expect("the earlier task");
        assert_eq!(replaced.subject, "a.service");
        assert_eq!(table.len(), 2);
        assert_eq!(table.with_pid(10).map(|task| task.subject.as_str()), Some("c.service"));
        assert_eq!(table.get(&TaskId { pid: 10, start_ticks: 1 }), None);
        assert_eq!(
            table.get(&TaskId { pid: 10, start_ticks: 9 }).map(|task| task.first_seen),
            Some(2)
        );
    }

    #[test]
    fn removal_keeps_both_indexes_in_step() {
        let mut table = TaskTable::default();
        table.insert(task(10, 1, "a.service", 0));
        table.insert(task(11, 5, "b.service", 1));
        table.insert(task(12, 5, "b.service", 2));

        assert_eq!(table.remove(&TaskId { pid: 11, start_ticks: 6 }), None, "not this identity");
        assert_eq!(table.remove(&TaskId { pid: 11, start_ticks: 5 }).map(|task| task.subject), Some("b.service".to_owned()));
        assert_eq!(table.with_pid(11), None);
        assert_eq!(table.remove_pid(11), None);

        assert_eq!(table.remove_pid(12).map(|task| task.id.pid), Some(12));
        table.insert(task(10, 7, "d.service", 3));
        assert_eq!(table.remove_pid(10).map(|task| task.id.start_ticks), Some(7));
        assert_eq!(table.len(), 0);
    }

    #[test]
    fn the_same_identity_reported_again_replaces_its_record() {
        let mut table = TaskTable::default();
        table.insert(task(20, 1, "a.service", 0));
        table.insert(task(10, 4, "b.service", 1));
        // The same identity reported again replaces its record in place.
        assert_eq!(
            table.insert(task(10, 4, "b.service", 9)).map(|task| task.first_seen),
            Some(1)
        );
        assert_eq!(table.get(&TaskId { pid: 10, start_ticks: 4 }).map(|task| task.first_seen), Some(9));
        assert_eq!(table.len(), 2);
    }
}
