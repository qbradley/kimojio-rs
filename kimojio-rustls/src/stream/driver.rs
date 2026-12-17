// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The driver owns the rustls cursor and every encoded flight. Socket waits
//! never borrow rustls. Only the holder of the output lock can finish a flight.

use super::{AbortOnDrop, HandshakeError, send};
use kimojio::{AsyncEvent, AsyncLock, Errno};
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

enum DriverError {
    Tls(rustls::Error),
    Io(Errno),
}

impl From<Errno> for DriverError {
    fn from(error: Errno) -> Self {
        Self::Io(error)
    }
}

impl From<DriverError> for HandshakeError {
    fn from(error: DriverError) -> Self {
        match error {
            DriverError::Tls(e) => Self::Tls(e),
            DriverError::Io(e) => Self::Transport(e),
        }
    }
}

impl From<DriverError> for Errno {
    fn from(error: DriverError) -> Self {
        match error {
            DriverError::Tls(_) => Self::PROTO,
            DriverError::Io(e) => e,
        }
    }
}

pub(super) struct Session {
    tls: RefCell<Driver>,
    output: AsyncLock<()>,
    flight_sent: AsyncEvent,
    socket: RefCell<Option<Rc<TcpStream>>>,
}

struct Driver {
    connection: Connection,
    // Rustls can retain offsets into an incomplete handshake message. Only
    // re-present bytes it has already inspected, never the outstanding read.
    prefix: Vec<u8>,
    flight: Vec<u8>,
}

#[derive(Default)]
pub(crate) struct Input {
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
    Plaintext(usize),
    NeedInput,
    Flush(Vec<u8>),
    Eof,
}

impl Driver {
    fn ingest(
        &mut self,
        input: &mut Input,
        wire: &mut [u8],
        dst: &mut [u8],
    ) -> Result<Inbound, DriverError> {
        self.prefix.clear();
        loop {
            let incoming = &mut wire[input.available.clone()];
            let result = match &mut self.connection {
                Connection::Client(c) => receive_records(
                    c.process_tls_records(incoming),
                    input,
                    dst,
                    &mut self.flight,
                ),
                Connection::Server(s) => receive_records(
                    s.process_tls_records(incoming),
                    input,
                    dst,
                    &mut self.flight,
                ),
            };
            match result? {
                None => continue,
                Some(progress) => {
                    if matches!(progress, Inbound::NeedInput | Inbound::Flush(_)) {
                        self.prefix
                            .extend_from_slice(&wire[input.available.clone()]);
                    }
                    return Ok(progress);
                }
            }
        }
    }

    fn encode(&mut self, record: Outbound<'_>, wire: &mut Vec<u8>) -> Result<usize, DriverError> {
        match &mut self.connection {
            Connection::Client(c) => encrypt(c.process_tls_records(&mut self.prefix), record, wire),
            Connection::Server(s) => encrypt(s.process_tls_records(&mut self.prefix), record, wire),
        }
    }

    fn transmitted(&mut self) -> Result<(), DriverError> {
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

fn append_alert<D>(status: UnbufferedStatus<'_, '_, D>, flight: &mut Vec<u8>) -> Result<(), Errno> {
    match status.state {
        Ok(ConnectionState::EncodeTlsData(encode)) => append(encode, flight),
        _ => Err(Errno::PROTO),
    }
}

fn append<D>(mut encode: EncodeTlsData<'_, D>, flight: &mut Vec<u8>) -> Result<(), Errno> {
    let start = flight.len();
    match encode.encode(&mut []) {
        Err(EncodeError::InsufficientSize(size)) => {
            flight.resize(start + size.required_size, 0);
            encode
                .encode(&mut flight[start..])
                .map_err(|_| Errno::PROTO)?;
        }
        Ok(_) => {}
        Err(_) => return Err(Errno::PROTO),
    }
    Ok(())
}

fn receive_records<D>(
    status: UnbufferedStatus<'_, '_, D>,
    input: &mut Input,
    dst: &mut [u8],
    flight: &mut Vec<u8>,
) -> Result<Option<Inbound>, DriverError> {
    input.available.start += status.discard;
    match status.state.map_err(DriverError::Tls)? {
        ConnectionState::ReadEarlyData(_) => Err(Errno::NOTSUP.into()),
        ConnectionState::ReadTraffic(mut read) => {
            let mut used = 0;
            while let Some(record) = read.next_record() {
                let record = record.map_err(DriverError::Tls)?;
                input.available.start += record.discard;
                let n = if flight.is_empty() {
                    record.payload.len().min(dst.len() - used)
                } else {
                    0
                };
                dst[used..used + n].copy_from_slice(&record.payload[..n]);
                used += n;
                input.remainder.extend_from_slice(&record.payload[n..]);
            }
            Ok((used != 0).then_some(Inbound::Plaintext(used)))
        }
        ConnectionState::EncodeTlsData(encode) => {
            append(encode, flight)?;
            Ok(None)
        }
        ConnectionState::TransmitTlsData(_) => Ok(Some(Inbound::Flush(std::mem::take(flight)))),
        ConnectionState::WriteTraffic(_) | ConnectionState::BlockedHandshake => {
            Ok(Some(Inbound::NeedInput))
        }
        ConnectionState::Closed | ConnectionState::PeerClosed => {
            input.eof = true;
            Ok(Some(Inbound::Eof))
        }
        _ => Err(Errno::PROTO.into()),
    }
}

fn acknowledge<D>(status: UnbufferedStatus<'_, '_, D>) -> Result<(), DriverError> {
    match status.state.map_err(DriverError::Tls)? {
        ConnectionState::TransmitTlsData(tx) if status.discard == 0 => {
            tx.done();
            Ok(())
        }
        _ => Err(Errno::PROTO.into()),
    }
}

fn encrypt<D>(
    status: UnbufferedStatus<'_, '_, D>,
    record: Outbound<'_>,
    wire: &mut Vec<u8>,
) -> Result<usize, DriverError> {
    let mut write = match status.state.map_err(DriverError::Tls)? {
        ConnectionState::WriteTraffic(write) if status.discard == 0 => write,
        ConnectionState::Closed | ConnectionState::PeerClosed => return Err(Errno::PIPE.into()),
        _ => return Err(Errno::PROTO.into()),
    };
    let mut seal = |out: &mut [u8]| match record {
        Outbound::Application(bytes) => write.encrypt(bytes, out),
        Outbound::CloseNotify => write.queue_close_notify(out),
    };
    match seal(wire) {
        Ok(n) => Ok(n),
        Err(EncryptError::InsufficientSize(size)) => {
            wire.resize(size.required_size, 0);
            Ok(seal(wire).map_err(|_| Errno::PROTO)?)
        }
        Err(EncryptError::EncryptExhausted) => Err(Errno::PIPE.into()),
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

    pub(super) fn socket(&self) -> Result<Rc<TcpStream>, Errno> {
        self.socket.borrow().clone().ok_or(Errno::PIPE)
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
    ) -> Result<(), DriverError> {
        let mut guard = AbortOnDrop(Some(self));
        self.flight_sent.reset();
        let _output = self
            .output
            .lock_with_deadline(deadline)
            .await
            .map_err(Errno::from)?;
        send(fd, flight, deadline).await?;
        self.tls.borrow_mut().transmitted()?;
        self.flight_sent.set();
        guard.0 = None;
        Ok(())
    }

    pub(crate) async fn transmit(
        &self,
        fd: &TcpStream,
        record: Outbound<'_>,
        wire: &mut Vec<u8>,
        deadline: Option<Instant>,
    ) -> Result<(), Errno> {
        if !self.flight_sent.is_set() {
            self.flight_sent.wait_with_deadline(deadline).await?;
            self.socket()?;
        }
        let _output = self.output.try_lock().ok_or(Errno::PIPE)?;
        let n = self.tls.borrow_mut().encode(record, wire)?;
        send(fd, &wire[..n], deadline).await
    }

    async fn advance_input(
        &self,
        fd: &TcpStream,
        input: &mut Input,
        wire: &mut [u8],
        dst: &mut [u8],
        deadline: Option<Instant>,
    ) -> Result<Option<usize>, DriverError> {
        loop {
            let progress = self.tls.borrow_mut().ingest(input, wire, dst)?;
            match progress {
                Inbound::Plaintext(n) => return Ok(Some(n)),
                Inbound::Eof => return Ok(Some(0)),
                Inbound::NeedInput => return Ok(None),
                Inbound::Flush(flight) => self.send_flight(fd, &flight, deadline).await?,
            }
            if !dst.is_empty() && !input.remainder.is_empty() {
                return Ok(Some(input.drain(dst)));
            }
        }
    }

    pub(crate) async fn handshake_complete(
        &self,
        fd: &TcpStream,
        input: &mut Input,
        wire: &mut [u8],
        deadline: Option<Instant>,
    ) -> Result<bool, HandshakeError> {
        if let Err(error) = self.advance_input(fd, input, wire, &mut [], deadline).await {
            let alert = self.tls.borrow_mut().take_alert();
            let _ = send(fd, &alert, deadline).await;
            return Err(error.into());
        }
        if !self.tls.borrow().connection.common().is_handshaking() {
            Ok(true)
        } else if input.eof {
            Err(Errno::PROTO.into())
        } else {
            Ok(false)
        }
    }

    pub(crate) async fn read_buffered(
        &self,
        fd: &TcpStream,
        input: &mut Input,
        wire: &mut [u8],
        dst: &mut [u8],
        deadline: Option<Instant>,
    ) -> Result<Option<usize>, Errno> {
        if !input.remainder.is_empty() {
            return Ok(Some(input.drain(dst)));
        }
        if input.eof {
            return Ok(Some(0));
        }
        if input.available.is_empty() {
            return Ok(None);
        }
        Ok(self.advance_input(fd, input, wire, dst, deadline).await?)
    }
}

impl Input {
    pub(super) fn receive_tail<'a>(&mut self, wire: &'a mut [u8]) -> Result<&'a mut [u8], Errno> {
        if self.available.start != 0 {
            wire.copy_within(self.available.clone(), 0);
            self.available = 0..self.available.len();
        }
        let tail = &mut wire[self.available.end..];
        if tail.is_empty() {
            return Err(Errno::PROTO);
        }
        Ok(tail)
    }

    pub(super) fn received(&mut self, n: usize) {
        self.available.end += n;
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
