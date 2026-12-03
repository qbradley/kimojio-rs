#![cfg(target_os = "linux")]

use std::io::Read;
use std::mem::MaybeUninit;
use std::net::TcpListener;
use std::os::unix::net::UnixStream;
use std::pin::pin;
use std::task::Poll;
use std::time::Duration;

use kimojio::operations;
use kimojio_ntex::Runtime;
use ntex::http::Version;
use ntex::rt::{self, Runner};
use ntex::web::{self, App, HttpResponse, HttpServer};
use ntex_bytes::Bytes;
use socket2::SockRef;

#[test]
fn http1_client_and_server_use_kimojio() {
    http1_round_trip();
}

#[ntex::main(rt = Runtime)]
async fn http1_round_trip() {
    operations::nop().await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = HttpServer::new(async |_| {
        App::new().route(
            "/",
            web::post().to(async |body: ntex::util::Bytes| {
                operations::nop().await.unwrap();
                HttpResponse::Ok().body(body)
            }),
        )
    })
    .workers(1)
    .listen(listener, ntex::SharedCfg::default())
    .unwrap()
    .run();

    let client = ntex::client::Client::default();
    for body in ["ping", "still connected"] {
        let response = client
            .post(format!("http://{address}/"))
            .send_body(body)
            .await
            .unwrap();
        assert_eq!(response.version(), Version::HTTP_11);
        assert!(response.status().is_success());
        assert_eq!(response.body().await.unwrap().as_ref(), body.as_bytes());
    }
    server.stop(true).await;
}

#[test]
fn runtime_exit_cancels_pending_borrowed_io() {
    let (socket, mut peer) = UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();

    Runtime
        .block_on(Box::pin(async move {
            let (started, waiter) = ntex_util::channel::oneshot::channel();
            rt::spawn_detached(async move {
                let mut buf = [0; 8];
                let mut read = pin!(operations::read(&socket, &mut buf));
                let mut started = Some(started);
                std::future::poll_fn(|cx| {
                    let result = read.as_mut().poll(cx);
                    if let Some(started) = started.take() {
                        assert!(result.is_pending());
                        started.send(()).unwrap();
                    }
                    result
                })
                .await
                .unwrap();
            });
            waiter.await.unwrap();
            operations::nop().await.unwrap();
        }))
        .unwrap();

    assert_eq!(peer.read(&mut [0]).unwrap(), 0);
}

#[test]
fn short_gathered_writes_preserve_page_order() {
    const HEADER: &[u8] = b"header\r\n";
    const PAGE: usize = 12 * 1024;

    let (socket, peer) = UnixStream::pair().unwrap();
    SockRef::from(&socket).set_send_buffer_size(4096).unwrap();
    Runtime
        .block_on(Box::pin(async move {
            ntex::time::timeout(Duration::from_secs(5), async {
                let io = ntex_net::from_unix_stream(socket, Default::default()).unwrap();
                io.with_write_src(|out| {
                    out.append(Bytes::from_static(HEADER));
                    for &byte in b"abc" {
                        out.append(Bytes::from(vec![byte; PAGE]));
                    }
                })
                .unwrap();

                let mut peek = [MaybeUninit::uninit(); HEADER.len() + 1];
                loop {
                    match SockRef::from(&peer)
                        .recv_with_flags(&mut peek, libc::MSG_DONTWAIT | libc::MSG_PEEK)
                    {
                        Ok(n) if n == peek.len() => break,
                        Ok(n) => assert_ne!(n, 0, "peer closed before flush"),
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => (),
                        Err(error) => panic!("peek failed: {error}"),
                    }
                    ntex::time::sleep(Duration::from_millis(1)).await;
                }
                assert!(
                    std::future::poll_fn(|cx| Poll::Ready(io.poll_flush(cx, true).is_pending()))
                        .await
                );

                let mut actual = vec![0; HEADER.len() + 3 * PAGE];
                let mut offset = 0;
                while offset < actual.len() {
                    let n = operations::read(&peer, &mut actual[offset..])
                        .await
                        .unwrap();
                    assert_ne!(n, 0, "peer closed before all pages arrived");
                    offset += n;
                }
                io.flush(true).await.unwrap();
                assert_eq!(&actual[..HEADER.len()], HEADER);
                let (pages, _) = actual[HEADER.len()..].as_chunks::<PAGE>();
                for (page, &byte) in pages.iter().zip(b"abc") {
                    assert!(page.iter().all(|&b| b == byte));
                }
            })
            .await
            .expect("stalled write did not finish after the peer resumed");
        }))
        .unwrap();
}

#[test]
fn an_idle_runtime_wakes_for_cross_thread_submissions() {
    Runtime
        .block_on(Box::pin(async {
            let handle = rt::Handle::current();
            let (sent, received) = oneshot::async_channel();
            let worker = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(10));
                handle.spawn_detached(async move { sent.send(()).unwrap() });
            });
            ntex::time::timeout(Duration::from_secs(2), received)
                .await
                .unwrap()
                .unwrap();
            worker.join().unwrap();
        }))
        .unwrap();
}
