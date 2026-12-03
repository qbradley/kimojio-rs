// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
use std::cell::Cell;

use tokio::io::unix::AsyncFd;

use super::{CrossThreadReceiver, CrossThreadSender, Errno, OwnedFd, Signal};

thread_local! {
    static IN_KIMOJIO: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn enter_kimojio() -> impl Drop {
    scopeguard::guard(IN_KIMOJIO.replace(true), |previous| {
        IN_KIMOJIO.set(previous)
    })
}

/// A producer attached to a Tokio reactor.
pub struct TokioCrossThreadSender<T> {
    sender: CrossThreadSender<T>,
    writable: AsyncFd<OwnedFd>,
}

impl<T: Send> CrossThreadSender<T> {
    /// Attaches this sender to the current Tokio reactor.
    pub fn into_tokio(self) -> Result<TokioCrossThreadSender<T>, Errno> {
        let writable = self.channel().writable.attach_tokio()?;
        Ok(TokioCrossThreadSender {
            sender: self,
            writable,
        })
    }
}

impl<T: Send> TokioCrossThreadSender<T> {
    /// Sends from a Tokio task, suspending if the queue is full.
    pub async fn send(&self, value: T) -> Result<(), Errno> {
        self.sender.send_with(value, || wait(&self.writable)).await
    }
}

/// A consumer attached to a Tokio reactor.
pub struct TokioCrossThreadReceiver<T> {
    receiver: CrossThreadReceiver<T>,
    readable: AsyncFd<OwnedFd>,
}

impl<T: Send> CrossThreadReceiver<T> {
    /// Attaches this receiver to the current Tokio reactor.
    pub fn into_tokio(self) -> Result<TokioCrossThreadReceiver<T>, Errno> {
        let readable = self.channel().readable.attach_tokio()?;
        Ok(TokioCrossThreadReceiver {
            receiver: self,
            readable,
        })
    }
}

impl<T: Send> TokioCrossThreadReceiver<T> {
    /// Receives from a Tokio task.
    pub async fn recv(&self) -> Result<T, Errno> {
        self.receiver.recv_with(|| wait(&self.readable)).await
    }
}

impl Signal {
    fn attach_tokio(&self) -> Result<AsyncFd<OwnedFd>, Errno> {
        let fd = self.0.fd.try_clone().map_err(errno)?;
        // SAFETY: AsyncFd owns this duplicate for the entire registration lifetime.
        unsafe { AsyncFd::register_with_interest(fd, tokio::io::Interest::READABLE) }
            .map_err(|error| errno(error.into_parts().1))
    }
}

async fn wait(fd: &AsyncFd<OwnedFd>) -> Result<(), Errno> {
    // A Tokio reactor cannot safely invoke a thread-local Kimojio task waker.
    assert!(
        !IN_KIMOJIO.get(),
        "use the Kimojio channel methods on this executor"
    );
    fd.readable().await.map_err(errno)?.clear_ready();
    Ok(())
}

fn errno(error: std::io::Error) -> Errno {
    Errno::from_io_error(&error).unwrap_or(Errno::IO)
}
