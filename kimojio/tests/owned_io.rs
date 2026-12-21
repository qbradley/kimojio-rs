// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use kimojio::operations::{self, SharedFd, owned};
use kimojio::{Errno, pipe::bipipe};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::io::{IoSlice, IoSliceMut};
use std::rc::Rc;
use std::time::Duration;

thread_local! {
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;
struct CountingAllocator;

// SAFETY: All allocations and deallocations use the same system allocator.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.set(ALLOCATIONS.get().wrapping_add(1));
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[kimojio::test]
async fn warmed_vectored_round_trip_does_not_allocate() {
    let (reader, writer) = bipipe();
    let (reader, writer) = (Rc::new(reader), Rc::new(writer));
    let mut payload = vec![3; 64];
    let mut gathered = owned::Vectored::new(vec![[4u8; 2]; 16]);
    for i in 0u8..8 {
        ALLOCATIONS.set(0);
        let ((_, returned), result) = owned::writev(&writer, ([i], payload), None).await;
        payload = returned;
        assert_eq!(result, Ok(65));
        let (bufs, result) = owned::readv(&reader, ([0; 1], [0; 64]), None).await;
        assert_eq!(result, Ok(65));
        assert_eq!(bufs, ([i], [3; 64]));

        let (request, result) = gathered.writev(&writer, None, None).await;
        gathered = request;
        assert_eq!(result, Ok(32));
        let mut bytes = [0; 32];
        assert_eq!(operations::read(&reader, &mut bytes).await, Ok(32));
        assert_eq!(bytes, [4; 32]);

        let slices = [IoSlice::new(&[1, 2]), IoSlice::new(&[3])];
        assert_eq!(operations::writev(&writer, &slices, None).await, Ok(3));
        let (mut a, mut b) = ([0; 1], [7; 3]);
        let mut slices = [IoSliceMut::new(&mut a), IoSliceMut::new(&mut b)];
        assert_eq!(operations::readv(&reader, &mut slices, None).await, Ok(3));
        assert_eq!((a, b), ([1], [2, 3, 7]));
        if i >= 3 {
            assert_eq!(ALLOCATIONS.get(), 0);
        }
    }
}

#[kimojio::test]
async fn forgotten_read_never_writes_into_the_callers_storage() {
    let (reader, writer) = bipipe();
    let reader = SharedFd::new(reader);
    let mut dst = [0; 4];
    let mut read = operations::read(&reader, &mut dst);
    assert!(futures::poll!(&mut read).is_pending());
    std::mem::forget(read);
    dst.fill(9);
    operations::write(&writer, b"data").await.unwrap();
    // The descriptor lease is released by the CQE, not by polling the lost future.
    for _ in 0..100 {
        if Rc::strong_count(&reader) == 1 {
            break;
        }
        operations::nop().await.unwrap();
    }
    assert_eq!(Rc::strong_count(&reader), 1);
    assert_eq!(dst, [9; 4]);
}

#[kimojio::test]
async fn cancel_and_timeout_return_the_same_allocation() {
    let (reader, _writer) = bipipe();
    let buf = vec![7; 8192];
    let ptr = buf.as_ptr();
    let read = owned::read(&reader, buf);
    read.cancel();
    let (buf, result) = read.await;
    assert_eq!(result, Err(Errno::CANCELED));
    assert_eq!(buf.as_ptr(), ptr);
    let (buf, result) =
        owned::read_with_timeout(&reader, buf, Some(Duration::from_millis(1))).await;
    assert_eq!(result, Err(Errno::TIME));
    assert_eq!(buf.as_ptr(), ptr);
}

#[kimojio::test]
async fn descriptor_is_retained_before_first_poll() {
    let (reader, writer) = bipipe();
    let write = owned::write(&writer, *b"ok");
    drop(writer);
    assert_eq!(write.await.1, Ok(2));
    assert_eq!(owned::read(&reader, [0; 2]).await, (*b"ok", Ok(2)));
    assert_eq!(owned::read(&reader, [0; 1]).await.1, Ok(0));
}

#[kimojio::test]
async fn copied_writes_do_not_borrow_the_source_until_completion() {
    let (reader, writer) = bipipe();
    let mut bytes = [7; 128];
    let write = operations::write(&writer, &bytes);
    bytes.fill(8);
    drop(writer);
    assert_eq!(write.await, Ok(128));
    assert_eq!(owned::read(&reader, [0; 128]).await, ([7; 128], Ok(128)));
}

#[kimojio::test]
async fn dropping_pending_io_releases_the_last_owner_after_cancellation() {
    let (reader, writer) = bipipe();
    let reader = Rc::new(reader);
    let weak = Rc::downgrade(&reader);
    let mut read = owned::read(&reader, vec![0; 128]);
    drop(reader);
    assert!(futures::poll!(&mut read).is_pending());
    drop(read);
    assert!(weak.upgrade().is_some());
    for _ in 0..100 {
        if weak.upgrade().is_none() {
            break;
        }
        operations::nop().await.unwrap();
    }
    assert!(weak.upgrade().is_none());
    assert_eq!(owned::read(&writer, [0]).await.1, Ok(0));
}
