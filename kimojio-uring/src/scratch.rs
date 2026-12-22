// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use rustix::io_uring::iovec;
use std::mem::MaybeUninit;

/// Inputs imported during submission on rings with `IORING_FEAT_SUBMIT_STABLE`.
/// Open, statx and path changes copy names during preparation. Connect copies
/// the address, readv imports the iovec array, and sendmsg imports the header
/// and iovecs before returning from enter (including deferred execution).
/// This does not cover payloads, control messages or kernel output. Those
/// owners stay in the operation slot until completion.
///
/// Growing preserves earlier inputs. Reset only after the entire SQ is consumed.
#[derive(Default)]
pub(super) struct Scratch {
    block: Vec<MaybeUninit<usize>>,
    older: Vec<Vec<MaybeUninit<usize>>>,
}

impl Scratch {
    #[inline]
    pub(super) fn write<T>(&mut self, value: T) -> &mut T {
        self.slots(1)[0].write(value)
    }

    #[inline]
    pub(super) fn iovecs(&mut self, count: usize) -> &mut [MaybeUninit<iovec>] {
        self.slots(count)
    }

    #[inline]
    pub(super) fn copy(&mut self, bytes: &[u8]) -> *mut u8 {
        self.slots(bytes.len())
            .write_copy_of_slice(bytes)
            .as_mut_ptr()
    }

    /// Reserve word-aligned, nonoverlapping space in this submission batch.
    #[inline]
    fn slots<T>(&mut self, count: usize) -> &mut [MaybeUninit<T>] {
        const { assert!(!std::mem::needs_drop::<T>()) };
        const { assert!(align_of::<T>() <= align_of::<usize>()) };
        let bytes = size_of::<T>().checked_mul(count).expect("input too large");
        let words = bytes.div_ceil(size_of::<usize>());
        if words > self.block.capacity() - self.block.len() {
            self.grow(words);
        }
        let used = self.block.len();
        let start = self.block.as_mut_ptr().wrapping_add(used).cast();
        // SAFETY: The new words fit, are aligned for T, and have no other
        // users. Both the block and the returned slice allow uninitialized data.
        unsafe {
            self.block.set_len(used + words);
            std::slice::from_raw_parts_mut(start, count)
        }
    }

    #[cold]
    fn grow(&mut self, words: usize) {
        let capacity = words.max(self.block.capacity() * 2).max(128);
        let old = std::mem::replace(&mut self.block, Vec::with_capacity(capacity));
        if !old.is_empty() {
            self.older.push(old);
        }
    }

    #[inline]
    pub(super) fn in_use(&self) -> bool {
        !self.block.is_empty()
    }

    #[inline]
    pub(super) fn reset(&mut self) {
        self.block.clear();
        if !self.older.is_empty() {
            self.release_older();
        }
    }

    #[cold]
    fn release_older(&mut self) {
        self.older.clear();
    }
}

#[test]
fn uring_aliasing_staged_records_survive_growth() {
    let mut scratch = Scratch::default();
    let bytes = scratch.copy(b"abc");
    let record = std::ptr::from_mut(scratch.write(iovec {
        iov_base: bytes.cast(),
        iov_len: 3,
    }));
    scratch.copy(&[0; 8192]);
    // SAFETY: Neither reservation has been reset. The record describes
    // exactly the three bytes copied before the block grew.
    unsafe {
        assert_eq!((*record).iov_len, 3);
        assert_eq!((*record).iov_base.cast::<[u8; 3]>().read(), *b"abc");
    }
    scratch.reset();
}
