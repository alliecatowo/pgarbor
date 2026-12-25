//! Objects of the `intagg` extension as PostgreSQL 18.7 catalogs record them
//! (`contrib/intagg/intagg--1.1.sql`).
//!
//! Unregistered in this unit — wire into `contrib_scripts/mod.rs` and `contrib.rs`
//! (see unit `registrations`).

use super::super::contrib::{f, Script};

/// Version index 0 = `"1.1"` (default version of PostgreSQL 18.7).
pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[
        f(
            "int_agg_state",
            &[("internal", "", b'i'), ("int4", "", b'i')],
            "internal",
            false,
            "array_agg_transfn",
            true,
            b'v',
            false,
            b's',
        ),
        f(
            "int_agg_final_array",
            &[("internal", "", b'i')],
            "_int4",
            false,
            "array_agg_finalfn",
            true,
            b'v',
            false,
            b's',
        ),
        f(
            "int_array_enum",
            &[("_int4", "", b'i')],
            "int4",
            true,
            "array_unnest",
            true,
            b'i',
            true,
            b's',
        ),
    ],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];

/// Follow-up SQL statement from `contrib/intagg/intagg--1.1.sql`.
/// Note: `AggSpec` in `contrib.rs` does not support `STYPE = internal` or `FINALFUNC`, so the
/// aggregate definition must run via `Control::sql`.
#[allow(dead_code)]
pub(crate) static SQL: &[&str] = &[
    "CREATE AGGREGATE int_array_aggregate(int4) (SFUNC = int_agg_state, STYPE = internal, FINALFUNC = int_agg_final_array, PARALLEL = SAFE)",
];
