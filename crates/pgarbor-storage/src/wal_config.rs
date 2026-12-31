//! Validated WAL, file-descriptor, and page-integrity configuration (PG 18.7 GUCs).
//!
//! Covers:
//! * Postmaster (startup-only): `wal_buffers`, `wal_decode_buffer_size`, `max_files_per_process`.
//! * Superuser (live-reloadable): `wal_init_zero`, `wal_compression`, `wal_recycle`,
//!   `ignore_checksum_failure`, `zero_damaged_pages`.
//!
//! # Integrity policy
//! Both `ignore_checksum_failure` and `zero_damaged_pages` default to `false` (strict mode).
//! PGArbor's storage pager and decoder ALWAYS reject corrupt checksums and damaged page headers;
//! recording these flags preserves PG 18.7 configuration semantics without silently corrupting
//! or discarding data.

use pgarbor_common::{PgError, Result, SqlState};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicU8, Ordering};

/// Block unit size used by `wal_buffers` (8 KiB).
pub const WAL_BLOCK_SIZE_BYTES: u64 = 8192;
/// Minimum `wal_buffers` value (`-1` auto-sizes from `shared_buffers`).
pub const WAL_BUFFERS_MIN: i64 = -1;
/// Maximum `wal_buffers` value (in 8 KiB blocks).
pub const WAL_BUFFERS_MAX: i64 = 262_143;
/// PG 18.7 `guc_table.rs` boot value for `wal_buffers` (4 MiB in 8 KiB blocks).
pub const WAL_BUFFERS_DEFAULT: i64 = 512;

/// Minimum `wal_decode_buffer_size` in bytes (64 KiB).
pub const WAL_DECODE_BUFFER_MIN: u64 = 65_536;
/// Maximum `wal_decode_buffer_size` in bytes (1 GiB - 1).
pub const WAL_DECODE_BUFFER_MAX: u64 = 1_073_741_823;
/// Default `wal_decode_buffer_size` in bytes (512 KiB).
pub const WAL_DECODE_BUFFER_DEFAULT: u64 = 524_288;

/// Minimum `max_files_per_process`.
pub const MAX_FILES_PER_PROCESS_MIN: u64 = 64;
/// Maximum `max_files_per_process`.
pub const MAX_FILES_PER_PROCESS_MAX: u64 = 2_147_483_647;
/// Default `max_files_per_process`.
pub const MAX_FILES_PER_PROCESS_DEFAULT: u64 = 1000;

/// PG 18.7 `wal_compression` enum values (`on` maps to `Pglz`, matching PostgreSQL).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WalCompression {
    #[default]
    Off,
    Pglz,
    Lz4,
    Zstd,
}

impl WalCompression {
    /// Parse a PG 18.7 `wal_compression` value (case-insensitive).
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" => Ok(Self::Off),
            "on" | "pglz" => Ok(Self::Pglz),
            "lz4" => Ok(Self::Lz4),
            "zstd" => Ok(Self::Zstd),
            _ => Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid value for parameter \"wal_compression\": \"{raw}\""),
            )
            .with_hint("Available values: pglz, lz4, zstd, on, off.")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Pglz => "pglz",
            Self::Lz4 => "lz4",
            Self::Zstd => "zstd",
        }
    }

    pub fn to_u8(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::Pglz => 1,
            Self::Lz4 => 2,
            Self::Zstd => 3,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Pglz,
            2 => Self::Lz4,
            3 => Self::Zstd,
            _ => Self::Off,
        }
    }
}

/// Startup-only (`GucContext::Postmaster`) WAL and file-handle limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WalPostmasterSettings {
    pub wal_buffers_blocks: i64,
    pub wal_decode_buffer_size_bytes: u64,
    pub max_files_per_process: u64,
}

impl Default for WalPostmasterSettings {
    fn default() -> Self {
        Self {
            wal_buffers_blocks: WAL_BUFFERS_DEFAULT,
            wal_decode_buffer_size_bytes: WAL_DECODE_BUFFER_DEFAULT,
            max_files_per_process: MAX_FILES_PER_PROCESS_DEFAULT,
        }
    }
}

/// Reloadable (`GucContext::Superuser`) WAL and page-integrity settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WalSuperuserSettings {
    pub wal_init_zero: bool,
    pub wal_compression: WalCompression,
    pub wal_recycle: bool,
    pub ignore_checksum_failure: bool,
    pub zero_damaged_pages: bool,
}

impl Default for WalSuperuserSettings {
    fn default() -> Self {
        Self {
            wal_init_zero: true,
            wal_compression: WalCompression::Off,
            wal_recycle: true,
            ignore_checksum_failure: false,
            zero_damaged_pages: false,
        }
    }
}

/// Combined snapshot of WAL, file-descriptor, and page-integrity settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WalSettings {
    pub wal_buffers_blocks: i64,
    pub wal_decode_buffer_size_bytes: u64,
    pub wal_init_zero: bool,
    pub wal_compression: WalCompression,
    pub wal_recycle: bool,
    pub max_files_per_process: u64,
    pub ignore_checksum_failure: bool,
    pub zero_damaged_pages: bool,
}

impl Default for WalSettings {
    fn default() -> Self {
        let pm = WalPostmasterSettings::default();
        let su = WalSuperuserSettings::default();
        Self {
            wal_buffers_blocks: pm.wal_buffers_blocks,
            wal_decode_buffer_size_bytes: pm.wal_decode_buffer_size_bytes,
            wal_init_zero: su.wal_init_zero,
            wal_compression: su.wal_compression,
            wal_recycle: su.wal_recycle,
            max_files_per_process: pm.max_files_per_process,
            ignore_checksum_failure: su.ignore_checksum_failure,
            zero_damaged_pages: su.zero_damaged_pages,
        }
    }
}

impl WalSettings {
    /// Effective WAL buffer count in 8 KiB blocks. When `wal_buffers_blocks == -1`, mirrors
    /// PostgreSQL's `XLOGChooseNumBuffers`: `shared_buffers / 32`, clamped to `8..=2048`.
    pub fn effective_wal_buffers_blocks(&self, shared_buffers_blocks: u64) -> u64 {
        if self.wal_buffers_blocks < 0 {
            (shared_buffers_blocks / 32).clamp(8, 2048)
        } else {
            self.wal_buffers_blocks.clamp(1, WAL_BUFFERS_MAX) as u64
        }
    }

    /// Effective WAL buffer size in bytes.
    pub fn effective_wal_buffers_bytes(&self, shared_buffers_blocks: u64) -> u64 {
        self.effective_wal_buffers_blocks(shared_buffers_blocks)
            .saturating_mul(WAL_BLOCK_SIZE_BYTES)
    }

    /// True when both checksum and page-header failure overrides are disabled (default).
    pub fn is_strict_integrity(&self) -> bool {
        !self.ignore_checksum_failure && !self.zero_damaged_pages
    }

    /// Extract the reloadable superuser portion of this snapshot.
    pub fn superuser(&self) -> WalSuperuserSettings {
        WalSuperuserSettings {
            wal_init_zero: self.wal_init_zero,
            wal_compression: self.wal_compression,
            wal_recycle: self.wal_recycle,
            ignore_checksum_failure: self.ignore_checksum_failure,
            zero_damaged_pages: self.zero_damaged_pages,
        }
    }
}

/// Lock-free atomic container for [`WalSettings`] owned by [`crate::Container`].
#[derive(Debug)]
pub struct AtomicWalSettings {
    wal_buffers_blocks: AtomicI64,
    wal_decode_buffer_size_bytes: AtomicU64,
    wal_init_zero: AtomicBool,
    wal_compression: AtomicU8,
    wal_recycle: AtomicBool,
    max_files_per_process: AtomicU64,
    ignore_checksum_failure: AtomicBool,
    zero_damaged_pages: AtomicBool,
}

impl Default for AtomicWalSettings {
    fn default() -> Self {
        Self::new(WalSettings::default())
    }
}

impl AtomicWalSettings {
    pub fn new(settings: WalSettings) -> Self {
        Self {
            wal_buffers_blocks: AtomicI64::new(
                settings.wal_buffers_blocks.clamp(WAL_BUFFERS_MIN, WAL_BUFFERS_MAX),
            ),
            wal_decode_buffer_size_bytes: AtomicU64::new(
                settings
                    .wal_decode_buffer_size_bytes
                    .clamp(WAL_DECODE_BUFFER_MIN, WAL_DECODE_BUFFER_MAX),
            ),
            wal_init_zero: AtomicBool::new(settings.wal_init_zero),
            wal_compression: AtomicU8::new(settings.wal_compression.to_u8()),
            wal_recycle: AtomicBool::new(settings.wal_recycle),
            max_files_per_process: AtomicU64::new(
                settings
                    .max_files_per_process
                    .clamp(MAX_FILES_PER_PROCESS_MIN, MAX_FILES_PER_PROCESS_MAX),
            ),
            ignore_checksum_failure: AtomicBool::new(settings.ignore_checksum_failure),
            zero_damaged_pages: AtomicBool::new(settings.zero_damaged_pages),
        }
    }

    pub fn store_postmaster(&self, settings: WalPostmasterSettings) {
        self.wal_buffers_blocks.store(
            settings.wal_buffers_blocks.clamp(WAL_BUFFERS_MIN, WAL_BUFFERS_MAX),
            Ordering::Release,
        );
        self.wal_decode_buffer_size_bytes.store(
            settings
                .wal_decode_buffer_size_bytes
                .clamp(WAL_DECODE_BUFFER_MIN, WAL_DECODE_BUFFER_MAX),
            Ordering::Release,
        );
        self.max_files_per_process.store(
            settings
                .max_files_per_process
                .clamp(MAX_FILES_PER_PROCESS_MIN, MAX_FILES_PER_PROCESS_MAX),
            Ordering::Release,
        );
    }

    pub fn store_superuser(&self, settings: WalSuperuserSettings) {
        self.wal_init_zero.store(settings.wal_init_zero, Ordering::Release);
        self.wal_compression.store(settings.wal_compression.to_u8(), Ordering::Release);
        self.wal_recycle.store(settings.wal_recycle, Ordering::Release);
        self.ignore_checksum_failure.store(settings.ignore_checksum_failure, Ordering::Release);
        self.zero_damaged_pages.store(settings.zero_damaged_pages, Ordering::Release);
    }

    pub fn load(&self) -> WalSettings {
        WalSettings {
            wal_buffers_blocks: self.wal_buffers_blocks.load(Ordering::Acquire),
            wal_decode_buffer_size_bytes: self.wal_decode_buffer_size_bytes.load(Ordering::Acquire),
            wal_init_zero: self.wal_init_zero.load(Ordering::Acquire),
            wal_compression: WalCompression::from_u8(self.wal_compression.load(Ordering::Acquire)),
            wal_recycle: self.wal_recycle.load(Ordering::Acquire),
            max_files_per_process: self.max_files_per_process.load(Ordering::Acquire),
            ignore_checksum_failure: self.ignore_checksum_failure.load(Ordering::Acquire),
            zero_damaged_pages: self.zero_damaged_pages.load(Ordering::Acquire),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_strict_and_match_pg18() {
        let cfg = WalSettings::default();
        assert_eq!(cfg.wal_buffers_blocks, 512);
        assert_eq!(cfg.wal_decode_buffer_size_bytes, 524_288);
        assert!(cfg.wal_init_zero);
        assert_eq!(cfg.wal_compression, WalCompression::Off);
        assert!(cfg.wal_recycle);
        assert_eq!(cfg.max_files_per_process, 1000);
        assert!(!cfg.ignore_checksum_failure);
        assert!(!cfg.zero_damaged_pages);
        assert!(cfg.is_strict_integrity());
    }

    #[test]
    fn wal_compression_parse_and_roundtrip() {
        assert_eq!(WalCompression::parse("off").unwrap(), WalCompression::Off);
        assert_eq!(WalCompression::parse("ON").unwrap(), WalCompression::Pglz);
        assert_eq!(WalCompression::parse(" pglz ").unwrap(), WalCompression::Pglz);
        assert_eq!(WalCompression::parse("LZ4").unwrap(), WalCompression::Lz4);
        assert_eq!(WalCompression::parse("zstd").unwrap(), WalCompression::Zstd);
        for c in [
            WalCompression::Off,
            WalCompression::Pglz,
            WalCompression::Lz4,
            WalCompression::Zstd,
        ] {
            assert_eq!(WalCompression::from_u8(c.to_u8()), c);
            assert_eq!(WalCompression::parse(c.as_str()).unwrap(), c);
        }
        let err = WalCompression::parse("gzip").unwrap_err();
        assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(err.message, "invalid value for parameter \"wal_compression\": \"gzip\"");
    }

    #[test]
    fn effective_wal_buffers_auto_and_explicit() {
        let mut cfg = WalSettings { wal_buffers_blocks: -1, ..Default::default() };
        assert_eq!(cfg.effective_wal_buffers_blocks(16_384), 512);
        assert_eq!(cfg.effective_wal_buffers_bytes(16_384), 512 * 8192);
        assert_eq!(cfg.effective_wal_buffers_blocks(64), 8);
        assert_eq!(cfg.effective_wal_buffers_blocks(1_000_000), 2048);

        cfg.wal_buffers_blocks = 256;
        assert_eq!(cfg.effective_wal_buffers_blocks(16_384), 256);
        assert_eq!(cfg.effective_wal_buffers_bytes(16_384), 256 * 8192);
    }

    #[test]
    fn atomic_store_clamps_and_roundtrips() {
        let atom = AtomicWalSettings::default();
        atom.store_postmaster(WalPostmasterSettings {
            wal_buffers_blocks: -99,
            wal_decode_buffer_size_bytes: 1024,
            max_files_per_process: 4,
        });
        let after_low = atom.load();
        assert_eq!(after_low.wal_buffers_blocks, WAL_BUFFERS_MIN);
        assert_eq!(after_low.wal_decode_buffer_size_bytes, WAL_DECODE_BUFFER_MIN);
        assert_eq!(after_low.max_files_per_process, MAX_FILES_PER_PROCESS_MIN);

        atom.store_postmaster(WalPostmasterSettings {
            wal_buffers_blocks: 1024,
            wal_decode_buffer_size_bytes: 1_048_576,
            max_files_per_process: 4096,
        });
        atom.store_superuser(WalSuperuserSettings {
            wal_init_zero: false,
            wal_compression: WalCompression::Zstd,
            wal_recycle: false,
            ignore_checksum_failure: true,
            zero_damaged_pages: false,
        });
        let loaded = atom.load();
        assert_eq!(loaded.wal_buffers_blocks, 1024);
        assert_eq!(loaded.wal_decode_buffer_size_bytes, 1_048_576);
        assert_eq!(loaded.max_files_per_process, 4096);
        assert!(!loaded.wal_init_zero);
        assert_eq!(loaded.wal_compression, WalCompression::Zstd);
        assert!(!loaded.wal_recycle);
        assert!(loaded.ignore_checksum_failure);
        assert!(!loaded.zero_damaged_pages);
        assert!(!loaded.is_strict_integrity());
    }
}
