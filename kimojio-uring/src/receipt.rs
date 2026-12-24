// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Single-shot operations on independently owned descriptors and initialized
//! buffers. The completion returns the original buffer even on failure.
//!
//! Unlike [`crate::op::read_append`], [`read`] overwrites initialized bytes. A short
//! read leaves the rest of the buffer intact. Requests retain a clone of the
//! [`SharedFd`] without duplicating the underlying descriptor. [`open`],
//! [`socket`] and [`accept`] return close-on-exec descriptors.
//!
//! See the [first read example](crate#read-with-a-receipt).

#[expect(unsafe_code, reason = "kernel access contracts for owned buffers")]
mod buffer;
mod kind;
pub use crate::fixed::Registration;
mod slot;
pub use kind::Kind;
pub use slot::{Output, Receipt, Request, TransferTicket};
use slot::{Publish, Slot};
#[expect(unsafe_code, reason = "recvmsg address and descriptor adoption")]
mod messages;
mod vectors;
use crate::OperationError;
use crate::{
    InvalidRequest, Mapping, MemoryAdvice, Operation, RingState, SubmitError, descriptor, op,
};
pub use buffer::{IoBuf, IoBufMut, Slice};
pub use messages::{RecvMessage, SendMessage};
use rustix::fs::{Advice, AtFlags, FallocateFlags, Mode, OFlags, Statx};
use rustix::io::Errno;
use rustix::io_uring::{IoringOp, Timespec, io_uring_ptr, io_uring_sqe};
use rustix::io_uring::{MsgHdr, iovec};
use rustix::net::{
    AddressFamily, Protocol, RecvFlags, SendFlags, Shutdown, SocketAddrAny, SocketType,
};
use std::cell::Cell;
use std::ffi::CStr;
use std::os::fd::{AsRawFd, IntoRawFd, OwnedFd, RawFd};
use std::rc::Rc;
use std::time::Duration;
pub use vectors::{IoBufs, IoBufsMut, Vectored};

/// A process descriptor shared between the caller and outstanding requests.
pub type SharedFd = Rc<OwnedFd>;

/// The producer owns the descriptor independently of the consumer's receipt.
pub struct Prepared {
    slot: Rc<Slot<dyn Publish>>,
}

impl Drop for Prepared {
    fn drop(&mut self) {
        let entry = &self.slot.entry;
        entry.lease.set(Lease::None);
        entry.command.take();
    }
}

struct Entry {
    sqe: io_uring_sqe,
    fd: RawFd,
    lease: Cell<Lease>,
    registration: Cell<Option<Registration>>,
    command: Cell<Option<Box<[u8; 80]>>>,
}

impl Entry {
    fn new(mut entry: io_uring_sqe, lease: Lease) -> Self {
        let fd = lease.fd();
        if let Some(fd) = fd {
            entry.fd = fd;
        }
        Self {
            sqe: entry,
            fd: fd.unwrap_or(-1),
            lease: Cell::new(lease),
            registration: Cell::new(None),
            command: Cell::new(None),
        }
    }
}

impl Prepared {
    /// Settle the receipt without submitting. Executors use this when a
    /// task is canceled before admission. No notification will follow.
    pub fn refuse(self, error: OperationError) -> OperationError {
        self.slot.result.publish(Err(error));
        error
    }

    /// Operation kind, independent of the descriptor's representation.
    pub fn kind(&self) -> Kind {
        match self.slot.entry.sqe.opcode {
            IoringOp::Read | IoringOp::ReadFixed => Kind::Read,
            IoringOp::Readv => Kind::Read,
            IoringOp::Write | IoringOp::WriteFixed => Kind::Write,
            IoringOp::Writev => Kind::Write,
            IoringOp::Recv => Kind::Recv,
            IoringOp::Recvmsg => Kind::Recv,
            IoringOp::Send | IoringOp::SendZc => Kind::Send,
            IoringOp::Sendmsg => Kind::Send,
            IoringOp::Accept => Kind::Accept,
            IoringOp::Connect => Kind::Connect,
            IoringOp::Close => Kind::Close,
            IoringOp::Fadvise => Kind::FAdvise,
            IoringOp::Fallocate => Kind::FAllocate,
            IoringOp::Fsync => Kind::Fsync,
            IoringOp::Fgetxattr => Kind::GetXattr,
            IoringOp::Linkat => Kind::Link,
            IoringOp::Madvise => Kind::MAdvise,
            IoringOp::Mkdirat => Kind::Mkdir,
            IoringOp::Openat => Kind::Open,
            IoringOp::Renameat => Kind::Rename,
            IoringOp::Shutdown => Kind::Shutdown,
            IoringOp::Statx => Kind::Stat,
            IoringOp::Symlinkat => Kind::Symlink,
            IoringOp::SyncFileRange => Kind::SyncFileRange,
            IoringOp::Unlinkat => Kind::Unlink,
            IoringOp::UringCmd => Kind::UringCmd,
            IoringOp::Socket => Kind::Socket,
            IoringOp::Timeout => Kind::Timeout,
            IoringOp::Nop => Kind::Nop,
            _ => Kind::Unknown,
        }
    }
    /// The target descriptor, or -1 for a descriptor-free operation.
    pub fn fd(&self) -> RawFd {
        self.slot.entry.fd
    }
}

enum Lease {
    None,
    Shared(SharedFd),
    Path {
        _path: crate::fs::HeldPath,
    },
    Paths {
        _paths: Box<[crate::fs::HeldPath; 2]>,
    },
    Close(OwnedFd),
}

impl Lease {
    fn fd(&self) -> Option<RawFd> {
        match self {
            Self::Shared(fd) => Some(fd.as_raw_fd()),
            Self::Close(fd) => Some(fd.as_raw_fd()),
            _ => None,
        }
    }
}

pub(super) struct Pending {
    plan: Prepared,
    pub(super) accepted: i32,
}

pub type Typed<T> = Request<Result<T, OperationError>>;
pub type Transfer<B, T = usize> = Request<(B, Result<T, OperationError>)>;

struct Success {
    raw: crate::CommandResult,
}

impl Success {
    fn count(self) -> usize {
        self.raw.result as usize
    }
}

fn unit(entry: Entry) -> Typed<()> {
    Request::build((), |_| Ok(entry), |(), result| result.map(drop))
}

#[expect(unsafe_code)]
fn descriptor_result(entry: Entry) -> Typed<SharedFd> {
    assert!(matches!(
        entry.sqe.opcode,
        IoringOp::Openat | IoringOp::Accept | IoringOp::Socket
    ));
    Request::build(
        (),
        |_| Ok(entry),
        |(), result| {
            // SAFETY: The open, accept and socket builders request process
            // descriptors, never fixed slots. Publication consumes this input
            // once, even if the receipt was abandoned. Refusals are errors.
            result
                .and_then(|success| unsafe {
                    crate::Outcome::untimed(success.raw.result).owned_fd()
                })
                .map(Rc::new)
        },
    )
}

/// A notification that the corresponding receipt is ready. Keep this alive
/// until user destructors may run if the consumer abandoned the receipt.
pub struct Completion {
    plan: Prepared,
}

impl Completion {
    /// Read the error for tracing before the consumer takes its output.
    pub fn error(&self) -> Option<OperationError> {
        self.plan.slot.result.error()
    }
}

impl Pending {
    /// Teardown withdrew the request or saw cancellation without its timer
    /// cause. No device result or descriptor transfer remains to process.
    pub(super) fn cancel_without_result(self) {
        self.plan.slot.result.publish(Err(OperationError::Canceled));
    }

    pub(super) fn release(self) -> Completion {
        let accepted = self.accepted;
        self.complete(crate::Outcome::untimed(accepted), 0, [0; 2])
    }

    // Share publication across handler specializations of the dispatch loop.
    #[inline(never)]
    pub(super) fn complete(
        self,
        outcome: crate::Outcome,
        flags: u32,
        extra: [u64; 2],
    ) -> Completion {
        let res = outcome.res;
        let entry = &self.plan.slot.entry;
        let opcode = entry.sqe.opcode;
        if opcode == IoringOp::Close && res != -Errno::CANCELED.raw_os_error() {
            // A flush error can follow fd removal. Retrying could close a
            // reused number, so accept a leak if Linux rejected the close.
            let Lease::Close(fd) = entry.lease.replace(Lease::None) else {
                unreachable!()
            };
            let _ = fd.into_raw_fd();
        }
        let result = if res < 0
            && opcode != IoringOp::UringCmd
            && !(opcode == IoringOp::Timeout && res == -Errno::TIME.raw_os_error())
        {
            Err(outcome.error())
        } else {
            Ok(Success {
                raw: crate::CommandResult {
                    result: res,
                    flags,
                    extra,
                },
            })
        };
        self.plan.slot.result.publish(result);
        Completion { plan: self.plan }
    }
}

impl<S: std::borrow::BorrowMut<RingState>> crate::Ring<S> {
    /// Stage a request without entering Linux. The receipt always returns
    /// the output, including the original buffer on local failure. A full
    /// queue returns `Rejected(SubmitError::Full)`. Drive the ring before retrying.
    ///
    /// Zero-copy sends report acceptance to [`crate::Handler::sent`] before
    /// returning the buffer through [`crate::Handler::receipt_ready`].
    pub fn submit_receipt<T: Output + 'static>(
        &mut self,
        request: Request<T>,
    ) -> (Result<crate::Id, OperationError>, Receipt<T>) {
        let (plan, receipt) = request.split();
        let id = plan.and_then(|plan| {
            self.submit(op::Request(plan))
                .map_err(|(error, request)| request.0.refuse(OperationError::from(error)))
        });
        (id, receipt)
    }
}

/// Executor admission flushes older work if necessary. Refusal settles the
/// receipt immediately and produces no callback.
///
/// Keep the receipt with the task. After [`admit`](executor::admit) succeeds,
/// store the task in [`executor::Contexts`] under the returned ID. Admission
/// never dispatches callbacks. Take the task in [`crate::Handler::receipt_ready`]
/// and schedule it to consume the result outside dispatch.
pub mod executor {
    use super::*;
    use crate::{AdmissionError, Id};

    /// Typed state for one ring's outstanding operations. Storage grows with
    /// the highest slot index used and is reused across generations.
    /// Dropping the table drops its contexts, not the ring's I/O resources.
    pub struct Contexts<C> {
        slots: Vec<Option<(Id, C)>>,
    }

    impl<C> Default for Contexts<C> {
        fn default() -> Self {
            Self { slots: Vec::new() }
        }
    }

    impl<C> Contexts<C> {
        /// Record a successful admission before driving the ring.
        ///
        /// # Panics
        /// If the slot is occupied. Take its old context before submitting
        /// more work from a terminal callback, which can reuse the slot.
        pub fn insert(&mut self, id: Id, context: C) {
            if id.index() >= self.slots.len() {
                self.slots.resize_with(id.index() + 1, || None);
            }
            let slot = &mut self.slots[id.index()];
            assert!(slot.is_none(), "operation still has a context");
            *slot = Some((id, context));
        }

        /// Remove the context once. Stale and foreign IDs leave it untouched.
        pub fn take(&mut self, id: Id) -> Option<C> {
            self.slots
                .get_mut(id.index())?
                .take_if(|(key, _)| *key == id)
                .map(|(_, context)| context)
        }
    }

    #[test]
    fn failed_flush_returns_the_unsubmitted_buffer_and_kernel_cause() {
        let mut ring = crate::Ring::builder()
            .entries(1)
            .build_queue(crate::Queue::disabled(1).unwrap())
            .unwrap();
        ring.nop().unwrap();
        let fd = Rc::new(std::fs::File::open("/dev/zero").unwrap().into());
        let (plan, mut receipt) = read(&fd, [42; 4], None).split();
        let error = admit(&mut ring, plan.unwrap(), None).unwrap_err();
        assert!(matches!(
            error,
            AdmissionError::Flush(crate::FlushError::Os(_))
        ));
        assert_eq!(receipt.try_take(), Some(([42; 4], Err(error.into()))));
        assert_eq!(ring.pending(), 1);
    }

    /// Reject an already expired deadline before staging. In contrast,
    /// [`op::Request::deadline`] asks Linux to race the operation and timer.
    pub fn admit(
        ring: &mut crate::Ring,
        plan: Prepared,
        limit: Option<op::Limit>,
    ) -> Result<crate::Id, AdmissionError> {
        if let Some(op::Limit::Absolute(deadline)) = limit
            && deadline <= std::time::Instant::now()
        {
            plan.refuse(SubmitError::DeadlineElapsed.into());
            return Err(SubmitError::DeadlineElapsed.into());
        }
        ring.submit_flushing(op::Request(plan), limit)
            .map_err(|(error, request)| {
                request.0.refuse(error.into());
                error
            })
    }

    /// Admit a pair built with [`op::Request::link`] or [`op::Request::hard_link`].
    /// Timed requests cannot be linked.
    pub fn admit_pair(
        ring: &mut crate::Ring,
        chain: op::Request<op::Link<Prepared, Prepared>>,
    ) -> Result<(crate::Id, crate::Id), AdmissionError> {
        let (error, chain) = match ring.submit_batch(chain) {
            Ok(ids) => return Ok(ids),
            Err(failure) => failure,
        };
        let (first, second) = chain.split();
        first.0.refuse(error.into());
        second.0.refuse(error.into());
        Err(error)
    }
}

impl std::fmt::Debug for Prepared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Prepared")
            .field("fd", &self.fd())
            .finish_non_exhaustive()
    }
}

impl Prepared {
    /// Turn this plan into a request for linking, timing or direct submission.
    pub fn into_request(self) -> op::Request<Self> {
        op::Request(self)
    }
}

impl op::Single for Prepared {
    fn linkable(&self) -> bool {
        !matches!(
            self.slot.entry.sqe.opcode,
            IoringOp::Close | IoringOp::UringCmd | IoringOp::SendZc
        )
    }

    fn file(&self) -> Option<crate::File> {
        None
    }

    #[inline(always)]
    fn prepare_sqe(
        &mut self,
        state: &RingState,
        entry: &mut io_uring_sqe,
    ) -> Result<(), SubmitError> {
        let prepared = &self.slot.entry;
        *entry = prepared.sqe;
        let index = match prepared.registration.get() {
            Some(r) if r.ring != state.identity => {
                return Err(SubmitError::Invalid(InvalidRequest::ForeignBuffer));
            }
            Some(r) => Some(r.index),
            None => None,
        };
        if entry.opcode == IoringOp::SendZc {
            state.configure_send(
                entry,
                crate::SendMode::ZeroCopy,
                crate::ReadinessHint::TryFirst,
                index,
            );
        } else {
            op::fixed_buffer(entry, index);
        }
        Ok(())
    }

    #[inline(always)]
    fn into_operation(
        self,
        submission: &mut crate::raw::Submission,
        _: &mut crate::Resources,
    ) -> Operation {
        let entry = &self.slot.entry;
        if let Some(command) = entry.command.take() {
            submission.write_command(*command);
        }
        let pending = Pending {
            plan: self,
            accepted: 0,
        };
        if submission.entry.opcode == IoringOp::SendZc {
            Operation::Send(crate::SendStage::Sending, crate::Payload::Owned(pending))
        } else {
            Operation::Owned(pending)
        }
    }
}

fn retained(fd: &SharedFd, entry: io_uring_sqe) -> Typed<()> {
    unit(Entry::new(entry, Lease::Shared(fd.clone())))
}

impl<B: 'static, T: 'static> Request<(B, Result<T, OperationError>)> {
    pub fn failed(buffer: B, error: OperationError) -> Self {
        Self::build(
            buffer,
            |_| Err(error),
            |buffer, result| (buffer, Err(result.err().unwrap())),
        )
    }
}

impl<B: 'static> TransferTicket<B> {
    fn transfer(
        &mut self,
        fd: &SharedFd,
        buffer: B,
        opcode: IoringOp,
        prepare: impl FnOnce(&mut B, &mut io_uring_sqe) -> Result<(), InvalidRequest>,
    ) -> Transfer<B> {
        self.prepare(buffer, |buffer| {
            let mut entry = op::entry(opcode);
            prepare(buffer, &mut entry)?;
            Ok(Entry::new(entry, Lease::Shared(fd.clone())))
        })
    }
}

impl<T> Request<T> {
    fn registered(self, registration: Option<Registration>) -> Self {
        if let (Ok(plan), Some(registration)) = (&self.plan, registration) {
            plan.slot.entry.registration.set(Some(registration));
        }
        self
    }
}

fn bytes<T>(sqe: &mut io_uring_sqe, ptr: *mut T, len: usize) -> Result<(), InvalidRequest> {
    op::payload(
        sqe,
        ptr,
        len.try_into().map_err(|_| InvalidRequest::LengthOverflow)?,
    );
    Ok(())
}

/// Overwrite initialized bytes. `Vec::with_capacity(n)` has length zero;
/// use `vec![0; n]` to request up to `n` bytes.
pub fn read<B: IoBufMut>(fd: &SharedFd, buffer: B, offset: Option<u64>) -> Transfer<B> {
    TransferTicket::new().read(fd, buffer, offset)
}

/// Read an extended attribute into initialized storage. Empty output queries its size.
pub fn fgetxattr<B: IoBufMut>(
    fd: &SharedFd,
    name: &CStr,
    output: B,
) -> Transfer<(std::ffi::CString, B)> {
    TransferTicket::new().transfer(
        fd,
        (name.to_owned(), output),
        IoringOp::Fgetxattr,
        |(name, output), sqe| {
            sqe.addr_or_splice_off_in.addr = io_uring_ptr::new(name.as_ptr().cast_mut().cast());
            let bytes = output.as_bytes_mut();
            op::xattr_output(
                sqe,
                bytes.as_mut_ptr(),
                bytes
                    .len()
                    .try_into()
                    .map_err(|_| InvalidRequest::LengthOverflow)?,
            );
            Ok(())
        },
    )
}

pub fn write<B: IoBuf>(fd: &SharedFd, buffer: B, offset: Option<u64>) -> Transfer<B> {
    TransferTicket::new().write(fd, buffer, offset)
}

pub fn send<B: IoBuf>(fd: &SharedFd, buffer: B, flags: SendFlags) -> Transfer<B> {
    TransferTicket::new().send(fd, buffer, flags)
}

/// Report acceptance to [`crate::Handler::sent`] and return storage in the receipt
/// only after release. Never link this operation or retry a short send implicitly.
pub fn send_zc<B: IoBuf>(fd: &SharedFd, buffer: B, flags: SendFlags) -> Transfer<B> {
    TransferTicket::new().send_zc(fd, buffer, flags)
}

/// Overwrite initialized bytes without changing the buffer length.
/// A zero-length destination cannot distinguish an empty result from stream EOF.
pub fn recv<B: IoBufMut>(fd: &SharedFd, buffer: B, flags: RecvFlags) -> Transfer<B> {
    TransferTicket::new().recv(fd, buffer, flags)
}

impl<B: IoBuf> TransferTicket<B> {
    #[inline(always)]
    pub fn write(&mut self, fd: &SharedFd, buffer: B, offset: Option<u64>) -> Transfer<B> {
        let registration = buffer.registration();
        self.transfer(fd, buffer, IoringOp::Write, |b, sqe| {
            let b = b.as_bytes();
            op::position(sqe, offset)?;
            bytes(sqe, b.as_ptr().cast_mut(), b.len())
        })
        .registered(registration)
    }

    pub fn send(&mut self, fd: &SharedFd, buffer: B, flags: SendFlags) -> Transfer<B> {
        self.send_bytes(fd, buffer, flags, IoringOp::Send)
    }

    pub fn send_zc(&mut self, fd: &SharedFd, buffer: B, flags: SendFlags) -> Transfer<B> {
        let registration = buffer.registration();
        self.send_bytes(fd, buffer, flags, IoringOp::SendZc)
            .registered(registration)
    }

    fn send_bytes(
        &mut self,
        fd: &SharedFd,
        buffer: B,
        flags: SendFlags,
        opcode: IoringOp,
    ) -> Transfer<B> {
        self.transfer(fd, buffer, opcode, |b, sqe| {
            if flags.bits() & libc::MSG_ZEROCOPY as u32 != 0 {
                return Err(InvalidRequest::UnsupportedFlags);
            }
            let b = b.as_bytes();
            sqe.op_flags.send_flags = flags;
            bytes(sqe, b.as_ptr().cast_mut(), b.len())
        })
    }
}

impl<B: IoBufMut> TransferTicket<B> {
    #[inline(always)]
    pub fn read(&mut self, fd: &SharedFd, buffer: B, offset: Option<u64>) -> Transfer<B> {
        let registration = buffer.registration();
        self.transfer(fd, buffer, IoringOp::Read, |b, sqe| {
            let b = b.as_bytes_mut();
            op::position(sqe, offset)?;
            bytes(sqe, b.as_mut_ptr(), b.len())
        })
        .registered(registration)
    }

    pub fn recv(&mut self, fd: &SharedFd, buffer: B, flags: RecvFlags) -> Transfer<B> {
        self.transfer(fd, buffer, IoringOp::Recv, |b, sqe| {
            let b = b.as_bytes_mut();
            sqe.op_flags.recv_flags = flags;
            bytes(sqe, b.as_mut_ptr(), b.len())
        })
    }
}

/// Scatter into initialized buffers in stable storage.
pub fn readv<B: IoBufsMut>(fd: &SharedFd, buffers: B, offset: Option<u64>) -> Transfer<B> {
    vectors(
        fd,
        Vectored::new(buffers),
        offset,
        Vectored::for_read,
        IoringOp::Readv,
        |v, result| (v.buffers, result.map(Success::count)),
    )
}
/// Gather from initialized buffers in stable storage.
pub fn writev<B: IoBufs>(fd: &SharedFd, buffers: B, offset: Option<u64>) -> Transfer<B> {
    vectors(
        fd,
        Vectored::new(buffers),
        offset,
        Vectored::for_write,
        IoringOp::Writev,
        |v, result| (v.buffers, result.map(Success::count)),
    )
}

impl<B: IoBufs> Vectored<B> {
    /// Keep the descriptor allocation with the collection across operations.
    pub fn write(self, fd: &SharedFd, offset: Option<u64>) -> Transfer<Self> {
        vectors(
            fd,
            self,
            offset,
            Self::for_write,
            IoringOp::Writev,
            |v, result| (v, result.map(Success::count)),
        )
    }
}

impl<B: IoBufsMut> Vectored<B> {
    pub fn read(self, fd: &SharedFd, offset: Option<u64>) -> Transfer<Self> {
        vectors(
            fd,
            self,
            offset,
            Self::for_read,
            IoringOp::Readv,
            |v, result| (v, result.map(Success::count)),
        )
    }
}

fn vectors<B: 'static, T: Output + 'static>(
    fd: &SharedFd,
    buffer: Vectored<B>,
    offset: Option<u64>,
    prepare: impl FnOnce(&mut Vectored<B>) -> Result<&mut [iovec], InvalidRequest>,
    opcode: IoringOp,
    finish: fn(Vectored<B>, Result<Success, OperationError>) -> T,
) -> Request<T> {
    Request::build(
        buffer,
        |b| {
            let mut sqe = op::entry(opcode);
            op::position(&mut sqe, offset)?;
            let vectors = prepare(b)?;
            bytes(&mut sqe, vectors.as_mut_ptr(), vectors.len())?;
            Ok(Entry::new(sqe, Lease::Shared(fd.clone())))
        },
        finish,
    )
}

/// Send a vectored message with optional descriptor transfer.
pub fn sendmsg<B: IoBufs>(
    fd: &SharedFd,
    message: SendMessage<B>,
    flags: SendFlags,
) -> Transfer<SendMessage<B>> {
    TransferTicket::new().transfer(fd, message, IoringOp::Sendmsg, |b, sqe| {
        let allowed = SendFlags::DONTWAIT
            | SendFlags::NOSIGNAL
            | SendFlags::MORE
            | SendFlags::EOR
            | SendFlags::DONTROUTE
            | SendFlags::CONFIRM
            | SendFlags::OOB;
        if !allowed.contains(flags) {
            return Err(InvalidRequest::UnsupportedFlags);
        }
        sqe.op_flags.send_flags = flags;
        op::payload(sqe, std::ptr::from_ref(b.prepare()?).cast_mut(), 1);
        Ok(())
    })
}

/// Recv a vectored message with optional descriptor transfer.
pub fn recvmsg<B: IoBufsMut>(
    fd: &SharedFd,
    mut message: RecvMessage<B>,
    flags: RecvFlags,
) -> Transfer<RecvMessage<B>> {
    message.reset();
    TransferTicket::new().transfer(fd, message, IoringOp::Recvmsg, |b, sqe| {
        let allowed =
            RecvFlags::DONTWAIT | RecvFlags::PEEK | RecvFlags::TRUNC | RecvFlags::CMSG_CLOEXEC;
        if !allowed.contains(flags) {
            return Err(InvalidRequest::UnsupportedFlags);
        }
        sqe.op_flags.recv_flags = flags | RecvFlags::CMSG_CLOEXEC;
        op::payload(sqe, b.prepare()?, 1);
        Ok(())
    })
}

pub fn nop() -> Typed<()> {
    unit(Entry::new(op::entry(IoringOp::Nop), Lease::None))
}

fn path(op::Request(request): op::Request<op::OnePath>) -> Entry {
    let mut entry = request.entry(libc::AT_FDCWD);
    let path = request.path.bind(&mut entry);
    Entry::new(entry, Lease::Path { _path: path })
}

fn paths(op::Request(request): op::Request<op::TwoPaths>) -> Entry {
    let mut entry = request.entry(libc::AT_FDCWD, libc::AT_FDCWD);
    let paths = request.bind(&mut entry);
    Entry::new(entry, Lease::Paths { _paths: paths })
}

pub fn open(name: &CStr, flags: OFlags, mode: Mode) -> Typed<SharedFd> {
    descriptor_result(path(op::open(name.to_owned(), flags, mode)))
}
pub fn mkdir(name: &CStr, mode: Mode) -> Typed<()> {
    unit(path(op::mkdir(name.to_owned(), mode)))
}
pub fn unlink(name: &CStr) -> Typed<()> {
    unit(path(op::unlink(name.to_owned())))
}
pub fn rmdir(name: &CStr) -> Typed<()> {
    unit(path(op::rmdir(name.to_owned())))
}
pub fn link(a: &CStr, b: &CStr) -> Typed<()> {
    unit(paths(op::link(a.to_owned(), b.to_owned())))
}
pub fn symlink(a: &CStr, b: &CStr) -> Typed<()> {
    unit(paths(op::symlink(a.to_owned(), b.to_owned())))
}
pub fn rename(a: &CStr, b: &CStr) -> Typed<()> {
    unit(paths(op::rename(a.to_owned(), b.to_owned())))
}

pub fn stat(name: &CStr) -> Typed<Statx> {
    stat_at(None, name)
}
pub fn fstat(fd: &SharedFd) -> Typed<Statx> {
    stat_at(Some(fd.clone()), c"")
}

#[expect(unsafe_code)]
fn stat_at(fd: Option<SharedFd>, name: &CStr) -> Typed<Statx> {
    let stat = std::mem::MaybeUninit::<Statx>::zeroed();
    Request::build(
        (name.to_owned(), stat),
        |(path, stat)| {
            let flags = if fd.is_some() {
                AtFlags::EMPTY_PATH
            } else {
                AtFlags::empty()
            };
            let mut entry =
                crate::fs::stat_entry(libc::AT_FDCWD, flags, rustix::fs::StatxFlags::empty());
            entry.addr_or_splice_off_in.addr = io_uring_ptr::new(path.as_ptr().cast_mut().cast());
            entry.off_or_addr2.addr2 = io_uring_ptr::new(stat.as_mut_ptr().cast());
            Ok(Entry::new(entry, fd.map_or(Lease::None, Lease::Shared)))
        },
        |(_, stat), result| {
            // SAFETY: Only a successful statx publishes an initialized record.
            result.map(|_| unsafe { stat.assume_init() })
        },
    )
}

pub fn accept(fd: &SharedFd) -> Typed<SharedFd> {
    descriptor_result(Entry::new(
        descriptor::accept_entry(),
        Lease::Shared(fd.clone()),
    ))
}
pub fn fsync(fd: &SharedFd) -> Typed<()> {
    retained(fd, op::entry(IoringOp::Fsync))
}
/// Consume one reference. If other references remain, reject with [`SubmitError::SharedDescriptor`]
/// without submitting a close or invalidating their descriptor.
///
/// Drop io_uring descriptors such as [`crate::Ring::wake_destination`] normally
/// instead. Linux rejects `IORING_OP_CLOSE` on these descriptors with `EBADF`,
/// leaving them open. This function does not retry, so the descriptor leaks.
pub fn close(fd: SharedFd) -> Typed<()> {
    let Ok(fd) = Rc::try_unwrap(fd) else {
        return Typed::failed(OperationError::Rejected(SubmitError::SharedDescriptor));
    };
    unit(Entry::new(op::entry(IoringOp::Close), Lease::Close(fd)))
}

pub fn socket(
    domain: AddressFamily,
    kind: SocketType,
    protocol: Option<Protocol>,
) -> Typed<SharedFd> {
    descriptor_result(Entry::new(
        descriptor::socket_entry(domain, kind, protocol),
        Lease::None,
    ))
}

pub fn connect(fd: &SharedFd, address: impl Into<SocketAddrAny>) -> Typed<()> {
    Request::build(
        address.into(),
        |addr| {
            let mut sqe = op::entry(IoringOp::Connect);
            descriptor::connect_address(&mut sqe, addr);
            Ok(Entry::new(sqe, Lease::Shared(fd.clone())))
        },
        |_, result| result.map(drop),
    )
}

pub fn shutdown(fd: &SharedFd, how: Shutdown) -> Typed<()> {
    retained(fd, descriptor::shutdown_entry(how))
}

pub fn fadvise(fd: &SharedFd, offset: u64, len: u32, advice: Advice) -> Typed<()> {
    retained(fd, descriptor::advise(offset, len, advice))
}

pub fn fallocate(fd: &SharedFd, mode: FallocateFlags, offset: u64, len: u64) -> Typed<()> {
    retained(fd, descriptor::allocation(mode.bits(), offset, len))
}

/// Select writeback and wait phases with Linux `SYNC_FILE_RANGE_*` flags.
/// This does not guarantee durability. Use [`fsync`] for that.
pub fn sync_file_range(fd: &SharedFd, offset: u64, len: u32, flags: u32) -> Typed<()> {
    retained(fd, descriptor::sync_range(offset, len, flags))
}

// SAFETY: The mapping exclusively owns initialized pages until drop.
#[expect(unsafe_code)]
unsafe impl IoBuf for Mapping {
    fn as_bytes(&self) -> &[u8] {
        self.as_ref()
    }
}
// SAFETY: This private mapping has no other owner. Partial writes change only
// initialized bytes and cannot alter the mapping's address or extent.
#[expect(unsafe_code)]
unsafe impl IoBufMut for Mapping {
    fn as_bytes_mut(&mut self) -> &mut [u8] {
        self.as_mut()
    }
}

/// Only permit access hints that preserve the mapping and its contents.
pub fn madvise(mapping: Mapping, advice: MemoryAdvice) -> Transfer<Mapping, ()> {
    Request::build(
        mapping,
        |mapping| {
            let entry = mapping.advice_entry(advice)?;
            Ok(Entry::new(entry, Lease::None))
        },
        |mapping, result| (mapping, result.map(drop)),
    )
}

/// Normal expiry succeeds. Cancellation and other failures remain errors.
pub fn sleep(duration: Duration) -> Result<Typed<()>, InvalidRequest> {
    let time = Timespec::try_from(duration).map_err(|_| InvalidRequest::TimeoutTooLong)?;
    Ok(Request::build(
        time,
        |time| {
            let mut entry = op::entry(IoringOp::Timeout);
            op::payload(&mut entry, time, 1);
            Ok(Entry::new(entry, Lease::None))
        },
        |_, result| result.map(drop),
    ))
}

/// A device command that owns its target and kernel-visible storage.
///
/// # Safety
/// On success, `prepare` must describe a single-shot command for the
/// returned descriptor. Each embedded pointer must authorize the device's
/// full access (length, alignment and direction) while the owner stays in
/// place, even if forgotten. Exclude conflicting access through other handles.
/// Partial writes and errors must leave the owner valid to move and drop.
/// The terminal CQE must end all device access without requiring the caller
/// to observe the result. Preparation alone must not start device access:
/// a refused request can return the owner without submitting the command.
#[expect(unsafe_code)]
pub unsafe trait UringCommand: 'static {
    fn prepare(&mut self) -> Result<(SharedFd, u32, [u8; 80]), OperationError>;
}

pub fn command<C: UringCommand>(command: C) -> Transfer<C, crate::CommandResult> {
    Request::build(
        command,
        |command| {
            let (fd, opcode, bytes) = command.prepare()?;
            let mut entry = Entry::new(op::entry(IoringOp::UringCmd), Lease::Shared(fd));
            entry.sqe.off_or_addr2.cmd_op.cmd_op = opcode;
            entry.command.set(Some(Box::new(bytes)));
            Ok(entry)
        },
        |command, result| (command, result.map(|success| success.raw)),
    )
}

#[cfg(test)]
#[expect(
    unsafe_code,
    reason = "simulate kernel access through prepared SQE pointers"
)]
mod uring_aliasing {
    use super::*;
    use std::os::fd::AsFd;

    fn pending(plan: Prepared) -> Pending {
        Pending { plan, accepted: 0 }
    }

    #[test]
    fn inline_read_survives_receipt_checks_and_ticket_reuse() {
        let fd = Rc::new(std::io::stdin().as_fd().try_clone_to_owned().unwrap());
        let mut ticket = TransferTicket::new();
        for byte in [1, 2] {
            let (plan, mut receipt) = ticket.read(&fd, [0; 4], None).split();
            let request = pending(plan.unwrap());
            assert!(receipt.try_take().is_none());
            let (_, mut busy) = ticket.read(&fd, [3; 4], None).split();
            assert_eq!(
                busy.try_take(),
                Some((
                    [3; 4],
                    Err(OperationError::Rejected(SubmitError::TicketBusy))
                ))
            );
            // SAFETY: This READ targets the four inline bytes in request.
            // No kernel runs here. Write only the prefix we report below.
            unsafe {
                let addr = request.plan.slot.entry.sqe.addr_or_splice_off_in.addr.ptr;
                addr.cast::<u8>().write_bytes(byte, 2);
            }
            let done = request.complete(crate::Outcome::untimed(2), 0, [0; 2]);
            assert_eq!(receipt.try_take(), Some(([byte, byte, 0, 0], Ok(2))));
            drop(done);
        }
    }

    #[test]
    fn recvmsg_keeps_inline_vectors_live_without_a_receipt() {
        let fd = Rc::new(std::io::stdin().as_fd().try_clone_to_owned().unwrap());
        let message = RecvMessage::new([[0u8; 2]; 2]);
        let (plan, receipt) = recvmsg(&fd, message, RecvFlags::empty()).split();
        drop(receipt);
        let request = pending(plan.unwrap());
        // SAFETY: This unsubmitted RECVMSG owns its header, two iovecs and
        // both two-byte destinations until complete consumes the request.
        unsafe {
            let addr = request.plan.slot.entry.sqe.addr_or_splice_off_in.addr.ptr;
            let header = &mut *addr.cast::<MsgHdr>();
            assert_eq!(header.msg_iovlen, 2);
            for i in 0..2 {
                let vector = &*header.msg_iov.add(i);
                assert_eq!(vector.iov_len, 2);
                vector.iov_base.cast::<u8>().write_bytes(42, 2);
            }
            header.msg_controllen = 0;
        }
        drop(request.complete(crate::Outcome::untimed(4), 0, [0; 2]));
    }
}
