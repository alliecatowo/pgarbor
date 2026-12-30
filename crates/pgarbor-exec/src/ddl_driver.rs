//! The catalog write protocol for ONE DDL statement (catalog contract, "Transactions, concurrency and
//! invalidation"). Fully implemented, frozen (v1).
//!
//! [`run_ddl`] does, in order:
//! 1. `cx.txn.lock_ddl()` - the per-branch catalog write lock; on a concurrent catalog change it fails
//!    with `error::catalog_retry()` (the SESSION retries the whole statement after re-snapshotting under
//!    READ COMMITTED; step 2 of the protocol);
//! 2. `CatalogTxn::begin(&mut ExecCatalogStore, &cx.se.env)` (re-verifies the catalog version);
//! 3. runs the caller's closure with the `CatalogTxn` (the closure performs one or more catalog
//!    operations; it may call `ddl.env()`/`ddl.snapshot()` to see its own earlier changes);
//! 4. `finish_statement(stamp)` with `stamp = random u64 XOR txn id` (unique per call);
//! 5. `cx.set_catalog_snapshot(res.snapshot)` (so later steps and statements see the change);
//! 6. forwards `outcome.notices` to the client (`cx.notice`);
//! 7. refuses a dropped table that has pending trigger events (55006);
//!    and returns the closure's value plus the [`DdlOutcome`]. The caller then performs the data-level
//!    `outcome.follow_ups` with `ddl_followup::run_followups`.
//!    On any error nothing is cleaned up here: the surrounding transaction discards the statement's
//!    writes (implicit txn) or becomes failed (explicit txn).
use pgarbor_catalog::row_versions::RowVersion;
use pgarbor_catalog::{CatalogData, CatalogSnapshot, CatalogTxn, DdlOutcome, FollowUp, ObjectAddress};
use pgarbor_catalog::ddl::spec::{
    ColumnSpec, ConstraintSpecKind, CreateCompositeSpec, CreateEnumSpec, CreateTableSpec, SELF_REL,
};
use pgarbor_catalog::model::{ObjClass, ObjKind, RelKind};
use pgarbor_catalog::snapshot::UserTypeRef;
use std::ops::Bound;

use pgarbor_sql::ir::AlterTableCmd;
use pgarbor_common::{KvIter, KvRead, Oid, Result};

use crate::after::check_not_in_use;
use crate::context::ExecContext;
use crate::txn::{ExecCatalogStore, ExecTxn};

/// The latest committed catalog merged with this transaction's own writes, not the statement's
/// snapshot. Used after a [`crate::error::catalog_retry`] to see what the lock holder committed.
pub(crate) struct LatestCatalog<'a> {
    pub(crate) txn: &'a dyn ExecTxn,
}

impl KvRead for LatestCatalog<'_> {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let rows = self.txn.latest_scan_vec(Bound::Included(key), Bound::Included(key), 1)?;
        Ok(rows.into_iter().next().map(|(_, value)| value))
    }
    fn scan<'a>(&'a self, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<KvIter<'a>> {
        let rows = self.txn.latest_scan_vec(lower, upper, usize::MAX)?;
        Ok(Box::new(rows.into_iter().map(Ok)))
    }
}

use pgarbor_catalog::ddl::role::MD5_PASSWORD_WARNING;

/// Unique-per-call stamp for `finish_statement` (module docs, step 4).
pub fn next_stamp(txn_id: u64) -> u64 {
    let r = pgarbor_core::session::random_bytes(8)
        .map(|b| {
            let mut a = [0u8; 8];
            a.copy_from_slice(&b[..8]);
            u64::from_le_bytes(a)
        })
        .unwrap_or(0x9E37_79B9_7F4A_7C15);
    r ^ txn_id
}

/// [`run_ddl`] for a statement that may write rows of this database before shared ones: it takes both
/// catalog locks before it writes anything, so a concurrent change can still restart it.
pub fn run_shared_ddl<T>(
    cx: &mut ExecContext,
    f: impl FnOnce(&mut CatalogTxn) -> Result<T>,
) -> Result<(T, DdlOutcome)> {
    cx.txn.lock_ddl()?;
    cx.txn.lock_shared_ddl()?;
    run_ddl(cx, f)
}

/// Run `f` as parallel DDL if `parallel`: its catalog writes share the catalog lock with other
/// transactions (contracts/amendments/catalog-parallel-ddl.md). The caller must have made sure that
/// no such transaction can change what `f` changes or drop what it comes to depend on.
pub(crate) fn with_parallel_ddl<T>(
    cx: &mut ExecContext,
    parallel: bool,
    f: impl FnOnce(&mut ExecContext) -> Result<T>,
) -> Result<T> {
    let before = cx.txn.set_parallel_ddl(parallel);
    let result = f(cx);
    cx.txn.set_parallel_ddl(before);
    result
}

/// Whether this transaction created the relation, so no other one can see it.
pub(crate) fn own_relation(cx: &ExecContext, relation: Oid) -> Result<bool> {
    let key = pgarbor_catalog::persist::keys::object_key(ObjKind::Relation, relation);
    Ok(cx.txn.committed_get(&key)?.is_none() && cx.txn.get(&key)?.is_some())
}

/// Whether the relation was created by this transaction or lives in this session's temp schema.
fn own_or_own_temp_relation(cx: &ExecContext, relation: Oid) -> Result<bool> {
    if own_relation(cx, relation)? {
        return Ok(true);
    }
    Ok(cx.se.env.existing_temp_namespace().is_some_and(|temp| {
        cx.se.env.snapshot().relation(relation).is_some_and(|r| r.namespace == temp)
    }))
}

/// Which statements run as parallel DDL. An event trigger runs user commands within the statement,
/// which would run as parallel DDL too.
pub(crate) fn parallel_allowed(cx: &ExecContext) -> bool {
    cx.se.env.snapshot().event_triggers().next().is_none()
}

fn uses_relation(a: &ObjectAddress) -> bool {
    a.class == ObjClass::Relation && a.oid >= pgarbor_common::FIRST_NORMAL_OID
}

fn is_row_type(cx: &ExecContext, oid: Oid) -> bool {
    let data = cx.se.env.snapshot().data();
    // Row types of relations and their array types are not among the stored types.
    oid >= pgarbor_common::FIRST_NORMAL_OID
        && !data.types.contains_key(&oid)
        && !data.types.values().any(|t| t.array_type == oid)
}

/// Whether `oid` is a row type (or its array type) owned by a relation that another transaction
/// could drop concurrently (neither created by this transaction nor in this session's temp schema).
fn is_external_row_type(cx: &ExecContext, oid: Oid) -> Result<bool> {
    if !is_row_type(cx, oid) {
        return Ok(false);
    }
    let owner = cx
        .se
        .env
        .snapshot()
        .data()
        .relations
        .values()
        .find(|r| r.rowtype == oid || r.array_type == oid)
        .map(|r| r.oid);
    match owner {
        Some(rel) => Ok(!own_or_own_temp_relation(cx, rel)?),
        None => Ok(true),
    }
}

fn free_expr(expr: &pgarbor_catalog::model::StoredExpr) -> bool {
    !expr.depends_on.iter().any(uses_relation)
}

/// A column that does not make its table depend on a relation or an external relation's row type,
/// which a parallel `DROP TABLE` could remove.
fn free_column(cx: &ExecContext, c: &ColumnSpec) -> Result<bool> {
    let exprs = c.default.iter().chain(c.generated.iter().map(|g| &g.expr));
    if !exprs.flat_map(|e| &e.depends_on).all(|a| !uses_relation(a)) {
        return Ok(false);
    }
    Ok(!is_external_row_type(cx, c.type_id.oid)?)
}

fn free_constraint(c: &ConstraintSpecKind) -> bool {
    match c {
        ConstraintSpecKind::ForeignKey { .. } => false,
        ConstraintSpecKind::Check { expr, .. } => free_expr(expr),
        ConstraintSpecKind::Exclusion { keys, predicate, .. } => {
            keys.iter().filter_map(|k| k.expr.as_ref()).all(free_expr)
                && predicate.as_ref().is_none_or(free_expr)
        }
        _ => true,
    }
}

fn free_like_object(obj: &pgarbor_catalog::ddl::spec::LikeObject) -> bool {
    use pgarbor_catalog::ddl::spec::LikeObjectSource;
    match &obj.source {
        LikeObjectSource::Index(ix) => {
            ix.keys.iter().filter_map(|k| k.expr.as_ref()).all(free_expr)
                && ix.predicate.as_ref().is_none_or(free_expr)
        }
        LikeObjectSource::Constraint(c) => free_constraint(&c.kind),
        LikeObjectSource::Statistics { exprs, .. } => exprs.iter().all(free_expr),
    }
}

fn free_parent(cx: &ExecContext, parent: Oid) -> Result<bool> {
    let cols: Vec<(Oid, bool)> = {
        let snap = cx.se.env.snapshot();
        let Some(rel) = snap.relation(parent) else { return Ok(false) };
        let checks_ok = snap.constraints_of(parent).iter().all(|c| {
            c.kind != pgarbor_catalog::model::ConstraintKind::Check
                || c.no_inherit
                || c.check.as_ref().is_none_or(free_expr)
        });
        if !checks_ok {
            return Ok(false);
        }
        rel.columns
            .iter()
            .filter(|c| !c.dropped)
            .map(|c| (c.type_id.oid, c.default.iter().all(|d| free_expr(&d.expr))))
            .collect()
    };
    for (type_oid, default_ok) in cols {
        if !default_ok || is_external_row_type(cx, type_oid)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// A plain `CREATE TABLE` writes only objects it creates (or FKs/INHERITS tied solely to
/// this transaction's own or this session's temporary relations).
pub(crate) fn parallel_create_table(cx: &ExecContext, spec: &CreateTableSpec) -> Result<bool> {
    if !parallel_allowed(cx)
        || spec.kind != RelKind::Table
        || spec.extra.partition_of.is_some()
        || spec.extra.of_type.is_some()
        || clashes_with_array_type(cx, spec.namespace, &spec.name)
        || !spec.extra.like_objects.iter().all(free_like_object)
    {
        return Ok(false);
    }
    for c in &spec.columns {
        if !free_column(cx, c)? {
            return Ok(false);
        }
    }
    for &parent in &spec.inherits {
        if !own_or_own_temp_relation(cx, parent)? {
            return Ok(false);
        }
        if !own_relation(cx, parent)? && !free_parent(cx, parent)? {
            return Ok(false);
        }
    }
    for c in &spec.constraints {
        match &c.kind {
            ConstraintSpecKind::ForeignKey { ref_table, .. } => {
                if *ref_table != SELF_REL && !own_or_own_temp_relation(cx, *ref_table)? {
                    return Ok(false);
                }
            }
            other => {
                if !free_constraint(other) {
                    return Ok(false);
                }
            }
        }
    }
    Ok(true)
}

/// Whether `name` clashes with an existing auto-generated array type, which `moveArrayTypeName`
/// would have to rename on another catalog object.
fn clashes_with_array_type(cx: &ExecContext, namespace: Oid, name: &str) -> bool {
    let snapshot = cx.se.env.snapshot();
    snapshot
        .user_type_in_namespace(namespace, name)
        .and_then(|oid| snapshot.user_type(oid))
        .is_some_and(|t| matches!(t, UserTypeRef::TypeArray(_) | UserTypeRef::RowTypeArray(_)))
}

/// A plain `CREATE TYPE ... AS ENUM` (no user I/O functions, no event triggers, no array rename).
pub(crate) fn parallel_create_enum(cx: &ExecContext, spec: &CreateEnumSpec) -> bool {
    parallel_allowed(cx) && !clashes_with_array_type(cx, spec.namespace, &spec.name)
}

/// A plain `CREATE TYPE ... AS (...)` whose attributes satisfy `free_column` (no user I/O
/// functions, no event triggers, no array rename).
pub(crate) fn parallel_create_composite(cx: &ExecContext, spec: &CreateCompositeSpec) -> Result<bool> {
    if !parallel_allowed(cx) || clashes_with_array_type(cx, spec.namespace, &spec.name) {
        return Ok(false);
    }
    for c in &spec.attributes {
        if !free_column(cx, c)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `ALTER TABLE` of a table this transaction created, for the sub-commands that write nothing but
/// that table and others it created.
pub(crate) fn parallel_alter_table(cx: &ExecContext, table: Oid, commands: &[AlterTableCmd]) -> Result<bool> {
    if !own_relation(cx, table)? || !stands_alone(cx, table)? {
        return Ok(false);
    }
    for command in commands {
        let free = match command {
            AlterTableCmd::AddColumn { spec, .. } => free_column(cx, spec)?,
            AlterTableCmd::SetDefault { expr, .. } => !expr.iter().flat_map(|e| &e.depends_on).any(uses_relation),
            AlterTableCmd::AddConstraint(c) => match &c.kind {
                ConstraintSpecKind::ForeignKey { ref_table, .. } => own_relation(cx, *ref_table)?,
                kind => free_constraint(kind),
            },
            AlterTableCmd::DropColumn { cascade, .. } | AlterTableCmd::DropConstraint { cascade, .. } => !cascade,
            AlterTableCmd::SetNotNull { .. } | AlterTableCmd::DropNotNull { .. } => true,
            _ => false,
        };
        if !free {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `CREATE INDEX` writes the index and flags of its table, which its `SHARE` lock keeps from every
/// statement that would change anything else there.
pub(crate) fn parallel_create_index(cx: &ExecContext, table: Oid) -> bool {
    let snapshot = cx.se.env.snapshot();
    parallel_allowed(cx)
        && snapshot.relation(table).is_some_and(|r| matches!(r.kind, RelKind::Table | RelKind::MatView))
}

/// A table whose locks cover every row that altering, emptying or dropping it writes, and which runs
/// no user code then: either it has no ties to other relations, or it and they are all this
/// transaction's own.
pub(crate) fn stands_alone(cx: &ExecContext, table: Oid) -> Result<bool> {
    let snapshot = cx.se.env.snapshot();
    let Some(relation) = snapshot.relation(table) else { return Ok(false) };
    if !parallel_allowed(cx)
        || (relation.persistence != pgarbor_catalog::model::Persistence::Temp && !snapshot.publications().is_empty())
        || relation.kind != RelKind::Table
        || snapshot.data().triggers.values().any(|t| t.relation == table)
    {
        return Ok(false);
    }
    let mut tied: Vec<Oid> = snapshot.inheritance_tree(table);
    tied.extend(relation.inherits.iter().copied().chain(relation.partition_of.as_ref().map(|(p, _)| *p)));
    tied.extend(snapshot.foreign_keys_referencing(table).iter().map(|c| c.table));
    tied.extend(snapshot.constraints_of(table).iter().filter_map(|c| c.fk.as_ref().map(|f| f.ref_table)));
    if tied.iter().all(|&other| other == table) {
        return Ok(true);
    }
    for other in tied.into_iter().chain([table]) {
        if !own_relation(cx, other)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Before a parallel `CREATE` writes anything: wait for a transaction that is creating the same name.
/// If one committed, the statement starts again and finds it (`ddl_objects::name_lost_wait`).
pub(crate) fn lock_new_name(cx: &mut ExecContext, namespace: Oid, name: &str) -> Result<()> {
    cx.txn.lock_object_name(namespace, name)?;
    if cx.txn.catalog_moved_on()? {
        return Err(crate::error::catalog_retry());
    }
    Ok(())
}

/// Before a parallel `CREATE TYPE` (enum or composite) writes anything: lock the type name (which
/// also covers the relation name for composites) and its canonical array type name `_<name>` in
/// sorted order.
pub(crate) fn lock_new_type_names(cx: &mut ExecContext, namespace: Oid, name: &str) -> Result<()> {
    let array = pgarbor_catalog::naming::array_type_name(name);
    let mut names = [name, array.as_str()];
    names.sort_unstable();
    cx.txn.lock_object_name(namespace, names[0])?;
    if names[1] != names[0] {
        cx.txn.lock_object_name(namespace, names[1])?;
    }
    if cx.txn.catalog_moved_on()? {
        return Err(crate::error::catalog_retry());
    }
    Ok(())
}

/// Run a `CREATE TYPE` statement under parallel DDL when `parallel`, locking its type/relation
/// name and canonical array name before any catalog write.
pub(crate) fn with_parallel_create_type<T>(
    cx: &mut ExecContext,
    parallel: bool,
    namespace: Oid,
    name: &str,
    f: impl FnOnce(&mut ExecContext) -> Result<T>,
) -> Result<T> {
    with_parallel_ddl(cx, parallel, |cx| {
        if parallel {
            lock_new_type_names(cx, namespace, name)?;
        }
        f(cx)
    })
}

fn type_name_taken(latest: &CatalogData, oid: Oid, namespace: Oid, name: &str) -> bool {
    let matches_arr = |arr: &Option<String>, base: &str| {
        arr.as_deref().map_or_else(|| pgarbor_catalog::naming::array_type_name(base) == name, |a| a == name)
    };
    latest.types.values().any(|t| {
        t.oid != oid && t.namespace == namespace && (t.name == name || matches_arr(&t.array_type_name, &t.name))
    }) || latest.relations.values().any(|r| {
        r.oid != oid
            && r.namespace == namespace
            && (r.name == name || (r.array_type != 0 && matches_arr(&r.array_type_name, &r.name)))
    })
}

/// The names a parallel statement chose by itself (indexes, sequences, array types) saw no other
/// transaction's uncommitted objects. Lock them, and fail as the unique index of the catalog would if
/// one of them was committed meanwhile.
fn check_new_names(cx: &mut ExecContext, snapshot: &CatalogSnapshot, created: &[ObjectAddress]) -> Result<()> {
    let data = snapshot.data();
    let mut class_names: Vec<(Oid, Oid, &str)> = Vec::new();
    let mut type_names: Vec<(Oid, Oid, &str)> = Vec::new();
    for a in created {
        if let Some(r) = data.relations.get(&a.oid) {
            class_names.push((a.oid, r.namespace, r.name.as_str()));
            if r.kind == RelKind::CompositeType {
                type_names.push((a.oid, r.namespace, r.name.as_str()));
                if let Some(arr) = r.array_type_name.as_deref() {
                    type_names.push((a.oid, r.namespace, arr));
                }
            }
        } else if let Some(i) = data.indexes.get(&a.oid) {
            class_names.push((a.oid, i.namespace, i.name.as_str()));
        } else if let Some(s) = data.sequences.get(&a.oid) {
            class_names.push((a.oid, s.namespace, s.name.as_str()));
        } else if let Some(t) = data.types.get(&a.oid) {
            type_names.push((a.oid, t.namespace, t.name.as_str()));
            if let Some(arr) = t.array_type_name.as_deref() {
                type_names.push((a.oid, t.namespace, arr));
            }
        }
    }
    class_names.sort_unstable();
    class_names.dedup();
    type_names.sort_unstable();
    type_names.dedup();
    let mut lock_keys: Vec<(Oid, &str)> = class_names
        .iter()
        .chain(type_names.iter())
        .map(|&(_, namespace, name)| (namespace, name))
        .collect();
    lock_keys.sort_unstable();
    lock_keys.dedup();
    for &(namespace, name) in &lock_keys {
        cx.txn.lock_object_name(namespace, name)?;
    }
    if lock_keys.is_empty() || !cx.txn.catalog_moved_on()? {
        return Ok(());
    }
    let latest = pgarbor_catalog::persist::load_data(&LatestCatalog { txn: &*cx.txn })?;
    for (oid, namespace, name) in class_names {
        let taken = latest.relations.values().any(|r| r.oid != oid && r.namespace == namespace && r.name == name)
            || latest.indexes.values().any(|i| i.oid != oid && i.namespace == namespace && i.name == name)
            || latest.sequences.values().any(|s| s.oid != oid && s.namespace == namespace && s.name == name);
        if taken {
            return Err(pgarbor_catalog::errors::object_name_committed_while_waiting("pg_class", "rel", name, namespace));
        }
    }
    for (oid, namespace, name) in type_names {
        if type_name_taken(&latest, oid, namespace, name) {
            return Err(pgarbor_catalog::errors::object_name_committed_while_waiting("pg_type", "typ", name, namespace));
        }
    }
    Ok(())
}

/// Run one catalog statement (module docs).
pub fn run_ddl<T>(
    cx: &mut ExecContext,
    f: impl FnOnce(&mut CatalogTxn) -> Result<T>,
) -> Result<(T, DdlOutcome)> {
    cx.txn.lock_ddl()?;
    let parallel = cx.txn.parallel_ddl();
    let stamp = next_stamp(cx.txn.txn_id());
    let version = RowVersion { xmin: cx.txn.write_xid(), cid: cx.txn.next_command()? };
    let env = cx.se.env.clone();
    let recent_xmin = cx.txn.recent_xmin();
    let turn = cx.txn.txn_id().wrapping_add(u64::from(version.cid));
    let tablespaces = crate::tablespace::settings(cx.se.guc, turn);
    let system_table_mods = cx.se.guc.get("allow_system_table_mods").as_deref() == Some("on");
    let (value, res) = {
        let mut store = ExecCatalogStore::new(&mut *cx.txn);
        let mut ddl = CatalogTxn::begin(&mut store, &env)?.written_by(version).with_tablespace_settings(tablespaces).with_recent_xmin(recent_xmin);
        ddl = ddl.allowing_system_table_mods(system_table_mods);
        let value = match f(&mut ddl) {
            Ok(v) => v,
            Err(e) => {
                for n in ddl.take_notices() {
                    cx.se.notice(n);
                }
                return Err(e);
            }
        };
        let res = ddl.finish_statement(stamp)?;
        (value, res)
    };
    let stored_builtin = |a: &ObjectAddress| {
        a.class == ObjClass::OpFamily && a.oid < pgarbor_common::FIRST_NORMAL_OID && res.snapshot.user_opfamily(a.oid).is_some()
    };
    if res.outcome.written.iter().any(stored_builtin) {
        cx.txn.note_builtin_family_members();
    }
    if parallel {
        check_new_names(cx, &res.snapshot, &res.outcome.created)?;
    }
    if cx.stmt.security_restricted {
        crate::temp::check_restricted_types(&res.snapshot, &res.outcome.created)?;
    }
    cx.set_catalog_snapshot(res.snapshot.clone());
    if !res.outcome.dropped.is_empty() {
        crate::event_trigger::note_drop();
    }
    crate::event_trigger::record_ddl(&env, &res.outcome)?;
    // The catalog raises the MD5 deprecation warning without seeing settings.
    let md5_warnings = cx.se.guc.get("md5_password_warnings").as_deref() != Some("off");
    for n in &res.outcome.notices {
        if !md5_warnings && n.message == MD5_PASSWORD_WARNING {
            continue;
        }
        cx.notice(n.clone());
    }
    for f in &res.outcome.follow_ups {
        // A sequence is dropped as a relation too (PG `heap_drop_with_catalog`).
        if let FollowUp::DropRelationData { relation } | FollowUp::DropSequenceState { sequence: relation } = f {
            check_not_in_use(cx, env.snapshot(), *relation, "DROP TABLE")?;
        }
    }
    Ok((value, res.outcome))
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use pgarbor_catalog::ddl::spec::CreateTableSpec;
    use pgarbor_catalog::model::Persistence;
    use pgarbor_catalog::testing;
    use pgarbor_types::context::IoConfig;

    use super::*;
    use crate::context::{NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;

    #[test]
    fn parallel_create_table_allows_on_commit_drop_when_temp_drop_is_parallel() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let (guc, services, rng) = (NoGuc, NoServices, Cell::new(1u128));
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut txn = MemTxn::new();
        let cx = ExecContext::new(&mut txn, se);

        let plain = CreateTableSpec {
            namespace: pgarbor_catalog::builtin::PUBLIC_NAMESPACE,
            name: "t_plain".to_string(),
            owner: cx.se.env.current_user(),
            kind: RelKind::Table,
            persistence: Persistence::Temp,
            columns: Vec::new(),
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        assert!(parallel_create_table(&cx, &plain)?);
        let mut drop_on_commit = plain.clone();
        drop_on_commit.extra.on_commit = pgarbor_catalog::ddl::spec::OnCommitAction::Drop;
        assert!(parallel_create_table(&cx, &drop_on_commit)?);

        let fk = |ref_table: Oid| {
            pgarbor_catalog::ddl::spec::ConstraintSpec::new(ConstraintSpecKind::ForeignKey {
                columns: vec!["a".to_string()],
                ref_table,
                ref_columns: vec!["a".to_string()],
                on_update: pgarbor_catalog::model::FkAction::NoAction,
                on_delete: pgarbor_catalog::model::FkAction::NoAction,
                match_type: pgarbor_catalog::model::FkMatch::Simple,
                delete_set_columns: Vec::new(),
            })
        };
        let mut self_fk = plain.clone();
        self_fk.constraints.push(fk(SELF_REL));
        assert!(parallel_create_table(&cx, &self_fk)?);

        let mut ext_fk = plain.clone();
        ext_fk.constraints.push(fk(pgarbor_common::FIRST_NORMAL_OID + 99));
        assert!(!parallel_create_table(&cx, &ext_fk)?);

        let mut ext_inherit = plain.clone();
        ext_inherit.inherits.push(pgarbor_common::FIRST_NORMAL_OID + 99);
        assert!(!parallel_create_table(&cx, &ext_inherit)?);

        let mut typed = plain.clone();
        typed.extra.of_type = Some(pgarbor_common::FIRST_NORMAL_OID + 42);
        assert!(!parallel_create_table(&cx, &typed)?);
        Ok(())
    }

    fn temp_engine(label: &str) -> (std::path::PathBuf, std::sync::Arc<pgarbor_core::Engine>) {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("pgarbor-ddl-driver-{label}-{}-{id}.pga", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let engine = pgarbor_core::Engine::create(&path, &pgarbor_core::EngineOptions::default()).unwrap();
        (path, engine)
    }

    fn composite_spec(namespace: Oid, owner: Oid, name: &str, type_oid: Oid) -> CreateCompositeSpec {
        let col = ColumnSpec::new("x", pgarbor_types::TypeId::of(type_oid));
        CreateCompositeSpec { namespace, name: name.to_string(), owner, attributes: vec![col] }
    }

    fn table_with_col(namespace: Oid, owner: Oid, name: &str, type_oid: Oid) -> CreateTableSpec {
        let col = ColumnSpec::new("a", pgarbor_types::TypeId::of(type_oid));
        CreateTableSpec {
            namespace,
            name: name.to_string(),
            owner,
            kind: RelKind::Table,
            persistence: Persistence::Temp,
            columns: vec![col],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        }
    }

    #[test]
    fn parallel_create_table_allows_own_and_own_temp_row_types_only() -> Result<()> {
        let (path, engine) = temp_engine("rowtypes");
        let res = (|| -> Result<()> {
            let sess = engine.attach_session(&pgarbor_core::SessionRequest::embedded("main"))?;
            let (guc, services, rng) = (NoGuc, NoServices, Cell::new(1u128));
            let bootstrap_env = {
                let mut txn = engine.begin(&sess, &pgarbor_core::TxnOptions::default())?;
                txn.begin_statement()?;
                let mut kv = txn.kv("BOOTSTRAP");
                pgarbor_catalog::persist::bootstrap(&mut kv)?;
                let snap = pgarbor_catalog::CatalogCache::with_capacity(4).snapshot(&kv)?;
                txn.commit()?;
                pgarbor_catalog::CatalogEnv::new(
                    snap,
                    &pgarbor_catalog::SearchPath::default(),
                    pgarbor_catalog::builtin::BOOTSTRAP_SUPERUSER,
                )?
            };
            let owner = bootstrap_env.current_user();
            let numeric_oid = pgarbor_types::TypeId::of(1700).oid;
            let public_ns = pgarbor_catalog::builtin::PUBLIC_NAMESPACE;

            // (a) Same-txn CREATE TYPE t_rec AS (x numeric) + CREATE TEMP TABLE pdt(id int, a t_rec)
            let mut txn = engine.begin(&sess, &pgarbor_core::TxnOptions::default())?;
            txn.begin_statement()?;
            let mut kv = txn.kv("DDL");
            let mut cx = ExecContext::new(&mut kv, SessionEnv::new(bootstrap_env.clone(), IoConfig::default(), &guc, &services, &rng, 0, 0));
            let t_rec_spec = composite_spec(public_ns, owner, "t_rec", numeric_oid);
            assert!(parallel_create_composite(&cx, &t_rec_spec)?);
            let (t_rec_rel, _) = with_parallel_ddl(&mut cx, true, |cx| run_ddl(cx, |d| d.create_composite(&t_rec_spec)))?;
            let t_rec_type = cx.se.env.snapshot().relation(t_rec_rel).unwrap().rowtype;
            let t_rec_arr = cx.se.env.snapshot().relation(t_rec_rel).unwrap().array_type;
            assert!(!is_external_row_type(&cx, t_rec_type)?);
            assert!(!is_external_row_type(&cx, t_rec_arr)?);
            assert!(parallel_create_table(&cx, &table_with_col(public_ns, owner, "pdt", t_rec_type))?);
            assert!(parallel_create_composite(&cx, &composite_spec(public_ns, owner, "t_wrap", t_rec_type))?);
            let committed_env = cx.se.env.clone();
            txn.commit()?;

            // (b) Committed external composite row type -> NOT parallel
            let mut txn2 = engine.begin(&sess, &pgarbor_core::TxnOptions::default())?;
            txn2.begin_statement()?;
            let mut kv2 = txn2.kv("DDL");
            let cx2 = ExecContext::new(&mut kv2, SessionEnv::new(committed_env.clone(), IoConfig::default(), &guc, &services, &rng, 0, 0));
            assert!(is_external_row_type(&cx2, t_rec_type)?);
            assert!(is_external_row_type(&cx2, t_rec_arr)?);
            assert!(!parallel_create_table(&cx2, &table_with_col(public_ns, owner, "pdt2", t_rec_type))?);
            assert!(!parallel_create_composite(&cx2, &composite_spec(public_ns, owner, "t_wrap2", t_rec_type))?);
            txn2.rollback()?;

            // (c) Committed temp composite type in this session's pg_temp_* -> parallel
            let temp_ns = pgarbor_catalog::search_path::TEMP_NAMESPACE_BASE + 1;
            let temp_env = committed_env.with_temp_namespace(temp_ns, &pgarbor_catalog::SearchPath::default())?;
            let mut txn3 = engine.begin(&sess, &pgarbor_core::TxnOptions::default())?;
            txn3.begin_statement()?;
            let mut kv3 = txn3.kv("DDL");
            let mut cx3 = ExecContext::new(&mut kv3, SessionEnv::new(temp_env, IoConfig::default(), &guc, &services, &rng, 0, 0));
            let temp_spec = composite_spec(temp_ns, owner, "t_tmp", numeric_oid);
            let (tmp_rel, _) = run_ddl(&mut cx3, |d| d.create_composite(&temp_spec))?;
            let tmp_type = cx3.se.env.snapshot().relation(tmp_rel).unwrap().rowtype;
            let tmp_env = cx3.se.env.clone();
            txn3.commit()?;

            let mut txn4 = engine.begin(&sess, &pgarbor_core::TxnOptions::default())?;
            txn4.begin_statement()?;
            let mut kv4 = txn4.kv("DDL");
            let cx4 = ExecContext::new(&mut kv4, SessionEnv::new(tmp_env, IoConfig::default(), &guc, &services, &rng, 0, 0));
            assert!(!is_external_row_type(&cx4, tmp_type)?);
            assert!(parallel_create_table(&cx4, &table_with_col(temp_ns, owner, "pdt_tmp", tmp_type))?);
            txn4.rollback()?;
            Ok(())
        })();
        drop(engine);
        let _ = std::fs::remove_file(&path);
        res
    }
}
