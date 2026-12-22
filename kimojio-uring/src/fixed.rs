// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::{Buffer, InvalidRequest, Mapping, Ring, RingError, RingId, RingState, SubmitError};
use rustix::io_uring::{IoringRegisterOp, io_uring_register, iovec};
use std::{
    cell::{Cell, RefCell},
    mem::MaybeUninit,
    ops::Range,
    rc::Rc,
    slice,
};

/// One ring's table of registered buffers. Multiple leases can occupy disjoint
/// ranges of the same entry. Cloning the pool does not register more memory.
#[derive(Clone)]
pub struct FixedPool(Rc<Table>);

impl std::fmt::Debug for FixedPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FixedPool")
            .field("count", &self.0.free.len())
            .field("size", &self.0.size)
            .finish_non_exhaustive()
    }
}

struct Table {
    ring: RingId,
    mapping: Mapping,
    size: usize,
    free: Box<[Entry]>,
    // Keep the most recently returned range and record together until a
    // different size or another return requires coalescing it with the entry.
    idle: Cell<Option<Rc<Lease>>>,
    spare: RefCell<Vec<Rc<Lease>>>,
    // Whole entries are a stack; partial entries can leave in any order.
    // Entries with no spare bytes belong to neither list.
    whole: Cell<u16>,
    partial: Cell<u16>,
}

// A count is at most u16::MAX, so this is never an entry index.
const END: u16 = u16::MAX;

struct Entry {
    // Only holes below the unused tail need separate ranges.
    tail: Cell<usize>,
    last_hole_end: Cell<usize>,
    holes: RefCell<Vec<Range<usize>>>,
    next: Cell<u16>,
    prev: Cell<u16>,
}

impl Entry {
    fn reserve(&self, len: usize, size: usize) -> Option<usize> {
        if self.last_hole_end.get() != 0
            && let Some(start) = self.reserve_hole(len)
        {
            return Some(start);
        }
        let tail = self.tail.get();
        if len > size - tail {
            return None;
        }
        self.tail.set(tail + len);
        Some(tail)
    }

    fn exhausted(&self, size: usize) -> bool {
        self.tail.get() == size && self.last_hole_end.get() == 0
    }

    fn reserve_hole(&self, len: usize) -> Option<usize> {
        let mut holes = self.holes.borrow_mut();
        let i = holes.iter().position(|r| r.len() >= len)?;
        let start = holes[i].start;
        holes[i].start += len;
        if holes[i].is_empty() {
            holes.remove(i);
            self.last_hole_end.set(holes.last().map_or(0, |h| h.end));
        }
        Some(start)
    }

    fn release(&self, mut range: Range<usize>) {
        if range.end == self.tail.get() {
            if range.start != 0 && range.start == self.last_hole_end.get() {
                let mut holes = self.holes.borrow_mut();
                range.start = holes.pop().unwrap().start;
                self.last_hole_end.set(holes.last().map_or(0, |h| h.end));
            }
            self.tail.set(range.start);
        } else {
            let mut holes = self.holes.borrow_mut();
            let i = holes.partition_point(|h| h.start < range.start);
            if i < holes.len() && holes[i].start == range.end {
                range.end = holes.remove(i).end;
            }
            if i > 0 && holes[i - 1].end == range.start {
                holes[i - 1].end = range.end;
            } else {
                holes.insert(i, range);
            }
            self.last_hole_end.set(holes.last().unwrap().end);
        }
    }
}

impl Table {
    fn unlink_partial(&self, entry: &Entry) {
        let next = entry.next.get();
        let prev = entry.prev.get();
        if prev == END {
            self.partial.set(next);
        } else {
            self.free[usize::from(prev)].next.set(next);
        }
        if next != END {
            self.free[usize::from(next)].prev.set(prev);
        }
    }

    fn add_partial(&self, entry: &Entry, id: u16) {
        let next = self.partial.replace(id);
        entry.next.set(next);
        entry.prev.set(END);
        if next != END {
            self.free[usize::from(next)].prev.set(id);
        }
    }

    fn mark_ready(&self, entry: &Entry, id: u16, exhausted: bool, whole: bool) {
        if whole {
            if !exhausted {
                self.unlink_partial(entry);
            }
            entry.next.set(self.whole.replace(id));
        } else if exhausted {
            self.add_partial(entry, id);
        }
    }

    fn reserve(&self, len: usize) -> Option<(u16, usize)> {
        if len != self.size {
            let mut id = self.partial.get();
            while id != END {
                let entry = &self.free[usize::from(id)];
                if let Some(start) = entry.reserve(len, self.size) {
                    if entry.exhausted(self.size) {
                        self.unlink_partial(entry);
                    }
                    return Some((id, start));
                }
                id = entry.next.get();
            }
        }
        let id = self.whole.get();
        if id == END {
            return None;
        }
        let entry = &self.free[usize::from(id)];
        self.whole.set(entry.next.get());
        entry.tail.set(len);
        if len != self.size {
            self.add_partial(entry, id);
        }
        Some((id, 0))
    }

    #[inline(never)]
    fn merge_range(&self, record: &Lease) {
        let index = record.index;
        let entry = &self.free[usize::from(index)];
        let exhausted = entry.exhausted(self.size);
        entry.release(record.start..record.start + record.len);
        self.mark_ready(entry, index, exhausted, entry.tail.get() == 0);
    }

    #[inline(never)]
    fn reserve_record(&self, len: usize, idle: Option<Rc<Lease>>) -> Option<Rc<Lease>> {
        if let Some(record) = &idle {
            self.merge_range(record);
        }
        let Some((index, start)) = self.reserve(len) else {
            if let Some(record) = idle {
                self.spare.borrow_mut().push(record);
            }
            return None;
        };
        let lease = Lease {
            pool: Cell::new(None),
            ring: self.ring,
            ptr: self
                .mapping
                .as_ptr()
                .wrapping_add(usize::from(index) * self.size + start),
            index,
            start,
            len,
            initialized: Cell::new(0),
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
        let free = (0..count)
            .map(|id| Entry {
                tail: Cell::new(0),
                last_hole_end: Cell::new(0),
                holes: RefCell::default(),
                next: Cell::new(if id + 1 == count { END } else { id + 1 }),
                prev: Cell::new(END),
            })
            .collect();
        let mapping = Mapping::new(len)?;
        let base = mapping.as_ptr();
        let pool = FixedPool(Rc::new(Table {
            ring: state.identity,
            mapping,
            size,
            free,
            idle: Cell::new(None),
            spare: RefCell::default(),
            whole: Cell::new(0),
            partial: Cell::new(END),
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
        let BufferMut::Fixed(chunk) = self.acquire(len)? else {
            unreachable!()
        };
        let FixedChunkMut(FixedChunk(lease)) = &chunk;
        // SAFETY: This lease owns exactly len writable bytes.
        unsafe { lease.ptr.write_bytes(0, len) };
        lease.initialized.set(len);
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
            Some(record) if record.len == len => record,
            other => self.0.reserve_record(len, other)?,
        };
        record.pool.set(Some(self.clone()));
        record.initialized.set(0);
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
            .field("index", &self.0.index)
            .field("range", &(self.0.start..self.0.start + self.0.len))
            .field("initialized", &self.0.initialized.get())
            .finish()
    }
}

struct Lease {
    // Cleared before the table takes ownership of an idle record.
    pool: Cell<Option<FixedPool>>,
    ring: RingId,
    ptr: *mut u8,
    index: u16,
    start: usize,
    len: usize,
    initialized: Cell<usize>,
}

impl Lease {
    fn fixed_index(&self, ring: RingId) -> Result<Option<u16>, SubmitError> {
        if ring == self.ring {
            Ok(Some(self.index))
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
            index: lease.index,
        })
    }
}
// SAFETY: Only freezing permits clones. Until then the lease keeps this
// range out of the free list, and all bit patterns are valid bytes.
unsafe impl crate::receipt::IoBufMut for FixedChunkMut {
    fn as_bytes_mut(&mut self) -> &mut [u8] {
        let Self(FixedChunk(lease)) = self;
        // SAFETY: The initialized prefix is exclusive for the duration of the borrow.
        unsafe { slice::from_raw_parts_mut(lease.ptr, lease.initialized.get()) }
    }
}

impl Drop for FixedChunk {
    #[inline(never)]
    fn drop(&mut self) {
        if Rc::strong_count(&self.0) == 1 {
            let pool = self.0.pool.take().unwrap();
            if let Some(spare) = pool.0.idle.replace(Some(self.0.clone())) {
                pool.0.merge_range(&spare);
                pool.0.spare.borrow_mut().push(spare);
            }
        }
    }
}

impl AsRef<[u8]> for FixedChunk {
    fn as_ref(&self) -> &[u8] {
        let lease = &self.0;
        // SAFETY: This record retains its range; only advance_mut extends
        // its initialized prefix, and only before sharing it.
        unsafe { slice::from_raw_parts(lease.ptr, lease.initialized.get()) }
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
                let n = lease.initialized.get();
                // SAFETY: &mut self uniquely owns this non-overlapping lease.
                unsafe { slice::from_raw_parts_mut(lease.ptr.add(n).cast(), lease.len - n) }
            }
        }
    }

    /// Append bytes without growing the allocation.
    ///
    /// # Panics
    /// Panics before copying if the bytes exceed the remaining capacity.
    pub fn extend_from_slice(&mut self, bytes: &[u8]) {
        self.spare_capacity_mut()[..bytes.len()].write_copy_of_slice(bytes);
        // SAFETY: The copy initialized exactly this prefix of the spare bytes.
        unsafe { self.advance_mut(bytes.len()) };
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
                let init = lease.initialized.get();
                assert!(n <= lease.len - init);
                lease.initialized.set(init + n);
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
