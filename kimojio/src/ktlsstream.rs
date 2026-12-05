// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
//! Asynchronous streams created by [`crate::ktlscontext::KTlsContext`].

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Instant;

use kimojio_tls::{Response, TlsServer, TlsServerShared};

use crate::operations::{timeout_from_deadline, wait_socket_ready};
use crate::tlscontext::as_io_error;
use crate::{
    AsyncLock, AsyncStreamRead, AsyncStreamWrite, Errno, OwnedFd, SplittableStream, ktls_io,
    try_clone_owned_fd,
};

/// A TLS stream over TCP with optional kernel record encryption and decryption.
///
/// Canceling an in-flight worker operation aborts the connection. The operation
/// can consume or transmit part of a record before Linux reports cancellation.
pub struct KTlsStream {
    connection: Option<Rc<Connection>>,
    tls_info: KTlsInfo,
}

/// Negotiated parameters captured when the TLS handshake completes.
pub struct KTlsInfo {
    pub version: String,
    pub cipher: Option<String>,
    pub alpn: Option<Vec<u8>>,
}

/// The read half of a kernel TLS stream.
pub struct KTlsReadStream {
    connection: Rc<Connection>,
}

/// The write half of a kernel TLS stream.
pub struct KTlsWriteStream {
    connection: Option<Rc<Connection>>,
}

/// Kernel TLS directions in use on this connection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KTlsOffload {
    /// Linux encrypts outgoing TLS records.
    pub tx: bool,
    /// Linux decrypts incoming TLS records.
    pub rx: bool,
}

struct Connection {
    tls: RefCell<TlsServerShared>,
    // Claims borrow this handle across I/O without holding the SSL borrow.
    worker: TlsServerShared,
    fd: Rc<OwnedFd>,
    read_io: AsyncLock<()>,
    write_io: AsyncLock<()>,
    write_shutdown: Cell<bool>,
}

#[derive(Clone, Copy)]
enum Direction {
    Read,
    Write,
}

impl KTlsStream {
    pub(crate) async fn handshake(
        mut tls: TlsServer,
        server: bool,
        deadline: Option<Instant>,
    ) -> Result<Self, Errno> {
        let fd = Rc::new(try_clone_owned_fd(tls.socket_bio_fd().ok_or(Errno::BADF)?)?);
        loop {
            timeout_from_deadline(deadline)?;
            let response = if server {
                tls.server_side_handshake()
            } else {
                tls.client_side_handshake()
            };
            match response {
                Response::Success(_) => break,
                Response::Fail(error) => return Err(as_io_error(error)),
                Response::Eof => return Err(Errno::PROTO),
                Response::WantRead => wait_socket_ready(&fd, false, deadline).await?,
                Response::WantWrite => wait_socket_ready(&fd, true, deadline).await?,
            }
        }
        let ssl = tls.get_ssl();
        let tls_info = KTlsInfo {
            version: ssl.version_str().to_owned(),
            cipher: ssl.current_cipher().map(|cipher| cipher.name().to_owned()),
            alpn: ssl.selected_alpn_protocol().map(<[u8]>::to_vec),
        };
        let (tls, worker) = tls.split();
        Ok(Self {
            tls_info,
            connection: Some(Rc::new(Connection {
                tls: RefCell::new(tls),
                worker,
                fd,
                read_io: AsyncLock::new(()),
                write_io: AsyncLock::new(()),
                write_shutdown: Cell::new(false),
            })),
        })
    }

    /// Reports which TLS record directions are offloaded to Linux.
    pub fn ktls_offload(&self) -> KTlsOffload {
        self.connection
            .as_ref()
            .map_or_else(KTlsOffload::default, |connection| connection.offload())
    }

    /// Returns the parameters captured when the TLS handshake completed.
    /// Returns `None` after the stream has been closed.
    pub fn tls_info(&self) -> Option<&KTlsInfo> {
        self.connection.as_ref().map(|_| &self.tls_info)
    }

    fn connection(&self) -> Result<&Connection, Errno> {
        self.connection.as_deref().ok_or(Errno::PIPE)
    }
}

impl Connection {
    fn offload(&self) -> KTlsOffload {
        let (tx, rx) = self.worker.ktls_offload();
        KTlsOffload { tx, rx }
    }

    fn abort(&self) {
        self.worker.abort_socket();
    }

    async fn wait(&self, direction: Direction, deadline: Option<Instant>) -> Result<(), Errno> {
        let (write_worker, read_worker) = self.worker.worker_directions();
        match direction {
            Direction::Read if read_worker => {
                let _io = self.read_io.lock().await?;
                let Some((len, claim)) = self.worker.take_worker_read() else {
                    // The other half serviced the same BIO request.
                    return Ok(());
                };
                let result = ktls_io::read_record(self.fd.clone(), len, deadline).await;
                if matches!(result, Err(Errno::TIME | Errno::TIMEDOUT | Errno::CANCELED)) {
                    return result.map(|_| ());
                }
                claim.complete(result);
                Ok(())
            }
            Direction::Write if write_worker => {
                let _io = self.write_io.lock().await?;
                let Some((write, claim)) = self.worker.take_worker_write() else {
                    return Ok(());
                };
                let result = ktls_io::write_record(
                    self.fd.clone(),
                    write.bytes,
                    write.request_type,
                    deadline,
                )
                .await;
                if matches!(result, Err(Errno::TIME | Errno::TIMEDOUT | Errno::CANCELED)) {
                    return result.map(|_| ());
                }
                claim.complete(result);
                Ok(())
            }
            direction => {
                wait_socket_ready(&self.fd, matches!(direction, Direction::Write), deadline).await
            }
        }
    }

    async fn drive(
        &self,
        deadline: Option<Instant>,
        mut step: impl FnMut(&mut TlsServerShared) -> Response,
    ) -> Result<usize, Errno> {
        loop {
            timeout_from_deadline(deadline)?;
            let response = step(&mut self.tls.borrow_mut());
            match response {
                Response::Success(n) => return Ok(n),
                Response::Eof => return Ok(0),
                Response::Fail(error) => return Err(as_io_error(error)),
                Response::WantRead => self.wait(Direction::Read, deadline).await?,
                Response::WantWrite => self.wait(Direction::Write, deadline).await?,
            }
        }
    }

    async fn try_read(&self, buffer: &mut [u8], deadline: Option<Instant>) -> Result<usize, Errno> {
        let result = self.drive(deadline, |tls| tls.read(buffer)).await;
        if result.is_err() {
            self.abort();
        }
        result
    }

    async fn read(&self, mut buffer: &mut [u8], deadline: Option<Instant>) -> Result<(), Errno> {
        while !buffer.is_empty() {
            let n = self.try_read(buffer, deadline).await?;
            if n == 0 {
                return Err(Errno::PIPE);
            }
            buffer = &mut buffer[n..];
        }
        Ok(())
    }

    async fn write(&self, mut buffer: &[u8], deadline: Option<Instant>) -> Result<(), Errno> {
        if self.write_shutdown.get() {
            return Err(Errno::PIPE);
        }
        let mut pending = AbortOnDrop::new(self, Abort::PendingWrite);
        while !buffer.is_empty() {
            let n = match self.drive(deadline, |tls| tls.write(buffer)).await {
                Ok(n) if n != 0 => n,
                result => {
                    self.abort();
                    return Err(result.err().unwrap_or(Errno::PIPE));
                }
            };
            buffer = &buffer[n..];
        }
        pending.done();
        Ok(())
    }

    async fn shutdown(&self) -> Result<(), Errno> {
        if !self.write_shutdown.get() {
            let mut pending = AbortOnDrop::new(self, Abort::Connection);
            self.drive(None, TlsServerShared::shutdown_write).await?;
            self.write_shutdown.set(true);
            pending.done();
        }
        Ok(())
    }
}

struct AbortOnDrop<'a> {
    connection: &'a Connection,
    action: Option<Abort>,
}

enum Abort {
    PendingWrite,
    Connection,
}

impl<'a> AbortOnDrop<'a> {
    fn new(connection: &'a Connection, action: Abort) -> Self {
        Self {
            connection,
            action: Some(action),
        }
    }

    fn done(&mut self) {
        self.action = None;
    }
}

impl Drop for AbortOnDrop<'_> {
    fn drop(&mut self) {
        match self.action {
            Some(Abort::PendingWrite) => self.connection.worker.abort_socket_write(),
            Some(Abort::Connection) => self.connection.abort(),
            None => {}
        }
    }
}

impl AsyncStreamRead for KTlsStream {
    async fn try_read(
        &mut self,
        buffer: &mut [u8],
        deadline: Option<Instant>,
    ) -> Result<usize, Errno> {
        self.connection()?.try_read(buffer, deadline).await
    }

    async fn read(&mut self, buffer: &mut [u8], deadline: Option<Instant>) -> Result<(), Errno> {
        self.connection()?.read(buffer, deadline).await
    }
}

impl AsyncStreamWrite for KTlsStream {
    async fn write(&mut self, buffer: &[u8], deadline: Option<Instant>) -> Result<(), Errno> {
        self.connection()?.write(buffer, deadline).await
    }

    async fn shutdown(&mut self) -> Result<(), Errno> {
        self.connection()?.shutdown().await
    }

    async fn close(&mut self) -> Result<(), Errno> {
        close(&mut self.connection)
    }
}

impl SplittableStream for KTlsStream {
    type ReadStream = KTlsReadStream;
    type WriteStream = KTlsWriteStream;

    async fn split(mut self) -> Result<(Self::ReadStream, Self::WriteStream), Errno> {
        let connection = self.connection.take().ok_or(Errno::PIPE)?;
        Ok((
            KTlsReadStream {
                connection: connection.clone(),
            },
            KTlsWriteStream {
                connection: Some(connection),
            },
        ))
    }
}

impl AsyncStreamRead for KTlsReadStream {
    async fn try_read(
        &mut self,
        buffer: &mut [u8],
        deadline: Option<Instant>,
    ) -> Result<usize, Errno> {
        self.connection.try_read(buffer, deadline).await
    }

    async fn read(&mut self, buffer: &mut [u8], deadline: Option<Instant>) -> Result<(), Errno> {
        self.connection.read(buffer, deadline).await
    }
}

impl AsyncStreamWrite for KTlsWriteStream {
    async fn write(&mut self, buffer: &[u8], deadline: Option<Instant>) -> Result<(), Errno> {
        self.connection
            .as_deref()
            .ok_or(Errno::PIPE)?
            .write(buffer, deadline)
            .await
    }

    async fn shutdown(&mut self) -> Result<(), Errno> {
        self.connection
            .as_deref()
            .ok_or(Errno::PIPE)?
            .shutdown()
            .await
    }

    async fn close(&mut self) -> Result<(), Errno> {
        close(&mut self.connection)
    }
}

fn close(connection: &mut Option<Rc<Connection>>) -> Result<(), Errno> {
    connection.take().ok_or(Errno::PIPE)?.abort();
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::IoSlice;
    use std::net::TcpListener;
    use std::os::fd::AsRawFd;
    use std::time::Duration;

    use openssl::ssl::{SslContext, SslMethod, SslVerifyMode, SslVersion};

    use super::*;
    use crate::ktlscontext::KTlsContext;
    use crate::operations::accept;
    use crate::socket_helpers::{create_client_socket, update_accept_socket};
    use crate::tlscontext::test::test_utils::new_self_signed_certificate;

    fn deadline() -> Option<Instant> {
        Some(Instant::now() + Duration::from_secs(10))
    }

    async fn pair(read_worker: bool, write_worker: bool, tls13: bool) -> (KTlsStream, KTlsStream) {
        let (cert, key) = new_self_signed_certificate(vec!["localhost".to_owned()]).unwrap();
        let mut client = SslContext::builder(SslMethod::tls_client()).unwrap();
        client.cert_store_mut().add_cert(cert.clone()).unwrap();
        client.set_verify(SslVerifyMode::PEER);
        let mut server = SslContext::builder(SslMethod::tls_server()).unwrap();
        server.set_certificate(&cert).unwrap();
        server.set_private_key(&key).unwrap();
        for context in [&mut client, &mut server] {
            let version = if tls13 {
                context.set_ciphersuites("TLS_AES_128_GCM_SHA256").unwrap();
                SslVersion::TLS1_3
            } else {
                context.set_cipher_list("ECDHE-RSA-AES128-SHA256").unwrap();
                SslVersion::TLS1_2
            };
            context.set_min_proto_version(Some(version)).unwrap();
            context.set_max_proto_version(Some(version)).unwrap();
        }
        let configure = |context| {
            KTlsContext::from_openssl(context)
                .with_async_read(read_worker)
                .with_async_write(write_worker)
        };
        let client = configure(client.build());
        let server = configure(server.build());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let listener: OwnedFd = listener.into();
        let (client, server) = futures::join!(
            async {
                let socket = create_client_socket(&addr).await.unwrap();
                client.client(socket, deadline()).await.unwrap()
            },
            async {
                let socket = accept(&listener).await.unwrap();
                update_accept_socket(&socket).unwrap();
                server.server(socket, deadline()).await.unwrap()
            },
        );
        for stream in [&client, &server] {
            let fd = &stream.connection().unwrap().fd;
            let offload = stream.ktls_offload();
            assert_eq!(offload.tx, kernel_enabled(fd, libc::TLS_TX));
            assert_eq!(offload.rx, kernel_enabled(fd, libc::TLS_RX));
            if tls13 && std::env::var_os("KIMOJIO_REQUIRE_KTLS").is_some() {
                assert!(offload.tx && offload.rx, "expected TX and RX: {offload:?}");
            }
            if !tls13 {
                assert_eq!(
                    offload,
                    KTlsOffload::default(),
                    "CBC must stay in userspace"
                );
            }
        }
        (client, server)
    }

    #[deny(clippy::undocumented_unsafe_blocks)]
    fn kernel_enabled(fd: &OwnedFd, direction: libc::c_int) -> bool {
        let mut protocol_and_cipher = [0u8; 4];
        let mut len = protocol_and_cipher.len() as libc::socklen_t;
        // Request only the tls_crypto_info header, never any key material.
        // SAFETY: fd stays open for this call. The output is writable for
        // exactly the input length, and len is a writable socklen_t.
        unsafe {
            libc::getsockopt(
                fd.as_raw_fd(),
                libc::SOL_TLS,
                direction,
                protocol_and_cipher.as_mut_ptr().cast(),
                &mut len,
            ) == 0
        }
    }

    async fn duplex(read_worker: bool, write_worker: bool, tls13: bool) {
        let (client, server) = pair(read_worker, write_worker, tls13).await;
        let (mut client_read, mut client_write) = client.split().await.unwrap();
        let (mut server_read, mut server_write) = server.split().await.unwrap();
        let send: Vec<_> = (0..256 * 1024).map(|i| (i % 251) as u8).collect();
        let reply: Vec<_> = send.iter().map(|byte| !byte).collect();
        let mut got_send = vec![0; send.len()];
        let mut got_reply = vec![0; reply.len()];

        futures::join!(
            async {
                client_write
                    .writev(
                        &mut [IoSlice::new(&send[..12]), IoSlice::new(&send[12..])],
                        deadline(),
                    )
                    .await
                    .unwrap();
                client_write.shutdown().await.unwrap();
                assert_eq!(client_write.write(b"x", deadline()).await, Err(Errno::PIPE));
            },
            async {
                server_write.write(&reply, deadline()).await.unwrap();
                server_write.shutdown().await.unwrap();
            },
            async {
                client_read.read(&mut got_reply, deadline()).await.unwrap();
                assert_eq!(client_read.try_read(&mut [0], deadline()).await, Ok(0));
            },
            async {
                server_read.read(&mut got_send, deadline()).await.unwrap();
                assert_eq!(server_read.try_read(&mut [0], deadline()).await, Ok(0));
            },
        );
        assert_eq!(send, got_send);
        assert_eq!(reply, got_reply);
    }

    #[crate::test]
    async fn ktls_native() {
        duplex(false, false, true).await;
    }

    #[crate::test]
    async fn ktls_async_read() {
        duplex(true, false, true).await;
    }

    #[crate::test]
    async fn ktls_async_write() {
        duplex(false, true, true).await;
    }

    #[crate::test]
    async fn ktls_async_both() {
        duplex(true, true, true).await;
    }

    #[crate::test]
    async fn ktls_unsupported_cipher_fallback() {
        duplex(true, true, false).await;
    }

    #[crate::test]
    async fn ktls_cancel_worker_read_aborts_connection() {
        let (client, _server) = pair(true, true, true).await;
        if !client.ktls_offload().rx {
            return;
        }
        let (mut reader, mut writer) = client.split().await.unwrap();
        {
            let mut buffer = [0];
            let mut read = std::pin::pin!(reader.try_read(&mut buffer, deadline()));
            assert!(futures::poll!(&mut read).is_pending());
        }
        assert_eq!(writer.write(b"x", deadline()).await, Err(Errno::PIPE));
    }

    #[crate::test]
    async fn ktls_worker_read_deadline() {
        let (mut client, _server) = pair(true, false, true).await;
        let deadline = Instant::now() + Duration::from_millis(100);
        assert!(matches!(
            client.try_read(&mut [0], Some(deadline)).await,
            Err(Errno::TIME | Errno::TIMEDOUT)
        ));
        assert_eq!(client.try_read(&mut [0], None).await, Err(Errno::PIPE));
    }
}
