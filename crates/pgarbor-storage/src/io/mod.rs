//! Byte I/O layer: [`FileIo`] is the ONLY path to file bytes (ARCHITECTURE §5); [`Vfs`] is the only
//! path to directory operations (create/rename/remove/dir-fsync). Real files use [`OsFile`]/[`OsVfs`],
//! tests and wasm use [`MemFile`]/[`MemVfs`], fault injection uses `pgarbor_fault::FaultVfs`.
pub mod encrypted;
pub mod file_io;
#[cfg(not(target_arch = "wasm32"))] pub mod http_range;
pub mod mem;
#[cfg(not(target_arch = "wasm32"))]
pub mod os;
pub mod range_vfs;
pub mod vfs;

pub use encrypted::{
    DEFAULT_PBKDF2_ITERATIONS, ENCRYPTION_KEY_LEN, EncryptedFile, EncryptedPageError,
    EncryptedVfs, EncryptionKey, PAGE_MAC_LEN, PAGE_NONCE_LEN,
};
pub use file_io::{FileIo, LockMode, WalSyncMethod};
pub use mem::{MemFile, MemVfs};
#[cfg(not(target_arch = "wasm32"))]
pub use os::{OsFile, OsVfs};
pub use range_vfs::{
    DEFAULT_RANGE_BLOCK_SIZE, DEFAULT_RANGE_MAX_CACHED_BLOCKS, RangeCacheStats, RangeFile,
    RangeReader, RangeVfs, RangeVfsConfig,
};
pub use vfs::{parent_dir, sibling_path, OpenMode, Vfs};
