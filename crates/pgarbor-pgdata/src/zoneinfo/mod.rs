//! Embedded IANA time zone snapshot (`tzdata.bin`) and sorted zone index.

pub mod index;

pub use index::{TZDATA_VERSION, ZONES};

pub const BLOB: &[u8] = include_bytes!("tzdata.bin");
