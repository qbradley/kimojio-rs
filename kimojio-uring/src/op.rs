// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Owned requests. Construction does not touch a ring. [`Ring::submit`]
//! returns the entire description on refusal, so callers can retry it or
//! recover its inputs. Accepted requests use the usual [`crate::Handler`].
//! Links order execution, not data flow. Submit from a callback instead
//! when a successor needs the previous byte count, buffer or new descriptor.
//! Sends here always copy. Zero-copy, multishot and driver-specific commands
//! have different completion protocols and cannot be linked.
//!
//! ```
//! use kimojio_uring::{Buffer, Ring, op};
//! use rustix::fs::{memfd_create, MemfdFlags};
//! use rustix::io_uring::IoringFsyncFlags;
//! let mut ring = Ring::new(8).unwrap();
//! let file = ring.attach(memfd_create(c"data", MemfdFlags::CLOEXEC).unwrap());
//! let (write, sync) = ring.submit(
//!     op::write(file, Buffer::Owned(vec![1, 2])).link(op::fsync(file, IoringFsyncFlags::empty()))
//! ).unwrap();
//! assert_ne!(write, sync);
//! ```

use crate::{
    Buffer, BufferMut, File, Id, InvalidRequest, Operation, Path, ReadinessHint, Resources, Ring,
    RingState, SubmitError,
    raw::{Reservation, Submission},
};
use rustix::io_uring::{
    IoringFsyncFlags, IoringOp, IoringRecvFlags, IoringSqeFlags, IoringTimeoutFlags, Timespec,
    io_uring_ptr, io_uring_sqe,
};
use std::borrow::BorrowMut;
use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};

pub use crate::data::{AdviseMemory, Read, ReadVectors, madvise, pread_append, read_append, readv};
pub use crate::descriptor::{
    Connect, Control, accept, connect, fadvise, fallocate, nop, poll_fd, shutdown, socket, splice,
    sync_file_range,
};
pub use crate::fs::{
    OnePath, TwoPaths, fstat, link, link_at, mkdir, mkdir_at, open, open_at, rename, rename_at,
    rmdir, rmdir_at, stat, stat_at, symlink, symlink_at, unlink, unlink_at,
};
pub use crate::gather::{SendVectors, WriteVectors, sendv, writev};
pub use crate::message::{RecvMessage, SendMessage, recvmsg, sendmsg};

/// An owned description. Access its inputs through `.0` after a refusal.
#[derive(Debug)]
#[must_use = "requests do nothing until submitted"]
pub struct Request<T>(pub T);

// Preparation can fail, but cannot publish work. Only the driver can turn
// prepared pointers and their owners into live requests.
#[forbid(unsafe_code)]
mod sealed {
    use super::*;

    pub trait Plan: Sized {
        type Ids;
        const COUNT: u32;
        /// Fill `COUNT` entries from `at`. Must not change the ring.
        fn prepare(&mut self, entries: &mut Reservation<'_>, at: u32) -> Result<(), SubmitError>;
        /// Give each prepared entry an ID and move its owners into the ring.
        /// The caller has reserved a slot for the first one.
        fn stage(self, entries: &mut Reservation<'_>, at: u32, next: IoringSqeFlags) -> Self::Ids;
    }

    pub trait Linkable: Plan {
        fn check_link(&self) -> Result<(), SubmitError> {
            Ok(())
        }
    }
}

use sealed::{Linkable, Plan};

/// A request with one entry and one terminal result.
pub(super) trait Single {
    fn linkable(&self) -> bool {
        true
    }
    /// The file whose close cancels this request.
    fn file(&self) -> Option<File>;
    /// Another file with the same effect.
    fn second_file(&self) -> Option<File> {
        None
    }
    fn prepare_sqe(&mut self, state: &RingState, sqe: &mut io_uring_sqe)
    -> Result<(), SubmitError>;
    /// Give up the owners. Fill in addresses that are stable only now.
    fn into_operation(self, submission: &mut Submission, storage: &mut Resources) -> Operation;
}

impl<T: Single> Plan for T {
    type Ids = Id;
    const COUNT: u32 = 1;

    #[inline(always)]
    fn prepare(&mut self, entries: &mut Reservation<'_>, at: u32) -> Result<(), SubmitError> {
        entries.prepare(at, self)
    }

    #[inline(always)]
    fn stage(self, entries: &mut Reservation<'_>, at: u32, next: IoringSqeFlags) -> Id {
        entries.admit(at, self, next)
    }
}

/// A dependency between two descriptions. Each member keeps its own ID
/// and callback, including when the kernel cancels an unexecuted suffix.
#[derive(Debug)]
pub struct Link<A, B> {
    pub first: Request<A>,
    pub second: Request<B>,
    flags: IoringSqeFlags,
}

impl<T: Single> Linkable for T {
    fn check_link(&self) -> Result<(), SubmitError> {
        self.linkable()
            .then_some(())
            .ok_or(SubmitError::Invalid(InvalidRequest::NotLinkable))
    }
}
impl<A: Linkable, B: Linkable> Linkable for Link<A, B> {}

impl<A, B> Request<Link<A, B>> {
    /// Recover both original descriptions after a refusal.
    pub fn split(self) -> (Request<A>, Request<B>) {
        (self.0.first, self.0.second)
    }
}

impl<A: Linkable> Request<A> {
    /// Run `next` after this request. Linux can break the chain on an
    /// error or a short transfer. The exact failure rule depends on the
    /// opcode. Use a callback if the next request needs the actual result.
    pub fn link<B: Linkable>(self, next: Request<B>) -> Request<Link<A, B>> {
        Request(Link {
            first: self,
            second: next,
            flags: IoringSqeFlags::IO_LINK,
        })
    }

    /// Continue even after an execution failure. Kernel preparation errors
    /// can still cancel the entire chain, including earlier requests.
    pub fn hard_link<B: Linkable>(self, next: Request<B>) -> Request<Link<A, B>> {
        Request(Link {
            first: self,
            second: next,
            flags: IoringSqeFlags::IO_HARDLINK,
        })
    }
}

impl<A: Linkable, B: Linkable> Plan for Link<A, B> {
    type Ids = (A::Ids, B::Ids);
    const COUNT: u32 = A::COUNT + B::COUNT;

    #[inline(always)]
    fn prepare(&mut self, entries: &mut Reservation<'_>, at: u32) -> Result<(), SubmitError> {
        self.first.0.check_link()?;
        self.second.0.check_link()?;
        self.first.0.prepare(entries, at)?;
        self.second.0.prepare(entries, at + A::COUNT)
    }

    #[inline(always)]
    fn stage(self, entries: &mut Reservation<'_>, at: u32, next: IoringSqeFlags) -> Self::Ids {
        let first = self.first.0.stage(entries, at, self.flags);
        entries.reserve_slot();
        let second = self.second.0.stage(entries, at + A::COUNT, next);
        (first, second)
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Limit {
    Relative(Duration),
    Absolute(Instant),
}

/// A single operation with a private linked timer. Both entries must fit.
#[derive(Debug)]
pub struct Timed<T> {
    pub request: Request<T>,
    limit: Limit,
}

impl<T: Linkable<Ids = Id>> Request<T> {
    /// Ask Linux to cancel this operation after it arms the timer. Only the
    /// operation delivers a callback. Timeout cancellation reports
    /// [`crate::OperationError::TimedOut`]; a racing transfer keeps its actual byte count.
    /// [`splice`] rejects both timer forms with [`InvalidRequest::UnsupportedTimeout`].
    ///
    /// ```compile_fail
    /// use kimojio_uring::{op, File, Buffer};
    /// fn invalid(file: File) {
    ///     let timed = op::recv_append(file, Vec::with_capacity(8)).timeout(std::time::Duration::ZERO);
    ///     timed.link(op::write(file, Buffer::Owned(vec![1])));
    /// }
    /// ```
    pub fn timeout(self, duration: Duration) -> Request<Timed<T>> {
        Request(Timed {
            request: self,
            limit: Limit::Relative(duration),
        })
    }

    /// Like [`Self::timeout`], but include time spent waiting for submission.
    /// An expired deadline requests immediate cancellation, not a guarantee
    /// that the operation has no side effects.
    pub fn deadline(self, deadline: Instant) -> Request<Timed<T>> {
        Request(Timed {
            request: self,
            limit: Limit::Absolute(deadline),
        })
    }
}

impl<T: Linkable<Ids = Id>> Plan for Timed<T> {
    type Ids = Id;
    const COUNT: u32 = 2;

    #[inline(always)]
    fn prepare(&mut self, entries: &mut Reservation<'_>, at: u32) -> Result<(), SubmitError> {
        self.request.0.check_link()?;
        self.request.0.prepare(entries, at)?;
        let limit = match self.limit {
            Limit::Relative(limit) => match Timespec::try_from(limit) {
                Ok(time) => Some((time, IoringTimeoutFlags::empty())),
                Err(_) => None,
            },
            Limit::Absolute(deadline) => entries.deadline(deadline),
        };
        let (time, flags) = limit.ok_or(InvalidRequest::TimeoutTooLong)?;
        entries.write_timer(at + 1, time, flags)?;
        Ok(())
    }

    #[inline(always)]
    fn stage(self, entries: &mut Reservation<'_>, at: u32, _: IoringSqeFlags) -> Id {
        let id = self.request.0.stage(entries, at, IoringSqeFlags::IO_LINK);
        entries.arm_timer(at + 1, id);
        id
    }
}

impl Ring {
    /// Admit a single operation with an optional timer, flushing older work
    /// if needed. A refusal returns the original description without a callback.
    pub fn submit_flushing<T: Linkable<Ids = Id>>(
        &mut self,
        request: Request<T>,
        limit: Option<Limit>,
    ) -> Result<Id, (crate::AdmissionError, Request<T>)> {
        match limit {
            Some(limit) => self
                .submit_batch(Request(Timed { request, limit }))
                .map_err(|(err, timed)| (err, timed.0.request)),
            None => self.submit_batch(request),
        }
    }

    /// Like `submit`, but make room for the entire request by flushing older work.
    pub fn submit_batch<T: Plan>(
        &mut self,
        request: Request<T>,
    ) -> Result<T::Ids, (crate::AdmissionError, Request<T>)> {
        if let Err(error) = self.reserve(T::COUNT) {
            return Err((error, request));
        }
        self.submit(request)
            .map_err(|(err, request)| (err.into(), request))
    }
}

impl<S: BorrowMut<RingState>> Ring<S> {
    /// Stage a description without entering the kernel. A local error
    /// returns all owners and generates no callback. Linked requests must
    /// fit together. `Full` is temporary. `Invalid(BatchTooLarge)` means
    /// even an empty ring cannot fit the request. Admission is atomic,
    /// execution is not. If Linux takes
    /// only a prefix, detached successors complete with [`crate::OperationError::Canceled`].
    #[inline(always)]
    #[expect(unsafe_code, reason = "commit the sealed plan's prepared SQEs")]
    pub fn submit<T: Plan>(
        &mut self,
        request: Request<T>,
    ) -> Result<T::Ids, (SubmitError, Request<T>)> {
        // Nothing here unwinds before `stage`, but the compiler cannot tell.
        // It would keep each request in memory to be able to drop it.
        let mut request = ManuallyDrop::new(request);
        let state = self.state_mut();
        state.reserve_slot();
        let mut entries = Reservation::new(state, T::COUNT);
        if !entries.fits() {
            // Validate against scratch only on the refusal path.
            let error = request.0.prepare(&mut entries, 0).err().unwrap_or_else(|| {
                if T::COUNT > state.queue.submission_entries() {
                    InvalidRequest::BatchTooLarge.into()
                } else {
                    SubmitError::Full
                }
            });
            return Err((error, ManuallyDrop::into_inner(request)));
        }
        if let Err(error) = request.0.prepare(&mut entries, 0) {
            return Err((error, ManuallyDrop::into_inner(request)));
        }
        let plan = ManuallyDrop::into_inner(request).0;
        let ids = plan.stage(&mut entries, 0, IoringSqeFlags::empty());
        // SAFETY: Only sealed plans can stage entries. Successful preparation
        // covers all COUNT slots. Stage installs owners before commit, so a
        // panic cannot publish a partial batch. SUBMIT_STABLE lets the ring
        // recycle import-only scratch after consumption, not I/O payloads.
        unsafe { entries.commit() };
        Ok(ids)
    }
}

pub(super) fn entry(opcode: IoringOp) -> io_uring_sqe {
    io_uring_sqe {
        opcode,
        fd: -1,
        ..Default::default()
    }
}

/// Encode a byte range or an iovec array. Its owner determines whether the
/// kernel can write the range and retains it through the terminal CQE.
pub(super) fn payload<T>(sqe: &mut io_uring_sqe, ptr: *mut T, count: u32) {
    sqe.addr_or_splice_off_in.addr = io_uring_ptr::new(ptr.cast());
    sqe.len.len = count;
}

pub(super) fn xattr_output<T>(sqe: &mut io_uring_sqe, ptr: *mut T, len: u32) {
    sqe.len.len = len;
    if len != 0 {
        sqe.off_or_addr2.addr2 = io_uring_ptr::new(ptr.cast());
    }
}

pub(super) fn fixed_buffer(sqe: &mut io_uring_sqe, index: Option<u16>) {
    if let Some(index) = index {
        sqe.buf.buf_index = index;
        sqe.opcode = match sqe.opcode {
            IoringOp::Read => IoringOp::ReadFixed,
            IoringOp::Write => IoringOp::WriteFixed,
            _ => unreachable!(),
        };
    }
}

#[inline]
pub(super) fn control(
    state: &RingState,
    sqe: &mut io_uring_sqe,
    file: File,
    opcode: IoringOp,
) -> Result<(), SubmitError> {
    *sqe = io_uring_sqe {
        opcode,
        ..Default::default()
    };
    state.files.prepare_sqe(file, sqe)
}

#[inline]
pub(super) fn positioned(
    state: &RingState,
    sqe: &mut io_uring_sqe,
    file: File,
    opcode: IoringOp,
    offset: Option<u64>,
) -> Result<(), SubmitError> {
    control(state, sqe, file, opcode)?;
    Ok(position(sqe, offset)?)
}

/// Only an absent offset may select Linux's -1 current-position sentinel.
pub(super) fn position(sqe: &mut io_uring_sqe, offset: Option<u64>) -> Result<(), InvalidRequest> {
    if offset.is_some_and(|n| n > i64::MAX as u64) {
        return Err(InvalidRequest::InvalidOffset);
    }
    sqe.off_or_addr2.off = offset.unwrap_or(u64::MAX);
    Ok(())
}

#[inline]
pub(super) fn read_buffer(
    sqe: &mut io_uring_sqe,
    spare: &mut [std::mem::MaybeUninit<u8>],
) -> Result<(), SubmitError> {
    if spare.is_empty() {
        return Err(SubmitError::Invalid(InvalidRequest::NoSpareCapacity));
    }
    sqe.addr_or_splice_off_in.addr = io_uring_ptr::new(spare.as_mut_ptr().cast());
    sqe.len.len = spare.len().min(i32::MAX as usize) as u32;
    Ok(())
}

/// A copied socket send. A short send does not retry its unsent suffix.
#[derive(Debug)]
pub struct Send {
    pub file: File,
    pub buffer: Buffer,
    pub offset: usize,
    pub start: ReadinessHint,
}

pub(super) struct WithMode<T> {
    pub request: T,
    pub mode: crate::SendMode,
}

/// Send the suffix starting at `offset` without a delayed release notification.
pub fn send(file: File, buffer: Buffer, offset: usize) -> Request<Send> {
    Request(Send {
        file,
        buffer,
        offset,
        start: ReadinessHint::TryFirst,
    })
}

impl Send {
    #[inline(always)]
    fn prepare_send(
        &self,
        state: &RingState,
        sqe: &mut io_uring_sqe,
        mode: crate::SendMode,
    ) -> Result<(), SubmitError> {
        let index = self.buffer.fixed_index(state.identity)?;
        let bytes = self
            .buffer
            .as_ref()
            .get(self.offset..)
            .ok_or(InvalidRequest::InvalidOffset)?;
        let len = bytes
            .len()
            .try_into()
            .map_err(|_| InvalidRequest::LengthOverflow)?;
        let opcode = if mode == crate::SendMode::Copy {
            IoringOp::Send
        } else {
            IoringOp::SendZc
        };
        control(state, sqe, self.file, opcode)?;
        sqe.addr_or_splice_off_in.addr = io_uring_ptr::new(bytes.as_ptr().cast_mut().cast());
        sqe.len.len = len;
        sqe.op_flags.send_flags = mode.flags();
        state.configure_send(sqe, mode, self.start, index);
        Ok(())
    }
}

impl Single for Send {
    fn file(&self) -> Option<File> {
        Some(self.file)
    }

    #[inline(always)]
    fn prepare_sqe(
        &mut self,
        state: &RingState,
        sqe: &mut io_uring_sqe,
    ) -> Result<(), SubmitError> {
        self.prepare_send(state, sqe, crate::SendMode::Copy)
    }

    fn into_operation(self, _: &mut Submission, _: &mut Resources) -> Operation {
        Operation::Send(
            crate::SendStage::Sending,
            crate::Payload::Single(self.buffer),
        )
    }
}

impl Single for WithMode<Send> {
    fn file(&self) -> Option<File> {
        self.request.file()
    }

    #[inline(always)]
    fn prepare_sqe(
        &mut self,
        state: &RingState,
        sqe: &mut io_uring_sqe,
    ) -> Result<(), SubmitError> {
        self.request.prepare_send(state, sqe, self.mode)
    }

    fn into_operation(self, submission: &mut Submission, storage: &mut Resources) -> Operation {
        self.request.into_operation(submission, storage)
    }
}

/// Inputs to a single socket receive.
#[derive(Debug)]
pub struct Recv {
    pub file: File,
    pub buffer: BufferMut,
    pub start: ReadinessHint,
}

/// Append one receive to a vector or a registered destination.
pub fn recv_append(file: File, buffer: impl Into<BufferMut>) -> Request<Recv> {
    Request(Recv {
        file,
        buffer: buffer.into(),
        start: ReadinessHint::TryFirst,
    })
}

impl Single for Recv {
    fn file(&self) -> Option<File> {
        Some(self.file)
    }

    #[inline(always)]
    fn prepare_sqe(
        &mut self,
        state: &RingState,
        sqe: &mut io_uring_sqe,
    ) -> Result<(), SubmitError> {
        self.buffer.fixed_index(state.identity)?;
        control(state, sqe, self.file, IoringOp::Recv)?;
        read_buffer(sqe, self.buffer.spare_capacity_mut())?;
        if self.start == ReadinessHint::PollFirst {
            sqe.ioprio.recv_flags = IoringRecvFlags::POLL_FIRST;
        }
        Ok(())
    }

    fn into_operation(self, _: &mut Submission, _: &mut Resources) -> Operation {
        Operation::ReceiveInto(self.buffer)
    }
}

/// Inputs to [`write()`] and [`pwrite`].
#[derive(Debug)]
pub struct Write {
    pub file: File,
    pub buffer: Buffer,
    pub offset: Option<u64>,
}

/// Write at the current file position.
pub fn write(file: File, buffer: Buffer) -> Request<Write> {
    Request(Write {
        file,
        buffer,
        offset: None,
    })
}

/// Write at a byte offset without changing the current file position.
pub fn pwrite(file: File, buffer: Buffer, offset: u64) -> Request<Write> {
    Request(Write {
        file,
        buffer,
        offset: Some(offset),
    })
}

impl Single for Write {
    fn file(&self) -> Option<File> {
        Some(self.file)
    }

    #[inline(always)]
    fn prepare_sqe(
        &mut self,
        state: &RingState,
        sqe: &mut io_uring_sqe,
    ) -> Result<(), SubmitError> {
        positioned(state, sqe, self.file, IoringOp::Write, self.offset)?;
        fixed_buffer(sqe, self.buffer.fixed_index(state.identity)?);
        let bytes = self.buffer.as_ref();
        sqe.len.len = bytes
            .len()
            .try_into()
            .map_err(|_| InvalidRequest::LengthOverflow)?;
        sqe.addr_or_splice_off_in.addr = io_uring_ptr::new(bytes.as_ptr().cast_mut().cast());
        Ok(())
    }

    fn into_operation(self, _: &mut Submission, _: &mut Resources) -> Operation {
        Operation::Write(self.buffer)
    }
}

/// Inputs to [`fsync`].
#[derive(Debug)]
pub struct Fsync {
    pub file: File,
    pub flags: IoringFsyncFlags,
}

/// Flush file data and metadata.
pub fn fsync(file: File, flags: IoringFsyncFlags) -> Request<Fsync> {
    Request(Fsync { file, flags })
}

impl Single for Fsync {
    fn file(&self) -> Option<File> {
        Some(self.file)
    }

    fn prepare_sqe(
        &mut self,
        state: &RingState,
        sqe: &mut io_uring_sqe,
    ) -> Result<(), SubmitError> {
        control(state, sqe, self.file, IoringOp::Fsync)?;
        sqe.op_flags.fsync_flags = self.flags;
        Ok(())
    }

    fn into_operation(self, _: &mut Submission, _: &mut Resources) -> Operation {
        Operation::Unit
    }
}

/// File to query. A path is resolved when Linux executes the request.
#[derive(Debug)]
pub enum XattrTarget {
    File(File),
    Path(Path),
}

/// The target, attribute name and destination returned on local refusal.
#[derive(Debug)]
pub struct GetXattr {
    pub target: XattrTarget,
    pub name: Path,
    pub output: BufferMut,
}

/// Append an attribute value to the spare capacity of `output`. With no
/// spare capacity, query the size without appending. [`crate::Handler::xattr`]
/// returns the destination in either case, including after cancellation.
pub fn fgetxattr(
    file: File,
    name: impl Into<Path>,
    output: impl Into<BufferMut>,
) -> Request<GetXattr> {
    Request(GetXattr {
        target: XattrTarget::File(file),
        name: name.into(),
        output: output.into(),
    })
}

/// Like [`fgetxattr`], but resolve a pathname and follow symbolic links.
pub fn getxattr(
    path: impl Into<Path>,
    name: impl Into<Path>,
    output: impl Into<BufferMut>,
) -> Request<GetXattr> {
    Request(GetXattr {
        target: XattrTarget::Path(path.into()),
        name: name.into(),
        output: output.into(),
    })
}

impl Single for GetXattr {
    fn file(&self) -> Option<File> {
        match self.target {
            XattrTarget::File(file) => Some(file),
            XattrTarget::Path(_) => None,
        }
    }

    #[inline(always)]
    fn prepare_sqe(
        &mut self,
        state: &RingState,
        sqe: &mut io_uring_sqe,
    ) -> Result<(), SubmitError> {
        match self.target {
            XattrTarget::File(file) => control(state, sqe, file, IoringOp::Fgetxattr)?,
            XattrTarget::Path(_) => {
                *sqe = io_uring_sqe {
                    opcode: IoringOp::Getxattr,
                    fd: -1,
                    ..Default::default()
                }
            }
        };
        self.output.fixed_index(state.identity)?;
        let spare = self.output.spare_capacity_mut();
        xattr_output(
            sqe,
            spare.as_mut_ptr(),
            spare.len().min(u32::MAX as usize) as u32,
        );
        Ok(())
    }

    #[inline(always)]
    fn into_operation(self, submission: &mut Submission, storage: &mut Resources) -> Operation {
        let sqe = &mut submission.entry;
        sqe.addr_or_splice_off_in.addr = io_uring_ptr::new(self.name.stage(&mut storage.scratch));
        if let XattrTarget::Path(path) = self.target {
            sqe.addr3_or_cmd.addr3.addr3 =
                path.stage(&mut storage.scratch).expose_provenance() as u64;
        }
        Operation::Xattr(self.output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::OperationError;
    use crate::{CommandResult, Handler, OperationKey, Submitter};
    use rustix::io::Errno;

    #[derive(Default)]
    struct Results(Vec<(Id, Result<usize, OperationError>)>);

    impl Handler for Results {
        fn written(
            &mut self,
            _: &mut Submitter<'_>,
            id: Id,
            result: Result<usize, OperationError>,
            _: Buffer,
        ) {
            self.0.push((id, result));
        }
    }

    #[test]
    #[expect(unsafe_code)]
    fn full_queue_does_not_hide_admission_errors() {
        use crate::{Command, Gather, ReceiveMode, SendMode};
        let mut ring = Ring::new(1).unwrap();
        let mut other = Ring::new(1).unwrap();
        let file = ring.attach(std::fs::File::open("/dev/null").unwrap().into());
        let foreign = other.attach(std::fs::File::open("/dev/null").unwrap().into());
        let group = other.provide(1, 16, ReceiveMode::Whole).unwrap();
        ring.nop().unwrap();

        assert_eq!(
            ring.send(file, Buffer::Owned(vec![]), 1, SendMode::ZeroCopy)
                .unwrap_err()
                .0,
            SubmitError::Invalid(InvalidRequest::InvalidOffset)
        );
        assert_eq!(
            ring.sendv(foreign, Gather::new(), SendMode::ZeroCopy)
                .unwrap_err()
                .0,
            SubmitError::Invalid(InvalidRequest::InvalidFile)
        );
        assert_eq!(
            ring.recv_multishot(file, group),
            Err(SubmitError::Invalid(InvalidRequest::UnknownGroup))
        );
        assert_eq!(
            ring.accept_multishot(foreign),
            Err(SubmitError::Invalid(InvalidRequest::InvalidFile))
        );
        let buffer = other.fixed_pool(1, 16).unwrap().acquire(16).unwrap();
        let command = Command::read(buffer, |_| panic!("command was not admitted"));
        // SAFETY: The foreign buffer is refused before command preparation.
        let (error, _) = unsafe { ring.uring_cmd(file, command) }.unwrap_err();
        assert_eq!(error, SubmitError::Invalid(InvalidRequest::ForeignBuffer));
    }

    #[test]
    fn full_queue_does_not_reserve_an_exclusive_receive_group() {
        let mut ring = Ring::new(1).unwrap();
        let group = match ring.provide(2, 16, crate::ReceiveMode::Bundle) {
            Err(crate::RingError::BundlesUnsupported) => return,
            result => result.unwrap(),
        };
        let (socket, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let file = ring.attach(socket.into());
        ring.nop().unwrap();
        assert_eq!(ring.recv_multishot(file, group), Err(SubmitError::Full));
        ring.wait(&mut Results::default()).unwrap();
        ring.recv_multishot(file, group).unwrap();
        assert_eq!(
            ring.recv_multishot(file, group),
            Err(SubmitError::GroupBusy)
        );
    }

    #[test]
    fn timeout_join_handles_both_orders_and_late_timer_after_reuse() {
        let complete = |ring: &mut Ring, key, result, handler: &mut Results| {
            let mut entered = Ok(());
            ring.0.dispatch(
                key,
                CommandResult {
                    result,
                    flags: 0,
                    extra: [0; 2],
                },
                handler,
                &mut entered,
            );
            entered.unwrap();
        };
        let withdraw =
            |ring: &mut Ring| OperationKey(ring.0.queue.discard_pending().last().unwrap());
        let mut ring = Ring::new(2).unwrap();
        let file = ring.attach(std::fs::File::open("/dev/null").unwrap().into());
        let request = || write(file, Buffer::Owned(vec![1, 2])).timeout(Duration::ZERO);
        for timer_first in [false, true] {
            for (primary, expected) in [
                (
                    -Errno::CANCELED.raw_os_error(),
                    Err(OperationError::TimedOut),
                ),
                (
                    -Errno::TIMEDOUT.raw_os_error(),
                    Err(OperationError::Os(Errno::TIMEDOUT)),
                ),
                (1, Ok(1)),
            ] {
                let mut results = Results::default();
                let id = ring.submit(request()).unwrap();
                // Withdraw both SQEs so only the simulated CQEs can complete them.
                let timer = withdraw(&mut ring);
                if primary == -Errno::CANCELED.raw_os_error() {
                    assert_eq!(ring.cancel(id), Ok(crate::CancelStatus::Requested));
                    ring.0.queue.discard_pending().for_each(drop);
                }
                let mut events = [(id.key, primary), (timer, -Errno::TIME.raw_os_error())];
                if timer_first {
                    events.reverse();
                }
                let mut replacement = None;
                for (key, res) in events {
                    complete(&mut ring, key, res, &mut results);
                    if key == id.key && !timer_first && primary > 0 {
                        let next = ring.submit(request()).unwrap();
                        assert_eq!(next.index(), id.index());
                        replacement = Some(next);
                    }
                }
                assert_eq!(results.0, [(id, expected)]);
                if let Some(next) = replacement {
                    let timer = withdraw(&mut ring);
                    for key in [next.key, timer] {
                        complete(
                            &mut ring,
                            key,
                            -Errno::CANCELED.raw_os_error(),
                            &mut results,
                        );
                    }
                    assert_eq!(results.0[1], (next, Err(OperationError::Canceled)));
                }
                assert!(ring.is_idle());
            }
        }
    }
}
