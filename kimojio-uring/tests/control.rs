// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use kimojio_uring::OperationError;
use kimojio_uring::{Handler, Id, InvalidRequest, Ring, SubmitError, Submitter};
use rustix::fd::{AsFd, OwnedFd};
use rustix::io::{FdFlags, fcntl_getfd};
use rustix::net::{AddressFamily, Shutdown, SocketType, socket};
use std::io::Read;
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Events {
    accepts: Vec<(Id, Result<OwnedFd, OperationError>, bool)>,
    connects: Vec<(Id, Result<(), OperationError>)>,
    shutdowns: Vec<(Id, Result<(), OperationError>)>,
}

impl Handler for Events {
    fn accepted(
        &mut self,
        _: &mut Submitter<'_>,
        id: Id,
        result: Result<OwnedFd, OperationError>,
        more: bool,
    ) {
        self.accepts.push((id, result, more));
    }

    fn connected(&mut self, _: &mut Submitter<'_>, id: Id, result: Result<(), OperationError>) {
        self.connects.push((id, result));
    }

    fn shutdown(&mut self, _: &mut Submitter<'_>, id: Id, result: Result<(), OperationError>) {
        self.shutdowns.push((id, result));
    }
}

fn until(ring: &mut Ring, events: &mut Events, done: impl Fn(&Events) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !done(events) {
        ring.poll(events).unwrap();
        assert!(Instant::now() < deadline, "missing completion");
        std::thread::yield_now();
    }
}

fn assert_eof(mut stream: TcpStream) {
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    assert_eq!(stream.read(&mut [0]).unwrap(), 0);
}

#[test]
fn splice_rejects_both_timer_forms_but_still_links() {
    use kimojio_uring::op;
    let mut ring = Ring::new(4).unwrap();
    let (reader, writer) = rustix::pipe::pipe().unwrap();
    let input = ring.attach(reader);
    let output = ring.attach(
        std::fs::File::options()
            .write(true)
            .open("/dev/null")
            .unwrap()
            .into(),
    );
    let splice = || {
        op::splice(
            input,
            None,
            output,
            None,
            1,
            rustix::pipe::SpliceFlags::empty(),
        )
    };
    for request in [
        splice().timeout(Duration::from_millis(1)),
        splice().deadline(Instant::now()),
    ] {
        let (error, _) = ring.submit(request).unwrap_err();
        assert_eq!(
            error,
            SubmitError::Invalid(InvalidRequest::UnsupportedTimeout)
        );
        assert_eq!(ring.pending(), 0);
    }
    rustix::io::write(&writer, b"x").unwrap();
    ring.submit(splice().link(op::nop())).unwrap();
    while !ring.is_idle() {
        ring.wait(&mut ()).unwrap();
    }
}

#[test]
fn linked_connect_send_and_shutdown_deliver_data_before_eof() {
    use kimojio_uring::{Buffer, op};
    let mut ring = Ring::new(4).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let file = ring.attach(socket(AddressFamily::INET, SocketType::STREAM, None).unwrap());
    let ((connect, _send), shutdown) = ring
        .submitter()
        .submit(
            op::connect(file, listener.local_addr().unwrap().into())
                .link(op::send(file, Buffer::Owned(b"hello".to_vec()), 0))
                .link(op::shutdown(file, Shutdown::Write)),
        )
        .unwrap();
    let mut events = Events::default();
    until(&mut ring, &mut events, |e| {
        !e.shutdowns.is_empty() && !e.connects.is_empty()
    });
    assert_eq!(events.connects, [(connect, Ok(()))]);
    assert_eq!(events.shutdowns, [(shutdown, Ok(()))]);
    let mut peer = listener.accept().unwrap().0;
    peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut bytes = Vec::new();
    peer.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"hello");
}

#[test]
fn connect_accept_and_half_close() {
    let mut ring = Ring::new(8).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let listener = ring.attach(listener.into());
    let client = socket(AddressFamily::INET, SocketType::STREAM, None).unwrap();
    let file = ring.register(client.as_fd()).unwrap();
    let accept = ring.accept(listener).unwrap();
    let connect = ring.connect(file, address.into()).unwrap();
    let mut events = Events::default();
    until(&mut ring, &mut events, |e| {
        !e.accepts.is_empty() && !e.connects.is_empty()
    });
    assert_eq!(events.connects, [(connect, Ok(()))]);
    let (id, socket, more) = events.accepts.pop().unwrap();
    assert_eq!((id, more), (accept, false));
    let stream = TcpStream::from(socket.unwrap());
    assert!(fcntl_getfd(&stream).unwrap().contains(FdFlags::CLOEXEC));
    assert_eq!(
        stream.peer_addr().unwrap(),
        TcpStream::from(client).local_addr().unwrap()
    );
    assert!(ring.is_idle());

    let shutdown = ring.shutdown(file, Shutdown::Write).unwrap();
    until(&mut ring, &mut events, |e| !e.shutdowns.is_empty());
    assert_eq!(events.shutdowns, [(shutdown, Ok(()))]);
    assert_eof(stream);
    ring.close(file).unwrap();
    assert_eq!(
        ring.shutdown(file, Shutdown::Both),
        Err(SubmitError::Invalid(InvalidRequest::InvalidFile))
    );
}

#[test]
fn registered_multishot_accept_delivers_each_peer_then_cancels() {
    let mut ring = Ring::new(4).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let file = ring.register(listener.as_fd()).unwrap();
    let accept = ring.accept_multishot(file).unwrap();
    let mut events = Events::default();
    for _ in 0..2 {
        let peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        until(&mut ring, &mut events, |e| !e.accepts.is_empty());
        let (id, socket, more) = events.accepts.pop().unwrap();
        assert_eq!((id, more), (accept, true));
        assert_eq!(
            TcpStream::from(socket.unwrap()).peer_addr().unwrap(),
            peer.local_addr().unwrap()
        );
        assert!(!ring.is_idle());
    }
    ring.cancel(accept).unwrap();
    until(&mut ring, &mut events, |e| !e.accepts.is_empty());
    let (id, result, more) = events.accepts.pop().unwrap();
    assert_eq!(
        (id, result.unwrap_err(), more),
        (accept, OperationError::Canceled, false)
    );
    assert!(ring.is_idle());
    assert_eq!(
        ring.cancel(accept),
        Ok(kimojio_uring::CancelStatus::TooLate)
    );
}

#[test]
fn ignored_accept_closes_the_socket() {
    struct Ignore;
    impl Handler for Ignore {}
    let mut ring = Ring::new(4).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let file = ring.attach(listener.into());
    ring.accept(file).unwrap();
    ring.wait(&mut Ignore).unwrap();
    assert!(ring.is_idle());
    assert_eof(peer);
}

#[test]
fn abandoned_owned_accept_closes_the_socket_even_during_teardown() {
    use kimojio_uring::{Wait, receipt};
    use std::rc::Rc;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let listener = Rc::new(listener.into());
    for dispatch in [true, false] {
        let mut ring = Ring::new(4).unwrap();
        let peer = TcpStream::connect(address).unwrap();
        let (plan, receipt) = receipt::accept(&listener).split();
        ring.submit(plan.unwrap().into_request()).unwrap();
        drop(receipt);
        ring.enter(Wait::One).unwrap();
        if dispatch {
            ring.poll(&mut Events::default()).unwrap();
            assert!(ring.is_idle());
            assert_eof(peer);
        } else {
            drop(ring);
            assert_eof(peer);
        }
    }
}

#[test]
fn drop_closes_undispatched_multishot_sockets() {
    struct Stop;
    impl Handler for Stop {
        fn accepted(
            &mut self,
            _: &mut Submitter<'_>,
            _: Id,
            result: Result<OwnedFd, OperationError>,
            more: bool,
        ) {
            assert!(more && result.is_ok());
            std::panic::panic_any(Stop);
        }
    }
    let mut ring = Ring::new(8).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let peers: Vec<_> = (0..3)
        .map(|_| TcpStream::connect(address).unwrap())
        .collect();
    let file = ring.attach(listener.into());
    ring.accept_multishot(file).unwrap();
    let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        ring.wait(&mut Stop).unwrap();
    }));
    assert!(interrupted.unwrap_err().is::<Stop>());
    for peer in peers {
        assert_eof(peer);
    }
}
