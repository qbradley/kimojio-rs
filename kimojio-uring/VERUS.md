# Verus Formal Verification for `kimojio-uring`

Phase 1 formally verifies the `FixedPool` sub-allocator, intrusive free lists,
and `FixedChunkMut` / `LeaseCore` initialized-prefix and linear memory-permission
invariants in `src/fixed_core.rs`, which is compiled directly into `kimojio-uring`
by `src/fixed.rs`.

## Single-Source Dual Compilation

`src/fixed_core.rs` is compiled from one source file by both:

- **Normal `cargo build` / `cargo test`** (`cfg(not(verus_keep_ghost))`): zero Verus
  dependencies, zero ghost fields, and zero runtime overhead.
- **Verus** (`cfg(verus_keep_ghost)`): machine-checks all specifications, loop
  invariants, termination measures, and linear ghost `PointsToRaw` permissions
  against the exact same executable code.

## Running Verification Locally

```bash
# Uses VERUS env var, `verus` on PATH, or ~/.local/verus/verus-x86-linux/verus
./kimojio-uring/scripts/verify-fixed.sh
```

Normal crate build and tests (no Verus required):

```bash
cargo check -p kimojio-uring --all-targets
cargo test -p kimojio-uring --lib
cargo test -p kimojio-uring --test fixed
```

## Machine-Proved Invariants

1. **`Entry` sub-allocator (`Entry::wf`, `reserve_hole`, `reserve`, `release`):**
   - Valid bounds: `0 <= start < end < tail <= size` for every hole, `tail <= size`.
   - Strict sorting & maximal coalescing: `holes[i].end < holes[j].start` for all `i < j`
     (pairwise disjoint and non-adjacent); holes touching `tail` are always coalesced
     into `tail`; `last_hole_end` exactly caches `holes.last().end` (or `0`).
   - Exact byte-set accounting: `reserve` removes an exact subset of `free_bytes(size)`;
     `release` requires disjointness from `free_bytes(size)` (no double-free) and unions
     the exact returned range back; no `unwrap()` can panic.
2. **`PoolCore` intrusive `whole` / `partial` lists (`PoolCore::wf`):**
   - Valid indices (`< free.len() <= u16::MAX = END`), no duplicate indices (cycle-free),
     and exact `next`/`prev` link consistency for the singly-linked `whole` stack and
     doubly-linked `partial` list.
   - Exact state-to-list bijection: an entry is in `whole` iff `tail == 0` (all bytes free),
     in `partial` iff `tail > 0 && !exhausted` (partially free with allocatable space),
     and in neither iff `exhausted` (0 free bytes); `whole` and `partial` are always disjoint.
   - Guaranteed termination of `reserve`'s partial-list traversal (`decreases partial_list.len() - k`).
3. **`LeaseCore` initialized-prefix & `FixedPoolState` linear `PointsToRaw` permissions:**
   - Linear `vstd::raw_ptr::PointsToRaw` permission tracks the exact set of free addresses
     `pool_free_addrs(base, core)` across `[base, base + count * size)`, preserving pointer
     provenance across every split and join.
   - `acquire_lease` splits the exact linear `PointsToRaw` for `[ptr, ptr + len)` out of
     the pool into `LeaseCore`; `release_lease` reclaims it and proves domain disjointness
     from `vstd::raw_ptr::PointsTo<u8>::is_disjoint` (making double-lease or overlapping
     mutable slices mathematically impossible).
   - `LeaseCore` tracks `0 <= initialized <= len` and per-byte `MemContents<u8>`, proving
     `as_slice` / `as_slice_mut` read/write only initialized bytes `[0..initialized)`,
     `spare_capacity_mut` borrows only `[initialized..len)`, `zero_fill` initializes all
     `len` bytes to `0`, `advance_init` preserves bounds and initialization, and
     `extend_from_slice` preserves `[0..old_init)` while initializing `[old_init..old_init+src.len())`.

## Minimal Trusted Computing Base (TCB)

Zero `admit()` or `assume(false)` exist anywhere in the proof. The minimal TCB is:

- **6 tiny `#[verifier::external_body]` raw-pointer stdlib bridges** in `src/fixed_core.rs`:
  `ptr_add_bytes`, `write_zeros_raw`, `copy_into_raw`, `slice_from_raw_init`,
  `slice_from_raw_init_mut`, and `spare_slice_from_raw_mut` (each 1 line of Rust stdlib
  wrapping a `PointsToRaw` + `MemContents` contract).
- **OS / crate integration boundaries** in `src/fixed.rs`: `Mapping::new` (`mmap`
  returning a valid non-null mapping of `count * size` bytes), `io_uring_register(RegisterBuffers)`,
  `Rc<Lease>` uniqueness for `FixedChunkMut` / `idle` / `spare`, and the `unsafe impl IoBuf` /
  `IoBufMut` trait declarations backed by `LeaseCore`.
