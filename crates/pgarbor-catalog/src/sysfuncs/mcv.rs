//! `pg_mcv_list_items(pg_mcv_list)` (PG `pg_stats_ext_mcvlist_items`, `extended_stats.c`): one row
//! per item of a multivariate most-common-values list. `index`, `values` (each value printed through
//! the type of its dimension), `nulls`, `frequency` and `base_frequency`. The argument is strict, so
//! a NULL list gives no rows without reaching this function.

use pgarbor_common::{PgError, Result};
use pgarbor_types::array::Array;
use pgarbor_types::catalog_data::BuiltinProc;
use pgarbor_types::context::IoCtx;
use pgarbor_types::{Datum, TypeId};

use super::CatalogCallCtx;
use crate::model::stats::decode_mcv_list;

pub const NAMES: &[&str] = &["pg_mcv_list_items"];
pub const SET_NAMES: &[&str] = &["pg_mcv_list_items"];

pub fn call_set(ctx: &CatalogCallCtx, proc: &BuiltinProc, args: &[Datum]) -> Result<Vec<Datum>> {
    let [Datum::Bytea(bytes)] = args else {
        return Err(PgError::internal(format!("{}: unexpected arguments", proc.name)));
    };
    let (types, items) = decode_mcv_list(bytes)
        .map_err(|e| PgError::internal(format!("invalid multivariate MCV list: {e}")))?;
    let io = IoCtx::new(ctx.env, ctx.io_config);
    let mut rows = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let mut values = Vec::with_capacity(item.values.len());
        let mut nulls = Vec::with_capacity(item.values.len());
        for (i, v) in item.values.iter().enumerate() {
            nulls.push(Datum::Bool(v.is_null()));
            values.push(if v.is_null() {
                Datum::Null
            } else {
                let ty = types.get(i).map_or(TypeId::TEXT, |oid| TypeId::of(*oid));
                Datum::Text(pgarbor_types::io::output(&io, ty, v)?)
            });
        }
        rows.push(Datum::record(vec![
            Datum::Int4(i32::try_from(index).unwrap_or(i32::MAX)),
            Datum::array(Array::from_vec(TypeId::TEXT.oid, values)),
            Datum::array(Array::from_vec(TypeId::BOOL.oid, nulls)),
            Datum::Float8(item.frequency),
            Datum::Float8(item.base_frequency),
        ]));
    }
    Ok(rows)
}
