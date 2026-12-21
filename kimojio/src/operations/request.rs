// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;
use std::any::Any;
use std::cell::{Cell, RefCell};
use std::os::fd::BorrowedFd;

/// Share a descriptor across operations without duplicating it on each submission.
pub type SharedFd = Rc<OwnedFd>;

/// A descriptor retained independently of the submitting future.
pub enum Descriptor {
    Shared(SharedFd),
    Owned(OwnedFd),
}

impl AsFd for Descriptor {
    fn as_fd(&self) -> BorrowedFd<'_> {
        match self {
            Self::Shared(fd) => fd.as_fd(),
            Self::Owned(fd) => fd.as_fd(),
        }
    }
}

/// Use `SharedFd` for repeated operations. Ordinary descriptors are duplicated.
pub trait IoFd: AsFd {
    fn retain(&self) -> Result<Descriptor, Errno> {
        rustix::io::fcntl_dupfd_cloexec(self.as_fd(), 0).map(Descriptor::Owned)
    }
}

impl IoFd for SharedFd {
    fn retain(&self) -> Result<Descriptor, Errno> {
        Ok(Descriptor::Shared(self.clone()))
    }
}
impl<T: IoFd + ?Sized> IoFd for &T {
    fn retain(&self) -> Result<Descriptor, Errno> {
        (**self).retain()
    }
}
impl<T: IoFd + ?Sized> IoFd for &mut T {
    fn retain(&self) -> Result<Descriptor, Errno> {
        (**self).retain()
    }
}
impl IoFd for OwnedFd {}
impl IoFd for BorrowedFd<'_> {}
impl IoFd for std::fs::File {}
impl IoFd for std::net::TcpListener {}
impl IoFd for std::net::TcpStream {}
impl IoFd for std::net::UdpSocket {}
impl IoFd for std::os::unix::net::UnixStream {}
impl IoFd for std::os::unix::net::UnixListener {}
impl IoFd for std::os::unix::net::UnixDatagram {}

thread_local! {
    // Only empty slots enter the cache. Never keep a user's buffers or descriptors here.
    static SLOTS: RefCell<Vec<Rc<dyn Any>>> = const { RefCell::new(Vec::new()) };
}

/// Never move the payload between preparing the SQE and retiring its CQE.
pub(super) struct Slot<B: 'static>(Rc<RefCell<Option<B>>>);

impl<B: 'static> Slot<B> {
    pub(super) fn new(data: B) -> Self {
        let mut slot = SLOTS
            .with_borrow_mut(|slots| {
                let index = slots.iter().rposition(|s| s.is::<RefCell<Option<B>>>())?;
                slots
                    .swap_remove(index)
                    .downcast::<RefCell<Option<B>>>()
                    .ok()
            })
            .unwrap_or_default();
        *Rc::get_mut(&mut slot).unwrap().get_mut() = Some(data);
        Self(slot)
    }

    pub(super) fn prepare<R>(&mut self, build: impl FnOnce(&mut B) -> R) -> R {
        build(
            Rc::get_mut(&mut self.0)
                .unwrap()
                .get_mut()
                .as_mut()
                .unwrap(),
        )
    }

    pub(super) fn resources(&self, fd: Option<Descriptor>) -> CompletionResources {
        CompletionResources::Request(Cell::new(Some(Request {
            _fd: fd,
            payload: self.0.clone(),
        })))
    }

    pub(super) fn finish(self) -> B {
        let mut slot = self.0;
        let data = Rc::get_mut(&mut slot)
            .expect("request still in flight")
            .get_mut()
            .take()
            .unwrap();
        SLOTS.with_borrow_mut(|slots| {
            if slots.len() < 256 {
                slots.push(slot);
            }
        });
        data
    }
}

trait Payload {
    fn release(self: Rc<Self>);
}

impl<B: 'static> Payload for RefCell<Option<B>> {
    fn release(self: Rc<Self>) {
        // Paths and addresses have no returning future to recycle the slot.
        if Rc::strong_count(&self) == 1 {
            drop(Slot(self).finish());
        }
    }
}

pub(crate) struct Request {
    _fd: Option<Descriptor>,
    payload: Rc<dyn Payload>,
}

impl Request {
    pub(crate) fn release(self) {
        self.payload.release();
    }
}

pub(super) fn descriptor<T: Unpin, C: crate::ring_future::MakeResult<T>>(
    fd: &impl IoFd,
    io_type: IOType,
    build: impl FnOnce(Fd) -> rustix_uring::squeue::Entry,
) -> crate::ring_future::RingFuture<'static, T, C> {
    use crate::ring_future::RingFuture;
    let fd = match fd.retain() {
        Ok(fd) => fd,
        Err(e) => return RingFuture::failed(e),
    };
    let raw = fd.as_fd().as_raw_fd();
    RingFuture::with_polled(
        build(Fd(raw)),
        raw,
        None,
        io_type,
        false,
        CompletionResources::Descriptor(Cell::new(Some(fd))),
    )
}
