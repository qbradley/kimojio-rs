// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Runs the socket I/O for kTLS worker requests from the OpenSSL BIO.
//!
//! `KTlsStream` takes requests from the BIO and returns their results. This
//! module submits those requests with `IOSQE_ASYNC` so io_uring workers can run
//! the kernel's record encryption or decryption off the runtime thread.
//! Requests use nonblocking socket I/O. On `EAGAIN`, they wait for socket
//! readiness and retry with the same deadline.
//!
//! Reads use `RECVMSG` because OpenSSL needs the record type as well as the
//! plaintext. Linux supplies the type in `TLS_GET_RECORD_TYPE` ancillary data.
//! Ordinary writes use `SEND`. Writes with an explicit record type use
//! `SENDMSG` to pass `TLS_SET_RECORD_TYPE` to the kernel.
//!
//! Each boxed request keeps the socket open and owns all memory that the
//! kernel can access. The ring holds the request until the operation completes,
//! even if the caller drops the future. This keeps the buffers valid without
//! sharing them with Rust code while the kernel can access them.

use std::os::fd::AsRawFd;
use std::rc::Rc;
use std::time::Instant;

use kimojio_tls::{ReceivedRecord, RecordType, RequestType};
use rustix::io_uring::MsgHdr;
use rustix::net::{RecvFlags, SendFlags};
use rustix_uring::{opcode, squeue, types::Fd};

use crate::io_type::IOType;
use crate::operations::{timeout_from_deadline, wait_socket_ready};
use crate::ring_future::OwnedRequestFuture;
use crate::{Errno, OwnedFd};

#[derive(Clone, Copy)]
enum Direction {
    Receive,
    Send(RequestType),
}

#[repr(C)]
struct RecordControl {
    header: libc::cmsghdr,
    record_type: u8,
}

struct Message {
    fd: Rc<OwnedFd>,
    direction: Direction,
    bytes: Vec<u8>,
    control: RecordControl,
    iov: libc::iovec,
    header: libc::msghdr,
}

impl Message {
    fn new(fd: Rc<OwnedFd>, direction: Direction, bytes: Vec<u8>) -> Box<Self> {
        Box::new(Self {
            fd,
            direction,
            bytes,
            control: unsafe { std::mem::zeroed() },
            iov: unsafe { std::mem::zeroed() },
            header: unsafe { std::mem::zeroed() },
        })
    }

    async fn run(
        mut self: Box<Self>,
        deadline: Option<Instant>,
    ) -> Result<(Box<Self>, usize), Errno> {
        loop {
            let timeout = timeout_from_deadline(deadline)?;
            let io_type = match self.direction {
                Direction::Receive => IOType::Recv,
                Direction::Send(_) => IOType::Send,
            };
            let fd = self.fd.as_raw_fd();
            // All SQE pointers refer to this request or its owned buffer.
            let (result, message) = unsafe {
                OwnedRequestFuture::new(self, fd, timeout, io_type, |message| {
                    message.prepare().flags(squeue::Flags::ASYNC)
                })
            }
            .await?;
            self = message;
            match result {
                Err(Errno::AGAIN) => {
                    let writable = matches!(self.direction, Direction::Send(_));
                    wait_socket_ready(&self.fd, writable, deadline).await?;
                }
                result => return result.map(|len| (self, len)),
            }
        }
    }

    fn prepare(&mut self) -> squeue::Entry {
        let fd = Fd(self.fd.as_raw_fd());
        let bytes = self.bytes.as_mut_ptr();
        let len = self.bytes.len();
        if matches!(
            self.direction,
            Direction::Send(RequestType::ApplicationData)
        ) {
            return opcode::Send::new(fd, bytes, len as u32)
                .flags(SendFlags::DONTWAIT | SendFlags::NOSIGNAL)
                .build();
        }

        self.iov.iov_base = bytes.cast();
        self.iov.iov_len = len;
        self.header.msg_iov = &raw mut self.iov;
        self.header.msg_iovlen = 1;
        self.header.msg_control = (&raw mut self.control).cast();
        self.header.msg_flags = 0;
        let header = (&raw mut self.header).cast::<MsgHdr>();
        match self.direction {
            Direction::Receive => {
                self.header.msg_controllen = size_of::<RecordControl>();
                opcode::RecvMsg::new(fd, header)
                    .flags(RecvFlags::DONTWAIT)
                    .build()
            }
            Direction::Send(RequestType::Explicit(record_type)) => {
                let len = unsafe { libc::CMSG_LEN(1) } as usize;
                self.control.header.cmsg_len = len;
                self.control.header.cmsg_level = libc::SOL_TLS;
                self.control.header.cmsg_type = libc::TLS_SET_RECORD_TYPE;
                self.control.record_type = record_type.as_byte();
                self.header.msg_controllen = len;
                opcode::SendMsg::new(fd, header)
                    .flags(SendFlags::DONTWAIT | SendFlags::NOSIGNAL)
                    .build()
            }
            Direction::Send(RequestType::ApplicationData) => unreachable!(),
        }
    }

    fn read_record(&mut self, len: usize) -> Result<ReceivedRecord, Errno> {
        if len == 0 && self.header.msg_controllen == 0 && self.header.msg_flags == 0 {
            return Ok(ReceivedRecord::Eof);
        }
        let cmsg_len = unsafe { libc::CMSG_LEN(1) } as usize;
        let control = &self.control;
        if len > self.bytes.len()
            || self.header.msg_flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC) != 0
            || self.header.msg_controllen < cmsg_len
            || control.header.cmsg_len != cmsg_len
            || control.header.cmsg_level != libc::SOL_TLS
            || control.header.cmsg_type != libc::TLS_GET_RECORD_TYPE
        {
            return Err(Errno::BADMSG);
        }
        let mut bytes = std::mem::take(&mut self.bytes);
        bytes.truncate(len);
        Ok(ReceivedRecord::Record {
            bytes,
            record_type: RecordType::from_byte(control.record_type),
        })
    }
}

pub(crate) async fn read_record(
    fd: Rc<OwnedFd>,
    max_len: usize,
    deadline: Option<Instant>,
) -> Result<ReceivedRecord, Errno> {
    let (mut message, len) = Message::new(fd, Direction::Receive, vec![0; max_len])
        .run(deadline)
        .await?;
    message.read_record(len)
}

pub(crate) async fn write_record(
    fd: Rc<OwnedFd>,
    bytes: Vec<u8>,
    request_type: RequestType,
    deadline: Option<Instant>,
) -> Result<usize, Errno> {
    Message::new(fd, Direction::Send(request_type), bytes)
        .run(deadline)
        .await
        .map(|(_, len)| len)
}
