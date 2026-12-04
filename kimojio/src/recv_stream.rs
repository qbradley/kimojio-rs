// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Owned stream-socket receives on the current runtime's normal I/O ring.

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::mem::{ManuallyDrop, MaybeUninit};
use std::num::NonZeroU32;
use std::os::fd::{AsFd, AsRawFd};
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::atomic::{AtomicU16, Ordering};
use std::task::{Context, Poll, Waker};

use rustix::io_uring::{IoringRecvFlags, io_uring_buf, io_uring_sqe, io_uring_user_data};
use rustix_uring::cqueue::{self, Flags};
use rustix_uring::opcode::{AsyncCancel, Recv, RecvMulti};
use rustix_uring::squeue::Entry;
use rustix_uring::types::{BufRingEntry, Fd};

use crate::{Errno, task::TaskState};

/// A receive buffer whose writable allocation stays put when the owner moves.
///
/// # Safety
///
/// The returned range must be exclusively writable and valid until this value
/// is dropped or accessed mutably again, including if this value moves or is
/// shared by reference. No safe alias may read or write the range while it is
/// lent to the kernel. The buffer must retain its allocation even if forgotten.
pub unsafe trait RecvBuffer: 'static {
    /// Returns storage in which the kernel can append bytes.
    fn spare(&mut self) -> &mut [MaybeUninit<u8>];

    /// Adds the bytes received into the start of the spare storage.
    ///
    /// # Safety
    ///
    /// The caller must have initialized the first `n` spare bytes.
    unsafe fn advance(&mut self, n: usize);
}

// SAFETY: Vec owns a stable heap allocation and spare_capacity_mut is exclusive.
unsafe impl RecvBuffer for Vec<u8> {
    fn spare(&mut self) -> &mut [MaybeUninit<u8>] {
        self.spare_capacity_mut()
    }

    unsafe fn advance(&mut self, n: usize) {
        // SAFETY: The caller guarantees that n spare bytes are initialized.
        unsafe { self.set_len(self.len() + n) };
    }
}

const POOL_ENTRIES: u16 = 512;

/// A pool of kernel-selected receive pages shared by multiple sockets.
///
/// Create one pool on the runtime that uses it. The runtime keeps the pool
/// registered until shutdown. Pages not yet delivered are not replaced, so at
/// most 512 pages can wait for readers across the pool.
pub struct RecvPool<B> {
    group: u16,
    status: Cell<PoolStatus>,
    bounded: Cell<bool>,
    allocate: fn() -> B,
    ring: RefCell<BufRing<B>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PoolStatus {
    Unregistered,
    Registered,
    Retired,
}

impl<B: RecvBuffer> RecvPool<B> {
    /// Registers a pool on the current runtime. `allocate` must return a buffer
    /// with nonempty spare storage. If registration fails, use owned single
    /// receives instead.
    pub fn new(allocate: fn() -> B) -> Result<Rc<Self>, Errno> {
        let ring = BufRing::new(allocate)?;
        let mut task = TaskState::get();
        let group = u16::try_from(task.receives.pools.len()).map_err(|_| Errno::NOSPC)?;
        let pool = Rc::new(Self {
            group,
            status: Cell::new(PoolStatus::Unregistered),
            bounded: Cell::new(true),
            allocate,
            ring: RefCell::new(ring),
        });
        // Reserve the registry slot before publishing any pointers.
        task.receives.pools.push(pool.clone());
        let result = {
            let ring = pool.ring.borrow();
            // SAFETY: From registration until successful unregistration, the
            // allocation stays pinned and Pool::drop will not free it.
            unsafe {
                task.ring.submitter().register_buf_ring(
                    ring.entries.as_ptr() as _,
                    POOL_ENTRIES,
                    group,
                )
            }
        };
        if let Err(error) = result {
            task.receives.pools.pop();
            drop(task);
            return Err(error);
        }
        pool.status.set(PoolStatus::Registered);
        Ok(pool)
    }

    fn recycle(&self, bid: u16) {
        if self.status.get() == PoolStatus::Registered {
            self.ring.borrow_mut().publish(bid);
        }
    }

    fn take(&self, bid: u16, len: usize) -> B {
        let mut ring = self.ring.borrow_mut();
        let mut page = std::mem::replace(&mut ring.pages[usize::from(bid)], (self.allocate)());
        if self.status.get() == PoolStatus::Registered {
            ring.publish(bid);
        }
        // SAFETY: This CQE reports len bytes initialized in the selected page.
        unsafe { page.advance(len) };
        page
    }
}

trait RegisteredPool {
    fn unregister(&self, submitter: &rustix_uring::Submitter<'_>);
}

impl<B> RegisteredPool for RecvPool<B> {
    fn unregister(&self, submitter: &rustix_uring::Submitter<'_>) {
        self.status
            .set(if submitter.unregister_buf_ring(self.group).is_ok() {
                PoolStatus::Unregistered
            } else {
                PoolStatus::Retired
            });
    }
}

impl<B> Drop for RecvPool<B> {
    fn drop(&mut self) {
        if self.status.get() != PoolStatus::Unregistered {
            // If shutdown could not prove quiescence, the kernel might still
            // access both the descriptor array and the pages it points to.
            self.ring.get_mut().leak = true;
        }
    }
}

struct BufRing<B> {
    entries: NonNull<io_uring_buf>,
    layout: Layout,
    pages: ManuallyDrop<Box<[B]>>,
    tail: u16,
    leak: bool,
}

impl<B: RecvBuffer> BufRing<B> {
    fn new(allocate: fn() -> B) -> Result<Self, Errno> {
        let pages = (0..POOL_ENTRIES).map(|_| allocate()).collect::<Box<_>>();
        let layout = Layout::from_size_align(
            usize::from(POOL_ENTRIES) * size_of::<io_uring_buf>(),
            rustix::param::page_size(),
        )
        .unwrap();
        // SAFETY: The descriptor array has a nonzero, page-aligned layout.
        let entries = NonNull::new(unsafe { alloc_zeroed(layout) })
            .ok_or(Errno::NOMEM)?
            .cast();
        let mut ring = Self {
            entries,
            layout,
            pages: ManuallyDrop::new(pages),
            tail: 0,
            leak: false,
        };
        for bid in 0..POOL_ENTRIES {
            ring.publish(bid);
        }
        Ok(ring)
    }

    fn publish(&mut self, bid: u16) {
        let spare = self.pages[usize::from(bid)].spare();
        assert!(!spare.is_empty());
        let index = usize::from(self.tail & (POOL_ENTRIES - 1));
        // SAFETY: A new slot or a consumed slot is exclusively ours until the
        // release store. Write the fields separately: entry zero's final two
        // bytes are the shared tail, not part of the descriptor we own.
        unsafe {
            let entry = self.entries.as_ptr().add(index);
            (&raw mut (*entry).addr).write(spare.as_mut_ptr().cast::<std::ffi::c_void>().into());
            (&raw mut (*entry).len).write(u32::try_from(spare.len()).unwrap_or(u32::MAX));
            (&raw mut (*entry).bid).write(bid);
            self.tail = self.tail.wrapping_add(1);
            (*BufRingEntry::tail(self.entries.as_ptr().cast()).cast::<AtomicU16>())
                .store(self.tail, Ordering::Release);
        }
    }
}

impl<B> Drop for BufRing<B> {
    fn drop(&mut self) {
        if !self.leak {
            // SAFETY: Registration either never succeeded or was undone, and
            // no remaining request can select pages.
            unsafe {
                dealloc(self.entries.as_ptr().cast(), self.layout);
                ManuallyDrop::drop(&mut self.pages);
            }
        }
    }
}

/// The bytes and status of one receive completion, in stream order.
pub struct RecvShot<B> {
    /// The owned buffer, if this receive had one. A single receive always
    /// returns its buffer, even on EOF or cancellation.
    pub buffer: Option<B>,
    /// The number of bytes appended to the buffer, EOF (zero), or an error.
    pub result: Result<usize, Errno>,
    /// Whether this was the last completion of the current receive.
    pub last: bool,
    /// Whether the kernel observed additional unread socket data.
    pub socket_nonempty: bool,
}

/// Owns the read side of a stream socket for one receive at a time.
///
/// Use one receiver per socket. Do not mix it with another reader if byte order
/// matters. Dropping this handle requests cancellation; the runtime keeps the
/// socket and any submitted buffers until the final receive completion. This
/// also holds if the handle is forgotten.
pub struct RecvStream<B: RecvBuffer> {
    state: Rc<Receive<B>>,
}

impl<B: RecvBuffer> RecvStream<B> {
    /// Creates an idle receiver. The optional pool enables bounded multishot
    /// receives; owned single receives work without a pool.
    pub fn new(fd: Rc<impl AsFd + 'static>, pool: Option<Rc<RecvPool<B>>>) -> Self {
        Self {
            state: Rc::new(Receive {
                fd,
                pool,
                inner: RefCell::new(ReceiveState {
                    active: None,
                    first: None,
                    pending: VecDeque::new(),
                    waker: None,
                    abandoned: false,
                }),
            }),
        }
    }

    /// Receives in multiple completions until at least `limit` bytes arrive
    /// or the receive ends for another reason. The last completion can go
    /// past `limit` by less than one page.
    ///
    /// Returns `false` if no pool is available or the kernel has rejected
    /// bounded receive. Linux kernels before 6.17 can report `NOTSUP` on the
    /// first attempt. In either case, try an owned single receive instead.
    ///
    /// Call only after consuming the previous receive's last completion.
    pub fn start_bounded(&mut self, limit: NonZeroU32) -> bool {
        let Some(pool) = &self.state.pool else {
            return false;
        };
        if pool.status.get() != PoolStatus::Registered || !pool.bounded.get() {
            return false;
        }

        let entry = bounded_recv(Fd(self.state.fd.as_fd().as_raw_fd()), pool.group, limit);
        self.start(entry, Flight::Bounded);
        true
    }

    /// Receives once into the spare capacity of `buffer`, which must be
    /// nonempty. Call only after consuming the previous last completion.
    pub fn start_single(&mut self, mut buffer: B) {
        let spare = buffer.spare();
        assert!(!spare.is_empty(), "receive buffer has no spare capacity");
        let entry = Recv::new(
            Fd(self.state.fd.as_fd().as_raw_fd()),
            spare.as_mut_ptr().cast(),
            u32::try_from(spare.len()).unwrap_or(u32::MAX),
        )
        .build();
        self.start(entry, Flight::Single(buffer));
    }

    fn start(&mut self, entry: Entry, flight: Flight<B>) {
        let mut state = self.state.inner.borrow_mut();
        assert!(state.active.is_none() && state.first.is_none() && !state.abandoned);
        let mut task = TaskState::get();
        let id = task.receives.insert(self.state.clone());
        state.active = Some(Active {
            id,
            canceling: false,
            flight,
        });
        task.submit_receive(entry.user_data(id));
    }

    /// Requests cancellation but preserves any bytes that have already arrived.
    /// Continue polling until the last completion before starting another receive.
    pub fn cancel(&mut self) {
        if let Some(id) = self.state.cancel() {
            submit_cancel(&mut TaskState::get(), id);
        }
    }

    /// Returns the next completion, or `None` when no receive is pending.
    pub fn poll_shot(&mut self, cx: &mut Context<'_>) -> Poll<Option<RecvShot<B>>> {
        let mut state = self.state.inner.borrow_mut();
        if let Some(shot) = state.first.take() {
            state.first = state.pending.pop_front();
            drop(state);
            let buffer = match shot.buffer {
                ShotBuffer::None => None,
                ShotBuffer::Owned(buffer) => Some(buffer),
                ShotBuffer::Selected(bid) => Some(
                    self.state
                        .pool
                        .as_ref()
                        .unwrap()
                        .take(bid, shot.result.unwrap()),
                ),
            };
            Poll::Ready(Some(RecvShot {
                buffer,
                result: shot.result,
                last: shot.last,
                socket_nonempty: shot.socket_nonempty,
            }))
        } else if state.active.is_some() {
            if !state
                .waker
                .as_ref()
                .is_some_and(|w| w.will_wake(cx.waker()))
            {
                state.waker = Some(cx.waker().clone());
            }
            Poll::Pending
        } else {
            Poll::Ready(None)
        }
    }
}

impl<B: RecvBuffer> Drop for RecvStream<B> {
    fn drop(&mut self) {
        self.state.abandon();
        self.cancel();
    }
}

struct Receive<B> {
    fd: Rc<dyn AsFd>,
    pool: Option<Rc<RecvPool<B>>>,
    inner: RefCell<ReceiveState<B>>,
}

struct ReceiveState<B> {
    active: Option<Active<B>>,
    first: Option<Shot<B>>,
    pending: VecDeque<Shot<B>>,
    waker: Option<Waker>,
    abandoned: bool,
}

struct Active<B> {
    id: io_uring_user_data,
    canceling: bool,
    flight: Flight<B>,
}

enum Flight<B> {
    Bounded,
    Single(B),
}

enum ShotBuffer<B> {
    None,
    Owned(B),
    Selected(u16),
}

struct Shot<B> {
    buffer: ShotBuffer<B>,
    result: Result<usize, Errno>,
    last: bool,
    socket_nonempty: bool,
}

pub(crate) trait ReceiveOp {
    fn complete(&self, flags: Flags, result: Result<u32, Errno>) -> Option<Waker>;
    fn cancel(&self) -> Option<io_uring_user_data>;
    fn abandon(&self);
}

impl<B: RecvBuffer> ReceiveOp for Receive<B> {
    fn complete(&self, flags: Flags, result: Result<u32, Errno>) -> Option<Waker> {
        let mut state = self.inner.borrow_mut();
        let last = !cqueue::more(flags);
        let mut result = result.map(|n| n as usize);
        let mut buffer = ShotBuffer::None;

        if let Some(bid) = cqueue::buffer_select(flags) {
            if !state.abandoned && result.is_ok_and(|n| n > 0) {
                buffer = ShotBuffer::Selected(bid);
            } else {
                self.pool.as_ref().unwrap().recycle(bid);
            }
        }
        if last {
            match state.active.take().unwrap().flight {
                Flight::Single(mut page) => {
                    if let Ok(n) = result {
                        // SAFETY: The completed receive initialized n bytes.
                        unsafe { page.advance(n) };
                    }
                    buffer = ShotBuffer::Owned(page);
                }
                Flight::Bounded => {
                    if matches!(result, Err(Errno::INVAL | Errno::OPNOTSUPP)) {
                        // Older kernels reject nonzero optlen before reading.
                        self.pool.as_ref().unwrap().bounded.set(false);
                        result = Err(Errno::NOTSUP);
                    }
                }
            }
        }
        if state.abandoned {
            return None;
        }
        let shot = Shot {
            buffer,
            result,
            last,
            socket_nonempty: cqueue::sock_nonempty(flags),
        };
        if state.first.is_none() {
            state.first = Some(shot);
        } else {
            state.pending.push_back(shot);
        }
        state.waker.take()
    }

    fn cancel(&self) -> Option<io_uring_user_data> {
        let mut state = self.inner.borrow_mut();
        let active = state.active.as_mut()?;
        if std::mem::replace(&mut active.canceling, true) {
            None
        } else {
            Some(active.id)
        }
    }

    fn abandon(&self) {
        let mut state = self.inner.borrow_mut();
        state.abandoned = true;
        let first = state.first.take();
        let waker = state.waker.take();
        for shot in first.into_iter().chain(state.pending.drain(..)) {
            if let ShotBuffer::Selected(bid) = shot.buffer {
                self.pool.as_ref().unwrap().recycle(bid);
            }
        }
        drop(state);
        drop(waker);
    }
}

#[derive(Default)]
pub(crate) struct Receives {
    slots: Vec<ReceiveSlot>,
    free: Option<NonZeroU32>,
    live: usize,
    pools: Vec<Rc<dyn RegisteredPool>>,
}

#[derive(Default)]
struct ReceiveSlot {
    generation: u32,
    free_next: Option<NonZeroU32>,
    op: Option<Rc<dyn ReceiveOp>>,
}

impl Receives {
    // Legacy user data is either null or an aligned Rc pointer. A separate
    // generation for each arm keeps a late cancel from targeting a new arm.
    pub(crate) fn is_receive(id: io_uring_user_data) -> bool {
        id.u64_() & 1 != 0
    }

    fn insert(&mut self, op: Rc<dyn ReceiveOp>) -> io_uring_user_data {
        let index = if let Some(free) = self.free {
            let index = free.get() - 1;
            self.free = self.slots[index as usize].free_next.take();
            index
        } else {
            let index = u32::try_from(self.slots.len()).expect("exhausted receive slots");
            assert!(index <= u32::MAX >> 1, "exhausted receive slots");
            self.slots.push(ReceiveSlot::default());
            index
        };
        let slot = &mut self.slots[index as usize];
        slot.op = Some(op);
        self.live += 1;
        ((u64::from(slot.generation) << 32) | u64::from((index << 1) | 1)).into()
    }

    pub(crate) fn operation(&mut self, id: io_uring_user_data, last: bool) -> Rc<dyn ReceiveOp> {
        let id = id.u64_();
        let index = (id as u32) >> 1;
        let slot = &mut self.slots[index as usize];
        assert_eq!(slot.generation, (id >> 32) as u32);
        if last {
            let op = slot.op.take().unwrap();
            self.live -= 1;
            // Retire this slot rather than reuse an ID on wraparound.
            if let Some(next) = slot.generation.checked_add(1) {
                slot.generation = next;
                slot.free_next = self.free.replace(NonZeroU32::new(index + 1).unwrap());
            }
            op
        } else {
            slot.op.as_ref().unwrap().clone()
        }
    }

    pub(crate) fn active(&self) -> Vec<Rc<dyn ReceiveOp>> {
        self.slots.iter().filter_map(|s| s.op.clone()).collect()
    }

    pub(crate) fn is_idle(&self) -> bool {
        self.live == 0
    }

    pub(crate) fn unregister_pools(&mut self, submitter: &rustix_uring::Submitter<'_>) {
        assert!(self.is_idle());
        for pool in &self.pools {
            pool.unregister(submitter);
        }
    }
}

impl Drop for Receives {
    fn drop(&mut self) {
        // An unwinding runtime can drop its registry without reaping the
        // kernel. Do not free direct buffers that the kernel can still write.
        if !self.is_idle() {
            for slot in &mut self.slots {
                std::mem::forget(slot.op.take());
            }
        }
    }
}

pub(crate) fn submit_cancel(task: &mut TaskState, id: io_uring_user_data) {
    task.submit_receive(AsyncCancel::new(id).build());
}

fn bounded_recv(fd: Fd, group: u16, limit: NonZeroU32) -> Entry {
    let entry = RecvMulti::new(fd, group).build();
    // SAFETY: The pinned rustix-uring 0.6.0 Entry is a repr(C) wrapper
    // containing exactly rustix::io_uring::io_uring_sqe. The kernel's optlen
    // occupies the same u32 union field as file_index (UAPI byte offset 44).
    // Keep the typed builder for the rest of the entry, including user data.
    const {
        assert!(size_of::<Entry>() == size_of::<io_uring_sqe>());
        assert!(align_of::<Entry>() == align_of::<io_uring_sqe>());
        assert!(std::mem::offset_of!(io_uring_sqe, splice_fd_in_or_file_index_or_addr_len) == 44);
    }
    let mut raw = unsafe { std::mem::transmute::<Entry, io_uring_sqe>(entry) };
    raw.splice_fd_in_or_file_index_or_addr_len.file_index = limit.get();
    raw.ioprio.recv_flags = IoringRecvFlags::MULTISHOT | IoringRecvFlags::POLL_FIRST;
    // SAFETY: See the representation guarantee above.
    unsafe { std::mem::transmute::<io_uring_sqe, Entry>(raw) }
}

#[cfg(test)]
mod tests {
    use std::future::poll_fn;
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    use super::*;
    use crate::{Runtime, configuration::Configuration, operations};

    async fn shot<B: RecvBuffer>(receiver: &mut RecvStream<B>) -> RecvShot<B> {
        poll_fn(|cx| receiver.poll_shot(cx)).await.unwrap()
    }

    #[crate::test]
    async fn bounded_receive_keeps_the_final_page_and_leaves_the_rest_on_the_socket() {
        let (socket, mut peer) = UnixStream::pair().unwrap();
        let Ok(pool) = RecvPool::new(|| Vec::with_capacity(32)) else {
            assert!(operations::kernel_version() < (6, 17));
            return;
        };
        let mut receiver = RecvStream::new(Rc::new(socket), Some(pool));
        let input: Vec<u8> = (0..100).collect();
        peer.write_all(&input).unwrap();
        assert!(receiver.start_bounded(NonZeroU32::new(73).unwrap()));
        let first = shot(&mut receiver).await;
        if first.result == Err(Errno::NOTSUP) {
            assert!(operations::kernel_version() < (6, 17));
            assert!(!receiver.start_bounded(NonZeroU32::MIN));
            receiver.start_single(Vec::with_capacity(100));
            assert_eq!(shot(&mut receiver).await.buffer.unwrap(), input);
            return;
        }
        assert!(!first.last);
        let first_page = first.buffer.unwrap();
        let mut rest = Vec::new();
        loop {
            let item = shot(&mut receiver).await;
            rest.extend(item.buffer.unwrap());
            if item.last {
                break;
            }
        }
        assert_eq!(first_page, input[..32]);
        let received = first_page.len() + rest.len();
        assert!((73..73 + 32).contains(&received) && received < input.len());
        assert_eq!(rest, input[32..received]);

        receiver.start_single(Vec::with_capacity(32));
        let item = shot(&mut receiver).await;
        assert!(item.last);
        assert_eq!(item.buffer.unwrap(), input[received..]);
        drop(peer);
        receiver.start_single(Vec::with_capacity(32));
        assert_eq!(shot(&mut receiver).await.result, Ok(0));
    }

    #[crate::test]
    async fn cancel_returns_the_buffer_and_leaves_the_next_receive_unaffected() {
        let (socket, mut peer) = UnixStream::pair().unwrap();
        let mut receiver = RecvStream::new(Rc::new(socket), None);
        let mut buffer = Vec::with_capacity(32);
        buffer.extend_from_slice(b"partial ");
        receiver.start_single(buffer);
        operations::nop().await.unwrap();
        receiver.cancel();
        receiver.cancel();
        let canceled = shot(&mut receiver).await;
        assert!(canceled.last);
        assert_eq!(canceled.result, Err(Errno::CANCELED));
        receiver.start_single(canceled.buffer.unwrap());
        peer.write_all(b"message").unwrap();
        assert_eq!(
            shot(&mut receiver).await.buffer.unwrap(),
            b"partial message"
        );
    }

    #[crate::test]
    async fn cancel_after_a_nonterminal_page_keeps_received_data() {
        let (socket, mut peer) = UnixStream::pair().unwrap();
        let Ok(pool) = RecvPool::new(|| Vec::with_capacity(32)) else {
            assert!(operations::kernel_version() < (6, 17));
            return;
        };
        let mut receiver = RecvStream::new(Rc::new(socket), Some(pool));
        assert!(receiver.start_bounded(NonZeroU32::new(1024).unwrap()));
        peer.write_all(b"first").unwrap();
        let first = shot(&mut receiver).await;
        if first.result == Err(Errno::NOTSUP) {
            assert!(operations::kernel_version() < (6, 17));
            return;
        }
        assert!(!first.last);
        assert_eq!(first.buffer.unwrap(), b"first");
        receiver.cancel();
        let last = shot(&mut receiver).await;
        assert!(last.last);
        assert_eq!(last.result, Err(Errno::CANCELED));
        assert!(receiver.start_bounded(NonZeroU32::MIN));
        peer.write_all(b"second").unwrap();
        assert_eq!(shot(&mut receiver).await.buffer.unwrap(), b"second");
    }

    #[crate::test]
    async fn a_stalled_reader_cannot_republish_its_unconsumed_pages() {
        let Ok(pool) = RecvPool::new(|| Vec::with_capacity(1)) else {
            assert!(operations::kernel_version() < (6, 17));
            return;
        };
        const PAGES_PER_SOCKET: usize = 64;
        let mut stalled = Vec::new();
        for value in 0..usize::from(POOL_ENTRIES) / PAGES_PER_SOCKET {
            let (socket, mut peer) = UnixStream::pair().unwrap();
            let input = [value as u8; PAGES_PER_SOCKET];
            peer.write_all(&input).unwrap();
            let mut receiver = RecvStream::new(Rc::new(socket), Some(pool.clone()));
            assert!(receiver.start_bounded(NonZeroU32::new(PAGES_PER_SOCKET as u32).unwrap()));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while receiver.state.inner.borrow().active.is_some() {
                assert!(std::time::Instant::now() < deadline);
                operations::nop().await.unwrap();
            }
            if receiver.state.inner.borrow().first.as_ref().unwrap().result == Err(Errno::NOTSUP) {
                assert!(operations::kernel_version() < (6, 17));
                return;
            }
            stalled.push((receiver, input));
        }

        let (socket, mut peer) = UnixStream::pair().unwrap();
        peer.write_all(b"tail").unwrap();
        let mut receiver = RecvStream::new(Rc::new(socket), Some(pool));
        assert!(receiver.start_bounded(NonZeroU32::new(4).unwrap()));
        assert_eq!(shot(&mut receiver).await.result, Err(Errno::NOBUFS));

        for (mut reader, expected) in stalled {
            let mut got = Vec::new();
            loop {
                let item = shot(&mut reader).await;
                got.extend(item.buffer.unwrap());
                if item.last {
                    break;
                }
            }
            assert_eq!(got, expected);
        }
        assert!(receiver.start_bounded(NonZeroU32::new(4).unwrap()));
        let mut tail = Vec::new();
        loop {
            let item = shot(&mut receiver).await;
            tail.extend(item.buffer.unwrap());
            if item.last {
                break;
            }
        }
        assert_eq!(tail, b"tail");
    }

    struct DropPage(Vec<u8>, Rc<Cell<bool>>);

    // SAFETY: The first field owns the entire allocation for the spare range.
    unsafe impl RecvBuffer for DropPage {
        fn spare(&mut self) -> &mut [MaybeUninit<u8>] {
            self.0.spare()
        }

        unsafe fn advance(&mut self, n: usize) {
            // SAFETY: Forward the initialized-prefix guarantee.
            unsafe { self.0.advance(n) };
        }
    }

    impl Drop for DropPage {
        fn drop(&mut self) {
            self.1.set(true);
        }
    }

    #[test]
    fn shutdown_reaps_a_forgotten_receive() {
        let dropped = Rc::new(Cell::new(false));
        let observed = dropped.clone();
        let (socket, _peer) = UnixStream::pair().unwrap();
        let mut runtime = Runtime::new(0, Configuration::new());
        runtime
            .block_on(async move {
                let mut receiver = RecvStream::new(Rc::new(socket), None);
                receiver.start_single(DropPage(Vec::with_capacity(16), observed.clone()));
                operations::nop().await.unwrap();
                std::mem::forget(receiver);
                assert!(!observed.get());
            })
            .unwrap()
            .unwrap();
        assert!(dropped.get());
    }
}
