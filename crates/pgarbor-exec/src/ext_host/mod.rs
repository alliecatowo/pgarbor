//! RFC 003 Milestone 0+1 foundation for loading compiled PostgreSQL 18 extensions out-of-process.
//!
//! This module provides the pure-sync engine-side building blocks without enabling `dlopen` in the
//! engine process or bypassing `CREATE FUNCTION ... LANGUAGE c` returning `0A000`:
//! - [`magic`]: PostgreSQL 18.7 `Pg_magic_struct` binary decoder and validator.
//! - [`loader`]: `$libdir` / `dynamic_library_path` / platform suffix resolution and `LOAD`
//!   privilege enforcement (`$libdir/plugins/` only for non-superusers).
//! - [`protocol`]: bounded `u32` LE length-framed JSON IPC codec and fail-closed hook diff checks.
//! - [`worker`]: pure-sync Unix `socketpair` session client ([`worker::HostClient`]) and loopback
//!   test worker (clean `0A000` stub on non-Unix / WASM targets).

pub mod loader;
pub mod magic;
pub mod protocol;
pub mod worker;

#[cfg(all(test, unix))]
mod abi_v18_tests;

pub use loader::{
    check_load_privilege, ext_host_enabled, ext_host_enabled_from, platform_dlsuffix,
    require_host_configured, resolve_library_path, LoaderConfig, ENV_ALLOW_UNSAFE_C_EXTENSIONS,
    ENV_PG_HOST_BIN,
};
pub use magic::{
    validate_magic, validate_magic_bytes, PgMagicStruct, PG_MAGIC_ABI_EXTRA, PG_MAGIC_FLOAT8BYVAL,
    PG_MAGIC_FUNCMAXARGS, PG_MAGIC_INDEXMAXKEYS, PG_MAGIC_NAMEDATALEN, PG_MAGIC_STRUCT_LEN,
    PG_MAGIC_VERSION,
};
pub use protocol::{
    encode_frame, read_frame, write_frame, HookRegistry, HookSnapshot, HostReply, HostRequest,
    MagicInfo, DEFAULT_MAX_FRAME_BYTES, HARD_MAX_FRAME_BYTES,
};
pub use worker::{HostClient, SpawnedHost};
