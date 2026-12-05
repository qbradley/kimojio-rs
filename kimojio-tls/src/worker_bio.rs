// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Interposes only completed-handshake kTLS I/O. The native socket BIO remains
//! responsible for negotiation, fallback, and every provider control operation.

use super::{TlsServerError, WorkerWrite, ffi, get_ssl_error};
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
const HANDSHAKE_RECORD: u8 = 22;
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

type ReadResult = Result<(Vec<u8>, Option<u8>), Errno>;
type WriteResult = Result<usize, Errno>;

pub(super) struct WorkerBio {
    // The SSL object owns the wrapper BIO and must be freed before this object.
    native: NonNull<ffi::BIO>,
    method: NonNull<ffi::BIO_METHOD>,
    fd: RawFd,
    pub(super) ready: Cell<bool>,
    pub(super) aborted: Cell<bool>,
    read_worker: bool,
    write_worker: bool,
    read: RefCell<Request<usize, ReadResult>>,
    write: RefCell<Request<WorkerWrite, WriteResult>>,
    record_type: Cell<Option<u8>>,
    eof: Cell<bool>,
}

impl WorkerBio {
    /// Takes ownership of the native BIO, including on failure. The returned
    /// box must outlive the wrapper, and must not move out of its allocation.
    pub(super) fn new(
        native: NonNull<ffi::BIO>,
        fd: RawFd,
        read_worker: bool,
        write_worker: bool,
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
                ready: Cell::new(false),
                aborted: Cell::new(false),
                read_worker,
                write_worker,
                read: RefCell::new(Request::Idle),
                write: RefCell::new(Request::Idle),
                record_type: Cell::new(None),
                eof: Cell::new(false),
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

    pub(super) fn abort(&self) {
        if !self.aborted.replace(true) {
            // fd stays owned by the TLS handle, including during cancellation.
            unsafe { libc::shutdown(self.fd, libc::SHUT_RDWR) };
        }
    }

    pub(super) fn pending(&self) -> bool {
        self.read.borrow().pending() || self.write.borrow().pending()
    }

    pub(super) fn take_read(&self) -> Option<usize> {
        if self.aborted.get() {
            return None;
        }
        let mut read = self.read.borrow_mut();
        if let Request::Requested(length) = *read {
            *read = Request::InFlight(length);
            Some(length)
        } else {
            None
        }
    }

    pub(super) fn finish_read(&self, result: ReadResult) {
        if self.aborted.get() {
            return;
        }
        let mut read = self.read.borrow_mut();
        if let Request::InFlight(length) = *read
            && result.as_ref().map_or(true, |(bytes, record_type)| {
                bytes.len() <= length && (record_type.is_some() || bytes.is_empty())
            })
        {
            *read = Request::Complete(length, result);
        } else {
            self.abort();
        }
    }

    pub(super) fn take_write(&self) -> Option<WorkerWrite> {
        if self.aborted.get() {
            return None;
        }
        let mut write = self.write.borrow_mut();
        let Request::Requested(request) = &*write else {
            return None;
        };
        let owned = WorkerWrite {
            bytes: request.bytes.clone(),
            record_type: request.record_type,
        };
        let previous = std::mem::replace(&mut *write, Request::Idle);
        if let Request::Requested(request) = previous {
            *write = Request::InFlight(request);
        }
        Some(owned)
    }

    pub(super) fn finish_write(&self, result: WriteResult) {
        if self.aborted.get() {
            return;
        }
        let mut write = self.write.borrow_mut();
        let previous = std::mem::replace(&mut *write, Request::Idle);
        if let Request::InFlight(request) = previous
            && result.as_ref().map_or(true, |&amount| {
                amount <= request.bytes.len()
                    && (request.record_type.is_none() || amount == request.bytes.len())
            })
        {
            *write = Request::Complete(request, result);
        } else {
            self.abort();
        }
    }

    fn offloaded(&self, command: c_int) -> bool {
        self.ready.get()
            && unsafe { ffi::BIO_ctrl(self.native.as_ptr(), command, 0, null_mut()) > 0 }
    }

    pub(super) fn directions(&self) -> (bool, bool) {
        if self.aborted.get() {
            return (false, false);
        }
        (
            self.use_write_worker(),
            self.read_worker && self.offloaded(GET_KTLS_RECV),
        )
    }

    fn use_write_worker(&self) -> bool {
        // OpenSSL can install TX keys as soon as it writes a KeyUpdate.
        // Keep handshake records on the native BIO so that write is not deferred.
        self.write_worker
            && self.record_type.get() != Some(HANDSHAKE_RECORD)
            && self.offloaded(GET_KTLS_SEND)
    }

    // OpenSSL may provide uninitialized allocation space. Only initialize the
    // returned prefix; do not form a Rust byte slice over the caller's buffer.
    unsafe fn read_record(&self, output: *mut u8, len: usize) -> Result<usize, Errno> {
        let mut read = self.read.borrow_mut();
        match &*read {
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
                let Request::Complete(_, result) = std::mem::replace(&mut *read, Request::Idle)
                else {
                    unreachable!()
                };
                let (bytes, record_type) = result?;
                let Some(record_type) = record_type else {
                    self.eof.set(true);
                    return Ok(0);
                };
                if bytes.len() + HEADER_LEN > len {
                    self.abort();
                    return Err(Errno::INVAL);
                }
                let header = [
                    record_type,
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
        let mut write = self.write.borrow_mut();
        let record_type = self.record_type.get();
        match &*write {
            Request::Idle => {
                *write = Request::Requested(WorkerWrite {
                    bytes: input.to_vec(),
                    record_type,
                });
                Err(Errno::AGAIN)
            }
            Request::Requested(request)
            | Request::InFlight(request)
            | Request::Complete(request, _) => {
                // No callback pointer survives the call. Compare owned contents
                // and record intent so a different SSL operation cannot steal a
                // completion (notably alerts racing an application write).
                if request.record_type != record_type || request.bytes != input {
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
                if result.is_ok() && record_type.is_some() {
                    self.record_type.set(None);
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
        if state.aborted.get() {
            return result(bio, Err(Errno::PIPE), RETRY_READ);
        }
        if state.read_worker && state.offloaded(GET_KTLS_RECV) {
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
        if state.aborted.get() {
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
            state.record_type.set(None);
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
                state.write.borrow().pending()
            } else {
                state.read.borrow().pending()
            };
            if pending || state.aborted.get() {
                // Installing new keys before a queued operation completes can
                // encrypt/decrypt that operation with the wrong record epoch.
                state.abort();
                result(bio, Err(Errno::INVAL), RETRY_WRITE);
                return 0;
            }
        }
        if command == SET_TX_CTRL || command == CLEAR_TX_CTRL {
            let next = (command == SET_TX_CTRL).then_some(num as u8);
            if state.write.borrow().pending() && next != state.record_type.get() {
                state.abort();
                result(bio, Err(Errno::INVAL), RETRY_WRITE);
                return 0;
            }
            state.record_type.set(next);
        }
        if command == ffi::BIO_CTRL_EOF && state.eof.get() {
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
            let (bio, state) = WorkerBio::new(native, socket.as_raw_fd(), true, true).unwrap();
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
        state.finish_read(Ok((b"alert".to_vec(), Some(21))));
        assert_eq!(state.take_read(), None);
        assert_eq!(read_record(state, &mut output), Ok(10));
        assert_eq!(&output[..10], b"\x15\x03\x03\x00\x05alert");
        assert_eq!(read_record(state, &mut output), Err(Errno::AGAIN));
        assert_eq!(state.take_read(), Some(107));
        state.finish_read(Ok((Vec::new(), None)));
        assert_eq!(read_record(state, &mut output), Ok(0));
        assert_eq!(
            unsafe { ffi::BIO_ctrl(fixture.bio.as_ptr(), ffi::BIO_CTRL_EOF, 0, null_mut()) },
            1
        );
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
        state.finish_read(Ok((vec![0; 44], Some(23))));
        assert!(state.aborted.get());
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
        assert_eq!(request.record_type, None);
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
            assert!(state.aborted.get());
        }
    }

    #[test]
    fn control_intent_is_preserved_and_cannot_overtake_a_write() {
        let fixture = Fixture::new();
        let state = &fixture.state;
        unsafe { ffi::BIO_ctrl(fixture.bio.as_ptr(), SET_TX_CTRL, 21, null_mut()) };
        assert_eq!(state.write_record(&[1, 0]), Err(Errno::AGAIN));
        assert_eq!(state.take_write().unwrap().record_type, Some(21));
        state.finish_write(Ok(2));
        assert_eq!(state.write_record(&[1, 0]), Ok(2));
        assert_eq!(state.record_type.get(), None);

        assert_eq!(state.write_record(b"data"), Err(Errno::AGAIN));
        state.take_write().unwrap();
        unsafe { ffi::BIO_ctrl(fixture.bio.as_ptr(), SET_TX_CTRL, 21, null_mut()) };
        assert!(state.aborted.get());
        assert!(state.take_write().is_none());
    }

    #[test]
    fn unsolicited_and_partial_control_completions_abort() {
        let fixture = Fixture::new();
        fixture.state.finish_write(Ok(1));
        assert!(fixture.state.aborted.get());
        let fixture = Fixture::new();
        fixture.state.finish_read(Err(Errno::AGAIN));
        assert!(fixture.state.aborted.get());
        let fixture = Fixture::new();
        fixture.state.record_type.set(Some(21));
        assert_eq!(fixture.state.write_record(&[1, 0]), Err(Errno::AGAIN));
        fixture.state.take_write().unwrap();
        fixture.state.finish_write(Ok(1));
        assert!(fixture.state.aborted.get());
    }

    #[test]
    fn native_fallback_preserves_errno_retry_and_controls() {
        let mut fixture = Fixture::new();
        for ready in [false, true] {
            fixture.state.ready.set(ready);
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
            fixture.state.finish_read(Ok((Vec::new(), Some(23))));
            assert_eq!(fixture.state.read_record(pointer, output.len()), Ok(5));
            assert_eq!(
                std::slice::from_raw_parts(pointer, 5),
                b"\x17\x03\x03\x00\x00"
            );
        }
        assert!(!fixture.state.eof.get());
        assert!(!fixture.state.aborted.get());
    }

    #[test]
    fn eof_completion_cannot_contain_payload() {
        let fixture = Fixture::new();
        assert_eq!(read_record(&fixture.state, &mut [0; 64]), Err(Errno::AGAIN));
        fixture.state.take_read().unwrap();
        fixture.state.finish_read(Ok((vec![1], None)));
        assert!(fixture.state.aborted.get());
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
        assert!(!fixture.state.aborted.get());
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
                assert!(fixture.state.aborted.get());
                assert_eq!(fixture.state.directions(), (false, false));
            }
        }
    }
}
