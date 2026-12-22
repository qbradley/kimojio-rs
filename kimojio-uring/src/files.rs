// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::{InvalidRequest, Queue, RingError, SubmitError, Wait};
use rustix::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use rustix::io_uring::{
    IoringOp, IoringRegisterOp, IoringRsrcFlags, IoringSqeFlags, io_uring_files_update,
    io_uring_ptr, io_uring_rsrc_register, io_uring_sqe,
};
use std::{cell::Cell, marker::PhantomData, num::NonZeroU64, ptr};

/// A non-owning handle to an ordinary or registered file on one ring.
/// Copies become invalid together on [`crate::Ring::close`]. Dropping a
/// handle does not close the file.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct File {
    generation: NonZeroU64,
    pub(super) index: u32,
    // Each thread issues its own generations. The same index and generation
    // can name a different file on another thread. This zero-sized marker
    // makes File neither Send nor Sync, so even a shared reference stays local.
    local: PhantomData<*const ()>,
}

impl File {
    /// Issue a fresh handle even when reusing a table slot.
    fn new(index: u32) -> Self {
        // One sequence across all rings on this thread rejects foreign
        // handles even when a ring is destroyed and its address reused.
        thread_local! {
            static NEXT: Cell<u64> = const { Cell::new(1) };
        }
        let generation = NEXT.with(|next| {
            let n = next.get();
            next.set(n.checked_add(1).expect("file generations exhausted"));
            NonZeroU64::new(n).unwrap()
        });
        Self {
            generation,
            index,
            local: PhantomData,
        }
    }
}

/// Why [`crate::Ring::close`] could not retire a file. If removal fails,
/// the handle remains valid and the caller can retry.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum CloseError {
    #[error("file is closed or belongs to another ring")]
    InvalidFile,
    #[error("failed to retire file: {0}")]
    Remove(#[from] RingError),
}

enum Descriptor {
    Vacant,
    Ordinary(OwnedFd),
    // Earlier SQEs still name the ordinary descriptor. Drop it at next idle.
    Promoting(u32, OwnedFd),
    // Keep a reference only when removing the kernel slot could linger.
    Fixed(u32, Option<OwnedFd>),
}

/// Only a positive timeout can make the last socket close wait for a peer.
fn lingers(fd: BorrowedFd<'_>) -> bool {
    matches!(rustix::net::sockopt::socket_linger(fd), Ok(Some(timeout)) if !timeout.is_zero())
}

/// Keep lingering closes independent of application submissions, even at
/// teardown. A canceled CLOSE must leave ownership with the kernel, not
/// strand an ordinary descriptor number in the process.
struct Retirement {
    queue: Queue,
    free: u64,
}

impl Retirement {
    /// Allocate a private table only for the first lingering socket.
    #[cold]
    fn new() -> Result<Self, RingError> {
        let queue = Queue::new(u64::BITS, None)?;
        create_table(&queue, u64::BITS)?;
        Ok(Self { queue, free: !0 })
    }

    /// Pin the socket before releasing either kind of application descriptor.
    /// Only successful close completions make a retirement slot reusable.
    fn pin(&mut self, fd: BorrowedFd<'_>) -> Result<u32, RingError> {
        while let Some((index, result, _, _)) = self.queue.pop() {
            if result == 0 {
                self.free |= 1 << index;
            }
        }
        let index = self.free.trailing_zeros();
        update_registrations(&self.queue, index, fd.as_raw_fd())?;
        self.free &= !(1 << index);
        Ok(index)
    }

    /// Publish only after the original reference is gone. If submission
    /// fails or all slots are in use, kernel teardown owns the whole batch.
    #[cold]
    fn close(mut self: Box<Self>, index: u32) -> Option<Box<Self>> {
        let mut sqe = io_uring_sqe {
            opcode: IoringOp::Close,
            flags: IoringSqeFlags::ASYNC,
            user_data: u64::from(index).into(),
            ..Default::default()
        };
        sqe.splice_fd_in_or_file_index_or_addr_len.file_index = index + 1;
        // SAFETY: No pointers. Each successful enter consumes the only SQE.
        // On failure the caller discards the queue and its whole file table.
        unsafe { self.queue.push(sqe) };
        self.queue.enter(Wait::Poll).ok()?;
        (self.free != 0).then_some(self)
    }
}

struct Entry {
    // Both vacant and closing entries have no generation.
    generation: Option<NonZeroU64>,
    descriptor: Descriptor,
    fd: RawFd,
    flags: IoringSqeFlags,
    on_idle: bool,
    // Vacant entries use this link for the free list instead.
    first: u32,
}

/// End of a file's list of outstanding operations. Slot zero is a valid index,
/// but no table has this one, so a failed lookup is the end of a list.
pub(super) const NO_OPERATION: u32 = u32::MAX;

/// Intrusive list in the operation slots. Closing a file visits only its
/// own operations, including staged SQEs but excluding release notifications.
#[derive(Clone, Copy)]
pub(super) struct Links {
    pub(super) file: u32,
    pub(super) prev: u32,
    pub(super) next: u32,
}

impl Links {
    pub(super) const NONE: Self = Self {
        file: NO_OPERATION,
        prev: NO_OPERATION,
        next: NO_OPERATION,
    };

    /// Links of a new list head, followed by the old one.
    #[inline]
    pub(super) fn first(file: File, next: u32) -> Self {
        Self {
            file: file.index,
            prev: NO_OPERATION,
            next,
        }
    }
}

/// Maps handles to descriptors. A handle indexes `entries`, not the kernel's
/// fixed file table. Only registered files consume a slot in both tables.
pub(super) struct Files {
    entries: Vec<Entry>,
    free: u32,
    fixed_limit: u32,
    fixed_next: u32,
    fixed_free: Vec<u32>,
    initialized: bool,
    retirement: Option<Box<Retirement>>,
}

pub(super) enum FileLookupError {
    InvalidFile,
    RequiresOrdinaryFile,
}

impl From<FileLookupError> for InvalidRequest {
    fn from(error: FileLookupError) -> Self {
        match error {
            FileLookupError::InvalidFile => Self::InvalidFile,
            FileLookupError::RequiresOrdinaryFile => Self::RequiresOrdinaryFile,
        }
    }
}

impl Files {
    /// Set the registration limit without allocating the kernel table yet.
    pub(super) fn new(limit: u32) -> Self {
        Self {
            entries: Vec::new(),
            free: NO_OPERATION,
            fixed_limit: limit,
            fixed_next: 0,
            fixed_free: Vec::new(),
            initialized: false,
            retirement: None,
        }
    }

    /// Reserve empty kernel slots once, at ring creation or on first registration.
    pub(super) fn create_fixed_file_table(&mut self, ring: &Queue) -> Result<(), RingError> {
        create_table(ring, self.fixed_limit)?;
        self.initialized = true;
        Ok(())
    }

    /// Give either kind of descriptor a handle with no outstanding operations.
    #[inline]
    fn insert(&mut self, descriptor: Descriptor, fd: RawFd, flags: IoringSqeFlags) -> File {
        let fresh = self.free == NO_OPERATION;
        let index = if fresh {
            assert!(
                self.entries.len() < NO_OPERATION as usize,
                "file slots exhausted"
            );
            self.entries.len() as u32
        } else {
            self.free
        };
        let file = File::new(index);
        let entry = Entry {
            generation: Some(file.generation),
            descriptor,
            fd,
            flags,
            on_idle: false,
            first: NO_OPERATION,
        };
        if fresh {
            self.entries.push(entry);
        } else {
            let slot = &mut self.entries[index as usize];
            self.free = slot.first;
            debug_assert!(matches!(slot.descriptor, Descriptor::Vacant));
            std::mem::forget(std::mem::replace(slot, entry));
        }
        file
    }

    /// Store the original descriptor without asking the kernel for a fixed slot.
    pub(super) fn attach(&mut self, fd: OwnedFd) -> File {
        let raw = fd.as_raw_fd();
        self.insert(Descriptor::Ordinary(fd), raw, IoringSqeFlags::empty())
    }

    /// Give the kernel its own reference to `fd`. Claim the slot only after
    /// the kernel accepts the update, so a failed attempt costs no capacity.
    pub(super) fn register(&mut self, ring: &Queue, fd: BorrowedFd<'_>) -> Result<File, RingError> {
        let guard = lingers(fd)
            .then(|| rustix::io::fcntl_dupfd_cloexec(fd, 0))
            .transpose()?;
        let index = self.install_fixed(ring, fd.as_raw_fd())?;
        Ok(self.insert(
            Descriptor::Fixed(index, guard),
            index as RawFd,
            IoringSqeFlags::FIXED_FILE,
        ))
    }

    /// Switch new requests to a fixed slot without rewriting staged SQEs.
    /// A lingering socket can keep the original descriptor as its close guard.
    pub(super) fn promote(&mut self, ring: &Queue, file: File) -> Result<(), RingError> {
        let entry = self.open_entry(file).ok_or(RingError::InvalidFile)?;
        let Descriptor::Ordinary(fd) = &entry.descriptor else {
            return Ok(());
        };
        let index = self.install_fixed(ring, fd.as_raw_fd())?;
        let entry = &mut self.entries[file.index as usize];
        entry.fd = index as RawFd;
        entry.flags = IoringSqeFlags::FIXED_FILE;
        let Descriptor::Ordinary(fd) =
            std::mem::replace(&mut entry.descriptor, Descriptor::Fixed(index, None))
        else {
            unreachable!()
        };
        if lingers(fd.as_fd()) {
            entry.descriptor = Descriptor::Fixed(index, Some(fd));
        } else if entry.first != NO_OPERATION {
            entry.descriptor = Descriptor::Promoting(index, fd);
            entry.on_idle = true;
        }
        Ok(())
    }

    /// Claim a fixed slot only after Linux has taken its own reference.
    fn install_fixed(&mut self, ring: &Queue, fd: RawFd) -> Result<u32, RingError> {
        let index = self.fixed_free.last().copied().unwrap_or(self.fixed_next);
        if index >= self.fixed_limit {
            return Err(RingError::RegisteredFilesFull);
        }
        if !self.initialized {
            self.create_fixed_file_table(ring)?;
        }
        update_registrations(ring, index, fd)?;
        if self.fixed_free.pop().is_none() {
            self.fixed_next += 1;
        }
        Ok(index)
    }

    /// Reject foreign, stale and closing handles, even if the slot is occupied.
    #[inline]
    fn open_entry(&self, file: File) -> Option<&Entry> {
        let entry = self.entries.get(file.index as usize)?;
        (entry.generation == Some(file.generation)).then_some(entry)
    }

    /// Directory-relative operations and synchronous setup calls require a
    /// process fd. A fixed slot is not a process fd, even if its number fits.
    pub(super) fn ordinary_fd(&self, file: File) -> Result<BorrowedFd<'_>, FileLookupError> {
        match &self
            .open_entry(file)
            .ok_or(FileLookupError::InvalidFile)?
            .descriptor
        {
            Descriptor::Ordinary(fd) => Ok(fd.as_fd()),
            _ => Err(FileLookupError::RequiresOrdinaryFile),
        }
    }

    /// Set the descriptor on a new submission. For a registered file,
    /// `FIXED_FILE` tells Linux to interpret `fd` as a table index.
    /// This only validates the handle. Link the operation before publishing it.
    #[inline]
    pub(super) fn prepare_sqe(
        &self,
        file: File,
        sqe: &mut io_uring_sqe,
    ) -> Result<(), SubmitError> {
        let entry = self.open_entry(file).ok_or(InvalidRequest::InvalidFile)?;
        sqe.fd = entry.fd;
        sqe.flags |= entry.flags;
        Ok(())
    }

    /// Head of the list of operations to cancel when the file closes. Only
    /// call this for a file that preparation accepted. Link a new operation
    /// before the kernel can see it.
    #[inline]
    pub(super) fn first_operation(&mut self, file: File) -> &mut u32 {
        match self.entries.get_mut(file.index as usize) {
            Some(entry) => &mut entry.first,
            None => crate::corrupt_table(),
        }
    }

    /// Remove an operation when it stops using the descriptor. This is the
    /// first send result or the last CQE for other requests. A zero-copy release
    /// still needs the buffer, but it must not keep a closing file open.
    #[inline(always)]
    pub(super) fn unlink_operation(
        &mut self,
        ring: &Queue,
        slots: &mut [crate::Slot],
        links: Links,
        entered: &mut Result<(), RingError>,
    ) {
        let Links { file, prev, next } = links;
        // A request without a file names an entry that no table has.
        let Some(entry) = self.entries.get_mut(file as usize) else {
            return;
        };
        if let Some(next) = slots.get_mut(next as usize) {
            next.links_for(file).prev = prev;
        }
        if let Some(prev) = slots.get_mut(prev as usize) {
            prev.links_for(file).next = next;
            return;
        }
        entry.first = next;
        if next == NO_OPERATION && entry.on_idle {
            self.finish_idle(ring, file, entered);
        }
    }

    /// Finish what waited for the last operation. Report the first failure.
    #[cold]
    #[inline(never)]
    fn finish_idle(&mut self, ring: &Queue, file: u32, entered: &mut Result<(), RingError>) {
        let entry = &mut self.entries[file as usize];
        if let Descriptor::Promoting(index, _) = entry.descriptor {
            entry.descriptor = Descriptor::Fixed(index, None);
        }
        if entry.generation.is_some() {
            entry.on_idle = false;
        } else if let Err(e) = self.remove(Some(ring), file)
            && entered.is_ok()
        {
            *entered = Err(e);
        }
    }

    /// Close an idle file now. Otherwise invalidate its handles and return
    /// the first operation for the ring to cancel. The last unlink closes it.
    #[inline]
    pub(super) fn close(&mut self, ring: &Queue, file: File) -> Result<u32, CloseError> {
        let first = self.open_entry(file).ok_or(CloseError::InvalidFile)?.first;
        if first == NO_OPERATION {
            self.remove(Some(ring), file.index)?;
        } else {
            let entry = &mut self.entries[file.index as usize];
            entry.generation = None;
            entry.on_idle = true;
        }
        Ok(first)
    }

    /// Release the descriptor and recycle its slots once no operation uses it.
    fn remove(&mut self, ring: Option<&Queue>, index: u32) -> Result<(), RingError> {
        let slot = &mut self.entries[index as usize];
        let descriptor = &slot.descriptor;
        let linger = match descriptor {
            Descriptor::Ordinary(fd) | Descriptor::Promoting(_, fd) if lingers(fd.as_fd()) => {
                Some(fd)
            }
            Descriptor::Fixed(_, guard) => guard.as_ref(),
            _ => None,
        };
        let pinned = if let Some(fd) = linger {
            let mut retirement = match self.retirement.take() {
                Some(retirement) => retirement,
                None => Box::new(Retirement::new()?),
            };
            let index = retirement.pin(fd.as_fd())?;
            Some((retirement, index))
        } else {
            None
        };
        if let (Some(ring), Descriptor::Fixed(fixed, _)) = (ring, descriptor) {
            // Never reuse a kernel slot before its removal is confirmed.
            update_registrations(ring, *fixed, -1)?;
            if *fixed + 1 == self.fixed_next {
                self.fixed_next = *fixed;
            } else {
                self.fixed_free.push(*fixed);
            }
        }
        slot.descriptor = Descriptor::Vacant;
        slot.generation = None;
        slot.first = std::mem::replace(&mut self.free, index);
        if let Some((retirement, index)) = pinned {
            self.retirement = retirement.close(index);
        }
        Ok(())
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        for index in 0..self.entries.len() {
            if !matches!(self.entries[index].descriptor, Descriptor::Vacant) {
                let _ = self.remove(None, index as u32);
            }
        }
    }
}

/// Allocate an empty fixed-file table on the application or retirement ring.
fn create_table(ring: &Queue, limit: u32) -> Result<(), RingError> {
    let mut reg = io_uring_rsrc_register::default();
    reg.nr = limit;
    reg.flags = IoringRsrcFlags::REGISTER_SPARSE;
    // SAFETY: A sparse registration uses no arrays. Linux copies the
    // initialized registration record during the syscall.
    unsafe {
        ring.register(
            IoringRegisterOp::RegisterFiles2,
            ptr::from_ref(&reg).cast(),
            size_of_val(&reg) as u32,
        )?;
    }
    Ok(())
}

/// Install `fd` in one slot of the kernel's fixed file table, or clear
/// that slot with `-1`. Linux returns the number of slots it updated.
fn update_registrations(ring: &Queue, index: u32, fd: RawFd) -> Result<(), RingError> {
    let mut update = io_uring_files_update::default();
    update.offset = index;
    update.fds = io_uring_ptr::new(ptr::from_ref(&fd).cast_mut().cast());
    // SAFETY: Linux reads one live descriptor number (or -1 to clear)
    // synchronously and takes its own reference before returning.
    let count = unsafe {
        ring.register(
            IoringRegisterOp::RegisterFilesUpdate,
            ptr::from_ref(&update).cast(),
            1,
        )?
    };
    if count != 1 {
        return Err(RingError::FileUpdateIncomplete);
    }
    Ok(())
}
