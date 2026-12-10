//! Bounded columnar execution primitives and an explicitly restricted SQL cursor.
//! This additive API does not change legacy collecting SELECT behavior.
pub mod batch;
pub mod bind;
pub mod budget;
pub mod cursor;
pub mod operator;
pub use batch::{Batch, Column, ColumnData, MAX_BATCH_ROWS};
pub use budget::{Budget, Reservation};
pub use cursor::{scan, scan_source, CatalogSource, Cursor, CursorLimits};
