// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![forbid(unsafe_code)]

use crate::op::{self, Request, Single, WithMode};
use crate::{
    Buffer, File, Id, InvalidRequest, Operation, Payload, ReadinessHint, Resources, Ring, RingId,
    RingState, SendMode, SendStage, SubmitError, raw::Submission,
};
use rustix::io_uring::{IoringOp, MsgHdr, io_uring_ptr, io_uring_sqe, iovec};
use std::{collections::VecDeque, ops::Range, rc::Rc};

/// Invalid segment bounds, total length overflow or advancement past the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("range exceeds the buffer or gathered byte count")]
pub struct RangeError;

#[derive(Debug)]
struct Segment {
    buffer: Buffer,
    range: Range<usize>,
}

impl Segment {
    fn bytes(&self) -> &[u8] {
        &self.buffer.as_ref()[self.range.clone()]
    }

    /// Stays valid when the segment moves, because every buffer keeps its
    /// bytes in an allocation of their own.
    fn record(&self) -> iovec {
        let bytes = self.bytes();
        iovec {
            iov_base: bytes.as_ptr().cast_mut().cast(),
            iov_len: bytes.len(),
        }
    }
}

/// The rings that registered the fixed buffers of a sequence.
#[derive(Clone, Copy, Default)]
enum Registered {
    #[default]
    Nowhere,
    On(RingId),
    OnSeveral,
}

/// Ordered, independently owned byte ranges. Submission never advances the
/// cursor. Advance by the reported count before retrying a short transfer.
/// Dropping a consumed segment releases its lease on any receive pool.
#[derive(Default)]
pub struct Gather(Box<Ranges>);

impl std::fmt::Debug for Gather {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gather")
            .field("segments", &self.0.segments.len())
            .field("remaining", &self.remaining())
            .finish()
    }
}

#[derive(Default)]
struct Ranges {
    segments: VecDeque<Segment>,
    remaining: usize,
    // The records Linux reads, one for each segment. They follow `consumed`
    // old ones, so neither a submission nor a retry has to build an array.
    iov: Vec<iovec>,
    consumed: usize,
    registered: Registered,
    header: Option<Rc<MsgHdr>>,
}

impl Ranges {
    fn push(&mut self, segment: Segment) {
        if let Some(ring) = segment.buffer.fixed_ring() {
            self.registered = match self.registered {
                Registered::Nowhere => Registered::On(ring),
                Registered::On(first) if first == ring => Registered::On(ring),
                _ => Registered::OnSeveral,
            };
        }
        // Each record moves at most once for every two that are consumed.
        if self.consumed > self.iov.len() / 2 {
            self.iov.drain(..self.consumed);
            self.consumed = 0;
        }
        self.iov.push(segment.record());
        self.segments.push_back(segment);
    }

    fn pop(&mut self) -> Option<Segment> {
        let segment = self.segments.pop_front()?;
        self.consumed += 1;
        if self.segments.is_empty() {
            self.iov.clear();
            self.consumed = 0;
            self.registered = Registered::Nowhere;
        }
        Some(segment)
    }

    // A method of `Gather` would take the address of the request that holds
    // it, and the compiler would then keep every request in memory.
    #[cold]
    #[inline(never)]
    fn check_registered(&self, ring: RingId) -> Result<(), SubmitError> {
        for segment in &self.segments {
            segment.buffer.fixed_index(ring)?;
        }
        Ok(())
    }
}

impl Gather {
    /// Start an empty sequence.
    pub fn new() -> Self {
        Self::default()
    }

    /// Reserve room for `count` segments, not payload bytes.
    pub fn with_capacity(count: usize) -> Self {
        Self(Box::new(Ranges {
            segments: VecDeque::with_capacity(count),
            iov: Vec::with_capacity(count),
            ..Ranges::default()
        }))
    }

    /// Append the whole buffer. Empty ranges contribute no bytes.
    /// Panics if the aggregate byte count exceeds `usize::MAX`.
    pub fn push(&mut self, buffer: Buffer) {
        let len = buffer.as_ref().len();
        self.push_range(buffer, 0..len)
            .expect("gather length overflow");
    }

    /// Append a checked range, returning the owner unchanged on refusal.
    /// An empty range drops its owner immediately.
    pub fn push_range(
        &mut self,
        buffer: Buffer,
        range: Range<usize>,
    ) -> Result<(), (RangeError, Buffer)> {
        if buffer.as_ref().get(range.clone()).is_none() {
            return Err((RangeError, buffer));
        }
        let Some(total) = self.0.remaining.checked_add(range.len()) else {
            return Err((RangeError, buffer));
        };
        if !range.is_empty() {
            self.0.push(Segment { buffer, range });
            self.0.remaining = total;
        }
        Ok(())
    }

    /// Number of bytes available to the next request.
    pub fn remaining(&self) -> usize {
        self.0.remaining
    }

    /// True when no ranges remain.
    pub fn is_empty(&self) -> bool {
        self.0.remaining == 0
    }

    /// Inspect the unconsumed bytes in wire order.
    pub fn slices(&self) -> impl ExactSizeIterator<Item = &[u8]> {
        self.0.segments.iter().map(Segment::bytes)
    }

    /// Take the first remaining owner and its current range for reuse.
    pub fn pop_front(&mut self) -> Option<(Buffer, Range<usize>)> {
        let segment = self.0.pop()?;
        self.0.remaining -= segment.range.len();
        Some((segment.buffer, segment.range))
    }

    /// Discard a completed prefix. An invalid count leaves the gather intact.
    pub fn advance(&mut self, mut bytes: usize) -> Result<(), RangeError> {
        if bytes > self.0.remaining {
            return Err(RangeError);
        }
        self.0.remaining -= bytes;
        while bytes != 0 {
            let front = self.0.segments.front_mut().unwrap();
            if bytes < front.range.len() {
                front.range.start += bytes;
                self.0.iov[self.0.consumed] = front.record();
                break;
            }
            bytes -= front.range.len();
            self.0.pop();
        }
        Ok(())
    }

    /// Keep an independent cursor for retries before a zero-copy release.
    /// This copies segment metadata, never payload bytes. Each exclusive
    /// vector becomes a `SharedVec` once. Other owners already support leases.
    pub fn retained(&mut self) -> Self {
        let mut view = Self::with_capacity(self.0.segments.len());
        for segment in &mut self.0.segments {
            let buffer = match &mut segment.buffer {
                Buffer::Owned(bytes) => {
                    let shared = Rc::new(std::mem::take(bytes));
                    segment.buffer = Buffer::SharedVec(shared.clone());
                    Buffer::SharedVec(shared)
                }
                Buffer::SharedVec(bytes) => Buffer::SharedVec(bytes.clone()),
                Buffer::Shared(bytes) => Buffer::Shared(bytes.clone()),
                Buffer::Received(chunk) => Buffer::Received(chunk.clone()),
                Buffer::Fixed(chunk) => Buffer::Fixed(chunk.clone()),
            };
            view.0.push(Segment {
                buffer,
                range: segment.range.clone(),
            });
        }
        view.0.remaining = self.0.remaining;
        view
    }

    /// The records that describe the remaining ranges to Linux.
    #[inline]
    fn records(&mut self, ring: RingId) -> Result<&mut [iovec], SubmitError> {
        match self.0.registered {
            Registered::Nowhere => {}
            Registered::On(owner) if owner == ring => {}
            // The range that named another ring may be gone by now.
            _ => self.0.check_registered(ring)?,
        }
        let records = &mut self.0.iov[self.0.consumed..];
        if records.len() > 1024 {
            return Err(SubmitError::Invalid(InvalidRequest::TooManyBuffers));
        }
        Ok(records)
    }

    /// The registered buffer that holds the first range, if there is one.
    #[inline]
    fn first_index(&self, ring: RingId) -> Result<Option<u16>, SubmitError> {
        match self.0.registered {
            Registered::Nowhere => Ok(None),
            _ => self.0.segments[0].buffer.fixed_index(ring),
        }
    }

    /// Keep the read-only header at a stable address even when the operation
    /// table moves. Reuse its allocation on subsequent sends.
    #[inline]
    fn header(&mut self) -> io_uring_ptr {
        let header = self
            .0
            .header
            .get_or_insert_with(|| Rc::new(crate::message::empty_header()));
        let records = &mut self.0.iov[self.0.consumed..];
        let header = Rc::get_mut(header).unwrap();
        header.msg_iov = records.as_mut_ptr();
        header.msg_iovlen = records.len();
        io_uring_ptr::new(std::ptr::from_mut(header).cast())
    }
}

/// Describe a single range in the submission itself. Linux handles that
/// faster because it has no array to import.
#[inline]
pub(super) fn scalar(records: &[iovec], sqe: &mut io_uring_sqe) -> bool {
    if let [only] = records
        && let Ok(len) = u32::try_from(only.iov_len)
    {
        sqe.addr_or_splice_off_in.addr = io_uring_ptr::new(only.iov_base);
        sqe.len.len = len;
        return true;
    }
    false
}

/// A vectored file write with an independent gather cursor.
#[derive(Debug)]
pub struct WriteVectors {
    pub file: File,
    pub gather: Gather,
    pub offset: Option<u64>,
}

/// Write the remaining ranges at the given or current offset.
pub fn writev(file: File, gather: Gather, offset: Option<u64>) -> Request<WriteVectors> {
    Request(WriteVectors {
        file,
        gather,
        offset,
    })
}

impl Single for WriteVectors {
    fn file(&self) -> Option<File> {
        Some(self.file)
    }

    #[inline(always)]
    fn prepare_sqe(
        &mut self,
        state: &RingState,
        sqe: &mut io_uring_sqe,
    ) -> Result<(), SubmitError> {
        op::positioned(state, sqe, self.file, IoringOp::Writev, self.offset)?;
        let records = self.gather.records(state.identity)?;
        if scalar(records, sqe) {
            sqe.opcode = IoringOp::Write;
            if let Some(index) = self.gather.first_index(state.identity)? {
                sqe.opcode = IoringOp::WriteFixed;
                sqe.buf.buf_index = index;
            }
        } else {
            sqe.addr_or_splice_off_in.addr = io_uring_ptr::new(records.as_mut_ptr().cast());
            sqe.len.len = records.len() as u32;
        }
        Ok(())
    }
    fn into_operation(self, _: &mut Submission, _: &mut Resources) -> Operation {
        Operation::Writev(self.gather)
    }
}

/// A copied gathered socket send.
#[derive(Debug)]
pub struct SendVectors {
    pub file: File,
    pub gather: Gather,
    pub start: ReadinessHint,
}

/// Send the remaining ranges as one copied message.
pub fn sendv(file: File, gather: Gather) -> Request<SendVectors> {
    Request(SendVectors {
        file,
        gather,
        start: ReadinessHint::TryFirst,
    })
}

impl SendVectors {
    #[inline(always)]
    fn prepare_send(
        &mut self,
        state: &RingState,
        sqe: &mut io_uring_sqe,
        mode: SendMode,
    ) -> Result<(), SubmitError> {
        let (one, many) = if mode == SendMode::Copy {
            (IoringOp::Send, IoringOp::Sendmsg)
        } else {
            (IoringOp::SendZc, IoringOp::SendmsgZc)
        };
        op::control(state, sqe, self.file, many)?;
        let index = if scalar(self.gather.records(state.identity)?, sqe) {
            sqe.opcode = one;
            self.gather.first_index(state.identity)?
        } else {
            sqe.addr_or_splice_off_in.addr = self.gather.header();
            sqe.len.len = 1;
            None
        };
        sqe.op_flags.send_flags = mode.flags();
        state.configure_send(sqe, mode, self.start, index);
        Ok(())
    }
}

impl Single for SendVectors {
    fn file(&self) -> Option<File> {
        Some(self.file)
    }

    #[inline(always)]
    fn prepare_sqe(
        &mut self,
        state: &RingState,
        sqe: &mut io_uring_sqe,
    ) -> Result<(), SubmitError> {
        self.prepare_send(state, sqe, SendMode::Copy)
    }
    fn into_operation(self, _: &mut Submission, _: &mut Resources) -> Operation {
        Operation::Send(SendStage::Sending, Payload::Gather(self.gather))
    }
}

impl Single for WithMode<SendVectors> {
    fn file(&self) -> Option<File> {
        self.request.file()
    }

    #[inline(always)]
    fn prepare_sqe(
        &mut self,
        state: &RingState,
        sqe: &mut io_uring_sqe,
    ) -> Result<(), SubmitError> {
        self.request.prepare_send(state, sqe, self.mode)
    }

    fn into_operation(self, submission: &mut Submission, storage: &mut Resources) -> Operation {
        self.request.into_operation(submission, storage)
    }
}

impl<S: std::borrow::BorrowMut<crate::RingState>> Ring<S> {
    /// Send up to 1024 ranges as a single message to a connected peer.
    /// [`crate::Handler::sent`] reports the accepted prefix, then
    /// [`crate::Handler::releasedv`] returns the original ranges.
    /// For zero-copy sends, release may come later. Keep a [`Gather::retained`]
    /// view to retry short sends before release. Never send later stream data
    /// ahead of the remaining suffix. Errors are not retried automatically.
    pub fn sendv(
        &mut self,
        file: File,
        gather: Gather,
        mode: SendMode,
    ) -> Result<Id, (SubmitError, Gather)> {
        self.sendv_with_hint(file, gather, mode, ReadinessHint::TryFirst)
    }

    /// Like [`Self::sendv`], with a readiness hint for the initial attempt.
    pub fn sendv_with_hint(
        &mut self,
        file: File,
        gather: Gather,
        mode: SendMode,
        start: ReadinessHint,
    ) -> Result<Id, (SubmitError, Gather)> {
        let request = SendVectors {
            file,
            gather,
            start,
        };
        self.submit(Request(WithMode { request, mode }))
            .map_err(|(err, r)| (err, r.0.request.gather))
    }

    /// Write up to 1024 nonempty ranges in order. `None` uses the current
    /// file position. For a positioned retry advance both the gather and
    /// the file offset by the count returned to [`crate::Handler::writtenv`].
    pub fn writev(
        &mut self,
        file: File,
        gather: Gather,
        offset: Option<u64>,
    ) -> Result<Id, (SubmitError, Gather)> {
        self.submit(crate::op::writev(file, gather, offset))
            .map_err(|(e, r)| (e, r.0.gather))
    }
}
