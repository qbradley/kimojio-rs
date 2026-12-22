// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![forbid(unsafe_code)]

use super::{File, Id, Operation, Resources, Ring, RingState, SubmitError, raw::Submission};
use crate::op::{Request, Single};
use crate::scratch::Scratch;
use rustix::fd::{AsRawFd, RawFd};
use rustix::fs::{AtFlags, CWD, Mode, OFlags, RenameFlags, Statx, StatxFlags};
use rustix::io_uring::{IoringOp, io_uring_ptr, io_uring_sqe};
use std::ffi::{CStr, CString};
use std::mem::MaybeUninit;
use std::rc::Rc;

/// Base for a relative path. Directory handles must be ordinary, not fixed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Directory {
    Current,
    File(File),
}

/// A NUL-terminated pathname imported at submission. Local refusals
/// return the paths in argument order; kernel errors go to the handler.
#[derive(Debug)]
pub enum Path {
    Static(&'static CStr),
    Owned(CString),
    Shared(Rc<CStr>),
}

impl From<&'static CStr> for Path {
    fn from(value: &'static CStr) -> Self {
        Self::Static(value)
    }
}

impl From<CString> for Path {
    fn from(value: CString) -> Self {
        Self::Owned(value)
    }
}

impl From<Rc<CStr>> for Path {
    fn from(value: Rc<CStr>) -> Self {
        Self::Shared(value)
    }
}

// Moving a Vec leaves pointers to its bytes valid, unlike moving the
// unique Box inside a CString. Conversion preserves the allocation and NUL.
pub(super) enum HeldPath {
    Static(&'static CStr),
    Owned(Vec<u8>),
    Shared(Rc<CStr>),
}

impl Path {
    pub(super) fn bind(self, sqe: &mut io_uring_sqe) -> HeldPath {
        let path = self.hold();
        sqe.addr_or_splice_off_in.addr = path.addr();
        path
    }

    pub(super) fn hold(self) -> HeldPath {
        match self {
            Self::Static(path) => HeldPath::Static(path),
            Self::Owned(path) => HeldPath::Owned(path.into_bytes_with_nul()),
            Self::Shared(path) => HeldPath::Shared(path),
        }
    }
}

impl HeldPath {
    fn addr(&self) -> io_uring_ptr {
        io_uring_ptr::new(self.as_ptr().cast_mut().cast())
    }

    pub(super) fn as_ptr(&self) -> *const std::ffi::c_char {
        match self {
            Self::Static(path) => path.as_ptr(),
            Self::Owned(path) => path.as_ptr().cast(),
            Self::Shared(path) => path.as_ptr(),
        }
    }
}

impl Path {
    #[inline(always)]
    pub(super) fn stage(self, scratch: &mut Scratch) -> *mut libc::c_void {
        match self {
            Self::Static(path) => path.as_ptr().cast_mut().cast(),
            Self::Owned(path) => scratch.copy(path.as_bytes_with_nul()).cast(),
            Self::Shared(path) => scratch.copy(path.to_bytes_with_nul()).cast(),
        }
    }
}

pub(super) type StatOutput = crate::stable::Stable<MaybeUninit<Statx>>;

impl Directory {
    fn file(self) -> Option<File> {
        match self {
            Self::Current => None,
            Self::File(file) => Some(file),
        }
    }
    #[inline]
    fn resolve(self, state: &crate::RingState) -> Result<RawFd, crate::InvalidRequest> {
        match self {
            Self::Current => Ok(CWD.as_raw_fd()),
            Self::File(file) => Ok(state.files.ordinary_fd(file)?.as_raw_fd()),
        }
    }
}

/// An owned pathname and its lookup base.
#[derive(Debug)]
pub struct OnePath {
    pub dir: Directory,
    pub path: Path,
    action: PathAction,
}

#[derive(Debug)]
enum PathAction {
    Open(OFlags, Mode),
    Stat(AtFlags, StatxFlags),
    Mkdir(Mode),
    Unlink(AtFlags),
}

/// Open a close-on-exec file.
pub fn open(path: impl Into<Path>, flags: OFlags, mode: Mode) -> Request<OnePath> {
    open_at(Directory::Current, path, flags, mode)
}
/// Open relative to a directory.
pub fn open_at(
    dir: Directory,
    path: impl Into<Path>,
    flags: OFlags,
    mode: Mode,
) -> Request<OnePath> {
    Request(OnePath {
        dir,
        path: path.into(),
        action: PathAction::Open(flags, mode),
    })
}
/// Read basic metadata.
pub fn stat(path: impl Into<Path>) -> Request<OnePath> {
    stat_at(
        Directory::Current,
        path,
        AtFlags::empty(),
        StatxFlags::BASIC_STATS,
    )
}
/// Read selected metadata relative to a directory.
pub fn stat_at(
    dir: Directory,
    path: impl Into<Path>,
    flags: AtFlags,
    mask: StatxFlags,
) -> Request<OnePath> {
    Request(OnePath {
        dir,
        path: path.into(),
        action: PathAction::Stat(flags, mask),
    })
}
/// Read metadata from an ordinary file descriptor.
pub fn fstat(file: File) -> Request<OnePath> {
    stat_at(
        Directory::File(file),
        c"",
        AtFlags::EMPTY_PATH,
        StatxFlags::BASIC_STATS,
    )
}
/// Create a directory.
pub fn mkdir(path: impl Into<Path>, mode: Mode) -> Request<OnePath> {
    mkdir_at(Directory::Current, path, mode)
}
/// Create a directory relative to `dir`.
pub fn mkdir_at(dir: Directory, path: impl Into<Path>, mode: Mode) -> Request<OnePath> {
    Request(OnePath {
        dir,
        path: path.into(),
        action: PathAction::Mkdir(mode),
    })
}
/// Remove a non-directory entry.
pub fn unlink(path: impl Into<Path>) -> Request<OnePath> {
    unlink_at(Directory::Current, path)
}
/// Remove a non-directory entry relative to `dir`.
pub fn unlink_at(dir: Directory, path: impl Into<Path>) -> Request<OnePath> {
    Request(OnePath {
        dir,
        path: path.into(),
        action: PathAction::Unlink(AtFlags::empty()),
    })
}
/// Remove an empty directory.
pub fn rmdir(path: impl Into<Path>) -> Request<OnePath> {
    rmdir_at(Directory::Current, path)
}
/// Remove an empty directory relative to `dir`.
pub fn rmdir_at(dir: Directory, path: impl Into<Path>) -> Request<OnePath> {
    Request(OnePath {
        dir,
        path: path.into(),
        action: PathAction::Unlink(AtFlags::REMOVEDIR),
    })
}

pub(super) fn stat_entry(fd: RawFd, flags: AtFlags, mask: StatxFlags) -> io_uring_sqe {
    let mut sqe = crate::op::entry(IoringOp::Statx);
    sqe.fd = fd;
    sqe.op_flags.statx_flags = flags;
    sqe.len.len = mask.bits();
    sqe
}

impl OnePath {
    pub(super) fn entry(&self, fd: RawFd) -> io_uring_sqe {
        let mut sqe = io_uring_sqe {
            fd,
            ..Default::default()
        };
        sqe.opcode = match self.action {
            PathAction::Open(flags, mode) => {
                sqe.op_flags.open_flags = flags | OFlags::CLOEXEC;
                sqe.len.len = mode.bits();
                IoringOp::Openat
            }
            PathAction::Stat(flags, mask) => return stat_entry(fd, flags, mask),
            PathAction::Mkdir(mode) => {
                sqe.len.len = mode.bits();
                IoringOp::Mkdirat
            }
            PathAction::Unlink(flags) => {
                sqe.op_flags.unlink_flags = flags;
                IoringOp::Unlinkat
            }
        };
        sqe
    }
}

impl Single for OnePath {
    fn file(&self) -> Option<File> {
        self.dir.file()
    }

    #[inline(always)]
    fn prepare_sqe(
        &mut self,
        state: &RingState,
        sqe: &mut io_uring_sqe,
    ) -> Result<(), SubmitError> {
        *sqe = self.entry(self.dir.resolve(state)?);
        Ok(())
    }
    #[inline(always)]
    fn into_operation(self, submission: &mut Submission, storage: &mut Resources) -> Operation {
        let sqe = &mut submission.entry;
        sqe.addr_or_splice_off_in.addr = io_uring_ptr::new(self.path.stage(&mut storage.scratch));
        match self.action {
            PathAction::Stat(..) => {
                let output = storage.stat_outputs.pop().unwrap_or_else(Box::new_uninit);
                let (output, addr) = StatOutput::prepare(output, MaybeUninit::as_mut_ptr);
                sqe.off_or_addr2.addr2 = io_uring_ptr::new(addr.cast());
                Operation::Stat(output)
            }
            PathAction::Open(..) => Operation::Install(crate::Install::Open),
            PathAction::Mkdir(_) | PathAction::Unlink(_) => Operation::Unit,
        }
    }
}

/// Two names for one directory-entry change.
#[derive(Debug)]
pub struct TwoPaths {
    dir: Directory,
    second_dir: Directory,
    pub first: Path,
    pub second: Path,
    action: PairAction,
}

#[derive(Debug)]
enum PairAction {
    Link(AtFlags),
    Rename(RenameFlags),
    Symlink,
}

/// Create a filesystem hard link.
pub fn link(old: impl Into<Path>, new: impl Into<Path>) -> Request<TwoPaths> {
    link_at(
        Directory::Current,
        old,
        Directory::Current,
        new,
        AtFlags::empty(),
    )
}
/// Create a hard link with independent directory bases.
pub fn link_at(
    dir: Directory,
    old: impl Into<Path>,
    second_dir: Directory,
    new: impl Into<Path>,
    flags: AtFlags,
) -> Request<TwoPaths> {
    Request(TwoPaths {
        dir,
        second_dir,
        first: old.into(),
        second: new.into(),
        action: PairAction::Link(flags),
    })
}
/// Rename a filesystem entry.
pub fn rename(old: impl Into<Path>, new: impl Into<Path>) -> Request<TwoPaths> {
    rename_at(
        Directory::Current,
        old,
        Directory::Current,
        new,
        RenameFlags::empty(),
    )
}
/// Rename with independent directory bases.
pub fn rename_at(
    dir: Directory,
    old: impl Into<Path>,
    second_dir: Directory,
    new: impl Into<Path>,
    flags: RenameFlags,
) -> Request<TwoPaths> {
    Request(TwoPaths {
        dir,
        second_dir,
        first: old.into(),
        second: new.into(),
        action: PairAction::Rename(flags),
    })
}
/// Create a symbolic link.
pub fn symlink(target: impl Into<Path>, link: impl Into<Path>) -> Request<TwoPaths> {
    symlink_at(target, Directory::Current, link)
}
/// Resolve only the link name relative to `dir`.
pub fn symlink_at(
    target: impl Into<Path>,
    dir: Directory,
    link: impl Into<Path>,
) -> Request<TwoPaths> {
    Request(TwoPaths {
        dir,
        second_dir: Directory::Current,
        first: target.into(),
        second: link.into(),
        action: PairAction::Symlink,
    })
}

impl TwoPaths {
    pub(super) fn bind(self, sqe: &mut io_uring_sqe) -> Box<[HeldPath; 2]> {
        let paths = Box::new([self.first.hold(), self.second.hold()]);
        sqe.addr_or_splice_off_in.addr = paths[0].addr();
        sqe.off_or_addr2.addr2 = paths[1].addr();
        paths
    }

    pub(super) fn entry(&self, fd: RawFd, second: RawFd) -> io_uring_sqe {
        let mut sqe = io_uring_sqe {
            fd,
            ..Default::default()
        };
        if !matches!(self.action, PairAction::Symlink) {
            sqe.len.len = second as u32;
        }
        sqe.opcode = match self.action {
            PairAction::Link(flags) => {
                sqe.op_flags.hardlink_flags = flags;
                IoringOp::Linkat
            }
            PairAction::Rename(flags) => {
                sqe.op_flags.rename_flags = flags;
                IoringOp::Renameat
            }
            PairAction::Symlink => IoringOp::Symlinkat,
        };
        sqe
    }
}

impl Single for TwoPaths {
    fn file(&self) -> Option<File> {
        self.dir.file()
    }

    #[inline(always)]
    fn prepare_sqe(
        &mut self,
        state: &RingState,
        sqe: &mut io_uring_sqe,
    ) -> Result<(), SubmitError> {
        *sqe = self.entry(self.dir.resolve(state)?, self.second_dir.resolve(state)?);
        Ok(())
    }
    fn second_file(&self) -> Option<File> {
        self.second_dir.file()
    }
    #[inline(always)]
    fn into_operation(self, submission: &mut Submission, storage: &mut Resources) -> Operation {
        let sqe = &mut submission.entry;
        sqe.addr_or_splice_off_in.addr = io_uring_ptr::new(self.first.stage(&mut storage.scratch));
        sqe.off_or_addr2.addr2 = io_uring_ptr::new(self.second.stage(&mut storage.scratch));
        if matches!((self.dir, self.second_dir), (Directory::File(a), Directory::File(b)) if a != b)
        {
            Operation::ChangePaths(crate::Links::NONE)
        } else {
            Operation::Unit
        }
    }
}

impl<S: std::borrow::BorrowMut<crate::RingState>> Ring<S> {
    /// Read an attribute by descriptor. See [`crate::op::fgetxattr`].
    pub fn fgetxattr(
        &mut self,
        file: File,
        name: impl Into<Path>,
        output: impl Into<crate::BufferMut>,
    ) -> Result<Id, (SubmitError, crate::op::Request<crate::op::GetXattr>)> {
        self.submit(crate::op::fgetxattr(file, name, output))
    }

    /// Read an attribute by path. See [`crate::op::getxattr`].
    pub fn getxattr(
        &mut self,
        path: impl Into<Path>,
        name: impl Into<Path>,
        output: impl Into<crate::BufferMut>,
    ) -> Result<Id, (SubmitError, crate::op::Request<crate::op::GetXattr>)> {
        self.submit(crate::op::getxattr(path, name, output))
    }

    /// Open a close-on-exec descriptor and deliver it to [`crate::Handler::opened`].
    pub fn open(
        &mut self,
        path: impl Into<Path>,
        flags: OFlags,
        mode: Mode,
    ) -> Result<Id, (SubmitError, Path)> {
        self.open_at(Directory::Current, path, flags, mode)
    }

    /// Like [`Self::open`], relative to `dir`.
    pub fn open_at(
        &mut self,
        dir: Directory,
        path: impl Into<Path>,
        flags: OFlags,
        mode: Mode,
    ) -> Result<Id, (SubmitError, Path)> {
        self.submit(crate::op::open_at(dir, path, flags, mode))
            .map_err(|(e, r)| (e, r.0.path))
    }

    /// Follow symlinks and deliver basic metadata to [`crate::Handler::stat`].
    pub fn stat(&mut self, path: impl Into<Path>) -> Result<Id, (SubmitError, Path)> {
        self.stat_at(
            Directory::Current,
            path,
            AtFlags::empty(),
            StatxFlags::BASIC_STATS,
        )
    }

    /// Request `mask` fields using Linux statx lookup flags.
    pub fn stat_at(
        &mut self,
        dir: Directory,
        path: impl Into<Path>,
        flags: AtFlags,
        mask: StatxFlags,
    ) -> Result<Id, (SubmitError, Path)> {
        self.submit(crate::op::stat_at(dir, path, flags, mask))
            .map_err(|(e, r)| (e, r.0.path))
    }

    /// Request basic metadata for an ordinary file, even after unlink.
    pub fn fstat(&mut self, file: File) -> Result<Id, SubmitError> {
        self.stat_at(
            Directory::File(file),
            c"",
            AtFlags::EMPTY_PATH,
            StatxFlags::BASIC_STATS,
        )
        .map_err(|(e, _)| e)
    }

    /// Create a directory. Path changes report to [`crate::Handler::completed`].
    pub fn mkdir(&mut self, path: impl Into<Path>, mode: Mode) -> Result<Id, (SubmitError, Path)> {
        self.mkdir_at(Directory::Current, path, mode)
    }

    /// Like [`Self::mkdir`], relative to `dir`.
    pub fn mkdir_at(
        &mut self,
        dir: Directory,
        path: impl Into<Path>,
        mode: Mode,
    ) -> Result<Id, (SubmitError, Path)> {
        self.submit(crate::op::mkdir_at(dir, path, mode))
            .map_err(|(e, r)| (e, r.0.path))
    }

    /// Remove a non-directory entry.
    pub fn unlink(&mut self, path: impl Into<Path>) -> Result<Id, (SubmitError, Path)> {
        self.unlink_at(Directory::Current, path)
    }

    /// Like [`Self::unlink`], relative to `dir`.
    pub fn unlink_at(
        &mut self,
        dir: Directory,
        path: impl Into<Path>,
    ) -> Result<Id, (SubmitError, Path)> {
        self.submit(crate::op::unlink_at(dir, path))
            .map_err(|(e, r)| (e, r.0.path))
    }

    /// Remove an empty directory.
    pub fn rmdir(&mut self, path: impl Into<Path>) -> Result<Id, (SubmitError, Path)> {
        self.rmdir_at(Directory::Current, path)
    }

    /// Like [`Self::rmdir`], relative to `dir`.
    pub fn rmdir_at(
        &mut self,
        dir: Directory,
        path: impl Into<Path>,
    ) -> Result<Id, (SubmitError, Path)> {
        self.submit(crate::op::rmdir_at(dir, path))
            .map_err(|(e, r)| (e, r.0.path))
    }

    /// Create a hard link without following a final symlink.
    pub fn link(
        &mut self,
        old: impl Into<Path>,
        new: impl Into<Path>,
    ) -> Result<Id, (SubmitError, Path, Path)> {
        self.link_at(
            Directory::Current,
            old,
            Directory::Current,
            new,
            AtFlags::empty(),
        )
    }

    /// Hard-link entries with independent directory bases and linkat flags.
    pub fn link_at(
        &mut self,
        old_dir: Directory,
        old: impl Into<Path>,
        new_dir: Directory,
        new: impl Into<Path>,
        flags: AtFlags,
    ) -> Result<Id, (SubmitError, Path, Path)> {
        self.submit(crate::op::link_at(old_dir, old, new_dir, new, flags))
            .map_err(|(e, r)| (e, r.0.first, r.0.second))
    }

    /// Rename an entry, replacing the destination if permitted.
    pub fn rename(
        &mut self,
        old: impl Into<Path>,
        new: impl Into<Path>,
    ) -> Result<Id, (SubmitError, Path, Path)> {
        self.rename_at(
            Directory::Current,
            old,
            Directory::Current,
            new,
            RenameFlags::empty(),
        )
    }

    /// Rename entries with independent directory bases and renameat2 flags.
    pub fn rename_at(
        &mut self,
        old_dir: Directory,
        old: impl Into<Path>,
        new_dir: Directory,
        new: impl Into<Path>,
        flags: RenameFlags,
    ) -> Result<Id, (SubmitError, Path, Path)> {
        self.submit(crate::op::rename_at(old_dir, old, new_dir, new, flags))
            .map_err(|(e, r)| (e, r.0.first, r.0.second))
    }

    /// Create a symbolic link containing `target` verbatim.
    pub fn symlink(
        &mut self,
        target: impl Into<Path>,
        link: impl Into<Path>,
    ) -> Result<Id, (SubmitError, Path, Path)> {
        self.symlink_at(target, Directory::Current, link)
    }

    /// Resolve only the new link name relative to `dir`.
    pub fn symlink_at(
        &mut self,
        target: impl Into<Path>,
        dir: Directory,
        link: impl Into<Path>,
    ) -> Result<Id, (SubmitError, Path, Path)> {
        self.submit(crate::op::symlink_at(target, dir, link))
            .map_err(|(e, r)| (e, r.0.first, r.0.second))
    }
}
