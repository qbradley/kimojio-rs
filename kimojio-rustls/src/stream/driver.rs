// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The driver owns the rustls cursor and every encoded flight. Socket waits
//! never borrow rustls. Only the holder of the output lock can finish a flight.

use super::{TlsError, check_deadline, error::interruption, send};
use kimojio::{AsyncEvent, AsyncLock, AsyncLockRef, operations};
use rustls::CommonState;
use rustls::client::UnbufferedClientConnection;
use rustls::server::UnbufferedServerConnection;
use rustls::unbuffered::{
    ConnectionState, EncodeError, EncodeTlsData, EncryptError, UnbufferedStatus,
};
use std::cell::RefCell;
use std::net::{Shutdown, TcpStream};
use std::ops::Range;
use std::rc::Rc;
use std::time::Instant;

// Bound the incomplete TLS message retained across socket refills.
const INPUT_CAPACITY: usize = 65 * 1024;

pub(crate) enum Connection {
    Client(UnbufferedClientConnection),
    Server(UnbufferedServerConnection),
}

impl Connection {
    fn common(&self) -> &CommonState {
        match self {
            Self::Client(c) => c,
            Self::Server(s) => s,
        }
    }
}

pub(super) struct Session {
    tls: RefCell<Driver>,
    output: Output,
    socket: RefCell<Option<Rc<TcpStream>>>,
}

struct Output {
    active: AsyncLock<()>,
    flight_released: AsyncEvent,
}

impl Output {
    // Reserve the next turn before waiting for the current batch to finish.
    async fn send_flight(
        &self,
        fd: &TcpStream,
        flight: &[u8],
        tls: &RefCell<Driver>,
        guard: AbortOnDrop<'_>,
        deadline: Option<Instant>,
    ) -> Result<(), TlsError> {
        self.flight_released.reset();
        let _active = self
            .active
            .lock_with_deadline(deadline)
            .await
            .map_err(TlsError::FlightInterrupted)?;
        send(fd, flight, deadline)
            .await
            .map_err(|error| match error {
                TlsError::Transport(e) => {
                    interruption(e).map_or(error, TlsError::FlightInterrupted)
                }
                other => other,
            })?;
        tls.borrow_mut().transmitted()?;
        self.flight_released.set();
        guard.complete();
        Ok(())
    }

    fn disconnect(&self) {
        self.flight_released.set();
    }

    async fn lock_batch(
        &self,
        deadline: Option<Instant>,
    ) -> Result<AsyncLockRef<'_, ()>, TlsError> {
        if !self.flight_released.is_set() {
            self.flight_released.wait_with_deadline(deadline).await?;
        }
        self.active
            .try_lock()
            .ok_or(TlsError::UnexpectedState("reserving output"))
    }
}

/// Keep one socket reference and one cancellation guard across all batches.
pub(super) struct Write<'a> {
    session: &'a Session,
    fd: Rc<TcpStream>,
    deadline: Option<Instant>,
    guard: AbortOnDrop<'a>,
}

#[must_use]
pub(super) struct AbortOnDrop<'a>(Option<&'a Session>);

impl AbortOnDrop<'_> {
    pub(super) fn complete(mut self) {
        self.0 = None;
    }
}

impl Drop for AbortOnDrop<'_> {
    fn drop(&mut self) {
        if let Some(session) = self.0 {
            session.disconnect();
        }
    }
}

struct Driver {
    connection: Connection,
    // Rustls can retain offsets into an incomplete handshake message. Only
    // re-present bytes it has already inspected, never the outstanding read.
    prefix: Vec<u8>,
    flight: Vec<u8>,
}

pub(super) struct Input {
    wire: Box<[u8]>,
    available: Range<usize>,
    remainder: Vec<u8>,
    offset: usize,
    eof: bool,
}

pub(crate) enum Outbound<'a> {
    Application(&'a [u8]),
    CloseNotify,
}

enum Inbound {
    Continue,
    Flush(Vec<u8>),
    Progress(InputProgress),
}

enum InputProgress {
    Plaintext(usize),
    NeedInput,
    Eof,
}

enum Delivery<'a> {
    BufferOnly,
    Deliver(&'a mut [u8]),
}

impl Delivery<'_> {
    fn copy(&mut self, payload: &[u8], used: usize, remainder: &mut Vec<u8>) -> usize {
        let n = match self {
            Self::Deliver(dst) => {
                let n = payload.len().min(dst.len() - used);
                dst[used..used + n].copy_from_slice(&payload[..n]);
                n
            }
            Self::BufferOnly => 0,
        };
        remainder.extend_from_slice(&payload[n..]);
        n
    }

    fn drain(&mut self, input: &mut Input) -> Option<usize> {
        match self {
            Self::Deliver(dst) if !input.remainder.is_empty() => Some(input.drain(dst)),
            _ => None,
        }
    }
}

impl Driver {
    fn ingest(
        &mut self,
        input: &mut Input,
        delivery: &mut Delivery<'_>,
    ) -> Result<Inbound, TlsError> {
        self.prefix.clear();
        let incoming = &mut input.wire[input.available.clone()];
        let cursor = &mut input.available.start;
        let remainder = &mut input.remainder;
        let progress = match &mut self.connection {
            Connection::Client(c) => receive_records(
                c.process_tls_records(incoming),
                cursor,
                remainder,
                delivery,
                &mut self.flight,
            ),
            Connection::Server(s) => receive_records(
                s.process_tls_records(incoming),
                cursor,
                remainder,
                delivery,
                &mut self.flight,
            ),
        }?;
        match &progress {
            Inbound::Progress(InputProgress::NeedInput) | Inbound::Flush(_) => {
                self.prefix
                    .extend_from_slice(&input.wire[input.available.clone()]);
            }
            Inbound::Continue
            | Inbound::Progress(InputProgress::Plaintext(_) | InputProgress::Eof) => {}
        }
        Ok(progress)
    }

    fn encode(&mut self, record: Outbound<'_>, wire: &mut Vec<u8>) -> Result<usize, TlsError> {
        match &mut self.connection {
            Connection::Client(c) => encrypt(c.process_tls_records(&mut self.prefix), record, wire),
            Connection::Server(s) => encrypt(s.process_tls_records(&mut self.prefix), record, wire),
        }
    }

    fn transmitted(&mut self) -> Result<(), TlsError> {
        match &mut self.connection {
            Connection::Client(c) => acknowledge(c.process_tls_records(&mut self.prefix)),
            Connection::Server(s) => acknowledge(s.process_tls_records(&mut self.prefix)),
        }
    }

    fn take_alert(&mut self) -> Vec<u8> {
        // After a handshake failure, drain queued records without parsing
        // any more peer input. Preserve the original error if encoding fails.
        while self.connection.common().wants_write() {
            let result = match &mut self.connection {
                Connection::Client(c) => {
                    append_alert(c.process_tls_records(&mut []), &mut self.flight)
                }
                Connection::Server(s) => {
                    append_alert(s.process_tls_records(&mut []), &mut self.flight)
                }
            };
            if result.is_err() {
                break;
            }
        }
        std::mem::take(&mut self.flight)
    }
}

fn append_alert<D>(
    status: UnbufferedStatus<'_, '_, D>,
    flight: &mut Vec<u8>,
) -> Result<(), TlsError> {
    match status.state? {
        ConnectionState::EncodeTlsData(encode) => Ok(append(encode, flight)?),
        _ => Err(TlsError::UnexpectedState("encoding an alert")),
    }
}

fn append<D>(mut encode: EncodeTlsData<'_, D>, flight: &mut Vec<u8>) -> Result<(), EncodeError> {
    let start = flight.len();
    match encode.encode(&mut []) {
        Err(EncodeError::InsufficientSize(size)) => {
            flight.resize(start + size.required_size, 0);
            encode.encode(&mut flight[start..])?;
        }
        Ok(_) => {}
        Err(error) => return Err(error),
    }
    Ok(())
}

fn receive_records<D>(
    status: UnbufferedStatus<'_, '_, D>,
    cursor: &mut usize,
    remainder: &mut Vec<u8>,
    delivery: &mut Delivery<'_>,
    flight: &mut Vec<u8>,
) -> Result<Inbound, TlsError> {
    *cursor += status.discard;
    match status.state? {
        ConnectionState::ReadEarlyData(_) => Err(TlsError::EarlyDataUnsupported),
        ConnectionState::ReadTraffic(mut read) => {
            // Keep plaintext buffered until the pending flight is acknowledged.
            // The flush path drains it before requesting more input.
            let delivery = if flight.is_empty() {
                delivery
            } else {
                &mut Delivery::BufferOnly
            };
            let mut used = 0;
            while let Some(record) = read.next_record() {
                let record = record?;
                *cursor += record.discard;
                used += delivery.copy(record.payload, used, remainder);
            }
            Ok(if used == 0 {
                Inbound::Continue
            } else {
                Inbound::Progress(InputProgress::Plaintext(used))
            })
        }
        ConnectionState::EncodeTlsData(encode) => {
            append(encode, flight)?;
            Ok(Inbound::Continue)
        }
        ConnectionState::TransmitTlsData(_) => Ok(Inbound::Flush(std::mem::take(flight))),
        ConnectionState::WriteTraffic(_) | ConnectionState::BlockedHandshake => {
            Ok(Inbound::Progress(InputProgress::NeedInput))
        }
        ConnectionState::Closed | ConnectionState::PeerClosed => {
            Ok(Inbound::Progress(InputProgress::Eof))
        }
        _ => Err(TlsError::UnexpectedState("receiving records")),
    }
}

fn acknowledge<D>(status: UnbufferedStatus<'_, '_, D>) -> Result<(), TlsError> {
    match status.state? {
        ConnectionState::TransmitTlsData(tx) if status.discard == 0 => {
            tx.done();
            Ok(())
        }
        _ => Err(TlsError::UnexpectedState("acknowledging a control flight")),
    }
}

fn encrypt<D>(
    status: UnbufferedStatus<'_, '_, D>,
    record: Outbound<'_>,
    wire: &mut Vec<u8>,
) -> Result<usize, TlsError> {
    let mut write = match status.state? {
        ConnectionState::WriteTraffic(write) if status.discard == 0 => write,
        ConnectionState::Closed | ConnectionState::PeerClosed => return Err(TlsError::Closed),
        _ => return Err(TlsError::UnexpectedState("encrypting a record")),
    };
    let mut seal = |out: &mut [u8]| match record {
        Outbound::Application(bytes) => write.encrypt(bytes, out),
        Outbound::CloseNotify => write.queue_close_notify(out),
    };
    match seal(wire) {
        Ok(n) => Ok(n),
        Err(EncryptError::InsufficientSize(size)) => {
            wire.resize(size.required_size, 0);
            Ok(seal(wire)?)
        }
        Err(error) => Err(error.into()),
    }
}

impl Session {
    pub(super) fn new(connection: Connection, fd: TcpStream) -> Self {
        Self {
            tls: RefCell::new(Driver {
                connection,
                prefix: Vec::new(),
                flight: Vec::new(),
            }),
            output: Output {
                active: AsyncLock::new(()),
                flight_released: AsyncEvent::with_state(true),
            },
            socket: RefCell::new(Some(Rc::new(fd))),
        }
    }

    fn socket(&self) -> Result<Rc<TcpStream>, TlsError> {
        self.socket.borrow().clone().ok_or(TlsError::Closed)
    }

    pub(super) fn abort_on_drop(&self) -> AbortOnDrop<'_> {
        AbortOnDrop(Some(self))
    }

    pub(super) fn disconnect(&self) {
        if let Some(fd) = self.socket.take() {
            self.output.disconnect();
            // Wake the opposite half even when it still holds an in-flight fd.
            let _ = fd.shutdown(Shutdown::Both);
        }
    }

    pub(super) fn begin_write(&self, deadline: Option<Instant>) -> Result<Write<'_>, TlsError> {
        let fd = self.socket()?;
        check_deadline(deadline)?;
        Ok(Write {
            session: self,
            fd,
            deadline,
            guard: self.abort_on_drop(),
        })
    }

    /// A disconnect also releases the flight, so check liveness after waiting.
    async fn reserve_batch(
        &self,
        deadline: Option<Instant>,
    ) -> Result<AsyncLockRef<'_, ()>, TlsError> {
        let batch = self.output.lock_batch(deadline).await?;
        if self.socket.borrow().is_none() {
            return Err(TlsError::Closed);
        }
        Ok(batch)
    }

    /// Drive control traffic and remember authenticated EOF across reads and handshake.
    async fn advance_input(
        &self,
        fd: &TcpStream,
        input: &mut Input,
        mut delivery: Delivery<'_>,
        deadline: Option<Instant>,
    ) -> Result<InputProgress, TlsError> {
        loop {
            let progress = self.tls.borrow_mut().ingest(input, &mut delivery)?;
            match progress {
                Inbound::Continue => continue,
                Inbound::Progress(progress) => {
                    if matches!(progress, InputProgress::Eof) {
                        input.eof = true;
                    }
                    return Ok(progress);
                }
                Inbound::Flush(flight) => {
                    self.output
                        .send_flight(fd, &flight, &self.tls, self.abort_on_drop(), deadline)
                        .await?;
                    if let Some(n) = delivery.drain(input) {
                        return Ok(InputProgress::Plaintext(n));
                    }
                }
            }
        }
    }

    pub(super) async fn handshake(
        &self,
        input: &mut Input,
        deadline: Option<Instant>,
    ) -> Result<(), TlsError> {
        let fd = self.socket()?;
        loop {
            check_deadline(deadline)?;
            let progress = match self
                .advance_input(&fd, input, Delivery::BufferOnly, deadline)
                .await
            {
                Ok(progress) => progress,
                Err(error) => {
                    let alert = self.tls.borrow_mut().take_alert();
                    let _ = send(&fd, &alert, deadline).await;
                    return Err(error);
                }
            };
            if !self.tls.borrow().connection.common().is_handshaking() {
                return Ok(());
            }
            if matches!(progress, InputProgress::Eof) {
                return Err(TlsError::Closed);
            }
            input.refill(self, &fd, deadline).await?;
        }
    }
}

impl Write<'_> {
    pub(super) async fn transmit(
        &self,
        record: Outbound<'_>,
        wire: &mut Vec<u8>,
    ) -> Result<(), TlsError> {
        let _output = self.session.reserve_batch(self.deadline).await?;
        let n = self.session.tls.borrow_mut().encode(record, wire)?;
        send(&self.fd, &wire[..n], self.deadline).await
    }

    pub(super) async fn shutdown(&self, wire: &mut Vec<u8>) -> Result<(), TlsError> {
        self.transmit(Outbound::CloseNotify, wire).await?;
        operations::shutdown(&*self.fd, libc::SHUT_WR).await?;
        Ok(())
    }

    pub(super) fn complete(self) {
        self.guard.complete();
    }
}

impl Input {
    pub(super) fn new() -> Self {
        Self {
            wire: vec![0; INPUT_CAPACITY].into_boxed_slice(),
            available: 0..0,
            remainder: Vec::new(),
            offset: 0,
            eof: false,
        }
    }

    pub(super) async fn read(
        &mut self,
        session: &Session,
        dst: &mut [u8],
        deadline: Option<Instant>,
    ) -> Result<usize, TlsError> {
        let fd = session.socket()?;
        check_deadline(deadline)?;
        if let Some(n) = Delivery::Deliver(dst).drain(self) {
            return Ok(n);
        }
        if self.eof {
            return Ok(0);
        }
        loop {
            if !self.available.is_empty() {
                match session
                    .advance_input(&fd, self, Delivery::Deliver(dst), deadline)
                    .await
                    .inspect_err(|_| session.disconnect())?
                {
                    InputProgress::Plaintext(n) => return Ok(n),
                    InputProgress::Eof => return Ok(0),
                    InputProgress::NeedInput => {}
                }
            }
            self.refill(session, &fd, deadline).await?;
            check_deadline(deadline)?;
        }
    }

    async fn refill(
        &mut self,
        session: &Session,
        fd: &TcpStream,
        deadline: Option<Instant>,
    ) -> Result<(), TlsError> {
        let guard = session.abort_on_drop();
        if self.available.start != 0 {
            self.wire.copy_within(self.available.clone(), 0);
            self.available = 0..self.available.len();
        }
        let tail = &mut self.wire[self.available.end..];
        if tail.is_empty() {
            return Err(TlsError::InputFull);
        }
        match operations::read_with_deadline(fd, tail, deadline).await {
            Ok(0) => return Err(TlsError::Truncated),
            Ok(n) => self.available.end += n,
            // Only a completed idle read can report a retryable interruption.
            Err(error) => {
                if let Some(reason) = interruption(error) {
                    guard.complete();
                    return Err(reason.into());
                }
                return Err(error.into());
            }
        }
        guard.complete();
        Ok(())
    }

    fn drain(&mut self, dst: &mut [u8]) -> usize {
        let n = dst.len().min(self.remainder.len() - self.offset);
        dst[..n].copy_from_slice(&self.remainder[self.offset..self.offset + n]);
        self.offset += n;
        if self.offset == self.remainder.len() {
            self.remainder.clear();
            self.offset = 0;
        }
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HandshakeError, provider};
    use kimojio::{Errno, OwnedFd};
    use rustls::{ClientConfig, RootCertStore};
    use std::io::{ErrorKind, Write};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    async fn blocked_flight() -> TlsError {
        // Use ClientHello to force a control flight without relying on a
        // particular peer message triggering a post-handshake transmission.
        let config = ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(RootCertStore::empty())
            .with_no_client_auth();
        let client =
            UnbufferedClientConnection::new(config.into(), "localhost".try_into().unwrap())
                .unwrap();
        let (mut socket, _peer) = UnixStream::pair().unwrap();
        socket.set_nonblocking(true).unwrap();
        loop {
            match socket.write(&[0; 8192]) {
                Ok(n) if n > 0 => continue,
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                result => panic!("filling socket: {result:?}"),
            }
        }
        socket.set_nonblocking(false).unwrap();
        let session = Session::new(
            Connection::Client(client),
            TcpStream::from(OwnedFd::from(socket)),
        );
        let deadline = Some(kimojio::clock_now() + Duration::from_millis(20));
        let mut input = Input::new();
        let mut handshake = std::pin::pin!(session.handshake(&mut input, deadline));
        assert!(futures::poll!(&mut handshake).is_pending());
        let write = session
            .begin_write(Some(kimojio::clock_now() + Duration::from_secs(5)))
            .unwrap();
        let mut wire = Vec::new();
        let mut batch = std::pin::pin!(write.transmit(Outbound::Application(b"queued"), &mut wire));
        assert!(futures::poll!(&mut batch).is_pending());
        let error = handshake.await.unwrap_err();
        assert!(matches!(batch.await, Err(TlsError::Closed)));
        assert!(matches!(session.begin_write(None), Err(TlsError::Closed)));
        error
    }

    #[kimojio::test]
    async fn blocked_flight_closes_stream_but_preserves_handshake_deadline() {
        assert_eq!(Errno::from(blocked_flight().await), Errno::PIPE);
        assert!(matches!(
            HandshakeError::from(blocked_flight().await),
            HandshakeError::Timeout
        ));
    }
}
