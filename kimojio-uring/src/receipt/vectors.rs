// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![forbid(unsafe_code)]

use super::{IoBuf, IoBufMut, iovec};
use crate::InvalidRequest;
use std::cell::RefCell;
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
    fn prepare(&mut self, count: usize) -> Result<&mut [iovec], InvalidRequest> {
        if count > MAX_IOVECS {
            return Err(InvalidRequest::TooManyBuffers);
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

/// Reusable descriptor storage for a collection of buffers.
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
    pub(super) fn for_write(&mut self) -> Result<&mut [iovec], InvalidRequest> {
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
}
impl<B: IoBufsMut> Vectored<B> {
    pub(super) fn for_read(&mut self) -> Result<&mut [iovec], InvalidRequest> {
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
