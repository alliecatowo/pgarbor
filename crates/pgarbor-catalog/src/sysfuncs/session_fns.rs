//! Session-identity and engine-state functions served from `SessionInfo` and the naming context.
//! Lease CAT-48. PG sources: `utils/adt/misc.c`, `utils/adt/name.c` (`current_user`, `session_user`),
//! `utils/misc/guc_funcs.c`, `utils/adt/pgstatfuncs.c`, `storage/lmgr/lockfuncs.c`,
//! `commands/prepare.c`, `utils/mmgr/portalmem.c`, `commands/extension.c`.
//!
//! | proc | behavior |
//! |---|---|
//! | `current_user()`, `getpgusername()`, `user` | `ctx.env.current_user()` -> role name as `name` (`Datum::Text`) |
//! | `session_user()` | `ctx.env.session_user()` name |
//! | `system_user()` | NULL (no authentication method name: PG prints `scram-sha-256:alice` for authenticated sessions; v1 returns NULL) |
//! | `current_database()` | `snapshot.database(env.database()).name` |
//! | `current_query()` | `session.current_query()` or NULL |
//! | `pg_backend_pid()` | `session.backend_pid()` (`Int4`) |
//! | `pg_blocking_pids(int4)` | `int4[]` from `session.blocking_pids(pid)` |
//! | `pg_safe_snapshot_blocking_pids(int4)` | `int4[]` from `session.safe_snapshot_blocking_pids(pid)` |
//! | `pg_isolation_test_session_is_blocked(int4, int4[])` | whether one of the listed sessions, or the wait for a safe snapshot, blocks the first |
//! | `pg_is_in_recovery()` | false |
//! | `pg_jit_available()` | false |
//! | `pg_postmaster_start_time()`, `pg_conf_load_time()` | `TimestampTz` from the session |
//! | `pg_show_all_settings()` (SRF) | one record per `SettingRow` (17 columns of `pg_settings`) |
//! | `pg_stat_get_activity(int4)` (SRF) | `ActivityRow` records (22 columns as `pg_stat_activity` raw function: `datid, pid, usesysid, application_name, state, query, wait_event_type, wait_event, xact_start, query_start, backend_start, state_change, client_addr (NULL), client_hostname, client_port, backend_xid, backend_xmin, backend_type, ssl, sslversion, sslcipher, sslbits, ssl_client_dn, ...` - follow `pgarbor_types::catalog_data::PROCS` `all_arg_types`/`arg_names` of the proc); argument NULL = all backends, else that pid |
//! | `pg_lock_status()` (SRF) | `LockRow` records |
//! | `pg_cursor()` (SRF), `pg_prepared_statement()` (SRF) | `CursorRow` / `PreparedStatementRow` records |
//! | `pg_available_extensions()`, `pg_available_extension_versions()` (SRF) | the bundled extensions, as in `vrel::pg_builtin` |
//! | `pg_get_wal_replay_pause_state()`, `pg_get_aios()`, `pg_get_backend_memory_contexts()`, `pg_get_shmem_allocations*()`, `pg_timezone_abbrevs_*`, `pg_timezone_names()`, `pg_get_replication_slots()`, `pg_get_multixact_members()`, `pg_get_wal_resource_managers()`, `pg_get_wal_summarizer_state()`, `pg_prepared_xact`-family | `Err(PgError::unimplemented("CAT-48", "<function name>"))` for functions backing UNSUPPORTED relations; functions whose relations are correctly empty return an empty set |
//! Records are `Datum::Record(Vec<Datum>)` in the proc's OUT column order (`BuiltinProc::out_columns`).
use std::net::IpAddr;

use super::CatalogCallCtx;
use crate::ddl::contrib::CONTROLS;
use crate::acl::RoleGraph;
use crate::vrel::runtime::{has_read_all_stats, may_read_stats, HIDDEN_QUERY, PRIVATE_ACTIVITY};
use crate::session::{
    ActivityRow, BranchOp, BranchRow, BranchRows, BranchTable, CursorRow, LockRow, PreparedStatementRow,
    ReplicationSlotRow, SessionInfo, SettingRow, StatReplicationRow,
};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::BuiltinProc;
use pgarbor_types::datetime::tz;
use pgarbor_types::datum::{Inet, Interval};
use pgarbor_types::{Array, Datum};

/// Scalar procs handled here.
// CONTRACT
pub const NAMES: &[&str] = &[
    "current_user",
    "getpgusername",
    "session_user",
    "system_user",
    "current_database",
    "current_query",
    "pg_backend_pid",
    "inet_client_addr",
    "inet_client_port",
    "inet_server_addr",
    "inet_server_port",
    "pg_blocking_pids",
    "pg_safe_snapshot_blocking_pids",
    "pg_isolation_test_session_is_blocked",
    "pg_is_in_recovery",
    "pg_last_wal_receive_lsn",
    "pg_last_wal_replay_lsn",
    "pg_last_xact_replay_timestamp",
    "pg_wal_replay_pause",
    "pg_wal_replay_resume",
    "pg_is_wal_replay_paused",
    "pg_promote",
    "pg_jit_available",
    "pg_numa_available",
    "pg_postmaster_start_time",
    "pg_conf_load_time",
    "pg_show_all_settings",
    "pg_stat_get_activity",
    "pg_stat_get_wal_senders",
    "pg_lock_status",
    "pg_cursor",
    "pg_prepared_statement",
    "pg_available_extensions",
    "pg_available_extension_versions",
    "pg_get_wal_replay_pause_state",
    "pg_get_loaded_modules",
    "pg_get_aios",
    "pg_get_backend_memory_contexts",
    "pg_get_shmem_allocations",
    "pg_get_shmem_allocations_numa",
    "pg_get_wait_events",
    "pg_timezone_abbrevs_abbrevs",
    "pg_timezone_abbrevs_zone",
    "pg_timezone_names",
    "pg_get_replication_slots",
    "pg_get_multixact_members",
    "pg_get_wal_resource_managers",
    "pg_get_wal_summarizer_state",
    "pgarbor_current_branch",
    "pgarbor_branches",
    "pgarbor_create_branch",
    "pgarbor_create_branch_at",
    "pgarbor_rename_branch",
    "pgarbor_delete_branch",
    "pgarbor_reset_branch",
    "pgarbor_reset_branch_to_snapshot",
    "pgarbor_rewind_branch",
    "pgarbor_create_snapshot",
    "pgarbor_table_at",
    "pgarbor_bm25", "pgarbor_rrf", "pgarbor_sq8_quantize", "pgarbor_sq8_l2", "pgarbor_sq8_cosine",
];

/// Set-returning procs among [`NAMES`].
// CONTRACT
pub const SET_NAMES: &[&str] = &[
    "pg_show_all_settings",
    "pg_stat_get_activity",
    "pg_stat_get_wal_senders",
    "pg_lock_status",
    "pg_cursor",
    "pg_prepared_statement",
    "pg_available_extensions",
    "pg_available_extension_versions",
    "pg_get_loaded_modules",
    "pg_get_aios",
    "pg_get_backend_memory_contexts",
    "pg_get_shmem_allocations",
    "pg_get_shmem_allocations_numa",
    "pg_get_wait_events",
    "pg_timezone_abbrevs_abbrevs",
    "pg_timezone_abbrevs_zone",
    "pg_timezone_names",
    "pg_get_replication_slots",
    "pg_get_multixact_members",
    "pg_get_wal_resource_managers",
    "pgarbor_branches",
    "pgarbor_table_at",
    "pgarbor_bm25", "pgarbor_rrf", "pgarbor_sq8_quantize", "pgarbor_sq8_l2", "pgarbor_sq8_cosine",
];

/// Scalar dispatch on `proc.name`.
// CONTRACT
/// A session address as the `inet` PG returns for it: one host, all address bits.
pub(crate) fn host_inet(address: Option<&str>) -> Datum {
    let Some(ip) = address.and_then(|a| a.parse::<IpAddr>().ok()) else {
        return Datum::Null;
    };
    let mut addr = [0; 16];
    let (v6, bits) = match ip {
        IpAddr::V4(v4) => {
            addr[..4].copy_from_slice(&v4.octets());
            (false, 32)
        }
        IpAddr::V6(v6) => {
            addr = v6.octets();
            (true, 128)
        }
    };
    Datum::Inet(Inet { v6, bits, addr })
}

/// Evaluate a scalar catalog function.
pub fn call(ctx: &CatalogCallCtx, proc: &BuiltinProc, args: &[Datum]) -> Result<Datum> {
    match proc.name {
        "pgarbor_current_branch" => Ok(ctx.session.current_branch()?.map_or(Datum::Null, Datum::text)),
        "pgarbor_bm25" | "pgarbor_rrf" | "pgarbor_sq8_quantize" | "pgarbor_sq8_l2" | "pgarbor_sq8_cosine" => {
            pgarbor_types::contrib::hybrid_search::dispatch(proc.name, args)
        }
        "pgarbor_create_branch" | "pgarbor_create_branch_at" | "pgarbor_rename_branch" | "pgarbor_delete_branch"
        | "pgarbor_reset_branch" | "pgarbor_reset_branch_to_snapshot" | "pgarbor_rewind_branch"
        | "pgarbor_create_snapshot" => branch_admin(ctx, proc.name, args),
        "current_user" | "getpgusername" => role_name(ctx, ctx.env.current_user()),
        "session_user" => role_name(ctx, ctx.env.session_user()),
        // No authentication-method name is tracked (PG prints `scram-sha-256:alice`): NULL in v1.
        "system_user" => Ok(Datum::Null),
        "current_database" => {
            let oid = ctx.env.database();
            match ctx.env.snapshot().database(oid) {
                Some(db) => Ok(Datum::Text(db.name.clone())),
                None => Err(PgError::internal(format!("database with OID {oid} does not exist"))),
            }
        }
        "current_query" => Ok(opt_text(ctx.session.current_query())),
        "pg_backend_pid" => Ok(Datum::Int4(ctx.session.backend_pid())),
        "inet_client_addr" | "inet_client_port" | "inet_server_addr" | "inet_server_port" => {
            let pid = ctx.session.backend_pid();
            let Some(row) = ctx.session.activity()?.into_iter().find(|row| row.pid == pid) else {
                return Ok(Datum::Null);
            };
            Ok(match proc.name {
                "inet_client_addr" => host_inet(row.client_addr.as_deref()),
                "inet_server_addr" => host_inet(row.server_addr.as_deref()),
                "inet_client_port" => row.client_port.filter(|port| *port >= 0).map_or(Datum::Null, Datum::Int4),
                _ => row.server_port.map_or(Datum::Null, Datum::Int4),
            })
        }
        "pg_blocking_pids" => match arg_int4(args, 0)? {
            None => Ok(Datum::Null),
            Some(pid) => Ok(int4_array(ctx.session.blocking_pids(pid)?)),
        },
        "pg_safe_snapshot_blocking_pids" => match arg_int4(args, 0)? {
            None => Ok(Datum::Null),
            Some(pid) => Ok(int4_array(ctx.session.safe_snapshot_blocking_pids(pid))),
        },
        "pg_isolation_test_session_is_blocked" => {
            let (Some(pid), Some(Datum::Array(interesting))) = (arg_int4(args, 0)?, args.get(1)) else {
                return Ok(Datum::Null);
            };
            if !ctx.session.activity()?.iter().any(|row| row.pid == pid) {
                return Ok(Datum::Bool(false));
            }
            if interesting.items.iter().any(|d| matches!(d, Datum::Null)) {
                return Err(PgError::internal("array must not contain nulls"));
            }
            let blockers = ctx.session.blocking_pids(pid)?;
            let listed = |b: &i32| interesting.items.iter().any(|d| matches!(d, Datum::Int4(p) if p == b));
            Ok(Datum::Bool(blockers.iter().any(listed) || !ctx.session.safe_snapshot_blocking_pids(pid).is_empty()))
        }
        // PG pg_numa_available: false in a build without libnuma, as the pinned oracle is.
        "pg_is_in_recovery" | "pg_jit_available" | "pg_numa_available" => Ok(Datum::Bool(false)),
        "pg_postmaster_start_time" => Ok(Datum::TimestampTz(ctx.session.server_start_time())),
        "pg_conf_load_time" => Ok(Datum::TimestampTz(ctx.session.config_load_time())),
        // PGArbor is never a standby, so recovery control is refused. Opening a database replays no log
        // even after a crash, so there is no replay position either; PostgreSQL keeps the one its
        // crash recovery reached, and has NULL after a clean start.
        "pg_last_wal_receive_lsn" | "pg_last_wal_replay_lsn" | "pg_last_xact_replay_timestamp" => Ok(Datum::Null),
        "pg_wal_replay_pause" | "pg_wal_replay_resume" | "pg_is_wal_replay_paused"
        | "pg_get_wal_replay_pause_state" | "pg_promote" => Err(PgError::new(
            pgarbor_common::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "recovery is not in progress",
        )
        .with_hint("Recovery control functions can only be executed during recovery.")),
        "pg_get_wal_summarizer_state" => Err(PgError::unimplemented("CAT-48", proc.name)),
        other => Err(PgError::internal(format!("function {other} is not a scalar session function"))),
    }
}

/// The branch administration functions: superuser or owner of the current database only. They are not
/// transactional, so the engine also refuses them inside a transaction block.
fn branch_admin(ctx: &CatalogCallCtx, function: &str, args: &[Datum]) -> Result<Datum> {
    let mut texts = Vec::with_capacity(args.len());
    for arg in args {
        match arg {
            Datum::Text(t) => texts.push(t.to_string()),
            Datum::Null => return Ok(Datum::Null),
            _ => return Err(PgError::internal(format!("{function}: argument is not text"))),
        }
    }
    let snap = ctx.env.snapshot();
    let database = ctx.env.database();
    let owner = snap
        .database(database)
        .ok_or_else(|| PgError::internal(format!("database with OID {database} does not exist")))?
        .owner;
    if !RoleGraph::build(snap, database)?.has_privs_of_role(ctx.env.current_user(), owner)? {
        return Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("permission denied for function {function}"))
            .with_detail("Only superusers and the owner of the current database may change branches."));
    }
    let mut texts = texts.into_iter();
    let mut next = || texts.next();
    let missing = || PgError::internal(format!("{function}: missing argument"));
    let name = next().ok_or_else(missing)?;
    let second = next();
    let (op, result) = match function {
        "pgarbor_create_branch" => (BranchOp::Create { name: name.clone(), from: second, snapshot: next() }, name),
        "pgarbor_create_branch_at" => {
            let second = second.ok_or_else(missing)?;
            let (from, at) = match next() {
                Some(at) => (Some(second), at),
                None => (None, second),
            };
            (BranchOp::CreateAt { name: name.clone(), from, at }, name)
        }
        "pgarbor_delete_branch" => (BranchOp::Delete { name: name.clone() }, name),
        "pgarbor_reset_branch" => (BranchOp::Reset { name: name.clone(), from: second, snapshot: None }, name),
        "pgarbor_rewind_branch" => {
            let at = second.ok_or_else(missing)?;
            (BranchOp::Rewind { name: name.clone(), at, undo_name: next() }, name)
        }
        other => {
            let second = second.ok_or_else(missing)?;
            match other {
                "pgarbor_rename_branch" => (BranchOp::Rename { name, new_name: second.clone() }, second),
                "pgarbor_create_snapshot" => (BranchOp::Snapshot { branch: name, label: second.clone() }, second),
                _ => (BranchOp::Reset { name: name.clone(), from: None, snapshot: Some(second) }, name),
            }
        }
    };
    let role = snap.role(ctx.env.current_user()).ok_or_else(|| PgError::internal("the current role does not exist"))?;
    ctx.session.branch_admin(op, &role.name)?;
    Ok(Datum::text(result))
}

/// Set-returning dispatch.
// CONTRACT
pub fn call_set(ctx: &CatalogCallCtx, proc: &BuiltinProc, args: &[Datum]) -> Result<Vec<Datum>> {
    match proc.name {
        "pg_show_all_settings" => Ok(ctx.session.settings()?.into_iter().map(setting_record).collect()),
        "pg_stat_get_activity" => activity_records(ctx, proc, arg_int4(args, 0)?),
        "pg_stat_get_wal_senders" => wal_sender_records(ctx),
        "pg_lock_status" => Ok(ctx.session.locks()?.iter().map(lock_record).collect()),
        "pg_cursor" => Ok(ctx.session.cursors()?.into_iter().map(cursor_record).collect()),
        "pgarbor_table_at" => open_table_at(ctx, args)?.collect(),
        "pgarbor_branches" => Ok(ctx.session.branches()?.into_iter().map(branch_record).collect()),
        "pg_prepared_statement" => Ok(ctx.session.prepared_statements()?.into_iter().map(prepared_record).collect()),
        "pg_available_extensions" => Ok(extension_records(false)),
        "pg_available_extension_versions" => Ok(extension_records(true)),
        "pg_timezone_names" => {
            let zones = tz::zones_at(timezone_clock(ctx.session)?)?;
            Ok(zones.into_iter().map(|z| zone_record(Some(z.name), &z)).collect())
        }
        "pg_timezone_abbrevs_zone" => {
            let abbrevs = tz::session_abbrevs_at(&ctx.io_config.time_zone, timezone_clock(ctx.session)?)?;
            Ok(abbrevs.iter().map(|z| zone_record(None, z)).collect())
        }
        "pg_timezone_abbrevs_abbrevs" => {
            let abbrevs = tz::default_abbrevs_at(timezone_clock(ctx.session)?)?;
            Ok(abbrevs.iter().map(|z| zone_record(None, z)).collect())
        }
        "pg_get_replication_slots" => Ok(ctx.session.replication_slots()?.into_iter().map(replication_slot_record).collect()),
        "pg_get_wal_resource_managers" => Ok(wal_resource_manager_records()),
        "pg_get_loaded_modules" => Ok(Vec::new()),
        "pg_get_wait_events" => Ok(wait_event_records()),
        "pg_get_aios"
        | "pg_get_backend_memory_contexts"
        | "pg_get_shmem_allocations"
        | "pg_get_multixact_members" => Err(PgError::unimplemented("CAT-48", proc.name)),
        // PG: pg_numa_init() fails without libnuma, and the function raises elog(ERROR) before any row.
        "pg_get_shmem_allocations_numa" => Err(PgError::internal(crate::vrel::shmem::NUMA_UNAVAILABLE)),
        other => Err(PgError::internal(format!("function {other} is not a set-returning session function"))),
    }
}

// ---------------------------------------------------------------- helpers

const TEXT_OID: Oid = 25;
const INT4_OID: Oid = 23;
const REGTYPE_OID: Oid = 2206;

/// `name` value of a role OID (PG `current_user` / `session_user`).
fn role_name(ctx: &CatalogCallCtx, oid: Oid) -> Result<Datum> {
    match ctx.env.snapshot().role_name(oid) {
        Some(name) => Ok(Datum::Text(name.to_string())),
        None => Err(PgError::internal(format!("role with OID {oid} does not exist"))),
    }
}

/// Integer argument `index`: `None` for an absent or SQL NULL argument.
fn arg_int4(args: &[Datum], index: usize) -> Result<Option<i32>> {
    match args.get(index) {
        None | Some(Datum::Null) => Ok(None),
        Some(Datum::Int4(v)) => Ok(Some(*v)),
        Some(Datum::Int2(v)) => Ok(Some(i32::from(*v))),
        Some(_) => Err(PgError::internal("session function expected an integer argument")),
    }
}

fn opt_text(v: Option<String>) -> Datum {
    match v {
        Some(s) => Datum::Text(s),
        None => Datum::Null,
    }
}

fn opt_i16(v: Option<i16>) -> Datum {
    v.map_or(Datum::Null, Datum::Int2)
}

fn opt_i32(v: Option<i32>) -> Datum {
    v.map_or(Datum::Null, Datum::Int4)
}

fn opt_i64(v: Option<i64>) -> Datum {
    v.map_or(Datum::Null, Datum::Int8)
}

fn opt_ts(v: Option<i64>) -> Datum {
    v.map_or(Datum::Null, Datum::TimestampTz)
}

fn opt_oid(v: Option<Oid>) -> Datum {
    v.map_or(Datum::Null, Datum::Oid)
}

/// xid values are 32-bit; the engine carries them in 64 bits, truncated like PG's xid view.
fn opt_xid(v: Option<u64>) -> Datum {
    v.map_or(Datum::Null, |x| Datum::Oid(x as u32))
}

fn text_array(items: Vec<String>) -> Datum {
    Datum::Array(Box::new(Array::from_vec(TEXT_OID, items.into_iter().map(Datum::Text).collect())))
}

fn int4_array(items: Vec<i32>) -> Datum {
    Datum::Array(Box::new(Array::from_vec(INT4_OID, items.into_iter().map(Datum::Int4).collect())))
}

fn regtype_array(items: &[Oid]) -> Datum {
    Datum::Array(Box::new(Array::from_vec(REGTYPE_OID, items.iter().map(|o| Datum::Oid(*o)).collect())))
}

fn setting_record(s: SettingRow) -> Datum {
    Datum::record(vec![
        Datum::Text(s.name),
        opt_text(s.setting),
        opt_text(s.unit),
        Datum::Text(s.category),
        Datum::Text(s.short_desc),
        opt_text(s.extra_desc),
        Datum::Text(s.context),
        Datum::Text(s.vartype),
        Datum::Text(s.source),
        opt_text(s.min_val),
        opt_text(s.max_val),
        s.enumvals.map_or(Datum::Null, text_array),
        opt_text(s.boot_val),
        opt_text(s.reset_val),
        opt_text(s.sourcefile),
        opt_i32(s.sourceline),
        Datum::Bool(s.pending_restart),
    ])
}

fn opt_interval(v: Option<i64>) -> Datum {
    v.map_or(Datum::Null, |micros| Datum::Interval(Interval { months: 0, days: 0, micros }))
}

fn wal_sender_records(ctx: &CatalogCallCtx) -> Result<Vec<Datum>> {
    let senders = ctx.session.stat_replication()?;
    if senders.is_empty() {
        return Ok(Vec::new());
    }
    let read_all = has_read_all_stats(ctx.env.snapshot(), ctx.env.database(), ctx.env.current_user())?;
    Ok(senders.into_iter().map(|s| wal_sender_record(s, read_all)).collect())
}

fn wal_sender_record(s: StatReplicationRow, read_all: bool) -> Datum {
    if !read_all {
        let mut fields = vec![Datum::Int4(s.pid)];
        fields.resize(12, Datum::Null);
        return Datum::record(fields);
    }
    Datum::record(vec![
        Datum::Int4(s.pid),
        Datum::Text(s.state),
        opt_i64(s.sent_lsn.map(|v| v as i64)),
        opt_i64(s.write_lsn.map(|v| v as i64)),
        opt_i64(s.flush_lsn.map(|v| v as i64)),
        opt_i64(s.replay_lsn.map(|v| v as i64)),
        opt_interval(s.write_lag),
        opt_interval(s.flush_lag),
        opt_interval(s.replay_lag),
        Datum::Int4(s.sync_priority),
        Datum::Text(s.sync_state),
        opt_ts(s.reply_time),
    ])
}

fn replication_slot_record(s: ReplicationSlotRow) -> Datum {
    Datum::record(vec![
        Datum::Text(s.slot_name), opt_text(s.plugin), Datum::Text(s.slot_type), opt_oid(s.datoid),
        Datum::Bool(s.temporary), Datum::Bool(s.active), opt_i32(s.active_pid), opt_xid(s.xmin), opt_xid(s.catalog_xmin),
        opt_i64(s.restart_lsn.map(|v| v as i64)), opt_i64(s.confirmed_flush_lsn.map(|v| v as i64)),
        Datum::Text(s.wal_status), opt_i64(s.safe_wal_size), Datum::Bool(s.two_phase),
        opt_i64(s.two_phase_at.map(|v| v as i64)), opt_ts(s.inactive_since), Datum::Bool(s.conflicting),
        opt_text(s.invalidation_reason), Datum::Bool(s.failover), Datum::Bool(s.synced),
    ])
}

/// Built-in WAL resource managers matching PG 18.7 `src/include/access/rmgrlist.h`.
const WAL_RESOURCE_MANAGERS: &[&str] = &[
    "XLOG", "Transaction", "Storage", "CLOG", "Database", "Tablespace", "MultiXact", "RelMap",
    "Standby", "Heap2", "Heap", "Btree", "Hash", "Gin", "Gist", "Sequence", "SPGist", "BRIN",
    "CommitTs", "ReplicationOrigin", "Generic", "LogicalMessage",
];

fn wal_resource_manager_records() -> Vec<Datum> {
    WAL_RESOURCE_MANAGERS.iter().enumerate()
        .map(|(id, name)| Datum::record(vec![Datum::Int4(id as i32), Datum::text(*name), Datum::Bool(true)]))
        .collect()
}

/// Wait events backing `pg_wait_events`: `(type text, name text, description text)`.
const WAIT_EVENTS: &str = include_str!("../vrel/wait_events.tsv");

fn wait_event_records() -> Vec<Datum> {
    WAIT_EVENTS.lines().filter_map(|l| {
        let mut p = l.splitn(3, '\t');
        Some(Datum::record(vec![Datum::text(p.next()?), Datum::text(p.next()?), Datum::text(p.next()?)]))
    }).collect()
}

fn lock_record(l: &LockRow) -> Datum {
    Datum::record(vec![
        Datum::Text(l.locktype.clone()),
        opt_oid(l.database),
        opt_oid(l.relation),
        opt_i32(l.page),
        opt_i16(l.tuple),
        opt_text(l.virtualxid.clone()),
        opt_xid(l.transactionid),
        opt_oid(l.classid),
        opt_oid(l.objid),
        opt_i16(l.objsubid),
        opt_text(l.virtualtransaction.clone()),
        opt_i32(l.pid),
        Datum::Text(l.mode.clone()),
        Datum::Bool(l.granted),
        Datum::Bool(l.fastpath),
        opt_ts(l.waitstart),
    ])
}

/// Start the read `pgarbor_table_at` stands for: the form of the call that hands out rows one by one.
// CONTRACT
pub fn open_table_at(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<BranchRows> {
    // The two-argument form reaches execution only outside FROM, where nothing gives it columns.
    let [branch, table, shape] = args else {
        return Err(PgError::unimplemented("feat-sql", "pgarbor_table_at outside the FROM clause"));
    };
    let (Datum::Text(branch), Datum::Text(table), Datum::Text(shape)) = (branch, table, shape) else {
        return Ok(Box::new(std::iter::empty()));
    };
    let role = ctx.env.current_user();
    let name = ctx.env.snapshot().role_name(role).unwrap_or("").to_string();
    let session_role = ctx.env.session_user();
    let session_name = ctx.env.snapshot().role_name(session_role).unwrap_or("").to_string();
    ctx.session.table_at(BranchTable { branch, table, shape, role, role_name: &name, session_role, session_role_name: &session_name })
}

/// The instant the time zone listings describe: the start of the transaction.
pub(crate) fn timezone_clock(session: &dyn SessionInfo) -> Result<i64> {
    session.transaction_timestamp().ok_or_else(|| PgError::internal("no transaction start time"))
}

fn zone_record(name: Option<&str>, z: &tz::ZoneListing) -> Datum {
    let mut fields: Vec<Datum> = name.map(Datum::text).into_iter().collect();
    fields.extend([Datum::text(&z.abbrev), utc_offset(z), Datum::Bool(z.is_dst)]);
    Datum::record(fields)
}

/// `utc_offset` of the time zone listings.
pub(crate) fn utc_offset(z: &tz::ZoneListing) -> Datum {
    Datum::Interval(Interval { months: 0, days: 0, micros: i64::from(z.secs_east) * 1_000_000 })
}

/// `pgarbor_branches()` OUT columns: name, parent, created, fork_point, size_bytes, is_default.
fn branch_record(b: BranchRow) -> Datum {
    Datum::record(vec![
        Datum::text(b.name),
        b.parent.map_or(Datum::Null, Datum::text),
        Datum::TimestampTz(b.created),
        b.fork_point.map_or(Datum::Null, Datum::Int8),
        Datum::Int8(b.size_bytes),
        Datum::Bool(b.is_default),
    ])
}

fn cursor_record(c: CursorRow) -> Datum {
    Datum::record(vec![
        Datum::Text(c.name),
        Datum::Text(c.statement),
        Datum::Bool(c.is_holdable),
        Datum::Bool(c.is_binary),
        Datum::Bool(c.is_scrollable),
        Datum::TimestampTz(c.creation_time),
    ])
}

fn prepared_record(p: PreparedStatementRow) -> Datum {
    let parameter_types = regtype_array(&p.parameter_types);
    let result_types = match &p.result_types {
        Some(v) => regtype_array(v),
        None => Datum::Null,
    };
    Datum::record(vec![
        Datum::Text(p.name),
        Datum::Text(p.statement),
        Datum::TimestampTz(p.prepare_time),
        parameter_types,
        result_types,
        Datum::Bool(p.from_sql),
        Datum::Int8(p.generic_plans),
        Datum::Int8(p.custom_plans),
    ])
}

/// One `pg_stat_get_activity` value, chosen by the proc's OUT column name, so each record follows
/// the generated proc signature. Columns PGArbor has no source for are NULL (`client_addr`: no inet
/// Datum yet; GSSAPI details).
fn activity_column(row: &ActivityRow, name: &str) -> Datum {
    match name {
        "pid" => Datum::Int4(row.pid),
        "datid" => Datum::Oid(row.datid),
        "usesysid" => Datum::Oid(row.usesysid),
        "application_name" => Datum::Text(row.application_name.clone()),
        "state" => opt_text(row.state.clone()),
        "query" => Datum::Text(row.query.clone()),
        "wait_event_type" => opt_text(row.wait_event_type.clone()),
        "wait_event" => opt_text(row.wait_event.clone()),
        "xact_start" => opt_ts(row.xact_start),
        "query_start" => opt_ts(row.query_start),
        "backend_start" => opt_ts(row.backend_start),
        "state_change" => opt_ts(row.state_change),
        "client_hostname" => opt_text(row.client_hostname.clone()),
        "client_port" => opt_i32(row.client_port),
        "backend_xid" => opt_xid(row.backend_xid),
        "backend_xmin" => opt_xid(row.backend_xmin),
        "backend_type" => Datum::Text(row.backend_type.clone()),
        "gss_auth" | "gss_enc" | "gss_delegation" => Datum::Bool(false),
        "leader_pid" => opt_i32(row.leader_pid),
        "query_id" => opt_i64(row.query_id),
        _ => Datum::Null,
    }
}

fn activity_records(ctx: &CatalogCallCtx, proc: &BuiltinProc, pid_filter: Option<i32>) -> Result<Vec<Datum>> {
    let columns = proc.out_columns();
    let mut out = Vec::new();
    let mut activity = ctx.session.activity()?;
    activity.retain(|row| pid_filter.is_none_or(|pid| pid == row.pid));
    let owners = activity.iter().map(|row| row.usesysid);
    let visible = may_read_stats(ctx.env.snapshot(), ctx.env.database(), ctx.env.current_user(), owners)?;
    for (row, visible) in activity.iter().zip(visible) {
        let column = |name: &str| -> Result<Datum> {
            Ok(match name {
                "query" if !visible => Datum::text(HIDDEN_QUERY),
                name if !visible && PRIVATE_ACTIVITY.contains(&name) => Datum::Null,
                name if name.starts_with("ssl") => crate::vrel::runtime::ssl_column(row, name)?,
                name => activity_column(row, name),
            })
        };
        out.push(Datum::Record(columns.iter().map(|&(name, _)| column(name)).collect::<Result<_>>()?));
    }
    Ok(out)
}

/// `pg_available_extensions()` (3 columns) when `versions` is false, `pg_available_extension_versions()`
/// (8 columns) when true, over the bundled extensions.
fn extension_records(versions: bool) -> Vec<Datum> {
    let mut out = Vec::new();
    for control in CONTROLS {
        if !versions {
            out.push(Datum::record(vec![
                Datum::text(control.name),
                Datum::text(control.default_version()),
                Datum::text(control.comment),
            ]));
            continue;
        }
        for version in control.versions {
            out.push(Datum::record(vec![
                Datum::text(control.name),
                Datum::text(*version),
                Datum::Bool(true),
                Datum::Bool(control.trusted),
                Datum::Bool(control.relocatable),
                control.schema.map_or(Datum::Null, Datum::text),
                control.requires_datum(),
                Datum::text(control.comment),
            ]));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::CatalogEnv;
    use crate::session::{SequenceStateRow, SessionInfo};
    use crate::testing;
    use pgarbor_common::Result;
    use pgarbor_types::catalog_data::procs_named;
    use pgarbor_types::IoConfig;

    #[derive(Default)]
    struct TestSession {
        pid: i32,
        settings: Vec<SettingRow>,
        activity: Vec<ActivityRow>,
        stat_replication: Vec<StatReplicationRow>,
    }

    impl SessionInfo for TestSession {
        fn stat_replication(&self) -> Result<Vec<StatReplicationRow>> {
            Ok(self.stat_replication.clone())
        }
        fn settings(&self) -> Result<Vec<SettingRow>> {
            Ok(self.settings.clone())
        }
        fn sequence_state(&self, _oid: Oid) -> Result<Option<SequenceStateRow>> {
            Ok(None)
        }
        fn activity(&self) -> Result<Vec<ActivityRow>> {
            Ok(self.activity.clone())
        }
        fn backend_pid(&self) -> i32 {
            self.pid
        }
    }

    fn proc_named(name: &str) -> &'static BuiltinProc {
        procs_named(name).next().expect("builtin proc present in PROCS")
    }

    fn ctx<'a>(env: &'a CatalogEnv, session: &'a dyn SessionInfo, io: &'a IoConfig) -> CatalogCallCtx<'a> {
        CatalogCallCtx { env, session, io_config: io }
    }

    #[test]
    fn current_user_and_database_come_from_env() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let io = IoConfig::default();
        let session = TestSession::default();
        let c = ctx(&env, &session, &io);
        let expected = env.snapshot().role_name(env.current_user()).expect("current role exists").to_string();
        let user = call(&c, proc_named("current_user"), &[])?;
        assert!(matches!(&user, Datum::Text(s) if s.as_str() == expected.as_str()));
        let db = call(&c, proc_named("current_database"), &[])?;
        assert!(matches!(&db, Datum::Text(s) if s.as_str() == "postgres"));
        Ok(())
    }

    #[test]
    fn numa_is_not_available_without_libnuma() -> Result<()> {
        // PG pg_numa_available() is false on a build without libnuma (the pinned oracle answers `f`).
        let (_kv, env) = testing::bootstrapped()?;
        let io = IoConfig::default();
        let session = TestSession::default();
        let c = ctx(&env, &session, &io);
        assert!(matches!(call(&c, proc_named("pg_numa_available"), &[])?, Datum::Bool(false)));
        Ok(())
    }

    #[test]
    fn backend_pid_comes_from_session() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let io = IoConfig::default();
        let session = TestSession { pid: 4242, ..Default::default() };
        let c = ctx(&env, &session, &io);
        let pid = call(&c, proc_named("pg_backend_pid"), &[])?;
        assert!(matches!(pid, Datum::Int4(4242)));
        Ok(())
    }

    #[test]
    fn show_all_settings_has_seventeen_fields() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let io = IoConfig::default();
        let session = TestSession {
            settings: vec![SettingRow {
                name: "work_mem".to_string(),
                setting: Some("4096".to_string()),
                enumvals: Some(vec!["a".to_string()]),
                sourceline: Some(7),
                pending_restart: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        let c = ctx(&env, &session, &io);
        let rows = call_set(&c, proc_named("pg_show_all_settings"), &[])?;
        assert_eq!(rows.len(), 1);
        match &rows[0] {
            Datum::Record(fields) => {
                assert_eq!(fields.len(), 17);
                assert!(matches!(&fields[0], Datum::Text(s) if s.as_str() == "work_mem"));
                assert!(matches!(fields[15], Datum::Int4(7)));
                assert!(matches!(fields[16], Datum::Bool(true)));
            }
            _ => panic!("pg_show_all_settings must emit records"),
        }
        Ok(())
    }

    #[test]
    fn stat_get_activity_filters_by_pid_and_null_means_all() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let io = IoConfig::default();
        let session = TestSession {
            activity: vec![
                ActivityRow { pid: 10, query: "select 1".to_string(), ..Default::default() },
                ActivityRow { pid: 20, query: "select 2".to_string(), ..Default::default() },
            ],
            ..Default::default()
        };
        let c = ctx(&env, &session, &io);
        let p = proc_named("pg_stat_get_activity");
        let all = call_set(&c, p, &[Datum::Null])?;
        assert_eq!(all.len(), 2);
        let one = call_set(&c, p, &[Datum::Int4(20)])?;
        assert_eq!(one.len(), 1);
        match &one[0] {
            Datum::Record(fields) => {
                assert_eq!(fields.len(), p.out_columns().len());
                assert!(matches!(fields[1], Datum::Int4(20)));
            }
            _ => panic!("pg_stat_get_activity must emit records"),
        }
        Ok(())
    }

    #[test]
    fn available_extensions_lists_plpgsql() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let io = IoConfig::default();
        let session = TestSession::default();
        let c = ctx(&env, &session, &io);
        let rows = call_set(&c, proc_named("pg_available_extensions"), &[])?;
        let installable = |name: &str| {
            rows.iter().any(|row| matches!(row, Datum::Record(f) if f[0].as_str() == Some(name)))
        };
        assert!(installable("plpgsql") && installable("citext"));
        assert!(!installable("postgis"));
        Ok(())
    }

    #[test]
    fn unsupported_backing_functions_raise_unimplemented() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let io = IoConfig::default();
        let session = TestSession::default();
        let c = ctx(&env, &session, &io);
        let err = call_set(&c, proc_named("pg_get_aios"), &[]).err().expect("pg_get_aios is unsupported");
        assert!(err.is_unimplemented());
        Ok(())
    }

    #[test]
    fn replication_slots_and_wal_resource_managers_shape() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let io = IoConfig::default();
        let session = TestSession::default();
        let c = ctx(&env, &session, &io);
        assert!(call_set(&c, proc_named("pg_get_replication_slots"), &[])?.is_empty());
        let rm = call_set(&c, proc_named("pg_get_wal_resource_managers"), &[])?;
        assert_eq!(rm.len(), 22);
        assert!(matches!(&rm[0], Datum::Record(f) if f.len() == 3 && matches!(&f[0], Datum::Int4(0)) && f[1].as_str() == Some("XLOG") && matches!(&f[2], Datum::Bool(true))));
        assert!(matches!(&rm[21], Datum::Record(f) if matches!(&f[0], Datum::Int4(21)) && f[1].as_str() == Some("LogicalMessage")));
        assert!(call_set(&c, proc_named("pg_get_loaded_modules"), &[])?.is_empty());
        let we = call_set(&c, proc_named("pg_get_wait_events"), &[])?;
        assert!(!we.is_empty());
        assert!(we.iter().all(|r| matches!(r, Datum::Record(f) if f.len() == 3 && f.iter().all(|d| d.as_str().is_some()))));
        Ok(())
    }

    #[test]
    fn stat_get_wal_senders_empty_and_populated_12_columns() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let io = IoConfig::default();
        let p = proc_named("pg_stat_get_wal_senders");
        assert_eq!(p.out_columns().len(), 12);

        let empty = TestSession::default();
        assert!(call_set(&ctx(&env, &empty, &io), p, &[])?.is_empty());

        let populated = TestSession {
            stat_replication: vec![StatReplicationRow {
                pid: 77,
                usesysid: Some(10),
                usename: Some("postgres".into()),
                application_name: "r1".into(),
                client_addr: None,
                client_hostname: None,
                client_port: None,
                backend_start: 10,
                backend_xmin: None,
                state: "streaming".into(),
                sent_lsn: Some(64),
                write_lsn: Some(48),
                flush_lsn: Some(32),
                replay_lsn: Some(16),
                write_lag: Some(100),
                flush_lag: Some(200),
                replay_lag: None,
                sync_priority: 2,
                sync_state: "potential".into(),
                reply_time: Some(500),
            }],
            ..Default::default()
        };
        let rows = call_set(&ctx(&env, &populated, &io), p, &[])?;
        assert_eq!(rows.len(), 1);
        match &rows[0] {
            Datum::Record(f) => {
                assert_eq!(f.len(), 12);
                assert!(matches!(f[0], Datum::Int4(77)));
                assert!(matches!(f[1].as_str(), Some("streaming")));
                assert!(matches!(f[2], Datum::Int8(64)));
                assert!(matches!(f[3], Datum::Int8(48)));
                assert!(matches!(f[4], Datum::Int8(32)));
                assert!(matches!(f[5], Datum::Int8(16)));
                assert!(matches!(f[6], Datum::Interval(iv) if iv.micros == 100));
                assert!(matches!(f[7], Datum::Interval(iv) if iv.micros == 200));
                assert!(matches!(f[8], Datum::Null));
                assert!(matches!(f[9], Datum::Int4(2)));
                assert!(matches!(f[10].as_str(), Some("potential")));
                assert!(matches!(f[11], Datum::TimestampTz(500)));
            }
            _ => panic!("pg_stat_get_wal_senders must emit records"),
        }
        Ok(())
    }
}
