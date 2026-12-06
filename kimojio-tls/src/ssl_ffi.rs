// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! OpenSSL operations shared by native, worker, and buffered TLS transports.

#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

use super::{Response, TlsServerInner, Transport, c_int_len, ffi, ssl_io_response_from_error};
#[cfg(not(target_os = "linux"))]
use super::{TlsServerError, get_ssl_error};
#[cfg(not(target_os = "linux"))]
use foreign_types_shared::ForeignType;
use foreign_types_shared::ForeignTypeRef;
#[cfg(not(target_os = "linux"))]
use openssl::ssl::Ssl;
use openssl::ssl::SslRef;
#[cfg(not(target_os = "linux"))]
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::raw::c_int;
#[cfg(not(target_os = "linux"))]
use std::ptr::NonNull;
use std::ptr::null_mut;

unsafe extern "C" {
    fn SSL_set_options(ssl: *mut ffi::SSL, options: u64) -> u64;
}

pub(super) fn configure_socket(ssl: &mut SslRef) {
    const SSL_OP_ENABLE_KTLS: u64 = 1 << 3;
    // SAFETY: ssl is live and exclusively borrowed. OpenSSL 3 defines this bit.
    unsafe { SSL_set_options(ssl.as_ptr(), SSL_OP_ENABLE_KTLS) };
    // Handle control records before asking the runtime to wait for readability.
    // SAFETY: ssl is live and SSL_CTRL_MODE takes a bit mask and no pointer.
    unsafe {
        ffi::SSL_ctrl(
            ssl.as_ptr(),
            ffi::SSL_CTRL_MODE,
            ffi::SSL_MODE_AUTO_RETRY,
            null_mut(),
        )
    };
}

#[cfg(not(target_os = "linux"))]
pub(super) struct NativeSocket {
    // The SSL owns the socket BIO and must drop before the descriptor.
    ssl: Ssl,
    fd: OwnedFd,
}

#[cfg(not(target_os = "linux"))]
impl NativeSocket {
    pub(super) fn new(ssl: Ssl, fd: OwnedFd) -> Result<Self, TlsServerError> {
        // SAFETY: fd is open; BIO_NOCLOSE (0) leaves ownership with fd.
        let bio = unsafe { ffi::BIO_new_socket(fd.as_raw_fd(), 0) };
        let bio = NonNull::new(bio).ok_or_else(|| TlsServerError::TlsError(get_ssl_error()))?;
        // SAFETY: ssl is live and takes ownership of the one BIO reference.
        // The API accepts the same newly allocated BIO for read and write.
        unsafe { ffi::SSL_set_bio(ssl.as_ptr(), bio.as_ptr(), bio.as_ptr()) };
        Ok(Self { ssl, fd })
    }

    pub(super) fn ssl(&self) -> &SslRef {
        &self.ssl
    }

    pub(super) fn fd(&self) -> &OwnedFd {
        &self.fd
    }

    pub(super) fn offload(&self) -> (bool, bool) {
        // BIO_get_ktls_send/recv are macros over these BIO_ctrl commands.
        const GET_KTLS_SEND: c_int = 73;
        const GET_KTLS_RECV: c_int = 76;
        let ssl = self.ssl.as_ptr();
        // SAFETY: ssl is live and owns its write BIO.
        let write_bio = unsafe { ffi::SSL_get_wbio(ssl) };
        // SAFETY: ssl is live and owns its read BIO.
        let read_bio = unsafe { ffi::SSL_get_rbio(ssl) };
        // SAFETY: a nonnull write BIO stays live through the call; this query takes no pointer.
        let tx = !write_bio.is_null()
            && unsafe { ffi::BIO_ctrl(write_bio, GET_KTLS_SEND, 0, null_mut()) > 0 };
        // SAFETY: a nonnull read BIO stays live through the call; this query takes no pointer.
        let rx = !read_bio.is_null()
            && unsafe { ffi::BIO_ctrl(read_bio, GET_KTLS_RECV, 0, null_mut()) > 0 };
        (tx, rx)
    }
}

fn clear_errors() {
    // SAFETY: OpenSSL clears only the calling thread's error queue.
    unsafe { ffi::ERR_clear_error() };
    // Not all syscall failures set errno.
    errno::set_errno(errno::Errno(0));
}

/// # Safety
///
/// `result` must come from the immediately preceding I/O call on this SSL,
/// on the same thread, without any intervening OpenSSL call.
unsafe fn last_error(ssl: &SslRef, result: c_int) -> (c_int, c_int) {
    let os_error = errno::errno().0;
    // SAFETY: the SSL borrow keeps the object live. The caller guarantees
    // that the result and thread-local error queue belong to this operation.
    let ssl_error = unsafe { ffi::SSL_get_error(ssl.as_ptr(), result) };
    (ssl_error, os_error)
}

impl TlsServerInner {
    pub(super) fn ssl_handshake(&self) -> Result<(), (c_int, c_int)> {
        let ssl = self.get_ssl();
        clear_errors();
        // SAFETY: this live SSL owns its BIOs, and TlsServerInner drives it on one thread.
        let result = unsafe { ffi::SSL_do_handshake(ssl.as_ptr()) };
        if result == 1 {
            Ok(())
        } else {
            // SAFETY: result is from the handshake immediately above on this SSL and thread.
            Err(unsafe { last_error(ssl, result) })
        }
    }

    // True means both sides sent close_notify; false means only this side sent it.
    pub(super) fn ssl_shutdown(&self) -> Result<bool, (c_int, c_int)> {
        let ssl = self.get_ssl();
        clear_errors();
        // SAFETY: this live SSL owns its BIOs, and TlsServerInner drives it on one thread.
        let result = unsafe { ffi::SSL_shutdown(ssl.as_ptr()) };
        match result {
            ..0 => {
                // SAFETY: result is from the shutdown immediately above on this SSL and thread.
                Err(unsafe { last_error(ssl, result) })
            }
            0 => Ok(false),
            _ => Ok(true),
        }
    }

    pub(super) fn ssl_read(&self, buffer: &mut [u8]) -> Response {
        let length = match c_int_len(buffer.len()) {
            Ok(length) => length,
            Err(error) => return Response::Fail(error),
        };
        let ssl = self.get_ssl();
        clear_errors();
        // SAFETY: this SSL is live and driven on one thread. The slice holds
        // length writable bytes and neither BIO retains the read buffer.
        let result = unsafe { ffi::SSL_read(ssl.as_ptr(), buffer.as_mut_ptr().cast(), length) };
        // SAFETY: result is from the read immediately above on this SSL and thread.
        let (error, os_error) = unsafe { last_error(ssl, result) };
        ssl_io_response_from_error(result, error, os_error)
    }

    pub(super) fn ssl_write_buffered(&self, buffer: &[u8]) -> Response {
        let Transport::Buffered { ssl, .. } = &self.transport else {
            unreachable!("buffered writes require a memory BIO");
        };
        // SAFETY: the paired memory BIO copies the input and does not retain
        // caller storage. The TLS handle drives this SSL on one thread.
        unsafe { write(ssl, buffer) }
    }
}

/// # Safety
///
/// The caller must drive `ssl` on one thread. If the record layer retains the
/// write buffer across a retry, its allocation must survive until the write
/// completes or `ssl` is freed. On retry it must contain the same plaintext.
pub(super) unsafe fn write(ssl: &SslRef, buffer: &[u8]) -> Response {
    let length = match c_int_len(buffer.len()) {
        Ok(length) => length,
        Err(error) => return Response::Fail(error),
    };
    clear_errors();
    // SAFETY: buffer contains length initialized bytes. The caller guarantees
    // one-threaded use of this SSL and the buffer lifetime across retries.
    let result = unsafe { ffi::SSL_write(ssl.as_ptr(), buffer.as_ptr().cast(), length) };
    // SAFETY: result is from the write immediately above on this SSL and thread.
    let (error, os_error) = unsafe { last_error(ssl, result) };
    ssl_io_response_from_error(result, error, os_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix_uring::Errno;

    #[test]
    fn ssl_syscall_without_errno_does_not_report_a_stale_error() {
        errno::set_errno(errno::Errno(Errno::CONNRESET.raw_os_error()));
        clear_errors();
        assert!(matches!(
            ssl_io_response_from_error(-1, ffi::SSL_ERROR_SYSCALL, errno::errno().0),
            Response::Fail(crate::TlsServerError::TlsError(stack)) if stack.errors().is_empty()
        ));
    }
}
