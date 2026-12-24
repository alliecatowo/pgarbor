//! `pg_indexam_progress_phasename(am oid, phase int8) -> text` (PG `amutils.c`, and the per-AM
//! `ambuildphasename` of `nbtutils.c`, `ginutil.c`). Lease CAT-49.
//!
//! The phase numbers are the `PROGRESS_*` constants of the index access methods that report
//! index build progress: btree and GIN. Hash, GiST, SP-GiST and BRIN report no phase names, and
//! neither does an OID that is not an index access method: all of them give NULL, as PostgreSQL
//! does (it looks the routine up with `noerror`). The phase argument is an `int64` in PostgreSQL
//! 18.7, so a value outside the table is NULL on every platform.

use super::CatalogCallCtx;
use crate::index_am;
use crate::model::IndexMethod;
use pgarbor_common::Result;
use pgarbor_types::{Datum, catalog_data::BuiltinProc};

/// Scalar procs handled here.
pub const NAMES: &[&str] = &["pg_indexam_progress_phasename"];

/// Evaluate `pg_indexam_progress_phasename(am, phase)`.
pub fn call(ctx: &CatalogCallCtx, _proc: &BuiltinProc, args: &[Datum]) -> Result<Datum> {
    let (Some(am), Some(phase)) = (args.first().and_then(Datum::as_oid), args.get(1).and_then(Datum::as_i64)) else {
        return Ok(Datum::Null);
    };
    let name = index_am::method_of(ctx.env, am).and_then(|method| phase_name(method, phase));
    Ok(name.map_or(Datum::Null, |n| Datum::Text(n.to_string())))
}

/// PG `CREATEIDX_SUBPHASE_INITIALIZE` (1) is shared by every AM that reports the phase.
const INITIALIZE: i64 = 1;

fn phase_name(method: IndexMethod, phase: i64) -> Option<&'static str> {
    match method {
        IndexMethod::Btree => match phase {
            INITIALIZE => Some("initializing"),
            2 => Some("scanning table"),
            3 => Some("sorting live tuples"),
            4 => Some("sorting dead tuples"),
            5 => Some("loading tuples in tree"),
            _ => None,
        },
        IndexMethod::Gin => match phase {
            INITIALIZE => Some("initializing"),
            2 => Some("scanning table"),
            3 => Some("sorting tuples (workers)"),
            4 => Some("merging tuples (workers)"),
            5 => Some("sorting tuples"),
            6 => Some("merging tuples"),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Values from PostgreSQL 18.7: `SELECT pg_indexam_progress_phasename(403, 2)` is 'scanning table'.
    #[test]
    fn btree_and_gin_phase_names() {
        assert_eq!(phase_name(IndexMethod::Btree, 2), Some("scanning table"));
        assert_eq!(phase_name(IndexMethod::Btree, 5), Some("loading tuples in tree"));
        assert_eq!(phase_name(IndexMethod::Gin, 4), Some("merging tuples (workers)"));
        assert_eq!(phase_name(IndexMethod::Btree, 6), None);
        assert_eq!(phase_name(IndexMethod::Hash, 2), None);
    }
}
