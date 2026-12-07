// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
//! TLS streams driven by socket I/O completions, with optional kernel offload.
//!
//! The handshake and the established stream use the same BIO request driver.
//! Each direction keeps one request in flight. OpenSSL resumes after the
//! driver returns the completion to the BIO.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Instant;

use kimojio_tls::{Response, TlsServer, TlsServerShared};

use crate::operations::timeout_from_deadline;
use crate::tlscontext::as_io_error;
use crate::{
    AsyncLock, AsyncStreamRead, AsyncStreamWrite, Errno, OwnedFd, SplittableStream, ktls_io,
    try_clone_owned_fd,
};

/// A TLS stream over TCP with optional kernel record encryption and decryption.
///
/// Dropping a pending I/O future aborts the connection, including both split
/// halves. An operation can consume or transmit bytes before Linux cancels it.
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
    io_fd: Rc<OwnedFd>,
}

#[derive(Clone, Copy)]
enum Direction {
    Read,
    Write,
}

impl KTlsStream {
    pub(crate) async fn handshake(
        tls: TlsServer,
        server: bool,
        deadline: Option<Instant>,
        async_read: bool,
        async_write: bool,
    ) -> Result<Self, Errno> {
        let io_fd = Rc::new(try_clone_owned_fd(tls.socket_bio_fd().ok_or(Errno::BADF)?)?);
        let (tls, _) = tls.split();
        let connection = Connection {
            socket: RefCell::new(Some(Socket { tls, io_fd })),
            read_io: AsyncLock::new(ktls_io::RequestSlot::new(async_read)),
            write_io: AsyncLock::new(ktls_io::RequestSlot::new(async_write)),
            write_shutdown: Cell::new(false),
        };
        connection
            .drive(deadline, |tls| {
                let response = if server {
                    tls.server_side_handshake()
                } else {
                    tls.client_side_handshake()
                };
                match response {
                    Response::Eof => {
                        Response::Fail(kimojio_tls::TlsServerError::Errno(Errno::PROTO))
                    }
                    response => response,
                }
            })
            .await?;
        let tls_info = {
            let socket = connection.socket.borrow();
            let tls = &socket.as_ref().unwrap().tls;
            let (version, cipher) = tls.negotiated_version_and_cipher();
            KTlsInfo {
                version: version.to_owned(),
                cipher: cipher.map(str::to_owned),
                alpn: tls.selected_alpn_protocol(),
            }
        };
        Ok(Self {
            tls_info,
            connection: Some(Rc::new(connection)),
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

    async fn complete_io(
        &self,
        direction: Direction,
        deadline: Option<Instant>,
    ) -> Result<(), Errno> {
        let (tls, fd) = {
            let socket = self.socket.borrow();
            let socket = socket.as_ref().ok_or(Errno::PIPE)?;
            (socket.tls.clone(), socket.io_fd.clone())
        };
        match direction {
            Direction::Read => {
                let mut io = self.read_io.lock_with_deadline(deadline).await?;
                let Some((read, claim)) = tls.take_worker_read() else {
                    // The other half serviced the same BIO request.
                    return Ok(());
                };
                let record = io.read(fd, read, deadline).await?;
                claim.complete(record);
            }
            Direction::Write => {
                let mut io = self.write_io.lock_with_deadline(deadline).await?;
                let Some((write, claim)) = tls.take_worker_write() else {
                    return Ok(());
                };
                let (write, len) = io.write(fd, write, deadline).await?;
                claim.complete((write, len));
            }
        }
        Ok(())
    }

    async fn drive(
        &self,
        deadline: Option<Instant>,
        mut step: impl FnMut(&mut TlsServerShared) -> Response,
    ) -> Result<usize, Errno> {
        let abort = scopeguard::guard((), |()| self.abort());
        let amount = loop {
            timeout_from_deadline(deadline)?;
            let response = step(&mut self.socket.borrow_mut().as_mut().ok_or(Errno::PIPE)?.tls);
            match response {
                Response::Success(n) => break n,
                Response::Eof => break 0,
                Response::Fail(error) => return Err(as_io_error(error)),
                Response::WantRead => self.complete_io(Direction::Read, deadline).await?,
                Response::WantWrite => self.complete_io(Direction::Write, deadline).await?,
            }
        };
        scopeguard::ScopeGuard::into_inner(abort);
        Ok(amount)
    }

    async fn try_read(&self, buffer: &mut [u8], deadline: Option<Instant>) -> Result<usize, Errno> {
        self.drive(deadline, |tls| tls.read(buffer)).await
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

    async fn try_direct_write(
        &self,
        buffer: &[u8],
        deadline: Option<Instant>,
    ) -> Result<Option<usize>, Errno> {
        let abort = scopeguard::guard((), |()| self.abort());
        timeout_from_deadline(deadline)?;
        let (tls, fd) = {
            let socket = self.socket.borrow();
            let socket = socket.as_ref().ok_or(Errno::PIPE)?;
            (socket.tls.clone(), socket.io_fd.clone())
        };
        if !tls.ktls_offload().0 {
            scopeguard::ScopeGuard::into_inner(abort);
            return Ok(None);
        }
        let mut io = self.write_io.lock_with_deadline(deadline).await?;
        let Some((write, claim)) = tls.try_take_direct_write(buffer) else {
            scopeguard::ScopeGuard::into_inner(abort);
            return Ok(None);
        };
        let (write, len) = io.write(fd, write, deadline).await?;
        if len == 0 || len > write.bytes().len() || self.socket.borrow().is_none() {
            return Err(Errno::PIPE);
        }
        claim.complete(write);
        scopeguard::ScopeGuard::into_inner(abort);
        Ok(Some(len))
    }

    async fn write(&self, mut buffer: &[u8], deadline: Option<Instant>) -> Result<(), Errno> {
        if self.write_shutdown.get() {
            return Err(Errno::PIPE);
        }
        while !buffer.is_empty() {
            let n = if let Some(n) = self.try_direct_write(buffer, deadline).await? {
                n
            } else {
                self.drive(deadline, |tls| tls.write(buffer)).await?
            };
            if n == 0 {
                self.abort();
                return Err(Errno::PIPE);
            }
            buffer = &buffer[n..];
        }
        Ok(())
    }

    async fn shutdown(&self) -> Result<(), Errno> {
        if !self.write_shutdown.get() {
            self.drive(None, TlsServerShared::shutdown_write).await?;
            self.write_shutdown.set(true);
        }
        Ok(())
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
    use std::io::{IoSlice, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::os::fd::AsRawFd;
    use std::time::Duration;

    use foreign_types_shared::ForeignTypeRef;
    use openssl::ssl::{Ssl, SslContext, SslMethod, SslStream, SslVerifyMode, SslVersion};

    use super::*;
    use crate::ktlscontext::{KTlsContext, KTlsReadBufferSize};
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

    async fn pair(mode: CipherMode) -> (KTlsStream, KTlsStream) {
        pair_with_dispatch(mode, None).await
    }

    async fn pair_with_dispatch(
        mode: CipherMode,
        dispatch: Option<(bool, bool)>,
    ) -> (KTlsStream, KTlsStream) {
        pair_with_options(mode, dispatch, None).await
    }

    async fn pair_with_options(
        mode: CipherMode,
        dispatch: Option<(bool, bool)>,
        read_buffer_sizes: Option<(KTlsReadBufferSize, KTlsReadBufferSize)>,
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
        let context = |ssl| {
            let context = KTlsContext::from_openssl(ssl);
            match dispatch {
                Some((rx, tx)) => context.with_async_read(rx).with_async_write(tx),
                None => context,
            }
        };
        let mut client = context(client.build());
        let mut server = context(server.build());
        if let Some((client_size, server_size)) = read_buffer_sizes {
            client = client.with_read_buffer_size(client_size);
            server = server.with_read_buffer_size(server_size);
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let listener: OwnedFd = listener.into();
        ktls_io::SUBMISSIONS.replace(Some(Vec::new()));
        let (client, server) = futures::join!(
            async {
                let socket = create_client_socket(&addr).await.unwrap();
                let flags = rustix::fs::fcntl_getfl(&socket).unwrap();
                rustix::fs::fcntl_setfl(&socket, flags | rustix::fs::OFlags::NONBLOCK).unwrap();
                client.client(socket, deadline()).await.unwrap()
            },
            async {
                let socket = accept(&listener).await.unwrap();
                update_accept_socket(&socket).unwrap();
                server.server(socket, deadline()).await.unwrap()
            },
        );
        let submissions = take_io_submissions();
        assert_dispatch(&submissions, dispatch.unwrap_or((true, true)));
        assert!(
            submissions
                .iter()
                .any(|entry| is_opcode(entry, opcode::Recv::CODE))
        );
        assert!(
            submissions
                .iter()
                .any(|entry| is_opcode(entry, opcode::Send::CODE))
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
            let fd = socket.tls.socket_bio_fd().unwrap();
            assert!(
                !rustix::fs::fcntl_getfl(fd)
                    .unwrap()
                    .contains(rustix::fs::OFlags::NONBLOCK)
            );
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

    #[crate::test]
    async fn ktls_receive_buffer_sizes() {
        async fn transfer(sender: &mut KTlsStream, receiver: &mut KTlsStream, kib: usize) {
            let payload: Vec<u8> = (0..256 * 1024).map(|i| (i % 251) as u8).collect();
            let mut output = vec![0; payload.len()];
            let offloaded = receiver.ktls_offload().rx;
            ktls_io::RECVMSG_LENGTHS.replace(Some(Vec::new()));
            futures::try_join!(
                sender.write(&payload, deadline()),
                receiver.read(&mut output, deadline()),
            )
            .unwrap();
            let lengths = ktls_io::RECVMSG_LENGTHS.take().unwrap();
            assert_eq!(output, payload);
            if offloaded {
                assert!(!lengths.is_empty());
                assert!(lengths.iter().all(|len| *len == kib * 1024), "{lengths:?}");
            } else {
                assert!(lengths.is_empty());
            }
        }

        let (mut client, mut server) = pair(CipherMode::AesGcm).await;
        transfer(&mut client, &mut server, 64).await;
        let (mut client, mut server) = pair_with_options(
            CipherMode::AesGcm,
            None,
            Some((KTlsReadBufferSize::KiB128, KTlsReadBufferSize::KiB256)),
        )
        .await;
        transfer(&mut server, &mut client, 128).await;
        transfer(&mut client, &mut server, 256).await;
    }

    fn take_io_submissions() -> Vec<String> {
        let submissions = ktls_io::SUBMISSIONS.take().unwrap();
        assert!(
            !submissions
                .iter()
                .any(|entry| is_opcode(entry, opcode::PollAdd::CODE))
        );
        submissions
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

    async fn duplex(mode: CipherMode) {
        ktls_io::MESSAGE_ALLOCATIONS.set(0);
        let (client, server) = pair(mode).await;
        let offloads = [client.ktls_offload(), server.ktls_offload()];
        ktls_io::SUBMISSIONS.replace(Some(Vec::new()));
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
        let submissions = take_io_submissions();
        let mut wire_read = false;
        let mut record_read = false;
        let mut send = false;
        let mut typed_send = false;
        for entry in &submissions {
            // rustix-uring exposes these fields through Entry's Debug output.
            assert!(entry.contains("ASYNC"), "{entry}");
            if is_opcode(entry, opcode::Recv::CODE) {
                wire_read = true;
            } else if is_opcode(entry, opcode::RecvMsg::CODE) {
                record_read = true;
            } else if is_opcode(entry, opcode::Send::CODE) {
                send = true;
            } else if is_opcode(entry, opcode::SendMsg::CODE) {
                typed_send = true;
            } else {
                panic!("unexpected BIO SQE: {entry}");
            }
        }
        assert!(send);
        assert_eq!(wire_read, offloads.iter().any(|offload| !offload.rx));
        assert_eq!(record_read, offloads.iter().any(|offload| offload.rx));
        assert_eq!(typed_send, offloads.iter().any(|offload| offload.tx));
        assert_eq!(
            ktls_io::MESSAGE_ALLOCATIONS.get(),
            4,
            "each direction reuses one message from handshake through shutdown",
        );
    }

    #[crate::test]
    async fn ktls_duplex() {
        duplex(CipherMode::AesGcm).await;
    }

    #[crate::test]
    async fn ktls_unsupported_cipher_fallback() {
        duplex(CipherMode::Cbc).await;
    }

    #[crate::test]
    async fn ktls_padded_socket_dispatches_only_rx() {
        duplex(CipherMode::AesGcmPadded).await;
    }

    #[crate::test]
    async fn ktls_key_update_uses_completion_io() {
        unsafe extern "C" {
            fn SSL_key_update(ssl: *mut libc::c_void, update_type: libc::c_int) -> libc::c_int;
        }

        let (cert, key) = new_self_signed_certificate(vec!["localhost".to_owned()]).unwrap();
        let mut server = SslContext::builder(SslMethod::tls_server()).unwrap();
        server.set_certificate(&cert).unwrap();
        server.set_private_key(&key).unwrap();
        server
            .set_min_proto_version(Some(SslVersion::TLS1_3))
            .unwrap();
        server.set_ciphersuites("TLS_AES_128_GCM_SHA256").unwrap();
        server.set_num_tickets(0).unwrap();
        let ssl = Ssl::new(&server.build()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        peer.set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let server = std::thread::spawn(move || {
            let mut peer = SslStream::new(ssl, peer).unwrap();
            peer.accept().unwrap();
            let mut first = vec![0; 1024 * 1024];
            peer.read_exact(&mut first[..1])?;
            peer.write_all(&vec![0x31; 256 * 1024])?;
            // SAFETY: the SSL is live and confined to this thread.
            // 1 requests a KeyUpdate in both directions.
            assert_eq!(unsafe { SSL_key_update(peer.ssl().as_ptr().cast(), 1) }, 1);
            peer.write_all(b"new key").unwrap();
            peer.write_all(&vec![0x72; 256 * 1024])?;
            peer.read_exact(&mut first[1..])?;
            let mut reply = [0];
            peer.read_exact(&mut reply)?;
            let mut bulk = vec![0u8; 64 * 1024];
            peer.read_exact(&mut bulk)?;
            Ok::<_, std::io::Error>((first, reply, bulk))
        });

        let mut client = SslContext::builder(SslMethod::tls_client()).unwrap();
        client.cert_store_mut().add_cert(cert).unwrap();
        client.set_verify(SslVerifyMode::PEER);
        let client = KTlsContext::from_openssl(client.build())
            .with_read_buffer_size(KTlsReadBufferSize::KiB256)
            .client(socket.into(), deadline())
            .await
            .unwrap();
        let offload = client.ktls_offload();
        let require_offload = std::env::var_os("KIMOJIO_REQUIRE_KTLS").is_some();
        if require_offload {
            assert_eq!(offload, KTlsOffload { tx: true, rx: true });
        }
        {
            let socket = client.connection().unwrap().socket.borrow();
            let fd = socket.as_ref().unwrap().tls.socket_bio_fd().unwrap();
            rustix::net::sockopt::set_socket_send_buffer_size(fd, 32 * 1024).unwrap();
        }
        let (mut reader, mut writer) = client.split().await.unwrap();
        ktls_io::SUBMISSIONS.replace(Some(Vec::new()));
        let mut data = [0; 7];
        let first = vec![b'x'; 1024 * 1024];
        let bulk: Vec<u8> = (0..64 * 1024).map(|i| (i % 251) as u8).collect();
        let result = async {
            futures::try_join!(writer.write(&first, deadline()), async {
                let mut before = vec![0; 256 * 1024];
                let mut after = vec![0; 256 * 1024];
                reader.read(&mut before, deadline()).await?;
                reader.read(&mut data, deadline()).await?;
                reader.read(&mut after, deadline()).await?;
                assert!(before.iter().all(|byte| *byte == 0x31));
                assert!(after.iter().all(|byte| *byte == 0x72));
                Ok(())
            },)?;
            assert_eq!(&data, b"new key");
            writer.write(b"!", deadline()).await
        }
        .await;
        let submissions = take_io_submissions();
        if !require_offload && (offload.rx || offload.tx) && result == Err(Errno::PROTO) {
            // Older OpenSSL or Linux versions cannot replace an offloaded key.
            drop(writer);
            drop(reader);
            assert!(server.join().unwrap().is_err());
            return;
        }
        result.unwrap();
        assert_eq!(
            submissions
                .iter()
                .any(|entry| is_opcode(entry, opcode::SendMsg::CODE)),
            offload.tx
        );
        {
            let socket = reader.connection.socket.borrow();
            let fd = socket.as_ref().unwrap().tls.socket_bio_fd().unwrap();
            rustix::net::sockopt::set_socket_send_buffer_size(fd, 512 * 1024).unwrap();
        }
        ktls_io::SUBMISSIONS.replace(Some(Vec::new()));
        writer.write(&bulk, deadline()).await.unwrap();
        let bulk_submissions = take_io_submissions();
        if offload.tx {
            assert_eq!(
                bulk_submissions
                    .iter()
                    .filter(|entry| is_opcode(entry, opcode::Send::CODE))
                    .count(),
                1,
                "post-KeyUpdate bulk write should resume single direct SEND: {bulk_submissions:?}",
            );
        }
        let (got_first, reply, got_bulk) = server.join().unwrap().unwrap();
        assert_eq!(got_first, first);
        assert_eq!(reply, *b"!");
        assert_eq!(got_bulk, bulk);
    }

    #[crate::test]
    async fn ktls_handshake_read_respects_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_silent_peer, _) = listener.accept().unwrap();
        let context = SslContext::builder(SslMethod::tls_client())
            .unwrap()
            .build();
        let context = KTlsContext::from_openssl(context);
        ktls_io::SUBMISSIONS.replace(Some(Vec::new()));
        let deadline = crate::clock_now() + Duration::from_millis(100);
        assert!(matches!(
            context.client(socket.into(), Some(deadline)).await,
            Err(Errno::TIME)
        ));
        assert!(
            take_io_submissions()
                .iter()
                .any(|entry| is_opcode(entry, opcode::Recv::CODE))
        );
    }

    #[crate::test]
    async fn ktls_cancel_worker_read_aborts_connection() {
        let (client, mut server) = pair(CipherMode::AesGcm).await;
        let opcode = if client.ktls_offload().rx {
            opcode::RecvMsg::CODE
        } else {
            opcode::Recv::CODE
        };
        let (mut reader, mut writer) = client.split().await.unwrap();
        ktls_io::SUBMISSIONS.replace(Some(Vec::new()));
        {
            let mut buffer = [0];
            let mut read = std::pin::pin!(reader.try_read(&mut buffer, deadline()));
            assert!(futures::poll!(&mut read).is_pending());
        }
        assert!(
            take_io_submissions()
                .iter()
                .any(|entry| is_opcode(entry, opcode))
        );
        assert_eq!(writer.write(b"x", deadline()).await, Err(Errno::PIPE));
        assert_peer_terminated(&mut server).await;
    }

    #[crate::test]
    async fn ktls_cancel_before_claiming_a_bio_request_aborts_connection() {
        let (client, mut server) = pair(CipherMode::Cbc).await;
        let connection = client.connection.as_ref().unwrap().clone();
        let (mut reader, mut writer) = client.split().await.unwrap();
        let lock = connection.read_io.try_lock().unwrap();
        ktls_io::SUBMISSIONS.replace(Some(Vec::new()));
        {
            let mut buffer = [0];
            let mut read = std::pin::pin!(reader.try_read(&mut buffer, None));
            assert!(futures::poll!(&mut read).is_pending());
        }
        assert!(take_io_submissions().is_empty());
        drop(lock);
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
    async fn ktls_interrupted_worker_write_under_backpressure_aborts_connection() {
        let bytes = vec![b'x'; 2 * 1024 * 1024];
        for use_deadline in [false, true] {
            let (mut client, mut server) = pair(CipherMode::AesGcm).await;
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
            let grace = Duration::from_millis(100);
            if use_deadline {
                let limit = crate::clock_now() + grace;
                assert!(matches!(
                    client.write(&bytes, Some(limit)).await,
                    Err(Errno::TIME | Errno::TIMEDOUT)
                ));
            } else {
                let write = std::pin::pin!(client.write(&bytes, deadline()));
                let wait = std::pin::pin!(crate::operations::sleep(grace));
                assert!(matches!(
                    futures::future::select(write, wait).await,
                    futures::future::Either::Right(_)
                ));
            }
            assert!(
                take_io_submissions()
                    .iter()
                    .any(|entry| is_opcode(entry, opcode::Send::CODE))
            );
            assert_eq!(client.write(b"x", deadline()).await, Err(Errno::PIPE));
            assert_peer_terminated(&mut server).await;
        }
    }

    #[crate::test]
    async fn ktls_close_releases_transport_with_split_reader_alive() {
        let (mut client, mut server) = pair(CipherMode::AesGcm).await;
        client.write(b"x", deadline()).await.unwrap();
        server.read(&mut [0], deadline()).await.unwrap();
        let (io_fd, fd_path, fd_target) = {
            let socket = client.connection().unwrap().socket.borrow();
            let socket = socket.as_ref().unwrap();
            let native_fd = socket.tls.socket_bio_fd().unwrap().as_raw_fd();
            let path = format!("/proc/self/fd/{native_fd}");
            let target = std::fs::read_link(&path).unwrap();
            (Rc::downgrade(&socket.io_fd), path, target)
        };
        let (mut reader, mut writer) = client.split().await.unwrap();
        writer.close().await.unwrap();
        assert!(reader.connection.socket.borrow().is_none());
        assert!(io_fd.upgrade().is_none());
        assert_ne!(std::fs::read_link(fd_path).ok(), Some(fd_target));
        assert_eq!(
            reader.try_read(&mut [0], deadline()).await,
            Err(Errno::PIPE)
        );
        assert_peer_terminated(&mut server).await;
    }

    #[crate::test]
    async fn ktls_shutdown_fails_if_peer_resets_after_sending_close_notify() {
        let (mut client, mut server) = pair(CipherMode::AesGcm).await;
        server.shutdown().await.unwrap();
        assert_eq!(client.try_read(&mut [0], deadline()).await, Ok(0));
        {
            let socket = server.connection().unwrap().socket.borrow();
            let fd = socket.as_ref().unwrap().tls.socket_bio_fd().unwrap();
            rustix::net::sockopt::set_socket_linger(fd, Some(Duration::ZERO)).unwrap();
        }
        drop(server);
        assert!(client.shutdown().await.is_err());
    }

    #[crate::test]
    async fn ktls_worker_read_deadline() {
        let (mut client, _server) = pair(CipherMode::AesGcm).await;
        ktls_io::SUBMISSIONS.replace(Some(Vec::new()));
        let deadline = Instant::now() + Duration::from_millis(100);
        assert!(matches!(
            client.try_read(&mut [0], Some(deadline)).await,
            Err(Errno::TIME | Errno::TIMEDOUT)
        ));
        take_io_submissions();
        assert_eq!(client.try_read(&mut [0], None).await, Err(Errno::PIPE));
    }

    #[crate::test]
    async fn ktls_worker_lock_contention_respects_deadline() {
        let (client, _server) = pair(CipherMode::AesGcm).await;
        let connection = client.connection().unwrap();
        for (direction, lock) in [
            (Direction::Read, &connection.read_io),
            (Direction::Write, &connection.write_io),
        ] {
            let _guard = lock.try_lock().unwrap();
            let now = crate::clock_now();
            let result = crate::operations::timeout_at(
                now + Duration::from_secs(2),
                connection.complete_io(direction, Some(now + Duration::from_millis(20))),
            )
            .await;
            assert_eq!(result, Ok(Err(Errno::TIMEDOUT)));
        }
    }

    #[crate::test]
    async fn ktls_direct_write_submits_single_256k_send() {
        let (mut client, mut server) = pair(CipherMode::AesGcm).await;
        let offload = client.ktls_offload();
        if offload.tx {
            let socket = client.connection().unwrap().socket.borrow();
            let fd = socket.as_ref().unwrap().tls.socket_bio_fd().unwrap();
            rustix::net::sockopt::set_socket_send_buffer_size(fd, 512 * 1024).unwrap();
        }
        let payload: Vec<u8> = (0..256 * 1024).map(|i| (i % 251) as u8).collect();
        let mut received = vec![0u8; payload.len()];
        ktls_io::SUBMISSIONS.replace(Some(Vec::new()));
        futures::join!(
            async {
                client.write(&payload, deadline()).await.unwrap();
            },
            async {
                server.read(&mut received, deadline()).await.unwrap();
            },
        );
        assert_eq!(received, payload);
        let submissions = take_io_submissions();
        let send_count = submissions
            .iter()
            .filter(|entry| is_opcode(entry, opcode::Send::CODE))
            .count();
        if offload.tx {
            assert_eq!(
                send_count, 1,
                "256 KiB kTLS write should submit one SEND SQE, got {send_count}",
            );
        } else {
            assert!(send_count >= 16);
        }
    }

    #[crate::test]
    async fn ktls_expired_write_deadline_aborts_both_halves() {
        let (client, mut server) = pair(CipherMode::AesGcm).await;
        let (mut reader, mut writer) = client.split().await.unwrap();
        let expired = crate::clock_now() - Duration::from_secs(1);
        assert_eq!(
            writer.write(b"x", Some(expired)).await,
            Err(Errno::TIMEDOUT)
        );
        assert_eq!(
            reader.try_read(&mut [0], deadline()).await,
            Err(Errno::PIPE)
        );
        assert_peer_terminated(&mut server).await;
    }

    #[crate::test]
    async fn ktls_async_read_and_write_modes() {
        for dispatch in [(false, false), (true, false), (false, true), (true, true)] {
            let (mut client, mut server) =
                pair_with_dispatch(CipherMode::AesGcm, Some(dispatch)).await;
            ktls_io::SUBMISSIONS.replace(Some(Vec::new()));
            let payload: Vec<u8> = (0..64 * 1024).map(|i| (i % 251) as u8).collect();
            let mut got = vec![0u8; payload.len()];
            let mut reply = [0u8; 64];
            futures::join!(
                async {
                    client.write(&payload, deadline()).await.unwrap();
                    client.read(&mut reply, deadline()).await.unwrap();
                },
                async {
                    server.read(&mut got, deadline()).await.unwrap();
                    server.write(&got[..64], deadline()).await.unwrap();
                },
            );
            assert_eq!(got, payload);
            assert_eq!(&reply, &payload[..64]);
            assert_dispatch(&take_io_submissions(), dispatch);
        }
    }

    fn assert_dispatch(submissions: &[String], (rx, tx): (bool, bool)) {
        let mut saw_read = false;
        let mut saw_write = false;
        for entry in submissions {
            if is_opcode(entry, opcode::Recv::CODE) || is_opcode(entry, opcode::RecvMsg::CODE) {
                saw_read = true;
                assert_eq!(entry.contains("ASYNC"), rx, "{entry}");
            } else if is_opcode(entry, opcode::Send::CODE)
                || is_opcode(entry, opcode::SendMsg::CODE)
            {
                saw_write = true;
                assert_eq!(entry.contains("ASYNC"), tx, "{entry}");
            }
        }
        assert!(saw_read && saw_write);
    }
}
