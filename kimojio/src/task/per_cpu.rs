// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::ptr;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

use rustix::thread::{CpuSet, sched_getaffinity, sched_setaffinity};

use super::{TaskState, TaskStateCell};
use crate::current_cpu_id;

struct Slot {
    owner: AtomicUsize,
    state: AtomicPtr<TaskStateCell>,
}

static SLOTS: [Slot; CpuSet::MAX_CPU] = [const {
    Slot {
        owner: AtomicUsize::new(0),
        state: AtomicPtr::new(ptr::null_mut()),
    }
}; CpuSet::MAX_CPU];

// TLS registers cleanup, but is not consulted on a successful lookup.
thread_local! {
    static REGISTRATION: Registration = Registration::new();
}

struct Registration {
    cpu: usize,
}

impl Registration {
    fn new() -> Self {
        let allowed = sched_getaffinity(None).expect("cannot read thread affinity");
        let preferred = current_cpu_id();
        let cpu = (0..SLOTS.len())
            .map(|i| (preferred + i) % SLOTS.len())
            .find(|&cpu| {
                allowed.is_set(cpu)
                    && SLOTS[cpu]
                        .owner
                        .compare_exchange(0, owner(), Ordering::Acquire, Ordering::Relaxed)
                        .is_ok()
            })
            .expect("per-cpu requires a free CPU in the thread's affinity mask");
        let registration = Self { cpu };
        let mut pinned = CpuSet::new();
        pinned.set(cpu);
        sched_setaffinity(None, &pinned).expect("cannot pin kimojio thread");
        let state = Box::new(TaskStateCell::new(TaskState::new()));
        SLOTS[cpu]
            .state
            .store(Box::into_raw(state), Ordering::Relaxed);
        registration
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let slot = &SLOTS[self.cpu];
        let state = slot.state.swap(ptr::null_mut(), Ordering::Relaxed);
        slot.owner.store(0, Ordering::Release);
        if !state.is_null() {
            // SAFETY: Only this registration can remove its Box from the slot.
            unsafe { drop(Box::from_raw(state)) };
        }
    }
}

fn owner() -> usize {
    // SAFETY: pthread_self has no preconditions. Linux pthreads have distinct
    // non-null identities for the lifetime of each thread.
    unsafe { libc::pthread_self() as usize }
}

#[inline(always)]
pub(super) fn current() -> &'static TaskStateCell {
    let slot = &SLOTS[current_cpu_id()];
    let state = if slot.owner.load(Ordering::Relaxed) == owner() {
        slot.state.load(Ordering::Relaxed)
    } else {
        register()
    };
    // SAFETY: Only the owning thread can reach its cell. Its registration
    // keeps the allocation stable until thread exit, just like TASK_STATE.
    unsafe { state.as_ref() }.expect("recursive task state initialization")
}

#[cold]
fn register() -> *mut TaskStateCell {
    REGISTRATION.with(|registration| {
        assert_eq!(
            registration.cpu,
            current_cpu_id(),
            "kimojio thread migrated"
        );
        SLOTS[registration.cpu].state.load(Ordering::Relaxed)
    })
}
