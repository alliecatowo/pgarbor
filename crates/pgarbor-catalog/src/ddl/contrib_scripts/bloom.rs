//! Objects of the `bloom` extension as PostgreSQL 18.7 catalogs record them
//! (`contrib/bloom/bloom--1.0.sql`).
//!
//! Unregistered in this unit — wire into `contrib_scripts/mod.rs` and `contrib.rs`
//! (see unit `registrations`).

use super::super::contrib::{f, Script};

/// Version index 0 = `"1.0"` (default version of PostgreSQL 18.7).
pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[f(
        "blhandler",
        &[("internal", "", b'i')],
        "index_am_handler",
        false,
        "blhandler",
        false,
        b'v',
        false,
        b'u',
    )],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];

/// Follow-up SQL statements from `contrib/bloom/bloom--1.0.sql`.
/// Requires `CREATE ACCESS METHOD bloom TYPE INDEX HANDLER blhandler` and `IndexAmRoutine`
/// hook support in the catalog/executor before enabling.
#[allow(dead_code)]
pub(crate) static SQL: &[&str] = &[
    "CREATE ACCESS METHOD bloom TYPE INDEX HANDLER blhandler",
    "COMMENT ON ACCESS METHOD bloom IS 'bloom index access method'",
    "CREATE OPERATOR CLASS int4_ops DEFAULT FOR TYPE int4 USING bloom AS OPERATOR 1 =(int4, int4), FUNCTION 1 hashint4(int4)",
    "CREATE OPERATOR CLASS text_ops DEFAULT FOR TYPE text USING bloom AS OPERATOR 1 =(text, text), FUNCTION 1 hashtext(text)",
];
