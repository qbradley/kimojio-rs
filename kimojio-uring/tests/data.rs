// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use kimojio_uring::OperationError;
use kimojio_uring::{
    Buffer, Handler, Id, InvalidRequest, Mapping, MemoryAdvice, Ring, SubmitError, Submitter,
};
use rustix::fd::AsFd;
use rustix::fs::{Advice, FallocateFlags, MemfdFlags, memfd_create};
use rustix::io::Errno;
use rustix::io_uring::IoringFsyncFlags;
use std::fs::File;
use std::io::{Seek, Write};
use std::rc::Rc;
use std::time::{Duration, Instant};

type Transfer<T> = (Id, Result<usize, OperationError>, T);

#[derive(Default)]
struct Events {
    reads: Vec<Transfer<Vec<u8>>>,
    vectors: Vec<Transfer<Vec<Vec<u8>>>>,
    writes: Vec<Transfer<Buffer>>,
    attrs: Vec<Transfer<kimojio_uring::BufferMut>>,
    completed: Vec<(Id, Result<(), OperationError>)>,
    advised: Vec<(Id, Result<(), OperationError>, Mapping)>,
}

impl Handler for Events {
    fn xattr(
        &mut self,
        _: &mut Submitter<'_>,
        id: Id,
        result: Result<usize, OperationError>,
        output: kimojio_uring::BufferMut,
    ) {
        self.attrs.push((id, result, output));
    }

    fn read(
        &mut self,
        _: &mut Submitter<'_>,
        id: Id,
        result: Result<usize, OperationError>,
        buffer: Vec<u8>,
    ) {
        self.reads.push((id, result, buffer));
    }
    fn readv(
        &mut self,
        _: &mut Submitter<'_>,
        id: Id,
        result: Result<usize, OperationError>,
        buffers: Vec<Vec<u8>>,
    ) {
        self.vectors.push((id, result, buffers));
    }
    fn written(
        &mut self,
        _: &mut Submitter<'_>,
        id: Id,
        result: Result<usize, OperationError>,
        buffer: Buffer,
    ) {
        self.writes.push((id, result, buffer));
    }
    fn completed(&mut self, _: &mut Submitter<'_>, id: Id, result: Result<(), OperationError>) {
        self.completed.push((id, result));
    }
    fn advised(
        &mut self,
        _: &mut Submitter<'_>,
        id: Id,
        result: Result<(), OperationError>,
        mapping: Mapping,
    ) {
        self.advised.push((id, result, mapping));
    }
}

fn drain(ring: &mut Ring) -> Events {
    let mut events = Events::default();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !ring.is_idle() {
        assert!(Instant::now() < deadline, "missing completion");
        ring.wait_until(deadline, &mut events).unwrap();
    }
    events
}

fn memory_file() -> File {
    memfd_create("uring-data", MemfdFlags::CLOEXEC)
        .unwrap()
        .into()
}

#[test]
fn write_then_attribute_returns_both_results_and_appends_only_initialized_bytes() {
    use kimojio_uring::op;
    use rustix::fs::{XattrFlags, fsetxattr};
    use std::ffi::CString;
    use std::os::fd::AsRawFd;
    let mut ring = Ring::new(4).unwrap();
    let fd = memory_file();
    fsetxattr(&fd, c"user.version", b"abc", XattrFlags::empty()).unwrap();
    let file = ring.register(fd.as_fd()).unwrap();
    let mut output = Vec::with_capacity(4);
    output.push(b':');
    let request = op::write(file, Buffer::Owned(vec![7])).link(op::fgetxattr(
        file,
        CString::new("user.version").unwrap(),
        output,
    ));
    let (write, attr) = ring.submit(request).unwrap();
    let mut events = drain(&mut ring);
    let (done, result, _) = events.writes.pop().unwrap();
    assert_eq!((done, result), (write, Ok(1)));
    let (done, result, value) = events.attrs.pop().unwrap();
    assert_eq!((done, result), (attr, Ok(3)));
    assert_eq!(value.as_ref(), b":abc");

    let path = CString::new(format!("/proc/self/fd/{}", fd.as_raw_fd())).unwrap();
    ring.getxattr(path, c"user.version", Vec::new()).unwrap();
    let (_, result, value) = drain(&mut ring).attrs.pop().unwrap();
    assert_eq!(result, Ok(3));
    assert!(value.as_ref().is_empty());
    ring.fgetxattr(file, c"user.version", Vec::with_capacity(1))
        .unwrap();
    let (_, result, value) = drain(&mut ring).attrs.pop().unwrap();
    assert_eq!(result, Err(OperationError::Os(Errno::RANGE)));
    assert!(value.as_ref().is_empty());
}

#[test]
fn oversized_chain_is_not_temporary_pressure() {
    use kimojio_uring::op;
    let mut ring = Ring::new(1).unwrap();
    let file = ring.attach(memory_file().into());
    let chain = op::nop().link(op::write(file, Buffer::Owned(vec![42])));
    let (error, chain) = ring.submit(chain).unwrap_err();
    assert_eq!(error, SubmitError::Invalid(InvalidRequest::BatchTooLarge));
    assert_eq!(ring.pending(), 0);
    let (_, write) = chain.split();
    ring.submit(write).unwrap();
    assert_eq!(drain(&mut ring).writes[0].1, Ok(1));
}

#[test]
fn links_reject_the_whole_chain_and_preserve_every_owner() {
    use kimojio_uring::op;
    let mut ring = Ring::new(2).unwrap();
    let file = ring.attach(memory_file().into());
    let chain = op::write(file, Buffer::Owned(vec![1])).link(op::pwrite(
        file,
        Buffer::Owned(vec![2]),
        u64::MAX,
    ));
    let (error, mut chain) = ring.submit(chain).unwrap_err();
    assert_eq!(error, SubmitError::Invalid(InvalidRequest::InvalidOffset));
    assert!(ring.is_idle());
    assert_eq!(chain.0.first.0.buffer.as_ref(), &[1]);
    assert_eq!(chain.0.second.0.buffer.as_ref(), &[2]);
    chain.0.second.0.offset = Some(1);
    ring.nop().unwrap();
    let (error, chain) = ring.submit(chain).unwrap_err();
    assert_eq!(error, SubmitError::Full);
    assert!(drain(&mut ring).writes.is_empty());
    let (a, b) = ring.submit(chain).unwrap();
    let events = drain(&mut ring);
    assert_eq!(events.writes.len(), 2);
    for id in [a, b] {
        assert!(
            events
                .writes
                .iter()
                .any(|(done, r, _)| *done == id && *r == Ok(1))
        );
    }
}

#[test]
fn soft_and_hard_links_differ_after_execution_failure() {
    use kimojio_uring::op;
    let mut ring = Ring::new(4).unwrap();
    let full = ring.attach(
        File::options()
            .write(true)
            .open("/dev/full")
            .unwrap()
            .into(),
    );
    let dest = ring.attach(memory_file().into());
    for hard in [false, true] {
        let first = op::write(full, Buffer::Owned(vec![1]));
        let next = op::write(dest, Buffer::Owned(vec![2]));
        let chain = if hard {
            first.hard_link(next)
        } else {
            first.link(next)
        };
        let ((a, b), c) = ring
            .submit(chain.link(op::fsync(dest, IoringFsyncFlags::empty())))
            .unwrap();
        let events = drain(&mut ring);
        let outcome = |id| events.writes.iter().find(|e| e.0 == id).unwrap().1;
        assert_eq!(outcome(a), Err(OperationError::Os(Errno::NOSPC)));
        assert_eq!(
            outcome(b),
            if hard {
                Ok(1)
            } else {
                Err(OperationError::Canceled)
            }
        );
        assert_eq!(
            events.completed,
            [(
                c,
                if hard {
                    Ok(())
                } else {
                    Err(OperationError::Canceled)
                }
            )]
        );
    }
}

#[test]
fn refused_description_can_be_retried_without_copying() {
    let mut ring = Ring::new(1).unwrap();
    let file = ring.attach(memory_file().into());
    let data = b"retry".to_vec();
    let ptr = data.as_ptr();
    let request = kimojio_uring::op::write(file, Buffer::Owned(data));
    ring.nop().unwrap();
    let (err, request) = ring.submit(request).unwrap_err();
    assert_eq!(err, SubmitError::Full);
    assert!(drain(&mut ring).writes.is_empty());
    let id = ring.submit(request).unwrap();
    let (done, result, buffer) = drain(&mut ring).writes.pop().unwrap();
    assert_eq!((done, result), (id, Ok(5)));
    assert_eq!(buffer.as_ref().as_ptr(), ptr);
}

#[test]
fn scalar_io_preserves_buffers_and_position() {
    let mut ring = Ring::new(8).unwrap();
    let mut observer = memory_file();
    let file = ring.attach(observer.try_clone().unwrap().into());
    let bytes: Rc<[u8]> = Rc::from(&b"hello"[..]);
    let weak = Rc::downgrade(&bytes);
    let write = ring.write(file, Buffer::Shared(bytes)).unwrap();
    assert!(weak.upgrade().is_some());
    let (id, result, buffer) = drain(&mut ring).writes.pop().unwrap();
    assert_eq!((id, result), (write, Ok(5)));
    assert_eq!(weak.upgrade().unwrap().as_ptr(), buffer.as_ref().as_ptr());
    drop(buffer);
    assert!(weak.upgrade().is_none());

    let write = ring.pwrite(file, Buffer::Owned(b"i".to_vec()), 1).unwrap();
    let (id, result, buffer) = drain(&mut ring).writes.pop().unwrap();
    assert_eq!((id, result), (write, Ok(1)));
    assert_eq!(buffer.as_ref(), b"i");
    assert_eq!(observer.stream_position().unwrap(), 5);
    observer.rewind().unwrap();

    let mut buffer = Vec::with_capacity(16);
    buffer.push(b'>');
    let ptr = buffer.as_ptr();
    let read = ring.pread_append(file, buffer, 1).unwrap();
    let mut events = drain(&mut ring);
    assert_eq!(events.reads, [(read, Ok(4), b">illo".to_vec())]);
    assert_eq!(events.reads.pop().unwrap().2.as_ptr(), ptr);
    let read = ring.read_append(file, Vec::with_capacity(16)).unwrap();
    assert_eq!(drain(&mut ring).reads, [(read, Ok(5), b"hillo".to_vec())]);
    let eof = ring.read_append(file, Vec::with_capacity(16)).unwrap();
    assert_eq!(drain(&mut ring).reads, [(eof, Ok(0), vec![])]);
}

#[test]
fn readv_spans_spare_regions_and_stops_mid_vector() {
    let mut ring = Ring::new(32).unwrap();
    let mut observer = memory_file();
    observer.write_all(b"012345").unwrap();
    observer.rewind().unwrap();
    let file = ring.register(observer.as_fd()).unwrap();
    let mut first = Vec::with_capacity(3);
    first.push(b'a');
    let mut second = Vec::with_capacity(8);
    second.push(b'b');
    let buffers = vec![first, vec![], second, Vec::with_capacity(4)];
    let id = ring.readv(file, buffers, Some(2)).unwrap();
    for _ in 0..16 {
        ring.pread_append(file, Vec::with_capacity(1), 0).unwrap();
    }
    assert_eq!(
        drain(&mut ring).vectors,
        [(
            id,
            Ok(4),
            vec![b"a23".to_vec(), vec![], b"b45".to_vec(), vec![]]
        )]
    );
    assert_eq!(observer.stream_position().unwrap(), 0);
    let id = ring.readv(file, vec![Vec::with_capacity(2)], None).unwrap();
    assert_eq!(
        drain(&mut ring).vectors,
        [(id, Ok(2), vec![b"01".to_vec()])]
    );
    assert_eq!(observer.stream_position().unwrap(), 2);
}

#[test]
fn refusal_and_kernel_errors_return_unchanged_buffers() {
    let mut ring = Ring::new(4).unwrap();
    let file = ring.attach(File::open(".").unwrap().into());
    assert_eq!(
        ring.read_append(file, vec![]),
        Err((
            SubmitError::Invalid(InvalidRequest::NoSpareCapacity),
            vec![]
        ))
    );
    assert_eq!(
        ring.readv(file, vec![vec![]], None),
        Err((
            SubmitError::Invalid(InvalidRequest::NoSpareCapacity),
            vec![vec![]]
        ))
    );
    let (err, bytes) = ring
        .pwrite(file, Buffer::Owned(vec![9]), u64::MAX)
        .unwrap_err();
    assert_eq!(
        (err, bytes.as_ref()),
        (
            SubmitError::Invalid(InvalidRequest::InvalidOffset),
            &[9][..]
        )
    );
    let mut input = Vec::with_capacity(10);
    input.push(7);
    let id = ring.readv(file, vec![input], None).unwrap();
    let write = ring.write(file, Buffer::Owned(vec![2])).unwrap();
    let mut events = drain(&mut ring);
    assert_eq!(
        events.vectors,
        [(id, Err(OperationError::Os(Errno::ISDIR)), vec![vec![7]])]
    );
    let (id, result, bytes) = events.writes.pop().unwrap();
    assert_eq!(
        (id, result, bytes.as_ref()),
        (write, Err(OperationError::Os(Errno::BADF)), &[2][..])
    );
    ring.close(file).unwrap();
    assert_eq!(
        ring.read_append(file, vec![5]),
        Err((SubmitError::Invalid(InvalidRequest::InvalidFile), vec![5]))
    );
}

#[test]
fn storage_ranges_and_mapping_advice() {
    let mut ring = Ring::new(4).unwrap();
    let observer = memory_file();
    let file = ring.register(observer.as_fd()).unwrap();
    let alloc = ring
        .fallocate(file, FallocateFlags::empty(), 512, 4096)
        .unwrap();
    assert_eq!(drain(&mut ring).completed, [(alloc, Ok(()))]);
    assert_eq!(observer.metadata().unwrap().len(), 4608);

    let sync = ring.fsync(file, IoringFsyncFlags::DATASYNC).unwrap();
    let range = ring.sync_file_range(file, 512, 2048, 2).unwrap();
    let advice = ring.fadvise(file, 512, 4096, Advice::Sequential).unwrap();
    let mut mapping = Mapping::new(4097).unwrap();
    mapping.as_mut()[4096] = 42;
    let addr = mapping.as_ref().as_ptr();
    let hint = ring.madvise(mapping, MemoryAdvice::Random).unwrap();
    let (err, spare) = ring
        .madvise(Mapping::new(1).unwrap(), MemoryAdvice::Normal)
        .unwrap_err();
    assert_eq!(err, SubmitError::Full);
    assert_eq!(spare.as_ref(), &[0]);
    let mut events = drain(&mut ring);
    for id in [sync, range, advice] {
        assert!(
            events.completed.contains(&(id, Ok(()))),
            "{:?}",
            events.completed
        );
    }
    let (id, result, mapping) = events.advised.pop().unwrap();
    assert_eq!((id, result), (hint, Ok(())));
    assert_eq!(mapping.as_ref().as_ptr(), addr);
    assert_eq!(mapping.as_ref()[4096], 42);
}
