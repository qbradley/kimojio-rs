// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Run `cargo run -p kimojio-uring --example tokio` on Linux.
//!
//! Keep blocking waits off Tokio workers. A dedicated thread owns the ring
//! and sends only the result back through a oneshot channel. For repeated
//! requests, keep the thread alive and send it work through a bounded queue
//! with a wake source. This example needs Tokio 1 with `rt` and `sync`.

use kimojio_uring::{Ring, receipt};
use std::{io, rc::Rc};

fn main() -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread().build()?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    let worker = std::thread::spawn(move || {
        let _ = tx.send(read_once());
    });
    let result = runtime.block_on(rx);
    worker.join().expect("I/O thread panicked");
    assert_eq!(result.map_err(io::Error::other)??, [0; 4]);
    Ok(())
}

fn read_once() -> io::Result<[u8; 4]> {
    let mut ring = Ring::new(8).map_err(io::Error::other)?;
    let fd = Rc::new(std::fs::File::open("/dev/zero")?.into());
    let (id, mut output) = ring.submit_receipt(receipt::read(&fd, [1; 4], None));
    id.map_err(io::Error::other)?;
    loop {
        if let Some((bytes, count)) = output.try_take() {
            assert_eq!(count.map_err(io::Error::other)?, bytes.len());
            return Ok(bytes);
        }
        ring.wait(&mut ()).map_err(io::Error::other)?;
    }
}
