// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Deliver a bounded batch of notifications before running ready tasks.
use kimojio_uring::{Handler, Id, Ring, Submitter, Wait, executor, receipt};

#[derive(Default)]
struct Scheduler {
    tasks: executor::Contexts<usize>,
    ready: Vec<usize>,
}

impl Handler for Scheduler {
    fn receipt_ready(&mut self, _: &mut Submitter<'_>, id: Id, _: receipt::Completion) {
        self.ready.push(self.tasks.take(id).unwrap());
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut ring = Ring::new(8)?;
    let mut scheduler = Scheduler::default();
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let (plan, result) = receipt::nop().split();
        let id = executor::admit(&mut ring, plan?, None)?;
        scheduler.tasks.insert(id, tasks.len());
        tasks.push(result);
    }

    while !ring.is_idle() {
        if ring.ready() == 0 {
            ring.enter(Wait::One)?;
        } else if ring.needs_enter() {
            ring.enter(Wait::Poll)?;
        }
        for _ in 0..4 {
            if ring.dispatch_one(&mut scheduler)?.is_none() {
                break;
            }
        }
        for task in scheduler.ready.drain(..) {
            tasks[task].try_take().unwrap()?;
            println!("task {task} completed");
        }
    }
    assert!(tasks.iter().all(receipt::Receipt::is_taken));
    Ok(())
}
