// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(feature = "per-cpu")]

use kimojio::{current_cpu_id, task::TaskState};
use rustix::thread::{CpuSet, sched_getaffinity, sched_setaffinity};

#[test]
fn pinned_state_is_exclusive_and_reusable_after_exit() {
    let allowed = sched_getaffinity(None).unwrap();
    let cpu = std::thread::spawn(|| {
        let state = TaskState::get();
        let cpu = current_cpu_id();
        assert_eq!(sched_getaffinity(None).unwrap().count(), 1);
        assert_eq!(state.thread_id, std::thread::current().id());
        // The child inherits the single-CPU affinity mask.
        assert!(
            std::thread::spawn(|| drop(TaskState::get()))
                .join()
                .is_err()
        );
        cpu
    })
    .join()
    .unwrap();
    let mut pinned = CpuSet::new();
    pinned.set(cpu);
    sched_setaffinity(None, &pinned).unwrap();
    assert_eq!(TaskState::get().thread_id, std::thread::current().id());

    if let Some(other) = (0..CpuSet::MAX_CPU).find(|&id| id != cpu && allowed.is_set(id)) {
        let mut moved = CpuSet::new();
        moved.set(other);
        sched_setaffinity(None, &moved).unwrap();
        assert!(std::panic::catch_unwind(TaskState::get).is_err());
        sched_setaffinity(None, &pinned).unwrap();
        assert_eq!(TaskState::get().thread_id, std::thread::current().id());
    }
}
