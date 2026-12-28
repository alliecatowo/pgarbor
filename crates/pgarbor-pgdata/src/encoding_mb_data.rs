//! Raw multibyte encoding conversion blob from PostgreSQL's map files (`encoding_mb_data.bin`).

pub const BLOB: &[u8] = include_bytes!("encoding_mb_data.bin");
