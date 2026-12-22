// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Measure what the driver adds to each operation.
//!
//! `overhead count [CASE...]` single-steps every case and prints exact
//! user-mode instructions and heap allocations. `op` is the marginal cost
//! of one more operation in a turn, from batches of 1 and 32. `turn` is the
//! fixed cost of one drive. Cases that name two requests count the pair,
//! and `echo` counts one round trip of four. `raw` is the same split for a
//! hand-written ring that copies prepared SQEs and reads each result. It
//! does the same kernel work, except that `until` waits without a deadline
//! and `timeout` and `deadline` skip the completion of their timer. Those
//! three floors are therefore a little too low. A system call counts as one
//! instruction. Counts include this program's own buffer handling. They do
//! not depend on load or clock speed, but they say nothing about cache
//! misses or stalls. Use `time` for those.
//!
//! `overhead time CASE driver|raw BATCH ROUNDS` prints CSV: case, mode,
//! batch, completions, failures, elapsed ns/op. Pin it to one CPU and
//! alternate the builds under comparison. Every completion is checked.
//! Wrong byte counts and errors are failures, and the run then exits with 1.

use kimojio_uring::OperationError;
use kimojio_uring::{
    Batch, Buffer, BufferMut, Command, CommandData, CommandResources, CommandResult, Directory,
    File, FixedPool, Gather, Handler, Id, Message, ReceiveEnd, ReceiveMode, Ring, SendMode,
    SendUsage, Submitter, op,
};
use rustix::event::{EventfdFlags, PollFlags, eventfd};
use rustix::fd::{AsFd, AsRawFd, OwnedFd};
use rustix::fs::{
    Advice, MemfdFlags, Mode as FileMode, OFlags, RenameFlags, Statx, XattrFlags, memfd_create,
};
use rustix::io_uring::{
    IORING_OFF_SQ_RING, IORING_OFF_SQES, IoringEnterFlags, IoringOp, IoringRegisterOp,
    IoringSetupFlags, IoringSqeFlags, Timespec, io_uring_cqe, io_uring_enter, io_uring_params,
    io_uring_ptr, io_uring_register, io_uring_rsrc_update, io_uring_setup, io_uring_sqe, iovec,
};
use rustix::mm::{MapFlags, ProtFlags, mmap};
use rustix::net::{AddressFamily, SocketAddrAny, SocketType};
use rustix::pipe::SpliceFlags;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

const LEN: usize = 64;
const DEPTH: usize = 256;
const HOUR: Duration = Duration::from_secs(3600);

thread_local! {
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;
struct Counting;

// SAFETY: Forward every request unchanged. The constant TLS value never allocates.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.set(ALLOCATIONS.get() + 1);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        ALLOCATIONS.set(ALLOCATIONS.get() + 1);
        unsafe { System.realloc(ptr, layout, size) }
    }
}

/// Completions per operation, and whether the case has a raw counterpart.
const CASES: &[(&str, usize, bool)] = &[
    ("nop", 1, true),
    ("until", 1, true),
    ("poll", 1, true),
    ("read", 1, true),
    ("read_fixed", 1, true),
    ("write", 1, true),
    ("write_fixed", 1, true),
    ("readv", 1, true),
    ("writev", 1, true),
    ("send_recv", 2, true),
    ("sendv_recv", 2, true),
    ("send_multishot", 2, false),
    ("send_zc_recv", 2, false),
    ("msg", 2, false),
    ("timeout", 1, true),
    ("deadline", 1, true),
    ("link", 2, true),
    ("cancel", 1, true),
    ("splice", 1, true),
    ("advise", 1, true),
    ("command", 1, true),
    ("stat", 1, false),
    ("open", 1, false),
    ("rename", 1, false),
    ("xattr", 1, false),
    ("connect", 3, false),
    ("attach_close", 0, false),
    ("register_close", 0, false),
    ("lease", 0, false),
    ("echo", 4, false),
    ("echo_tcp", 4, false),
];

/// Reuse every buffer, so only the driver can allocate after warmup.
#[derive(Default)]
struct App {
    done: usize,
    failed: usize,
    vecs: Vec<Vec<u8>>,
    sends: Vec<Buffer>,
    fixed: Vec<BufferMut>,
    vectors: Vec<Vec<Vec<u8>>>,
    gathers: Vec<Gather>,
    messages: Vec<Message>,
    files: Vec<File>,
    by_slot: Vec<Option<File>>,
    address: Option<SocketAddrAny>,
    echo: bool,
    pool: Option<FixedPool>,
    pipe: Option<OwnedFd>,
    source: Option<OwnedFd>,
    deadline: Option<Instant>,
    request_deadline: Option<Instant>,
}

impl App {
    #[inline]
    fn check(&mut self, ok: bool) {
        self.done += 1;
        self.failed += usize::from(!ok);
    }

    fn remember(&mut self, id: Id, file: File) {
        if self.by_slot.len() <= id.index() {
            self.by_slot.resize(id.index() + 1, None);
        }
        self.by_slot[id.index()] = Some(file);
    }
}

impl Handler for App {
    fn completed(&mut self, _: &mut Submitter<'_>, _: Id, result: Result<(), OperationError>) {
        self.check(result.is_ok());
    }
    fn polled(&mut self, _: &mut Submitter<'_>, _: Id, result: Result<PollFlags, OperationError>) {
        self.check(matches!(
            result,
            Ok(PollFlags::IN) | Err(OperationError::Canceled)
        ));
    }
    fn spliced(&mut self, _: &mut Submitter<'_>, _: Id, result: Result<usize, OperationError>) {
        self.check(result == Ok(1));
    }
    fn read_into(
        &mut self,
        _: &mut Submitter<'_>,
        _: Id,
        result: Result<usize, OperationError>,
        buffer: BufferMut,
    ) {
        self.check(result == Ok(LEN));
        match buffer {
            BufferMut::Owned(mut bytes) => {
                bytes.clear();
                self.vecs.push(bytes);
            }
            fixed => self.fixed.push(fixed),
        }
    }
    fn readv(
        &mut self,
        _: &mut Submitter<'_>,
        _: Id,
        result: Result<usize, OperationError>,
        mut buffers: Vec<Vec<u8>>,
    ) {
        self.check(result == Ok(2 * LEN));
        for buffer in &mut buffers {
            buffer.clear();
        }
        self.vectors.push(buffers);
    }
    fn written(
        &mut self,
        _: &mut Submitter<'_>,
        _: Id,
        result: Result<usize, OperationError>,
        buffer: Buffer,
    ) {
        self.check(result == Ok(LEN));
        self.sends.push(buffer);
    }
    fn writtenv(
        &mut self,
        _: &mut Submitter<'_>,
        _: Id,
        result: Result<usize, OperationError>,
        gather: Gather,
    ) {
        self.check(result == Ok(2 * LEN));
        self.gathers.push(gather);
    }
    fn sent(&mut self, _: &mut Submitter<'_>, _: Id, result: Result<usize, OperationError>) {
        self.check(matches!(result, Ok(n) if n == LEN || n == 2 * LEN));
    }
    fn released(&mut self, _: &mut Submitter<'_>, _: Id, buffer: Buffer) {
        // The echoed chunk returns to its receive pool instead.
        if !matches!(buffer, Buffer::Received(_)) {
            self.sends.push(buffer);
        }
    }
    fn releasedv(&mut self, _: &mut Submitter<'_>, _: Id, gather: Gather, _: SendUsage) {
        self.gathers.push(gather);
    }
    fn received_into(
        &mut self,
        _: &mut Submitter<'_>,
        _: Id,
        result: Result<usize, OperationError>,
        mut buffer: Vec<u8>,
        _: bool,
    ) {
        self.check(matches!(result, Ok(n) if n == LEN || n == 2 * LEN));
        buffer.clear();
        self.vecs.push(buffer);
    }
    fn received(&mut self, submit: &mut Submitter<'_>, id: Id, batch: Batch<'_>) {
        for chunk in batch {
            self.check(chunk.as_ref().len() == LEN);
            if self.echo {
                let file = self.by_slot[id.index()].unwrap();
                submit
                    .send(file, Buffer::Received(chunk), 0, SendMode::Copy)
                    .unwrap();
            }
        }
    }
    fn ended(&mut self, _: &mut Submitter<'_>, _: Id, _: Result<ReceiveEnd, OperationError>) {
        // The receives in these cases outlive the measurement.
        self.failed += 1;
    }
    fn sent_msg(
        &mut self,
        _: &mut Submitter<'_>,
        _: Id,
        result: Result<usize, OperationError>,
        message: Message,
    ) {
        self.check(result == Ok(LEN));
        self.messages.push(message);
    }
    fn received_msg(
        &mut self,
        _: &mut Submitter<'_>,
        _: Id,
        result: Result<usize, OperationError>,
        mut message: Message,
        _: rustix::net::ReturnFlags,
    ) {
        self.check(result == Ok(LEN));
        message.buffer.clear();
        self.vecs.push(message.buffer);
    }
    fn stat(&mut self, _: &mut Submitter<'_>, _: Id, result: Result<&Statx, OperationError>) {
        self.check(result.is_ok_and(|s| s.stx_mode != 0));
    }
    fn xattr(
        &mut self,
        _: &mut Submitter<'_>,
        _: Id,
        result: Result<usize, OperationError>,
        output: BufferMut,
    ) {
        self.check(result == Ok(LEN));
        if let BufferMut::Owned(mut bytes) = output {
            bytes.clear();
            self.vecs.push(bytes);
        }
    }
    fn command_completed(
        &mut self,
        _: &mut Submitter<'_>,
        _: Id,
        result: CommandResult,
        _: CommandResources,
    ) {
        self.check(result.result == 0);
    }
    fn opened(
        &mut self,
        submit: &mut Submitter<'_>,
        _: Id,
        result: Result<OwnedFd, OperationError>,
    ) {
        self.check(result.is_ok());
        if let (Ok(fd), Some(address)) = (result, &self.address) {
            let file = submit.attach(fd);
            let id = submit.connect(file, address.clone()).unwrap();
            self.remember(id, file);
        }
    }
    fn connected(
        &mut self,
        submit: &mut Submitter<'_>,
        id: Id,
        result: Result<(), OperationError>,
    ) {
        self.check(result.is_ok());
        submit
            .close(self.by_slot[id.index()].take().unwrap())
            .unwrap();
    }
    fn accepted(
        &mut self,
        _: &mut Submitter<'_>,
        _: Id,
        result: Result<OwnedFd, OperationError>,
        _: bool,
    ) {
        self.check(result.is_ok());
    }
}

fn device(path: &str) -> OwnedFd {
    std::fs::File::options()
        .read(path == "/dev/zero")
        .write(path == "/dev/null")
        .open(path)
        .unwrap()
        .into()
}

fn tcp_pair() -> (OwnedFd, OwnedFd) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    client.set_nodelay(true).unwrap();
    (client.into(), listener.accept().unwrap().0.into())
}

fn tagged_memfd() -> OwnedFd {
    let fd = memfd_create(c"overhead", MemfdFlags::CLOEXEC).unwrap();
    rustix::fs::fsetxattr(&fd, c"user.x", &[1; LEN], XattrFlags::CREATE).unwrap();
    fd
}

fn gather() -> Gather {
    let mut gather = Gather::with_capacity(2);
    gather.push(Buffer::Owned(vec![1; LEN]));
    gather.push(Buffer::Owned(vec![2; LEN]));
    gather
}

/// Stage one batch. Resolved once, so a round pays for one indirect call.
type Stage = fn(&mut Ring, &mut App, usize);

struct Driver {
    ring: Ring,
    app: App,
    stage: Stage,
    completions: usize,
    // A multishot receive stays active between rounds.
    armed: bool,
    directory: Option<PathBuf>,
}

impl Drop for Driver {
    fn drop(&mut self) {
        if let Some(directory) = &self.directory {
            let _ = std::fs::remove_dir_all(directory);
        }
    }
}

impl Driver {
    fn new(case: &str, batch: usize, completions: usize) -> Self {
        let mut ring = Ring::builder()
            .entries(entries(batch))
            .registered_files(16)
            .build()
            .unwrap();
        let mut app = App::default();
        let mut armed = false;
        let mut directory = None;
        let capacity = if case == "sendv_recv" { 2 * LEN } else { LEN };
        for _ in 0..batch {
            app.vecs.push(Vec::with_capacity(capacity));
            app.sends.push(Buffer::Owned(vec![1; LEN]));
            app.gathers.push(gather());
            app.vectors
                .push(vec![Vec::with_capacity(LEN), Vec::with_capacity(LEN)]);
            app.messages.push(Message {
                buffer: vec![1; LEN],
                ..Message::default()
            });
        }
        let stage: Stage = match case {
            "nop" => stage_nops,
            "until" => {
                app.deadline = Some(Instant::now() + HOUR);
                stage_nops
            }
            "poll" => {
                let fd = eventfd(1, EventfdFlags::CLOEXEC).unwrap();
                app.files.push(ring.attach(fd));
                |ring, app, batch| {
                    for _ in 0..batch {
                        ring.poll_fd(app.files[0], PollFlags::IN).unwrap();
                    }
                }
            }
            "cancel" => {
                let fd = eventfd(0, EventfdFlags::CLOEXEC).unwrap();
                app.files.push(ring.attach(fd));
                |ring, app, batch| {
                    for _ in 0..batch {
                        let id = ring.poll_fd(app.files[0], PollFlags::IN).unwrap();
                        ring.cancel(id).unwrap();
                    }
                }
            }
            "read" => {
                app.files.push(ring.attach(device("/dev/zero")));
                |ring, app, batch| {
                    for _ in 0..batch {
                        let buffer = app.vecs.pop().unwrap();
                        ring.read_append(app.files[0], buffer).unwrap();
                    }
                }
            }
            "timeout" => {
                app.files.push(ring.attach(device("/dev/zero")));
                |ring, app, batch| {
                    for _ in 0..batch {
                        let read = op::read_append(app.files[0], app.vecs.pop().unwrap());
                        ring.submit(read.timeout(HOUR)).unwrap();
                    }
                }
            }
            "deadline" => {
                app.files.push(ring.attach(device("/dev/zero")));
                // Keep `wait` as the driver call. Only the request has a limit.
                app.request_deadline = Some(Instant::now() + HOUR);
                |ring, app, batch| {
                    let deadline = app.request_deadline.unwrap();
                    for _ in 0..batch {
                        let read = op::read_append(app.files[0], app.vecs.pop().unwrap());
                        ring.submit(read.deadline(deadline)).unwrap();
                    }
                }
            }
            "write" => {
                app.files.push(ring.attach(device("/dev/null")));
                stage_writes
            }
            "readv" => {
                app.files.push(ring.attach(device("/dev/zero")));
                |ring, app, batch| {
                    for _ in 0..batch {
                        let buffers = app.vectors.pop().unwrap();
                        ring.readv(app.files[0], buffers, None).unwrap();
                    }
                }
            }
            "writev" => {
                app.files.push(ring.attach(device("/dev/null")));
                |ring, app, batch| {
                    for _ in 0..batch {
                        let gather = app.gathers.pop().unwrap();
                        ring.writev(app.files[0], gather, None).unwrap();
                    }
                }
            }
            "read_fixed" => {
                let pool = ring.fixed_pool(1, (LEN * (DEPTH + 1)) as u32).unwrap();
                for _ in 0..batch {
                    app.fixed.push(pool.acquire(LEN).unwrap());
                }
                app.pool = Some(pool);
                app.files
                    .push(ring.register(device("/dev/zero").as_fd()).unwrap());
                |ring, app, batch| {
                    for _ in 0..batch {
                        // Exchange each filled lease for an empty one.
                        let mut buffer = app.fixed.pop().unwrap();
                        if buffer.spare_capacity_mut().is_empty() {
                            drop(buffer);
                            buffer = app.pool.as_ref().unwrap().acquire(LEN).unwrap();
                        }
                        ring.read_append_buffer(app.files[0], buffer).unwrap();
                    }
                }
            }
            "write_fixed" => {
                let pool = ring.fixed_pool(1, (LEN * (DEPTH + 1)) as u32).unwrap();
                app.sends.clear();
                for _ in 0..batch {
                    let mut buffer = pool.acquire(LEN).unwrap();
                    for byte in buffer.spare_capacity_mut() {
                        byte.write(1);
                    }
                    // SAFETY: The loop initialized the whole lease.
                    unsafe { buffer.advance_mut(LEN) };
                    app.sends.push(buffer.freeze());
                }
                app.files
                    .push(ring.register(device("/dev/null").as_fd()).unwrap());
                stage_writes
            }
            "lease" => {
                app.pool = Some(ring.fixed_pool(1, (LEN * DEPTH) as u32).unwrap());
                |_, app, batch| {
                    for _ in 0..batch {
                        let lease = app.pool.as_ref().unwrap().acquire(LEN).unwrap();
                        drop(std::hint::black_box(lease.freeze()));
                    }
                }
            }
            "send_recv" => {
                unix_pair(&mut ring, &mut app);
                |ring, app, batch| stage_exchange(ring, app, batch, SendMode::Copy)
            }
            "send_zc_recv" => {
                let (a, b) = tcp_pair();
                app.files.extend([ring.attach(a), ring.attach(b)]);
                |ring, app, batch| stage_exchange(ring, app, batch, SendMode::ZeroCopy)
            }
            "sendv_recv" => {
                unix_pair(&mut ring, &mut app);
                |ring, app, batch| {
                    for _ in 0..batch {
                        let gather = app.gathers.pop().unwrap();
                        ring.sendv(app.files[0], gather, SendMode::Copy).unwrap();
                        let buffer = app.vecs.pop().unwrap();
                        ring.recv_append(app.files[1], buffer).unwrap();
                    }
                }
            }
            "msg" => {
                unix_pair(&mut ring, &mut app);
                |ring, app, batch| {
                    for _ in 0..batch {
                        let message = app.messages.pop().unwrap();
                        ring.sendmsg(app.files[0], message).unwrap();
                        let buffer = app.vecs.pop().unwrap();
                        ring.recvmsg(app.files[1], buffer, 0).unwrap();
                    }
                }
            }
            "send_multishot" => {
                unix_pair(&mut ring, &mut app);
                let group = ring.provide(1024, LEN as u32, ReceiveMode::Whole).unwrap();
                ring.recv_multishot(app.files[1], group).unwrap();
                armed = true;
                |ring, app, batch| {
                    for _ in 0..batch {
                        let buffer = app.sends.pop().unwrap();
                        ring.send(app.files[0], buffer, 0, SendMode::Copy).unwrap();
                    }
                }
            }
            "echo" | "echo_tcp" => {
                let group = ring.provide(1024, LEN as u32, ReceiveMode::Whole).unwrap();
                for _ in 0..batch {
                    let (client, server) = if case == "echo" {
                        let (a, b) = UnixStream::pair().unwrap();
                        (a.into(), b.into())
                    } else {
                        tcp_pair()
                    };
                    app.files.push(ring.attach(client));
                    let server = ring.attach(server);
                    let id = ring.recv_multishot(server, group).unwrap();
                    app.remember(id, server);
                    // More connections than fit in one batch of submissions.
                    ring.poll(&mut app).unwrap();
                }
                app.echo = true;
                armed = true;
                |ring, app, batch| {
                    for i in 0..batch {
                        let buffer = app.sends.pop().unwrap();
                        ring.send(app.files[i], buffer, 0, SendMode::Copy).unwrap();
                        let buffer = app.vecs.pop().unwrap();
                        ring.recv_append(app.files[i], buffer).unwrap();
                    }
                }
            }
            "link" => |ring, _, batch| {
                for _ in 0..batch {
                    ring.submit(op::nop().link(op::nop())).unwrap();
                }
            },
            "splice" => {
                let (reader, writer) = rustix::pipe::pipe().unwrap();
                app.files.push(ring.attach(reader));
                app.files.push(ring.attach(device("/dev/null")));
                app.pipe = Some(writer);
                |ring, app, batch| {
                    let bytes = &[1; DEPTH][..batch];
                    rustix::io::write(app.pipe.as_ref().unwrap(), bytes).unwrap();
                    let (from, to) = (app.files[0], app.files[1]);
                    for _ in 0..batch {
                        ring.splice(from, None, to, None, 1, SpliceFlags::empty())
                            .unwrap();
                    }
                }
            }
            "advise" => {
                app.files.push(ring.attach(tagged_memfd()));
                |ring, app, batch| {
                    for _ in 0..batch {
                        ring.fadvise(app.files[0], 0, 0, Advice::Normal).unwrap();
                    }
                }
            }
            "xattr" => {
                app.files.push(ring.attach(tagged_memfd()));
                |ring, app, batch| {
                    for _ in 0..batch {
                        let output = app.vecs.pop().unwrap();
                        ring.fgetxattr(app.files[0], c"user.x", output).unwrap();
                    }
                }
            }
            "command" => {
                let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
                app.files.push(ring.attach(socket.into()));
                |ring, app, batch| {
                    for _ in 0..batch {
                        // SOCKET_URING_OP_SIOCINQ only returns a count.
                        let command = Command::new(CommandData {
                            opcode: 0,
                            bytes: [0; 80],
                        });
                        // SAFETY: The query embeds no addresses.
                        assert!(unsafe { ring.uring_cmd(app.files[0], command) }.is_ok());
                    }
                }
            }
            "stat" => {
                app.files.push(ring.attach(device("/dev/null")));
                |ring, app, batch| {
                    for _ in 0..batch {
                        ring.fstat(app.files[0]).unwrap();
                    }
                }
            }
            "open" => |ring, _, batch| {
                for _ in 0..batch {
                    ring.open(c"/dev/null", OFlags::RDONLY, FileMode::empty())
                        .unwrap();
                }
            },
            "rename" => {
                let path = std::env::temp_dir().join(format!("overhead-{}", std::process::id()));
                std::fs::create_dir(&path).unwrap();
                for name in ["a", "b"] {
                    std::fs::write(path.join(name), name).unwrap();
                }
                let fd = std::fs::File::open(&path).unwrap();
                app.files.push(ring.attach(fd.into()));
                directory = Some(path);
                |ring, app, batch| {
                    let dir = Directory::File(app.files[0]);
                    for _ in 0..batch {
                        ring.rename_at(dir, c"a", dir, c"b", RenameFlags::EXCHANGE)
                            .unwrap();
                    }
                }
            }
            "connect" => {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                app.address = Some(listener.local_addr().unwrap().into());
                app.files.push(ring.attach(listener.into()));
                |ring, app, batch| {
                    for _ in 0..batch {
                        ring.accept(app.files[0]).unwrap();
                        ring.socket(AddressFamily::INET, SocketType::STREAM, None)
                            .unwrap();
                    }
                }
            }
            "attach_close" => {
                app.source = Some(device("/dev/null"));
                |ring, app, batch| {
                    for _ in 0..batch {
                        let fd = rustix::io::dup(app.source.as_ref().unwrap()).unwrap();
                        let file = ring.attach(fd);
                        ring.close(file).unwrap();
                    }
                }
            }
            "register_close" => {
                app.source = Some(device("/dev/null"));
                |ring, app, batch| {
                    for _ in 0..batch {
                        let fd = app.source.as_ref().unwrap().as_fd();
                        let file = ring.register(fd).unwrap();
                        ring.close(file).unwrap();
                    }
                }
            }
            _ => panic!("unknown case {case}"),
        };
        Self {
            ring,
            app,
            stage,
            completions,
            armed,
            directory,
        }
    }

    fn round(&mut self, batch: usize) {
        let Self { ring, app, .. } = self;
        let target = app.done + batch * self.completions;
        (self.stage)(ring, app, batch);
        while app.done < target || !(self.armed || ring.is_idle()) {
            match app.deadline {
                None => ring.wait(app).unwrap(),
                Some(deadline) => ring.wait_until(deadline, app).unwrap(),
            };
        }
        assert_eq!(app.done, target);
    }
}

fn stage_nops(ring: &mut Ring, _: &mut App, batch: usize) {
    for _ in 0..batch {
        ring.nop().unwrap();
    }
}

fn stage_writes(ring: &mut Ring, app: &mut App, batch: usize) {
    for _ in 0..batch {
        let buffer = app.sends.pop().unwrap();
        ring.write(app.files[0], buffer).unwrap();
    }
}

fn stage_exchange(ring: &mut Ring, app: &mut App, batch: usize, mode: SendMode) {
    for _ in 0..batch {
        let buffer = app.sends.pop().unwrap();
        ring.send(app.files[0], buffer, 0, mode).unwrap();
        let buffer = app.vecs.pop().unwrap();
        ring.recv_append(app.files[1], buffer).unwrap();
    }
}

fn unix_pair(ring: &mut Ring, app: &mut App) {
    let (a, b) = UnixStream::pair().unwrap();
    app.files
        .extend([ring.attach(a.into()), ring.attach(b.into())]);
}

/// Room for two entries per operation. Both modes use the same depth.
fn entries(batch: usize) -> u32 {
    (2 * batch).max(DEPTH) as u32
}

/// The least a program can do with the same kernel interface. It has one
/// kind of request in flight, no identities, no ownership and no callbacks.
struct Raw {
    fd: OwnedFd,
    enter: i32,
    sq_tail: *mut AtomicU32,
    sqes: *mut [io_uring_sqe; 2],
    cq_head: *mut AtomicU32,
    cq_tail: *mut AtomicU32,
    cqes: *mut [u64; 4],
    cq_mask: u32,
    sq_mask: u32,
    tail: u32,
    head: u32,
    prepared: Vec<io_uring_sqe>,
    expected: i32,
    completions: usize,
    failed: usize,
    pipe: Option<OwnedFd>,
    _keep: Vec<OwnedFd>,
    _bytes: Vec<u8>,
    _iov: Vec<iovec>,
    _message: Vec<libc::msghdr>,
    _time: Box<Timespec>,
}

impl Raw {
    fn new(case: &str, batch: usize) -> Self {
        let mut p = io_uring_params::default();
        p.flags = IoringSetupFlags::SINGLE_ISSUER
            | IoringSetupFlags::NO_SQARRAY
            | IoringSetupFlags::SQE128
            | IoringSetupFlags::CQE32
            | IoringSetupFlags::DEFER_TASKRUN
            | IoringSetupFlags::TASKRUN_FLAG;
        // SAFETY: Setup reads no user pointers. The mappings use the sizes
        // Linux reported and stay mapped until exit.
        let (fd, ring, sqes) = unsafe {
            let fd = io_uring_setup(entries(batch), &mut p).unwrap();
            let map = |len, offset| {
                let access = ProtFlags::READ | ProtFlags::WRITE;
                mmap(
                    std::ptr::null_mut(),
                    len,
                    access,
                    MapFlags::SHARED,
                    &fd,
                    offset,
                )
                .unwrap()
                .cast::<u8>()
            };
            let ring = map(
                p.cq_off.cqes as usize + p.cq_entries as usize * 32,
                IORING_OFF_SQ_RING,
            );
            let sqes = map(p.sq_entries as usize * 128, IORING_OFF_SQES);
            (fd, ring, sqes)
        };
        let mut index = io_uring_rsrc_update::default();
        index.offset = u32::MAX;
        index.data = io_uring_ptr::new(std::ptr::without_provenance_mut(fd.as_raw_fd() as usize));
        // SAFETY: Linux writes the assigned index back into this record.
        unsafe {
            let arg = std::ptr::from_mut(&mut index).cast_const().cast();
            io_uring_register(&fd, IoringRegisterOp::RegisterRingFds, arg, 1).unwrap();
        }
        let mut keep = Vec::new();
        let mut bytes = vec![1_u8; 2 * LEN * batch];
        let mut iov = Vec::with_capacity(2 * batch);
        let mut message = Vec::with_capacity(batch);
        let mut pipe = None;
        let time = Box::new(Timespec {
            tv_sec: 3600,
            tv_nsec: 0,
        });
        let mut expected = 0;
        match case {
            "poll" => keep.push(eventfd(1, EventfdFlags::CLOEXEC).unwrap()),
            "cancel" => keep.push(eventfd(0, EventfdFlags::CLOEXEC).unwrap()),
            "read" | "readv" | "read_fixed" | "timeout" | "deadline" => {
                keep.push(device("/dev/zero"));
            }
            "write" | "writev" | "write_fixed" => keep.push(device("/dev/null")),
            "send_recv" | "sendv_recv" => {
                let (a, b) = UnixStream::pair().unwrap();
                keep.extend([a.into(), b.into()]);
            }
            "splice" => {
                let (reader, writer) = rustix::pipe::pipe().unwrap();
                keep.extend([reader, device("/dev/null")]);
                pipe = Some(writer);
            }
            "advise" => keep.push(tagged_memfd()),
            "command" => keep.push(UdpSocket::bind("127.0.0.1:0").unwrap().into()),
            _ => {}
        }
        if case.ends_with("fixed") {
            let table = iovec {
                iov_base: bytes.as_mut_ptr().cast(),
                iov_len: bytes.len(),
            };
            let file = keep[0].as_raw_fd();
            // SAFETY: Linux copies both records. `bytes` never moves or shrinks.
            unsafe {
                let arg = std::ptr::from_ref(&table).cast();
                io_uring_register(&fd, IoringRegisterOp::RegisterBuffers, arg, 1).unwrap();
                let arg = std::ptr::from_ref(&file).cast();
                io_uring_register(&fd, IoringRegisterOp::RegisterFiles, arg, 1).unwrap();
            }
        }
        let mut prepared = Vec::new();
        for i in 0..batch {
            let at = bytes[2 * LEN * i..].as_mut_ptr();
            let first = keep.first().map_or(-1, |fd| fd.as_raw_fd());
            let mut sqe = io_uring_sqe {
                fd: first,
                user_data: 1.into(),
                ..Default::default()
            };
            let mut other = sqe;
            sqe.addr_or_splice_off_in.addr = io_uring_ptr::new(at.cast());
            sqe.len.len = LEN as u32;
            let vectors = |iov: &mut Vec<iovec>| {
                for part in 0..2 {
                    iov.push(iovec {
                        iov_base: at.wrapping_add(part * LEN).cast(),
                        iov_len: LEN,
                    });
                }
                // Capacity was reserved for every pair, so this stays valid.
                iov[2 * i..].as_mut_ptr()
            };
            match case {
                "nop" | "until" | "link" => {
                    sqe = io_uring_sqe {
                        opcode: IoringOp::Nop,
                        fd: -1,
                        user_data: 1.into(),
                        ..Default::default()
                    };
                    if case == "link" {
                        other = sqe;
                        sqe.flags = IoringSqeFlags::IO_LINK;
                    }
                }
                "poll" | "cancel" => {
                    sqe = other;
                    sqe.opcode = IoringOp::PollAdd;
                    sqe.op_flags.poll_events = PollFlags::IN.bits();
                    expected = i32::from(PollFlags::IN.bits());
                    if case == "cancel" {
                        sqe.user_data = (i as u64 + 1).into();
                        other = io_uring_sqe {
                            opcode: IoringOp::AsyncCancel,
                            flags: IoringSqeFlags::CQE_SKIP_SUCCESS,
                            fd: -1,
                            ..Default::default()
                        };
                        other.addr_or_splice_off_in.user_data = (i as u64 + 1).into();
                        expected = -rustix::io::Errno::CANCELED.raw_os_error();
                    }
                }
                "read" | "timeout" | "deadline" => {
                    sqe.opcode = IoringOp::Read;
                    sqe.off_or_addr2.off = u64::MAX;
                    expected = LEN as i32;
                    if case != "read" {
                        sqe.flags = IoringSqeFlags::IO_LINK;
                        other = io_uring_sqe {
                            opcode: IoringOp::LinkTimeout,
                            flags: IoringSqeFlags::CQE_SKIP_SUCCESS,
                            fd: -1,
                            ..Default::default()
                        };
                        let addr = std::ptr::from_ref(&*time).cast_mut().cast();
                        other.addr_or_splice_off_in.addr = io_uring_ptr::new(addr);
                        other.len.len = 1;
                    }
                }
                "write" => {
                    sqe.opcode = IoringOp::Write;
                    sqe.off_or_addr2.off = u64::MAX;
                    expected = LEN as i32;
                }
                "read_fixed" | "write_fixed" => {
                    sqe.opcode = if case == "read_fixed" {
                        IoringOp::ReadFixed
                    } else {
                        IoringOp::WriteFixed
                    };
                    sqe.flags = IoringSqeFlags::FIXED_FILE;
                    sqe.fd = 0;
                    sqe.off_or_addr2.off = u64::MAX;
                    expected = LEN as i32;
                }
                "readv" | "writev" => {
                    sqe.opcode = if case == "readv" {
                        IoringOp::Readv
                    } else {
                        IoringOp::Writev
                    };
                    let addr = vectors(&mut iov);
                    sqe.addr_or_splice_off_in.addr = io_uring_ptr::new(addr.cast());
                    sqe.len.len = 2;
                    sqe.off_or_addr2.off = u64::MAX;
                    expected = 2 * LEN as i32;
                }
                "send_recv" | "sendv_recv" => {
                    other = sqe;
                    other.opcode = IoringOp::Recv;
                    other.fd = keep[1].as_raw_fd();
                    sqe.opcode = IoringOp::Send;
                    sqe.op_flags.send_flags = rustix::net::SendFlags::NOSIGNAL;
                    expected = LEN as i32;
                    if case == "sendv_recv" {
                        // SAFETY: Zero is valid for this plain C record.
                        let mut header: libc::msghdr = unsafe { std::mem::zeroed() };
                        header.msg_iov = vectors(&mut iov).cast();
                        header.msg_iovlen = 2;
                        message.push(header);
                        let addr = message[i..].as_mut_ptr();
                        sqe.opcode = IoringOp::Sendmsg;
                        sqe.addr_or_splice_off_in.addr = io_uring_ptr::new(addr.cast());
                        sqe.len.len = 1;
                        other.len.len = 2 * LEN as u32;
                        expected = 2 * LEN as i32;
                    }
                }
                "splice" => {
                    sqe = other;
                    sqe.opcode = IoringOp::Splice;
                    sqe.fd = keep[1].as_raw_fd();
                    sqe.splice_fd_in_or_file_index_or_addr_len.splice_fd_in = first;
                    sqe.addr_or_splice_off_in.splice_off_in = u64::MAX;
                    sqe.off_or_addr2.off = u64::MAX;
                    sqe.len.len = 1;
                    expected = 1;
                }
                "advise" => {
                    sqe = other;
                    sqe.opcode = IoringOp::Fadvise;
                }
                "command" => {
                    sqe = other;
                    sqe.opcode = IoringOp::UringCmd;
                }
                _ => panic!("no raw counterpart for {case}"),
            }
            prepared.push(sqe);
            if matches!(
                case,
                "link" | "cancel" | "timeout" | "deadline" | "send_recv" | "sendv_recv"
            ) {
                prepared.push(other);
            }
        }
        let at = |offset: u32| ring.wrapping_add(offset as usize);
        Self {
            enter: index.offset as i32,
            sq_tail: at(p.sq_off.tail).cast(),
            sqes: sqes.cast(),
            cq_head: at(p.cq_off.head).cast(),
            cq_tail: at(p.cq_off.tail).cast(),
            cqes: at(p.cq_off.cqes).cast(),
            cq_mask: p.cq_entries - 1,
            sq_mask: p.sq_entries - 1,
            tail: 0,
            head: 0,
            completions: prepared
                .iter()
                .filter(|sqe| !sqe.flags.contains(IoringSqeFlags::CQE_SKIP_SUCCESS))
                .count(),
            prepared,
            expected,
            failed: 0,
            fd,
            pipe,
            _keep: keep,
            _bytes: bytes,
            _iov: iov,
            _message: message,
            _time: time,
        }
    }

    fn round(&mut self, batch: usize) {
        if let Some(pipe) = &self.pipe {
            rustix::io::write(pipe, &[1; DEPTH][..batch]).unwrap();
        }
        // SAFETY: At most two entries per operation fit the queue, and the
        // previous round drained it. Every address stays valid for the run.
        unsafe {
            for sqe in &self.prepared {
                let slot = self.sqes.add((self.tail & self.sq_mask) as usize);
                slot.cast::<io_uring_sqe>().write(*sqe);
                self.tail = self.tail.wrapping_add(1);
            }
            (*self.sq_tail).store(self.tail, Ordering::Release);
            let mut pending = self.prepared.len() as u32;
            let mut left = self.completions;
            while left != 0 {
                let ring = rustix::fd::BorrowedFd::borrow_raw(self.enter);
                let flags = IoringEnterFlags::GETEVENTS | IoringEnterFlags::REGISTERED_RING;
                pending -= io_uring_enter(ring, pending, 1, flags).unwrap();
                let tail = (*self.cq_tail).load(Ordering::Acquire);
                while self.head != tail {
                    let cqe = self.cqes.add((self.head & self.cq_mask) as usize);
                    let res = (*cqe.cast::<io_uring_cqe>()).res;
                    self.failed += usize::from(res != self.expected);
                    self.head = self.head.wrapping_add(1);
                    left -= 1;
                }
                (*self.cq_head).store(self.head, Ordering::Release);
            }
        }
        let _ = &self.fd;
    }
}

enum Run {
    Driver(Box<Driver>),
    Raw(Box<Raw>),
}

impl Run {
    fn new(case: &str, mode: &str, batch: usize) -> Self {
        assert!((1..=DEPTH).contains(&batch), "batch must be 1..={DEPTH}");
        let &(_, completions, _) = CASES.iter().find(|c| c.0 == case).expect("unknown case");
        match mode {
            "driver" => Self::Driver(Box::new(Driver::new(case, batch, completions))),
            "raw" => Self::Raw(Box::new(Raw::new(case, batch))),
            _ => panic!("mode must be driver or raw"),
        }
    }

    fn rounds(&mut self, batch: usize, rounds: usize) {
        match self {
            Self::Driver(driver) => (0..rounds).for_each(|_| driver.round(batch)),
            Self::Raw(raw) => (0..rounds).for_each(|_| raw.round(batch)),
        }
    }

    /// Completions seen so far, and how many had the wrong result.
    fn totals(&self) -> (usize, usize) {
        match self {
            Self::Driver(driver) => (driver.app.done, driver.app.failed),
            Self::Raw(raw) => (raw.head as usize, raw.failed),
        }
    }
}

/// Tell the tracer where a counted region starts or ends.
fn mark() {
    // SAFETY: A tracer intercepts the signal. Without one, the shell sees a stop.
    unsafe { libc::raise(libc::SIGSTOP) };
}

fn probe(case: &str, mode: &str, batch: usize, rounds: usize) {
    let mut run = Run::new(case, mode, batch);
    // Wrap both queues, so growth and first-touch faults are over.
    run.rounds(batch, 2 * 8 * DEPTH / batch);
    let allocations = ALLOCATIONS.get();
    mark();
    mark();
    run.rounds(batch, rounds);
    mark();
    let allocations = ALLOCATIONS.get() - allocations;
    assert_eq!(run.totals().1, 0, "{case} {mode}: unexpected results");
    println!("{allocations}");
}

/// Single-step the marked region of a fresh process.
fn count(case: &str, mode: &str, batch: usize, rounds: usize) -> (f64, f64) {
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["probe", case, mode, &batch.to_string(), &rounds.to_string()])
        .stdout(Stdio::piped());
    // SAFETY: ptrace is async-signal-safe and touches no parent state.
    unsafe {
        command.pre_exec(|| {
            libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0);
            Ok(())
        });
    }
    #[allow(clippy::zombie_processes)] // The waitpid loop below reaps the child.
    let child = command.spawn().unwrap();
    let pid = child.id() as libc::pid_t;
    let resume = |request| {
        let mut status = 0;
        // SAFETY: `pid` is our stopped tracee. Pass no signal on resumption.
        unsafe {
            assert_eq!(libc::ptrace(request, pid, 0, 0), 0);
            assert_eq!(libc::waitpid(pid, &mut status, 0), pid);
        }
        status
    };
    let mut status = 0;
    // SAFETY: Reap the initial stop at exec.
    unsafe { libc::waitpid(pid, &mut status, 0) };
    let stopped = |status, signal| libc::WIFSTOPPED(status) && libc::WSTOPSIG(status) == signal;
    assert!(stopped(resume(libc::PTRACE_CONT), libc::SIGSTOP));
    let region = || {
        let mut steps = 0_u64;
        loop {
            let status = resume(libc::PTRACE_SINGLESTEP);
            if stopped(status, libc::SIGSTOP) {
                return steps;
            }
            assert!(stopped(status, libc::SIGTRAP), "{case} {mode} died");
            steps += 1;
        }
    };
    let empty = region();
    let steps = region() - empty;
    let status = resume(libc::PTRACE_CONT);
    assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);
    let output = std::io::read_to_string(child.stdout.unwrap()).unwrap();
    let allocations: f64 = output.trim().parse().unwrap();
    let operations = (batch * rounds) as f64;
    (steps as f64 / operations, allocations / operations)
}

mod support;

fn main() {
    let args = support::args(&["time", "nop", "driver", "32", "10000"]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["probe", case, mode, batch, rounds] => {
            probe(case, mode, batch.parse().unwrap(), rounds.parse().unwrap());
        }
        ["time", case, mode, batch, rounds] => {
            let (batch, rounds) = (batch.parse().unwrap(), rounds.parse().unwrap());
            let mut run = Run::new(case, mode, batch);
            run.rounds(batch, rounds / 8 + 1);
            let before = run.totals().0;
            let start = Instant::now();
            run.rounds(batch, rounds);
            let elapsed = start.elapsed().as_nanos() as f64 / (batch * rounds) as f64;
            let (after, failed) = run.totals();
            println!(
                "{case},{mode},{batch},{},{failed},{elapsed:.2}",
                after - before
            );
            if failed != 0 {
                std::process::exit(1);
            }
        }
        ["count", ref only @ ..] => {
            println!("case,op,turn,raw_op,raw_turn,allocations/op");
            for &(case, _, raw) in CASES {
                if !only.is_empty() && !only.contains(&case) {
                    continue;
                }
                // Two batch sizes separate the marginal and the fixed cost.
                let split = |mode| {
                    let ((one, _), (many, allocations)) =
                        (count(case, mode, 1, 8), count(case, mode, 32, 4));
                    let marginal = (32.0 * many - one) / 31.0;
                    (marginal, one - marginal, allocations)
                };
                let (op, turn, allocations) = split("driver");
                print!("{case},{op:.1},{turn:.1},");
                if raw {
                    let (op, turn, _) = split("raw");
                    print!("{op:.1},{turn:.1},");
                } else {
                    print!(",,");
                }
                println!("{allocations:.2}");
            }
        }
        _ => {
            eprintln!("usage: overhead count [CASE...] | time CASE driver|raw BATCH ROUNDS");
            std::process::exit(2);
        }
    }
}
