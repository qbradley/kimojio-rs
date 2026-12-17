// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use kimojio::{AsyncStreamRead, AsyncStreamWrite, Errno, OwnedFd, SplittableStream, operations};
use rustls::{ClientConfig, ClientConnection, Connection, ServerConfig, ServerConnection};
use std::cell::RefCell;
use std::io::{ErrorKind, IoSlice, Read, Write};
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
}

/// Independently scheduled TLS output. `shutdown` leaves input usable.
pub struct TlsWriteHalf {
    shared: Rc<Session>,
    wire: Box<[u8]>,
    shutdown: bool,
}

struct Session {
    tls: RefCell<Connection>,
    socket: RefCell<Option<Rc<TcpStream>>>,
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
        let client = ClientConnection::new(config, name).map_err(HandshakeError::Tls)?;
        Self::handshake(fd, client.into(), deadline).await
    }

    /// Complete the server handshake, including any configured client authentication.
    pub async fn server(
        fd: OwnedFd,
        config: Arc<ServerConfig>,
        deadline: Option<Instant>,
    ) -> Result<Self, HandshakeError> {
        check_deadline(deadline)?;
        let server = ServerConnection::new(config).map_err(HandshakeError::Tls)?;
        Self::handshake(fd, server.into(), deadline).await
    }

    async fn handshake(
        fd: OwnedFd,
        mut tls: Connection,
        deadline: Option<Instant>,
    ) -> Result<Self, HandshakeError> {
        tls.set_buffer_limit(Some(BATCH));
        let fd = Rc::new(TcpStream::from(fd));
        let shared = Rc::new(Session {
            tls: RefCell::new(tls),
            socket: RefCell::new(Some(Rc::clone(&fd))),
        });
        let mut stream = Self {
            rx: TlsReadHalf {
                shared: Rc::clone(&shared),
                wire: vec![0; WIRE_CAPACITY].into_boxed_slice(),
                available: 0..0,
            },
            tx: TlsWriteHalf {
                shared,
                // Room for record headers and authentication tags in a batch.
                wire: vec![0; WIRE_CAPACITY].into_boxed_slice(),
                shutdown: false,
            },
        };
        loop {
            check_deadline(deadline)?;
            stream.tx.flush(&fd, deadline).await?;
            if !stream.rx.shared.tls.borrow().is_handshaking() {
                return Ok(stream);
            }
            if let Err(error) = stream.rx.receive(&fd, deadline).await {
                if matches!(error, HandshakeError::Tls(_)) {
                    // Give the peer rustls's fatal alert without masking the local error.
                    let _ = stream.tx.flush(&fd, deadline).await;
                }
                return Err(error);
            }
        }
    }
}

impl TlsReadHalf {
    async fn receive(
        &mut self,
        fd: &TcpStream,
        deadline: Option<Instant>,
    ) -> Result<(), HandshakeError> {
        if self.available.is_empty() {
            let mut guard = AbortOnDrop(Some(&self.shared));
            let result = operations::read_with_deadline(fd, &mut self.wire, deadline).await;
            guard.0 = None;
            let n = result?;
            if n == 0 {
                return Err(Errno::CONNRESET.into());
            }
            self.available = 0..n;
        }

        let mut tls = self.shared.tls.borrow_mut();
        loop {
            let n = tls
                .read_tls(&mut &self.wire[self.available.clone()])
                .map_err(|_| Errno::PROTO)?;
            if n == 0 {
                return Err(Errno::PROTO.into());
            }
            self.available.start += n;
            let state = tls.process_new_packets().map_err(HandshakeError::Tls)?;
            if tls.is_handshaking() && state.peer_has_closed() {
                return Err(Errno::PROTO.into());
            }
            if self.available.is_empty() || !tls.wants_read() {
                break;
            }
        }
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
        loop {
            check_deadline(deadline)?;
            match self.shared.tls.borrow_mut().reader().read(buffer) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(_) => return Err(Errno::PROTO),
            }
            if let Err(error) = self.receive(&fd, deadline).await {
                let errno = match error {
                    HandshakeError::Transport(e) => e,
                    HandshakeError::Tls(_) => Errno::PROTO,
                };
                if !matches!(errno, Errno::TIME | Errno::TIMEDOUT | Errno::CANCELED) {
                    self.shared.disconnect();
                }
                return Err(errno);
            }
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

impl TlsWriteHalf {
    async fn flush(&mut self, fd: &TcpStream, deadline: Option<Instant>) -> Result<(), Errno> {
        while self.shared.tls.borrow().wants_write() {
            let n = self
                .shared
                .tls
                .borrow_mut()
                .write_tls(&mut &mut self.wire[..])
                .map_err(|_| Errno::PROTO)?;
            if n == 0 {
                return Err(Errno::PIPE);
            }
            let mut pending = &self.wire[..n];
            while !pending.is_empty() {
                let sent = operations::write_with_deadline(fd, pending, deadline).await?;
                if sent == 0 {
                    return Err(Errno::PIPE);
                }
                pending = &pending[sent..];
            }
        }
        Ok(())
    }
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
        let shared = Rc::clone(&self.shared);
        let mut guard = AbortOnDrop(Some(&shared));
        loop {
            IoSlice::advance_slices(&mut buffers, 0);
            if buffers.is_empty() {
                break;
            }
            let batch = &buffers[..buffers.len().min(64)];
            let n = self
                .shared
                .tls
                .borrow_mut()
                .writer()
                .write_vectored(batch)
                .map_err(|_| Errno::PROTO)?;
            if n == 0 && !self.shared.tls.borrow().wants_write() {
                return Err(Errno::PIPE);
            }
            self.flush(&fd, deadline).await?;
            IoSlice::advance_slices(&mut buffers, n);
        }
        guard.0 = None;
        Ok(())
    }

    async fn shutdown(&mut self) -> Result<(), Errno> {
        let fd = self.shared.socket()?;
        if self.shutdown {
            return Ok(());
        }
        let shared = Rc::clone(&self.shared);
        let mut guard = AbortOnDrop(Some(&shared));
        self.shared.tls.borrow_mut().send_close_notify();
        self.flush(&fd, None).await?;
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
