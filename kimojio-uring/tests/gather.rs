// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use kimojio_uring::OperationError;
use kimojio_uring::{
    Buffer, Gather, Handler, Id, InvalidRequest, RangeError, Ring, SendMode, SendUsage,
    SubmitError, Submitter,
};
use rustix::io::Errno;
use std::os::fd::AsFd;
use std::rc::Rc;
use std::time::{Duration, Instant};

#[derive(Default)]
struct Events {
    sent: Vec<(Id, Result<usize, OperationError>)>,
    released: Vec<(Id, Gather, SendUsage)>,
    writes: Vec<(Id, Result<usize, OperationError>, Gather)>,
}

impl Handler for Events {
    fn sent(&mut self, _: &mut Submitter<'_>, id: Id, result: Result<usize, OperationError>) {
        self.sent.push((id, result));
    }
    fn releasedv(&mut self, _: &mut Submitter<'_>, id: Id, batch: Gather, transfer: SendUsage) {
        assert!(self.sent.iter().any(|s| s.0 == id));
        self.released.push((id, batch, transfer));
    }
    fn writtenv(
        &mut self,
        _: &mut Submitter<'_>,
        id: Id,
        result: Result<usize, OperationError>,
        gather: Gather,
    ) {
        self.writes.push((id, result, gather));
    }
}

#[test]
fn gathered_datagram_is_one_message_and_reuses_the_returned_ranges() {
    let (tx, rx) = std::os::unix::net::UnixDatagram::pair().unwrap();
    rx.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut ring = Ring::new(1).unwrap();
    let file = ring.attach(tx.into());
    let mut events = Events::default();
    let mut batch = Gather::new();
    batch.push(Buffer::Owned(b"head".to_vec()));
    batch
        .push_range(Buffer::Owned(b".body.".to_vec()), 1..5)
        .unwrap();
    ring.nop().unwrap();
    let (err, mut batch) = ring.sendv(file, batch, SendMode::Copy).unwrap_err();
    assert_eq!(err, SubmitError::Full);
    ring.wait(&mut events).unwrap();
    for expected in [&b"headbody"[..], b"dbody"] {
        let id = ring.sendv(file, batch, SendMode::Copy).unwrap();
        until(&mut ring, &mut events, |e| !e.released.is_empty());
        assert_eq!(events.sent.pop(), Some((id, Ok(expected.len()))));
        let (key, returned, usage) = events.released.pop().unwrap();
        assert_eq!((key, usage), (id, SendUsage::Unknown));
        let mut data = [0; 16];
        let n = rx.recv(&mut data).unwrap();
        assert_eq!(&data[..n], expected);
        batch = returned;
        batch.advance(3).unwrap();
    }
}

#[test]
fn failed_gathered_send_returns_every_owner_once() {
    let (tx, _rx) = std::os::unix::net::UnixStream::pair().unwrap();
    let mut ring = Ring::new(4).unwrap();
    let file = ring.attach(tx.into());
    let mut events = Events::default();
    let mut batch = Gather::new();
    batch.push(Buffer::Owned(b"one".to_vec()));
    batch.push(Buffer::Owned(b"two".to_vec()));
    let id = ring.sendv(file, batch, SendMode::ZeroCopy).unwrap();
    until(&mut ring, &mut events, |e| !e.released.is_empty());
    assert!(ring.is_idle());
    assert_eq!(
        events.sent,
        [(id, Err(OperationError::Os(Errno::OPNOTSUPP)))]
    );
    assert_eq!(events.released.len(), 1);
    let (key, returned, usage) = events.released.pop().unwrap();
    assert_eq!((key, usage), (id, SendUsage::Unknown));
    assert!(returned.slices().eq([b"one".as_slice(), b"two"]));
}

#[test]
fn pipe_short_write_stops_exactly_between_segments() {
    use rustix::pipe::{PipeFlags, fcntl_getpipe_size, pipe_with};
    let (rx, tx) = pipe_with(PipeFlags::NONBLOCK | PipeFlags::CLOEXEC).unwrap();
    let capacity = fcntl_getpipe_size(&tx).unwrap();
    let mut ring = Ring::new(2).unwrap();
    let file = ring.attach(tx);
    let mut events = Events::default();
    let mut batch = Gather::new();
    batch.push(Buffer::Owned(vec![42; capacity]));
    batch.push(Buffer::Owned(b"suffix".to_vec()));
    ring.writev(file, batch, None).unwrap();
    until(&mut ring, &mut events, |e| !e.writes.is_empty());
    let (_, result, mut batch) = events.writes.pop().unwrap();
    assert_eq!(result, Ok(capacity));
    batch.advance(result.unwrap()).unwrap();
    let mut bytes = vec![0; capacity];
    assert_eq!(rustix::io::read(&rx, &mut bytes[..]).unwrap(), capacity);
    assert!(bytes.iter().all(|&b| b == 42));
    ring.writev(file, batch, None).unwrap();
    until(&mut ring, &mut events, |e| !e.writes.is_empty());
    assert_eq!(events.writes[0].1, Ok(6));
    let n = rustix::io::read(&rx, &mut bytes[..]).unwrap();
    assert_eq!(&bytes[..n], b"suffix");
}

#[test]
fn zero_copy_short_sends_retry_at_acceptance_and_release_once() {
    use std::io::Read;
    use std::net::{TcpListener, TcpStream};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let tx = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (mut rx, _) = listener.accept().unwrap();
    rx.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    rustix::net::sockopt::set_socket_send_buffer_size(&tx, 4096).unwrap();
    let mut ring = Ring::builder().report_usage(true).build().unwrap();
    let file = ring.register(tx.as_fd()).unwrap();
    let mut events = Events::default();
    let mut batch = Gather::new();
    batch.push(Buffer::Owned(b"header".to_vec()));
    batch.push(Buffer::Owned(
        (0..262144).map(|i| (i % 251) as u8).collect(),
    ));
    batch.push(Buffer::Owned(b"end".to_vec()));
    let expected: Vec<_> = batch.slices().flatten().copied().collect();
    let mut actual = vec![0; expected.len()];
    let mut ids = Vec::new();
    while !batch.is_empty() {
        let start = actual.len() - batch.remaining();
        let id = ring
            .sendv(file, batch.retained(), SendMode::ZeroCopy)
            .unwrap();
        ids.push((id, batch.remaining()));
        until(&mut ring, &mut events, |e| e.sent.len() == ids.len());
        let (key, result) = *events.sent.last().unwrap();
        assert_eq!(key, id);
        let n = result.unwrap();
        assert!(n > 0);
        batch.advance(n).unwrap();
        rx.read_exact(&mut actual[start..start + n]).unwrap();
    }
    ring.close(file).unwrap();
    until(&mut ring, &mut events, |e| e.released.len() == ids.len());
    assert!(ring.is_idle());
    assert!(ids.len() > 1);
    for (id, len) in ids {
        let (_, g, usage) = events.released.iter().find(|e| e.0 == id).unwrap();
        assert_eq!(g.remaining(), len);
        assert_ne!(*usage, SendUsage::Unknown);
    }
    assert_eq!(actual, expected);
}

fn until(ring: &mut Ring, events: &mut Events, done: impl Fn(&Events) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !done(events) {
        assert!(Instant::now() < deadline, "missing completion");
        ring.wait_until(deadline, events).unwrap();
    }
}

#[test]
fn writev_preserves_offsets_ranges_and_refused_owners() {
    use rustix::fs::{MemfdFlags, memfd_create, tell};
    let mut ring = Ring::new(1).unwrap();
    let observer = memfd_create(c"gather", MemfdFlags::CLOEXEC).unwrap();
    let file = ring.register(observer.as_fd()).unwrap();
    let mut batch = Gather::new();
    batch
        .push_range(Buffer::Owned(b"_abc_".to_vec()), 1..4)
        .unwrap();
    batch.push(Buffer::Shared(Rc::from(&b"def"[..])));
    let (err, batch) = ring.writev(file, batch, Some(u64::MAX)).unwrap_err();
    assert_eq!(err, SubmitError::Invalid(InvalidRequest::InvalidOffset));
    let mut events = Events::default();
    let id = ring.writev(file, batch, None).unwrap();
    until(&mut ring, &mut events, |e| !e.writes.is_empty());
    let (key, result, mut batch) = events.writes.pop().unwrap();
    assert_eq!((key, result), (id, Ok(6)));
    batch.advance(2).unwrap();
    ring.writev(file, batch, Some(0)).unwrap();
    until(&mut ring, &mut events, |e| !e.writes.is_empty());
    assert_eq!(events.writes[0].1, Ok(4));
    assert_eq!(tell(&observer).unwrap(), 6);
    let mut bytes = [0; 6];
    assert_eq!(rustix::io::pread(&observer, &mut bytes, 0).unwrap(), 6);
    assert_eq!(&bytes, b"cdefef");
    let mut many = Gather::new();
    let byte = Rc::<[u8]>::from([42]);
    for _ in 0..1025 {
        many.push(Buffer::Shared(byte.clone()));
    }
    let (err, mut many) = ring.writev(file, many, None).unwrap_err();
    assert_eq!(err, SubmitError::Invalid(InvalidRequest::TooManyBuffers));
    many.advance(1).unwrap();
    ring.writev(file, many, None).unwrap();
    until(&mut ring, &mut events, |e| e.writes.len() == 2);
    assert_eq!(events.writes[1].1, Ok(1024));
}

#[test]
fn retained_ranges_advance_independently_and_release_consumed_owners() {
    let mut batch = Gather::new();
    let bytes = b"_abc_".to_vec();
    let ptr = bytes.as_ptr();
    let (_, original) = batch.push_range(Buffer::Owned(bytes), 1..6).unwrap_err();
    batch.push_range(original, 1..4).unwrap();
    batch.push(Buffer::Owned(Vec::new()));
    batch.push(Buffer::Shared(Rc::from(&b"def"[..])));
    let mut retry = batch.retained();
    assert_eq!(retry.advance(7), Err(RangeError));
    retry.advance(2).unwrap();
    assert_eq!(
        retry.slices().flatten().copied().collect::<Vec<_>>(),
        b"cdef"
    );
    assert_eq!(batch.remaining(), 6);
    let (Buffer::SharedVec(owner), range) = batch.pop_front().unwrap() else {
        panic!()
    };
    assert_eq!(range, 1..4);
    retry.advance(1).unwrap();
    let original = Rc::try_unwrap(owner).unwrap();
    assert_eq!(original.as_ptr(), ptr);
    assert_eq!(retry.slices().next().unwrap(), b"def");
    retry.advance(3).unwrap();
    assert!(retry.is_empty());
}

#[test]
fn a_long_lived_gather_always_writes_its_remaining_ranges() {
    use rustix::fs::{MemfdFlags, memfd_create};
    let mut ring = Ring::new(1).unwrap();
    let observer = memfd_create(c"gather", MemfdFlags::CLOEXEC).unwrap();
    let file = ring.register(observer.as_fd()).unwrap();
    let mut events = Events::default();
    let mut batch = Gather::new();
    let mut expected = Vec::new();
    // Push at different fill levels, including empty, and stop inside,
    // between and past ranges.
    for step in 0..60usize {
        for _ in 0..step % 4 {
            let bytes: Vec<u8> = (0..5).map(|i| (step * 5 + i) as u8).collect();
            expected.extend(&bytes[1..4]);
            batch.push_range(Buffer::Owned(bytes), 1..4).unwrap();
        }
        ring.writev(file, batch, Some(0)).unwrap();
        until(&mut ring, &mut events, |e| !e.writes.is_empty());
        let (_, result, returned) = events.writes.pop().unwrap();
        assert_eq!(result, Ok(expected.len()));
        let mut bytes = vec![0; expected.len()];
        rustix::io::pread(&observer, &mut bytes[..], 0).unwrap();
        assert_eq!(bytes, expected);
        batch = returned;
        let consumed = (step * 7 % 11).min(batch.remaining());
        batch.advance(consumed).unwrap();
        expected.drain(..consumed);
        if step % 9 == 8
            && let Some((_, range)) = batch.pop_front()
        {
            expected.drain(..range.len());
        }
    }
}
