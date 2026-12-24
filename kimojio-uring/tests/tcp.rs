// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use kimojio_uring::OperationError;
use kimojio_uring::{
    Batch, Buffer, Chunk, CloseError, File, Group, Handler, Id, InvalidRequest, ReadinessHint,
    ReceiveEnd, ReceiveMode, Ring, RingError, SendMode, SendUsage, SubmitError, Submitter,
};
use rustix::fd::{AsFd, OwnedFd};
use rustix::io::Errno;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::rc::Rc;
use std::time::{Duration, Instant};

fn pair() -> (OwnedFd, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    peer.set_nodelay(true).unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    (listener.accept().unwrap().0.into(), peer)
}

fn attached_pair(ring: &mut Ring) -> (File, TcpStream) {
    let (fd, peer) = pair();
    (ring.attach(fd), peer)
}

fn registered_pair(ring: &mut Ring) -> (File, TcpStream) {
    let (fd, peer) = pair();
    (ring.register(fd.as_fd()).unwrap(), peer)
}

#[derive(Default)]
struct Events {
    nonempty: bool,
    transfers: Vec<SendUsage>,
    owned: Vec<(Id, Result<usize, OperationError>, Vec<u8>)>,
    sends: Vec<(Id, Result<usize, OperationError>)>,
    releases: Vec<(Id, Buffer)>,
    chunks: Vec<Chunk>,
    batches: Vec<usize>,
    ends: Vec<(Id, Result<ReceiveEnd, OperationError>)>,
}

impl Events {
    fn received_bytes(&self) -> usize {
        self.chunks.iter().map(|c| c.as_ref().len()).sum()
    }
}

impl Handler for Events {
    fn released_with_usage(
        &mut self,
        submit: &mut Submitter<'_>,
        id: Id,
        buffer: Buffer,
        transfer: SendUsage,
    ) {
        self.transfers.push(transfer);
        self.released(submit, id, buffer);
    }

    fn received_into(
        &mut self,
        _: &mut Submitter<'_>,
        id: Id,
        result: Result<usize, OperationError>,
        bytes: Vec<u8>,
        nonempty: bool,
    ) {
        self.nonempty = nonempty;
        self.owned.push((id, result, bytes));
    }

    fn sent(&mut self, _: &mut Submitter<'_>, id: Id, result: Result<usize, OperationError>) {
        self.sends.push((id, result));
    }

    fn released(&mut self, _: &mut Submitter<'_>, id: Id, buffer: Buffer) {
        assert!(self.sends.iter().any(|&(sent, _)| sent == id));
        self.releases.push((id, buffer));
    }

    fn received(&mut self, _: &mut Submitter<'_>, _: Id, batch: Batch<'_>) {
        self.nonempty = batch.socket_nonempty();
        let before = self.chunks.len();
        self.chunks.extend(batch);
        self.batches.push(self.chunks.len() - before);
    }

    fn ended(&mut self, _: &mut Submitter<'_>, id: Id, result: Result<ReceiveEnd, OperationError>) {
        self.ends.push((id, result));
    }
}

fn until(ring: &mut Ring, events: &mut Events, done: impl Fn(&Events) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !done(events) {
        ring.poll(events).unwrap();
        assert!(
            Instant::now() < deadline,
            "batches {:?}, ends {:?}, sends {:?}",
            events.batches,
            events.ends,
            events.sends
        );
        std::thread::yield_now();
    }
}

#[test]
fn poll_completes_a_pending_receive_with_either_taskrun_policy() {
    for deferred in [true, false] {
        let mut ring = Ring::builder().defer_taskrun(deferred).build().unwrap();
        let (file, mut peer) = attached_pair(&mut ring);
        let mut events = Events::default();
        let id = ring.recv_append(file, Vec::with_capacity(1)).unwrap();
        assert_eq!(ring.poll(&mut events).unwrap(), 0);
        peer.write_all(b"x").unwrap();
        until(&mut ring, &mut events, |e| !e.owned.is_empty());
        assert_eq!(events.owned, [(id, Ok(1), vec![b'x'])]);
        assert!(ring.is_idle());
    }
}

#[test]
fn timed_receive_needs_two_entries_before_taking_the_buffer() {
    let mut ring = Ring::new(1).unwrap();
    let (file, _peer) = attached_pair(&mut ring);
    let buffer = Vec::with_capacity(8);
    let ptr = buffer.as_ptr();
    let request = kimojio_uring::op::recv_append(file, buffer).timeout(Duration::ZERO);
    let (error, returned) = ring.submit(request).unwrap_err();
    assert_eq!(error, SubmitError::Invalid(InvalidRequest::BatchTooLarge));
    assert_eq!(returned.0.request.0.buffer.as_ref().as_ptr(), ptr);
    assert!(ring.is_idle());
    ring.nop().unwrap();
}

#[test]
fn linked_timeout_returns_the_receive_once_and_preserves_explicit_cancellation() {
    use kimojio_uring::op;
    let mut ring = Ring::new(4).unwrap();
    let (file, mut peer) = attached_pair(&mut ring);
    let mut events = Events::default();
    let mut bytes = Vec::with_capacity(8);
    bytes.push(b'a');
    let ptr = bytes.as_ptr();
    let request = op::recv_append(file, bytes).timeout(Duration::MAX);
    let (err, request) = ring.submit(request).unwrap_err();
    assert_eq!(err, SubmitError::Invalid(InvalidRequest::TimeoutTooLong));
    let id = ring
        .submit(request.0.request.deadline(Instant::now()))
        .unwrap();
    until(&mut ring, &mut events, |e| !e.owned.is_empty());
    let (done, result, buffer) = events.owned.pop().unwrap();
    assert_eq!((done, result), (id, Err(OperationError::TimedOut)));
    assert_eq!(buffer.as_ptr(), ptr);
    assert_eq!(buffer, b"a");
    let id = ring
        .submit(op::recv_append(file, buffer).timeout(Duration::from_millis(1)))
        .unwrap();
    until(&mut ring, &mut events, |e| !e.owned.is_empty());
    let (done, result, buffer) = events.owned.pop().unwrap();
    assert_eq!((done, result), (id, Err(OperationError::TimedOut)));
    assert_eq!(buffer.as_ptr(), ptr);
    let request = op::recv_append(file, buffer).timeout(Duration::from_secs(30));
    let id = ring.submit(request).unwrap();
    ring.cancel(id).unwrap();
    until(&mut ring, &mut events, |e| !e.owned.is_empty());
    let (done, result, buffer) = events.owned.pop().unwrap();
    assert_eq!((done, result), (id, Err(OperationError::Canceled)));
    peer.write_all(b"b").unwrap();
    let id = ring
        .submit(op::recv_append(file, buffer).timeout(Duration::from_secs(30)))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !ring.is_idle() {
        assert!(ring.wait_until(deadline, &mut events).unwrap() > 0);
    }
    assert_eq!(events.owned, [(id, Ok(1), b"ab".to_vec())]);
}

#[test]
fn foreign_operation_cannot_cancel_a_local_receive() {
    let mut other = Ring::new(4).unwrap();
    let (other_file, _other_peer) = attached_pair(&mut other);
    let other_group = other.provide(2, 128, ReceiveMode::Whole).unwrap();
    let foreign = other.recv_multishot(other_file, other_group).unwrap();

    let mut ring = Ring::new(4).unwrap();
    let (file, peer) = attached_pair(&mut ring);
    let group = ring.provide(2, 128, ReceiveMode::Whole).unwrap();
    let local = ring.recv_multishot(file, group).unwrap();
    assert_eq!(
        ring.cancel(foreign),
        Ok(kimojio_uring::CancelStatus::TooLate)
    );
    assert_ne!(local, foreign);
    peer.shutdown(Shutdown::Write).unwrap();
    let mut events = Events::default();
    until(&mut ring, &mut events, |e| !e.ends.is_empty());
    assert_eq!(events.ends, [(local, Ok(ReceiveEnd::Eof))]);
}

#[test]
fn foreign_group_cannot_select_a_replacement_rings_pool() {
    let foreign = Ring::new(4)
        .unwrap()
        .provide(2, 128, ReceiveMode::Whole)
        .unwrap();
    let mut ring = Ring::new(4).unwrap();
    let (file, _peer) = attached_pair(&mut ring);
    let local = ring.provide(2, 256, ReceiveMode::Whole).unwrap();
    assert_eq!(
        ring.recv_multishot(file, foreign),
        Err(SubmitError::Invalid(InvalidRequest::UnknownGroup))
    );
    assert_ne!(local, foreign);
    assert!(ring.is_idle());
    ring.recv_multishot(file, local).unwrap();
}

#[test]
fn larger_completion_queue_does_not_expand_submission_capacity() {
    let mut ring = Ring::builder()
        .entries(1)
        .completion_entries(17)
        .build()
        .unwrap();
    assert_eq!(ring.completion_entries(), 32);
    let (file, _peer) = attached_pair(&mut ring);
    let group = ring.provide(4, 128, ReceiveMode::Whole).unwrap();
    let id = ring.recv_multishot(file, group).unwrap();
    assert_eq!(ring.cancel(id), Err(kimojio_uring::QueueFull));
    assert!(matches!(
        Ring::builder().entries(8).completion_entries(2).build(),
        Err(RingError::Kernel(Errno::INVAL))
    ));
}

#[test]
fn owned_receive_appends_in_place_and_preserves_bytes_on_eof_and_cancel() {
    let mut ring = Ring::new(2).unwrap();
    let (file, mut peer) = attached_pair(&mut ring);
    let mut events = Events::default();
    let mut buffer = Vec::with_capacity(64);
    buffer.extend_from_slice(b"partial");
    let ptr = buffer.as_ptr();
    let id = ring.recv_append(file, buffer).unwrap();
    ring.cancel(id).unwrap();
    until(&mut ring, &mut events, |e| !e.owned.is_empty());
    let (canceled, result, mut buffer) = events.owned.pop().unwrap();
    assert_eq!((canceled, result), (id, Err(OperationError::Canceled)));
    assert_eq!(buffer, b"partial");
    peer.write_all(b" frame").unwrap();
    peer.shutdown(Shutdown::Write).unwrap();
    loop {
        let len = buffer.len();
        let id = ring.recv_append(file, buffer).unwrap();
        until(&mut ring, &mut events, |e| !e.owned.is_empty());
        let (completed, result, returned) = events.owned.pop().unwrap();
        assert_eq!(completed, id);
        buffer = returned;
        assert_eq!(ptr, buffer.as_ptr());
        assert_eq!(result, Ok(buffer.len() - len));
        if len == buffer.len() {
            break;
        }
    }
    assert_eq!(buffer, b"partial frame");
    buffer.resize(buffer.capacity(), 0);
    let (err, returned) = ring.recv_append(file, buffer).unwrap_err();
    assert_eq!(err, SubmitError::Invalid(InvalidRequest::NoSpareCapacity));
    assert_eq!(ptr, returned.as_ptr());
}

#[test]
fn local_validation_is_distinct_from_kernel_rejection() {
    assert!(matches!(Ring::new(0), Err(RingError::Kernel(Errno::INVAL))));
    let mut ring = Ring::new(1).unwrap();
    assert_eq!(
        ring.provide(3, 1024, ReceiveMode::Whole),
        Err(RingError::InvalidPoolSize)
    );
    let (file, _peer) = attached_pair(&mut ring);
    let (error, buffer) = ring
        .send(file, Buffer::Owned(vec![42]), 2, SendMode::Copy)
        .unwrap_err();
    assert_eq!(error, SubmitError::Invalid(InvalidRequest::InvalidOffset));
    assert_eq!(buffer.as_ref(), &[42]);
    assert!(ring.is_idle());
    ring.send(file, buffer, 0, SendMode::Copy).unwrap();
}

#[test]
fn send_admission_release_and_stale_cancel() {
    let mut ring = Ring::builder()
        .entries(1)
        .registered_files(1)
        .build()
        .unwrap();
    for (file, mut peer) in [attached_pair(&mut ring), registered_pair(&mut ring)] {
        check_send_modes(&mut ring, file, &mut peer);
        ring.close(file).unwrap();
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }
}

fn check_send_modes(ring: &mut Ring, file: File, peer: &mut TcpStream) {
    let mut events = Events::default();
    let mut old = None;
    for mode in [
        SendMode::Copy,
        SendMode::ZeroCopy,
        SendMode::ZeroCopyWaitAll,
    ] {
        let bytes = vec![42; 16385];
        let ptr = bytes.as_ptr();
        let id = ring
            .send(file, Buffer::Owned(bytes), 1, mode)
            .map_err(|e| e.0)
            .unwrap();
        if let Some(previous) = old {
            assert_eq!(
                ring.cancel(previous),
                Ok(kimojio_uring::CancelStatus::TooLate)
            );
        }
        old = Some(id);
        let (error, buffer) = ring
            .send(file, Buffer::Owned(vec![9]), 0, mode)
            .unwrap_err();
        assert_eq!(error, SubmitError::Full);
        assert_eq!(buffer.as_ref(), &[9]);
        ring.wait(&mut events).unwrap();
        let mut received = [0; 16384];
        peer.read_exact(&mut received).unwrap();
        assert_eq!(received, [42; 16384]);
        until(ring, &mut events, |e| !e.releases.is_empty());
        assert_eq!(events.sends, [(id, Ok(16384))]);
        let (released, buf) = events.releases.pop().unwrap();
        assert_eq!(released, id);
        assert_eq!(buf.as_ref().as_ptr(), ptr);
        assert!(ring.is_idle());
        events.sends.clear();
    }
}

fn assert_invalid_file(ring: &mut Ring, file: File, group: Group) {
    let (error, buffer) = ring
        .send(file, Buffer::Owned(vec![42]), 0, SendMode::Copy)
        .unwrap_err();
    assert_eq!(error, SubmitError::Invalid(InvalidRequest::InvalidFile));
    assert_eq!(buffer.as_ref(), &[42]);
    assert_eq!(
        ring.recv_multishot(file, group),
        Err(SubmitError::Invalid(InvalidRequest::InvalidFile))
    );
    assert!(matches!(ring.close(file), Err(CloseError::InvalidFile)));
}

#[test]
fn promotion_preserves_staged_io_and_failure_leaves_the_socket_usable() {
    let mut ring = Ring::builder().registered_files(1).build().unwrap();
    let (file, mut peer) = attached_pair(&mut ring);
    let (other, mut second) = attached_pair(&mut ring);
    let id = ring.recv_append(file, Vec::with_capacity(8)).unwrap();
    ring.promote(file).unwrap();
    ring.promote(file).unwrap();
    assert_eq!(ring.promote(other), Err(RingError::RegisteredFilesFull));
    let mut events = Events::default();
    peer.write_all(b"a").unwrap();
    until(&mut ring, &mut events, |e| !e.owned.is_empty());
    assert_eq!(events.owned[0], (id, Ok(1), vec![b'a']));
    for (socket, reader) in [(file, &mut peer), (other, &mut second)] {
        ring.send(socket, Buffer::Owned(vec![42]), 0, SendMode::Copy)
            .unwrap();
        events.releases.clear();
        until(&mut ring, &mut events, |e| !e.releases.is_empty());
        let mut byte = [0];
        reader.read_exact(&mut byte).unwrap();
        assert_eq!(byte, [42]);
    }
    ring.close(file).unwrap();
    assert_eq!(ring.promote(file), Err(RingError::InvalidFile));
    ring.promote(other).unwrap();
}

#[test]
fn foreign_and_closed_files_cannot_name_live_files() {
    let new_ring = || {
        Ring::builder()
            .entries(4)
            .registered_files(1)
            .build()
            .unwrap()
    };
    let mut ring = new_ring();
    let mut foreign = new_ring();
    let group = ring.provide(4, 512, ReceiveMode::Whole).unwrap();
    let (ordinary, mut ordinary_peer) = attached_pair(&mut ring);
    let (fixed, mut fixed_peer) = registered_pair(&mut ring);
    for (file, _peer) in [attached_pair(&mut foreign), registered_pair(&mut foreign)] {
        assert_invalid_file(&mut ring, file, group);
    }

    let (next_fd, mut next_peer) = pair();
    assert!(matches!(
        ring.register(next_fd.as_fd()),
        Err(RingError::RegisteredFilesFull)
    ));
    ring.close(ordinary).unwrap();
    ring.close(fixed).unwrap();
    assert_eq!(ordinary_peer.read(&mut [0]).unwrap(), 0);
    assert_eq!(fixed_peer.read(&mut [0]).unwrap(), 0);

    let (_next_ordinary, _peer) = attached_pair(&mut ring);
    let next = ring.register(next_fd.as_fd()).unwrap();
    drop(next_fd);
    for file in [ordinary, fixed] {
        assert_invalid_file(&mut ring, file, group);
    }
    let id = ring.recv_multishot(next, group).unwrap();
    let mut events = Events::default();
    for byte in [1, 2] {
        next_peer.write_all(&[byte]).unwrap();
        until(&mut ring, &mut events, |e| !e.chunks.is_empty());
        assert_eq!(events.chunks.pop().unwrap().as_ref(), &[byte]);
    }
    next_peer.shutdown(Shutdown::Write).unwrap();
    until(&mut ring, &mut events, |e| !e.ends.is_empty());
    assert_eq!(events.ends, [(id, Ok(ReceiveEnd::Eof))]);
    ring.close(next).unwrap();
    assert_eq!(next_peer.read(&mut [0]).unwrap(), 0);
}

#[test]
fn close_drains_staged_work_even_with_a_full_queue() {
    let mut ring = Ring::new(1).unwrap();
    let group = ring.provide(2, 512, ReceiveMode::Whole).unwrap();
    let (file, mut peer) = registered_pair(&mut ring);
    let recv = ring.recv_multishot(file, group).unwrap();
    ring.close(file).unwrap();
    assert_invalid_file(&mut ring, file, group);
    let (next, _peer) = pair();
    assert_eq!(
        ring.register(next.as_fd()),
        Err(RingError::RegisteredFilesFull)
    );

    let mut events = Events::default();
    ring.wait(&mut events).unwrap();
    until(&mut ring, &mut events, |e| !e.ends.is_empty());
    assert_eq!(events.ends, [(recv, Err(OperationError::Canceled))]);
    assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    let replacement = ring.register(next.as_fd()).unwrap();
    assert_ne!(replacement, file);
    assert_invalid_file(&mut ring, file, group);
}

#[test]
fn close_targets_only_the_operations_of_that_handle() {
    let mut ring = Ring::new(4).unwrap();
    let group = ring.provide(8, 512, ReceiveMode::Whole).unwrap();
    let (fd, mut peer) = pair();
    let fixed = ring.register(fd.as_fd()).unwrap();
    let ordinary = ring.attach(fd);
    let recv = ring.recv_multishot(fixed, group).unwrap();
    // Neither request can receive bytes until the first handle is retired.
    let other = ring.recv_multishot(ordinary, group).unwrap();
    let mut events = Events::default();
    ring.poll(&mut events).unwrap();
    ring.close(ordinary).unwrap();
    until(&mut ring, &mut events, |e| !e.ends.is_empty());
    assert_eq!(events.ends, [(other, Err(OperationError::Canceled))]);
    events.ends.clear();
    peer.write_all(b"still open").unwrap();
    until(&mut ring, &mut events, |e| !e.chunks.is_empty());
    assert_eq!(events.chunks[0].as_ref(), b"still open");
    let send = ring
        .send(fixed, Buffer::Owned(vec![4; 256]), 0, SendMode::ZeroCopy)
        .unwrap();
    ring.close(fixed).unwrap();
    until(&mut ring, &mut events, |e| {
        !e.ends.is_empty() && !e.releases.is_empty()
    });
    assert_eq!(events.ends, [(recv, Err(OperationError::Canceled))]);
    assert!(
        matches!(events.sends.as_slice(), [(id, Ok(256) | Err(OperationError::Canceled))] if *id == send)
    );
    assert_eq!(events.releases[0].0, send);
    assert!(ring.is_idle());
}

#[test]
fn dropping_staged_work_does_not_send_or_retain_resources() {
    let bytes = Rc::<[u8]>::from(&b"never submitted"[..]);
    let mut ring = Ring::new(4).unwrap();
    let (file, mut peer) = attached_pair(&mut ring);
    let id = ring
        .send(file, Buffer::Shared(bytes.clone()), 0, SendMode::ZeroCopy)
        .unwrap();
    ring.cancel(id).unwrap();
    drop(ring);
    assert_eq!(Rc::strong_count(&bytes), 1);
    assert_eq!(peer.read(&mut [0]).unwrap(), 0);
}

#[test]
fn poll_first_reports_queued_input_and_preserves_copy_reporting() {
    let mut ring = Ring::builder().report_usage(true).build().unwrap();
    let (file, mut peer) = attached_pair(&mut ring);
    let mut events = Events::default();
    peer.write_all(b"ab").unwrap();
    ring.recv_append_with_hint(file, Vec::with_capacity(1), ReadinessHint::PollFirst)
        .unwrap();
    until(&mut ring, &mut events, |e| !e.owned.is_empty());
    assert_eq!(events.owned[0].2, b"a");
    assert!(events.nonempty);
    let group = ring.provide(4, 128, ReceiveMode::Whole).unwrap();
    let recv = ring
        .recv_multishot_with_hint(file, group, ReadinessHint::PollFirst)
        .unwrap();
    until(&mut ring, &mut events, |e| !e.chunks.is_empty());
    let chunk = events.chunks.pop().unwrap();
    assert_eq!(chunk.as_ref(), b"b");
    ring.send_with_hint(
        file,
        Buffer::Received(chunk),
        0,
        SendMode::ZeroCopy,
        ReadinessHint::PollFirst,
    )
    .unwrap();
    until(&mut ring, &mut events, |e| !e.releases.is_empty());
    assert_ne!(events.transfers[0], SendUsage::Unknown);
    let mut echoed = [0];
    peer.read_exact(&mut echoed).unwrap();
    assert_eq!(&echoed, b"b");
    ring.cancel(recv).unwrap();
    until(&mut ring, &mut events, |e| !e.ends.is_empty());
}

#[test]
fn usage_reporting_does_not_replace_the_send_result() {
    for enabled in [false, true] {
        let mut ring = Ring::builder().report_usage(enabled).build().unwrap();
        let (file, mut peer) = attached_pair(&mut ring);
        let mut events = Events::default();
        let id = ring
            .send(
                file,
                Buffer::Owned(vec![7; 8192]),
                0,
                SendMode::ZeroCopyWaitAll,
            )
            .unwrap();
        until(&mut ring, &mut events, |e| !e.sends.is_empty());
        assert_eq!(events.sends, [(id, Ok(8192))]);
        peer.read_exact(&mut [0; 8192]).unwrap();
        until(&mut ring, &mut events, |e| !e.releases.is_empty());
        assert_eq!(events.releases[0].0, id);
        if enabled {
            assert!(matches!(
                events.transfers[..],
                [SendUsage::Copied | SendUsage::ZeroCopy]
            ));
        } else {
            assert_eq!(events.transfers, [SendUsage::Unknown]);
        }
    }
}

#[test]
fn a_send_that_awaits_its_release_cannot_be_canceled() {
    #[derive(Default)]
    struct Cancel {
        attempt: Option<Result<kimojio_uring::CancelStatus, kimojio_uring::QueueFull>>,
        released: bool,
    }
    impl Handler for Cancel {
        fn sent(
            &mut self,
            submit: &mut Submitter<'_>,
            id: Id,
            result: Result<usize, OperationError>,
        ) {
            assert_eq!(result, Ok(1));
            self.attempt = Some(submit.cancel(id));
        }
        fn released(&mut self, _: &mut Submitter<'_>, _: Id, _: Buffer) {
            self.released = true;
        }
    }
    let mut ring = Ring::new(4).unwrap();
    let (file, _peer) = attached_pair(&mut ring);
    let mut handler = Cancel::default();
    ring.send(file, Buffer::Owned(vec![1]), 0, SendMode::ZeroCopy)
        .unwrap();
    while !ring.is_idle() {
        ring.wait(&mut handler).unwrap();
    }
    assert_eq!(
        handler.attempt,
        Some(Ok(kimojio_uring::CancelStatus::TooLate))
    );
    assert!(handler.released);
}

#[test]
fn short_send_retries_only_the_unsent_suffix() {
    let mut ring = Ring::new(4).unwrap();
    let (fd, mut peer) = pair();
    // Keep the peer idle until each send reports how much the socket accepted.
    rustix::net::sockopt::set_socket_send_buffer_size(&fd, 4096).unwrap();
    let file = ring.attach(fd);
    let bytes: Rc<[u8]> = (0..256 * 1024).map(|i| (i % 251) as u8).collect();
    let mut received = vec![0; bytes.len()];
    let mut events = Events::default();
    let mut offset = 0;
    while offset < bytes.len() {
        let id = ring
            .send(
                file,
                Buffer::Shared(bytes.clone()),
                offset,
                SendMode::ZeroCopy,
            )
            .unwrap();
        let before = events.sends.len();
        until(&mut ring, &mut events, |e| e.sends.len() > before);
        let &(sent, result) = events.sends.last().unwrap();
        assert_eq!(sent, id);
        let n = result.unwrap();
        assert!(n > 0);
        peer.read_exact(&mut received[offset..offset + n]).unwrap();
        offset += n;
    }
    assert!(events.sends.len() > 1, "expected a short send");
    until(&mut ring, &mut events, |e| {
        e.releases.len() == e.sends.len()
    });
    assert!(ring.is_idle());
    assert_eq!(&received[..], &bytes[..]);
}

#[test]
fn unsupported_zero_copy_still_releases_the_original_buffer() {
    let (socket, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
    let mut ring = Ring::new(8).unwrap();
    let file = ring.attach(socket.into());
    let mut events = Events::default();
    let id = ring
        .send(file, Buffer::Owned(vec![7; 64]), 0, SendMode::ZeroCopy)
        .unwrap();
    until(&mut ring, &mut events, |e| !e.releases.is_empty());
    assert_eq!(
        events.sends,
        [(id, Err(OperationError::Os(Errno::OPNOTSUPP)))]
    );
    assert_eq!(events.releases.len(), 1);
    assert_eq!(events.releases[0].1.as_ref(), &[7; 64]);
    assert!(ring.is_idle());
}

#[test]
fn concurrent_streams_share_whole_buffers_but_use_distinct_ordered_groups() {
    for mode in [
        ReceiveMode::Whole,
        ReceiveMode::Bundle,
        ReceiveMode::Incremental,
    ] {
        let mut ring = Ring::builder()
            .entries(8)
            .registered_files(1)
            .build()
            .unwrap();
        let group = match ring.provide(8, 512, mode) {
            Ok(group) => group,
            Err(RingError::BundlesUnsupported) if mode == ReceiveMode::Bundle => continue,
            Err(RingError::IncrementalUnsupported(_)) if mode == ReceiveMode::Incremental => {
                continue;
            }
            Err(error) => panic!("{error}"),
        };
        let (first, mut a) = attached_pair(&mut ring);
        let (second, mut b) = registered_pair(&mut ring);
        let id = ring.recv_multishot(first, group).unwrap();
        let other = if mode == ReceiveMode::Whole {
            group
        } else {
            assert_eq!(
                ring.recv_multishot(second, group),
                Err(SubmitError::GroupBusy)
            );
            ring.provide(8, 512, mode).unwrap()
        };
        let second_id = ring.recv_multishot(second, other).unwrap();
        let mut events = Events::default();
        a.write_all(b"first").unwrap();
        until(&mut ring, &mut events, |e| !e.chunks.is_empty());
        b.write_all(b"second").unwrap();
        until(&mut ring, &mut events, |e| e.chunks.len() == 2);
        assert_eq!(events.chunks[0].as_ref(), b"first");
        assert_eq!(events.chunks[1].as_ref(), b"second");
        ring.cancel(id).unwrap();
        ring.cancel(second_id).unwrap();
        until(&mut ring, &mut events, |e| e.ends.len() == 2);
        ring.recv_multishot(second, group).unwrap();
    }
}

#[test]
fn incremental_recycles_only_after_both_prefix_and_tail_are_free() {
    let mut ring = Ring::new(8).unwrap();
    let (file, mut peer) = attached_pair(&mut ring);
    let group = match ring.provide(1, 8, ReceiveMode::Incremental) {
        Ok(group) => group,
        Err(e) => {
            assert!(matches!(e, RingError::IncrementalUnsupported(_)));
            eprintln!("kernel lacks incremental provided buffers");
            return;
        }
    };
    let mut events = Events::default();
    ring.recv_multishot(file, group).unwrap();
    peer.write_all(b"abc").unwrap();
    until(&mut ring, &mut events, |e| !e.chunks.is_empty());
    let prefix = events.chunks.pop().unwrap();
    peer.write_all(b"defghijkl").unwrap();
    until(&mut ring, &mut events, |e| !e.ends.is_empty());
    assert_eq!(events.ends[0].1, Ok(ReceiveEnd::Exhausted));
    assert_eq!(events.chunks.pop().unwrap().as_ref(), b"defgh");
    assert_eq!(prefix.as_ref(), b"abc");
    drop(prefix);
    ring.recv_multishot(file, group).unwrap();
    until(&mut ring, &mut events, |e| !e.chunks.is_empty());
    assert_eq!(events.chunks[0].as_ref(), b"ijkl");
}

#[test]
fn incremental_reuses_the_tail_while_the_prefix_survives_ring_drop() {
    let mut ring = Ring::new(8).unwrap();
    let (file, mut peer) = attached_pair(&mut ring);
    let group = match ring.provide(1, 1 << 20, ReceiveMode::Incremental) {
        Ok(group) => group,
        Err(e) => {
            assert!(matches!(e, RingError::IncrementalUnsupported(_)));
            eprintln!("kernel lacks incremental provided buffers");
            return;
        }
    };
    let id = ring.recv_multishot(file, group).unwrap();
    let mut events = Events::default();
    peer.write_all(&[1; 8192]).unwrap();
    until(&mut ring, &mut events, |e| e.received_bytes() >= 8192);
    let prefix = events.chunks.clone();
    peer.write_all(&[2; 16384]).unwrap();
    until(&mut ring, &mut events, |e| {
        e.received_bytes() >= 8192 + 16384
    });
    let mut next = prefix[0].as_ref().as_ptr();
    for chunk in &events.chunks {
        let bytes = chunk.as_ref();
        assert_eq!(bytes.as_ptr(), next);
        next = next.wrapping_add(bytes.len());
    }
    assert!(
        events.chunks[prefix.len()..]
            .iter()
            .flat_map(|c| c.as_ref())
            .eq(&[2; 16384])
    );
    ring.cancel(id).unwrap();
    until(&mut ring, &mut events, |e| !e.ends.is_empty());
    assert_eq!(events.ends, [(id, Err(OperationError::Canceled))]);
    drop(events);
    drop(ring);
    assert!(prefix.iter().flat_map(|c| c.as_ref()).eq(&[1; 8192]));
}

#[test]
fn dropping_a_partial_bundle_returns_the_unread_buffers() {
    struct TakeFirst(Option<Chunk>);

    impl Handler for TakeFirst {
        fn received(&mut self, _: &mut Submitter<'_>, _: Id, mut batch: Batch<'_>) {
            if self.0.is_none() {
                self.0 = batch.next();
                assert!(batch.size_hint().0 > 0, "expected an unread tail");
            }
        }
    }

    let mut ring = Ring::new(8).unwrap();
    let (fd, mut peer) = pair();
    let group = match ring.provide(8, 1, ReceiveMode::Bundle) {
        Ok(group) => group,
        Err(RingError::BundlesUnsupported) => return,
        Err(e) => panic!("{e}"),
    };
    // Queue the entire bundle before submitting the receive. With one byte
    // per buffer we can count available leases by counting received bytes.
    peer.write_all(b"abcd").unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while rustix::io::ioctl_fionread(&fd).unwrap() < 4 {
        assert!(Instant::now() < deadline, "initial bundle did not arrive");
        std::thread::yield_now();
    }
    let file = ring.attach(fd);
    ring.recv_multishot(file, group).unwrap();
    let mut first = TakeFirst(None);
    ring.wait(&mut first).unwrap();
    let held = first.0.unwrap();
    let mut events = Events::default();
    peer.write_all(b"1234567").unwrap();
    until(&mut ring, &mut events, |e| {
        e.received_bytes() >= 7 || !e.ends.is_empty()
    });
    assert!(events.chunks.iter().flat_map(|c| c.as_ref()).eq(b"1234567"));
    assert_eq!(held.as_ref(), b"a");
    ring.close(file).unwrap();
    until(&mut ring, &mut events, |e| !e.ends.is_empty());
}

#[test]
fn bundles_preserve_publication_order_when_leases_return_out_of_order() {
    let mut ring = Ring::new(16).unwrap();
    let (file, mut peer) = attached_pair(&mut ring);
    let group = match ring.provide(8, 512, ReceiveMode::Bundle) {
        Ok(group) => group,
        Err(e) => {
            assert_eq!(e, RingError::BundlesUnsupported);
            eprintln!("kernel lacks receive bundles");
            return;
        }
    };
    let mut events = Events::default();
    let mut id = ring.recv_multishot(file, group).unwrap();
    for round in 0..20 {
        let bytes: Vec<_> = (0..3500).map(|i| (round + i / 512) as u8).collect();
        peer.write_all(&bytes).unwrap();
        until(&mut ring, &mut events, |e| e.received_bytes() >= 3500);
        assert_eq!(
            events
                .chunks
                .iter()
                .flat_map(|c| c.as_ref())
                .copied()
                .collect::<Vec<_>>(),
            bytes
        );
        while let Some(chunk) = events.chunks.pop() {
            drop(chunk);
        }
        if ring.is_idle() {
            assert!(matches!(
                events.ends.pop(),
                Some((_, Ok(ReceiveEnd::Rearm) | Ok(ReceiveEnd::Exhausted)))
            ));
            id = ring.recv_multishot(file, group).unwrap();
        }
    }
    assert!(events.batches.iter().any(|&n| n > 1));
    peer.shutdown(Shutdown::Write).unwrap();
    until(&mut ring, &mut events, |e| !e.ends.is_empty());
    assert_eq!(events.ends, [(id, Ok(ReceiveEnd::Eof))]);
}

#[test]
fn retained_receive_can_be_sent_and_only_the_last_owner_recycles_it() {
    let mut ring = Ring::new(8).unwrap();
    let (file, mut peer) = attached_pair(&mut ring);
    let group = ring.provide(1, 4096, ReceiveMode::Whole).unwrap();
    ring.recv_multishot(file, group).unwrap();
    let mut events = Events::default();
    peer.write_all(b"retry").unwrap();
    until(&mut ring, &mut events, |e| !e.chunks.is_empty());
    let retry = events.chunks.pop().unwrap();
    ring.send(file, Buffer::Received(retry.clone()), 0, SendMode::ZeroCopy)
        .map_err(|e| e.0)
        .unwrap();
    until(&mut ring, &mut events, |e| !e.releases.is_empty());
    events.releases.clear();
    let mut echoed = [0; 5];
    peer.read_exact(&mut echoed).unwrap();
    assert_eq!(&echoed, b"retry");
    peer.write_all(b"next").unwrap();
    until(&mut ring, &mut events, |e| !e.ends.is_empty());
    assert_eq!(events.ends[0].1, Ok(ReceiveEnd::Exhausted));
    assert_eq!(retry.as_ref(), b"retry");
    drop(retry);
    ring.recv_multishot(file, group).unwrap();
    until(&mut ring, &mut events, |e| !e.chunks.is_empty());
    assert_eq!(events.chunks[0].as_ref(), b"next");
}
