//! Portable storage building blocks. Legacy and versioned formats are separate.
pub mod fault;
pub mod io;
pub mod wal;
pub use wal::{StorageError, StorageErrorKind, StorageResult};

pub mod pager;
