// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! `cargo bench -p kimojio-uring --bench links -- linked|callback DEPTH BATCHES`
//! Compare two ways to order a 4 KiB write and a metadata lookup on a memfd.
//! Each batch drains before the next. Issuer CPU excludes kernel worker threads.

use kimojio_uring::OperationError;
use kimojio_uring::{Buffer, BufferMut, File, Handler, Id, Ring, Submitter, op};
use rustix::fd::AsFd;
use rustix::fs::{MemfdFlags, XattrFlags, fsetxattr, memfd_create};
use rustix::time::{ClockId, clock_gettime};
use std::os::unix::fs::FileExt;
use std::time::{Duration, Instant};

const BLOCK: usize = 4096;
const VALUE: &[u8] = b"version";

struct Batch {
    file: File,
    linked: bool,
    writes: Vec<Buffer>,
    outputs: Vec<Vec<u8>>,
    lookups: usize,
}

impl Handler for Batch {
    fn written(
        &mut self,
        submit: &mut Submitter<'_>,
        _: Id,
        result: Result<usize, OperationError>,
        buffer: Buffer,
    ) {
        assert_eq!(result, Ok(BLOCK));
        self.writes.push(buffer);
        if !self.linked {
            submit
                .fgetxattr(self.file, c"user.version", self.outputs.pop().unwrap())
                .unwrap();
        }
    }

    fn xattr(
        &mut self,
        _: &mut Submitter<'_>,
        _: Id,
        result: Result<usize, OperationError>,
        output: BufferMut,
    ) {
        assert_eq!(result, Ok(VALUE.len()));
        let BufferMut::Owned(mut bytes) = output else {
            unreachable!()
        };
        assert_eq!(bytes, VALUE);
        bytes.clear();
        self.outputs.push(bytes);
        self.lookups += 1;
    }
}

impl Batch {
    fn run(&mut self, ring: &mut Ring, depth: usize, batches: usize) {
        let deadline = Instant::now() + Duration::from_secs(60);
        for _ in 0..batches {
            self.lookups = 0;
            for i in 0..depth {
                let write = op::pwrite(self.file, self.writes.pop().unwrap(), (i * BLOCK) as u64);
                if self.linked {
                    let lookup =
                        op::fgetxattr(self.file, c"user.version", self.outputs.pop().unwrap());
                    ring.submit(write.link(lookup)).unwrap();
                } else {
                    ring.submit(write).unwrap();
                }
            }
            while !ring.is_idle() {
                assert!(Instant::now() < deadline, "missing completion");
                ring.wait_until(deadline, self).unwrap();
            }
            assert_eq!(self.writes.len(), depth);
            assert_eq!(self.lookups, depth);
            assert_eq!(self.outputs.len(), depth);
        }
    }
}

fn cpu_ns() -> u128 {
    let t = clock_gettime(ClockId::ThreadCPUTime);
    t.tv_sec as u128 * 1_000_000_000 + t.tv_nsec as u128
}

mod support;

fn main() {
    let mut args = support::args(&["linked", "32", "1000"]).into_iter();
    let mode = args.next().unwrap();
    let linked = match mode.as_str() {
        "linked" => true,
        "callback" => false,
        _ => panic!("expected linked or callback"),
    };
    let depth: usize = args.next().unwrap().parse().unwrap();
    let batches: usize = args.next().unwrap().parse().unwrap();
    assert!((1..=16384).contains(&depth) && batches > 0);
    let mut ring = Ring::new((2 * depth) as u32).unwrap();
    let fd = std::fs::File::from(memfd_create(c"links", MemfdFlags::CLOEXEC).unwrap());
    fsetxattr(&fd, c"user.version", VALUE, XattrFlags::empty()).unwrap();
    let mut batch = Batch {
        file: ring.register(fd.as_fd()).unwrap(),
        linked,
        writes: (0..depth)
            .map(|_| Buffer::Owned(vec![0x5a; BLOCK]))
            .collect(),
        outputs: (0..depth)
            .map(|_| Vec::with_capacity(VALUE.len()))
            .collect(),
        lookups: 0,
    };
    batch.run(&mut ring, depth, 100);
    let cpu = cpu_ns();
    let start = Instant::now();
    batch.run(&mut ring, depth, batches);
    let wall = start.elapsed().as_nanos();
    let cpu = cpu_ns() - cpu;
    let mut bytes = vec![0; depth * BLOCK];
    fd.read_exact_at(&mut bytes, 0).unwrap();
    assert!(bytes.iter().all(|&b| b == 0x5a));
    let pairs = (depth * batches) as u128;
    println!("{mode},{depth},{pairs},{},{}", wall / pairs, cpu / pairs);
}
