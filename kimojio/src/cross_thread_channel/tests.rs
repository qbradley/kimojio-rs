// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
use std::{pin::pin, thread};

use super::*;
use crate::operations::spawn_task;

#[test]
fn abandoning_a_queue_drops_values_even_if_senders_survive() {
    let (tx, rx) = cross_thread_channel(1).unwrap();
    let value = Arc::new(5);
    let probe = Arc::downgrade(&value);
    tx.try_send(value).unwrap();
    drop(rx);
    assert!(probe.upgrade().is_none());
    assert!(tx.try_send(Arc::new(6)).unwrap_err().is_closed());
}

#[crate::test]
async fn full_send_waits_and_canceled_send_never_enqueues() {
    let (tx, rx) = cross_thread_channel(1).unwrap();
    tx.try_send(String::from("first")).unwrap();
    let err = tx.try_send(String::from("not queued")).unwrap_err();
    assert!(err.is_full());
    {
        let mut send = pin!(tx.send(err.into_inner()));
        assert!(futures::poll!(send.as_mut()).is_pending());
    }
    let send = spawn_task(async move { tx.send(String::from("second")).await.unwrap() });
    assert_eq!(rx.recv().await.unwrap(), "first");
    assert_eq!(rx.recv().await.unwrap(), "second");
    send.await.unwrap();
    assert_eq!(rx.recv().await, Err(Errno::PIPE));
}

#[crate::test]
async fn simultaneous_waiters_receive_data_and_observe_close() {
    let (tx, rx) = cross_thread_channel(2).unwrap();
    let clone = rx.clone();
    let mut a = pin!(rx.recv());
    let mut b = pin!(clone.recv());
    assert!(futures::poll!(a.as_mut()).is_pending());
    assert!(futures::poll!(b.as_mut()).is_pending());
    let worker = thread::spawn(move || {
        tx.send_blocking(5).unwrap();
        tx.send_blocking(6).unwrap();
    });
    let (a, b) = futures::join!(a, b);
    assert!(matches!((a, b), (Ok(5), Ok(6)) | (Ok(6), Ok(5))));
    assert_eq!(rx.recv().await, Err(Errno::PIPE));
    worker.join().unwrap();
}

#[crate::test]
async fn dropping_last_receiver_wakes_all_pending_senders() {
    let (tx, rx) = cross_thread_channel(1).unwrap();
    tx.try_send(1).unwrap();
    let mut a = pin!(tx.send(2));
    let mut b = pin!(tx.send(3));
    assert!(futures::poll!(a.as_mut()).is_pending());
    assert!(futures::poll!(b.as_mut()).is_pending());
    drop(rx);
    assert_eq!(futures::join!(a, b), (Err(Errno::PIPE), Err(Errno::PIPE)));
}

#[test]
fn competing_threads_deliver_every_value_once_with_backpressure() {
    const PER_PRODUCER: usize = 2_000;
    let (tx, rx) = cross_thread_channel(3).unwrap();
    let produce = |index, tx: CrossThreadSender<_>| {
        for i in 0..PER_PRODUCER {
            tx.send_blocking(index * PER_PRODUCER + i).unwrap();
        }
    };
    let thread_tx = tx.clone();
    let first = thread::spawn(move || produce(0, thread_tx));
    let second = thread::spawn(move || produce(1, tx));
    let rx1 = rx.clone();
    let consume = |rx: CrossThreadReceiver<usize>| {
        let mut values = Vec::new();
        while let Ok(value) = rx.recv_blocking() {
            values.push(value);
        }
        values
    };
    let third = thread::spawn(move || consume(rx1));
    let mut values = consume(rx);
    values.extend(third.join().unwrap());
    first.join().unwrap();
    second.join().unwrap();
    values.sort_unstable();
    assert!(values.into_iter().eq(0..2 * PER_PRODUCER));
}

#[cfg(feature = "tokio")]
#[crate::test]
async fn tokio_can_await_across_the_same_channel() {
    let (tx, incoming) = cross_thread_channel(1).unwrap();
    let (outgoing, rx) = cross_thread_channel(1).unwrap();
    let worker = thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
            .unwrap()
            .block_on(async move {
                let incoming = incoming.into_tokio().unwrap();
                let outgoing = outgoing.into_tokio().unwrap();
                tokio::spawn(async move {
                    for _ in 0..100 {
                        let value: usize = incoming.recv().await.unwrap();
                        outgoing.send(value + 1).await.unwrap();
                    }
                })
                .await
                .unwrap();
            });
    });
    for value in 0..100 {
        tx.send(value).await.unwrap();
        assert_eq!(rx.recv().await.unwrap(), value + 1);
    }
    worker.join().unwrap();
}
