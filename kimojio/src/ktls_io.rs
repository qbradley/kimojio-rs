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

use kimojio_tls::{
    ReceivedRecord, RequestType, WorkerRead, WorkerWrite, record_control::RecordControl,
};
use rustix::io_uring::MsgHdr;
use rustix::net::{RecvFlags, SendFlags};
use rustix_uring::{opcode, squeue, types::Fd};

use crate::io_type::IOType;
use crate::operations::{timeout_from_deadline, wait_socket_ready};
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
        mut self: Box<Self>,
        deadline: Option<Instant>,
    ) -> Result<(Box<Self>, Result<usize, Errno>), Errno> {
        loop {
            let timeout = timeout_from_deadline(deadline)?;
            let operation = self.operation.as_ref().unwrap();
            let io_type = match operation.payload {
                Payload::Receive(_) => IOType::Recv,
                Payload::Send(_) => IOType::Send,
            };
            let fd = operation.fd.as_raw_fd();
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
                    let operation = self.operation.as_ref().unwrap();
                    let writable = matches!(operation.payload, Payload::Send(_));
                    wait_socket_ready(&operation.fd, writable, deadline).await?;
                }
                result => return Ok((self, result)),
            }
        }
    }

    fn prepare(&mut self) -> squeue::Entry {
        let operation = self.operation.as_mut().unwrap();
        let fd = Fd(operation.fd.as_raw_fd());
        let (bytes, len, request_type) = match &mut operation.payload {
            Payload::Receive(read) => (read.buffer.as_mut_ptr(), read.max_len, None),
            Payload::Send(write) => (
                write.bytes().as_ptr().cast_mut(),
                write.bytes().len(),
                Some(write.request_type()),
            ),
        };
        if request_type == Some(RequestType::ApplicationData) {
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
            None => opcode::RecvMsg::new(fd, header)
                .flags(RecvFlags::DONTWAIT)
                .build(),
            Some(RequestType::Explicit(_)) => opcode::SendMsg::new(fd, header)
                .flags(SendFlags::DONTWAIT | SendFlags::NOSIGNAL)
                .build(),
            Some(RequestType::ApplicationData) => unreachable!(),
        }
    }

    fn read_record(&self, read: WorkerRead, len: usize) -> Result<ReceivedRecord, Errno> {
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

#[derive(Default)]
pub(crate) struct RequestSlot(Option<Box<Message>>);

impl RequestSlot {
    async fn run(
        &mut self,
        fd: Rc<OwnedFd>,
        payload: Payload,
        deadline: Option<Instant>,
    ) -> Result<(Box<Message>, Result<usize, Errno>), Errno> {
        let mut message = self.0.take().unwrap_or_else(Message::new);
        message.operation = Some(Operation { fd, payload });
        message.run(deadline).await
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
        let (mut message, result) = self.run(fd, Payload::Receive(read), deadline).await?;
        let Payload::Receive(read) = message.operation.take().unwrap().payload else {
            unreachable!();
        };
        let record = result.and_then(|len| message.read_record(read, len));
        self.0 = Some(message);
        record
    }

    pub(crate) async fn write(
        &mut self,
        fd: Rc<OwnedFd>,
        write: WorkerWrite,
        deadline: Option<Instant>,
    ) -> Result<(WorkerWrite, Result<usize, Errno>), Errno> {
        let (mut message, result) = self.run(fd, Payload::Send(write), deadline).await?;
        let Payload::Send(write) = message.operation.take().unwrap().payload else {
            unreachable!();
        };
        self.0 = Some(message);
        Ok((write, result))
    }
}
