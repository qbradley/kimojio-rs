// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Stages owned socket requests for OpenSSL's synchronous BIO callbacks.
//!
//! The completion socket stages every read and write, starting at the first
//! handshake message. The native BIO still handles controls and key installation.
//! The legacy socket API can instead transfer bytes directly, optionally staging
//! offloaded I/O after the handshake.
//!
//! Each direction tracks one request from idle to requested, in flight, and
//! complete. The callback asks OpenSSL to retry while the runtime performs the
//! request. On retry, the BIO returns the result to OpenSSL. No callback buffer
//! pointer leaves the BIO. A write moves its owned payload into the request.
//! The BIO compares the returned bytes and record type before acknowledging
//! the retry. Reads return wire bytes as-is or reconstruct the header OpenSSL
//! expects for offloaded plaintext. Receive EOF leaves writes available.
//!
//! In completion mode, a typed write, including TLS 1.3 KeyUpdate, succeeds
//! only after the whole record completes. OpenSSL can then install new keys.
//! The BIO aborts if key installation would overtake a pending request in that direction.

#![deny(unsafe_code)]

#[allow(unsafe_code)]
mod openssl_adapter;

pub(super) use openssl_adapter::WorkerSsl;

use super::{ReceivedRecord, RecordType, RequestType, WorkerWrite};
use openssl_adapter::NativeBio;
use rustix_uring::Errno;
use std::cell::{Cell, RefCell};
use std::os::raw::{c_int, c_long};

const SET_KTLS: c_int = 72;
const SET_TX_CTRL: c_int = 74;
const CLEAR_TX_CTRL: c_int = 75;
const HEADER_LEN: usize = 5;
const TAG_LEN: usize = 16;

struct ReadChunk {
    header: Option<[u8; HEADER_LEN]>,
    bytes: Vec<u8>,
    len: usize,
}

enum Control {
    Forward,
    Return(c_long),
    Reject(Errno),
}

enum Request<T, R, I = T> {
    Idle,
    Requested(T),
    InFlight(I),
    Complete(T, R),
}

impl<T, R, I> Request<T, R, I> {
    fn pending(&self) -> bool {
        !matches!(self, Self::Idle)
    }
}

type ReadResult = Result<ReceivedRecord, Errno>;
type WriteRequest = Request<WorkerWrite, Result<usize, Errno>, WriteIdentity>;

#[derive(PartialEq, Eq)]
struct WriteIdentity {
    allocation: usize,
    len: usize,
    request_type: RequestType,
}

impl From<&WorkerWrite> for WriteIdentity {
    fn from(write: &WorkerWrite) -> Self {
        Self {
            allocation: write.bytes.as_ptr().addr(),
            len: write.bytes.len(),
            request_type: write.request_type,
        }
    }
}

pub(super) enum WorkerDirections {
    Neither,
    Read,
    Write,
    Both,
    Completion,
}

impl WorkerDirections {
    pub(super) fn from_flags(read: bool, write: bool) -> Self {
        match (read, write) {
            (true, false) => Self::Read,
            (false, true) => Self::Write,
            (true, true) => Self::Both,
            (false, false) => Self::Neither,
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
    Active(Request<ReadSpec, ReadResult>),
    Eof,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ReadSpec {
    pub(super) max_len: usize,
    pub(super) offloaded: bool,
}

struct Worker<T> {
    state: RefCell<T>,
    spare: Cell<Vec<u8>>,
}

impl<T> Worker<T> {
    fn new(state: T) -> Self {
        Self {
            state: RefCell::new(state),
            spare: Cell::default(),
        }
    }
}

type ReadWorker = Worker<Receive>;
type WriteWorker = Worker<WriteRequest>;

enum Workers {
    Neither,
    Read(ReadWorker),
    Write(WriteWorker),
    Both(ReadWorker, WriteWorker),
}

impl Workers {
    fn new(directions: WorkerDirections) -> Self {
        let read = Worker::new(Receive::Active(Request::Idle));
        let write = Worker::new(Request::Idle);
        match directions {
            WorkerDirections::Neither => Self::Neither,
            WorkerDirections::Read => Self::Read(read),
            WorkerDirections::Write => Self::Write(write),
            WorkerDirections::Both | WorkerDirections::Completion => Self::Both(read, write),
        }
    }

    fn read(&self) -> Option<&ReadWorker> {
        match self {
            Self::Read(read) | Self::Both(read, _) => Some(read),
            Self::Neither | Self::Write(_) => None,
        }
    }

    fn write(&self) -> Option<&WriteWorker> {
        match self {
            Self::Write(write) | Self::Both(_, write) => Some(write),
            Self::Neither | Self::Read(_) => None,
        }
    }
}

pub(super) struct WorkerBio {
    native: NativeBio,
    lifecycle: Cell<Lifecycle>,
    workers: Workers,
    completion_only: bool,
    request_type: Cell<RequestType>,
}

impl WorkerBio {
    fn new(native: NativeBio, directions: WorkerDirections) -> Self {
        Self {
            native,
            lifecycle: Cell::new(Lifecycle::Handshaking),
            completion_only: matches!(directions, WorkerDirections::Completion),
            workers: Workers::new(directions),
            request_type: Cell::new(RequestType::ApplicationData),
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
            self.native.abort();
        }
    }

    fn read_pending(&self) -> bool {
        self.workers.read().is_some_and(
            |worker| matches!(&*worker.state.borrow(), Receive::Active(request) if request.pending()),
        )
    }

    pub(super) fn write_pending(&self) -> bool {
        self.workers
            .write()
            .is_some_and(|worker| worker.state.borrow().pending())
    }

    fn read_eof(&self) -> bool {
        self.workers
            .read()
            .is_some_and(|worker| matches!(*worker.state.borrow(), Receive::Eof))
    }

    pub(super) fn take_read(&self) -> Option<ReadSpec> {
        if self.is_aborted() {
            return None;
        }
        let mut state = self.workers.read()?.state.borrow_mut();
        let Receive::Active(request) = &mut *state else {
            return None;
        };
        let Request::Requested(spec) = *request else {
            return None;
        };
        *request = Request::InFlight(spec);
        Some(spec)
    }

    pub(super) fn take_read_buffer(&self) -> Vec<u8> {
        self.workers.read().unwrap().spare.take()
    }

    fn recycle_read(&self, bytes: Vec<u8>) {
        self.workers.read().unwrap().spare.set(bytes);
    }

    pub(super) fn finish_read(&self, result: ReadResult) {
        if self.is_aborted() {
            return;
        }
        if let Some(read) = self.workers.read() {
            let mut state = read.state.borrow_mut();
            if let Receive::Active(Request::InFlight(spec)) = *state {
                let valid = match &result {
                    Ok(ReceivedRecord::Record { bytes, len, .. }) => {
                        spec.offloaded && *len <= spec.max_len && *len <= bytes.len()
                    }
                    Ok(ReceivedRecord::Wire { bytes, len }) => {
                        !spec.offloaded && *len != 0 && *len <= spec.max_len && *len <= bytes.len()
                    }
                    Ok(ReceivedRecord::Eof) | Err(_) => true,
                };
                if valid {
                    *state = Receive::Active(Request::Complete(spec, result));
                    return;
                }
            }
        }
        self.abort();
    }

    pub(super) fn take_write(&self) -> Option<WorkerWrite> {
        if self.is_aborted() {
            return None;
        }
        let mut write = self.workers.write()?.state.borrow_mut();
        if !matches!(*write, Request::Requested(_)) {
            return None;
        }
        let Request::Requested(request) = std::mem::replace(&mut *write, Request::Idle) else {
            unreachable!()
        };
        *write = Request::InFlight(WriteIdentity::from(&request));
        Some(request)
    }

    pub(super) fn finish_write(&self, request: WorkerWrite, result: Result<usize, Errno>) {
        if self.is_aborted() {
            return;
        }
        let Some(write) = self.workers.write() else {
            self.abort();
            return;
        };
        let mut write = write.state.borrow_mut();
        let previous = std::mem::replace(&mut *write, Request::Idle);
        if let Request::InFlight(identity) = previous
            && identity == WriteIdentity::from(&request)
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

    pub(super) fn directions(&self) -> (bool, bool) {
        if self.is_aborted() {
            return (false, false);
        }
        (self.use_write_worker(), self.use_read_worker())
    }

    fn use_read_worker(&self) -> bool {
        self.completion_only
            || self.workers.read().is_some_and(|worker| {
                // A retry can enter OpenSSL's post-handshake state. Only a new
                // read can choose between the worker and the native BIO.
                !matches!(*worker.state.borrow(), Receive::Active(Request::Idle))
                    || (self.lifecycle.get() == Lifecycle::Ready && self.native.receive_offloaded())
            })
    }

    fn use_write_worker(&self) -> bool {
        self.completion_only
            || self.write_pending()
            || (self.workers.write().is_some()
                && self.request_type.get() != RequestType::Explicit(RecordType::HANDSHAKE)
                && self.lifecycle.get() == Lifecycle::Ready
                && self.native.send_offloaded())
    }

    fn read_record(&self, len: usize) -> Result<Option<ReadChunk>, Errno> {
        let mut state = self.workers.read().ok_or(Errno::INVAL)?.state.borrow_mut();
        let Receive::Active(read) = &mut *state else {
            return Ok(None);
        };
        match read {
            Request::Idle => {
                let offloaded = !self.completion_only || self.native.receive_offloaded();
                let max_len = if offloaded {
                    // Match the native BIO's space for the TLS header and tag.
                    len.checked_sub(HEADER_LEN + TAG_LEN)
                        .ok_or(Errno::INVAL)?
                        .min(u16::MAX as usize)
                } else {
                    len
                };
                *read = Request::Requested(ReadSpec { max_len, offloaded });
                Err(Errno::AGAIN)
            }
            Request::Requested(_) | Request::InFlight(_) => Err(Errno::AGAIN),
            Request::Complete(_, _) => {
                let Request::Complete(_, result) = std::mem::replace(read, Request::Idle) else {
                    unreachable!()
                };
                let chunk = match result? {
                    ReceivedRecord::Eof => {
                        *state = Receive::Eof;
                        return Ok(None);
                    }
                    ReceivedRecord::Wire { bytes, len } => ReadChunk {
                        header: None,
                        bytes,
                        len,
                    },
                    ReceivedRecord::Record {
                        bytes,
                        len,
                        record_type,
                    } => ReadChunk {
                        header: Some([record_type.as_byte(), 3, 3, (len >> 8) as u8, len as u8]),
                        bytes,
                        len,
                    },
                };
                if chunk.len + chunk.header.as_ref().map_or(0, |header| header.len()) > len {
                    self.abort();
                    return Err(Errno::INVAL);
                }
                Ok(Some(chunk))
            }
        }
    }

    fn write_record(&self, input: &[u8]) -> Result<usize, Errno> {
        let worker = self.workers.write().ok_or(Errno::INVAL)?;
        let mut write = worker.state.borrow_mut();
        let request_type = self.request_type.get();
        match &*write {
            Request::Idle => {
                let mut bytes = worker.spare.take();
                bytes.clear();
                bytes.extend_from_slice(input);
                *write = Request::Requested(WorkerWrite {
                    bytes,
                    request_type,
                });
                Err(Errno::AGAIN)
            }
            Request::InFlight(identity) => {
                // The ring owns the bytes. Check their contents on retry
                // after the CQE, before acknowledging any progress to SSL.
                if identity.request_type != request_type || identity.len != input.len() {
                    self.abort();
                    return Err(Errno::INVAL);
                }
                Err(Errno::AGAIN)
            }
            Request::Requested(request) | Request::Complete(request, _) => {
                if request.request_type != request_type || request.bytes != input {
                    self.abort();
                    return Err(Errno::INVAL);
                }
                if !matches!(*write, Request::Complete(..)) {
                    return Err(Errno::AGAIN);
                }
                let Request::Complete(request, result) =
                    std::mem::replace(&mut *write, Request::Idle)
                else {
                    unreachable!()
                };
                worker.spare.set(request.bytes);
                if result.is_ok() {
                    self.did_write();
                }
                result
            }
        }
    }

    fn did_write(&self) {
        if matches!(self.request_type.get(), RequestType::Explicit(_)) {
            self.request_type.set(RequestType::ApplicationData);
        }
    }

    fn control(&self, command: c_int, num: c_long) -> Control {
        // A duplicate cannot share this connection's request ownership.
        if command == openssl_adapter::BIO_CTRL_DUP {
            return Control::Return(0);
        }
        if command == SET_KTLS {
            let pending = if num != 0 {
                self.write_pending()
            } else {
                self.read_pending()
            };
            if pending || self.is_aborted() {
                // Installing new keys before a queued operation completes can
                // encrypt/decrypt that operation with the wrong record epoch.
                self.abort();
                return Control::Reject(Errno::INVAL);
            }
        }
        if matches!(command, SET_TX_CTRL | CLEAR_TX_CTRL) {
            let next = if command == SET_TX_CTRL {
                let Ok(byte) = u8::try_from(num) else {
                    return Control::Reject(Errno::INVAL);
                };
                RequestType::Explicit(RecordType::from_byte(byte))
            } else {
                RequestType::ApplicationData
            };
            if self.write_pending() && next != self.request_type.get() {
                self.abort();
                return Control::Reject(Errno::INVAL);
            }
            self.request_type.set(next);
            // Only this BIO writes. OpenSSL discards the set command's
            // return value. Zero also matches the clear command in 3.0.
            return Control::Return(0);
        }
        if command == openssl_adapter::BIO_CTRL_EOF && self.read_eof() {
            return Control::Return(1);
        }
        Control::Forward
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openssl::ssl::{Ssl, SslContext, SslMethod};
    use openssl_adapter::last_errno;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;

    fn read_record(state: &WorkerBio, output: &mut [u8]) -> Result<usize, Errno> {
        let Some(record) = state.read_record(output.len())? else {
            return Ok(0);
        };
        let (header, bytes) = output.split_at_mut(HEADER_LEN);
        header.copy_from_slice(&record.header.unwrap());
        bytes[..record.len].copy_from_slice(&record.bytes[..record.len]);
        let len = record.len;
        state.recycle_read(record.bytes);
        Ok(HEADER_LEN + len)
    }

    struct Fixture {
        ssl: WorkerSsl,
        _peer: UnixStream,
    }

    impl Fixture {
        fn new() -> Self {
            Self::with_directions(WorkerDirections::Both)
        }

        fn with_directions(directions: WorkerDirections) -> Self {
            let (socket, peer) = UnixStream::pair().unwrap();
            socket.set_nonblocking(true).unwrap();
            let context = SslContext::builder(SslMethod::tls()).unwrap().build();
            let ssl = Ssl::new(&context).unwrap();
            let ssl = WorkerSsl::new(ssl, socket.into(), directions).unwrap();
            Self { ssl, _peer: peer }
        }

        fn state(&self) -> &WorkerBio {
            self.ssl.state()
        }
    }

    #[test]
    fn completion_bio_acknowledges_key_update_only_after_the_typed_send() {
        let fixture = Fixture::with_directions(WorkerDirections::Completion);
        let handshake = RecordType::HANDSHAKE;
        let key_update = [24, 0, 0, 1, 0];
        fixture
            .ssl
            .test_ctrl(SET_TX_CTRL, handshake.as_byte().into());
        assert_eq!(fixture.ssl.test_write(&key_update), -1);
        let write = fixture.state().take_write().unwrap();
        assert_eq!(write.request_type(), RequestType::Explicit(handshake));
        assert_eq!(write.bytes(), &key_update);
        assert_eq!(fixture.ssl.test_write(&key_update), -1);
        fixture.state().finish_write(write, Ok(key_update.len()));
        assert_eq!(
            fixture.ssl.test_write(&key_update),
            key_update.len() as c_int
        );
        assert!(matches!(
            fixture.state().control(SET_KTLS, 1),
            Control::Forward
        ));
    }

    #[test]
    fn read_claim_is_unique_and_synthesizes_record_header() {
        let fixture = Fixture::new();
        let state = fixture.state();
        let mut output = [0; 128];
        assert_eq!(read_record(state, &mut output), Err(Errno::AGAIN));
        assert_eq!(state.take_read().map(|spec| spec.max_len), Some(107));
        assert_eq!(state.take_read(), None);
        assert_eq!(read_record(state, &mut output), Err(Errno::AGAIN));
        let bytes = b"alert".to_vec();
        let allocation = bytes.as_ptr();
        state.finish_read(Ok(ReceivedRecord::Record {
            bytes,
            len: 5,
            record_type: RecordType::ALERT,
        }));
        assert_eq!(state.take_read(), None);
        assert!(state.take_read_buffer().is_empty());
        assert_eq!(read_record(state, &mut output), Ok(10));
        assert_eq!(&output[..10], b"\x15\x03\x03\x00\x05alert");
        assert_eq!(read_record(state, &mut output), Err(Errno::AGAIN));
        assert_eq!(state.take_read().map(|spec| spec.max_len), Some(107));
        let reused = state.take_read_buffer();
        assert_eq!(reused.as_ptr(), allocation);
        state.finish_read(Ok(ReceivedRecord::Eof));
        assert_eq!(read_record(state, &mut output), Ok(0));
        assert_eq!(fixture.ssl.test_ctrl(openssl_adapter::BIO_CTRL_EOF, 0), 1);
        assert_eq!(read_record(state, &mut output), Ok(0));
        assert_eq!(state.take_read(), None);
        assert_eq!(state.write_record(b"reply"), Err(Errno::AGAIN));
        let write = state.take_write().unwrap();
        assert_eq!(write.bytes, b"reply");
        state.finish_write(write, Ok(5));
        assert_eq!(state.write_record(b"reply"), Ok(5));
    }

    #[test]
    fn pending_read_survives_handshake_refresh_and_write_cleanup() {
        let context = SslContext::builder(SslMethod::tls()).unwrap().build();
        let (socket, _peer) = UnixStream::pair().unwrap();
        let ssl = Ssl::new(&context).unwrap();
        let tls =
            crate::TlsServer::from_worker_socket(ssl, socket.into(), false, true, true).unwrap();
        let crate::Transport::Socket(socket) = &tls.inner.transport else {
            unreachable!();
        };
        let state = socket.bio.state();
        assert_eq!(state.read_record(64).err(), Some(Errno::AGAIN));
        let (_, claim) = tls.take_worker_read().unwrap();
        tls.abort_socket_write();
        assert!(!state.is_aborted());
        claim.complete(Ok(ReceivedRecord::Record {
            bytes: b"ticket".to_vec(),
            len: 6,
            record_type: RecordType::HANDSHAKE,
        }));
        state.update_handshake(false);
        assert_eq!(socket.bio.test_read(), 11);
        assert!(!state.read_pending());

        assert_eq!(state.write_record(b"pending"), Err(Errno::AGAIN));
        tls.abort_socket_write();
        assert!(state.is_aborted());
    }

    #[test]
    fn read_errors_and_invalid_completions_are_not_lost() {
        let fixture = Fixture::new();
        let state = fixture.state();
        assert_eq!(read_record(state, &mut [0; 20]), Err(Errno::INVAL));
        assert_eq!(state.take_read(), None);
        assert_eq!(read_record(state, &mut [0; 64]), Err(Errno::AGAIN));
        assert_eq!(state.take_read().map(|spec| spec.max_len), Some(43));
        state.finish_read(Err(Errno::BADMSG));
        assert_eq!(read_record(state, &mut [0; 64]), Err(Errno::BADMSG));
        assert_eq!(read_record(state, &mut [0; 64]), Err(Errno::AGAIN));
        state.take_read().unwrap();
        state.finish_read(Ok(ReceivedRecord::Record {
            bytes: vec![0; 44],
            len: 44,
            record_type: RecordType::APPLICATION_DATA,
        }));
        assert!(state.is_aborted());
        assert_eq!(state.take_read(), None);
    }

    #[test]
    fn write_owns_identity_and_handles_partial_application_completion() {
        let fixture = Fixture::new();
        let state = fixture.state();
        let input = b"plaintext".to_vec();
        assert_eq!(state.write_record(&input), Err(Errno::AGAIN));
        drop(input);
        let request = state.take_write().unwrap();
        assert_eq!(request.bytes, b"plaintext");
        assert_eq!(request.request_type, RequestType::ApplicationData);
        assert!(state.take_write().is_none());
        assert_eq!(state.write_record(b"plaintext"), Err(Errno::AGAIN));
        let allocation = request.bytes.as_ptr();
        state.finish_write(request, Ok(3));
        assert_eq!(state.write_record(b"plaintext"), Ok(3));
        assert_eq!(state.write_record(b"intext"), Err(Errno::AGAIN));
        let request = state.take_write().unwrap();
        assert_eq!(request.bytes, b"intext");
        assert_eq!(request.bytes.as_ptr(), allocation);
        state.finish_write(request, Err(Errno::PIPE));
        assert_eq!(state.write_record(b"intext"), Err(Errno::PIPE));
    }

    #[test]
    fn incompatible_write_cannot_consume_a_completion() {
        for complete in [false, true] {
            let fixture = Fixture::new();
            let state = fixture.state();
            assert_eq!(state.write_record(b"one"), Err(Errno::AGAIN));
            let request = state.take_write().unwrap();
            if complete {
                state.finish_write(request, Ok(3));
            }
            let mismatch: &[u8] = if complete { b"two" } else { b"longer" };
            assert_eq!(state.write_record(mismatch), Err(Errno::INVAL));
            assert!(state.is_aborted());
        }
    }

    #[test]
    fn control_intent_is_preserved_and_cannot_overtake_a_write() {
        let fixture = Fixture::new();
        let state = fixture.state();
        fixture.ssl.test_ctrl(SET_TX_CTRL, 21);
        assert_eq!(state.write_record(&[1, 0]), Err(Errno::AGAIN));
        let request = state.take_write().unwrap();
        assert_eq!(
            request.request_type,
            RequestType::Explicit(RecordType::ALERT)
        );
        state.finish_write(request, Ok(2));
        assert_eq!(state.write_record(&[1, 0]), Ok(2));
        assert_eq!(state.request_type.get(), RequestType::ApplicationData);

        fixture.ssl.test_ctrl(SET_TX_CTRL, 21);
        fixture.ssl.test_ctrl(CLEAR_TX_CTRL, 0);
        assert_eq!(state.write_record(b"data"), Err(Errno::AGAIN));
        assert_eq!(
            state.take_write().unwrap().request_type,
            RequestType::ApplicationData
        );
        fixture.ssl.test_ctrl(SET_TX_CTRL, 21);
        assert!(state.is_aborted());
        assert!(state.take_write().is_none());
    }

    #[test]
    fn explicit_application_record_is_not_an_ordinary_send() {
        let fixture = Fixture::new();
        let type_number = c_long::from(RecordType::APPLICATION_DATA.as_byte());
        assert_eq!(fixture.ssl.test_ctrl(SET_TX_CTRL, type_number + 256), 0);
        assert_eq!(last_errno(), libc::EINVAL);
        fixture.ssl.test_ctrl(SET_TX_CTRL, type_number);
        assert_eq!(fixture.state().write_record(b"data"), Err(Errno::AGAIN));
        assert_eq!(
            fixture.state().take_write().unwrap().request_type,
            RequestType::Explicit(RecordType::APPLICATION_DATA)
        );
    }

    #[test]
    fn unsolicited_and_partial_control_completions_abort() {
        let fixture = Fixture::new();
        fixture.state().finish_write(
            WorkerWrite {
                bytes: vec![0],
                request_type: RequestType::ApplicationData,
            },
            Ok(1),
        );
        assert!(fixture.state().is_aborted());
        let fixture = Fixture::new();
        fixture.state().finish_read(Err(Errno::AGAIN));
        assert!(fixture.state().is_aborted());
        let fixture = Fixture::new();
        fixture
            .state()
            .request_type
            .set(RequestType::Explicit(RecordType::ALERT));
        assert_eq!(fixture.state().write_record(&[1, 0]), Err(Errno::AGAIN));
        let write = fixture.state().take_write().unwrap();
        fixture.state().finish_write(write, Ok(1));
        assert!(fixture.state().is_aborted());
    }

    #[test]
    fn native_fallback_preserves_errno_retry_and_controls() {
        let mut fixture = Fixture::new();
        for ready in [false, true] {
            fixture.state().update_handshake(ready);
            assert_eq!(fixture.ssl.test_read(), -1);
            assert_eq!(last_errno(), libc::EAGAIN);
            assert!(fixture.ssl.test_read_needs_retry());
            assert_eq!(fixture.state().take_read(), None);
        }
        assert_eq!(
            fixture.ssl.test_ctrl(105, 0), // BIO_C_GET_FD
            fixture.ssl.fd().as_raw_fd() as c_long
        );
        assert_eq!(fixture.ssl.test_write(b"x"), 1);
        let mut byte = [0];
        std::io::Read::read_exact(&mut fixture._peer, &mut byte).unwrap();
        assert_eq!(byte, *b"x");
        assert!(fixture.state().take_write().is_none());
    }

    #[test]
    fn empty_record_initializes_header_without_reporting_eof() {
        let fixture = Fixture::new();
        let state = fixture.state();
        let mut output = [0; 64];
        assert_eq!(read_record(state, &mut output), Err(Errno::AGAIN));
        state.take_read().unwrap();
        state.finish_read(Ok(ReceivedRecord::Record {
            bytes: Vec::new(),
            len: 0,
            record_type: RecordType::APPLICATION_DATA,
        }));
        assert_eq!(read_record(state, &mut output), Ok(5));
        assert_eq!(&output[..5], b"\x17\x03\x03\x00\x00");
        assert!(!state.read_eof());
        assert!(!state.is_aborted());
    }

    #[test]
    fn claims_finish_or_abort_only_their_issuing_bio() {
        use crate::TlsServer;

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
    fn worker_socket_stays_open_until_last_split_handle_drops() {
        let context = SslContext::builder(SslMethod::tls()).unwrap().build();
        let (socket, mut peer) = UnixStream::pair().unwrap();
        let ssl = Ssl::new(&context).unwrap();
        let tls =
            crate::TlsServer::from_worker_socket(ssl, socket.into(), false, true, true).unwrap();
        let (read, write) = tls.split();
        drop(read);
        crate::tests::assert_split_socket_usable(&write, &mut peer);
        drop(write);
        assert_eq!(std::io::Read::read(&mut peer, &mut [0]).unwrap(), 0);
    }

    #[test]
    fn duplication_is_rejected_and_uninitialized_bio_is_safe() {
        let fixture = Fixture::new();
        assert!(fixture.ssl.rejects_duplication());
        assert_eq!(fixture.ssl.empty_callback_results(), (-1, -1, 0));
        assert!(!fixture.state().is_aborted());
    }

    #[test]
    fn rekey_cannot_overtake_pending_io_in_its_direction() {
        for transmit in [false, true] {
            for in_flight in [false, true] {
                let fixture = Fixture::new();
                let state = fixture.state();
                if transmit {
                    assert_eq!(state.write_record(b"old key"), Err(Errno::AGAIN));
                    if in_flight {
                        state.take_write().unwrap();
                    }
                } else {
                    assert_eq!(read_record(state, &mut [0; 64]), Err(Errno::AGAIN));
                    if in_flight {
                        state.take_read().unwrap();
                    }
                }
                assert!(matches!(
                    state.control(SET_KTLS, c_long::from(transmit)),
                    Control::Reject(Errno::INVAL)
                ));
                assert!(state.is_aborted());
                assert_eq!(state.directions(), (false, false));
            }
        }
    }

    #[test]
    fn handshake_refresh_does_not_revive_aborted_bio() {
        let fixture = Fixture::new();
        fixture.state().abort();
        for finished in [true, false] {
            fixture.state().update_handshake(finished);
            assert_eq!(fixture.ssl.test_read(), -1);
            assert_eq!(last_errno(), libc::EPIPE);
        }
    }
}
