//! CREATE, ALTER and DROP TABLESPACE, `ALTER ... ALL IN TABLESPACE`, moving databases and the functions over
//! tablespaces (amendment pgarbor-catalog-tablespaces). The rules are in `pgarbor_catalog::ddl::tablespace`;
//! what they need from other databases is read here.
use pgarbor_catalog::data::CatalogData;
use pgarbor_catalog::ddl::tablespace::{holds_relations_in, NewTablespace, TablespaceSettings};
use pgarbor_catalog::persist;
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_sql::ir::{BoundCreateTablespace, MoveAllInTablespace};
use pgarbor_types::Datum;

use crate::context::{ExecContext, GucAccess};
use crate::ddl_driver::{run_ddl, run_shared_ddl};
use crate::result::ExecResult;

/// Where new relations go that name no tablespace. `turn` picks the member of `temp_tablespaces`.
pub(crate) fn settings(guc: &dyn GucAccess, turn: u64) -> TablespaceSettings {
    let list = guc.get("temp_tablespaces").unwrap_or_default();
    TablespaceSettings {
        default: guc.get("default_tablespace").unwrap_or_default(),
        temporary: pgarbor_catalog::search_path::split_identifier_string(&list).unwrap_or_default(),
        next_temporary: turn,
    }
}

/// The committed catalog of the database `oid`; `None` for a compiled-in template, which holds no relations.
pub(crate) fn committed_catalog(cx: &ExecContext, oid: Oid) -> Result<Option<CatalogData>> {
    cx.txn.committed_database(oid)?.map(|rows| persist::load_data(&*rows)).transpose()
}

/// The committed catalogs of the databases other than the current one.
fn other_catalogs(cx: &ExecContext) -> Result<Vec<(Oid, CatalogData)>> {
    let current = cx.se.env.database();
    let mut oids: Vec<Oid> = cx.se.env.snapshot().indexes().databases.keys().copied().collect();
    // `template1` has a tree once someone connected to it, but no row of its own.
    oids.push(crate::ddl_objects::TEMPLATE1_DATABASE);
    oids.sort_unstable();
    let mut out = Vec::new();
    for oid in oids.into_iter().filter(|oid| *oid != current) {
        if let Some(data) = committed_catalog(cx, oid)? {
            out.push((oid, data));
        }
    }
    Ok(out)
}

pub fn exec_create_tablespace(cx: &mut ExecContext, new: &BoundCreateTablespace) -> Result<ExecResult> {
    cx.txn.check_writable("CREATE TABLESPACE")?;
    let new = NewTablespace {
        name: &new.name,
        owner: new.owner.as_deref(),
        location: &new.location,
        in_place: cx.se.guc.get_bool("allow_in_place_tablespaces"),
        options: &new.options,
    };
    run_shared_ddl(cx, |ddl| ddl.create_tablespace(&new))?;
    Ok(ExecResult::command("CREATE TABLESPACE"))
}

pub fn exec_drop_tablespace(cx: &mut ExecContext, name: &str, if_exists: bool) -> Result<ExecResult> {
    cx.txn.check_writable("DROP TABLESPACE")?;
    let done = Ok(ExecResult::command("DROP TABLESPACE"));
    if if_exists && cx.se.env.snapshot().tablespace_by_name(name).is_none() {
        let e = format!("tablespace \"{name}\" does not exist, skipping");
        cx.notice(PgError::new(SqlState::SUCCESSFUL_COMPLETION, e).with_severity(Severity::Notice));
        return done;
    }
    // The name means what it meant before the wait: a rename by a transaction that commits meanwhile changes nothing.
    // A statement that had to wait starts again (`catalog_retry`), and keeps what it found before.
    let before = cx.txn.take_named_before_restart().filter(|(named, _)| named == name).map(|(_, oid)| oid);
    let found = before.or_else(|| cx.se.env.snapshot().tablespace_by_name(name).map(|space| space.oid));
    // Under the shared lock no session can put anything into a tablespace, so what is committed now decides.
    if let Err(e) = cx.txn.lock_ddl().and_then(|()| cx.txn.lock_shared_ddl()) {
        if crate::error::is_catalog_retry(&e) {
            cx.txn.set_named_before_restart(found.map(|oid| (name.to_string(), oid)));
        }
        return Err(e);
    }
    let others = other_catalogs(cx)?;
    run_ddl(cx, |ddl| match found {
        Some(space) => ddl.drop_tablespace_of(space, name, &others),
        None => ddl.drop_tablespace(name, &others),
    })?;
    done
}

/// ALTER DATABASE SET TABLESPACE.
pub(crate) fn move_database(cx: &mut ExecContext, name: &str, tablespace: &str) -> Result<()> {
    let (target, _) = run_shared_ddl(cx, |ddl| ddl.check_move_database(name, tablespace))?;
    let Some((database, tablespace)) = target else { return Ok(()) };
    cx.txn.require_unused_database(database, name)?;
    let data = committed_catalog(cx, database)?;
    run_ddl(cx, |ddl| ddl.move_database(database, tablespace, data.as_ref()))?;
    Ok(())
}

/// `ALTER {TABLE | INDEX | MATERIALIZED VIEW} ALL IN TABLESPACE`.
pub(crate) fn move_all(cx: &mut ExecContext, m: &MoveAllInTablespace) -> Result<()> {
    let (found, _) = run_ddl(cx, |ddl| ddl.relations_to_move(m.kind, &m.from, &m.owners, &m.to))?;
    let Some((relations, target)) = found else { return Ok(()) };
    for &relation in &relations {
        let policy = if m.nowait { WaitPolicy::NoWait } else { WaitPolicy::Block };
        if !cx.txn.lock_relation(relation, LockMode::AccessExclusive, policy)? {
            let snap = cx.se.env.snapshot();
            let (schema, name) = snap.class_identity(relation).map_or((0, ""), |(schema, name, _)| (schema, name));
            let schema = snap.namespace(schema).map_or("", |n| n.name.as_str());
            let e = format!("aborting because lock on relation \"{schema}.{name}\" is not available");
            return Err(PgError::new(SqlState::LOCK_NOT_AVAILABLE, e));
        }
    }
    run_ddl(cx, |ddl| relations.iter().try_for_each(|relation| ddl.set_relation_tablespace(*relation, target)))?;
    Ok(())
}

/// `pg_tablespace_databases(oid)`: the databases with a relation in the tablespace.
pub(crate) fn databases_in(cx: &mut ExecContext, space: Oid) -> Result<Vec<Datum>> {
    use pgarbor_catalog::builtin::GLOBAL_TABLESPACE;
    let snap = cx.se.env.snapshot().clone();
    if space == GLOBAL_TABLESPACE || snap.tablespace(space).is_none() {
        let e = if space == GLOBAL_TABLESPACE {
            "global tablespace never has databases".to_string()
        } else {
            format!("{space} is not a tablespace OID")
        };
        cx.notice(PgError::new(SqlState(*b"01000"), e).with_severity(Severity::Warning));
        return Ok(Vec::new());
    }
    let mut found = Vec::new();
    let mut databases: Vec<_> = snap.indexes().databases.values().map(|d| (d.oid, d.tablespace)).collect();
    databases.sort_unstable();
    for (oid, home) in databases {
        // The system catalogs of a database are in its default tablespace.
        let uses = home == space
            || if oid == cx.se.env.database() {
                holds_relations_in(snap.data(), space)
            } else {
                committed_catalog(cx, oid)?.is_some_and(|data| holds_relations_in(&data, space))
            };
        if uses {
            found.push(Datum::Oid(oid));
        }
    }
    Ok(found)
}
