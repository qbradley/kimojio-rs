// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use kimojio::{AsyncStreamRead, AsyncStreamWrite, Errno, OwnedFd, SplittableStream, operations};
use rustls::client::UnbufferedClientConnection;
use rustls::server::UnbufferedServerConnection;
use rustls::unbuffered::{ConnectionState, EncodeError, EncryptError, UnbufferedStatus};
use rustls::{ClientConfig, CommonState, ServerConfig};
use std::cell::RefCell;
use std::io::IoSlice;
use std::net::{Shutdown, TcpStream};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

const BATCH: usize = 64 * 1024;
const WIRE_CAPACITY: usize = BATCH + 1024;

/// The handshake failed before the stream could carry application data.
#[derive(Debug)]
pub enum HandshakeError {
    Transport(Errno),
    Tls(rustls::Error),
}

impl std::fmt::Display for HandshakeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(e) => e.fmt(f),
            Self::Tls(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for HandshakeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transport(e) => Some(e),
            Self::Tls(e) => Some(e),
        }
    }
}

impl From<Errno> for HandshakeError {
    fn from(e: Errno) -> Self {
        Self::Transport(e)
    }
}

/// A handshaken TLS socket local to one Kimojio executor. Splitting permits one
/// concurrent reader and writer without serializing their socket operations.
///
/// Dropping an in-flight socket I/O future closes the connection: its completion
/// may already have consumed bytes. A failed write likewise cannot be replayed.
pub struct TlsStream {
    rx: TlsReadHalf,
    tx: TlsWriteHalf,
}

/// Independently scheduled TLS input. Only an authenticated close is EOF.
pub struct TlsReadHalf {
    shared: Rc<Session>,
    wire: Box<[u8]>,
    available: Range<usize>,
    remainder: Vec<u8>,
    offset: usize,
    eof: bool,
}

/// Independently scheduled TLS output. `shutdown` leaves input usable.
pub struct TlsWriteHalf {
    shared: Rc<Session>,
    wire: Vec<u8>,
    gathered: Vec<u8>,
    shutdown: bool,
}

struct Session {
    tls: RefCell<Driver>,
    socket: RefCell<Option<Rc<TcpStream>>>,
}

enum Connection {
    Client(UnbufferedClientConnection),
    Server(UnbufferedServerConnection),
}

struct Driver {
    connection: Connection,
    // At NeedInput, rustls can still have deframer offsets into these bytes.
    // TX re-presents this stalled prefix, never the RX socket operation's tail.
    partial: Vec<u8>,
    // Encoded control records, always sent before the next application record.
    control: Vec<u8>,
}

enum Request<'a> {
    Read {
        dst: &'a mut [u8],
        remainder: &'a mut Vec<u8>,
    },
    Write {
        plaintext: Option<&'a [u8]>, // None sends close_notify.
        wire: &'a mut Vec<u8>,
    },
}

enum Step {
    Continue,
    Transmit,
    NeedInput,
    // Bytes produced in the request's destination (plaintext or wire).
    Output(usize),
    Eof,
}

impl Connection {
    fn common(&self) -> &CommonState {
        match self {
            Self::Client(c) => c,
            Self::Server(s) => s,
        }
    }

    fn step(
        &mut self,
        incoming: &mut [u8],
        request: Request<'_>,
        control: &mut Vec<u8>,
        discard: &mut usize,
    ) -> Result<Step, HandshakeError> {
        match self {
            Self::Client(c) => handle(c.process_tls_records(incoming), request, control, discard),
            Self::Server(s) => handle(s.process_tls_records(incoming), request, control, discard),
        }
    }
}

fn handle<D>(
    status: UnbufferedStatus<'_, '_, D>,
    request: Request<'_>,
    control: &mut Vec<u8>,
    discard: &mut usize,
) -> Result<Step, HandshakeError> {
    *discard = status.discard;
    match status.state.map_err(HandshakeError::Tls)? {
        // Do not acknowledge a successful handshake while discarding accepted 0-RTT bytes.
        ConnectionState::ReadEarlyData(_) => Err(Errno::NOTSUP.into()),
        ConnectionState::ReadTraffic(mut read) => {
            let Request::Read { dst, remainder } = request else {
                return Err(Errno::PROTO.into());
            };
            let mut used = 0;
            while let Some(record) = read.next_record() {
                let record = record.map_err(HandshakeError::Tls)?;
                *discard += record.discard;
                let n = record.payload.len().min(dst.len() - used);
                dst[used..used + n].copy_from_slice(&record.payload[..n]);
                used += n;
                if n < record.payload.len() {
                    remainder.extend_from_slice(&record.payload[n..]);
                }
            }
            Ok(Step::Output(used))
        }
        ConnectionState::EncodeTlsData(mut encode) => {
            let start = control.len();
            match encode.encode(&mut []) {
                Err(EncodeError::InsufficientSize(size)) => {
                    control.resize(start + size.required_size, 0);
                    encode
                        .encode(&mut control[start..])
                        .map_err(|_| Errno::PROTO)?;
                }
                Ok(_) => {}
                Err(_) => return Err(Errno::PROTO.into()),
            }
            Ok(Step::Continue)
        }
        ConnectionState::TransmitTlsData(transmit) => {
            // The ordered control queue now owns the flight. Only the writer
            // (or the handshake before split) can drain it to the socket.
            transmit.done();
            Ok(Step::Transmit)
        }
        ConnectionState::WriteTraffic(mut write) => {
            let Request::Write { plaintext, wire } = request else {
                return Ok(Step::NeedInput);
            };
            let start = control.len();
            if start > wire.len() {
                wire.resize(start, 0);
            }
            wire[..start].copy_from_slice(control);
            control.clear();
            let mut encrypt = |out: &mut [u8]| match plaintext {
                Some(plaintext) => write.encrypt(plaintext, out),
                None => write.queue_close_notify(out),
            };
            let n = match encrypt(&mut wire[start..]) {
                Ok(n) => n,
                Err(EncryptError::InsufficientSize(size)) => {
                    wire.resize(start + size.required_size, 0);
                    encrypt(&mut wire[start..]).map_err(|_| Errno::PROTO)?
                }
                Err(EncryptError::EncryptExhausted) => return Err(Errno::PIPE.into()),
            };
            Ok(Step::Output(start + n))
        }
        ConnectionState::BlockedHandshake => Ok(Step::NeedInput),
        ConnectionState::Closed | ConnectionState::PeerClosed => Ok(Step::Eof),
        _ => Err(Errno::PROTO.into()),
    }
}

impl Session {
    fn socket(&self) -> Result<Rc<TcpStream>, Errno> {
        self.socket.borrow().clone().ok_or(Errno::PIPE)
    }

    fn disconnect(&self) {
        if let Some(fd) = self.socket.take() {
            // Wake the opposite half even when it still holds an in-flight fd.
            let _ = fd.shutdown(Shutdown::Both);
        }
    }
}

struct AbortOnDrop<'a>(Option<&'a Session>);

impl Drop for AbortOnDrop<'_> {
    fn drop(&mut self) {
        if let Some(shared) = self.0 {
            shared.disconnect();
        }
    }
}

fn check_deadline(deadline: Option<Instant>) -> Result<(), Errno> {
    if deadline.is_some_and(|end| end <= kimojio::clock_now()) {
        Err(Errno::TIMEDOUT)
    } else {
        Ok(())
    }
}

impl TlsStream {
    /// Authenticate the server using `config` and `name` before returning.
    pub async fn client(
        fd: OwnedFd,
        config: Arc<ClientConfig>,
        name: rustls::pki_types::ServerName<'static>,
        deadline: Option<Instant>,
    ) -> Result<Self, HandshakeError> {
        check_deadline(deadline)?;
        let client = UnbufferedClientConnection::new(config, name).map_err(HandshakeError::Tls)?;
        Self::handshake(fd, Connection::Client(client), deadline).await
    }

    /// Complete the server handshake, including any configured client authentication.
    pub async fn server(
        fd: OwnedFd,
        config: Arc<ServerConfig>,
        deadline: Option<Instant>,
    ) -> Result<Self, HandshakeError> {
        check_deadline(deadline)?;
        let server = UnbufferedServerConnection::new(config).map_err(HandshakeError::Tls)?;
        Self::handshake(fd, Connection::Server(server), deadline).await
    }

    async fn handshake(
        fd: OwnedFd,
        connection: Connection,
        deadline: Option<Instant>,
    ) -> Result<Self, HandshakeError> {
        let fd = Rc::new(TcpStream::from(fd));
        let shared = Rc::new(Session {
            tls: RefCell::new(Driver {
                connection,
                partial: Vec::new(),
                control: Vec::new(),
            }),
            socket: RefCell::new(Some(Rc::clone(&fd))),
        });
        let mut stream = Self {
            rx: TlsReadHalf {
                shared: Rc::clone(&shared),
                wire: vec![0; WIRE_CAPACITY].into_boxed_slice(),
                available: 0..0,
                remainder: Vec::new(),
                offset: 0,
                eof: false,
            },
            tx: TlsWriteHalf {
                shared: Rc::clone(&shared),
                // Room for record headers and authentication tags in a batch.
                wire: vec![0; WIRE_CAPACITY],
                gathered: Vec::new(),
                shutdown: false,
            },
        };
        loop {
            check_deadline(deadline)?;
            match stream.rx.step(&mut []) {
                Ok(Step::Continue | Step::Output(_)) => {}
                Ok(Step::Transmit) => stream.flush_control(&fd, deadline).await?,
                Ok(Step::NeedInput | Step::Eof) => {
                    if !shared.tls.borrow().connection.common().is_handshaking() {
                        return Ok(stream);
                    }
                    if stream.rx.eof {
                        return Err(Errno::PROTO.into());
                    }
                    stream.rx.receive(&fd, deadline).await?;
                }
                Err(error) => {
                    // Encode only already-queued alerts. No further peer input
                    // is needed (or safe to process) after a handshake failure.
                    while shared.tls.borrow().connection.common().wants_write() {
                        if stream.rx.step(&mut []).is_err() {
                            break;
                        }
                    }
                    let _ = stream.flush_control(&fd, deadline).await;
                    return Err(error);
                }
            }
        }
    }

    async fn flush_control(&self, fd: &TcpStream, deadline: Option<Instant>) -> Result<(), Errno> {
        let flight = std::mem::take(&mut self.rx.shared.tls.borrow_mut().control);
        send(fd, &flight, deadline).await
    }
}

impl TlsReadHalf {
    fn step(&mut self, dst: &mut [u8]) -> Result<Step, HandshakeError> {
        let Driver {
            connection,
            partial,
            control,
        } = &mut *self.shared.tls.borrow_mut();
        let mut discard = 0;
        let step = connection.step(
            &mut self.wire[self.available.clone()],
            Request::Read {
                dst,
                remainder: &mut self.remainder,
            },
            control,
            &mut discard,
        );
        self.available.start += discard;
        partial.clear();
        match step {
            Ok(Step::NeedInput) if !self.available.is_empty() => {
                partial.extend_from_slice(&self.wire[self.available.clone()]);
            }
            Ok(Step::Eof) => self.eof = true,
            _ => {}
        }
        step
    }

    async fn receive(&mut self, fd: &TcpStream, deadline: Option<Instant>) -> Result<(), Errno> {
        if self.available.is_empty() {
            self.available = 0..0;
        } else if self.available.start != 0 {
            self.wire.copy_within(self.available.clone(), 0);
            self.available = 0..self.available.len();
        }
        let tail = &mut self.wire[self.available.end..];
        if tail.is_empty() {
            return Err(Errno::PROTO);
        }
        let mut guard = AbortOnDrop(Some(&self.shared));
        let result = operations::read_with_deadline(fd, tail, deadline).await;
        guard.0 = None;
        let n = result?;
        if n == 0 {
            return Err(Errno::CONNRESET);
        }
        self.available.end += n;
        Ok(())
    }
}

impl AsyncStreamRead for TlsReadHalf {
    async fn try_read(
        &mut self,
        buffer: &mut [u8],
        deadline: Option<Instant>,
    ) -> Result<usize, Errno> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let fd = self.shared.socket()?;
        check_deadline(deadline)?;
        loop {
            if self.offset < self.remainder.len() {
                let n = buffer.len().min(self.remainder.len() - self.offset);
                buffer[..n].copy_from_slice(&self.remainder[self.offset..self.offset + n]);
                self.offset += n;
                if self.offset == self.remainder.len() {
                    self.remainder.clear();
                    self.offset = 0;
                }
                return Ok(n);
            }
            if self.eof {
                return Ok(0);
            }
            let step = if self.available.is_empty() {
                Ok(Step::NeedInput)
            } else {
                self.step(buffer)
            };
            let result = match step {
                Ok(Step::Eof) => return Ok(0),
                Ok(Step::Output(n)) if n != 0 => return Ok(n),
                Ok(Step::NeedInput) => self.receive(&fd, deadline).await,
                Ok(Step::Continue | Step::Output(_) | Step::Transmit) => continue,
                Err(_) => Err(Errno::PROTO),
            };
            if let Err(errno) = result {
                if !matches!(errno, Errno::TIME | Errno::TIMEDOUT | Errno::CANCELED) {
                    self.shared.disconnect();
                }
                return Err(errno);
            }
            check_deadline(deadline)?;
        }
    }

    async fn read(
        &mut self,
        mut buffer: &mut [u8],
        deadline: Option<Instant>,
    ) -> Result<(), Errno> {
        while !buffer.is_empty() {
            let n = self.try_read(buffer, deadline).await?;
            if n == 0 {
                return Err(Errno::PIPE);
            }
            buffer = &mut buffer[n..];
        }
        Ok(())
    }
}

impl Driver {
    fn encrypt(&mut self, plaintext: Option<&[u8]>, wire: &mut Vec<u8>) -> Result<usize, Errno> {
        loop {
            let mut discard = 0;
            let step = self.connection.step(
                &mut self.partial,
                Request::Write { plaintext, wire },
                &mut self.control,
                &mut discard,
            );
            // RX stopped exactly where rustls needs more input. No bytes
            // should be consumed until RX appends the next socket completion.
            if discard != 0 {
                return Err(Errno::PROTO);
            }
            match step {
                Ok(Step::Output(n)) => return Ok(n),
                Ok(Step::Continue | Step::Transmit) => {}
                Ok(Step::Eof) => return Err(Errno::PIPE),
                Err(HandshakeError::Transport(e)) => return Err(e),
                _ => return Err(Errno::PROTO),
            }
        }
    }
}

async fn send(fd: &TcpStream, mut pending: &[u8], deadline: Option<Instant>) -> Result<(), Errno> {
    while !pending.is_empty() {
        let sent = operations::write_with_deadline(fd, pending, deadline).await?;
        if sent == 0 {
            return Err(Errno::PIPE);
        }
        pending = &pending[sent..];
    }
    Ok(())
}

impl AsyncStreamWrite for TlsWriteHalf {
    async fn write(&mut self, buffer: &[u8], deadline: Option<Instant>) -> Result<(), Errno> {
        self.writev(&mut [IoSlice::new(buffer)], deadline).await
    }

    async fn writev<'a>(
        &'a mut self,
        mut buffers: &'a mut [IoSlice<'a>],
        deadline: Option<Instant>,
    ) -> Result<(), Errno> {
        if self.shutdown {
            return Err(Errno::PIPE);
        }
        let fd = self.shared.socket()?;
        check_deadline(deadline)?;
        // Once any plaintext is accepted, a write-all error cannot describe
        // which prefix reached the peer. Never allow a retry on that session.
        let shared = &*self.shared;
        let mut guard = AbortOnDrop(Some(shared));
        loop {
            IoSlice::advance_slices(&mut buffers, 0);
            if buffers.is_empty() {
                break;
            }
            let first = &buffers[0][..buffers[0].len().min(BATCH)];
            let plaintext = if first.len() == BATCH || buffers.len() == 1 {
                first
            } else {
                // rustls encrypt() takes a contiguous slice. Gather only real
                // scatter/gather writes; ordinary write() never goes through it.
                self.gathered.clear();
                for buf in buffers.iter() {
                    let n = buf.len().min(BATCH - self.gathered.len());
                    self.gathered.extend_from_slice(&buf[..n]);
                    if self.gathered.len() == BATCH {
                        break;
                    }
                }
                &self.gathered
            };
            let n = shared
                .tls
                .borrow_mut()
                .encrypt(Some(plaintext), &mut self.wire)?;
            let consumed = plaintext.len();
            send(&fd, &self.wire[..n], deadline).await?;
            IoSlice::advance_slices(&mut buffers, consumed);
        }
        guard.0 = None;
        Ok(())
    }

    async fn shutdown(&mut self) -> Result<(), Errno> {
        let fd = self.shared.socket()?;
        if self.shutdown {
            return Ok(());
        }
        let shared = &*self.shared;
        let mut guard = AbortOnDrop(Some(shared));
        let n = shared.tls.borrow_mut().encrypt(None, &mut self.wire)?;
        send(&fd, &self.wire[..n], None).await?;
        operations::shutdown(&*fd, libc::SHUT_WR).await?;
        self.shutdown = true;
        guard.0 = None;
        Ok(())
    }

    async fn close(&mut self) -> Result<(), Errno> {
        let res = self.shutdown().await;
        self.shared.disconnect();
        res
    }
}

impl SplittableStream for TlsStream {
    type ReadStream = TlsReadHalf;
    type WriteStream = TlsWriteHalf;

    async fn split(self) -> Result<(TlsReadHalf, TlsWriteHalf), Errno> {
        Ok((self.rx, self.tx))
    }
}

impl AsyncStreamRead for TlsStream {
    async fn try_read(
        &mut self,
        buffer: &mut [u8],
        deadline: Option<Instant>,
    ) -> Result<usize, Errno> {
        self.rx.try_read(buffer, deadline).await
    }
    async fn read(&mut self, buffer: &mut [u8], deadline: Option<Instant>) -> Result<(), Errno> {
        self.rx.read(buffer, deadline).await
    }
}

impl AsyncStreamWrite for TlsStream {
    async fn write(&mut self, buffer: &[u8], deadline: Option<Instant>) -> Result<(), Errno> {
        self.tx.write(buffer, deadline).await
    }
    async fn writev<'a>(
        &'a mut self,
        buffers: &'a mut [IoSlice<'a>],
        deadline: Option<Instant>,
    ) -> Result<(), Errno> {
        self.tx.writev(buffers, deadline).await
    }
    async fn shutdown(&mut self) -> Result<(), Errno> {
        self.tx.shutdown().await
    }
    async fn close(&mut self) -> Result<(), Errno> {
        self.tx.close().await
    }
}
