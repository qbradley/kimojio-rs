// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use kimojio_uring::{
    Buffer, Command, CommandData, CommandResources, CommandResult, File, Handler, Id,
    InvalidRequest, Ring, SubmitError, Submitter,
};
use rustix::fd::AsFd;
use rustix::io::Errno;
use std::net::UdpSocket;
use std::rc::Rc;
use std::time::{Duration, Instant};

// SOCKET_URING_OP_SIOCINQ returns the number of unread bytes without
// dereferencing anything in the command payload.
const INQ: CommandData = CommandData {
    opcode: 0,
    bytes: [0; 80],
};

fn socket(bytes: &[u8]) -> UdpSocket {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    if !bytes.is_empty() {
        UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .send_to(bytes, socket.local_addr().unwrap())
            .unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        assert_eq!(socket.peek_from(&mut [0]).unwrap().0, 1);
    }
    socket
}

fn drain(ring: &mut Ring, handler: &mut impl Handler) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !ring.is_idle() {
        assert!(Instant::now() < deadline);
        ring.wait_until(deadline, handler).unwrap();
    }
}

#[derive(Default)]
struct Events(Vec<(Id, CommandResult, CommandResources)>);

impl Handler for Events {
    fn command_completed(
        &mut self,
        _: &mut Submitter<'_>,
        id: Id,
        result: CommandResult,
        owner: CommandResources,
    ) {
        self.0.push((id, result, owner));
    }
}

#[test]
fn stateless_command_uses_the_requested_socket_selector() {
    let mut ring = Ring::new(1).unwrap();
    let file = ring.attach(socket(b"pending").into());
    // SAFETY: SOCKET_URING_OP_SIOCOUTQ has no pointer arguments. No
    // outbound datagrams remain queued on this loopback socket.
    let command = Command::new(CommandData { opcode: 1, ..INQ });
    let id = unsafe { ring.uring_cmd(file, command) }.unwrap();
    let mut events = Events::default();
    drain(&mut ring, &mut events);
    assert!(
        matches!(&events.0[..], [(got, result, CommandResources::None)]
        if *got == id && result.result == 0)
    );
}

#[test]
fn refusal_precedes_preparation_and_a_panic_leaves_no_request() {
    let mut ring = Ring::new(1).unwrap();
    let file = ring.attach(socket(b"").into());
    let mut state = Box::new(42_u32);
    let ptr = std::ptr::from_mut(&mut *state);
    ring.nop().unwrap();
    let command = Command::with_state(state, |_| panic!("full queue"));
    // SAFETY: No command can be published on this full ring.
    let (err, state) = unsafe { ring.uring_cmd(file, command) }.unwrap_err();
    assert_eq!(err, SubmitError::Full);
    assert_eq!(ptr.cast_const(), std::ptr::from_ref(&*state));
    drain(&mut ring, &mut Events::default());
    let state = Rc::new(state);
    let command = Command::with_state(Box::new(state.clone()), |_| panic!("prepare"));
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: The closure unwinds before returning any bytes.
        unsafe { ring.uring_cmd(file, command) }
    }));
    assert!(caught.is_err());
    assert_eq!(Rc::strong_count(&state), 1);
    assert!(ring.is_idle());
    ring.close(file).unwrap();
    let command = Command::with_state(Box::new(()), |_| panic!("closed file"));
    // SAFETY: The closed handle cannot reach the kernel.
    assert_eq!(
        unsafe { ring.uring_cmd(file, command) },
        Err((
            SubmitError::Invalid(InvalidRequest::InvalidFile),
            Box::new(())
        ))
    );
}

#[test]
fn callback_reuses_slot_and_box_across_queue_wraps() {
    struct Repeat {
        file: File,
        address: *const u32,
        count: u32,
    }
    impl Handler for Repeat {
        fn command_completed(
            &mut self,
            submit: &mut Submitter<'_>,
            id: Id,
            result: CommandResult,
            owner: CommandResources,
        ) {
            assert_eq!(result.result, 5);
            let CommandResources::State(state) = owner else {
                panic!()
            };
            let state = state.downcast::<String>().unwrap_err();
            assert!(state.is::<u32>());
            let state = state.downcast::<u32>().unwrap();
            assert_eq!(std::ptr::from_ref(&*state), self.address);
            self.count += 1;
            assert_eq!(*state, self.count);
            if self.count < 16 {
                let command = Command::with_state(state, |n| {
                    *n += 1;
                    INQ
                });
                // SAFETY: INQ on the same socket has no pointer arguments.
                let next = unsafe { submit.uring_cmd(self.file, command) }.unwrap();
                assert_eq!(id.index(), next.index());
                assert_ne!(id, next);
                assert_eq!(submit.cancel(id), Ok(kimojio_uring::CancelStatus::TooLate));
            }
        }
    }
    let mut ring = Ring::new(1).unwrap();
    let socket = socket(b"hello");
    let file = ring.register(socket.as_fd()).unwrap();
    let mut address = std::ptr::null();
    let command = Command::with_state(Box::new(1_u32), |n| {
        address = std::ptr::from_ref(n);
        INQ
    });
    // SAFETY: A registered UDP socket supports the pointer-free INQ command.
    unsafe { ring.uring_cmd(file, command) }.unwrap();
    let mut repeat = Repeat {
        file,
        address,
        count: 0,
    };
    drain(&mut ring, &mut repeat);
    assert_eq!(repeat.count, 16);
}

#[test]
fn status_is_not_an_output_length_and_errors_return_inputs() {
    let mut ring = Ring::new(4).unwrap();
    let file = ring.attach(socket(b"unread").into());
    let mut output = Vec::with_capacity(16);
    output.push(7);
    let spare = output.spare_capacity_mut().as_mut_ptr();
    let command = Command::read(output, |dst| {
        assert_eq!(dst.as_mut_ptr(), spare);
        INQ
    });
    // SAFETY: INQ reports a count but does not touch the buffer.
    let read = unsafe { ring.uring_cmd(file, command) }.unwrap();
    let regular =
        ring.attach(rustix::fs::memfd_create("command", rustix::fs::MemfdFlags::CLOEXEC).unwrap());
    let input = Buffer::Owned(b"input".to_vec());
    let ptr = input.as_ref().as_ptr();
    let command = Command::write(input, |src| {
        assert_eq!(src.as_ptr(), ptr);
        INQ
    });
    // SAFETY: memfd has no command handler and cannot interpret these bytes.
    let write = unsafe { ring.uring_cmd(regular, command) }.unwrap();
    let mut events = Events::default();
    drain(&mut ring, &mut events);
    assert_eq!(events.0.len(), 2);
    for (id, result, owner) in events.0 {
        match owner {
            CommandResources::Output(buffer) => {
                assert_eq!((id, result.result), (read, 6));
                assert_eq!(buffer.as_ref(), &[7]);
            }
            CommandResources::Input(buffer) => {
                assert_eq!(
                    (id, result.result),
                    (write, -Errno::OPNOTSUPP.raw_os_error())
                );
                assert_eq!(buffer.as_ref().as_ptr(), ptr);
            }
            _ => panic!(),
        }
    }
}

#[test]
fn fixed_lease_survives_cancellation_and_returns_on_staged_drop() {
    let mut ring = Ring::new(4).unwrap();
    let file = ring.attach(socket(b"").into());
    let pool = ring.fixed_pool(1, 4096).unwrap();
    let mut other = Ring::new(1).unwrap();
    let foreign = other.fixed_pool(1, 4096).unwrap().acquire(128).unwrap();
    let command = Command::read(foreign, |_| panic!("foreign buffer"));
    // SAFETY: Admission must reject the foreign registration.
    let (err, _) = unsafe { ring.uring_cmd(file, command) }.unwrap_err();
    assert_eq!(err, SubmitError::Invalid(InvalidRequest::ForeignBuffer));
    let command = Command::read(pool.acquire(4096).unwrap(), |_| INQ);
    // SAFETY: The socket ignores the payload. It cannot access the lease.
    let id = unsafe { ring.uring_cmd(file, command) }.unwrap();
    ring.cancel(id).unwrap();
    assert!(pool.acquire(1).is_none());
    let mut events = Events::default();
    drain(&mut ring, &mut events);
    assert_eq!(events.0.len(), 1);
    let (completed, result, owner) = events.0.pop().unwrap();
    assert_eq!(id, completed);
    assert!(result.result == 0 || result.result == -Errno::CANCELED.raw_os_error());
    let CommandResources::Output(output) = owner else {
        panic!()
    };
    assert!(pool.acquire(1).is_none());
    // SAFETY: The ring will withdraw the staged INQ without submitting it.
    unsafe { ring.uring_cmd(file, Command::write(output.freeze(), |_| INQ)) }.unwrap();
    drop(ring);
    assert!(pool.acquire(4096).is_some());
}

#[test]
fn unwinding_command_drop_does_not_recycle_an_unresolved_receive() {
    struct PanicOnDrop;
    impl Drop for PanicOnDrop {
        fn drop(&mut self) {
            panic!("custom destructor");
        }
    }

    let mut ring = Ring::new(2).unwrap();
    let file = ring.attach(socket(b"").into());
    let pool = ring.fixed_pool(1, 4096).unwrap();
    ring.recv_append_buffer(file, pool.acquire(4096).unwrap())
        .unwrap();
    assert_eq!(ring.poll(&mut Events::default()).unwrap(), 0);
    let command = Command::with_state(Box::new(PanicOnDrop), |_| INQ);
    // SAFETY: INQ has no pointer arguments and is still staged at drop.
    assert!(unsafe { ring.uring_cmd(file, command) }.is_ok());
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(ring))).is_err());
    // No terminal CQE was observed before the panic.
    assert!(pool.acquire(1).is_none());
}
