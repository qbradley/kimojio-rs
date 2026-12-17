// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

mod driver;
use driver::{Connection, Input, Outbound, Session};
use kimojio::{AsyncStreamRead, AsyncStreamWrite, Errno, OwnedFd, SplittableStream, operations};
use rustls::client::UnbufferedClientConnection;
use rustls::server::UnbufferedServerConnection;
use rustls::{ClientConfig, ServerConfig};
use std::io::IoSlice;
use std::net::TcpStream;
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
/// Dropping a pending socket read closes both halves. An idle read that
/// returns a timeout can be retried.
pub struct TlsReadHalf {
    shared: Rc<Session>,
    wire: Box<[u8]>,
    input: Input,
}

/// Independently scheduled TLS output. `shutdown` leaves input usable.
/// Dropping an in-flight write closes both halves. Never retry its bytes.
pub struct TlsWriteHalf {
    shared: Rc<Session>,
    wire: Vec<u8>,
    gathered: Vec<u8>,
    shutdown: bool,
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
    /// Leave `max_early_data_size` at zero. Accepted 0-RTT data fails the
    /// handshake because this stream cannot deliver it.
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
        let shared = Rc::new(Session::new(connection, Rc::clone(&fd)));
        let mut stream = Self {
            rx: TlsReadHalf {
                shared: Rc::clone(&shared),
                wire: vec![0; WIRE_CAPACITY].into_boxed_slice(),
                input: Input::default(),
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
            if shared
                .handshake_complete(&fd, &mut stream.rx.input, &mut stream.rx.wire, deadline)
                .await?
            {
                return Ok(stream);
            }
            stream.rx.receive(&fd, deadline).await?;
        }
    }
}

impl TlsReadHalf {
    async fn receive(&mut self, fd: &TcpStream, deadline: Option<Instant>) -> Result<(), Errno> {
        let tail = self.input.receive_tail(&mut self.wire)?;
        let mut guard = AbortOnDrop(Some(&self.shared));
        let result = operations::read_with_deadline(fd, tail, deadline).await;
        guard.0 = None;
        let n = result?;
        if n == 0 {
            return Err(Errno::CONNRESET);
        }
        self.input.received(n);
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
            let result = match self
                .shared
                .read_buffered(&fd, &mut self.input, &mut self.wire, buffer, deadline)
                .await
            {
                Ok(Some(n)) => return Ok(n),
                Ok(None) => self.receive(&fd, deadline).await,
                Err(error) => Err(error),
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
            let consumed = plaintext.len();
            shared
                .transmit(
                    &fd,
                    Outbound::Application(plaintext),
                    &mut self.wire,
                    deadline,
                )
                .await?;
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
        shared
            .transmit(&fd, Outbound::CloseNotify, &mut self.wire, None)
            .await?;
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
