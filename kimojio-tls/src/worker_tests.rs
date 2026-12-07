// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![deny(clippy::undocumented_unsafe_blocks)]

use super::*;
use crate::record_control::RecordControl;
use openssl::asn1::Asn1Time;
use openssl::hash::MessageDigest;
use openssl::pkey::PKey;
use openssl::rsa::Rsa;
use openssl::ssl::{
    ExtensionContext, SslContext, SslContextBuilder, SslMethod, SslStream, SslVersion,
};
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
    Ok(ReceivedRecord::Record {
        bytes: std::mem::take(bytes),
        len: amount,
        record_type,
    })
}

fn server_context(version: SslVersion) -> SslContextBuilder {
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
    context
}

/// Complete requests with the same Linux ancillary ABI the runtime uses. These
/// tests exercise OpenSSL integration, not the runtime's io_uring scheduling.
fn service_request(tls: &TlsServer, response: Response) -> Result<(), TlsServerError> {
    let fd = tls.socket_bio_fd().unwrap();
    match response {
        Response::WantWrite => {
            let (request, claim) = tls.take_worker_write().unwrap();
            let amount = send_record(fd, &request).map_err(TlsServerError::Errno)?;
            claim.complete((request, amount));
        }
        Response::WantRead => {
            let (read, claim) = tls.take_worker_read().unwrap();
            let mut bytes = read.buffer;
            bytes.resize(read.max_len, 0);
            let record = if read.offloaded {
                recv_record(fd, &mut bytes).map_err(TlsServerError::Errno)?
            } else {
                let (_, len) =
                    rustix::net::recv(fd, bytes.as_mut_slice(), rustix::net::RecvFlags::empty())
                        .map_err(TlsServerError::Errno)?;
                if len == 0 {
                    ReceivedRecord::Eof
                } else {
                    ReceivedRecord::Wire { bytes, len }
                }
            };
            claim.complete(record);
        }
        _ => unreachable!("expected a BIO request"),
    }
    Ok(())
}

fn drive(
    tls: &mut TlsServer,
    mut operation: impl FnMut(&mut TlsServer) -> Response,
) -> Result<usize, TlsServerError> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match operation(tls) {
            Response::Success(amount) => return Ok(amount),
            response @ (Response::WantRead | Response::WantWrite) => {
                service_request(tls, response)?;
                assert!(Instant::now() < deadline, "TLS operation timed out");
            }
            Response::Fail(error) => return Err(error),
            Response::Eof => panic!("unexpected EOF"),
        }
    }
}

fn configure_fragmented_ticket(context: &mut SslContextBuilder) {
    context.set_num_tickets(0).unwrap();
    // Pad outside the encrypted ticket so each continuation starts with a
    // known byte. Linux 6.18 mistakes a continuation starting with 24 for KeyUpdate.
    context
        .add_custom_ext(
            0xff00,
            ExtensionContext::TLS1_3_NEW_SESSION_TICKET,
            |_, _, _| Ok(Some([b'T'; 2048])),
            |_, _, _, _| Ok(()),
        )
        .unwrap();
    const SET_MAX_SEND_FRAGMENT: c_int = 52;
    // SAFETY: the context is live. This command uses only the integer size.
    let result =
        unsafe { ffi::SSL_CTX_ctrl(context.as_ptr(), SET_MAX_SEND_FRAGMENT, 512, null_mut()) };
    assert_eq!(result, 1);
}

#[test]
fn worker_read_delivers_fragmented_post_handshake_ticket() {
    unsafe extern "C" {
        fn SSL_new_session_ticket(ssl: *mut ffi::SSL) -> c_int;
    }
    let mut context = server_context(SslVersion::TLS1_3);
    configure_fragmented_ticket(&mut context);
    let ssl = Ssl::new(&context.build()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    socket
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let (peer, _) = listener.accept().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    peer.set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let server = std::thread::spawn(move || {
        let mut peer = SslStream::new(ssl, peer).unwrap();
        peer.accept().unwrap();
        peer.read_exact(&mut [0]).unwrap();
        // SAFETY: the established server SSL is live and confined to this thread.
        assert_eq!(unsafe { SSL_new_session_ticket(peer.ssl().as_ptr()) }, 1);
        peer.write_all(b"after ticket").unwrap();
        let mut reply = [0];
        peer.read_exact(&mut reply).unwrap();
        assert_eq!(reply, *b"!");
    });

    let mut context = SslContext::builder(SslMethod::tls_client()).unwrap();
    context.set_ciphersuites("TLS_AES_128_GCM_SHA256").unwrap();
    let ssl = Ssl::new(&context.build()).unwrap();
    let mut tls = TlsServer::from_completion_socket(ssl, socket.into(), false).unwrap();
    drive(&mut tls, TlsServer::client_side_handshake).unwrap();
    let (_, rx) = tls.ktls_offload();
    if std::env::var_os("KIMOJIO_REQUIRE_KTLS").is_some() {
        assert!(rx, "expected RX offload");
    }
    drive(&mut tls, |tls| tls.write(b"?")).unwrap();
    let mut output = [0; 12];
    let mut read_while_processing_ticket = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    let amount = loop {
        match tls.read(&mut output) {
            Response::Success(amount) => break amount,
            response @ (Response::WantRead | Response::WantWrite) => {
                read_while_processing_ticket |=
                    matches!(response, Response::WantRead) && !tls.get_ssl().is_init_finished();
                service_request(&tls, response).unwrap();
                assert!(
                    Instant::now() < deadline,
                    "fragmented ticket stalled the read"
                );
            }
            Response::Fail(error) => {
                panic!(
                    "read failed after ticket: {error:?}; socket errno: {}",
                    std::io::Error::last_os_error(),
                )
            }
            Response::Eof => panic!("unexpected EOF"),
        }
    };
    assert_eq!(&output[..amount], b"after ticket");
    if rx {
        assert!(
            read_while_processing_ticket,
            "the ticket did not cross a worker read"
        );
    }
    drive(&mut tls, |tls| tls.write(b"!")).unwrap();
    server.join().unwrap();
}

#[test]
fn worker_bio_callbacks_survive_moving_the_unique_owner() {
    let (socket, mut peer) = std::os::unix::net::UnixStream::pair().unwrap();
    let context = SslContext::builder(SslMethod::tls()).unwrap().build();
    let ssl = Ssl::new(&context).unwrap();
    let mut tls = TlsServer::from_completion_socket(ssl, socket.into(), false).unwrap();

    std::thread::spawn(move || {
        let response = tls.client_side_handshake();
        assert!(matches!(response, Response::WantWrite));
        service_request(&tls, response).unwrap();
        assert!(matches!(tls.client_side_handshake(), Response::WantRead));
    })
    .join()
    .unwrap();

    let mut record_header = [0; 5];
    peer.read_exact(&mut record_header).unwrap();
    assert_eq!(record_header[0], RecordType::HANDSHAKE.as_byte());
}
