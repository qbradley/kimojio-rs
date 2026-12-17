// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::hint::black_box;
use std::time::Instant;

use kimojio::{operations, task::TaskState};
use rustix::thread::{CpuSet, sched_setaffinity};

fn main() {
    let cpu = kimojio::current_cpu_id();
    let mut pinned = CpuSet::new();
    pinned.set(cpu);
    sched_setaffinity(None, &pinned).unwrap();
    kimojio::run(0, async {
        let cpu = kimojio::current_cpu_id();
        let expected = TaskState::get().get_task_count();
        assert_ne!(expected, 0);
        let lookups = 100_000_000;
        let mut total = 0;
        let start = Instant::now();
        for _ in 0..lookups {
            total += black_box(&*TaskState::get()).get_task_count();
        }
        let lookup_ns = start.elapsed().as_nanos() as f64 / lookups as f64;
        assert_eq!(total, expected * lookups);

        let yields = 2_000_000;
        let start = Instant::now();
        for _ in 0..yields {
            operations::yield_io().await;
        }
        let yield_ns = start.elapsed().as_nanos() as f64 / yields as f64;
        assert_eq!(cpu, kimojio::current_cpu_id());
        println!("cpu={cpu} lookup_ns={lookup_ns:.3} yield_ns={yield_ns:.3}");
    })
    .unwrap()
    .unwrap();
}
