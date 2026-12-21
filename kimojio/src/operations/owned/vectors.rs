// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::cell::RefCell;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use futures::future::FusedFuture;
use rustix::io_uring::iovec;
use rustix_uring::opcode;

use super::{IoBuf, IoBufMut, OwnedFuture, submit};
use crate::Errno;
use crate::io_type::IOType;
use crate::operations::{IoFd, IsIoPoll, timeout_from_deadline};

/// Owned buffers for gathering writes: arrays, vectors, boxed slices, or
/// heterogeneous pairs and triples of [`IoBuf`] values.
pub trait IoBufs: sealed::Gather {}
impl<B: sealed::Gather> IoBufs for B {}

/// Owned buffers for scattering reads. Each element must implement [`IoBufMut`].
pub trait IoBufsMut: IoBufs + sealed::Scatter {}
impl<B: sealed::Scatter> IoBufsMut for B {}

// Only visit fields of the placed collection, never temporary slices. In
// particular, every mutable slice must stay disjoint from all the others.
mod sealed {
    use super::{IoBuf, IoBufMut};

    pub trait Gather: 'static {
        fn count_bufs(&self) -> usize;
        fn gather<'a>(&'a self, visit: impl FnMut(&'a [u8]));
    }

    pub trait Scatter: Gather {
        fn scatter<'a>(&'a mut self, visit: impl FnMut(&'a mut [u8]));
    }

    impl<B: IoBuf, const N: usize> Gather for [B; N] {
        fn count_bufs(&self) -> usize {
            self.len()
        }
        fn gather<'a>(&'a self, mut visit: impl FnMut(&'a [u8])) {
            for buf in self.iter() {
                visit(buf.as_bytes());
            }
        }
    }
    impl<B: IoBufMut, const N: usize> Scatter for [B; N] {
        fn scatter<'a>(&'a mut self, mut visit: impl FnMut(&'a mut [u8])) {
            for buf in self.iter_mut() {
                visit(buf.as_bytes_mut());
            }
        }
    }
    impl<B: IoBuf> Gather for Vec<B> {
        fn count_bufs(&self) -> usize {
            self.len()
        }
        fn gather<'a>(&'a self, mut visit: impl FnMut(&'a [u8])) {
            for buf in self.iter() {
                visit(buf.as_bytes());
            }
        }
    }
    impl<B: IoBufMut> Scatter for Vec<B> {
        fn scatter<'a>(&'a mut self, mut visit: impl FnMut(&'a mut [u8])) {
            for buf in self.iter_mut() {
                visit(buf.as_bytes_mut());
            }
        }
    }
    impl<B: IoBuf> Gather for Box<[B]> {
        fn count_bufs(&self) -> usize {
            self.len()
        }
        fn gather<'a>(&'a self, mut visit: impl FnMut(&'a [u8])) {
            for buf in self.iter() {
                visit(buf.as_bytes());
            }
        }
    }
    impl<B: IoBufMut> Scatter for Box<[B]> {
        fn scatter<'a>(&'a mut self, mut visit: impl FnMut(&'a mut [u8])) {
            for buf in self.iter_mut() {
                visit(buf.as_bytes_mut());
            }
        }
    }
    impl<A: IoBuf, B: IoBuf> Gather for (A, B) {
        fn count_bufs(&self) -> usize {
            2
        }
        fn gather<'a>(&'a self, mut visit: impl FnMut(&'a [u8])) {
            visit(self.0.as_bytes());
            visit(self.1.as_bytes());
        }
    }
    impl<A: IoBufMut, B: IoBufMut> Scatter for (A, B) {
        fn scatter<'a>(&'a mut self, mut visit: impl FnMut(&'a mut [u8])) {
            visit(self.0.as_bytes_mut());
            visit(self.1.as_bytes_mut());
        }
    }
    impl<A: IoBuf, B: IoBuf, C: IoBuf> Gather for (A, B, C) {
        fn count_bufs(&self) -> usize {
            3
        }
        fn gather<'a>(&'a self, mut visit: impl FnMut(&'a [u8])) {
            visit(self.0.as_bytes());
            visit(self.1.as_bytes());
            visit(self.2.as_bytes());
        }
    }
    impl<A: IoBufMut, B: IoBufMut, C: IoBufMut> Scatter for (A, B, C) {
        fn scatter<'a>(&'a mut self, mut visit: impl FnMut(&'a mut [u8])) {
            visit(self.0.as_bytes_mut());
            visit(self.1.as_bytes_mut());
            visit(self.2.as_bytes_mut());
        }
    }
}

const INLINE: usize = 8;
const MAX_IOVECS: usize = libc::UIO_MAXIOV as usize;
const EMPTY: iovec = iovec {
    iov_base: std::ptr::null_mut(),
    iov_len: 0,
};

thread_local! {
    static OVERFLOW: RefCell<Vec<Vec<iovec>>> = const { RefCell::new(Vec::new()) };
}

struct Descriptors {
    inline: [iovec; INLINE],
    overflow: Vec<iovec>,
}

impl Descriptors {
    fn prepare(&mut self, count: usize) -> Result<&mut [iovec], Errno> {
        if count > MAX_IOVECS {
            return Err(Errno::INVAL);
        }
        if count <= INLINE {
            return Ok(&mut self.inline[..count]);
        }
        if self.overflow.capacity() == 0 {
            self.overflow = OVERFLOW.with_borrow_mut(|pool| pool.pop().unwrap_or_default());
        }
        self.overflow.resize_with(count, || EMPTY);
        Ok(&mut self.overflow)
    }
}

impl Drop for Descriptors {
    fn drop(&mut self) {
        if self.overflow.capacity() != 0 {
            self.overflow.clear();
            let _ = OVERFLOW.try_with(|pool| {
                let mut pool = pool.borrow_mut();
                // Don't retain an arbitrarily large burst of concurrent requests.
                if pool.len() < 256 {
                    pool.push(std::mem::take(&mut self.overflow));
                }
            });
        }
    }
}

/// A reusable vectored request. Unlike [`readv`] and [`writev`], its methods
/// return the entire request, keeping descriptor capacity for the next call.
/// You can freely edit or replace `buffers` between operations.
pub struct Vectored<B> {
    pub buffers: B,
    descriptors: Descriptors,
}

impl<B> Vectored<B> {
    pub fn new(buffers: B) -> Self {
        Self {
            buffers,
            descriptors: Descriptors {
                inline: [const { EMPTY }; INLINE],
                overflow: Vec::new(),
            },
        }
    }
}

impl<B: IoBufs> Vectored<B> {
    pub(in crate::operations) fn for_write(&mut self) -> Result<&mut [iovec], Errno> {
        let descriptors = self.descriptors.prepare(self.buffers.count_bufs())?;
        let mut slots = descriptors.iter_mut();
        self.buffers.gather(|bytes| {
            *slots.next().unwrap() = iovec {
                iov_base: bytes.as_ptr().cast_mut().cast(),
                iov_len: bytes.len(),
            };
        });
        Ok(descriptors)
    }

    /// Gather a write, returning the request even on failure.
    pub fn writev(
        self,
        fd: &impl IoFd,
        offset: Option<u64>,
        timeout: Option<Duration>,
    ) -> OwnedFuture<Self> {
        submit(fd, self, timeout, false, IOType::Write, |fd, request| {
            let vectors = request.for_write()?;
            Ok(
                opcode::Writev::new(fd, vectors.as_ptr(), vectors.len() as u32)
                    .offset(offset.unwrap_or(u64::MAX))
                    .build(),
            )
        })
    }
}

impl<B: IoBufsMut> Vectored<B> {
    pub(in crate::operations) fn for_read(&mut self) -> Result<&mut [iovec], Errno> {
        let descriptors = self.descriptors.prepare(self.buffers.count_bufs())?;
        let mut slots = descriptors.iter_mut();
        self.buffers.scatter(|bytes| {
            *slots.next().unwrap() = iovec {
                iov_base: bytes.as_mut_ptr().cast(),
                iov_len: bytes.len(),
            };
        });
        Ok(descriptors)
    }

    /// Scatter a read, returning the request even on failure.
    pub fn readv(
        self,
        fd: &impl IoFd,
        offset: Option<u64>,
        timeout: Option<Duration>,
    ) -> OwnedFuture<Self> {
        submit(fd, self, timeout, false, IOType::Read, |fd, request| {
            let vectors = request.for_read()?;
            Ok(
                opcode::Readv::new(fd, vectors.as_ptr(), vectors.len() as u32)
                    .offset(offset.unwrap_or(u64::MAX))
                    .build(),
            )
        })
    }
}

/// Returns the original buffer collection and the transfer result.
#[must_use = "await the future to recover the buffers"]
pub struct VectoredFuture<B: 'static> {
    inner: OwnedFuture<Vectored<B>>,
}

impl<B> VectoredFuture<B> {
    /// Request cancellation. Await the future to recover the buffers.
    pub fn cancel(&self) {
        self.inner.cancel();
    }
}

impl<B> Future for VectoredFuture<B> {
    type Output = (B, Result<usize, Errno>);

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.inner)
            .poll(cx)
            .map(|(request, result)| (request.buffers, result))
    }
}

impl<B> FusedFuture for VectoredFuture<B> {
    fn is_terminated(&self) -> bool {
        self.inner.is_terminated()
    }
}

impl<B> IsIoPoll for VectoredFuture<B> {
    fn is_io_poll(&self) -> bool {
        self.inner.is_io_poll()
    }
}

/// Write buffers in order at `offset` or the current file position (`None`).
/// Returns the buffers and the total number of bytes written or an error.
pub fn writev<B: IoBufs>(fd: &impl IoFd, buffers: B, offset: Option<u64>) -> VectoredFuture<B> {
    writev_with_timeout(fd, buffers, offset, None)
}

/// Like [`writev`] with an optional relative timeout.
pub fn writev_with_timeout<B: IoBufs>(
    fd: &impl IoFd,
    buffers: B,
    offset: Option<u64>,
    timeout: Option<Duration>,
) -> VectoredFuture<B> {
    VectoredFuture {
        inner: Vectored::new(buffers).writev(fd, offset, timeout),
    }
}

/// Like [`writev`] with an optional absolute deadline.
pub fn writev_with_deadline<B: IoBufs>(
    fd: &impl IoFd,
    buffers: B,
    offset: Option<u64>,
    deadline: Option<Instant>,
) -> VectoredFuture<B> {
    let request = Vectored::new(buffers);
    VectoredFuture {
        inner: match timeout_from_deadline(deadline) {
            Ok(timeout) => request.writev(fd, offset, timeout),
            Err(error) => OwnedFuture::error(request, error),
        },
    }
}

/// Fill buffers in order at `offset` or the current file position (`None`).
/// Returns the buffers and the total number of bytes read or an error.
pub fn readv<B: IoBufsMut>(fd: &impl IoFd, buffers: B, offset: Option<u64>) -> VectoredFuture<B> {
    readv_with_timeout(fd, buffers, offset, None)
}

/// Like [`readv`] with an optional relative timeout.
pub fn readv_with_timeout<B: IoBufsMut>(
    fd: &impl IoFd,
    buffers: B,
    offset: Option<u64>,
    timeout: Option<Duration>,
) -> VectoredFuture<B> {
    VectoredFuture {
        inner: Vectored::new(buffers).readv(fd, offset, timeout),
    }
}

/// Like [`readv`] with an optional absolute deadline.
pub fn readv_with_deadline<B: IoBufsMut>(
    fd: &impl IoFd,
    buffers: B,
    offset: Option<u64>,
    deadline: Option<Instant>,
) -> VectoredFuture<B> {
    let request = Vectored::new(buffers);
    VectoredFuture {
        inner: match timeout_from_deadline(deadline) {
            Ok(timeout) => request.readv(fd, offset, timeout),
            Err(error) => OwnedFuture::error(request, error),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operations::owned;
    use crate::pipe::pipe;

    #[crate::test]
    async fn gather_then_scatter_across_different_boundaries() {
        let (reader, writer) = pipe().unwrap();
        let (sent, result) = owned::writev(&writer, (*b"ab", vec![b'c'], b"de"), None).await;
        assert_eq!(result, Ok(5));
        assert_eq!(sent.1, b"c");
        let (received, result) = owned::readv(&reader, ([0; 1], vec![b'-'; 5]), None).await;
        assert_eq!(result, Ok(5));
        assert_eq!(received.0, *b"a");
        assert_eq!(received.1, b"bcde-");
    }

    #[test]
    fn overflow_is_reused_and_rebuilt_for_new_buffers() {
        let count = INLINE + 1;
        let mut request = Vectored::new(vec![[0; 2]; count]);
        let storage = request.for_read().unwrap().as_ptr();
        request.buffers.truncate(1);
        assert_eq!(request.for_write().unwrap().len(), 1);
        request.buffers.resize(count, [1; 2]);
        assert_eq!(request.for_read().unwrap().as_ptr(), storage);
        drop(request);

        let mut next = Vectored::new(vec![[0; 3]; count].into_boxed_slice());
        let last = next.buffers[count - 1].as_ptr();
        let vectors = next.for_write().unwrap();
        assert_eq!(vectors.as_ptr(), storage);
        assert_eq!(vectors[count - 1].iov_base.cast_const().cast::<u8>(), last);
        assert_eq!(vectors[count - 1].iov_len, 3);
    }

    #[test]
    fn validation_errors_return_all_buffers() {
        let (reader, writer) = pipe().unwrap();
        let deadline = crate::clock_now() - Duration::from_secs(1);
        let (buffers, result) = futures::executor::block_on(readv_with_deadline(
            &reader,
            [[1; 3]; 2],
            None,
            Some(deadline),
        ));
        assert_eq!(result, Err(Errno::TIMEDOUT));
        assert_eq!(buffers, [[1; 3]; 2]);

        let (buffers, result) =
            futures::executor::block_on(writev(&writer, vec![[1]; MAX_IOVECS + 1], None));
        assert_eq!(result, Err(Errno::INVAL));
        assert_eq!(buffers.len(), MAX_IOVECS + 1);
    }
}
