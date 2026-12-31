//! Parallel DDL eligibility predicates and object-name lock checks for [`super`].
use pgarbor_catalog::ddl::spec::{
    ColumnSpec, ConstraintSpecKind, CreateCompositeSpec, CreateEnumSpec, CreateTableSpec, SELF_REL,
};
use pgarbor_catalog::model::{ObjClass, ObjKind, RelKind};
use pgarbor_catalog::snapshot::UserTypeRef;
use pgarbor_catalog::{CatalogData, CatalogSnapshot, ObjectAddress};
use pgarbor_common::{Oid, Result};
use pgarbor_sql::ir::AlterTableCmd;

use super::{with_parallel_ddl, LatestCatalog};
use crate::context::ExecContext;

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
pub(super) fn is_external_row_type(cx: &ExecContext, oid: Oid) -> Result<bool> {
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
pub(super) fn check_new_names(cx: &mut ExecContext, snapshot: &CatalogSnapshot, created: &[ObjectAddress]) -> Result<()> {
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
