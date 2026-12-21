// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::ptr::null_mut;
use std::time::Duration;

use rustix::io_uring::MsgHdr;
use rustix::net::addr::SocketAddrStorage;
use rustix::net::{AddressFamily, RecvFlags, ReturnFlags, SendFlags, SocketAddrAny};
use rustix_uring::opcode;

use crate::Errno;
use crate::io_type::IOType;
use crate::operations::IoFd;
use crate::operations::owned::{IoBufs, IoBufsMut, OwnedFuture, Vectored, submit};

// Linux cmsghdr followed by one descriptor. Advertise CMSG_LEN, not CMSG_SPACE:
// on 64-bit Linux the trailing alignment padding could fit a second descriptor.
#[repr(C)]
#[derive(Default)]
struct FdControl {
    len: usize,
    level: libc::c_int,
    kind: libc::c_int,
    fd: RawFd,
}

const FD_LEN: usize = std::mem::offset_of!(FdControl, fd) + size_of::<RawFd>();

#[derive(Default)]
struct ReceivedControl(FdControl);

impl ReceivedControl {
    fn take(&mut self) -> Option<OwnedFd> {
        // Linux SO_PASSPIDFD can also install a descriptor. libc does not
        // currently expose SCM_PIDFD.
        const SCM_PIDFD: libc::c_int = 4;
        let c = std::mem::take(&mut self.0);
        if c.len == FD_LEN
            && c.level == libc::SOL_SOCKET
            && matches!(c.kind, libc::SCM_RIGHTS | SCM_PIDFD)
            && c.fd >= 0
        {
            // SAFETY: Only recvmsg writes this private, initially empty control
            // record. The kernel installed the descriptor, and take cleared it.
            Some(unsafe { OwnedFd::from_raw_fd(c.fd) })
        } else {
            None
        }
    }
}

impl Drop for ReceivedControl {
    fn drop(&mut self) {
        // Runs after the CQE even if nobody ever polls the completed future.
        drop(self.take());
    }
}

fn empty_header() -> MsgHdr {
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

/// Owned payload and optional destination and SCM_RIGHTS descriptor for [`sendmsg`].
pub struct SendMessage<B> {
    /// Reusable payload buffers.
    pub payload: Vectored<B>,
    /// None uses the socket's connected peer.
    pub destination: Option<SocketAddrAny>,
    /// The sender retains its copy after transmission.
    pub fd: Option<OwnedFd>,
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
    pub fn with_fd(mut self, fd: OwnedFd) -> Self {
        self.fd = Some(fd);
        self
    }

    fn prepare(&mut self) -> Result<&MsgHdr, Errno> {
        let iov = self.payload.for_write()?;
        self.header = empty_header();
        self.header.msg_iov = iov.as_mut_ptr();
        self.header.msg_iovlen = iov.len();
        if let Some(addr) = &mut self.destination {
            self.header.msg_namelen = addr.addr_len();
            self.header.msg_name = addr.as_mut_ptr().cast();
        }
        if let Some(fd) = &self.fd {
            self.control = FdControl {
                len: FD_LEN,
                level: libc::SOL_SOCKET,
                kind: libc::SCM_RIGHTS,
                fd: fd.as_raw_fd(),
            };
            self.header.msg_control = (&raw mut self.control).cast();
            self.header.msg_controllen = FD_LEN;
        }
        Ok(&self.header)
    }
}

/// Send a message, returning it alongside the byte count or error.
/// Unsupported flags, including MSG_ZEROCOPY, return `EINVAL`.
pub fn sendmsg<B: IoBufs>(
    fd: &impl IoFd,
    message: SendMessage<B>,
    flags: SendFlags,
    timeout: Option<Duration>,
) -> OwnedFuture<SendMessage<B>> {
    submit(fd, message, timeout, false, IOType::Send, |fd, msg| {
        let allowed = SendFlags::DONTWAIT
            | SendFlags::NOSIGNAL
            | SendFlags::MORE
            | SendFlags::EOR
            | SendFlags::DONTROUTE
            | SendFlags::CONFIRM
            | SendFlags::OOB;
        if !allowed.contains(flags) {
            return Err(Errno::INVAL);
        }
        Ok(opcode::SendMsg::new(fd, msg.prepare()?)
            .flags(flags)
            .build())
    })
}

/// Owned buffers and receive metadata for [`recvmsg`].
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
    pub fn take_fd(&mut self) -> Option<OwnedFd> {
        self.control.take()
    }

    fn prepare(&mut self) -> Result<&mut MsgHdr, Errno> {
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

/// Receive one message, returning it alongside the byte count or error.
/// Descriptors are received close-on-exec. Only `DONTWAIT`, `PEEK`, `TRUNC`
/// and `CMSG_CLOEXEC` are accepted. With `TRUNC` the count can exceed capacity.
pub fn recvmsg<B: IoBufsMut>(
    fd: &impl IoFd,
    mut message: RecvMessage<B>,
    flags: RecvFlags,
    timeout: Option<Duration>,
) -> OwnedFuture<RecvMessage<B>> {
    message.control = ReceivedControl::default();
    message.address = SocketAddrStorage::zeroed();
    message.header = empty_header();
    submit(fd, message, timeout, false, IOType::Recv, |fd, msg| {
        let allowed =
            RecvFlags::DONTWAIT | RecvFlags::PEEK | RecvFlags::TRUNC | RecvFlags::CMSG_CLOEXEC;
        if !allowed.contains(flags) {
            return Err(Errno::INVAL);
        }

        Ok(opcode::RecvMsg::new(fd, msg.prepare()?)
            .flags(flags | RecvFlags::CMSG_CLOEXEC)
            .build())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::UdpSocket;
    use std::os::unix::net::{UnixDatagram, UnixStream};

    #[crate::test]
    async fn scatter_gather_and_claim_right_once() {
        let (tx, rx) = UnixDatagram::pair().unwrap();
        let (end, mut peer) = UnixStream::pair().unwrap();
        let send = SendMessage::new((b"ab", vec![b'c'])).with_fd(end.into());
        let (send, result) = sendmsg(&tx, send, SendFlags::empty(), None).await;
        assert_eq!(result, Ok(3));
        drop(send);

        let recv = RecvMessage::new(([0; 1], vec![0; 2]));
        let (mut recv, result) = recvmsg(&rx, recv, RecvFlags::empty(), None).await;
        assert_eq!(result, Ok(3));
        assert_eq!(recv.payload.buffers, (*b"a", b"bc".to_vec()));
        assert!(!recv.flags().contains(ReturnFlags::CTRUNC));
        let received = recv.take_fd().unwrap();
        assert!(recv.take_fd().is_none());
        drop(recv);
        assert!(
            rustix::io::fcntl_getfd(&received)
                .unwrap()
                .contains(rustix::io::FdFlags::CLOEXEC)
        );
        UnixStream::from(received).write_all(b"x").unwrap();
        let mut byte = [0];
        peer.read_exact(&mut byte).unwrap();
        assert_eq!(byte, *b"x");
    }

    #[crate::test]
    async fn datagram_addresses_and_truncation() {
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let send = SendMessage::new([b"payload"]).to(rx.local_addr().unwrap());
        assert_eq!(sendmsg(&tx, send, SendFlags::empty(), None).await.1, Ok(7));
        let recv = RecvMessage::new([[0; 2]]);
        let (recv, result) = recvmsg(&rx, recv, RecvFlags::empty(), None).await;
        assert_eq!(result, Ok(2));
        assert_eq!(recv.source(), Some(tx.local_addr().unwrap().into()));
        assert!(recv.flags().contains(ReturnFlags::TRUNC));
    }

    #[crate::test]
    async fn abandoned_receive_closes_installed_descriptor() {
        use futures::FutureExt;
        use std::task::Poll;

        let (tx, rx) = UnixDatagram::pair().unwrap();
        let (end, mut peer) = UnixStream::pair().unwrap();
        peer.set_nonblocking(true).unwrap();
        let send = SendMessage::new([b"x"]).with_fd(end.into());
        assert_eq!(sendmsg(&tx, send, SendFlags::empty(), None).await.1, Ok(1));
        let mut recv = recvmsg(&rx, RecvMessage::new([[0; 1]]), RecvFlags::empty(), None);
        // Submit and wait for the completion wake without claiming the result.
        let mut submitted = false;
        std::future::poll_fn(|cx| {
            if submitted {
                return Poll::Ready(());
            }
            assert!(recv.poll_unpin(cx).is_pending());
            submitted = true;
            Poll::Pending
        })
        .await;
        assert_eq!(
            peer.read(&mut [0]).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        drop(recv);
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }

    #[crate::test]
    async fn rejects_zerocopy_and_unknown_receive_flags() {
        let (tx, rx) = UnixDatagram::pair().unwrap();
        let send = SendMessage::new([b"x"]);
        let flags = SendFlags::from_bits_retain(libc::MSG_ZEROCOPY as u32);
        assert_eq!(sendmsg(&tx, send, flags, None).await.1, Err(Errno::INVAL));
        let recv = RecvMessage::new([[0; 1]]);
        assert_eq!(
            recvmsg(&rx, recv, RecvFlags::all(), None).await.1,
            Err(Errno::INVAL)
        );
    }
}
