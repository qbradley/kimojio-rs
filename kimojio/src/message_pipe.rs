// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
use std::time::Duration;

use futures::future::{FusedFuture, FutureExt};

use crate::{CrossThreadReceiver, CrossThreadSender, Errno, cross_thread_channel};

const CAPACITY: usize = 64;

/// Creates two connected endpoints for exchanging boxed messages in one process.
pub fn make_message_pipe<T: Send, R: Send>() -> (MessagePipe<T, R>, MessagePipe<R, T>) {
    let (a_tx, b_rx) = cross_thread_channel(CAPACITY).expect("create message pipe");
    let (b_tx, a_rx) = cross_thread_channel(CAPACITY).expect("create message pipe");
    (
        MessagePipe {
            tx: MessagePipeSender(a_tx),
            rx: MessagePipeReceiver(a_rx),
        },
        MessagePipe {
            tx: MessagePipeSender(b_tx),
            rx: MessagePipeReceiver(b_rx),
        },
    )
}

/// Creates a sender and receiver for boxed messages.
pub async fn make_message_pipe_oneway<T: Send>()
-> Result<(MessagePipeSender<T>, MessagePipeReceiver<T>), Errno> {
    make_message_pipe_oneway_sync()
}

/// Creates a sender and receiver for boxed messages without an async runtime.
pub fn make_message_pipe_oneway_sync<T: Send>()
-> Result<(MessagePipeSender<T>, MessagePipeReceiver<T>), Errno> {
    let (tx, rx) = cross_thread_channel(CAPACITY)?;
    Ok((MessagePipeSender(tx), MessagePipeReceiver(rx)))
}

/// A bidirectional in-process pipe for boxed messages.
///
/// The async methods run on Kimojio. Use the synchronous methods from a plain
/// thread, or [`cross_thread_channel`] for unboxed messages or Tokio.
/// Create endpoints with [`make_message_pipe`]; they no longer wrap file
/// descriptors.
#[derive(Debug)]
pub struct MessagePipe<T: Send, R: Send> {
    tx: MessagePipeSender<T>,
    rx: MessagePipeReceiver<R>,
}

impl<T: Send, R: Send> Clone for MessagePipe<T, R> {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
            rx: self.rx.clone(),
        }
    }
}

impl<T: Send, R: Send> MessagePipe<T, R> {
    /// Sends a message from a Kimojio task.
    pub async fn send_message(&self, message: Box<T>) -> Result<(), Errno> {
        self.tx.send_message(message).await
    }

    /// Receives a message from a Kimojio task.
    pub fn recv_message(&self) -> impl FusedFuture<Output = Result<Box<R>, Errno>> + '_ {
        self.rx.recv_message()
    }

    /// Receives a message from a Kimojio task with an optional timeout.
    pub fn recv_message_with_timeout(
        &self,
        timeout: Option<Duration>,
    ) -> impl FusedFuture<Output = Result<Box<R>, Errno>> + '_ {
        self.rx.recv_message_with_timeout(timeout)
    }

    /// Sends a message from a blocking thread.
    pub fn send_message_sync(&self, message: Box<T>) -> Result<(), Errno> {
        self.tx.send_message_sync(message)
    }

    /// Receives a message from a blocking thread.
    pub fn recv_message_sync(&self) -> Result<Box<R>, Errno> {
        self.rx.recv_message_sync()
    }
}

/// The receiving endpoint of a one-way message pipe.
#[derive(Debug)]
pub struct MessagePipeReceiver<T: Send>(CrossThreadReceiver<Box<T>>);

impl<T: Send> Clone for MessagePipeReceiver<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T: Send> MessagePipeReceiver<T> {
    /// Receives a message from a Kimojio task.
    pub fn recv_message(&self) -> impl FusedFuture<Output = Result<Box<T>, Errno>> + '_ {
        self.0.recv().fuse()
    }

    /// Receives a message from a Kimojio task with an optional timeout.
    pub fn recv_message_with_timeout(
        &self,
        timeout: Option<Duration>,
    ) -> impl FusedFuture<Output = Result<Box<T>, Errno>> + '_ {
        self.0.recv_with_timeout(timeout).fuse()
    }

    /// Receives a message from a blocking thread.
    pub fn recv_message_sync(&self) -> Result<Box<T>, Errno> {
        self.0.recv_blocking()
    }
}

/// The sending endpoint of a one-way message pipe.
#[derive(Debug)]
pub struct MessagePipeSender<T: Send>(CrossThreadSender<Box<T>>);

impl<T: Send> Clone for MessagePipeSender<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T: Send> MessagePipeSender<T> {
    /// Sends a message from a Kimojio task.
    pub async fn send_message(&self, message: Box<T>) -> Result<(), Errno> {
        self.0.send(message).await
    }

    /// Sends a message from a blocking thread.
    pub fn send_message_sync(&self, message: Box<T>) -> Result<(), Errno> {
        self.0.send_blocking(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{pin::pin, thread};

    #[crate::test]
    async fn bidirectional_pipe_moves_the_original_box_between_threads() {
        let (client, server) = make_message_pipe::<String, usize>();
        let mut original = Box::new(String::from("hello"));
        let address = (&raw const *original) as usize;
        original.push('!');
        let worker = thread::spawn(move || {
            let value = server.recv_message_sync().unwrap();
            assert_eq!(address, (&raw const *value) as usize);
            assert_eq!(*value, "hello!");
            server.send_message_sync(Box::new(value.len())).unwrap();
        });
        client.send_message(original).await.unwrap();
        assert_eq!(*client.recv_message().await.unwrap(), 6);
        worker.join().unwrap();
    }

    #[crate::test]
    async fn cloned_senders_keep_a_oneway_pipe_open_and_queued_messages_drain() {
        let (tx, rx) = make_message_pipe_oneway().await.unwrap();
        let clone = tx.clone();
        drop(tx);
        clone.send_message(Box::new(42)).await.unwrap();
        drop(clone);
        assert_eq!(*rx.recv_message().await.unwrap(), 42);
        assert_eq!(rx.recv_message().await, Err(Errno::PIPE));
    }

    #[crate::test]
    async fn timed_receive_does_not_consume_a_later_message() {
        let (tx, rx) = make_message_pipe_oneway_sync().unwrap();
        let mut recv = pin!(rx.recv_message_with_timeout(Some(Duration::from_millis(5))));
        assert_eq!(recv.as_mut().await, Err(Errno::TIME));
        assert!(recv.is_terminated());
        tx.send_message(Box::new(42)).await.unwrap();
        assert_eq!(*rx.recv_message().await.unwrap(), 42);
    }
}
