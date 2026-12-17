// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::io::IoSlice;
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::pin::pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::{join, try_join};
use kimojio::{AsyncStreamRead, AsyncStreamWrite, Errno, OwnedFd, SplittableStream};
use kimojio_rustls::{HandshakeError, TlsStream, provider};
use openssl::asn1::{Asn1Integer, Asn1Time};
use openssl::bn::BigNum;
use openssl::ec::{EcGroup, EcKey};
use openssl::hash::MessageDigest;
use openssl::nid::Nid;
use openssl::pkey::PKey;
use openssl::x509::{X509, X509Name, extension::SubjectAlternativeName};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use rustls::{ClientConfig, RootCertStore, ServerConfig, SupportedProtocolVersion, version};

// Generate a fresh localhost identity. Only rustls and SymCrypt run the handshake.
fn configs(version: &'static SupportedProtocolVersion) -> (Arc<ClientConfig>, Arc<ServerConfig>) {
    let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap();
    let key = PKey::from_ec_key(EcKey::generate(&group).unwrap()).unwrap();
    let mut name = X509Name::builder().unwrap();
    name.append_entry_by_text("CN", "localhost").unwrap();
    let name = name.build();
    let mut cert = X509::builder().unwrap();
    cert.set_version(2).unwrap();
    let serial = Asn1Integer::from_bn(&BigNum::from_u32(1).unwrap()).unwrap();
    cert.set_serial_number(&serial).unwrap();
    cert.set_subject_name(&name).unwrap();
    cert.set_issuer_name(&name).unwrap();
    cert.set_not_before(&Asn1Time::days_from_now(0).unwrap())
        .unwrap();
    cert.set_not_after(&Asn1Time::days_from_now(1).unwrap())
        .unwrap();
    cert.set_pubkey(&key).unwrap();
    let san = SubjectAlternativeName::new()
        .dns("localhost")
        .build(&cert.x509v3_context(None, None))
        .unwrap();
    cert.append_extension(san).unwrap();
    cert.sign(&key, MessageDigest::sha256()).unwrap();
    let cert = CertificateDer::from(cert.build().to_der().unwrap());
    let key = PrivatePkcs8KeyDer::from(key.private_key_to_pkcs8().unwrap());
    let mut roots = RootCertStore::empty();
    roots.add(cert.clone()).unwrap();
    let client = ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[version])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let server = ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[version])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key.into())
        .unwrap();
    (Arc::new(client), Arc::new(server))
}

fn deadline() -> Option<Instant> {
    Some(Instant::now() + Duration::from_secs(5))
}

fn handshake_leaving_final_output_queued<D: rustls::SideData>(
    conn: &mut rustls::ConnectionCommon<D>,
    socket: &mut UnixStream,
) {
    while conn.is_handshaking() {
        while conn.wants_write() {
            conn.write_tls(socket).unwrap();
        }
        assert_ne!(conn.read_tls(socket).unwrap(), 0);
        conn.process_new_packets().unwrap();
    }
    assert!(conn.wants_write());
}

async fn pair(
    a: OwnedFd,
    b: OwnedFd,
    version: &'static SupportedProtocolVersion,
) -> (TlsStream, TlsStream) {
    let (client, server) = configs(version);
    try_join!(
        TlsStream::client(a, client, "localhost".try_into().unwrap(), deadline()),
        TlsStream::server(b, server, deadline())
    )
    .unwrap()
}

#[kimojio::test]
async fn both_writers_progress_while_reads_are_pending() {
    let (a, b) = UnixStream::pair().unwrap();
    let (client, server) = pair(a.into(), b.into(), &version::TLS13).await;
    let (mut cr, mut cw) = client.split().await.unwrap();
    let (mut sr, mut sw) = server.split().await.unwrap();
    let request = (0..1_000_003).map(|n| (n % 251) as u8).collect::<Vec<_>>();
    let response = vec![0xa5; 1_100_001];
    let mut received_request = vec![0; request.len()];
    let mut received_response = vec![0; response.len()];
    {
        let mut read = pin!(cr.read(&mut received_response, deadline()));
        assert!(futures::poll!(read.as_mut()).is_pending());
        let mut write = pin!(cw.write(&request, deadline()));
        assert!(futures::poll!(write.as_mut()).is_pending());
        try_join!(
            read,
            write,
            sr.read(&mut received_request, deadline()),
            sw.write(&response, deadline())
        )
        .unwrap();
    }
    assert!(received_request == request);
    assert!(received_response == response);
}

#[kimojio::test]
async fn write_while_a_record_is_partly_read() {
    for version in [&version::TLS12, &version::TLS13] {
        let (a, b) = UnixStream::pair().unwrap();
        let (client, mut server) = pair(a.into(), b.into(), version).await;
        let (mut reader, mut writer) = client.split().await.unwrap();
        let message = (0..20_001).map(|n| (n % 251) as u8).collect::<Vec<_>>();
        server.write(&message, deadline()).await.unwrap();
        let mut received = vec![0; message.len()];
        reader.read(&mut received[..3], deadline()).await.unwrap();
        writer.write(b"ack", deadline()).await.unwrap();
        let mut ack = [0; 3];
        server.read(&mut ack, deadline()).await.unwrap();
        assert_eq!(&ack, b"ack");
        reader.read(&mut received[3..], deadline()).await.unwrap();
        assert!(message == received);
    }
}

#[kimojio::test]
async fn fragmented_records_and_vectored_writes_preserve_order() {
    let (a, b) = UnixStream::pair().unwrap();
    let (mut client, mut server) = configs(&version::TLS13);
    Arc::get_mut(&mut client).unwrap().max_fragment_size = Some(64);
    Arc::get_mut(&mut server).unwrap().max_fragment_size = Some(64);
    let (mut client, mut server) = try_join!(
        TlsStream::client(
            a.into(),
            client,
            "localhost".try_into().unwrap(),
            deadline()
        ),
        TlsStream::server(b.into(), server, deadline())
    )
    .unwrap();
    let message = (0..150_003).map(|n| (n % 251) as u8).collect::<Vec<_>>();
    let mut parts = message.chunks(1753).map(IoSlice::new).collect::<Vec<_>>();
    parts.insert(1, IoSlice::new(&[]));
    let mut received = vec![0; message.len()];
    try_join!(
        client.writev(&mut parts, deadline()),
        server.read(&mut received, deadline())
    )
    .unwrap();
    assert!(message == received);
}

#[kimojio::test]
async fn a_partial_session_ticket_does_not_block_writes() {
    use std::io::{Read, Write};

    let (a, mut b) = UnixStream::pair().unwrap();
    let (client, mut server) = configs(&version::TLS13);
    let config = Arc::get_mut(&mut server).unwrap();
    config.max_fragment_size = Some(64);
    config.send_tls13_tickets = 1;
    let (sent, ready) = std::sync::mpsc::channel();
    let peer = std::thread::spawn(move || {
        let timeout = Some(Duration::from_secs(5));
        b.set_read_timeout(timeout).unwrap();
        b.set_write_timeout(timeout).unwrap();
        let mut conn = rustls::ServerConnection::new(server).unwrap();
        handshake_leaving_final_output_queued(&mut conn, &mut b);
        let mut ticket = Vec::new();
        while conn.wants_write() {
            conn.write_tls(&mut ticket).unwrap();
        }
        // Send one complete TLS record, but not the rest of the ticket.
        let end = 5 + usize::from(u16::from_be_bytes([ticket[3], ticket[4]]));
        assert!(end < ticket.len());
        b.write_all(&ticket[..end]).unwrap();
        sent.send(()).unwrap();
        let mut peer = rustls::StreamOwned::new(conn, b);
        let mut buf = [0; 4];
        peer.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ping");
        peer.sock.write_all(&ticket[end..]).unwrap();
        peer.write_all(b"pong").unwrap();
        peer.flush().unwrap();
    });
    let client = TlsStream::client(
        a.into(),
        client,
        "localhost".try_into().unwrap(),
        deadline(),
    )
    .await
    .unwrap();
    ready.recv_timeout(Duration::from_secs(5)).unwrap();
    let (mut reader, mut writer) = client.split().await.unwrap();
    let mut buf = [0; 4];
    let end = Instant::now() + Duration::from_millis(20);
    assert_eq!(
        reader.try_read(&mut buf, Some(end)).await,
        Err(Errno::TIMEDOUT)
    );
    try_join!(
        reader.read(&mut buf, deadline()),
        writer.write(b"ping", deadline())
    )
    .unwrap();
    assert_eq!(&buf, b"pong");
    peer.join().unwrap();
}

#[kimojio::test]
async fn accepted_early_data_returns_a_typed_handshake_error() {
    use std::io::{Read, Write};

    let (mut client, mut server) = configs(&version::TLS13);
    Arc::get_mut(&mut client).unwrap().enable_early_data = true;
    Arc::get_mut(&mut server).unwrap().max_early_data_size = 1024;
    let (first, a) = UnixStream::pair().unwrap();
    let (mut resumed, b) = UnixStream::pair().unwrap();
    let peer = std::thread::spawn(move || {
        let timeout = Some(Duration::from_secs(5));
        for sock in [&first, &resumed] {
            sock.set_read_timeout(timeout).unwrap();
            sock.set_write_timeout(timeout).unwrap();
        }
        let connect = || {
            rustls::ClientConnection::new(client.clone(), "localhost".try_into().unwrap()).unwrap()
        };
        // The application byte follows the session tickets on the wire.
        let mut first = rustls::StreamOwned::new(connect(), first);
        first.read_exact(&mut [0]).unwrap();
        assert!(first.conn.tls13_tickets_received() > 0);

        let mut conn = connect();
        conn.early_data().unwrap().write_all(b"early").unwrap();
        while conn.wants_write() {
            conn.write_tls(&mut resumed).unwrap();
        }
        resumed // Keep the socket open while the server processes the early data.
    });

    let mut first = TlsStream::server(a.into(), server.clone(), deadline())
        .await
        .unwrap();
    first.write(b"!", deadline()).await.unwrap();
    let result = TlsStream::server(b.into(), server, deadline()).await;
    peer.join().unwrap();
    assert!(matches!(result, Err(HandshakeError::EarlyDataUnsupported)));
}

#[kimojio::test]
async fn server_handshake_waits_for_its_final_flight_to_drain() {
    use std::io::{ErrorKind, Read, Write};

    let (mut a, b) = UnixStream::pair().unwrap();
    let mut fill = b.try_clone().unwrap();
    let (client, mut server) = configs(&version::TLS13);
    Arc::get_mut(&mut server).unwrap().send_tls13_tickets = 1;
    let (mut ready, blocked) = UnixStream::pair().unwrap();
    let (drain, resume) = std::sync::mpsc::channel();
    let peer = std::thread::spawn(move || {
        let timeout = Duration::from_secs(5);
        a.set_read_timeout(Some(timeout)).unwrap();
        a.set_write_timeout(Some(timeout)).unwrap();
        let mut conn =
            rustls::ClientConnection::new(client, "localhost".try_into().unwrap()).unwrap();
        handshake_leaving_final_output_queued(&mut conn, &mut a);

        // The server is waiting for Finished. Occupy its send queue before
        // releasing Finished, leaving no room for even a single ticket.
        fill.set_nonblocking(true).unwrap();
        let mut padding = 0u64;
        loop {
            match fill.write(&[0; 8192]) {
                Ok(n) if n > 0 => padding += n as u64,
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                other => panic!("filling socket: {other:?}"),
            }
        }
        fill.set_nonblocking(false).unwrap();
        drop(fill);
        while conn.wants_write() {
            conn.write_tls(&mut a).unwrap();
        }
        ready.write_all(&[1]).unwrap();
        resume.recv_timeout(timeout).unwrap();

        let mut prefix = (&mut a).take(padding);
        assert_eq!(
            std::io::copy(&mut prefix, &mut std::io::sink()).unwrap(),
            padding
        );
        while conn.read_tls(&mut a).unwrap() != 0 {
            conn.process_new_packets().unwrap();
        }
        assert_eq!(conn.tls13_tickets_received(), 1);
    });

    let mut accept = pin!(TlsStream::server(b.into(), server, deadline()));
    let mut signal = [0];
    let wait = kimojio::operations::read_with_deadline(&blocked, &mut signal, deadline());
    assert!(matches!(
        futures::future::select(accept.as_mut(), pin!(wait)).await,
        futures::future::Either::Right((Ok(1), _))
    ));
    assert!(futures::poll!(accept.as_mut()).is_pending());
    drain.send(()).unwrap();
    drop(accept.await.unwrap()); // No subsequent TLS write can flush a deferred ticket.
    peer.join().unwrap();
}

#[kimojio::test]
async fn key_update_interoperates_with_a_buffered_peer() {
    use std::io::{Read, Write};

    let (a, b) = UnixStream::pair().unwrap();
    let (client, server) = configs(&version::TLS13);
    let peer = std::thread::spawn(move || {
        let timeout = Some(Duration::from_secs(5));
        b.set_read_timeout(timeout).unwrap();
        b.set_write_timeout(timeout).unwrap();
        let conn = rustls::ServerConnection::new(server).unwrap();
        let mut peer = rustls::StreamOwned::new(conn, b);
        let mut buf = [0; 4];
        peer.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ping");
        peer.conn.refresh_traffic_keys().unwrap();
        peer.write_all(b"pong").unwrap();
        peer.flush().unwrap();
        peer.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"done");
    });
    let mut client = TlsStream::client(
        a.into(),
        client,
        "localhost".try_into().unwrap(),
        deadline(),
    )
    .await
    .unwrap();
    client.write(b"ping", deadline()).await.unwrap();
    let mut buf = [0; 4];
    client.read(&mut buf, deadline()).await.unwrap();
    assert_eq!(&buf, b"pong");
    client.write(b"done", deadline()).await.unwrap();
    peer.join().unwrap();
}

#[kimojio::test]
async fn clean_half_close_preserves_the_reply() {
    let (a, b) = UnixStream::pair().unwrap();
    let (mut client, mut server) = pair(a.into(), b.into(), &version::TLS13).await;
    client
        .writev(&mut [IoSlice::new(b"he"), IoSlice::new(b"llo")], deadline())
        .await
        .unwrap();
    client.shutdown().await.unwrap();
    let mut buf = [0; 5];
    server.read(&mut buf, deadline()).await.unwrap();
    assert_eq!(&buf, b"hello");
    assert_eq!(server.try_read(&mut buf, deadline()).await.unwrap(), 0);
    server.write(b"reply", deadline()).await.unwrap();
    client.read(&mut buf, deadline()).await.unwrap();
    assert_eq!(&buf, b"reply");
}

#[kimojio::test]
async fn truncation_is_not_clean_eof() {
    let (a, b) = UnixStream::pair().unwrap();
    let (mut client, server) = pair(a.into(), b.into(), &version::TLS12).await;
    drop(server);
    assert_eq!(
        client.try_read(&mut [0], deadline()).await,
        Err(Errno::CONNRESET)
    );
    assert_eq!(client.write(b"next", deadline()).await, Err(Errno::PIPE));
}

#[kimojio::test]
async fn handshake_distinguishes_truncation_from_a_local_deadline() {
    let (_, server) = configs(&version::TLS13);
    let (a, b) = UnixStream::pair().unwrap();
    let expired = Some(kimojio::clock_now());
    assert!(matches!(
        TlsStream::server(a.into(), server.clone(), expired).await,
        Err(HandshakeError::Timeout)
    ));
    assert!(matches!(
        TlsStream::server(b.into(), server, deadline()).await,
        Err(HandshakeError::Truncated)
    ));
}

#[kimojio::test]
async fn handshake_socket_timeout_is_a_deadline_error() {
    let (_, server) = configs(&version::TLS13);
    let (a, _peer) = UnixStream::pair().unwrap();
    let end = kimojio::clock_now() + Duration::from_millis(20);
    assert!(matches!(
        TlsStream::server(a.into(), server, Some(end)).await,
        Err(HandshakeError::Timeout)
    ));
}

#[kimojio::test]
async fn cancelled_backpressured_write_cannot_skip_records() {
    let (a, b) = UnixStream::pair().unwrap();
    let (client, _server) = pair(a.into(), b.into(), &version::TLS13).await;
    let (mut reader, mut writer) = client.split().await.unwrap();
    let payload = vec![42; 4 * 1024 * 1024];
    let mut buf = [0];
    let mut read = pin!(reader.try_read(&mut buf, deadline()));
    assert!(futures::poll!(read.as_mut()).is_pending());
    {
        let mut write = pin!(writer.write(&payload, deadline()));
        assert!(futures::poll!(write.as_mut()).is_pending());
    }
    assert!(writer.write(b"next", deadline()).await.is_err());
    assert!(!matches!(
        read.await,
        Ok(_) | Err(Errno::TIME | Errno::TIMEDOUT)
    ));
}

#[kimojio::test]
async fn dropping_a_pending_socket_read_closes_the_writer() {
    let (a, b) = UnixStream::pair().unwrap();
    let (client, _server) = pair(a.into(), b.into(), &version::TLS12).await;
    let (mut reader, mut writer) = client.split().await.unwrap();
    let mut buf = [0];
    {
        let mut read = pin!(reader.try_read(&mut buf, deadline()));
        assert!(futures::poll!(read.as_mut()).is_pending());
    }
    assert_eq!(writer.write(b"next", deadline()).await, Err(Errno::PIPE));
}

#[kimojio::test]
async fn partial_exact_read_timeout_closes_both_halves() {
    let (a, b) = UnixStream::pair().unwrap();
    let (client, mut server) = pair(a.into(), b.into(), &version::TLS13).await;
    let (mut reader, mut writer) = client.split().await.unwrap();
    server.write(b"ab", deadline()).await.unwrap();
    reader.read(&mut [0], deadline()).await.unwrap();
    let mut buf = [0; 2];
    let end = kimojio::clock_now() + Duration::from_millis(20);
    assert!(matches!(
        reader.read(&mut buf, Some(end)).await,
        Err(Errno::TIME | Errno::TIMEDOUT)
    ));
    assert_eq!(buf[0], b'b');
    assert_eq!(writer.write(b"next", deadline()).await, Err(Errno::PIPE));
    assert_eq!(
        reader.try_read(&mut buf, deadline()).await,
        Err(Errno::PIPE)
    );
}

#[kimojio::test]
async fn exact_read_failure_before_progress_is_terminal() {
    let (a, b) = UnixStream::pair().unwrap();
    let (mut client, _server) = pair(a.into(), b.into(), &version::TLS12).await;
    assert_eq!(
        client.read(&mut [0], Some(kimojio::clock_now())).await,
        Err(Errno::TIMEDOUT)
    );
    assert_eq!(client.write(b"next", deadline()).await, Err(Errno::PIPE));
}

#[kimojio::test]
async fn early_eof_during_exact_read_closes_output() {
    let (a, b) = UnixStream::pair().unwrap();
    let (mut client, mut server) = pair(a.into(), b.into(), &version::TLS13).await;
    server.shutdown().await.unwrap();
    assert_eq!(client.read(&mut [0], deadline()).await, Err(Errno::PIPE));
    assert_eq!(client.write(b"next", deadline()).await, Err(Errno::PIPE));
}

#[kimojio::test]
async fn idle_try_read_can_resume_after_timeout() {
    let (a, b) = UnixStream::pair().unwrap();
    let (mut client, mut server) = pair(a.into(), b.into(), &version::TLS13).await;
    let mut reply = [0; 2];
    server.write(b"o", deadline()).await.unwrap();
    let filled = client.try_read(&mut reply, deadline()).await.unwrap();
    assert_eq!(filled, 1);
    let end = Instant::now() + Duration::from_millis(20);
    assert_eq!(
        client.try_read(&mut reply[filled..], Some(end)).await,
        Err(Errno::TIMEDOUT)
    );
    server.write(b"k", deadline()).await.unwrap();
    assert_eq!(
        client
            .try_read(&mut reply[filled..], deadline())
            .await
            .unwrap(),
        1
    );
    assert_eq!(&reply, b"ok");
}

#[kimojio::test]
async fn wrong_server_name_fails_the_handshake() {
    let (a, b) = UnixStream::pair().unwrap();
    let (client, server) = configs(&version::TLS13);
    let (result, peer) = join!(
        TlsStream::client(
            a.into(),
            client,
            "other.test".try_into().unwrap(),
            deadline()
        ),
        TlsStream::server(b.into(), server, deadline())
    );
    assert!(matches!(
        result,
        Err(HandshakeError::Tls(rustls::Error::InvalidCertificate(_)))
    ));
    assert!(matches!(
        peer,
        Err(HandshakeError::Tls(rustls::Error::AlertReceived(_)))
    ));
}

#[kimojio::test]
#[ignore = "run in release mode on an idle host"]
async fn loopback_throughput() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let a = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (b, _) = listener.accept().unwrap();
    a.set_nodelay(true).unwrap();
    b.set_nodelay(true).unwrap();
    let (client, server) = pair(a.into(), b.into(), &version::TLS13).await;
    let (mut cr, mut cw) = client.split().await.unwrap();
    let (mut sr, mut sw) = server.split().await.unwrap();
    for size in [64, 16384, 262144] {
        let request = vec![0x55; size];
        let response = vec![0xaa; size];
        let mut rx = vec![0; size];
        let mut tx = vec![0; size];
        let rounds = (64 * 1024 * 1024 / size).min(20000);
        let start = Instant::now();
        for _ in 0..rounds {
            try_join!(
                cr.read(&mut rx, None),
                cw.write(&request, None),
                sr.read(&mut tx, None),
                sw.write(&response, None)
            )
            .unwrap();
            assert!(rx == response && tx == request);
        }
        let elapsed = start.elapsed().as_secs_f64();
        eprintln!(
            "{size} bytes each way, {rounds} duplex rounds, {:.2} us/round, {:.1} MiB/s total",
            elapsed * 1e6 / rounds as f64,
            (2 * size * rounds) as f64 / elapsed / 1048576.0
        );
    }
}
