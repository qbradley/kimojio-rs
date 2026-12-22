// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Read a fixture through NVMe passthrough, verify it with NVMe Compare,
//! then send the same memory over loopback TCP. Run inside a disposable guest.
//!
//! Create an image with `python3 -c 'import sys; sys.stdout.buffer.write(bytes(range(256))*131072)' > fixture.raw`.
//! Add `-drive file=fixture.raw,format=raw,if=none,id=test,snapshot=on`
//! and `-device nvme,serial=kimojio,drive=test` to QEMU. In an Azure Linux
//! guest with sysfs mounted and loopback up, run `nvme /dev/ng0n1` with
//! permission to use the generic namespace. No command writes to the disk.
//! This checks ownership, not the speed or copy behavior of a physical NIC.

use kimojio_uring::OperationError;
use kimojio_uring::{
    Buffer, BufferMut, Command, CommandData, CommandResources, CommandResult, File, Handler, Id,
    Ring, SendMode, SendUsage, Submitter,
};
use std::fs;
use std::io::Read;
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::time::{Duration, Instant};

const BLOCK: usize = 512;
const BYTES: usize = 64 * 1024;

#[derive(Clone, Copy)]
struct Namespace(File);

#[repr(u8)]
enum Operation {
    Read = 0x02,
    Compare = 0x05,
}

fn transfer(op: Operation, address: *const u8, lba: u64) -> CommandData {
    // Linux nvme_uring_cmd has 72 bytes. Its host-order fields include
    // a user address, a byte length and a zero-based block count.
    let mut bytes = [0; 80];
    bytes[0] = op as u8;
    bytes[4..8].copy_from_slice(&1_u32.to_ne_bytes());
    bytes[24..32].copy_from_slice(&(address as u64).to_ne_bytes());
    bytes[36..40].copy_from_slice(&(BYTES as u32).to_ne_bytes());
    bytes[40..44].copy_from_slice(&(lba as u32).to_ne_bytes());
    bytes[44..48].copy_from_slice(&((lba >> 32) as u32).to_ne_bytes());
    bytes[48..52].copy_from_slice(&((BYTES / BLOCK - 1) as u32).to_ne_bytes());
    CommandData {
        opcode: rustix::ioctl::opcode::read_write::<[u8; 72]>(b'N', 0x80) as u32,
        bytes,
    }
}

impl Namespace {
    fn open(ring: &mut Ring) -> Self {
        let path = std::env::args_os().nth(1).expect("usage: nvme /dev/ng0n1");
        let file = fs::File::open(path).unwrap();
        let metadata = file.metadata().unwrap();
        assert!(metadata.file_type().is_char_device());
        let dev = metadata.rdev();
        let sys = fs::canonicalize(format!(
            "/sys/dev/char/{}:{}",
            libc::major(dev),
            libc::minor(dev)
        ))
        .unwrap();
        assert_eq!(
            sys,
            fs::canonicalize("/sys/class/nvme-generic/ng0n1").unwrap()
        );
        let attribute = |name| fs::read_to_string(sys.join("device").join(name)).unwrap();
        assert_eq!(attribute("serial").trim(), "kimojio");
        assert_eq!(attribute("nvme0n1/nsid").trim(), "1");
        assert_eq!(
            attribute("nvme0n1/queue/logical_block_size")
                .trim()
                .parse::<usize>()
                .unwrap(),
            BLOCK
        );
        Self(ring.attach(file.into()))
    }

    fn read(&self, ring: &mut Ring, buffer: BufferMut, lba: u64) -> Id {
        assert!(buffer.as_ref().is_empty());
        let command = Command::read(buffer, |dst| {
            assert!(dst.len() >= BYTES);
            transfer(Operation::Read, dst.as_mut_ptr().cast(), lba)
        });
        // SAFETY: The checked QEMU namespace accepts NVME_URING_CMD_IO.
        // This one-shot read can write only the owned destination above.
        unsafe { ring.uring_cmd(self.0, command) }.unwrap()
    }

    fn compare(&self, submit: &mut Submitter<'_>, buffer: Buffer, lba: u64) -> Id {
        let command = Command::write(buffer, |src| {
            assert_eq!(src.len(), BYTES);
            transfer(Operation::Compare, src.as_ptr(), lba)
        });
        // SAFETY: Compare reads exactly the input region and never writes it.
        unsafe { submit.uring_cmd(self.0, command) }.unwrap()
    }
}

struct Forward {
    namespace: Namespace,
    command: Id,
    socket: File,
    address: *const u8,
    sent: usize,
    released: Option<SendUsage>,
}

impl Handler for Forward {
    fn command_completed(
        &mut self,
        submit: &mut Submitter<'_>,
        id: Id,
        result: CommandResult,
        owner: CommandResources,
    ) {
        assert_eq!(id, self.command);
        assert_eq!(result.result, 0, "NVMe command failed: {result:?}");
        let buffer = match owner {
            CommandResources::Output(mut buffer) => {
                assert!(buffer.as_ref().is_empty());
                // SAFETY: Status zero for this read means all requested
                // blocks were transferred. Compare never takes this branch.
                unsafe { buffer.advance_mut(BYTES) };
                self.command = self.namespace.compare(submit, buffer.freeze(), 8);
                return;
            }
            CommandResources::Input(buffer) => buffer,
            _ => panic!("missing NVMe payload"),
        };
        assert_eq!(buffer.as_ref().as_ptr(), self.address);
        assert!(
            buffer
                .as_ref()
                .iter()
                .copied()
                .eq((0..=255).cycle().take(BYTES))
        );
        submit
            .send(self.socket, buffer, 0, SendMode::ZeroCopyWaitAll)
            .unwrap();
    }

    fn sent(&mut self, _: &mut Submitter<'_>, _: Id, result: Result<usize, OperationError>) {
        let n = result.unwrap();
        assert_ne!(n, 0);
        self.sent += n;
    }

    fn released_with_usage(
        &mut self,
        submit: &mut Submitter<'_>,
        _: Id,
        buffer: Buffer,
        transfer: SendUsage,
    ) {
        assert_eq!(buffer.as_ref().as_ptr(), self.address);
        if self.sent < BYTES {
            submit
                .send(self.socket, buffer, self.sent, SendMode::ZeroCopyWaitAll)
                .unwrap();
        } else {
            self.released = Some(transfer);
        }
    }
}

struct Mismatch(Id);

impl Handler for Mismatch {
    fn command_completed(
        &mut self,
        _: &mut Submitter<'_>,
        id: Id,
        result: CommandResult,
        owner: CommandResources,
    ) {
        assert_eq!(id, self.0);
        // Compare failure is a positive NVMe status, not a short transfer.
        assert!(result.result > 0);
        assert_eq!(result.result & 0x7ff, 0x285, "{result:?}");
        assert!(matches!(owner, CommandResources::Input(_)));
        println!("NVMe Compare rejected mismatched bytes: {result:?}");
    }
}

fn drain(ring: &mut Ring, handler: &mut impl Handler) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ring.is_idle() {
        assert!(Instant::now() < deadline);
        ring.wait_until(deadline, handler).unwrap();
    }
}

fn main() {
    let mut ring = Ring::builder()
        .entries(4)
        .report_usage(true)
        .build()
        .unwrap();
    let namespace = Namespace::open(&mut ring);
    let mismatch = namespace.compare(&mut ring.submitter(), Buffer::Owned(vec![0; BYTES]), 8);
    drain(&mut ring, &mut Mismatch(mismatch));
    let pool = ring.fixed_pool(2, BYTES as u32).unwrap();
    let _first = pool.acquire(BYTES).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let socket = ring.attach(listener.accept().unwrap().0.into());
    for (name, mut buffer) in [
        ("ordinary", BufferMut::from(Vec::with_capacity(BYTES))),
        ("fixed", pool.acquire(BYTES).unwrap()),
    ] {
        let address = buffer.spare_capacity_mut().as_ptr().cast();
        let read = namespace.read(&mut ring, buffer, 8);
        let mut forward = Forward {
            namespace,
            command: read,
            socket,
            address,
            sent: 0,
            released: None,
        };
        drain(&mut ring, &mut forward);
        let mut received = vec![0; BYTES];
        client.read_exact(&mut received).unwrap();
        assert!(received.into_iter().eq((0..=255).cycle().take(BYTES)));
        println!(
            "{name}: {BYTES} bytes verified, last TCP release {:?}",
            forward.released.unwrap()
        );
    }
    assert!(pool.acquire(BYTES).is_some());
}
