// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::OperationError;
use crate::op::{self, Request, Single};
use crate::{
    Buffer, BufferMut, File, Id, InvalidRequest, Operation, Resources, Ring, RingError, RingState,
    SubmitError, gather, raw::Submission,
};
use rustix::fs::{Advice, FallocateFlags};
use rustix::io_uring::{IoringFsyncFlags, IoringOp, io_uring_ptr, io_uring_sqe, iovec};
use rustix::mm::{self, MapFlags, ProtFlags};
use std::ptr::{self, NonNull};

/// A privately owned, zero-initialized anonymous mapping for [`Ring::madvise`].
#[derive(Debug)]
pub struct Mapping {
    addr: NonNull<u8>,
    len: usize,
}

impl Mapping {
    /// Allocate `len` bytes. Zero and lengths exceeding `isize::MAX` are invalid.
    pub fn new(len: usize) -> Result<Self, RingError> {
        if len == 0 || len > isize::MAX as usize {
            return Err(RingError::InvalidMappingSize);
        }
        // SAFETY: Fresh anonymous pages, no fixed address or existing aliases.
        let addr = unsafe {
            mm::mmap_anonymous(
                ptr::null_mut(),
                len,
                ProtFlags::READ | ProtFlags::WRITE,
                MapFlags::PRIVATE,
            )?
        };
        let Some(addr) = NonNull::new(addr.cast()) else {
            // SAFETY: Release the fresh mapping that cannot back a Rust slice.
            unsafe {
                let _ = mm::munmap(addr, len);
            }
            return Err(RingError::NullMapping);
        };
        Ok(Self { addr, len })
    }

    // Pools access disjoint ranges while Linux owns others. Never borrow
    // the entire allocation to derive those addresses.
    pub(super) fn as_ptr(&self) -> *mut u8 {
        self.addr.as_ptr()
    }
}

impl AsRef<[u8]> for Mapping {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: The mapping stays initialized and readable for this borrow.
        unsafe { std::slice::from_raw_parts(self.addr.as_ptr(), self.len) }
    }
}

impl AsMut<[u8]> for Mapping {
    fn as_mut(&mut self) -> &mut [u8] {
        // SAFETY: Submission takes ownership, excluding any concurrent advice.
        unsafe { std::slice::from_raw_parts_mut(self.addr.as_ptr(), self.len) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: Sole owner of the original mapping, no outstanding accesses.
        unsafe {
            let _ = mm::munmap(self.addr.as_ptr().cast(), self.len);
        }
    }
}

/// Access hints that preserve both the mapping and its contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum MemoryAdvice {
    Normal = mm::Advice::Normal as u32,
    Random = mm::Advice::Random as u32,
    Sequential = mm::Advice::Sequential as u32,
    WillNeed = mm::Advice::WillNeed as u32,
}

/// A scalar read into an owned or registered destination.
#[derive(Debug)]
pub struct Read {
    pub file: File,
    pub buffer: BufferMut,
    pub offset: Option<u64>,
}

/// Append to spare capacity at the current file position.
pub fn read_append(file: File, buffer: impl Into<BufferMut>) -> Request<Read> {
    Request(Read {
        file,
        buffer: buffer.into(),
        offset: None,
    })
}

/// Read without changing the current file position.
pub fn pread_append(file: File, buffer: impl Into<BufferMut>, offset: u64) -> Request<Read> {
    Request(Read {
        file,
        buffer: buffer.into(),
        offset: Some(offset),
    })
}

impl Single for Read {
    fn file(&self) -> Option<File> {
        Some(self.file)
    }

    #[inline(always)]
    fn prepare_sqe(
        &mut self,
        state: &RingState,
        sqe: &mut io_uring_sqe,
    ) -> Result<(), SubmitError> {
        op::positioned(state, sqe, self.file, IoringOp::Read, self.offset)?;
        op::fixed_buffer(sqe, self.buffer.fixed_index(state.identity)?);
        op::read_buffer(sqe, self.buffer.spare_capacity_mut())
    }
    fn into_operation(self, _: &mut Submission, _: &mut Resources) -> Operation {
        Operation::Read(self.buffer)
    }
}

/// Owned destinations for a vectored read.
#[derive(Debug)]
pub struct ReadVectors {
    pub file: File,
    pub buffers: Vec<Vec<u8>>,
    pub offset: Option<u64>,
}

/// Read into the spare capacity of successive vectors.
pub fn readv(file: File, buffers: Vec<Vec<u8>>, offset: Option<u64>) -> Request<ReadVectors> {
    Request(ReadVectors {
        file,
        buffers,
        offset,
    })
}

impl Single for ReadVectors {
    fn file(&self) -> Option<File> {
        Some(self.file)
    }

    #[inline(always)]
    fn prepare_sqe(
        &mut self,
        state: &RingState,
        sqe: &mut io_uring_sqe,
    ) -> Result<(), SubmitError> {
        op::positioned(state, sqe, self.file, IoringOp::Readv, self.offset)?;
        if self.buffers.len() > 1024 {
            return Err(SubmitError::Invalid(InvalidRequest::TooManyBuffers));
        }
        if self.buffers.iter().all(|b| b.len() == b.capacity()) {
            return Err(SubmitError::Invalid(InvalidRequest::NoSpareCapacity));
        }
        Ok(())
    }
    #[inline(always)]
    fn into_operation(mut self, submission: &mut Submission, storage: &mut Resources) -> Operation {
        let sqe = &mut submission.entry;
        let iov = storage.scratch.iovecs(self.buffers.len());
        let mut slots = iov.iter_mut();
        let mut last = None;
        for buffer in &mut self.buffers {
            let spare = buffer.spare_capacity_mut();
            if !spare.is_empty() {
                last = Some(slots.next().unwrap().write(iovec {
                    iov_base: spare.as_mut_ptr().cast(),
                    iov_len: spare.len(),
                }));
            }
        }
        let count = self.buffers.len() - slots.len();
        if count == 1 && gather::scalar(std::slice::from_ref(last.unwrap()), sqe) {
            sqe.opcode = IoringOp::Read;
        } else {
            sqe.addr_or_splice_off_in.addr = io_uring_ptr::new(iov.as_mut_ptr().cast());
            sqe.len.len = count as u32;
        }
        Operation::Readv(self.buffers)
    }
}

/// An owned mapping and its access hint.
#[derive(Debug)]
pub struct AdviseMemory {
    pub mapping: Mapping,
    pub advice: MemoryAdvice,
}

/// Advise on a whole anonymous mapping.
pub fn madvise(mapping: Mapping, advice: MemoryAdvice) -> Request<AdviseMemory> {
    Request(AdviseMemory { mapping, advice })
}

impl Mapping {
    pub(super) fn advice_entry(&self, advice: MemoryAdvice) -> Result<io_uring_sqe, SubmitError> {
        let mut sqe = op::entry(IoringOp::Madvise);
        let len = self
            .len
            .try_into()
            .map_err(|_| InvalidRequest::LengthOverflow)?;
        op::payload(&mut sqe, self.addr.as_ptr(), len);
        sqe.op_flags.sync_range_flags = advice as u32;
        Ok(sqe)
    }
}

impl Single for AdviseMemory {
    fn file(&self) -> Option<File> {
        None
    }

    fn prepare_sqe(&mut self, _: &RingState, sqe: &mut io_uring_sqe) -> Result<(), SubmitError> {
        *sqe = self.mapping.advice_entry(self.advice)?;
        Ok(())
    }
    fn into_operation(self, _: &mut Submission, _: &mut Resources) -> Operation {
        Operation::Madvise(self.mapping)
    }
}

/// # Safety
/// A successful completion must have initialized the first `n` spare
/// bytes across these vectors, in order, with no intervening length changes.
#[inline]
pub(super) unsafe fn finish_read(buffers: &mut [Vec<u8>], result: Result<usize, OperationError>) {
    let Ok(mut remaining) = result else { return };
    for buffer in buffers {
        if remaining == 0 {
            break;
        }
        let n = remaining.min(buffer.capacity() - buffer.len());
        // SAFETY: Only publish the initialized part of this spare region.
        unsafe { buffer.set_len(buffer.len() + n) };
        remaining -= n;
    }
    assert_eq!(remaining, 0);
}

impl<S: std::borrow::BorrowMut<crate::RingState>> Ring<S> {
    /// Append to spare capacity at the current file position. Refusal returns
    /// the vector immediately; otherwise [`crate::Handler::read`] returns it.
    pub fn read_append(
        &mut self,
        file: File,
        buffer: Vec<u8>,
    ) -> Result<Id, (SubmitError, Vec<u8>)> {
        self.read_append_buffer(file, buffer.into())
            .map_err(BufferMut::owned_error)
    }

    /// Like [`Self::read_append`], but read from `offset` without moving the file position.
    pub fn pread_append(
        &mut self,
        file: File,
        buffer: Vec<u8>,
        offset: u64,
    ) -> Result<Id, (SubmitError, Vec<u8>)> {
        self.pread_append_buffer(file, buffer.into(), offset)
            .map_err(BufferMut::owned_error)
    }

    /// Append to a vector or fixed range at the current file position.
    /// Fixed leases use READ_FIXED. [`crate::Handler::read_into`] returns the destination.
    pub fn read_append_buffer(
        &mut self,
        file: File,
        buffer: BufferMut,
    ) -> Result<Id, (SubmitError, BufferMut)> {
        self.submit(crate::op::read_append(file, buffer))
            .map_err(|(e, r)| (e, r.0.buffer))
    }

    /// Like [`Self::read_append_buffer`], without moving the file position.
    pub fn pread_append_buffer(
        &mut self,
        file: File,
        buffer: BufferMut,
        offset: u64,
    ) -> Result<Id, (SubmitError, BufferMut)> {
        self.submit(crate::op::pread_append(file, buffer, offset))
            .map_err(|(e, r)| (e, r.0.buffer))
    }

    /// Append into up to 1024 vectors in order, starting at `offset` or using
    /// the current position for `None`. At least one vector needs spare capacity.
    /// Refusal or [`crate::Handler::readv`] returns all the vectors.
    pub fn readv(
        &mut self,
        file: File,
        buffers: Vec<Vec<u8>>,
        offset: Option<u64>,
    ) -> Result<Id, (SubmitError, Vec<Vec<u8>>)> {
        self.submit(crate::op::readv(file, buffers, offset))
            .map_err(|(e, r)| (e, r.0.buffers))
    }

    /// Write at the current position. Refusal returns the buffer immediately;
    /// otherwise [`crate::Handler::written`] returns it, including on short writes.
    pub fn write(&mut self, file: File, buffer: Buffer) -> Result<Id, (SubmitError, Buffer)> {
        self.submit(crate::op::write(file, buffer))
            .map_err(|(err, request)| (err, request.0.buffer))
    }

    /// Like [`Self::write`], but at `offset` without moving the file position.
    /// On Linux an append-mode descriptor still writes at EOF.
    pub fn pwrite(
        &mut self,
        file: File,
        buffer: Buffer,
        offset: u64,
    ) -> Result<Id, (SubmitError, Buffer)> {
        self.submit(crate::op::pwrite(file, buffer, offset))
            .map_err(|(err, request)| (err, request.0.buffer))
    }

    /// Flush file data and metadata. Use `DATASYNC` to omit unrelated metadata.
    /// Wait for preceding writes before submitting this request.
    pub fn fsync(&mut self, file: File, flags: IoringFsyncFlags) -> Result<Id, SubmitError> {
        self.submit(crate::op::fsync(file, flags))
            .map_err(|(err, _)| err)
    }

    /// Request writeback with Linux `SYNC_FILE_RANGE_*` flags (wait before = 1,
    /// write = 2, wait after = 4). A zero length extends to EOF. Not a durability barrier.
    pub fn sync_file_range(
        &mut self,
        file: File,
        offset: u64,
        len: u32,
        flags: u32,
    ) -> Result<Id, SubmitError> {
        self.submit(crate::op::sync_file_range(file, offset, len, flags))
            .map_err(|(e, _)| e)
    }

    /// Allocate or modify a file range according to Linux `fallocate` flags.
    pub fn fallocate(
        &mut self,
        file: File,
        flags: FallocateFlags,
        offset: u64,
        len: u64,
    ) -> Result<Id, SubmitError> {
        self.submit(crate::op::fallocate(file, flags, offset, len))
            .map_err(|(e, _)| e)
    }

    /// Hint how a file range will be accessed. A zero length extends to EOF.
    pub fn fadvise(
        &mut self,
        file: File,
        offset: u64,
        len: u32,
        advice: Advice,
    ) -> Result<Id, SubmitError> {
        self.submit(crate::op::fadvise(file, offset, len, advice))
            .map_err(|(e, _)| e)
    }

    /// Hint how the entire mapping will be accessed. Refusal returns it
    /// immediately; otherwise [`crate::Handler::advised`] returns it.
    pub fn madvise(
        &mut self,
        mapping: Mapping,
        advice: MemoryAdvice,
    ) -> Result<Id, (SubmitError, Mapping)> {
        self.submit(crate::op::madvise(mapping, advice))
            .map_err(|(e, r)| (e, r.0.mapping))
    }
}
