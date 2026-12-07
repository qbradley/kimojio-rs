// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
//! OpenSSL contexts for completion-driven TLS over TCP with optional kTLS.

use std::time::Instant;

pub use kimojio_tls::KTlsReadBufferSize;
use kimojio_tls::TlsServer;
use openssl::ssl::{Ssl, SslContext};
use rustix::net::{AddressFamily, ipproto, sockopt};

use crate::ktlsstream::KTlsStream;
use crate::tlscontext::{as_io_error, as_openssl_error};
use crate::{Errno, OwnedFd};

/// Creates TLS connections that ask Linux to encrypt and decrypt records.
///
/// If OpenSSL cannot offload a direction with the negotiated parameters, that
/// direction continues to use OpenSSL's userspace record layer.
///
/// All socket reads and writes complete through io_uring. By default both
/// directions set `IOSQE_ASYNC` so encryption and decryption can run on
/// io_uring kernel workers; callers can configure either direction
/// independently.
pub struct KTlsContext {
    ssl: SslContext,
    async_read: bool,
    async_write: bool,
    read_buffer_size: KTlsReadBufferSize,
}

impl KTlsContext {
    /// Uses an OpenSSL context for negotiation, credentials, and peer verification.
    pub fn from_openssl(ssl: SslContext) -> Self {
        Self {
            ssl,
            async_read: true,
            async_write: true,
            read_buffer_size: KTlsReadBufferSize::default(),
        }
    }

    /// Starts receives on io_uring kernel workers, including during the handshake.
    ///
    /// The default is `true`. Setting `false` leaves scheduling to io_uring.
    pub fn with_async_read(mut self, enabled: bool) -> Self {
        self.async_read = enabled;
        self
    }

    /// Sets the maximum bytes requested per offloaded receive. The default is
    /// 64 KiB. Larger buffers can reduce worker dispatches on bulk reads.
    ///
    /// Reads do not wait for the buffer to fill. Worker dispatch is controlled
    /// separately by [`Self::with_async_read`].
    pub fn with_read_buffer_size(mut self, size: KTlsReadBufferSize) -> Self {
        self.read_buffer_size = size;
        self
    }

    /// Starts sends on io_uring kernel workers, including during the handshake.
    ///
    /// The default is `true`. Setting `false` leaves scheduling to io_uring.
    pub fn with_async_write(mut self, enabled: bool) -> Self {
        self.async_write = enabled;
        self
    }

    /// Performs a TLS client handshake on a connected TCP socket.
    ///
    /// Clears `O_NONBLOCK` on the socket. Do not set it through another descriptor.
    pub async fn client(
        &self,
        socket: OwnedFd,
        deadline: Option<Instant>,
    ) -> Result<KTlsStream, Errno> {
        self.connect(socket, false, deadline).await
    }

    /// Performs a TLS server handshake on an accepted TCP socket.
    ///
    /// Clears `O_NONBLOCK` on the socket. Do not set it through another descriptor.
    pub async fn server(
        &self,
        socket: OwnedFd,
        deadline: Option<Instant>,
    ) -> Result<KTlsStream, Errno> {
        self.connect(socket, true, deadline).await
    }

    async fn connect(
        &self,
        socket: OwnedFd,
        server: bool,
        deadline: Option<Instant>,
    ) -> Result<KTlsStream, Errno> {
        if !matches!(
            sockopt::socket_domain(&socket)?,
            AddressFamily::INET | AddressFamily::INET6
        ) || sockopt::socket_protocol(&socket)? != Some(ipproto::TCP)
        {
            return Err(Errno::NOTSUP);
        }
        let ssl = Ssl::new(&self.ssl).map_err(as_openssl_error)?;
        let tls = TlsServer::from_completion_socket_with_read_buffer_size(
            ssl,
            socket,
            server,
            self.read_buffer_size,
        )
        .map_err(as_io_error)?;
        KTlsStream::handshake(tls, server, deadline, self.async_read, self.async_write).await
    }
}
