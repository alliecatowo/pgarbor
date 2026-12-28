//! Objects of the `pg_logicalinspect` extension (`pg_logicalinspect--1.0.sql`).
//!
//! Native zero-dependency implementation backed by `crates/pgarbor-exec/src/contrib_inspect.rs`.
//! Matches PostgreSQL 18.7 signatures, OUT column names, volatility, strictness, parallel safety,
//! and `pg_read_server_files` execute grants. Strictly validates snapshot filenames matching
//! `contrib/pg_logicalinspect/pg_logicalinspect.c` and reports missing files cleanly with 58P01.

use super::super::contrib::{f, Script};

const LOGICAL_SNAPSHOT_META_ARGS: &[(&str, &str, u8)] = &[
    ("text", "filename", b'i'),
    ("int4", "magic", b'o'),
    ("int8", "checksum", b'o'),
    ("int4", "version", b'o'),
];

const LOGICAL_SNAPSHOT_INFO_ARGS: &[(&str, &str, u8)] = &[
    ("text", "filename", b'i'),
    ("text", "state", b'o'),
    ("xid", "xmin", b'o'),
    ("xid", "xmax", b'o'),
    ("pg_lsn", "start_decoding_at", b'o'),
    ("pg_lsn", "two_phase_at", b'o'),
    ("xid", "initial_xmin_horizon", b'o'),
    ("bool", "building_full_snapshot", b'o'),
    ("bool", "in_slot_creation", b'o'),
    ("pg_lsn", "last_serialized_snapshot", b'o'),
    ("xid", "next_phase_at", b'o'),
    ("int4", "committed_count", b'o'),
    ("_xid", "committed_xip", b'o'),
    ("int4", "catchange_count", b'o'),
    ("_xid", "catchange_xip", b'o'),
];

/// Version index 0 = `"1.0"` (default version of PostgreSQL 18.7).
pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[
        f(
            "pg_get_logical_snapshot_meta",
            LOGICAL_SNAPSHOT_META_ARGS,
            "record",
            false,
            "pg_get_logical_snapshot_meta",
            false,
            b'v',
            true,
            b's',
        ),
        f(
            "pg_get_logical_snapshot_info",
            LOGICAL_SNAPSHOT_INFO_ARGS,
            "record",
            false,
            "pg_get_logical_snapshot_info",
            false,
            b'v',
            true,
            b's',
        ),
    ],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];

/// Follow-up SQL matching PostgreSQL 18.7 `pg_read_server_files` execute grants.
pub(crate) static SQL: &[&str] = &[
    "REVOKE EXECUTE ON FUNCTION pg_get_logical_snapshot_meta(text) FROM PUBLIC",
    "GRANT EXECUTE ON FUNCTION pg_get_logical_snapshot_meta(text) TO pg_read_server_files",
    "REVOKE EXECUTE ON FUNCTION pg_get_logical_snapshot_info(text) FROM PUBLIC",
    "GRANT EXECUTE ON FUNCTION pg_get_logical_snapshot_info(text) TO pg_read_server_files",
];
