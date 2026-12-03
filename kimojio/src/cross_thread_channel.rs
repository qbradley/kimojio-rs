// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
use std::{
    future::{Future, ready},
    os::fd::AsRawFd,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use concurrent_queue::{ConcurrentQueue, PopError, PushError};
use rustix::{
    event::{EventfdFlags, PollFd, PollFlags, eventfd, poll},
    io::{read, write},
};
use rustix_uring::{opcode::PollAdd, types::Fd};

use crate::{
    CompletionResources, Errno, OwnedFd, clock_now, io_type::IOType, ring_future::UsizeFuture,
};

/// Creates a bounded channel for moving owned values between threads.
///
/// The channel closes when the last sender or receiver drops. Receivers can
/// drain queued values after the last sender drops.
///
/// Use `send` and `recv` on Kimojio, or `send_blocking` and `recv_blocking` on
/// a plain thread. With the `tokio` feature, `into_tokio` attaches an endpoint
/// to the current Tokio reactor.
///
/// ```
/// let (sender, receiver) = kimojio::cross_thread_channel(1).unwrap();
/// let worker = std::thread::spawn(move || {
///     sender.send_blocking(String::from("hello")).unwrap();
/// });
/// let message = kimojio::run(0, async move { receiver.recv().await.unwrap() })
///     .unwrap()
///     .unwrap();
/// worker.join().unwrap();
/// assert_eq!(message, "hello");
/// ```
///
/// # Panics
///
/// Panics if `capacity` is zero.
pub fn cross_thread_channel<T: Send>(
    capacity: usize,
) -> Result<(CrossThreadSender<T>, CrossThreadReceiver<T>), Errno> {
    channel(ConcurrentQueue::bounded(capacity))
}

pub(crate) fn cross_thread_channel_unbounded<T: Send>()
-> Result<(CrossThreadSender<T>, CrossThreadReceiver<T>), Errno> {
    channel(ConcurrentQueue::unbounded())
}

fn channel<T>(
    queue: ConcurrentQueue<T>,
) -> Result<(CrossThreadSender<T>, CrossThreadReceiver<T>), Errno> {
    let shared = Arc::new(Channel {
        queue,
        readable: Signal::new()?,
        writable: Signal::new()?,
    });
    Ok((
        CrossThreadSender(Arc::new(Sending(shared.clone()))),
        CrossThreadReceiver(Arc::new(Receiving(shared))),
    ))
}

struct Channel<T> {
    queue: ConcurrentQueue<T>,
    readable: Signal,
    writable: Signal,
}

impl<T> Channel<T> {
    fn close(&self) {
        if self.queue.close() {
            self.readable.notify();
            self.writable.notify();
        }
    }
}

struct Sending<T>(Arc<Channel<T>>);

impl<T> Drop for Sending<T> {
    fn drop(&mut self) {
        self.0.close();
    }
}

struct Receiving<T>(Arc<Channel<T>>);

impl<T> Drop for Receiving<T> {
    fn drop(&mut self) {
        self.0.close();
        while let Ok(value) = self.0.queue.pop() {
            drop(value);
        }
    }
}

/// A producer for a cross-thread channel. Clones send into the same queue.
pub struct CrossThreadSender<T>(Arc<Sending<T>>);

impl<T> Clone for CrossThreadSender<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> std::fmt::Debug for CrossThreadSender<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CrossThreadSender").finish_non_exhaustive()
    }
}

impl<T: Send> CrossThreadSender<T> {
    fn channel(&self) -> &Channel<T> {
        &self.0.0
    }

    /// Sends without waiting. Returns the value if the queue is full or closed.
    pub fn try_send(&self, value: T) -> Result<(), PushError<T>> {
        let channel = self.channel();
        channel.queue.push(value)?;
        channel.readable.notify();
        Ok(())
    }

    /// Sends from a Kimojio task, suspending if the queue is full.
    /// Canceling a pending send drops the unsent value.
    pub async fn send(&self, value: T) -> Result<(), Errno> {
        self.send_with(value, || self.channel().writable.wait(None))
            .await
    }

    /// Sends from a blocking thread. Do not call this from an async task.
    pub fn send_blocking(&self, value: T) -> Result<(), Errno> {
        futures::executor::block_on(
            self.send_with(value, || ready(self.channel().writable.wait_blocking())),
        )
    }

    async fn send_with<F: Future<Output = Result<(), Errno>>>(
        &self,
        value: T,
        wait: impl FnMut() -> F,
    ) -> Result<(), Errno> {
        let mut value = Some(value);
        self.channel()
            .writable
            .operate(
                || match self.try_send(value.take().unwrap()) {
                    Ok(()) => Some(Ok(())),
                    Err(PushError::Closed(_)) => Some(Err(Errno::PIPE)),
                    Err(PushError::Full(unsent)) => {
                        value = Some(unsent);
                        None
                    }
                },
                wait,
            )
            .await
    }
}

/// A consumer for a cross-thread channel. Clones compete for queued values.
pub struct CrossThreadReceiver<T>(Arc<Receiving<T>>);

impl<T> Clone for CrossThreadReceiver<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> std::fmt::Debug for CrossThreadReceiver<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CrossThreadReceiver")
            .finish_non_exhaustive()
    }
}

impl<T: Send> CrossThreadReceiver<T> {
    fn channel(&self) -> &Channel<T> {
        &self.0.0
    }

    /// Receives without waiting. Distinguishes an empty queue from a closed one.
    pub fn try_recv(&self) -> Result<T, PopError> {
        let channel = self.channel();
        let value = channel.queue.pop()?;
        channel.writable.notify();
        Ok(value)
    }

    /// Receives from a Kimojio task. Canceling a pending receive leaves the queue unchanged.
    pub async fn recv(&self) -> Result<T, Errno> {
        self.recv_with_timeout(None).await
    }

    /// Receives from a Kimojio task, returning `Errno::TIME` if the wait expires.
    pub async fn recv_with_timeout(&self, timeout: Option<Duration>) -> Result<T, Errno> {
        let deadline = timeout
            .map(|timeout| clock_now().checked_add(timeout).ok_or(Errno::INVAL))
            .transpose()?;
        self.recv_with(|| async {
            let remaining = deadline
                .map(|deadline| {
                    deadline
                        .checked_duration_since(clock_now())
                        .ok_or(Errno::TIME)
                })
                .transpose()?;
            self.channel().readable.wait(remaining).await
        })
        .await
    }

    /// Receives from a blocking thread. Do not call this from an async task.
    pub fn recv_blocking(&self) -> Result<T, Errno> {
        futures::executor::block_on(
            self.recv_with(|| ready(self.channel().readable.wait_blocking())),
        )
    }

    async fn recv_with<F: Future<Output = Result<(), Errno>>>(
        &self,
        wait: impl FnMut() -> F,
    ) -> Result<T, Errno> {
        self.channel()
            .readable
            .operate(
                || match self.try_recv() {
                    Ok(value) => Some(Ok(value)),
                    Err(PopError::Closed) => Some(Err(Errno::PIPE)),
                    Err(PopError::Empty) => None,
                },
                wait,
            )
            .await
    }
}

const SIGNALED: usize = 1;
const WAITER: usize = 2;

struct Signal(Arc<SignalState>);

struct SignalState {
    fd: OwnedFd,
    // Bit 0 coalesces writes. The remaining bits count registered waiters.
    armed: AtomicUsize,
}

impl Signal {
    fn new() -> Result<Self, Errno> {
        Ok(Self(Arc::new(SignalState {
            fd: eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?,
            armed: AtomicUsize::new(0),
        })))
    }

    fn notify(&self) {
        let old = self.0.armed.fetch_or(SIGNALED, Ordering::AcqRel);
        if old < WAITER || old & SIGNALED != 0 {
            return;
        }
        loop {
            match write(&self.0.fd, &1_u64.to_ne_bytes()) {
                Ok(_) | Err(Errno::AGAIN) => return,
                Err(Errno::INTR) => continue,
                Err(error) => panic!("channel eventfd write failed: {error}"),
            }
        }
    }

    fn clear(&self) -> Result<(), Errno> {
        let mut bytes = [0; 8];
        loop {
            match read(&self.0.fd, &mut bytes) {
                Ok(_) | Err(Errno::AGAIN) => break,
                Err(Errno::INTR) => continue,
                Err(error) => return Err(error),
            }
        }
        self.0.armed.fetch_and(!SIGNALED, Ordering::AcqRel);
        Ok(())
    }

    async fn operate<R, F: Future<Output = Result<(), Errno>>>(
        &self,
        mut attempt: impl FnMut() -> Option<Result<R, Errno>>,
        mut wait: impl FnMut() -> F,
    ) -> Result<R, Errno> {
        if let Some(result) = attempt() {
            return result;
        }
        self.0.armed.fetch_add(WAITER, Ordering::AcqRel);
        let registration = scopeguard::guard((), |_| {
            self.0.armed.fetch_sub(WAITER, Ordering::AcqRel);
        });
        loop {
            // A notifier either publishes before this retry or makes the fd readable.
            self.clear()?;
            if let Some(result) = attempt() {
                drop(registration);
                // This waiter may have consumed another waiter's wake as well.
                self.notify();
                return result;
            }
            wait().await?;
        }
    }

    async fn wait(&self, timeout: Option<Duration>) -> Result<(), Errno> {
        let fd = self.0.fd.as_raw_fd();
        let sqe = PollAdd::new(Fd(fd), libc::POLLIN as u32).build();
        // Keep the fd alive through completion without blocking on cancellation.
        UsizeFuture::with_polled(
            sqe,
            fd,
            timeout,
            IOType::Read,
            false,
            CompletionResources::Rc(Rc::new(self.0.clone())),
        )
        .await?;
        Ok(())
    }

    fn wait_blocking(&self) -> Result<(), Errno> {
        let mut fds = [PollFd::new(&self.0.fd, PollFlags::IN)];
        loop {
            match poll(&mut fds, None) {
                Ok(_) => return Ok(()),
                Err(Errno::INTR) => continue,
                Err(error) => return Err(error),
            }
        }
    }
}

#[cfg(feature = "tokio")]
mod tokio_adapter;
#[cfg(feature = "tokio")]
pub(crate) use tokio_adapter::enter_kimojio;
#[cfg(feature = "tokio")]
pub use tokio_adapter::{TokioCrossThreadReceiver, TokioCrossThreadSender};
#[cfg(test)]
mod tests;
