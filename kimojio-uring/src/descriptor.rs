// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Operations that do not borrow application storage.

#![forbid(unsafe_code)]

use crate::op::{self, Request, Single};
use crate::{
    File, Id, InvalidRequest, Operation, Resources, Ring, RingError, RingState, SubmitError,
    raw::Submission,
};
use rustix::event::PollFlags;
use rustix::fd::BorrowedFd;
use rustix::fs::{Advice, FallocateFlags};
use rustix::io_uring::{IoringOp, IoringSqeFlags, SpliceFlags, io_uring_ptr, io_uring_sqe};
use rustix::net::{
    self, AddressFamily, Protocol, Shutdown, SocketAddrAny, SocketFlags, SocketType,
    addr::SocketAddrArg,
};

/// A single descriptor operation without a caller-owned payload.
#[derive(Debug)]
#[non_exhaustive]
pub enum Control {
    Nop,
    Socket(AddressFamily, SocketType, Option<Protocol>),
    Accept(File),
    Shutdown(File, Shutdown),
    Poll(File, PollFlags),
    Splice {
        input: File,
        input_offset: Option<u64>,
        output: File,
        output_offset: Option<u64>,
        len: u32,
        flags: rustix::pipe::SpliceFlags,
    },
    Allocate(File, FallocateFlags, u64, u64),
    SyncRange(File, u64, u32, u32),
    Advise(File, u64, u32, Advice),
}

/// A no-op, without a ring-wide drain.
pub fn nop() -> Request<Control> {
    Request(Control::Nop)
}

/// Create a close-on-exec socket.
pub fn socket(
    domain: AddressFamily,
    kind: SocketType,
    protocol: Option<Protocol>,
) -> Request<Control> {
    Request(Control::Socket(domain, kind, protocol))
}

/// Accept a single connection.
pub fn accept(file: File) -> Request<Control> {
    Request(Control::Accept(file))
}

/// The destination returned intact if connection admission fails.
#[derive(Debug)]
pub struct Connect {
    pub file: File,
    pub address: SocketAddrAny,
}

/// Connect to an owned socket address.
pub fn connect(file: File, address: SocketAddrAny) -> Request<Connect> {
    Request(Connect { file, address })
}

impl Single for Connect {
    fn file(&self) -> Option<File> {
        Some(self.file)
    }

    #[inline(always)]
    fn prepare_sqe(
        &mut self,
        state: &RingState,
        sqe: &mut io_uring_sqe,
    ) -> Result<(), SubmitError> {
        op::control(state, sqe, self.file, IoringOp::Connect)
    }

    #[inline(always)]
    fn into_operation(self, submission: &mut Submission, storage: &mut Resources) -> Operation {
        let address = storage.scratch.write(self.address);
        submission.entry.off_or_addr2.off = u64::from(address.addr_len());
        submission.entry.addr_or_splice_off_in.addr =
            io_uring_ptr::new(address.as_mut_ptr().cast());
        Operation::Connect
    }
}

/// Shut down one or both directions of a socket.
pub fn shutdown(file: File, how: Shutdown) -> Request<Control> {
    Request(Control::Shutdown(file, how))
}

/// Wait once for readiness.
pub fn poll_fd(file: File, interest: PollFlags) -> Request<Control> {
    Request(Control::Poll(file, interest))
}

/// Transfer up to `len` bytes. At least one endpoint must be a pipe.
/// Linux can block a worker before arming a linked timer. Submission
/// rejects `timeout` and `deadline` on splice, but ordinary links work.
pub fn splice(
    input: File,
    input_offset: Option<u64>,
    output: File,
    output_offset: Option<u64>,
    len: u32,
    flags: rustix::pipe::SpliceFlags,
) -> Request<Control> {
    Request(Control::Splice {
        input,
        input_offset,
        output,
        output_offset,
        len,
        flags,
    })
}

/// Allocate or modify a file range.
pub fn fallocate(file: File, flags: FallocateFlags, offset: u64, len: u64) -> Request<Control> {
    Request(Control::Allocate(file, flags, offset, len))
}

/// Request writeback of a range. Not a durability barrier.
pub fn sync_file_range(file: File, offset: u64, len: u32, flags: u32) -> Request<Control> {
    Request(Control::SyncRange(file, offset, len, flags))
}

/// Hint how a file range will be accessed.
pub fn fadvise(file: File, offset: u64, len: u32, advice: Advice) -> Request<Control> {
    Request(Control::Advise(file, offset, len, advice))
}

pub(super) fn socket_entry(
    domain: AddressFamily,
    kind: SocketType,
    protocol: Option<Protocol>,
) -> io_uring_sqe {
    let mut sqe = io_uring_sqe {
        opcode: IoringOp::Socket,
        fd: domain.as_raw().into(),
        ..Default::default()
    };
    sqe.off_or_addr2.off = u64::from(kind.as_raw() | SocketFlags::CLOEXEC.bits());
    sqe.len.len = protocol.map_or(0, |p| p.as_raw().get());
    sqe
}

pub(super) fn connect_address(sqe: &mut io_uring_sqe, address: &SocketAddrAny) {
    sqe.addr_or_splice_off_in.addr = io_uring_ptr::new(address.as_ptr().cast_mut().cast());
    sqe.off_or_addr2.off = address.addr_len().into();
}

pub(super) fn accept_entry() -> io_uring_sqe {
    let mut sqe = op::entry(IoringOp::Accept);
    sqe.op_flags.accept_flags = SocketFlags::CLOEXEC;
    sqe
}

pub(super) fn shutdown_entry(how: Shutdown) -> io_uring_sqe {
    let mut sqe = op::entry(IoringOp::Shutdown);
    sqe.len.len = how as u32;
    sqe
}

pub(super) fn allocation(mode: u32, offset: u64, len: u64) -> io_uring_sqe {
    let mut sqe = op::entry(IoringOp::Fallocate);
    sqe.off_or_addr2.off = offset;
    sqe.addr_or_splice_off_in.splice_off_in = len;
    sqe.len.len = mode;
    sqe
}

pub(super) fn sync_range(offset: u64, len: u32, flags: u32) -> io_uring_sqe {
    let mut sqe = op::entry(IoringOp::SyncFileRange);
    sqe.off_or_addr2.off = offset;
    sqe.len.len = len;
    sqe.op_flags.sync_range_flags = flags;
    sqe
}

pub(super) fn advise(offset: u64, len: u32, advice: Advice) -> io_uring_sqe {
    let mut sqe = op::entry(IoringOp::Fadvise);
    sqe.off_or_addr2.off = offset;
    sqe.len.len = len;
    sqe.op_flags.fadvise_advice = advice;
    sqe
}

impl Single for Control {
    #[inline(always)]
    fn prepare_sqe(
        &mut self,
        state: &RingState,
        sqe: &mut io_uring_sqe,
    ) -> Result<(), SubmitError> {
        match *self {
            Self::Nop => *sqe = op::entry(IoringOp::Nop),
            Self::Socket(domain, kind, protocol) => *sqe = socket_entry(domain, kind, protocol),
            Self::Poll(file, interest) => {
                op::control(state, sqe, file, IoringOp::PollAdd)?;
                sqe.op_flags.poll_events = u16::from_ne_bytes(interest.bits().to_ne_bytes());
            }
            Self::Accept(file) => {
                *sqe = accept_entry();
                state.files.prepare_sqe(file, sqe)?;
            }
            Self::Shutdown(file, how) => {
                *sqe = shutdown_entry(how);
                state.files.prepare_sqe(file, sqe)?;
            }
            Self::Allocate(file, flags, offset, len) => {
                *sqe = allocation(flags.bits(), offset, len);
                state.files.prepare_sqe(file, sqe)?;
            }
            Self::SyncRange(file, offset, len, flags) => {
                *sqe = sync_range(offset, len, flags);
                state.files.prepare_sqe(file, sqe)?;
            }
            Self::Advise(file, offset, len, advice) => {
                *sqe = advise(offset, len, advice);
                state.files.prepare_sqe(file, sqe)?;
            }
            Self::Splice {
                input,
                input_offset,
                output,
                output_offset,
                len,
                flags,
            } => {
                op::control(state, sqe, output, IoringOp::Splice)?;
                let mut source = io_uring_sqe::default();
                state.files.prepare_sqe(input, &mut source)?;
                if [input_offset, output_offset]
                    .into_iter()
                    .flatten()
                    .any(|n| n > i64::MAX as u64)
                {
                    return Err(SubmitError::Invalid(InvalidRequest::InvalidOffset));
                }
                sqe.splice_fd_in_or_file_index_or_addr_len.splice_fd_in = source.fd;
                sqe.addr_or_splice_off_in.splice_off_in = input_offset.unwrap_or(u64::MAX);
                sqe.off_or_addr2.off = output_offset.unwrap_or(u64::MAX);
                sqe.len.len = len;
                let mut flags = SpliceFlags::from_bits_retain(flags.bits());
                // Only the file table can decide how Linux interprets the input fd.
                flags.set(
                    SpliceFlags::FD_IN_FIXED,
                    source.flags.contains(IoringSqeFlags::FIXED_FILE),
                );
                sqe.op_flags.splice_flags = flags;
            }
        }
        Ok(())
    }

    #[inline(always)]
    fn file(&self) -> Option<File> {
        match *self {
            Self::Nop | Self::Socket(..) => None,
            Self::Accept(file)
            | Self::Shutdown(file, _)
            | Self::Poll(file, _)
            | Self::Splice { output: file, .. }
            | Self::Allocate(file, ..)
            | Self::SyncRange(file, ..)
            | Self::Advise(file, ..) => Some(file),
        }
    }

    #[inline(always)]
    fn second_file(&self) -> Option<File> {
        match self {
            Self::Splice { input, .. } => Some(*input),
            _ => None,
        }
    }

    #[inline(always)]
    fn into_operation(self, _: &mut Submission, _: &mut Resources) -> Operation {
        match self {
            Self::Nop | Self::Allocate(..) | Self::SyncRange(..) | Self::Advise(..) => {
                Operation::Unit
            }
            Self::Socket(..) => Operation::Install(crate::Install::Open),
            Self::Poll(..) => Operation::Poll,
            Self::Accept(_) => Operation::Install(crate::Install::Accept),
            Self::Shutdown(..) => Operation::Shutdown,
            Self::Splice { .. } => Operation::Splice(crate::Links::NONE),
        }
    }
}

impl<S: std::borrow::BorrowMut<crate::RingState>> Ring<S> {
    /// Submit a no-op. [`crate::Handler::completed`] reports its result.
    /// This does not order or drain surrounding requests.
    pub fn nop(&mut self) -> Result<Id, SubmitError> {
        self.submit(crate::op::nop()).map_err(|(e, _)| e)
    }

    /// Create a close-on-exec socket. [`crate::Handler::opened`] receives
    /// the descriptor. Attach it before using `bind` or `listen`.
    pub fn socket(
        &mut self,
        domain: AddressFamily,
        kind: SocketType,
        protocol: Option<Protocol>,
    ) -> Result<Id, SubmitError> {
        self.submit(crate::op::socket(domain, kind, protocol))
            .map_err(|(e, _)| e)
    }

    /// Bind an attached socket synchronously, before promotion. Linux 6.6
    /// cannot submit bind or listen through io_uring.
    pub fn bind(&self, file: File, address: &impl SocketAddrArg) -> Result<(), RingError> {
        Ok(net::bind(self.setup_fd(file)?, address)?)
    }

    /// Start listening synchronously on an attached socket. The same handle
    /// can then be used for either form of accept.
    pub fn listen(&self, file: File, backlog: i32) -> Result<(), RingError> {
        Ok(net::listen(self.setup_fd(file)?, backlog)?)
    }

    /// Resolve a process descriptor for synchronous socket setup.
    fn setup_fd(&self, file: File) -> Result<BorrowedFd<'_>, RingError> {
        self.state()
            .files
            .ordinary_fd(file)
            .map_err(|err| match err {
                crate::files::FileLookupError::InvalidFile => RingError::InvalidFile,
                crate::files::FileLookupError::RequiresOrdinaryFile => {
                    RingError::RequiresOrdinarySocket
                }
            })
    }

    /// Wait once for descriptor readiness without consuming data. Use
    /// [`Self::cancel`] to stop waiting. Errors and hangups are also reported.
    pub fn poll_fd(&mut self, file: File, interest: PollFlags) -> Result<Id, SubmitError> {
        self.submit(crate::op::poll_fd(file, interest))
            .map_err(|(e, _)| e)
    }

    /// Transfer up to `len` bytes without a userspace buffer. At least one
    /// endpoint must be a pipe. Use `None` for pipes and current file positions.
    /// A supplied offset leaves the descriptor's file position unchanged.
    /// Closing either handle requests cancellation of the same operation.
    pub fn splice(
        &mut self,
        input: File,
        input_offset: Option<u64>,
        output: File,
        output_offset: Option<u64>,
        len: u32,
        flags: rustix::pipe::SpliceFlags,
    ) -> Result<Id, SubmitError> {
        self.submit(crate::op::splice(
            input,
            input_offset,
            output,
            output_offset,
            len,
            flags,
        ))
        .map_err(|(e, _)| e)
    }
}
