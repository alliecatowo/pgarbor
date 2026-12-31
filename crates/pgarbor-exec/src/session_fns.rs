//! Functions implemented by the executor because they need the transaction mutably or session
//! state the catalog cannot see (lease EXE-10, north-star). These are `pg_proc` rows with
//! `ImplModule::External` that `pgarbor_catalog::sysfuncs::handles` does NOT claim. The evaluator
//! (`eval_call::call_function`) checks [`handles`] BEFORE using `FuncHandle::call`.
//!
//! | function | semantics (PG 18.6, oracle-verified) |
//! |---|---|
//! | `nextval(regclass)` | `ExecTxn::seq_nextval(relid, params)`. `params` from `env.snapshot().sequence(relid)` (`SequenceParams{name, increment, min_value: min, max_value: max, start, cache, cycle}`); a relation that is not a sequence -> 42809 `"t" is not a sequence`; unknown OID -> 42P01 `relation with OID N does not exist`. Limit reached -> 2200H `nextval: reached maximum value of sequence "s" (2)` (raised by core). Returns int8. |
//! | `currval(regclass)` | `seq_currval(relid, name)`; 55000 `currval of sequence "s" is not yet defined in this session`. |
//! | `lastval()` | `seq_lastval()`; 55000 `lastval is not yet defined in this session`. |
//! | `setval(regclass, bigint)` / `(regclass, bigint, boolean)` | `seq_setval(relid, params, value, is_called)` (default `is_called = true`); out of range 22003 `setval: value 11 is out of bounds for sequence "s" (1..10)`; returns the value. |
//! | `set_config(name, value, is_local)` | `guc.set(name, value, is_local)`; NULL value = reset to default; returns the new value text. |
//! | `current_setting(name)` / `(name, missing_ok)` | `guc.get`; unknown -> 42704 `unrecognized configuration parameter "x"` unless `missing_ok` (then NULL). |
//! | `pg_advisory_lock[_shared]`, `pg_advisory_xact_lock[_shared]`, `pg_try_advisory_*`, `pg_advisory_unlock[_shared]`, `pg_advisory_unlock_all` | `ExecTxn::advisory_*`: `(bigint)` -> `AdvisoryKey::Single`, `(int4, int4)` -> `AdvisoryKey::Pair`; `lock` forms and `unlock_all` return void (`void_result()`, a non-NULL empty text, rendered as `""`), `try` forms boolean, unlock forms boolean plus the WARNING from `UnlockResult::warning` pushed to `cx.se.notice`. Scope: session for `pg_advisory_lock*`/`pg_try_advisory_lock*`, transaction for `*_xact_*`. |
//! | `pg_sleep(float8)`, `pg_sleep_for(interval)`, `pg_sleep_until(timestamptz)` | sleep in slices of <= 10 ms calling `ex.check_interrupts()` between slices (cancel/statement_timeout must interrupt); returns void (`Null`). |
//! | `txid_current()`, `pg_current_xact_id()` | `Int8(xid)`, assigning the id (`ExecTxn::request_xid`); the `_if_assigned` forms return NULL until a write or an earlier `txid_current()` assigned one (`ExecTxn::xid`). |
//! | `txid_status(bigint)`, `pg_xact_status(xid8)` | 0 -> NULL; ids >= `ExecTxn::next_txn_id` -> 22023 `transaction ID N is in the future` (N unsigned); `committed` below the current id, `in progress` for it, NULL otherwise (v1 approximation). |
//! | `pg_current_wal_lsn()`, `pg_current_wal_insert_lsn()`, `pg_current_wal_flush_lsn()` | `ExecTxn::commit_position`: the durable end of the commit log. |
//! | `pg_last_committed_xact()` | 0A000 (`track_commit_timestamp` is off in PG by default: `could not get commit timestamp data`, 55000, HINT `Make sure the configuration parameter "track_commit_timestamp" is set.`). |
//! | `pg_notify(channel, payload)` | `services.notify`; returns void. NULL channel -> 22004 `channel name cannot be empty`... (PG: empty string error `channel name cannot be empty`). |
//! | `pg_notification_queue_usage()` | `services.notification_queue_usage()`: what listeners have yet to read. |
//! | `pg_listening_channels()` (set-returning) | `services.listening_channels()` one text row each. |
//! | `pg_cancel_backend(pid)`, `pg_terminate_backend(pid[, timeout])` | the rights of the current user over `services.backend_role(pid)`, then `services.cancel_backend(pid, terminate)`. |
//! | `pg_reload_conf()` | `services.reload_config()`, then true. |
//! | `pg_rotate_logfile()` | A WARNING, then false: no log collector runs. |
//! | `pg_trigger_depth()` | Active row trigger call depth. `pg_export_snapshot()` | `ExecTxn::export_snapshot`. |
//! Privileges (`perm::require_sequence_privilege`): nextval USAGE|UPDATE, currval SELECT|USAGE, setval UPDATE;
//! failure 42501 `permission denied for sequence s`.
//! Strictness is applied by the evaluator before calling (strict procs never see NULL arguments).
use std::time::{Duration};
use pgarbor_common::time::{Instant};

use pgarbor_catalog::acl::RoleGraph;
use pgarbor_catalog::model::relation::Persistence;
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_core::locks::{AdvisoryKey, AdvisoryMode, AdvisoryScope};
use pgarbor_core::sequence::SequenceParams;
use pgarbor_types::catalog_data::BuiltinProc;
use pgarbor_types::{Datum, TypeId};

use crate::index_method;
use crate::runtime::Executor;

#[path = "session_fns_dispatch.rs"]
mod dispatch;

/// Names of the procs this module implements (exact `pg_proc.proname`, all overloads).
pub const EXEC_OWNED: &[&str] = &[
    "nextval",
    "currval",
    "lastval",
    "setval",
    "set_config",
    "current_setting",
    "pg_advisory_lock",
    "pg_advisory_lock_shared",
    "pg_advisory_xact_lock",
    "pg_advisory_xact_lock_shared",
    "pg_try_advisory_lock",
    "pg_try_advisory_lock_shared",
    "pg_try_advisory_xact_lock",
    "pg_try_advisory_xact_lock_shared",
    "pg_advisory_unlock",
    "pg_advisory_unlock_shared",
    "pg_advisory_unlock_all",
    "pg_sleep",
    "pg_sleep_for",
    "pg_sleep_until",
    "txid_current",
    "txid_current_if_assigned",
    "pg_current_xact_id",
    "pg_current_xact_id_if_assigned",
    "txid_status",
    "pg_xact_status",
    "txid_current_snapshot",
    "pg_current_snapshot",
    "pg_last_committed_xact",
    "pg_notify",
    "pg_listening_channels",
    "pg_event_trigger_table_rewrite_oid",
    "pg_event_trigger_table_rewrite_reason",
    "pg_notification_queue_usage",
    "pg_cancel_backend",
    "pg_log_backend_memory_contexts",
    "pg_reload_conf",
    "pg_rotate_logfile",
    "pg_terminate_backend",
    "pg_trigger_depth",
    "pg_export_snapshot",
    "pg_create_logical_replication_slot",
    "pg_drop_replication_slot",
];

const FIRST_NORMAL_XID: u32 = 3;
const FIRST_MULTIXACT_ID: u32 = 1;

/// Distance from `id` to `now` in the 32-bit id space; ids below `first_valid` give `INT_MAX`.
fn id_age(now: u32, id: u32, first_valid: u32) -> i32 {
    if id < first_valid {
        i32::MAX
    } else {
        now.wrapping_sub(id) as i32
    }
}

/// Longest sleep slice between two interrupt checks (PG sleeps on its latch; we poll every 10 ms).
const SLEEP_SLICE: Duration = Duration::from_millis(10);
/// `NAMEDATALEN`: a channel name must be strictly shorter (async.c `Async_Notify`).
const NAMEDATALEN: usize = 64;
/// `NOTIFY_PAYLOAD_MAX_LENGTH` = BLCKSZ - NAMEDATALEN - 128 (async.c).
const NOTIFY_PAYLOAD_MAX_LENGTH: usize = 8000;
/// Microseconds per day, and `DAYS_PER_MONTH` as PG's interval-to-duration conversion uses them.
const USECS_PER_DAY: i128 = 86_400_000_000;
const DAYS_PER_MONTH: i128 = 30;

/// True if `proc` is implemented here (exact name match against [`EXEC_OWNED`]).
pub fn handles(proc: &BuiltinProc) -> bool {
    EXEC_OWNED.contains(&proc.name)
        || pgarbor_types::func::VALIDATOR_PROCS.contains(&proc.prosrc)
        || pgarbor_types::func::TRIGGER_PROCS.contains(&proc.name)
        || crate::large_object::handles(proc.name)
        || crate::stats_import::NAMES.contains(&proc.name)
        || crate::xml_map::handles(proc.name)
        || crate::relsize::NAMES.contains(&proc.name)
        || proc.name == crate::currtid::NAME
        || index_method::functions::NAMES.contains(&proc.name)
        || crate::event_trigger::LISTING_FNS.contains(&proc.name)
        || pgarbor_types::func::WAL_POSITION_PROCS.contains(&proc.name)
        || pgarbor_types::func::REPLICATION_ORIGIN_PROCS.contains(&proc.name)
        || matches!(proc.prosrc, "xid_age" | "mxid_age")
}

/// Evaluate an exec-owned scalar function (module docs).
pub fn call(ex: &mut Executor, proc: &BuiltinProc, args: &[Datum], arg_types: &[TypeId]) -> Result<Datum> {
    if pgarbor_types::func::VALIDATOR_PROCS.contains(&proc.prosrc) {
        return crate::validator::call(ex, proc, args);
    }
    if crate::stats_import::NAMES.contains(&proc.name) {
        return crate::stats_import::call(ex, proc.name, args, arg_types);
    }
    if matches!(proc.prosrc, "xid_age" | "mxid_age") {
        let xid = args.first().and_then(Datum::as_oid).ok_or_else(|| bad_arg(0))?;
        return Ok(Datum::Int4(if proc.prosrc == "xid_age" {
            // PG `xid_age`: permanent ids are infinitely old; reading the age assigns no id.
            let now = ex.txn().stable_latest_xid();
            id_age(now as u32, xid, FIRST_NORMAL_XID)
        } else {
            // No multixact is ever created, so the next one is still the first.
            id_age(FIRST_MULTIXACT_ID, xid, FIRST_MULTIXACT_ID)
        }));
    }
    if pgarbor_types::func::REPLICATION_ORIGIN_PROCS.contains(&proc.name) {
        return crate::replication_origin::call(ex, proc.name, args);
    }
    if crate::xml_map::handles(proc.name) {
        return crate::xml_map::call(ex, proc, args);
    }
    if pgarbor_types::func::TRIGGER_PROCS.contains(&proc.name) {
        // Reached only outside a trigger: the trigger manager runs these (exec::triggers). PG's
        // tsvector triggers report through elog, so both variants name `tsvector_update_trigger`.
        return Err(if proc.name == "suppress_redundant_updates_trigger" {
            PgError::new(pgarbor_common::SqlState(*b"39P01"), format!("{}: must be called as trigger", proc.name))
        } else {
            PgError::new(pgarbor_common::SqlState(*b"XX000"), "tsvector_update_trigger: not fired by trigger manager")
        });
    }
    if crate::large_object::handles(proc.name) {
        return crate::large_object::call(ex, proc.name, args);
    }
    if crate::relsize::NAMES.contains(&proc.name) {
        return crate::relsize::call(ex, proc.name, args);
    }
    if proc.name == crate::currtid::NAME {
        return crate::currtid::call(ex, args);
    }
    call_named(ex, proc.name, args)
}

/// Evaluate an exec-owned set-returning function (`pg_listening_channels`).
pub fn call_set(ex: &mut Executor, proc: &BuiltinProc, args: &[Datum]) -> Result<Vec<Datum>> {
    set_named(ex, proc.name, args)
}

/// Internal argument error for a value the evaluator should have coerced already (XX000).
fn bad_arg(i: usize) -> PgError {
    PgError::internal(format!("unexpected type for argument {} of executor function", i + 1))
}

/// Integer argument as i64 (int8, int4 or int2 values).
fn int_arg(args: &[Datum], i: usize) -> Result<i64> {
    match args.get(i) {
        Some(Datum::Int8(v)) => Ok(*v),
        Some(Datum::Int4(v)) => Ok(i64::from(*v)),
        Some(Datum::Int2(v)) => Ok(i64::from(*v)),
        _ => Err(bad_arg(i)),
    }
}

/// `regclass` argument (always `Datum::Oid`).
fn oid_arg(args: &[Datum], i: usize) -> Result<Oid> {
    match args.get(i) {
        Some(Datum::Oid(v)) => Ok(*v),
        _ => Err(bad_arg(i)),
    }
}

/// float8 argument (float4 is widened).
fn float_arg(args: &[Datum], i: usize) -> Result<f64> {
    match args.get(i) {
        Some(Datum::Float8(v)) => Ok(*v),
        Some(Datum::Float4(v)) => Ok(f64::from(*v)),
        _ => Err(bad_arg(i)),
    }
}

/// text argument.
fn text_arg(args: &[Datum], i: usize) -> Result<&str> {
    match args.get(i) {
        Some(d) => d.as_str().ok_or_else(|| bad_arg(i)),
        None => Err(bad_arg(i)),
    }
}

/// Text argument of a non-strict function: NULL (or absent) reads as the empty string.
fn text_or_empty(args: &[Datum], i: usize) -> Result<&str> {
    match args.get(i) {
        None | Some(Datum::Null) => Ok(""),
        Some(d) => d.as_str().ok_or_else(|| bad_arg(i)),
    }
}

/// Optional boolean argument: absent or NULL gives `default`.
fn bool_or(args: &[Datum], i: usize, default: bool) -> bool {
    args.get(i).and_then(Datum::as_bool).unwrap_or(default)
}

/// Advisory key from the argument list: one bigint, or two int4 values.
fn advisory_key(args: &[Datum]) -> Result<AdvisoryKey> {
    match args.len() {
        1 => Ok(AdvisoryKey::Single(int_arg(args, 0)?)),
        2 => {
            let a = i32::try_from(int_arg(args, 0)?).map_err(|_| bad_arg(0))?;
            let b = i32::try_from(int_arg(args, 1)?).map_err(|_| bad_arg(1))?;
            Ok(AdvisoryKey::Pair(a, b))
        }
        _ => Err(PgError::internal("advisory lock function called with an unexpected number of arguments")),
    }
}

/// Result of a void-returning advisory function. PG's `void` is never SQL NULL: its text output is
/// the empty string, so the value must be non-NULL for the void type's output routine to render `""`.
fn void_result() -> Datum {
    Datum::Text(String::new())
}

/// Mode and scope encoded in an advisory function name (`_shared` suffix, `_xact_` infix).
fn advisory_flags(name: &str) -> (AdvisoryMode, AdvisoryScope) {
    let mode = if name.ends_with("_shared") { AdvisoryMode::Shared } else { AdvisoryMode::Exclusive };
    let scope = if name.contains("_xact_") { AdvisoryScope::Transaction } else { AdvisoryScope::Session };
    (mode, scope)
}

/// Sequence parameters of the relation `relid` from a catalog environment. A relation that exists but
/// is not a sequence gives 42809; an unknown OID gives 42P01.
fn seq_params_in(env: &CatalogEnv, relid: Oid) -> Result<SequenceParams> {
    let snap = env.snapshot();
    let identity = snap.class_identity(relid);
    match snap.sequence(relid) {
        Some(seq) => {
            let name = match identity {
                Some((_, n, _)) => n.to_string(),
                None => seq.name.clone(),
            };
            Ok(SequenceParams {
                name,
                increment: seq.increment,
                min_value: seq.min,
                max_value: seq.max,
                start: seq.start,
                cache: seq.cache,
                cycle: seq.cycle,
            })
        }
        None => match identity {
            Some((_, name, _)) => {
                // sequence.c `sequence_open`: "cannot open relation" + errdetail_relkind_not_supported.
                let word = match snap.relation(relid).map(|r| &r.kind) {
                    Some(pgarbor_catalog::model::RelKind::Table) => "tables",
                    Some(pgarbor_catalog::model::RelKind::PartitionedTable) => "partitioned tables",
                    Some(pgarbor_catalog::model::RelKind::View) => "views",
                    Some(pgarbor_catalog::model::RelKind::MatView) => "materialized views",
                    Some(pgarbor_catalog::model::RelKind::Index) => "indexes",
                    Some(pgarbor_catalog::model::RelKind::PartitionedIndex) => "partitioned indexes",
                    Some(pgarbor_catalog::model::RelKind::CompositeType) => "composite types",
                    Some(pgarbor_catalog::model::RelKind::ForeignTable) => "foreign tables",
                    _ => "this kind of relation",
                };
                Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("cannot open relation \"{name}\""))
                    .with_detail(format!("This operation is not supported for {word}.")))
            }
            None => Err(PgError::new(SqlState::UNDEFINED_TABLE, format!("relation with OID {relid} does not exist"))),
        },
    }
}

/// [`seq_params_in`] over the executor's current catalog snapshot.
fn sequence_params(ex: &Executor, relid: Oid) -> Result<SequenceParams> {
    crate::temp::check_not_other_temp(&ex.se().env, relid, "access")?;
    seq_params_in(&ex.se().env, relid)
}

/// Convert a float8 number of seconds to a sleep duration (NaN and negatives sleep 0; infinity is
/// capped at `Duration::MAX`).
fn secs_to_duration(secs: f64) -> Duration {
    if secs.is_nan() || secs <= 0.0 {
        return Duration::ZERO;
    }
    Duration::try_from_secs_f64(secs).unwrap_or(Duration::MAX)
}

/// Sleep for `total`, checking interrupts before every slice so cancel and statement_timeout end the
/// wait promptly (PG `pg_sleep` loops over WaitLatch the same way).
fn sleep_for(ex: &Executor, total: Duration) -> Result<()> {
    let start = Instant::now();
    loop {
        ex.check_interrupts()?;
        let elapsed = start.elapsed();
        if elapsed >= total {
            return Ok(());
        }
        std::thread::sleep(total.saturating_sub(elapsed).min(SLEEP_SLICE));
    }
}

/// Record `n` sequence block fetch+hit entries for `pg_statio_*_sequences`.
pub(crate) fn record_seq_io_n(ex: &mut Executor, relid: Oid, n: i64) {
    if n <= 0 {
        return;
    }
    let counter = crate::stat_counts::reads(ex, relid);
    if let Some(counter) = counter {
        counter.blocks_fetched.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
        counter.blocks_hit.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Record one sequence block fetch+hit for `pg_statio_*_sequences`.
pub(crate) fn record_seq_io(ex: &mut Executor, relid: Oid) {
    record_seq_io_n(ex, relid, 1);
}

/// Run a sequence write. PostgreSQL lets a read-only transaction advance a temporary sequence, and only
/// that one, even from a statement that is writing a temporary table.
fn with_sequence_writes<T>(ex: &mut Executor, relid: Oid, write: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
    let temp = ex.se().env.snapshot().sequence(relid).is_some_and(|s| s.persistence == Persistence::Temp);
    let previous = ex.txn().set_temp_writes(temp);
    let written = write(ex);
    ex.txn().set_temp_writes(previous);
    if written.is_ok() {
        record_seq_io(ex, relid);
    }
    written
}

/// `nextval` for an identity column's default: no privilege check on the sequence.
pub(crate) fn identity_nextval(ex: &mut Executor, relid: Oid) -> Result<Datum> {
    let params = sequence_params(ex, relid)?;
    let v = with_sequence_writes(ex, relid, |ex| ex.txn().seq_nextval(relid, &params))?;
    Ok(Datum::Int8(v))
}

/// Scalar dispatch by `pg_proc.proname` (module docs).
fn call_named(ex: &mut Executor, name: &str, args: &[Datum]) -> Result<Datum> {
    if index_method::functions::NAMES.contains(&name) {
        let block = if args.len() > 1 { Some(int_arg(args, 1)?) } else { None };
        return index_method::functions::call(ex, name, oid_arg(args, 0)?, block);
    }
    match name {
        "nextval" | "currval" | "lastval" | "setval" => dispatch::call_sequence(ex, name, args),
        "set_config" | "current_setting" => dispatch::call_guc(ex, name, args),
        "pg_advisory_lock"
        | "pg_advisory_lock_shared"
        | "pg_advisory_xact_lock"
        | "pg_advisory_xact_lock_shared"
        | "pg_try_advisory_lock"
        | "pg_try_advisory_lock_shared"
        | "pg_try_advisory_xact_lock"
        | "pg_try_advisory_xact_lock_shared"
        | "pg_advisory_unlock"
        | "pg_advisory_unlock_shared"
        | "pg_advisory_unlock_all" => dispatch::call_advisory(ex, name, args),
        "pg_sleep" | "pg_sleep_for" | "pg_sleep_until" => dispatch::call_sleep(ex, name, args),
        "txid_current"
        | "pg_current_xact_id"
        | "txid_current_if_assigned"
        | "pg_current_xact_id_if_assigned"
        | "txid_current_snapshot"
        | "pg_current_snapshot"
        | "txid_status"
        | "pg_xact_status" => dispatch::call_txid(ex, name, args),
        // A commit is written and made durable in one step and nothing of it is written earlier, so the
        // insert, write and flush positions are the same (amendment storage-wal-positions).
        "pg_current_wal_lsn" | "pg_current_wal_insert_lsn" | "pg_current_wal_flush_lsn" => ex
            .txn()
            .commit_position()
            .map(|position| Datum::Int8(position as i64))
            .ok_or_else(|| PgError::unimplemented("EXE-10", format!("{name} without a database file"))),
        "pg_last_committed_xact" => Err(PgError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "could not get commit timestamp data",
        )
        .with_hint("Make sure the configuration parameter \"track_commit_timestamp\" is set.")),
        "pg_notify"
        | "pg_reload_conf"
        | "pg_rotate_logfile"
        | "pg_cancel_backend"
        | "pg_terminate_backend"
        | "pg_log_backend_memory_contexts"
        | "pg_create_logical_replication_slot"
        | "pg_drop_replication_slot" => dispatch::call_admin(ex, name, args),
        "pg_notification_queue_usage" => Ok(Datum::Float8(ex.se().services.notification_queue_usage())),
        "pg_listening_channels" => Err(PgError::internal(
            "set-returning function pg_listening_channels called in a scalar position",
        )),
        "pg_event_trigger_table_rewrite_oid" | "pg_event_trigger_table_rewrite_reason" => {
            crate::event_trigger::rewrite_info(name)
        }
        "pg_event_trigger_dropped_objects" | "pg_event_trigger_ddl_commands" => Err(PgError::internal(format!(
            "set-returning function {name} called in a scalar position"
        ))),
        "pg_trigger_depth" => Ok(Datum::Int4(crate::plpgsql::trigger_depth())),
        "pg_export_snapshot" => Ok(Datum::Text(ex.txn().export_snapshot()?)),
        other => Err(PgError::internal(format!("function {other} is not executor-owned"))),
    }
}

/// Cancel (`terminate = false`) or end the backend `pid` for the current user, false when there is none. The rights are
/// those of the executing role, so a `SECURITY DEFINER` function signals with the rights of its owner.
fn signal_backend(ex: &Executor, pid: i32, terminate: bool) -> Result<bool> {
    let se = ex.se();
    let Some(target) = se.services.backend_role(pid) else { return Ok(false) };
    // A role dropped since its session logged in holds no privileges and is not a superuser.
    let graph = RoleGraph::build(se.env.snapshot(), se.env.database())?;
    check_may_signal(&graph, se.env.current_user(), &[target], terminate)?;
    let signalled = se.services.cancel_backend(pid, terminate)?;
    // A backend that signalled itself acts on the signal at once.
    ex.check_interrupts()?;
    Ok(signalled)
}

/// Whether `me` may signal the backends that the roles `targets` logged in to: those of a superuser are for superusers
/// only, the others also for members of the role and of `pg_signal_backend`.
pub(crate) fn check_may_signal(graph: &RoleGraph, me: Oid, targets: &[Oid], terminate: bool) -> Result<()> {
    const PG_SIGNAL_BACKEND: Oid = 4200;
    let denied = |detail: &str| {
        let action = if terminate { "terminate process" } else { "cancel query" };
        Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("permission denied to {action}")).with_detail(detail))
    };
    if !graph.is_superuser(me) && targets.iter().any(|role| graph.is_superuser(*role)) {
        return denied(if terminate {
            "Only roles with the SUPERUSER attribute may terminate processes of roles with the SUPERUSER attribute."
        } else {
            "Only roles with the SUPERUSER attribute may cancel queries of roles with the SUPERUSER attribute."
        });
    }
    if graph.has_privs_of_role(me, PG_SIGNAL_BACKEND)? {
        return Ok(());
    }
    for role in targets {
        if !graph.has_privs_of_role(me, *role)? {
            return denied(if terminate {
                "Only roles with privileges of the role whose process is being terminated or with privileges of the \"pg_signal_backend\" role may terminate this process."
            } else {
                "Only roles with privileges of the role whose query is being canceled or with privileges of the \"pg_signal_backend\" role may cancel this query."
            });
        }
    }
    Ok(())
}

/// Set-returning dispatch by `pg_proc.proname` (module docs).
fn set_named(ex: &mut Executor, name: &str, args: &[Datum]) -> Result<Vec<Datum>> {
    let _ = args;
    match name {
        "pg_listening_channels" => Ok(ex.se().services.listening_channels().into_iter().map(Datum::Text).collect()),
        "pg_event_trigger_dropped_objects" | "pg_event_trigger_ddl_commands" => crate::event_trigger::listing_rows(name),
        other => Err(PgError::internal(format!("function {other} is not an executor-owned set function"))),
    }
}

#[cfg(test)]
#[path = "session_fns_tests.rs"]
mod tests;
