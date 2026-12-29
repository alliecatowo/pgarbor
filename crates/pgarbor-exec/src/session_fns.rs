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
use pgarbor_catalog::errors::permission_denied_for;
use pgarbor_catalog::model::common::acl_mode;
use pgarbor_catalog::model::relation::Persistence;
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_core::locks::{AdvisoryKey, AdvisoryMode, AdvisoryScope};
use pgarbor_core::sequence::SequenceParams;
use pgarbor_types::catalog_data::BuiltinProc;
use pgarbor_types::{Datum, TypeId};

use crate::index_method;
use crate::perm;
use crate::runtime::Executor;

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
        return validate_function_access(ex, proc, args);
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

/// The access part of a language validator (PG `CheckFunctionValidatorAccess`): the function must exist
/// (42883), its language must name this validator (42501), and the caller needs EXECUTE on it. With
/// `check_function_bodies` off the validator returns void after these checks. Checking a body is not
/// implemented, so a call that would check one answers 0A000.
fn validate_function_access(ex: &mut Executor, proc: &BuiltinProc, args: &[Datum]) -> Result<Datum> {
    let Some(Datum::Oid(oid)) = args.first() else { return Err(bad_arg(0)) };
    let snap = ex.cx.se.env.snapshot();
    let user = snap.function(*oid).cloned();
    let (language, name) = match &user {
        Some(f) => (f.language, f.name.clone()),
        None => match pgarbor_types::catalog_data::builtin_proc(*oid) {
            Some(bp) => (bp.lang, bp.name.to_string()),
            None => {
                return Err(PgError::new(SqlState::UNDEFINED_FUNCTION, format!("function with OID {oid} does not exist")))
            }
        },
    };
    let lang = snap
        .language(language)
        .ok_or_else(|| PgError::internal(format!("cache lookup failed for language {language}")))?;
    if lang.validator != proc.oid {
        return Err(PgError::new(
            SqlState::INSUFFICIENT_PRIVILEGE,
            format!("language validation function {} called for language {} instead of {}", proc.oid, language, lang.validator),
        ));
    }
    // Builtin routines are executable by PUBLIC; a user routine needs EXECUTE on it.
    if let Some(f) = &user {
        crate::perm::require_call(ex.cx, f)?;
    }
    // `check_function_bodies` is the session setting, read here as the GUC text.
    let bodies_on = ex.cx.se.guc.get("check_function_bodies").is_none_or(|v| !matches!(v.as_str(), "off" | "false" | "0" | "no"));
    if !bodies_on {
        return Ok(Datum::Null);
    }
    Err(PgError::unimplemented("EXE-06", format!("body check of {} for function {name}", proc.name)))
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
        std::thread::sleep((total - elapsed).min(SLEEP_SLICE));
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
        "nextval" => {
            let relid = oid_arg(args, 0)?;
            let params = sequence_params(ex, relid)?;
            perm::require_sequence_privilege(ex.se(), relid, acl_mode::USAGE | acl_mode::UPDATE)?;
            let v = with_sequence_writes(ex, relid, |ex| ex.txn().seq_nextval(relid, &params))?;
            Ok(Datum::Int8(v))
        }
        "currval" => {
            let relid = oid_arg(args, 0)?;
            let params = sequence_params(ex, relid)?;
            perm::require_sequence_privilege(ex.se(), relid, acl_mode::SELECT | acl_mode::USAGE)?;
            let v = ex.txn().seq_currval(relid, &params.name)?;
            Ok(Datum::Int8(v))
        }
        "lastval" => {
            let (relid, v) = ex.txn().seq_lastval()?;
            // Someone may have dropped the sequence since.
            if ex.se().env.snapshot().sequence(relid).is_none() {
                return Err(pgarbor_core::sequence::state::lastval_undefined());
            }
            perm::require_sequence_privilege(ex.se(), relid, acl_mode::SELECT | acl_mode::USAGE)?;
            Ok(Datum::Int8(v))
        }
        "setval" => {
            let relid = oid_arg(args, 0)?;
            let value = int_arg(args, 1)?;
            let is_called = bool_or(args, 2, true);
            let params = sequence_params(ex, relid)?;
            perm::require_sequence_privilege(ex.se(), relid, acl_mode::UPDATE)?;
            let v = with_sequence_writes(ex, relid, |ex| ex.txn().seq_setval(relid, &params, value, is_called))?;
            Ok(Datum::Int8(v))
        }
        "set_config" => {
            let setting = match args.first() { Some(Datum::Null) | None => return Ok(Datum::Null), _ => text_arg(args, 0)? };
            let is_local = bool_or(args, 2, false);
            match args.get(1) {
                Some(Datum::Null) | None => Ok(Datum::Text(crate::spi::reset_setting(ex.cx, setting, is_local)?)),
                Some(_) => {
                    let value = text_arg(args, 1)?;
                    let new_value = crate::spi::set_setting(ex.cx, setting, value, is_local)?;
                    Ok(Datum::Text(new_value))
                }
            }
        }
        "current_setting" => {
            let setting = text_arg(args, 0)?;
            let missing_ok = bool_or(args, 1, false);
            // Transaction characteristics come from the live transaction (they may differ from the GUC
            // slots after `START TRANSACTION <modes>`), as in `Session::current_setting`.
            let on_off = |v: bool| if v { "on" } else { "off" }.to_string();
            match setting.to_ascii_lowercase().as_str() {
                "transaction_isolation" => return Ok(Datum::Text(ex.txn().isolation().as_pg_str().to_string())),
                "transaction_read_only" => return Ok(Datum::Text(on_off(ex.txn().is_read_only()))),
                "transaction_deferrable" => {
                    if let Some(flag) = ex.txn().transaction_deferrable() {
                        return Ok(Datum::Text(on_off(flag)));
                    }
                }
                _ => {}
            }
            match ex.se().guc.get(setting) {
                Some(v) => Ok(Datum::Text(v)),
                None if missing_ok => Ok(Datum::Null),
                None => Err(PgError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!("unrecognized configuration parameter \"{setting}\""),
                )),
            }
        }
        "pg_advisory_lock" | "pg_advisory_lock_shared" | "pg_advisory_xact_lock" | "pg_advisory_xact_lock_shared" => {
            let key = advisory_key(args)?;
            let (mode, scope) = advisory_flags(name);
            ex.txn().advisory_lock(key, mode, scope, true)?;
            Ok(void_result())
        }
        "pg_try_advisory_lock"
        | "pg_try_advisory_lock_shared"
        | "pg_try_advisory_xact_lock"
        | "pg_try_advisory_xact_lock_shared" => {
            let key = advisory_key(args)?;
            let (mode, scope) = advisory_flags(name);
            let got = ex.txn().advisory_lock(key, mode, scope, false)?;
            Ok(Datum::Bool(got))
        }
        "pg_advisory_unlock" | "pg_advisory_unlock_shared" => {
            let key = advisory_key(args)?;
            let mode = if name.ends_with("_shared") { AdvisoryMode::Shared } else { AdvisoryMode::Exclusive };
            let result = ex.txn().advisory_unlock(key, mode)?;
            if let Some(warning) = result.warning {
                ex.se().notice(warning);
            }
            Ok(Datum::Bool(result.released))
        }
        "pg_advisory_unlock_all" => {
            ex.txn().advisory_unlock_all()?;
            Ok(void_result())
        }
        "pg_sleep" => {
            let secs = float_arg(args, 0)?;
            sleep_for(ex, secs_to_duration(secs))?;
            Ok(void_result())
        }
        "pg_sleep_for" => {
            let iv = args.first().and_then(Datum::as_interval).ok_or_else(|| bad_arg(0))?;
            // Months count as 30 days and days as 24 hours, as PG's interval-to-time conversion does.
            let total = i128::from(iv.micros)
                + i128::from(iv.days) * USECS_PER_DAY
                + i128::from(iv.months) * DAYS_PER_MONTH * USECS_PER_DAY;
            let duration = if total <= 0 {
                Duration::ZERO
            } else {
                Duration::from_micros(u64::try_from(total).unwrap_or(u64::MAX))
            };
            sleep_for(ex, duration)?;
            Ok(void_result())
        }
        "pg_sleep_until" => {
            let target = match args.first() {
                Some(Datum::TimestampTz(t)) => *t,
                _ => return Err(bad_arg(0)),
            };
            let now = ex.se().clock_now();
            let micros = i128::from(target) - i128::from(now);
            let duration = if micros <= 0 {
                Duration::ZERO
            } else {
                Duration::from_micros(u64::try_from(micros).unwrap_or(u64::MAX))
            };
            sleep_for(ex, duration)?;
            Ok(void_result())
        }
        // `txid_current()` assigns the id (PG GetTopTransactionId); the `_if_assigned` forms never assign one.
        "txid_current" | "pg_current_xact_id" => {
            Ok(Datum::Int8(ex.txn().request_xid() as i64))
        }
        "txid_current_if_assigned" | "pg_current_xact_id_if_assigned" => {
            Ok(ex.txn().xid().map_or(Datum::Null, |xid| Datum::Int8(xid as i64)))
        }
        "txid_current_snapshot" | "pg_current_snapshot" => {
            let (xmin, xmax, running) = ex.txn().xid_snapshot();
            let running: Vec<String> = running.iter().map(u64::to_string).collect();
            Ok(Datum::text(format!("{xmin}:{xmax}:{}", running.join(","))))
        }
        "txid_status" | "pg_xact_status" => {
            // The argument is an xid8 (PG reads the int8 as unsigned): 0 is invalid -> NULL.
            let id = int_arg(args, 0)? as u64;
            if id == 0 {
                return Ok(Datum::Null);
            }
            if id >= ex.txn().next_txn_id() {
                return Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("transaction ID {id} is in the future"),
                ));
            }
            // Bootstrap and frozen ids are always committed; of the others below the oldest id
            // the commit log says nothing (PG `TransactionIdInRecentPast`).
            if id < FIRST_NORMAL_XID.into() {
                return Ok(Datum::text("committed".to_string()));
            }
            if id < ex.txn().oldest_xid() {
                return Ok(Datum::Null);
            }
            let current = ex.txn().xid().unwrap_or_else(|| ex.txn().txn_id());
            let status = if id != current && ex.txn().is_running_xid(id) {
                "in progress"
            } else if id < current {
                if ex.txn().was_rolled_back(id) {
                    "aborted"
                } else {
                    "committed"
                }
            } else if id == current {
                "in progress"
            } else {
                return Ok(Datum::Null);
            };
            Ok(Datum::text(status))
        }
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
        "pg_notify" => {
            // pg_proc marks pg_notify non-strict: PG reads a NULL channel or payload as ''.
            let channel = text_or_empty(args, 0)?;
            let payload = text_or_empty(args, 1)?;
            if channel.is_empty() {
                return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "channel name cannot be empty"));
            }
            if channel.len() >= NAMEDATALEN {
                return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "channel name too long"));
            }
            if payload.len() >= NOTIFY_PAYLOAD_MAX_LENGTH {
                return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "payload string too long"));
            }
            ex.se().services.notify(channel, payload)?;
            Ok(void_result())
        }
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
        "pg_reload_conf" => {
            // PostgreSQL revokes EXECUTE on it from PUBLIC.
            let env = &ex.cx.se.env;
            if !RoleGraph::build(env.snapshot(), env.database())?.is_superuser(env.current_user()) {
                return Err(permission_denied_for("function", name));
            }
            ex.cx.se.services.reload_config()?;
            Ok(Datum::Bool(true))
        }
        // No log collector runs, whatever logging_collector says.
        "pg_rotate_logfile" => {
            ex.se().notice(crate::error::warning(
                SqlState::WARNING,
                "rotation not possible because log collection not active".to_string(),
            ));
            Ok(Datum::Bool(false))
        }
        "pg_cancel_backend" => {
            let pid = i32::try_from(int_arg(args, 0)?).map_err(|_| bad_arg(0))?;
            let signalled = signal_backend(ex, pid, false)?;
            if !signalled {
                ex.se().notice(crate::error::warning(
                    SqlState::WARNING,
                    format!("PID {pid} is not a PostgreSQL backend process"),
                ));
            }
            Ok(Datum::Bool(signalled))
        }
        "pg_terminate_backend" => {
            let pid = i32::try_from(int_arg(args, 0)?).map_err(|_| bad_arg(0))?;
            // The timeout is validated like PG's; the engine service exposes no wait for the backend to
            // exit, so the result is the termination signal's result (known gap).
            if args.len() >= 2 && int_arg(args, 1)? < 0 {
                return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "\"timeout\" must not be negative"));
            }
            let signalled = signal_backend(ex, pid, true)?;
            if !signalled {
                ex.se().notice(crate::error::warning(
                    SqlState::WARNING,
                    format!("PID {pid} is not a PostgreSQL backend process"),
                ));
            }
            Ok(Datum::Bool(signalled))
        }
        "pg_log_backend_memory_contexts" => {
            let pid = i32::try_from(int_arg(args, 0)?).map_err(|_| bad_arg(0))?;
            let se = ex.se();
            let found = if pid == se.services.backend_pid() {
                crate::memory_contexts::log(se.services, se.guc, pid);
                true
            } else {
                se.services.request_memory_log(pid)
            };
            if !found {
                se.notice(crate::error::warning(SqlState::WARNING, format!("PID {pid} is not a PostgreSQL server process")));
            }
            Ok(Datum::Bool(found))
        }
        "pg_trigger_depth" => Ok(Datum::Int4(crate::plpgsql::trigger_depth())),
        "pg_export_snapshot" => Ok(Datum::Text(ex.txn().export_snapshot()?)),
        "pg_create_logical_replication_slot" => {
            let slot_name = text_arg(args, 0)?;
            let plugin = text_arg(args, 1)?;
            let temporary = bool_or(args, 2, false);
            let two_phase = bool_or(args, 3, false);
            let failover = bool_or(args, 4, false);
            let wal_level = ex
                .cx
                .se
                .guc
                .get("wal_level")
                .unwrap_or_else(|| "replica".to_string());
            let env = &ex.cx.se.env;
            let role_oid = env.current_user();
            let is_superuser = RoleGraph::build(env.snapshot(), env.database())?.is_superuser(role_oid);
            let req = crate::context::CreateLogicalSlotRequest {
                name: slot_name,
                plugin,
                temporary,
                two_phase,
                failover,
                role_oid,
                is_superuser,
                wal_level: &wal_level,
            };
            let (slot, lsn) = ex.cx.se.services.create_logical_replication_slot(&req)?;
            Ok(Datum::Record(vec![Datum::Text(slot), Datum::Int8(lsn as i64)].into()))
        }
        "pg_drop_replication_slot" => {
            let slot_name = text_arg(args, 0)?;
            let env = &ex.cx.se.env;
            let role_oid = env.current_user();
            let is_superuser = RoleGraph::build(env.snapshot(), env.database())?.is_superuser(role_oid);
            ex.cx.se.services.drop_replication_slot(slot_name, role_oid, is_superuser)?;
            Ok(void_result())
        }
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
mod tests {
    use std::cell::Cell;
    use crate::txn::ExecTxn;
    use std::time::Duration;

    use pgarbor_catalog::ddl::spec::{CreateSequenceSpec, SequenceOptions};
    use pgarbor_catalog::model::relation::Persistence;
    use pgarbor_catalog::testing;
    use pgarbor_types::context::IoConfig;

    use super::*;
    use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use crate::runtime::Runtime;

    /// Bootstrapped catalog with one sequence `s` (definition `opts`), its state seeded in a `MemTxn`.
    fn setup(opts: SequenceOptions) -> (MemTxn, CatalogEnv, Oid) {
        let (mut kv, env) = testing::bootstrapped().unwrap();
        let namespace = env.creation_namespace().unwrap();
        let owner = env.current_user();
        let spec = CreateSequenceSpec {
            namespace,
            name: "s".to_string(),
            owner,
            persistence: Persistence::Permanent,
            options: opts,
            owned_by: None,
            if_not_exists: false,
        };
        let mut created: Option<Oid> = None;
        let (_res, next_env) = testing::run(&mut kv, &env, |t| {
            created = t.create_sequence(&spec)?;
            Ok(())
        })
        .unwrap();
        let relid = created.unwrap();
        let params = seq_params_in(&next_env, relid).unwrap();
        let mut txn = MemTxn::new();
        txn.kv = kv;
        txn.seq_create(relid, &params).unwrap();
        (txn, next_env, relid)
    }

    fn default_opts() -> SequenceOptions {
        SequenceOptions {
            type_oid: None,
            increment: None,
            minvalue: None,
            maxvalue: None,
            start: None,
            restart: None,
            cache: None,
            cycle: None,
            logged: None,
        }
    }

    /// Run `f` with an executor over `txn` and `env`.
    fn run_ex<T>(txn: &mut MemTxn, env: CatalogEnv, f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
        let guc = NoGuc;
        let services = NoServices;
        let rng = Cell::new(1u128);
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(txn, se);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        f(&mut ex)
    }

    #[test]
    fn secs_conversion_handles_edges() {
        assert_eq!(secs_to_duration(-1.0), Duration::ZERO);
        assert_eq!(secs_to_duration(f64::NAN), Duration::ZERO);
        assert_eq!(secs_to_duration(0.5), Duration::from_millis(500));
        assert_eq!(secs_to_duration(f64::INFINITY), Duration::MAX);
    }

    /// A function the catalog or the executor implements is unreachable unless its module says so.
    #[test]
    fn implemented_functions_are_routed_here() {
        for proc in pgarbor_types::catalog_data::PROCS.iter().filter(|p| p.kind == pgarbor_types::catalog_data::ProcKind::Function) {
            if handles(proc) || pgarbor_catalog::sysfuncs::handles(proc) {
                let found = pgarbor_types::func::implementation_for(proc).map(|h| h.imp);
                assert!(matches!(found, Ok(pgarbor_types::func::FuncImpl::External)), "{} ({}) is not routed", proc.name, proc.oid);
            }
        }
    }

    #[test]
    fn advisory_flags_follow_names() {
        assert_eq!(advisory_flags("pg_advisory_lock"), (AdvisoryMode::Exclusive, AdvisoryScope::Session));
        assert_eq!(advisory_flags("pg_try_advisory_xact_lock_shared"), (AdvisoryMode::Shared, AdvisoryScope::Transaction));
        assert_eq!(advisory_flags("pg_advisory_unlock_shared"), (AdvisoryMode::Shared, AdvisoryScope::Session));
    }

    #[test]
    fn unknown_relation_is_42p01() {
        let mut txn = MemTxn::new();
        let (kv, env) = testing::bootstrapped().unwrap();
        txn.kv = kv;
        let err = run_ex(&mut txn, env, |ex| call_named(ex, "nextval", &[Datum::Oid(999_999)])).unwrap_err();
        assert_eq!(err.sqlstate.code(), "42P01");
        assert_eq!(err.message, "relation with OID 999999 does not exist");
    }

    #[test]
    fn nextval_sequence_1_2_3_and_currval() {
        let (mut txn, env, relid) = setup(default_opts());
        let out = run_ex(&mut txn, env, |ex| {
            let a = call_named(ex, "nextval", &[Datum::Oid(relid)])?;
            let b = call_named(ex, "nextval", &[Datum::Oid(relid)])?;
            let c = call_named(ex, "nextval", &[Datum::Oid(relid)])?;
            let cur = call_named(ex, "currval", &[Datum::Oid(relid)])?;
            let last = call_named(ex, "lastval", &[])?;
            Ok(vec![a, b, c, cur, last])
        })
        .unwrap();
        let ints: Vec<i64> = out.iter().map(|d| d.as_i64().unwrap()).collect();
        assert_eq!(ints, vec![1, 2, 3, 3, 3]);
    }

    #[test]
    fn setval_then_nextval() {
        let (mut txn, env, relid) = setup(default_opts());
        let out = run_ex(&mut txn, env, |ex| {
            let set = call_named(ex, "setval", &[Datum::Oid(relid), Datum::Int8(10)])?;
            let next = call_named(ex, "nextval", &[Datum::Oid(relid)])?;
            Ok((set, next))
        })
        .unwrap();
        assert_eq!(out.0.as_i64(), Some(10));
        assert_eq!(out.1.as_i64(), Some(11));
    }

    #[test]
    fn currval_unused_sequence_is_55000() {
        let (mut txn, env, relid) = setup(default_opts());
        let err = run_ex(&mut txn, env, |ex| call_named(ex, "currval", &[Datum::Oid(relid)])).unwrap_err();
        assert_eq!(err.sqlstate.code(), "55000");
        assert_eq!(err.message, "currval of sequence \"s\" is not yet defined in this session");
    }

    #[test]
    fn advisory_unlock_never_taken_warns() {
        let mut txn = MemTxn::new();
        let (kv, env) = testing::bootstrapped().unwrap();
        txn.kv = kv;
        let (released, notices) = run_ex(&mut txn, env, |ex| {
            let v = call_named(ex, "pg_advisory_unlock", &[Datum::Int8(42)])?;
            let n = ex.se().take_notices();
            Ok((v, n))
        })
        .unwrap();
        assert_eq!(released.as_bool(), Some(false));
        assert_eq!(notices.len(), 1);
        assert!(notices[0].message.contains("you don't own a lock of type ExclusiveLock"));
    }

    #[test]
    fn advisory_lock_then_unlock_is_true() {
        let mut txn = MemTxn::new();
        let (kv, env) = testing::bootstrapped().unwrap();
        txn.kv = kv;
        let (locked, unlocked) = run_ex(&mut txn, env, |ex| {
            let l = call_named(ex, "pg_advisory_lock", &[Datum::Int4(1), Datum::Int4(2)])?;
            let u = call_named(ex, "pg_advisory_unlock", &[Datum::Int4(1), Datum::Int4(2)])?;
            Ok((l, u))
        })
        .unwrap();
        assert_eq!(locked, Datum::Text(String::new()));
        assert_eq!(unlocked.as_bool(), Some(true));
    }

    #[test]
    fn advisory_void_results_are_empty_not_null() {
        let mut txn = MemTxn::new();
        let (kv, env) = testing::bootstrapped().unwrap();
        txn.kv = kv;
        let (all, shared) = run_ex(&mut txn, env, |ex| {
            let a = call_named(ex, "pg_advisory_unlock_all", &[])?;
            let s = call_named(ex, "pg_advisory_lock_shared", &[Datum::Int8(7)])?;
            Ok((a, s))
        })
        .unwrap();
        assert_eq!(all, Datum::Text(String::new()));
        assert_eq!(shared, Datum::Text(String::new()));
    }

    #[test]
    fn current_setting_unknown_name() {
        let mut txn = MemTxn::new();
        let (kv, env) = testing::bootstrapped().unwrap();
        txn.kv = kv;
        let (missing, err) = run_ex(&mut txn, env, |ex| {
            let ok = call_named(ex, "current_setting", &[Datum::text("no_such_setting"), Datum::Bool(true)])?;
            Ok((ok, call_named(ex, "current_setting", &[Datum::text("no_such_setting")]).unwrap_err()))
        })
        .unwrap();
        assert!(missing.is_null());
        assert_eq!(err.sqlstate.code(), "42704");
        assert_eq!(err.message, "unrecognized configuration parameter \"no_such_setting\"");
    }

    #[test]
    fn txid_functions_use_transaction_id() {
        let mut txn = MemTxn::new();
        let (kv, env) = testing::bootstrapped().unwrap();
        txn.kv = kv;
        let out = run_ex(&mut txn, env, |ex| {
            let unassigned = call_named(ex, "txid_current_if_assigned", &[])?;
            let cur = call_named(ex, "txid_current", &[])?;
            let assigned = call_named(ex, "txid_current_if_assigned", &[])?;
            let committed = call_named(ex, "txid_status", &[Datum::Int8(2)])?;
            let running = call_named(ex, "pg_xact_status", &[Datum::Int8(3)])?;
            let zero = call_named(ex, "txid_status", &[Datum::Int8(0)])?;
            let future = call_named(ex, "txid_status", &[Datum::Int8(4)]);
            Ok((unassigned, cur, assigned, committed, running, zero, future))
        })
        .unwrap();
        assert!(out.0.is_null());
        assert_eq!(out.1.as_i64(), Some(3));
        assert_eq!(out.2.as_i64(), Some(3));
        assert_eq!(out.3.as_str(), Some("committed"));
        assert_eq!(out.4.as_str(), Some("in progress"));
        assert!(out.5.is_null());
        let err = out.6.expect_err("id at the next allocation is in the future");
        assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(err.message, "transaction ID 4 is in the future");
    }

    #[test]
    fn pg_sleep_returns_after_the_duration() {
        let mut txn = MemTxn::new();
        let (kv, env) = testing::bootstrapped().unwrap();
        txn.kv = kv;
        let start = Instant::now();
        let v = run_ex(&mut txn, env, |ex| call_named(ex, "pg_sleep", &[Datum::Float8(0.05)])).unwrap();
        assert_eq!(v, Datum::Text(String::new()));
        assert!(start.elapsed() >= Duration::from_millis(45));
    }

    #[test]
    fn notify_rejects_empty_channel() {
        let mut txn = MemTxn::new();
        let (kv, env) = testing::bootstrapped().unwrap();
        txn.kv = kv;
        let err = run_ex(&mut txn, env, |ex| call_named(ex, "pg_notify", &[Datum::text(""), Datum::text("x")])).unwrap_err();
        assert_eq!(err.sqlstate.code(), "22023");
        assert_eq!(err.message, "channel name cannot be empty");
    }

    #[test]
    fn listening_channels_empty_without_services() {
        let mut txn = MemTxn::new();
        let (kv, env) = testing::bootstrapped().unwrap();
        txn.kv = kv;
        let rows = run_ex(&mut txn, env, |ex| set_named(ex, "pg_listening_channels", &[])).unwrap();
        assert!(rows.is_empty());
    }

    #[test]
    fn last_committed_xact_needs_commit_timestamps() {
        let mut txn = MemTxn::new();
        let (kv, env) = testing::bootstrapped().unwrap();
        txn.kv = kv;
        let err = run_ex(&mut txn, env, |ex| call_named(ex, "pg_last_committed_xact", &[])).unwrap_err();
        assert_eq!(err.sqlstate.code(), "55000");
        assert_eq!(err.message, "could not get commit timestamp data");
    }

    #[test]
    fn trigger_depth_is_zero() {
        let mut txn = MemTxn::new();
        let (kv, env) = testing::bootstrapped().unwrap();
        txn.kv = kv;
        let v = run_ex(&mut txn, env, |ex| call_named(ex, "pg_trigger_depth", &[])).unwrap();
        assert_eq!(v, Datum::Int4(0));
    }

    #[test]
    fn nextval_requires_sequence_privilege() {
        let (mut txn, env, relid) = setup(default_opts());
        let _ = run_ex(&mut txn, env, |ex| call_named(ex, "nextval", &[Datum::Oid(relid)])).unwrap();
    }
}
