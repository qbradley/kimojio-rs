// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! OpenSSL operations shared by socket and buffered TLS transports.

#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

use super::{Response, TlsServerInner, Transport, c_int_len, ffi, ssl_io_response_from_error};
use foreign_types_shared::ForeignTypeRef;
use openssl::ssl::SslRef;
use std::os::raw::c_int;
use std::ptr::null_mut;

unsafe extern "C" {
    fn SSL_set_options(ssl: *mut ffi::SSL, options: u64) -> u64;
    fn SSL_set_default_read_buffer_len(ssl: *mut ffi::SSL, len: usize);
    fn SSL_get_key_update_type(ssl: *const ffi::SSL) -> c_int;
}

const SSL_KEY_UPDATE_NONE: c_int = -1;

pub(super) fn configure_socket(ssl: &mut SslRef, read_buffer_len: usize) {
    const SSL_OP_ENABLE_KTLS: u64 = 1 << 3;
    // SAFETY: ssl is live and exclusively borrowed. OpenSSL 3 defines this bit.
    unsafe {
        SSL_set_options(ssl.as_ptr(), SSL_OP_ENABLE_KTLS);
        SSL_set_default_read_buffer_len(ssl.as_ptr(), read_buffer_len);
    }
    // Handle control records before yielding for more socket input.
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

    pub(super) fn can_direct_ktls_write(&self) -> bool {
        let ssl = self.get_ssl();
        ssl.is_init_finished()
            // SAFETY: this SSL is live and driven on one thread.
            && unsafe {
                (ffi::SSL_get_shutdown(ssl.as_ptr()) & ffi::SSL_SENT_SHUTDOWN) == 0
                    && SSL_get_key_update_type(ssl.as_ptr()) == SSL_KEY_UPDATE_NONE
            }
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
