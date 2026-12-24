// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Single-issuer, non-SQPOLL ring with 128-byte SQEs and 32-byte CQEs.

use crate::{EnterError, FlushError, Id, RingError, RingState, SubmitError, op::Single};
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::mem::MaybeUninit;
use core::ptr;
use core::sync::atomic::{AtomicU32, Ordering};
use rustix::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use rustix::fs::{CWD, readlinkat_raw};
use rustix::io::Errno;
use rustix::io_uring::{
    IORING_OFF_SQ_RING, IORING_OFF_SQES, IoringEnterFlags, IoringFeatureFlags, IoringOp,
    IoringRegisterFlags, IoringRegisterOp, IoringSetupFlags, IoringSqFlags, IoringSqeFlags,
    IoringTimeoutFlags, Timespec, addr3_struct, io_uring_cqe, io_uring_getevents_arg,
    io_uring_params, io_uring_ptr, io_uring_register, io_uring_rsrc_update, io_uring_setup,
    io_uring_sqe, io_uring_user_data,
};
use rustix::mm::{MapFlags, ProtFlags, mmap, munmap};
use rustix::time::{ClockId, clock_gettime};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

const LINK: IoringSqeFlags = IoringSqeFlags::IO_LINK.union(IoringSqeFlags::IO_HARDLINK);

/// Linux SQE128 layout. Zero the extension for ordinary requests.
#[repr(C)]
pub struct Submission {
    pub entry: io_uring_sqe,
    pub extension: [u8; 64],
}

impl Default for Submission {
    fn default() -> Self {
        Self {
            entry: io_uring_sqe::default(),
            extension: [0; 64],
        }
    }
}

impl Submission {
    #[inline]
    pub(super) fn write_command(&mut self, bytes: [u8; 80]) {
        // URING_CMD uses both words of addr3, including its reserved word.
        let (header, extension) = bytes.split_at(16);
        let mut command = addr3_struct::default();
        command.addr3 = u64::from_ne_bytes(header[..8].try_into().unwrap());
        command.__pad2 = [u64::from_ne_bytes(header[8..].try_into().unwrap())];
        self.entry.addr3_or_cmd.addr3 = command;
        self.extension.copy_from_slice(extension);
    }
}

/// Snapshot of a CQE32, independent of the mapped completion queue.
#[repr(C)]
pub struct Completion {
    pub entry: io_uring_cqe,
    pub extension: [u64; 2],
}

impl Completion {
    /// Interpret a conventional single-shot result, not a notification.
    pub fn result(&self) -> Result<u32, Errno> {
        u32::try_from(self.entry.res)
            .map_err(|_| Errno::from_raw_os_error(self.entry.res.wrapping_neg()))
    }
}

const _: () = {
    assert!(size_of::<Submission>() == 128);
    assert!(std::mem::offset_of!(io_uring_sqe, addr3_or_cmd) == 48);
    assert!(size_of::<Completion>() == 32);
};

/// How long to wait for a completion after submitting pending work.
#[derive(Clone, Copy)]
pub enum Wait {
    /// Run deferred work without waiting.
    Poll,
    /// Wait until at least one completion is available.
    One,
    /// Stop waiting at the given monotonic deadline.
    Until(Instant),
}

/// Expresses an [`Instant`] as the kernel's monotonic time.
pub(super) struct MonotonicClock {
    epoch: Instant,
    // Linux reads an absolute time on the host's clock. In another time
    // namespace `Instant` is offset from that clock, so send durations.
    host: bool,
}

impl MonotonicClock {
    fn new() -> Self {
        let sample = || {
            let instant = Instant::now();
            let monotonic = clock_gettime(ClockId::Monotonic);
            (instant.elapsed(), instant, monotonic)
        };
        // A preemption can spoil one sample. Take the tightest bracket;
        // using its first Instant makes the uncertainty late, never early.
        let a = sample();
        let b = sample();
        let (_, instant, monotonic) = if a.0 <= b.0 { a } else { b };
        // The first time namespace always has this number.
        let mut link = [MaybeUninit::uninit(); 32];
        let namespace = readlinkat_raw(CWD, c"/proc/self/ns/time", &mut link);
        Self {
            // Both clocks measure Linux monotonic time, so moving back by its
            // uptime reaches an Instant near zero, well within its signed range.
            epoch: instant - Duration::try_from(monotonic).unwrap(),
            host: matches!(namespace, Ok((name, _)) if name == b"time:[4026531834]"),
        }
    }

    /// `None` when Linux needs a duration instead.
    #[inline]
    fn absolute(&self, deadline: Instant) -> Option<Timespec> {
        if !self.host {
            return None;
        }
        Timespec::try_from(deadline.saturating_duration_since(self.epoch)).ok()
    }

    /// Describe the deadline of a request. A duration starts when Linux takes
    /// the request, so it can end late by the time spent staged.
    #[inline]
    pub(super) fn limit(&self, deadline: Instant) -> Option<(Timespec, IoringTimeoutFlags)> {
        if let Some(time) = self.absolute(deadline) {
            return Some((time, IoringTimeoutFlags::ABS));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        Some((
            Timespec::try_from(remaining).ok()?,
            IoringTimeoutFlags::empty(),
        ))
    }
}

struct Mapping {
    base: *mut u8,
    len: usize,
}

impl Mapping {
    /// Map a region of the ring into this process and own it until drop.
    fn new(fd: &OwnedFd, offset: u64, len: usize) -> Result<Self, RingError> {
        // SAFETY: Map into a fresh address range. The private queue only accesses
        // this mapping through the kernel's ring layout and ownership protocol.
        let base = unsafe {
            mmap(
                ptr::null_mut(),
                len,
                ProtFlags::READ | ProtFlags::WRITE,
                MapFlags::SHARED,
                fd,
                offset,
            )?
        };
        let mapping = Self {
            base: base.cast(),
            len,
        };
        if base.is_null() {
            return Err(RingError::NullMapping);
        }
        Ok(mapping)
    }

    /// Resolve a byte offset returned by ring setup. The caller chooses the field type.
    fn at<T>(&self, offset: u32) -> *mut T {
        self.base.wrapping_add(offset as usize).cast()
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: This object uniquely owns the whole, unmodified mmap range.
        unsafe {
            let _ = munmap(self.base.cast(), self.len);
        }
    }
}

/// The kernel publishes the SQ head, SQ flags and CQ tail. Only the issuer
/// publishes the SQ tail and CQ head. All five words live in this mapping.
struct SharedRing {
    _mapping: Mapping,
    cqes: *mut Completion,
    sq_head: *mut AtomicU32,
    sq_tail: *mut AtomicU32,
    sq_flags: *mut AtomicU32,
    cq_head: *mut AtomicU32,
    cq_tail: *mut AtomicU32,
}

impl SharedRing {
    fn new(mapping: Mapping, p: &io_uring_params) -> Result<Self, RingError> {
        let word = |offset| {
            let ptr = mapping.at::<AtomicU32>(offset);
            (ptr.is_aligned()
                && mapping.len.saturating_sub(offset as usize) >= size_of::<AtomicU32>())
            .then_some(ptr)
            .ok_or(RingError::InvalidLayout)
        };
        Ok(Self {
            cqes: mapping.at(p.cq_off.cqes),
            sq_head: word(p.sq_off.head)?,
            sq_tail: word(p.sq_off.tail)?,
            sq_flags: word(p.sq_off.flags)?,
            cq_head: word(p.cq_off.head)?,
            cq_tail: word(p.cq_off.tail)?,
            _mapping: mapping,
        })
    }

    #[inline]
    fn submitted(&self) -> u32 {
        // SAFETY: Checked live control word. Linux advances it during enter.
        unsafe { &*self.sq_head }.load(Ordering::Acquire)
    }

    #[inline]
    fn needs_enter(&self) -> bool {
        // SAFETY: Checked live control word updated by Linux.
        let flags = unsafe { &*self.sq_flags }.load(Ordering::Acquire);
        flags & (IoringSqFlags::TASKRUN | IoringSqFlags::CQ_OVERFLOW).bits() != 0
    }

    #[inline]
    fn completion_tail(&self) -> u32 {
        // SAFETY: Acquire the kernel's published CQEs through the checked tail.
        unsafe { &*self.cq_tail }.load(Ordering::Acquire)
    }

    #[inline]
    fn publish(&self, tail: u32) {
        // SAFETY: The single issuer owns this checked submission tail.
        unsafe { &*self.sq_tail }.store(tail, Ordering::Release);
    }

    #[inline]
    fn release(&self, head: u32) {
        // SAFETY: The single consumer owns this checked completion head.
        unsafe { &*self.cq_head }.store(head, Ordering::Release);
    }
}

/// The issuing thread owns both mapped queues. Dropping a queue does not
/// guarantee the kernel has stopped using resources referenced by SQEs.
pub struct Queue {
    pub(super) enters: u64,
    pub(super) submissions: u64,
    pub(super) completions: u64,
    controls: SharedRing,
    sqes: Mapping,
    target: RingTarget,
    pub(super) clock: MonotonicClock,
    // A loop usually waits for the same timer until it fires.
    last_wait: (Instant, Timespec),
    absolute_timer: IoringEnterFlags,
    features: IoringFeatureFlags,
    sq_mask: u32,
    cq_mask: u32,
    // Staging stops here, one full queue after the last entry Linux read.
    sq_limit: u32,
    produced: u32,
    consumed: u32,
    available_tail: u32,
    detached: VecDeque<io_uring_user_data>,
    // Where a request is checked when the queue has no room for it.
    spare: Box<UnsafeCell<Submission>>,
}

/// Exclusive access to an unpublished batch. Only preparation is allowed
/// on a full queue, where every index names the same scratch entry.
#[doc(hidden)]
pub struct Reservation<'a> {
    state: &'a mut RingState,
    entries: Entries,
    fits: bool,
}

// Never leaves the reservation that exclusively borrows the issuing ring.
struct Entries {
    base: *mut Submission,
    first: u32,
    mask: u32,
    count: u32,
}

impl Entries {
    #[inline]
    fn get(&mut self, index: u32) -> &mut Submission {
        assert!(index < self.count);
        let position = self.first.wrapping_add(index) & self.mask;
        // SAFETY: Only an unpublished batch or one private scratch slot
        // backs these entries. The mask keeps the position in that storage.
        // Borrowing the whole reservation excludes enter and overlapping uses.
        unsafe { &mut *self.base.add(position as usize) }
    }
}

impl<'a> Reservation<'a> {
    #[inline]
    pub(super) fn new(state: &'a mut RingState, count: u32) -> Self {
        let queue = &state.queue;
        let fits = queue.has_room(count);
        let entries = if fits {
            Entries {
                base: queue.sqes.base.cast(),
                first: queue.produced,
                mask: queue.sq_mask,
                count,
            }
        } else {
            Entries {
                base: queue.spare.get(),
                first: 0,
                mask: 0,
                count,
            }
        };
        Self {
            state,
            entries,
            fits,
        }
    }

    #[inline]
    pub(super) fn fits(&self) -> bool {
        self.fits
    }

    #[inline(always)]
    pub(super) fn prepare(
        &mut self,
        at: u32,
        request: &mut impl Single,
    ) -> Result<(), SubmitError> {
        let slot = self.entries.get(at);
        request.prepare_sqe(self.state, &mut slot.entry)
    }

    #[inline(always)]
    pub(super) fn admit(&mut self, at: u32, request: impl Single, next: IoringSqeFlags) -> Id {
        assert!(self.fits);
        let slot = self.entries.get(at);
        slot.entry.flags |= next;
        let id = self.state.admit(request, slot);
        if at != 0 {
            let previous = self.entries.get(at - 1).entry.user_data;
            self.state
                .link_successor(crate::OperationKey(previous.u64_()), id.key);
        }
        id
    }

    #[inline(always)]
    pub(super) fn reserve_slot(&mut self) {
        self.state.reserve_slot();
    }

    pub(super) fn deadline(&self, deadline: Instant) -> Option<(Timespec, IoringTimeoutFlags)> {
        self.state.queue.clock.limit(deadline)
    }

    #[inline]
    pub(super) fn write_timer(
        &mut self,
        index: u32,
        time: Timespec,
        flags: IoringTimeoutFlags,
    ) -> Result<(), crate::InvalidRequest> {
        // A blocking splice can occupy the worker before Linux arms the timer.
        if self.entries.get(index - 1).entry.opcode == IoringOp::Splice {
            return Err(crate::InvalidRequest::UnsupportedTimeout);
        }
        let slot = self.entries.get(index);
        slot.extension[..8].copy_from_slice(&time.tv_sec.to_ne_bytes());
        slot.extension[8..16].copy_from_slice(&time.tv_nsec.to_ne_bytes());
        slot.entry = io_uring_sqe {
            opcode: IoringOp::LinkTimeout,
            fd: -1,
            ..Default::default()
        };
        slot.entry.len.len = 1;
        slot.entry.op_flags.timeout_flags = flags;
        Ok(())
    }

    #[inline]
    pub(super) fn arm_timer(&mut self, index: u32, id: Id) {
        assert!(self.fits);
        self.state.slots[id.index()].timer = crate::Timer::Armed;
        // Set the pointer on the last borrow. Linux imports the
        // inline timespec before this entry can be reserved again.
        let slot = self.entries.get(index);
        slot.entry.user_data = id.key.timer().into();
        slot.entry.addr_or_splice_off_in.addr =
            io_uring_ptr::new(slot.extension.as_mut_ptr().cast());
    }

    /// # Safety
    /// Initialize every entry. Keep submission-only inputs readable until
    /// Linux consumes their SQEs, including across partial enters. See
    /// [`crate::scratch::Scratch`] for the permitted inputs. Keep all other
    /// resources valid for the kernel's full access through terminal completion,
    /// including cancellation and any zero-copy release notification.
    #[inline]
    pub(super) unsafe fn commit(self) {
        assert!(self.fits);
        // SAFETY: Only this reservation can advance the tail and the batch fits.
        unsafe { self.state.queue.stage(self.entries.count) };
    }
}

// Precompute the kernel argument pair. An index belongs to this thread's
// ring table, not its file descriptor table.
struct RingTarget {
    fd: OwnedFd,
    number: u32,
    flags: IoringEnterFlags,
}

impl RingTarget {
    fn new(fd: OwnedFd) -> Self {
        let mut target = Self {
            number: fd.as_raw_fd() as u32,
            flags: IoringEnterFlags::GETEVENTS,
            fd,
        };
        let mut update = io_uring_rsrc_update::default();
        update.offset = u32::MAX;
        update.data = io_uring_ptr::new(ptr::without_provenance_mut(target.number as usize));
        // SAFETY: Linux reads the live ring fd and writes the index back
        // into this one mutable record before returning.
        if unsafe {
            io_uring_register(
                &target.fd,
                IoringRegisterOp::RegisterRingFds,
                ptr::from_mut(&mut update).cast(),
                1,
            )
        } == Ok(1)
        {
            target.number = update.offset;
            target.flags |= IoringEnterFlags::REGISTERED_RING;
        }
        target
    }

    fn index(&self) -> Option<u32> {
        self.flags
            .contains(IoringEnterFlags::REGISTERED_RING)
            .then_some(self.number)
    }
}

#[inline]
fn syscall_result(result: libc::c_long) -> Result<u32, Errno> {
    if result == -1 {
        Err(Errno::from_raw_os_error(
            std::io::Error::last_os_error().raw_os_error().unwrap(),
        ))
    } else {
        Ok(result as u32)
    }
}

impl Queue {
    /// Create a single-issuer ring and map its queues on the issuing thread.
    pub fn new(entries: u32, completions: Option<u32>) -> Result<Self, RingError> {
        Self::with_defer_taskrun(entries, completions, true)
    }

    /// Choose whether Linux defers completion work until the issuer enters.
    pub fn with_defer_taskrun(
        entries: u32,
        completions: Option<u32>,
        enabled: bool,
    ) -> Result<Self, RingError> {
        Self::setup(entries, completions, enabled, IoringSetupFlags::empty())
    }

    /// Create a queue that cannot enter until `IORING_REGISTER_ENABLE_RINGS`.
    #[cfg(any(test, feature = "raw"))]
    pub fn disabled(entries: u32) -> Result<Self, RingError> {
        Self::setup(entries, None, true, IoringSetupFlags::R_DISABLED)
    }

    fn setup(
        entries: u32,
        completions: Option<u32>,
        defer_taskrun: bool,
        flags: IoringSetupFlags,
    ) -> Result<Self, RingError> {
        let mut p = io_uring_params::default();
        p.flags = flags
            | IoringSetupFlags::SINGLE_ISSUER
            | IoringSetupFlags::NO_SQARRAY
            | IoringSetupFlags::SQE128
            | IoringSetupFlags::CQE32;
        if defer_taskrun {
            p.flags |= IoringSetupFlags::DEFER_TASKRUN | IoringSetupFlags::TASKRUN_FLAG;
        }
        if let Some(count) = completions {
            p.flags |= IoringSetupFlags::CQSIZE;
            p.cq_entries = count;
        }
        // SAFETY: All reserved fields are zero and setup takes no user pointers.
        let fd = unsafe { io_uring_setup(entries, &mut p)? };
        if !p.features.contains(
            IoringFeatureFlags::SINGLE_MMAP
                | IoringFeatureFlags::NODROP
                | IoringFeatureFlags::SUBMIT_STABLE,
        ) {
            return Err(RingError::MissingRingFeatures);
        }
        // With SINGLE_MMAP and NO_SQARRAY both sets of controls precede the
        // CQEs; there is no trailing SQ index array. Counts are kernel-bounded.
        let ring_len = p.cq_off.cqes as usize + p.cq_entries as usize * size_of::<Completion>();
        let ring = Mapping::new(&fd, IORING_OFF_SQ_RING, ring_len)?;
        let sqes = Mapping::new(
            &fd,
            IORING_OFF_SQES,
            p.sq_entries as usize * size_of::<Submission>(),
        )?;
        let clock = MonotonicClock::new();
        Ok(Self {
            enters: 0,
            submissions: 0,
            completions: 0,
            controls: SharedRing::new(ring, &p)?,
            sqes,
            last_wait: (clock.epoch, Timespec::default()),
            clock,
            absolute_timer: IoringEnterFlags::ABS_TIMER,
            target: RingTarget::new(fd),
            features: p.features,
            sq_mask: p.sq_entries - 1,
            cq_mask: p.cq_entries - 1,
            sq_limit: p.sq_entries,
            produced: 0,
            consumed: 0,
            available_tail: 0,
            detached: VecDeque::new(),
            spare: Box::new(UnsafeCell::new(Submission::default())),
        })
    }

    /// Report kernel capabilities for this ring, not the running kernel's version.
    pub(super) fn features(&self) -> IoringFeatureFlags {
        self.features
    }

    /// Linux rounds the queue size to a power of two.
    pub(super) fn completion_entries(&self) -> u32 {
        self.cq_mask + 1
    }

    /// Borrow the ring descriptor for registration and synchronous cancellation.
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.target.fd.as_fd()
    }

    /// # Safety
    /// `arg` must meet the chosen registration opcode's lifetime and layout requirements.
    pub(super) unsafe fn register(
        &self,
        op: IoringRegisterOp,
        arg: *const c_void,
        count: u32,
    ) -> Result<u32, Errno> {
        // SAFETY: The caller supplies the matching record and retains its
        // resources. Only the registering thread can use this index.
        unsafe {
            match self.target.index() {
                Some(index) => syscall_result(libc::syscall(
                    libc::SYS_io_uring_register,
                    index,
                    op as u32 | IoringRegisterFlags::USE_REGISTERED_RING.bits(),
                    arg,
                    count,
                )),
                None => io_uring_register(self.fd(), op, arg, count),
            }
        }
    }

    /// Check whether the kernel must consume submissions before the next push.
    #[inline]
    pub(super) fn full(&self) -> bool {
        self.produced == self.sq_limit
    }

    /// Number of entries not yet consumed by the kernel.
    pub fn pending(&self) -> u32 {
        self.produced.wrapping_sub(self.submitted())
    }

    /// Count available completions, including locally canceled successors.
    pub fn ready(&self) -> usize {
        let tail = self.controls.completion_tail();
        tail.wrapping_sub(self.consumed) as usize + self.detached.len()
    }

    /// Whether a nonblocking enter has submissions or deferred work to run.
    pub fn needs_enter(&self) -> bool {
        self.pending() != 0 || self.controls.needs_enter()
    }

    /// Stage a complete batch, flushing older work if necessary. A refusal
    /// stages none of this batch. Each link must end within the batch.
    ///
    /// # Safety
    /// Each SQE and its indirect inputs must satisfy the opcode's Linux ABI.
    /// Keep all referenced resources live and at stable addresses through
    /// terminal completion. Supply correctly aligned ranges of the specified
    /// sizes. Keep kernel inputs initialized and immutable. Exclude all other
    /// access to kernel write ranges, including through Rust references.
    /// Partial writes and errors must leave live Rust values valid. Expose
    /// uninitialized storage as initialized only where the opcode guarantees
    /// a write, not merely because the result is positive.
    ///
    /// Track completions unambiguously. `IORING_CQE_F_MORE` is not terminal.
    /// For multishot requests wait for the final CQE without `MORE`. For a
    /// zero-copy send whose primary CQE has `MORE`, wait for its `NOTIF` CQE.
    /// A cancel request's CQE, an enter error, or dropping the queue does
    /// not establish release. If completion cannot be observed, retain the
    /// resources until another protocol guarantee establishes quiescence.
    ///
    /// Never drive the same ring through a duplicate fd. Only link single-shot
    /// requests without delayed notifications. A split chain can produce
    /// synthetic cancellations and extra NOP completions with zero user data.
    #[cfg(any(test, feature = "raw"))]
    pub unsafe fn submit(&mut self, entries: &[Submission]) -> Result<(), crate::AdmissionError> {
        if entries.len() > self.submission_entries() as usize {
            return Err(crate::AdmissionError::Rejected(SubmitError::Invalid(
                crate::InvalidRequest::BatchTooLarge,
            )));
        }
        if entries
            .last()
            .is_some_and(|e| e.entry.flags.intersects(LINK))
        {
            return Err(crate::AdmissionError::Rejected(SubmitError::Invalid(
                crate::InvalidRequest::IncompleteLink,
            )));
        }
        if !self.has_room(entries.len() as u32) {
            self.flush()?;
        }
        for entry in entries {
            let dst = self.submission(self.produced);
            // SAFETY: The batch fits. Each masked index names a writable,
            // aligned SQE128 in the private mapping, disjoint from the input.
            unsafe { ptr::copy_nonoverlapping(entry, dst, 1) };
            self.produced = self.produced.wrapping_add(1);
        }

        Ok(())
    }

    /// Capacity of the submission queue.
    #[inline]
    pub(super) fn submission_entries(&self) -> u32 {
        self.sq_mask + 1
    }

    /// Position of the first entry that Linux has not read.
    #[inline]
    fn submitted(&self) -> u32 {
        self.sq_limit.wrapping_sub(self.submission_entries())
    }

    #[inline]
    pub(super) fn submissions_consumed(&self) -> bool {
        self.submitted() == self.produced
    }

    fn set_submitted(&mut self, position: u32) {
        self.sq_limit = position.wrapping_add(self.submission_entries());
    }

    fn submission(&self, position: u32) -> *mut Submission {
        let index = (position & self.sq_mask) as usize;
        self.sqes.base.cast::<Submission>().wrapping_add(index)
    }

    #[inline]
    pub(super) fn has_room(&self, count: u32) -> bool {
        self.sq_limit.wrapping_sub(self.produced) >= count
    }

    /// Include the next `count` entries in the next enter.
    ///
    /// # Safety
    /// They must fit and be initialized. Their resources must stay valid
    /// for all kernel accesses, including after a partial submission.
    #[inline]
    unsafe fn stage(&mut self, count: u32) {
        debug_assert!(count <= self.sq_limit.wrapping_sub(self.produced));
        self.produced = self.produced.wrapping_add(count);
    }

    #[inline]
    fn publish_pending(&self) {
        self.controls.publish(self.produced);
    }

    /// Stage one entry that needs no operation slot.
    ///
    /// # Safety
    /// The caller must check `!full()` and keep the entry's resources valid
    /// for all kernel accesses.
    #[inline]
    pub(super) unsafe fn push(&mut self, entry: io_uring_sqe) {
        assert!(self.has_room(1));
        // SAFETY: The caller checked for room and retains the resources.
        unsafe {
            (*self.submission(self.produced)).entry = entry;
            self.stage(1);
        }
    }

    // Linux ends an unfinished chain at the submission boundary. Never
    // retry that suffix as independent I/O. No SQPOLL means we can replace
    // its unconsumed entries before the next enter, even across wraparound.
    fn detach_suffix(&mut self) {
        let mut pos = self.submitted();
        // SAFETY: The previous entry was just consumed and has not been reused.
        let mut flags = unsafe { (*self.submission(pos.wrapping_sub(1))).entry.flags };
        while pos != self.produced && flags.intersects(LINK) {
            let slot = self.submission(pos).cast::<io_uring_sqe>();
            // SAFETY: This entry is initialized and has not reached Linux.
            unsafe {
                flags = (*slot).flags;
                if (*slot).opcode == IoringOp::LinkTimeout {
                    // The primary ran without its timer. Ask for immediate
                    // cancellation rather than leaving it unbounded.
                    let target = (*self.submission(pos.wrapping_sub(1))).entry.user_data;
                    let mut cancel = io_uring_sqe {
                        opcode: IoringOp::AsyncCancel,
                        fd: -1,
                        user_data: (*slot).user_data,
                        ..Default::default()
                    };
                    cancel.addr_or_splice_off_in.user_data = target;
                    slot.write(cancel);
                    break;
                }
                self.detached.push_back((*slot).user_data);
                slot.write(io_uring_sqe {
                    fd: -1,
                    ..Default::default()
                });
            }
            pos = pos.wrapping_add(1);
        }
    }

    #[inline]
    fn has_completion(&mut self) -> bool {
        !self.detached.is_empty() || self.has_cqe()
    }

    /// Refresh the kernel's tail only after draining the last observed batch.
    #[inline]
    fn has_cqe(&mut self) -> bool {
        if self.consumed == self.available_tail {
            self.available_tail = self.controls.completion_tail();
        }
        self.consumed != self.available_tail
    }

    /// Submit staged requests and run deferred kernel work. A deadline
    /// bounds only the wait for a completion, never submission retries.
    #[inline(always)]
    pub fn enter(&mut self, wait: Wait) -> Result<(), EnterError> {
        match self.enter_once(wait)? {
            None => Ok(()),
            Some(next) => self.enter_again(next),
        }
    }

    #[cold]
    #[inline(never)]
    fn enter_again(&mut self, mut wait: Wait) -> Result<(), EnterError> {
        while let Some(next) = self.enter_once(wait)? {
            wait = next;
        }
        Ok(())
    }

    /// Submit all staged work without waiting for completions.
    pub fn flush(&mut self) -> Result<(), FlushError> {
        loop {
            let pending = self.begin_enter();
            if self.enter_untimed(pending, Wait::Poll, false)?.is_none() {
                return Ok(());
            }
        }
    }

    #[inline]
    fn begin_enter(&self) -> u32 {
        let pending = self.produced.wrapping_sub(self.submitted());
        if pending != 0 {
            self.publish_pending();
        }
        pending
    }

    #[inline]
    fn enter_untimed(
        &mut self,
        pending: u32,
        wait: Wait,
        wait_for_cqe: bool,
    ) -> Result<Option<Wait>, FlushError> {
        if pending == 0 && !wait_for_cqe && !self.controls.needs_enter() {
            return Ok(None);
        }
        let result = self.enter_kernel(
            pending,
            u32::from(wait_for_cqe),
            IoringEnterFlags::empty(),
            None,
        );
        self.finish_enter(pending, result, wait, wait_for_cqe)
    }

    /// Enter the kernel at most once. Return what to wait for next, or
    /// `None` when this turn is over.
    #[inline(always)]
    fn enter_once(&mut self, wait: Wait) -> Result<Option<Wait>, EnterError> {
        let pending = self.begin_enter();
        // With submissions, Linux checks the CQ itself. Only synthetic
        // completions are invisible to the kernel.
        let wait_for_cqe = !matches!(wait, Wait::Poll)
            && self.detached.is_empty()
            && (pending != 0 || !self.has_cqe());
        if wait_for_cqe && let Wait::Until(deadline) = wait {
            return self.enter_until(pending, deadline);
        }
        Ok(self.enter_untimed(pending, wait, wait_for_cqe)?)
    }

    #[inline]
    fn finish_enter(
        &mut self,
        pending: u32,
        result: Result<u32, Errno>,
        wait: Wait,
        waited: bool,
    ) -> Result<Option<Wait>, FlushError> {
        if result != Ok(pending) {
            return self.recover(result, wait);
        }
        // Linux took every entry, so its head is where our tail is.
        self.submissions += u64::from(pending);
        self.sq_limit = self.sq_limit.wrapping_add(pending);
        // A nonzero minimum already excludes detached completions.
        if !waited || self.has_cqe() {
            return Ok(None);
        }
        match wait {
            // Linux reports entries it took rather than an expired wait.
            Wait::Until(deadline) if Instant::now() >= deadline => Ok(None),
            _ => Ok(Some(wait)),
        }
    }

    /// Submit `pending` entries and wait for `min` completions. Only entries
    /// that [`Self::stage`] accepted can be consumed.
    #[inline(always)]
    fn enter_kernel(
        &mut self,
        pending: u32,
        min: u32,
        flags: IoringEnterFlags,
        arg: Option<&io_uring_getevents_arg>,
    ) -> Result<u32, Errno> {
        self.enters += 1;
        let flags = flags | self.target.flags;
        let size = arg.map_or(0, size_of_val);
        let arg = arg.map_or(ptr::null(), ptr::from_ref);
        // SAFETY: RingTarget pairs the live fd or issuer-local index with
        // its matching flags. Queue cannot move to another thread. The last
        // two arguments are null/zero or an EXT_ARG record and its byte size.
        // Linux copies that record and its timespec during enter. Staging
        // retains the SQE resources independently of the syscall result.
        unsafe {
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            {
                use linux_syscall::{Result64, SYS_io_uring_enter, syscall};
                syscall!(
                    SYS_io_uring_enter,
                    self.target.number,
                    pending,
                    min,
                    flags.bits(),
                    arg,
                    size
                )
                .try_u64()
                .map(|n| n as u32)
                .map_err(|e| Errno::from_raw_os_error(e.into()))
            }
            #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
            syscall_result(libc::syscall(
                libc::SYS_io_uring_enter,
                self.target.number,
                pending,
                min,
                flags.bits(),
                arg,
                size,
            ))
        }
    }

    /// Wait for one completion. Fall back to polling if the deadline passed
    /// before submission so staged work still reaches Linux.
    #[inline(always)]
    fn enter_until(&mut self, pending: u32, deadline: Instant) -> Result<Option<Wait>, EnterError> {
        let absolute = if self.absolute_timer.is_empty() {
            None
        } else if self.last_wait.0 == deadline {
            Some(self.last_wait.1)
        } else {
            let ts = self.clock.absolute(deadline);
            if let Some(ts) = ts {
                self.last_wait = (deadline, ts);
            }
            ts
        };
        let (ts, timer) = match absolute {
            Some(ts) => (ts, self.absolute_timer),
            None => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Ok(Some(Wait::Poll));
                }
                match Timespec::try_from(remaining) {
                    Ok(ts) => (ts, IoringEnterFlags::empty()),
                    Err(_) if self.has_completion() => return Ok(Some(Wait::Poll)),
                    Err(_) => return Err(EnterError::WaitTooLong),
                }
            }
        };
        let arg = io_uring_getevents_arg {
            ts: io_uring_ptr::new(ptr::from_ref(&ts).cast_mut().cast()),
            ..Default::default()
        };
        let flags = IoringEnterFlags::EXT_ARG | timer;
        let result = self.enter_kernel(pending, 1, flags, Some(&arg));
        Ok(self.finish_enter(pending, result, Wait::Until(deadline), true)?)
    }

    /// Account for an enter that failed or left entries staged. Return what
    /// to wait for next, or `None` when this turn is over.
    #[cold]
    #[inline(never)]
    fn recover(
        &mut self,
        result: Result<u32, Errno>,
        wait: Wait,
    ) -> Result<Option<Wait>, FlushError> {
        // Refresh even on error so retry never resubmits old slots.
        let submitted = self.controls.submitted();
        let consumed = submitted != self.submitted();
        self.submissions += u64::from(submitted.wrapping_sub(self.submitted()));
        self.set_submitted(submitted);
        if consumed {
            self.detach_suffix();
        }
        match result {
            Ok(0) => Err(FlushError::NoProgress),
            Ok(_) => Ok(Some(wait)),
            // A signal can end the wait just as the deadline passes.
            Err(Errno::INTR) => Ok(Some(match wait {
                Wait::Until(deadline) if Instant::now() >= deadline => Wait::Poll,
                wait => wait,
            })),
            Err(Errno::INVAL)
                if matches!(wait, Wait::Until(_)) && !self.absolute_timer.is_empty() =>
            {
                // Pre-6.12 kernels reject the flag before submission.
                self.absolute_timer = IoringEnterFlags::empty();
                Ok(Some(wait))
            }
            Err(Errno::TIME) if matches!(wait, Wait::Until(_)) => {
                Ok((submitted != self.produced).then_some(Wait::Poll))
            }
            Err(e @ (Errno::AGAIN | Errno::BUSY)) => Err(FlushError::Backpressure(e)),
            Err(e) => Err(FlushError::Os(e)),
        }
    }

    /// Withdraw every unsubmitted SQE and yield its user data for cleanup.
    /// This does not cancel requests that the kernel has already consumed.
    pub(super) fn discard_pending(&mut self) -> impl Iterator<Item = u64> + '_ {
        let start = self.submitted();
        let count = self.produced.wrapping_sub(start);
        self.produced = start;
        // Without SQPOLL only our own enter can consume SQEs.
        self.publish_pending();
        let detached = std::mem::take(&mut self.detached);
        detached
            .into_iter()
            .map(|key| key.u64_())
            .chain((0..count).map(move |offset| {
                // SAFETY: Staging initialized this unconsumed slot; the iterator's
                // exclusive borrow prevents overwriting or submitting it.
                unsafe {
                    (*self.submission(start.wrapping_add(offset)))
                        .entry
                        .user_data
                        .u64_()
                }
            }))
    }

    #[inline]
    pub(super) fn pop_detached(&mut self) -> Option<u64> {
        self.detached.pop_front().map(|key| key.u64_())
    }

    /// Read the needed words before returning the CQE to Linux.
    #[inline]
    pub(super) fn pop_cqe(&mut self) -> Option<(u64, i32, u32, [u64; 2])> {
        let Completion { entry, extension } = self.take_cqe(|_| true)?;
        Some((
            entry.user_data.u64_(),
            entry.res,
            entry.flags.bits(),
            extension,
        ))
    }

    /// Take one completion without entering Linux. Preserve pointer-valued
    /// user data rather than round-tripping it through an integer.
    #[cfg(any(test, feature = "raw"))]
    pub fn next_completion(&mut self) -> Option<Completion> {
        self.take_if(|_| true)
    }

    pub(super) fn take_if(&mut self, accept: impl Fn(u64) -> bool) -> Option<Completion> {
        if let Some(key) = self.detached.front()
            && !accept(key.u64_())
        {
            return None;
        }
        if let Some(key) = self.detached.pop_front() {
            return Some(Completion {
                entry: io_uring_cqe {
                    user_data: key,
                    res: -Errno::CANCELED.raw_os_error(),
                    ..Default::default()
                },
                extension: [0; 2],
            });
        }
        self.take_cqe(accept)
    }

    #[inline]
    fn take_cqe(&mut self, accept: impl Fn(u64) -> bool) -> Option<Completion> {
        if !self.has_cqe() {
            return None;
        }
        let index = (self.consumed & self.cq_mask) as usize;
        // SAFETY: Setup requested CQE32 and mapped the full kernel-reported
        // array at its ABI-aligned offset. The power-of-two mask bounds the
        // index. The acquired tail covers this initialized CQE; Linux cannot
        // overwrite it until we publish the advanced head below.
        let completion = unsafe { self.controls.cqes.add(index).read() };
        if !accept(completion.entry.user_data.u64_()) {
            return None;
        }
        self.consumed = self.consumed.wrapping_add(1);
        self.completions += 1;
        self.controls.release(self.consumed);
        Some(completion)
    }

    pub(super) fn pop(&mut self) -> Option<(u64, i32, u32, [u64; 2])> {
        if let Some(key) = self.pop_detached() {
            return Some((key, -Errno::CANCELED.raw_os_error(), 0, [0; 2]));
        }
        self.pop_cqe()
    }

    fn unregister_ring(&mut self) {
        if let Some(index) = self.target.index() {
            let mut update = io_uring_rsrc_update::default();
            update.offset = index;
            // SAFETY: Raw mapping pointers make Queue neither Send nor Sync;
            // this is the registering thread, and fd and record are live.
            unsafe {
                let _ = io_uring_register(
                    self.fd(),
                    IoringRegisterOp::UnregisterRingFds,
                    ptr::from_ref(&update).cast(),
                    1,
                );
            }
            self.target.number = self.fd().as_raw_fd() as u32;
            self.target.flags = IoringEnterFlags::GETEVENTS;
        }
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        self.unregister_ring();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::io_uring::io_uring_enter;

    #[test]
    fn unregistered_ring_uses_its_descriptor_for_enters_and_registration() {
        let mut queue = Queue::new(2, None).unwrap();
        queue.unregister_ring();
        // SAFETY: NOP has no resources and the empty ring has space.
        unsafe { queue.push(io_uring_sqe::default()) };
        queue
            .enter(Wait::Until(Instant::now() + Duration::from_secs(2)))
            .unwrap();
        assert_eq!(queue.next_completion().unwrap().result(), Ok(0));
        let event = rustix::event::eventfd(0, rustix::event::EventfdFlags::CLOEXEC).unwrap();
        let fd = event.as_raw_fd();
        // SAFETY: Linux copies one live eventfd number during registration.
        let result = unsafe {
            queue.register(
                IoringRegisterOp::RegisterEventfd,
                ptr::from_ref(&fd).cast(),
                1,
            )
        };
        result.unwrap();
    }

    #[test]
    fn raw_batch_rejects_a_dangling_link_then_flushes_and_wraps() {
        let mut queue = Queue::new(2, None).unwrap();
        let mut batch = [Submission::default(), Submission::default()];
        batch[0].entry.flags = IoringSqeFlags::IO_LINK;
        batch[0].entry.user_data = 1u64.into();
        batch[1].entry.user_data = 2u64.into();
        // SAFETY: The three NOPs have no borrowed inputs or outputs.
        unsafe {
            queue.submit(&[Submission::default()]).unwrap();
            assert!(matches!(
                queue.submit(&batch[..1]),
                Err(crate::AdmissionError::Rejected(SubmitError::Invalid(
                    crate::InvalidRequest::IncompleteLink
                )))
            ));
            assert_eq!(queue.pending(), 1);
            queue.submit(&batch).unwrap();
        }
        assert_eq!(queue.pending(), 2);
        let mut keys = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while keys.len() < 3 {
            assert!(Instant::now() < deadline);
            queue.enter(Wait::Until(deadline)).unwrap();
            while let Some(cqe) = queue.next_completion() {
                assert_eq!(cqe.result(), Ok(0));
                keys.push(cqe.entry.user_data.u64_());
            }
        }
        keys.sort_unstable();
        assert_eq!(keys, [0, 1, 2]);
    }

    #[test]
    fn a_deadline_beyond_the_absolute_range_is_sent_as_a_duration() {
        let mut queue = Queue::new(1, None).unwrap();
        let now = Instant::now();
        let Some(epoch) = now.checked_sub(Duration::from_secs(i64::MAX as u64)) else {
            // A narrower Instant cannot express an interval that overflows Timespec.
            return;
        };
        queue.clock.epoch = epoch;
        let deadline = now + Duration::from_secs(1);
        assert_eq!(queue.clock.absolute(deadline), None);
        // SAFETY: One NOP fits the empty queue and references no memory.
        unsafe { queue.push(io_uring_sqe::default()) };
        queue.enter(Wait::Until(deadline)).unwrap();
        assert!(queue.pop().is_some());
    }

    #[test]
    fn rejected_absolute_timer_retries_staged_work_and_remembers_relative_waits() {
        let mut queue = Queue::new(1, None).unwrap();
        // Force the kernel's unsupported-enter-flag error on new kernels too,
        // and in any time namespace.
        queue.absolute_timer |= IoringEnterFlags::from_bits_retain(1 << 31);
        queue.clock.host = true;
        let nop = io_uring_sqe {
            user_data: 19u64.into(),
            ..Default::default()
        };
        // SAFETY: One NOP fits the empty queue and references no memory.
        unsafe { queue.push(nop) };
        queue
            .enter(Wait::Until(Instant::now() + Duration::from_secs(2)))
            .unwrap();
        assert!(queue.absolute_timer.is_empty());
        let (key, result, _, _) = queue.pop().unwrap();
        assert_eq!((key, result), (19, 0));
        let deadline = Instant::now() + Duration::from_millis(10);
        queue.enter(Wait::Until(deadline)).unwrap();
        assert!(Instant::now() >= deadline);
        assert!(queue.pop().is_none());
    }

    #[test]
    fn queues_beyond_the_thread_registration_limit_still_submit() {
        let mut queues: Vec<_> = (0..18).map(|_| Queue::new(1, None).unwrap()).collect();
        for (index, queue) in queues.iter_mut().enumerate() {
            let nop = io_uring_sqe {
                user_data: (index as u64).into(),
                ..Default::default()
            };
            // SAFETY: Each queue is empty and NOP uses no pointers.
            unsafe { queue.push(nop) };
            queue.enter(Wait::One).unwrap();
            let (key, result, _, _) = queue.pop().unwrap();
            assert_eq!((key, result), (index as u64, 0));
        }
    }

    #[test]
    fn dropping_a_ring_releases_its_fixed_files() {
        use std::{io::Read, os::unix::net::UnixStream, time::Duration};
        struct NoEvents;
        impl crate::Handler for NoEvents {}

        let (writer, mut reader) = UnixStream::pair().unwrap();
        let mut ring = crate::Ring::new(2).unwrap();
        let file = ring.register(writer.as_fd()).unwrap();
        drop(writer);
        ring.poll_fd(file, rustix::event::PollFlags::IN).unwrap();
        assert_eq!(ring.poll(&mut NoEvents), Ok(0));
        assert!(!ring.is_idle());
        drop(ring);
        reader
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        assert_eq!(reader.read_to_end(&mut Vec::new()).unwrap(), 0);
    }

    #[test]
    fn a_request_that_loses_its_timer_is_canceled() {
        use rustix::event::{EventfdFlags, PollFlags, eventfd};
        let mut ring = crate::Ring::new(2).unwrap();
        let file = ring.attach(eventfd(0, EventfdFlags::CLOEXEC).unwrap());
        let poll = crate::op::poll_fd(file, PollFlags::IN).timeout(Duration::from_secs(3600));
        let id = ring.submit(poll).unwrap();
        let q = &mut ring.0.queue;
        q.publish_pending();
        // SAFETY: Submit only the poll. The timer is replaced before Linux
        // can read it.
        unsafe {
            assert_eq!(
                io_uring_enter(q.fd(), 1, 0, IoringEnterFlags::GETEVENTS),
                Ok(1)
            );
        }
        q.set_submitted(q.controls.submitted());
        q.detach_suffix();
        assert_eq!(
            polled(&mut ring),
            Some((id, Err(crate::OperationError::Canceled)))
        );
    }

    /// Linux can refuse to cancel a request that a worker is just starting.
    #[test]
    fn a_refused_cancellation_is_repeated() {
        use rustix::event::{EventfdFlags, PollFlags, eventfd};
        for refusal in [Errno::ALREADY, Errno::NOENT] {
            let mut ring = crate::Ring::new(2).unwrap();
            let file = ring.attach(eventfd(0, EventfdFlags::CLOEXEC).unwrap());
            let poll = crate::op::poll_fd(file, PollFlags::IN).timeout(Duration::from_secs(3600));
            let id = ring.submit(poll).unwrap();
            ring.poll(&mut Polled::default()).unwrap();
            let refused = crate::CommandResult {
                result: -refusal.raw_os_error(),
                flags: 0,
                extra: [0; 2],
            };
            let timer = crate::OperationKey(id.key.timer());
            let mut entered = Ok(());
            ring.0
                .dispatch(timer, refused, &mut Polled::default(), &mut entered);
            assert_eq!(
                polled(&mut ring),
                Some((id, Err(crate::OperationError::Canceled)))
            );
        }
    }

    #[derive(Default)]
    struct Polled(
        Option<(
            crate::Id,
            Result<rustix::event::PollFlags, crate::OperationError>,
        )>,
    );

    impl crate::Handler for Polled {
        fn polled(
            &mut self,
            _: &mut crate::Submitter<'_>,
            id: crate::Id,
            result: Result<rustix::event::PollFlags, crate::OperationError>,
        ) {
            assert!(self.0.replace((id, result)).is_none());
        }
    }

    /// Drive the ring until its poll ends, but no longer than three seconds.
    fn polled(
        ring: &mut crate::Ring,
    ) -> Option<(
        crate::Id,
        Result<rustix::event::PollFlags, crate::OperationError>,
    )> {
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut seen = Polled::default();
        while seen.0.is_none() && Instant::now() < deadline {
            ring.wait_until(deadline, &mut seen).unwrap();
        }
        seen.0
    }

    #[test]
    fn partial_enter_never_runs_detached_writes_or_loses_the_next_request() {
        use rustix::event::{EventfdFlags, eventfd};
        use rustix::fd::AsRawFd;
        let mut q = Queue::new(4, None).unwrap();
        let fd = eventfd(0, EventfdFlags::NONBLOCK).unwrap();
        let value = 1u64;
        // Put the chain across the end of the SQ.
        for _ in 0..3 {
            // SAFETY: One nop fits the empty queue and references no storage.
            unsafe { q.push(io_uring_sqe::default()) };
            q.enter(Wait::One).unwrap();
            q.pop().unwrap();
        }
        for key in 1..=4u64 {
            let mut sqe = io_uring_sqe {
                user_data: key.into(),
                ..Default::default()
            };
            if key < 3 {
                sqe.flags = IoringSqeFlags::IO_LINK;
            }
            if key == 2 || key == 3 {
                sqe.opcode = IoringOp::Write;
                sqe.fd = fd.as_raw_fd();
                sqe.addr_or_splice_off_in.addr =
                    io_uring_ptr::new(ptr::from_ref(&value).cast_mut().cast());
                sqe.len.len = 8;
            }
            // SAFETY: Four entries fit. Keep the value live through all CQEs.
            unsafe { q.push(sqe) };
        }
        q.publish_pending();
        // SAFETY: Only consume the first member, a nop with no pointers.
        unsafe { io_uring_enter(q.fd(), 1, 0, IoringEnterFlags::GETEVENTS) }.unwrap();
        q.set_submitted(q.controls.submitted());
        q.detach_suffix();
        q.enter(Wait::Poll).unwrap();
        let mut results = Vec::new();
        while results.len() < 4 {
            q.enter(Wait::One).unwrap();
            while let Some((key, result, _, _)) = q.pop() {
                if key != 0 {
                    results.push((key, result));
                }
            }
        }
        results.sort_unstable();
        let canceled = -Errno::CANCELED.raw_os_error();
        assert_eq!(results, [(1, 0), (2, canceled), (3, canceled), (4, 0)]);
        assert_eq!(rustix::io::read(&fd, &mut [0; 8]), Err(Errno::AGAIN));
    }

    #[test]
    fn command_occupies_the_last_eighty_bytes_of_one_slot() {
        let mut queue = Queue::new(2, None).unwrap();
        let bytes = std::array::from_fn(|i| i as u8 + 1);
        let entry = io_uring_sqe {
            opcode: IoringOp::UringCmd,
            fd: -1,
            ..Default::default()
        };
        // SAFETY: No SQPOLL. This queue has room and never enters the kernel.
        unsafe {
            let slot = &mut *queue.submission(0);
            slot.entry = entry;
            slot.write_command(bytes);
            queue.stage(1);
            queue.push(io_uring_sqe::default());
            let first = queue.submission(0).cast::<u8>();
            assert_eq!(first.add(48).cast::<[u8; 80]>().read(), bytes);
        }
    }

    #[test]
    fn pop_snapshots_both_extended_words_before_slot_reuse() {
        let mut queue = Queue::new(1, None).unwrap();
        // Point the consumer at private memory so the test controls both
        // producer and consumer without modifying a kernel-owned CQE.
        let mut head = AtomicU32::new(0);
        let mut slot = Completion {
            entry: io_uring_cqe::default(),
            extension: [u64::MAX, 1 << 55],
        };
        slot.entry.res = -9;
        queue.controls.cq_head = &mut head;
        queue.controls.cqes = &mut slot;
        queue.available_tail = 1;
        let result = queue.pop().unwrap();
        assert_eq!(head.load(Ordering::Acquire), 1);
        slot.extension.fill(0);
        assert_eq!(result, (0, -9, 0, [u64::MAX, 1 << 55]));
    }

    #[test]
    fn extended_slots_preserve_keys_across_pages_and_wraparound() {
        let mut queue = Queue::new(128, Some(256)).unwrap();
        for round in 0..3u64 {
            let first = round * 128 + 1;
            for key in first..first + 128u64 {
                let entry = io_uring_sqe {
                    opcode: IoringOp::Nop,
                    user_data: key.into(),
                    ..Default::default()
                };
                // SAFETY: One batch fits the empty SQ. NOP references no memory.
                unsafe { queue.push(entry) };
            }
            let mut keys = Vec::new();
            while keys.len() < 128 {
                queue
                    .enter(Wait::Until(
                        Instant::now() + std::time::Duration::from_secs(3),
                    ))
                    .unwrap();
                assert!(queue.has_completion(), "missing NOP completion");
                while let Some((key, result, _, _)) = queue.pop() {
                    assert_eq!(result, 0);
                    keys.push(key);
                }
            }
            keys.sort_unstable();
            assert!(keys.into_iter().eq(first..first + 128));
        }
    }
}
