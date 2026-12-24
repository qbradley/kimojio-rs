// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use kimojio_uring::OperationError;
use kimojio_uring::{Directory, Handler, Id, InvalidRequest, Path, Ring, SubmitError, Submitter};
use rustix::fd::{AsFd, OwnedFd};
use rustix::fs::{AtFlags, Mode, OFlags, RenameFlags, Statx, StatxFlags};
use rustix::io::{FdFlags, fcntl_getfd};
use std::ffi::{CStr, CString};
use std::fs;
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime};

#[derive(Default)]
struct Events {
    changes: Vec<(Id, Result<(), OperationError>)>,
    opened: Vec<(Id, Result<OwnedFd, OperationError>)>,
    stats: Vec<(Id, Result<Statx, OperationError>)>,
}

impl Handler for Events {
    fn completed(&mut self, _: &mut Submitter<'_>, id: Id, result: Result<(), OperationError>) {
        self.changes.push((id, result));
    }

    fn opened(&mut self, _: &mut Submitter<'_>, id: Id, result: Result<OwnedFd, OperationError>) {
        self.opened.push((id, result));
    }

    fn stat(&mut self, _: &mut Submitter<'_>, id: Id, result: Result<&Statx, OperationError>) {
        self.stats.push((id, result.copied()));
    }
}

fn drain(ring: &mut Ring) -> Events {
    let mut events = Events::default();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !ring.is_idle() {
        ring.wait_until(deadline, &mut events).unwrap();
        assert!(Instant::now() < deadline, "missing filesystem completion");
    }
    events
}

struct TestDir(String);

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn drop_reclaims_an_undispatched_open() {
    let mut ring = Ring::new(2).unwrap();
    let path = std::env::temp_dir().join(format!(
        "uring-drop-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    fs::create_dir(&path).unwrap();
    let _dir = TestDir(path.to_str().unwrap().to_owned());
    let path = path.canonicalize().unwrap();
    let is_open = || {
        fs::read_dir("/proc/self/fd")
            .unwrap()
            .flatten()
            .any(|entry| fs::read_link(entry.path()).is_ok_and(|target| target == path))
    };
    ring.open(
        CString::new(path.as_os_str().as_encoded_bytes()).unwrap(),
        OFlags::RDONLY,
        Mode::empty(),
    )
    .unwrap();
    ring.enter(kimojio_uring::Wait::One).unwrap();
    assert!(is_open());
    drop(ring);
    assert!(!is_open());
}

#[test]
fn paths_and_metadata_across_directories() {
    let mut ring = Ring::new(8).unwrap();
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap();
    let name = format!("uring-fs-{}-{}", std::process::id(), now.as_nanos());
    let mkdir = ring
        .mkdir(CString::new(name.clone()).unwrap(), Mode::RWXU)
        .unwrap();
    assert_eq!(drain(&mut ring).changes, [(mkdir, Ok(()))]);
    let root = TestDir(name);
    let first = Directory::File(ring.attach(fs::File::open(&root.0).unwrap().into()));
    let mkdir = ring.mkdir_at(first, c"sub", Mode::RWXU).unwrap();
    assert_eq!(drain(&mut ring).changes, [(mkdir, Ok(()))]);
    let sub =
        Directory::File(ring.attach(fs::File::open(format!("{}/sub", root.0)).unwrap().into()));

    let open = ring
        .open_at(
            first,
            CString::new("file").unwrap(),
            OFlags::CREATE | OFlags::RDWR,
            Mode::RUSR | Mode::WUSR,
        )
        .unwrap();
    let (id, fd) = drain(&mut ring).opened.pop().unwrap();
    assert_eq!(id, open);
    let fd = fd.unwrap();
    assert!(fcntl_getfd(&fd).unwrap().contains(FdFlags::CLOEXEC));
    let file = ring.attach(fd);
    fs::write(format!("{}/file", root.0), b"hello").unwrap();

    let shared: Rc<CStr> = Rc::from(c"hard");
    let link = ring
        .link_at(first, c"file", sub, shared.clone(), AtFlags::empty())
        .unwrap();
    assert_eq!(Rc::strong_count(&shared), 1);
    drop(shared);
    assert_eq!(drain(&mut ring).changes, [(link, Ok(()))]);
    let rename = ring
        .rename_at(sub, c"hard", first, c"moved", RenameFlags::empty())
        .unwrap();
    assert_eq!(drain(&mut ring).changes, [(rename, Ok(()))]);
    let symlink = ring.symlink_at(c"../moved", sub, c"sym").unwrap();
    assert_eq!(drain(&mut ring).changes, [(symlink, Ok(()))]);

    let follow = ring
        .stat(CString::new(format!("{}/sub/sym", root.0)).unwrap())
        .unwrap();
    let nofollow = ring
        .stat_at(
            sub,
            c"sym",
            AtFlags::SYMLINK_NOFOLLOW,
            StatxFlags::BASIC_STATS,
        )
        .unwrap();
    let stats = drain(&mut ring).stats;
    let meta = |id| stats.iter().find(|(key, _)| *key == id).unwrap().1.unwrap();
    assert_eq!(meta(follow).stx_size, 5);
    assert_eq!(meta(follow).stx_nlink, 2);
    assert_ne!(meta(follow).stx_ino, meta(nofollow).stx_ino);

    for (dir, name) in [(first, c"file"), (first, c"moved"), (sub, c"sym")] {
        let unlink = ring.unlink_at(dir, name).unwrap();
        assert_eq!(drain(&mut ring).changes, [(unlink, Ok(()))]);
    }
    let fstat = ring.fstat(file).unwrap();
    let missing = ring
        .stat_at(first, c"file", AtFlags::empty(), StatxFlags::BASIC_STATS)
        .unwrap();
    let events = drain(&mut ring);
    assert!(events.stats.iter().any(|(id, stat)| *id == fstat
        && stat.is_ok_and(|s| s.stx_ino == meta(follow).stx_ino && s.stx_nlink == 0)));
    assert!(events.stats.iter().any(|(id, stat)| *id == missing
        && matches!(stat, Err(OperationError::Os(rustix::io::Errno::NOENT)))));
    let remove = ring.rmdir_at(first, c"sub").unwrap();
    assert_eq!(drain(&mut ring).changes, [(remove, Ok(()))]);
    let remove = ring.rmdir(CString::new(root.0.clone()).unwrap()).unwrap();
    assert_eq!(drain(&mut ring).changes, [(remove, Ok(()))]);
}

#[test]
fn refusals_return_paths_and_fixed_files_are_not_directory_fds() {
    let mut ring = Ring::new(1).unwrap();
    let dir = fs::File::open(".").unwrap();
    let fixed = ring.register(dir.as_fd()).unwrap();
    assert_eq!(
        ring.fstat(fixed),
        Err(SubmitError::Invalid(InvalidRequest::RequiresOrdinaryFile))
    );
    let (err, first, second) = ring
        .rename_at(
            Directory::Current,
            CString::new("a").unwrap(),
            Directory::File(fixed),
            c"b",
            RenameFlags::empty(),
        )
        .unwrap_err();
    assert_eq!(
        err,
        SubmitError::Invalid(InvalidRequest::RequiresOrdinaryFile)
    );
    assert!(matches!(first, Path::Owned(p) if p.as_c_str() == c"a"));
    assert!(matches!(second, Path::Static(p) if p == c"b"));
    assert!(ring.is_idle());

    ring.stat(c".").unwrap();
    let (err, path) = ring
        .open(CString::new(".").unwrap(), OFlags::RDONLY, Mode::empty())
        .unwrap_err();
    assert_eq!(err, SubmitError::Full);
    assert!(matches!(path, Path::Owned(p) if p.as_c_str() == c"."));
    assert!(drain(&mut ring).stats[0].1.is_ok());
}
