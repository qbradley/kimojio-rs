// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![deny(clippy::undocumented_unsafe_blocks)]

use super::*;
use crate::record_control::RecordControl;
use openssl::asn1::Asn1Time;
use openssl::hash::MessageDigest;
use openssl::pkey::PKey;
use openssl::rsa::Rsa;
use openssl::ssl::{SslContext, SslMethod, SslStream, SslVersion};
use openssl::x509::{X509, X509NameBuilder};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

fn message_header() -> libc::msghdr {
    // SAFETY: msghdr consists of pointers, integers, and padding. Zero gives
    // null pointers and zero lengths, including private libc padding fields.
    unsafe { std::mem::zeroed() }
}

fn socket_result(amount: libc::ssize_t) -> Result<usize, Errno> {
    usize::try_from(amount)
        .map_err(|_| Errno::from_io_error(&std::io::Error::last_os_error()).unwrap())
}

fn send_record(fd: &OwnedFd, request: &WorkerWrite) -> Result<usize, Errno> {
    let RequestType::Explicit(record_type) = request.request_type else {
        return rustix::net::send(fd, &request.bytes, rustix::net::SendFlags::NOSIGNAL);
    };
    let mut iov = libc::iovec {
        iov_base: request.bytes.as_ptr().cast_mut().cast(),
        iov_len: request.bytes.len(),
    };
    let control = RecordControl::send(record_type);
    let mut msg = message_header();
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = (&raw const control).cast_mut().cast();
    msg.msg_controllen = RecordControl::SEND_LEN as _;
    // SAFETY: fd is open; msg points to live initialized payload and control
    // storage. sendmsg reads both synchronously and retains neither pointer.
    socket_result(unsafe { libc::sendmsg(fd.as_raw_fd(), &msg, libc::MSG_NOSIGNAL) })
}

fn recv_record(fd: &OwnedFd, bytes: &mut Vec<u8>) -> Result<ReceivedRecord, Errno> {
    let mut iov = libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: bytes.len(),
    };
    let mut control = RecordControl::default();
    let mut msg = message_header();
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = (&raw mut control).cast();
    msg.msg_controllen = size_of::<RecordControl>() as _;
    // SAFETY: fd is open; msg points to exclusive writable buffers of the
    // stated capacities. recvmsg finishes accessing them before returning.
    let amount = socket_result(unsafe { libc::recvmsg(fd.as_raw_fd(), &mut msg, 0) })?;
    if amount == 0 && msg.msg_controllen == 0 && msg.msg_flags == 0 {
        return Ok(ReceivedRecord::Eof);
    }
    if amount > bytes.len() || msg.msg_flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC) != 0 {
        return Err(Errno::BADMSG);
    }
    // libc uses socklen_t instead of usize for this field on some Linux targets.
    #[allow(clippy::unnecessary_cast)]
    let control_len = msg.msg_controllen as usize;
    let record_type = control.received(control_len)?;
    bytes.truncate(amount);
    Ok(ReceivedRecord::Record {
        bytes: std::mem::take(bytes),
        record_type,
    })
}

fn server_context(version: SslVersion) -> openssl::ssl::SslContext {
    let key = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();
    let mut name = X509NameBuilder::new().unwrap();
    name.append_entry_by_text("CN", "localhost").unwrap();
    let name = name.build();
    let mut cert = X509::builder().unwrap();
    cert.set_version(2).unwrap();
    cert.set_subject_name(&name).unwrap();
    cert.set_issuer_name(&name).unwrap();
    cert.set_pubkey(&key).unwrap();
    cert.set_not_before(&Asn1Time::days_from_now(0).unwrap())
        .unwrap();
    cert.set_not_after(&Asn1Time::days_from_now(1).unwrap())
        .unwrap();
    cert.sign(&key, MessageDigest::sha256()).unwrap();
    let mut context = SslContext::builder(SslMethod::tls()).unwrap();
    context.set_certificate(&cert.build()).unwrap();
    context.set_private_key(&key).unwrap();
    context.set_min_proto_version(Some(version)).unwrap();
    context.set_max_proto_version(Some(version)).unwrap();
    context.build()
}

/// Complete requests with the same Linux ancillary ABI the runtime uses. These
/// tests exercise OpenSSL integration, not the runtime's io_uring scheduling.
fn service_workers(tls: &TlsServer, reads: &mut usize, writes: &mut usize) {
    let fd = tls.socket_bio_fd().unwrap();
    if let Some((request, claim)) = tls.take_worker_write() {
        *writes += 1;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let result = send_record(fd, &request);
            if result != Err(Errno::AGAIN) {
                claim.complete(result);
                break;
            }
            assert!(Instant::now() < deadline, "worker send timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    if let Some((length, claim)) = tls.take_worker_read() {
        *reads += 1;
        let mut bytes = vec![0; length];
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match recv_record(fd, &mut bytes) {
                Ok(record) => {
                    claim.complete(Ok(record));
                    break;
                }
                Err(Errno::AGAIN) => {}
                Err(error) => {
                    claim.complete(Err(error));
                    break;
                }
            }
            assert!(Instant::now() < deadline, "worker receive timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

fn drive(
    tls: &mut TlsServer,
    mut operation: impl FnMut(&mut TlsServer) -> Response,
    reads: &mut usize,
    writes: &mut usize,
) -> Result<usize, TlsServerError> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match operation(tls) {
            Response::Success(amount) => return Ok(amount),
            Response::WantRead | Response::WantWrite => {
                service_workers(tls, reads, writes);
                assert!(Instant::now() < deadline, "TLS operation timed out");
                std::thread::sleep(Duration::from_millis(1));
            }
            Response::Fail(error) => return Err(error),
            Response::Eof => panic!("unexpected EOF"),
        }
    }
}

fn request_key_update(ssl: &SslRef) {
    unsafe extern "C" {
        fn SSL_key_update(ssl: *mut ffi::SSL, update_type: c_int) -> c_int;
    }
    // SAFETY: ssl is live, driving an established TLS 1.3 connection in this
    // thread. 1 is SSL_KEY_UPDATE_REQUESTED. OpenSSL retains no caller memory.
    assert_eq!(unsafe { SSL_key_update(ssl.as_ptr(), 1) }, 1);
}

#[test]
fn worker_bio_callbacks_survive_moving_the_unique_owner() {
    let (socket, mut peer) = std::os::unix::net::UnixStream::pair().unwrap();
    let context = SslContext::builder(SslMethod::tls()).unwrap().build();
    let ssl = Ssl::new(&context).unwrap();
    let mut tls = TlsServer::from_worker_socket(ssl, socket.into(), false, true, true).unwrap();

    std::thread::spawn(move || {
        assert!(matches!(tls.client_side_handshake(), Response::WantRead));
    })
    .join()
    .unwrap();

    let mut record_header = [0; 5];
    peer.read_exact(&mut record_header).unwrap();
    assert_eq!(record_header[0], RecordType::HANDSHAKE.as_byte());
}

#[test]
fn worker_key_update_matches_native_socket_bio() {
    let server_context = server_context(SslVersion::TLS1_3);
    let mut baseline = None;
    for workers in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        peer.set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let ssl = Ssl::new(&server_context).unwrap();
        let server = std::thread::spawn(move || {
            let mut peer = SslStream::new(ssl, peer).unwrap();
            peer.accept().unwrap();
            let mut start = [0];
            peer.read_exact(&mut start).unwrap();
            request_key_update(peer.ssl());
            peer.write_all(b"new key").unwrap();
            // Providers without kTLS rekey support can send a fatal alert.
            let mut reply = [0];
            peer.read(&mut reply)
                .ok()
                .filter(|&amount| amount == 1)
                .map(|_| reply[0])
        });
        let mut context = SslContext::builder(SslMethod::tls()).unwrap();
        context.set_ciphersuites("TLS_AES_128_GCM_SHA256").unwrap();
        let ssl = Ssl::new(&context.build()).unwrap();
        let mut tls =
            TlsServer::from_worker_socket(ssl, socket.into(), false, workers, workers).unwrap();
        let (mut reads, mut writes) = (0, 0);
        drive(
            &mut tls,
            TlsServer::client_side_handshake,
            &mut reads,
            &mut writes,
        )
        .unwrap();
        let offload = tls.ktls_offload();
        drive(&mut tls, |tls| tls.write(b"?"), &mut reads, &mut writes).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut output = [0; 7];
        let outcome = loop {
            match tls.read(&mut output) {
                Response::Success(amount) => {
                    assert_eq!(&output[..amount], b"new key");
                    break "success".to_owned();
                }
                Response::Fail(TlsServerError::TlsError(errors)) => {
                    break errors
                        .errors()
                        .iter()
                        .map(|error| error.reason().unwrap_or("unknown"))
                        .collect::<Vec<_>>()
                        .join(", ");
                }
                Response::Fail(error) => panic!("unexpected failure: {error}"),
                Response::Eof => panic!("unexpected EOF"),
                Response::WantRead | Response::WantWrite => {
                    service_workers(&tls, &mut reads, &mut writes);
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        };
        eprintln!("KeyUpdate workers={workers} offload={offload:?}: {outcome}");
        let succeeded = outcome == "success";
        if succeeded {
            assert_eq!(
                drive(&mut tls, |tls| tls.write(b"!"), &mut reads, &mut writes).unwrap(),
                1
            );
        }
        if let Some(baseline) = &baseline {
            assert_eq!(&outcome, baseline);
        } else {
            baseline = Some(outcome);
        }
        tls.abort_socket();
        let reply = server.join().unwrap();
        if succeeded {
            assert_eq!(reply, Some(b'!'));
        } else {
            assert_eq!(reply, None);
        }
    }
}
