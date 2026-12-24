// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use kimojio_uring::OperationError;
use kimojio_uring::{
    Batch, Buffer, File, Handler, Id, ReceiveEnd, ReceiveMode, Ring, SendMode, SubmitError,
    Submitter,
};
use rustix::event::{EventfdFlags, PollFlags, eventfd};
use rustix::io::Errno;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

fn drain(ring: &mut Ring, handler: &mut impl Handler) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !ring.is_idle() {
        assert!(Instant::now() < deadline, "missing callback");
        ring.wait_until(deadline, handler).unwrap();
    }
}

#[test]
fn panic_in_the_middle_of_a_nop_batch_consumes_that_cqe() {
    #[derive(Default)]
    struct Nops(Vec<Id>);
    impl Handler for Nops {
        fn completed(&mut self, _: &mut Submitter<'_>, id: Id, result: Result<(), OperationError>) {
            result.unwrap();
            self.0.push(id);
            if self.0.len() == 2 {
                panic!("second nop");
            }
        }
    }

    let mut ring = Ring::new(4).unwrap();
    let ids = [(); 3].map(|()| ring.nop().unwrap());
    let mut seen = Nops::default();
    let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        drain(&mut ring, &mut seen);
    }));
    assert!(interrupted.is_err());
    assert_eq!(seen.0.len(), 2);
    assert_eq!(ring.poll(&mut seen).unwrap(), 1);
    assert_eq!(seen.0.len(), 3);
    assert!(ids.iter().all(|id| seen.0.contains(id)));
    assert!(ring.is_idle());
    let next = ring.nop().unwrap();
    assert_eq!(ring.wait(&mut seen).unwrap(), 1);
    assert_eq!(seen.0[3], next);
}

#[test]
fn multishot_receive_continues_after_a_handler_panics() {
    #[derive(Default)]
    struct Bytes(Vec<u8>);
    impl Handler for Bytes {
        fn received(&mut self, _: &mut Submitter<'_>, _: Id, batch: Batch<'_>) {
            for chunk in batch {
                self.0.extend_from_slice(chunk.as_ref());
            }
            if self.0.len() == 2 {
                panic!("second datagram");
            }
        }
    }

    let (tx, rx) = std::os::unix::net::UnixDatagram::pair().unwrap();
    let mut ring = Ring::new(8).unwrap();
    let file = ring.attach(rx.into());
    let group = ring.provide(8, 64, ReceiveMode::Whole).unwrap();
    let recv = ring.recv_multishot(file, group).unwrap();
    for byte in b"abc" {
        tx.send(&[*byte]).unwrap();
    }
    let mut seen = Bytes::default();
    let deadline = Instant::now() + Duration::from_secs(3);
    let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        while Instant::now() < deadline {
            ring.wait_until(deadline, &mut seen).unwrap();
        }
    }));
    assert!(interrupted.is_err());
    assert_eq!(seen.0, b"ab");
    assert_eq!(ring.poll(&mut seen).unwrap(), 1);
    assert_eq!(seen.0, b"abc");
    tx.send(b"d").unwrap();
    assert_eq!(ring.wait_until(deadline, &mut seen).unwrap(), 1);
    assert_eq!(seen.0, b"abcd");
    ring.cancel(recv).unwrap();
    drain(&mut ring, &mut seen);
}

#[test]
fn mixed_chain_preserves_owners_on_full_and_retries_atomically() {
    use kimojio_uring::{op, receipt};
    use std::rc::Rc;
    let mut ring = Ring::new(2).unwrap();
    let (reader, writer) = UnixStream::pair().unwrap();
    let file = ring.attach(reader.into());
    let writer = Rc::new(writer.into());
    let (plan, mut receipt) = receipt::write(&writer, *b"ok", None).split();
    let chain = plan
        .unwrap()
        .into_request()
        .link(op::recv_append(file, Vec::with_capacity(2)));
    ring.nop().unwrap();
    let (err, chain) = ring.submit(chain).unwrap_err();
    assert_eq!(err, SubmitError::Full);
    assert!(receipt.try_take().is_none());
    assert_eq!(ring.pending(), 1);
    #[derive(Default)]
    struct Read(Vec<u8>);
    impl Handler for Read {
        fn received_buffer(
            &mut self,
            _: &mut Submitter<'_>,
            _: Id,
            result: Result<usize, OperationError>,
            buffer: kimojio_uring::BufferMut,
            _: bool,
        ) {
            assert_eq!(result, Ok(2));
            self.0.extend_from_slice(buffer.as_ref());
        }
    }
    let mut read = Read::default();
    drain(&mut ring, &mut read);
    ring.submit(chain).unwrap();
    drain(&mut ring, &mut read);
    assert_eq!(receipt.try_take(), Some((*b"ok", Ok(2))));
    assert!(receipt.try_take().is_none());
    assert_eq!(read.0, b"ok");
}

#[test]
fn linked_receive_honors_early_cancel_and_close() {
    use kimojio_uring::{BufferMut, CancelStatus, op};
    #[derive(Default)]
    struct Results(Vec<(Id, Result<usize, OperationError>)>);
    impl Handler for Results {
        fn received_buffer(
            &mut self,
            _: &mut Submitter<'_>,
            id: Id,
            result: Result<usize, OperationError>,
            _: BufferMut,
            _: bool,
        ) {
            self.0.push((id, result));
        }
    }
    for close in [false, true] {
        let mut ring = Ring::new(4).unwrap();
        let (a, mut writer) = UnixStream::pair().unwrap();
        let (b, _peer) = UnixStream::pair().unwrap();
        let a = ring.attach(a.into());
        let b = ring.attach(b.into());
        let (first, (_, last)) = ring
            .submit(
                op::recv_append(a, Vec::with_capacity(1))
                    .link(op::nop().hard_link(op::recv_append(b, Vec::with_capacity(1)))),
            )
            .unwrap();
        if close {
            ring.close(b).unwrap();
        } else {
            assert_eq!(ring.cancel(last), Ok(CancelStatus::Requested));
            assert_eq!(ring.cancel(last), Ok(CancelStatus::Requested));
        }
        let mut results = Results::default();
        ring.poll(&mut results).unwrap();
        writer.write_all(b"x").unwrap();
        drain(&mut ring, &mut results);
        assert_eq!(
            results.0,
            [(first, Ok(1)), (last, Err(OperationError::Canceled))]
        );
    }
}

#[test]
fn cancellation_and_private_timer_are_not_extra_operations() {
    let mut ring = Ring::new(4).unwrap();
    let (reader, _writer) = UnixStream::pair().unwrap();
    let file = ring.attach(reader.into());
    let id = ring
        .submit(
            kimojio_uring::op::recv_append(file, Vec::with_capacity(4))
                .timeout(Duration::from_secs(2)),
        )
        .unwrap();
    assert_eq!(ring.cancel(id), Ok(kimojio_uring::CancelStatus::Requested));
    assert_eq!(ring.cancel(id), Ok(kimojio_uring::CancelStatus::Requested));
    let stats = ring.statistics();
    assert_eq!((stats.outstanding, stats.pending), (1, 3));
    struct Ignore;
    impl Handler for Ignore {}
    drain(&mut ring, &mut Ignore);
    let stats = ring.statistics();
    assert_eq!(
        (stats.outstanding, stats.peak, stats.submissions),
        (0, 1, 3)
    );
    assert!(stats.enters > 0 && stats.completions >= 2);
}

#[test]
fn dropping_after_enter_keeps_the_undispatched_result() {
    use kimojio_uring::{Wait, receipt};
    use std::rc::Rc;

    let mut ring = Ring::new(2).unwrap();
    let file = Rc::new(std::fs::File::open("/dev/zero").unwrap().into());
    let (read, mut receipt) = receipt::read(&file, [42; 2], None).split();
    ring.submit(read.unwrap().into_request()).unwrap();
    ring.enter(Wait::One).unwrap();
    assert!(receipt.try_take().is_none());
    drop(ring);
    assert_eq!(receipt.try_take(), Some(([0; 2], Ok(2))));
}

#[test]
fn dropping_staged_work_returns_unsubmitted_owners_once() {
    use kimojio_uring::receipt;
    use std::rc::Rc;

    let mut ring = Ring::new(4).unwrap();
    let (socket, mut peer) = UnixStream::pair().unwrap();
    let socket = Rc::new(socket.into());
    let (read, mut input) = receipt::read(&socket, [42; 2], None).split();
    let (send, mut output) =
        receipt::send_zc(&socket, *b"hi", rustix::net::SendFlags::empty()).split();
    ring.submit(read.unwrap().into_request().timeout(Duration::from_secs(1)))
        .unwrap();
    ring.submit(send.unwrap().into_request()).unwrap();
    assert_eq!(ring.statistics().submissions, 0);
    drop(socket);
    drop(ring);
    assert_eq!(
        input.try_take(),
        Some(([42; 2], Err(OperationError::Canceled)))
    );
    assert_eq!(
        output.try_take(),
        Some((*b"hi", Err(OperationError::Canceled)))
    );
    assert!(input.try_take().is_none() && output.try_take().is_none());
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    assert_eq!(peer.read(&mut [0; 2]).unwrap(), 0);
}

#[test]
fn notification_observes_the_error_only_until_the_consumer_takes_it() {
    use kimojio_uring::receipt;
    use std::rc::Rc;

    struct Reader(receipt::Receipt<([u8; 2], Result<usize, OperationError>)>);
    impl Handler for Reader {
        fn receipt_ready(&mut self, _: &mut Submitter<'_>, _: Id, ready: receipt::Completion) {
            assert_eq!(ready.error(), Some(OperationError::Os(Errno::BADF)));
            assert_eq!(
                self.0.try_take(),
                Some(([42; 2], Err(OperationError::Os(Errno::BADF))))
            );
            assert_eq!(ready.error(), None);
        }
    }

    let mut ring = Ring::new(2).unwrap();
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/null")
        .unwrap();
    let file = Rc::new(file.into());
    let (id, receipt) = ring.submit_receipt(receipt::read(&file, [42; 2], None));
    id.unwrap();
    let mut reader = Reader(receipt);
    drain(&mut ring, &mut reader);
    assert!(reader.0.is_taken());
}

#[test]
fn transfer_ticket_waits_for_both_the_receipt_and_the_notification() {
    use kimojio_uring::receipt;
    use std::rc::Rc;

    #[derive(Default)]
    struct Hold(Option<receipt::Completion>);
    impl Handler for Hold {
        fn receipt_ready(&mut self, _: &mut Submitter<'_>, _: Id, done: receipt::Completion) {
            self.0 = Some(done);
        }
    }

    let mut ring = Ring::new(2).unwrap();
    let mut ticket = receipt::TransferTicket::new();
    let (reader, mut writer) = UnixStream::pair().unwrap();
    let reader = Rc::new(reader.into());
    let (plan, mut receipt) = ticket.read(&reader, [0; 4], None).split();
    kimojio_uring::executor::admit(&mut ring, plan.unwrap(), None).unwrap();
    let (_, mut busy) = ticket.write(&reader, [1; 4], None).split();
    assert_eq!(
        busy.try_take(),
        Some((
            [1; 4],
            Err(OperationError::Rejected(SubmitError::TicketBusy))
        ))
    );
    writer.write_all(b"data").unwrap();
    let mut hold = Hold::default();
    drain(&mut ring, &mut hold);
    assert_eq!(receipt.try_take(), Some((*b"data", Ok(4))));
    let (_, mut busy) = ticket.read(&reader, [2; 4], None).split();
    assert_eq!(
        busy.try_take(),
        Some((
            [2; 4],
            Err(OperationError::Rejected(SubmitError::TicketBusy))
        ))
    );
    drop(hold);

    let (plan, mut receipt) = ticket.write(&reader, *b"next", None).split();
    kimojio_uring::executor::admit(&mut ring, plan.unwrap(), None).unwrap();
    drain(&mut ring, &mut Hold::default());
    assert_eq!(receipt.try_take(), Some((*b"next", Ok(4))));
    let mut bytes = [0; 4];
    writer.read_exact(&mut bytes).unwrap();
    assert_eq!(bytes, *b"next");
}

#[test]
fn opened_descriptor_is_shared_until_the_last_request_releases_it() {
    use kimojio_uring::receipt;
    use rustix::fs::{Mode, OFlags};
    use std::os::fd::AsRawFd;

    struct Ignore;
    impl Handler for Ignore {}
    let mut ring = Ring::new(4).unwrap();
    let (open, mut opened) = receipt::open(c"/dev/zero", OFlags::RDONLY, Mode::empty()).split();
    ring.submit(open.unwrap().into_request()).unwrap();
    drain(&mut ring, &mut Ignore);
    let fd = opened.try_take().unwrap().unwrap();
    assert!(
        rustix::io::fcntl_getfd(&fd)
            .unwrap()
            .contains(rustix::io::FdFlags::CLOEXEC)
    );
    let (read, mut data) = receipt::read(&fd, [42; 2], None).split();
    let read = read.unwrap();
    assert_eq!(read.kind(), receipt::Kind::Read);
    assert_eq!(read.fd(), fd.as_raw_fd());
    let (busy, mut result) = receipt::close(fd.clone()).split();
    assert!(matches!(
        busy,
        Err(OperationError::Rejected(SubmitError::SharedDescriptor))
    ));
    assert_eq!(
        result.try_take(),
        Some(Err(OperationError::Rejected(SubmitError::SharedDescriptor)))
    );
    ring.submit(read.into_request()).unwrap();
    drain(&mut ring, &mut Ignore);
    assert_eq!(data.try_take(), Some(([0; 2], Ok(2))));

    let (close, mut closed) = receipt::close(fd).split();
    ring.submit(close.unwrap().into_request()).unwrap();
    drain(&mut ring, &mut Ignore);
    assert_eq!(closed.try_take(), Some(Ok(())));
}

#[test]
fn receipt_sockets_are_close_on_exec() {
    use kimojio_uring::receipt;
    use rustix::io::{FdFlags, fcntl_getfd};
    use rustix::net::{AddressFamily, SocketType};
    use std::net::{TcpListener, TcpStream};

    let mut ring = Ring::new(2).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let _peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let listener = receipt::SharedFd::new(listener.into());
    let (socket, mut created) = ring.submit_receipt(receipt::socket(
        AddressFamily::INET,
        SocketType::STREAM,
        None,
    ));
    let (accept, mut accepted) = ring.submit_receipt(receipt::accept(&listener));
    socket.unwrap();
    accept.unwrap();
    drain(&mut ring, &mut ());
    for fd in [created.try_take(), accepted.try_take()] {
        assert!(
            fcntl_getfd(fd.unwrap().unwrap())
                .unwrap()
                .contains(FdFlags::CLOEXEC)
        );
    }
}

#[test]
fn receipt_refusal_returns_storage_without_driving_the_ring() {
    use kimojio_uring::receipt;

    let mut ring = Ring::new(1).unwrap();
    let fd = receipt::SharedFd::new(std::fs::File::open("/dev/zero").unwrap().into());
    ring.nop().unwrap();
    let (id, mut result) = ring
        .submitter()
        .submit_receipt(receipt::read(&fd, [7; 4], None));
    assert_eq!(id, Err(OperationError::Rejected(SubmitError::Full)));
    assert_eq!(
        result.try_take(),
        Some(([7; 4], Err(OperationError::Rejected(SubmitError::Full))))
    );
    let (id, mut result) = ring.submit_receipt(receipt::close(fd.clone()));
    assert_eq!(
        id,
        Err(OperationError::Rejected(SubmitError::SharedDescriptor))
    );
    assert_eq!(
        result.try_take(),
        Some(Err(OperationError::Rejected(SubmitError::SharedDescriptor)))
    );
    drain(&mut ring, &mut ());
}

#[test]
fn sleep_only_succeeds_on_normal_expiry() {
    use kimojio_uring::receipt;

    let mut ring = Ring::new(2).unwrap();
    let (id, mut elapsed) = ring.submit_receipt(receipt::sleep(Duration::from_millis(1)).unwrap());
    id.unwrap();
    let (plan, mut rejected) = receipt::sleep(Duration::ZERO).unwrap().split();
    plan.unwrap().refuse(OperationError::Os(Errno::TIME));
    assert_eq!(
        rejected.try_take(),
        Some(Err(OperationError::Os(Errno::TIME)))
    );
    drain(&mut ring, &mut ());
    assert_eq!(elapsed.try_take(), Some(Ok(())));
}

#[test]
fn receipt_range_flags_reach_linux() {
    use kimojio_uring::receipt;

    let mut ring = Ring::new(2).unwrap();
    let fd = receipt::SharedFd::new(
        rustix::fs::memfd_create(c"range", rustix::fs::MemfdFlags::CLOEXEC).unwrap(),
    );
    let (sync, mut invalid) = ring.submit_receipt(receipt::sync_file_range(&fd, 0, 1, u32::MAX));
    sync.unwrap();
    drain(&mut ring, &mut ());
    assert_eq!(
        invalid.try_take(),
        Some(Err(OperationError::Os(Errno::INVAL)))
    );
}

#[test]
fn dropping_an_idle_plan_releases_its_descriptor_before_the_receipt() {
    use kimojio_uring::receipt;
    use std::rc::Rc;

    let (reader, _writer) = UnixStream::pair().unwrap();
    let fd: receipt::SharedFd = Rc::new(reader.into());
    let pin = Rc::downgrade(&fd);
    let (plan, receipt) = receipt::read(&fd, [0u8; 4], None).split();
    drop(fd);
    assert!(pin.upgrade().is_some());
    drop(plan.unwrap());
    assert!(pin.upgrade().is_none());
    assert!(receipt.get().is_none());
}

#[test]
fn owned_read_retains_shared_fd_and_returns_initialized_storage_after_callback() {
    use kimojio_uring::receipt;
    use std::rc::Rc;
    #[derive(Default)]
    struct ReadBack(Option<receipt::Completion>);
    impl Handler for ReadBack {
        fn receipt_ready(
            &mut self,
            submit: &mut Submitter<'_>,
            id: Id,
            completed: receipt::Completion,
        ) {
            assert_eq!(submit.cancel(id), Ok(kimojio_uring::CancelStatus::TooLate));
            assert_eq!(submit.nop().unwrap().index(), id.index());
            assert!(self.0.replace(completed).is_none());
        }
    }
    let mut ring = Ring::new(2).unwrap();
    let (reader, mut writer) = UnixStream::pair().unwrap();
    let fd: receipt::SharedFd = Rc::new(reader.into());
    let pin = Rc::downgrade(&fd);
    let (plan, mut receipt) = receipt::read(&fd, [9u8; 4], None).split();
    drop(fd);
    ring.submit(plan.unwrap().into_request().timeout(Duration::from_secs(2)))
        .unwrap();
    writer.write_all(&[1, 2]).unwrap();
    let mut events = ReadBack::default();
    drain(&mut ring, &mut events);
    let done = events.0.unwrap();
    assert_eq!(*receipt.get().unwrap(), ([1, 2, 9, 9], Ok(2)));
    assert!(pin.upgrade().is_some());
    drop(done);
    assert!(pin.upgrade().is_none());
    assert_eq!(receipt.try_take(), Some(([1, 2, 9, 9], Ok(2))));
}

#[test]
fn delayed_or_foreign_notifications_cannot_take_a_reused_context() {
    use kimojio_uring::{executor, receipt};

    #[derive(Default)]
    struct Tasks(executor::Contexts<String>);
    impl Handler for Tasks {
        fn receipt_ready(&mut self, submit: &mut Submitter<'_>, id: Id, _: receipt::Completion) {
            assert_eq!(self.0.take(id).as_deref(), Some("read"));
            let next = submit.nop().unwrap();
            assert_eq!(next.index(), id.index());
            self.0.insert(next, "next".into());
            assert!(self.0.take(id).is_none());
            assert_eq!(self.0.take(next).as_deref(), Some("next"));
            assert!(self.0.take(next).is_none());
        }
    }
    let mut ring = Ring::new(2).unwrap();
    let mut tasks = Tasks::default();
    let (plan, mut result) = receipt::nop().split();
    let id = executor::admit(&mut ring, plan.unwrap(), None).unwrap();
    tasks.0.insert(id, "read".into());
    let other = Ring::new(2).unwrap().nop().unwrap();
    assert_eq!(other.index(), id.index());
    assert!(tasks.0.take(other).is_none());
    drain(&mut ring, &mut tasks);
    assert_eq!(result.try_take(), Some(Ok(())));
}

#[test]
fn callback_can_submit_a_whole_chain_after_slot_reuse() {
    use kimojio_uring::op;
    #[derive(Default)]
    struct Chain {
        ids: Option<(Id, Id)>,
        done: Vec<Id>,
    }
    impl Handler for Chain {
        fn completed(
            &mut self,
            submit: &mut Submitter<'_>,
            id: Id,
            result: Result<(), OperationError>,
        ) {
            result.unwrap();
            if self.ids.is_none() {
                let ids = submit.submit(op::nop().link(op::nop())).unwrap();
                assert_eq!(ids.0.index(), id.index());
                self.ids = Some(ids);
            } else {
                self.done.push(id);
            }
        }
    }
    let mut ring = Ring::new(2).unwrap();
    ring.nop().unwrap();
    let mut chain = Chain::default();
    drain(&mut ring, &mut chain);
    let (a, b) = chain.ids.unwrap();
    assert_eq!(chain.done.len(), 2);
    assert!(chain.done.contains(&a) && chain.done.contains(&b));
}

#[test]
fn release_can_retry_a_suffix_after_sent_reuses_the_only_slot() {
    struct Retry {
        file: File,
        first: Id,
        next: Option<Id>,
        retry: Option<Buffer>,
        releases: usize,
    }

    impl Handler for Retry {
        fn sent(
            &mut self,
            submit: &mut Submitter<'_>,
            id: Id,
            result: Result<usize, OperationError>,
        ) {
            if id == self.first {
                assert_eq!(result, Ok(1));
                let next = submit.nop().unwrap();
                assert_eq!(id.index(), next.index());
                assert_ne!(next, id);
                self.next = Some(next);
            } else {
                assert_eq!(result, Ok(3));
                submit.close(self.file).unwrap();
            }
        }

        fn released(&mut self, submit: &mut Submitter<'_>, id: Id, buffer: Buffer) {
            self.releases += 1;
            if id == self.first {
                assert_eq!(submit.cancel(id), Ok(kimojio_uring::CancelStatus::TooLate));
                let (error, buffer) = submit
                    .send(self.file, buffer, 1, SendMode::Copy)
                    .unwrap_err();
                assert_eq!(error, SubmitError::Full);
                self.retry = Some(buffer);
            }
        }

        fn completed(
            &mut self,
            submit: &mut Submitter<'_>,
            id: Id,
            result: Result<(), OperationError>,
        ) {
            result.unwrap();
            assert_eq!(self.next.take(), Some(id));
            submit
                .send(self.file, self.retry.take().unwrap(), 1, SendMode::Copy)
                .unwrap();
        }
    }

    let (tx, mut rx) = UnixStream::pair().unwrap();
    rx.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut ring = Ring::new(1).unwrap();
    let file = ring.attach(tx.into());
    let first = ring
        .send(file, Buffer::Owned(b"abcd".to_vec()), 3, SendMode::Copy)
        .unwrap();
    let mut handler = Retry {
        file,
        first,
        next: None,
        retry: None,
        releases: 0,
    };
    ring.wait(&mut handler).unwrap();
    assert!(
        handler.retry.is_some(),
        "callback work must wait for another drive"
    );
    drain(&mut ring, &mut handler);
    assert_eq!(handler.releases, 2);
    let mut bytes = Vec::new();
    rx.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"dbcd");
}

#[test]
fn multishot_batch_survives_slot_growth_and_close_with_a_full_queue() {
    struct Close {
        file: File,
        received: Vec<u8>,
        completed: usize,
        ended: bool,
    }

    impl Handler for Close {
        fn received(&mut self, submit: &mut Submitter<'_>, _: Id, batch: Batch<'_>) {
            for _ in 0..4 {
                submit.provide(2, 64, ReceiveMode::Whole).unwrap();
            }
            for _ in 0..64 {
                submit.nop().unwrap();
            }
            assert_eq!(submit.nop(), Err(SubmitError::Full));
            submit.close(self.file).unwrap();
            for chunk in batch {
                self.received.extend_from_slice(chunk.as_ref());
            }
        }

        fn completed(&mut self, _: &mut Submitter<'_>, _: Id, result: Result<(), OperationError>) {
            result.unwrap();
            self.completed += 1;
        }

        fn ended(
            &mut self,
            _: &mut Submitter<'_>,
            _: Id,
            result: Result<ReceiveEnd, OperationError>,
        ) {
            assert_eq!(result, Err(OperationError::Canceled));
            self.ended = true;
        }
    }

    let (mut tx, rx) = UnixStream::pair().unwrap();
    let mut ring = Ring::new(64).unwrap();
    let file = ring.attach(rx.into());
    let group = ring.provide(2, 64, ReceiveMode::Whole).unwrap();
    ring.recv_multishot(file, group).unwrap();
    tx.write_all(b"x").unwrap();
    let mut handler = Close {
        file,
        received: Vec::new(),
        completed: 0,
        ended: false,
    };
    drain(&mut ring, &mut handler);
    assert_eq!(handler.received, b"x");
    assert_eq!(handler.completed, 64);
    assert!(handler.ended);
}

#[test]
fn ids_stay_dense_while_requests_come_and_go() {
    struct Ignore;
    impl Handler for Ignore {}
    let mut ring = Ring::new(64).unwrap();
    let file = ring.attach(eventfd(0, EventfdFlags::CLOEXEC).unwrap());
    let armed = ring.poll_fd(file, PollFlags::IN).unwrap();
    assert_eq!(armed.index(), 0);
    ring.poll(&mut Ignore).unwrap();
    // Callers size their own tables by the requests outstanding at once.
    for _ in 0..200 {
        let ids = [(); 3].map(|_| ring.nop().unwrap());
        assert!(ids.iter().all(|id| (1..=3).contains(&id.index())));
        ring.wait(&mut Ignore).unwrap();
    }
}
