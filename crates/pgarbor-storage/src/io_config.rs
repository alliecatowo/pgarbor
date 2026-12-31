//! Validated asynchronous I/O, extension lookup, and developer/scan configuration (PG 18.7 GUCs).
//!
//! Covers:
//! * Postmaster / startup-only: `io_max_combine_limit`, `io_method`, `io_max_concurrency`.
//! * Backend (fixed at connection/server start): `ignore_system_indexes`.
//! * Reloadable (`Sighup` / `Superuser` / `User`): `io_combine_limit`, `io_workers`,
//!   `extension_control_path`, `synchronize_seqscans`, `backtrace_functions`.

use pgarbor_common::{PgError, Result, SqlState};
use std::sync::RwLock;
use std::sync::atomic::{AtomicU32, Ordering};

/// Block unit size used by `io_combine_limit` and `io_max_combine_limit` (8 KiB).
pub const IO_BLOCK_SIZE_BYTES: u64 = 8192;

/// Minimum `io_combine_limit` (in 8 KiB blocks).
pub const IO_COMBINE_LIMIT_MIN: u64 = 1;
/// Maximum `io_combine_limit` (in 8 KiB blocks).
pub const IO_COMBINE_LIMIT_MAX: u64 = 128;
/// PG 18.7 default `io_combine_limit` (128 KiB = 16 * 8 KiB blocks).
pub const IO_COMBINE_LIMIT_DEFAULT: u64 = 16;

/// Minimum `io_max_combine_limit` (in 8 KiB blocks).
pub const IO_MAX_COMBINE_LIMIT_MIN: u64 = 1;
/// Maximum `io_max_combine_limit` (in 8 KiB blocks).
pub const IO_MAX_COMBINE_LIMIT_MAX: u64 = 128;
/// PG 18.7 default `io_max_combine_limit` (128 KiB = 16 * 8 KiB blocks).
pub const IO_MAX_COMBINE_LIMIT_DEFAULT: u64 = 16;

/// Minimum `io_max_concurrency` (`-1` selects auto-sizing in PG 18.7).
pub const IO_MAX_CONCURRENCY_MIN: i64 = -1;
/// Maximum `io_max_concurrency`.
pub const IO_MAX_CONCURRENCY_MAX: i64 = 1024;
/// PG 18.7 default `io_max_concurrency`.
pub const IO_MAX_CONCURRENCY_DEFAULT: i64 = 64;

/// Minimum `io_workers`.
pub const IO_WORKERS_MIN: u64 = 1;
/// Maximum `io_workers`.
pub const IO_WORKERS_MAX: u64 = 32;
/// PG 18.7 default `io_workers`.
pub const IO_WORKERS_DEFAULT: u64 = 3;

/// PG 18.7 default `extension_control_path`.
pub const DEFAULT_EXTENSION_CONTROL_PATH: &str = "$system";

/// PG 18.7 `io_method` enum values (`sync`, `worker`, `io_uring`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IoMethod {
    Sync,
    #[default]
    Worker,
    IoUring,
}

impl IoMethod {
    /// Parse a PG 18.7 `io_method` enum value (case-insensitive).
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.to_ascii_lowercase().as_str() {
            "sync" => Ok(Self::Sync),
            "worker" => Ok(Self::Worker),
            "io_uring" => Ok(Self::IoUring),
            _ => Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid value for parameter \"io_method\": \"{raw}\""),
            )
            .with_hint("Available values: sync, worker, io_uring.")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sync => "sync",
            Self::Worker => "worker",
            Self::IoUring => "io_uring",
        }
    }

    pub fn to_u8(self) -> u8 {
        match self {
            Self::Sync => 0,
            Self::Worker => 1,
            Self::IoUring => 2,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Sync,
            2 => Self::IoUring,
            _ => Self::Worker,
        }
    }
}

/// Startup-only (`Postmaster` / `Backend`) I/O and catalog-lookup settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IoPostmasterSettings {
    pub io_max_combine_limit_blocks: u64,
    pub io_method: IoMethod,
    pub io_max_concurrency: i64,
    pub ignore_system_indexes: bool,
}

impl Default for IoPostmasterSettings {
    fn default() -> Self {
        Self {
            io_max_combine_limit_blocks: IO_MAX_COMBINE_LIMIT_DEFAULT,
            io_method: IoMethod::Worker,
            io_max_concurrency: IO_MAX_CONCURRENCY_DEFAULT,
            ignore_system_indexes: false,
        }
    }
}

/// Reloadable (`Sighup` / `Superuser` / `User`) I/O, extension path, scan, and diagnostic settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IoReloadableSettings {
    pub io_combine_limit_blocks: u64,
    pub io_workers: u64,
    pub synchronize_seqscans: bool,
    pub extension_control_path: String,
    pub backtrace_functions: String,
}

impl Default for IoReloadableSettings {
    fn default() -> Self {
        Self {
            io_combine_limit_blocks: IO_COMBINE_LIMIT_DEFAULT,
            io_workers: IO_WORKERS_DEFAULT,
            synchronize_seqscans: true,
            extension_control_path: DEFAULT_EXTENSION_CONTROL_PATH.to_string(),
            backtrace_functions: String::new(),
        }
    }
}

/// Combined snapshot of I/O, extension path, scan, and diagnostic GUC settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IoSettings {
    pub io_combine_limit_blocks: u64,
    pub io_max_combine_limit_blocks: u64,
    pub io_method: IoMethod,
    pub io_max_concurrency: i64,
    pub io_workers: u64,
    pub extension_control_path: String,
    pub synchronize_seqscans: bool,
    pub ignore_system_indexes: bool,
    pub backtrace_functions: String,
}

impl Default for IoSettings {
    fn default() -> Self {
        let pm = IoPostmasterSettings::default();
        let rl = IoReloadableSettings::default();
        Self {
            io_combine_limit_blocks: rl.io_combine_limit_blocks,
            io_max_combine_limit_blocks: pm.io_max_combine_limit_blocks,
            io_method: pm.io_method,
            io_max_concurrency: pm.io_max_concurrency,
            io_workers: rl.io_workers,
            extension_control_path: rl.extension_control_path,
            synchronize_seqscans: rl.synchronize_seqscans,
            ignore_system_indexes: pm.ignore_system_indexes,
            backtrace_functions: rl.backtrace_functions,
        }
    }
}

impl IoSettings {
    /// Effective `io_combine_limit` in 8 KiB blocks, clamped by `io_max_combine_limit`.
    pub fn effective_io_combine_limit_blocks(&self) -> u64 {
        self.io_combine_limit_blocks.min(self.io_max_combine_limit_blocks)
    }

    /// Effective `io_combine_limit` in bytes, clamped by `io_max_combine_limit`.
    pub fn effective_io_combine_limit_bytes(&self) -> u64 {
        self.effective_io_combine_limit_blocks().saturating_mul(IO_BLOCK_SIZE_BYTES)
    }
}

#[derive(Debug)]
struct IoStringSettings {
    extension_control_path: String,
    backtrace_functions: String,
}

/// Lock-free packed scalar atomics paired with a `RwLock` for string settings, owned by
/// [`crate::Container`]. Writing `reloadable_bits` under the write lock keeps scalar and string
/// reloadable settings coherent across concurrent `pg_reload_conf()` calls.
#[derive(Debug)]
pub struct AtomicIoSettings {
    postmaster_bits: AtomicU32,
    reloadable_bits: AtomicU32,
    strings: RwLock<IoStringSettings>,
}

impl AtomicIoSettings {
    fn pack_postmaster(s: IoPostmasterSettings) -> u32 {
        let max_combine = s
            .io_max_combine_limit_blocks
            .clamp(IO_MAX_COMBINE_LIMIT_MIN, IO_MAX_COMBINE_LIMIT_MAX) as u32;
        let method = u32::from(s.io_method.to_u8());
        let ignore_sys = u32::from(s.ignore_system_indexes);
        let max_conc = (s
            .io_max_concurrency
            .clamp(IO_MAX_CONCURRENCY_MIN, IO_MAX_CONCURRENCY_MAX)
            - IO_MAX_CONCURRENCY_MIN) as u32;
        (max_combine & 0xFF)
            | ((method & 0x03) << 8)
            | (ignore_sys << 10)
            | ((max_conc & 0x7FF) << 11)
    }

    fn unpack_postmaster(bits: u32) -> IoPostmasterSettings {
        IoPostmasterSettings {
            io_max_combine_limit_blocks: u64::from(bits & 0xFF),
            io_method: IoMethod::from_u8(((bits >> 8) & 0x03) as u8),
            ignore_system_indexes: (bits & (1 << 10)) != 0,
            io_max_concurrency: i64::from((bits >> 11) & 0x7FF) + IO_MAX_CONCURRENCY_MIN,
        }
    }

    fn pack_reloadable_scalars(io_combine_limit_blocks: u64, io_workers: u64, synchronize_seqscans: bool) -> u32 {
        let combine = io_combine_limit_blocks.clamp(IO_COMBINE_LIMIT_MIN, IO_COMBINE_LIMIT_MAX) as u32;
        let workers = io_workers.clamp(IO_WORKERS_MIN, IO_WORKERS_MAX) as u32;
        let sync_scans = u32::from(synchronize_seqscans);
        (combine & 0xFF) | ((workers & 0x3F) << 8) | (sync_scans << 14)
    }

    fn unpack_reloadable_scalars(bits: u32) -> (u64, u64, bool) {
        (u64::from(bits & 0xFF), u64::from((bits >> 8) & 0x3F), (bits & (1 << 14)) != 0)
    }

    pub fn new(settings: IoSettings) -> Self {
        let pm = IoPostmasterSettings {
            io_max_combine_limit_blocks: settings.io_max_combine_limit_blocks,
            io_method: settings.io_method,
            io_max_concurrency: settings.io_max_concurrency,
            ignore_system_indexes: settings.ignore_system_indexes,
        };
        let rl_bits = Self::pack_reloadable_scalars(
            settings.io_combine_limit_blocks,
            settings.io_workers,
            settings.synchronize_seqscans,
        );
        Self {
            postmaster_bits: AtomicU32::new(Self::pack_postmaster(pm)),
            reloadable_bits: AtomicU32::new(rl_bits),
            strings: RwLock::new(IoStringSettings {
                extension_control_path: settings.extension_control_path,
                backtrace_functions: settings.backtrace_functions,
            }),
        }
    }

    pub fn store_postmaster(&self, settings: IoPostmasterSettings) {
        self.postmaster_bits.store(Self::pack_postmaster(settings), Ordering::Release);
    }

    pub fn store_reloadable(&self, settings: IoReloadableSettings) {
        let bits = Self::pack_reloadable_scalars(
            settings.io_combine_limit_blocks,
            settings.io_workers,
            settings.synchronize_seqscans,
        );
        let mut strings = self.strings.write().unwrap_or_else(|e| e.into_inner());
        self.reloadable_bits.store(bits, Ordering::Release);
        strings.extension_control_path = settings.extension_control_path;
        strings.backtrace_functions = settings.backtrace_functions;
    }

    pub fn load(&self) -> IoSettings {
        let strings = self.strings.read().unwrap_or_else(|e| e.into_inner());
        let pm = Self::unpack_postmaster(self.postmaster_bits.load(Ordering::Acquire));
        let (combine, workers, sync_scans) =
            Self::unpack_reloadable_scalars(self.reloadable_bits.load(Ordering::Acquire));
        IoSettings {
            io_combine_limit_blocks: combine,
            io_max_combine_limit_blocks: pm.io_max_combine_limit_blocks,
            io_method: pm.io_method,
            io_max_concurrency: pm.io_max_concurrency,
            io_workers: workers,
            extension_control_path: strings.extension_control_path.clone(),
            synchronize_seqscans: sync_scans,
            ignore_system_indexes: pm.ignore_system_indexes,
            backtrace_functions: strings.backtrace_functions.clone(),
        }
    }

    /// Lock-free effective `io_combine_limit` in 8 KiB blocks (clamped by `io_max_combine_limit`).
    pub fn effective_io_combine_limit_blocks(&self) -> u64 {
        let combine = u64::from(self.reloadable_bits.load(Ordering::Acquire) & 0xFF);
        let max_combine = u64::from(self.postmaster_bits.load(Ordering::Acquire) & 0xFF);
        combine.min(max_combine)
    }

    /// Lock-free read of `synchronize_seqscans`.
    pub fn synchronize_seqscans(&self) -> bool {
        (self.reloadable_bits.load(Ordering::Acquire) & (1 << 14)) != 0
    }

    /// Lock-free read of `ignore_system_indexes`.
    pub fn ignore_system_indexes(&self) -> bool {
        (self.postmaster_bits.load(Ordering::Acquire) & (1 << 10)) != 0
    }
}

impl Default for AtomicIoSettings {
    fn default() -> Self {
        Self::new(IoSettings::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_pg18() {
        let cfg = IoSettings::default();
        assert_eq!(cfg.io_combine_limit_blocks, 16);
        assert_eq!(cfg.io_max_combine_limit_blocks, 16);
        assert_eq!(cfg.effective_io_combine_limit_blocks(), 16);
        assert_eq!(cfg.effective_io_combine_limit_bytes(), 16 * 8192);
        assert_eq!(cfg.io_method, IoMethod::Worker);
        assert_eq!(cfg.io_max_concurrency, 64);
        assert_eq!(cfg.io_workers, 3);
        assert_eq!(cfg.extension_control_path, "$system");
        assert!(cfg.synchronize_seqscans);
        assert!(!cfg.ignore_system_indexes);
        assert_eq!(cfg.backtrace_functions, "");
    }

    #[test]
    fn io_method_parse_and_roundtrip() {
        assert_eq!(IoMethod::parse("sync").unwrap(), IoMethod::Sync);
        assert_eq!(IoMethod::parse("WORKER").unwrap(), IoMethod::Worker);
        assert_eq!(IoMethod::parse("Io_Uring").unwrap(), IoMethod::IoUring);
        assert!(IoMethod::parse(" sync ").is_err());
        for m in [IoMethod::Sync, IoMethod::Worker, IoMethod::IoUring] {
            assert_eq!(IoMethod::from_u8(m.to_u8()), m);
            assert_eq!(IoMethod::parse(m.as_str()).unwrap(), m);
        }
        let err = IoMethod::parse("epoll").unwrap_err();
        assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(err.message, "invalid value for parameter \"io_method\": \"epoll\"");
        assert_eq!(err.hint.as_deref(), Some("Available values: sync, worker, io_uring."));
    }

    #[test]
    fn effective_io_combine_limit_clamps_to_max() {
        let mut cfg = IoSettings {
            io_combine_limit_blocks: 32,
            io_max_combine_limit_blocks: 8,
            ..Default::default()
        };
        assert_eq!(cfg.effective_io_combine_limit_blocks(), 8);
        assert_eq!(cfg.effective_io_combine_limit_bytes(), 8 * 8192);

        cfg.io_combine_limit_blocks = 4;
        assert_eq!(cfg.effective_io_combine_limit_blocks(), 4);
        assert_eq!(cfg.effective_io_combine_limit_bytes(), 4 * 8192);

        cfg.io_combine_limit_blocks = 8;
        assert_eq!(cfg.effective_io_combine_limit_blocks(), 8);
    }

    #[test]
    fn atomic_store_clamps_and_roundtrips() {
        let atom = AtomicIoSettings::default();
        atom.store_postmaster(IoPostmasterSettings {
            io_max_combine_limit_blocks: 0,
            io_method: IoMethod::Sync,
            io_max_concurrency: -99,
            ignore_system_indexes: true,
        });
        atom.store_reloadable(IoReloadableSettings {
            io_combine_limit_blocks: 999,
            io_workers: 0,
            synchronize_seqscans: false,
            extension_control_path: "/opt/ext:$system".to_string(),
            backtrace_functions: "foo,bar".to_string(),
        });
        let low = atom.load();
        assert_eq!(low.io_max_combine_limit_blocks, IO_MAX_COMBINE_LIMIT_MIN);
        assert_eq!(low.io_method, IoMethod::Sync);
        assert_eq!(low.io_max_concurrency, IO_MAX_CONCURRENCY_MIN);
        assert!(low.ignore_system_indexes);
        assert_eq!(low.io_combine_limit_blocks, IO_COMBINE_LIMIT_MAX);
        assert_eq!(low.effective_io_combine_limit_blocks(), IO_MAX_COMBINE_LIMIT_MIN);
        assert_eq!(atom.effective_io_combine_limit_blocks(), IO_MAX_COMBINE_LIMIT_MIN);
        assert_eq!(low.io_workers, IO_WORKERS_MIN);
        assert!(!low.synchronize_seqscans);
        assert!(!atom.synchronize_seqscans());
        assert!(atom.ignore_system_indexes());
        assert_eq!(low.extension_control_path, "/opt/ext:$system");
        assert_eq!(low.backtrace_functions, "foo,bar");

        atom.store_postmaster(IoPostmasterSettings {
            io_max_combine_limit_blocks: 256,
            io_method: IoMethod::IoUring,
            io_max_concurrency: 5000,
            ignore_system_indexes: false,
        });
        atom.store_reloadable(IoReloadableSettings {
            io_combine_limit_blocks: 24,
            io_workers: 99,
            synchronize_seqscans: true,
            extension_control_path: "$system".to_string(),
            backtrace_functions: String::new(),
        });
        let high = atom.load();
        assert_eq!(high.io_max_combine_limit_blocks, IO_MAX_COMBINE_LIMIT_MAX);
        assert_eq!(high.io_method, IoMethod::IoUring);
        assert_eq!(high.io_max_concurrency, IO_MAX_CONCURRENCY_MAX);
        assert!(!high.ignore_system_indexes);
        assert_eq!(high.io_combine_limit_blocks, 24);
        assert_eq!(high.effective_io_combine_limit_blocks(), 24);
        assert_eq!(high.io_workers, IO_WORKERS_MAX);
        assert!(high.synchronize_seqscans);
        assert!(atom.synchronize_seqscans());
        assert!(!atom.ignore_system_indexes());
    }
}
