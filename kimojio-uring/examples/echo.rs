// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Run `cargo run -p kimojio-uring --example echo` on Linux.
//!
//! Echo a TCP stream much larger than the receive pool without copying its
//! bytes into a separate send buffer. The socket can accept the next chunk
//! before Linux releases the previous one. Only the last reference to a
//! chunk returns its buffer to the pool.
//!
//! Run twice with one submission slot. First the server stages sends after
//! dispatch. Then `received` stages the first send and `sent` stages the next.
//! When a send and a receive restart compete for the slot, the loser retries
//! after the next drive. TCP can split the stream differently on each run.
//! The client checks every byte, not the number of sends or retries.
//!
//! Loopback checks byte order and buffer reuse. Linux can copy a zero-copy
//! send, so this does not prove that a network card sent the bytes directly.

use kimojio_uring::OperationError;
use kimojio_uring::{
    Batch, Buffer, Chunk, File, Handler, Id, ReceiveEnd, ReceiveMode, Ring, SendMode, SendUsage,
    SubmitError, Submitter,
};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::fd::AsFd;
use std::thread;
use std::time::{Duration, Instant};

const BUFFERS: u16 = 8;
const TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq)]
enum Staging {
    AfterDispatch,
    InCallback,
}

#[derive(PartialEq)]
enum Receive {
    Ready,
    Active,
    Eof,
}

struct Echo {
    file: File,
    staging: Staging,
    receive: Receive,
    chunks: VecDeque<Chunk>,
    offset: usize,
    sending: bool,
    sends: usize,
    releases: usize,
    copied: usize,
    zero_copy: usize,
    full: usize,
}

impl Echo {
    // Keep the front and its offset until `sent` confirms progress. A full
    // SQ rejects only the cloned handle, so the same suffix is ready to retry.
    fn stage_send(&mut self, submit: &mut Submitter<'_>) {
        if !self.sending
            && let Some(front) = self.chunks.front()
        {
            let buffer = Buffer::Received(front.clone());
            match submit.send(self.file, buffer, self.offset, SendMode::ZeroCopyWaitAll) {
                Ok(_) => {
                    self.sending = true;
                    self.sends += 1;
                }
                Err((SubmitError::Full, _)) => self.full += 1,
                Err((err, _)) => panic!("cannot stage send: {err}"),
            }
        }
    }
}

impl Handler for Echo {
    fn received(&mut self, submit: &mut Submitter<'_>, _: Id, batch: Batch<'_>) {
        self.chunks.extend(batch);
        if self.staging == Staging::InCallback {
            self.stage_send(submit);
        }
    }

    fn ended(&mut self, _: &mut Submitter<'_>, _: Id, result: Result<ReceiveEnd, OperationError>) {
        self.receive = match result {
            Ok(ReceiveEnd::Eof) => Receive::Eof,
            Ok(ReceiveEnd::Rearm) | Ok(ReceiveEnd::Exhausted) => Receive::Ready,
            Err(err) => panic!("receive failed: {err}"),
        };
    }

    fn sent(&mut self, submit: &mut Submitter<'_>, _: Id, result: Result<usize, OperationError>) {
        self.sending = false;
        let n = result.expect("send failed");
        assert!(n > 0, "send made no progress");
        self.offset += n;
        if self.offset == self.chunks[0].as_ref().len() {
            self.chunks.pop_front();
            self.offset = 0;
        }
        if self.staging == Staging::InCallback {
            self.stage_send(submit);
        }
    }

    fn released_with_usage(
        &mut self,
        _: &mut Submitter<'_>,
        _: Id,
        _: Buffer,
        transfer: SendUsage,
    ) {
        self.releases += 1;
        match transfer {
            SendUsage::Copied => self.copied += 1,
            SendUsage::ZeroCopy => self.zero_copy += 1,
            SendUsage::Unknown => {}
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    run(Staging::AfterDispatch)?;
    run(Staging::InCallback)
}

fn run(staging: Staging) -> Result<(), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let mut peer = TcpStream::connect_timeout(&listener.local_addr()?, TIMEOUT)?;
    peer.set_read_timeout(Some(TIMEOUT))?;
    peer.set_write_timeout(Some(TIMEOUT))?;
    let (server, _) = listener.accept()?;
    let mut ring = Ring::builder()
        .entries(1)
        .completion_entries(32)
        .report_usage(true)
        .build()?;
    let file = ring.register(server.as_fd())?;
    drop(server);
    let group = ring.provide(BUFFERS, 4096, ReceiveMode::Whole)?;

    // Read while writing so neither side waits for the other to drain TCP.
    let mut writer = peer.try_clone()?;
    let input: Vec<_> = (0..65_537u32).flat_map(u32::to_le_bytes).collect();
    let sender = thread::spawn(move || {
        writer.write_all(&input).unwrap();
        writer.shutdown(Shutdown::Write).unwrap();
        input
    });
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        peer.read_to_end(&mut bytes).unwrap();
        bytes
    });

    let mut echo = Echo {
        file,
        staging,
        receive: Receive::Ready,
        chunks: VecDeque::new(),
        offset: 0,
        sending: false,
        sends: 0,
        releases: 0,
        copied: 0,
        zero_copy: 0,
        full: 0,
    };
    let deadline = Instant::now() + TIMEOUT;
    while echo.receive != Receive::Eof || !echo.chunks.is_empty() || !ring.is_idle() {
        assert!(Instant::now() < deadline, "echo timed out");
        // Each Whole chunk holds one buffer. Counting unreleased sends too
        // may count the front twice, but never overstates free capacity.
        let held = echo.chunks.len() + (echo.sends - echo.releases);
        if echo.receive == Receive::Ready && held < usize::from(BUFFERS) {
            match ring.recv_multishot(file, group) {
                Ok(_) => echo.receive = Receive::Active,
                Err(SubmitError::Full) => echo.full += 1,
                Err(err) => return Err(err.into()),
            }
        }
        echo.stage_send(&mut ring.submitter());
        ring.wait_until(deadline, &mut echo)?;
    }
    assert_eq!(echo.sends, echo.releases);
    ring.close(file)?;
    let expected = sender.join().unwrap();
    let actual = reader.join().unwrap();
    assert_eq!(actual.len(), expected.len());
    assert!(actual == expected, "echo changed the byte stream");
    println!(
        "{staging:?}: verified {} bytes, {} full SQ retries, {} send releases ({} copied, {} zero-copy, {} unknown)",
        actual.len(),
        echo.full,
        echo.releases,
        echo.copied,
        echo.zero_copy,
        echo.releases - echo.copied - echo.zero_copy
    );
    Ok(())
}
