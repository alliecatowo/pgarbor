//! The thread of [`super::Autovacuum`]: sleep, look, work.
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};
use std::time::Duration;

use pgarbor_branches::BranchRef;
use pgarbor_catalog::model::{Persistence, RelKind};
use pgarbor_common::relstats::{RelStats, StatScope};
use pgarbor_common::time::Instant;
use pgarbor_common::{Oid, Result};

use super::choose::{needs, Size, Thresholds, Work};
use super::Shared;
use crate::bootstrap;
use crate::database::{Database, DbInner};
use crate::guc::GucTable;
use crate::guc_def::find_def;
use crate::guc_value::{parse_int, parse_real};
use crate::session::Session;
use crate::types::SessionOptions;

struct Settings {
    enabled: bool,
    naptime: Duration,
    thresholds: Thresholds,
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
    Ok(Settings {
        enabled: guc.show("autovacuum")? == "on" && guc.show("track_counts")? == "on",
        naptime: Duration::from_secs(int("autovacuum_naptime")?.max(1) as u64),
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

/// Wait out `autovacuum_naptime`; false when the database closes.
fn nap(shared: &Shared, db: &Weak<DbInner>) -> bool {
    let start = Instant::now();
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
                break;
            }
            let Some(left) = naptime.checked_sub(start.elapsed()).filter(|d| !d.is_zero()) else { return true };
            state = shared.signal.wait_timeout(state, left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
}

pub(super) fn run(shared: &Shared, db: &Weak<DbInner>) {
    while nap(shared, db) {
        let Some(inner) = db.upgrade() else { return };
        // What fails is left as it was and looked at again after the next nap.
        let _ = pgarbor_common::stack::deep(|| round(shared, &Database::background(inner)));
    }
}

fn round(shared: &Shared, db: &Database) -> Result<()> {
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
        // A deleted branch or a dropped database fails here or at the connection, and costs no others.
        let _ = one_database(shared, db, &settings, &BranchRef::id(branch), database, changed);
    }
    Ok(())
}

struct Table {
    schema: String,
    name: String,
    work: Work,
}

fn one_database(
    shared: &Shared,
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
    let mut tables: Vec<(Oid, Table)> = Vec::new();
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
            tables.push((rel.oid, Table { schema, name: rel.name.clone(), work }));
        }
    }
    if tables.is_empty() {
        return Ok(());
    }
    tables.sort_unstable_by_key(|(oid, _)| *oid);
    let Some(database_name) = snapshot.database(database).map(|d| d.name.clone()) else { return Ok(()) };
    let mut options = SessionOptions { database: database_name, ..SessionOptions::default() };
    for (name, value) in [
        ("statement_timeout", "0"),
        ("transaction_timeout", "0"),
        ("default_transaction_isolation", "read committed"),
        ("default_transaction_read_only", "off"),
    ] {
        options.startup_gucs.push((name.to_string(), value.to_string()));
    }
    let mut session = bootstrap::connect_autovacuum(db, branch, options)?;
    for (_, table) in tables {
        if shared.stopping() || session.handle.shared().interrupts.is_terminating() {
            break;
        }
        work_on(shared, db, &mut session, &table);
    }
    Ok(())
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn work_on(shared: &Shared, db: &Database, session: &mut Session, table: &Table) {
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
    if !wraparound {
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
        state.running = Some(Arc::clone(&worker));
    }
    // An error (a cancel, a table dropped meanwhile) ends this table only: its counts remain.
    // PostgreSQL's workers write a table's estimates in place; ours update catalog rows, which an open
    // transaction that changed the schema keeps. The worker does not queue behind it.
    let patience = if wraparound { "0" } else { "200ms" };
    let _ = session.simple_query(&format!("SET lock_timeout = '{patience}'"));
    let _ = session.simple_query(&sql);
    shared.state().running = None;
    engine.locks().set_yielding(&worker, false);
    engine.stats().set_autovacuum_backend(pid, false);
}
