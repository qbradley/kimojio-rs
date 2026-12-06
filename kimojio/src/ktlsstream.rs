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
    socket: RefCell<Option<Socket>>,
    read_io: AsyncLock<ktls_io::RequestSlot>,
    write_io: AsyncLock<ktls_io::RequestSlot>,
    write_shutdown: Cell<bool>,
}

struct Socket {
    tls: TlsServerShared,
    worker_fd: Option<Rc<OwnedFd>>,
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
                response => {
                    let fd = tls.socket_bio_fd().ok_or(Errno::BADF)?;
                    wait_socket_ready(fd, matches!(response, Response::WantWrite), deadline)
                        .await?;
                }
            }
        }
        let ssl = tls.get_ssl();
        let tls_info = KTlsInfo {
            version: ssl.version_str().to_owned(),
            cipher: ssl.current_cipher().map(|cipher| cipher.name().to_owned()),
            alpn: ssl.selected_alpn_protocol().map(<[u8]>::to_vec),
        };
        let (tls, _) = tls.split();
        Ok(Self {
            tls_info,
            connection: Some(Rc::new(Connection {
                socket: RefCell::new(Some(Socket {
                    tls,
                    worker_fd: None,
                })),
                read_io: AsyncLock::new(ktls_io::RequestSlot::default()),
                write_io: AsyncLock::new(ktls_io::RequestSlot::default()),
                write_shutdown: Cell::new(false),
            })),
        })
    }

    /// Reports which TLS record directions are offloaded to Linux.
    ///
    /// These flags do not report connection liveness or distinguish software
    /// kTLS from NIC offload. After `close`, both flags are false.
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
        let (tx, rx) = self
            .socket
            .borrow()
            .as_ref()
            .map_or((false, false), |socket| socket.tls.ktls_offload());
        KTlsOffload { tx, rx }
    }

    fn abort(&self) {
        if let Some(socket) = self.socket.borrow().as_ref() {
            socket.tls.abort_socket();
        }
    }

    fn worker_fd(&self) -> Result<Rc<OwnedFd>, Errno> {
        let mut socket = self.socket.borrow_mut();
        let socket = socket.as_mut().ok_or(Errno::PIPE)?;
        if let Some(fd) = &socket.worker_fd {
            return Ok(fd.clone());
        }
        let fd = Rc::new(try_clone_owned_fd(
            socket.tls.socket_bio_fd().ok_or(Errno::BADF)?,
        )?);
        socket.worker_fd = Some(fd.clone());
        Ok(fd)
    }

    async fn wait(&self, direction: Direction, deadline: Option<Instant>) -> Result<(), Errno> {
        // Keep the socket live across the wait without borrowing the SSL cell.
        let worker = self
            .socket
            .borrow()
            .as_ref()
            .ok_or(Errno::PIPE)?
            .tls
            .clone();
        let (write_worker, read_worker) = worker.worker_directions();
        match direction {
            Direction::Read if read_worker => {
                let mut io = self.read_io.lock_with_deadline(deadline).await?;
                let Some((read, claim)) = worker.take_worker_read() else {
                    // The other half serviced the same BIO request.
                    return Ok(());
                };
                let result = io.read(self.worker_fd()?, read, deadline).await;
                if matches!(result, Err(Errno::TIME | Errno::TIMEDOUT | Errno::CANCELED)) {
                    return result.map(|_| ());
                }
                claim.complete(result);
                Ok(())
            }
            Direction::Write if write_worker => {
                let mut io = self.write_io.lock_with_deadline(deadline).await?;
                let Some((write, claim)) = worker.take_worker_write() else {
                    return Ok(());
                };
                let (write, result) = io.write(self.worker_fd()?, write, deadline).await?;
                if matches!(result, Err(Errno::TIME | Errno::TIMEDOUT | Errno::CANCELED)) {
                    return result.map(|_| ());
                }
                claim.complete((write, result));
                Ok(())
            }
            direction => {
                let fd = worker.socket_bio_fd().ok_or(Errno::BADF)?;
                wait_socket_ready(fd, matches!(direction, Direction::Write), deadline).await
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
            let response = step(&mut self.socket.borrow_mut().as_mut().ok_or(Errno::PIPE)?.tls);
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
            Some(Abort::PendingWrite) => {
                if let Some(socket) = self.connection.socket.borrow().as_ref() {
                    socket.tls.abort_socket_write();
                }
            }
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
    let connection = connection.take().ok_or(Errno::PIPE)?;
    let socket = connection.socket.borrow_mut().take();
    if let Some(socket) = socket {
        socket.tls.abort_socket();
    }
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
    use rustix_uring::opcode;

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum CipherMode {
        AesGcm,
        AesGcmPadded,
        Cbc,
    }

    fn enable_record_padding(context: &mut openssl::ssl::SslContextBuilder) {
        unsafe extern "C" {
            fn SSL_CTX_set_record_padding_callback(
                ctx: *mut libc::c_void,
                callback: extern "C" fn(
                    *mut libc::c_void,
                    libc::c_int,
                    usize,
                    *mut libc::c_void,
                ) -> usize,
            );
        }
        extern "C" fn pad(
            _: *mut libc::c_void,
            _: libc::c_int,
            _: usize,
            _: *mut libc::c_void,
        ) -> usize {
            3
        }

        // SAFETY: context is an exclusively borrowed live SSL_CTX. This call
        // stores a function pointer with the OpenSSL padding callback ABI.
        unsafe { SSL_CTX_set_record_padding_callback(context.as_ptr().cast(), pad) };
    }

    fn deadline() -> Option<Instant> {
        Some(Instant::now() + Duration::from_secs(10))
    }

    fn is_opcode(entry: &str, opcode: impl std::fmt::Debug) -> bool {
        entry.contains(&format!("op_code: {opcode:?},"))
    }

    async fn pair(
        read_worker: bool,
        write_worker: bool,
        mode: CipherMode,
    ) -> (KTlsStream, KTlsStream) {
        let (cert, key) = new_self_signed_certificate(vec!["localhost".to_owned()]).unwrap();
        let mut client = SslContext::builder(SslMethod::tls_client()).unwrap();
        client.cert_store_mut().add_cert(cert.clone()).unwrap();
        client.set_verify(SslVerifyMode::PEER);
        let mut server = SslContext::builder(SslMethod::tls_server()).unwrap();
        server.set_certificate(&cert).unwrap();
        server.set_private_key(&key).unwrap();
        for context in [&mut client, &mut server] {
            let version = if mode != CipherMode::Cbc {
                if mode == CipherMode::AesGcmPadded {
                    enable_record_padding(context);
                }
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
            let (version, cipher) = if mode == CipherMode::Cbc {
                ("TLSv1.2", "ECDHE-RSA-AES128-SHA256")
            } else {
                ("TLSv1.3", "TLS_AES_128_GCM_SHA256")
            };
            let info = stream.tls_info().unwrap();
            assert_eq!(info.version, version);
            assert_eq!(info.cipher.as_deref(), Some(cipher));
            let socket = stream.connection().unwrap().socket.borrow();
            let socket = socket.as_ref().unwrap();
            assert!(
                socket.worker_fd.is_none(),
                "handshake must not duplicate the socket"
            );
            let fd = socket.tls.socket_bio_fd().unwrap();
            let offload = stream.ktls_offload();
            assert_eq!(offload.tx, kernel_enabled(fd, libc::TLS_TX));
            assert_eq!(offload.rx, kernel_enabled(fd, libc::TLS_RX));
            if mode != CipherMode::Cbc && std::env::var_os("KIMOJIO_REQUIRE_KTLS").is_some() {
                assert!(offload.rx, "expected RX offload: {offload:?}");
                if mode == CipherMode::AesGcm {
                    assert!(offload.tx, "expected TX offload: {offload:?}");
                }
            }
            if mode == CipherMode::AesGcmPadded {
                assert!(!offload.tx, "record padding must stay in userspace");
            }
            if mode == CipherMode::Cbc {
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

    async fn duplex(read_worker: bool, write_worker: bool, mode: CipherMode) {
        let (client, server) = pair(read_worker, write_worker, mode).await;
        let offloads = [client.ktls_offload(), server.ktls_offload()];
        ktls_io::SUBMISSIONS.replace(Some(Vec::new()));
        ktls_io::MESSAGE_ALLOCATIONS.set(0);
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
        let submissions = ktls_io::SUBMISSIONS.take().unwrap();
        let mut read_count = 0;
        let mut write_count = 0;
        let mut app_write_count = 0;
        for entry in submissions {
            if is_opcode(&entry, opcode::PollAdd::CODE) {
                continue;
            }
            // rustix-uring exposes these fields through Entry's Debug output.
            assert!(entry.contains("ASYNC"), "expected IOSQE_ASYNC: {entry}");
            if is_opcode(&entry, opcode::RecvMsg::CODE) {
                read_count += 1;
            } else if is_opcode(&entry, opcode::Send::CODE) {
                app_write_count += 1;
                write_count += 1;
            } else if is_opcode(&entry, opcode::SendMsg::CODE) {
                write_count += 1;
            } else {
                panic!("unexpected worker SQE: {entry}");
            }
        }
        assert_eq!(
            read_count > 0,
            read_worker && offloads.iter().any(|offload| offload.rx)
        );
        let expected_write = write_worker && offloads.iter().any(|offload| offload.tx);
        assert_eq!(write_count > 0, expected_write);
        assert_eq!(app_write_count > 0, expected_write);
        assert_eq!(
            ktls_io::MESSAGE_ALLOCATIONS.get(),
            offloads
                .iter()
                .map(|offload| {
                    usize::from(read_worker && offload.rx) + usize::from(write_worker && offload.tx)
                })
                .sum::<usize>(),
            "each active worker direction should allocate one message",
        );
    }

    #[crate::test]
    async fn ktls_native() {
        duplex(false, false, CipherMode::AesGcm).await;
    }

    #[crate::test]
    async fn ktls_async_read() {
        duplex(true, false, CipherMode::AesGcm).await;
    }

    #[crate::test]
    async fn ktls_async_write() {
        duplex(false, true, CipherMode::AesGcm).await;
    }

    #[crate::test]
    async fn ktls_async_both() {
        duplex(true, true, CipherMode::AesGcm).await;
    }

    #[crate::test]
    async fn ktls_unsupported_cipher_fallback() {
        duplex(true, true, CipherMode::Cbc).await;
    }

    #[crate::test]
    async fn ktls_padded_socket_dispatches_only_rx() {
        duplex(true, true, CipherMode::AesGcmPadded).await;
    }

    #[crate::test]
    async fn ktls_cancel_worker_read_aborts_connection() {
        let (client, mut server) = pair(true, true, CipherMode::AesGcm).await;
        if !client.ktls_offload().rx {
            return;
        }
        let (mut reader, mut writer) = client.split().await.unwrap();
        ktls_io::SUBMISSIONS.replace(Some(Vec::new()));
        {
            let mut buffer = [0];
            let mut read = std::pin::pin!(reader.try_read(&mut buffer, deadline()));
            assert!(futures::poll!(&mut read).is_pending());
        }
        assert!(
            ktls_io::SUBMISSIONS
                .take()
                .unwrap()
                .iter()
                .any(|entry| is_opcode(entry, opcode::RecvMsg::CODE))
        );
        assert_eq!(writer.write(b"x", deadline()).await, Err(Errno::PIPE));
        assert_peer_terminated(&mut server).await;
    }

    async fn assert_peer_terminated(peer: &mut KTlsStream) {
        let limit = deadline();
        let mut data = [0; 16 * 1024];
        loop {
            match peer.try_read(&mut data, limit).await {
                Ok(0) | Err(Errno::PROTO | Errno::PIPE | Errno::CONNRESET) => break,
                Ok(_) => continue,
                result => panic!("peer did not terminate: {result:?}"),
            }
        }
    }

    #[crate::test]
    async fn ktls_cancel_worker_write_under_backpressure_aborts_connection() {
        let (mut client, mut server) = pair(true, true, CipherMode::AesGcm).await;
        if !client.ktls_offload().tx {
            return;
        }
        for (stream, send) in [(&client, true), (&server, false)] {
            let socket = stream.connection().unwrap().socket.borrow();
            let fd = socket.as_ref().unwrap().tls.socket_bio_fd().unwrap();
            if send {
                rustix::net::sockopt::set_socket_send_buffer_size(fd, 4096).unwrap();
            } else {
                rustix::net::sockopt::set_socket_recv_buffer_size(fd, 4096).unwrap();
            }
        }
        ktls_io::SUBMISSIONS.replace(Some(Vec::new()));
        {
            let bytes = vec![b'x'; 2 * 1024 * 1024];
            let limit = deadline();
            let mut write = std::pin::pin!(client.write(&bytes, limit));
            loop {
                assert!(futures::poll!(&mut write).is_pending());
                if ktls_io::SUBMISSIONS.with_borrow(|entries| {
                    entries
                        .as_ref()
                        .unwrap()
                        .iter()
                        .any(|entry| is_opcode(entry, opcode::PollAdd::CODE))
                }) {
                    break;
                }
                assert!(
                    Instant::now() < limit.unwrap(),
                    "write never waited for readiness"
                );
                crate::operations::nop().await.unwrap();
            }
        }
        assert!(
            ktls_io::SUBMISSIONS
                .take()
                .unwrap()
                .iter()
                .any(|entry| is_opcode(entry, opcode::Send::CODE))
        );
        assert_eq!(client.write(b"x", deadline()).await, Err(Errno::PIPE));
        assert_peer_terminated(&mut server).await;
    }

    #[crate::test]
    async fn ktls_close_releases_transport_with_split_reader_alive() {
        let (mut client, mut server) = pair(false, true, CipherMode::AesGcm).await;
        client.write(b"x", deadline()).await.unwrap();
        server.read(&mut [0], deadline()).await.unwrap();
        let (worker_fd, fd_path, fd_target) = {
            let socket = client.connection().unwrap().socket.borrow();
            let socket = socket.as_ref().unwrap();
            let fd = &socket.worker_fd;
            assert_eq!(fd.is_some(), client.ktls_offload().tx);
            let native_fd = socket.tls.socket_bio_fd().unwrap().as_raw_fd();
            let path = format!("/proc/self/fd/{native_fd}");
            let target = std::fs::read_link(&path).unwrap();
            (fd.as_ref().map(Rc::downgrade), path, target)
        };
        let (mut reader, mut writer) = client.split().await.unwrap();
        writer.close().await.unwrap();
        assert!(reader.connection.socket.borrow().is_none());
        assert!(worker_fd.and_then(|fd| fd.upgrade()).is_none());
        assert_ne!(std::fs::read_link(fd_path).ok(), Some(fd_target));
        assert_eq!(
            reader.try_read(&mut [0], deadline()).await,
            Err(Errno::PIPE)
        );
        assert_peer_terminated(&mut server).await;
    }

    #[crate::test]
    async fn ktls_shutdown_fails_if_peer_resets_after_sending_close_notify() {
        for workers in [false, true] {
            let (mut client, mut server) = pair(workers, workers, CipherMode::AesGcm).await;
            server.shutdown().await.unwrap();
            assert_eq!(client.try_read(&mut [0], deadline()).await, Ok(0));
            {
                let socket = server.connection().unwrap().socket.borrow();
                let fd = socket.as_ref().unwrap().tls.socket_bio_fd().unwrap();
                rustix::net::sockopt::set_socket_linger(fd, Some(Duration::ZERO)).unwrap();
            }
            drop(server);
            let client_tls = client
                .connection()
                .unwrap()
                .socket
                .borrow()
                .as_ref()
                .unwrap()
                .tls
                .clone();
            wait_socket_ready(client_tls.socket_bio_fd().unwrap(), false, deadline())
                .await
                .unwrap();
            assert!(client.shutdown().await.is_err());
        }
    }

    #[crate::test]
    async fn ktls_worker_read_deadline() {
        let (mut client, _server) = pair(true, false, CipherMode::AesGcm).await;
        let deadline = Instant::now() + Duration::from_millis(100);
        assert!(matches!(
            client.try_read(&mut [0], Some(deadline)).await,
            Err(Errno::TIME | Errno::TIMEDOUT)
        ));
        assert_eq!(client.try_read(&mut [0], None).await, Err(Errno::PIPE));
    }

    #[crate::test]
    async fn ktls_worker_lock_contention_respects_deadline() {
        let (client, _server) = pair(true, true, CipherMode::AesGcm).await;
        let connection = client.connection().unwrap();
        let offload = client.ktls_offload();
        {
            let mut socket = connection.socket.borrow_mut();
            let tls = &mut socket.as_mut().unwrap().tls;
            // Refresh the BIO's handshake state without consuming a record.
            assert!(matches!(tls.read(&mut []), Response::Success(0)));
            assert_eq!(tls.worker_directions(), (offload.tx, offload.rx));
        }
        for (offloaded, direction, lock) in [
            (offload.rx, Direction::Read, &connection.read_io),
            (offload.tx, Direction::Write, &connection.write_io),
        ] {
            if offloaded {
                let _guard = lock.try_lock().unwrap();
                let now = crate::clock_now();
                let result = crate::operations::timeout_at(
                    now + Duration::from_secs(2),
                    connection.wait(direction, Some(now + Duration::from_millis(20))),
                )
                .await;
                assert_eq!(result, Ok(Err(Errno::TIMEDOUT)));
            }
        }
    }
}
