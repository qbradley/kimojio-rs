// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::cell::UnsafeCell;
use std::os::fd::AsRawFd;
use std::rc::Rc;
use std::time::Instant;

use rustix::io_uring::MsgHdr;
use rustix::net::{RecvFlags, SendFlags};
use rustix_uring::{opcode, squeue, types::Fd};

use crate::io_type::IOType;
use crate::operations::{timeout_from_deadline, wait_socket_ready};
use crate::ring_future::UsizeFuture;
use crate::{CompletionResources, Errno, OwnedFd};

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
    memory: UnsafeCell<MessageMemory>,
}

struct MessageMemory {
    bytes: Vec<u8>,
    control: RecordControl,
    iov: libc::iovec,
    header: libc::msghdr,
}

impl Message {
    fn new(fd: Rc<OwnedFd>, direction: Direction, bytes: Vec<u8>) -> Rc<Self> {
        Rc::new(Self {
            fd,
            direction,
            memory: UnsafeCell::new(MessageMemory {
                bytes,
                control: unsafe { std::mem::zeroed() },
                iov: unsafe { std::mem::zeroed() },
                header: unsafe { std::mem::zeroed() },
            }),
        })
    }

    async fn run(self: &Rc<Self>, deadline: Option<Instant>) -> Result<usize, Errno> {
        loop {
            let timeout = timeout_from_deadline(deadline)?;
            // The ring completion owns the message and fd through the CQE,
            // even if the caller drops or forgets this future.
            let entry = unsafe { self.prepare() };
            let io_type = match self.direction {
                Direction::Receive => IOType::Recv,
                Direction::Send(_) => IOType::Send,
            };
            let result = UsizeFuture::with_polled(
                entry.flags(squeue::Flags::ASYNC),
                self.fd.as_raw_fd(),
                timeout,
                io_type,
                false,
                CompletionResources::Rc(self.clone()),
            )
            .await;
            match result {
                Err(Errno::AGAIN) => {
                    let writable = matches!(self.direction, Direction::Send(_));
                    wait_socket_ready(&self.fd, writable, deadline).await?;
                }
                result => return result,
            }
        }
    }

    // Called only before submission or after the previous attempt completed.
    unsafe fn prepare(&self) -> squeue::Entry {
        let memory = unsafe { &mut *self.memory.get() };
        let fd = Fd(self.fd.as_raw_fd());
        let bytes = memory.bytes.as_mut_ptr();
        let len = memory.bytes.len();
        if matches!(self.direction, Direction::Send(None)) {
            return opcode::Send::new(fd, bytes, len as u32)
                .flags(SendFlags::DONTWAIT | SendFlags::NOSIGNAL)
                .build();
        }

        memory.iov.iov_base = bytes.cast();
        memory.iov.iov_len = len;
        memory.header.msg_iov = &raw mut memory.iov;
        memory.header.msg_iovlen = 1;
        memory.header.msg_control = (&raw mut memory.control).cast();
        memory.header.msg_flags = 0;
        let header = (&raw mut memory.header).cast::<MsgHdr>();
        match self.direction {
            Direction::Receive => {
                memory.header.msg_controllen = size_of::<RecordControl>();
                opcode::RecvMsg::new(fd, header)
                    .flags(RecvFlags::DONTWAIT)
                    .build()
            }
            Direction::Send(Some(record_type)) => {
                let len = unsafe { libc::CMSG_LEN(1) } as usize;
                memory.control.header.cmsg_len = len;
                memory.control.header.cmsg_level = libc::SOL_TLS;
                memory.control.header.cmsg_type = libc::TLS_SET_RECORD_TYPE;
                memory.control.record_type = record_type;
                memory.header.msg_controllen = len;
                opcode::SendMsg::new(fd, header)
                    .flags(SendFlags::DONTWAIT | SendFlags::NOSIGNAL)
                    .build()
            }
            Direction::Send(None) => unreachable!(),
        }
    }

    fn read_record(&self, len: usize) -> Result<(Vec<u8>, Option<u8>), Errno> {
        // Only called after a successful receive CQE.
        let memory = unsafe { &mut *self.memory.get() };
        if len == 0 && memory.header.msg_controllen == 0 && memory.header.msg_flags == 0 {
            return Ok((Vec::new(), None));
        }
        let cmsg_len = unsafe { libc::CMSG_LEN(1) } as usize;
        let control = &memory.control;
        if len > memory.bytes.len()
            || memory.header.msg_flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC) != 0
            || memory.header.msg_controllen < cmsg_len
            || control.header.cmsg_len != cmsg_len
            || control.header.cmsg_level != libc::SOL_TLS
            || control.header.cmsg_type != libc::TLS_GET_RECORD_TYPE
        {
            return Err(Errno::BADMSG);
        }
        let mut bytes = std::mem::take(&mut memory.bytes);
        bytes.truncate(len);
        Ok((bytes, Some(control.record_type)))
    }
}

pub(crate) async fn read_record(
    fd: Rc<OwnedFd>,
    max_len: usize,
    deadline: Option<Instant>,
) -> Result<(Vec<u8>, Option<u8>), Errno> {
    let message = Message::new(fd, Direction::Receive, vec![0; max_len]);
    let len = message.run(deadline).await?;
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
}
