// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Compare descriptor tracking across revisions with the same release binary
//! source. Run `files CASE WIDTH ROUNDS` on one pinned CPU. Each round
//! performs WIDTH requests. Cases: nop, hot, spread, fixed, splice, churn,
//! close, close2. `hot` shares one ready eventfd, `spread` uses one per request,
//! and `fixed` registers the shared eventfd. `splice` moves one byte per
//! request from a prefilled pipe to /dev/null. `churn` creates Unix socket
//! pairs and attaches and closes one end. `close` cancels one pending poll
//! per file, including deferred cancels when WIDTH exceeds the SQ size.
//! `close2` uses two polls per file. WIDTH still counts requests, not files.
//!
//! Output is CSV: case,width,rounds,stage_cpu_ns/op,total_cpu_ns/op,
//! elapsed_ns/op,file_heap_bytes/file,operation_heap_bytes/op.
//! Stage includes the submission loop or the close loop. Total includes
//! draining callbacks. Churn reports only total time. CPU is issuer thread
//! time, not worker CPU. Heap figures are live requested bytes at first
//! fill, including spare table capacity but excluding kernel memory and
//! caller-owned arrays. Use powers of two to compare table growth fairly.

use kimojio_uring::OperationError;
use kimojio_uring::{Handler, Id, Ring, Submitter};
use rustix::event::{EventfdFlags, PollFlags, eventfd};
use rustix::pipe::{SpliceFlags, pipe};
use rustix::time::{ClockId, clock_gettime};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

thread_local! {
    static LIVE: Cell<usize> = const { Cell::new(0) };
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;
struct Counting;

// SAFETY: Forward layouts unchanged. This single-threaded example tracks
// only successful allocations. The constant TLS initializer cannot allocate.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            LIVE.set(LIVE.get().wrapping_add(layout.size()));
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.set(LIVE.get().wrapping_sub(layout.size()));
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let ptr = unsafe { System.realloc(ptr, layout, size) };
        if !ptr.is_null() {
            LIVE.set(LIVE.get().wrapping_sub(layout.size()).wrapping_add(size));
        }
        ptr
    }
}

fn cpu() -> Duration {
    let t = clock_gettime(ClockId::ThreadCPUTime);
    Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
}

#[derive(Clone, Copy, PartialEq)]
enum Case {
    Nop,
    Hot,
    Spread,
    Fixed,
    Splice,
    Churn,
    Close,
    Close2,
}

struct Completions {
    case: Case,
    count: usize,
}

impl Handler for Completions {
    fn completed(&mut self, _: &mut Submitter<'_>, _: Id, result: Result<(), OperationError>) {
        result.unwrap();
        self.count += 1;
    }

    fn polled(&mut self, _: &mut Submitter<'_>, _: Id, result: Result<PollFlags, OperationError>) {
        if matches!(self.case, Case::Close | Case::Close2) {
            assert_eq!(result, Err(OperationError::Canceled));
        } else {
            assert!(result.unwrap().contains(PollFlags::IN));
        }
        self.count += 1;
    }

    fn spliced(&mut self, _: &mut Submitter<'_>, _: Id, result: Result<usize, OperationError>) {
        assert_eq!(result, Ok(1));
        self.count += 1;
    }
}

mod support;

fn main() {
    let mut args = support::args(&["hot", "32", "1000"]).into_iter();
    let name = args.next().expect("files CASE WIDTH ROUNDS");
    let case = match name.as_str() {
        "nop" => Case::Nop,
        "hot" => Case::Hot,
        "spread" => Case::Spread,
        "fixed" => Case::Fixed,
        "splice" => Case::Splice,
        "churn" => Case::Churn,
        "close" => Case::Close,
        "close2" => Case::Close2,
        _ => panic!("unknown case {name}"),
    };
    let width: usize = args.next().unwrap().parse().unwrap();
    let rounds: usize = args.next().unwrap().parse().unwrap();
    assert!(width > 0 && rounds > 0 && args.next().is_none());
    let closing = matches!(case, Case::Close | Case::Close2);
    let per_file = if case == Case::Close2 { 2 } else { 1 };
    assert!(width.is_multiple_of(per_file));
    let depth = if closing { width.min(256) } else { width };
    let mut ring = Ring::new(depth.try_into().unwrap()).unwrap();
    let mut events = Completions { case, count: 0 };
    let mut files = Vec::with_capacity(width.max(2));
    let mut source = None;
    let mut file_bytes = 0;
    let mut op_bytes = 0;
    let mut stage = Duration::ZERO;
    let mut total = Duration::ZERO;
    let mut elapsed = Duration::ZERO;
    let data = vec![1_u8; width];
    for round in 0..=rounds {
        if round == 0 || closing {
            let before = LIVE.get();
            match case {
                Case::Hot | Case::Fixed => {
                    let fd = eventfd(1, EventfdFlags::CLOEXEC).unwrap();
                    files.push(if case == Case::Fixed {
                        ring.register(fd.as_fd()).unwrap()
                    } else {
                        ring.attach(fd)
                    });
                }
                Case::Spread | Case::Close | Case::Close2 => {
                    for _ in 0..width / per_file {
                        let fd = eventfd(u32::from(case == Case::Spread), EventfdFlags::CLOEXEC)
                            .unwrap();
                        files.push(ring.attach(fd));
                    }
                }
                Case::Splice => {
                    let (reader, writer) = pipe().unwrap();
                    assert!(width <= rustix::pipe::fcntl_getpipe_size(&writer).unwrap());
                    files.push(ring.attach(reader));
                    files.push(ring.attach(std::fs::File::create("/dev/null").unwrap().into()));
                    source = Some(writer);
                }
                Case::Churn | Case::Nop => {}
            }
            if round == 0 && !files.is_empty() {
                file_bytes = (LIVE.get() - before) / files.len();
            }
        }
        if let Some(writer) = &source {
            assert_eq!(rustix::io::write(writer, &data).unwrap(), width);
        }
        events.count = 0;
        let before = LIVE.get();
        if closing {
            for _ in 0..per_file {
                for chunk in files.chunks(depth) {
                    for &file in chunk {
                        ring.poll_fd(file, PollFlags::IN).unwrap();
                    }
                    ring.poll(&mut events).unwrap();
                }
            }
            assert_eq!(events.count, 0);
            if round == 0 {
                op_bytes = (LIVE.get() - before) / width;
            }
        }
        let start = Instant::now();
        let begin = cpu();
        match case {
            Case::Nop => {
                for _ in 0..width {
                    ring.nop().unwrap();
                }
            }
            Case::Hot | Case::Fixed => {
                for _ in 0..width {
                    ring.poll_fd(files[0], PollFlags::IN).unwrap();
                }
            }
            Case::Spread => {
                for &file in &files {
                    ring.poll_fd(file, PollFlags::IN).unwrap();
                }
            }
            Case::Splice => {
                for _ in 0..width {
                    ring.splice(files[0], None, files[1], None, 1, SpliceFlags::empty())
                        .unwrap();
                }
            }
            Case::Churn => {
                for _ in 0..width {
                    let (fd, _peer) = UnixStream::pair().unwrap();
                    let file = ring.attach(fd.into());
                    ring.close(file).unwrap();
                }
            }
            Case::Close | Case::Close2 => {
                for file in files.drain(..) {
                    ring.close(file).unwrap();
                }
            }
        }
        let staged = cpu();
        if round == 0 && !closing && case != Case::Churn {
            op_bytes = (LIVE.get() - before) / width;
        }
        let deadline = start + Duration::from_secs(30);
        while !ring.is_idle() {
            assert!(Instant::now() < deadline);
            ring.wait_until(deadline, &mut events).unwrap();
        }
        let end = cpu();
        let wall = start.elapsed();
        assert_eq!(events.count, if case == Case::Churn { 0 } else { width });
        if round != 0 {
            if case != Case::Churn {
                stage += staged - begin;
            }
            total += end - begin;
            elapsed += wall;
        }
    }
    let per_op = |d: Duration| d.as_nanos() as f64 / (width * rounds) as f64;
    println!(
        "{name},{width},{rounds},{:.2},{:.2},{:.2},{file_bytes},{op_bytes}",
        per_op(stage),
        per_op(total),
        per_op(elapsed)
    );
}
