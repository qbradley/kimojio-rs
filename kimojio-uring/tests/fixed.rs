// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use kimojio_uring::OperationError;
use kimojio_uring::{
    Buffer, BufferMut, Gather, Handler, Id, InvalidRequest, Ring, RingError, SendMode, SubmitError,
    Submitter,
};
use rustix::fs::{MemfdFlags, memfd_create};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

#[test]
fn append_preserves_the_prefix_and_never_grows_the_buffer() {
    let mut ring = Ring::new(4).unwrap();
    let pool = ring.fixed_pool(1, 4).unwrap();
    for mut buffer in [
        BufferMut::from(Vec::with_capacity(4)),
        pool.acquire(4).unwrap(),
    ] {
        buffer.extend_from_slice(b"ab");
        let overflow = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            buffer.extend_from_slice(b"xyz");
        }));
        assert!(overflow.is_err());
        buffer.extend_from_slice(b"cd");
        buffer.extend_from_slice(b"");
        assert_eq!(buffer.as_ref(), b"abcd");
    }
}

#[test]
fn disjoint_ranges_coalesce_only_after_the_final_lease() {
    let mut ring = Ring::new(4).unwrap();
    assert!(matches!(
        ring.fixed_pool(0, 8),
        Err(RingError::InvalidFixedPoolSize)
    ));
    let pool = ring.fixed_pool(1, 8).unwrap();
    assert!(matches!(
        ring.fixed_pool(1, 8),
        Err(RingError::FixedPoolExists)
    ));
    assert!(pool.acquire(0).is_none());
    assert!(pool.acquire(9).is_none());
    let mut first = pool.acquire(3).unwrap();
    let mut middle = pool.acquire(3).unwrap();
    let last = pool.acquire(2).unwrap();
    first.extend_from_slice(b"abc");
    middle.extend_from_slice(b"def");
    let mut gather = Gather::new();
    gather.push(middle.freeze());
    let retained = gather.retained();
    gather.advance(3).unwrap();
    drop(first);
    drop(last);
    drop(ring);
    assert!(pool.acquire(4).is_none());
    assert_eq!(retained.slices().next(), Some(&b"def"[..]));
    drop(retained);
    let mut recycled = pool.acquire(8).unwrap();
    assert!(recycled.as_ref().is_empty());
    assert_eq!(recycled.spare_capacity_mut().len(), 8);
}

#[test]
fn drop_returns_staged_ranges_but_not_forgotten_ones() {
    let mut ring = Ring::new(4).unwrap();
    let file = ring.attach(memfd_create("staged", MemfdFlags::CLOEXEC).unwrap());
    let pool = ring.fixed_pool(1, 8).unwrap();
    let mut forgotten = pool.acquire(3).unwrap();
    forgotten.extend_from_slice(b"abc");
    std::mem::forget(forgotten.freeze());
    ring.read_append_buffer(file, pool.acquire(5).unwrap())
        .unwrap();
    assert!(pool.acquire(1).is_none());
    drop(ring);
    assert!(pool.acquire(6).is_none());
    assert!(pool.acquire(5).is_some());
}

#[test]
fn foreign_index_zero_is_refused_and_the_range_returned() {
    let mut owner = Ring::new(4).unwrap();
    let mut ring = Ring::new(4).unwrap();
    let foreign = owner.fixed_pool(1, 8).unwrap().acquire(8).unwrap();
    ring.fixed_pool(1, 8).unwrap();
    let file = ring.attach(memfd_create("foreign", MemfdFlags::CLOEXEC).unwrap());
    drop(owner);
    let (err, foreign) = ring.read_append_buffer(file, foreign).unwrap_err();
    assert_eq!(err, SubmitError::Invalid(InvalidRequest::ForeignBuffer));
    let (err, mut foreign) = ring.recv_append_buffer(file, foreign).unwrap_err();
    assert_eq!(err, SubmitError::Invalid(InvalidRequest::ForeignBuffer));
    foreign.extend_from_slice(b"not ours");
    let (err, foreign) = ring.write(file, foreign.freeze()).unwrap_err();
    assert_eq!(err, SubmitError::Invalid(InvalidRequest::ForeignBuffer));
    let (err, foreign) = ring.send(file, foreign, 0, SendMode::ZeroCopy).unwrap_err();
    assert_eq!(err, SubmitError::Invalid(InvalidRequest::ForeignBuffer));
    assert_eq!(foreign.as_ref(), b"not ours");
    assert!(ring.is_idle());
}

#[derive(Default)]
struct Events {
    input: Option<BufferMut>,
    output: Option<Buffer>,
    count: Option<usize>,
}

impl Handler for Events {
    fn read_into(
        &mut self,
        _: &mut Submitter<'_>,
        _: Id,
        result: Result<usize, OperationError>,
        buffer: BufferMut,
    ) {
        self.count = Some(result.unwrap());
        self.input = Some(buffer);
    }
    fn received_buffer(
        &mut self,
        submit: &mut Submitter<'_>,
        id: Id,
        result: Result<usize, OperationError>,
        buffer: BufferMut,
        _: bool,
    ) {
        self.read_into(submit, id, result, buffer);
    }
    fn written(
        &mut self,
        _: &mut Submitter<'_>,
        _: Id,
        result: Result<usize, OperationError>,
        buffer: Buffer,
    ) {
        self.count = Some(result.unwrap());
        self.output = Some(buffer);
    }
    fn writtenv(
        &mut self,
        _: &mut Submitter<'_>,
        _: Id,
        result: Result<usize, OperationError>,
        _: Gather,
    ) {
        self.count = Some(result.unwrap());
    }
    fn sent(&mut self, _: &mut Submitter<'_>, _: Id, result: Result<usize, OperationError>) {
        self.count = Some(result.unwrap());
    }
    fn released(&mut self, _: &mut Submitter<'_>, _: Id, buffer: Buffer) {
        assert!(self.count.is_some(), "send must precede release");
        self.output = Some(buffer);
    }
}

fn drain(ring: &mut Ring) -> Events {
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut events = Events::default();
    while !ring.is_idle() {
        assert!(Instant::now() < deadline);
        ring.wait_until(deadline, &mut events).unwrap();
    }
    events
}

#[test]
fn a_gather_is_refused_only_while_it_holds_a_foreign_range() {
    let mut other = Ring::new(4).unwrap();
    let mut ring = Ring::new(4).unwrap();
    let foreign = other.fixed_pool(1, 8).unwrap();
    let pool = ring.fixed_pool(2, 8).unwrap();
    let file = memfd_create("gather", MemfdFlags::CLOEXEC).unwrap();
    let observer = file.try_clone().unwrap();
    let file = ring.attach(file);
    let _first_entry = pool.acquire(8).unwrap();
    let mut gather = Gather::new();
    for (pool, bytes) in [(&foreign, b"not ours"), (&pool, b"_our own")] {
        let mut range = pool.acquire(8).unwrap();
        range.extend_from_slice(bytes);
        gather.push(range.freeze());
    }
    gather.advance(7).unwrap();
    let (err, mut gather) = ring.writev(file, gather, None).unwrap_err();
    assert_eq!(err, SubmitError::Invalid(InvalidRequest::ForeignBuffer));
    // The registered range that remains is written from inside its entry.
    gather.advance(2).unwrap();
    ring.writev(file, gather, None).unwrap();
    assert_eq!(drain(&mut ring).count, Some(7));
    let mut bytes = [0; 8];
    assert_eq!(rustix::io::pread(&observer, &mut bytes, 0), Ok(7));
    assert_eq!(&bytes[..7], b"our own");
}

#[test]
fn positioned_io_appends_in_a_nonzero_registered_entry() {
    let mut ring = Ring::new(4).unwrap();
    let file = ring.attach(memfd_create("fixed", MemfdFlags::CLOEXEC).unwrap());
    let pool = ring.fixed_pool(2, 8).unwrap();
    let _first_entry = pool.acquire(8).unwrap();
    let _prefix = pool.acquire(2).unwrap();
    let mut range = pool.acquire(6).unwrap();
    range.extend_from_slice(b"hello");
    ring.pwrite(file, range.freeze(), 3).unwrap();
    assert_eq!(drain(&mut ring).count, Some(5));
    let mut range = pool.acquire(6).unwrap();
    range.extend_from_slice(b">");
    ring.pread_append_buffer(file, range, 3).unwrap();
    let events = drain(&mut ring);
    assert_eq!(events.count, Some(5));
    assert_eq!(events.input.unwrap().as_ref(), b">hello");
}

#[test]
fn initialized_send_reports_acceptance_before_returning_the_owner() {
    use kimojio_uring::receipt::{self, IoBufMut};
    use std::rc::Rc;
    struct SendEvents {
        accepted: Option<Id>,
        receipt: receipt::Receipt<(kimojio_uring::FixedChunkMut, Result<usize, OperationError>)>,
        buffer: Option<kimojio_uring::FixedChunkMut>,
    }
    impl Handler for SendEvents {
        fn sent(&mut self, _: &mut Submitter<'_>, id: Id, result: Result<usize, OperationError>) {
            assert_eq!(result, Ok(4));
            assert!(self.accepted.replace(id).is_none());
            assert!(self.receipt.try_take().is_none());
            assert!(self.buffer.is_none());
        }
        fn receipt_ready(&mut self, _: &mut Submitter<'_>, id: Id, _: receipt::Completion) {
            assert_eq!(self.accepted, Some(id));
            let (buffer, result) = self.receipt.try_take().unwrap();
            assert_eq!(result, Ok(4));
            assert!(self.buffer.replace(buffer).is_none());
        }
    }
    let mut ring = Ring::builder()
        .entries(4)
        .report_usage(true)
        .build()
        .unwrap();
    let mut foreign = Ring::new(4).unwrap();
    let pool = ring.fixed_pool(1, 4).unwrap();
    let mut payload = pool.acquire_initialized(4).unwrap();
    payload.as_bytes_mut().copy_from_slice(b"echo");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let socket = Rc::new(listener.accept().unwrap().0.into());
    let (plan, receipt) =
        receipt::send_zc(&socket, payload, rustix::net::SendFlags::NOSIGNAL).split();
    let plan = plan.unwrap();
    let (error, request) = foreign.submit(plan.into_request()).unwrap_err();
    assert_eq!(error, SubmitError::Invalid(InvalidRequest::ForeignBuffer));
    let id = ring.submit(request).unwrap();
    let mut events = SendEvents {
        accepted: None,
        receipt,
        buffer: None,
    };
    let deadline = Instant::now() + Duration::from_secs(3);
    while !ring.is_idle() {
        assert!(Instant::now() < deadline);
        ring.wait_until(deadline, &mut events).unwrap();
    }
    assert_eq!(events.accepted, Some(id));
    assert_eq!(ring.statistics().outstanding, 0);
    assert!(pool.acquire(1).is_none());
    assert_eq!(events.buffer.take().unwrap().as_ref(), b"echo");
    assert!(pool.acquire(4).is_some());
    let mut received = [0; 4];
    peer.read_exact(&mut received).unwrap();
    assert_eq!(&received, b"echo");
}

#[test]
fn receive_then_send_zc_keeps_the_range_through_release() {
    let mut ring = Ring::new(4).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let file = ring.attach(listener.accept().unwrap().0.into());
    let pool = ring.fixed_pool(2, 8).unwrap();
    let _first_entry = pool.acquire(8).unwrap();
    let mut range = pool.acquire(8).unwrap();
    range.extend_from_slice(b">");
    peer.write_all(b"echo").unwrap();
    ring.recv_append_buffer(file, range).unwrap();
    let events = drain(&mut ring);
    assert_eq!(events.count, Some(4));
    let buffer = events.input.unwrap().freeze();
    assert_eq!(buffer.as_ref(), b">echo");
    ring.send(file, buffer, 1, SendMode::ZeroCopy).unwrap();
    assert!(pool.acquire(1).is_none());
    let events = drain(&mut ring);
    assert_eq!(events.count, Some(4));
    let mut echo = [0; 4];
    peer.read_exact(&mut echo).unwrap();
    assert_eq!(&echo, b"echo");
    drop(ring);
    assert!(pool.acquire(1).is_none());
    assert_eq!(events.output.unwrap().as_ref(), b">echo");
    assert!(pool.acquire(8).is_some());
}
