// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::{
    File, Handler, Id, Operation, Resources, Ring, RingState, SubmitError, Submitter,
    raw::Submission,
};
use crate::op::{self, Request, Single};
use crate::stable::Stable;
use crate::{InvalidRequest, OperationError};
use rustix::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use rustix::io_uring::{IoringOp, MsgHdr, io_uring_ptr, io_uring_sqe, iovec};
use rustix::net::addr::SocketAddrStorage;
use rustix::net::{RecvFlags, ReturnFlags, SendFlags, SocketAddrAny};
use std::mem;
use std::ptr::null_mut;
use zerocopy::{FromBytes, Immutable, IntoBytes};

const SCM_MAX_FD: usize = 253;

/// One payload with an optional destination (send) or source (receive).
/// Only Unix `SCM_RIGHTS` is exposed. Dropping the message closes its rights.
#[derive(Debug, Default)]
pub struct Message {
    pub buffer: Vec<u8>,
    pub address: Option<SocketAddrAny>,
    pub rights: Vec<OwnedFd>,
}

/// One owned message, including any descriptors.
#[derive(Debug)]
pub struct SendMessage {
    pub file: File,
    pub message: Message,
}

/// Send a message with optional address and rights.
pub fn sendmsg(file: File, message: Message) -> Request<SendMessage> {
    Request(SendMessage { file, message })
}

impl Single for SendMessage {
    fn file(&self) -> Option<File> {
        Some(self.file)
    }

    #[inline(always)]
    fn prepare_sqe(
        &mut self,
        state: &RingState,
        sqe: &mut io_uring_sqe,
    ) -> Result<(), SubmitError> {
        SendRef(self.file, &mut self.message).prepare_sqe(state, sqe)
    }

    #[inline(always)]
    fn into_operation(mut self, submission: &mut Submission, storage: &mut Resources) -> Operation {
        SendRef(self.file, &mut self.message).into_operation(submission, storage)
    }
}

// The owned description and the convenience method both admit the message
// in place. A refusal needs neither to move it nor to rebuild its address.
struct SendRef<'a>(File, &'a mut Message);

impl Single for SendRef<'_> {
    fn file(&self) -> Option<File> {
        Some(self.0)
    }

    #[inline(always)]
    fn prepare_sqe(
        &mut self,
        state: &RingState,
        sqe: &mut io_uring_sqe,
    ) -> Result<(), SubmitError> {
        op::control(state, sqe, self.0, IoringOp::Sendmsg)?;
        if self.1.rights.len() > SCM_MAX_FD {
            return Err(SubmitError::Invalid(InvalidRequest::TooManyRights));
        }
        sqe.op_flags.send_flags = SendFlags::NOSIGNAL;
        Ok(())
    }

    #[inline(always)]
    fn into_operation(self, submission: &mut Submission, storage: &mut Resources) -> Operation {
        let message = self.1;
        let mut buffer = mem::take(&mut message.buffer);
        let header = storage
            .scratch
            .write(Header::new(buffer.as_mut_ptr(), buffer.len()));
        // Even an empty rights vector can carry a caller-owned allocation.
        let op = if message.address.is_some() || message.rights.capacity() != 0 {
            let data = storage.messages.pop().unwrap_or_else(Storage::new);
            let (pending, ()) = Stable::prepare(data, |data| {
                data.message.buffer = buffer;
                data.message.rights = mem::take(&mut message.rights);
                data.message.address = message.address.take();
                data.prepare_send(&mut header.msg);
            });
            Operation::SendMsg(pending)
        } else {
            Operation::SendMsgBuffer(buffer)
        };
        header.stage(&mut submission.entry);
        op
    }
}

/// Destination and control capacity for a received message.
#[derive(Debug)]
pub struct RecvMessage {
    pub file: File,
    pub buffer: Vec<u8>,
    pub max_rights: usize,
}

/// Receive one message with space for up to `max_rights` descriptors.
pub fn recvmsg(file: File, buffer: Vec<u8>, max_rights: usize) -> Request<RecvMessage> {
    Request(RecvMessage {
        file,
        buffer,
        max_rights,
    })
}

impl Single for RecvMessage {
    fn file(&self) -> Option<File> {
        Some(self.file)
    }

    #[inline(always)]
    fn prepare_sqe(
        &mut self,
        state: &RingState,
        sqe: &mut io_uring_sqe,
    ) -> Result<(), SubmitError> {
        op::control(state, sqe, self.file, IoringOp::Recvmsg)?;
        if self.max_rights > SCM_MAX_FD {
            return Err(SubmitError::Invalid(InvalidRequest::TooManyRights));
        }
        if self.buffer.len() == self.buffer.capacity() {
            return Err(SubmitError::Invalid(InvalidRequest::NoSpareCapacity));
        }
        sqe.op_flags.recv_flags = RecvFlags::CMSG_CLOEXEC;
        Ok(())
    }
    #[inline(always)]
    fn into_operation(self, submission: &mut Submission, storage: &mut Resources) -> Operation {
        let data = storage.messages.pop().unwrap_or_else(Storage::new);
        let (pending, ()) = Stable::prepare(data, |data| {
            data.message.buffer = self.buffer;
            let spare = data.message.buffer.spare_capacity_mut();
            data.header = Header::new(
                spare.as_mut_ptr().cast(),
                spare.len().min(i32::MAX as usize),
            );
            data.header.msg.msg_name = (&raw mut data.source).cast();
            data.header.msg.msg_namelen = size_of::<SocketAddrStorage>() as _;
            if self.max_rights != 0 {
                resize_control(&mut data.control, self.max_rights);
                data.header.msg.msg_control = data.control.as_mut_ptr().cast();
                data.header.msg.msg_controllen = rights_len(self.max_rights);
            }
            data.header.stage(&mut submission.entry);
        });
        Operation::RecvMsg(pending)
    }
}

impl<S: std::borrow::BorrowMut<crate::RingState>> Ring<S> {
    /// Send one message, using the connected peer if no address is supplied.
    /// Up to 253 owned descriptors can accompany a Unix message. Include at
    /// least one byte on Unix streams. See [`crate::Handler::sent_msg`].
    #[allow(clippy::result_large_err)] // Return the caller's message without allocating on rejection.
    #[inline]
    pub fn sendmsg(
        &mut self,
        file: File,
        mut message: Message,
    ) -> Result<Id, (SubmitError, Message)> {
        match self.submit(Request(SendRef(file, &mut message))) {
            Ok(id) => Ok(id),
            Err((error, _)) => Err((error, message)),
        }
    }

    /// Receive once into the spare capacity of `buffer`. `max_rights` reserves
    /// control space for 0..=253 Unix descriptors. Other socket options (e.g.
    /// credentials) can consume this space too. Unknown records are skipped;
    /// Linux `SCM_PIDFD` descriptors are closed, not returned. See
    /// [`crate::Handler::received_msg`] for truncation and cancellation.
    pub fn recvmsg(
        &mut self,
        file: File,
        buffer: Vec<u8>,
        max_rights: usize,
    ) -> Result<Id, (SubmitError, Vec<u8>)> {
        self.submit(crate::op::recvmsg(file, buffer, max_rights))
            .map_err(|(e, r)| (e, r.0.buffer))
    }
}

pub(super) fn empty_header() -> MsgHdr {
    MsgHdr {
        msg_name: null_mut(),
        msg_namelen: 0,
        msg_iov: null_mut(),
        msg_iovlen: 0,
        msg_control: null_mut(),
        msg_controllen: 0,
        msg_flags: RecvFlags::empty(),
    }
}

struct Header {
    msg: MsgHdr,
    iov: iovec,
}

impl Header {
    #[inline]
    fn new(base: *mut u8, len: usize) -> Self {
        Self {
            msg: empty_header(),
            iov: iovec {
                iov_base: base.cast(),
                iov_len: len,
            },
        }
    }

    #[inline]
    fn stage(&mut self, sqe: &mut io_uring_sqe) {
        self.msg.msg_iov = &raw mut self.iov;
        self.msg.msg_iovlen = 1;
        sqe.addr_or_splice_off_in.addr = io_uring_ptr::new((&raw mut self.msg).cast());
        sqe.len.len = 1;
    }
}

// Linux writes the receive header and source, and can still read send control
// data after enter. The slot holds the stable owner until the terminal CQE.
pub(super) type Pending = Stable<Storage>;

pub(super) struct Storage {
    header: Header,
    source: SocketAddrStorage,
    control: Vec<usize>,
    message: Message,
}

impl Storage {
    #[cold]
    fn new() -> Box<Self> {
        Box::new(Storage {
            header: Header::new(std::ptr::null_mut(), 0),
            source: SocketAddrStorage::zeroed(),
            control: Vec::new(),
            message: Message::default(),
        })
    }
}

impl Pending {
    #[inline(always)]
    pub(super) fn finish_send(
        self,
        submit: &mut Submitter<'_>,
        handler: &mut impl Handler,
        id: Id,
        result: Result<usize, OperationError>,
    ) {
        let mut data = self.into_box();
        let message = mem::take(&mut data.message);
        submit.0.storage.messages.push(data);
        handler.sent_msg(submit, id, result, message);
    }

    #[inline(always)]
    pub(super) fn finish_recv(
        self,
        submit: &mut Submitter<'_>,
        handler: &mut impl Handler,
        id: Id,
        result: Result<usize, OperationError>,
    ) {
        let mut data = self.into_box();
        let mut buffer = mem::take(&mut data.message.buffer);
        let mut address = None;
        let mut rights = Vec::new();
        let mut flags = ReturnFlags::empty();
        if let Ok(n) = result {
            let len = data.header.msg.msg_namelen as usize;
            if (size_of::<libc::sa_family_t>()..=size_of::<SocketAddrStorage>()).contains(&len) {
                // SAFETY: A successful receive returned a complete kernel address.
                address =
                    Some(unsafe { SocketAddrAny::read(&data.source, data.header.msg.msg_namelen) });
            }
            if data.header.msg.msg_controllen != 0 {
                data.take_rights(Some(&mut rights));
            }
            assert!(n <= data.header.iov.iov_len);
            // SAFETY: Without input MSG_TRUNC, n counts only initialized bytes.
            unsafe { buffer.set_len(buffer.len() + n) };
            flags = ReturnFlags::from_bits_retain(data.header.msg.msg_flags.bits());
        }
        submit.0.storage.messages.push(data);
        handler.received_msg(
            submit,
            id,
            result,
            Message {
                buffer,
                address,
                rights,
            },
            flags,
        );
    }

    pub(super) fn discard_rights(self) {
        self.into_box().take_rights(None);
    }
}

// Native Linux cmsghdr. The kernel uses a word-sized length even when the
// libc wrapper exposes a narrower field and padding.
#[repr(C)]
#[derive(FromBytes, IntoBytes, Immutable)]
struct ControlHeader {
    len: usize,
    level: i32,
    kind: i32,
}

// Advertise CMSG_LEN, not CMSG_SPACE. Alignment padding can fit another fd.
pub(super) const fn rights_len(count: usize) -> usize {
    size_of::<ControlHeader>() + count * size_of::<RawFd>()
}

#[inline]
fn resize_control(control: &mut Vec<usize>, count: usize) {
    let words = rights_len(count).div_ceil(size_of::<usize>());
    if control.len() < words {
        control.resize(words, 0);
    }
}

pub(super) fn encode_rights(control: &mut [usize], fds: impl ExactSizeIterator<Item = RawFd>) {
    let header = ControlHeader {
        len: rights_len(fds.len()),
        level: libc::SOL_SOCKET,
        kind: libc::SCM_RIGHTS,
    };
    let (prefix, payload) =
        control.as_mut_bytes()[..header.len].split_at_mut(size_of::<ControlHeader>());
    prefix.copy_from_slice(header.as_bytes());
    let (slots, _) = payload.as_chunks_mut::<{ size_of::<RawFd>() }>();
    for (dst, fd) in slots.iter_mut().zip(fds) {
        *dst = fd.to_ne_bytes();
    }
}

impl Storage {
    fn prepare_send(&mut self, header: &mut MsgHdr) {
        if !self.message.rights.is_empty() {
            resize_control(&mut self.control, self.message.rights.len());
            encode_rights(
                &mut self.control,
                self.message.rights.iter().map(AsRawFd::as_raw_fd),
            );
            header.msg_control = self.control.as_mut_ptr().cast();
            header.msg_controllen = rights_len(self.message.rights.len());
        }
        if let Some(addr) = &mut self.message.address {
            header.msg_namelen = addr.addr_len();
            header.msg_name = addr.as_mut_ptr().cast();
        }
    }

    /// Called once per successful receive, including undispatched CQEs.
    fn take_rights(&mut self, mut rights: Option<&mut Vec<OwnedFd>>) {
        // SAFETY: A successful recvmsg replaced msg_controllen with the
        // returned extent. Ignore old records beyond it in recycled storage.
        // Dispatch and teardown consume the same pending owner exclusively.
        unsafe {
            take_descriptors(&self.control, self.header.msg.msg_controllen, |kind, fd| {
                if kind == libc::SCM_RIGHTS
                    && let Some(out) = &mut rights
                {
                    out.push(fd);
                }
            });
        }
    }
}

/// Claim every descriptor installed by Linux, including pidfds.
///
/// # Safety
/// Every complete rights or pidfd record in the first `len` bytes must
/// come from this receive and contain only fresh, unclaimed descriptors.
/// Use the returned control length for reused storage. A zeroed suffix
/// is also valid because it cannot start another complete record.
pub(super) unsafe fn take_descriptors(
    words: &[usize],
    len: usize,
    mut claim: impl FnMut(i32, OwnedFd),
) {
    let bytes = words.as_bytes();
    decode_descriptors(&bytes[..len.min(bytes.len())], |kind, raw| {
        // SAFETY: The caller supplies unclaimed kernel records. The decoder
        // visits each complete, nonnegative descriptor exactly once.
        claim(kind, unsafe { OwnedFd::from_raw_fd(raw) });
    });
}

fn decode_descriptors(mut bytes: &[u8], mut visit: impl FnMut(i32, RawFd)) {
    // Linux uapi, not yet exported on all libc targets.
    const SCM_PIDFD: i32 = 4;
    while let Ok((header, _)) = ControlHeader::read_from_prefix(bytes) {
        let Some(payload) = bytes.get(size_of::<ControlHeader>()..header.len) else {
            break;
        };
        if header.level == libc::SOL_SOCKET && matches!(header.kind, libc::SCM_RIGHTS | SCM_PIDFD) {
            for &fd in payload.as_chunks::<{ size_of::<RawFd>() }>().0 {
                let raw = RawFd::from_ne_bytes(fd);
                if raw >= 0 {
                    visit(header.kind, raw);
                }
            }
        }
        let next = header.len.next_multiple_of(size_of::<usize>());
        bytes = bytes.get(next..).unwrap_or_default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoder_skips_negative_pidfds_and_stops_at_truncated_records() {
        let mut words = [0usize; 12];
        let next = rights_len(1).div_ceil(size_of::<usize>());
        encode_rights(&mut words, [-1].into_iter());
        let header = ControlHeader {
            len: rights_len(1),
            level: libc::SOL_SOCKET,
            kind: 4,
        };
        words.as_mut_bytes()[..size_of::<ControlHeader>()].copy_from_slice(header.as_bytes());
        encode_rights(&mut words[next..], [7, 8].into_iter());
        let len = next * size_of::<usize>() + rights_len(2);
        let mut seen = Vec::new();
        decode_descriptors(&words.as_bytes()[..len - 1], |_, fd| seen.push(fd));
        assert!(seen.is_empty());
        decode_descriptors(&words.as_bytes()[..len], |_, fd| seen.push(fd));
        assert_eq!(seen, [7, 8]);
    }
}
