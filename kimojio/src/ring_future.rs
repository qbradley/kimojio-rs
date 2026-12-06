// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
//! RingFuture implements a Future that is completed
//! via I/O URing .
//!
//! It is generic on the return type via the `MakeResult` trait
//! and a closure that creates the `Entry` which corresponds to
//! the I/O URing SQE.
//!
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};
use std::time::Duration;
#[cfg(feature = "tls")]
use std::{any::Any, cell::RefCell, ptr::NonNull};

use rustix::fd::FromRawFd;
use rustix::io_uring::io_uring_user_data;
use rustix_uring::opcode;
use rustix_uring::squeue::Flags;
use rustix_uring::types::Timespec;

use crate::io_type::IOType;
use crate::operations::IsIoPoll;
use crate::runtime::submit_and_complete_io;
use crate::tracing::Events;
use crate::{CompletionResources, CompletionState, Errno, MutInPlaceCell};
pub use rustix::fd::OwnedFd;

use crate::Completion;
use crate::task::{TaskReadyState, TaskState};

#[cfg(feature = "io_uring_cmd")]
use rustix_uring::squeue::Entry128 as SQE;

#[cfg(not(feature = "io_uring_cmd"))]
use rustix_uring::squeue::Entry as SQE;

// Future representing operations which return either 0 or an error value.
// Underlying result type is Result<()> which will contain () or the error
// if the operation failed
pub type UnitFuture<'a> = RingFuture<'a, (), ResultToUnit>;

// Future for operations which return zero or positive on success,
// and a negative value on error.
pub type UsizeFuture<'a> = RingFuture<'a, usize, ResultToUsize>;

// Future for operations which return a zero or positive file descriptor
// on success and negative value on error.
pub type OwnedFdFuture<'a> = RingFuture<'a, OwnedFd, ResultToOwnedFd>;

#[cfg(feature = "io_uring_cmd")]
pub type UringCmdFuture<'a> = RingFuture<'a, [u64; 2], ResultToCqe>;

pub trait MakeResult<T: Unpin>: Unpin {
    fn make_success(value: u32, cqe: &[u64; 2]) -> T;
}

// The outer error means no CQE was observed and the request cannot be returned.
type CompletionResult<T, R> = Result<(Result<T, Errno>, R), Errno>;

pub struct RingFuture<'a, T: Unpin, C: MakeResult<T>> {
    handle: Option<Rc<Completion>>,
    _marker: std::marker::PhantomData<(&'a (), T, C)>,
}

impl<'a, T: Unpin, C: MakeResult<T>> RingFuture<'a, T, C> {
    pub(crate) fn new<Entry: Into<SQE>>(
        entry: Entry,
        fd: i32,
        timeout: Option<Duration>,
        io_type: IOType,
    ) -> Self {
        Self::with_polled(
            entry.into(),
            fd,
            timeout,
            io_type,
            false,
            CompletionResources::None,
        )
    }

    pub(crate) fn with_polled<Entry: Into<SQE>>(
        entry: Entry,
        fd: i32,
        timeout: Option<Duration>,
        io_type: IOType,
        iopoll: bool,
        owned_resources: CompletionResources,
    ) -> Self {
        let entry = Some(entry.into());
        let mut task_state = TaskState::get();
        let task = task_state.current_task.as_ref().unwrap().clone();
        let tag = task_state.get_next_tag();

        let timespec = timeout.map(|timeout| {
            Timespec::new()
                .nsec(timeout.subsec_nanos())
                .sec(timeout.as_secs())
        });

        let handle = task_state.new_completion(Completion {
            state: MutInPlaceCell::new(CompletionState::Idle {
                entry,
                timespec: timespec.is_some(),
            }),
            owned_resources,
            timespec: timespec.unwrap_or_default(),
            tag,
            task_index: task.task_index,
            iopoll,
        });

        task.register_io(&handle);

        let activity_id = task.activity_id.get();
        task_state.write_event(
            task.task_index,
            Events::IoStart {
                io_type,
                tag,
                fd,
                activity_id,
            },
        );

        Self {
            handle: Some(handle),
            _marker: std::marker::PhantomData,
        }
    }

    pub fn cancel(&self) {
        if let Some(handle) = self.handle.as_ref() {
            let mut task_state = TaskState::get();
            handle.cancel(&mut task_state)
        }
    }
}

impl<'a, T: Unpin, C: MakeResult<T>> IsIoPoll for RingFuture<'a, T, C> {
    fn is_io_poll(&self) -> bool {
        if let Some(completion) = self.handle.as_ref() {
            completion.iopoll
        } else {
            false
        }
    }
}

impl<'a, T: Unpin, C: MakeResult<T>> Future for RingFuture<'a, T, C> {
    type Output = Result<T, Errno>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.poll_with(cx, |_| ())
            .map(|result| result.and_then(|(result, ())| result))
    }
}

impl<T: Unpin, C: MakeResult<T>> RingFuture<'_, T, C> {
    // The callback runs only after a real completion, not a fault injected
    // into the future while the kernel can still access the request.
    fn poll_with<R>(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        reclaim: impl FnOnce(&Completion) -> R,
    ) -> Poll<CompletionResult<T, R>> {
        let mut task_state = TaskState::get();

        #[cfg(feature = "fault_injection")]
        if let Some((count, fault)) = &mut task_state.fault {
            if *count > 0 {
                *count -= 1;
            } else {
                let fault = *fault;
                task_state.fault = None;
                return Poll::Ready(Err(fault));
            }
        }

        let task_state_ref = &mut *task_state;
        let task = &task_state_ref.current_task;
        let task = task.as_ref().unwrap();
        let stats = &task_state_ref.stats;
        let trace_buffer = &task_state_ref.trace_buffer;
        let ring = &mut task_state_ref.ring;
        let ring_poll = &mut task_state_ref.ring_poll;
        let handle_ref = &mut self.get_mut().handle;
        let completion = handle_ref
            .as_ref()
            .expect("It is illegal to poll a completed future");

        let tag = completion.tag;
        let result = completion.state.use_mut(|state| match state {
            CompletionState::Idle { entry, timespec } => {
                let activity_id = task.activity_id.get();
                let current_task_state = task.get_state();
                if current_task_state == TaskReadyState::Aborted {
                    // If we were aborted while suspended waiting for I/O, then
                    // this is a good time to detect that and panic.
                    panic!("Task aborted");
                }

                let iopoll = completion.iopoll;
                let (flags, entry_count) = if *timespec {
                    (Flags::IO_LINK, 2)
                } else {
                    (Flags::empty(), 1)
                };

                // this clone will be undone when the CQE is processed and Rc::from_raw is called
                let pool_handle_raw_ptr = Rc::into_raw(completion.clone()) as *mut std::ffi::c_void;
                let user_data = io_uring_user_data::from_ptr(pool_handle_raw_ptr);

                let entries = [
                    #[allow(clippy::useless_conversion)]
                    entry
                        .take()
                        .unwrap()
                        .user_data(user_data)
                        .flags(flags)
                        .into(),
                    // We provide a pointer to the timespec in the Completion,
                    // because this always live longer than the pending I/O.
                    #[allow(clippy::useless_conversion)]
                    opcode::LinkTimeout::new(&completion.timespec)
                        .build()
                        // This conversion is for Entry128 when nvme_passthrue is enabled.
                        .into(),
                ];

                #[cfg(all(test, feature = "tls"))]
                crate::ktls_io::observe_submission(&entries[0]);
                if !iopoll {
                    ring.submit(&entries[0..entry_count]);
                    stats.increment_in_flight_io(entry_count as u64)
                } else {
                    ring_poll.submit(&entries[0..entry_count]);
                    stats.increment_in_flight_io_poll(entry_count as u64)
                };

                *state = CompletionState::Submitted {
                    waker: cx.waker().clone(),
                    activity_id,
                    tag,
                    canceled: false,
                    abandoned: false,
                };
                Poll::Pending
            }
            CompletionState::Submitted { waker, .. } => {
                let current_task_state = task.get_state();
                if current_task_state == TaskReadyState::Aborted {
                    // If we were aborted while suspended waiting for I/O, then
                    // this is a good time to detect that and panic.
                    panic!("Task aborted");
                }

                // Update the waker in case we were polled from a different task.
                waker.clone_from(cx.waker());

                // still waiting for a completion
                Poll::Pending
            }
            CompletionState::Completed {
                result,
                #[cfg(feature = "io_uring_cmd")]
                big_cqe,
            } => {
                let result = *result;
                completion.finish_close(result);

                #[cfg(not(feature = "io_uring_cmd"))]
                let big_cqe = &[0u64; 2];

                let result = match result {
                    Ok(value) => Ok(C::make_success(value, big_cqe)),
                    Err(code) => {
                        trace_buffer.write_event(
                            task.task_index,
                            Events::IoError {
                                tag,
                                error: code.raw_os_error(),
                                activity_id: task.activity_id.get(),
                            },
                        );
                        Err(code)
                    }
                };
                *state = CompletionState::Terminated;
                Poll::Ready(result)
            }
            CompletionState::Terminated => {
                panic!("RingFuture polled after already returning a result.")
            }
        });

        match result {
            Poll::Ready(result) => {
                let completion = handle_ref.take().unwrap();
                let resource = reclaim(&completion);
                task_state.return_completion(completion);
                Poll::Ready(Ok((result, resource)))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

// Keep the allocation at a stable address without materializing another Box
// or reference while the kernel holds pointers into it.
#[cfg(feature = "tls")]
pub(crate) struct OwnedRequest {
    ptr: NonNull<dyn Any>,
}

#[cfg(feature = "tls")]
impl OwnedRequest {
    #[deny(clippy::undocumented_unsafe_blocks)]
    fn into_box(self) -> Box<dyn Any> {
        let ptr = self.ptr;
        std::mem::forget(self);
        // SAFETY: this is the unique allocation from Box::into_raw. The
        // operation CQE has arrived, so the kernel no longer uses it and
        // forgetting self prevents Drop from reconstructing a second Box.
        unsafe { Box::from_raw(ptr.as_ptr()) }
    }
}

#[cfg(feature = "tls")]
impl Drop for OwnedRequest {
    #[deny(clippy::undocumented_unsafe_blocks)]
    fn drop(&mut self) {
        // SAFETY: this allocation came from Box::into_raw and has not been
        // reclaimed. Once submitted, the ring holds its owner through the
        // operation CQE, even if the future is canceled.
        drop(unsafe { Box::from_raw(self.ptr.as_ptr()) });
    }
}

#[cfg(feature = "tls")]
pub(crate) struct OwnedRequestFuture<R> {
    inner: UsizeFuture<'static>,
    resource: std::marker::PhantomData<fn() -> R>,
}

#[cfg(feature = "tls")]
impl<R: 'static> OwnedRequestFuture<R> {
    /// Owns the request until the kernel completes the operation, including
    /// when the future is dropped. A kernel error also returns the request.
    ///
    /// # Safety
    ///
    /// `entry` must build a valid one-shot operation for `fd`. The request must
    /// own or retain every descriptor and allocation the kernel uses. Any
    /// pointers the kernel uses must remain valid, with the required access,
    /// until the operation CQE. No Rust access may conflict with that access.
    /// Dropping the request must not re-enter the runtime.
    #[deny(clippy::undocumented_unsafe_blocks)]
    pub(crate) unsafe fn new(
        request: Box<R>,
        fd: i32,
        timeout: Option<Duration>,
        io_type: IOType,
        entry: impl FnOnce(&mut R) -> rustix_uring::squeue::Entry,
    ) -> Self {
        let ptr = NonNull::new(Box::into_raw(request)).unwrap();
        let owned = OwnedRequest { ptr };
        // SAFETY: Box::into_raw transferred unique ownership of an initialized
        // R. The SQE has not been submitted and owned keeps R at a stable address.
        let entry = entry(unsafe { &mut *ptr.as_ptr() });
        Self {
            inner: UsizeFuture::with_polled(
                entry,
                fd,
                timeout,
                io_type,
                false,
                CompletionResources::OwnedRequest(RefCell::new(Some(owned))),
            ),
            resource: std::marker::PhantomData,
        }
    }
}

#[cfg(feature = "tls")]
impl<R: 'static> Future for OwnedRequestFuture<R> {
    type Output = CompletionResult<usize, Box<R>>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.inner).poll_with(cx, |completion| {
            let CompletionResources::OwnedRequest(request) = &completion.owned_resources else {
                unreachable!("owned I/O must retain its request");
            };
            request
                .borrow_mut()
                .take()
                .expect("request already returned")
                .into_box()
                .downcast::<R>()
                .expect("completion returned the wrong request type")
        })
    }
}

impl<'a, T: Unpin, C: MakeResult<T>> Drop for RingFuture<'a, T, C> {
    fn drop(&mut self) {
        if let Some(completion) = &self.handle {
            // We got a pending_pool_handle. That means we are being dropped and the I/O
            // has not completed yet. Since no-one will see the result of the I/O, cancel
            // it immediately.
            let mut task_state = TaskState::get();
            completion.cancel(&mut task_state);

            // Owned buffers can outlive the future through Rc<Completion>.
            // Descriptor ownership still requires the actual completion result.

            // However, if CompletionResources is None, then this request might have borrowed
            // resources, and we need to block until the I/O is complete.  Otherwise the kernel
            // might try and read and write to the memory for this request and after this drop
            // there is no guarantee it is still valid. We need to wait for the I/O to complete
            // before we return from the drop call.

            // TODO: when AsyncDrop lands in stable, we should see if we can make use of that to
            // improve this code to allow other tasks to continue while waiting for the cancelation.
            fn pending_io_with_borrowed_resources<T>(
                state: &MutInPlaceCell<CompletionState>,
                owned_resources: &CompletionResources,
            ) -> bool {
                state.use_mut(|state| {
                    match state {
                        // The I/O has been submitted to the kernel but is not yet complete, not safe
                        // unless we own the resources and thus control their lifetime
                        CompletionState::Submitted { .. } => {
                            std::mem::needs_drop::<T>() || matches!(
                                owned_resources,
                                CompletionResources::None | CompletionResources::CloseFd(_)
                            )
                        },
                        // in Idle, we didn't submit the I/O yet so we are safe
                        CompletionState::Idle { .. } |
                        // Completed and Terminated, the I/O is complete so we are safe
                        CompletionState::Completed { .. } |
                        CompletionState::Terminated => false,
                    }
                })
            }

            if pending_io_with_borrowed_resources::<T>(
                &completion.state,
                &completion.owned_resources,
            ) {
                let current_task = task_state.current_task.as_ref().unwrap();
                let task_id = current_task.task_index;
                task_state.write_event(
                    task_id,
                    Events::FutureCanceled {
                        activity_id: current_task.activity_id.get(),
                    },
                );

                while pending_io_with_borrowed_resources::<T>(
                    &completion.state,
                    &completion.owned_resources,
                ) {
                    let iopoll = completion.iopoll;
                    task_state = submit_and_complete_io(task_state, false, iopoll);
                }
            }

            let abandoned = completion.state.use_mut(|state| match state {
                CompletionState::Submitted { abandoned, .. } => {
                    *abandoned = true;
                    task_state.abandoned_io[usize::from(completion.iopoll)] += 1;
                    None
                }
                CompletionState::Completed {
                    result,
                    #[cfg(feature = "io_uring_cmd")]
                    big_cqe,
                } => {
                    completion.finish_close(*result);
                    #[cfg(not(feature = "io_uring_cmd"))]
                    let big_cqe = &[0; 2];
                    let result = result.map(|value| C::make_success(value, big_cqe));
                    *state = CompletionState::Terminated;
                    Some(result)
                }
                CompletionState::Idle { .. } | CompletionState::Terminated => None,
            });
            #[cfg(feature = "tls")]
            let request = match &completion.owned_resources {
                CompletionResources::OwnedRequest(request)
                    if !completion
                        .state
                        .use_mut(|state| matches!(state, CompletionState::Submitted { .. })) =>
                {
                    request.borrow_mut().take()
                }
                _ => None,
            };
            drop(task_state);
            #[cfg(feature = "tls")]
            drop(request);
            drop(abandoned);
        }
    }
}

impl<'a, T: Unpin, C: MakeResult<T>> futures::future::FusedFuture for RingFuture<'a, T, C> {
    fn is_terminated(&self) -> bool {
        if let Some(completion) = self.handle.as_ref() {
            completion
                .state
                .use_mut(|state| matches!(state, CompletionState::Terminated))
        } else {
            true
        }
    }
}

pub struct ResultToUnit {}

impl MakeResult<()> for ResultToUnit {
    fn make_success(_value: u32, _cqe: &[u64; 2]) {}
}

pub struct ResultToUsize {}

impl MakeResult<usize> for ResultToUsize {
    fn make_success(value: u32, _cqe: &[u64; 2]) -> usize {
        value as usize
    }
}

pub struct ResultToOwnedFd {}

impl MakeResult<OwnedFd> for ResultToOwnedFd {
    fn make_success(value: u32, _cqe: &[u64; 2]) -> OwnedFd {
        // SAFETY: origination of actual file descriptor. For safe usage
        // it is required that FdFuture only be initialized with an entry
        // top that returns a file descriptor in its result.
        unsafe { OwnedFd::from_raw_fd(value as i32) }
    }
}

#[cfg(feature = "io_uring_cmd")]
pub struct ResultToCqe {}

#[cfg(feature = "io_uring_cmd")]
impl MakeResult<[u64; 2]> for ResultToCqe {
    fn make_success(_value: u32, cqe: &[u64; 2]) -> [u64; 2] {
        *cqe
    }
}

#[cfg(test)]
mod test {
    use crate::{AsyncEvent, Errno, OwnedFd, operations};
    use std::rc::Rc;

    #[test]
    fn shutdown_releases_abandoned_owned_requests() {
        use rustix_uring::{opcode::Timeout, types::Timespec};
        use std::{cell::Cell, time::Duration};

        struct DropProbe(Rc<Cell<bool>>);

        impl Drop for DropProbe {
            fn drop(&mut self) {
                self.0.set(true);
            }
        }

        for submit_before_shutdown in [false, true] {
            let dropped = Rc::new(Cell::new(false));
            let probe = DropProbe(dropped.clone());
            let result = crate::run(0, async move {
                let request = Box::new((Timespec::from(Duration::from_secs(60)), probe));
                let entry = Timeout::new(&request.0).build();
                let mut timeout = std::pin::pin!(super::UnitFuture::with_polled(
                    entry,
                    -1,
                    None,
                    crate::io_type::IOType::Timeout,
                    false,
                    crate::CompletionResources::Box(request),
                ));
                assert!(futures::poll!(timeout.as_mut()).is_pending());
                if submit_before_shutdown {
                    operations::nop().await.unwrap();
                }
                operations::shutdown_loop();
                std::future::pending::<()>().await;
            });
            assert!(result.is_none());
            assert!(
                dropped.get(),
                "shutdown did not release the pending request"
            );
        }
    }

    #[cfg(feature = "tls")]
    struct ReadRequest {
        fd: OwnedFd,
        byte: [u8; 1],
        dropped: Rc<std::cell::Cell<bool>>,
    }

    #[cfg(feature = "tls")]
    impl Drop for ReadRequest {
        fn drop(&mut self) {
            self.dropped.set(true);
        }
    }

    #[cfg(feature = "tls")]
    #[deny(clippy::undocumented_unsafe_blocks)]
    fn submit_read(
        request: Box<ReadRequest>,
        flags: rustix::net::RecvFlags,
    ) -> super::OwnedRequestFuture<ReadRequest> {
        use std::os::fd::AsRawFd;

        let fd = request.fd.as_raw_fd();
        // SAFETY: the request owns fd and the one writable byte. RECV is
        // one-shot and no kernel access survives the operation CQE. The test
        // destructor only sets a Cell and does not re-enter the runtime.
        unsafe {
            super::OwnedRequestFuture::new(
                request,
                fd,
                Some(std::time::Duration::from_secs(2)),
                crate::io_type::IOType::Recv,
                |request| {
                    rustix_uring::opcode::Recv::new(
                        rustix_uring::types::Fd(fd),
                        request.byte.as_mut_ptr(),
                        1,
                    )
                    .flags(flags)
                    .build()
                    .flags(rustix_uring::squeue::Flags::ASYNC)
                },
            )
        }
    }

    #[cfg(feature = "tls")]
    #[crate::test]
    async fn owned_read_returns_request_for_retry() {
        use rustix::net::{RecvFlags, SendFlags, send};

        let (fd, peer) = crate::pipe::bipipe();
        let dropped = Rc::new(std::cell::Cell::new(false));
        let request = Box::new(ReadRequest {
            fd,
            byte: [0],
            dropped: dropped.clone(),
        });
        let (result, request) = submit_read(request, RecvFlags::DONTWAIT).await.unwrap();
        assert_eq!(result, Err(Errno::AGAIN));
        assert!(!dropped.get());

        assert_eq!(send(&peer, b"k", SendFlags::empty()), Ok(1));
        let (result, request) = submit_read(request, RecvFlags::DONTWAIT).await.unwrap();
        assert_eq!(result, Ok(1));
        assert_eq!(&request.byte, b"k");
        drop(request);
        assert!(dropped.get());
    }

    #[cfg(feature = "tls")]
    async fn check_abandoned_owned_read(inject_fault: bool, complete_first: bool) {
        let (fd, _peer) = crate::pipe::bipipe();
        let dropped = Rc::new(std::cell::Cell::new(false));
        let mut read = Box::pin(submit_read(
            Box::new(ReadRequest {
                fd,
                byte: [0],
                dropped: dropped.clone(),
            }),
            rustix::net::RecvFlags::empty(),
        ));
        assert!(futures::poll!(read.as_mut()).is_pending());
        if inject_fault {
            #[cfg(feature = "fault_injection")]
            {
                operations::inject_fault(0, Errno::IO);
                assert!(matches!(
                    futures::poll!(read.as_mut()),
                    std::task::Poll::Ready(Err(Errno::IO))
                ));
                assert!(!dropped.get());
            }
        }
        if complete_first {
            rustix::net::send(&_peer, b"k", rustix::net::SendFlags::empty()).unwrap();
            drain_pending_io();
            assert!(!dropped.get());
        }
        drop(read);
        assert_eq!(dropped.get(), complete_first);
        drain_pending_io();
        assert!(dropped.get());
    }

    #[cfg(feature = "tls")]
    fn drain_pending_io() {
        // Drain the CQEs without creating another request that recycles the pool.
        let mut state = super::TaskState::get();
        while state.stats.in_flight_io.get() != 0 {
            state = super::submit_and_complete_io(state, false, false);
        }
    }

    #[cfg(feature = "tls")]
    #[crate::test]
    async fn abandoned_owned_read_drops_request_inside_io_scope() {
        operations::io_scope(async || {
            check_abandoned_owned_read(false, false).await;
            check_abandoned_owned_read(false, true).await;
        })
        .await;
    }

    #[cfg(all(feature = "tls", feature = "fault_injection"))]
    #[crate::test]
    async fn fault_after_owned_read_submission_retains_request_until_cqe() {
        operations::io_scope(async || check_abandoned_owned_read(true, false).await).await;
    }

    async fn completion_result<T: Unpin, C: super::MakeResult<T>>(
        future: &super::RingFuture<'_, T, C>,
    ) -> Result<u32, crate::Errno> {
        for _ in 0..1000 {
            operations::nop().await.unwrap();
            if let Some(result) = future.handle.as_ref().unwrap().state.use_mut(|state| {
                if let crate::CompletionState::Completed { result, .. } = state {
                    Some(*result)
                } else {
                    None
                }
            }) {
                return result;
            }
        }
        panic!("I/O did not complete");
    }

    #[crate::test]
    async fn unpolled_close_releases_descriptor() {
        let (fd, peer) = crate::pipe::bipipe();
        drop(operations::close(fd));
        assert_eq!(
            rustix::net::recv(&peer, &mut [0; 1], rustix::net::RecvFlags::DONTWAIT),
            Ok((0, 0))
        );
    }

    #[crate::test]
    async fn canceled_close_releases_descriptor() {
        let (fd, peer) = crate::pipe::bipipe();
        let close = operations::close(fd);
        close.cancel();
        assert_eq!(close.await, Err(Errno::CANCELED));
        assert_eq!(
            rustix::net::recv(&peer, &mut [0; 1], rustix::net::RecvFlags::DONTWAIT),
            Ok((0, 0))
        );

        let (fd, peer) = crate::pipe::bipipe();
        {
            let mut close = std::pin::pin!(operations::close(fd));
            assert!(futures::poll!(close.as_mut()).is_pending());
        }
        assert_eq!(
            rustix::net::recv(&peer, &mut [0; 1], rustix::net::RecvFlags::DONTWAIT),
            Ok((0, 0))
        );
    }

    #[crate::test]
    async fn completed_close_does_not_close_reused_number() {
        use std::os::fd::AsRawFd;
        let (fd, peer) = crate::pipe::bipipe();
        // Avoid ordinary descriptor allocations without exceeding the soft limit.
        let min_fd = rustix::process::getrlimit(rustix::process::Resource::Nofile)
            .current
            .map_or(10000, |limit| {
                i32::try_from((limit / 2).min(10000)).unwrap()
            });
        let fd = rustix::io::fcntl_dupfd_cloexec(&fd, min_fd).unwrap();
        let raw = fd.as_raw_fd();
        let mut close = Box::pin(operations::close(fd));
        assert!(futures::poll!(close.as_mut()).is_pending());
        assert_eq!(completion_result(&close).await, Ok(0));
        let replacement = rustix::io::fcntl_dupfd_cloexec(&peer, raw).unwrap();
        assert_eq!(replacement.as_raw_fd(), raw);
        drop(close);
        assert!(rustix::io::fcntl_getfd(&replacement).is_ok());
    }

    #[crate::test]
    async fn dropped_open_reclaims_unconsumed_result() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = std::ffi::CString::new(file.path().as_os_str().as_encoded_bytes()).unwrap();
        operations::io_scope(async || {
            let mut open = Box::pin(operations::open(
                &path,
                rustix::fs::OFlags::RDONLY,
                rustix::fs::Mode::empty(),
            ));
            assert!(futures::poll!(open.as_mut()).is_pending());
            let raw = completion_result(&open).await.unwrap();
            let link = format!("/proc/self/fd/{raw}");
            assert_eq!(std::fs::read_link(&link).unwrap(), file.path());
            drop(open);
            assert_ne!(std::fs::read_link(&link).ok().as_deref(), Some(file.path()));
        })
        .await;
    }

    #[crate::test]
    async fn dropped_accept_reclaims_unconsumed_result() {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut peer = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        peer.set_read_timeout(Some(std::time::Duration::from_secs(1)))
            .unwrap();
        let mut accept = Box::pin(operations::accept(&listener));
        assert!(futures::poll!(accept.as_mut()).is_pending());
        completion_result(&accept).await.unwrap();
        drop(accept);
        assert_eq!(peer.read(&mut [0; 1]).unwrap(), 0);
    }

    #[crate::test]
    async fn dropped_descriptor_future_drains_owned_resources() {
        let path = Box::new(std::ffi::CString::new("/dev/null").unwrap());
        let entry = rustix_uring::opcode::OpenAt::new(
            rustix_uring::types::Fd(libc::AT_FDCWD),
            path.as_ptr(),
        )
        .flags(rustix::fs::OFlags::RDONLY)
        .build();
        let mut open = Box::pin(super::OwnedFdFuture::with_polled(
            entry,
            -1,
            None,
            crate::io_type::IOType::Open,
            false,
            crate::CompletionResources::Box(path),
        ));
        let completion = open.handle.as_ref().unwrap().clone();
        assert!(futures::poll!(open.as_mut()).is_pending());
        drop(open);
        assert!(
            completion
                .state
                .use_mut(|state| matches!(state, crate::CompletionState::Terminated))
        );
    }

    #[crate::test]
    async fn consumed_descriptor_result_remains_owned_by_caller() {
        let fd = operations::open(
            c"/dev/null",
            rustix::fs::OFlags::RDONLY,
            rustix::fs::Mode::empty(),
        )
        .await
        .unwrap();
        assert!(rustix::io::fcntl_getfd(&fd).is_ok());
        operations::close(fd).await.unwrap();
    }

    #[crate::test]
    async fn select_test() {
        use futures::select;
        let mut f1 = crate::operations::yield_io();
        let mut f2 = crate::operations::yield_io();
        let mut f3 = crate::operations::yield_io();
        let mut sum = 0;
        loop {
            sum += select! {
                _ = f1 => 1,
                _ = f2 => 2,
                _ = f3 => 4,
                complete => break,
            };
        }
        assert_eq!(7, sum);
    }

    #[crate::test]
    async fn sleep_test() {
        crate::operations::sleep(std::time::Duration::from_secs(0))
            .await
            .unwrap()
    }

    struct TestFuture {
        fd: OwnedFd,
        buf: [u8; 1],
    }

    impl TestFuture {
        async fn read(&mut self) -> Result<usize, Errno> {
            operations::read(&self.fd, &mut self.buf).await
        }
    }

    #[crate::test]
    async fn complete_future_on_different_task_test() {
        use futures::{FutureExt, select};
        let (pipe1, pipe2) = crate::pipe::bipipe();

        let mut fut1 = Box::pin(
            async move {
                let mut test = TestFuture {
                    fd: pipe1,
                    buf: [0; 1],
                };
                test.read().await
            }
            .fuse(),
        );

        let fut2 = Box::pin(crate::operations::nop());

        // this will poll fut1 but complete fut2
        let _ignored = select! {
            _a = fut1 => 1,
            _b = fut2.fuse() => 2,
        };

        // now transfer fut1 into a task to complete it for real.
        let mut task = {
            let ready = Rc::new(AsyncEvent::new());
            let ready_copy = ready.clone();
            let task = operations::spawn_task(async move {
                ready.set();
                let result = fut1.await.unwrap();
                assert_eq!(result, 1, "expected to read 1 byte");
            });
            ready_copy.wait().await.unwrap();
            task
        };

        operations::write(&pipe2, b"1").await.unwrap();

        let joined = select! {
            _ = task => true,
            _ = operations::sleep(std::time::Duration::from_secs(5)).fuse() => false,
        };

        assert!(joined);
    }

    #[crate::test]
    async fn futures_unordered_test() {
        use futures::stream::FuturesUnordered;
        use futures::stream::StreamExt;
        let mut futures = FuturesUnordered::new();
        futures.push(crate::operations::nop());
        futures.push(crate::operations::nop());
        StreamExt::next(&mut futures).await.unwrap().unwrap();
        StreamExt::next(&mut futures).await.unwrap().unwrap();
        assert!(StreamExt::next(&mut futures).await.is_none());
    }

    #[crate::test]
    async fn futures_unordered_event_test() {
        use futures::stream::FuturesUnordered;
        use futures::stream::StreamExt;
        let event = Rc::new(AsyncEvent::new());
        let mut futures = FuturesUnordered::new();
        futures.push(event.wait());
        let task = {
            let event = event.clone();
            operations::spawn_task(async move {
                event.set();
            })
        };
        StreamExt::next(&mut futures).await.unwrap().unwrap();
        assert!(StreamExt::next(&mut futures).await.is_none());
        task.await.unwrap();
    }

    struct WakerFuture;
    impl std::future::Future for WakerFuture {
        type Output = ();

        fn poll(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Self::Output> {
            cx.waker().wake_by_ref();
            std::task::Poll::Ready(())
        }
    }

    #[crate::test]
    async fn schedule_completed_test() {
        // This will schedule this task without suspending.  We then
        // immediatley complete this task by returning resulting in this
        // task being schedule but in the Complete state.
        WakerFuture.await;
    }
}
