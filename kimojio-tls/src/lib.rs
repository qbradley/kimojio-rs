// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
use std::ffi::CStr;
use std::marker::PhantomData;
use std::os::fd::OwnedFd;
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

#[doc(hidden)]
pub mod record_control;
mod ssl_ffi;
mod worker_bio;
#[cfg(test)]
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

/// How the socket interprets the send.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestType {
    /// Send application plaintext when transmit offload is active, or wire
    /// bytes otherwise. Neither case needs ancillary data.
    ApplicationData,
    /// Set the record type with `TLS_SET_RECORD_TYPE`, even for application data.
    Explicit(RecordType),
}

/// An owned socket send requested by OpenSSL.
pub struct WorkerWrite {
    bytes: Vec<u8>,
    request_type: RequestType,
}

impl WorkerWrite {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn request_type(&self) -> RequestType {
        self.request_type
    }
}

/// A pending socket receive and its owned buffer.
pub struct WorkerRead {
    pub max_len: usize,
    pub buffer: Vec<u8>,
    /// True if the receive must collect the kernel's TLS record type.
    pub offloaded: bool,
}

/// The result of a socket receive.
pub enum ReceivedRecord {
    Eof,
    /// Contains `len` wire bytes followed by unused buffer space.
    Wire {
        bytes: Vec<u8>,
        len: usize,
    },
    /// Contains `len` bytes of plaintext followed by unused buffer space.
    Record {
        bytes: Vec<u8>,
        len: usize,
        record_type: RecordType,
    },
}

type FinishWorker<T> = fn(&TlsServerInner, T);
type ReadClaim<'a> = WorkerCompletion<'a, Result<ReceivedRecord, Errno>>;
type WriteClaim<'a> = WorkerCompletion<'a, (WorkerWrite, Result<usize, Errno>)>;

/// A claim on one worker request. Dropping it without a result aborts its socket.
#[must_use]
pub struct WorkerCompletion<'a, T> {
    owner: &'a TlsServerInner,
    finish: Option<FinishWorker<T>>,
}

impl<T> WorkerCompletion<'_, T> {
    /// Delivers the result to the BIO that issued the request.
    pub fn complete(mut self, result: T) {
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
    bio: worker_bio::WorkerSsl,
    write: RefCell<Option<SocketWrite>>,
}

enum TlsHandleState {
    HandshakeWantWrite,
    Handshake,
    FlushingHandshakeError(TlsServerError),
    HandshakeFailed,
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

fn ssl_io_response_from_error(result: c_int, ssl_error: c_int, os_error: c_int) -> Response {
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

// SAFETY: ApplicationBio owns its reference to the application end of the
// BIO pair. The SSL end moves with it in the unique TlsServer. Leases borrow
// the owner, and shared handles use Rc, so neither end can be used from two
// threads at once.
#[deny(clippy::undocumented_unsafe_blocks)]
unsafe impl Send for ApplicationBio {}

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

    /// Creates a nonblocking TLS connection directly on a socket.
    ///
    /// The handle owns the socket. OpenSSL 3 enables kTLS when the kernel,
    /// OpenSSL build, and negotiated cipher support it; otherwise OpenSSL
    /// encrypts and decrypts in userspace. The context is not modified.
    /// Do not clear `O_NONBLOCK` through another descriptor for this socket.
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
    /// Handshakes and unsupported directions use synchronous nonblocking I/O.
    /// Do not clear `O_NONBLOCK` through another descriptor for this socket.
    pub fn from_worker_socket(
        ssl: Ssl,
        socket: OwnedFd,
        is_server: bool,
        read_worker: bool,
        write_worker: bool,
    ) -> Result<TlsServer, TlsServerError> {
        Self::new_socket(
            ssl,
            socket,
            is_server,
            worker_bio::WorkerDirections::from_flags(read_worker, write_worker),
        )
    }

    /// Creates a socket BIO whose reads and writes must be serviced by the caller.
    ///
    /// Service `WantRead` and `WantWrite` with the corresponding owned request,
    /// starting with the handshake. The BIO performs socket controls, including
    /// kTLS key setup, but does not transfer bytes itself. The socket is put in
    /// blocking mode so completion-based I/O can wait in the kernel. Do not
    /// change its status flags through another descriptor. On I/O failure, drop
    /// the request's claim to abort the BIO and return the error to the caller.
    pub fn from_completion_socket(
        ssl: Ssl,
        socket: OwnedFd,
        is_server: bool,
    ) -> Result<TlsServer, TlsServerError> {
        Self::new_socket(
            ssl,
            socket,
            is_server,
            worker_bio::WorkerDirections::Completion,
        )
    }

    fn new_socket(
        mut ssl: Ssl,
        socket: OwnedFd,
        is_server: bool,
        directions: worker_bio::WorkerDirections,
    ) -> Result<TlsServer, TlsServerError> {
        let flags = rustix::fs::fcntl_getfl(&socket).map_err(TlsServerError::Errno)?;
        let mut new_flags = flags;
        new_flags.set(
            rustix::fs::OFlags::NONBLOCK,
            !matches!(directions, worker_bio::WorkerDirections::Completion),
        );
        if flags != new_flags {
            rustix::fs::fcntl_setfl(&socket, new_flags).map_err(TlsServerError::Errno)?;
        }

        if is_server {
            ssl.set_accept_state();
        } else {
            ssl.set_connect_state();
        }
        ssl_ffi::configure_socket(&mut ssl);

        let bio = worker_bio::WorkerSsl::new(ssl, socket, directions)?;
        Ok(TlsServer {
            inner: Box::new(TlsServerInner {
                transport: Transport::Socket(SocketBio {
                    bio,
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

            /// Returns the socket owned by this TLS transport, if any.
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

            /// Claims a pending receive and returns its buffer and receive mode.
            pub fn take_worker_read(&self) -> Option<(WorkerRead, ReadClaim<'_>)> {
                self.inner.take_worker_read()
            }

            /// Claims a pending socket send. Send typed records atomically.
            /// Return the original request with the result once the kernel no longer uses it.
            pub fn take_worker_write(&self) -> Option<(WorkerWrite, WriteClaim<'_>)> {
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
    /// Returns the negotiated TLS version and cipher name.
    pub fn negotiated_version_and_cipher(&self) -> (&'static str, Option<&'static str>) {
        let ssl = self.inner.get_ssl();
        (
            ssl.version_str(),
            ssl.current_cipher().map(|cipher| cipher.name()),
        )
    }

    /// Returns a copy of the negotiated ALPN protocol, if any.
    pub fn selected_alpn_protocol(&self) -> Option<Vec<u8>> {
        self.inner
            .get_ssl()
            .selected_alpn_protocol()
            .map(<[u8]>::to_vec)
    }
}

impl TlsServerInner {
    fn worker(&self) -> Option<&worker_bio::WorkerBio> {
        match &self.transport {
            Transport::Socket(socket) => Some(socket.bio.state()),
            Transport::Buffered { .. } => None,
        }
    }

    fn take_worker_read(&self) -> Option<(WorkerRead, ReadClaim<'_>)> {
        let worker = self.worker()?;
        let read = worker.take_read()?;
        Some((
            WorkerRead {
                max_len: read.max_len,
                buffer: worker.take_read_buffer(),
                offloaded: read.offloaded,
            },
            WorkerCompletion {
                owner: self,
                finish: Some(Self::finish_worker_read),
            },
        ))
    }

    fn worker_directions(&self) -> (bool, bool) {
        self.worker()
            .map_or((false, false), worker_bio::WorkerBio::directions)
    }

    fn finish_worker_read(&self, result: Result<ReceivedRecord, Errno>) {
        self.worker().unwrap().finish_read(result);
    }

    fn take_worker_write(&self) -> Option<(WorkerWrite, WriteClaim<'_>)> {
        let request = self.worker()?.take_write()?;
        Some((
            request,
            WorkerCompletion {
                owner: self,
                finish: Some(Self::finish_worker_write),
            },
        ))
    }

    fn finish_worker_write(&self, (request, result): (WorkerWrite, Result<usize, Errno>)) {
        self.worker().unwrap().finish_write(request, result);
    }

    fn abort_socket(&self) {
        if let Some(worker) = self.worker() {
            worker.abort();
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
            || socket.bio.state().write_pending()
        {
            socket.bio.state().abort();
        }
    }

    fn socket_bio_fd(&self) -> Option<&OwnedFd> {
        match &self.transport {
            Transport::Socket(socket) => Some(socket.bio.fd()),
            Transport::Buffered { .. } => None,
        }
    }

    fn ktls_offload(&self) -> (bool, bool) {
        let Transport::Socket(socket) = &self.transport else {
            return (false, false);
        };
        socket.bio.offload()
    }

    fn socket_error(&self) -> Option<Response> {
        let Transport::Socket(socket) = &self.transport else {
            return None;
        };
        let state = socket.bio.state();
        state.update_handshake(socket.bio.ssl().is_init_finished());
        state
            .is_aborted()
            .then_some(Response::Fail(TlsServerError::Errno(Errno::PIPE)))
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
        let state = self.state.replace(TlsHandleState::HandshakeFailed);
        match state {
            TlsHandleState::FlushingHandshakeError(error) => {
                return self.flush_handshake_error(error);
            }
            TlsHandleState::HandshakeFailed => {
                return Response::Fail(TlsServerError::Errno(Errno::INVAL));
            }
            _ => {}
        }
        let Err((error, os_error)) = self.ssl_handshake() else {
            self.state.set(TlsHandleState::Started);
            return Response::Success(0);
        };
        if matches!(self.transport, Transport::Socket(_)) {
            self.state.set(state);
            return ssl_error_response(error, os_error);
        }
        let response = match ssl_error_response(error, os_error) {
            Response::Fail(error) => return self.flush_handshake_error(error),
            response => response,
        };
        match state {
            TlsHandleState::HandshakeWantWrite => {
                self.state.set(TlsHandleState::Handshake);
                Response::WantWrite
            }
            TlsHandleState::Handshake => {
                self.state.set(TlsHandleState::HandshakeWantWrite);
                response
            }
            TlsHandleState::Started => Response::Fail(TlsServerError::Errno(Errno::INVAL)),
            TlsHandleState::FlushingHandshakeError(_) | TlsHandleState::HandshakeFailed => {
                unreachable!()
            }
        }
    }

    fn flush_handshake_error(&self, error: TlsServerError) -> Response {
        // Send any queued alert without calling OpenSSL again after a fatal error.
        if self
            .application_bio()
            .and_then(ApplicationBio::read_lease)
            .is_some()
        {
            self.state
                .set(TlsHandleState::FlushingHandshakeError(error));
            Response::WantWrite
        } else {
            Response::Fail(error)
        }
    }

    fn get_ssl(&self) -> &SslRef {
        match &self.transport {
            Transport::Buffered { ssl, .. } => ssl,
            Transport::Socket(socket) => socket.bio.ssl(),
        }
    }

    fn shutdown(&self) -> Response {
        if let Some(error) = self.socket_error() {
            return error;
        }
        match self.ssl_shutdown() {
            Ok(true) => Response::Success(1),
            Ok(false) if matches!(self.transport, Transport::Socket(_)) => {
                // The first call only sends close_notify. Retry immediately
                // so already buffered peer records do not require a new edge.
                match self.ssl_shutdown() {
                    Ok(true) => Response::Success(1),
                    Ok(false) => Response::WantRead,
                    Err((error, os_error)) => ssl_error_response(error, os_error),
                }
            }
            Ok(false) => Response::WantWrite,
            Err((error, os_error)) => ssl_error_response(error, os_error),
        }
    }

    fn shutdown_write(&self) -> Response {
        if let Some(error) = self.socket_error() {
            return error;
        }
        match self.ssl_shutdown() {
            Ok(_) => Response::Success(0),
            Err((ffi::SSL_ERROR_ZERO_RETURN, _)) => {
                Response::Fail(TlsServerError::Errno(Errno::PIPE))
            }
            Err((error, os_error)) => ssl_error_response(error, os_error),
        }
    }

    fn read(&self, buffer: &mut [u8]) -> Response {
        if let Some(error) = self.socket_error() {
            return error;
        }
        if buffer.is_empty() {
            return Response::Success(0);
        }

        self.ssl_read(buffer)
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

        self.ssl_write_buffered(buffer)
    }

    #[deny(clippy::undocumented_unsafe_blocks)]
    fn write_socket(&self, socket: &SocketBio, buffer: &[u8]) -> Response {
        let mut staging = socket.write.borrow_mut();
        if buffer.is_empty() && staging.as_ref().is_none_or(|write| write.pending == 0) {
            return Response::Success(0);
        }
        let write = staging.get_or_insert_with(|| SocketWrite {
            buffer: Box::default(),
            pending: 0,
        });
        if write.pending == 0 {
            write.pending = buffer.len().min(16 * 1024);
            if write.pending > write.buffer.len() {
                write.buffer = buffer[..write.pending].into();
            } else {
                write.buffer[..write.pending].copy_from_slice(&buffer[..write.pending]);
            }
        } else if buffer.get(..write.pending) != Some(&write.buffer[..write.pending]) {
            drop(staging);
            self.abort_socket_write();
            return Response::Fail(TlsServerError::Errno(Errno::INVAL));
        }
        // SAFETY: this handle drives SSL on one thread. The socket owns the
        // staging allocation, and keeps its pending prefix unchanged through
        // retries. SSL drops before the staging buffer, even after abort.
        let response = unsafe { ssl_ffi::write(self.get_ssl(), &write.buffer[..write.pending]) };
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
    use std::os::fd::AsRawFd;

    assert_impl_all!(TlsServer: Send);
    assert_not_impl_any!(TlsServer: Sync, Clone);
    assert_not_impl_any!(TlsServerShared: Send, Sync);

    fn test_tls_server(is_server: bool) -> TlsServer {
        let ctx = SslContext::builder(SslMethod::tls()).unwrap().build();
        let ssl = Ssl::new(&ctx).unwrap();
        TlsServer::from_ssl(ssl, 1024, is_server).unwrap()
    }

    #[test]
    fn buffered_handshake_preserves_the_error_after_flushing_an_alert() {
        use openssl::ssl::SslVersion;

        let make_tls = |version, is_server| {
            let mut context = SslContext::builder(SslMethod::tls()).unwrap();
            context.set_min_proto_version(Some(version)).unwrap();
            context.set_max_proto_version(Some(version)).unwrap();
            let ssl = Ssl::new(&context.build()).unwrap();
            TlsServer::from_ssl(ssl, 4096, is_server).unwrap()
        };
        let mut client = make_tls(SslVersion::TLS1_2, false);
        let mut server = make_tls(SslVersion::TLS1_3, true);
        assert!(matches!(
            client.client_side_handshake(),
            Response::WantWrite
        ));
        let hello = client.read_lease().unwrap();
        let len = hello.as_ref().len();
        let mut input = server.write_lease().unwrap();
        input.as_mut()[..len].copy_from_slice(hello.as_ref());
        input.commit(len);
        hello.consume(len);

        assert!(matches!(
            server.server_side_handshake(),
            Response::WantWrite
        ));
        let alert = server.read_lease().unwrap();
        assert_eq!(alert.as_ref()[0], 21); // TLS Alert record.
        let len = alert.as_ref().len();
        alert.consume(len);
        let Response::Fail(TlsServerError::TlsError(stack)) = server.server_side_handshake() else {
            panic!("expected the original TLS error after flushing the alert");
        };
        assert!(
            stack
                .errors()
                .iter()
                .any(|error| error.reason() == Some("unsupported protocol")),
            "{stack}"
        );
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
            ssl_io_response_from_error(0, ffi::SSL_ERROR_WANT_READ, 0),
            Response::WantRead
        ));
        assert!(matches!(
            ssl_io_response_from_error(0, ffi::SSL_ERROR_WANT_WRITE, 0),
            Response::WantWrite
        ));
        assert!(matches!(
            ssl_io_response_from_error(0, ffi::SSL_ERROR_ZERO_RETURN, 0),
            Response::Eof
        ));
    }

    #[test]
    fn positive_ssl_io_result_reports_progress() {
        assert_success_amount(
            ssl_io_response_from_error(17, ffi::SSL_ERROR_WANT_READ, 0),
            17,
        );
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
        assert_split_socket_usable(&clone, &mut peer);
        drop(clone);
        assert_eq!(std::io::Read::read(&mut peer, &mut [0]).unwrap(), 0);
    }

    pub(super) fn assert_split_socket_usable(
        tls: &TlsServerShared,
        peer: &mut std::os::unix::net::UnixStream,
    ) {
        use rustix::net::{RecvFlags, SendFlags, recv, send};
        use std::io::{Read, Write};
        let timeout = Some(std::time::Duration::from_secs(2));
        peer.set_read_timeout(timeout).unwrap();
        peer.set_write_timeout(timeout).unwrap();

        let fd = tls.socket_bio_fd().unwrap();
        let mut byte = [0];
        assert_eq!(send(fd, b"a", SendFlags::NOSIGNAL), Ok(1));
        peer.read_exact(&mut byte).unwrap();
        assert_eq!(byte, *b"a");
        peer.write_all(b"b").unwrap();
        assert_eq!(recv(fd, &mut byte, RecvFlags::DONTWAIT), Ok((1, 1)));
        assert_eq!(byte, *b"b");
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
        let crate::Transport::Socket(socket) = &server.inner.transport else {
            unreachable!();
        };
        let staging = socket.write.borrow();
        assert_eq!(staging.as_ref().unwrap().buffer.len(), b"first".len());
        drop(staging);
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
            // SAFETY: SIG_DFL is a valid disposition for SIGPIPE. Only the
            // dedicated test subprocess changes its process-wide disposition.
            unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
            let context = SslContext::builder(SslMethod::tls()).unwrap().build();
            for worker in [false, true] {
                let (socket, peer) = std::os::unix::net::UnixStream::pair().unwrap();
                let ssl = Ssl::new(&context).unwrap();
                let mut server =
                    TlsServer::from_worker_socket(ssl, socket.into(), false, worker, worker)
                        .unwrap();
                drop(peer);
                assert!(matches!(server.client_side_handshake(), Response::Fail(_)));
            }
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
