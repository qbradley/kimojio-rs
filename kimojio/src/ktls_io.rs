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

#![deny(clippy::undocumented_unsafe_blocks)]

use std::os::fd::AsRawFd;
use std::rc::Rc;
use std::time::Instant;

use kimojio_tls::{ReceivedRecord, RequestType, record_control::RecordControl};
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

struct Message {
    fd: Rc<OwnedFd>,
    direction: Direction,
    bytes: Vec<u8>,
    control: RecordControl,
    iov: libc::iovec,
    header: MsgHdr,
}

impl Message {
    fn new(fd: Rc<OwnedFd>, direction: Direction, bytes: Vec<u8>) -> Box<Self> {
        Box::new(Self {
            fd,
            direction,
            bytes,
            control: RecordControl::default(),
            iov: libc::iovec {
                iov_base: std::ptr::null_mut(),
                iov_len: 0,
            },
            header: MsgHdr {
                msg_name: std::ptr::null_mut(),
                msg_namelen: 0,
                msg_iov: std::ptr::null_mut(),
                msg_iovlen: 0,
                msg_control: std::ptr::null_mut(),
                msg_controllen: 0,
                msg_flags: RecvFlags::empty(),
            },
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
            // SAFETY: prepare points the SQE at fields of this stable allocation
            // or its owned byte buffer. The request keeps the fd open. SEND,
            // SENDMSG and RECVMSG release those pointers by the operation CQE.
            // Dropping Message only drops its fields and cannot re-enter the runtime.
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
        // libc::iovec has the Linux iovec layout: a pointer followed by a size_t.
        self.header.msg_iov = (&raw mut self.iov).cast();
        self.header.msg_iovlen = 1;
        self.header.msg_flags = RecvFlags::empty();
        if let Direction::Send(RequestType::Explicit(record_type)) = self.direction {
            self.control = RecordControl::send(record_type);
            self.header.msg_controllen = RecordControl::SEND_LEN;
        } else {
            self.control = RecordControl::default();
            self.header.msg_controllen = size_of::<RecordControl>();
        }
        self.header.msg_control = (&raw mut self.control).cast();
        // Finish initializing the header before handing out a pointer to it.
        let header = &raw mut self.header;
        match self.direction {
            Direction::Receive => opcode::RecvMsg::new(fd, header)
                .flags(RecvFlags::DONTWAIT)
                .build(),
            Direction::Send(RequestType::Explicit(_)) => opcode::SendMsg::new(fd, header)
                .flags(SendFlags::DONTWAIT | SendFlags::NOSIGNAL)
                .build(),
            Direction::Send(RequestType::ApplicationData) => unreachable!(),
        }
    }

    fn read_record(&mut self, len: usize) -> Result<ReceivedRecord, Errno> {
        if len == 0 && self.header.msg_controllen == 0 && self.header.msg_flags.is_empty() {
            return Ok(ReceivedRecord::Eof);
        }
        // rustix does not name MSG_CTRUNC, but MsgHdr preserves the output bits.
        let truncated = RecvFlags::TRUNC | RecvFlags::from_bits_retain(libc::MSG_CTRUNC as u32);
        if len > self.bytes.len() || self.header.msg_flags.intersects(truncated) {
            return Err(Errno::BADMSG);
        }
        let record_type = self.control.received(self.header.msg_controllen)?;
        let mut bytes = std::mem::take(&mut self.bytes);
        bytes.truncate(len);
        Ok(ReceivedRecord::Record { bytes, record_type })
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
