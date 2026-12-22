// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Compare identical TCP records as one buffer or three separate allocations.
//! `gather listen IP:PORT` accepts one `gather send IP:PORT MODE SIZE COUNT`.
//! Use `local` instead of IP:PORT to start a receiver thread. SIZE includes
//! both ends of the record. `fresh` rebuilds a copy-mode gather for every send.
//! Elapsed time excludes setup and includes validation and the final ACK.
//! Sender CPU and allocation calls include draining the last releases. The peak
//! counts full records held from submission until release, even for short sends.
//! Set `GATHER_WINDOW` to 1..=32 to vary the number of records awaiting release.
//! The default budgets 4 MiB of payload, not the actual pinned pages. Linux
//! can charge more than the payload size against `RLIMIT_MEMLOCK`.

use kimojio_uring::OperationError;
use kimojio_uring::{Buffer, Gather, Handler, Id, Ring, SendMode, SendUsage, Submitter};
use rustix::time::{ClockId, clock_gettime};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::rc::Rc;
use std::time::{Duration, Instant};

const WINDOW: usize = 32;
type Result<T, E = Box<dyn std::error::Error>> = std::result::Result<T, E>;

thread_local! {
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;
struct Counting;

// SAFETY: Forward the original layouts and pointers to System. The thread-local
// counter has a constant initializer and no destructor, so it cannot allocate.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.set(ALLOCS.get() + 1);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        ALLOCS.set(ALLOCS.get() + 1);
        unsafe { System.realloc(ptr, layout, size) }
    }
}

fn cpu() -> Duration {
    let t = clock_gettime(ClockId::ThreadCPUTime);
    Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
}

fn record(size: usize) -> Vec<u8> {
    assert!((3..=64 << 20).contains(&size));
    (0..size).map(|i| (i % 251) as u8).collect()
}

fn listen(listener: TcpListener) -> io::Result<()> {
    let mut stream = listener.accept()?.0;
    let mut word = [0; 8];
    stream.read_exact(&mut word)?;
    let size = u64::from_be_bytes(word) as usize;
    stream.read_exact(&mut word)?;
    let count = u64::from_be_bytes(word);
    let expected = record(size);
    let batch = (65536 / size).max(1);
    let expected = expected.repeat(batch);
    let mut bytes = vec![0; expected.len()];
    let start = cpu();
    stream.write_all(b"R")?;
    let mut left = count;
    while left > 0 {
        let n = left.min(batch as u64);
        let len = n as usize * size;
        stream.read_exact(&mut bytes[..len])?;
        assert!(bytes[..len] == expected[..len], "bad record");
        left -= n;
    }
    assert_eq!(stream.read(&mut word)?, 0, "extra bytes");
    stream.write_all(b"K")?;
    eprintln!("receiver_cpu_s={:.6}", (cpu() - start).as_secs_f64());
    Ok(())
}

enum Slot {
    Scalar(Option<Buffer>),
    Split {
        parts: [Rc<[u8]>; 3],
        prepared: Option<Gather>,
    },
}

fn gather(parts: &[Rc<[u8]>; 3]) -> Gather {
    let mut g = Gather::with_capacity(3);
    for part in parts {
        g.push(Buffer::Shared(part.clone()));
    }
    g
}

#[derive(Default)]
struct Sender {
    slots: Vec<Slot>,
    free: VecDeque<usize>,
    owner: [usize; WINDOW],
    size: usize,
    fresh: bool,
    sent: Option<Result<usize, OperationError>>,
    copied: usize,
    zero_copy: usize,
    unknown: usize,
}

impl Sender {
    fn release(&mut self, id: Id, transfer: SendUsage) -> &mut Slot {
        match transfer {
            SendUsage::Copied => self.copied += 1,
            SendUsage::ZeroCopy => self.zero_copy += 1,
            SendUsage::Unknown => self.unknown += 1,
        }
        let i = self.owner[id.index()];
        self.free.push_back(i);
        &mut self.slots[i]
    }
}

impl Handler for Sender {
    fn sent(&mut self, _: &mut Submitter<'_>, _: Id, result: Result<usize, OperationError>) {
        self.sent = Some(result);
    }

    fn released_with_usage(
        &mut self,
        _: &mut Submitter<'_>,
        id: Id,
        buffer: Buffer,
        transfer: SendUsage,
    ) {
        *self.release(id, transfer) = Slot::Scalar(Some(buffer));
    }

    fn releasedv(&mut self, _: &mut Submitter<'_>, id: Id, g: Gather, transfer: SendUsage) {
        // A suffix submitted after a short send isn't a complete next record.
        let reuse = !self.fresh && g.remaining() == self.size;
        let Slot::Split { prepared, .. } = self.release(id, transfer) else {
            unreachable!()
        };
        *prepared = reuse.then_some(g);
    }
}

fn send(mut stream: TcpStream, name: &str, size: usize, count: u64) -> Result<()> {
    let mode = match name {
        "scalar" | "gather" | "fresh" => SendMode::Copy,
        "scalar-zc" | "gather-zc" => SendMode::ZeroCopyWaitAll,
        _ => return Err("expected scalar, scalar-zc, gather, gather-zc or fresh".into()),
    };
    let total = count.checked_mul(size as u64).ok_or("too many bytes")?;
    let bytes = record(size);
    let window = match std::env::var("GATHER_WINDOW") {
        Ok(value) => value.parse::<usize>()?,
        Err(_) => (4 * 1024 * 1024 / size).clamp(1, WINDOW),
    };
    if !(1..=WINDOW).contains(&window) {
        return Err("GATHER_WINDOW must be in 1..=32".into());
    }
    let edge = 16.min(size / 3);
    let mut sender = Sender {
        size,
        fresh: name == "fresh",
        free: (0..window).collect(),
        ..Sender::default()
    };
    for _ in 0..window {
        sender.slots.push(if name.starts_with("scalar") {
            Slot::Scalar(Some(Buffer::Owned(bytes.clone())))
        } else {
            let parts = [
                Rc::from(&bytes[..edge]),
                Rc::from(&bytes[edge..size - edge]),
                Rc::from(&bytes[size - edge..]),
            ];
            Slot::Split {
                prepared: (!sender.fresh).then(|| gather(&parts)),
                parts,
            }
        });
    }
    let mut ring = Ring::builder().report_usage(true).build()?;
    stream.set_nodelay(true)?;
    let file = ring.attach(stream.try_clone()?.into());
    stream.write_all(&(size as u64).to_be_bytes())?;
    stream.write_all(&count.to_be_bytes())?;
    let mut ack = [0];
    stream.read_exact(&mut ack)?;
    assert_eq!(&ack, b"R");

    let mut shorts = 0u64;
    let mut peak = 0;
    ALLOCS.set(0);
    let before = cpu();
    let start = Instant::now();
    for _ in 0..count {
        let mut offset = 0;
        while offset < size {
            while sender.free.is_empty() {
                ring.wait(&mut sender)?;
            }
            let i = sender.free.pop_front().unwrap();
            peak = peak.max((window - sender.free.len()) * size);
            let id = match &mut sender.slots[i] {
                Slot::Scalar(buffer) => ring
                    .send(file, buffer.take().unwrap(), offset, mode)
                    .map_err(|e| e.0)?,
                Slot::Split { parts, prepared } => {
                    let mut g = prepared.take().unwrap_or_else(|| gather(parts));
                    if offset != 0 {
                        g.advance(offset)?;
                    }
                    ring.sendv(file, g, mode).map_err(|e| e.0)?
                }
            };
            sender.owner[id.index()] = i;
            // Wait for acceptance to preserve TCP order, not for release.
            while sender.sent.is_none() {
                ring.wait(&mut sender)?;
            }
            let n = sender.sent.take().unwrap()?;
            assert!((1..=size - offset).contains(&n));
            offset += n;
            shorts += u64::from(offset < size);
        }
    }
    stream.shutdown(Shutdown::Write)?;
    stream.read_exact(&mut ack)?;
    let elapsed = start.elapsed().as_secs_f64();
    assert_eq!(&ack, b"K");
    while !ring.is_idle() {
        ring.wait(&mut sender)?;
    }
    let cpu = (cpu() - before).as_secs_f64();
    let allocations = ALLOCS.get();
    assert_eq!(sender.free.len(), window);
    assert_eq!(
        (sender.copied + sender.zero_copy + sender.unknown) as u64,
        count + shorts
    );
    println!(
        "{name} size={size} count={count} window={window} cpu_s={cpu:.6} elapsed_s={elapsed:.6} \
         Gbps={:.3} shorts={shorts} copied={} zero_copy={} unknown={} \
         peak_unreleased_bytes={peak} allocations={allocations}",
        total as f64 * 8e-9 / elapsed,
        sender.copied,
        sender.zero_copy,
        sender.unknown,
    );
    Ok(())
}

mod support;

fn main() -> Result<()> {
    let args = support::args(&["send", "local", "gather", "4096", "1024"]);
    match &args[..] {
        [op, addr] if op == "listen" => listen(TcpListener::bind(addr)?)?,
        [op, addr, mode, size, count] if op == "send" => {
            let size = size.parse()?;
            let count = count.parse()?;
            if addr == "local" {
                let listener = TcpListener::bind("127.0.0.1:0")?;
                let stream = TcpStream::connect(listener.local_addr()?)?;
                let peer = std::thread::spawn(move || listen(listener));
                send(stream, mode, size, count)?;
                peer.join().unwrap()?;
            } else {
                send(TcpStream::connect(addr)?, mode, size, count)?;
            }
        }
        _ => {
            return Err("gather listen IP:PORT | gather send IP:PORT|local MODE SIZE COUNT".into());
        }
    }
    Ok(())
}
