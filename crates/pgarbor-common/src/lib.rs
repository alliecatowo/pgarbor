//! Shared contracts for every PGArbor crate (ARCH-04, ARCH-05, ARCH-06).
//!
//! CONTRACT: everything public in this crate is frozen at `contracts-v1`.
//! Changes require an amendment ticket under `contracts/amendments/`.

/// The PostgreSQL release PGArbor behaves as: what `SHOW server_version`, `version()` and `pg_config` print.
pub const PG_VERSION: &str = "18.7";

pub mod block_hook;
pub mod crypto;
pub mod error;
pub mod time;
pub mod ids;
pub mod kv;
pub mod iocounts;
pub mod memcount;
pub mod page;
pub mod relstats;
pub mod rowver;
pub mod secret;
pub mod serverstats;
pub mod shared_keys;
pub mod stats_keys;
pub mod stack;
pub mod sync_standby_syntax;
pub mod xid_horizon;

pub use error::{PgError, Result, Severity, SqlState};
pub use ids::{BranchId, CommitSeq, DatabaseUuid, Oid, PageId, RelId, TxnId, FIRST_NORMAL_OID};
pub use kv::{KvIter, KvRead, KvWrite, MemKv, SpaceId};
pub use rowver::{LongValue, RowHeader, FROZEN_XID};
pub use secret::{zeroize_bytes, zeroize_slice};
