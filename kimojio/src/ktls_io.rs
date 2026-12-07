// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Completes socket requests from the kTLS OpenSSL BIO through io_uring.
//!
//! `KTlsStream` drives these requests during the handshake and in every
//! offload mode. The socket is blocking, and SQEs leave `MSG_DONTWAIT` unset.
//! io_uring can therefore handle readiness internally. The runtime waits
//! only for the I/O completion, uses a linked timeout for the deadline, and
//! returns any final I/O error, including `EAGAIN`. `IOSQE_ASYNC` only changes
//! where io_uring starts the operation.
//!
//! Wire bytes use `RECV` and `SEND`. Offloaded reads use `RECVMSG` to collect
//! `TLS_GET_RECORD_TYPE`. Offloaded writes use `SEND` for application data and
//! `SENDMSG` with `TLS_SET_RECORD_TYPE` for typed records.
//!
//! Each boxed request keeps the socket open and owns all memory that the
//! kernel can access. The ring holds the request until the operation completes,
//! even if the caller drops the future. This keeps the buffers valid without
//! sharing them with Rust code while the kernel can access them.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::os::fd::AsRawFd;
use std::rc::Rc;
use std::time::Instant;

use kimojio_tls::{
    ReceivedRecord, RequestType, WorkerRead, WorkerWrite, record_control::RecordControl,
};
use rustix::io_uring::MsgHdr;
use rustix::net::{RecvFlags, SendFlags};
use rustix_uring::{opcode, squeue, types::Fd};

use crate::io_type::IOType;
use crate::operations::timeout_from_deadline;
use crate::ring_future::OwnedRequestFuture;
use crate::{Errno, OwnedFd};

#[cfg(test)]
thread_local! {
    pub(crate) static SUBMISSIONS: std::cell::RefCell<Option<Vec<String>>> = const {
        std::cell::RefCell::new(None)
    };
    pub(crate) static MESSAGE_ALLOCATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn observe_submission(entry: &impl std::fmt::Debug) {
    SUBMISSIONS.with_borrow_mut(|entries| {
        if let Some(entries) = entries {
            entries.push(format!("{entry:?}"));
        }
    });
}

enum Payload {
    Receive(WorkerRead),
    Send(WorkerWrite),
}

struct Operation {
    fd: Rc<OwnedFd>,
    payload: Payload,
}

struct Message {
    operation: Option<Operation>,
    control: RecordControl,
    iov: libc::iovec,
    header: MsgHdr,
}

impl Message {
    fn new() -> Box<Self> {
        #[cfg(test)]
        MESSAGE_ALLOCATIONS.update(|count| count + 1);
        Box::new(Self {
            operation: None,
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
        self: Box<Self>,
        deadline: Option<Instant>,
        force_async: bool,
    ) -> Result<(Box<Self>, usize), Errno> {
        let timeout = timeout_from_deadline(deadline)?;
        let operation = self.operation.as_ref().unwrap();
        let io_type = match operation.payload {
            Payload::Receive(_) => IOType::Recv,
            Payload::Send(_) => IOType::Send,
        };
        let fd = operation.fd.as_raw_fd();
        // SAFETY: prepare points the SQE at fields of this stable allocation
        // or its owned byte buffer. The request keeps the fd open. The
        // kernel releases these pointers by the operation CQE.
        // Dropping Message cannot re-enter the runtime.
        let (result, message) = unsafe {
            OwnedRequestFuture::new(self, fd, timeout, io_type, |message| {
                let entry = message.prepare();
                if force_async {
                    entry.flags(squeue::Flags::ASYNC)
                } else {
                    entry
                }
            })
        }
        .await?;
        Ok((message, result?))
    }

    fn prepare(&mut self) -> squeue::Entry {
        let operation = self.operation.as_mut().unwrap();
        let fd = Fd(operation.fd.as_raw_fd());
        let (bytes, len, request_type) = match &mut operation.payload {
            Payload::Receive(read) if !read.offloaded => {
                return opcode::Recv::new(fd, read.buffer.as_mut_ptr(), read.max_len as u32)
                    .build();
            }
            Payload::Receive(read) => (read.buffer.as_mut_ptr(), read.max_len, None),
            Payload::Send(write) => (
                write.bytes().as_ptr().cast_mut(),
                write.bytes().len(),
                Some(write.request_type()),
            ),
        };
        if request_type == Some(RequestType::ApplicationData) {
            return opcode::Send::new(fd, bytes, len as u32)
                .flags(SendFlags::NOSIGNAL)
                .build();
        }

        self.iov.iov_base = bytes.cast();
        self.iov.iov_len = len;
        // libc::iovec has the Linux iovec layout: a pointer followed by a size_t.
        self.header.msg_iov = (&raw mut self.iov).cast();
        self.header.msg_iovlen = 1;
        self.header.msg_flags = RecvFlags::empty();
        if let Some(RequestType::Explicit(record_type)) = request_type {
            self.control = RecordControl::send(record_type);
            self.header.msg_controllen = RecordControl::SEND_LEN;
        } else {
            self.control = RecordControl::default();
            self.header.msg_controllen = size_of::<RecordControl>();
        }
        self.header.msg_control = (&raw mut self.control).cast();
        // Finish initializing the header before handing out a pointer to it.
        let header = &raw mut self.header;
        match request_type {
            None => opcode::RecvMsg::new(fd, header).build(),
            Some(RequestType::Explicit(_)) => opcode::SendMsg::new(fd, header)
                .flags(SendFlags::NOSIGNAL)
                .build(),
            Some(RequestType::ApplicationData) => unreachable!(),
        }
    }

    fn read_record(&self, read: WorkerRead, len: usize) -> Result<ReceivedRecord, Errno> {
        if !read.offloaded {
            return match len {
                0 => Ok(ReceivedRecord::Eof),
                len if len <= read.max_len => Ok(ReceivedRecord::Wire {
                    bytes: read.buffer,
                    len,
                }),
                _ => Err(Errno::BADMSG),
            };
        }
        if len == 0 && self.header.msg_controllen == 0 && self.header.msg_flags.is_empty() {
            return Ok(ReceivedRecord::Eof);
        }
        // rustix does not name MSG_CTRUNC, but MsgHdr preserves the output bits.
        let truncated = RecvFlags::TRUNC | RecvFlags::from_bits_retain(libc::MSG_CTRUNC as u32);
        if len > read.max_len || self.header.msg_flags.intersects(truncated) {
            return Err(Errno::BADMSG);
        }
        let record_type = self.control.received(self.header.msg_controllen)?;
        Ok(ReceivedRecord::Record {
            bytes: read.buffer,
            len,
            record_type,
        })
    }
}

pub(crate) struct RequestSlot {
    message: Option<Box<Message>>,
    force_async: bool,
}

impl RequestSlot {
    pub(crate) fn new(force_async: bool) -> Self {
        Self {
            message: None,
            force_async,
        }
    }

    async fn run(
        &mut self,
        fd: Rc<OwnedFd>,
        payload: Payload,
        deadline: Option<Instant>,
    ) -> Result<(Box<Message>, usize), Errno> {
        let mut message = self.message.take().unwrap_or_else(Message::new);
        message.operation = Some(Operation { fd, payload });
        message.run(deadline, self.force_async).await
    }

    pub(crate) async fn read(
        &mut self,
        fd: Rc<OwnedFd>,
        mut read: WorkerRead,
        deadline: Option<Instant>,
    ) -> Result<ReceivedRecord, Errno> {
        if read.buffer.len() < read.max_len {
            read.buffer.resize(read.max_len, 0);
        }
        let (mut message, len) = self.run(fd, Payload::Receive(read), deadline).await?;
        let Payload::Receive(read) = message.operation.take().unwrap().payload else {
            unreachable!();
        };
        let record = message.read_record(read, len);
        self.message = Some(message);
        record
    }

    pub(crate) async fn write(
        &mut self,
        fd: Rc<OwnedFd>,
        write: WorkerWrite,
        deadline: Option<Instant>,
    ) -> Result<(WorkerWrite, usize), Errno> {
        let (mut message, len) = self.run(fd, Payload::Send(write), deadline).await?;
        let Payload::Send(write) = message.operation.take().unwrap().payload else {
            unreachable!();
        };
        self.message = Some(message);
        Ok((write, len))
    }
}
