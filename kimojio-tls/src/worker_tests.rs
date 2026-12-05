// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;
use openssl::asn1::Asn1Time;
use openssl::hash::MessageDigest;
use openssl::pkey::PKey;
use openssl::rsa::Rsa;
use openssl::ssl::{SslContext, SslMethod, SslStream, SslVersion};
use openssl::x509::{X509, X509NameBuilder};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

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
    let fd = tls.socket_bio_fd().unwrap().as_raw_fd();
    if let Some((request, claim)) = tls.take_worker_write() {
        *writes += 1;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mut iov = libc::iovec {
                iov_base: request.bytes.as_ptr().cast_mut().cast(),
                iov_len: request.bytes.len(),
            };
            let mut control = [0usize; 4];
            let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            if let RequestType::Explicit(record_type) = request.request_type {
                msg.msg_control = control.as_mut_ptr().cast();
                msg.msg_controllen = unsafe { libc::CMSG_SPACE(1) } as usize;
                unsafe {
                    let cmsg = libc::CMSG_FIRSTHDR(&msg);
                    (*cmsg).cmsg_level = 282;
                    (*cmsg).cmsg_type = 1;
                    (*cmsg).cmsg_len = libc::CMSG_LEN(1) as usize;
                    *libc::CMSG_DATA(cmsg) = record_type.as_byte();
                }
            }
            let amount = unsafe { libc::sendmsg(fd, &msg, libc::MSG_NOSIGNAL) };
            if amount >= 0 {
                claim.complete(Ok(amount as usize));
                break;
            }
            let error = Errno::from_io_error(&std::io::Error::last_os_error()).unwrap();
            if error != Errno::AGAIN {
                claim.complete(Err(error));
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
            let mut iov = libc::iovec {
                iov_base: bytes.as_mut_ptr().cast(),
                iov_len: bytes.len(),
            };
            let mut control = [0usize; 4];
            let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = control.as_mut_ptr().cast();
            msg.msg_controllen = std::mem::size_of_val(&control);
            let amount = unsafe { libc::recvmsg(fd, &mut msg, 0) };
            if amount >= 0 {
                bytes.truncate(amount as usize);
                let record = if amount == 0 && msg.msg_controllen == 0 {
                    ReceivedRecord::Eof
                } else {
                    let record_type = unsafe {
                        assert_eq!(msg.msg_flags & libc::MSG_CTRUNC, 0);
                        let cmsg = libc::CMSG_FIRSTHDR(&msg);
                        assert!(!cmsg.is_null());
                        assert_eq!((*cmsg).cmsg_level, 282);
                        assert_eq!((*cmsg).cmsg_type, 2);
                        RecordType::from_byte(*libc::CMSG_DATA(cmsg))
                    };
                    ReceivedRecord::Record { bytes, record_type }
                };
                claim.complete(Ok(record));
                break;
            }
            let error = Errno::from_io_error(&std::io::Error::last_os_error()).unwrap();
            if error != Errno::AGAIN {
                claim.complete(Err(error));
                break;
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

#[test]
fn worker_key_update_matches_native_socket_bio() {
    unsafe extern "C" {
        fn SSL_key_update(ssl: *mut ffi::SSL, update_type: c_int) -> c_int;
    }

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
            assert_eq!(unsafe { SSL_key_update(peer.ssl().as_ptr(), 1) }, 1);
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
