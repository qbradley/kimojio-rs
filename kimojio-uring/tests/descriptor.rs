// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use kimojio_uring::OperationError;
use kimojio_uring::{Handler, Id, InvalidRequest, Ring, RingError, SubmitError, Submitter};
use rustix::event::PollFlags;
use rustix::fd::{AsFd, OwnedFd};
use rustix::fs::{MemfdFlags, memfd_create};
use rustix::io::{FdFlags, fcntl_getfd, read, write};
use rustix::net::{AddressFamily, SocketAddrUnix, SocketType, getsockname, socket};
use rustix::pipe::{SpliceFlags, pipe};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

#[derive(Default)]
struct Events {
    opened: Option<OwnedFd>,
    accepted: Option<OwnedFd>,
    polls: Vec<(Id, Result<PollFlags, OperationError>)>,
    transfers: Vec<(Id, Result<usize, OperationError>)>,
    completed: Vec<Id>,
}

impl Handler for Events {
    fn opened(&mut self, _: &mut Submitter<'_>, _: Id, result: Result<OwnedFd, OperationError>) {
        self.opened = Some(result.unwrap());
    }

    fn accepted(
        &mut self,
        _: &mut Submitter<'_>,
        _: Id,
        result: Result<OwnedFd, OperationError>,
        more: bool,
    ) {
        assert!(!more);
        self.accepted = Some(result.unwrap());
    }

    fn completed(&mut self, _: &mut Submitter<'_>, id: Id, result: Result<(), OperationError>) {
        result.unwrap();
        self.completed.push(id);
    }

    fn polled(&mut self, _: &mut Submitter<'_>, id: Id, result: Result<PollFlags, OperationError>) {
        self.polls.push((id, result));
    }

    fn spliced(&mut self, _: &mut Submitter<'_>, id: Id, result: Result<usize, OperationError>) {
        self.transfers.push((id, result));
    }
}

fn drain(ring: &mut Ring, events: &mut Events) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !ring.is_idle() {
        assert!(
            ring.wait_until(deadline, events).unwrap() > 0,
            "missing completion"
        );
    }
}

#[test]
fn create_bind_listen_then_promote_and_accept() {
    for family in [AddressFamily::INET, AddressFamily::UNIX] {
        let mut ring = Ring::new(4).unwrap();
        let mut events = Events::default();
        ring.socket(family, SocketType::STREAM, None).unwrap();
        drain(&mut ring, &mut events);
        let fd = events.opened.take().unwrap();
        assert!(fcntl_getfd(&fd).unwrap().contains(FdFlags::CLOEXEC));
        let listener = ring.attach(fd.try_clone().unwrap());
        if family == AddressFamily::INET {
            ring.bind(listener, &SocketAddr::from(([127, 0, 0, 1], 0)))
                .unwrap();
        } else {
            ring.bind(listener, &SocketAddrUnix::new_unnamed()).unwrap();
        }
        ring.listen(listener, 8).unwrap();
        let address = getsockname(fd).unwrap();
        ring.promote(listener).unwrap();
        assert_eq!(
            ring.listen(listener, 8),
            Err(RingError::RequiresOrdinarySocket)
        );
        let client = socket(family, SocketType::STREAM, None).unwrap();
        rustix::net::connect(&client, &address).unwrap();
        ring.accept(listener).unwrap();
        drain(&mut ring, &mut events);
        assert!(events.accepted.is_some());
        ring.close(listener).unwrap();
        assert_eq!(ring.listen(listener, 8), Err(RingError::InvalidFile));
    }
}

#[test]
fn nop_completes_while_poll_waits_and_readiness_does_not_consume_data() {
    let mut ring = Ring::new(2).unwrap();
    let mut events = Events::default();
    let (reader, writer) = pipe().unwrap();
    let input = ring.register(reader.as_fd()).unwrap();
    let poll = ring.poll_fd(input, PollFlags::IN).unwrap();
    let nop = ring.nop().unwrap();
    assert_eq!(ring.nop(), Err(SubmitError::Full));
    ring.wait_until(Instant::now() + Duration::from_secs(3), &mut events)
        .unwrap();
    assert_eq!(events.completed, [nop]);
    assert!(events.polls.is_empty());
    write(&writer, b"a").unwrap();
    drain(&mut ring, &mut events);
    assert_eq!(events.polls, [(poll, Ok(PollFlags::IN))]);
    assert_eq!(read(&reader, &mut [0; 1]).unwrap(), 1);
    let pending = ring.poll_fd(input, PollFlags::IN).unwrap();
    ring.close(input).unwrap();
    drain(&mut ring, &mut events);
    assert_eq!(events.polls[1], (pending, Err(OperationError::Canceled)));
}

#[test]
fn splice_tracks_both_endpoints_and_preserves_position() {
    let mut ring = Ring::new(4).unwrap();
    let mut events = Events::default();
    let file = memfd_create(c"source", MemfdFlags::CLOEXEC).unwrap();
    write(&file, b"prefix-data").unwrap();
    let input = ring.register(file.as_fd()).unwrap();
    let (reader, writer) = pipe().unwrap();
    let output = ring.attach(writer);
    assert_eq!(
        ring.splice(input, Some(u64::MAX), output, None, 1, SpliceFlags::empty()),
        Err(SubmitError::Invalid(InvalidRequest::InvalidOffset))
    );
    for _ in 0..3 {
        let id = ring
            .splice(input, Some(7), output, None, 4, SpliceFlags::empty())
            .unwrap();
        drain(&mut ring, &mut events);
        assert_eq!(events.transfers.pop(), Some((id, Ok(4))));
        let mut bytes = [0; 4];
        assert_eq!(read(&reader, &mut bytes).unwrap(), 4);
        assert_eq!(&bytes, b"data");
    }
    assert_eq!(rustix::fs::tell(&file).unwrap(), 11);
    let id = ring
        .splice(input, Some(0), output, None, 1, SpliceFlags::empty())
        .unwrap();
    ring.close(input).unwrap();
    ring.close(output).unwrap();
    drain(&mut ring, &mut events);
    assert_eq!(events.transfers.len(), 1);
    assert_eq!(events.transfers[0].0, id);
    assert!(matches!(
        events.transfers[0].1,
        Ok(1) | Err(OperationError::Canceled)
    ));
    assert_eq!(ring.cancel(id), Ok(kimojio_uring::CancelStatus::TooLate));
}

#[test]
fn closing_splice_input_cancels_polls_on_both_sides_of_a_completed_splice() {
    let mut ring = Ring::new(4).unwrap();
    let mut events = Events::default();
    let (reader, _writer) = pipe().unwrap();
    let input = ring.attach(reader);
    let output = ring.attach(memfd_create(c"destination", MemfdFlags::CLOEXEC).unwrap());

    let first = ring.poll_fd(input, PollFlags::IN).unwrap();
    let splice = ring
        .splice(input, None, output, None, 1, SpliceFlags::NONBLOCK)
        .unwrap();
    let last = ring.poll_fd(input, PollFlags::IN).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while events.transfers.is_empty() {
        assert!(ring.wait_until(deadline, &mut events).unwrap() > 0);
    }
    assert_eq!(
        events.transfers,
        [(splice, Err(OperationError::WouldBlock))]
    );
    ring.close(input).unwrap();
    drain(&mut ring, &mut events);
    assert_eq!(events.polls.len(), 2);
    for id in [first, last] {
        assert!(events.polls.contains(&(id, Err(OperationError::Canceled))));
    }
}

#[test]
fn closing_either_splice_endpoint_defers_fixed_slot_reuse() {
    let mut ring = Ring::builder()
        .entries(1)
        .registered_files(2)
        .build()
        .unwrap();
    let mut events = Events::default();
    let (reader, writer) = pipe().unwrap();
    let dest = memfd_create(c"destination", MemfdFlags::CLOEXEC).unwrap();
    for close_input in [true, false] {
        let input = ring.register(reader.as_fd()).unwrap();
        let output = ring.register(dest.as_fd()).unwrap();
        let (closing, other) = if close_input {
            (input, output)
        } else {
            (output, input)
        };
        write(&writer, b"x").unwrap();
        let id = ring
            .splice(input, None, output, Some(0), 1, SpliceFlags::empty())
            .unwrap();
        ring.close(closing).unwrap();
        assert_eq!(
            ring.register(dest.as_fd()),
            Err(RingError::RegisteredFilesFull)
        );
        drain(&mut ring, &mut events);
        let (done, result) = events.transfers.pop().unwrap();
        assert_eq!(done, id);
        assert!(matches!(result, Ok(1) | Err(OperationError::Canceled)));
        let replacement = ring.register(dest.as_fd()).unwrap();
        assert_eq!(
            ring.poll_fd(closing, PollFlags::IN),
            Err(SubmitError::Invalid(InvalidRequest::InvalidFile))
        );
        ring.close(other).unwrap();
        ring.close(replacement).unwrap();
    }
}
