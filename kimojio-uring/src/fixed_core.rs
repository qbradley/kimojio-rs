// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Formally verified core for `FixedPool` buffer sub-allocation, intrusive free-list
//! management, and `FixedChunkMut` initialized-prefix / memory-permission tracking.
//!
//! This module is compiled from a single source file by both:
//! - normal `rustc` (via `cargo build` / `cargo test`), with zero Verus dependencies
//!   and zero runtime overhead; and
//! - `verus` (`scripts/verify-fixed.sh`), which machine-checks all specifications,
//!   invariants, and linear ghost memory permissions (`vstd::raw_ptr::PointsToRaw`).

#![allow(unused_macros)]
#![cfg_attr(verus_keep_ghost, recursion_limit = "2048")]

#[cfg(verus_keep_ghost)]
use vstd::prelude::*;
use std::mem::MaybeUninit;

#[cfg(verus_keep_ghost)]
use vstd::arithmetic::div_mod::lemma_fundamental_div_mod_converse;
#[cfg(verus_keep_ghost)]
use vstd::modes::tracked_swap;
#[cfg(verus_keep_ghost)]
use vstd::raw_ptr::{MemContents, PointsTo, PointsToRaw, Provenance};
#[cfg(verus_keep_ghost)]
use vstd::set_lib::set_int_range;

/// Emit Verus-only items (specs, proof lemmas, broadcast axioms). Erased under normal `rustc`.
#[cfg(verus_keep_ghost)]
macro_rules! verus_only {
    ($($tt:tt)*) => { verus! { $($tt)* } };
}
#[cfg(not(verus_keep_ghost))]
macro_rules! verus_only {
    ($($tt:tt)*) => {};
}

/// Dual-mode macro: forwards executable code + specifications into `verus!` when
/// verifying, and strips Verus-only clauses (`requires`, `ensures`, `invariant`,
/// `decreases`, `proof { ... }`, named return bindings) under normal `rustc`.
#[cfg(verus_keep_ghost)]
macro_rules! dual_strip {
    ([[ $($out:tt)* ]] [[]]) => { verus! { $($out)* } };
    ([[ $($acc:tt)* ] [ $($parent:tt)* ] $($ostack:tt)*] [[] [ $($prest:tt)* ] $($istack:tt)*]) => {
        dual_strip! { [[ $($parent)* { $($acc)* } ] $($ostack)*] [[ $($prest)* ] $($istack)*] }
    };
    ([[ $($acc:tt)* ] $($ostack:tt)*] [[ requires { $($r:tt)* } $($rest:tt)* ] $($istack:tt)*]) => {
        dual_strip! { [[ $($acc)* requires $($r)* ] $($ostack)*] [[ $($rest)* ] $($istack)*] }
    };
    ([[ $($acc:tt)* ] $($ostack:tt)*] [[ ensures { $($e:tt)* } $($rest:tt)* ] $($istack:tt)*]) => {
        dual_strip! { [[ $($acc)* ensures $($e)* ] $($ostack)*] [[ $($rest)* ] $($istack)*] }
    };
    ([[ $($acc:tt)* ] $($ostack:tt)*] [[ invariant { $($i:tt)* } $($rest:tt)* ] $($istack:tt)*]) => {
        dual_strip! { [[ $($acc)* invariant $($i)* ] $($ostack)*] [[ $($rest)* ] $($istack)*] }
    };
    ([[ $($acc:tt)* ] $($ostack:tt)*] [[ decreases { $($d:tt)* } $($rest:tt)* ] $($istack:tt)*]) => {
        dual_strip! { [[ $($acc)* decreases $($d)* ] $($ostack)*] [[ $($rest)* ] $($istack)*] }
    };
    ([[ $($acc:tt)* ] $($ostack:tt)*] [[ proof { $($p:tt)* } $($rest:tt)* ] $($istack:tt)*]) => {
        dual_strip! { [[ $($acc)* proof { $($p)* } ] $($ostack)*] [[ $($rest)* ] $($istack)*] }
    };
    ([[ $($acc:tt)* ] $($ostack:tt)*] [[ { $($inner:tt)* } $($rest:tt)* ] $($istack:tt)*]) => {
        dual_strip! { [[] [ $($acc)* ] $($ostack)*] [[ $($inner)* ] [ $($rest)* ] $($istack)*] }
    };
    ([[ $($acc:tt)* ] $($ostack:tt)*] [[ $t:tt $($rest:tt)* ] $($istack:tt)*]) => {
        dual_strip! { [[ $($acc)* $t ] $($ostack)*] [[ $($rest)* ] $($istack)*] }
    };
}

#[cfg(not(verus_keep_ghost))]
macro_rules! dual_strip {
    ([[ $($out:tt)* ]] [[]]) => { $($out)* };
    ([[ $($acc:tt)* ] [ $($parent:tt)* ] $($ostack:tt)*] [[] [ $($prest:tt)* ] $($istack:tt)*]) => {
        dual_strip! { [[ $($parent)* { $($acc)* } ] $($ostack)*] [[ $($prest)* ] $($istack)*] }
    };
    ([[ $($acc:tt)* ] $($ostack:tt)*] [[ -> ($ret:ident : $ret_ty:ty) $($rest:tt)* ] $($istack:tt)*]) => {
        dual_strip! { [[ $($acc)* -> $ret_ty ] $($ostack)*] [[ $($rest)* ] $($istack)*] }
    };
    ([[ $($acc:tt)* ] $($ostack:tt)*] [[ requires { $($r:tt)* } $($rest:tt)* ] $($istack:tt)*]) => {
        dual_strip! { [[ $($acc)* ] $($ostack)*] [[ $($rest)* ] $($istack)*] }
    };
    ([[ $($acc:tt)* ] $($ostack:tt)*] [[ ensures { $($e:tt)* } $($rest:tt)* ] $($istack:tt)*]) => {
        dual_strip! { [[ $($acc)* ] $($ostack)*] [[ $($rest)* ] $($istack)*] }
    };
    ([[ $($acc:tt)* ] $($ostack:tt)*] [[ invariant { $($i:tt)* } $($rest:tt)* ] $($istack:tt)*]) => {
        dual_strip! { [[ $($acc)* ] $($ostack)*] [[ $($rest)* ] $($istack)*] }
    };
    ([[ $($acc:tt)* ] $($ostack:tt)*] [[ decreases { $($d:tt)* } $($rest:tt)* ] $($istack:tt)*]) => {
        dual_strip! { [[ $($acc)* ] $($ostack)*] [[ $($rest)* ] $($istack)*] }
    };
    ([[ $($acc:tt)* ] $($ostack:tt)*] [[ proof { $($p:tt)* } $($rest:tt)* ] $($istack:tt)*]) => {
        dual_strip! { [[ $($acc)* ] $($ostack)*] [[ $($rest)* ] $($istack)*] }
    };
    ([[ $($acc:tt)* ] $($ostack:tt)*] [[ let ghost $g:ident = $e:expr ; $($rest:tt)* ] $($istack:tt)*]) => {
        dual_strip! { [[ $($acc)* ] $($ostack)*] [[ $($rest)* ] $($istack)*] }
    };
    ([[ $($acc:tt)* ] $($ostack:tt)*] [[ { $($inner:tt)* } $($rest:tt)* ] $($istack:tt)*]) => {
        dual_strip! { [[] [ $($acc)* ] $($ostack)*] [[ $($inner)* ] [ $($rest)* ] $($istack)*] }
    };
    ([[ $($acc:tt)* ] $($ostack:tt)*] [[ $t:tt $($rest:tt)* ] $($istack:tt)*]) => {
        dual_strip! { [[ $($acc)* $t ] $($ostack)*] [[ $($rest)* ] $($istack)*] }
    };
}

macro_rules! dual_verus {
    ($($tt:tt)*) => {
        dual_strip! { [[]] [[ $($tt)* ]] }
    };
}

dual_verus! {
    /// Sentinel index for intrusive free lists. Entry count is at most `u16::MAX`,
    /// so valid indices are `0..count` and `END` is never a valid entry index.
    pub const END: u16 = u16::MAX;

    /// Half-open free range `[start, end)` below an entry's unused `tail`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Hole {
        pub start: usize,
        pub end: usize,
    }

    /// Per-entry sub-allocator state and intrusive list links.
    pub struct Entry {
        pub tail: usize,
        pub last_hole_end: usize,
        pub holes: Vec<Hole>,
        pub next: u16,
        pub prev: u16,
    }
}

verus_only! {
    pub open spec fn holes_wf(holes: Seq<Hole>, tail: usize) -> bool {
        (forall|i: int| #![trigger holes[i]] 0 <= i < holes.len() ==>
            holes[i].start < holes[i].end && holes[i].end < tail)
        && (forall|i: int, j: int| #![trigger holes[i], holes[j]] 0 <= i < j < holes.len() ==>
            holes[i].end < holes[j].start)
    }

    pub open spec fn in_holes(holes: Seq<Hole>, b: int) -> bool {
        exists|i: int| #![trigger holes[i]] 0 <= i < holes.len()
            && holes[i].start <= b && b < holes[i].end
    }

    impl Entry {
        /// Well-formedness of a single entry's sub-allocator state.
        pub open spec fn wf(&self, size: usize) -> bool {
            size > 0
            && self.tail <= size
            && holes_wf(self.holes@, self.tail)
            && (if self.holes@.len() == 0 {
                self.last_hole_end == 0
            } else {
                self.last_hole_end == self.holes@[self.holes@.len() - 1].end
            })
        }

        /// Exact set of free byte offsets in `[0, size)` owned by this entry.
        pub open spec fn free_bytes(&self, size: usize) -> Set<int> {
            set_int_range(0, size as int).filter(|b: int|
                (self.tail <= b && b < size) || in_holes(self.holes@, b)
            )
        }

        /// Exact set of currently leased byte offsets in `[0, size)`.
        pub open spec fn leased_bytes(&self, size: usize) -> Set<int> {
            set_int_range(0, size as int).difference(self.free_bytes(size))
        }

        pub open spec fn is_whole_spec(&self) -> bool {
            self.tail == 0
        }

        pub open spec fn is_exhausted_spec(&self, size: usize) -> bool {
            self.tail == size && self.last_hole_end == 0
        }

        pub open spec fn is_partial_spec(&self, size: usize) -> bool {
            self.tail > 0 && !self.is_exhausted_spec(size)
        }

        pub proof fn lemma_free_bytes_in_bounds(&self, size: usize)
            requires self.wf(size),
            ensures self.free_bytes(size).subset_of(set_int_range(0, size as int)),
        {
        }

        pub proof fn lemma_whole_iff_all_free(&self, size: usize)
            requires self.wf(size),
            ensures self.is_whole_spec() <==> self.free_bytes(size) =~= set_int_range(0, size as int),
        {
            if self.tail == 0 {
                assert forall|b: int| set_int_range(0, size as int).contains(b)
                    implies self.free_bytes(size).contains(b) by {}
            } else if self.free_bytes(size) =~= set_int_range(0, size as int) {
                let b = (self.tail - 1) as int;
                assert(set_int_range(0, size as int).contains(b));
                assert(self.free_bytes(size).contains(b));
                let i = choose|i: int| #![trigger self.holes@[i]] 0 <= i < self.holes@.len()
                    && self.holes@[i].start <= b && b < self.holes@[i].end;
                assert(self.holes@[i].end < self.tail);
            }
        }

        pub proof fn lemma_exhausted_iff_no_free(&self, size: usize)
            requires self.wf(size),
            ensures self.is_exhausted_spec(size) <==> self.free_bytes(size) =~= Set::empty(),
        {
            if self.is_exhausted_spec(size) {
                if self.holes@.len() > 0 {
                    let last = self.holes@.len() - 1;
                    assert(self.holes@[last].start < self.holes@[last].end);
                }
                assert(self.holes@.len() == 0);
                assert forall|b: int| !self.free_bytes(size).contains(b) by {}
            } else if self.tail < size {
                assert(self.free_bytes(size).contains(self.tail as int));
            } else {
                assert(self.holes@.len() > 0);
                let h = self.holes@[0];
                assert(self.free_bytes(size).contains(h.start as int));
            }
        }
    }

    proof fn lemma_reserve_hole_remove(
        old_e: Entry,
        new_e: Entry,
        i: int,
        len: usize,
        size: usize,
    )
        requires
            old_e.wf(size),
            0 < len && len <= size,
            0 <= i < old_e.holes@.len(),
            old_e.holes@[i].end - old_e.holes@[i].start == len,
            new_e.tail == old_e.tail,
            new_e.holes@ == old_e.holes@.remove(i),
            new_e.last_hole_end == (if new_e.holes@.len() == 0 { 0usize } else { new_e.holes@[new_e.holes@.len() - 1].end }),
        ensures
            new_e.wf(size),
            old_e.holes@[i].start + len <= size,
            set_int_range(old_e.holes@[i].start as int, old_e.holes@[i].end as int)
                .subset_of(old_e.free_bytes(size)),
            new_e.free_bytes(size) =~= old_e.free_bytes(size)
                .difference(set_int_range(old_e.holes@[i].start as int, old_e.holes@[i].end as int)),
    {
        let h = old_e.holes@[i];
        let range = set_int_range(h.start as int, h.end as int);
        assert forall|a: int| #![trigger new_e.holes@[a]] 0 <= a < new_e.holes@.len()
            implies new_e.holes@[a].start < new_e.holes@[a].end && new_e.holes@[a].end < new_e.tail by {
            let oa = if a < i { a } else { a + 1 };
            assert(new_e.holes@[a] == old_e.holes@[oa]);
        };
        assert forall|a: int, b: int| #![trigger new_e.holes@[a], new_e.holes@[b]]
            0 <= a < b < new_e.holes@.len()
            implies new_e.holes@[a].end < new_e.holes@[b].start by {
            let oa = if a < i { a } else { a + 1 };
            let ob = if b < i { b } else { b + 1 };
            assert(new_e.holes@[a] == old_e.holes@[oa]);
            assert(new_e.holes@[b] == old_e.holes@[ob]);
        };
        assert forall|b: int| range.contains(b) implies old_e.free_bytes(size).contains(b) by {
            assert(old_e.holes@[i].start <= b && b < old_e.holes@[i].end);
        };
        assert forall|b: int| new_e.free_bytes(size).contains(b)
            <==> old_e.free_bytes(size).difference(range).contains(b) by {
            if new_e.free_bytes(size).contains(b) {
                if new_e.tail <= b && b < size {
                    assert(h.end < new_e.tail);
                } else {
                    let k = choose|k: int| #![trigger new_e.holes@[k]] 0 <= k < new_e.holes@.len()
                        && new_e.holes@[k].start <= b && b < new_e.holes@[k].end;
                    let ok = if k < i { k } else { k + 1 };
                    assert(old_e.holes@[ok] == new_e.holes@[k]);
                    if ok < i {
                        assert(old_e.holes@[ok].end < old_e.holes@[i].start);
                    } else {
                        assert(old_e.holes@[i].end < old_e.holes@[ok].start);
                    }
                }
            }
            if old_e.free_bytes(size).contains(b) && !range.contains(b) {
                if old_e.tail <= b && b < size {
                } else {
                    let ok = choose|ok: int| #![trigger old_e.holes@[ok]] 0 <= ok < old_e.holes@.len()
                        && old_e.holes@[ok].start <= b && b < old_e.holes@[ok].end;
                    assert(ok != i);
                    let k = if ok < i { ok } else { ok - 1 };
                    assert(new_e.holes@[k] == old_e.holes@[ok]);
                }
            }
        };
    }

    proof fn lemma_reserve_hole_shrink(
        old_e: Entry,
        new_e: Entry,
        i: int,
        len: usize,
        size: usize,
    )
        requires
            old_e.wf(size),
            0 < len && len <= size,
            0 <= i < old_e.holes@.len(),
            old_e.holes@[i].end - old_e.holes@[i].start > len,
            new_e.tail == old_e.tail,
            new_e.last_hole_end == old_e.last_hole_end,
            new_e.holes@ == old_e.holes@.update(i, Hole { start: (old_e.holes@[i].start + len) as usize, end: old_e.holes@[i].end }),
        ensures
            new_e.wf(size),
            old_e.holes@[i].start + len <= size,
            set_int_range(old_e.holes@[i].start as int, (old_e.holes@[i].start + len) as int)
                .subset_of(old_e.free_bytes(size)),
            new_e.free_bytes(size) =~= old_e.free_bytes(size)
                .difference(set_int_range(old_e.holes@[i].start as int, (old_e.holes@[i].start + len) as int)),
    {
        let h = old_e.holes@[i];
        let new_start = (h.start + len) as usize;
        let range = set_int_range(h.start as int, new_start as int);
        assert forall|a: int, b: int| #![trigger new_e.holes@[a], new_e.holes@[b]]
            0 <= a < b < new_e.holes@.len()
            implies new_e.holes@[a].end < new_e.holes@[b].start by {
            assert(old_e.holes@[a].end < old_e.holes@[b].start);
        };
        assert forall|b: int| range.contains(b) implies old_e.free_bytes(size).contains(b) by {
            assert(old_e.holes@[i].start <= b && b < old_e.holes@[i].end);
        };
        assert forall|b: int| new_e.free_bytes(size).contains(b)
            <==> old_e.free_bytes(size).difference(range).contains(b) by {
            if new_e.free_bytes(size).contains(b) {
                if new_e.tail <= b && b < size {
                    assert(h.end < new_e.tail);
                } else {
                    let k = choose|k: int| #![trigger new_e.holes@[k]] 0 <= k < new_e.holes@.len()
                        && new_e.holes@[k].start <= b && b < new_e.holes@[k].end;
                    if k == i {
                        assert(new_start <= b && b < h.end);
                        assert(old_e.holes@[i].start <= b && b < old_e.holes@[i].end);
                    } else if k < i {
                        assert(old_e.holes@[k].end < old_e.holes@[i].start);
                    } else {
                        assert(old_e.holes@[i].end < old_e.holes@[k].start);
                    }
                }
            }
            if old_e.free_bytes(size).contains(b) && !range.contains(b) {
                if old_e.tail <= b && b < size {
                } else {
                    let ok = choose|ok: int| #![trigger old_e.holes@[ok]] 0 <= ok < old_e.holes@.len()
                        && old_e.holes@[ok].start <= b && b < old_e.holes@[ok].end;
                    if ok == i {
                        assert(new_e.holes@[i].start <= b && b < new_e.holes@[i].end);
                    } else {
                        assert(new_e.holes@[ok] == old_e.holes@[ok]);
                    }
                }
            }
        };
    }

    proof fn lemma_release_tail(
        old_e: Entry,
        new_e: Entry,
        orig_start: usize,
        orig_end: usize,
        size: usize,
    )
        requires
            old_e.wf(size),
            orig_start < orig_end && orig_end <= size,
            orig_end == old_e.tail,
            set_int_range(orig_start as int, orig_end as int).disjoint(old_e.free_bytes(size)),
            if orig_start != 0 && orig_start == old_e.last_hole_end {
                old_e.holes@.len() > 0
                && new_e.holes@ == old_e.holes@.drop_last()
                && new_e.tail == old_e.holes@[old_e.holes@.len() - 1].start
                && new_e.last_hole_end == (if new_e.holes@.len() == 0 { 0usize } else { new_e.holes@[new_e.holes@.len() - 1].end })
            } else {
                new_e.holes@ == old_e.holes@
                && new_e.tail == orig_start
                && new_e.last_hole_end == old_e.last_hole_end
            },
        ensures
            new_e.wf(size),
            new_e.free_bytes(size) =~= old_e.free_bytes(size)
                .union(set_int_range(orig_start as int, orig_end as int)),
    {
        let range = set_int_range(orig_start as int, orig_end as int);
        assert forall|k: int| #![trigger new_e.holes@[k]] 0 <= k < new_e.holes@.len()
            implies new_e.holes@[k].start < new_e.holes@[k].end && new_e.holes@[k].end < new_e.tail by {
            assert(new_e.holes@[k] == old_e.holes@[k]);
            if orig_start != 0 && orig_start == old_e.last_hole_end {
                let last = old_e.holes@.len() - 1;
                assert(old_e.holes@[k].end < old_e.holes@[last].start);
            } else {
                if old_e.holes@[k].end > orig_start {
                    let b = (old_e.holes@[k].end - 1) as int;
                    assert(old_e.free_bytes(size).contains(b));
                    assert(range.contains(b));
                    assert(false);
                }
                if old_e.holes@[k].end == orig_start {
                    let last = old_e.holes@.len() - 1;
                    if k < last {
                        assert(old_e.holes@[k].end < old_e.holes@[last].start);
                        let b = old_e.holes@[last].start as int;
                        assert(old_e.free_bytes(size).contains(b));
                        assert(range.contains(b));
                        assert(false);
                    } else {
                        assert(old_e.last_hole_end == orig_start);
                        assert(false);
                    }
                }
            }
        };
        assert forall|b: int| new_e.free_bytes(size).contains(b)
            <==> old_e.free_bytes(size).union(range).contains(b) by {
            if new_e.free_bytes(size).contains(b) {
                if new_e.tail <= b && b < size {
                    if b >= orig_end {
                        assert(old_e.free_bytes(size).contains(b));
                    } else if b >= orig_start {
                        assert(range.contains(b));
                    } else {
                        let last = old_e.holes@.len() - 1;
                        assert(old_e.holes@[last].start <= b && b < old_e.holes@[last].end);
                        assert(old_e.free_bytes(size).contains(b));
                    }
                } else {
                    let k = choose|k: int| #![trigger new_e.holes@[k]] 0 <= k < new_e.holes@.len()
                        && new_e.holes@[k].start <= b && b < new_e.holes@[k].end;
                    assert(old_e.holes@[k] == new_e.holes@[k]);
                }
            }
            if old_e.free_bytes(size).contains(b) {
                if old_e.tail <= b && b < size {
                    assert(new_e.tail <= b);
                } else {
                    let k = choose|k: int| #![trigger old_e.holes@[k]] 0 <= k < old_e.holes@.len()
                        && old_e.holes@[k].start <= b && b < old_e.holes@[k].end;
                    if k < new_e.holes@.len() {
                        assert(new_e.holes@[k] == old_e.holes@[k]);
                    } else {
                        assert(new_e.tail <= b && b < size);
                    }
                }
            }
            if range.contains(b) {
                assert(new_e.tail <= b && b < size);
            }
        };
    }

    proof fn lemma_seq_middle_map(
        old_h: Seq<Hole>,
        new_h: Seq<Hole>,
        orig_start: usize,
        i: int,
        merge_left: bool,
        merge_right: bool,
        merged_end: usize,
    )
        requires
            0 <= i <= old_h.len(),
            merge_right ==> i < old_h.len(),
            merge_left ==> i > 0,
            new_h == ({
                let after_right = if merge_right { old_h.remove(i) } else { old_h };
                if merge_left {
                    after_right.update(i - 1, Hole { start: old_h[i - 1].start, end: merged_end })
                } else {
                    after_right.insert(i, Hole { start: orig_start, end: merged_end })
                }
            }),
        ensures
            ({
                let merged_idx: int = if merge_left { i - 1 } else { i };
                let merged_start: usize = if merge_left { old_h[i - 1].start } else { orig_start };
                let right_shift: int = if merge_right { 1 } else { 0 };
                let left_shift: int = if merge_left { 0 } else { 1 };
                new_h.len() == old_h.len() - right_shift + left_shift
                && new_h[merged_idx] == (Hole { start: merged_start, end: merged_end })
                && (forall|k: int| #![trigger new_h[k]] 0 <= k < merged_idx ==> new_h[k] == old_h[k])
                && (forall|k: int| #![trigger new_h[k]] merged_idx < k < new_h.len()
                    ==> new_h[k] == old_h[k + right_shift - left_shift])
            }),
    {
        let after_right = if merge_right { old_h.remove(i) } else { old_h };
        let merged_idx: int = if merge_left { i - 1 } else { i };
        let merged_start: usize = if merge_left { old_h[i - 1].start } else { orig_start };
        let right_shift: int = if merge_right { 1 } else { 0 };
        let left_shift: int = if merge_left { 0 } else { 1 };
        assert(after_right.len() == old_h.len() - right_shift);
        assert forall|k: int| #![trigger after_right[k]] 0 <= k < i implies after_right[k] == old_h[k] by {};
        assert forall|k: int| #![trigger after_right[k]] i <= k < after_right.len()
            implies after_right[k] == old_h[k + right_shift] by {};
        assert(new_h.len() == after_right.len() + left_shift);
        assert(new_h[merged_idx] == (Hole { start: merged_start, end: merged_end }));
        assert forall|k: int| #![trigger new_h[k]] 0 <= k < merged_idx implies new_h[k] == old_h[k] by {
            assert(new_h[k] == after_right[k]);
        };
        assert forall|k: int| #![trigger new_h[k]] merged_idx < k < new_h.len()
            implies new_h[k] == old_h[k + right_shift - left_shift] by {
            let ak = k - left_shift;
            assert(new_h[k] == after_right[ak]);
        };
    }

    proof fn lemma_release_middle(
        old_e: Entry,
        new_e: Entry,
        orig_start: usize,
        orig_end: usize,
        i: int,
        merge_left: bool,
        merge_right: bool,
        merged_end: usize,
        size: usize,
    )
        requires
            old_e.wf(size),
            orig_start < orig_end && orig_end < old_e.tail,
            set_int_range(orig_start as int, orig_end as int).disjoint(old_e.free_bytes(size)),
            0 <= i <= old_e.holes@.len(),
            forall|k: int| #![trigger old_e.holes@[k]] 0 <= k < i ==> old_e.holes@[k].end <= orig_start,
            forall|k: int| #![trigger old_e.holes@[k]] i <= k < old_e.holes@.len() ==> orig_end <= old_e.holes@[k].start,
            merge_right <==> (i < old_e.holes@.len() && old_e.holes@[i].start == orig_end),
            merged_end == (if merge_right { old_e.holes@[i].end } else { orig_end }),
            merge_left <==> (i > 0 && old_e.holes@[i - 1].end == orig_start),
            new_e.tail == old_e.tail,
            new_e.holes@ == ({
                let after_right = if merge_right { old_e.holes@.remove(i) } else { old_e.holes@ };
                if merge_left {
                    after_right.update(i - 1, Hole { start: old_e.holes@[i - 1].start, end: merged_end })
                } else {
                    after_right.insert(i, Hole { start: orig_start, end: merged_end })
                }
            }),
            new_e.holes@.len() > 0,
            new_e.last_hole_end == new_e.holes@[new_e.holes@.len() - 1].end,
        ensures
            new_e.wf(size),
            new_e.free_bytes(size) =~= old_e.free_bytes(size)
                .union(set_int_range(orig_start as int, orig_end as int)),
    {
        lemma_seq_middle_map(old_e.holes@, new_e.holes@, orig_start, i, merge_left, merge_right, merged_end);
        let merged_idx: int = if merge_left { i - 1 } else { i };
        let merged_start: usize = if merge_left { old_e.holes@[i - 1].start } else { orig_start };
        let right_shift: int = if merge_right { 1 } else { 0 };
        let left_shift: int = if merge_left { 0 } else { 1 };
        lemma_release_middle_from_map(
            old_e, new_e, orig_start, orig_end, i,
            merge_left, merge_right, merged_idx, merged_start, merged_end,
            right_shift, left_shift, size,
        );
    }

    proof fn lemma_release_middle_from_map(
        old_e: Entry,
        new_e: Entry,
        orig_start: usize,
        orig_end: usize,
        i: int,
        merge_left: bool,
        merge_right: bool,
        merged_idx: int,
        merged_start: usize,
        merged_end: usize,
        right_shift: int,
        left_shift: int,
        size: usize,
    )
        requires
            old_e.wf(size),
            orig_start < orig_end && orig_end < old_e.tail,
            0 <= i <= old_e.holes@.len(),
            forall|k: int| #![trigger old_e.holes@[k]] 0 <= k < i ==> old_e.holes@[k].end <= orig_start,
            forall|k: int| #![trigger old_e.holes@[k]] i <= k < old_e.holes@.len() ==> orig_end <= old_e.holes@[k].start,
            merge_right <==> (i < old_e.holes@.len() && old_e.holes@[i].start == orig_end),
            merged_end == (if merge_right { old_e.holes@[i].end } else { orig_end }),
            merge_left <==> (i > 0 && old_e.holes@[i - 1].end == orig_start),
            merged_idx == (if merge_left { i - 1 } else { i }),
            merged_start == (if merge_left { old_e.holes@[i - 1].start } else { orig_start }),
            right_shift == (if merge_right { 1int } else { 0int }),
            left_shift == (if merge_left { 0int } else { 1int }),
            new_e.tail == old_e.tail,
            new_e.holes@.len() == old_e.holes@.len() - right_shift + left_shift,
            new_e.holes@.len() > 0,
            new_e.last_hole_end == new_e.holes@[new_e.holes@.len() - 1].end,
            new_e.holes@[merged_idx] == (Hole { start: merged_start, end: merged_end }),
            forall|k: int| #![trigger new_e.holes@[k]] 0 <= k < merged_idx ==> new_e.holes@[k] == old_e.holes@[k],
            forall|k: int| #![trigger new_e.holes@[k]] merged_idx < k < new_e.holes@.len()
                ==> new_e.holes@[k] == old_e.holes@[k + right_shift - left_shift],
        ensures
            new_e.wf(size),
            new_e.free_bytes(size) =~= old_e.free_bytes(size)
                .union(set_int_range(orig_start as int, orig_end as int)),
    {
        let range = set_int_range(orig_start as int, orig_end as int);
        assert forall|k: int| #![trigger new_e.holes@[k]] 0 <= k < new_e.holes@.len()
            implies new_e.holes@[k].start < new_e.holes@[k].end && new_e.holes@[k].end < new_e.tail by {
            if k < merged_idx {
            } else if k == merged_idx {
            } else {
                let ok = k + right_shift - left_shift;
                assert(old_e.holes@[ok] == new_e.holes@[k]);
            }
        };
        assert forall|a: int, b: int| #![trigger new_e.holes@[a], new_e.holes@[b]]
            0 <= a < b < new_e.holes@.len()
            implies new_e.holes@[a].end < new_e.holes@[b].start by {
            if a < merged_idx && b < merged_idx {
                assert(old_e.holes@[a].end < old_e.holes@[b].start);
            } else if a < merged_idx && b == merged_idx {
                if merge_left {
                    assert(old_e.holes@[a].end < old_e.holes@[i - 1].start);
                } else if a == i - 1 {
                    assert(old_e.holes@[a].end != orig_start);
                } else {
                    assert(old_e.holes@[a].end < old_e.holes@[i - 1].start);
                }
            } else if a < merged_idx && b > merged_idx {
                let ob = b + right_shift - left_shift;
                assert(old_e.holes@[a].end < old_e.holes@[ob].start);
            } else if a == merged_idx && b > merged_idx {
                let ob = b + right_shift - left_shift;
                if merge_right {
                    assert(old_e.holes@[i].end < old_e.holes@[ob].start);
                } else if ob == i {
                    assert(old_e.holes@[ob].start != orig_end);
                } else {
                    assert(old_e.holes@[i].end < old_e.holes@[ob].start);
                }
            } else {
                let oa = a + right_shift - left_shift;
                let ob = b + right_shift - left_shift;
                assert(old_e.holes@[oa].end < old_e.holes@[ob].start);
            }
        };
        lemma_release_middle_from_map_bytes(
            old_e, new_e, orig_start, orig_end, i,
            merge_left, merge_right, merged_idx, merged_start, merged_end,
            right_shift, left_shift, size,
        );
    }

    proof fn lemma_release_middle_from_map_bytes(
        old_e: Entry,
        new_e: Entry,
        orig_start: usize,
        orig_end: usize,
        i: int,
        merge_left: bool,
        merge_right: bool,
        merged_idx: int,
        merged_start: usize,
        merged_end: usize,
        right_shift: int,
        left_shift: int,
        size: usize,
    )
        requires
            old_e.wf(size),
            new_e.wf(size),
            orig_start < orig_end && orig_end < old_e.tail,
            0 <= i <= old_e.holes@.len(),
            merge_right <==> (i < old_e.holes@.len() && old_e.holes@[i].start == orig_end),
            merged_end == (if merge_right { old_e.holes@[i].end } else { orig_end }),
            merge_left <==> (i > 0 && old_e.holes@[i - 1].end == orig_start),
            merged_idx == (if merge_left { i - 1 } else { i }),
            merged_start == (if merge_left { old_e.holes@[i - 1].start } else { orig_start }),
            right_shift == (if merge_right { 1int } else { 0int }),
            left_shift == (if merge_left { 0int } else { 1int }),
            new_e.tail == old_e.tail,
            new_e.holes@.len() == old_e.holes@.len() - right_shift + left_shift,
            new_e.holes@[merged_idx] == (Hole { start: merged_start, end: merged_end }),
            forall|k: int| #![trigger new_e.holes@[k]] 0 <= k < merged_idx ==> new_e.holes@[k] == old_e.holes@[k],
            forall|k: int| #![trigger new_e.holes@[k]] merged_idx < k < new_e.holes@.len()
                ==> new_e.holes@[k] == old_e.holes@[k + right_shift - left_shift],
        ensures
            new_e.free_bytes(size) =~= old_e.free_bytes(size)
                .union(set_int_range(orig_start as int, orig_end as int)),
    {
        let range = set_int_range(orig_start as int, orig_end as int);
        assert forall|b: int| new_e.free_bytes(size).contains(b)
            <==> old_e.free_bytes(size).union(range).contains(b) by {
            if new_e.free_bytes(size).contains(b) {
                if new_e.tail <= b && b < size {
                } else {
                    let k = choose|k: int| #![trigger new_e.holes@[k]] 0 <= k < new_e.holes@.len()
                        && new_e.holes@[k].start <= b && b < new_e.holes@[k].end;
                    if k == merged_idx {
                        if b < orig_start {
                            assert(old_e.holes@[i - 1].start <= b && b < old_e.holes@[i - 1].end);
                        } else if b < orig_end {
                            assert(range.contains(b));
                        } else {
                            assert(old_e.holes@[i].start <= b && b < old_e.holes@[i].end);
                        }
                    } else if k < merged_idx {
                        assert(old_e.holes@[k] == new_e.holes@[k]);
                    } else {
                        let ok = k + right_shift - left_shift;
                        assert(old_e.holes@[ok] == new_e.holes@[k]);
                    }
                }
            }
            if old_e.free_bytes(size).contains(b) {
                if old_e.tail <= b && b < size {
                } else {
                    let ok = choose|ok: int| #![trigger old_e.holes@[ok]] 0 <= ok < old_e.holes@.len()
                        && old_e.holes@[ok].start <= b && b < old_e.holes@[ok].end;
                    if merge_left && ok == i - 1 {
                        assert(new_e.holes@[merged_idx].start <= b && b < new_e.holes@[merged_idx].end);
                    } else if merge_right && ok == i {
                        assert(new_e.holes@[merged_idx].start <= b && b < new_e.holes@[merged_idx].end);
                    } else if ok < i {
                        assert(new_e.holes@[ok] == old_e.holes@[ok]);
                    } else {
                        let k = ok - right_shift + left_shift;
                        assert(new_e.holes@[k] == old_e.holes@[ok]);
                    }
                }
            }
            if range.contains(b) {
                assert(new_e.holes@[merged_idx].start <= b && b < new_e.holes@[merged_idx].end);
            }
        };
    }
}

dual_verus! {
    impl Entry {
        pub fn new(next: u16) -> (res: Self)
            ensures {
                forall|size: usize| size > 0 ==> res.wf(size),
                res.tail == 0,
                res.last_hole_end == 0,
                res.holes@.len() == 0,
                res.next == next,
                res.prev == END,
            }
        {
            Entry {
                tail: 0,
                last_hole_end: 0,
                holes: Vec::new(),
                next,
                prev: END,
            }
        }

        pub fn exhausted(&self, size: usize) -> (res: bool)
            requires { self.wf(size), }
            ensures {
                res == self.is_exhausted_spec(size),
                res <==> self.free_bytes(size) =~= Set::empty(),
            }
        {
            proof { self.lemma_exhausted_iff_no_free(size); }
            self.tail == size && self.last_hole_end == 0
        }
    }
}

dual_verus! {
    impl Entry {
        #[allow(unused_variables)]
        pub fn reserve_hole(&mut self, len: usize, size: usize) -> (res: Option<usize>)
            requires {
                old(self).wf(size),
                0 < len && len <= size,
            }
            ensures {
                final(self).wf(size),
                final(self).next == old(self).next,
                final(self).prev == old(self).prev,
                match res {
                    Some(start) => {
                        start + len <= size
                        && set_int_range(start as int, (start + len) as int)
                            .subset_of(old(self).free_bytes(size))
                        && final(self).free_bytes(size) =~= old(self).free_bytes(size)
                            .difference(set_int_range(start as int, (start + len) as int))
                    }
                    None => *final(self) == *old(self),
                }
            }
        {
            let mut i: usize = 0;
            let n = self.holes.len();
            while i < n
                invariant {
                    self.wf(size),
                    *self == *old(self),
                    n == self.holes@.len(),
                    i <= n,
                    0 < len && len <= size,
                }
                decreases { n - i, }
            {
                let h = self.holes[i];
                if h.end - h.start >= len {
                    let start = h.start;
                    let new_start = start + len;
                    if new_start == h.end {
                        self.holes.remove(i);
                        let new_len = self.holes.len();
                        if new_len == 0 {
                            self.last_hole_end = 0;
                        } else {
                            self.last_hole_end = self.holes[new_len - 1].end;
                        }
                        proof {
                            lemma_reserve_hole_remove(*old(self), *self, i as int, len, size);
                        }
                    } else {
                        self.holes[i] = Hole { start: new_start, end: h.end };
                        proof {
                            lemma_reserve_hole_shrink(*old(self), *self, i as int, len, size);
                        }
                    }
                    return Some(start);
                }
                i = i + 1;
            }
            None
        }
    }
}

dual_verus! {
    impl Entry {
        pub fn reserve(&mut self, len: usize, size: usize) -> (res: Option<usize>)
            requires {
                old(self).wf(size),
                0 < len && len <= size,
            }
            ensures {
                final(self).wf(size),
                final(self).next == old(self).next,
                final(self).prev == old(self).prev,
                match res {
                    Some(start) => {
                        start + len <= size
                        && set_int_range(start as int, (start + len) as int)
                            .subset_of(old(self).free_bytes(size))
                        && final(self).free_bytes(size) =~= old(self).free_bytes(size)
                            .difference(set_int_range(start as int, (start + len) as int))
                    }
                    None => *final(self) == *old(self),
                }
            }
        {
            if self.last_hole_end != 0 {
                if let Some(start) = self.reserve_hole(len, size) {
                    return Some(start);
                }
            }
            let tail = self.tail;
            if len > size - tail {
                return None;
            }
            self.tail = tail + len;
            proof {
                let range = set_int_range(tail as int, (tail + len) as int);
                assert forall|b: int| self.free_bytes(size).contains(b)
                    <==> old(self).free_bytes(size).difference(range).contains(b) by {
                    if self.free_bytes(size).contains(b) {
                        if self.tail <= b && b < size {
                        } else {
                            let k = choose|k: int| #![trigger self.holes@[k]] 0 <= k < self.holes@.len()
                                && self.holes@[k].start <= b && b < self.holes@[k].end;
                            assert(self.holes@[k].end < tail);
                        }
                    }
                    if old(self).free_bytes(size).contains(b) && !range.contains(b) {
                        if old(self).tail <= b && b < size {
                            assert(b >= tail + len);
                        } else {
                            let k = choose|k: int| #![trigger old(self).holes@[k]] 0 <= k < old(self).holes@.len()
                                && old(self).holes@[k].start <= b && b < old(self).holes@[k].end;
                            assert(self.holes@[k] == old(self).holes@[k]);
                        }
                    }
                };
            }
            Some(tail)
        }
    }
}

dual_verus! {
    impl Entry {
        #[allow(unused_variables)]
        pub fn release(&mut self, mut start: usize, mut end: usize, size: usize)
            requires {
                old(self).wf(size),
                start < end && end <= size,
                set_int_range(start as int, end as int).disjoint(old(self).free_bytes(size)),
            }
            ensures {
                final(self).wf(size),
                final(self).next == old(self).next,
                final(self).prev == old(self).prev,
                final(self).free_bytes(size) =~= old(self).free_bytes(size)
                    .union(set_int_range(start as int, end as int)),
            }
        {
            let orig_start = start;
            let orig_end = end;
            if end == self.tail {
                if start != 0 && start == self.last_hole_end {
                    proof { assert(self.holes@.len() > 0); }
                    let popped = self.holes.pop().unwrap();
                    start = popped.start;
                    let new_len = self.holes.len();
                    if new_len == 0 {
                        self.last_hole_end = 0;
                    } else {
                        self.last_hole_end = self.holes[new_len - 1].end;
                    }
                }
                self.tail = start;
                proof {
                    lemma_release_tail(*old(self), *self, orig_start, orig_end, size);
                }
            } else {
                proof {
                    let range = set_int_range(orig_start as int, orig_end as int);
                    if orig_end > self.tail {
                        let b = if orig_start <= self.tail { self.tail as int } else { orig_start as int };
                        assert(old(self).free_bytes(size).contains(b));
                        assert(range.contains(b));
                        assert(false);
                    }
                    assert(orig_end < self.tail);
                }
                let n = self.holes.len();
                let mut i: usize = 0;
                while i < n && self.holes[i].start < start
                    invariant {
                        self.wf(size),
                        *self == *old(self),
                        n == self.holes@.len(),
                        i <= n,
                        forall|k: int| #![trigger self.holes@[k]] 0 <= k < i ==> self.holes@[k].start < start,
                    }
                    decreases { n - i, }
                {
                    i = i + 1;
                }
                proof {
                    let range = set_int_range(orig_start as int, orig_end as int);
                    assert forall|k: int| #![trigger old(self).holes@[k]] 0 <= k < i
                        implies old(self).holes@[k].end <= orig_start by {
                        if old(self).holes@[k].end > orig_start {
                            assert(old(self).free_bytes(size).contains(orig_start as int));
                            assert(range.contains(orig_start as int));
                            assert(false);
                        }
                    };
                    assert forall|k: int| #![trigger old(self).holes@[k]] i <= k < old(self).holes@.len()
                        implies orig_end <= old(self).holes@[k].start by {
                        if k > i as int {
                            assert(old(self).holes@[i as int].end < old(self).holes@[k].start);
                        }
                        if old(self).holes@[k].start < orig_end {
                            let b = old(self).holes@[k].start as int;
                            assert(old(self).free_bytes(size).contains(b));
                            assert(range.contains(b));
                            assert(false);
                        }
                    };
                }
                let merge_right = i < self.holes.len() && self.holes[i].start == end;
                if merge_right {
                    end = self.holes.remove(i).end;
                }
                let merge_left = i > 0 && self.holes[i - 1].end == start;
                if merge_left {
                    let prev_start = self.holes[i - 1].start;
                    self.holes[i - 1] = Hole { start: prev_start, end };
                } else {
                    self.holes.insert(i, Hole { start, end });
                }
                let new_len = self.holes.len();
                self.last_hole_end = self.holes[new_len - 1].end;
                proof {
                    lemma_release_middle(
                        *old(self),
                        *self,
                        orig_start,
                        orig_end,
                        i as int,
                        merge_left,
                        merge_right,
                        end,
                        size,
                    );
                }
            }
        }
    }
}

dual_verus! {
    /// Core multi-entry sub-allocator with intrusive `whole` (singly-linked stack)
    /// and `partial` (doubly-linked) free lists.
    pub struct PoolCore {
        pub size: usize,
        pub free: Vec<Entry>,
        pub whole: u16,
        pub partial: u16,
        #[cfg(verus_keep_ghost)]
        pub whole_list: Ghost<Seq<u16>>,
        #[cfg(verus_keep_ghost)]
        pub partial_list: Ghost<Seq<u16>>,
    }
}

verus_only! {
    impl PoolCore {
        #[verifier::opaque]
        pub open spec fn entries_wf(&self) -> bool {
            self.size > 0
            && 0 < self.free@.len() && self.free@.len() <= END as int
            && (forall|i: int| #![trigger self.free@[i]] 0 <= i < self.free@.len() ==>
                self.free@[i].wf(self.size))
        }

        #[verifier::opaque]
        pub open spec fn whole_list_wf(&self) -> bool {
            self.whole_list@.no_duplicates()
            && (forall|k: int| #![trigger self.whole_list@[k]] 0 <= k < self.whole_list@.len() ==>
                (self.whole_list@[k] as int) < self.free@.len())
            && (if self.whole_list@.len() == 0 {
                self.whole == END
            } else {
                self.whole == self.whole_list@[0]
            })
            && (forall|k: int| #![trigger self.free@[self.whole_list@[k] as int]] 0 <= k < self.whole_list@.len() ==>
                self.free@[self.whole_list@[k] as int].next == (
                    if k + 1 < self.whole_list@.len() { self.whole_list@[k + 1] } else { END }
                ))
        }

        #[verifier::opaque]
        pub open spec fn partial_list_wf(&self) -> bool {
            self.partial_list@.no_duplicates()
            && (forall|k: int| #![trigger self.partial_list@[k]] 0 <= k < self.partial_list@.len() ==>
                (self.partial_list@[k] as int) < self.free@.len())
            && (if self.partial_list@.len() == 0 {
                self.partial == END
            } else {
                self.partial == self.partial_list@[0]
            })
            && (forall|k: int| #![trigger self.free@[self.partial_list@[k] as int]] 0 <= k < self.partial_list@.len() ==> (
                self.free@[self.partial_list@[k] as int].prev == (
                    if k == 0 { END } else { self.partial_list@[k - 1] }
                )
                && self.free@[self.partial_list@[k] as int].next == (
                    if k + 1 < self.partial_list@.len() { self.partial_list@[k + 1] } else { END }
                )
            ))
        }

        #[verifier::opaque]
        pub open spec fn list_membership_wf(&self) -> bool {
            forall|id: u16| #![trigger self.free@[id as int]] (id as int) < self.free@.len() ==> (
                (self.whole_list@.contains(id) <==> self.free@[id as int].is_whole_spec())
                && (self.partial_list@.contains(id) <==> self.free@[id as int].is_partial_spec(self.size))
            )
        }

        pub open spec fn wf(&self) -> bool {
            self.entries_wf()
            && self.whole_list_wf()
            && self.partial_list_wf()
            && self.list_membership_wf()
        }

        pub open spec fn entry_free_bytes(&self, id: int) -> Set<int> {
            self.free@[id].free_bytes(self.size)
        }

        pub proof fn lemma_entry_free_bytes_eq(a: Entry, b: Entry, size: usize)
            requires
                a.tail == b.tail,
                a.holes@ == b.holes@,
            ensures
                a.free_bytes(size) == b.free_bytes(size),
        {
            assert(a.free_bytes(size) =~= b.free_bytes(size));
        }

        pub open spec fn entry_leased_bytes(&self, id: int) -> Set<int> {
            self.free@[id].leased_bytes(self.size)
        }

        pub open spec fn same_state(&self, other: &Self) -> bool {
            self.size == other.size
            && self.free@ == other.free@
            && self.whole == other.whole
            && self.partial == other.partial
            && self.whole_list@ == other.whole_list@
            && self.partial_list@ == other.partial_list@
        }

        /// Proof that `whole_list` and `partial_list` are always disjoint, and an entry
        /// belongs to neither list iff it is completely exhausted.
        pub proof fn lemma_lists_disjoint_and_exhaustive(&self, id: u16)
            requires
                self.wf(),
                (id as int) < self.free@.len(),
            ensures
                !(self.whole_list@.contains(id) && self.partial_list@.contains(id)),
                (!self.whole_list@.contains(id) && !self.partial_list@.contains(id))
                    <==> self.free@[id as int].is_exhausted_spec(self.size),
                self.whole_list@.contains(id) <==> self.free@[id as int].is_whole_spec(),
                self.partial_list@.contains(id) <==> self.free@[id as int].is_partial_spec(self.size),
        {
            reveal(PoolCore::entries_wf);
            reveal(PoolCore::list_membership_wf);
            assert(self.free@[id as int].wf(self.size));
        }
    }
}

dual_verus! {
    impl PoolCore {
        pub fn new(count: u16, size: usize) -> (res: Self)
            requires {
                count > 0,
                size > 0,
            }
            ensures {
                res.wf(),
                res.size == size,
                res.free@.len() == count as int,
                forall|id: int| #![trigger res.free@[id]] 0 <= id < count as int ==>
                    res.entry_free_bytes(id) =~= set_int_range(0, size as int),
            }
        {
            let mut free: Vec<Entry> = Vec::with_capacity(count as usize);
            #[cfg(verus_keep_ghost)]
            let mut wlist: Ghost<Seq<u16>> = Ghost(Seq::empty());
            let mut id: u16 = 0;
            while id < count
                invariant {
                    count > 0,
                    size > 0,
                    id <= count,
                    free@.len() == id as int,
                    wlist@.len() == id as int,
                    forall|k: int| #![trigger free@[k]] 0 <= k < id as int ==> (
                        free@[k].wf(size)
                        && free@[k].tail == 0
                        && free@[k].last_hole_end == 0
                        && free@[k].holes@.len() == 0
                        && free@[k].prev == END
                        && free@[k].next == (if k + 1 == count as int { END } else { (k + 1) as u16 })
                    ),
                    forall|k: int| #![trigger wlist@[k]] 0 <= k < id as int ==> wlist@[k] == k as u16,
                }
                decreases { count - id, }
            {
                let next = if id + 1 == count { END } else { id + 1 };
                free.push(Entry::new(next));
                proof {
                    wlist@ = wlist@.push(id);
                }
                id = id + 1;
            }
            let res = PoolCore {
                size,
                free,
                whole: 0,
                partial: END,
                #[cfg(verus_keep_ghost)]
                whole_list: wlist,
                #[cfg(verus_keep_ghost)]
                partial_list: Ghost(Seq::empty()),
            };
            proof {
                reveal(PoolCore::entries_wf);
                reveal(PoolCore::whole_list_wf);
                reveal(PoolCore::partial_list_wf);
                reveal(PoolCore::list_membership_wf);
                assert(res.whole_list@.no_duplicates()) by {
                    assert forall|a: int, b: int| 0 <= a < b < res.whole_list@.len()
                        implies res.whole_list@[a] != res.whole_list@[b] by {
                        assert(res.whole_list@[a] == a as u16);
                        assert(res.whole_list@[b] == b as u16);
                    };
                };
                assert(res.list_membership_wf()) by {
                    assert forall|eid: u16| #![trigger res.free@[eid as int]] (eid as int) < res.free@.len()
                        implies (
                            (res.whole_list@.contains(eid) <==> res.free@[eid as int].is_whole_spec())
                            && (res.partial_list@.contains(eid) <==> res.free@[eid as int].is_partial_spec(res.size))
                        ) by {
                        assert(res.whole_list@[eid as int] == eid);
                    };
                };
                assert forall|eid: int| #![trigger res.free@[eid]] 0 <= eid < count as int
                    implies res.entry_free_bytes(eid) =~= set_int_range(0, size as int) by {
                    res.free@[eid].lemma_whole_iff_all_free(size);
                };
            }
            res
        }

        pub fn entry_count(&self) -> (res: usize)
            ensures { res == self.free@.len(), }
        {
            self.free.len()
        }
    }
}

dual_verus! {
    impl PoolCore {
        fn unlink_partial(&mut self, id: u16)
            requires {
                old(self).entries_wf(),
                old(self).whole_list_wf(),
                old(self).partial_list_wf(),
                (id as int) < old(self).free@.len(),
                old(self).partial_list@.contains(id),
                forall|x: u16| !(old(self).whole_list@.contains(x) && old(self).partial_list@.contains(x)),
            }
            ensures {
                final(self).size == old(self).size,
                final(self).free@.len() == old(self).free@.len(),
                final(self).entries_wf(),
                final(self).whole == old(self).whole,
                final(self).whole_list@ == old(self).whole_list@,
                final(self).whole_list_wf(),
                final(self).partial_list_wf(),
                forall|j: int| #![trigger final(self).free@[j]] 0 <= j < final(self).free@.len() ==> (
                    final(self).free@[j].tail == old(self).free@[j].tail
                    && final(self).free@[j].last_hole_end == old(self).free@[j].last_hole_end
                    && final(self).free@[j].holes@ == old(self).free@[j].holes@
                ),
                forall|x: u16| final(self).partial_list@.contains(x)
                    <==> (old(self).partial_list@.contains(x) && x != id),
            }
        {
            #[cfg(verus_keep_ghost)]
            let mut pos: Ghost<int> = Ghost(0);
            proof {
                reveal(PoolCore::entries_wf);
                reveal(PoolCore::partial_list_wf);
                pos@ = choose|k: int| #![trigger old(self).partial_list@[k]]
                    0 <= k < old(self).partial_list@.len() && old(self).partial_list@[k] == id;
            }
            let next = self.free[id as usize].next;
            let prev = self.free[id as usize].prev;
            if prev == END {
                self.partial = next;
            } else {
                proof {
                    assert(pos@ > 0);
                    assert(prev == old(self).partial_list@[pos@ - 1]);
                    assert((prev as int) < old(self).free@.len());
                }
                self.free[prev as usize].next = next;
            }
            if next != END {
                proof {
                    assert(pos@ + 1 < old(self).partial_list@.len());
                    assert(next == old(self).partial_list@[pos@ + 1]);
                    assert((next as int) < old(self).free@.len());
                }
                self.free[next as usize].prev = prev;
            }
            proof {
                self.partial_list@ = old(self).partial_list@.remove(pos@);
                assert(self.entries_wf()) by {
                    reveal(PoolCore::entries_wf);
                    assert forall|j: int| #![trigger self.free@[j]] 0 <= j < self.free@.len()
                        implies self.free@[j].wf(self.size) by {
                        assert(old(self).free@[j].wf(old(self).size));
                    };
                };
                let pl = self.partial_list@;
                let opl = old(self).partial_list@;
                assert(pl.no_duplicates()) by {
                    assert forall|a: int, b: int| 0 <= a < b < pl.len()
                        implies pl[a] != pl[b] by {
                        let oa = if a < pos@ { a } else { a + 1 };
                        let ob = if b < pos@ { b } else { b + 1 };
                        assert(pl[a] == opl[oa]);
                        assert(pl[b] == opl[ob]);
                    };
                };
                assert(self.partial_list_wf()) by {
                    assert forall|k: int| #![trigger pl[k]] 0 <= k < pl.len()
                        implies (pl[k] as int) < self.free@.len() by {
                        let ok = if k < pos@ { k } else { k + 1 };
                        assert(pl[k] == opl[ok]);
                    };
                    assert forall|k: int| #![trigger self.free@[pl[k] as int]] 0 <= k < pl.len()
                        implies (
                            self.free@[pl[k] as int].prev == (if k == 0 { END } else { pl[k - 1] })
                            && self.free@[pl[k] as int].next == (if k + 1 < pl.len() { pl[k + 1] } else { END })
                        ) by {
                        let ok = if k < pos@ { k } else { k + 1 };
                        assert(pl[k] == opl[ok]);
                        assert(old(self).free@[opl[ok] as int].prev == (if ok == 0 { END } else { opl[ok - 1] }));
                        assert(old(self).free@[opl[ok] as int].next == (if ok + 1 < opl.len() { opl[ok + 1] } else { END }));
                        assert(pl[k] != id);
                        if prev != END && pl[k] == prev {
                            assert(ok == pos@ - 1);
                            assert(k == pos@ - 1);
                        }
                        if next != END && pl[k] == next {
                            assert(ok == pos@ + 1);
                            assert(k == pos@);
                        }
                    };
                };
                assert(self.whole_list_wf()) by {
                    reveal(PoolCore::whole_list_wf);
                    assert forall|k: int| #![trigger self.whole_list@[k]] 0 <= k < self.whole_list@.len()
                        implies self.free@[self.whole_list@[k] as int].next == (
                            if k + 1 < self.whole_list@.len() { self.whole_list@[k + 1] } else { END }
                        ) by {
                        let wid = self.whole_list@[k];
                        assert(wid != id);
                        if prev != END {
                            assert(opl.contains(prev));
                            assert(wid != prev);
                        }
                    };
                };
                assert forall|x: u16| pl.contains(x) <==> (opl.contains(x) && x != id) by {
                    if pl.contains(x) {
                        let k = choose|k: int| 0 <= k < pl.len() && pl[k] == x;
                        let ok = if k < pos@ { k } else { k + 1 };
                        assert(opl[ok] == x);
                        assert(ok != pos@);
                        assert(x != id);
                    }
                    if opl.contains(x) && x != id {
                        let ok = choose|ok: int| 0 <= ok < opl.len() && opl[ok] == x;
                        assert(ok != pos@);
                        let k = if ok < pos@ { ok } else { ok - 1 };
                        assert(pl[k] == x);
                    }
                };
            }
        }
    }
}

dual_verus! {
    impl PoolCore {
        fn add_partial(&mut self, id: u16)
            requires {
                old(self).entries_wf(),
                old(self).whole_list_wf(),
                old(self).partial_list_wf(),
                (id as int) < old(self).free@.len(),
                !old(self).partial_list@.contains(id),
                !old(self).whole_list@.contains(id),
                forall|x: u16| !(old(self).whole_list@.contains(x) && old(self).partial_list@.contains(x)),
            }
            ensures {
                final(self).size == old(self).size,
                final(self).free@.len() == old(self).free@.len(),
                final(self).entries_wf(),
                final(self).whole == old(self).whole,
                final(self).whole_list@ == old(self).whole_list@,
                final(self).whole_list_wf(),
                final(self).partial_list_wf(),
                forall|j: int| #![trigger final(self).free@[j]] 0 <= j < final(self).free@.len() ==> (
                    final(self).free@[j].tail == old(self).free@[j].tail
                    && final(self).free@[j].last_hole_end == old(self).free@[j].last_hole_end
                    && final(self).free@[j].holes@ == old(self).free@[j].holes@
                ),
                forall|x: u16| final(self).partial_list@.contains(x)
                    <==> (old(self).partial_list@.contains(x) || x == id),
            }
        {
            proof { reveal(PoolCore::entries_wf); }
            let next = self.partial;
            self.partial = id;
            self.free[id as usize].next = next;
            self.free[id as usize].prev = END;
            if next != END {
                proof {
                    reveal(PoolCore::partial_list_wf);
                    assert(old(self).partial_list@.len() > 0);
                    assert(next == old(self).partial_list@[0]);
                    assert((next as int) < old(self).free@.len());
                    assert(next != id);
                }
                self.free[next as usize].prev = id;
            }
            proof {
                reveal(PoolCore::partial_list_wf);
                reveal(PoolCore::whole_list_wf);
                self.partial_list@ = seq![id].add(old(self).partial_list@);
                let pl = self.partial_list@;
                let opl = old(self).partial_list@;
                assert(pl.no_duplicates()) by {
                    assert forall|a: int, b: int| 0 <= a < b < pl.len()
                        implies pl[a] != pl[b] by {
                        if a == 0 {
                            assert(pl[0] == id);
                            assert(pl[b] == opl[b - 1]);
                            assert(opl.contains(opl[b - 1]));
                        } else {
                            assert(pl[a] == opl[a - 1]);
                            assert(pl[b] == opl[b - 1]);
                        }
                    };
                };
                assert(self.whole_list_wf()) by {
                    assert forall|k: int| #![trigger self.whole_list@[k]] 0 <= k < self.whole_list@.len()
                        implies self.free@[self.whole_list@[k] as int].next == (
                            if k + 1 < self.whole_list@.len() { self.whole_list@[k + 1] } else { END }
                        ) by {
                        let wid = self.whole_list@[k];
                        assert(wid != id);
                    };
                };
                assert forall|x: u16| pl.contains(x) <==> (opl.contains(x) || x == id) by {
                    if pl.contains(x) {
                        let k = choose|k: int| 0 <= k < pl.len() && pl[k] == x;
                        if k == 0 {
                            assert(x == id);
                        } else {
                            assert(opl[k - 1] == x);
                        }
                    }
                    if x == id {
                        assert(pl[0] == id);
                    } else if opl.contains(x) {
                        let ok = choose|ok: int| 0 <= ok < opl.len() && opl[ok] == x;
                        assert(pl[ok + 1] == x);
                    }
                };
            }
        }
    }
}

dual_verus! {
    impl PoolCore {
        fn mark_ready(&mut self, id: u16, was_exhausted: bool, is_whole: bool)
            requires {
                old(self).entries_wf(),
                old(self).whole_list_wf(),
                old(self).partial_list_wf(),
                (id as int) < old(self).free@.len(),
                forall|x: u16| !(old(self).whole_list@.contains(x) && old(self).partial_list@.contains(x)),
                !old(self).whole_list@.contains(id),
                old(self).partial_list@.contains(id) <==> !was_exhausted,
                is_whole <==> old(self).free@[id as int].is_whole_spec(),
                !old(self).free@[id as int].is_exhausted_spec(old(self).size),
                forall|other: u16| #![trigger old(self).free@[other as int]]
                    (other as int) < old(self).free@.len() && other != id ==> (
                        (old(self).whole_list@.contains(other) <==> old(self).free@[other as int].is_whole_spec())
                        && (old(self).partial_list@.contains(other) <==> old(self).free@[other as int].is_partial_spec(old(self).size))
                    ),
            }
            ensures {
                final(self).wf(),
                final(self).size == old(self).size,
                final(self).free@.len() == old(self).free@.len(),
                forall|j: int| #![trigger final(self).free@[j]] 0 <= j < final(self).free@.len() ==> (
                    final(self).free@[j].tail == old(self).free@[j].tail
                    && final(self).free@[j].last_hole_end == old(self).free@[j].last_hole_end
                    && final(self).free@[j].holes@ == old(self).free@[j].holes@
                ),
            }
        {
            proof { reveal(PoolCore::entries_wf); }
            if is_whole {
                if !was_exhausted {
                    self.unlink_partial(id);
                }
                let old_whole = self.whole;
                self.whole = id;
                self.free[id as usize].next = old_whole;
                proof {
                    reveal(PoolCore::whole_list_wf);
                    reveal(PoolCore::partial_list_wf);
                    reveal(PoolCore::list_membership_wf);
                    let ow = self.whole_list@;
                    self.whole_list@ = seq![id].add(ow);
                    let wl = self.whole_list@;
                    assert(wl.no_duplicates()) by {
                        assert forall|a: int, b: int| 0 <= a < b < wl.len()
                            implies wl[a] != wl[b] by {
                            if a == 0 {
                                assert(wl[b] == ow[b - 1]);
                                assert(ow.contains(ow[b - 1]));
                            } else {
                                assert(wl[a] == ow[a - 1]);
                                assert(wl[b] == ow[b - 1]);
                            }
                        };
                    };
                    assert(self.whole_list_wf()) by {
                        assert forall|k: int| #![trigger wl[k]] 0 <= k < wl.len()
                            implies (
                                (wl[k] as int) < self.free@.len()
                                && self.free@[wl[k] as int].next == (if k + 1 < wl.len() { wl[k + 1] } else { END })
                            ) by {
                            if k == 0 {
                                assert(wl[0] == id);
                                if wl.len() > 1 {
                                    assert(wl[1] == ow[0]);
                                    assert(old_whole == ow[0]);
                                } else {
                                    assert(old_whole == END);
                                }
                            } else {
                                assert(wl[k] == ow[k - 1]);
                                assert(wl[k] != id);
                            }
                        };
                    };
                    assert(self.partial_list_wf()) by {
                        assert forall|k: int| #![trigger self.partial_list@[k]] 0 <= k < self.partial_list@.len()
                            implies self.free@[self.partial_list@[k] as int].next == (
                                if k + 1 < self.partial_list@.len() { self.partial_list@[k + 1] } else { END }
                            ) by {
                            assert(self.partial_list@[k] != id);
                        };
                    };
                    assert forall|x: u16| wl.contains(x) <==> (ow.contains(x) || x == id) by {
                        if wl.contains(x) {
                            let k = choose|k: int| 0 <= k < wl.len() && wl[k] == x;
                            if k == 0 { assert(x == id); } else { assert(ow[k - 1] == x); }
                        }
                        if x == id {
                            assert(wl[0] == id);
                        } else if ow.contains(x) {
                            let ok = choose|ok: int| 0 <= ok < ow.len() && ow[ok] == x;
                            assert(wl[ok + 1] == x);
                        }
                    };
                }
            } else if was_exhausted {
                self.add_partial(id);
                proof { reveal(PoolCore::list_membership_wf); }
            } else {
                proof { reveal(PoolCore::list_membership_wf); }
            }
        }
    }
}

dual_verus! {
    impl PoolCore {
        /// Reserve `len` contiguous bytes in one entry, preferring partial entries
        /// when `len < size` and falling back to a whole entry.
        pub fn reserve(&mut self, len: usize) -> (res: Option<(u16, usize)>)
            requires {
                old(self).wf(),
                0 < len && len <= old(self).size,
            }
            ensures {
                final(self).wf(),
                final(self).size == old(self).size,
                final(self).free@.len() == old(self).free@.len(),
                match res {
                    Some((id, start)) => {
                        (id as int) < final(self).free@.len()
                        && start + len <= final(self).size
                        && set_int_range(start as int, (start + len) as int)
                            .subset_of(old(self).entry_free_bytes(id as int))
                        && final(self).entry_free_bytes(id as int) =~= old(self).entry_free_bytes(id as int)
                            .difference(set_int_range(start as int, (start + len) as int))
                        && (forall|other: int| #![trigger final(self).free@[other]]
                            0 <= other < final(self).free@.len() && other != id as int ==>
                            final(self).entry_free_bytes(other) == old(self).entry_free_bytes(other))
                    }
                    None => final(self).same_state(old(self)),
                }
            }
        {
            proof { reveal(PoolCore::entries_wf); }
            let size = self.size;
            if len != size {
                proof { reveal(PoolCore::partial_list_wf); }
                let mut id = self.partial;
                #[cfg(verus_keep_ghost)]
                let mut k: Ghost<int> = Ghost(0);
                while id != END
                    invariant {
                        old(self).wf(),
                        self.wf(),
                        self.same_state(old(self)),
                        size == self.size,
                        0 < len && len < size,
                        0 <= k@ <= self.partial_list@.len(),
                        if id == END {
                            k@ == self.partial_list@.len()
                        } else {
                            k@ < self.partial_list@.len() && id == self.partial_list@[k@] && (id as int) < self.free@.len()
                        },
                    }
                    decreases { self.partial_list@.len() - k@, }
                {
                    proof { reveal(PoolCore::entries_wf); }
                    let mut entry = Entry::new(END);
                    std::mem::swap(&mut self.free[id as usize], &mut entry);
                    let got = entry.reserve(len, size);
                    std::mem::swap(&mut self.free[id as usize], &mut entry);
                    if let Some(start) = got {
                        proof {
                            assert(self.entries_wf()) by {
                                reveal(PoolCore::entries_wf);
                            };
                            assert(self.whole_list_wf()) by {
                                reveal(PoolCore::whole_list_wf);
                            };
                            assert(self.partial_list_wf()) by {
                                reveal(PoolCore::partial_list_wf);
                            };
                        }
                        if self.free[id as usize].exhausted(size) {
                            proof {
                                assert(self.partial_list@.contains(id));
                                assert forall|x: u16| !(self.whole_list@.contains(x) && self.partial_list@.contains(x)) by {
                                    reveal(PoolCore::whole_list_wf);
                                    if self.whole_list@.contains(x) {
                                        let idx = choose|idx: int| #![trigger self.whole_list@[idx]] 0 <= idx < self.whole_list@.len() && self.whole_list@[idx] == x;
                                        assert((x as int) < self.free@.len());
                                        old(self).lemma_lists_disjoint_and_exhaustive(x);
                                    }
                                };
                            }
                            self.unlink_partial(id);
                        }
                        proof {
                            assert forall|j: int| #![trigger self.free@[j]] 0 <= j < self.free@.len() && j != id as int
                                implies self.entry_free_bytes(j) == old(self).entry_free_bytes(j) by {
                                PoolCore::lemma_entry_free_bytes_eq(self.free@[j], old(self).free@[j], size);
                            };
                            PoolCore::lemma_entry_free_bytes_eq(self.free@[id as int], self.free@[id as int], size);
                            reveal(PoolCore::whole_list_wf);
                            reveal(PoolCore::partial_list_wf);
                            assert(self.list_membership_wf()) by {
                                reveal(PoolCore::list_membership_wf);
                                assert forall|other: u16| #![trigger self.free@[other as int]]
                                    (other as int) < self.free@.len() implies (
                                        (self.whole_list@.contains(other) <==> self.free@[other as int].is_whole_spec())
                                        && (self.partial_list@.contains(other) <==> self.free@[other as int].is_partial_spec(self.size))
                                    ) by {
                                    if other == id {
                                        // Since old entry had tail > 0 and reserve never decreases tail,
                                        // new entry has tail > 0 (not whole).
                                        // Wait: reserve_hole doesn't change tail, tail reserve increases tail!
                                        if self.free@[id as int].tail == 0 {
                                            self.free@[id as int].lemma_whole_iff_all_free(size);
                                            assert(self.entry_free_bytes(id as int).contains(start as int));
                                            assert(false);
                                        }
                                    }
                                };
                            };
                        }
                        return Some((id, start));
                    }
                    proof {
                        assert(self.free@ =~= old(self).free@);
                        assert(self.same_state(old(self)));
                        reveal(PoolCore::entries_wf);
                        reveal(PoolCore::whole_list_wf);
                        reveal(PoolCore::list_membership_wf);
                        reveal(PoolCore::partial_list_wf);
                        assert(self.free@[self.partial_list@[k@] as int].next == (
                            if k@ + 1 < self.partial_list@.len() { self.partial_list@[k@ + 1] } else { END }
                        ));
                    }
                    id = self.free[id as usize].next;
                    proof {
                        k@ = k@ + 1;
                    }
                }
            }
            proof {
                reveal(PoolCore::whole_list_wf);
                reveal(PoolCore::list_membership_wf);
            }
            let id = self.whole;
            if id == END {
                return None;
            }
            proof {
                assert(self.whole_list@.len() > 0);
                assert(id == self.whole_list@[0]);
                assert((id as int) < self.free@.len());
                assert(self.free@[id as int].is_whole_spec());
                self.free@[id as int].lemma_whole_iff_all_free(size);
            }
            let next_whole = self.free[id as usize].next;
            self.whole = next_whole;
            self.free[id as usize].tail = len;
            proof {
                let ow = old(self).whole_list@;
                self.whole_list@ = ow.subrange(1, ow.len() as int);
                let wl = self.whole_list@;
                assert(wl.no_duplicates()) by {
                    assert forall|a: int, b: int| 0 <= a < b < wl.len()
                        implies wl[a] != wl[b] by {
                        assert(wl[a] == ow[a + 1]);
                        assert(wl[b] == ow[b + 1]);
                    };
                };
                assert forall|x: u16| wl.contains(x) <==> (ow.contains(x) && x != id) by {
                    if wl.contains(x) {
                        let k = choose|k: int| 0 <= k < wl.len() && wl[k] == x;
                        assert(ow[k + 1] == x);
                        assert(x != id);
                    }
                    if ow.contains(x) && x != id {
                        let ok = choose|ok: int| 0 <= ok < ow.len() && ow[ok] == x;
                        assert(ok > 0);
                        assert(wl[ok - 1] == x);
                    }
                };
                assert(self.free@[id as int].wf(size));
                assert(self.entries_wf()) by { reveal(PoolCore::entries_wf); };
                assert(self.whole_list_wf()) by {
                    reveal(PoolCore::whole_list_wf);
                    assert forall|k: int| #![trigger self.free@[wl[k] as int]] 0 <= k < wl.len()
                        implies self.free@[wl[k] as int].next == (
                            if k + 1 < wl.len() { wl[k + 1] } else { END }
                        ) by {
                        assert(wl[k] == ow[k + 1]);
                        assert(wl[k] != id);
                        assert(old(self).free@[ow[k + 1] as int].next == (
                            if k + 2 < ow.len() { ow[k + 2] } else { END }
                        ));
                    };
                };
                assert(self.partial_list_wf()) by {
                    reveal(PoolCore::partial_list_wf);
                    assert forall|k: int| #![trigger self.free@[self.partial_list@[k] as int]]
                        0 <= k < self.partial_list@.len()
                        implies (
                            self.free@[self.partial_list@[k] as int].prev == (if k == 0 { END } else { self.partial_list@[k - 1] })
                            && self.free@[self.partial_list@[k] as int].next == (if k + 1 < self.partial_list@.len() { self.partial_list@[k + 1] } else { END })
                        ) by {
                        let pid = self.partial_list@[k];
                        old(self).lemma_lists_disjoint_and_exhaustive(pid);
                        assert(pid != id);
                        assert(old(self).free@[pid as int] == self.free@[pid as int]);
                    };
                };
                assert(self.entry_free_bytes(id as int) =~= set_int_range(0, size as int)
                    .difference(set_int_range(0, len as int))) by {
                    assert forall|b: int| self.entry_free_bytes(id as int).contains(b)
                        <==> set_int_range(0, size as int).difference(set_int_range(0, len as int)).contains(b) by {
                    };
                };
                assert forall|x: u16| !(self.whole_list@.contains(x) && self.partial_list@.contains(x)) by {
                    reveal(PoolCore::whole_list_wf);
                    if self.whole_list@.contains(x) {
                        let idx = choose|idx: int| #![trigger self.whole_list@[idx]] 0 <= idx < self.whole_list@.len() && self.whole_list@[idx] == x;
                        assert((x as int) < self.free@.len());
                        old(self).lemma_lists_disjoint_and_exhaustive(x);
                    }
                };
                assert(!self.partial_list@.contains(id)) by {
                    old(self).lemma_lists_disjoint_and_exhaustive(id);
                };
            }
            if len != size {
                self.add_partial(id);
            }
            proof {
                reveal(PoolCore::list_membership_wf);
                assert forall|j: int| #![trigger self.free@[j]] 0 <= j < self.free@.len() && j != id as int
                    implies self.entry_free_bytes(j) == old(self).entry_free_bytes(j) by {
                    PoolCore::lemma_entry_free_bytes_eq(self.free@[j], old(self).free@[j], size);
                };
                assert(self.entry_free_bytes(id as int) =~= set_int_range(0, size as int)
                    .difference(set_int_range(0, len as int))) by {
                    assert forall|b: int| self.entry_free_bytes(id as int).contains(b)
                        <==> set_int_range(0, size as int).difference(set_int_range(0, len as int)).contains(b) by {};
                };
            }
            Some((id, 0))
        }
    }
}

dual_verus! {
    impl PoolCore {
        /// Return a previously leased range `[start, start + len)` in entry `id`
        /// back to the pool, coalescing holes/tail and updating intrusive lists.
        pub fn release_range(&mut self, id: u16, start: usize, len: usize)
            requires {
                old(self).wf(),
                (id as int) < old(self).free@.len(),
                0 < len && len <= old(self).size,
                start + len <= old(self).size,
                set_int_range(start as int, (start + len) as int)
                    .disjoint(old(self).entry_free_bytes(id as int)),
            }
            ensures {
                final(self).wf(),
                final(self).size == old(self).size,
                final(self).free@.len() == old(self).free@.len(),
                final(self).entry_free_bytes(id as int) =~= old(self).entry_free_bytes(id as int)
                    .union(set_int_range(start as int, (start + len) as int)),
                forall|other: int| #![trigger final(self).free@[other]]
                    0 <= other < final(self).free@.len() && other != id as int ==>
                    final(self).entry_free_bytes(other) == old(self).entry_free_bytes(other),
            }
        {
            proof { reveal(PoolCore::entries_wf); }
            let size = self.size;
            let was_exhausted = self.free[id as usize].exhausted(size);
            proof {
                // Since [start, start + len) is non-empty and disjoint from entry_free_bytes(id),
                // old entry could NOT have been whole!
                if old(self).free@[id as int].is_whole_spec() {
                    old(self).free@[id as int].lemma_whole_iff_all_free(size);
                    assert(old(self).entry_free_bytes(id as int).contains(start as int));
                    assert(set_int_range(start as int, (start + len) as int).contains(start as int));
                    assert(false);
                }
                old(self).lemma_lists_disjoint_and_exhaustive(id);
            }
            let mut entry = Entry::new(END);
            std::mem::swap(&mut self.free[id as usize], &mut entry);
            entry.release(start, start + len, size);
            let is_whole = entry.tail == 0;
            std::mem::swap(&mut self.free[id as usize], &mut entry);
            proof {
                // After releasing a non-empty range, entry cannot be exhausted!
                self.free@[id as int].lemma_exhausted_iff_no_free(size);
                assert(self.entry_free_bytes(id as int).contains(start as int));
                assert(!self.free@[id as int].is_exhausted_spec(size));
                assert forall|x: u16| !(self.whole_list@.contains(x) && self.partial_list@.contains(x)) by {
                    reveal(PoolCore::whole_list_wf);
                    if self.whole_list@.contains(x) {
                        let idx = choose|idx: int| #![trigger self.whole_list@[idx]] 0 <= idx < self.whole_list@.len() && self.whole_list@[idx] == x;
                        assert((x as int) < self.free@.len());
                        old(self).lemma_lists_disjoint_and_exhaustive(x);
                    }
                };
            }
            proof {
                reveal(PoolCore::whole_list_wf);
                reveal(PoolCore::partial_list_wf);
                reveal(PoolCore::list_membership_wf);
            }
            #[cfg(verus_keep_ghost)]
            let mut mid_entry: Ghost<Option<Entry>> = Ghost(None);
            proof { mid_entry@ = Some(self.free@[id as int]); }
            self.mark_ready(id, was_exhausted, is_whole);
            proof {
                PoolCore::lemma_entry_free_bytes_eq(self.free@[id as int], mid_entry@.unwrap(), size);
                assert forall|j: int| #![trigger self.free@[j]] 0 <= j < self.free@.len() && j != id as int
                    implies self.entry_free_bytes(j) == old(self).entry_free_bytes(j) by {
                    PoolCore::lemma_entry_free_bytes_eq(self.free@[j], old(self).free@[j], size);
                };
            }
        }
    }
}

// ============================================================================
// Stage 3: Minimal TCB Raw-Pointer Bridges, LeaseCore Initialized-Prefix
//          Invariants, and FixedPoolState PointsToRaw Permission Handoff
// ============================================================================

dual_verus! {
    /// Minimal TCB (1/6): offset a raw byte pointer within a verified allocation.
    /// Safe Rust (`wrapping_add`); trusted only for its integer-address specification.
    #[cfg_attr(verus_keep_ghost, verifier::external_body)]
    pub fn ptr_add_bytes(base: *mut u8, offset: usize) -> (res: *mut u8)
        requires { base as int + offset as int <= usize::MAX, }
        ensures { res as int == base as int + offset as int, }
    {
        base.wrapping_add(offset)
    }

    /// Minimal TCB (2/6): zero-initialize `len` bytes owned exclusively by `perm`.
    #[cfg_attr(verus_keep_ghost, verifier::external_body)]
    pub fn write_zeros_raw(
        ptr: *mut u8,
        len: usize,
        #[cfg(verus_keep_ghost)]
        perm: &mut Tracked<PointsToRaw>,
        #[cfg(verus_keep_ghost)]
        contents: &mut Ghost<Seq<MemContents<u8>>>,
    )
        requires {
            old(perm)@.is_range(ptr as int, len as int),
            old(contents)@.len() == len as int,
        }
        ensures {
            final(perm)@.is_range(ptr as int, len as int),
            final(perm)@.provenance() == old(perm)@.provenance(),
            final(contents)@.len() == len as int,
            forall|k: int| 0 <= k < len as int ==>
                final(contents)@[k] == MemContents::Init(0u8),
        }
    {
        // SAFETY: Caller's linear PointsToRaw proves exclusive writable ownership of [ptr, ptr + len).
        unsafe { ptr.write_bytes(0, len) };
    }

    /// Minimal TCB (3/6): copy `src` into `[dst, dst + src.len())` at offset `init` of `perm`.
    #[cfg_attr(verus_keep_ghost, verifier::external_body)]
    pub fn copy_into_raw(
        dst: *mut u8,
        src: &[u8],
        #[cfg(verus_keep_ghost)]
        perm: &mut Tracked<PointsToRaw>,
        #[cfg(verus_keep_ghost)]
        contents: &mut Ghost<Seq<MemContents<u8>>>,
        #[cfg(verus_keep_ghost)]
        init: Ghost<int>,
    )
        requires {
            old(perm)@.is_range(dst as int, src@.len() as int),
            0 <= init@ && init@ + src@.len() <= old(contents)@.len(),
        }
        ensures {
            final(perm)@.is_range(dst as int, src@.len() as int),
            final(perm)@.provenance() == old(perm)@.provenance(),
            final(contents)@.len() == old(contents)@.len(),
            forall|k: int| 0 <= k < init@ ==> final(contents)@[k] == old(contents)@[k],
            forall|k: int| 0 <= k < src@.len() as int ==>
                final(contents)@[init@ + k] == MemContents::Init(src@[k]),
        }
    {
        // SAFETY: Caller's linear PointsToRaw proves exclusive writable ownership of
        // [dst, dst + src.len()), which is disjoint from the shared borrow `src`.
        unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), dst, src.len()) };
    }

    /// Minimal TCB (4/6): borrow an initialized prefix `[ptr, ptr + len)` as `&[u8]`.
    #[cfg_attr(verus_keep_ghost, verifier::external_body)]
    pub fn slice_from_raw_init<'a>(
        ptr: *mut u8,
        len: usize,
        #[cfg(verus_keep_ghost)]
        perm: &'a Tracked<PointsToRaw>,
        #[cfg(verus_keep_ghost)]
        contents: Ghost<Seq<MemContents<u8>>>,
    ) -> (res: &'a [u8])
        requires {
            set_int_range(ptr as int, ptr as int + len as int).subset_of(perm@.dom()),
            len as int <= contents@.len(),
            forall|k: int| 0 <= k < len as int ==> contents@[k].is_init(),
        }
        ensures {
            res@.len() == len as int,
            forall|k: int| 0 <= k < len as int ==> res@[k] == contents@[k].value(),
        }
    {
        // SAFETY: Caller proves [ptr, ptr + len) is within its live PointsToRaw and all bytes are initialized.
        unsafe { std::slice::from_raw_parts(ptr, len) }
    }

    /// Minimal TCB (5/6): mutably borrow an initialized prefix `[ptr, ptr + len)` as `&mut [u8]`.
    #[cfg_attr(verus_keep_ghost, verifier::external_body)]
    pub fn slice_from_raw_init_mut<'a>(
        ptr: *mut u8,
        len: usize,
        #[cfg(verus_keep_ghost)]
        perm: &'a mut Tracked<PointsToRaw>,
        #[cfg(verus_keep_ghost)]
        contents: &'a mut Ghost<Seq<MemContents<u8>>>,
    ) -> (res: &'a mut [u8])
        requires {
            set_int_range(ptr as int, ptr as int + len as int).subset_of(old(perm)@.dom()),
            len as int <= old(contents)@.len(),
            forall|k: int| 0 <= k < len as int ==> old(contents)@[k].is_init(),
        }
        ensures {
            res@.len() == len as int,
            final(perm)@.dom() == old(perm)@.dom(),
            final(perm)@.provenance() == old(perm)@.provenance(),
            final(contents)@.len() == old(contents)@.len(),
            forall|k: int| 0 <= k < len as int ==> final(contents)@[k].is_init(),
        }
    {
        // SAFETY: Caller proves exclusive ownership of [ptr, ptr + len) and that all bytes are initialized.
        unsafe { std::slice::from_raw_parts_mut(ptr, len) }
    }

    /// Minimal TCB (6/6): mutably borrow the spare suffix `[ptr, ptr + len)` as `&mut [MaybeUninit<u8>]`.
    #[cfg_attr(verus_keep_ghost, verifier::external_body)]
    pub fn spare_slice_from_raw_mut<'a>(
        ptr: *mut u8,
        len: usize,
        #[cfg(verus_keep_ghost)]
        perm: &'a mut Tracked<PointsToRaw>,
    ) -> (res: &'a mut [MaybeUninit<u8>])
        requires {
            set_int_range(ptr as int, ptr as int + len as int).subset_of(old(perm)@.dom()),
        }
        ensures {
            res@.len() == len as int,
            final(perm)@.dom() == old(perm)@.dom(),
            final(perm)@.provenance() == old(perm)@.provenance(),
        }
    {
        // SAFETY: Caller proves exclusive writable ownership of [ptr, ptr + len); MaybeUninit<u8> permits uninit bytes.
        unsafe { std::slice::from_raw_parts_mut(ptr.cast(), len) }
    }
}

dual_verus! {
    /// Verified core state of a leased registered-buffer range.
    ///
    /// Carries the runtime bounds (`ptr`, `index`, `start`, `len`, `initialized`) and,
    /// under Verus, the linear ghost `PointsToRaw` permission for `[ptr, ptr + len)`
    /// plus per-byte `MemContents<u8>` tracking the initialized prefix `[0..initialized)`.
    pub struct LeaseCore {
        pub ptr: *mut u8,
        pub index: u16,
        pub start: usize,
        pub len: usize,
        pub initialized: usize,
        #[cfg(verus_keep_ghost)]
        pub perm: Tracked<PointsToRaw>,
        #[cfg(verus_keep_ghost)]
        pub contents: Ghost<Seq<MemContents<u8>>>,
    }
}

verus_only! {
    global layout u8 is size == 1, align == 1;

    proof fn split_perm(tracked p: &mut PointsToRaw, dom: Set<int>) -> (tracked res: PointsToRaw)
        requires dom.subset_of(old(p).dom()),
        ensures
            res.dom() =~= dom,
            res.provenance() == old(p).provenance(),
            final(p).dom() =~= old(p).dom().difference(dom),
            final(p).provenance() == old(p).provenance(),
    {
        let tracked mut tmp = PointsToRaw::empty(p.provenance());
        tracked_swap(p, &mut tmp);
        let tracked (a, b) = tmp.split(dom);
        *p = b;
        a
    }

    proof fn join_perm(tracked p: &mut PointsToRaw, tracked other: PointsToRaw)
        requires
            old(p).provenance() == other.provenance(),
            forall|a: int| old(p).dom().contains(a) ==> 0 < a && a <= usize::MAX as int,
            forall|a: int| other.dom().contains(a) ==> 0 < a && a <= usize::MAX as int,
        ensures
            old(p).dom().disjoint(other.dom()),
            final(p).dom() =~= old(p).dom().union(other.dom()),
            final(p).provenance() == old(p).provenance(),
    {
        let tracked mut tmp = PointsToRaw::empty(p.provenance());
        tracked_swap(p, &mut tmp);
        if !tmp.dom().disjoint(other.dom()) {
            let addr = choose|addr: int| tmp.dom().contains(addr) && other.dom().contains(addr);
            let s = set_int_range(addr, addr + 1);
            assert(s.subset_of(tmp.dom()));
            assert(s.subset_of(other.dom()));
            let tracked (a1, _a2) = tmp.split(s);
            let tracked (b1, _b2) = other.split(s);
            assert(vstd::layout::size_of::<u8>() == 1);
            assert(vstd::layout::align_of::<u8>() == 1);
            assert(a1.is_range(addr, 1));
            assert(b1.is_range(addr, 1));
            let tracked mut pa: PointsTo<u8> = a1.into_typed(addr as usize);
            let tracked pb: PointsTo<u8> = b1.into_typed(addr as usize);
            pa.is_disjoint(&pb);
            assert(false);
        } else {
            *p = tmp.join(other);
        }
    }

    impl LeaseCore {
        pub open spec fn wf(&self, base: *mut u8, count: int, size: usize) -> bool {
            0 <= (self.index as int) && (self.index as int) < count
            && size > 0
            && 0 < self.len && self.len <= size
            && self.start + self.len <= size
            && self.ptr as int == base as int + (self.index as int) * (size as int) + (self.start as int)
            && self.ptr as int > 0
            && self.ptr as int + self.len as int <= usize::MAX
            && self.initialized <= self.len
            && self.perm@.is_range(self.ptr as int, self.len as int)
            && self.contents@.len() == self.len as int
            && (forall|k: int| 0 <= k < self.initialized as int ==> self.contents@[k].is_init())
        }

        pub open spec fn init_byte(&self, k: int) -> u8 {
            self.contents@[k].value()
        }
    }
}

dual_verus! {
    impl LeaseCore {
        /// Reset initialized prefix to 0 (used when recycling an idle lease).
        pub fn reset_empty(&mut self)
            requires {
                old(self).initialized <= old(self).len,
                old(self).perm@.is_range(old(self).ptr as int, old(self).len as int),
                old(self).contents@.len() == old(self).len as int,
            }
            ensures {
                final(self).ptr == old(self).ptr,
                final(self).index == old(self).index,
                final(self).start == old(self).start,
                final(self).len == old(self).len,
                final(self).initialized == 0,
                final(self).perm@ == old(self).perm@,
                final(self).contents@ == old(self).contents@,
                forall|base: *mut u8, count: int, size: usize|
                    old(self).wf(base, count, size) ==> final(self).wf(base, count, size),
            }
        {
            self.initialized = 0;
        }

        /// Zero-fill the entire lease `[0..len)` and mark all `len` bytes initialized.
        pub fn zero_fill(&mut self)
            requires {
                old(self).perm@.is_range(old(self).ptr as int, old(self).len as int),
                old(self).contents@.len() == old(self).len as int,
            }
            ensures {
                final(self).ptr == old(self).ptr,
                final(self).index == old(self).index,
                final(self).start == old(self).start,
                final(self).len == old(self).len,
                final(self).initialized == old(self).len,
                final(self).perm@.is_range(final(self).ptr as int, final(self).len as int),
                final(self).perm@.provenance() == old(self).perm@.provenance(),
                final(self).contents@.len() == final(self).len as int,
                forall|k: int| 0 <= k < final(self).len as int ==>
                    final(self).contents@[k] == MemContents::Init(0u8),
                forall|base: *mut u8, count: int, size: usize|
                    old(self).wf(base, count, size) ==> final(self).wf(base, count, size),
            }
        {
            write_zeros_raw(
                self.ptr,
                self.len,
                #[cfg(verus_keep_ghost)]
                &mut self.perm,
                #[cfg(verus_keep_ghost)]
                &mut self.contents,
            );
            self.initialized = self.len;
        }

        /// Borrow the initialized prefix `[0..initialized)` as `&[u8]`.
        pub fn as_slice(&self) -> (res: &[u8])
            requires {
                self.initialized <= self.len,
                self.perm@.is_range(self.ptr as int, self.len as int),
                self.contents@.len() == self.len as int,
                forall|k: int| 0 <= k < self.initialized as int ==> self.contents@[k].is_init(),
            }
            ensures {
                res@.len() == self.initialized as int,
                forall|k: int| 0 <= k < self.initialized as int ==> res@[k] == self.init_byte(k),
            }
        {
            proof {
                assert(set_int_range(self.ptr as int, self.ptr as int + self.initialized as int)
                    .subset_of(self.perm@.dom()));
            }
            slice_from_raw_init(
                self.ptr,
                self.initialized,
                #[cfg(verus_keep_ghost)]
                &self.perm,
                #[cfg(verus_keep_ghost)]
                self.contents,
            )
        }

        /// Mutably borrow the initialized prefix `[0..initialized)` as `&mut [u8]`.
        pub fn as_slice_mut(&mut self) -> (res: &mut [u8])
            requires {
                old(self).initialized <= old(self).len,
                old(self).perm@.is_range(old(self).ptr as int, old(self).len as int),
                old(self).contents@.len() == old(self).len as int,
                forall|k: int| 0 <= k < old(self).initialized as int ==> old(self).contents@[k].is_init(),
            }
            ensures {
                res@.len() == old(self).initialized as int,
                final(self).ptr == old(self).ptr,
                final(self).index == old(self).index,
                final(self).start == old(self).start,
                final(self).len == old(self).len,
                final(self).initialized == old(self).initialized,
                final(self).perm@.is_range(final(self).ptr as int, final(self).len as int),
                final(self).contents@.len() == final(self).len as int,
                forall|k: int| 0 <= k < final(self).initialized as int ==> final(self).contents@[k].is_init(),
            }
        {
            proof {
                assert(set_int_range(self.ptr as int, self.ptr as int + self.initialized as int)
                    .subset_of(self.perm@.dom()));
            }
            slice_from_raw_init_mut(
                self.ptr,
                self.initialized,
                #[cfg(verus_keep_ghost)]
                &mut self.perm,
                #[cfg(verus_keep_ghost)]
                &mut self.contents,
            )
        }

        /// Mutably borrow the uninitialized spare suffix `[initialized..len)`.
        pub fn spare_capacity_mut(&mut self) -> (res: &mut [MaybeUninit<u8>])
            requires {
                old(self).initialized <= old(self).len,
                old(self).ptr as int + old(self).len as int <= usize::MAX,
                old(self).perm@.is_range(old(self).ptr as int, old(self).len as int),
            }
            ensures {
                res@.len() == (old(self).len - old(self).initialized) as int,
                final(self).ptr == old(self).ptr,
                final(self).index == old(self).index,
                final(self).start == old(self).start,
                final(self).len == old(self).len,
                final(self).initialized == old(self).initialized,
                final(self).perm@.is_range(final(self).ptr as int, final(self).len as int),
            }
        {
            let init = self.initialized;
            let spare_len = self.len - init;
            let spare_ptr = ptr_add_bytes(self.ptr, init);
            proof {
                assert(set_int_range(spare_ptr as int, spare_ptr as int + spare_len as int)
                    .subset_of(self.perm@.dom()));
            }
            spare_slice_from_raw_mut(
                spare_ptr,
                spare_len,
                #[cfg(verus_keep_ghost)]
                &mut self.perm,
            )
        }

        /// Advance the initialized prefix by `n` bytes after the caller has
        /// initialized `[initialized .. initialized + n)` (e.g., via kernel read/recv).
        pub fn advance_init(&mut self, n: usize)
            requires {
                old(self).initialized <= old(self).len,
                n <= old(self).len - old(self).initialized,
                old(self).perm@.is_range(old(self).ptr as int, old(self).len as int),
                old(self).contents@.len() == old(self).len as int,
                forall|k: int| 0 <= k < (old(self).initialized + n) as int ==> old(self).contents@[k].is_init(),
            }
            ensures {
                final(self).ptr == old(self).ptr,
                final(self).index == old(self).index,
                final(self).start == old(self).start,
                final(self).len == old(self).len,
                final(self).initialized == old(self).initialized + n,
                final(self).perm@ == old(self).perm@,
                final(self).contents@ == old(self).contents@,
                forall|base: *mut u8, count: int, size: usize|
                    old(self).wf(base, count, size) ==> final(self).wf(base, count, size),
            }
        {
            assert!(n <= self.len - self.initialized);
            self.initialized = self.initialized + n;
        }

        /// Append `src` into the spare capacity and advance `initialized`.
        /// Preserves all existing initialized bytes and proves the new suffix matches `src`.
        pub fn extend_from_slice(&mut self, src: &[u8])
            requires {
                old(self).initialized <= old(self).len,
                old(self).ptr as int > 0,
                old(self).ptr as int + old(self).len as int <= usize::MAX,
                src@.len() <= (old(self).len - old(self).initialized) as int,
                old(self).perm@.is_range(old(self).ptr as int, old(self).len as int),
                old(self).contents@.len() == old(self).len as int,
                forall|k: int| 0 <= k < old(self).initialized as int ==> old(self).contents@[k].is_init(),
            }
            ensures {
                final(self).ptr == old(self).ptr,
                final(self).index == old(self).index,
                final(self).start == old(self).start,
                final(self).len == old(self).len,
                final(self).initialized == old(self).initialized + src@.len(),
                final(self).perm@.is_range(final(self).ptr as int, final(self).len as int),
                final(self).perm@.provenance() == old(self).perm@.provenance(),
                final(self).contents@.len() == final(self).len as int,
                forall|k: int| 0 <= k < old(self).initialized as int ==>
                    final(self).contents@[k] == old(self).contents@[k],
                forall|k: int| 0 <= k < src@.len() as int ==>
                    final(self).contents@[old(self).initialized as int + k] == MemContents::Init(src@[k]),
                forall|base: *mut u8, count: int, size: usize|
                    old(self).wf(base, count, size) ==> final(self).wf(base, count, size),
            }
        {
            let init = self.initialized;
            let n = src.len();
            assert!(n <= self.len - init);
            let dst = ptr_add_bytes(self.ptr, init);
            #[cfg(verus_keep_ghost)]
            let mut copy_perm: Tracked<PointsToRaw> = Tracked(PointsToRaw::empty(Provenance::null()));
            proof {
                let copy_dom = set_int_range(dst as int, dst as int + n as int);
                assert(copy_dom.subset_of(self.perm@.dom()));
                let tracked cp = split_perm(self.perm.borrow_mut(), copy_dom);
                *copy_perm.borrow_mut() = cp;
            }
            copy_into_raw(
                dst,
                src,
                #[cfg(verus_keep_ghost)]
                &mut copy_perm,
                #[cfg(verus_keep_ghost)]
                &mut self.contents,
                #[cfg(verus_keep_ghost)]
                Ghost(init as int),
            );
            proof {
                join_perm(self.perm.borrow_mut(), copy_perm.get());
                assert(self.perm@.dom() =~= set_int_range(self.ptr as int, self.ptr as int + self.len as int));
            }
            self.initialized = init + n;
            proof {
                assert forall|k: int| 0 <= k < self.initialized as int
                    implies self.contents@[k].is_init() by {
                    if k < init as int {
                        assert(self.contents@[k] == old(self).contents@[k]);
                    } else {
                        let j = k - init as int;
                        assert(self.contents@[init as int + j] == MemContents::Init(src@[j]));
                    }
                };
            }
        }
    }
}

dual_verus! {
    /// Complete verified fixed-pool state tying `PoolCore`'s sub-allocator and intrusive
    /// lists to the linear `PointsToRaw` memory permission of the registered mapping.
    pub struct FixedPoolState {
        pub base: *mut u8,
        pub core: PoolCore,
        #[cfg(verus_keep_ghost)]
        pub pool_perm: Tracked<PointsToRaw>,
    }
}

verus_only! {
    /// Exact set of memory addresses currently owned (free) by the pool.
    /// Every address `addr` in `[base, base + count * size)` maps uniquely to
    /// entry `id = (addr - base) / size` and offset `byte = (addr - base) % size`.
    pub open spec fn pool_free_addrs(base: int, core: PoolCore) -> Set<int> {
        set_int_range(base, base + core.free@.len() * (core.size as int)).filter(|addr: int| {
            let offset = addr - base;
            let id = offset / (core.size as int);
            let byte = offset % (core.size as int);
            0 <= id && id < core.free@.len() && core.entry_free_bytes(id).contains(byte)
        })
    }

    proof fn lemma_addr_div_mod(base: int, id: int, size: int, start: int, k: int)
        requires
            size > 0,
            0 <= id,
            0 <= start,
            0 <= k,
            start + k < size,
        ensures
            ((base + id * size + start + k) - base) / size == id,
            ((base + id * size + start + k) - base) % size == start + k,
    {
        let off = id * size + (start + k);
        lemma_fundamental_div_mod_converse(off, size, id, start + k);
    }

    proof fn lemma_mul_bound(id: int, count: int, size: int, start: int, len: int)
        requires
            0 <= id && id < count,
            size > 0,
            0 <= start && 0 <= len && start + len <= size,
        ensures
            0 <= id * size,
            id * size + start + len <= count * size,
    {
        assert(0 <= id * size && id * size + size <= count * size) by (nonlinear_arith)
            requires 0 <= id && id < count && size > 0;
    }

    impl FixedPoolState {
        pub open spec fn wf(&self) -> bool {
            self.core.wf()
            && self.core.free@.len() * (self.core.size as int) <= isize::MAX as int
            && self.base as int > 0
            && self.base as int + self.core.free@.len() * (self.core.size as int) <= usize::MAX as int
            && self.pool_perm@.dom() =~= pool_free_addrs(self.base as int, self.core)
        }
    }
}

dual_verus! {
    impl FixedPoolState {
        pub fn new(
            base: *mut u8,
            count: u16,
            size: usize,
            #[cfg(verus_keep_ghost)]
            mapping_perm: Tracked<PointsToRaw>,
        ) -> (res: Self)
            requires {
                count > 0,
                size > 0,
                (count as int) * (size as int) <= isize::MAX as int,
                base as int > 0,
                base as int + (count as int) * (size as int) <= usize::MAX as int,
                mapping_perm@.is_range(base as int, (count as int) * (size as int)),
            }
            ensures {
                res.wf(),
                res.base == base,
                res.core.size == size,
                res.core.free@.len() == count as int,
            }
        {
            let core = PoolCore::new(count, size);
            let res = FixedPoolState {
                base,
                core,
                #[cfg(verus_keep_ghost)]
                pool_perm: mapping_perm,
            };
            proof {
                assert(res.pool_perm@.dom() =~= pool_free_addrs(base as int, res.core)) by {
                    assert forall|addr: int| res.pool_perm@.dom().contains(addr)
                        <==> pool_free_addrs(base as int, res.core).contains(addr) by {
                        if set_int_range(base as int, base as int + (count as int) * (size as int)).contains(addr) {
                            let off = addr - base as int;
                            let id = off / (size as int);
                            let byte = off % (size as int);
                            assert(0 <= id && id < count as int && 0 <= byte && byte < size as int) by (nonlinear_arith)
                                requires 0 <= off && off < (count as int) * (size as int) && size > 0
                                    && id == off / (size as int) && byte == off % (size as int);
                            assert(res.core.entry_free_bytes(id).contains(byte));
                        }
                    };
                };
            }
            res
        }

        /// Reserve `len` bytes and split their linear `PointsToRaw` permission out of the pool
        /// into a fresh, empty `LeaseCore`.
        pub fn acquire_lease(&mut self, len: usize) -> (res: Option<LeaseCore>)
            requires {
                old(self).wf(),
                0 < len && len <= old(self).core.size,
            }
            ensures {
                final(self).wf(),
                final(self).base == old(self).base,
                final(self).core.size == old(self).core.size,
                final(self).core.free@.len() == old(self).core.free@.len(),
                match res {
                    Some(lease) => {
                        lease.wf(final(self).base, final(self).core.free@.len() as int, final(self).core.size)
                        && lease.perm@.provenance() == final(self).pool_perm@.provenance()
                        && lease.len == len
                        && lease.initialized == 0
                    }
                    None => true,
                }
            }
        {
            let size = self.core.size;
            let (index, start) = self.core.reserve(len)?;
            proof {
                lemma_mul_bound(index as int, self.core.free@.len() as int, size as int, start as int, len as int);
            }
            let offset = (index as usize) * size + start;
            let ptr = ptr_add_bytes(self.base, offset);
            #[cfg(verus_keep_ghost)]
            let mut lease_perm: Tracked<PointsToRaw> = Tracked(PointsToRaw::empty(Provenance::null()));
            #[cfg(verus_keep_ghost)]
            let mut lease_contents: Ghost<Seq<MemContents<u8>>> = Ghost(Seq::empty());
            proof {
                let lease_dom = set_int_range(ptr as int, ptr as int + len as int);
                assert(lease_dom.subset_of(old(self).pool_perm@.dom())) by {
                    assert forall|addr: int| lease_dom.contains(addr)
                        implies old(self).pool_perm@.dom().contains(addr) by {
                        let k = addr - ptr as int;
                        lemma_addr_div_mod(self.base as int, index as int, size as int, start as int, k);
                        assert(set_int_range(start as int, (start + len) as int).contains(start as int + k));
                    };
                };
                let tracked lp = split_perm(self.pool_perm.borrow_mut(), lease_dom);
                *lease_perm.borrow_mut() = lp;
                lease_contents@ = Seq::new(len as nat, |_k: int| MemContents::Uninit);
                assert(self.pool_perm@.dom() =~= pool_free_addrs(self.base as int, self.core)) by {
                    assert forall|addr: int| self.pool_perm@.dom().contains(addr)
                        <==> pool_free_addrs(self.base as int, self.core).contains(addr) by {
                        if set_int_range(self.base as int, self.base as int + self.core.free@.len() * (size as int)).contains(addr) {
                            let off = addr - self.base as int;
                            let id = off / (size as int);
                            let byte = off % (size as int);
                            assert(0 <= id && id < self.core.free@.len() && 0 <= byte && byte < size as int && off == id * (size as int) + byte) by (nonlinear_arith)
                                requires 0 <= off && off < self.core.free@.len() * (size as int) && size > 0
                                    && id == off / (size as int) && byte == off % (size as int);
                            if id == index as int {
                                assert(lease_dom.contains(addr) <==> (start as int <= byte && byte < (start + len) as int));
                            } else {
                                assert(!(ptr as int <= addr && addr < ptr as int + len as int)) by (nonlinear_arith)
                                    requires id != index as int, size > 0, 0 <= byte < size as int,
                                        off == id * (size as int) + byte,
                                        ptr as int == self.base as int + (index as int) * (size as int) + start as int,
                                        0 <= start as int, start as int + len as int <= size as int,
                                        addr == self.base as int + off;
                                assert(!lease_dom.contains(addr));
                            }
                        }
                    };
                };
            }
            Some(LeaseCore {
                ptr,
                index,
                start,
                len,
                initialized: 0,
                #[cfg(verus_keep_ghost)]
                perm: lease_perm,
                #[cfg(verus_keep_ghost)]
                contents: lease_contents,
            })
        }

        /// Reclaim a `LeaseCore`'s linear `PointsToRaw` permission back into the pool
        /// and coalesce its byte range in `PoolCore`.
        #[allow(unused_variables)]
        pub fn release_lease(&mut self, lease: LeaseCore)
            requires {
                old(self).wf(),
                lease.wf(old(self).base, old(self).core.free@.len() as int, old(self).core.size),
                lease.perm@.provenance() == old(self).pool_perm@.provenance(),
            }
            ensures {
                final(self).wf(),
                final(self).base == old(self).base,
                final(self).core.size == old(self).core.size,
                final(self).core.free@.len() == old(self).core.free@.len(),
            }
        {
            let size = self.core.size;
            let index = lease.index;
            let start = lease.start;
            let len = lease.len;
            let ptr = lease.ptr;
            proof {
                lemma_mul_bound(index as int, self.core.free@.len() as int, size as int, start as int, len as int);
                let tracked lp = lease.perm.get();
                let ghost lp_dom = lp.dom();
                // Joining linear PointsToRaw permissions proves disjointness of domains!
                join_perm(self.pool_perm.borrow_mut(), lp);
                assert(old(self).pool_perm@.dom().disjoint(lp_dom));
                assert(set_int_range(start as int, (start + len) as int)
                    .disjoint(old(self).core.entry_free_bytes(index as int))) by {
                    assert forall|b: int| set_int_range(start as int, (start + len) as int).contains(b)
                        implies !old(self).core.entry_free_bytes(index as int).contains(b) by {
                        let k = b - start as int;
                        let addr = ptr as int + k;
                        assert(lp_dom.contains(addr));
                        assert(!old(self).pool_perm@.dom().contains(addr));
                        lemma_addr_div_mod(self.base as int, index as int, size as int, start as int, k);
                    };
                };
            }
            self.core.release_range(index, start, len);
            proof {
                let lease_dom = set_int_range(ptr as int, ptr as int + len as int);
                assert(self.pool_perm@.dom() =~= pool_free_addrs(self.base as int, self.core)) by {
                    assert forall|addr: int| self.pool_perm@.dom().contains(addr)
                        <==> pool_free_addrs(self.base as int, self.core).contains(addr) by {
                        if set_int_range(self.base as int, self.base as int + self.core.free@.len() * (size as int)).contains(addr) {
                            let off = addr - self.base as int;
                            let id = off / (size as int);
                            let byte = off % (size as int);
                            assert(0 <= id && id < self.core.free@.len() && 0 <= byte && byte < size as int && off == id * (size as int) + byte) by (nonlinear_arith)
                                requires 0 <= off && off < self.core.free@.len() * (size as int) && size > 0
                                    && id == off / (size as int) && byte == off % (size as int);
                            if id == index as int {
                                assert(lease_dom.contains(addr) <==> (start as int <= byte && byte < (start + len) as int));
                            } else {
                                assert(!(ptr as int <= addr && addr < ptr as int + len as int)) by (nonlinear_arith)
                                    requires id != index as int, size > 0, 0 <= byte < size as int,
                                        off == id * (size as int) + byte,
                                        ptr as int == self.base as int + (index as int) * (size as int) + start as int,
                                        0 <= start as int, start as int + len as int <= size as int,
                                        addr == self.base as int + off;
                                assert(!lease_dom.contains(addr));
                            }
                        }
                    };
                };
            }
        }
    }
}
