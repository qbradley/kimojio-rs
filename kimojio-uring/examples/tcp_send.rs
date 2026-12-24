// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Send one buffer at a time. Acceptance advances the TCP stream. Release
//! returns the allocation, even on cancellation or a short send.
use kimojio_uring::{Buffer, Handler, Id, OperationError, Ring, SendMode, SendUsage, Submitter};
use rustix::io::Errno;
use std::io::{self, Read};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Send {
    accepted: Option<Result<usize, OperationError>>,
    released: Option<Buffer>,
}

impl Handler for Send {
    fn sent(&mut self, _: &mut Submitter<'_>, _: Id, result: Result<usize, OperationError>) {
        self.accepted = Some(result);
    }

    fn released_with_usage(
        &mut self,
        _: &mut Submitter<'_>,
        _: Id,
        buffer: Buffer,
        usage: SendUsage,
    ) {
        println!("accepted {:?}, usage {usage:?}", self.accepted.unwrap());
        self.released = Some(buffer);
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let socket = TcpStream::connect(listener.local_addr()?)?;
    let (mut peer, _) = listener.accept()?;
    let reader = std::thread::spawn(move || {
        let mut received = Vec::new();
        peer.read_to_end(&mut received)?;
        Ok::<_, io::Error>(received)
    });

    let mut ring = Ring::builder().report_usage(true).build()?;
    let file = ring.attach(socket.into());
    let mut buffer = Buffer::Owned(vec![42; 256 * 1024]);
    let mut mode = SendMode::ZeroCopy;
    let mut offset = 0;
    let deadline = Instant::now() + Duration::from_secs(5);
    while offset < buffer.as_ref().len() {
        let mut send = Send::default();
        let id = ring
            .send(file, buffer, offset, mode)
            .map_err(|(error, _)| error)?;
        while send.released.is_none() && Instant::now() < deadline {
            ring.wait_until(deadline, &mut send)?;
        }
        if send.released.is_none() {
            ring.cancel_pending(id)?;
            while send.released.is_none() {
                ring.wait(&mut send)?;
            }
        }
        buffer = send.released.unwrap();
        match send.accepted.unwrap() {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero).into()),
            Ok(n) => offset += n,
            Err(OperationError::Os(Errno::OPNOTSUPP)) if mode == SendMode::ZeroCopy => {
                mode = SendMode::Copy;
            }
            Err(error) => return Err(error.into()),
        }
        if offset < buffer.as_ref().len() && Instant::now() >= deadline {
            return Err(io::Error::from(io::ErrorKind::TimedOut).into());
        }
    }
    ring.close(file)?;
    assert_eq!(reader.join().unwrap()?, buffer.as_ref());
    Ok(())
}
