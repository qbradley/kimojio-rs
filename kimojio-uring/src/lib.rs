// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![deny(unsafe_code)]
#![recursion_limit = "512"]
#![doc = include_str!("../README.md")]

//! # Ring and resource ownership
//!
//! Queue requests on one thread, then call [`Ring::poll`], [`Ring::wait`] or
//! [`Ring::wait_until`] to submit them and run callbacks on that thread.
//! Safe operations never borrow application memory. Dropping the ring suppresses
//! further callbacks.
//! Each [`Handler`] method receives a [`Submitter`]. It can stage operations
//! on this ring, but only the outer loop can submit them to Linux and drive
//! completions. Call [`Ring::submitter`] to use the same helper in both places.
//! For orderly shutdown, cancel pending accepts and receives and drive until idle.
//! A forced drop can retain memory if the kernel has not confirmed release.
//!
//! [`Ring::attach`] takes ownership of an ordinary descriptor. [`Ring::register`]
//! installs an independent kernel reference instead. Both return the same
//! copyable [`File`]. Call [`Ring::close`] to retire it before ring teardown.
//!
//! [`Ring::fixed_pool`] registers payload memory separately from descriptors
//! and receive groups. Acquire a [`BufferMut`] for [`Ring::read_append_buffer`] or
//! [`Ring::recv_append_buffer`], then [`freeze`](BufferMut::freeze) it for writing
//! or sending. Scalar file I/O, zero-copy sends and [`Command::read`] and
//! [`Command::write`] use the registered index. Other requests use ordinary
//! pointers into the same leased range.
//!
//! [`Ring::uring_cmd`] is unsafe. The ring owns the resources, but only the
//! caller knows the device's pointer layout and completion protocol. A
//! command status never advances a destination's initialized length.
//!
//! For positive `SO_LINGER`, the ring submits async closes on a private
//! 64-slot ring allocated on demand. The issuer does not wait for the peer.
//! If setup or registration fails, `close` reports the error. Forced drop
//! falls back to ordinary close in that case and can block.
//!
//! # File and descriptor lifetimes
//!
//! A request can depend on no files (`nop`), one file (`poll_fd`), or two
//! files (`splice`). Closing either endpoint of a two-file request asks
//! Linux to cancel it. The request still has one ID and one terminal result.
//! Wait for that result before deciding whether to retry. A successful
//! operation can race cancellation.
//!
//! [`Handler::opened`] receives an owned process descriptor. Attach it to
//! the ring for further operations, register it, or drop it. Use ordinary
//! descriptors for synchronous socket setup before promoting a hot socket.
//!
//! # Choose how to receive results
//!
//! Use [`Ring`] methods for callbacks. Compose callback operations with
//! [`op`] to link them or add a timeout. Reads and single receives append
//! into spare capacity, so start with `Vec::with_capacity(n)`.
//!
//! Use [`Ring::submit_receipt`] with [`receipt`] for a typed result.
//! Reads and receives overwrite initialized bytes, so start with `vec![0; n]`
//! and use the returned byte count. Drive the ring with `&mut ()` if you
//! need no callbacks. Executors can attach wakeup state via [`executor`].
//!
//! # Receive from a registered TCP socket
//!
//! This example hands a connected socket to the ring and processes the first
//! batch of available completions. The 16 file slots hold references to sockets.
//! The 32 receive buffers hold incoming bytes. You can size them independently.
//!
//! One [`Ring::recv_multishot`] request can produce many [`Handler::received`] callbacks.
//! The first [`Ring::wait`] can return while the request is still active.
//! Closing the file asks the kernel to cancel that request. The final loop
//! delivers any data that raced with cancellation and the terminal callback.
//!
//! ```no_run
//! use kimojio_uring::{Handler, ReceiveMode, Ring};
//! use std::net::TcpStream;
//! use std::os::fd::AsFd;
//!
//! fn receive(socket: TcpStream, handler: &mut impl Handler)
//!     -> Result<(), Box<dyn std::error::Error>>
//! {
//!     let mut ring = Ring::builder().entries(64).registered_files(16).build()?;
//!     let group = ring.provide(32, 8192, ReceiveMode::Whole)?;
//!     let file = ring.register(socket.as_fd())?;
//!     drop(socket); // The ring now has its own reference.
//!     ring.recv_multishot(file, group)?;
//!     ring.wait(handler)?;
//!     ring.close(file)?;
//!     while !ring.is_idle() {
//!         ring.wait(handler)?;
//!     }
//!     Ok(())
//! }
//! ```
//!
//! For ordered TCP writes, wait for [`Handler::sent`], not [`Handler::released`],
//! before sending the next range. Retry any short suffix first. Independent
//! requests on the same socket have no ordering guarantee.
//!
//! # Completion and release
//!
//! | Request | Progress | Terminal event |
//! | --- | --- | --- |
//! | Single read | None | The read callback returns the buffer. |
//! | Linked chain | Each member has its own ID. | Each member completes once, including a canceled suffix. |
//! | Timed request | A canceled primary may wait for its timer's cause. | Only the primary produces a user result. |
//! | Multishot receive | Zero or more batches | [`Handler::ended`] reports the reason. |
//! | Scalar send | `sent` reports acceptance or failure. | `released` returns storage, possibly in the same turn. |
//! | Receipt | A zero-copy send can report `sent` first. | The result is published before `receipt_ready`. |
//!
//! Keep the full [`Id`] until the terminal event. A callback can submit
//! another request that reuses a retired slot.
//!
//! # Errors
//!
//! [`RingError`] describes failures to configure or drive the ring.
//! [`Ring::enter`] skips dispatch and returns only [`EnterError`].
//! [`Ring::submit_batch`] can flush older work and returns [`AdmissionError`].
//! [`SubmitError`] means a request was not queued. Drive the ring and retry
//! on [`SubmitError::Full`]. On [`SubmitError::Invalid`], fix the request.
//!
//! Callbacks and receipts report [`OperationError`]. A receipt also reports
//! [`OperationError::Rejected`] for a local refusal or [`OperationError::Flush`]
//! if an executor could not flush earlier work. Neither submitted this request.
//! [`OperationError::WouldBlock`] means wait for descriptor readiness instead.
//! Other OS errors retain their original [`Errno`] in [`OperationError::Os`].

mod command;
#[expect(unsafe_code, reason = "anonymous mappings and readv initialization")]
mod data;
mod descriptor;
mod error;
pub use error::{AdmissionError, EnterError, FlushError, OperationError};
#[expect(unsafe_code, reason = "fixed file registration and retirement")]
mod files;
#[expect(
    unsafe_code,
    reason = "registered buffer leases and initialized lengths"
)]
mod fixed;
mod fs;
mod gather;
#[expect(unsafe_code, reason = "recvmsg output and installed descriptors")]
mod message;
pub mod op;
pub mod receipt;
pub use receipt::executor;
#[expect(unsafe_code, reason = "kernel-shared provided buffer ring")]
mod pool;
#[cfg(feature = "raw")]
#[expect(unsafe_code, reason = "io_uring ABI and shared queue mappings")]
pub mod raw;
#[cfg(not(feature = "raw"))]
#[expect(unsafe_code, reason = "io_uring ABI and shared queue mappings")]
mod raw;
#[expect(unsafe_code, reason = "typed allocation in submission storage")]
mod scratch;
mod wake;
pub use wake::{PeerWake, send_msg_ring};
#[expect(
    unsafe_code,
    reason = "exclusive raw ownership while Linux holds pointers"
)]
mod stable;

pub use command::{
    Command, CommandData, CommandResources, CommandResult, CommandState,
    Pending as PendingCommandResources,
};
pub use data::{Mapping, MemoryAdvice};
pub use files::{CloseError, File};
use files::{Files, Links, NO_OPERATION};
pub use fixed::{BufferMut, FixedChunk, FixedChunkMut, FixedPool};
pub use fs::{Directory, Path};
pub use gather::{Gather, RangeError};
pub use message::Message;
use pool::Pool;
pub use pool::{Batch, Chunk, ReceiveMode};
use raw::Queue;
pub use raw::Wait;
use rustix::event::PollFlags;
use rustix::fd::{BorrowedFd, FromRawFd, OwnedFd};
use rustix::io::Errno;
use rustix::io_uring::{IORING_NOTIF_USAGE_ZC_COPIED, IoringSendFlags};
use rustix::io_uring::{
    IoringAcceptFlags, IoringAsyncCancelFlags, IoringCqeFlags, IoringFeatureFlags, IoringOp,
    IoringRecvFlags, IoringRegisterOp, IoringSqeFlags, io_uring_register, io_uring_sqe,
    io_uring_sync_cancel_reg,
};
use rustix::net::{RecvFlags, SendFlags, Shutdown, SocketAddrAny, SocketFlags};
use std::{cell::Cell, marker::PhantomData, num::NonZeroU64, rc::Rc, time::Instant};

/// Failure to create, configure, or drive a ring.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum RingError {
    #[error(transparent)]
    Enter(#[from] EnterError),
    #[error("kernel call failed: {0}")]
    Kernel(#[from] Errno),
    #[error("invalid shared queue layout")]
    InvalidLayout,
    #[error("the kernel does not support incremental receive buffers")]
    IncrementalUnsupported(#[source] Errno),
    #[error("io_uring requires SINGLE_MMAP, NODROP and SUBMIT_STABLE")]
    MissingRingFeatures,
    #[error("the kernel does not advertise receive bundles")]
    BundlesUnsupported,
    #[error("all receive group IDs are in use")]
    GroupLimit,
    #[error("buffer count must be a power of two up to 32768 and size must be 1..=i32::MAX")]
    InvalidPoolSize,
    #[error("a fixed buffer pool is already registered")]
    FixedPoolExists,
    #[error("fixed pool count and entry size must be nonzero")]
    InvalidFixedPoolSize,
    #[error("buffer pool exceeds the addressable mapping size")]
    PoolTooLarge,
    #[error("mmap returned an unusable null address")]
    NullMapping,
    #[error("mapping size must be nonzero and fit in a Rust slice")]
    InvalidMappingSize,
    #[error("no registered file slots are available")]
    RegisteredFilesFull,
    #[error("file is closed or belongs to another ring")]
    InvalidFile,
    #[error("the kernel did not update the requested file slot")]
    FileUpdateIncomplete,
    #[error("socket setup requires an ordinary descriptor")]
    RequiresOrdinarySocket,
}

/// Local refusal before the request reaches the kernel.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum SubmitError {
    #[error("submission queue is full; drive the ring before retrying")]
    Full,
    #[error("deadline elapsed before submission")]
    DeadlineElapsed,
    #[error("transfer ticket still has an outstanding owner")]
    TicketBusy,
    #[error("close requires the last reference to the descriptor")]
    SharedDescriptor,
    #[error("receive group already has an exclusive receiver")]
    GroupBusy,
    #[error("invalid request: {0}")]
    Invalid(#[from] InvalidRequest),
}

/// Whether the ring could request cancellation, not how the operation ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CancelStatus {
    /// Cancellation was requested. A linked successor must first become runnable.
    Requested,
    /// No cancelable operation matches this ID on this ring. A release or
    /// timer notification may still be pending.
    TooLate,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("submission queue is full; drive the ring before retrying")]
pub struct QueueFull;

impl From<QueueFull> for SubmitError {
    fn from(_: QueueFull) -> Self {
        Self::Full
    }
}

/// The request must change before retrying. Driving the ring will not help.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum InvalidRequest {
    #[error("this operation cannot be linked or timed")]
    NotLinkable,
    #[error("Linux cannot reliably time out this operation")]
    UnsupportedTimeout,
    #[error("timeout exceeds the kernel timespec range")]
    TimeoutTooLong,
    #[error("request exceeds the ring's submission capacity")]
    BatchTooLarge,
    #[error("last submission links to a missing successor")]
    IncompleteLink,
    #[error("unsupported message flags")]
    UnsupportedFlags,
    #[error("fixed buffer belongs to a different ring")]
    ForeignBuffer,
    #[error("operation requires an ordinary descriptor, not a fixed slot")]
    RequiresOrdinaryFile,
    #[error("file is closed or belongs to another ring")]
    InvalidFile,
    #[error("offset exceeds the buffer length or signed file offset range")]
    InvalidOffset,
    #[error("length exceeds the SQE length limit")]
    LengthOverflow,
    #[error("Linux permits at most 253 SCM_RIGHTS descriptors per message")]
    TooManyRights,
    #[error("destination buffer has no spare capacity")]
    NoSpareCapacity,
    #[error("vectored operation exceeds the Linux limit of 1024 buffers")]
    TooManyBuffers,
    #[error("receive group does not exist on this ring")]
    UnknownGroup,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
struct RingId {
    value: NonZeroU64,
    // Threads issue independent sequences, so handles must be neither Send nor Sync.
    local: PhantomData<*const ()>,
}

impl RingId {
    /// Never reuse an identity, even after the ring and its mappings are gone.
    fn new() -> Self {
        thread_local! {
            static NEXT: Cell<u64> = const { Cell::new(1) };
        }
        let value = NEXT.with(|next| {
            let n = next.get();
            next.set(n.checked_add(1).expect("ring identities exhausted"));
            NonZeroU64::new(n).unwrap()
        });
        Self {
            value,
            local: PhantomData,
        }
    }
}

/// Kernel user data needs only the generation and slot. The completion
/// queue already identifies the ring. Zero never names an operation.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
struct OperationKey(u64);

impl OperationKey {
    const GENERATION: u64 = 1 << 32;
    /// Marks the result of a request's private timer. The slot table stays
    /// below this index, so looking up the slot also detects a timer.
    const TIMER: u64 = 1 << 31;
    // The sign bit is never set on a live generation. Use the timer bit too
    // so private completions and pending teardown skip the operation slot.
    const LINK_CANCEL: u64 = Self::TIMER | (1 << 63);
    /// The low word indexes the slot. The high word changes on reuse.
    fn index(self) -> usize {
        self.0 as u32 as usize
    }

    fn timer(self) -> u64 {
        self.0 | Self::TIMER
    }

    /// Name the slot's next request.
    fn next(self) -> Self {
        Self(self.0.wrapping_add(Self::GENERATION))
    }

    /// The slot used the last of its 2^31 - 1 generations. No request ever
    /// has this key. The sign bit is the cheapest limit to test.
    fn worn_out(self) -> bool {
        (self.0 as i64) < 0
    }
}

/// Identifies one submission on its originating ring. Reuse of a slot
/// produces a different ID. Dropping the ID does not cancel the operation.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub struct Id {
    ring: RingId,
    key: OperationKey,
}

impl Id {
    /// Dense index for caller-owned state. Check the full ID when using
    /// delayed events, since this index is recycled after the final CQE.
    pub fn index(self) -> usize {
        self.key.index()
    }
}

/// Stable storage accepted by the kernel. A shared buffer or a received
/// chunk can be retained separately for retries while a send is in flight.
#[derive(Debug)]
pub enum Buffer {
    Owned(Vec<u8>),
    /// Share an existing allocation without copying its bytes. Recover the
    /// vector with `Rc::try_unwrap` after the last other view is released.
    SharedVec(Rc<Vec<u8>>),
    Shared(Rc<[u8]>),
    Received(Chunk),
    Fixed(FixedChunk),
}

impl Buffer {
    /// Stands in for a buffer that left. It owns nothing.
    const EMPTY: Self = Self::Owned(Vec::new());
}

impl AsRef<[u8]> for Buffer {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        match self {
            Self::Owned(bytes) => bytes,
            Self::SharedVec(bytes) => bytes,
            Self::Shared(bytes) => bytes,
            Self::Received(chunk) => chunk.as_ref(),
            Self::Fixed(chunk) => chunk.as_ref(),
        }
    }
}

/// The kernel may still copy a zero-copy request. Neither form guarantees
/// a full write. WaitAll asks the kernel to retry under backpressure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SendMode {
    Copy,
    ZeroCopy,
    ZeroCopyWaitAll,
}

impl SendMode {
    fn flags(self) -> SendFlags {
        if self == Self::ZeroCopyWaitAll {
            SendFlags::NOSIGNAL | SendFlags::from_bits_retain(RecvFlags::WAITALL.bits())
        } else {
            SendFlags::NOSIGNAL
        }
    }
}

/// What Linux reported about the accepted bytes, not an acknowledgement
/// from the peer. A single send may copy only part of its payload.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SendUsage {
    Copied,
    ZeroCopy,
    /// No usage report, no bytes accepted, or an unrecognized notification.
    Unknown,
}

/// Choose the first step of a socket operation. This is a performance
/// hint, not a readiness guarantee or a change to blocking semantics.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ReadinessHint {
    /// Attempt I/O immediately. Linux can poll if the attempt would block.
    #[default]
    TryFirst,
    /// Ask Linux to check readiness before trying a likely idle socket.
    PollFirst,
}

/// Why a multishot receive stopped successfully.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ReceiveEnd {
    Eof,
    /// Return buffers to this group before rearming the receive.
    Exhausted,
    /// The final completion contained data. Submit again to continue.
    Rearm,
}

impl Handler for () {}

/// Methods run inline. Use the supplied [`Submitter`] to stage follow-up
/// work for the next drive. On [`SubmitError::Full`], save the rejected
/// request and retry after the outer loop has submitted the current batch.
/// A terminal callback can reuse its slot immediately. Compare the full
/// [`Id`], not just its index, when a later callback returns the old buffer.
/// Default methods discard results, including errors, and drop returned
/// buffers and descriptors. Use `()` when only receipts need the results.
pub trait Handler {
    /// The receipt now holds the result. Take any [`executor::Contexts`]
    /// entry for this ID before submitting more work.
    fn receipt_ready(&mut self, _: &mut Submitter<'_>, _id: Id, _completion: receipt::Completion) {}
    /// Return the original resources after the command's terminal CQE.
    /// Only the device protocol can say how many output bytes are initialized.
    fn command_completed(
        &mut self,
        _: &mut Submitter<'_>,
        _id: Id,
        _result: CommandResult,
        _resources: CommandResources,
    ) {
    }
    /// Terminal result of a request that produces no data, such as mkdir or fsync.
    fn completed(&mut self, _: &mut Submitter<'_>, _id: Id, _result: Result<(), OperationError>) {}

    /// Attribute byte count and destination. A size query leaves the buffer unchanged.
    fn xattr(
        &mut self,
        _: &mut Submitter<'_>,
        _id: Id,
        _result: Result<usize, OperationError>,
        _output: BufferMut,
    ) {
    }
    /// A new file or socket. The default handler closes an unclaimed descriptor.
    fn opened(&mut self, _: &mut Submitter<'_>, _id: Id, _result: Result<OwnedFd, OperationError>) {
    }
    /// One readiness notification. The socket or pipe may have changed since
    /// the kernel observed it. Submit a new poll for another notification.
    fn polled(
        &mut self,
        _: &mut Submitter<'_>,
        _id: Id,
        _result: Result<PollFlags, OperationError>,
    ) {
    }
    /// Number of bytes moved by a splice. A short transfer is not an error.
    fn spliced(&mut self, _: &mut Submitter<'_>, _id: Id, _result: Result<usize, OperationError>) {}
    /// Metadata borrowed for this callback only. Copy it to retain it.
    fn stat(
        &mut self,
        _: &mut Submitter<'_>,
        _id: Id,
        _result: Result<&rustix::fs::Statx, OperationError>,
    ) {
    }
    /// The socket accepted this many bytes, or the send failed.
    fn sent(&mut self, _: &mut Submitter<'_>, _id: Id, _result: Result<usize, OperationError>) {}
    /// Return the original gather after `sent`, even on error or cancellation.
    fn releasedv(&mut self, _: &mut Submitter<'_>, _id: Id, _gather: Gather, _transfer: SendUsage) {
    }
    /// The kernel can no longer access this scalar buffer. Follows `sent`
    /// during normal dispatch, possibly in a later turn, even on error.
    fn released(&mut self, _: &mut Submitter<'_>, _id: Id, _buffer: Buffer) {}
    /// Release with copy information. Override this instead of `released`
    /// to observe [`Builder::report_usage`]. By default it calls `released`.
    fn released_with_usage(
        &mut self,
        submit: &mut Submitter<'_>,
        id: Id,
        buffer: Buffer,
        _transfer: SendUsage,
    ) {
        self.released(submit, id, buffer);
    }
    /// A nonempty completion. A bundle can contain multiple chunks.
    fn received(&mut self, _: &mut Submitter<'_>, _id: Id, _batch: Batch<'_>) {}
    /// Return the original vector with the bytes read appended. Zero means EOF;
    /// a failed read leaves the length unchanged.
    fn read(
        &mut self,
        _: &mut Submitter<'_>,
        _id: Id,
        _result: Result<usize, OperationError>,
        _buffer: Vec<u8>,
    ) {
    }
    /// Return the destination of a scalar file read. Defaults to [`Self::read`]
    /// for vectors and releases unhandled fixed leases.
    fn read_into(
        &mut self,
        submit: &mut Submitter<'_>,
        id: Id,
        result: Result<usize, OperationError>,
        buffer: BufferMut,
    ) {
        if let BufferMut::Owned(bytes) = buffer {
            self.read(submit, id, result, bytes);
        }
    }
    /// Like [`Self::read`], filling spare capacity in order. The result counts
    /// appended bytes across all vectors.
    fn readv(
        &mut self,
        _: &mut Submitter<'_>,
        _id: Id,
        _result: Result<usize, OperationError>,
        _buffers: Vec<Vec<u8>>,
    ) {
    }
    /// Return the entire buffer and the number of bytes written, or an error.
    fn written(
        &mut self,
        _: &mut Submitter<'_>,
        _id: Id,
        _result: Result<usize, OperationError>,
        _buffer: Buffer,
    ) {
    }
    /// Return all ranges unchanged, including on short writes or cancellation.
    fn writtenv(
        &mut self,
        _: &mut Submitter<'_>,
        _id: Id,
        _result: Result<usize, OperationError>,
        _gather: Gather,
    ) {
    }
    /// Return the mapping even on cancellation or failed advice.
    fn advised(
        &mut self,
        _: &mut Submitter<'_>,
        _id: Id,
        _result: Result<(), OperationError>,
        _mapping: Mapping,
    ) {
    }
    /// Return the entire vector from [`Ring::recv_append`], including its original
    /// prefix. The result counts appended bytes. Zero indicates stream EOF.
    /// Errors, including cancellation, leave the length unchanged.
    /// `socket_nonempty` has the same meaning as [`Batch::socket_nonempty`].
    fn received_into(
        &mut self,
        _: &mut Submitter<'_>,
        _id: Id,
        _result: Result<usize, OperationError>,
        _buffer: Vec<u8>,
        _socket_nonempty: bool,
    ) {
    }
    /// Return the destination of a single receive. Defaults to [`Self::received_into`]
    /// for vectors and releases unhandled fixed leases.
    fn received_buffer(
        &mut self,
        submit: &mut Submitter<'_>,
        id: Id,
        result: Result<usize, OperationError>,
        buffer: BufferMut,
        socket_nonempty: bool,
    ) {
        if let BufferMut::Owned(bytes) = buffer {
            self.received_into(submit, id, result, bytes, socket_nonempty);
        }
    }
    /// Terminal receive result. On [`ReceiveEnd::Exhausted`], recycle buffers
    /// and submit another receive. Cancellation can race a normal result.
    fn ended(
        &mut self,
        _: &mut Submitter<'_>,
        _id: Id,
        _result: Result<ReceiveEnd, OperationError>,
    ) {
    }
    /// One accept result. A successful result owns a close-on-exec socket;
    /// attach or register it here, or save it. The default closes it.
    /// `more` means the same request remains active. The last callback has
    /// `more == false`, including when cancellation yields `CANCELED`.
    fn accepted(
        &mut self,
        _: &mut Submitter<'_>,
        _id: Id,
        _result: Result<OwnedFd, OperationError>,
        _more: bool,
    ) {
    }
    /// Terminal connect result. Wait for success before using the connection.
    fn connected(&mut self, _: &mut Submitter<'_>, _id: Id, _result: Result<(), OperationError>) {}
    /// Return the original message and descriptors even on failure. A positive
    /// short send transfers the rights; do not resend them with the suffix.
    fn sent_msg(
        &mut self,
        _: &mut Submitter<'_>,
        _id: Id,
        _result: Result<usize, OperationError>,
        _message: Message,
    ) {
    }
    /// Return the buffer with the received bytes appended, source address (if
    /// present) and any close-on-exec rights. The count excludes the old prefix.
    /// Check `TRUNC` and `CTRUNC` for lost payload and control data respectively.
    /// On failure the buffer is unchanged and the flags are empty.
    fn received_msg(
        &mut self,
        _: &mut Submitter<'_>,
        _id: Id,
        _result: Result<usize, OperationError>,
        _message: Message,
        _flags: rustix::net::ReturnFlags,
    ) {
    }
    /// Terminal shutdown result. The file remains open until explicitly closed.
    fn shutdown(&mut self, _: &mut Submitter<'_>, _id: Id, _result: Result<(), OperationError>) {}
}

/// A receive group on the ring that created it. Reuse it across requests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Group {
    ring: RingId,
    index: u16,
}

enum Payload {
    Owned(receipt::Pending),
    Single(Buffer),
    Gather(Gather),
}

impl Payload {
    #[inline]
    fn release(
        self,
        submit: &mut Submitter<'_>,
        handler: &mut impl Handler,
        id: Id,
        transfer: SendUsage,
    ) {
        match self {
            Self::Owned(pending) => handler.receipt_ready(submit, id, pending.release()),
            Self::Single(buffer) => handler.released_with_usage(submit, id, buffer, transfer),
            Self::Gather(gather) => handler.releasedv(submit, id, gather, transfer),
        }
    }
}

/// Linux reports the bytes that a zero-copy send accepted, and later that it
/// no longer needs the payload. Any other send ends with its first result.
#[derive(Clone, Copy)]
enum SendStage {
    Sending,
    /// `usage` means that the release tells whether Linux copied the bytes.
    Releasing {
        usage: bool,
    },
}

#[derive(Clone, Copy)]
enum Install {
    Open,
    Accept,
}

// A plain tag keeps the match on every completion short. It also fixes the
// field order, so `Send` puts its stage first to fit 40 bytes.
#[repr(u8)]
enum Operation {
    // Keep the common terminal cases together for the completion match.
    Unit,
    Poll,
    Splice(Links),
    Install(Install),
    Shutdown,
    Command(command::Pending),
    Read(BufferMut),
    Write(Buffer),
    ReceiveInto(BufferMut),
    Stat(fs::StatOutput),
    Xattr(BufferMut),
    ChangePaths(Links),
    Readv(Vec<Vec<u8>>),
    Writev(Gather),
    Madvise(Mapping),
    Send(SendStage, Payload),
    Receive(Rc<Pool>),
    Connect,
    SendMsgBuffer(Vec<u8>),
    SendMsg(message::Pending),
    RecvMsg(message::Pending),
    Owned(receipt::Pending),
    Peer {
        _destination: std::sync::Arc<OwnedFd>,
    },
    Watch {
        _owner: std::sync::Arc<dyn rustix::fd::AsFd>,
    },
    /// The owner left with its completion.
    Vacant,
}

// Only ECANCELED is ambiguous. A successful operation can release its slot
// immediately, even when the timer's private CQE is still outstanding.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Timer {
    None,
    Armed,
    Expired,
    AwaitingCause,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<Slot>() == 64);

#[repr(align(64))]
struct Slot {
    // A vacant slot holds the key of its next request. Matching a key is
    // therefore enough to know that an operation is outstanding.
    key: OperationKey,
    timer: Timer,
    cancel: Cancel,
    // Owns nothing while the slot is vacant.
    op: Operation,
    // A vacant slot only uses `next`, to name the next vacant one.
    links: Links,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Cancel {
    Available,
    Linked,
    Requested,
}

impl Slot {
    // Only two-file operations need space for a second list membership.
    fn secondary_links(&mut self) -> Option<&mut Links> {
        match &mut self.op {
            Operation::Splice(links) | Operation::ChangePaths(links) => Some(links),
            _ => None,
        }
    }

    /// Follow the same file's list even when its role changes between requests.
    #[inline]
    fn links_for(&mut self, file: u32) -> &mut Links {
        if self.links.file == file {
            return &mut self.links;
        }
        self.second_links_for(file)
    }

    #[cold]
    #[inline(never)]
    fn second_links_for(&mut self, file: u32) -> &mut Links {
        match self.secondary_links() {
            Some(links) if links.file == file => links,
            _ => corrupt_table(),
        }
    }
}

/// Look up a slot that another part of the table refers to.
#[inline]
fn linked_slot(slots: &mut [Slot], index: u32) -> &mut Slot {
    match slots.get_mut(index as usize) {
        Some(slot) => slot,
        None => corrupt_table(),
    }
}

/// Configure a ring before submitting work.
pub struct Builder {
    report_usage: bool,
    defer_taskrun: bool,
    entries: u32,
    completion_entries: Option<u32>,
    registered_files: Option<u32>,
}

impl Builder {
    /// Defer kernel completion work until the issuing thread enters the
    /// ring. Enabled by default. [`Ring::poll`] checks for deferred work
    /// and runs it without waiting, even when there is nothing to submit.
    ///
    /// Set this to `false` to let Linux interrupt the issuer to run that
    /// work. This can avoid an extra nonblocking enter when busy polling.
    /// Either way, only the thread driving the ring runs callbacks.
    pub fn defer_taskrun(mut self, enabled: bool) -> Self {
        self.defer_taskrun = enabled;
        self
    }

    /// Request Linux's copy report on zero-copy sends. Off by default.
    /// Reporting never changes how the driver retries or selects a send mode.
    pub fn report_usage(mut self, enabled: bool) -> Self {
        self.report_usage = enabled;
        self
    }

    /// Submission queue depth. Defaults to 256.
    pub fn entries(mut self, entries: u32) -> Self {
        self.entries = entries;
        self
    }

    /// Reserve room for bursts of multishot results and send notifications.
    /// Linux rounds up to a power of two and rejects a CQ smaller than the SQ.
    /// Omit this to use the kernel default (twice the submission depth).
    ///
    /// Linux 6.18 also sizes its poll cancellation hash table from the CQ.
    /// If thousands of pending receives or polls can be canceled together,
    /// try 8,192 entries even with a small SQ. This reaches the kernel's
    /// 256-bucket limit and costs 240 KiB more than a 512-entry CQ with
    /// this driver's 32-byte completions. Larger queues can still help
    /// absorb bursts of completions.
    pub fn completion_entries(mut self, entries: u32) -> Self {
        self.completion_entries = Some(entries);
        self
    }

    /// Allocate a sparse file table at build time. Zero disables registration.
    /// By default the first registration creates a table of `entries` slots.
    pub fn registered_files(mut self, count: u32) -> Self {
        self.registered_files = Some(count);
        self
    }

    /// Create the ring and reserve any explicitly requested file slots.
    pub fn build(self) -> Result<Ring, RingError> {
        let queue =
            Queue::with_defer_taskrun(self.entries, self.completion_entries, self.defer_taskrun)?;
        self.build_queue(queue)
    }
    fn build_queue(self, queue: Queue) -> Result<Ring, RingError> {
        let mut files = Files::new(self.registered_files.unwrap_or(self.entries));
        if matches!(self.registered_files, Some(1..)) {
            files.create_fixed_file_table(&queue)?;
        }
        Ok(Ring(RingState {
            report_usage: self.report_usage,
            identity: RingId::new(),
            queue,
            files,
            pending_cancels: Vec::new(),
            predecessors: Vec::new(),
            storage: Resources::default(),
            fixed_pool: None,
            slots: Vec::new(),
            free: NO_OPERATION,
            peak: 0,
            active: 0,
        }))
    }
}

/// Single-issuer ring. Use `Ring` for the owner and [`Submitter`] for
/// callback code. Both stage work in the same submission queue. A full
/// queue returns [`SubmitError::Full`] and the rejected buffers.
pub struct Ring<S = RingState>(S);

/// A scoped borrow of the ring. It supports the same submissions, file
/// management and cancellation as [`Ring`], but only the owner can drive it.
/// Staged requests wait for the next `poll`, `wait` or `wait_until`.
/// Synchronous calls such as `register` still take effect immediately.
///
/// ```compile_fail
/// use kimojio_uring::{Handler, Submitter};
/// fn recurse(submit: &mut Submitter<'_>, handler: &mut impl Handler) {
///     submit.poll(handler).unwrap();
/// }
/// ```
pub type Submitter<'a> = Ring<&'a mut RingState>;

/// Only `Ring` owns this state. A `Submitter` borrows it exclusively.
#[doc(hidden)]
pub struct RingState {
    report_usage: bool,
    identity: RingId,
    queue: Queue,
    files: Files,
    // Each request, and where to report that Linux could not cancel it.
    pending_cancels: Vec<(OperationKey, u64)>,
    // Only chains need this side table. Keep ordinary operation slots at 64 bytes.
    predecessors: Vec<OperationKey>,
    storage: Resources,
    // Field order closes the queue before unmapping its registered buffers.
    fixed_pool: Option<FixedPool>,
    slots: Vec<Slot>,
    free: u32,
    peak: usize,
    active: usize,
}

/// Logical operations and physical activity on the main ring since creation.
#[derive(Debug, Clone, Copy)]
pub struct Statistics {
    /// Includes staged work and sends awaiting release, not private timers or cancels.
    pub outstanding: usize,
    pub peak: usize,
    pub pending: u32,
    /// Kernel-consumed entries, including private requests.
    pub submissions: u64,
    /// Consumed kernel CQEs, including incoming wakes but not synthetic cancellations.
    pub completions: u64,
    /// Actual enter syscalls, including retries and implicit flushes.
    pub enters: u64,
}

impl Ring {
    pub fn statistics(&self) -> Statistics {
        let state = &self.0;
        Statistics {
            outstanding: state.active,
            peak: state.peak,
            pending: state.queue.pending(),
            submissions: state.queue.submissions,
            completions: state.queue.completions,
            enters: state.queue.enters,
        }
    }
    pub fn pending(&self) -> u32 {
        self.0.queue.pending()
    }
    pub fn ready(&self) -> usize {
        self.0.queue.ready()
    }
    /// Check for staged submissions, runnable cancellations or kernel task
    /// work. A false result does not mean the completion queue is empty.
    pub fn needs_enter(&self) -> bool {
        self.0.queue.needs_enter()
            || self
                .0
                .pending_cancels
                .iter()
                .any(|&(key, tag)| !self.0.blocked_cancel(key, tag))
    }

    /// Submit and optionally wait without running callbacks.
    pub fn enter(&mut self, wait: Wait) -> Result<(), EnterError> {
        self.0.enter(wait)
    }

    fn reserve(&mut self, count: u32) -> Result<(), AdmissionError> {
        if !self.0.queue.has_room(count) {
            self.0.flush()?;
            if !self.0.queue.has_room(count) {
                return Err(AdmissionError::Rejected(SubmitError::Invalid(
                    InvalidRequest::BatchTooLarge,
                )));
            }
        }
        Ok(())
    }

    /// Request cancellation, flushing a full queue if needed. Returns whether
    /// this ring still owes a completion, even if only a zero-copy release
    /// or a timeout cause is pending and cancellation is too late.
    pub fn cancel_pending(&mut self, id: Id) -> Result<bool, FlushError> {
        loop {
            match self.cancel(id) {
                Ok(CancelStatus::Requested) => return Ok(true),
                Ok(CancelStatus::TooLate) => return Ok(self.0.pending_slot(id).is_some()),
                Err(QueueFull) => self.0.flush()?,
            }
        }
    }

    /// Consume one completion without entering Linux. Use this when an
    /// executor must release its ring borrow between callbacks.
    pub fn dispatch_one(
        &mut self,
        handler: &mut impl Handler,
    ) -> Result<Option<Progress>, RingError> {
        let Some((key, result, flags, extra)) = self.0.queue.pop() else {
            return Ok(None);
        };
        if key == wake::WAKE {
            return Ok(Some(Progress::Wake));
        }
        let mut entered = Ok(());
        self.0.dispatch(
            OperationKey(key),
            CommandResult {
                result,
                flags,
                extra,
            },
            handler,
            &mut entered,
        );
        entered.map(|()| Some(Progress::Local))
    }
}

/// A peer wake is not the completion of a locally submitted operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Progress {
    Local,
    Wake,
}

/// Ring-owned storage available when a request is admitted.
#[derive(Default)]
struct Resources {
    pools: Vec<Rc<Pool>>,
    scratch: scratch::Scratch,
    #[allow(clippy::vec_box)] // Reuse the allocation Linux writes into.
    stat_outputs: Vec<Box<std::mem::MaybeUninit<rustix::fs::Statx>>>,
    #[allow(clippy::vec_box)] // Reuse the allocation Linux writes into.
    messages: Vec<Box<message::Storage>>,
}

impl Ring {
    /// Configure queue sizes, kernel completion work and resource registration.
    pub fn builder() -> Builder {
        Builder {
            report_usage: false,
            defer_taskrun: true,
            entries: 256,
            completion_entries: None,
            registered_files: None,
        }
    }

    /// Create a ring without buffer groups. Use `provide` for multishot receives.
    pub fn new(entries: u32) -> Result<Self, RingError> {
        Self::builder().entries(entries).build()
    }

    /// Use the same submission code inside a callback and in the outer loop.
    pub fn submitter(&mut self) -> Submitter<'_> {
        Ring(&mut self.0)
    }
}

impl<S: std::borrow::BorrowMut<RingState>> Ring<S> {
    fn state(&self) -> &RingState {
        self.0.borrow()
    }

    fn state_mut(&mut self) -> &mut RingState {
        self.0.borrow_mut()
    }

    /// Number of completion slots actually allocated by Linux.
    pub fn completion_entries(&self) -> u32 {
        self.state().queue.completion_entries()
    }

    /// Transfer an ordinary descriptor without duplicating or registering it.
    pub fn attach(&mut self, fd: OwnedFd) -> File {
        self.state_mut().files.attach(fd)
    }

    /// Add a fixed file. The original descriptor can be dropped immediately.
    /// Set `SO_LINGER` before registration and leave it unchanged through
    /// any aliases. A positive timeout requires one extra descriptor so
    /// unregistering cannot release the last reference on the issuer.
    pub fn register(&mut self, fd: BorrowedFd<'_>) -> Result<File, RingError> {
        let state = self.state_mut();
        state.files.register(&state.queue, fd)
    }

    /// Promote a busy connection when its reuse justifies registration.
    /// Future requests use a fixed slot. Existing requests and all copies
    /// of `file` stay valid. Already registered files need no work. If the
    /// table is full, continue using the ordinary file and retry later.
    pub fn promote(&mut self, file: File) -> Result<(), RingError> {
        let state = self.state_mut();
        state.files.promote(&state.queue, file)
    }

    /// Invalidate all copies and request cancellation, even with a full SQ.
    /// Staged work can still succeed. Drive the ring for normal callbacks.
    /// The descriptor is retired after the last operation using it completes,
    /// independently of outstanding zero-copy release notifications.
    /// An immediate removal failure leaves the handle open. Deferred removal
    /// errors surface on `poll`, `wait` or `wait_until` and the slot stays unavailable.
    pub fn close(&mut self, file: File) -> Result<(), CloseError> {
        let state = self.state_mut();
        let mut index = state.files.close(&state.queue, file)?;
        while index != NO_OPERATION {
            let slot = &mut state.slots[index as usize];
            index = slot.links_for(file.index).next;
            let key = slot.key;
            state.request_cancel(key);
        }
        Ok(())
    }

    /// Add a receive group for the ring's lifetime. Count must be a power of two
    /// up to 32768. Unsupported modes fail rather than silently changing policy.
    /// An unsuccessful attempt leaves the ring available for another mode.
    pub fn provide(
        &mut self,
        count: u16,
        bytes: u32,
        mode: ReceiveMode,
    ) -> Result<Group, RingError> {
        let state = self.state_mut();
        if mode == ReceiveMode::Bundle
            && !state
                .queue
                .features()
                .contains(IoringFeatureFlags::RECVSEND_BUNDLE)
        {
            return Err(RingError::BundlesUnsupported);
        }
        let group = u16::try_from(state.storage.pools.len()).map_err(|_| RingError::GroupLimit)?;
        state
            .storage
            .pools
            .push(Pool::register(state.queue.fd(), group, count, bytes, mode)?);
        Ok(Group {
            ring: state.identity,
            index: group,
        })
    }

    /// Return true when no application operation awaits a completion.
    /// A send still counts while it waits for the kernel to release its buffer.
    /// The private timer of a finished request does not count.
    pub fn is_idle(&self) -> bool {
        self.state().active == 0
    }

    /// Queue the bytes from `offset` to the end. On rejection the full
    /// buffer is returned. A zero-copy socket error is reported to `sent`,
    /// never retried implicitly.
    pub fn send(
        &mut self,
        file: File,
        buffer: Buffer,
        offset: usize,
        mode: SendMode,
    ) -> Result<Id, (SubmitError, Buffer)> {
        self.send_with_hint(file, buffer, offset, mode, ReadinessHint::TryFirst)
    }

    /// Like [`Self::send`], with a per-request readiness hint.
    pub fn send_with_hint(
        &mut self,
        file: File,
        buffer: Buffer,
        offset: usize,
        mode: SendMode,
        start: ReadinessHint,
    ) -> Result<Id, (SubmitError, Buffer)> {
        let request = op::Send {
            file,
            buffer,
            offset,
            start,
        };
        self.submit(op::Request(op::WithMode { request, mode }))
            .map_err(|(err, r)| (err, r.0.request.buffer))
    }
}

impl RingState {
    /// Scalar and gathered sends use the same readiness and release policy.
    #[inline]
    fn configure_send(
        &self,
        sqe: &mut io_uring_sqe,
        mode: SendMode,
        start: ReadinessHint,
        index: Option<u16>,
    ) {
        let mut flags = IoringSendFlags::empty();
        if mode != SendMode::Copy
            && let Some(index) = index
        {
            sqe.buf.buf_index = index;
            flags |= IoringSendFlags::FIXED_BUF;
        }
        if self.report_usage && mode != SendMode::Copy {
            flags |= IoringSendFlags::ZC_REPORT_USAGE;
        }
        if start == ReadinessHint::PollFirst {
            flags |= IoringSendFlags::POLL_FIRST;
        }
        sqe.ioprio.send_flags = flags;
    }
}

impl<S: std::borrow::BorrowMut<RingState>> Ring<S> {
    /// Append one receive to an owned vector without allocating or clearing
    /// its spare capacity. Use this to finish a partially decoded frame.
    /// Reserve space before submitting. On refusal the vector is returned
    /// immediately, otherwise [`Handler::received_into`] returns it once.
    pub fn recv_append(
        &mut self,
        file: File,
        buffer: Vec<u8>,
    ) -> Result<Id, (SubmitError, Vec<u8>)> {
        self.recv_append_with_hint(file, buffer, ReadinessHint::TryFirst)
    }

    /// Like [`Self::recv_append`], with a per-request readiness hint.
    pub fn recv_append_with_hint(
        &mut self,
        file: File,
        buffer: Vec<u8>,
        start: ReadinessHint,
    ) -> Result<Id, (SubmitError, Vec<u8>)> {
        self.recv_append_buffer_with_hint(file, buffer.into(), start)
            .map_err(BufferMut::owned_error)
    }

    /// Append one socket receive into a vector or an exclusive fixed range.
    /// [`Handler::received_buffer`] returns the destination on completion.
    pub fn recv_append_buffer(
        &mut self,
        file: File,
        buffer: BufferMut,
    ) -> Result<Id, (SubmitError, BufferMut)> {
        self.recv_append_buffer_with_hint(file, buffer, ReadinessHint::TryFirst)
    }

    /// Like [`Self::recv_append_buffer`], with a readiness hint for the first attempt.
    pub fn recv_append_buffer_with_hint(
        &mut self,
        file: File,
        buffer: BufferMut,
        start: ReadinessHint,
    ) -> Result<Id, (SubmitError, BufferMut)> {
        self.submit(op::Request(op::Recv {
            file,
            buffer,
            start,
        }))
        .map_err(|(err, request)| (err, request.0.buffer))
    }

    /// Queue a multishot receive on a stream socket. Keep at most one
    /// receive active per stream to preserve byte order. Whole groups can
    /// serve many sockets. Bundle and incremental groups return [`SubmitError::GroupBusy`] for
    /// a second active receive. Use separate groups to run them concurrently.
    pub fn recv_multishot(&mut self, file: File, group: Group) -> Result<Id, SubmitError> {
        self.recv_multishot_with_hint(file, group, ReadinessHint::TryFirst)
    }

    /// Like [`Self::recv_multishot`]. The hint applies when arming the multishot request.
    pub fn recv_multishot_with_hint(
        &mut self,
        file: File,
        group: Group,
        start: ReadinessHint,
    ) -> Result<Id, SubmitError> {
        self.submit(op::Request(ReceiveGroup { file, group, start }))
            .map_err(|(err, _)| err)
    }

    /// Accept one connection. [`Handler::accepted`] receives the new socket
    /// or an error, always with `more == false`.
    pub fn accept(&mut self, listener: File) -> Result<Id, SubmitError> {
        self.submit(op::accept(listener)).map_err(|(err, _)| err)
    }

    /// Accept connections until [`Handler::accepted`] reports `more == false`.
    /// Use [`Self::cancel`] to stop listening without closing the listener.
    pub fn accept_multishot(&mut self, listener: File) -> Result<Id, SubmitError> {
        self.submit(op::Request(AcceptMultishot(listener)))
            .map_err(|(err, _)| err)
    }

    /// Connect a socket to `address`. [`Handler::connected`] reports the result.
    pub fn connect(&mut self, file: File, address: SocketAddrAny) -> Result<Id, SubmitError> {
        self.submit(op::connect(file, address))
            .map_err(|(err, _)| err)
    }

    /// Disable reads, writes, or both without closing the file. Wait for
    /// outstanding writes before queuing a write shutdown to preserve order.
    pub fn shutdown(&mut self, file: File, how: Shutdown) -> Result<Id, SubmitError> {
        self.submit(op::shutdown(file, how)).map_err(|(err, _)| err)
    }
}

struct AcceptMultishot(File);

impl op::Single for AcceptMultishot {
    fn file(&self) -> Option<File> {
        Some(self.0)
    }

    fn prepare_sqe(
        &mut self,
        state: &RingState,
        sqe: &mut io_uring_sqe,
    ) -> Result<(), SubmitError> {
        op::control(state, sqe, self.0, IoringOp::Accept)?;
        sqe.ioprio.accept_flags = IoringAcceptFlags::MULTISHOT;
        sqe.op_flags.accept_flags = SocketFlags::CLOEXEC;
        Ok(())
    }

    fn into_operation(self, _: &mut raw::Submission, _: &mut Resources) -> Operation {
        Operation::Install(Install::Accept)
    }
}

struct ReceiveGroup {
    file: File,
    group: Group,
    start: ReadinessHint,
}

impl op::Single for ReceiveGroup {
    fn file(&self) -> Option<File> {
        Some(self.file)
    }

    fn prepare_sqe(
        &mut self,
        state: &RingState,
        sqe: &mut io_uring_sqe,
    ) -> Result<(), SubmitError> {
        if self.group.ring != state.identity {
            return Err(SubmitError::Invalid(InvalidRequest::UnknownGroup));
        }
        op::control(state, sqe, self.file, IoringOp::Recv)?;
        let pool = &state.storage.pools[usize::from(self.group.index)];
        let mut flags = IoringRecvFlags::MULTISHOT | pool.recv_flags()?;
        if self.start == ReadinessHint::PollFirst {
            flags |= IoringRecvFlags::POLL_FIRST;
        }
        sqe.flags |= IoringSqeFlags::BUFFER_SELECT;
        sqe.buf.buf_group = self.group.index;
        sqe.ioprio.recv_flags = flags;
        Ok(())
    }

    fn into_operation(self, _: &mut raw::Submission, storage: &mut Resources) -> Operation {
        let pool = storage.pools[usize::from(self.group.index)].clone();
        pool.begin();
        Operation::Receive(pool)
    }
}

impl RingState {
    fn pending_slot(&self, id: Id) -> Option<&Slot> {
        self.slots
            .get(id.index())
            .filter(|slot| id.ring == self.identity && slot.key == id.key)
    }

    /// Give a prepared request its slot and ID, and link it to each file.
    /// Call [`Self::reserve_slot`] before each one.
    ///
    /// Find the slot and the file first. After that only the preparation of a
    /// command can unwind, so the compiler can move the owners of all other
    /// requests into the slot without a copy in memory.
    #[inline(always)]
    fn admit<T: op::Single>(&mut self, request: T, submission: &mut raw::Submission) -> Id {
        let (file, second) = (request.file(), request.second_file());
        let index = self.free;
        let primary = file.or(second);
        let head = primary.map(|file| self.files.first_operation(file));
        let slot = linked_slot(&mut self.slots, index);
        // This can run application code. Nothing is claimed until it returns.
        let operation = request.into_operation(submission, &mut self.storage);
        // A vacant slot owns nothing. Skip its destructor.
        std::mem::forget(std::mem::replace(&mut slot.op, operation));
        slot.cancel = Cancel::Available;
        slot.timer = Timer::None;
        let key = slot.key;
        self.free = slot.links.next;
        self.active += 1;
        self.peak = self.peak.max(self.active);
        submission.entry.user_data = key.0.into();
        if let (Some(file), Some(head)) = (primary, head) {
            let next = std::mem::replace(head, index);
            slot.links = Links::first(file, next);
            if let Some(next) = self.slots.get_mut(next as usize) {
                next.links_for(file.index).prev = index;
            }
        } else {
            slot.links = Links::NONE;
        }
        if let (Some(first), Some(second)) = (file, second)
            && first != second
        {
            self.link_second_file(second, index);
        }
        Id {
            ring: self.identity,
            key,
        }
    }

    fn link_second_file(&mut self, file: File, index: u32) {
        let next = std::mem::replace(self.files.first_operation(file), index);
        *self.slots[index as usize].secondary_links().unwrap() = Links::first(file, next);
        if let Some(next) = self.slots.get_mut(next as usize) {
            next.links_for(file.index).prev = index;
        }
    }

    /// Make sure that one slot is vacant.
    #[inline(always)]
    fn reserve_slot(&mut self) {
        if self.free == NO_OPERATION {
            self.add_slot();
        }
    }

    /// Add the next slot when all others are busy. This runs while a request
    /// is on its way to a slot, and a function that can unwind would force
    /// the compiler to keep that request in memory.
    #[cold]
    #[inline(never)]
    extern "C" fn add_slot(&mut self) {
        let index = self.slots.len();
        assert!(
            index < OperationKey::TIMER as usize,
            "too many outstanding operations"
        );
        self.slots.push(Slot {
            key: OperationKey(OperationKey::GENERATION | index as u64),
            cancel: Cancel::Available,
            timer: Timer::None,
            op: Operation::Vacant,
            links: Links::NONE,
        });
        self.free = index as u32;
    }
}

impl<S: std::borrow::BorrowMut<RingState>> Ring<S> {
    /// Request cancellation. Repeat requests succeed without another SQE.
    /// [`CancelStatus::TooLate`] also covers stale IDs and IDs from another ring.
    /// Only the target's callbacks indicate its outcome and release.
    pub fn cancel(&mut self, id: Id) -> Result<CancelStatus, QueueFull> {
        let state = self.state_mut();
        let Some(slot) = state.pending_slot(id) else {
            return Ok(CancelStatus::TooLate);
        };
        if slot.timer == Timer::AwaitingCause
            || matches!(slot.op, Operation::Send(SendStage::Releasing { .. }, _))
        {
            return Ok(CancelStatus::TooLate);
        }
        if slot.cancel == Cancel::Available && state.queue.full() {
            return Err(QueueFull);
        }
        state.request_cancel(id.key);
        Ok(CancelStatus::Requested)
    }
}

impl RingState {
    fn request_cancel(&mut self, key: OperationKey) {
        let slot = &mut self.slots[key.index()];
        match std::mem::replace(&mut slot.cancel, Cancel::Requested) {
            Cancel::Requested => return,
            Cancel::Available => {}
            Cancel::Linked => {
                self.pending_cancels
                    .push((key, key.0 | OperationKey::LINK_CANCEL));
                return;
            }
        };
        if self.queue.full() {
            self.pending_cancels.push((key, 0));
        } else {
            self.push_cancel(key, 0);
        }
    }

    // Linux cannot find a successor by user_data while its predecessor owns it.
    fn blocked_cancel(&self, key: OperationKey, tag: u64) -> bool {
        if tag & OperationKey::LINK_CANCEL != OperationKey::LINK_CANCEL
            || self.slots[key.index()].key != key
        {
            return false;
        }
        let previous = self.predecessors[key.index()];
        self.slots[previous.index()].key == previous
    }

    #[inline(always)]
    fn link_successor(&mut self, predecessor: OperationKey, successor: OperationKey) {
        if self.predecessors.len() <= successor.index() {
            self.predecessors.resize(self.slots.len(), OperationKey(0));
        }
        self.predecessors[successor.index()] = predecessor;
        self.slots[successor.index()].cancel = Cancel::Linked;
    }

    /// Stage cancellation of one request, not every request on the same socket.
    /// A failure reports to `user_data`, and zero ignores it. Call only when a
    /// submission slot is available.
    #[inline]
    #[expect(unsafe_code)]
    fn push_cancel(&mut self, key: OperationKey, user_data: u64) {
        let mut sqe = io_uring_sqe {
            opcode: IoringOp::AsyncCancel,
            // The request reports its own cancellation.
            flags: IoringSqeFlags::CQE_SKIP_SUCCESS,
            fd: -1,
            user_data: user_data.into(),
            ..Default::default()
        };
        sqe.addr_or_splice_off_in.user_data = key.0.into();
        // SAFETY: No pointers. Zero user data is reserved for cancel CQEs.
        unsafe { self.queue.push(sqe) };
    }
}

impl Ring {
    /// Submit staged work and dispatch available CQEs without blocking.
    /// Returns the number of CQEs consumed. Private timers and cancellations
    /// that came too late count too, although they have no callback.
    pub fn poll(&mut self, handler: &mut impl Handler) -> Result<usize, RingError> {
        self.0.drive(Wait::Poll, handler)
    }

    /// Like `poll`, but wait for a CQE if an operation is outstanding.
    pub fn wait(&mut self, handler: &mut impl Handler) -> Result<usize, RingError> {
        let wait = if self.is_idle() {
            Wait::Poll
        } else {
            Wait::One
        };
        self.0.drive(wait, handler)
    }

    /// Submit staged work and wait for a CQE or `deadline`, even on an idle ring.
    /// An elapsed deadline behaves like [`Self::poll`]. Interruptions do not
    /// restart the timeout. The deadline limits waiting, not submission or callbacks.
    ///
    /// Dispatch all available CQEs, including any that race with expiry, and
    /// return their count like [`Self::poll`]. A timeout with no CQEs returns
    /// zero and leaves outstanding operations active.
    #[inline(never)]
    pub fn wait_until(
        &mut self,
        deadline: Instant,
        handler: &mut impl Handler,
    ) -> Result<usize, RingError> {
        self.0.drive(Wait::Until(deadline), handler)
    }
}

impl RingState {
    #[inline(always)]
    fn enter(&mut self, wait: Wait) -> Result<(), EnterError> {
        let entered = if self.pending_cancels.is_empty() {
            self.queue.enter(wait)
        } else {
            self.flush_cancels()
                .map_err(EnterError::from)
                .and_then(|()| self.queue.enter(wait))
        };
        self.reset_scratch();
        entered
    }

    fn flush(&mut self) -> Result<(), FlushError> {
        let result = self.flush_cancels().and_then(|()| self.queue.flush());
        self.reset_scratch();
        result
    }

    #[inline]
    fn reset_scratch(&mut self) {
        if self.storage.scratch.in_use() && self.queue.submissions_consumed() {
            self.storage.scratch.reset();
        }
    }

    /// Even if submission or file removal fails, deliver the remaining callbacks.
    #[inline(always)]
    fn drive(&mut self, wait: Wait, handler: &mut impl Handler) -> Result<usize, RingError> {
        let mut entered = self.enter(wait).map_err(RingError::from);
        let mut n = match self.queue.pop_detached() {
            Some(key) => self.drain_detached(key, handler, &mut entered),
            None => 0,
        };
        while let Some((key, result, flags, extra)) = self.queue.pop_cqe() {
            n += 1;
            self.dispatch(
                OperationKey(key),
                CommandResult {
                    result,
                    flags,
                    extra,
                },
                handler,
                &mut entered,
            );
        }
        entered.map(|()| n)
    }

    #[cold]
    #[inline(never)]
    fn drain_detached(
        &mut self,
        mut key: u64,
        handler: &mut impl Handler,
        entered: &mut Result<(), RingError>,
    ) -> usize {
        let mut n = 0;
        loop {
            n += 1;
            self.dispatch(OperationKey(key), canceled_result(), handler, entered);
            match self.queue.pop_detached() {
                Some(next) => key = next,
                None => return n,
            }
        }
    }

    /// Make room for cancellations that did not fit during close. Waiting
    /// before submitting them could block forever on an idle socket.
    fn flush_cancels(&mut self) -> Result<(), FlushError> {
        for i in (0..self.pending_cancels.len()).rev() {
            let (key, user_data) = self.pending_cancels[i];
            if self.slots[key.index()].key != key {
                self.pending_cancels.swap_remove(i);
                continue;
            }
            if self.blocked_cancel(key, user_data) {
                continue;
            }
            if self.queue.full() {
                self.queue.flush()?;
            }
            self.pending_cancels.swap_remove(i);
            self.push_cancel(key, user_data);
        }
        Ok(())
    }

    #[inline]
    fn unlink_file(&mut self, links: Links, entered: &mut Result<(), RingError>) {
        self.files
            .unlink_operation(&self.queue, &mut self.slots, links, entered);
    }

    /// Deliver one CQE. A finished operation leaves its files, its ID and
    /// the active count before its callback, which can reuse all of them.
    #[inline(always)]
    #[expect(unsafe_code, reason = "publish the initialized destination prefix")]
    fn dispatch(
        &mut self,
        key: OperationKey,
        cqe: CommandResult,
        handler: &mut impl Handler,
        entered: &mut Result<(), RingError>,
    ) {
        let index = key.index();
        let slots = self.slots.as_mut_slice();
        let Some(slot) = slots.get_mut(index) else {
            self.private_completed(key, cqe.result, handler, entered);
            return;
        };
        // A cancellation that came too late reports under key zero.
        if slot.key != key {
            return;
        }
        let id = Id {
            ring: self.identity,
            key,
        };
        if cqe.flags & IoringCqeFlags::MORE.bits() != 0 {
            let Operation::Receive(pool) = &slot.op else {
                return self.dispatch_more(id, cqe.result, handler, entered);
            };
            // The batch owns its buffers, so the handler can move this slot.
            if let Some(batch) = pool.take_received(cqe.result, cqe.flags) {
                handler.received(&mut Ring(self), id, batch);
            }
            return;
        }
        if cqe.result == -Errno::CANCELED.raw_os_error() && slot.timer == Timer::Armed {
            slot.timer = Timer::AwaitingCause;
            return;
        }
        let outcome = Outcome {
            res: cqe.result,
            timer: slot.timer,
        };
        let links = slot.links;
        slot.key = key.next();
        // Give up a hot slot rather than reuse its generations and make
        // stale cancellation IDs valid again.
        if !slot.key.worn_out() {
            slot.links.next = std::mem::replace(&mut self.free, index as u32);
        }
        self.active -= 1;
        self.files
            .unlink_operation(&self.queue, slots, links, entered);
        // Each arm takes what the operation owns before it calls out.
        let op = &mut slots[index].op;
        match op {
            Operation::Unit => handler.completed(&mut Ring(self), id, outcome.unit()),
            Operation::Owned(_) => {
                let Operation::Owned(pending) = self.take_operation(id) else {
                    corrupt_table()
                };
                handler.receipt_ready(
                    &mut Ring(self),
                    id,
                    pending.complete(outcome, cqe.flags, cqe.extra),
                );
            }
            Operation::Peer { .. } => drop(self.take_operation(id)),
            Operation::Watch { .. } => {
                let _owner = self.take_operation(id);
                handler.polled(
                    &mut Ring(self),
                    id,
                    outcome
                        .result()
                        .map(|bits| PollFlags::from_bits_retain(bits as _)),
                );
            }
            Operation::Poll => handler.polled(
                &mut Ring(self),
                id,
                outcome
                    .result()
                    .map(|bits| PollFlags::from_bits_retain(bits as _)),
            ),
            &mut Operation::Splice(second) => {
                self.unlink_file(second, entered);
                handler.spliced(&mut Ring(self), id, outcome.result());
            }
            &mut Operation::Install(kind) => self.finish_install(id, kind, outcome, false, handler),
            Operation::Connect => self.finish_connect(id, outcome, handler),
            Operation::Shutdown => {
                handler.shutdown(&mut Ring(self), id, outcome.unit());
            }
            Operation::Command(resources) => {
                let resources = std::mem::replace(resources, CommandResources::None);
                handler.command_completed(&mut Ring(self), id, cqe, resources.complete());
            }
            Operation::Read(buffer) => {
                let mut buffer = std::mem::replace(buffer, BufferMut::EMPTY);
                let result = outcome.result();
                if let Ok(n) = result {
                    // SAFETY: READ and READ_FIXED initialize the reported prefix.
                    unsafe { buffer.advance_mut(n) };
                }
                handler.read_into(&mut Ring(self), id, result, buffer);
            }
            Operation::Write(buffer) => {
                let buffer = std::mem::replace(buffer, Buffer::EMPTY);
                handler.written(&mut Ring(self), id, outcome.result(), buffer)
            }
            Operation::Writev(_) => {
                let Operation::Writev(gather) = std::mem::replace(op, Operation::Vacant) else {
                    corrupt_table()
                };
                handler.writtenv(&mut Ring(self), id, outcome.result(), gather)
            }
            Operation::ReceiveInto(buffer) => {
                let mut buffer = std::mem::replace(buffer, BufferMut::EMPTY);
                let result = outcome.result();
                if let Ok(n) = result {
                    // SAFETY: RECV without MSG_TRUNC initializes the reported prefix.
                    unsafe { buffer.advance_mut(n) };
                }
                let nonempty = cqe.flags & IoringCqeFlags::SOCK_NONEMPTY.bits() != 0;
                handler.received_buffer(&mut Ring(self), id, result, buffer, nonempty);
            }
            Operation::Send(stage, payload) => {
                if let (SendStage::Sending, Payload::Owned(pending)) = (*stage, &mut *payload) {
                    pending.accepted = cqe.result;
                }
                let stage = *stage;
                let payload = std::mem::replace(payload, Payload::Single(Buffer::EMPTY));
                let transfer = match stage {
                    SendStage::Sending => {
                        handler.sent(&mut Ring(self), id, outcome.result());
                        SendUsage::Unknown
                    }
                    SendStage::Releasing { usage } => transfer_result(usage, &cqe),
                };
                payload.release(&mut Ring(self), handler, id, transfer);
            }
            Operation::Stat(_) => self.finish_stat(id, outcome, handler),
            Operation::Xattr(_) => self.finish_xattr(id, outcome, handler),
            &mut Operation::ChangePaths(second) => {
                self.finish_change(id, outcome, second, handler, entered);
            }
            Operation::Readv(_) => self.finish_readv(id, outcome, handler),
            Operation::Madvise(_) => self.finish_madvise(id, outcome, handler),
            Operation::Receive(_) => self.finish_receive(id, cqe.result, cqe.flags, handler),
            Operation::SendMsgBuffer(_) => self.finish_send_buffer(id, outcome, handler),
            Operation::SendMsg(_) => self.finish_sendmsg(id, outcome, handler),
            Operation::RecvMsg(_) => self.finish_recvmsg(id, outcome, handler),
            Operation::Vacant => corrupt_table(),
        }
    }

    // The less frequent kinds finish out of line, because the code of every
    // arm of the main match costs all of them.

    #[inline(never)]
    #[expect(unsafe_code)]
    fn finish_install(
        &mut self,
        id: Id,
        kind: Install,
        outcome: Outcome,
        more: bool,
        handler: &mut impl Handler,
    ) {
        // SAFETY: Dispatch matched a live descriptor-producing operation.
        // Each popped CQE transfers its own fd, including multishot accepts.
        let result = unsafe { outcome.owned_fd() };
        match kind {
            Install::Open => handler.opened(&mut Ring(self), id, result),
            Install::Accept => handler.accepted(&mut Ring(self), id, result, more),
        }
    }

    #[inline(never)]
    fn finish_connect(&mut self, id: Id, outcome: Outcome, handler: &mut impl Handler) {
        handler.connected(&mut Ring(self), id, outcome.unit());
    }

    /// Handle a completion that leaves its operation active.
    #[inline(never)]
    fn dispatch_more(
        &mut self,
        id: Id,
        res: i32,
        handler: &mut impl Handler,
        entered: &mut Result<(), RingError>,
    ) {
        let slot = linked_slot(&mut self.slots, id.key.index() as u32);
        match &mut slot.op {
            Operation::Install(Install::Accept) => {
                self.finish_install(id, Install::Accept, Outcome::untimed(res), true, handler);
            }
            // An intermediate CQE cannot release command storage.
            Operation::Command(_) | Operation::Owned(_) => {}
            Operation::Send(stage, payload) => {
                if let Payload::Owned(pending) = payload {
                    pending.accepted = res;
                }
                *stage = SendStage::Releasing {
                    usage: self.report_usage && res > 0,
                };
                let links = std::mem::replace(&mut slot.links, Links::NONE);
                if links.file != NO_OPERATION {
                    self.unlink_file(links, entered);
                }
                handler.sent(&mut Ring(self), id, Outcome::untimed(res).result());
            }
            _ => unreachable!(),
        }
    }

    /// Take what a finished operation owns.
    #[inline(always)]
    fn take_operation(&mut self, id: Id) -> Operation {
        let slot = linked_slot(&mut self.slots, id.index() as u32);
        std::mem::replace(&mut slot.op, Operation::Vacant)
    }

    #[inline(never)]
    #[expect(unsafe_code)]
    fn finish_stat(&mut self, id: Id, outcome: Outcome, handler: &mut impl Handler) {
        let Operation::Stat(output) = self.take_operation(id) else {
            corrupt_table()
        };
        let output = output.into_box();
        // SAFETY: A successful terminal statx CQE initializes the output.
        let result = outcome
            .result()
            .map(|_| unsafe { output.assume_init_ref() });
        handler.stat(&mut Ring(self), id, result);
        // A reentrant stat cannot take the borrowed output. A panic
        // drops it here rather than putting it back in the cache.
        self.storage.stat_outputs.push(output);
    }

    #[inline(never)]
    #[expect(unsafe_code)]
    fn finish_xattr(&mut self, id: Id, outcome: Outcome, handler: &mut impl Handler) {
        let Operation::Xattr(mut output) = self.take_operation(id) else {
            corrupt_table()
        };

        let result = outcome.result();
        if let Ok(n) = result
            && !output.spare_capacity_mut().is_empty()
        {
            // SAFETY: With nonzero size Linux copies the entire value
            // or fails with ERANGE. Size-only queries copy nothing.
            unsafe { output.advance_mut(n) };
        }
        handler.xattr(&mut Ring(self), id, result, output);
    }

    #[inline(never)]
    fn finish_change(
        &mut self,
        id: Id,
        outcome: Outcome,
        second: Links,
        handler: &mut impl Handler,
        entered: &mut Result<(), RingError>,
    ) {
        self.unlink_file(second, entered);
        handler.completed(&mut Ring(self), id, outcome.unit());
    }

    #[inline(never)]
    #[expect(unsafe_code)]
    fn finish_readv(&mut self, id: Id, outcome: Outcome, handler: &mut impl Handler) {
        let Operation::Readv(mut buffers) = self.take_operation(id) else {
            corrupt_table()
        };

        let result = outcome.result();
        // SAFETY: READV fills the submitted spare regions in order.
        unsafe { data::finish_read(&mut buffers, result) };
        handler.readv(&mut Ring(self), id, result, buffers);
    }

    #[inline(never)]
    fn finish_madvise(&mut self, id: Id, outcome: Outcome, handler: &mut impl Handler) {
        let Operation::Madvise(mapping) = self.take_operation(id) else {
            corrupt_table()
        };
        handler.advised(&mut Ring(self), id, outcome.unit(), mapping);
    }

    #[inline(never)]
    fn finish_receive(&mut self, id: Id, res: i32, flags: u32, handler: &mut impl Handler) {
        let Operation::Receive(pool) = self.take_operation(id) else {
            corrupt_table()
        };
        pool.end();
        if let Some(batch) = pool.take_received(res, flags) {
            handler.received(&mut Ring(self), id, batch);
        }
        let end = |n| {
            if n == 0 {
                ReceiveEnd::Eof
            } else {
                ReceiveEnd::Rearm
            }
        };
        let result = if res == -Errno::NOBUFS.raw_os_error() {
            Ok(ReceiveEnd::Exhausted)
        } else {
            Outcome::untimed(res).result().map(end)
        };
        handler.ended(&mut Ring(self), id, result);
    }

    #[inline(never)]
    fn finish_send_buffer(&mut self, id: Id, outcome: Outcome, handler: &mut impl Handler) {
        let Operation::SendMsgBuffer(buffer) = self.take_operation(id) else {
            corrupt_table()
        };
        // Build the large message in place. Naming it first adds a copy.
        handler.sent_msg(
            &mut Ring(self),
            id,
            outcome.result(),
            Message {
                buffer,
                ..Message::default()
            },
        );
    }

    #[inline(never)]
    fn finish_sendmsg(&mut self, id: Id, outcome: Outcome, handler: &mut impl Handler) {
        let Operation::SendMsg(request) = self.take_operation(id) else {
            corrupt_table()
        };
        request.finish_send(&mut Ring(self), handler, id, outcome.result());
    }

    #[inline(never)]
    fn finish_recvmsg(&mut self, id: Id, outcome: Outcome, handler: &mut impl Handler) {
        let Operation::RecvMsg(request) = self.take_operation(id) else {
            corrupt_table()
        };
        request.finish_recv(&mut Ring(self), handler, id, outcome.result());
    }

    /// Match private timers and failed linked cancellations to a live generation.
    #[cold]
    #[inline(never)]
    fn private_completed(
        &mut self,
        key: OperationKey,
        res: i32,
        handler: &mut impl Handler,
        entered: &mut Result<(), RingError>,
    ) {
        let tag = key.0;
        let key = OperationKey(tag & !OperationKey::LINK_CANCEL);
        let Some(slot) = self
            .slots
            .get_mut(key.index())
            .filter(|slot| slot.key == key)
        else {
            return;
        };
        if tag & OperationKey::LINK_CANCEL == OperationKey::LINK_CANCEL {
            // The predecessor CQE can precede task work that starts its successor.
            if res == -Errno::NOENT.raw_os_error() {
                self.pending_cancels.push((key, tag));
            }
            return;
        }
        let waiting = slot.timer == Timer::AwaitingCause;
        let failed = [Errno::ALREADY, Errno::NOENT].map(|e| -e.raw_os_error());
        if !waiting && failed.contains(&res) {
            // The request is still running. A worker thread can be starting
            // it, and Linux cannot cancel it at that moment. Ask again.
            self.pending_cancels.push((key, key.timer()));
        }
        slot.timer = if res == -Errno::TIME.raw_os_error() {
            Timer::Expired
        } else {
            Timer::None
        };
        if waiting {
            self.dispatch(key, canceled_result(), handler, entered);
        }
    }
}

#[inline]
fn canceled_result() -> CommandResult {
    CommandResult {
        result: -Errno::CANCELED.raw_os_error(),
        flags: 0,
        extra: [0; 2],
    }
}

// Keep the CQE and timer cause together. Decode only in the selected
// operation's completion path, never for a device status or notification.
#[derive(Clone, Copy)]
struct Outcome {
    res: i32,
    timer: Timer,
}

impl Outcome {
    fn untimed(res: i32) -> Self {
        Self {
            res,
            timer: Timer::None,
        }
    }

    #[inline]
    fn unit(self) -> Result<(), OperationError> {
        self.result().map(drop)
    }

    #[inline]
    fn result(self) -> Result<usize, OperationError> {
        if self.res < 0 {
            Err(self.error())
        } else {
            Ok(self.res as usize)
        }
    }

    #[cold]
    #[inline]
    fn error(self) -> OperationError {
        if self.res == -Errno::CANCELED.raw_os_error() && self.timer == Timer::Expired {
            OperationError::TimedOut
        } else {
            Errno::from_raw_os_error(self.res.wrapping_neg()).into()
        }
    }

    /// # Safety
    /// Consume a descriptor-producing (not direct) CQE exactly once.
    #[expect(unsafe_code)]
    unsafe fn owned_fd(self) -> Result<OwnedFd, OperationError> {
        // SAFETY: Linux installed a fresh process descriptor on success.
        self.result()
            .map(|fd| unsafe { OwnedFd::from_raw_fd(fd as i32) })
    }
}

/// What the release of a zero-copy payload says about its bytes.
#[inline]
fn transfer_result(usage: bool, cqe: &CommandResult) -> SendUsage {
    if !usage || cqe.flags & IoringCqeFlags::NOTIF.bits() == 0 {
        return SendUsage::Unknown;
    }
    // The copied bit occupies the sign bit. Never decode it as errno.
    match cqe.result {
        0 => SendUsage::ZeroCopy,
        IORING_NOTIF_USAGE_ZC_COPIED => SendUsage::Copied,
        _ => SendUsage::Unknown,
    }
}

/// The operation table contradicts itself. Unwinding could release memory
/// that Linux still uses, and a function that cannot unwind does not.
#[cold]
#[inline(never)]
extern "C" fn corrupt_table() -> ! {
    panic!("operation table is corrupt")
}

impl Drop for RingState {
    #[expect(
        unsafe_code,
        reason = "cancel operations and claim undispatched descriptors"
    )]
    fn drop(&mut self) {
        if self.active == 0 {
            return;
        }
        // A custom command destructor can panic. If it unwinds through
        // teardown, leak the remaining slots rather than dropping owners
        // that the kernel may still be using.
        let mut slots = std::mem::ManuallyDrop::new(std::mem::take(&mut self.slots));
        for key in self.queue.discard_pending() {
            // Cancellations and timers have no slot.
            if key != 0
                && let Some(slot) = slots.get_mut(OperationKey(key).index())
            {
                let op = std::mem::replace(&mut slot.op, Operation::Vacant);
                if let Operation::Owned(pending) | Operation::Send(_, Payload::Owned(pending)) = op
                {
                    pending.cancel_without_result();
                }
                self.active -= 1;
            }
        }
        if self.active == 0 {
            drop(std::mem::ManuallyDrop::into_inner(slots));
            return;
        }
        let mut cancel = io_uring_sync_cancel_reg::default();
        cancel.flags = IoringAsyncCancelFlags::ANY | IoringAsyncCancelFlags::ALL;
        cancel.timeout.tv_nsec = 1_000_000;
        // SAFETY: Valid cancel-all record for this private ring. Cancellation
        // alone does not release memory. Only a terminal CQE does.
        unsafe {
            let _ = io_uring_register(
                self.queue.fd(),
                IoringRegisterOp::RegisterSyncCancel,
                std::ptr::from_ref(&cancel).cast(),
                1,
            );
        }
        // Re-enter after making space for completions in the overflow list.
        loop {
            let _ = self.queue.enter(Wait::Poll);
            let mut drained = false;
            while let Some((key, res, flags, extra)) = self.queue.pop() {
                drained = true;
                let Some(slot) = slots.get_mut(OperationKey(key).index()) else {
                    continue;
                };
                if slot.key.0 != key {
                    continue;
                }
                if matches!(slot.op, Operation::Install(_)) {
                    // SAFETY: This undispatched descriptor CQE owns its fd,
                    // including when MORE keeps the listener active.
                    drop(unsafe { Outcome::untimed(res).owned_fd() });
                }
                if flags & IoringCqeFlags::MORE.bits() != 0 {
                    if let Operation::Send(stage, Payload::Owned(pending)) = &mut slot.op {
                        pending.accepted = res;
                        *stage = SendStage::Releasing { usage: false };
                    }
                    continue;
                }
                match std::mem::replace(&mut slot.op, Operation::Vacant) {
                    Operation::Owned(pending)
                    | Operation::Send(SendStage::Sending, Payload::Owned(pending)) => {
                        drop(pending.complete(Outcome::untimed(res), flags, extra))
                    }
                    Operation::Send(SendStage::Releasing { .. }, Payload::Owned(pending)) => {
                        drop(pending.release())
                    }
                    Operation::RecvMsg(request) if res >= 0 => request.discard_rights(),
                    _ => {}
                }
            }
            if !drained {
                break;
            }
        }
        // An ambiguous cancellation already released its input. All other
        // unresolved requests must remain pinned even after ring close.
        for slot in slots.iter_mut() {
            let op = std::mem::replace(&mut slot.op, Operation::Vacant);
            if slot.timer != Timer::AwaitingCause {
                std::mem::forget(op);
            } else if let Operation::Owned(pending) = op {
                pending.cancel_without_result();
            }
        }
        drop(std::mem::ManuallyDrop::into_inner(slots));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Ignore;
    impl Handler for Ignore {}

    #[test]
    fn drop_returns_an_owner_when_only_the_timer_cause_is_missing() {
        let mut ring = Ring::new(2).unwrap();
        let (plan, mut receipt) = receipt::nop().split();
        let id = executor::admit(
            &mut ring,
            plan.unwrap(),
            Some(op::Limit::Relative(std::time::Duration::from_secs(1))),
        )
        .unwrap();
        // Model the primary CQE arriving first without relying on kernel ordering.
        ring.0.queue.discard_pending().for_each(drop);
        ring.0
            .dispatch(id.key, canceled_result(), &mut Ignore, &mut Ok(()));
        assert_eq!(ring.cancel(id), Ok(CancelStatus::TooLate));
        assert!(ring.cancel_pending(id).unwrap());
        assert!(receipt.get().is_none());
        drop(ring);
        assert_eq!(receipt.try_take(), Some(Err(OperationError::Canceled)));
    }

    #[test]
    fn a_slot_is_abandoned_after_its_last_generation() {
        let mut ring = Ring::new(4).unwrap();
        let first = ring.nop().unwrap();
        ring.wait(&mut Ignore).unwrap();
        ring.0.slots[first.index()].key.0 |= (i32::MAX as u64) << 32;

        let last = ring.nop().unwrap();
        assert_eq!(last.index(), first.index());
        ring.wait(&mut Ignore).unwrap();
        assert!(ring.is_idle());
        assert_eq!(ring.cancel(last), Ok(CancelStatus::TooLate));

        for _ in 0..2 {
            assert_ne!(ring.nop().unwrap().index(), last.index());
        }
        while !ring.is_idle() {
            ring.wait(&mut Ignore).unwrap();
        }
    }
}
