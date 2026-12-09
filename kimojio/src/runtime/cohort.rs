// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::{
    cell::Cell,
    rc::{Rc, Weak},
};

use crate::{ChannelError, oneshot, task::TaskState, task_state_cell::TaskStateCellRef};

#[derive(Clone, Copy)]
pub(crate) enum Placement {
    Inline,
    Worker,
}

type Request = dyn Fn(Placement);

#[derive(Default)]
pub(crate) struct CohortJobs(Vec<Weak<Request>>);

impl CohortJobs {
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// At the end of the current cohort, start worker work or return it to its task
/// for inline execution. Dropping this future before dispatch cancels the request.
pub(crate) async fn schedule<T: 'static>(
    place: impl FnOnce(Placement) -> T + 'static,
) -> Result<T, ChannelError> {
    let (send, receive) = oneshot();
    let request = Cell::new(Some((send, place)));
    let request: Rc<Request> = Rc::new(move |placement| {
        let (send, place) = request.take().unwrap();
        let _ = send.send(place(placement));
    });
    TaskState::get().cohort_jobs.0.push(Rc::downgrade(&request));
    let result = receive.recv().await;
    drop(request);
    result
}

pub(super) fn dispatch(mut state: TaskStateCellRef<'_>) -> TaskStateCellRef<'_> {
    let busy = state.any_ready() || state.has_io_to_service();
    let mut jobs = std::mem::take(&mut state.cohort_jobs.0);
    let cell = state.into_inner();
    let mut local = None;
    for request in jobs.drain(..) {
        if let Some(request) = request.upgrade() {
            if !busy && local.is_none() {
                local = Some(request);
            } else {
                request(Placement::Worker);
            }
        }
    }
    if let Some(request) = local {
        request(Placement::Inline);
    }
    let mut state = cell.borrow_mut();
    if state.cohort_jobs.0.is_empty() {
        state.cohort_jobs.0 = jobs;
    }
    state
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operations;
    use futures::{join, poll};

    #[crate::test]
    async fn idle_cohort_places_workers_before_one_inline_job() {
        operations::nop().await.unwrap();
        let placed = Rc::new(Cell::new(0));
        let first = {
            let placed = placed.clone();
            schedule(move |placement| {
                assert!(matches!(placement, Placement::Inline));
                assert_eq!(placed.get(), 3);
            })
        };
        let worker = || {
            let placed = placed.clone();
            schedule(move |placement| {
                assert!(matches!(placement, Placement::Worker));
                placed.set(placed.get() + 1);
            })
        };
        let (a, b, c, d) = join!(first, worker(), worker(), worker());
        a.unwrap();
        b.unwrap();
        c.unwrap();
        d.unwrap();
    }

    #[crate::test]
    async fn ready_tasks_or_unsubmitted_io_leave_no_inline_slot() {
        let worker = || {
            schedule(|placement| {
                assert!(matches!(placement, Placement::Worker));
            })
        };
        let (a, b, ()) = join!(worker(), worker(), operations::yield_io());
        a.unwrap();
        b.unwrap();
        let (a, b, ()) = join!(worker(), worker(), operations::yield_cpu());
        a.unwrap();
        b.unwrap();
        let (a, b, io) = join!(worker(), worker(), operations::nop());
        a.unwrap();
        b.unwrap();
        io.unwrap();
    }

    #[crate::test]
    async fn canceled_request_does_not_take_the_inline_slot() {
        operations::nop().await.unwrap();
        let mut canceled = Box::pin(schedule(|_| panic!("canceled request was dispatched")));
        assert!(poll!(canceled.as_mut()).is_pending());
        drop(canceled);
        let placement = schedule(|placement| placement).await.unwrap();
        assert!(matches!(placement, Placement::Inline));
    }
}
