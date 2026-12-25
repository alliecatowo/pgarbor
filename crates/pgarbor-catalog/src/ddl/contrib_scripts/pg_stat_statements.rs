//! Objects of the `pg_stat_statements` extension as PostgreSQL 18.7 catalogs record them
//! (`contrib/pg_stat_statements/pg_stat_statements--1.4.sql` .. `--1.11--1.12.sql`).
//!
//! Unregistered in this unit — wire into `contrib_scripts/mod.rs`, `contrib.rs`, and
//! `contrib_sql.rs` (plus the executor/virtual-function dispatch for symbols
//! `pg_stat_statements_1_12`, `pg_stat_statements_info`, and
//! `pg_stat_statements_reset_1_11`).

use super::super::contrib::{f, Script};

/// Output arguments of `pg_stat_statements(showtext boolean)` v1.12 (52 columns).
const PGSS_1_12_ARGS: &[(&str, &str, u8)] = &[
    ("bool", "showtext", b'i'),
    ("oid", "userid", b'o'),
    ("oid", "dbid", b'o'),
    ("bool", "toplevel", b'o'),
    ("int8", "queryid", b'o'),
    ("text", "query", b'o'),
    ("int8", "plans", b'o'),
    ("float8", "total_plan_time", b'o'),
    ("float8", "min_plan_time", b'o'),
    ("float8", "max_plan_time", b'o'),
    ("float8", "mean_plan_time", b'o'),
    ("float8", "stddev_plan_time", b'o'),
    ("int8", "calls", b'o'),
    ("float8", "total_exec_time", b'o'),
    ("float8", "min_exec_time", b'o'),
    ("float8", "max_exec_time", b'o'),
    ("float8", "mean_exec_time", b'o'),
    ("float8", "stddev_exec_time", b'o'),
    ("int8", "rows", b'o'),
    ("int8", "shared_blks_hit", b'o'),
    ("int8", "shared_blks_read", b'o'),
    ("int8", "shared_blks_dirtied", b'o'),
    ("int8", "shared_blks_written", b'o'),
    ("int8", "local_blks_hit", b'o'),
    ("int8", "local_blks_read", b'o'),
    ("int8", "local_blks_dirtied", b'o'),
    ("int8", "local_blks_written", b'o'),
    ("int8", "temp_blks_read", b'o'),
    ("int8", "temp_blks_written", b'o'),
    ("float8", "shared_blk_read_time", b'o'),
    ("float8", "shared_blk_write_time", b'o'),
    ("float8", "local_blk_read_time", b'o'),
    ("float8", "local_blk_write_time", b'o'),
    ("float8", "temp_blk_read_time", b'o'),
    ("float8", "temp_blk_write_time", b'o'),
    ("int8", "wal_records", b'o'),
    ("int8", "wal_fpi", b'o'),
    ("numeric", "wal_bytes", b'o'),
    ("int8", "wal_buffers_full", b'o'),
    ("int8", "jit_functions", b'o'),
    ("float8", "jit_generation_time", b'o'),
    ("int8", "jit_inlining_count", b'o'),
    ("float8", "jit_inlining_time", b'o'),
    ("int8", "jit_optimization_count", b'o'),
    ("float8", "jit_optimization_time", b'o'),
    ("int8", "jit_emission_count", b'o'),
    ("float8", "jit_emission_time", b'o'),
    ("int8", "jit_deform_count", b'o'),
    ("float8", "jit_deform_time", b'o'),
    ("int8", "parallel_workers_to_launch", b'o'),
    ("int8", "parallel_workers_launched", b'o'),
    ("timestamptz", "stats_since", b'o'),
    ("timestamptz", "minmax_stats_since", b'o'),
];

/// Version index 0 = `"1.12"` (default version of PostgreSQL 18.7).
pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[
        f("pg_stat_statements", PGSS_1_12_ARGS, "record", true, "pg_stat_statements_1_12", false, b'v', true, b's'),
        f(
            "pg_stat_statements_info",
            &[("int8", "dealloc", b'o'), ("timestamptz", "stats_reset", b'o')],
            "record",
            false,
            "pg_stat_statements_info",
            false,
            b'v',
            true,
            b's',
        ),
        f(
            "pg_stat_statements_reset",
            &[("oid", "userid", b'i'), ("oid", "dbid", b'i'), ("int8", "queryid", b'i'), ("bool", "minmax_only", b'i')],
            "timestamptz",
            false,
            "pg_stat_statements_reset_1_11",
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

/// Follow-up SQL statements to register as `contrib_sql::PG_STAT_STATEMENTS` once wired.
/// Note: `pg_stat_statements_reset` defaults (`DEFAULT 0`, `DEFAULT false`) require either
/// `FunctionSpec` default-arg support or a SQL `CREATE OR REPLACE FUNCTION` override.
#[allow(dead_code)]
pub(crate) static SQL: &[&str] = &[
    "CREATE VIEW pg_stat_statements AS SELECT * FROM pg_stat_statements(true)",
    "GRANT SELECT ON pg_stat_statements TO PUBLIC",
    "CREATE VIEW pg_stat_statements_info AS SELECT * FROM pg_stat_statements_info()",
    "GRANT SELECT ON pg_stat_statements_info TO PUBLIC",
    "REVOKE ALL ON FUNCTION pg_stat_statements_reset(oid, oid, bigint, boolean) FROM PUBLIC",
];
