//! Optional read-only composition over the portable snapshot cursor.
//!
//! SQL validation and fallible evaluation stay in the scalar cursor. This crate
//! parallelizes infallible comparison post-filters in bounded waves and yields
//! owned batches in encounter order. It never collects the entire query.
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]

mod kernel;
mod scheduler;
pub use kernel::{avx512_available, compare_i64_into, Comparison, Dispatch, Kernel};
pub use scheduler::{ComparisonFilter, Config, ParallelCursor};
