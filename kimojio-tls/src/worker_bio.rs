// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Bridges OpenSSL's synchronous BIO callbacks to the runtime's async kTLS I/O.
//!
//! This BIO wraps OpenSSL's native socket BIO. It requests worker I/O only after
//! the handshake, and only for directions that enable workers and use kTLS.
//! The native BIO handles handshake I/O, directions that cannot use workers, and
//! socket controls, including key installation.
//!
//! Each direction tracks one request from idle to requested, in flight, and
//! complete. The callback asks OpenSSL to retry while the runtime performs the
//! request. On retry, the BIO returns the result to OpenSSL. No callback buffer
//! pointer leaves the BIO. The BIO keeps a copy of each write to match the
//! retry by bytes and record type. For reads, it uses the kernel's record type
//! to reconstruct the header that OpenSSL expects. Receive EOF ends worker
//! reads without disabling writes.
//!
//! Outgoing handshake records, including TLS 1.3 KeyUpdate, bypass the worker.
//! OpenSSL can install new send keys as soon as the handshake write succeeds.
//! The BIO aborts the connection rather than permit a key change to overtake
//! a pending request in the same direction.

use super::{
    ReceivedRecord, RecordType, RequestType, TlsServerError, WorkerWrite, ffi, get_ssl_error,
};
use rustix_uring::Errno;
use std::cell::{Cell, RefCell};
use std::os::fd::RawFd;
use std::os::raw::{c_char, c_int, c_long, c_void};
use std::ptr::{NonNull, null_mut};

const SET_KTLS: c_int = 72;
const GET_KTLS_SEND: c_int = 73;
const SET_TX_CTRL: c_int = 74;
const CLEAR_TX_CTRL: c_int = 75;
const GET_KTLS_RECV: c_int = 76;
const RETRY_FLAGS: c_int = 0x0f;
const RETRY_READ: c_int = 0x09;
const RETRY_WRITE: c_int = 0x0a;
const HEADER_LEN: usize = 5;
const TAG_LEN: usize = 16;
const BIO_TYPE_SOCKET: c_int = 5 | 0x0400 | 0x0100;
const BIO_CTRL_DUP: c_int = 12;

unsafe extern "C" {
    fn BIO_test_flags(bio: *const ffi::BIO, flags: c_int) -> c_int;
}

enum Request<T, R> {
    Idle,
    Requested(T),
    InFlight(T),
    Complete(T, R),
}

impl<T, R> Request<T, R> {
    fn pending(&self) -> bool {
        !matches!(self, Self::Idle)
    }
}

type ReadResult = Result<ReceivedRecord, Errno>;
type WriteRequest = Request<WorkerWrite, Result<usize, Errno>>;

pub(super) enum WorkerDirections {
    Read,
    Write,
    Both,
}

impl WorkerDirections {
    pub(super) fn from_flags(read: bool, write: bool) -> Option<Self> {
        match (read, write) {
            (true, false) => Some(Self::Read),
            (false, true) => Some(Self::Write),
            (true, true) => Some(Self::Both),
            (false, false) => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lifecycle {
    Handshaking,
    Ready,
    Aborted,
}

enum Receive {
    Active(Request<usize, ReadResult>),
    Eof,
}

type ReadWorker = RefCell<Receive>;
type WriteWorker = RefCell<WriteRequest>;

enum Workers {
    Read(ReadWorker),
    Write(WriteWorker),
    Both(ReadWorker, WriteWorker),
}

impl Workers {
    fn new(directions: WorkerDirections) -> Self {
        let read = || RefCell::new(Receive::Active(Request::Idle));
        let write = || RefCell::new(Request::Idle);
        match directions {
            WorkerDirections::Read => Self::Read(read()),
            WorkerDirections::Write => Self::Write(write()),
            WorkerDirections::Both => Self::Both(read(), write()),
        }
    }

    fn read(&self) -> Option<&ReadWorker> {
        match self {
            Self::Read(read) | Self::Both(read, _) => Some(read),
            Self::Write(_) => None,
        }
    }

    fn write(&self) -> Option<&WriteWorker> {
        match self {
            Self::Write(write) | Self::Both(_, write) => Some(write),
            Self::Read(_) => None,
        }
    }
}

pub(super) struct WorkerBio {
    // The SSL object owns the wrapper BIO and must be freed before this object.
    native: NonNull<ffi::BIO>,
    method: NonNull<ffi::BIO_METHOD>,
    fd: RawFd,
    lifecycle: Cell<Lifecycle>,
    workers: Workers,
    request_type: Cell<RequestType>,
}

impl WorkerBio {
    /// Takes ownership of the native BIO, including on failure. The returned
    /// box must outlive the wrapper, and must not move out of its allocation.
    pub(super) fn new(
        native: NonNull<ffi::BIO>,
        fd: RawFd,
        directions: WorkerDirections,
    ) -> Result<(NonNull<ffi::BIO>, Box<Self>), TlsServerError> {
        unsafe {
            // Preserve descriptor/socket discovery (for example SSL_get_fd).
            let method = ffi::BIO_meth_new(BIO_TYPE_SOCKET, c"kimojio worker socket".as_ptr());
            let Some(method) = NonNull::new(method) else {
                ffi::BIO_free_all(native.as_ptr());
                return Err(TlsServerError::TlsError(get_ssl_error()));
            };
            let mut state = Box::new(Self {
                native,
                method,
                fd,
                lifecycle: Cell::new(Lifecycle::Handshaking),
                workers: Workers::new(directions),
                request_type: Cell::new(RequestType::ApplicationData),
            });
            if ffi::BIO_meth_set_read__fixed_rust(method.as_ptr(), Some(read)) != 1
                || ffi::BIO_meth_set_write__fixed_rust(method.as_ptr(), Some(write)) != 1
                || ffi::BIO_meth_set_ctrl__fixed_rust(method.as_ptr(), Some(ctrl)) != 1
            {
                return Err(TlsServerError::TlsError(get_ssl_error()));
            }
            let wrapper = NonNull::new(ffi::BIO_new(method.as_ptr()))
                .ok_or_else(|| TlsServerError::TlsError(get_ssl_error()))?;
            ffi::BIO_set_data(wrapper.as_ptr(), (&mut *state as *mut Self).cast());
            ffi::BIO_set_init(wrapper.as_ptr(), 1);
            Ok((wrapper, state))
        }
    }

    pub(super) fn is_aborted(&self) -> bool {
        self.lifecycle.get() == Lifecycle::Aborted
    }

    pub(super) fn update_handshake(&self, finished: bool) {
        if !self.is_aborted() {
            self.lifecycle.set(if finished {
                Lifecycle::Ready
            } else {
                Lifecycle::Handshaking
            });
        }
    }

    pub(super) fn abort(&self) {
        if self.lifecycle.replace(Lifecycle::Aborted) != Lifecycle::Aborted {
            // fd stays owned by the TLS handle, including during cancellation.
            unsafe { libc::shutdown(self.fd, libc::SHUT_RDWR) };
        }
    }

    pub(super) fn pending(&self) -> bool {
        self.read_pending() || self.write_pending()
    }

    fn read_pending(&self) -> bool {
        self.workers.read().is_some_and(
            |state| matches!(&*state.borrow(), Receive::Active(request) if request.pending()),
        )
    }

    fn write_pending(&self) -> bool {
        self.workers
            .write()
            .is_some_and(|request| request.borrow().pending())
    }

    fn read_eof(&self) -> bool {
        self.workers
            .read()
            .is_some_and(|state| matches!(*state.borrow(), Receive::Eof))
    }

    pub(super) fn take_read(&self) -> Option<usize> {
        if self.is_aborted() {
            return None;
        }
        let mut state = self.workers.read()?.borrow_mut();
        let Receive::Active(request) = &mut *state else {
            return None;
        };
        let Request::Requested(length) = *request else {
            return None;
        };
        *request = Request::InFlight(length);
        Some(length)
    }

    pub(super) fn finish_read(&self, result: ReadResult) {
        if self.is_aborted() {
            return;
        }
        if let Some(read) = self.workers.read() {
            let mut state = read.borrow_mut();
            if let Receive::Active(Request::InFlight(length)) = *state
                && !matches!(&result, Ok(ReceivedRecord::Record { bytes, .. }) if bytes.len() > length)
            {
                *state = Receive::Active(Request::Complete(length, result));
                return;
            }
        }
        self.abort();
    }

    pub(super) fn take_write(&self) -> Option<WorkerWrite> {
        if self.is_aborted() {
            return None;
        }
        let mut write = self.workers.write()?.borrow_mut();
        let Request::Requested(request) = &*write else {
            return None;
        };
        let owned = WorkerWrite {
            bytes: request.bytes.clone(),
            request_type: request.request_type,
        };
        let previous = std::mem::replace(&mut *write, Request::Idle);
        if let Request::Requested(request) = previous {
            *write = Request::InFlight(request);
        }
        Some(owned)
    }

    pub(super) fn finish_write(&self, result: Result<usize, Errno>) {
        if self.is_aborted() {
            return;
        }
        let Some(write) = self.workers.write() else {
            self.abort();
            return;
        };
        let mut write = write.borrow_mut();
        let previous = std::mem::replace(&mut *write, Request::Idle);
        if let Request::InFlight(request) = previous
            && result.as_ref().map_or(true, |&amount| {
                amount <= request.bytes.len()
                    && (request.request_type == RequestType::ApplicationData
                        || amount == request.bytes.len())
            })
        {
            *write = Request::Complete(request, result);
        } else {
            self.abort();
        }
    }

    fn offloaded(&self, command: c_int) -> bool {
        self.lifecycle.get() == Lifecycle::Ready
            && unsafe { ffi::BIO_ctrl(self.native.as_ptr(), command, 0, null_mut()) > 0 }
    }

    pub(super) fn directions(&self) -> (bool, bool) {
        (self.use_write_worker(), self.use_read_worker())
    }

    fn use_read_worker(&self) -> bool {
        self.workers.read().is_some() && self.offloaded(GET_KTLS_RECV)
    }

    fn use_write_worker(&self) -> bool {
        // OpenSSL can install TX keys as soon as it writes a KeyUpdate.
        // Keep handshake records on the native BIO so that write is not deferred.
        self.workers.write().is_some()
            && self.request_type.get() != RequestType::Explicit(RecordType::HANDSHAKE)
            && self.offloaded(GET_KTLS_SEND)
    }

    // OpenSSL may provide uninitialized allocation space. Only initialize the
    // returned prefix; do not form a Rust byte slice over the caller's buffer.
    unsafe fn read_record(&self, output: *mut u8, len: usize) -> Result<usize, Errno> {
        let mut state = self.workers.read().ok_or(Errno::INVAL)?.borrow_mut();
        let Receive::Active(read) = &mut *state else {
            return Ok(0);
        };
        match read {
            Request::Idle => {
                // Match Linux ktls_read_record's space for header and tag.
                if len < HEADER_LEN + TAG_LEN {
                    return Err(Errno::INVAL);
                }
                *read = Request::Requested((len - HEADER_LEN - TAG_LEN).min(u16::MAX as usize));
                Err(Errno::AGAIN)
            }
            Request::Requested(_) | Request::InFlight(_) => Err(Errno::AGAIN),
            Request::Complete(_, _) => {
                let Request::Complete(_, result) = std::mem::replace(read, Request::Idle) else {
                    unreachable!()
                };
                let ReceivedRecord::Record { bytes, record_type } = result? else {
                    *state = Receive::Eof;
                    return Ok(0);
                };
                if bytes.len() + HEADER_LEN > len {
                    self.abort();
                    return Err(Errno::INVAL);
                }
                let header = [
                    record_type.as_byte(),
                    3,
                    3,
                    (bytes.len() >> 8) as u8,
                    bytes.len() as u8,
                ];
                unsafe {
                    std::ptr::copy_nonoverlapping(header.as_ptr(), output, HEADER_LEN);
                    std::ptr::copy_nonoverlapping(
                        bytes.as_ptr(),
                        output.add(HEADER_LEN),
                        bytes.len(),
                    );
                }
                Ok(HEADER_LEN + bytes.len())
            }
        }
    }

    fn write_record(&self, input: &[u8]) -> Result<usize, Errno> {
        let mut write = self.workers.write().ok_or(Errno::INVAL)?.borrow_mut();
        let request_type = self.request_type.get();
        match &*write {
            Request::Idle => {
                *write = Request::Requested(WorkerWrite {
                    bytes: input.to_vec(),
                    request_type,
                });
                Err(Errno::AGAIN)
            }
            Request::Requested(request)
            | Request::InFlight(request)
            | Request::Complete(request, _) => {
                // No callback pointer survives the call. Compare owned contents
                // and record intent so a different SSL operation cannot steal a
                // completion (notably alerts racing an application write).
                if request.request_type != request_type || request.bytes != input {
                    self.abort();
                    return Err(Errno::INVAL);
                }
                if !matches!(*write, Request::Complete(..)) {
                    return Err(Errno::AGAIN);
                }
                let Request::Complete(_, result) = std::mem::replace(&mut *write, Request::Idle)
                else {
                    unreachable!()
                };
                if result.is_ok() && matches!(request_type, RequestType::Explicit(_)) {
                    self.request_type.set(RequestType::ApplicationData);
                    unsafe {
                        ffi::BIO_ctrl(self.native.as_ptr(), CLEAR_TX_CTRL, 0, null_mut());
                    }
                }
                result
            }
        }
    }
}

impl Drop for WorkerBio {
    fn drop(&mut self) {
        unsafe {
            ffi::BIO_free_all(self.native.as_ptr());
            ffi::BIO_meth_free(self.method.as_ptr());
        }
    }
}

// SSL invokes these callbacks synchronously on the sole TLS owner. The stable
// boxed state and native BIO outlive SSL, and callbacks never keep its buffers.
unsafe fn state<'a>(bio: *mut ffi::BIO) -> Option<&'a WorkerBio> {
    unsafe { ffi::BIO_get_data(bio).cast::<WorkerBio>().as_ref() }
}

unsafe fn result(bio: *mut ffi::BIO, value: Result<usize, Errno>, retry: c_int) -> c_int {
    unsafe {
        ffi::BIO_clear_flags(bio, RETRY_FLAGS);
        match value {
            Ok(amount) => {
                *libc::__errno_location() = 0;
                amount as c_int
            }
            Err(error) => {
                *libc::__errno_location() = error.raw_os_error();
                if matches!(error, Errno::AGAIN | Errno::INTR) {
                    ffi::BIO_set_flags(bio, retry);
                }
                -1
            }
        }
    }
}

unsafe fn copy_retry_flags(bio: *mut ffi::BIO, native: *mut ffi::BIO) {
    unsafe {
        let errno = *libc::__errno_location();
        ffi::BIO_clear_flags(bio, RETRY_FLAGS);
        ffi::BIO_set_flags(bio, BIO_test_flags(native, RETRY_FLAGS));
        *libc::__errno_location() = errno;
    }
}

unsafe extern "C" fn read(bio: *mut ffi::BIO, output: *mut c_char, len: c_int) -> c_int {
    unsafe {
        let Some(state) = state(bio) else {
            return result(bio, Err(Errno::INVAL), RETRY_READ);
        };
        if state.is_aborted() {
            return result(bio, Err(Errno::PIPE), RETRY_READ);
        }
        if state.use_read_worker() {
            if output.is_null() || len <= 0 {
                return result(bio, Ok(0), RETRY_READ);
            }
            return result(
                bio,
                state.read_record(output.cast(), len as usize),
                RETRY_READ,
            );
        }
        let ret = ffi::BIO_read(state.native.as_ptr(), output.cast(), len);
        copy_retry_flags(bio, state.native.as_ptr());
        ret
    }
}

unsafe extern "C" fn write(bio: *mut ffi::BIO, input: *const c_char, len: c_int) -> c_int {
    unsafe {
        let Some(state) = state(bio) else {
            return result(bio, Err(Errno::INVAL), RETRY_WRITE);
        };
        if state.is_aborted() {
            return result(bio, Err(Errno::PIPE), RETRY_WRITE);
        }
        if state.use_write_worker() {
            if input.is_null() || len <= 0 {
                return result(bio, Ok(0), RETRY_WRITE);
            }
            return result(
                bio,
                state.write_record(std::slice::from_raw_parts(input.cast(), len as usize)),
                RETRY_WRITE,
            );
        }
        let ret = ffi::BIO_write(state.native.as_ptr(), input.cast(), len);
        copy_retry_flags(bio, state.native.as_ptr());
        if ret > 0 {
            state.request_type.set(RequestType::ApplicationData);
        }
        ret
    }
}

unsafe extern "C" fn ctrl(
    bio: *mut ffi::BIO,
    command: c_int,
    num: c_long,
    ptr: *mut c_void,
) -> c_long {
    unsafe {
        // A duplicate cannot share this connection's request ownership.
        if command == BIO_CTRL_DUP {
            return 0;
        }
        let Some(state) = state(bio) else {
            return 0;
        };
        if command == SET_KTLS {
            let pending = if num != 0 {
                state.write_pending()
            } else {
                state.read_pending()
            };
            if pending || state.is_aborted() {
                // Installing new keys before a queued operation completes can
                // encrypt/decrypt that operation with the wrong record epoch.
                state.abort();
                result(bio, Err(Errno::INVAL), RETRY_WRITE);
                return 0;
            }
        }
        if command == SET_TX_CTRL || command == CLEAR_TX_CTRL {
            let next = if command == SET_TX_CTRL {
                let Ok(byte) = u8::try_from(num) else {
                    result(bio, Err(Errno::INVAL), RETRY_WRITE);
                    return 0;
                };
                RequestType::Explicit(RecordType::from_byte(byte))
            } else {
                RequestType::ApplicationData
            };
            if state.write_pending() && next != state.request_type.get() {
                state.abort();
                result(bio, Err(Errno::INVAL), RETRY_WRITE);
                return 0;
            }
            state.request_type.set(next);
        }
        if command == ffi::BIO_CTRL_EOF && state.read_eof() {
            return 1;
        }
        let ret = ffi::BIO_ctrl(state.native.as_ptr(), command, num, ptr);
        copy_retry_flags(bio, state.native.as_ptr());
        ret
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;

    fn read_record(state: &WorkerBio, output: &mut [u8]) -> Result<usize, Errno> {
        unsafe { state.read_record(output.as_mut_ptr(), output.len()) }
    }

    struct Fixture {
        bio: NonNull<ffi::BIO>,
        state: Box<WorkerBio>,
        _socket: UnixStream,
        _peer: UnixStream,
    }

    impl Fixture {
        fn new() -> Self {
            let (socket, peer) = UnixStream::pair().unwrap();
            socket.set_nonblocking(true).unwrap();
            let native =
                NonNull::new(unsafe { ffi::BIO_new_socket(socket.as_raw_fd(), 0) }).unwrap();
            let (bio, state) =
                WorkerBio::new(native, socket.as_raw_fd(), WorkerDirections::Both).unwrap();
            Self {
                bio,
                state,
                _socket: socket,
                _peer: peer,
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            unsafe { ffi::BIO_free_all(self.bio.as_ptr()) };
        }
    }

    #[test]
    fn read_claim_is_unique_and_synthesizes_record_header() {
        let fixture = Fixture::new();
        let state = &fixture.state;
        let mut output = [0; 128];
        assert_eq!(read_record(state, &mut output), Err(Errno::AGAIN));
        assert_eq!(state.take_read(), Some(107));
        assert_eq!(state.take_read(), None);
        assert_eq!(read_record(state, &mut output), Err(Errno::AGAIN));
        state.finish_read(Ok(ReceivedRecord::Record {
            bytes: b"alert".to_vec(),
            record_type: RecordType::ALERT,
        }));
        assert_eq!(state.take_read(), None);
        assert_eq!(read_record(state, &mut output), Ok(10));
        assert_eq!(&output[..10], b"\x15\x03\x03\x00\x05alert");
        assert_eq!(read_record(state, &mut output), Err(Errno::AGAIN));
        assert_eq!(state.take_read(), Some(107));
        state.finish_read(Ok(ReceivedRecord::Eof));
        assert_eq!(read_record(state, &mut output), Ok(0));
        assert_eq!(
            unsafe { ffi::BIO_ctrl(fixture.bio.as_ptr(), ffi::BIO_CTRL_EOF, 0, null_mut()) },
            1
        );
        assert_eq!(read_record(state, &mut output), Ok(0));
        assert_eq!(state.take_read(), None);
        assert_eq!(state.write_record(b"reply"), Err(Errno::AGAIN));
        assert_eq!(state.take_write().unwrap().bytes, b"reply");
        state.finish_write(Ok(5));
        assert_eq!(state.write_record(b"reply"), Ok(5));
    }

    #[test]
    fn read_errors_and_invalid_completions_are_not_lost() {
        let fixture = Fixture::new();
        let state = &fixture.state;
        assert_eq!(read_record(state, &mut [0; 20]), Err(Errno::INVAL));
        assert_eq!(state.take_read(), None);
        assert_eq!(read_record(state, &mut [0; 64]), Err(Errno::AGAIN));
        assert_eq!(state.take_read(), Some(43));
        state.finish_read(Err(Errno::BADMSG));
        assert_eq!(read_record(state, &mut [0; 64]), Err(Errno::BADMSG));
        assert_eq!(read_record(state, &mut [0; 64]), Err(Errno::AGAIN));
        state.take_read().unwrap();
        state.finish_read(Ok(ReceivedRecord::Record {
            bytes: vec![0; 44],
            record_type: RecordType::APPLICATION_DATA,
        }));
        assert!(state.is_aborted());
        assert_eq!(state.take_read(), None);
    }

    #[test]
    fn write_owns_identity_and_handles_partial_application_completion() {
        let fixture = Fixture::new();
        let state = &fixture.state;
        let input = b"plaintext".to_vec();
        assert_eq!(state.write_record(&input), Err(Errno::AGAIN));
        drop(input);
        let request = state.take_write().unwrap();
        assert_eq!(request.bytes, b"plaintext");
        assert_eq!(request.request_type, RequestType::ApplicationData);
        assert!(state.take_write().is_none());
        assert_eq!(state.write_record(b"plaintext"), Err(Errno::AGAIN));
        state.finish_write(Ok(3));
        assert_eq!(state.write_record(b"plaintext"), Ok(3));
        assert_eq!(state.write_record(b"intext"), Err(Errno::AGAIN));
        assert_eq!(state.take_write().unwrap().bytes, b"intext");
        state.finish_write(Err(Errno::PIPE));
        assert_eq!(state.write_record(b"intext"), Err(Errno::PIPE));
    }

    #[test]
    fn incompatible_write_cannot_consume_a_completion() {
        for complete in [false, true] {
            let fixture = Fixture::new();
            let state = &fixture.state;
            assert_eq!(state.write_record(b"one"), Err(Errno::AGAIN));
            state.take_write().unwrap();
            if complete {
                state.finish_write(Ok(3));
            }
            assert_eq!(state.write_record(b"two"), Err(Errno::INVAL));
            assert!(state.is_aborted());
        }
    }

    #[test]
    fn control_intent_is_preserved_and_cannot_overtake_a_write() {
        let fixture = Fixture::new();
        let state = &fixture.state;
        unsafe { ffi::BIO_ctrl(fixture.bio.as_ptr(), SET_TX_CTRL, 21, null_mut()) };
        assert_eq!(state.write_record(&[1, 0]), Err(Errno::AGAIN));
        assert_eq!(
            state.take_write().unwrap().request_type,
            RequestType::Explicit(RecordType::ALERT)
        );
        state.finish_write(Ok(2));
        assert_eq!(state.write_record(&[1, 0]), Ok(2));
        assert_eq!(state.request_type.get(), RequestType::ApplicationData);

        assert_eq!(state.write_record(b"data"), Err(Errno::AGAIN));
        state.take_write().unwrap();
        unsafe { ffi::BIO_ctrl(fixture.bio.as_ptr(), SET_TX_CTRL, 21, null_mut()) };
        assert!(state.is_aborted());
        assert!(state.take_write().is_none());
    }

    #[test]
    fn explicit_application_record_is_not_an_ordinary_send() {
        let fixture = Fixture::new();
        let type_number = c_long::from(RecordType::APPLICATION_DATA.as_byte());
        assert_eq!(
            unsafe {
                ffi::BIO_ctrl(
                    fixture.bio.as_ptr(),
                    SET_TX_CTRL,
                    type_number + 256,
                    null_mut(),
                )
            },
            0
        );
        assert_eq!(unsafe { *libc::__errno_location() }, libc::EINVAL);
        unsafe { ffi::BIO_ctrl(fixture.bio.as_ptr(), SET_TX_CTRL, type_number, null_mut()) };
        assert_eq!(fixture.state.write_record(b"data"), Err(Errno::AGAIN));
        assert_eq!(
            fixture.state.take_write().unwrap().request_type,
            RequestType::Explicit(RecordType::APPLICATION_DATA)
        );
    }

    #[test]
    fn unsolicited_and_partial_control_completions_abort() {
        let fixture = Fixture::new();
        fixture.state.finish_write(Ok(1));
        assert!(fixture.state.is_aborted());
        let fixture = Fixture::new();
        fixture.state.finish_read(Err(Errno::AGAIN));
        assert!(fixture.state.is_aborted());
        let fixture = Fixture::new();
        fixture
            .state
            .request_type
            .set(RequestType::Explicit(RecordType::ALERT));
        assert_eq!(fixture.state.write_record(&[1, 0]), Err(Errno::AGAIN));
        fixture.state.take_write().unwrap();
        fixture.state.finish_write(Ok(1));
        assert!(fixture.state.is_aborted());
    }

    #[test]
    fn native_fallback_preserves_errno_retry_and_controls() {
        let mut fixture = Fixture::new();
        for ready in [false, true] {
            fixture.state.update_handshake(ready);
            assert_eq!(
                unsafe { ffi::BIO_read(fixture.bio.as_ptr(), [0u8; 64].as_mut_ptr().cast(), 64) },
                -1
            );
            assert_eq!(unsafe { *libc::__errno_location() }, libc::EAGAIN);
            assert_eq!(
                unsafe { BIO_test_flags(fixture.bio.as_ptr(), RETRY_FLAGS) },
                RETRY_READ
            );
            assert_eq!(fixture.state.take_read(), None);
        }
        assert_eq!(
            unsafe {
                ffi::BIO_ctrl(
                    fixture.bio.as_ptr(),
                    105, /* BIO_C_GET_FD */
                    0,
                    null_mut(),
                )
            },
            fixture._socket.as_raw_fd() as c_long
        );
        assert_eq!(
            unsafe { ffi::BIO_write(fixture.bio.as_ptr(), b"x".as_ptr().cast(), 1) },
            1
        );
        let mut byte = [0];
        std::io::Read::read_exact(&mut fixture._peer, &mut byte).unwrap();
        assert_eq!(byte, *b"x");
        assert!(fixture.state.take_write().is_none());
    }

    #[test]
    fn empty_record_initializes_header_without_reporting_eof() {
        let fixture = Fixture::new();
        let mut output = [std::mem::MaybeUninit::<u8>::uninit(); 64];
        let pointer = output.as_mut_ptr().cast();
        unsafe {
            assert_eq!(
                fixture.state.read_record(pointer, output.len()),
                Err(Errno::AGAIN)
            );
            fixture.state.take_read().unwrap();
            fixture.state.finish_read(Ok(ReceivedRecord::Record {
                bytes: Vec::new(),
                record_type: RecordType::APPLICATION_DATA,
            }));
            assert_eq!(fixture.state.read_record(pointer, output.len()), Ok(5));
            assert_eq!(
                std::slice::from_raw_parts(pointer, 5),
                b"\x17\x03\x03\x00\x00"
            );
        }
        assert!(!fixture.state.read_eof());
        assert!(!fixture.state.is_aborted());
    }

    #[test]
    fn claims_finish_or_abort_only_their_issuing_bio() {
        use crate::TlsServer;
        use openssl::ssl::{Ssl, SslContext, SslMethod};

        let context = SslContext::builder(SslMethod::tls()).unwrap().build();
        let connection = || {
            let (socket, peer) = UnixStream::pair().unwrap();
            let ssl = Ssl::new(&context).unwrap();
            let tls =
                TlsServer::from_worker_socket(ssl, socket.into(), false, true, false).unwrap();
            (tls, peer)
        };
        let (first, _first_peer) = connection();
        let (second, _second_peer) = connection();
        let first_bio = first.inner.worker().unwrap();
        let second_bio = second.inner.worker().unwrap();
        let mut output = [0; 64];
        assert_eq!(read_record(first_bio, &mut output), Err(Errno::AGAIN));
        assert_eq!(read_record(second_bio, &mut output), Err(Errno::AGAIN));
        let (_, first_claim) = first.take_worker_read().unwrap();
        let (_, second_claim) = second.take_worker_read().unwrap();
        first_claim.complete(Ok(ReceivedRecord::Eof));
        assert_eq!(read_record(first_bio, &mut output), Ok(0));
        assert_eq!(read_record(second_bio, &mut output), Err(Errno::AGAIN));
        drop(second_claim);
        assert!(second_bio.is_aborted());
        assert!(!first_bio.is_aborted());
    }

    #[test]
    fn duplication_is_rejected_and_uninitialized_bio_is_safe() {
        unsafe extern "C" {
            fn BIO_dup_chain(bio: *mut ffi::BIO) -> *mut ffi::BIO;
        }
        let fixture = Fixture::new();
        unsafe {
            assert!(BIO_dup_chain(fixture.bio.as_ptr()).is_null());
            let empty = ffi::BIO_new(fixture.state.method.as_ptr());
            assert!(!empty.is_null());
            // Exercise the callbacks directly as BIO_read normally rejects an
            // uninitialized BIO before invoking its method.
            assert_eq!(read(empty, [0u8; 64].as_mut_ptr().cast(), 64), -1);
            assert_eq!(write(empty, b"x".as_ptr().cast(), 1), -1);
            assert_eq!(ctrl(empty, ffi::BIO_CTRL_FLUSH, 0, null_mut()), 0);
            ffi::BIO_free_all(empty);
        }
        assert!(!fixture.state.is_aborted());
    }

    #[test]
    fn rekey_cannot_overtake_pending_io_in_its_direction() {
        for transmit in [false, true] {
            for in_flight in [false, true] {
                let fixture = Fixture::new();
                if transmit {
                    assert_eq!(fixture.state.write_record(b"old key"), Err(Errno::AGAIN));
                    if in_flight {
                        fixture.state.take_write().unwrap();
                    }
                } else {
                    assert_eq!(read_record(&fixture.state, &mut [0; 64]), Err(Errno::AGAIN));
                    if in_flight {
                        fixture.state.take_read().unwrap();
                    }
                }
                // A null crypto-info pointer is safe here only because the
                // wrapper must reject the control before reaching native BIO.
                assert_eq!(
                    unsafe {
                        ffi::BIO_ctrl(
                            fixture.bio.as_ptr(),
                            SET_KTLS,
                            c_long::from(transmit),
                            null_mut(),
                        )
                    },
                    0
                );
                assert!(fixture.state.is_aborted());
                assert_eq!(fixture.state.directions(), (false, false));
            }
        }
    }

    #[test]
    fn handshake_refresh_does_not_revive_aborted_bio() {
        let fixture = Fixture::new();
        fixture.state.abort();
        for finished in [true, false] {
            fixture.state.update_handshake(finished);
            assert_eq!(
                unsafe { ffi::BIO_read(fixture.bio.as_ptr(), [0u8; 64].as_mut_ptr().cast(), 64) },
                -1
            );
            assert_eq!(unsafe { *libc::__errno_location() }, libc::EPIPE);
        }
    }
}
