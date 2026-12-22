// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::{Mapping, RingError, SubmitError};
use rustix::fd::BorrowedFd;
use rustix::io_uring::{
    IoringCqeFlags, IoringRecvFlags, IoringRegisterOp, io_uring_buf, io_uring_buf_reg,
    io_uring_ptr, io_uring_register,
};
use std::cell::Cell;
use std::marker::PhantomData;
use std::ptr;
use std::rc::Rc;
use std::sync::atomic::{AtomicU16, Ordering};

// Linux 6.12 UAPI flags not yet named by rustix.
const IOU_PBUF_RING_INC: u16 = 2;
const IORING_CQE_F_BUF_MORE: u32 = 1 << 4;

/// How the kernel consumes the ring's equal-sized receive buffers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReceiveMode {
    /// One buffer per completion, even on a short receive.
    Whole,
    /// A completion can span multiple independently reusable buffers.
    /// Introduced in Linux 6.10. Use Linux 6.18 or a kernel with the
    /// bundled receive retry fixes for correct partial-buffer accounting.
    Bundle,
    /// Successive completions can share a buffer (Linux 6.12). A retained
    /// chunk delays recycling the whole buffer, not use of its unwritten tail.
    Incremental,
}

struct Slot {
    position: Cell<u16>,
    offset: Cell<u32>,
    // One reference while provided, plus one per lease, including unread ones.
    owners: Cell<usize>,
}

pub(super) struct Pool {
    mapping: Mapping,
    size: usize,
    slots: Box<[Slot]>,
    tail: Cell<u16>,
    exclusive: Cell<bool>,
    mode: ReceiveMode,
}

impl Pool {
    /// Allocate the receive buffers and publish them to a new kernel buffer group.
    pub(super) fn register(
        fd: BorrowedFd<'_>,
        group: u16,
        count: u16,
        size: u32,
        mode: ReceiveMode,
    ) -> Result<Rc<Self>, RingError> {
        if !count.is_power_of_two() || size == 0 || size > i32::MAX as u32 {
            return Err(RingError::InvalidPoolSize);
        }
        let size = size as usize;
        let len = size
            .checked_add(size_of::<io_uring_buf>())
            .and_then(|n| n.checked_mul(count.into()))
            .filter(|&n| n <= isize::MAX as usize)
            .ok_or(RingError::PoolTooLarge)?;
        let slots = (0..count)
            .map(|_| Slot {
                position: Cell::new(0),
                offset: Cell::new(0),
                owners: Cell::new(1),
            })
            .collect();
        let pool = Rc::new(Self {
            mapping: Mapping::new(len)?,
            size,
            slots,
            tail: Cell::new(0),
            exclusive: Cell::new(false),
            mode,
        });
        let mut reg = io_uring_buf_reg::default();
        reg.bgid = group;
        reg.ring_addr = io_uring_ptr::new(pool.mapping.as_ptr().cast());
        reg.ring_entries = count.into();
        if mode == ReceiveMode::Incremental {
            reg.flags = IOU_PBUF_RING_INC;
        }
        // SAFETY: Group IDs are unique within the ring. Ring retains
        // the mapping until the last receive terminates or abandons it.
        unsafe {
            io_uring_register(
                fd,
                IoringRegisterOp::RegisterPbufRing,
                ptr::from_ref(&reg).cast(),
                1,
            )
            .map_err(|error| match error {
                rustix::io::Errno::INVAL | rustix::io::Errno::OPNOTSUPP
                    if mode == ReceiveMode::Incremental =>
                {
                    RingError::IncrementalUnsupported(error)
                }
                _ => RingError::Kernel(error),
            })?;
        }
        for id in 0..count {
            pool.provide(id);
        }
        Ok(pool)
    }

    /// Check whether this group can serve a receive without reserving it.
    /// Only whole buffers can be identified from the buffer ID alone if
    /// concurrent requests complete out of order.
    pub(super) fn recv_flags(&self) -> Result<IoringRecvFlags, SubmitError> {
        if self.exclusive.get() {
            return Err(SubmitError::GroupBusy);
        }
        Ok(if self.mode == ReceiveMode::Bundle {
            IoringRecvFlags::BUNDLE
        } else {
            IoringRecvFlags::empty()
        })
    }

    pub(super) fn begin(&self) {
        if self.mode != ReceiveMode::Whole {
            self.exclusive.set(true);
        }
    }

    /// Allow a new receiver after the terminal completion, even if the
    /// application still holds chunks from the previous request.
    pub(super) fn end(&self) {
        self.exclusive.set(false);
    }

    /// Locate a buffer by its stable ID, not its current position in the ring.
    fn payload(&self, id: u16) -> *mut u8 {
        let offset = self.slots.len() * size_of::<io_uring_buf>() + self.size * usize::from(id);
        self.mapping.as_ptr().wrapping_add(offset)
    }

    /// Give Linux a fresh or fully released buffer at the tail of the ring.
    fn provide(&self, id: u16) {
        let slot = &self.slots[usize::from(id)];
        slot.offset.set(0);
        let tail = self.tail.get();
        let index = usize::from(tail) & (self.slots.len() - 1);
        slot.position.set(index as u16);
        let entries = self.mapping.as_ptr().cast::<io_uring_buf>();
        let next = tail.wrapping_add(1);
        // SAFETY: Each returned ID frees one descriptor. Only this thread
        // publishes. Entry zero's reserved word doubles as the shared tail,
        // so never overwrite a whole entry. Release publishes all fields.
        unsafe {
            let entry = entries.add(index);
            ptr::addr_of_mut!((*entry).addr).write(io_uring_ptr::new(self.payload(id).cast()));
            ptr::addr_of_mut!((*entry).len).write(self.size as u32);
            ptr::addr_of_mut!((*entry).bid).write(id);
            AtomicU16::from_ptr(ptr::addr_of_mut!((*entries).resv)).store(next, Ordering::Release);
        }
        self.tail.set(next);
    }

    /// Return one lease. Only the last owner can make the buffer writable again.
    fn release(&self, id: u16) {
        let owners = &self.slots[usize::from(id)].owners;
        if owners.get() == 1 {
            self.provide(id);
        } else {
            owners.set(owners.get() - 1);
        }
    }

    /// Claim the bytes of one receive completion. Without any, return the
    /// selected buffer unless Linux still owns its unwritten tail.
    #[inline]
    pub(super) fn take_received(self: &Rc<Self>, res: i32, flags: u32) -> Option<Batch<'static>> {
        let selected = flags & IoringCqeFlags::BUFFER.bits() != 0;
        if res > 0 {
            assert!(selected);
            return Some(self.batch(flags, res as usize));
        }
        if selected && flags & IORING_CQE_F_BUF_MORE == 0 {
            self.release((flags >> 16) as u16);
        }
        None
    }

    /// Turn a nonempty completion into chunk leases. Advance an incremental
    /// buffer's cursor now, even if the caller never consumes the iterator.
    #[inline]
    fn batch(self: &Rc<Self>, flags: u32, bytes: usize) -> Batch<'static> {
        let id = (flags >> 16) as u16;
        let slot = &self.slots[usize::from(id)];
        let start = slot.offset.get() as usize;
        if self.mode != ReceiveMode::Bundle {
            assert!(bytes <= self.size - start);
        } else {
            assert!(bytes.div_ceil(self.size) <= self.slots.len());
        }
        if flags & IORING_CQE_F_BUF_MORE != 0 {
            assert_eq!(self.mode, ReceiveMode::Incremental);
            slot.offset.set((start + bytes) as u32);
            slot.owners
                .set(slot.owners.get().checked_add(1).expect("too many leases"));
        }
        Batch {
            pool: Some(self.clone()),
            socket_nonempty: flags & IoringCqeFlags::SOCK_NONEMPTY.bits() != 0,
            id,
            start,
            remaining: bytes,
            callback: PhantomData,
        }
    }
}

/// All bytes in one receive completion, in stream order. Dropping the
/// iterator releases unread chunks. Retain individual chunks for retries.
pub struct Batch<'a> {
    // The sole or last chunk takes this reference.
    pool: Option<Rc<Pool>>,
    socket_nonempty: bool,
    id: u16,
    start: usize,
    remaining: usize,
    // Keep the callback lifetime in the public type without borrowing ring storage.
    callback: PhantomData<&'a Pool>,
}

impl Batch<'_> {
    /// Linux saw additional queued input at completion. A false value
    /// does not prove the socket is empty. Never skip a read on that basis.
    pub fn socket_nonempty(&self) -> bool {
        self.socket_nonempty
    }

    fn advance_bundle(&mut self, pool: &Pool) -> usize {
        let index = usize::from(pool.slots[usize::from(self.id)].position.get());
        let entries = pool.mapping.as_ptr().cast::<io_uring_buf>();
        // SAFETY: The sole bundle receiver consumes descriptors in order.
        // Linux commits them (including any shortened length) before CQ tail
        // release. We acquired that tail and have not republished this slot.
        let len = unsafe { (*entries.add(index)).len } as usize;
        assert!((1..=pool.size).contains(&len));
        if self.remaining > len {
            let next = (index + 1) & (pool.slots.len() - 1);
            // SAFETY: The remaining bytes put this slot in the same completed
            // bundle. Read only its ID, not the shared tail in entry zero.
            self.id = unsafe { (*entries.add(next)).bid };
        }
        let len = len.min(self.remaining);
        self.remaining -= len;
        len
    }

    #[inline(never)]
    fn discard_unread(&mut self) {
        let pool = self.pool.take().unwrap();
        if pool.mode == ReceiveMode::Bundle {
            while self.remaining != 0 {
                let id = self.id;
                self.advance_bundle(&pool);
                pool.release(id);
            }
        } else {
            pool.release(self.id);
        }
    }
}

impl Iterator for Batch<'_> {
    type Item = Chunk;

    #[inline]
    fn next(&mut self) -> Option<Chunk> {
        let pool = self.pool.take()?;
        let id = self.id;
        let len = if pool.mode == ReceiveMode::Bundle {
            let len = self.advance_bundle(&pool);
            if self.remaining != 0 {
                self.pool = Some(pool.clone());
            }
            len
        } else {
            self.remaining
        };
        Some(Chunk {
            ptr: pool.payload(id).wrapping_add(self.start),
            pool,
            id,
            len: len as u32,
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (
            self.pool
                .as_ref()
                .map_or(0, |p| self.remaining.div_ceil(p.size)),
            None,
        )
    }
}

impl Drop for Batch<'_> {
    #[inline]
    fn drop(&mut self) {
        if self.pool.is_some() {
            self.discard_unread();
        }
    }
}

/// An immutable lease on received bytes. Valid even after the ring closes.
pub struct Chunk {
    pool: Rc<Pool>,
    id: u16,
    ptr: *const u8,
    len: u32,
}

impl std::fmt::Debug for Chunk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Chunk")
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

impl Clone for Chunk {
    fn clone(&self) -> Self {
        let owners = &self.pool.slots[usize::from(self.id)].owners;
        owners.set(owners.get().checked_add(1).expect("too many chunk leases"));
        Self {
            pool: self.pool.clone(),
            ..*self
        }
    }
}

impl AsRef<[u8]> for Chunk {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: The CQE transferred this initialized range. Incremental
        // receives can only touch the suffix. No reuse until the last lease.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len as usize) }
    }
}

impl Drop for Chunk {
    fn drop(&mut self) {
        self.pool.release(self.id);
    }
}
