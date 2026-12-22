// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use kimojio_uring::{Buffer, Handler, ReceiveMode, Ring, SendMode};
use rustix::net::sockopt::{
    set_socket_linger, set_socket_recv_buffer_size, set_socket_send_buffer_size,
};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsFd;
use std::time::{Duration, Instant};

fn pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    set_socket_recv_buffer_size(&listener, 8192).unwrap();
    let sender = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let peer = listener.accept().unwrap().0;
    peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    (sender, peer)
}

fn backlog() -> (TcpStream, TcpStream, usize) {
    let (mut sender, peer) = pair();
    set_socket_linger(&sender, Some(Duration::from_secs(1))).unwrap();
    set_socket_send_buffer_size(&sender, 64 * 1024).unwrap();
    sender.set_nonblocking(true).unwrap();
    let mut n = 0;
    loop {
        match sender.write(&[42; 16384]) {
            Ok(len) => n += len,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(e) => panic!("{e}"),
        }
    }
    assert!(n > 16384, "backlog must exceed the receive window");
    (sender, peer, n)
}

struct Events;
impl Handler for Events {}

enum Registration {
    Ordinary,
    Fixed,
    Promote,
}

fn responsive(registration: Registration, teardown: bool) {
    let mut ring = Ring::new(2).unwrap();
    let mut peers = Vec::new();
    let mut files = Vec::new();
    for _ in 0..2 {
        let (sender, peer, n) = backlog();
        peers.push((peer, n));
        files.push(match registration {
            Registration::Fixed => ring.register(sender.as_fd()).unwrap(),
            _ => ring.attach(sender.into()),
        });
    }
    // Exercise both idle removal and retirement after a staged receive.
    let group = ring.provide(2, 128, ReceiveMode::Whole).unwrap();
    ring.recv_multishot(files[1], group).unwrap();
    if matches!(registration, Registration::Promote) {
        for &file in &files {
            ring.promote(file).unwrap();
        }
    }
    let (probe, mut reader) = pair();
    let start = Instant::now();
    if teardown {
        drop(ring);
        ring = Ring::new(2).unwrap();
    } else {
        for file in files {
            ring.close(file).unwrap();
        }
        while !ring.is_idle() {
            ring.wait(&mut Events).unwrap();
        }
    }
    // Reuse a fixed slot immediately, before either peer starts reading.
    let probe = ring.register(probe.as_fd()).unwrap();
    ring.send(probe, Buffer::Owned(vec![9]), 0, SendMode::Copy)
        .unwrap();
    while !ring.is_idle() {
        ring.wait(&mut Events).unwrap();
    }
    let mut byte = [0];
    reader.read_exact(&mut byte).unwrap();
    assert_eq!(byte, [9]);
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_millis(500),
        "issuer stalled for {elapsed:?}"
    );
    for (mut peer, n) in peers {
        let mut data = Vec::new();
        peer.read_to_end(&mut data).unwrap();
        assert_eq!(data, vec![42; n]);
    }
}

#[test]
fn ordinary_close() {
    responsive(Registration::Ordinary, false);
}

#[test]
fn ordinary_drop() {
    responsive(Registration::Ordinary, true);
}

#[test]
fn fixed_close() {
    responsive(Registration::Fixed, false);
}

#[test]
fn fixed_drop() {
    responsive(Registration::Fixed, true);
}

#[test]
fn promoted_close() {
    responsive(Registration::Promote, false);
}
