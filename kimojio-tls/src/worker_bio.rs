// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Stages owned socket requests for OpenSSL's synchronous BIO callbacks.
//!
//! The BIO stages every read and write, starting at the first handshake
//! message. The native BIO only handles controls and key installation.
//!
//! Each direction tracks one request from idle to requested, in flight, and
//! complete. The callback asks OpenSSL to retry while the runtime performs the
//! request. On retry, the BIO returns the result to OpenSSL. No callback buffer
//! pointer leaves the BIO. A write moves its owned payload into the request.
//! The BIO compares the returned bytes and record type before acknowledging
//! the retry. Reads return wire bytes as-is or reconstruct the header OpenSSL
//! expects for offloaded plaintext. Receive EOF leaves writes available.
//!
//! A typed write, including TLS 1.3 KeyUpdate, succeeds only after the whole
//! record completes. OpenSSL can then install new keys.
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
const MAX_SYNTHETIC_RECORD: usize = u16::MAX as usize;
// Leave space for BIO framing and OpenSSL's 8-byte payload alignment.
pub(super) const OPENSSL_READ_BUFFER_LEN: usize = 64 * 1024 + HEADER_LEN + TAG_LEN + 7;

struct ReadBatch {
    record: ReceivedRecord,
    consumed: usize,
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

type WriteRequest = Request<WorkerWrite, usize, WriteIdentity>;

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

enum Receive {
    Active(Request<ReadSpec, ReadBatch>),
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

pub(super) struct WorkerBio {
    native: NativeBio,
    max_read: usize,
    aborted: Cell<bool>,
    direct_write_in_flight: Cell<bool>,
    read: Worker<Receive>,
    write: Worker<WriteRequest>,
    request_type: Cell<RequestType>,
}

impl WorkerBio {
    fn new(native: NativeBio, max_read: usize) -> Self {
        Self {
            native,
            max_read,
            aborted: Cell::new(false),
            direct_write_in_flight: Cell::new(false),
            read: Worker::new(Receive::Active(Request::Idle)),
            write: Worker::new(Request::Idle),
            request_type: Cell::new(RequestType::ApplicationData),
        }
    }

    pub(super) fn is_aborted(&self) -> bool {
        self.aborted.get()
    }

    pub(super) fn abort(&self) {
        if !self.aborted.replace(true) {
            self.native.abort();
        }
    }

    fn read_pending(&self) -> bool {
        matches!(&*self.read.state.borrow(), Receive::Active(request) if request.pending())
    }

    fn write_pending(&self) -> bool {
        self.write.state.borrow().pending()
    }

    fn read_eof(&self) -> bool {
        matches!(*self.read.state.borrow(), Receive::Eof)
    }

    pub(super) fn take_read(&self) -> Option<ReadSpec> {
        if self.is_aborted() {
            return None;
        }
        let mut state = self.read.state.borrow_mut();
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
        self.read.spare.take()
    }

    fn recycle_read(&self, bytes: Vec<u8>) {
        self.read.spare.set(bytes);
    }

    pub(super) fn finish_read(&self, result: ReceivedRecord) {
        if self.is_aborted() {
            return;
        }
        let mut state = self.read.state.borrow_mut();
        if let Receive::Active(Request::InFlight(spec)) = *state {
            let valid = match &result {
                ReceivedRecord::Record { bytes, len, .. } => {
                    spec.offloaded && *len <= spec.max_len && *len <= bytes.len()
                }
                ReceivedRecord::Wire { bytes, len } => {
                    !spec.offloaded && *len != 0 && *len <= spec.max_len && *len <= bytes.len()
                }
                ReceivedRecord::Eof => true,
            };
            if valid {
                *state = Receive::Active(Request::Complete(
                    spec,
                    ReadBatch {
                        record: result,
                        consumed: 0,
                    },
                ));
                return;
            }
        }
        self.abort();
    }

    pub(super) fn take_write(&self) -> Option<WorkerWrite> {
        if self.is_aborted() {
            return None;
        }
        let mut write = self.write.state.borrow_mut();
        if !matches!(*write, Request::Requested(_)) {
            return None;
        }
        let Request::Requested(request) = std::mem::replace(&mut *write, Request::Idle) else {
            unreachable!()
        };
        *write = Request::InFlight(WriteIdentity::from(&request));
        Some(request)
    }

    pub(super) fn finish_write(&self, request: WorkerWrite, amount: usize) {
        if self.is_aborted() {
            return;
        }
        let mut write = self.write.state.borrow_mut();
        let previous = std::mem::replace(&mut *write, Request::Idle);
        if let Request::InFlight(identity) = previous
            && identity == WriteIdentity::from(&request)
            && amount <= request.bytes.len()
            && (request.request_type == RequestType::ApplicationData
                || amount == request.bytes.len())
        {
            *write = Request::Complete(request, amount);
        } else {
            self.abort();
        }
    }

    pub(super) fn try_begin_direct_write(&self, input: &[u8]) -> Option<WorkerWrite> {
        if self.is_aborted()
            || self.direct_write_in_flight.get()
            || self.write_pending()
            || self.request_type.get() != RequestType::ApplicationData
            || !self.native.send_offloaded()
        {
            return None;
        }
        self.direct_write_in_flight.set(true);
        let mut bytes = self.write.spare.take();
        bytes.clear();
        bytes.extend_from_slice(input);
        Some(WorkerWrite {
            bytes,
            request_type: RequestType::ApplicationData,
        })
    }

    pub(super) fn finish_direct_write(&self, request: WorkerWrite) {
        if !self.direct_write_in_flight.replace(false) {
            self.abort();
            return;
        }
        if !self.is_aborted() {
            self.write.spare.set(request.bytes);
        }
    }

    fn read_record(
        &self,
        len: usize,
        receive_offloaded: impl FnOnce() -> bool,
        write: impl FnOnce(Option<[u8; HEADER_LEN]>, &[u8]),
    ) -> Result<usize, Errno> {
        let mut state = self.read.state.borrow_mut();
        let Receive::Active(read) = &mut *state else {
            return Ok(0);
        };
        match read {
            Request::Idle => {
                let offloaded = receive_offloaded();
                let max_len = if offloaded {
                    // Match the native BIO's space for the TLS header and tag.
                    let room = len.checked_sub(HEADER_LEN + TAG_LEN).ok_or(Errno::INVAL)?;
                    if room >= MAX_SYNTHETIC_RECORD {
                        self.max_read
                    } else {
                        room.min(self.max_read)
                    }
                } else {
                    len
                };
                *read = Request::Requested(ReadSpec { max_len, offloaded });
                Err(Errno::AGAIN)
            }
            Request::Requested(_) | Request::InFlight(_) => Err(Errno::AGAIN),
            Request::Complete(_, batch) => {
                let (written, total) = match &batch.record {
                    ReceivedRecord::Eof => {
                        *state = Receive::Eof;
                        return Ok(0);
                    }
                    ReceivedRecord::Wire { bytes, len: total } if *total <= len => {
                        write(None, &bytes[..*total]);
                        batch.consumed = *total;
                        (*total, *total)
                    }
                    ReceivedRecord::Record {
                        bytes,
                        len: total,
                        record_type,
                    } if len >= HEADER_LEN => {
                        // OpenSSL 3.0 treats bytes left in its read buffer as
                        // ciphertext. Keep the rest of the batch in the BIO.
                        let remaining = *total - batch.consumed;
                        let count = remaining.min(MAX_SYNTHETIC_RECORD).min(len - HEADER_LEN);
                        if count < remaining
                            && (count == 0 || *record_type != RecordType::APPLICATION_DATA)
                        {
                            self.abort();
                            return Err(Errno::INVAL);
                        }
                        let [hi, lo] = (count as u16).to_be_bytes();
                        let end = batch.consumed + count;
                        write(
                            Some([record_type.as_byte(), 3, 3, hi, lo]),
                            &bytes[batch.consumed..end],
                        );
                        batch.consumed = end;
                        (HEADER_LEN + count, *total)
                    }
                    _ => {
                        self.abort();
                        return Err(Errno::INVAL);
                    }
                };
                if batch.consumed == total {
                    let Request::Complete(_, batch) = std::mem::replace(read, Request::Idle) else {
                        unreachable!()
                    };
                    match batch.record {
                        ReceivedRecord::Wire { bytes, .. }
                        | ReceivedRecord::Record { bytes, .. } => {
                            self.recycle_read(bytes);
                        }
                        ReceivedRecord::Eof => unreachable!(),
                    }
                }
                Ok(written)
            }
        }
    }

    fn write_record(&self, input: &[u8]) -> Result<usize, Errno> {
        let worker = &self.write;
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
                self.did_write();
                Ok(result)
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
                self.write_pending() || self.direct_write_in_flight.get()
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
        state.read_record(
            output.len(),
            || true,
            |header, bytes| {
                let (prefix, payload) = output.split_at_mut(HEADER_LEN);
                prefix.copy_from_slice(&header.unwrap());
                payload[..bytes.len()].copy_from_slice(bytes);
            },
        )
    }

    struct Fixture {
        ssl: WorkerSsl,
        _peer: UnixStream,
    }

    impl Fixture {
        fn new() -> Self {
            let (socket, peer) = UnixStream::pair().unwrap();
            let context = SslContext::builder(SslMethod::tls()).unwrap().build();
            let ssl = Ssl::new(&context).unwrap();
            let ssl = WorkerSsl::new(ssl, socket.into(), 256 * 1024).unwrap();
            Self { ssl, _peer: peer }
        }

        fn state(&self) -> &WorkerBio {
            self.ssl.state()
        }
    }

    #[test]
    fn completion_bio_acknowledges_key_update_only_after_the_typed_send() {
        let fixture = Fixture::new();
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
        fixture.state().finish_write(write, key_update.len());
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
        state.finish_read(ReceivedRecord::Record {
            bytes,
            len: 5,
            record_type: RecordType::ALERT,
        });
        assert_eq!(state.take_read(), None);
        assert!(state.take_read_buffer().is_empty());
        assert_eq!(read_record(state, &mut output), Ok(10));
        assert_eq!(&output[..10], b"\x15\x03\x03\x00\x05alert");
        assert_eq!(read_record(state, &mut output), Err(Errno::AGAIN));
        assert_eq!(state.take_read().map(|spec| spec.max_len), Some(107));
        let reused = state.take_read_buffer();
        assert_eq!(reused.as_ptr(), allocation);
        state.finish_read(ReceivedRecord::Eof);
        assert_eq!(read_record(state, &mut output), Ok(0));
        assert_eq!(fixture.ssl.test_ctrl(openssl_adapter::BIO_CTRL_EOF, 0), 1);
        assert_eq!(read_record(state, &mut output), Ok(0));
        assert_eq!(state.take_read(), None);
        assert_eq!(state.write_record(b"reply"), Err(Errno::AGAIN));
        let write = state.take_write().unwrap();
        assert_eq!(write.bytes, b"reply");
        state.finish_write(write, 5);
        assert_eq!(state.write_record(b"reply"), Ok(5));
    }

    #[test]
    fn bulk_receive_drains_in_order_before_requesting_more_io() {
        let fixture = Fixture::new();
        let state = fixture.state();
        let mut output = vec![0; OPENSSL_READ_BUFFER_LEN];
        let payload: Vec<u8> = (0..256 * 1024).map(|i| (i % 251) as u8).collect();
        assert_eq!(read_record(state, &mut output), Err(Errno::AGAIN));
        assert_eq!(state.take_read().unwrap().max_len, payload.len());
        state.finish_read(ReceivedRecord::Record {
            bytes: payload.clone(),
            len: payload.len(),
            record_type: RecordType::APPLICATION_DATA,
        });
        for expected in payload.chunks(MAX_SYNTHETIC_RECORD) {
            assert_eq!(state.take_read(), None);
            assert_eq!(
                read_record(state, &mut output),
                Ok(HEADER_LEN + expected.len())
            );
            let [hi, lo] = (expected.len() as u16).to_be_bytes();
            assert_eq!(&output[..HEADER_LEN], &[23, 3, 3, hi, lo]);
            assert_eq!(&output[HEADER_LEN..HEADER_LEN + expected.len()], expected);
        }
        assert_eq!(read_record(state, &mut output), Err(Errno::AGAIN));
        assert!(state.take_read().is_some());
        assert_eq!(state.take_read_buffer(), payload);
    }

    #[test]
    fn oversized_record_completion_aborts() {
        let fixture = Fixture::new();
        let state = fixture.state();
        assert_eq!(read_record(state, &mut [0; 20]), Err(Errno::INVAL));
        assert_eq!(state.take_read(), None);
        assert_eq!(read_record(state, &mut [0; 64]), Err(Errno::AGAIN));
        assert_eq!(state.take_read().map(|spec| spec.max_len), Some(43));
        state.finish_read(ReceivedRecord::Record {
            bytes: vec![0; 44],
            len: 44,
            record_type: RecordType::APPLICATION_DATA,
        });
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
        state.finish_write(request, 3);
        assert_eq!(state.write_record(b"plaintext"), Ok(3));
        assert_eq!(state.write_record(b"intext"), Err(Errno::AGAIN));
        let request = state.take_write().unwrap();
        assert_eq!(request.bytes, b"intext");
        assert_eq!(request.bytes.as_ptr(), allocation);
    }

    #[test]
    fn incompatible_write_cannot_consume_a_completion() {
        for complete in [false, true] {
            let fixture = Fixture::new();
            let state = fixture.state();
            assert_eq!(state.write_record(b"one"), Err(Errno::AGAIN));
            let request = state.take_write().unwrap();
            if complete {
                state.finish_write(request, 3);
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
        state.finish_write(request, 2);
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
            1,
        );
        assert!(fixture.state().is_aborted());
        let fixture = Fixture::new();
        fixture.state().finish_read(ReceivedRecord::Eof);
        assert!(fixture.state().is_aborted());
        let fixture = Fixture::new();
        fixture
            .state()
            .request_type
            .set(RequestType::Explicit(RecordType::ALERT));
        assert_eq!(fixture.state().write_record(&[1, 0]), Err(Errno::AGAIN));
        let write = fixture.state().take_write().unwrap();
        fixture.state().finish_write(write, 1);
        assert!(fixture.state().is_aborted());
    }

    #[test]
    fn wire_read_yields_until_the_driver_returns_bytes() {
        let fixture = Fixture::new();
        assert_eq!(fixture.ssl.test_read(), -1);
        assert_eq!(last_errno(), libc::EAGAIN);
        assert!(fixture.ssl.test_read_needs_retry());
        assert!(!fixture.state().take_read().unwrap().offloaded);
        fixture.state().finish_read(ReceivedRecord::Wire {
            bytes: b"abc".to_vec(),
            len: 3,
        });
        assert_eq!(fixture.ssl.test_read(), 3);
        assert_eq!(
            fixture.ssl.test_ctrl(105, 0), // BIO_C_GET_FD
            fixture.ssl.fd().as_raw_fd() as c_long
        );
    }

    #[test]
    fn empty_record_initializes_header_without_reporting_eof() {
        let fixture = Fixture::new();
        let state = fixture.state();
        let mut output = [0; 64];
        assert_eq!(read_record(state, &mut output), Err(Errno::AGAIN));
        state.take_read().unwrap();
        state.finish_read(ReceivedRecord::Record {
            bytes: Vec::new(),
            len: 0,
            record_type: RecordType::APPLICATION_DATA,
        });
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
            let tls = TlsServer::from_completion_socket(ssl, socket.into(), false).unwrap();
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
        first_claim.complete(ReceivedRecord::Eof);
        assert_eq!(read_record(first_bio, &mut output), Ok(0));
        assert_eq!(read_record(second_bio, &mut output), Err(Errno::AGAIN));
        drop(second_claim);
        assert!(second_bio.is_aborted());
        assert!(!first_bio.is_aborted());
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
            }
        }
    }

    #[test]
    fn direct_write_blocks_rekey_and_recycles_buffer() {
        let fixture = Fixture::new();
        let state = fixture.state();
        assert!(state.try_begin_direct_write(b"plain").is_none());

        state.direct_write_in_flight.set(true);
        assert!(matches!(
            state.control(SET_KTLS, 1),
            Control::Reject(Errno::INVAL)
        ));
        assert!(state.is_aborted());

        let fixture = Fixture::new();
        let state = fixture.state();
        state.direct_write_in_flight.set(true);
        let buf = vec![7u8; 64];
        let ptr = buf.as_ptr();
        state.finish_direct_write(WorkerWrite {
            bytes: buf,
            request_type: RequestType::ApplicationData,
        });
        assert!(!state.is_aborted());
        assert!(!state.direct_write_in_flight.get());
        assert!(matches!(state.control(SET_KTLS, 1), Control::Forward));
        let reused = state.write.spare.take();
        assert_eq!(reused.as_ptr(), ptr);
    }

    #[test]
    fn typed_write_keeps_its_request_while_direct_send_completes() {
        let fixture = Fixture::new();
        let state = fixture.state();
        state.direct_write_in_flight.set(true);
        fixture.ssl.test_ctrl(SET_TX_CTRL, 21);
        assert_eq!(state.write_record(&[2, 0]), Err(Errno::AGAIN));

        state.finish_direct_write(WorkerWrite {
            bytes: b"earlier data".to_vec(),
            request_type: RequestType::ApplicationData,
        });
        let alert = state.take_write().unwrap();
        assert_eq!(
            alert.request_type(),
            RequestType::Explicit(RecordType::ALERT)
        );
        assert_eq!(alert.bytes(), &[2, 0]);
        assert!(state.write_pending());
        state.finish_write(alert, 2);
        assert_eq!(state.write_record(&[2, 0]), Ok(2));
        assert!(!state.write_pending());
        assert_eq!(state.request_type.get(), RequestType::ApplicationData);
    }
}
