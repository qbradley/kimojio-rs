// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::{cell::Cell, num::NonZeroUsize, pin::pin, rc::Rc};

use futures::future::{Either, select};
use rustix::fd::AsRawFd;
use rustix_uring::opcode;

use crate::{
    AsyncEvent, Errno, OwnedFd, ReceiverOneshot, ReceiverUnbounded, SenderOneshot, SenderUnbounded,
    async_channel_unbounded,
    io_type::IOType,
    oneshot,
    operations::{SendFlags, TaskHandle, owned_send_entry, shutdown, spawn_task},
    ring_future::BufferFuture,
    task::TaskState,
};

/// A write failed after the socket accepted a prefix of the buffer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WriteError {
    /// Number of bytes confirmed accepted by the socket, possibly zero.
    pub written: usize,
    /// The error that stopped this writer.
    pub errno: Errno,
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} after accepting {} bytes", self.errno, self.written)
    }
}

impl std::error::Error for WriteError {}

/// Call `recv()` to get the write result and the original, reusable buffer.
///
/// Success means all bytes were accepted by the socket, not received by the
/// peer. Dropping a receipt neither cancels the write nor delays release.
pub type WriteReceipt<B> = ReceiverOneshot<(Result<(), WriteError>, B)>;

/// A bounded FIFO writer for a connected byte-stream socket.
///
/// The backlog counts admitted buffers, including those still held by the
/// kernel after a zero-copy send. Receipts need not be polled in order, or at
/// all. Callers must not write through another descriptor for this socket.
///
/// If a write fails, no later write is attempted. Use [`Self::finish`] to drain
/// admitted writes. Dropping the writer cancels outstanding writes and shuts
/// down the write side. It cannot retract bytes already accepted by the socket.
/// On runtime shutdown, buffers still held by the kernel can outlive
/// the writer, as with [`crate::operations::send_zc`].
///
/// ```
/// use kimojio::{OrderedWriter, OwnedFd};
/// use std::num::NonZeroUsize;
///
/// async fn send_pair(fd: OwnedFd) -> Result<(), Box<dyn std::error::Error>> {
///     let mut writer = OrderedWriter::new(fd, NonZeroUsize::new(8).unwrap());
///     let first = writer.enqueue(vec![1; 64 * 1024]).await.map_err(|(e, _)| e)?;
///     let second = writer.enqueue(vec![2; 64 * 1024]).await.map_err(|(e, _)| e)?;
///     writer.finish().await?;
///     let (result, _buffer) = first.recv().await?;
///     result?;
///     let (result, _buffer) = second.recv().await?;
///     result?;
///     Ok(())
/// }
/// ```
pub struct OrderedWriter<B> {
    queue: SenderUnbounded<Write<B>>,
    backlog: Rc<Backlog>,
    worker: Option<TaskHandle<Result<(), Errno>>>,
    stop: Rc<AsyncEvent>,
}

impl<B: AsRef<[u8]> + 'static> OrderedWriter<B> {
    /// Starts a writer on the current Kimojio runtime.
    ///
    /// The limit is a count, not a byte limit. Use a deeper backlog for bulk
    /// zero-copy writes when the socket can retain several buffers at once.
    /// Small writes and kernels without zero-copy support use ordinary sends.
    pub fn new(fd: OwnedFd, backlog: NonZeroUsize) -> Self {
        let (queue, receiver) = async_channel_unbounded();
        let slots = Rc::new(Backlog {
            available: Cell::new(Ok(backlog.get())),
            ready: AsyncEvent::new(),
        });
        let stop = Rc::new(AsyncEvent::new());
        // Avoid release-limited throughput on shallow queues or small writes.
        let min_zero_copy = (512 * 1024usize).div_ceil(backlog.get()).max(16 * 1024);
        let driver = Driver {
            queue: receiver,
            backlog: slots.clone(),
        };
        let stopped = stop.clone();
        let worker = spawn_task(async move {
            let fd = Rc::new(fd);
            let result = {
                let drive = pin!(driver.run(&fd, min_zero_copy));
                match select(pin!(stopped.wait()), drive).await {
                    Either::Left(_) => Err(Errno::CANCELED),
                    Either::Right((result, _)) => result,
                }
            };
            result.and(shutdown(&*fd, libc::SHUT_WR).await)
        });
        Self {
            queue,
            backlog: slots,
            worker: Some(worker),
            stop,
        }
    }

    /// Waits for room, then admits the buffer in FIFO order.
    ///
    /// On rejection, returns the buffer untouched. Dropping this future while
    /// it is still waiting for room does not enqueue a write.
    pub async fn enqueue(&mut self, buffer: B) -> Result<WriteReceipt<B>, (Errno, B)> {
        if let Err(error) = self.backlog.acquire().await {
            return Err((error, buffer));
        }
        let (receipt, receiver) = oneshot();
        let write = Write {
            buffer: Some(buffer),
            receipt: Some(receipt),
            backlog: self.backlog.clone(),
            result: Cell::new(Err(WriteError {
                written: 0,
                errno: Errno::CANCELED,
            })),
        };
        match self.queue.send(write) {
            Ok(()) => Ok(receiver),
            Err(mut write) => Err((Errno::PIPE, write.buffer.take().unwrap())),
        }
    }

    /// Waits for admitted sends and shuts down the socket's write side.
    ///
    /// Returns the first send error, if any. This does not wait for kernel
    /// buffer release. Await receipts to reclaim buffers before runtime exit.
    pub async fn finish(mut self) -> Result<(), Errno> {
        self.queue.close();
        let result = self.worker.as_mut().unwrap().await;
        self.worker.take();
        result.map_err(|_| Errno::CANCELED)?
    }
}

impl<B> Drop for OrderedWriter<B> {
    fn drop(&mut self) {
        if self.worker.is_some() {
            self.stop.set();
        }
    }
}

struct Backlog {
    available: Cell<Result<usize, Errno>>,
    ready: AsyncEvent,
}

impl Backlog {
    async fn acquire(&self) -> Result<(), Errno> {
        loop {
            match self.available.get()? {
                0 => self.ready.wait().await?,
                n => {
                    self.available.set(Ok(n - 1));
                    if n == 1 {
                        self.ready.reset();
                    }
                    return Ok(());
                }
            }
        }
    }

    fn release(&self) {
        if let Ok(n) = self.available.get() {
            self.available.set(Ok(n + 1));
            if n == 0 {
                self.ready.set();
            }
        }
    }

    fn fail(&self, errno: Errno) {
        self.available.set(Err(errno));
        self.ready.set();
    }
}

struct Write<B> {
    buffer: Option<B>,
    receipt: Option<SenderOneshot<(Result<(), WriteError>, B)>>,
    backlog: Rc<Backlog>,
    result: Cell<Result<(), WriteError>>,
}

impl<B> Drop for Write<B> {
    fn drop(&mut self) {
        // The driver and each in-flight send own this write. Only the last
        // owner can return the buffer and free its backlog slot.
        self.backlog.release();
        if let Some(buffer) = self.buffer.take() {
            let _ = self
                .receipt
                .take()
                .unwrap()
                .send((self.result.get(), buffer));
        }
    }
}

struct Driver<B> {
    queue: ReceiverUnbounded<Write<B>>,
    backlog: Rc<Backlog>,
}

impl<B> Driver<B> {
    fn fail(&self, errno: Errno) {
        self.backlog.fail(errno);
        while let Ok(Some(queued)) = self.queue.try_recv() {
            queued.result.set(Err(WriteError { written: 0, errno }));
        }
    }
}

impl<B: AsRef<[u8]> + 'static> Driver<B> {
    async fn run(self, fd: &Rc<OwnedFd>, min_zero_copy: usize) -> Result<(), Errno> {
        let mut supported = TaskState::get().probe.is_supported(opcode::SendZc::CODE);
        loop {
            let write = match self.queue.recv().await {
                Ok(write) => Rc::new(write),
                Err(crate::ChannelError::Closed) => return Ok(()),
                Err(error) => return Err(error.into()),
            };
            let result = send_all(fd, &write, &mut supported, min_zero_copy).await;
            write.result.set(result);
            if let Err(error) = result {
                self.fail(error.errno);
                return Err(error.errno);
            }
        }
    }
}

impl<B> Drop for Driver<B> {
    fn drop(&mut self) {
        if self.backlog.available.get().is_ok() {
            self.fail(Errno::CANCELED);
        }
    }
}

async fn send_all<B: AsRef<[u8]> + 'static>(
    fd: &Rc<OwnedFd>,
    write: &Rc<Write<B>>,
    supported: &mut bool,
    min_zero_copy: usize,
) -> Result<(), WriteError> {
    let len = write.buffer.as_ref().unwrap().as_ref().len();
    let mut written = 0;
    let mut zero_copy = *supported && len >= min_zero_copy;
    let fd_num = fd.as_raw_fd();
    while written < len {
        let flags = if zero_copy {
            // Let the kernel retry a backpressured send without another SQE.
            SendFlags::NOSIGNAL | SendFlags::from_bits_retain(libc::MSG_WAITALL as u32)
        } else {
            SendFlags::NOSIGNAL
        };
        let mut attempt = BufferFuture::new(
            Box::new((fd.clone(), write.clone())),
            |(_, write)| {
                let bytes = &write.buffer.as_ref().unwrap().as_ref()[written..];
                owned_send_entry(fd_num, bytes, flags, zero_copy)
            },
            fd_num,
            None,
            IOType::Send,
        );
        let result = attempt.primary().await;
        #[cfg(feature = "fault_injection")]
        if attempt.was_fault_injected() {
            return result
                .map(|_| ())
                .map_err(|errno| WriteError { written, errno });
        }
        drop(attempt);

        match result {
            Ok(0) => {
                return Err(WriteError {
                    written,
                    errno: Errno::IO,
                });
            }
            Ok(n) => {
                written += n;
                write.result.set(Err(WriteError {
                    written,
                    errno: Errno::CANCELED,
                }));
            }
            Err(Errno::OPNOTSUPP) if zero_copy => *supported = false,
            Err(Errno::NOMEM | Errno::NOBUFS) if zero_copy => {}
            Err(errno) => return Err(WriteError { written, errno }),
        }
        // Keep at most one release notification per logical write. Copy a
        // short send's suffix rather than waiting for its earlier release.
        zero_copy = false;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operations::{RecvFlags, recv, yield_io};
    use std::{
        net::{TcpListener, TcpStream},
        os::unix::net::UnixStream,
    };

    #[crate::test]
    async fn ordered_writer_keeps_short_sends_ordered_and_dropped_receipts_do_not_stall() {
        let (tx, rx) = tcp_pair();
        assert_ordered(tx, rx).await;
    }

    fn tcp_pair() -> (OwnedFd, OwnedFd) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let tx = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (rx, _) = listener.accept().unwrap();
        (tx.into(), rx.into())
    }

    #[crate::test]
    async fn ordered_writer_falls_back_on_unix_streams() {
        let (tx, rx) = UnixStream::pair().unwrap();
        assert_ordered(tx.into(), rx.into()).await;
    }

    async fn assert_ordered(tx: OwnedFd, rx: OwnedFd) {
        rustix::net::sockopt::set_socket_send_buffer_size(&tx, 4096).unwrap();
        let mut writer = OrderedWriter::new(tx, NonZeroUsize::new(2).unwrap());
        let len = 512 * 1024;
        drop(writer.enqueue(vec![b'A'; len]).await.unwrap());
        {
            let b = vec![b'B'; len];
            let addr = b.as_ptr();
            let receipt = writer.enqueue(b).await.unwrap();
            {
                let admission = writer.enqueue(vec![b'X'; len]);
                let mut admission = std::pin::pin!(admission);
                assert!(futures::poll!(&mut admission).is_pending());
                yield_io().await;
                assert!(futures::poll!(&mut admission).is_pending());
            }
            let read = spawn_task(async move {
                let mut offset = 0;
                let mut chunk = [0; 8192];
                loop {
                    let n = recv(&rx, &mut chunk, RecvFlags::empty(), None)
                        .await
                        .unwrap();
                    if n == 0 {
                        break;
                    }
                    for byte in &chunk[..n] {
                        assert_eq!(*byte, if offset < len { b'A' } else { b'B' });
                        offset += 1;
                    }
                }
                assert_eq!(offset, 2 * len);
            });
            writer.finish().await.unwrap();
            let (result, buffer) = receipt.recv().await.unwrap();
            assert_eq!(result, Ok(()));
            assert_eq!(buffer.as_ptr(), addr);
            read.await.unwrap();
        }
    }

    #[crate::test]
    async fn ordered_writer_stops_on_partial_error_and_returns_unwritten_buffers() {
        let (tx, rx) = UnixStream::pair().unwrap();
        rustix::net::sockopt::set_socket_send_buffer_size(&tx, 4096).unwrap();
        let mut writer = OrderedWriter::new(tx.into(), NonZeroUsize::new(2).unwrap());
        let first = writer.enqueue(vec![1; 512 * 1024]).await.unwrap();
        let second = writer.enqueue(vec![2]).await.unwrap();
        let rx = OwnedFd::from(rx);
        let mut byte = [0];
        assert_eq!(recv(&rx, &mut byte, RecvFlags::empty(), None).await, Ok(1));
        assert_eq!(byte, [1]);
        drop(rx);
        let (result, buffer) = first.recv().await.unwrap();
        let error = result.unwrap_err();
        assert_eq!(error.errno, Errno::PIPE);
        assert!((1..buffer.len()).contains(&error.written), "{error}");
        assert_eq!(
            second.recv().await.unwrap(),
            (
                Err(WriteError {
                    written: 0,
                    errno: error.errno
                }),
                vec![2]
            )
        );
        assert_eq!(
            writer.enqueue(vec![3]).await.unwrap_err(),
            (error.errno, vec![3])
        );
        assert_eq!(writer.finish().await, Err(error.errno));
    }

    #[test]
    fn ordered_writer_returns_queued_buffers_when_runtime_stops() {
        let (tx, _rx) = UnixStream::pair().unwrap();
        rustix::net::sockopt::set_socket_send_buffer_size(&tx, 4096).unwrap();
        let config = crate::Configuration::new()
            .set_exit_behavior(crate::configuration::ExitBehavior::WhenMainTaskCompletes);
        let (mut writer, queued) = crate::run_with_configuration(
            0,
            async move {
                let mut writer = OrderedWriter::new(tx.into(), NonZeroUsize::new(2).unwrap());
                drop(writer.enqueue(vec![1; 512 * 1024]).await.unwrap());
                let queued = writer.enqueue(vec![2]).await.unwrap();
                (writer, queued)
            },
            config,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            queued.try_recv().unwrap(),
            Some((
                Err(WriteError {
                    written: 0,
                    errno: Errno::CANCELED
                }),
                vec![2]
            ))
        );
        crate::run(0, async move {
            assert_eq!(
                writer.enqueue(vec![3]).await.unwrap_err(),
                (Errno::CANCELED, vec![3])
            );
        })
        .unwrap()
        .unwrap();
    }

    #[crate::test]
    async fn ordered_writer_drop_cancels_without_waiting_for_the_peer() {
        let (tx, rx) = UnixStream::pair().unwrap();
        assert_drop_cancels(tx.into(), rx.into()).await;
        let (tx, rx) = tcp_pair();
        assert_drop_cancels(tx, rx).await;
    }

    async fn assert_drop_cancels(tx: OwnedFd, rx: OwnedFd) {
        rustix::net::sockopt::set_socket_send_buffer_size(&tx, 4096).unwrap();
        let mut writer = OrderedWriter::new(tx, NonZeroUsize::new(2).unwrap());
        let first = writer.enqueue(vec![1; 512 * 1024]).await.unwrap();
        let second = writer.enqueue(vec![2]).await.unwrap();
        let mut byte = [0];
        assert_eq!(recv(&rx, &mut byte, RecvFlags::empty(), None).await, Ok(1));
        drop(writer);

        let deadline = Some(std::time::Instant::now() + std::time::Duration::from_secs(2));
        assert_eq!(
            second.recv_with_deadline(deadline).await.unwrap(),
            (
                Err(WriteError {
                    written: 0,
                    errno: Errno::CANCELED
                }),
                vec![2]
            )
        );
        // The first buffer may still need a release CQE. Let the peer consume
        // the accepted prefix without waiting for the receipt first.
        let mut bytes = vec![0; 512 * 1024];
        let mut total = 0;
        loop {
            let n = recv(
                &rx,
                &mut bytes[total..],
                RecvFlags::empty(),
                Some(std::time::Duration::from_secs(2)),
            )
            .await
            .unwrap();
            if n == 0 {
                break;
            }
            total += n;
            assert!(total < bytes.len() - 1);
        }
        assert!(bytes[..total].iter().all(|&byte| byte == 1));
        let (result, _) = first.recv_with_deadline(deadline).await.unwrap();
        assert_eq!(result.unwrap_err().errno, Errno::CANCELED);
    }
}
