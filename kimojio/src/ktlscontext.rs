// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
//! OpenSSL contexts for asynchronous kernel TLS over TCP.

use std::time::Instant;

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
/// By default, the calling runtime thread runs offloaded record I/O in the kernel.
/// The worker settings can free that thread to run other tasks, but dispatch
/// adds overhead and can increase total CPU use.
pub struct KTlsContext {
    ssl: SslContext,
    async_read: bool,
    async_write: bool,
}

impl KTlsContext {
    /// Uses an OpenSSL context for negotiation, credentials, and peer verification.
    pub fn from_openssl(ssl: SslContext) -> Self {
        Self {
            ssl,
            async_read: false,
            async_write: false,
        }
    }

    /// Sends offloaded receives to io_uring kernel workers.
    ///
    /// This setting uses `IOSQE_ASYNC` only when Linux handles receive offload.
    /// The default is `false`.
    pub fn with_async_read(mut self, enabled: bool) -> Self {
        self.async_read = enabled;
        self
    }

    /// Sends offloaded application writes to io_uring kernel workers.
    ///
    /// This setting uses `IOSQE_ASYNC` only when Linux handles send offload.
    /// The default is `false`.
    pub fn with_async_write(mut self, enabled: bool) -> Self {
        self.async_write = enabled;
        self
    }

    /// Performs a TLS client handshake on a connected TCP socket.
    ///
    /// Do not clear `O_NONBLOCK` through another descriptor for this socket.
    pub async fn client(
        &self,
        socket: OwnedFd,
        deadline: Option<Instant>,
    ) -> Result<KTlsStream, Errno> {
        self.connect(socket, false, deadline).await
    }

    /// Performs a TLS server handshake on an accepted TCP socket.
    ///
    /// Do not clear `O_NONBLOCK` through another descriptor for this socket.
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
        let tls =
            TlsServer::from_worker_socket(ssl, socket, server, self.async_read, self.async_write)
                .map_err(as_io_error)?;
        KTlsStream::handshake(tls, server, deadline).await
    }
}
