// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The driver owns the rustls cursor and every encoded flight. Socket waits
//! never borrow rustls. Only the holder of the output lock can finish a flight.

use super::{TlsError, WIRE_CAPACITY, check_deadline, error::interruption, send};
use kimojio::{AsyncEvent, AsyncLock, operations};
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
    output: AsyncLock<()>,
    flight_sent: AsyncEvent,
    socket: RefCell<Option<Rc<TcpStream>>>,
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
    Plaintext(usize),
    NeedInput,
    Flush(Vec<u8>),
    Eof,
}

enum Delivery<'a> {
    BufferOnly,
    Deliver(&'a mut [u8]),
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
            Inbound::NeedInput | Inbound::Flush(_) => {
                self.prefix
                    .extend_from_slice(&input.wire[input.available.clone()]);
            }
            Inbound::Continue | Inbound::Plaintext(_) | Inbound::Eof => {}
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
            let mut used = 0;
            while let Some(record) = read.next_record() {
                let record = record?;
                *cursor += record.discard;
                let mut payload = record.payload;
                if let Delivery::Deliver(dst) = delivery
                    && flight.is_empty()
                {
                    let n = payload.len().min(dst.len() - used);
                    dst[used..used + n].copy_from_slice(&payload[..n]);
                    used += n;
                    payload = &payload[n..];
                }
                remainder.extend_from_slice(payload);
            }
            Ok(if used == 0 {
                Inbound::Continue
            } else {
                Inbound::Plaintext(used)
            })
        }
        ConnectionState::EncodeTlsData(encode) => {
            append(encode, flight)?;
            Ok(Inbound::Continue)
        }
        ConnectionState::TransmitTlsData(_) => Ok(Inbound::Flush(std::mem::take(flight))),
        ConnectionState::WriteTraffic(_) | ConnectionState::BlockedHandshake => {
            Ok(Inbound::NeedInput)
        }
        ConnectionState::Closed | ConnectionState::PeerClosed => Ok(Inbound::Eof),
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
    pub(super) fn new(connection: Connection, fd: Rc<TcpStream>) -> Self {
        Self {
            tls: RefCell::new(Driver {
                connection,
                prefix: Vec::new(),
                flight: Vec::new(),
            }),
            output: AsyncLock::new(()),
            flight_sent: AsyncEvent::with_state(true),
            socket: RefCell::new(Some(fd)),
        }
    }

    pub(super) fn socket(&self) -> Result<Rc<TcpStream>, TlsError> {
        self.socket.borrow().clone().ok_or(TlsError::Closed)
    }

    pub(super) fn abort_on_drop(&self) -> AbortOnDrop<'_> {
        AbortOnDrop(Some(self))
    }

    pub(super) fn disconnect(&self) {
        if let Some(fd) = self.socket.take() {
            self.flight_sent.set();
            // Wake the opposite half even when it still holds an in-flight fd.
            let _ = fd.shutdown(Shutdown::Both);
        }
    }

    // Finish the active batch first. Reserve the next turn before waiting
    // so the writer cannot overtake the flight with another batch.
    async fn send_flight(
        &self,
        fd: &TcpStream,
        flight: &[u8],
        deadline: Option<Instant>,
    ) -> Result<(), TlsError> {
        let guard = self.abort_on_drop();
        self.flight_sent.reset();
        let _output = self.output.lock_with_deadline(deadline).await?;
        send(fd, flight, deadline).await?;
        self.tls.borrow_mut().transmitted()?;
        self.flight_sent.set();
        guard.complete();
        Ok(())
    }

    pub(crate) async fn transmit(
        &self,
        fd: &TcpStream,
        record: Outbound<'_>,
        wire: &mut Vec<u8>,
        deadline: Option<Instant>,
    ) -> Result<(), TlsError> {
        if !self.flight_sent.is_set() {
            self.flight_sent.wait_with_deadline(deadline).await?;
            self.socket()?;
        }
        let _output = self
            .output
            .try_lock()
            .ok_or(TlsError::UnexpectedState("reserving output"))?;
        let n = self.tls.borrow_mut().encode(record, wire)?;
        send(fd, &wire[..n], deadline).await
    }

    /// `None` requests a socket refill. `Some(n)` reports plaintext delivered
    /// by this call. `Some(0)` marks authenticated EOF, which `input.eof`
    /// remembers for subsequent reads, including after the handshake.
    async fn advance_input(
        &self,
        fd: &TcpStream,
        input: &mut Input,
        mut delivery: Delivery<'_>,
        deadline: Option<Instant>,
    ) -> Result<Option<usize>, TlsError> {
        loop {
            let progress = self.tls.borrow_mut().ingest(input, &mut delivery)?;
            match progress {
                Inbound::Continue => continue,
                Inbound::Plaintext(n) => return Ok(Some(n)),
                Inbound::Eof => {
                    input.eof = true;
                    return Ok(Some(0));
                }
                Inbound::NeedInput => return Ok(None),
                Inbound::Flush(flight) => {
                    self.send_flight(fd, &flight, deadline).await?;
                    if let Delivery::Deliver(dst) = &mut delivery
                        && !input.remainder.is_empty()
                    {
                        return Ok(Some(input.drain(dst)));
                    }
                }
            }
        }
    }

    pub(super) async fn handshake(
        &self,
        fd: &TcpStream,
        input: &mut Input,
        deadline: Option<Instant>,
    ) -> Result<(), TlsError> {
        loop {
            check_deadline(deadline)?;
            if let Err(error) = self
                .advance_input(fd, input, Delivery::BufferOnly, deadline)
                .await
            {
                let alert = self.tls.borrow_mut().take_alert();
                let _ = send(fd, &alert, deadline).await;
                return Err(error);
            }
            if !self.tls.borrow().connection.common().is_handshaking() {
                return Ok(());
            }
            if input.eof {
                return Err(TlsError::Closed);
            }
            input.refill(self, fd, deadline).await?;
        }
    }
}

impl Input {
    pub(super) fn new() -> Self {
        Self {
            wire: vec![0; WIRE_CAPACITY].into_boxed_slice(),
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
        if !self.remainder.is_empty() {
            return Ok(self.drain(dst));
        }
        if self.eof {
            return Ok(0);
        }
        loop {
            if !self.available.is_empty()
                && let Some(n) = session
                    .advance_input(&fd, self, Delivery::Deliver(dst), deadline)
                    .await
                    .inspect_err(|_| session.disconnect())?
            {
                return Ok(n);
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
                if interruption(error).is_some() {
                    guard.complete();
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
