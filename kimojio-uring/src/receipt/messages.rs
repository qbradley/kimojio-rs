// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::{IoBufs, IoBufsMut, MsgHdr, SharedFd, Vectored};
use crate::InvalidRequest;
use crate::message::{empty_header, encode_rights, rights_len};
use rustix::net::addr::SocketAddrStorage;
use rustix::net::{AddressFamily, ReturnFlags, SocketAddrAny};
use std::os::fd::{AsRawFd, OwnedFd};

const FD_LEN: usize = rights_len(1);
type FdControl = [usize; FD_LEN.div_ceil(size_of::<usize>())];

#[derive(Default)]
struct ReceivedControl(FdControl);

impl ReceivedControl {
    fn take(&mut self) -> Option<OwnedFd> {
        let control = std::mem::take(&mut self.0);
        let mut received = None;
        // SAFETY: Only recvmsg writes this zeroed record. Taking the words
        // prevents a second claim. FD_LEN leaves room for one fd or pidfd.
        unsafe {
            crate::message::take_descriptors(&control, FD_LEN, |_, fd| received = Some(fd));
        }
        received
    }
}

impl Drop for ReceivedControl {
    fn drop(&mut self) {
        // Runs after the CQE even if nobody ever polls the completed future.
        drop(self.take());
    }
}

/// Owned payload and optional destination and SCM_RIGHTS descriptor for [`super::sendmsg`].
pub struct SendMessage<B> {
    /// Reusable payload buffers.
    pub payload: Vectored<B>,
    /// None uses the socket's connected peer.
    pub destination: Option<SocketAddrAny>,
    /// The sender retains its copy after transmission.
    pub fd: Option<SharedFd>,
    header: MsgHdr,
    control: FdControl,
}

impl<B: IoBufs> SendMessage<B> {
    /// Prepare a message for a connected socket.
    pub fn new(buffers: B) -> Self {
        Self {
            payload: Vectored::new(buffers),
            destination: None,
            fd: None,
            header: empty_header(),
            control: FdControl::default(),
        }
    }

    /// Specify the destination, for example on an unconnected datagram socket.
    pub fn to(mut self, address: impl Into<SocketAddrAny>) -> Self {
        self.destination = Some(address.into());
        self
    }

    /// Send a copy of a descriptor over a Unix-domain socket.
    pub fn with_fd(mut self, fd: SharedFd) -> Self {
        self.fd = Some(fd);
        self
    }

    pub(super) fn prepare(&mut self) -> Result<&MsgHdr, InvalidRequest> {
        let iov = self.payload.for_write()?;
        self.header = empty_header();
        self.header.msg_iov = iov.as_mut_ptr();
        self.header.msg_iovlen = iov.len();
        if let Some(addr) = &mut self.destination {
            self.header.msg_namelen = addr.addr_len();
            self.header.msg_name = addr.as_mut_ptr().cast();
        }
        if let Some(fd) = &self.fd {
            encode_rights(&mut self.control, std::iter::once(fd.as_raw_fd()));
            self.header.msg_control = (&raw mut self.control).cast();
            self.header.msg_controllen = FD_LEN;
        }
        Ok(&self.header)
    }
}

/// Owned buffers and receive metadata for [`super::recvmsg`].
///
/// Accepts one descriptor. Check [`Self::flags`] for `CTRUNC` if more ancillary
/// data was sent. Dropping or resubmitting the message closes any unclaimed fd.
pub struct RecvMessage<B> {
    /// Reusable payload buffers.
    pub payload: Vectored<B>,
    address: SocketAddrStorage,
    header: MsgHdr,
    control: ReceivedControl,
}

impl<B: IoBufsMut> RecvMessage<B> {
    /// Prepare buffers for a message.
    pub fn new(buffers: B) -> Self {
        Self {
            payload: Vectored::new(buffers),
            address: SocketAddrStorage::zeroed(),
            header: empty_header(),
            control: ReceivedControl::default(),
        }
    }

    /// Sender's address, if supplied by the socket.
    pub fn source(&self) -> Option<SocketAddrAny> {
        let len = self.header.msg_namelen;
        if self.address.family() == AddressFamily::UNSPEC
            || !(size_of::<libc::sa_family_t>()..=size_of::<SocketAddrStorage>())
                .contains(&(len as usize))
        {
            return None;
        }
        // SAFETY: The zeroed storage is private, written only by recvmsg, and
        // the returned address length is within its initialized extent.
        Some(unsafe { SocketAddrAny::read(&self.address, len) })
    }

    /// Kernel output flags, including `TRUNC` and `CTRUNC`.
    pub fn flags(&self) -> ReturnFlags {
        ReturnFlags::from_bits_retain(self.header.msg_flags.bits())
    }

    /// Claim the received SCM_RIGHTS descriptor (or pidfd with SO_PASSPIDFD).
    pub fn take_fd(&mut self) -> Option<SharedFd> {
        self.control.take().map(SharedFd::new)
    }

    pub(super) fn reset(&mut self) {
        self.control = ReceivedControl::default();
        self.address = SocketAddrStorage::zeroed();
        self.header = empty_header();
    }
    pub(super) fn prepare(&mut self) -> Result<&mut MsgHdr, InvalidRequest> {
        let iov = self.payload.for_read()?;
        self.header.msg_iov = iov.as_mut_ptr();
        self.header.msg_iovlen = iov.len();
        self.header.msg_name = (&raw mut self.address).cast();
        self.header.msg_namelen = size_of::<SocketAddrStorage>() as _;
        self.header.msg_control = (&raw mut self.control.0).cast();
        self.header.msg_controllen = FD_LEN;
        Ok(&mut self.header)
    }
}
