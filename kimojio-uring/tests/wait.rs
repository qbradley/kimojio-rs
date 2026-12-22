// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use kimojio_uring::OperationError;
use kimojio_uring::{Batch, Buffer, Handler, Id, ReceiveMode, Ring, SendMode, Submitter, op};
use rustix::event::{EventfdFlags, PollFlags, eventfd};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

#[derive(Default)]
struct Received(Vec<u8>);

impl Handler for Received {
    fn received(&mut self, _: &mut Submitter<'_>, _: Id, batch: Batch<'_>) {
        for chunk in batch {
            self.0.extend_from_slice(chunk.as_ref());
        }
    }
}

fn expect_timeout(ring: &mut Ring) {
    let deadline = Instant::now() + Duration::from_millis(10);
    assert_eq!(ring.wait_until(deadline, &mut Received::default()), Ok(0));
    assert!(Instant::now() >= deadline);
}

#[test]
fn idle_ring_waits_until_deadline() {
    let mut ring = Ring::new(4).unwrap();
    expect_timeout(&mut ring);
    assert!(ring.is_idle());
}

#[test]
fn timeout_leaves_receive_active_for_later_data() {
    let mut ring = Ring::new(4).unwrap();
    let (socket, mut peer) = UnixStream::pair().unwrap();
    let file = ring.attach(socket.into());
    let group = ring.provide(2, 128, ReceiveMode::Whole).unwrap();
    ring.recv_multishot(file, group).unwrap();
    expect_timeout(&mut ring);
    assert!(!ring.is_idle());

    peer.write_all(b"ready").unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut received = Received::default();
    assert!(ring.wait_until(deadline, &mut received).unwrap() > 0);
    assert!(Instant::now() < deadline);
    assert_eq!(received.0, b"ready");
}

#[test]
fn elapsed_deadline_still_submits_staged_work() {
    let mut ring = Ring::new(4).unwrap();
    let (socket, mut peer) = UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let file = ring.attach(socket.into());
    ring.send(file, Buffer::Owned(vec![42]), 0, SendMode::Copy)
        .unwrap();
    ring.wait_until(Instant::now(), &mut Received::default())
        .unwrap();
    let mut byte = [0];
    peer.read_exact(&mut byte).unwrap();
    assert_eq!(byte, [42]);
}

#[derive(Default)]
struct Polled(Option<Result<PollFlags, OperationError>>);

impl Handler for Polled {
    fn polled(&mut self, _: &mut Submitter<'_>, _: Id, result: Result<PollFlags, OperationError>) {
        self.0 = Some(result);
    }
}

/// Linux compares absolute times with the host's clock, which differs from
/// `Instant` here. Run this test again in namespaces on both sides of it.
#[test]
fn deadlines_hold_in_a_time_namespace() {
    const INSIDE: &str = "KIMOJIO_INSIDE_TIME_NAMESPACE";
    if std::env::var_os(INSIDE).is_none() {
        for offset in ["--monotonic=-60", "--monotonic=60"] {
            let output = std::process::Command::new("unshare")
                .args(["--user", "--map-root-user", "--time", offset])
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", "deadlines_hold_in_a_time_namespace"])
                .env(INSIDE, "1")
                .output();
            match output {
                // The test harness reports a failed test with this code.
                Ok(o) if o.status.code() == Some(101) => {
                    panic!("{offset}: {}", String::from_utf8_lossy(&o.stdout))
                }
                Ok(o) if o.status.success() => {}
                _ => eprintln!("cannot create a time namespace here"),
            }
        }
        return;
    }
    let prompt = |start: Instant| {
        let elapsed = start.elapsed();
        assert!(elapsed >= Duration::from_millis(10), "early: {elapsed:?}");
        assert!(elapsed < Duration::from_secs(5), "late: {elapsed:?}");
    };
    let mut ring = Ring::new(4).unwrap();
    let start = Instant::now();
    expect_timeout(&mut ring);
    prompt(start);

    let file = ring.attach(eventfd(0, EventfdFlags::CLOEXEC).unwrap());
    let start = Instant::now();
    let poll = op::poll_fd(file, PollFlags::IN).deadline(start + Duration::from_millis(10));
    ring.submit(poll).unwrap();
    let mut polled = Polled::default();
    while polled.0.is_none() {
        ring.wait(&mut polled).unwrap();
    }
    assert_eq!(polled.0, Some(Err(OperationError::TimedOut)));
    prompt(start);
}
