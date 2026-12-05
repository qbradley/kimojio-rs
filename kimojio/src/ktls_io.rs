// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::os::fd::AsRawFd;
use std::rc::Rc;
use std::time::Instant;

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
    Send(Option<u8>),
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
        if matches!(self.direction, Direction::Send(None)) {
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
            Direction::Send(Some(record_type)) => {
                let len = unsafe { libc::CMSG_LEN(1) } as usize;
                self.control.header.cmsg_len = len;
                self.control.header.cmsg_level = libc::SOL_TLS;
                self.control.header.cmsg_type = libc::TLS_SET_RECORD_TYPE;
                self.control.record_type = record_type;
                self.header.msg_controllen = len;
                opcode::SendMsg::new(fd, header)
                    .flags(SendFlags::DONTWAIT | SendFlags::NOSIGNAL)
                    .build()
            }
            Direction::Send(None) => unreachable!(),
        }
    }

    fn read_record(&mut self, len: usize) -> Result<(Vec<u8>, Option<u8>), Errno> {
        if len == 0 && self.header.msg_controllen == 0 && self.header.msg_flags == 0 {
            return Ok((Vec::new(), None));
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
        Ok((bytes, Some(control.record_type)))
    }
}

pub(crate) async fn read_record(
    fd: Rc<OwnedFd>,
    max_len: usize,
    deadline: Option<Instant>,
) -> Result<(Vec<u8>, Option<u8>), Errno> {
    let (mut message, len) = Message::new(fd, Direction::Receive, vec![0; max_len])
        .run(deadline)
        .await?;
    message.read_record(len)
}

pub(crate) async fn write_record(
    fd: Rc<OwnedFd>,
    bytes: Vec<u8>,
    record_type: Option<u8>,
    deadline: Option<Instant>,
) -> Result<usize, Errno> {
    Message::new(fd, Direction::Send(record_type), bytes)
        .run(deadline)
        .await
        .map(|(_, len)| len)
}
