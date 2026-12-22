// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Compare how three receive modes use memory when an application keeps
//! short reads for retries.
//!
//! Suppose a TCP receiver offers Linux a 1 MiB buffer and gets 8 KiB back.
//! The application needs those bytes until it knows the request succeeded.
//! Can Linux use the other 1016 KiB while the application holds the first 8 KiB?
//!
//! Each run reserves 64 MiB for incoming data, but divides it differently.
//!
//! - `Whole` gives each completion a 1 MiB buffer. Keeping even one byte
//!   prevents the pool from reusing the rest of that buffer.
//! - `Bundle` uses 8 KiB buffers. A single completion can span several
//!   buffers, and the application can release each one independently.
//! - `Incremental` lets Linux keep writing into the unused tail of a 1 MiB
//!   buffer. The pool can recycle the full buffer only after Linux finishes
//!   with it and the application releases every chunk from it.
//!
//! The sender alternates 8 KiB and 16 KiB records. It waits for the receiver
//! to finish each record before sending the next. The receiver keeps the
//! original chunks for 32 more records, then checks their contents before
//! releasing them. This catches premature reuse without copying the data.
//!
//! Run `cargo bench -p kimojio-uring --bench retention` on Linux 6.18
//! or later to exercise all three modes. Compare receive completions (CQEs)
//! with chunks. A bundle can produce several chunks per CQE, while several
//! incremental chunks can share one buffer. The peak chunk count alone cannot
//! tell you how much memory the receiver holds. The elapsed time includes
//! the sender and byte checks, so it does not measure maximum TCP throughput.

use kimojio_uring::OperationError;
use kimojio_uring::{Batch, Chunk, Handler, Id, ReceiveEnd, ReceiveMode, Ring, Submitter};
use std::collections::VecDeque;
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::time::Instant;

#[derive(Default)]
struct Retained {
    chunks: VecDeque<Chunk>,
    received: usize,
    completions: usize,
    fragments: usize,
    exhausted: bool,
}

impl Handler for Retained {
    fn received(&mut self, _: &mut Submitter<'_>, _: Id, batch: Batch<'_>) {
        self.completions += 1;
        for chunk in batch {
            self.fragments += 1;
            self.received += chunk.as_ref().len();
            self.chunks.push_back(chunk);
        }
    }

    fn ended(&mut self, _: &mut Submitter<'_>, _: Id, result: Result<ReceiveEnd, OperationError>) {
        match result {
            Ok(ReceiveEnd::Exhausted) => self.exhausted = true,
            Ok(ReceiveEnd::Rearm) => {}
            other => panic!("unexpected receive end: {other:?}"),
        }
    }
}

/// Run the same record sequence over a fresh loopback connection for each pool.
fn exercise(mode: ReceiveMode, count: u16, size: u32) -> Result<(), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let mut peer = TcpStream::connect(listener.local_addr()?)?;
    peer.set_nodelay(true)?;
    let mut ring = Ring::new(64)?;
    let file = ring.attach(listener.accept()?.0.into());
    let group = ring.provide(count, size, mode)?;
    let mut retained = Retained::default();
    let mut expected = 0;
    let mut peak = 0;
    let start = Instant::now();
    for i in 0..4096 {
        let n = if i % 2 == 0 { 8192 } else { 16384 };
        peer.write_all(&[i as u8; 16384][..n])?;
        expected += n;
        while retained.received < expected {
            if ring.is_idle() {
                ring.recv_multishot(file, group)?;
            }
            ring.wait(&mut retained)?;
            assert!(!retained.exhausted, "retry window exhausted {mode:?} pool");
        }
        peak = peak.max(retained.chunks.len());
        if i >= 32 {
            verify_and_release_record(&mut retained, i - 32);
        }
    }
    for i in 4096 - 32..4096 {
        verify_and_release_record(&mut retained, i);
    }
    assert!(retained.chunks.is_empty());
    println!(
        "{mode:?} {count} x {size}: {} bytes, {} CQEs, {} chunks, {peak} peak live chunks, {:?}",
        retained.received,
        retained.completions,
        retained.fragments,
        start.elapsed()
    );
    Ok(())
}

/// Consume the oldest record, which may span several chunks. The sender
/// waits between records, so no chunk contains bytes from two records.
fn verify_and_release_record(retained: &mut Retained, record: usize) {
    let mut remaining = if record.is_multiple_of(2) {
        8192
    } else {
        16384
    };
    while remaining > 0 {
        let chunk = retained.chunks.pop_front().unwrap();
        let bytes = chunk.as_ref();
        assert!(bytes.len() <= remaining && bytes.iter().all(|&x| x == record as u8));
        remaining -= bytes.len();
    }
}

mod support;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    support::args(&[]);
    exercise(ReceiveMode::Whole, 64, 1 << 20)?;
    exercise(ReceiveMode::Bundle, 8192, 8192)?;
    exercise(ReceiveMode::Incremental, 64, 1 << 20)
}
