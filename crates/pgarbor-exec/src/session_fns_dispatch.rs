//! Domain-grouped dispatch helpers extracted from `session_fns::call_named`.
use std::time::Duration;

use pgarbor_catalog::acl::RoleGraph;
use pgarbor_catalog::errors::permission_denied_for;
use pgarbor_catalog::model::common::acl_mode;
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_core::locks::AdvisoryMode;
use pgarbor_types::Datum;

use super::{
    advisory_flags, advisory_key, bad_arg, bool_or, float_arg, int_arg, oid_arg,
    secs_to_duration, sequence_params, signal_backend, sleep_for, text_arg, text_or_empty,
    void_result, with_sequence_writes, DAYS_PER_MONTH, FIRST_NORMAL_XID, NAMEDATALEN,
    NOTIFY_PAYLOAD_MAX_LENGTH, USECS_PER_DAY,
};
use crate::perm;
use crate::runtime::Executor;

pub(super) fn call_sequence(ex: &mut Executor, name: &str, args: &[Datum]) -> Result<Datum> {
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
        other => Err(PgError::internal(format!("function {other} is not executor-owned"))),
    }
}

pub(super) fn call_guc(ex: &mut Executor, name: &str, args: &[Datum]) -> Result<Datum> {
    match name {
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
        other => Err(PgError::internal(format!("function {other} is not executor-owned"))),
    }
}

pub(super) fn call_advisory(ex: &mut Executor, name: &str, args: &[Datum]) -> Result<Datum> {
    match name {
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
        other => Err(PgError::internal(format!("function {other} is not executor-owned"))),
    }
}

pub(super) fn call_sleep(ex: &mut Executor, name: &str, args: &[Datum]) -> Result<Datum> {
    match name {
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
        other => Err(PgError::internal(format!("function {other} is not executor-owned"))),
    }
}

pub(super) fn call_txid(ex: &mut Executor, name: &str, args: &[Datum]) -> Result<Datum> {
    match name {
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
        other => Err(PgError::internal(format!("function {other} is not executor-owned"))),
    }
}

pub(super) fn call_admin(ex: &mut Executor, name: &str, args: &[Datum]) -> Result<Datum> {
    match name {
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
