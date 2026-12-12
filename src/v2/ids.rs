//! Stable identities are never row offsets, SQL keys, or names.
macro_rules! identity {
    ($name:ident) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(pub u64);
    };
}
identity!(TableId);
identity!(ColumnId);
identity!(RowId);
