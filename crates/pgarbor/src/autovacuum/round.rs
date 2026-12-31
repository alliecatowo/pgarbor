//! The thread of [`super::Autovacuum`]: sleep, look, work.
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};
use std::time::Duration;

use pgarbor_branches::BranchRef;
use pgarbor_catalog::model::{Persistence, RelKind};
use pgarbor_common::relstats::{RelStats, StatScope};
use pgarbor_common::time::Instant;
use pgarbor_common::{Oid, Result, SqlState};
use std::sync::atomic::Ordering;

use super::choose::{needs, Size, Thresholds, Work};
use super::log::Subject;
use super::Shared;
use crate::bootstrap;
use crate::database::{Database, DbInner};
use crate::guc::GucTable;
use crate::guc_def::find_def;
use crate::guc_value::{parse_int, parse_real};
use crate::session::Session;
use pgarbor_catalog::session::ActivityRow;
use pgarbor_core::session::FIRST_PID;
use crate::types::SessionOptions;

struct Settings {
    enabled: bool,
    naptime: Duration,
    thresholds: Thresholds,
    log_min_duration_ms: i64,
    max_workers: usize,
    work_mem_kb: i64,
}

/// The server's settings as they are now.
fn settings(db: &Database) -> Result<Settings> {
    let guc = GucTable::new(true);
    guc.reload_file_settings(&[], &db.inner.server.current().entries)?;
    for (name, value) in &db.inner.opts.settings {
        guc.apply_command_line(name, value)?;
    }
    let def = |name: &str| find_def(name).ok_or_else(|| pgarbor_common::PgError::internal("unknown autovacuum setting"));
    let int = |name: &str| parse_int(def(name)?, &guc.show(name)?);
    let real = |name: &str| parse_real(def(name)?, &guc.show(name)?);
    let number = |name: &str| int(name).map(|v| v as f64);
    let worker_slots = int("autovacuum_worker_slots")?.max(1) as usize;
    let max_workers = (int("autovacuum_max_workers")?.max(1) as usize).min(worker_slots);
    let work_mem_kb = int("autovacuum_work_mem")?;
    Ok(Settings {
        enabled: guc.show("autovacuum")? == "on" && guc.show("track_counts")? == "on",
        log_min_duration_ms: int("log_autovacuum_min_duration")?,
        max_workers,
        work_mem_kb,
        naptime: {
            let override_ms = db.inner.autovacuum_naptime_override_ms.load(Ordering::Relaxed);
            if override_ms > 0 {
                Duration::from_millis(override_ms)
            } else {
                Duration::from_secs(int("autovacuum_naptime")?.max(1) as u64)
            }
        },
        thresholds: Thresholds {
            vacuum_threshold: number("autovacuum_vacuum_threshold")?,
            vacuum_max_threshold: number("autovacuum_vacuum_max_threshold")?,
            vacuum_scale_factor: real("autovacuum_vacuum_scale_factor")?,
            insert_threshold: number("autovacuum_vacuum_insert_threshold")?,
            insert_scale_factor: real("autovacuum_vacuum_insert_scale_factor")?,
            analyze_threshold: number("autovacuum_analyze_threshold")?,
            analyze_scale_factor: real("autovacuum_analyze_scale_factor")?,
            freeze_max_age: int("autovacuum_freeze_max_age")?.max(0) as u64,
        },
    })
}

/// The launcher's row of `pg_stat_activity`, listed while it would start workers: it has no
/// session, database or role.
pub(crate) fn launcher_row(db: &Database) -> Result<Option<ActivityRow>> {
    if !db.inner.autovacuum_runs.load(Ordering::Relaxed) || !settings(db)?.enabled {
        return Ok(None);
    }
    Ok(Some(ActivityRow {
        pid: FIRST_PID - 1,
        backend_start: Some(db.inner.start_time_us),
        wait_event_type: Some("Activity".into()),
        wait_event: Some("AutovacuumMain".into()),
        backend_type: "autovacuum launcher".into(),
        ..ActivityRow::default()
    }))
}

/// Wait out `autovacuum_naptime`; false when the database closes.
fn nap(shared: &Shared, db: &Weak<DbInner>) -> bool {
    let mut start = Instant::now();
    loop {
        // The handle is not kept while asleep.
        let naptime = match db.upgrade() {
            Some(inner) => settings(&Database::background(inner)).map_or(Duration::from_secs(60), |s| s.naptime),
            None => return false,
        };
        let mut state = shared.state();
        state.reloaded = false;
        loop {
            if state.stop {
                return false;
            }
            if state.reloaded {
                start = Instant::now();
                break;
            }
            let Some(left) = naptime.checked_sub(start.elapsed()).filter(|d| !d.is_zero()) else { return true };
            state = shared.signal.wait_timeout(state, left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
}

pub(super) fn run(shared: &Arc<Shared>, db: &Weak<DbInner>) {
    while nap(shared, db) {
        let Some(inner) = db.upgrade() else { return };
        // What fails is left as it was, logged, and looked at again after the next nap.
        let db = Database::background(inner);
        if let Err(e) = pgarbor_common::stack::deep(|| round(shared, &db)) {
            let verbosity = db.log_error_verbosity();
            let logged = if verbosity == crate::stmt_log::LogErrorVerbosity::Verbose {
                e.with_context_line("autovacuum")
            } else {
                pgarbor_common::PgError::new(e.sqlstate, e.message.clone()).with_context_line("autovacuum")
            };
            db.server_log(&crate::stmt_log::format_server_error(&logged, verbosity));
        }
    }
}

fn round(shared: &Arc<Shared>, db: &Database) -> Result<()> {
    let settings = settings(db)?;
    let engine = &db.inner.engine;
    // Changed tables, and every database somebody is connected to for its tables' ages.
    let mut scopes: HashMap<StatScope, Vec<(Oid, RelStats)>> = engine.stats().changed_relations();
    let open: HashSet<StatScope> =
        engine.sessions().all().iter().filter(|s| !s.internal).map(|s| (s.branch, s.database_oid)).collect();
    for scope in open {
        scopes.entry(scope).or_default();
    }
    for ((branch, database), changed) in scopes {
        if shared.stopping() {
            break;
        }
        // A failure costs no other database its turn. A branch deleted or a database dropped
        // meanwhile is none.
        if let Err(e) = one_database(shared, db, &settings, &BranchRef::id(branch), database, changed) {
            let gone = e.sqlstate == SqlState::INVALID_CATALOG_NAME
                || db.list_branches(false).is_ok_and(|all| all.iter().all(|b| b.id != branch.to_string()));
            if !gone && !shared.stopping() {
                let verbosity = db.log_error_verbosity();
                let ctx = format!("autovacuum of database {database}");
                let logged = if verbosity == crate::stmt_log::LogErrorVerbosity::Verbose {
                    e.with_context_line(ctx)
                } else {
                    pgarbor_common::PgError::new(e.sqlstate, e.message.clone()).with_context_line(ctx)
                };
                db.server_log(&crate::stmt_log::format_server_error(&logged, verbosity));
            }
        }
    }
    Ok(())
}

struct Table {
    oid: Oid,
    schema: String,
    name: String,
    work: Work,
    log_min_duration_ms: i64,
}

fn one_database(
    shared: &Arc<Shared>,
    db: &Database,
    settings: &Settings,
    branch: &BranchRef,
    database: Oid,
    changed: Vec<(Oid, RelStats)>,
) -> Result<()> {
    let engine = &db.inner.engine;
    let (_, snapshot) = bootstrap::read_catalog_of(db, branch, database)?;
    let changed: HashMap<Oid, RelStats> = changed.into_iter().collect();
    let (next_xid, oldest) = (engine.peek_next_txn_id(), engine.oldest_xid());
    let mut tables: Vec<Table> = Vec::new();
    for rel in snapshot.user_relations() {
        if !matches!(rel.kind, RelKind::Table | RelKind::MatView) || rel.persistence == Persistence::Temp {
            continue;
        }
        let stored = snapshot.relation_stats(rel.oid);
        let size = Size {
            tuples: stored.map_or(-1.0, |s| f64::from(s.tuples)),
            pages: stored.map_or(0, |s| s.pages),
            all_frozen: stored.map_or(0, |s| s.all_frozen),
            xid_age: next_xid.saturating_sub(snapshot.relfrozenxid(rel, oldest)),
        };
        let counts = changed.get(&rel.oid).copied().unwrap_or_default();
        let work = needs(&settings.thresholds, settings.enabled, &rel.options, size, &counts);
        if work.vacuum || work.analyze {
            let schema = snapshot.namespace(rel.namespace).map(|n| n.name.clone()).unwrap_or_default();
            let log_min_duration_ms = rel
                .options
                .iter()
                .find_map(|o| o.strip_prefix("log_autovacuum_min_duration=")?.parse().ok())
                .unwrap_or(settings.log_min_duration_ms);
            tables.push(Table { oid: rel.oid, schema, name: rel.name.clone(), work, log_min_duration_ms });
        }
    }
    if tables.is_empty() {
        return Ok(());
    }
    tables.sort_unstable_by_key(|t| t.oid);
    let Some(database_name) = snapshot.database(database).map(|d| d.name.clone()) else { return Ok(()) };
    let options = worker_session_options(&database_name, settings.work_mem_kb);
    let mut session = bootstrap::connect_autovacuum(db, branch, options.clone())?;
    let branch_id = session.handle.shared().branch;
    for table in tables {
        if shared.stopping() || session.handle.shared().interrupts.is_terminating() {
            break;
        }
        let key = (branch_id, database, table.oid);
        if shared.state().apart.contains(&key) {
            continue;
        }
        // A table running out of ids is waited for by a worker of its own, so that whoever holds its
        // lock keeps no other table from being looked at.
        if table.work.wraparound {
            let mut state = shared.state();
            state.workers.retain(|w| !w.is_finished());
            // One worker stays free for everything else.
            if !state.stop && state.apart.len() + 1 < settings.max_workers {
                let (shared_too, inner) = (Arc::clone(shared), Arc::downgrade(&db.inner));
                let (branch, options, name) = (branch.clone(), options.clone(), database_name.clone());
                let spawned = std::thread::Builder::new().name("pgarbor-autovacuum-worker".into()).spawn(move || {
                    if let Some(inner) = inner.upgrade() {
                        let db = Database::background(inner);
                        let worked = pgarbor_common::stack::deep(|| {
                            let mut session = bootstrap::connect_autovacuum(&db, &branch, options)?;
                            work_on(&shared_too, &db, &mut session, &name, &table, true);
                            Ok::<_, pgarbor_common::PgError>(())
                        });
                        // A database dropped before the worker connected is no error.
                        if let Err(e) = worked
                            && e.sqlstate != SqlState::INVALID_CATALOG_NAME
                            && !shared_too.stopping()
                        {
                            let verbosity = db.log_error_verbosity();
                            let ctx = format!("autovacuum of database {database}");
                            let logged = if verbosity == crate::stmt_log::LogErrorVerbosity::Verbose {
                                e.with_context_line(ctx)
                            } else {
                                pgarbor_common::PgError::new(e.sqlstate, e.message.clone()).with_context_line(ctx)
                            };
                            db.server_log(&crate::stmt_log::format_server_error(&logged, verbosity));
                        }
                    }
                    shared_too.state().apart.remove(&key);
                });
                // Without a thread the table is left for the next nap.
                if let Ok(worker) = spawned {
                    state.apart.insert(key);
                    state.workers.push(worker);
                }
                continue;
            }
        }
        work_on(shared, db, &mut session, &database_name, &table, false);
    }
    Ok(())
}

fn worker_session_options(database_name: &str, work_mem_kb: i64) -> SessionOptions {
    let mut options = SessionOptions { database: database_name.to_string(), ..SessionOptions::default() };
    for (name, value) in [
        ("statement_timeout", "0"),
        ("transaction_timeout", "0"),
        ("default_transaction_isolation", "read committed"),
        ("default_transaction_read_only", "off"),
    ] {
        options.startup_gucs.push((name.to_string(), value.to_string()));
    }
    if work_mem_kb > 0 {
        options.startup_gucs.push(("maintenance_work_mem".to_string(), format!("{work_mem_kb}kB")));
    }
    options
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `may_wait`: the worker is the table's own, which waits for its lock.
fn work_on(shared: &Shared, db: &Database, session: &mut Session, database: &str, table: &Table, may_wait: bool) {
    let Work { vacuum, analyze, wraparound } = table.work;
    let (schema, name) = (&table.schema, &table.name);
    let verb = match (vacuum, analyze) {
        (true, true) => "VACUUM ANALYZE",
        (true, false) => "VACUUM",
        _ => "ANALYZE",
    };
    let suffix = if wraparound { " (to prevent wraparound)" } else { "" };
    // Whoever holds a conflicting lock keeps the table for now, unless it is running out of ids.
    let mut options = Vec::new();
    if !may_wait {
        options.push("SKIP_LOCKED");
    }
    if vacuum && analyze {
        options.push("ANALYZE");
    }
    let options = if options.is_empty() { String::new() } else { format!("({}) ", options.join(", ")) };
    let command = if vacuum { "VACUUM" } else { "ANALYZE" };
    let sql = format!("{command} {options}ONLY {}.{}", quoted(schema), quoted(name));

    let engine = &db.inner.engine;
    let worker = Arc::clone(session.handle.shared());
    let pid = session.pid();
    *worker.autovacuum_task.lock().unwrap_or_else(|e| e.into_inner()) =
        format!("autovacuum: {verb} {schema}.{name}{suffix}");
    engine.stats().set_autovacuum_backend(pid, true);
    engine.locks().set_yielding(&worker, !wraparound);
    {
        let mut state = shared.state();
        if state.stop {
            worker.interrupts.request_terminate();
        }
        state.running.push(Arc::clone(&worker));
    }
    // An error (a cancel, a table dropped meanwhile) ends this table only: its counts remain.
    // The worker waits only for the table: what needs the lock of the schema is left for a later run.
    let patience = if may_wait { "0" } else { "200ms" };
    let _ = session.simple_query(&format!("SET lock_timeout = '{patience}'"));
    let counts = || engine.stats().relation((worker.branch, worker.database_oid), table.oid).unwrap_or_default();
    let before = counts();
    let result = session.simple_query(&sql);
    shared.state().running.retain(|w| !Arc::ptr_eq(w, &worker));
    let full_name = format!("{database}.{schema}.{name}");
    let subject = Subject { table: &full_name, min_duration_ms: table.log_min_duration_ms, wraparound };
    match result {
        Ok(outputs) => subject.done(db, before, counts(), &outputs),
        // A close stops the worker without a word.
        Err(e) if !shared.stopping() => subject.failed(db, vacuum, &e),
        Err(_) => {}
    }
    engine.locks().set_yielding(&worker, false);
    engine.stats().set_autovacuum_backend(pid, false);
}

#[cfg(test)]
#[path = "round_tests.rs"]
mod tests;
