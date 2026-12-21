// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Transfer a buffer to the ring and recover it on success or error.
//! Use `Rc<OwnedFd>` to avoid duplicating a descriptor on each submission.
//! Inline values move into stable, reusable request slots before submission.

use super::request::Slot;
use super::{
    Errno, Fd, IOType, IoFd, IsIoPoll, RecvFlags, SendFlags, UsizeFuture, opcode,
    timeout_from_deadline,
};
use futures::FutureExt;
use futures::future::FusedFuture;
use std::os::fd::{AsFd, AsRawFd};
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

mod vectors;
pub use vectors::*;

/// A buffer that can be read by the kernel.
///
/// # Safety
/// While the owner stays in place and is not accessed, the returned bytes
/// must remain readable, at the same address and unchanged, even if leaked.
pub unsafe trait IoBuf: 'static {
    fn as_bytes(&self) -> &[u8];

    fn slice(self, range: std::ops::Range<usize>) -> Slice<Self>
    where
        Self: Sized,
    {
        assert!(range.start <= range.end && range.end <= self.as_bytes().len());
        Slice {
            buffer: self,
            range,
        }
    }
}

/// A buffer that can be written by the kernel.
///
/// # Safety
/// The bytes must remain exclusively writable under the same conditions
/// as `IoBuf`. Any sequence of bytes must leave the owner valid.
pub unsafe trait IoBufMut: IoBuf {
    fn as_bytes_mut(&mut self) -> &mut [u8];
}

pub struct Slice<B> {
    buffer: B,
    range: std::ops::Range<usize>,
}

impl<B> Slice<B> {
    pub fn into_inner(self) -> B {
        self.buffer
    }
}

// SAFETY: A subslice has the same owner and access guarantees.
unsafe impl<B: IoBuf> IoBuf for Slice<B> {
    fn as_bytes(&self) -> &[u8] {
        &self.buffer.as_bytes()[self.range.clone()]
    }
}
unsafe impl<B: IoBufMut> IoBufMut for Slice<B> {
    fn as_bytes_mut(&mut self) -> &mut [u8] {
        &mut self.buffer.as_bytes_mut()[self.range.clone()]
    }
}

// SAFETY: These owners have exclusive storage while held by the request.
unsafe impl IoBuf for Vec<u8> {
    fn as_bytes(&self) -> &[u8] {
        self
    }
}
unsafe impl IoBufMut for Vec<u8> {
    fn as_bytes_mut(&mut self) -> &mut [u8] {
        self
    }
}
unsafe impl<const N: usize> IoBuf for [u8; N] {
    fn as_bytes(&self) -> &[u8] {
        self
    }
}
unsafe impl<const N: usize> IoBufMut for [u8; N] {
    fn as_bytes_mut(&mut self) -> &mut [u8] {
        self
    }
}
unsafe impl IoBuf for Box<[u8]> {
    fn as_bytes(&self) -> &[u8] {
        self
    }
}
unsafe impl IoBufMut for Box<[u8]> {
    fn as_bytes_mut(&mut self) -> &mut [u8] {
        self
    }
}
unsafe impl<const N: usize> IoBuf for Box<[u8; N]> {
    fn as_bytes(&self) -> &[u8] {
        &self[..]
    }
}
unsafe impl<const N: usize> IoBufMut for Box<[u8; N]> {
    fn as_bytes_mut(&mut self) -> &mut [u8] {
        &mut self[..]
    }
}
// SAFETY: Shared storage cannot be mutated while held by the request.
unsafe impl IoBuf for Rc<[u8]> {
    fn as_bytes(&self) -> &[u8] {
        self
    }
}
unsafe impl IoBuf for &'static [u8] {
    fn as_bytes(&self) -> &[u8] {
        self
    }
}
unsafe impl<const N: usize> IoBuf for &'static [u8; N] {
    fn as_bytes(&self) -> &[u8] {
        &self[..]
    }
}

#[must_use = "I/O starts when polled"]
pub struct OwnedFuture<B: 'static> {
    pub(crate) io: UsizeFuture<'static>,
    data: Option<Slot<B>>,
}

impl<B: 'static> OwnedFuture<B> {
    pub(super) fn error(data: B, errno: Errno) -> Self {
        Self {
            io: UsizeFuture::failed(errno),
            data: Some(Slot::new(data)),
        }
    }
    pub fn cancel(&self) {
        self.io.cancel()
    }
}

impl<B: 'static> Future for OwnedFuture<B> {
    type Output = (B, Result<usize, Errno>);

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let result = std::task::ready!(self.io.poll_unpin(cx));
        Poll::Ready((self.data.take().unwrap().finish(), result))
    }
}
impl<B: 'static> FusedFuture for OwnedFuture<B> {
    fn is_terminated(&self) -> bool {
        self.data.is_none()
    }
}
impl<B: 'static> IsIoPoll for OwnedFuture<B> {
    fn is_io_poll(&self) -> bool {
        self.io.is_io_poll()
    }
}

pub(super) fn submit<B: 'static>(
    fd: &impl IoFd,
    data: B,
    timeout: Option<Duration>,
    polled: bool,
    io_type: IOType,
    build: impl FnOnce(Fd, &mut B) -> Result<rustix_uring::squeue::Entry, Errno>,
) -> OwnedFuture<B> {
    let mut data = Slot::new(data);
    let io = match fd.retain().and_then(|fd| {
        let raw = fd.as_fd().as_raw_fd();
        let entry = data.prepare(|b| build(Fd(raw), b))?;
        Ok(UsizeFuture::with_polled(
            entry,
            raw,
            timeout,
            io_type,
            polled,
            data.resources(Some(fd)),
        ))
    }) {
        Ok(io) => io,
        Err(errno) => UsizeFuture::failed(errno),
    };
    OwnedFuture {
        io,
        data: Some(data),
    }
}

pub fn read<B: IoBufMut>(fd: &impl IoFd, buffer: B) -> OwnedFuture<B> {
    read_with_timeout(fd, buffer, None)
}

pub fn read_with_deadline<B: IoBufMut>(
    fd: &impl IoFd,
    buffer: B,
    deadline: Option<Instant>,
) -> OwnedFuture<B> {
    match timeout_from_deadline(deadline) {
        Ok(timeout) => read_with_timeout(fd, buffer, timeout),
        Err(e) => OwnedFuture::error(buffer, e),
    }
}

pub fn read_with_timeout<B: IoBufMut>(
    fd: &impl IoFd,
    buffer: B,
    timeout: Option<Duration>,
) -> OwnedFuture<B> {
    read_at(fd, buffer, u64::MAX, false, timeout)
}

pub fn pread<B: IoBufMut>(fd: &impl IoFd, buffer: B, offset: u64) -> OwnedFuture<B> {
    pread_polled(fd, buffer, offset, false)
}

pub fn pread_polled<B: IoBufMut>(
    fd: &impl IoFd,
    buffer: B,
    offset: u64,
    polled: bool,
) -> OwnedFuture<B> {
    read_at(fd, buffer, offset, polled, None)
}

pub(super) fn read_at<B: IoBufMut>(
    fd: &impl IoFd,
    buffer: B,
    offset: u64,
    polled: bool,
    timeout: Option<Duration>,
) -> OwnedFuture<B> {
    submit(fd, buffer, timeout, polled, IOType::Read, |fd, b| {
        let b = b.as_bytes_mut();
        Ok(opcode::Read::new(
            fd,
            b.as_mut_ptr(),
            b.len().try_into().map_err(|_| Errno::INVAL)?,
        )
        .offset(offset)
        .build())
    })
}

pub fn write<B: IoBuf>(fd: &impl IoFd, buffer: B) -> OwnedFuture<B> {
    write_with_timeout(fd, buffer, None)
}

pub fn write_with_deadline<B: IoBuf>(
    fd: &impl IoFd,
    buffer: B,
    deadline: Option<Instant>,
) -> OwnedFuture<B> {
    match timeout_from_deadline(deadline) {
        Ok(timeout) => write_with_timeout(fd, buffer, timeout),
        Err(e) => OwnedFuture::error(buffer, e),
    }
}

pub fn write_with_timeout<B: IoBuf>(
    fd: &impl IoFd,
    buffer: B,
    timeout: Option<Duration>,
) -> OwnedFuture<B> {
    write_at(fd, buffer, u64::MAX, false, timeout)
}

pub fn pwrite<B: IoBuf>(fd: &impl IoFd, buffer: B, offset: u64) -> OwnedFuture<B> {
    pwrite_polled(fd, buffer, offset, false)
}

pub fn pwrite_polled<B: IoBuf>(
    fd: &impl IoFd,
    buffer: B,
    offset: u64,
    polled: bool,
) -> OwnedFuture<B> {
    write_at(fd, buffer, offset, polled, None)
}

pub(super) fn write_at<B: IoBuf>(
    fd: &impl IoFd,
    buffer: B,
    offset: u64,
    polled: bool,
    timeout: Option<Duration>,
) -> OwnedFuture<B> {
    submit(fd, buffer, timeout, polled, IOType::Write, |fd, b| {
        let b = b.as_bytes();
        Ok(opcode::Write::new(
            fd,
            b.as_ptr(),
            b.len().try_into().map_err(|_| Errno::INVAL)?,
        )
        .offset(offset)
        .build())
    })
}

pub fn send<B: IoBuf>(
    fd: &impl IoFd,
    buffer: B,
    flags: SendFlags,
    timeout: Option<Duration>,
) -> OwnedFuture<B> {
    submit(fd, buffer, timeout, false, IOType::Send, |fd, b| {
        if flags.bits() & libc::MSG_ZEROCOPY as u32 != 0 {
            return Err(Errno::INVAL);
        }
        let b = b.as_bytes();
        Ok(opcode::Send::new(
            fd,
            b.as_ptr(),
            b.len().try_into().map_err(|_| Errno::INVAL)?,
        )
        .flags(flags)
        .build())
    })
}

pub fn recv<B: IoBufMut>(
    fd: &impl IoFd,
    buffer: B,
    flags: RecvFlags,
    timeout: Option<Duration>,
) -> OwnedFuture<B> {
    submit(fd, buffer, timeout, false, IOType::Recv, |fd, b| {
        let b = b.as_bytes_mut();
        Ok(opcode::Recv::new(
            fd,
            b.as_mut_ptr(),
            b.len().try_into().map_err(|_| Errno::INVAL)?,
        )
        .flags(flags)
        .build())
    })
}
