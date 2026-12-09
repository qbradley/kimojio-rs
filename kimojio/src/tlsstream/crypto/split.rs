// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::{TlsCryptoPool, TlsStream, handle_tls_error, try_read, try_write};
use crate::tlsstream::writev_impl;
use crate::{
    AsyncLock, AsyncLockRef, AsyncStreamRead, AsyncStreamWrite, CompletionResources, Errno,
    OwnedFd, io_type::IOType, operations, ring_future::UsizeFuture, try_clone_owned_fd,
};
use kimojio_tls::Response;
use rustix::net::{RecvFlags, Shutdown, recv, shutdown};
use rustix_uring::{opcode, types};
use std::{cell::RefCell, io::IoSlice, os::fd::AsRawFd, rc::Rc, time::Instant};

struct Connection {
    stream: AsyncLock<Option<TlsStream>>,
    read_fd: RefCell<Option<Rc<OwnedFd>>>,
}

impl Connection {
    async fn lock(
        &self,
        deadline: Option<Instant>,
    ) -> Result<AsyncLockRef<'_, Option<TlsStream>>, Errno> {
        if let Some(guard) = self.stream.try_lock() {
            return Ok(guard);
        }
        let lock = self.stream.lock();
        let guard = if let Some(deadline) = deadline {
            operations::timeout_at(deadline, lock).await??
        } else {
            lock.await?
        };
        Ok(guard)
    }

    fn disconnect(&self) {
        if let Some(fd) = self.read_fd.take() {
            // Wake a reader parked in PollAdd, even if a worker still owns the socket.
            let _ = shutdown(&*fd, Shutdown::Both);
        }
    }
}

/// The read half of a TLS connection created by [`TlsCryptoPool::split`].
///
/// [`AsyncStreamRead`] runs on the Kimojio thread, regardless of the pool's
/// read policy. The reader can wait for socket input while a write is in progress.
pub struct TlsOffloadReadStream(Rc<Connection>);

/// The write half of a TLS connection created by [`TlsCryptoPool::split`].
///
/// Writes follow the pool's write policy. A borrowed write that reaches the
/// policy's size limit copies the plaintext before the pool chooses a thread.
/// With `Always`, every nonempty borrowed write copies the plaintext.
/// [`Self::write_owned`] avoids the copy.
///
/// [`AsyncStreamWrite::shutdown`] sends a TLS close notification without
/// waiting for the peer. The read half stays open.
/// [`AsyncStreamWrite::close`] closes both halves and wakes a pending reader.
pub struct TlsOffloadWriteStream {
    connection: Rc<Connection>,
    pool: Rc<TlsCryptoPool>,
    write_closed: bool,
}

impl TlsCryptoPool {
    /// Splits a connected TLS stream for use by separate read and write tasks.
    ///
    /// Reads run inline. Writes use this pool's write policy. A reader can
    /// wait for socket input while the writer owns the OpenSSL state.
    ///
    /// # Errors
    ///
    /// Returns [`Errno::PIPE`] if the stream no longer has a socket.
    /// Returns an operating system error if it cannot duplicate the socket descriptor.
    pub fn split(
        self: &Rc<Self>,
        stream: TlsStream,
    ) -> Result<(TlsOffloadReadStream, TlsOffloadWriteStream), Errno> {
        let read_fd = try_clone_owned_fd(stream.socket.as_ref().ok_or(Errno::PIPE)?)?;
        let connection = Rc::new(Connection {
            stream: AsyncLock::new(Some(stream)),
            read_fd: RefCell::new(Some(Rc::new(read_fd))),
        });
        Ok((
            TlsOffloadReadStream(connection.clone()),
            TlsOffloadWriteStream {
                connection,
                pool: self.clone(),
                write_closed: false,
            },
        ))
    }
}

impl TlsOffloadReadStream {
    async fn wait_readable(&self, deadline: Option<Instant>) -> Result<(), Errno> {
        let socket = self.0.read_fd.borrow().clone().ok_or(Errno::PIPE)?;
        let fd = socket.as_raw_fd();
        let entry = opcode::PollAdd::new(types::Fd(fd), libc::POLLIN as u32).build();
        UsizeFuture::with_polled(
            entry,
            fd,
            operations::timeout_from_deadline(deadline)?,
            IOType::Read,
            false,
            CompletionResources::Rc(socket),
        )
        .await?;
        Ok(())
    }
}

impl AsyncStreamRead for TlsOffloadReadStream {
    async fn try_read(
        &mut self,
        buffer: &mut [u8],
        deadline: Option<Instant>,
    ) -> Result<usize, Errno> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let mut readable = false;
        loop {
            {
                let mut guard = self.0.lock(deadline).await?;
                let stream = guard.as_mut().ok_or(Errno::PIPE)?;
                loop {
                    match stream.ssl.read(buffer) {
                        Response::Success(amount) => return Ok(amount),
                        Response::Eof => return Ok(0),
                        Response::Fail(error) => {
                            handle_tls_error(&stream.socket, "tls split read", error).await?;
                        }
                        Response::WantWrite => {
                            try_write(&mut stream.ssl, &stream.socket, deadline).await?;
                        }
                        Response::WantRead if !readable => break,
                        Response::WantRead => {
                            let mut lease = stream.ssl.write_lease().ok_or(Errno::IO)?;
                            let socket = stream.socket.as_ref().ok_or(Errno::PIPE)?;
                            match recv(socket, lease.as_mut(), RecvFlags::DONTWAIT) {
                                Ok((_, 0)) => return Err(Errno::PIPE),
                                Ok((_, amount)) => lease.commit(amount),
                                Err(Errno::AGAIN | Errno::INTR) => break,
                                Err(error) => return Err(error),
                            }
                            readable = false;
                        }
                    }
                }
            }
            // A write can consume input for TLS control messages while we wait.
            // Poll for readiness, then receive into the BIO only with exclusive SSL access.
            self.wait_readable(deadline).await?;
            readable = true;
        }
    }

    async fn read(
        &mut self,
        mut buffer: &mut [u8],
        deadline: Option<Instant>,
    ) -> Result<(), Errno> {
        while !buffer.is_empty() {
            let amount = self.try_read(buffer, deadline).await?;
            if amount == 0 {
                return Err(Errno::PIPE);
            }
            buffer = &mut buffer[amount..];
        }
        Ok(())
    }
}

impl TlsOffloadWriteStream {
    /// Writes all plaintext and returns the original buffer on success.
    ///
    /// The buffer must meet the requirements of [`TlsCryptoPool::write`].
    /// If a write fails or you cancel it after it takes the OpenSSL state,
    /// the operation closes both halves.
    pub async fn write_owned<B: AsRef<[u8]> + Send + 'static>(
        &mut self,
        buffer: B,
        deadline: Option<Instant>,
    ) -> Result<B, Errno> {
        self.with_stream(deadline, |stream| self.pool.write(stream, buffer, deadline))
            .await
    }

    async fn with_stream<T>(
        &self,
        deadline: Option<Instant>,
        operation: impl AsyncFnOnce(TlsStream) -> Result<(TlsStream, T), Errno>,
    ) -> Result<T, Errno> {
        if self.write_closed {
            return Err(Errno::PIPE);
        }
        let mut guard = self.connection.lock(deadline).await?;
        let stream = guard.take().ok_or(Errno::PIPE)?;
        let abort = scopeguard::guard(&*self.connection, Connection::disconnect);
        let (stream, result) = operation(stream).await?;
        scopeguard::ScopeGuard::into_inner(abort);
        *guard = Some(stream);
        Ok(result)
    }
}

impl AsyncStreamWrite for TlsOffloadWriteStream {
    async fn write(&mut self, buffer: &[u8], deadline: Option<Instant>) -> Result<(), Errno> {
        self.with_stream(deadline, async |mut stream| {
            if !buffer.is_empty() && self.pool.write_policy.allows(|| buffer.len()) {
                let (stream, _) = self.pool.write(stream, buffer.to_vec(), deadline).await?;
                Ok((stream, ()))
            } else {
                stream.write(buffer, deadline).await?;
                Ok((stream, ()))
            }
        })
        .await
    }

    async fn writev(
        &mut self,
        buffers: &mut [IoSlice<'_>],
        deadline: Option<Instant>,
    ) -> Result<(), Errno> {
        self.with_stream(deadline, async |mut stream| {
            let bytes = buffers.iter().try_fold(0usize, |total, slice| {
                total.checked_add(slice.len()).ok_or(Errno::OVERFLOW)
            })?;
            if bytes != 0 && self.pool.write_policy.allows(|| bytes) {
                let mut plaintext = Vec::new();
                plaintext
                    .try_reserve_exact(bytes)
                    .map_err(|_| Errno::NOMEM)?;
                for slice in buffers.iter() {
                    plaintext.extend_from_slice(slice);
                }
                let (stream, _) = self.pool.write(stream, plaintext, deadline).await?;
                Ok((stream, ()))
            } else {
                writev_impl(&mut stream.ssl, &stream.socket, buffers, deadline).await?;
                Ok((stream, ()))
            }
        })
        .await
    }

    async fn shutdown(&mut self) -> Result<(), Errno> {
        if self.write_closed {
            return Ok(());
        }
        self.with_stream(None, async |mut stream| {
            loop {
                match stream.ssl.send_close_notify() {
                    Response::Success(_) | Response::Eof => {
                        try_write(&mut stream.ssl, &stream.socket, None).await?;
                        return Ok((stream, ()));
                    }
                    Response::WantWrite => try_write(&mut stream.ssl, &stream.socket, None).await?,
                    Response::WantRead => try_read(&mut stream.ssl, &stream.socket, None).await?,
                    Response::Fail(error) => {
                        handle_tls_error(&stream.socket, "tls split shutdown", error).await?;
                    }
                }
            }
        })
        .await?;
        self.write_closed = true;
        Ok(())
    }

    async fn close(&mut self) -> Result<(), Errno> {
        let mut guard = self.connection.lock(None).await?;
        let stream = guard.take().ok_or(Errno::PIPE)?;
        self.connection.disconnect();
        drop(stream);
        Ok(())
    }
}
