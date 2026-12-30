//! Objects of the `intagg` extension as PostgreSQL 18.7 catalogs record them
//! (`contrib/intagg/intagg--1.1.sql`).

use super::super::contrib::{f, Script, FnAttrs};

/// Version index 0 = `"1.1"` (default version of PostgreSQL 18.7).
pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[
        f(
            "int_agg_state",
            &[("internal", "", b'i'), ("int4", "", b'i')],
            "internal",
            "array_agg_transfn", FnAttrs { retset: false, internal: true, volatility: b'v', strict: false, parallel: b's' }),
        f(
            "int_agg_final_array",
            &[("internal", "", b'i')],
            "_int4",
            "array_agg_finalfn", FnAttrs { retset: false, internal: true, volatility: b'v', strict: false, parallel: b's' }),
        f(
            "int_array_enum",
            &[("_int4", "", b'i')],
            "int4",
            "array_unnest", FnAttrs { retset: true, internal: true, volatility: b'i', strict: true, parallel: b's' }),
    ],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];

/// Follow-up SQL statement from `contrib/intagg/intagg--1.1.sql`.
pub(crate) static SQL: &[&str] = &[
    "CREATE AGGREGATE int_array_aggregate(int4) (SFUNC = int_agg_state, STYPE = internal, FINALFUNC = int_agg_final_array, PARALLEL = SAFE)",
];
