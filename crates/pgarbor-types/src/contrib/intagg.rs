//! The `intagg` extension (`contrib/intagg/intagg--1.1.sql`).
//!
//! In PostgreSQL 18.7, `intagg` is a thin SQL wrapper over the internal functions
//! `array_agg_transfn`, `array_agg_finalfn`, and `array_unnest`:
//! * `int_agg_state(internal, int4) -> internal` (`array_agg_transfn`)
//! * `int_agg_final_array(internal) -> int4[]` (`array_agg_finalfn`)
//! * `int_array_enum(int4[]) -> SETOF int4` (`array_unnest`)
//! * `int_array_aggregate(int4)` aggregate (`STYPE = internal`, `FINALFUNC = int_agg_final_array`)
//!
//! Executor hooks for `internal`-state aggregates and `LANGUAGE INTERNAL` functions outside
//! `pg_catalog` are reported in unit `risks`.

use pgarbor_common::{PgError, Result};

use super::{Output, LEASE};
use crate::array::Array;
use crate::datum::Datum;
use crate::oids;

/// Accumulator helper matching PG `array_agg_transfn` semantics for `int4` inputs (including NULLs).
pub fn int_agg_state(state: &mut Vec<Datum>, value: Option<i32>) {
    match value {
        Some(n) => state.push(Datum::Int4(n)),
        None => state.push(Datum::Null),
    }
}

/// Finalizer helper matching PG `array_agg_finalfn`: returns `NULL` when no rows were accumulated,
/// otherwise a 1-D `int4[]` array.
pub fn int_agg_final_array(state: Vec<Datum>) -> Datum {
    if state.is_empty() {
        Datum::Null
    } else {
        Datum::Array(Box::new(Array::from_vec(oids::INT4, state)))
    }
}

/// PG `int_array_enum` (`array_unnest`): expand an `int4[]` array into rows.
pub fn int_array_enum(arr: &Array) -> Vec<Datum> {
    arr.items.clone()
}

/// Contrib symbol dispatch for `intagg` functions when invoked by symbol name.
pub fn call(symbol: &str, args: &[Datum]) -> Result<Option<Output>> {
    match symbol {
        "int_array_enum" => {
            let Some(arr) = args.first().and_then(Datum::as_array) else {
                return Err(PgError::internal("int_array_enum argument is not an array"));
            };
            Ok(Some(Output::Set(int_array_enum(arr))))
        }
        "int_agg_state" | "int_agg_final_array" => Err(PgError::unimplemented(
            LEASE,
            format!("intagg {symbol}: requires internal-state aggregate executor hook"),
        )),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregate_and_enum_match_pg187_null_behavior() {
        let empty = Vec::new();
        assert!(int_agg_final_array(empty).is_null());

        let mut state = Vec::new();
        int_agg_state(&mut state, Some(1));
        int_agg_state(&mut state, None);
        int_agg_state(&mut state, Some(3));
        let finalized = int_agg_final_array(state);
        let arr = finalized.as_array().expect("int4[]");
        assert_eq!(arr.elem, oids::INT4);
        assert_eq!(int_array_enum(arr), vec![Datum::Int4(1), Datum::Null, Datum::Int4(3)]);

        let err = call("int_agg_state", &[]).err().expect("requires internal hook");
        assert_eq!(err.sqlstate.code(), "0A000");
    }
}
