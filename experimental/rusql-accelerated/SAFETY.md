# Intrinsics safety audit

Unsafe code is confined to `src/kernel.rs::avx512`; the portable core still has
`#![forbid(unsafe_code)]`. The public `compare_i64_into` wrapper is safe.

- The wrapper checks that NULL and output masks cover `values.len().div_ceil(64)`
  words before entering the intrinsic implementation. It clears all output words.
- The only call to the target-feature function is guarded by
  `is_x86_feature_detected!("avx512f")`, including Rust's OS register-state check.
  There is no unconditional AVX-512 compiler target flag.
- The function is compiled only on x86/x86_64 with
  `#[target_feature(enable = "avx512f")]`. Non-x86 builds compile the scalar path.
- Full vectors use `_mm512_loadu_si512`, so no alignment precondition is assumed.
  The loop covers `[0, floor(len / 8) * 8)` in steps of eight i64 values. Thus every
  64-byte load lies entirely within the initialized borrowed slice. No masked
  tail load or speculative pointer beyond the slice is used; remaining lanes
  are read with safe scalar iteration. Input is never written.
- Vector starts are multiples of eight, so each 8-bit comparison mask fits within
  its containing u64 word at offsets 0, 8, …, 56. Every output index is in bounds.
  Tail indices set only valid input bits. NULL masking clears those lanes after
  comparison; no unused tail bit can become selected.
- Immediate comparison predicates are signed i64 EQ=0, NE=4, LT=1, LE=2, GT=6,
  GE=5. There is no subtraction overflow or conversion to floating point.
- All worker scratch is private. Mutable batches are disjoint Rayon items, with
  the pool join barrier completing before source-order output is yielded.

Differential tests cover all six comparisons, every slice offset 0–7, lengths
0–18, multiword masks, NULL/tail bit clearing, i64 MIN/MAX, adjacent integers near
2^53 and scalar override. On a supporting host the runtime-selected intrinsic
path is asserted and exercised. On an unsupported host the same tests assert
scalar selection. A forced scalar run is not proof of physical non-AVX-512 or
ARM hardware coverage; platform validation is reported separately.
