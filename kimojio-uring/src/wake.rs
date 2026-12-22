// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::{AdmissionError, Id, Operation, Ring, Wait};
use rustix::io::Errno;
use rustix::io_uring::{IoringOp, IoringRegisterOp, io_uring_sqe};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::sync::Arc;

// Local operation IDs always have a nonzero generation in their high word.
pub(super) const WAKE: u64 = 1;

fn message(fd: &OwnedFd) -> io_uring_sqe {
    let mut sqe = io_uring_sqe {
        opcode: IoringOp::MsgRing,
        fd: fd.as_raw_fd(),
        ..Default::default()
    };
    sqe.off_or_addr2.user_data = WAKE.into();
    sqe
}

/// Send a wake without creating an issuer ring on the calling thread.
#[expect(unsafe_code)]
pub fn send_msg_ring(fd: &OwnedFd) -> Result<(), Errno> {
    let entry = message(fd);
    // SAFETY: This registration requires -1, not a BorrowedFd. Linux copies
    // the pointer-free message synchronously while the destination is borrowed.
    let result = unsafe {
        libc::syscall(
            libc::SYS_io_uring_register,
            -1_i32,
            IoringRegisterOp::RegisterSendMsgRing as u32,
            &entry,
            1_u32,
        )
    };
    if result < 0 {
        return Err(Errno::from_io_error(&std::io::Error::last_os_error()).unwrap());
    }
    Ok(())
}

/// Only a confirmed send lets the caller omit its fallback wake.
#[derive(Debug, PartialEq, Eq)]
pub enum PeerWake {
    Confirmed,
    Failed,
    Pending,
}

enum Wake {
    Peer(Arc<OwnedFd>),
    Watch(Arc<dyn AsFd>),
}

impl crate::op::Single for Wake {
    fn file(&self) -> Option<crate::File> {
        None
    }

    fn prepare_sqe(
        &mut self,
        _: &crate::RingState,
        sqe: &mut io_uring_sqe,
    ) -> Result<(), crate::SubmitError> {
        match self {
            Self::Peer(fd) => *sqe = message(fd),
            Self::Watch(owner) => {
                *sqe = io_uring_sqe {
                    opcode: IoringOp::PollAdd,
                    fd: owner.as_fd().as_raw_fd(),
                    ..Default::default()
                };
                sqe.op_flags.poll_events =
                    u16::from_ne_bytes(rustix::event::PollFlags::IN.bits().to_ne_bytes());
            }
        }
        Ok(())
    }

    fn into_operation(self, _: &mut crate::raw::Submission, _: &mut crate::Resources) -> Operation {
        match self {
            Self::Peer(_destination) => Operation::Peer { _destination },
            Self::Watch(_owner) => Operation::Watch { _owner },
        }
    }
}

impl Ring {
    /// Duplicate the wake destination for use by remote senders.
    /// Drop the returned descriptor normally. Passing it to [`crate::receipt::close`]
    /// leaks it because Linux rejects asynchronous closes of ring descriptors.
    pub fn wake_destination(&self) -> Result<OwnedFd, Errno> {
        rustix::io::fcntl_dupfd_cloexec(self.0.queue.fd(), 0)
    }

    /// Try one enter without flushing a batch or consuming unrelated results.
    pub fn wake_peer(&mut self, destination: &Arc<OwnedFd>) -> PeerWake {
        if self.pending() != 0 || self.ready() != 0 {
            return PeerWake::Failed;
        }
        let Ok(id) = self.submit(crate::op::Request(Wake::Peer(destination.clone()))) else {
            return PeerWake::Failed;
        };
        if self.enter(Wait::Poll).is_err() {
            return PeerWake::Pending;
        }
        let Some(cqe) = self.0.queue.take_if(|key| key == id.key.0) else {
            return PeerWake::Pending;
        };
        struct Ignore;
        impl crate::Handler for Ignore {}
        let mut status = Ok(());
        self.0.dispatch(
            id.key,
            crate::CommandResult {
                result: cqe.entry.res,
                flags: cqe.entry.flags.bits(),
                extra: cqe.extension,
            },
            &mut Ignore,
            &mut status,
        );
        if cqe.result().is_ok() {
            PeerWake::Confirmed
        } else {
            PeerWake::Failed
        }
    }

    /// Retain the fallback wake source until its one-shot poll completes.
    pub fn watch_readable(&mut self, owner: Arc<dyn AsFd>) -> Result<Id, AdmissionError> {
        self.submit_batch(crate::op::Request(Wake::Watch(owner)))
            .map_err(|(error, _)| error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[expect(unsafe_code)]
    fn failed_enter_pins_destination_until_retry_completes() {
        let mut ring = Ring::builder()
            .entries(8)
            .build_queue(crate::Queue::disabled(8).unwrap())
            .unwrap();
        let mut target = Ring::new(8).unwrap();
        let destination = Arc::new(target.wake_destination().unwrap());
        let pin = Arc::downgrade(&destination);
        assert_eq!(ring.wake_peer(&destination), PeerWake::Pending);
        drop(destination);
        assert!(pin.upgrade().is_some());
        // SAFETY: ENABLE_RINGS takes no argument and the ring is disabled.
        unsafe {
            rustix::io_uring::io_uring_register(
                ring.0.queue.fd(),
                IoringRegisterOp::RegisterEnableRings,
                std::ptr::null(),
                0,
            )
        }
        .unwrap();
        struct Ignore;
        impl crate::Handler for Ignore {}
        assert_eq!(ring.wait(&mut Ignore).unwrap(), 1);
        assert!(pin.upgrade().is_none());
        target.enter(Wait::Poll).unwrap();
        assert_eq!(
            target.dispatch_one(&mut Ignore).unwrap(),
            Some(crate::Progress::Wake)
        );
    }
}
