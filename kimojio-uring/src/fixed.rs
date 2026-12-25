// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#[path = "fixed_core.rs"]
mod core;

use self::core::{FixedPoolState, LeaseCore};
use crate::{Buffer, InvalidRequest, Mapping, Ring, RingError, RingId, RingState, SubmitError};
use rustix::io_uring::{IoringRegisterOp, io_uring_register, iovec};
use std::{
    cell::{Cell, RefCell},
    mem::{self, MaybeUninit},
    ptr,
    rc::Rc,
};

/// One ring's table of registered buffers. Multiple leases can occupy disjoint
/// ranges of the same entry. Cloning the pool does not register more memory.
#[derive(Clone)]
pub struct FixedPool(Rc<Table>);

impl std::fmt::Debug for FixedPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.0.state.borrow();
        f.debug_struct("FixedPool")
            .field("count", &state.core.entry_count())
            .field("size", &state.core.size)
            .finish_non_exhaustive()
    }
}

struct Table {
    ring: RingId,
    _mapping: Mapping,
    size: usize,
    // Verified sub-allocator, intrusive whole/partial free lists, and (under Verus)
    // linear PointsToRaw memory permission for the registered mapping.
    state: RefCell<FixedPoolState>,
    // Keep the most recently returned range and record together until a
    // different size or another return requires coalescing it with the entry.
    idle: Cell<Option<Rc<Lease>>>,
    spare: RefCell<Vec<Rc<Lease>>>,
}

impl Table {
    #[inline(never)]
    fn merge_range(&self, record: &mut Rc<Lease>) {
        // Placeholder never observed again: caller either overwrites the record
        // in reserve_record or parks it in `spare` until reuse.
        let placeholder = LeaseCore {
            ptr: ptr::null_mut(),
            index: 0,
            start: 0,
            len: 0,
            initialized: 0,
        };
        let lease_core = mem::replace(&mut Rc::get_mut(record).unwrap().core, placeholder);
        self.state.borrow_mut().release_lease(lease_core);
    }

    #[inline(never)]
    fn reserve_record(&self, len: usize, mut idle: Option<Rc<Lease>>) -> Option<Rc<Lease>> {
        if let Some(record) = &mut idle {
            self.merge_range(record);
        }
        let Some(core) = self.state.borrow_mut().acquire_lease(len) else {
            if let Some(record) = idle {
                self.spare.borrow_mut().push(record);
            }
            return None;
        };
        let lease = Lease {
            pool: Cell::new(None),
            ring: self.ring,
            core,
        };
        Some(
            if let Some(mut record) = idle.or_else(|| self.spare.borrow_mut().pop()) {
                *Rc::get_mut(&mut record).unwrap() = lease;
                record
            } else {
                Rc::new(lease)
            },
        )
    }
}

impl<S: std::borrow::BorrowMut<RingState>> Ring<S> {
    /// Register `count` entries of `size` bytes for this ring's lifetime.
    /// Only one table can be registered. Kernel pinning limits apply.
    pub fn fixed_pool(&mut self, count: u16, size: u32) -> Result<FixedPool, RingError> {
        let state = self.state_mut();
        if state.fixed_pool.is_some() {
            return Err(RingError::FixedPoolExists);
        }
        if count == 0 || size == 0 {
            return Err(RingError::InvalidFixedPoolSize);
        }
        let size = size as usize;
        let len = size
            .checked_mul(count.into())
            .filter(|&n| n <= isize::MAX as usize)
            .ok_or(RingError::PoolTooLarge)?;
        let mapping = Mapping::new(len)?;
        let base = mapping.as_ptr();
        let pool_state = FixedPoolState::new(base, count, size);
        let pool = FixedPool(Rc::new(Table {
            ring: state.identity,
            _mapping: mapping,
            size,
            state: RefCell::new(pool_state),
            idle: Cell::new(None),
            spare: RefCell::default(),
        }));
        let iov: Vec<_> = (0..usize::from(count))
            .map(|index| iovec {
                iov_base: base.wrapping_add(size * index).cast(),
                iov_len: size,
            })
            .collect();
        // SAFETY: The syscall copies the iovecs. The ring keeps the backing
        // mapping even when all application pool handles are dropped.
        unsafe {
            io_uring_register(
                state.queue.fd(),
                IoringRegisterOp::RegisterBuffers,
                iov.as_ptr().cast(),
                count.into(),
            )?;
        }
        state.fixed_pool = Some(pool.clone());
        Ok(pool)
    }
}

impl FixedPool {
    /// Lease initialized storage for overwriting reads and zero-copy sends.
    /// Clear reused bytes before exposing them to a new owner.
    pub fn acquire_initialized(&self, len: usize) -> Option<FixedChunkMut> {
        let BufferMut::Fixed(mut chunk) = self.acquire(len)? else {
            unreachable!()
        };
        Rc::get_mut(&mut chunk.0.0).unwrap().core.zero_fill();
        Some(chunk)
    }

    /// Reserve exactly `len` spare bytes in one entry, or return `None` for
    /// zero length or insufficient contiguous space. New leases start empty.
    #[inline]
    pub fn acquire(&self, len: usize) -> Option<BufferMut> {
        if len == 0 || len > self.0.size {
            return None;
        }
        let record = match self.0.idle.take() {
            Some(mut record) if record.core.len == len => {
                Rc::get_mut(&mut record).unwrap().core.reset_empty();
                record
            }
            other => self.0.reserve_record(len, other)?,
        };
        record.pool.set(Some(self.clone()));
        Some(BufferMut::Fixed(FixedChunkMut(FixedChunk(record))))
    }
}

/// Exclusive range of a registered buffer. Its initialized prefix starts empty.
#[derive(Debug)]
pub struct FixedChunkMut(FixedChunk);

/// An immutable fixed range. The last clone releases it back to the pool.
#[derive(Clone)]
pub struct FixedChunk(Rc<Lease>);

impl std::fmt::Debug for FixedChunk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FixedChunk")
            .field("index", &self.0.core.index)
            .field(
                "range",
                &(self.0.core.start..self.0.core.start + self.0.core.len),
            )
            .field("initialized", &self.0.core.initialized)
            .finish()
    }
}

struct Lease {
    // Cleared before the table takes ownership of an idle record.
    pool: Cell<Option<FixedPool>>,
    ring: RingId,
    core: LeaseCore,
}

impl Lease {
    fn fixed_index(&self, ring: RingId) -> Result<Option<u16>, SubmitError> {
        if ring == self.ring {
            Ok(Some(self.core.index))
        } else {
            Err(SubmitError::Invalid(InvalidRequest::ForeignBuffer))
        }
    }
}

impl AsRef<[u8]> for FixedChunkMut {
    fn as_ref(&self) -> &[u8] {
        self.0.as_ref()
    }
}

/// A registered range belongs to one issuing ring.
#[derive(Clone, Copy)]
pub struct Registration {
    pub(super) ring: RingId,
    pub(super) index: u16,
}

// SAFETY: Each chunk exclusively owns a non-overlapping range of pinned pages.
unsafe impl crate::receipt::IoBuf for FixedChunkMut {
    fn as_bytes(&self) -> &[u8] {
        self.as_ref()
    }
    fn registration(&self) -> Option<Registration> {
        let Self(FixedChunk(lease)) = self;
        Some(Registration {
            ring: lease.ring,
            index: lease.core.index,
        })
    }
}
// SAFETY: Only freezing permits clones. Until then the lease keeps this
// range out of the free list, and all bit patterns are valid bytes.
unsafe impl crate::receipt::IoBufMut for FixedChunkMut {
    fn as_bytes_mut(&mut self) -> &mut [u8] {
        let Self(FixedChunk(lease)) = self;
        Rc::get_mut(lease).unwrap().core.as_slice_mut()
    }
}

impl Drop for FixedChunk {
    #[inline(never)]
    fn drop(&mut self) {
        if Rc::strong_count(&self.0) == 1 {
            let pool = self.0.pool.take().unwrap();
            if let Some(mut spare) = pool.0.idle.replace(Some(self.0.clone())) {
                pool.0.merge_range(&mut spare);
                pool.0.spare.borrow_mut().push(spare);
            }
        }
    }
}

impl AsRef<[u8]> for FixedChunk {
    fn as_ref(&self) -> &[u8] {
        self.0.core.as_slice()
    }
}

/// An owned destination. Reads and receives append to its initialized prefix.
#[derive(Debug)]
pub enum BufferMut {
    Owned(Vec<u8>),
    Fixed(FixedChunkMut),
}

impl From<Vec<u8>> for BufferMut {
    fn from(bytes: Vec<u8>) -> Self {
        Self::Owned(bytes)
    }
}

impl AsRef<[u8]> for BufferMut {
    fn as_ref(&self) -> &[u8] {
        match self {
            Self::Owned(bytes) => bytes,
            Self::Fixed(chunk) => chunk.as_ref(),
        }
    }
}

impl BufferMut {
    /// Stands in for a buffer that left. It owns nothing.
    pub(crate) const EMPTY: Self = Self::Owned(Vec::new());

    /// Writable storage immediately following the initialized bytes.
    #[inline]
    pub fn spare_capacity_mut(&mut self) -> &mut [MaybeUninit<u8>] {
        match self {
            Self::Owned(bytes) => bytes.spare_capacity_mut(),
            Self::Fixed(FixedChunkMut(FixedChunk(lease))) => {
                Rc::get_mut(lease).unwrap().core.spare_capacity_mut()
            }
        }
    }

    /// Append bytes without growing the allocation.
    ///
    /// # Panics
    /// Panics before copying if the bytes exceed the remaining capacity.
    pub fn extend_from_slice(&mut self, bytes: &[u8]) {
        match self {
            Self::Owned(_) => {
                self.spare_capacity_mut()[..bytes.len()].write_copy_of_slice(bytes);
                // SAFETY: The copy initialized exactly this prefix of the spare bytes.
                unsafe { self.advance_mut(bytes.len()) };
            }
            Self::Fixed(FixedChunkMut(FixedChunk(lease))) => {
                Rc::get_mut(lease).unwrap().core.extend_from_slice(bytes);
            }
        }
    }

    /// Append the first `n` spare bytes to the initialized prefix.
    ///
    /// # Safety
    /// Those bytes must have been initialized. Panics if `n` exceeds capacity.
    #[inline]
    pub unsafe fn advance_mut(&mut self, n: usize) {
        match self {
            Self::Owned(bytes) => {
                assert!(n <= bytes.capacity() - bytes.len());
                // SAFETY: The caller initialized this prefix of the spare
                // region and the capacity check bounds the new length.
                unsafe { bytes.set_len(bytes.len() + n) };
            }
            Self::Fixed(FixedChunkMut(FixedChunk(lease))) => {
                Rc::get_mut(lease).unwrap().core.advance_init(n);
            }
        }
    }

    /// Convert to a send or write source without copying bytes.
    #[inline]
    pub fn freeze(self) -> Buffer {
        match self {
            Self::Owned(bytes) => Buffer::Owned(bytes),
            Self::Fixed(chunk) => Buffer::Fixed(chunk.0),
        }
    }

    #[inline]
    pub(crate) fn fixed_index(&self, ring: RingId) -> Result<Option<u16>, SubmitError> {
        match self {
            Self::Owned(_) => Ok(None),
            Self::Fixed(FixedChunkMut(FixedChunk(lease))) => lease.fixed_index(ring),
        }
    }

    pub(super) fn owned_error((err, buf): (SubmitError, Self)) -> (SubmitError, Vec<u8>) {
        let Self::Owned(bytes) = buf else {
            unreachable!()
        };
        (err, bytes)
    }
}

impl Buffer {
    /// The ring that registered this buffer's memory.
    #[inline]
    pub(crate) fn fixed_ring(&self) -> Option<RingId> {
        match self {
            Self::Fixed(chunk) => Some(chunk.0.ring),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn fixed_index(&self, ring: RingId) -> Result<Option<u16>, SubmitError> {
        match self {
            Self::Fixed(chunk) => chunk.0.fixed_index(ring),
            _ => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recycling_a_record_preserves_live_clones_and_their_mapping() {
        let mut ring = Ring::new(4).unwrap();
        let pool = ring.fixed_pool(1, 8).unwrap();
        let table = Rc::downgrade(&pool.0);
        let freeze = |byte| {
            let mut range = pool.acquire(4).unwrap();
            range.extend_from_slice(&[byte]);
            let Buffer::Fixed(chunk) = range.freeze() else {
                unreachable!()
            };
            chunk
        };
        let live = freeze(1);
        let retained = live.clone();
        drop(freeze(2));
        let recycled = freeze(3);
        drop(live);
        assert!(pool.acquire(1).is_none());
        assert_eq!(retained.as_ref(), &[1]);
        drop(recycled);
        assert!(pool.acquire(5).is_none());
        drop(pool);
        drop(ring);
        assert_eq!(retained.as_ref(), &[1]);
        drop(retained);
        assert!(table.upgrade().is_none());
    }

    #[test]
    fn out_of_order_returns_restore_every_whole_entry() {
        let mut ring = Ring::new(4).unwrap();
        let pool = ring.fixed_pool(3, 8).unwrap();
        let mut pieces = [6, 6, 6, 2, 2, 2].map(|len| pool.acquire(len));
        assert!(pieces.iter().all(Option::is_some));
        for i in [3, 1, 0, 5, 2, 4] {
            drop(pieces[i].take());
        }
        let mut whole = [(); 3].map(|_| pool.acquire(8));
        assert!(whole.iter().all(Option::is_some));
        assert!(pool.acquire(1).is_none());
        drop(whole[0].take());
        let mut pieces = [1, 2, 1, 2, 2].map(|len| Some(pool.acquire(len).unwrap()));
        for i in [0, 2, 1] {
            drop(pieces[i].take());
        }
        // The middle return joins both neighboring holes below a live tail.
        pieces[0] = Some(pool.acquire(4).unwrap());
        drop(pieces);
        assert!(pool.acquire(8).is_some());
    }
}
