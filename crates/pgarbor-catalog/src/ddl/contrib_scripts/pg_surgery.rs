//! Objects of the `pg_surgery` extension (`pg_surgery--1.0.sql`).
//!
//! Native zero-dependency implementation backed by `crates/pgarbor-exec/src/contrib_inspect.rs`.
//! Matches PostgreSQL 18.7 signatures, return types, volatility, strictness, parallel safety,
//! `REVOKE EXECUTE ... FROM PUBLIC`, error messages, SQLSTATEs, and NOTICE messages.

use super::super::contrib::{f, Script};

/// Version index 0 = `"1.0"` (default version of PostgreSQL 18.7).
pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[
        f(
            "heap_force_kill",
            &[("regclass", "reloid", b'i'), ("_tid", "tids", b'i')],
            "void",
            false,
            "heap_force_kill",
            false,
            b'v',
            true,
            b'u',
        ),
        f(
            "heap_force_freeze",
            &[("regclass", "reloid", b'i'), ("_tid", "tids", b'i')],
            "void",
            false,
            "heap_force_freeze",
            false,
            b'v',
            true,
            b'u',
        ),
    ],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];

/// Follow-up SQL applying PostgreSQL 18.7 superuser-only grants.
pub(crate) static SQL: &[&str] = &[
    "REVOKE EXECUTE ON FUNCTION heap_force_kill(regclass, tid[]) FROM PUBLIC",
    "REVOKE EXECUTE ON FUNCTION heap_force_freeze(regclass, tid[]) FROM PUBLIC",
];
