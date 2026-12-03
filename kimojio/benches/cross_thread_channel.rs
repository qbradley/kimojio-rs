// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
use std::{thread, time::Instant};

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use kimojio::{configuration::Configuration, cross_thread_channel};

#[derive(Clone, Copy)]
enum Peer {
    Kimojio,
    Blocking,
    #[cfg(feature = "tokio")]
    Tokio,
}

fn channel(c: &mut Criterion) {
    let mut group = c.benchmark_group("cross_thread_channel");
    for (name, peer) in [
        ("kimojio", Peer::Kimojio),
        ("blocking", Peer::Blocking),
        #[cfg(feature = "tokio")]
        ("tokio", Peer::Tokio),
    ] {
        for window in [1, 64] {
            group.throughput(Throughput::Elements(window));
            group.bench_with_input(BenchmarkId::new(name, window), &window, |b, &window| {
                b.iter_custom(|rounds| {
                    let (tx, incoming) = cross_thread_channel(window as usize).unwrap();
                    let (outgoing, rx) = cross_thread_channel(1).unwrap();
                    let worker = thread::spawn(move || match peer {
                        Peer::Kimojio => {
                            kimojio::run(1, async move {
                                for batch in 0..=rounds {
                                    for item in 0..window {
                                        assert_eq!(
                                            incoming.recv().await.unwrap(),
                                            batch * window + item
                                        );
                                    }
                                    outgoing.send(batch).await.unwrap();
                                }
                            })
                            .unwrap()
                            .unwrap();
                        }
                        Peer::Blocking => {
                            for batch in 0..=rounds {
                                for item in 0..window {
                                    assert_eq!(
                                        incoming.recv_blocking().unwrap(),
                                        batch * window + item
                                    );
                                }
                                outgoing.send_blocking(batch).unwrap();
                            }
                        }
                        #[cfg(feature = "tokio")]
                        Peer::Tokio => {
                            tokio::runtime::Builder::new_current_thread()
                                .enable_io()
                                .build()
                                .unwrap()
                                .block_on(async {
                                    let incoming = incoming.into_tokio().unwrap();
                                    let outgoing = outgoing.into_tokio().unwrap();
                                    for batch in 0..=rounds {
                                        for item in 0..window {
                                            assert_eq!(
                                                incoming.recv().await.unwrap(),
                                                batch * window + item
                                            );
                                        }
                                        outgoing.send(batch).await.unwrap();
                                    }
                                });
                        }
                    });
                    let duration = kimojio::run(0, async move {
                        for item in 0..window {
                            tx.send(item).await.unwrap();
                        }
                        assert_eq!(rx.recv().await.unwrap(), 0);
                        let start = Instant::now();
                        for batch in 1..=rounds {
                            for item in 0..window {
                                tx.send(batch * window + item).await.unwrap();
                            }
                            assert_eq!(rx.recv().await.unwrap(), batch);
                        }
                        start.elapsed()
                    })
                    .unwrap()
                    .unwrap();
                    worker.join().unwrap();
                    duration
                });
            });
        }
    }
}

fn runtime_handle(c: &mut Criterion) {
    c.bench_function("runtime_handle/blocking_round_trip", |b| {
        b.iter_custom(|rounds| {
            let mut runtime = kimojio::Runtime::new(0, Configuration::new());
            let client = runtime
                .get_handle()
                .open_channel_sync(async |value: u64| value.wrapping_add(1))
                .unwrap();
            let (done, finished) = cross_thread_channel(1).unwrap();
            let worker = thread::spawn(move || {
                assert_eq!(client.invoke(0).unwrap(), 1);
                let start = Instant::now();
                for value in 1..=rounds {
                    assert_eq!(client.invoke(value).unwrap(), value.wrapping_add(1));
                }
                done.send_blocking(start.elapsed()).unwrap();
            });
            let duration = runtime
                .block_on(async move { finished.recv().await.unwrap() })
                .unwrap()
                .unwrap();
            worker.join().unwrap();
            duration
        });
    });
}

criterion_group!(benches, channel, runtime_handle);
criterion_main!(benches);
