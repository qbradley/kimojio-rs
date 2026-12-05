// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
use std::ffi::CStr;
use std::marker::PhantomData;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::raw::{c_char, c_int, c_ulong};
use std::ptr::{NonNull, null_mut};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use foreign_types_shared::{ForeignType, ForeignTypeRef};
use openssl::{
    error::ErrorStack,
    ssl::{Ssl, SslContextRef, SslRef},
    version as openssl_version,
};
use openssl_sys as ffi;
use rustix_uring::Errno;

#[cfg(target_os = "linux")]
mod worker_bio;
#[cfg(all(test, target_os = "linux"))]
mod worker_tests;

/// A TLS record type from OpenSSL or the kernel.
///
/// Unrecognized values are preserved so that OpenSSL can handle them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordType(u8);

impl RecordType {
    pub const ALERT: Self = Self(21);
    pub const HANDSHAKE: Self = Self(22);
    pub const APPLICATION_DATA: Self = Self(23);

    pub fn from_byte(byte: u8) -> Self {
        Self(byte)
    }

    pub fn as_byte(self) -> u8 {
        self.0
    }
}

/// How the kernel assigns the record type for a plaintext send.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestType {
    /// Send application data without ancillary data.
    ApplicationData,
    /// Set the record type with `TLS_SET_RECORD_TYPE`, even for application data.
    Explicit(RecordType),
}

/// An owned kTLS plaintext send requested by OpenSSL.
pub struct WorkerWrite {
    pub bytes: Vec<u8>,
    pub request_type: RequestType,
}

/// Plaintext and its record type, or the end of the socket receive stream.
pub enum ReceivedRecord {
    Eof,
    /// Contains the payload without a TLS record header. The payload can be empty.
    Record {
        bytes: Vec<u8>,
        record_type: RecordType,
    },
}

type FinishWorker<T> = fn(&TlsServerInner, Result<T, Errno>);

/// A claim on one worker request. Dropping it without a result aborts its socket.
#[must_use]
pub struct WorkerCompletion<'a, T> {
    owner: &'a TlsServerInner,
    finish: Option<FinishWorker<T>>,
}

impl<T> WorkerCompletion<'_, T> {
    /// Delivers the result to the BIO that issued the request.
    pub fn complete(mut self, result: Result<T, Errno>) {
        let finish = self.finish.take().expect("worker claim already completed");
        finish(self.owner, result);
    }
}

impl<T> Drop for WorkerCompletion<'_, T> {
    fn drop(&mut self) {
        if self.finish.is_some() {
            self.owner.abort_socket();
        }
    }
}

unsafe extern "C" {
    fn BIO_new_bio_pair(
        bio1: *mut *mut ffi::BIO,
        writebuf1: usize,
        bio2: *mut *mut ffi::BIO,
        writebuf2: usize,
    ) -> c_int;
    fn BIO_nwrite0(bio: *mut ffi::BIO, buf: *mut *mut c_char) -> c_int;
    fn BIO_nwrite(bio: *mut ffi::BIO, buf: *mut *mut c_char, num: c_int) -> c_int;
    fn BIO_nread0(bio: *mut ffi::BIO, buf: *mut *mut c_char) -> c_int;
    fn BIO_nread(bio: *mut ffi::BIO, buf: *mut *mut c_char, num: c_int) -> c_int;
}

const SSL_ERROR_WANT_ASYNC: c_int = 9;
const SSL_ERROR_WANT_ASYNC_JOB: c_int = 10;
const SSL_ERROR_WANT_CLIENT_HELLO_CB: c_int = 11;
const SSL_ERROR_WANT_RETRY_VERIFY: c_int = 12;

unsafe extern "C" {
    fn SSL_set_options(ssl: *mut ffi::SSL, options: u64) -> u64;
}

#[allow(non_camel_case_types)]
#[derive(Debug)]
pub enum OpensslErrorType {
    SSL_ERROR_NONE = 0,
    SSL_ERROR_SSL = 1,
    SSL_ERROR_WANT_READ = 2,
    SSL_ERROR_WANT_WRITE = 3,
    SSL_ERROR_WANT_X509_LOOKUP = 4,
    SSL_ERROR_SYSCALL = 5,
    SSL_ERROR_ZERO_RETURN = 6,
    SSL_ERROR_WANT_CONNECT = 7,
    SSL_ERROR_WANT_ACCEPT = 8,
    SSL_ERROR_WANT_ASYNC = 9,
    SSL_ERROR_WANT_ASYNC_JOB = 10,
    SSL_ERROR_WANT_CLIENT_HELLO_CB = 11,
    SSL_ERROR_WANT_RETRY_VERIFY = 12,

    InvalidErrorCode,
}

#[derive(Debug)]
pub enum TlsServerError {
    Errno(Errno),
    TlsError(ErrorStack),
}

impl std::error::Error for TlsServerError {}

impl std::fmt::Display for TlsServerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TlsServerError::Errno(errno) => std::fmt::Display::fmt(errno, f),
            TlsServerError::TlsError(error_stack) => {
                for error in error_stack.errors() {
                    let message = std::fmt::format(format_args!("TlsError {error}\n"));
                    f.write_str(&message)?;
                }
                Ok(())
            }
        }
    }
}

pub fn get_error_details(code: u64) -> (String, String, Option<String>) {
    let code = to_openssl_error_code(code);
    let lib = openssl_error_string(unsafe { ffi::ERR_lib_error_string(code) });
    let func = openssl_error_string(unsafe { ffi::ERR_func_error_string(code) });
    let reason = unsafe { ffi::ERR_reason_error_string(code) };
    let reason = if reason.is_null() {
        None
    } else {
        Some(openssl_error_string(reason))
    };

    (lib, func, reason)
}

#[allow(clippy::unnecessary_cast)]
fn to_openssl_error_code(code: u64) -> c_ulong {
    code as c_ulong
}

fn openssl_error_string(ptr: *const c_char) -> String {
    if ptr.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned()
    }
}

pub struct TlsServer {
    inner: Box<TlsServerInner>,
}

/// A split TLS handle. SSL inspection returns owned metadata so it cannot
/// overlap with I/O on the other handle.
///
/// ```compile_fail
/// fn ssl(handle: &kimojio_tls::TlsServerShared) -> &openssl::ssl::SslRef {
///     handle.get_ssl()
/// }
/// ```
pub struct TlsServerShared {
    inner: Rc<TlsServerInner>,
}

struct TlsServerInner {
    transport: Transport,
    state: Cell<TlsHandleState>,
}

struct SocketWrite {
    // OpenSSL's kTLS record layer may retain this allocation after WANT_WRITE.
    // SocketBio drops SSL before this buffer, including after an abort.
    buffer: Box<[u8]>,
    pending: usize,
}

enum Transport {
    Buffered { ssl: Ssl, bio: ApplicationBio },
    Socket(SocketBio),
}

struct SocketBio {
    // Drop SSL before the staging buffer it can still reference.
    mode: SocketMode,
    write: RefCell<Option<SocketWrite>>,
}

enum SocketMode {
    Native {
        ssl: Ssl,
        fd: OwnedFd,
        aborted: Cell<bool>,
    },
    #[cfg(target_os = "linux")]
    Worker(worker_bio::WorkerSsl),
}

struct SocketSigpipeGuard {
    old_mask: libc::sigset_t,
    consume: bool,
}

impl SocketSigpipeGuard {
    fn new() -> Result<Self, TlsServerError> {
        unsafe {
            let mut mask = std::mem::zeroed();
            let mut old_mask = std::mem::zeroed();
            libc::sigemptyset(&mut mask);
            libc::sigaddset(&mut mask, libc::SIGPIPE);
            let error = libc::pthread_sigmask(libc::SIG_BLOCK, &mask, &mut old_mask);
            if error != 0 {
                return Err(TlsServerError::Errno(Errno::from_raw_os_error(error)));
            }
            let mut pending = std::mem::zeroed();
            if libc::sigpending(&mut pending) != 0 {
                let error = Errno::from_io_error(&std::io::Error::last_os_error()).unwrap();
                libc::pthread_sigmask(libc::SIG_SETMASK, &old_mask, null_mut());
                return Err(TlsServerError::Errno(error));
            }
            Ok(Self {
                consume: libc::sigismember(&old_mask, libc::SIGPIPE) == 0
                    && libc::sigismember(&pending, libc::SIGPIPE) == 0,
                old_mask,
            })
        }
    }
}

impl Drop for SocketSigpipeGuard {
    fn drop(&mut self) {
        unsafe {
            if self.consume {
                let mut mask = std::mem::zeroed();
                libc::sigemptyset(&mut mask);
                libc::sigaddset(&mut mask, libc::SIGPIPE);
                let timeout = libc::timespec {
                    tv_sec: 0,
                    tv_nsec: 0,
                };
                while libc::sigtimedwait(&mask, null_mut(), &timeout) < 0
                    && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
                {
                }
            }
            libc::pthread_sigmask(libc::SIG_SETMASK, &self.old_mask, null_mut());
        }
    }
}

// SAFETY: TlsServerInner owns an SSL/BIO pair and is only Send through the
// unique TlsServer owner. Shared split handles use Rc<TlsServerInner> and remain
// !Send, so OpenSSL state cannot be accessed concurrently across threads.
unsafe impl Send for TlsServerInner {}

#[derive(Clone, Copy)]
enum TlsHandleState {
    HandshakeWantWrite,
    Handshake,
    Started,
}

pub enum Response {
    Success(usize),
    Fail(TlsServerError),
    Eof,
    WantRead,
    WantWrite,
}

fn get_ssl_error() -> ErrorStack {
    ErrorStack::get()
}

fn ssl_stack_error() -> Response {
    Response::Fail(TlsServerError::TlsError(get_ssl_error()))
}

fn ssl_error_response(error: c_int, os_error: c_int) -> Response {
    match error {
        ffi::SSL_ERROR_NONE => Response::Fail(TlsServerError::Errno(Errno::INVAL)),
        ffi::SSL_ERROR_SSL => Response::Fail(TlsServerError::TlsError(get_ssl_error())),
        ffi::SSL_ERROR_WANT_READ => Response::WantRead,
        ffi::SSL_ERROR_WANT_WRITE => Response::WantWrite,
        ffi::SSL_ERROR_WANT_X509_LOOKUP => Response::Fail(TlsServerError::Errno(Errno::PROTO)),
        ffi::SSL_ERROR_SYSCALL => {
            let stack = get_ssl_error();
            if stack.errors().is_empty() && os_error != 0 {
                Response::Fail(TlsServerError::Errno(Errno::from_raw_os_error(os_error)))
            } else {
                Response::Fail(TlsServerError::TlsError(stack))
            }
        }
        ffi::SSL_ERROR_ZERO_RETURN => Response::Eof,
        ffi::SSL_ERROR_WANT_CONNECT
        | ffi::SSL_ERROR_WANT_ACCEPT
        | SSL_ERROR_WANT_ASYNC
        | SSL_ERROR_WANT_ASYNC_JOB
        | SSL_ERROR_WANT_CLIENT_HELLO_CB
        | SSL_ERROR_WANT_RETRY_VERIFY => Response::Fail(TlsServerError::Errno(Errno::PROTO)),
        _ => Response::Fail(TlsServerError::Errno(Errno::INVAL)),
    }
}

fn ssl_io_response(result: c_int, ssl_error: c_int, os_error: c_int) -> Response {
    if result > 0 {
        Response::Success(result as usize)
    } else {
        ssl_error_response(ssl_error, os_error)
    }
}

fn c_int_len(len: usize) -> Result<c_int, TlsServerError> {
    c_int::try_from(len).map_err(|_| TlsServerError::Errno(Errno::INVAL))
}

struct ApplicationBio {
    bio: NonNull<ffi::BIO>,
    in_write_callback: Cell<bool>,
    in_read_callback: Cell<bool>,
}

impl ApplicationBio {
    fn new(bio: NonNull<ffi::BIO>) -> Self {
        Self {
            bio,
            in_write_callback: Cell::new(false),
            in_read_callback: Cell::new(false),
        }
    }

    fn available_write_len(&self) -> Option<usize> {
        self.with_write_buffer(|buffer| (0, buffer.len()))
    }

    fn write_lease(&self) -> Option<ApplicationBioWriteLease<'_>> {
        let guard = self.enter_callback(ApplicationBioDirection::Write);
        let mut buf = null_mut();
        let size = unsafe { BIO_nwrite0(self.bio.as_ptr(), &mut buf) };
        if size <= 0 {
            return None;
        }

        let buffer = NonNull::new(buf.cast())?;
        Some(ApplicationBioWriteLease {
            bio: self.bio,
            buffer,
            len: size as usize,
            _guard: guard,
            _not_send: PhantomData,
        })
    }

    fn with_write_buffer<R>(&self, f: impl FnOnce(&mut [u8]) -> (usize, R)) -> Option<R> {
        let _guard = self.enter_callback(ApplicationBioDirection::Write);
        let mut buf = null_mut();
        let size = unsafe { BIO_nwrite0(self.bio.as_ptr(), &mut buf) };
        if size <= 0 {
            return None;
        }

        let buffer = unsafe { std::slice::from_raw_parts_mut(buf.cast(), size as usize) };
        let (amount, result) = f(buffer);
        let amount = c_int_len(amount).expect("BIO write length exceeds c_int");
        let mut buf = null_mut();
        let written = unsafe { BIO_nwrite(self.bio.as_ptr(), &mut buf, amount) };
        assert_eq!(written, amount);
        Some(result)
    }

    fn read_lease(&self) -> Option<ApplicationBioReadLease<'_>> {
        let guard = self.enter_callback(ApplicationBioDirection::Read);
        let mut buf = null_mut();
        let size = unsafe { BIO_nread0(self.bio.as_ptr(), &mut buf) };
        if size <= 0 {
            return None;
        }

        let buffer = NonNull::new(buf.cast())?;
        Some(ApplicationBioReadLease {
            bio: self.bio,
            buffer,
            len: size as usize,
            _guard: guard,
            _not_send: PhantomData,
        })
    }

    fn enter_callback(
        &self,
        direction: ApplicationBioDirection,
    ) -> ApplicationBioCallbackGuard<'_> {
        match direction {
            ApplicationBioDirection::Read => assert!(
                !self.in_read_callback.replace(true),
                "reentrant OpenSSL BIO read-buffer access"
            ),
            ApplicationBioDirection::Write => {
                assert!(
                    !self.in_write_callback.replace(true),
                    "reentrant OpenSSL BIO write-buffer access"
                );
            }
        }
        ApplicationBioCallbackGuard {
            bio: self,
            direction,
        }
    }
}

impl Drop for ApplicationBio {
    fn drop(&mut self) {
        unsafe { ffi::BIO_free_all(self.bio.as_ptr()) };
    }
}

#[derive(Clone, Copy)]
enum ApplicationBioDirection {
    Read,
    Write,
}

struct ApplicationBioCallbackGuard<'a> {
    bio: &'a ApplicationBio,
    direction: ApplicationBioDirection,
}

impl Drop for ApplicationBioCallbackGuard<'_> {
    fn drop(&mut self) {
        match self.direction {
            ApplicationBioDirection::Read => self.bio.in_read_callback.set(false),
            ApplicationBioDirection::Write => {
                self.bio.in_write_callback.set(false);
            }
        }
    }
}

pub struct ApplicationBioWriteLease<'a> {
    bio: NonNull<ffi::BIO>,
    buffer: NonNull<u8>,
    len: usize,
    _guard: ApplicationBioCallbackGuard<'a>,
    _not_send: PhantomData<Rc<()>>,
}

impl AsMut<[u8]> for ApplicationBioWriteLease<'_> {
    fn as_mut(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.buffer.as_ptr(), self.len) }
    }
}

impl ApplicationBioWriteLease<'_> {
    pub fn commit(self, amount: usize) {
        let amount = c_int_len(amount).expect("BIO write length exceeds c_int");
        let mut buf = null_mut();
        let written = unsafe { BIO_nwrite(self.bio.as_ptr(), &mut buf, amount) };
        assert_eq!(written, amount);
    }
}

pub struct ApplicationBioReadLease<'a> {
    bio: NonNull<ffi::BIO>,
    buffer: NonNull<u8>,
    len: usize,
    _guard: ApplicationBioCallbackGuard<'a>,
    _not_send: PhantomData<Rc<()>>,
}

impl AsRef<[u8]> for ApplicationBioReadLease<'_> {
    fn as_ref(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.buffer.as_ptr(), self.len) }
    }
}

impl ApplicationBioReadLease<'_> {
    pub fn consume(self, amount: usize) {
        let amount = c_int_len(amount).expect("BIO read length exceeds c_int");
        let mut buf = null_mut();
        let read = unsafe { BIO_nread(self.bio.as_ptr(), &mut buf, amount) };
        assert_eq!(read, amount);
    }
}

impl Drop for TlsServerInner {
    fn drop(&mut self) {}
}

/// Gets the minimum TLS protocol version from an OpenSSL context.
pub fn get_min_proto_version(ctx: &SslContextRef) -> i32 {
    unsafe { ffi::SSL_CTX_get_min_proto_version(ctx.as_ptr()) }
}

impl TlsServer {
    /// Gets the SSL object before splitting the connection.
    pub fn get_ssl(&self) -> &SslRef {
        self.inner.get_ssl()
    }

    /// Creates a TLS handle from an owned OpenSSL `Ssl`.
    pub fn from_ssl(
        mut ssl: Ssl,
        bufsize: usize,
        is_server: bool,
    ) -> Result<TlsServer, TlsServerError> {
        let mut ssl_bio = null_mut();
        let mut server_io = null_mut();
        let result = unsafe { BIO_new_bio_pair(&mut ssl_bio, bufsize, &mut server_io, bufsize) };
        if result != 1 {
            return match ssl_stack_error() {
                Response::Fail(error) => Err(error),
                _ => unreachable!(),
            };
        }
        let Some(ssl_bio) = NonNull::new(ssl_bio) else {
            return Err(TlsServerError::Errno(Errno::INVAL));
        };
        let Some(server_io) = NonNull::new(server_io) else {
            unsafe { ffi::BIO_free_all(ssl_bio.as_ptr()) };
            return Err(TlsServerError::Errno(Errno::INVAL));
        };

        if is_server {
            ssl.set_accept_state();
        } else {
            ssl.set_connect_state();
        }

        unsafe { ffi::SSL_set_bio(ssl.as_ptr(), ssl_bio.as_ptr(), ssl_bio.as_ptr()) };

        Ok(TlsServer {
            inner: Box::new(TlsServerInner {
                transport: Transport::Buffered {
                    ssl,
                    bio: ApplicationBio::new(server_io),
                },
                state: Cell::new(TlsHandleState::HandshakeWantWrite),
            }),
        })
    }

    /// Creates a nonblocking TLS connection using OpenSSL's native socket BIO.
    ///
    /// The handle owns the socket. OpenSSL 3 enables kTLS when the kernel,
    /// OpenSSL build, and negotiated cipher support it; otherwise OpenSSL
    /// encrypts and decrypts in userspace. The context is not modified.
    pub fn from_socket(
        ssl: Ssl,
        socket: OwnedFd,
        is_server: bool,
    ) -> Result<TlsServer, TlsServerError> {
        Self::from_worker_socket(ssl, socket, is_server, false, false)
    }

    /// Creates a native socket TLS connection with optional worker kTLS I/O.
    ///
    /// After the handshake, opted-in, actively offloaded directions expose
    /// owned requests through `take_worker_read` and `take_worker_write`.
    /// Handshakes and unsupported directions still use the native socket BIO.
    pub fn from_worker_socket(
        mut ssl: Ssl,
        socket: OwnedFd,
        is_server: bool,
        read_worker: bool,
        write_worker: bool,
    ) -> Result<TlsServer, TlsServerError> {
        let flags = rustix::fs::fcntl_getfl(&socket).map_err(TlsServerError::Errno)?;
        rustix::fs::fcntl_setfl(&socket, flags | rustix::fs::OFlags::NONBLOCK)
            .map_err(TlsServerError::Errno)?;

        if is_server {
            ssl.set_accept_state();
        } else {
            ssl.set_connect_state();
        }
        const SSL_OP_ENABLE_KTLS: u64 = 1 << 3;
        // SAFETY: ssl is live and exclusively owned, and the option is defined by OpenSSL 3.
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

        #[cfg(target_os = "linux")]
        let mode = match worker_bio::WorkerDirections::from_flags(read_worker, write_worker) {
            Some(directions) => {
                SocketMode::Worker(worker_bio::WorkerSsl::new(ssl, socket, directions)?)
            }
            None => native_socket_mode(ssl, socket)?,
        };
        #[cfg(not(target_os = "linux"))]
        let mode = {
            let _ = (read_worker, write_worker);
            native_socket_mode(ssl, socket)?
        };
        Ok(TlsServer {
            inner: Box::new(TlsServerInner {
                transport: Transport::Socket(SocketBio {
                    mode,
                    write: RefCell::new(None),
                }),
                state: Cell::new(TlsHandleState::Handshake),
            }),
        })
    }

    pub fn split(self) -> (TlsServerShared, TlsServerShared) {
        let TlsServer { inner } = self;
        let inner = Rc::new(*inner);
        (
            TlsServerShared {
                inner: inner.clone(),
            },
            TlsServerShared { inner },
        )
    }
}

fn native_socket_mode(ssl: Ssl, fd: OwnedFd) -> Result<SocketMode, TlsServerError> {
    // SAFETY: fd is open and outlives SSL's BIO. BIO_NOCLOSE leaves ownership with fd.
    let bio = unsafe { ffi::BIO_new_socket(fd.as_raw_fd(), 0) };
    let bio = NonNull::new(bio).ok_or_else(|| TlsServerError::TlsError(get_ssl_error()))?;
    // SAFETY: ssl is live and takes ownership of this newly allocated BIO.
    // SSL_set_bio accepts the same BIO reference for read and write.
    unsafe { ffi::SSL_set_bio(ssl.as_ptr(), bio.as_ptr(), bio.as_ptr()) };
    Ok(SocketMode::Native {
        ssl,
        fd,
        aborted: Cell::new(false),
    })
}

macro_rules! impl_tls_server_methods {
    ($ty:ty) => {
        impl $ty {
            pub fn client_side_handshake(&mut self) -> Response {
                self.inner.do_handshake()
            }

            /// Represents the server side execution of a TLS handshake with a client.
            pub fn server_side_handshake(&mut self) -> Response {
                self.inner.do_handshake()
            }

            /// Returns the owned socket used by a native socket BIO, if any.
            pub fn socket_bio_fd(&self) -> Option<&OwnedFd> {
                self.inner.socket_bio_fd()
            }

            /// Reports active kernel TLS offload in transmit, receive order.
            ///
            /// Each direction can independently fall back to userspace.
            pub fn ktls_offload(&self) -> (bool, bool) {
                self.inner.ktls_offload()
            }

            /// Reports effective worker I/O in transmit, receive order.
            pub fn worker_directions(&self) -> (bool, bool) {
                self.inner.worker_directions()
            }

            /// Claims a pending read and returns its maximum plaintext length.
            /// Retry `EAGAIN` before completing the claim.
            pub fn take_worker_read(
                &self,
            ) -> Option<(usize, WorkerCompletion<'_, ReceivedRecord>)> {
                self.inner.take_worker_read()
            }

            /// Claims a pending plaintext send. Send control records atomically.
            /// Keep the bytes and ancillary storage alive until the kernel completes the send.
            pub fn take_worker_write(&self) -> Option<(WorkerWrite, WorkerCompletion<'_, usize>)> {
                self.inner.take_worker_write()
            }

            /// Aborts an outstanding socket write and disables further TLS I/O.
            ///
            /// Call this when abandoning a write that returned `WantRead` or
            /// `WantWrite`. The shutdown wakes the other split handle.
            /// Buffered handles and sockets without pending writes are unchanged.
            pub fn abort_socket_write(&self) {
                self.inner.abort_socket_write()
            }

            /// Disables socket TLS I/O and shuts down both directions.
            /// The descriptor stays owned until the TLS handle is released.
            pub fn abort_socket(&self) {
                self.inner.abort_socket()
            }

            pub fn shutdown(&mut self) -> Response {
                self.inner.shutdown()
            }

            /// Sends close_notify without waiting for the peer's close_notify.
            /// The read half remains available to receive the peer's records.
            pub fn shutdown_write(&mut self) -> Response {
                self.inner.shutdown_write()
            }

            pub fn read(&mut self, buffer: &mut [u8]) -> Response {
                self.inner.read(buffer)
            }

            /// Writes plaintext, staging at most 16 KiB for a socket BIO.
            ///
            /// After `WantRead` or `WantWrite`, retry with the same plaintext
            /// prefix or call `abort_socket_write`. A different prefix aborts
            /// the socket. The caller's allocation need not remain alive.
            pub fn write(&mut self, buffer: &[u8]) -> Response {
                self.inner.write(buffer)
            }

            pub fn push_buffer_capacity(&self) -> Option<usize> {
                self.inner.push_buffer_capacity()
            }

            pub fn write_lease(&self) -> Option<ApplicationBioWriteLease<'_>> {
                self.inner.write_lease()
            }

            pub fn read_lease(&self) -> Option<ApplicationBioReadLease<'_>> {
                self.inner.read_lease()
            }

            pub fn push_bytes(&self, bytes: &[u8]) -> Option<usize> {
                self.inner.push_bytes(bytes)
            }
        }
    };
}

impl_tls_server_methods!(TlsServer);
impl_tls_server_methods!(TlsServerShared);

impl TlsServerShared {
    /// Returns a copy of the negotiated ALPN protocol, if any.
    pub fn selected_alpn_protocol(&self) -> Option<Vec<u8>> {
        self.inner
            .get_ssl()
            .selected_alpn_protocol()
            .map(<[u8]>::to_vec)
    }
}

impl TlsServerInner {
    fn call_ssl(&self, call: impl FnOnce(*mut ffi::SSL) -> c_int) -> (c_int, c_int, c_int) {
        let ssl = self.get_ssl().as_ptr();
        unsafe { ffi::ERR_clear_error() };
        // A syscall failure need not set errno (for example, on older OpenSSL EOF paths).
        errno::set_errno(errno::Errno(0));
        let result = call(ssl);
        if result > 0 {
            (result, ffi::SSL_ERROR_NONE, 0)
        } else {
            let os_error = errno::errno().0;
            // SAFETY: result came from this SSL in the immediately preceding OpenSSL call.
            let error = unsafe { ffi::SSL_get_error(ssl, result) };
            (result, error, os_error)
        }
    }

    #[cfg(target_os = "linux")]
    fn worker(&self) -> Option<&worker_bio::WorkerBio> {
        match &self.transport {
            Transport::Socket(SocketBio {
                mode: SocketMode::Worker(worker),
                ..
            }) => Some(worker.state()),
            _ => None,
        }
    }

    fn take_worker_read(&self) -> Option<(usize, WorkerCompletion<'_, ReceivedRecord>)> {
        #[cfg(target_os = "linux")]
        if let Some(worker) = self.worker() {
            return worker.take_read().map(|len| {
                (
                    len,
                    WorkerCompletion {
                        owner: self,
                        finish: Some(Self::finish_worker_read),
                    },
                )
            });
        }
        None
    }

    fn worker_directions(&self) -> (bool, bool) {
        #[cfg(target_os = "linux")]
        if let Some(worker) = self.worker() {
            return worker.directions();
        }
        (false, false)
    }

    #[cfg(target_os = "linux")]
    fn finish_worker_read(&self, result: Result<ReceivedRecord, Errno>) {
        self.worker().unwrap().finish_read(result);
    }

    fn take_worker_write(&self) -> Option<(WorkerWrite, WorkerCompletion<'_, usize>)> {
        #[cfg(target_os = "linux")]
        if let Some(worker) = self.worker() {
            return worker.take_write().map(|request| {
                (
                    request,
                    WorkerCompletion {
                        owner: self,
                        finish: Some(Self::finish_worker_write),
                    },
                )
            });
        }
        None
    }

    #[cfg(target_os = "linux")]
    fn finish_worker_write(&self, result: Result<usize, Errno>) {
        self.worker().unwrap().finish_write(result);
    }

    fn abort_socket(&self) {
        let Transport::Socket(socket) = &self.transport else {
            return;
        };
        match &socket.mode {
            SocketMode::Native { fd, aborted, .. } => {
                aborted.set(true);
                let _ = rustix::net::shutdown(fd, rustix::net::Shutdown::Both);
            }
            #[cfg(target_os = "linux")]
            SocketMode::Worker(worker) => worker.state().abort(),
        }
    }

    fn abort_socket_write(&self) {
        let Transport::Socket(socket) = &self.transport else {
            return;
        };
        if socket
            .write
            .borrow()
            .as_ref()
            .is_some_and(|write| write.pending != 0)
        {
            self.abort_socket();
        }
        #[cfg(target_os = "linux")]
        if self.worker().is_some_and(|worker| worker.pending()) {
            self.abort_socket();
        }
    }

    fn sigpipe_guard(&self) -> Result<Option<SocketSigpipeGuard>, TlsServerError> {
        self.socket_bio_fd()
            .map(|_| SocketSigpipeGuard::new())
            .transpose()
    }

    fn socket_bio_fd(&self) -> Option<&OwnedFd> {
        match &self.transport {
            Transport::Socket(socket) => match &socket.mode {
                SocketMode::Native { fd, .. } => Some(fd),
                #[cfg(target_os = "linux")]
                SocketMode::Worker(worker) => Some(worker.fd()),
            },
            Transport::Buffered { .. } => None,
        }
    }

    fn ktls_offload(&self) -> (bool, bool) {
        let Transport::Socket(socket) = &self.transport else {
            return (false, false);
        };
        let ssl = match &socket.mode {
            SocketMode::Native { ssl, .. } => ssl.as_ptr(),
            #[cfg(target_os = "linux")]
            SocketMode::Worker(worker) => return worker.offload(),
        };
        // BIO_get_ktls_send/recv are macros over these BIO_ctrl commands.
        const BIO_CTRL_GET_KTLS_SEND: c_int = 73;
        const BIO_CTRL_GET_KTLS_RECV: c_int = 76;
        // SAFETY: ssl is live and owns its write BIO.
        let write_bio = unsafe { ffi::SSL_get_wbio(ssl) };
        // SAFETY: ssl is live and owns its read BIO.
        let read_bio = unsafe { ffi::SSL_get_rbio(ssl) };
        // SAFETY: a nonnull write BIO is live and the query takes no pointer.
        let tx = !write_bio.is_null()
            && unsafe { ffi::BIO_ctrl(write_bio, BIO_CTRL_GET_KTLS_SEND, 0, null_mut()) > 0 };
        // SAFETY: a nonnull read BIO is live and the query takes no pointer.
        let rx = !read_bio.is_null()
            && unsafe { ffi::BIO_ctrl(read_bio, BIO_CTRL_GET_KTLS_RECV, 0, null_mut()) > 0 };
        (tx, rx)
    }

    fn socket_error(&self) -> Option<Response> {
        let Transport::Socket(socket) = &self.transport else {
            return None;
        };
        let aborted = match &socket.mode {
            SocketMode::Native { aborted, .. } => aborted.get(),
            #[cfg(target_os = "linux")]
            SocketMode::Worker(worker) => {
                let state = worker.state();
                state.update_handshake(worker.ssl().is_init_finished());
                state.is_aborted()
            }
        };
        aborted.then_some(Response::Fail(TlsServerError::Errno(Errno::PIPE)))
    }

    fn application_bio(&self) -> Option<&ApplicationBio> {
        match &self.transport {
            Transport::Buffered { bio, .. } => Some(bio),
            Transport::Socket(_) => None,
        }
    }

    fn do_handshake(&self) -> Response {
        if let Some(error) = self.socket_error() {
            return error;
        }
        let _sigpipe = match self.sigpipe_guard() {
            Ok(guard) => guard,
            Err(error) => return Response::Fail(error),
        };
        // SAFETY: this live SSL owns its BIOs, and this handle drives it on one thread.
        let (result, error, os_error) = self.call_ssl(|ssl| unsafe { ffi::SSL_do_handshake(ssl) });
        if result == 1 {
            self.state.set(TlsHandleState::Started);
            return Response::Success(0);
        }

        if matches!(self.transport, Transport::Socket(_)) {
            return ssl_error_response(error, os_error);
        }
        match self.state.get() {
            TlsHandleState::HandshakeWantWrite => {
                self.state.set(TlsHandleState::Handshake);
                Response::WantWrite
            }
            TlsHandleState::Handshake => {
                self.state.set(TlsHandleState::HandshakeWantWrite);
                match error {
                    ffi::SSL_ERROR_WANT_WRITE => Response::WantWrite,
                    ffi::SSL_ERROR_WANT_READ => Response::WantRead,
                    _ => ssl_error_response(error, os_error),
                }
            }
            TlsHandleState::Started => Response::Fail(TlsServerError::Errno(Errno::INVAL)),
        }
    }

    fn get_ssl(&self) -> &SslRef {
        match &self.transport {
            Transport::Buffered { ssl, .. } => ssl,
            Transport::Socket(socket) => match &socket.mode {
                SocketMode::Native { ssl, .. } => ssl,
                #[cfg(target_os = "linux")]
                SocketMode::Worker(worker) => worker.ssl(),
            },
        }
    }

    fn shutdown(&self) -> Response {
        if let Some(error) = self.socket_error() {
            return error;
        }
        let _sigpipe = match self.sigpipe_guard() {
            Ok(guard) => guard,
            Err(error) => return Response::Fail(error),
        };
        let (result, error, os_error) = self.call_ssl(|ssl| unsafe { ffi::SSL_shutdown(ssl) });
        if result == 0 {
            if matches!(self.transport, Transport::Socket(_)) {
                // The first call only sends close_notify. Retry immediately
                // so already buffered peer records do not require a new edge.
                let (result, error, os_error) =
                    self.call_ssl(|ssl| unsafe { ffi::SSL_shutdown(ssl) });
                if result == 0 {
                    Response::WantRead
                } else {
                    ssl_io_response(result, error, os_error)
                }
            } else {
                Response::WantWrite
            }
        } else {
            ssl_io_response(result, error, os_error)
        }
    }

    fn shutdown_write(&self) -> Response {
        if let Some(error) = self.socket_error() {
            return error;
        }
        let _sigpipe = match self.sigpipe_guard() {
            Ok(guard) => guard,
            Err(error) => return Response::Fail(error),
        };
        let (result, error, os_error) = self.call_ssl(|ssl| unsafe { ffi::SSL_shutdown(ssl) });
        if result >= 0 {
            Response::Success(0)
        } else {
            ssl_io_response(result, error, os_error)
        }
    }

    fn read(&self, buffer: &mut [u8]) -> Response {
        if let Some(error) = self.socket_error() {
            return error;
        }
        if buffer.is_empty() {
            return Response::Success(0);
        }

        let length = match c_int_len(buffer.len()) {
            Ok(length) => length,
            Err(error) => return Response::Fail(error),
        };
        let _sigpipe = match self.sigpipe_guard() {
            Ok(guard) => guard,
            Err(error) => return Response::Fail(error),
        };
        let (result, error, os_error) =
            self.call_ssl(|ssl| unsafe { ffi::SSL_read(ssl, buffer.as_mut_ptr().cast(), length) });
        ssl_io_response(result, error, os_error)
    }

    fn write(&self, buffer: &[u8]) -> Response {
        if let Some(error) = self.socket_error() {
            return error;
        }
        if let Transport::Socket(socket) = &self.transport {
            return self.write_socket(socket, buffer);
        }
        if buffer.is_empty() {
            return Response::Success(0);
        }

        let length = match c_int_len(buffer.len()) {
            Ok(length) => length,
            Err(error) => return Response::Fail(error),
        };
        let (result, error, os_error) =
            self.call_ssl(|ssl| unsafe { ffi::SSL_write(ssl, buffer.as_ptr().cast(), length) });
        ssl_io_response(result, error, os_error)
    }

    fn write_socket(&self, socket: &SocketBio, buffer: &[u8]) -> Response {
        let mut staging = socket.write.borrow_mut();
        if buffer.is_empty() && staging.as_ref().is_none_or(|write| write.pending == 0) {
            return Response::Success(0);
        }
        let write = staging.get_or_insert_with(|| SocketWrite {
            buffer: vec![0; 16 * 1024].into_boxed_slice(),
            pending: 0,
        });
        if write.pending == 0 {
            write.pending = buffer.len().min(write.buffer.len());
            write.buffer[..write.pending].copy_from_slice(&buffer[..write.pending]);
        } else if buffer.get(..write.pending) != Some(&write.buffer[..write.pending]) {
            drop(staging);
            self.abort_socket_write();
            return Response::Fail(TlsServerError::Errno(Errno::INVAL));
        }
        let _sigpipe = match self.sigpipe_guard() {
            Ok(guard) => guard,
            Err(error) => {
                drop(staging);
                self.abort_socket_write();
                return Response::Fail(error);
            }
        };
        // SAFETY: SSL is live and the buffer contains pending initialized bytes.
        // The staging allocation stays live through retries and outlives SSL.
        let (result, error, os_error) = self.call_ssl(|ssl| unsafe {
            ffi::SSL_write(ssl, write.buffer.as_ptr().cast(), write.pending as c_int)
        });
        let response = ssl_io_response(result, error, os_error);
        match response {
            Response::Success(_) => write.pending = 0,
            Response::WantRead | Response::WantWrite => {}
            _ => {
                drop(staging);
                self.abort_socket_write();
            }
        }
        response
    }

    fn push_buffer_capacity(&self) -> Option<usize> {
        self.application_bio()?.available_write_len()
    }

    fn write_lease(&self) -> Option<ApplicationBioWriteLease<'_>> {
        self.application_bio()?.write_lease()
    }

    fn read_lease(&self) -> Option<ApplicationBioReadLease<'_>> {
        self.application_bio()?.read_lease()
    }

    fn push_bytes(&self, bytes: &[u8]) -> Option<usize> {
        self.application_bio()?.with_write_buffer(|buffer| {
            let amount = bytes.len().min(buffer.len());
            buffer[..amount].copy_from_slice(&bytes[..amount]);
            (amount, amount)
        })
    }
}

impl Clone for TlsServerShared {
    fn clone(&self) -> Self {
        TlsServerShared {
            inner: self.inner.clone(),
        }
    }
}

pub fn version() -> (u64, u64, u64) {
    let version = openssl_version::number() as u64;
    (
        (version >> 28) & 0xf,
        (version >> 20) & 0xff,
        (version >> 4) & 0xff,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use openssl::ssl::{Ssl, SslContext, SslMethod};
    use static_assertions::{assert_impl_all, assert_not_impl_any};

    assert_impl_all!(TlsServer: Send);
    assert_not_impl_any!(TlsServer: Sync, Clone);
    assert_not_impl_any!(TlsServerShared: Send, Sync);

    fn test_tls_server(is_server: bool) -> TlsServer {
        let ctx = SslContext::builder(SslMethod::tls()).unwrap().build();
        let ssl = Ssl::new(&ctx).unwrap();
        TlsServer::from_ssl(ssl, 1024, is_server).unwrap()
    }

    fn assert_success_amount(response: Response, expected: usize) {
        match response {
            Response::Success(amount) => assert_eq!(amount, expected),
            _ => panic!("expected success response"),
        }
    }

    #[test]
    fn zero_length_read_and_write_return_success_without_ssl_io() {
        let mut server = test_tls_server(false);
        let mut read_buffer = [];

        assert_success_amount(server.read(&mut read_buffer), 0);
        assert_success_amount(server.write(&[]), 0);
    }

    #[test]
    fn zero_ssl_io_result_uses_ssl_error_classification() {
        assert!(matches!(
            ssl_io_response(0, ffi::SSL_ERROR_WANT_READ, 0),
            Response::WantRead
        ));
        assert!(matches!(
            ssl_io_response(0, ffi::SSL_ERROR_WANT_WRITE, 0),
            Response::WantWrite
        ));
        assert!(matches!(
            ssl_io_response(0, ffi::SSL_ERROR_ZERO_RETURN, 0),
            Response::Eof
        ));
    }

    #[test]
    fn positive_ssl_io_result_reports_progress() {
        assert_success_amount(ssl_io_response(17, ffi::SSL_ERROR_WANT_READ, 0), 17);
    }

    #[test]
    fn ssl_read_preserves_socket_errno() {
        let mut server = test_tls_server(true);
        // An invalid descriptor gives the socket BIO an unambiguous OS error.
        unsafe {
            let bio = ffi::BIO_new_socket(-1, 0);
            assert!(!bio.is_null());
            ffi::SSL_set_bio(server.get_ssl().as_ptr(), bio, bio);
        }
        assert!(matches!(
            server.read(&mut [0]),
            Response::Fail(TlsServerError::Errno(Errno::BADF))
        ));
    }

    #[test]
    fn ssl_syscall_without_errno_does_not_report_a_stale_error() {
        let server = test_tls_server(true);
        unsafe { ffi::ERR_clear_error() };
        errno::set_errno(errno::Errno(Errno::CONNRESET.raw_os_error()));
        let (result, error, os_error) = server.inner.call_ssl(|_| -1);
        assert_eq!(error, ffi::SSL_ERROR_SYSCALL);
        assert!(matches!(
            ssl_io_response(result, error, os_error),
            Response::Fail(TlsServerError::TlsError(stack)) if stack.errors().is_empty()
        ));
    }

    #[test]
    fn c_int_length_guard_rejects_oversized_buffers() {
        assert!(matches!(
            c_int_len(c_int::MAX as usize + 1),
            Err(TlsServerError::Errno(Errno::INVAL))
        ));
    }

    #[test]
    fn unique_tls_server_can_move_between_threads() {
        let server = test_tls_server(false);
        std::thread::spawn(move || drop(server)).join().unwrap();
    }

    #[test]
    fn repeated_create_split_clone_and_drop_smoke_test() {
        for _ in 0..64 {
            let server = test_tls_server(false);
            let (read_half, write_half) = server.split();
            let clone = read_half.clone();
            drop(read_half);
            drop(write_half);
            drop(clone);
        }
    }

    fn test_socket_server(is_server: bool) -> (TlsServer, std::os::unix::net::UnixStream) {
        let (socket, peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let ctx = SslContext::builder(SslMethod::tls()).unwrap().build();
        let ssl = Ssl::new(&ctx).unwrap();
        (
            TlsServer::from_socket(ssl, socket.into(), is_server).unwrap(),
            peer,
        )
    }

    #[test]
    fn socket_transport_is_nonblocking_and_does_not_alternate_wants() {
        let (mut server, _peer) = test_socket_server(true);
        assert!(
            rustix::fs::fcntl_getfl(server.socket_bio_fd().unwrap())
                .unwrap()
                .contains(rustix::fs::OFlags::NONBLOCK)
        );
        for _ in 0..3 {
            assert!(matches!(server.server_side_handshake(), Response::WantRead));
        }
        assert_eq!(server.ktls_offload(), (false, false));
        assert!(server.read_lease().is_none());
        assert!(server.write_lease().is_none());
        assert_eq!(server.push_bytes(b"not a BIO pair"), None);
    }

    #[test]
    fn split_socket_closes_only_after_last_owner() {
        let (server, mut peer) = test_socket_server(true);
        let (read, write) = server.split();
        let clone = read.clone();
        assert_eq!(
            read.socket_bio_fd().unwrap().as_raw_fd(),
            write.socket_bio_fd().unwrap().as_raw_fd()
        );
        drop(read);
        drop(write);
        assert!(rustix::fs::fcntl_getfl(clone.socket_bio_fd().unwrap()).is_ok());
        drop(clone);
        assert_eq!(std::io::Read::read(&mut peer, &mut [0]).unwrap(), 0);
    }

    #[test]
    fn pending_socket_write_survives_caller_buffer_and_can_abort() {
        let (server, _peer) = test_socket_server(false);
        let (mut read, mut write) = server.split();
        let data = vec![42; 32 * 1024];
        assert!(matches!(write.write(&data), Response::WantRead));
        drop(data);
        assert!(matches!(write.write(&[42; 16 * 1024]), Response::WantRead));
        write.abort_socket_write();
        assert!(matches!(
            read.read(&mut [0]),
            Response::Fail(TlsServerError::Errno(Errno::PIPE))
        ));
        assert!(matches!(
            write.write(&[42; 16 * 1024]),
            Response::Fail(TlsServerError::Errno(Errno::PIPE))
        ));
    }

    #[test]
    fn mismatched_socket_write_retry_aborts_connection() {
        let (mut server, _peer) = test_socket_server(false);
        assert!(matches!(server.write(b"first"), Response::WantRead));
        assert!(matches!(
            server.write(b"other"),
            Response::Fail(TlsServerError::Errno(Errno::INVAL))
        ));
        assert!(matches!(
            server.client_side_handshake(),
            Response::Fail(TlsServerError::Errno(Errno::PIPE))
        ));
    }

    #[test]
    fn socket_calls_survive_default_sigpipe_disposition() {
        const CHILD: &str = "KIMOJIO_TLS_SIGPIPE_CHILD";
        if std::env::var_os(CHILD).is_some() {
            unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
            let (mut server, peer) = test_socket_server(false);
            drop(peer);
            assert!(matches!(server.client_side_handshake(), Response::Fail(_)));
            return;
        }
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "tests::socket_calls_survive_default_sigpipe_disposition",
            ])
            .env(CHILD, "1");
        assert!(child.status().unwrap().success());
    }

    #[test]
    fn socket_sigpipe_guard_preserves_existing_mask_and_pending_signal() {
        std::thread::spawn(|| unsafe {
            let mut mask = std::mem::zeroed();
            let mut old_mask = std::mem::zeroed();
            libc::sigemptyset(&mut mask);
            libc::sigaddset(&mut mask, libc::SIGPIPE);
            assert_eq!(
                libc::pthread_sigmask(libc::SIG_BLOCK, &mask, &mut old_mask),
                0
            );
            assert_eq!(libc::pthread_kill(libc::pthread_self(), libc::SIGPIPE), 0);
            {
                let _guard = SocketSigpipeGuard::new().unwrap();
            }
            let mut pending = std::mem::zeroed();
            assert_eq!(libc::sigpending(&mut pending), 0);
            assert_eq!(libc::sigismember(&pending, libc::SIGPIPE), 1);
            let mut current_mask = std::mem::zeroed();
            assert_eq!(
                libc::pthread_sigmask(libc::SIG_BLOCK, null_mut(), &mut current_mask),
                0
            );
            assert_eq!(libc::sigismember(&current_mask, libc::SIGPIPE), 1);
            let timeout = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            assert_eq!(
                libc::sigtimedwait(&mask, null_mut(), &timeout),
                libc::SIGPIPE
            );
            assert_eq!(
                libc::pthread_sigmask(libc::SIG_SETMASK, &old_mask, null_mut()),
                0
            );
        })
        .join()
        .unwrap();
    }

    #[test]
    #[should_panic(expected = "reentrant OpenSSL BIO write-buffer access")]
    fn debug_rejects_reentrant_bio_access() {
        let server = test_tls_server(false);
        let _guard = server
            .inner
            .application_bio()
            .unwrap()
            .enter_callback(ApplicationBioDirection::Write);
        let _reentrant = server
            .inner
            .application_bio()
            .unwrap()
            .enter_callback(ApplicationBioDirection::Write);
    }
}
