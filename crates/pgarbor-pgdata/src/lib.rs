//! Immutable static PostgreSQL 18.7 reference tables (compile-once leaf crate).
//!
//! Contains pure data descriptor structs/enums, generated catalog tables, raw binary snapshots
//! (`tzdata.bin`, `encoding_mb_data.bin`), Unicode 16.0 range tables, and `contrib/isn` tables.
//! Zero runtime logic: no `OnceLock`, `HashMap`, binary searches, I/O, or mutable state.

pub mod builtin;
pub mod catalog_data;
pub mod encoding_mb_data;
pub mod isn_tables;
pub mod unicode_data;
pub mod zoneinfo;
