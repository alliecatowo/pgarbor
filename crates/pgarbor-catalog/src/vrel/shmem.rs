//! `pg_shmem_allocations_numa`: a view over `pg_get_shmem_allocations_numa()`.
//!
//! PostgreSQL's function starts with `pg_numa_init()`, and without libnuma that fails, so it raises
//! `elog(ERROR)` on every call. PGArbor is built without libnuma (`pg_numa_available()` is false, as
//! on the pinned oracle), so the view raises the same error for every scan. The error is
//! `INTERNAL_ERROR` (XX000) in PostgreSQL too, because `elog` assigns that code.
use pgarbor_common::{Oid, PgError, Result};

use super::{Row, ScanContext, ScanRequest, VirtualRelation};
use crate::builtin::relid;

/// The message PostgreSQL 18.6 raises when libnuma is missing or NUMA is unsupported.
pub const NUMA_UNAVAILABLE: &str = "libnuma initialization failed or NUMA is not supported on this platform";

/// `pg_catalog.pg_shmem_allocations_numa`.
#[derive(Clone, Copy, Debug)]
pub struct ShmemAllocationsNuma;

impl VirtualRelation for ShmemAllocationsNuma {
    fn oid(&self) -> Oid {
        relid::PG_SHMEM_ALLOCATIONS_NUMA
    }

    fn scan(&self, _ctx: &ScanContext, _req: &ScanRequest) -> Result<Vec<Row>> {
        Err(PgError::internal(NUMA_UNAVAILABLE))
    }
}

/// Every relation this file serves.
pub static RELATIONS: &[&dyn VirtualRelation] = &[&ShmemAllocationsNuma];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::NullSessionInfo;
    use crate::testing;
    use pgarbor_types::IoConfig;

    #[test]
    fn numa_view_raises_the_libnuma_error() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        let io = IoConfig::default();
        let session = NullSessionInfo;
        let ctx = ScanContext { env: &env, session: &session, io_config: &io };
        let err = ShmemAllocationsNuma.scan(&ctx, &ScanRequest::all()).expect_err("no libnuma in this build");
        assert_eq!(err.message, NUMA_UNAVAILABLE);
        assert_eq!(err.sqlstate, pgarbor_common::SqlState::INTERNAL_ERROR);
    }
}
