// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::ptr;
use std::sync::atomic::{AtomicPtr, Ordering};

use rustix::thread::{CpuSet, sched_getaffinity, sched_setaffinity};

use super::{TaskState, TaskStateCell};
use crate::current_cpu_id;

static SLOTS: [AtomicPtr<TaskStateCell>; CpuSet::MAX_CPU] =
    [const { AtomicPtr::new(ptr::null_mut()) }; CpuSet::MAX_CPU];

// TLS holds only the CPU reservation, never the task state or its address.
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
        let address = Box::into_raw(Box::new(TaskStateCell::new(TaskState::new())));
        let cpu = (0..SLOTS.len())
            .map(|i| (preferred + i) % SLOTS.len())
            .find(|&cpu| {
                allowed.is_set(cpu)
                    && SLOTS[cpu]
                        .compare_exchange(
                            ptr::null_mut(),
                            address,
                            Ordering::AcqRel,
                            Ordering::Relaxed,
                        )
                        .is_ok()
            })
            .unwrap_or_else(|| {
                // SAFETY: No slot took ownership of the allocation.
                unsafe { drop(Box::from_raw(address)) };
                panic!("per-cpu requires a free CPU in the thread's affinity mask");
            });
        let registration = Self { cpu };
        let mut pinned = CpuSet::new();
        pinned.set(cpu);
        sched_setaffinity(None, &pinned).expect("cannot pin kimojio thread");
        registration
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let state = SLOTS[self.cpu].swap(ptr::null_mut(), Ordering::Release);
        // SAFETY: Only this registration can remove its Box from the slot.
        unsafe { drop(Box::from_raw(state)) };
    }
}

#[inline(always)]
pub(super) fn current() -> &'static TaskStateCell {
    let registered = REGISTRATION.with(|registration| registration.cpu);
    let cpu = current_cpu_id();
    assert_eq!(registered, cpu, "kimojio thread migrated");
    // SAFETY: Registration exclusively owns this CPU's allocation until
    // thread exit. Safe callers can change affinity, hence the check above.
    unsafe { &*SLOTS[cpu].load(Ordering::Relaxed) }
}
