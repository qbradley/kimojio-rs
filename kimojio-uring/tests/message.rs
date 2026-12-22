// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use kimojio_uring::OperationError;
use kimojio_uring::{Handler, Id, InvalidRequest, Message, Ring, SubmitError, Submitter, op};
use rustix::io::{FdFlags, fcntl_getfd};
use rustix::net::{ReturnFlags, SocketAddrUnix, sockopt::set_socket_passcred};
use std::io::{Read, Write};
use std::net::UdpSocket;
use std::os::fd::AsFd;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixDatagram, UnixStream};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Events {
    sent: Option<(Id, Result<usize, OperationError>, Message)>,
    received: Option<(Id, Result<usize, OperationError>, Message, ReturnFlags)>,
}

impl Handler for Events {
    fn sent_msg(
        &mut self,
        _: &mut Submitter<'_>,
        id: Id,
        result: Result<usize, OperationError>,
        message: Message,
    ) {
        self.sent = Some((id, result, message));
    }
    fn received_msg(
        &mut self,
        _: &mut Submitter<'_>,
        id: Id,
        result: Result<usize, OperationError>,
        message: Message,
        flags: ReturnFlags,
    ) {
        self.received = Some((id, result, message, flags));
    }
}

fn drive(ring: &mut Ring, handler: &mut impl Handler) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !ring.is_idle() {
        assert!(Instant::now() < deadline);
        ring.wait_until(deadline, handler).unwrap();
    }
}

#[test]
fn udp_returns_source_and_only_appends_bytes_that_fit() {
    let mut ring = Ring::new(8).unwrap();
    let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
    let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
    let source = tx.local_addr().unwrap();
    let destination = rx.local_addr().unwrap();
    let tx = ring.attach(tx.into());
    let rx = ring.register(rx.as_fd()).unwrap();
    let mut prefix = Vec::with_capacity(4);
    prefix.push(b':');
    let read = ring.recvmsg(rx, prefix, 0).unwrap();
    let write = ring
        .sendmsg(
            tx,
            Message {
                buffer: b"hello".to_vec(),
                address: Some(destination.into()),
                rights: vec![],
            },
        )
        .unwrap();
    let mut events = Events::default();
    drive(&mut ring, &mut events);
    let (id, result, sent) = events.sent.unwrap();
    assert_eq!((id, result), (write, Ok(5)));
    assert_eq!(sent.buffer, b"hello");
    assert_eq!(sent.address, Some(destination.into()));
    let (id, result, message, flags) = events.received.unwrap();
    assert_eq!((id, result), (read, Ok(3)));
    assert_eq!(message.buffer, b":hel");
    assert_eq!(message.address, Some(source.into()));
    assert!(flags.contains(ReturnFlags::TRUNC));
    assert!(message.rights.is_empty());
}

#[test]
fn named_unix_datagram_skips_credentials_and_transfers_cloexec_rights() {
    let mut ring = Ring::new(8).unwrap();
    let bind = |suffix| {
        let name = format!("kimojio-{}-{suffix}", std::process::id());
        let addr = SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
        let socket = UnixDatagram::bind_addr(&addr).unwrap();
        (
            socket,
            SocketAddrUnix::new_abstract_name(name.as_bytes()).unwrap(),
        )
    };
    let (tx, source) = bind(1);
    let (rx, destination) = bind(2);
    set_socket_passcred(&rx, true).unwrap();
    let tx = ring.attach(tx.into());
    let rx = ring.attach(rx.into());
    let (stream, mut peer) = UnixStream::pair().unwrap();
    ring.recvmsg(rx, Vec::with_capacity(1), 16).unwrap();
    ring.sendmsg(
        tx,
        Message {
            buffer: vec![7],
            address: Some(destination.into()),
            rights: vec![stream.into()],
        },
    )
    .unwrap();
    let mut events = Events::default();
    drive(&mut ring, &mut events);
    let (_, result, sent) = events.sent.unwrap();
    assert_eq!(result, Ok(1));
    assert_eq!(sent.rights.len(), 1);
    drop(sent);
    let (_, result, mut message, flags) = events.received.unwrap();
    assert_eq!(result, Ok(1));
    assert_eq!(message.address, Some(source.into()));
    assert_eq!(message.rights.len(), 1);
    assert!(!flags.contains(ReturnFlags::CTRUNC));
    let right = message.rights.pop().unwrap();
    assert!(fcntl_getfd(&right).unwrap().contains(FdFlags::CLOEXEC));
    UnixStream::from(right).write_all(b"x").unwrap();
    let mut byte = [0];
    peer.read_exact(&mut byte).unwrap();
    assert_eq!(byte, *b"x");
}

struct Ignore;
impl Handler for Ignore {}

#[test]
fn linked_send_keeps_its_rights_after_another_batch() {
    let mut ring = Ring::new(4).unwrap();
    let (gate, mut trigger) = UnixStream::pair().unwrap();
    let gate = ring.attach(gate.into());
    let (tx, rx) = UnixDatagram::pair().unwrap();
    let tx = ring.attach(tx.into());
    let rx = ring.attach(rx.into());
    let message = |byte, path| Message {
        buffer: vec![byte],
        rights: vec![std::fs::File::open(path).unwrap().into()],
        ..Message::default()
    };
    let first = op::sendmsg(tx, message(1, "/dev/zero"));
    ring.submit(op::poll_fd(gate, rustix::event::PollFlags::IN).link(first))
        .unwrap();
    ring.poll(&mut Ignore).unwrap();
    ring.sendmsg(tx, message(0, "/dev/null")).unwrap();
    ring.poll(&mut Ignore).unwrap();

    trigger.write_all(b"x").unwrap();
    drive(&mut ring, &mut Ignore);
    let mut seen = Vec::new();
    for _ in 0..2 {
        ring.recvmsg(rx, Vec::with_capacity(1), 1).unwrap();
        let mut events = Events::default();
        drive(&mut ring, &mut events);
        let (_, result, mut message, _) = events.received.unwrap();
        assert_eq!(result, Ok(1));
        assert_eq!(message.rights.len(), 1);
        let mut right = std::fs::File::from(message.rights.pop().unwrap());
        seen.push((message.buffer[0], right.read(&mut [0]).unwrap()));
    }
    seen.sort_unstable();
    assert_eq!(seen, [(0, 0), (1, 1)]);
}

fn queued(ring: &mut Ring, count: usize) -> (kimojio_uring::File, UnixStream) {
    let (tx, rx) = UnixDatagram::pair().unwrap();
    let tx = ring.attach(tx.into());
    let rx = ring.attach(rx.into());
    let (stream, peer) = UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    for _ in 0..count {
        ring.sendmsg(
            tx,
            Message {
                buffer: vec![1],
                address: None,
                rights: vec![
                    stream.try_clone().unwrap().into(),
                    stream.try_clone().unwrap().into(),
                ],
            },
        )
        .unwrap();
    }
    drive(ring, &mut Ignore);
    (rx, peer)
}

#[test]
fn truncated_and_ignored_rights_close() {
    let mut ring = Ring::new(8).unwrap();
    let (rx, mut peer) = queued(&mut ring, 3);
    ring.recvmsg(rx, Vec::with_capacity(1), 2).unwrap();
    drive(&mut ring, &mut Ignore);
    ring.recvmsg(rx, Vec::with_capacity(1), 1).unwrap();
    let mut events = Events::default();
    drive(&mut ring, &mut events);
    let (_, result, message, flags) = events.received.take().unwrap();
    assert_eq!(result, Ok(1));
    assert!(flags.contains(ReturnFlags::CTRUNC));
    assert_eq!(message.rights.len(), 1);
    drop(message);
    ring.recvmsg(rx, Vec::with_capacity(1), 0).unwrap();
    drive(&mut ring, &mut events);
    let (_, result, message, flags) = events.received.unwrap();
    assert_eq!(result, Ok(1));
    assert!(flags.contains(ReturnFlags::CTRUNC));
    assert!(message.rights.is_empty());
    assert_eq!(peer.read(&mut [0]).unwrap(), 0);
}

#[test]
fn drop_closes_undispatched_rights() {
    struct Stop;
    impl Handler for Stop {
        fn received_msg(
            &mut self,
            _: &mut Submitter<'_>,
            _: Id,
            result: Result<usize, OperationError>,
            message: Message,
            _: ReturnFlags,
        ) {
            assert_eq!(result, Ok(1));
            assert_eq!(message.rights.len(), 2);
            std::panic::panic_any(Stop);
        }
    }
    let mut ring = Ring::new(8).unwrap();
    let (rx, mut peer) = queued(&mut ring, 3);
    for _ in 0..3 {
        ring.recvmsg(rx, Vec::with_capacity(1), 2).unwrap();
    }
    let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        drive(&mut ring, &mut Stop);
    }));
    assert!(interrupted.unwrap_err().is::<Stop>());
    assert_eq!(peer.read(&mut [0]).unwrap(), 0);
}

#[test]
fn rejection_and_cancellation_return_ownership() {
    let mut ring = Ring::new(8).unwrap();
    let (tx, rx) = UnixDatagram::pair().unwrap();
    let file = ring.attach(rx.into());
    let mut prefix = Vec::with_capacity(2);
    prefix.push(42);
    let (err, prefix) = ring.recvmsg(file, prefix, 254).unwrap_err();
    assert_eq!(err, SubmitError::Invalid(InvalidRequest::TooManyRights));
    let id = ring.recvmsg(file, prefix, 1).unwrap();
    ring.cancel(id).unwrap();
    let mut events = Events::default();
    drive(&mut ring, &mut events);
    let (_, result, message, flags) = events.received.unwrap();
    assert_eq!(result, Err(OperationError::Canceled));
    assert_eq!(message.buffer, [42]);
    assert!(flags.is_empty());
    ring.close(file).unwrap();
    let (err, message) = ring
        .sendmsg(
            file,
            Message {
                rights: vec![tx.into()],
                ..message
            },
        )
        .unwrap_err();
    assert_eq!(err, SubmitError::Invalid(InvalidRequest::InvalidFile));
    assert_eq!(message.buffer, [42]);
    assert!(fcntl_getfd(&message.rights[0]).is_ok());
}
