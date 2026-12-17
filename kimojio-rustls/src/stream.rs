// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

mod driver;
mod error;
use driver::{Connection, Input, Outbound, Session};
pub use error::HandshakeError;
use error::TlsError;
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

/// A handshaken TLS socket local to one Kimojio executor. Splitting permits one
/// concurrent reader and writer without serializing their socket operations.
///
/// Dropping an in-flight socket I/O future closes the connection: its completion
/// may already have consumed bytes. A failed write likewise cannot be replayed.
/// Any failed exact `read` closes both halves. Use `try_read` to track partial
/// progress and resume after an idle timeout.
pub struct TlsStream {
    rx: TlsReadHalf,
    tx: TlsWriteHalf,
}

/// Independently scheduled TLS input. Only an authenticated close is EOF.
/// A failed exact `read` closes both halves, even before the first byte.
/// An idle `try_read` timeout is retryable. Dropping a pending socket read
/// closes both halves.
pub struct TlsReadHalf {
    shared: Rc<Session>,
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

fn check_deadline(deadline: Option<Instant>) -> Result<(), TlsError> {
    if deadline.is_some_and(|end| end <= kimojio::clock_now()) {
        Err(TlsError::Timeout)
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
        let client = UnbufferedClientConnection::new(config, name)?;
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
        let server = UnbufferedServerConnection::new(config)?;
        Self::handshake(fd, Connection::Server(server), deadline).await
    }

    async fn handshake(
        fd: OwnedFd,
        connection: Connection,
        deadline: Option<Instant>,
    ) -> Result<Self, HandshakeError> {
        let fd = Rc::new(TcpStream::from(fd));
        let shared = Rc::new(Session::new(connection, Rc::clone(&fd)));
        let mut input = Input::new();
        shared.handshake(&fd, &mut input, deadline).await?;
        Ok(Self {
            rx: TlsReadHalf {
                shared: Rc::clone(&shared),
                input,
            },
            tx: TlsWriteHalf {
                shared,
                // Room for record headers and authentication tags in a batch.
                wire: vec![0; WIRE_CAPACITY],
                gathered: Vec::new(),
                shutdown: false,
            },
        })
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
        self.input
            .read(&self.shared, buffer, deadline)
            .await
            .map_err(Into::into)
    }

    async fn read(
        &mut self,
        mut buffer: &mut [u8],
        deadline: Option<Instant>,
    ) -> Result<(), Errno> {
        // An exact read cannot report how much plaintext it already consumed.
        let guard = self.shared.abort_on_drop();
        while !buffer.is_empty() {
            let n = self.input.read(&self.shared, buffer, deadline).await?;
            if n == 0 {
                return Err(Errno::PIPE);
            }
            buffer = &mut buffer[n..];
        }
        guard.complete();
        Ok(())
    }
}

async fn send(
    fd: &TcpStream,
    mut pending: &[u8],
    deadline: Option<Instant>,
) -> Result<(), TlsError> {
    while !pending.is_empty() {
        let sent = operations::write_with_deadline(fd, pending, deadline).await?;
        if sent == 0 {
            return Err(TlsError::WriteZero);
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
        let guard = shared.abort_on_drop();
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
        guard.complete();
        Ok(())
    }

    async fn shutdown(&mut self) -> Result<(), Errno> {
        let fd = self.shared.socket()?;
        if self.shutdown {
            return Ok(());
        }
        let shared = &*self.shared;
        let guard = shared.abort_on_drop();
        shared
            .transmit(&fd, Outbound::CloseNotify, &mut self.wire, None)
            .await?;
        operations::shutdown(&*fd, libc::SHUT_WR).await?;
        self.shutdown = true;
        guard.complete();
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
