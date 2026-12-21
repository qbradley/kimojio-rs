// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;
use owned::{IoBuf, IoBufMut, OwnedFuture};
use std::cell::RefCell;
use std::io::IoSliceMut;

thread_local! {
    static BUFFERS: RefCell<Vec<Vec<u8>>> = const { RefCell::new(Vec::new()) };
}

pub(crate) enum Buffer {
    Inline([u8; 64], usize),
    Large(Vec<u8>, usize),
}

impl Buffer {
    pub(super) fn new(len: usize, aligned: bool) -> Self {
        if !aligned && len <= 64 {
            return Self::Inline([0; 64], len);
        }
        let mut bytes = BUFFERS.with_borrow_mut(Vec::pop).unwrap_or_default();
        let padding = if aligned { 4095 } else { 0 };
        bytes.resize(len + padding, 0);
        let start = if aligned {
            bytes.as_ptr().align_offset(4096)
        } else {
            0
        };
        bytes.truncate(start + len);
        Self::Large(bytes, start)
    }

    pub(super) fn copy(bytes: &[u8], aligned: bool) -> Self {
        let mut buffer = Self::new(bytes.len(), aligned);
        buffer.as_bytes_mut().copy_from_slice(bytes);
        buffer
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        if let Self::Large(bytes, _) = self
            && bytes.capacity() <= 1024 * 1024
        {
            let _ = BUFFERS.try_with(|pool| {
                let mut pool = pool.borrow_mut();
                if pool.len() < 32 {
                    pool.push(std::mem::take(bytes));
                }
            });
        }
    }
}

// SAFETY: Both variants exclusively own their bytes in a stable request slot.
unsafe impl IoBuf for Buffer {
    fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Inline(bytes, len) => &bytes[..*len],
            Self::Large(bytes, start) => &bytes[*start..],
        }
    }
}
unsafe impl IoBufMut for Buffer {
    fn as_bytes_mut(&mut self) -> &mut [u8] {
        match self {
            Self::Inline(bytes, len) => &mut bytes[..*len],
            Self::Large(bytes, start) => &mut bytes[*start..],
        }
    }
}

/// Input bytes have already been copied, so the caller can reuse them immediately.
pub type WriteFuture = BorrowedFuture<'static, 'static>;

enum Destination<'a, 'b> {
    None,
    Bytes(&'a mut [u8]),
    Slices(&'a mut [IoSliceMut<'b>]),
}

/// Only this future can copy completed bytes back to the caller.
#[must_use = "I/O starts when polled"]
pub struct BorrowedFuture<'a, 'b> {
    pub(crate) inner: OwnedFuture<Buffer>,
    destination: Destination<'a, 'b>,
}

impl<'a, 'b> BorrowedFuture<'a, 'b> {
    pub(super) fn write(inner: OwnedFuture<Buffer>) -> Self {
        Self {
            inner,
            destination: Destination::None,
        }
    }
    pub(super) fn read(inner: OwnedFuture<Buffer>, buf: &'a mut [u8]) -> Self {
        Self {
            inner,
            destination: Destination::Bytes(buf),
        }
    }
    pub(super) fn readv(inner: OwnedFuture<Buffer>, buffers: &'a mut [IoSliceMut<'b>]) -> Self {
        Self {
            inner,
            destination: Destination::Slices(buffers),
        }
    }
    pub fn cancel(&self) {
        self.inner.cancel()
    }
}

impl Future for BorrowedFuture<'_, '_> {
    type Output = Result<usize, Errno>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let (buffer, result) = std::task::ready!(self.inner.poll_unpin(cx));
        let n = result?;
        // MSG_TRUNC may report the datagram length rather than the copied length.
        let bytes = buffer.as_bytes();
        let mut src = &bytes[..n.min(bytes.len())];
        match &mut self.destination {
            Destination::None => {}
            Destination::Bytes(dst) => dst[..src.len()].copy_from_slice(src),
            Destination::Slices(slices) => {
                for dst in slices.iter_mut() {
                    let len = dst.len().min(src.len());
                    dst[..len].copy_from_slice(&src[..len]);
                    src = &src[len..];
                    if src.is_empty() {
                        break;
                    }
                }
            }
        }
        Poll::Ready(Ok(n))
    }
}

impl FusedFuture for BorrowedFuture<'_, '_> {
    fn is_terminated(&self) -> bool {
        self.inner.is_terminated()
    }
}
impl IsIoPoll for BorrowedFuture<'_, '_> {
    fn is_io_poll(&self) -> bool {
        self.inner.is_io_poll()
    }
}
