// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::rc::Rc;

/// A buffer that can be read by the kernel.
///
/// # Safety
/// After `as_bytes` returns, the kernel may keep reading the slice after
/// the Rust borrow ends. While the owner stays in place and is not accessed,
/// the bytes must remain readable at the same address and unchanged, even
/// if the owner is leaked. Other handles must not invalidate this guarantee.
/// A registration, if supplied before moving the owner into a request, must
/// still cover the slice obtained at its final address.
pub unsafe trait IoBuf: 'static {
    fn as_bytes(&self) -> &[u8];

    /// If present, the entire byte range must lie in this registration.
    fn registration(&self) -> Option<super::Registration> {
        None
    }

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
/// The slice returned by `as_bytes_mut` must remain exclusively writable
/// under the same conditions as [`IoBuf`], including registration coverage.
/// No other handle may read or write it. Any sequence of bytes, including a
/// partial write followed by an error, must leave the owner valid.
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

// SAFETY: Slicing only narrows the range retained and registered by B.
unsafe impl<B: IoBuf> IoBuf for Slice<B> {
    fn registration(&self) -> Option<super::Registration> {
        self.buffer.registration()
    }
    fn as_bytes(&self) -> &[u8] {
        &self.buffer.as_bytes()[self.range.clone()]
    }
}
// SAFETY: The subslice inherits B's exclusive access and partial-write guarantee.
unsafe impl<B: IoBufMut> IoBufMut for Slice<B> {
    fn as_bytes_mut(&mut self) -> &mut [u8] {
        &mut self.buffer.as_bytes_mut()[self.range.clone()]
    }
}

// SAFETY: The request owns the vector and cannot resize it during the read.
unsafe impl IoBuf for Vec<u8> {
    fn as_bytes(&self) -> &[u8] {
        self
    }
}
// SAFETY: The vector uniquely owns its allocation. Writes affect only live bytes,
// not the length or capacity, and every byte value is valid.
unsafe impl IoBufMut for Vec<u8> {
    fn as_bytes_mut(&mut self) -> &mut [u8] {
        self
    }
}
// SAFETY: The request keeps the inline array at its final address without mutation.
unsafe impl<const N: usize> IoBuf for [u8; N] {
    fn as_bytes(&self) -> &[u8] {
        self
    }
}
// SAFETY: The stationary array has no other owner and accepts any byte pattern.
unsafe impl<const N: usize> IoBufMut for [u8; N] {
    fn as_bytes_mut(&mut self) -> &mut [u8] {
        self
    }
}
// SAFETY: The stationary box retains the initialized slice without mutation.
unsafe impl IoBuf for Box<[u8]> {
    fn as_bytes(&self) -> &[u8] {
        self
    }
}
// SAFETY: The box uniquely owns the slice. Partial writes preserve valid bytes.
unsafe impl IoBufMut for Box<[u8]> {
    fn as_bytes_mut(&mut self) -> &mut [u8] {
        self
    }
}
// SAFETY: The stationary box retains the initialized array without mutation.
unsafe impl<const N: usize> IoBuf for Box<[u8; N]> {
    fn as_bytes(&self) -> &[u8] {
        &self[..]
    }
}
// SAFETY: Only this box owns the array and every byte pattern is valid.
unsafe impl<const N: usize> IoBufMut for Box<[u8; N]> {
    fn as_bytes_mut(&mut self) -> &mut [u8] {
        &mut self[..]
    }
}
// SAFETY: The request's strong reference prevents both deallocation and
// exclusive access through another Rc. The bytes have no interior mutability.
unsafe impl IoBuf for Rc<[u8]> {
    fn as_bytes(&self) -> &[u8] {
        self
    }
}
// SAFETY: The shared slice stays immutable and live for the whole program.
unsafe impl IoBuf for &'static [u8] {
    fn as_bytes(&self) -> &[u8] {
        self
    }
}
// SAFETY: Coercing the immutable static array to a slice preserves its lifetime.
unsafe impl<const N: usize> IoBuf for &'static [u8; N] {
    fn as_bytes(&self) -> &[u8] {
        &self[..]
    }
}
