//! Objects of the `pg_walinspect` extension (`pg_walinspect--1.0.sql` / `--1.0--1.1.sql`).
//!
//! Native zero-dependency implementation backed by `crates/pgarbor-exec/src/contrib_inspect.rs`.
//! Matches PostgreSQL 18.7 signatures, OUT column names, defaults, volatility, strictness,
//! parallel safety, and `pg_read_server_files` execute grants. Returns honest empty sets for
//! PGArbor's WAL-less CoW engine after validating input LSNs.

use super::super::contrib::{f, f_defaults, Script, FnAttrs};

const WAL_RECORD_INFO_ARGS: &[(&str, &str, u8)] = &[
    ("pg_lsn", "in_lsn", b'i'),
    ("pg_lsn", "start_lsn", b'o'),
    ("pg_lsn", "end_lsn", b'o'),
    ("pg_lsn", "prev_lsn", b'o'),
    ("xid", "xid", b'o'),
    ("text", "resource_manager", b'o'),
    ("text", "record_type", b'o'),
    ("int4", "record_length", b'o'),
    ("int4", "main_data_length", b'o'),
    ("int4", "fpi_length", b'o'),
    ("text", "description", b'o'),
    ("text", "block_ref", b'o'),
];

const WAL_RECORDS_INFO_ARGS: &[(&str, &str, u8)] = &[
    ("pg_lsn", "start_lsn", b'i'),
    ("pg_lsn", "end_lsn", b'i'),
    ("pg_lsn", "start_lsn", b'o'),
    ("pg_lsn", "end_lsn", b'o'),
    ("pg_lsn", "prev_lsn", b'o'),
    ("xid", "xid", b'o'),
    ("text", "resource_manager", b'o'),
    ("text", "record_type", b'o'),
    ("int4", "record_length", b'o'),
    ("int4", "main_data_length", b'o'),
    ("int4", "fpi_length", b'o'),
    ("text", "description", b'o'),
    ("text", "block_ref", b'o'),
];

const WAL_RECORDS_TILL_END_ARGS: &[(&str, &str, u8)] = &[
    ("pg_lsn", "start_lsn", b'i'),
    ("pg_lsn", "start_lsn", b'o'),
    ("pg_lsn", "end_lsn", b'o'),
    ("pg_lsn", "prev_lsn", b'o'),
    ("xid", "xid", b'o'),
    ("text", "resource_manager", b'o'),
    ("text", "record_type", b'o'),
    ("int4", "record_length", b'o'),
    ("int4", "main_data_length", b'o'),
    ("int4", "fpi_length", b'o'),
    ("text", "description", b'o'),
    ("text", "block_ref", b'o'),
];

const WAL_STATS_ARGS: &[(&str, &str, u8)] = &[
    ("pg_lsn", "start_lsn", b'i'),
    ("pg_lsn", "end_lsn", b'i'),
    ("bool", "per_record", b'i'),
    ("text", "resource_manager/record_type", b'o'),
    ("int8", "count", b'o'),
    ("float8", "count_percentage", b'o'),
    ("int8", "record_size", b'o'),
    ("float8", "record_size_percentage", b'o'),
    ("int8", "fpi_size", b'o'),
    ("float8", "fpi_size_percentage", b'o'),
    ("int8", "combined_size", b'o'),
    ("float8", "combined_size_percentage", b'o'),
];

const WAL_STATS_TILL_END_ARGS: &[(&str, &str, u8)] = &[
    ("pg_lsn", "start_lsn", b'i'),
    ("bool", "per_record", b'i'),
    ("text", "resource_manager/record_type", b'o'),
    ("int8", "count", b'o'),
    ("float8", "count_percentage", b'o'),
    ("int8", "record_size", b'o'),
    ("float8", "record_size_percentage", b'o'),
    ("int8", "fpi_size", b'o'),
    ("float8", "fpi_size_percentage", b'o'),
    ("int8", "combined_size", b'o'),
    ("float8", "combined_size_percentage", b'o'),
];

const WAL_BLOCK_INFO_ARGS: &[(&str, &str, u8)] = &[
    ("pg_lsn", "start_lsn", b'i'),
    ("pg_lsn", "end_lsn", b'i'),
    ("bool", "show_data", b'i'),
    ("pg_lsn", "start_lsn", b'o'),
    ("pg_lsn", "end_lsn", b'o'),
    ("pg_lsn", "prev_lsn", b'o'),
    ("int2", "block_id", b'o'),
    ("oid", "reltablespace", b'o'),
    ("oid", "reldatabase", b'o'),
    ("oid", "relfilenode", b'o'),
    ("int2", "relforknumber", b'o'),
    ("int8", "relblocknumber", b'o'),
    ("xid", "xid", b'o'),
    ("text", "resource_manager", b'o'),
    ("text", "record_type", b'o'),
    ("int4", "record_length", b'o'),
    ("int4", "main_data_length", b'o'),
    ("int4", "block_data_length", b'o'),
    ("int4", "block_fpi_length", b'o'),
    ("_text", "block_fpi_info", b'o'),
    ("text", "description", b'o'),
    ("bytea", "block_data", b'o'),
    ("bytea", "block_fpi_data", b'o'),
];

/// Version index 0 = `"1.1"` (default version of PostgreSQL 18.7).
pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[
        f("pg_get_wal_record_info", WAL_RECORD_INFO_ARGS, "record", "pg_get_wal_record_info", FnAttrs { retset: false, internal: false, volatility: b'v', strict: true, parallel: b's' }),
        f("pg_get_wal_records_info", WAL_RECORDS_INFO_ARGS, "record", "pg_get_wal_records_info", FnAttrs { retset: true, internal: false, volatility: b'v', strict: true, parallel: b's' }),
        f(
            "pg_get_wal_records_info_till_end_of_wal",
            WAL_RECORDS_TILL_END_ARGS,
            "record",
            "pg_get_wal_records_info_till_end_of_wal", FnAttrs { retset: true, internal: false, volatility: b'v', strict: true, parallel: b's' }),
        f_defaults("pg_get_wal_stats", WAL_STATS_ARGS, &["false"], "record", "pg_get_wal_stats", FnAttrs { retset: true, internal: false, volatility: b'v', strict: true, parallel: b's' }),
        f_defaults(
            "pg_get_wal_stats_till_end_of_wal",
            WAL_STATS_TILL_END_ARGS,
            &["false"],
            "record",
            "pg_get_wal_stats_till_end_of_wal", FnAttrs { retset: true, internal: false, volatility: b'v', strict: true, parallel: b's' }),
        f_defaults("pg_get_wal_block_info", WAL_BLOCK_INFO_ARGS, &["true"], "record", "pg_get_wal_block_info", FnAttrs { retset: true, internal: false, volatility: b'v', strict: true, parallel: b's' }),
    ],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];

/// Follow-up SQL matching PostgreSQL 18.7 `pg_read_server_files` execute grants.
pub(crate) static SQL: &[&str] = &[
    "REVOKE EXECUTE ON FUNCTION pg_get_wal_record_info(pg_lsn) FROM PUBLIC",
    "GRANT EXECUTE ON FUNCTION pg_get_wal_record_info(pg_lsn) TO pg_read_server_files",
    "REVOKE EXECUTE ON FUNCTION pg_get_wal_records_info(pg_lsn, pg_lsn) FROM PUBLIC",
    "GRANT EXECUTE ON FUNCTION pg_get_wal_records_info(pg_lsn, pg_lsn) TO pg_read_server_files",
    "REVOKE EXECUTE ON FUNCTION pg_get_wal_records_info_till_end_of_wal(pg_lsn) FROM PUBLIC",
    "GRANT EXECUTE ON FUNCTION pg_get_wal_records_info_till_end_of_wal(pg_lsn) TO pg_read_server_files",
    "REVOKE EXECUTE ON FUNCTION pg_get_wal_stats(pg_lsn, pg_lsn, boolean) FROM PUBLIC",
    "GRANT EXECUTE ON FUNCTION pg_get_wal_stats(pg_lsn, pg_lsn, boolean) TO pg_read_server_files",
    "REVOKE EXECUTE ON FUNCTION pg_get_wal_stats_till_end_of_wal(pg_lsn, boolean) FROM PUBLIC",
    "GRANT EXECUTE ON FUNCTION pg_get_wal_stats_till_end_of_wal(pg_lsn, boolean) TO pg_read_server_files",
    "REVOKE EXECUTE ON FUNCTION pg_get_wal_block_info(pg_lsn, pg_lsn, boolean) FROM PUBLIC",
    "GRANT EXECUTE ON FUNCTION pg_get_wal_block_info(pg_lsn, pg_lsn, boolean) TO pg_read_server_files",
];
