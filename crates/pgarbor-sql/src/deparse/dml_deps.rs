//! Indirect DML assignment flattening, target-column helpers, and DML catalog dependency collection
//! extracted from `dml.rs`.

use pgarbor_types::Datum;
use super::not_a_query;
use super::super::*;
use crate::ir::{
    ArbiterSpec, Assignment, BoundCte, BoundStatement, ConflictAction, InsertSource, MergeActionKind,
    TargetTable,
};

/// One step of an UPDATE target's indirection (`.field` or `[subscripts]`).
pub(super) enum IndirectStep<'a> {
    Field(&'a str),
    Subscript(&'a [crate::ir::SubscriptItem], bool),
}

/// One assignment of an UPDATE target column: its indirection steps and the value assigned.
type Assigned<'a> = (Vec<IndirectStep<'a>>, &'a BoundExpr);

/// Strips the implicit casts and domain coercions that wrap an assignment chain or its column.
fn strip_coercions(mut e: &BoundExpr) -> &BoundExpr {
    while let ExprKind::CoerceToDomain(_) | ExprKind::Cast(_) = &e.kind {
        e = match &e.kind {
            ExprKind::CoerceToDomain(c) => &c.arg,
            ExprKind::Cast(c) => &c.arg,
            _ => break,
        };
    }
    e
}

/// The assignments that one UPDATE target column receives, in source order, as `(indirection, value)`
/// (PG prints each `col.path = value` on its own). Several assignments to one column nest: each one's
/// container is the column's value as the earlier ones left it, so the chain is flattened down to the
/// column. A nested link (`a[1].f = v`) carries the rest of its path in its value. `None` for any other
/// shape, including a coerced nested value that is not an assignment.
pub(super) fn indirect_target(value: &BoundExpr) -> Option<Vec<Assigned<'_>>> {
    let mut items = Vec::new();
    flatten_links(strip_coercions(value), &mut items)?;
    Some(items)
}

/// The targets of a multiple-column item in the order of the sub-SELECT's columns, and that sub-SELECT:
/// `values` are the new column values, each a field of it or an assignment of such fields.
type Multiassign<'a> = (&'a BoundExpr, Vec<(&'a str, Vec<IndirectStep<'a>>)>);

pub(super) fn multiassign<'a>(names: &'a [String], values: &'a [BoundExpr]) -> Option<Multiassign<'a>> {
    fn field(e: &BoundExpr) -> Option<(&BoundExpr, i16)> {
        let ExprKind::FieldSelect(sel) = &strip_coercions(e).kind else { return None };
        matches!(sel.arg.kind, ExprKind::SubLink(_)).then_some((&sel.arg, sel.field))
    }
    let mut found = Vec::new();
    let mut source = None;
    for (name, value) in names.iter().zip(values) {
        let items = match field(value) {
            Some(_) => vec![(Vec::new(), value)],
            None => indirect_target(value)?,
        };
        for (steps, leaf) in items {
            let (arg, number) = field(leaf)?;
            source = Some(arg);
            found.push((number, name.as_str(), steps));
        }
    }
    found.sort_by_key(|f| f.0);
    Some((source?, found.into_iter().map(|(_, name, steps)| (name, steps)).collect()))
}

fn flatten_links<'a>(link: &'a BoundExpr, items: &mut Vec<Assigned<'a>>) -> Option<()> {
    let (container, step, mut nested, mut next) = link_parts(link)?;
    // The container is the column itself, or the value left by an earlier assignment to it.
    let base = strip_coercions(container);
    if link_parts(base).is_some() {
        flatten_links(base, items)?;
    } else if !matches!(base.kind, ExprKind::Column(_) | ExprKind::Const(Datum::Null)) {
        return None;
    }
    let mut steps = vec![step];
    while nested {
        let inner = strip_coercions(next);
        let (_, s, n, value) = link_parts(inner)?;
        steps.push(s);
        nested = n;
        next = value;
    }
    items.push((steps, next));
    Some(())
}

/// The container, step, `nested` flag and value of a `FieldAssign` or `SubscriptAssign`.
fn link_parts(e: &BoundExpr) -> Option<(&BoundExpr, IndirectStep<'_>, bool, &BoundExpr)> {
    match &e.kind {
        ExprKind::FieldAssign(f) => Some((&f.container, IndirectStep::Field(&f.field_name), f.nested, &f.value)),
        ExprKind::SubscriptAssign(s) => {
            Some((&s.container, IndirectStep::Subscript(&s.subscripts, s.is_slice), s.nested, &s.value))
        }
        _ => None,
    }
}

/// The query of `INSERT ... query` as written: without the projection that the binder puts around it to
/// convert its columns (`binder::insert::coercing_projection`).
pub(super) fn uncoerced_source(q: &BoundQuery, source_coercion: bool) -> &BoundQuery {
    if source_coercion
        && let QueryBody::Select(sel) = &q.body
            && let [RangeEntry { kind: RangeKind::Subquery { query }, .. }] = sel.range_table.as_slice() {
                return query;
            }
    q
}

pub(super) fn target_column(env: &pgarbor_catalog::CatalogEnv, target: &TargetTable, attnum: i16) -> Result<String> {
    // As it is named now, which can be after a rename (see [`current_name`]).
    let now = env.snapshot().relation(target.oid).and_then(|r| r.columns.iter().find(|c| c.attnum == attnum));
    now.map(|c| &c.name)
        .or_else(|| target.columns.iter().find(|c| c.attnum == attnum).map(|c| &c.name))
        .cloned()
        .ok_or_else(|| PgError::internal("target column is missing"))
}

// ---------------------------------------------------------------------------------------------
// Dependencies
// ---------------------------------------------------------------------------------------------

pub(in super::super) fn collect_statement<'q>(
    stmt: &'q BoundStatement,
    stack: &mut Vec<&'q [RangeEntry]>,
    d: &mut DepCollector,
) -> Result<()> {
    let (range_table, ctes): (&'q [RangeEntry], &'q [BoundCte]) = match stmt {
        BoundStatement::Query(q) => return collect_query(q, stack, d),
        BoundStatement::Insert(i) => (&i.range_table, &i.ctes),
        BoundStatement::Update(u) => (&u.range_table, &u.ctes),
        BoundStatement::Delete(x) => (&x.range_table, &x.ctes),
        BoundStatement::Merge(m) => (&m.range_table, &m.ctes),
        BoundStatement::Notify { .. } => return Ok(()),
        other => return Err(not_a_query(other)),
    };
    stack.push(range_table);
    let result = collect_dml(stmt, range_table, ctes, stack, d);
    stack.pop();
    result
}

fn collect_dml<'q>(
    stmt: &'q BoundStatement,
    range_table: &'q [RangeEntry],
    ctes: &'q [BoundCte],
    stack: &mut Vec<&'q [RangeEntry]>,
    d: &mut DepCollector,
) -> Result<()> {
    for entry in range_table {
        collect_range_entry(entry, stack, d)?;
    }
    for cte in ctes {
        collect_cte(cte, stack, d)?;
    }
    let returning = match stmt {
        BoundStatement::Insert(i) => {
            add_target_columns(&i.target, i.columns.iter().copied(), d);
            match &i.source {
                InsertSource::Values(rows) => {
                    for e in rows.iter().flatten() {
                        collect_expr(e, stack, d)?;
                    }
                }
                InsertSource::Query(q) => collect_query(q, stack, d)?,
                InsertSource::DefaultValues => {}
            }
            if let Some(oc) = &i.on_conflict {
                match &oc.arbiter.spec {
                    ArbiterSpec::Any => {},
                    ArbiterSpec::Constraint { oid, .. } => d.add(ObjAddr::new(ObjClass::Constraint, *oid)),
                    ArbiterSpec::Inferred { elements, predicate, quals } => {
                        for e in elements.iter().chain(predicate) {
                            collect_expr(e, stack, d)?;
                        }
                        // The COLLATE and operator class written on an element are stored with the action too.
                        for q in quals {
                            if q.collation != 0 {
                                d.add(ObjAddr::new(ObjClass::Collation, q.collation));
                            }
                            if q.opclass != 0 {
                                d.add(ObjAddr::new(ObjClass::OpClass, q.opclass));
                            }
                        }
                    }
                }
                if let ConflictAction::DoUpdate { assignments, where_ } = &oc.action {
                    collect_assignments(&i.target, assignments, stack, d)?;
                    if let Some(w) = where_ {
                        collect_expr(w, stack, d)?;
                    }
                }
            }
            &i.returning
        }
        BoundStatement::Update(u) => {
            collect_assignments(&u.target, &u.assignments, stack, d)?;
            for item in &u.from {
                collect_from(item, stack, d)?;
            }
            if let Some(w) = &u.where_ {
                collect_expr(w, stack, d)?;
            }
            &u.returning
        }
        BoundStatement::Delete(x) => {
            for item in &x.using {
                collect_from(item, stack, d)?;
            }
            if let Some(w) = &x.where_ {
                collect_expr(w, stack, d)?;
            }
            &x.returning
        }
        BoundStatement::Merge(m) => {
            collect_from(&m.source, stack, d)?;
            collect_expr(&m.join_condition, stack, d)?;
            for when in &m.whens {
                if let Some(c) = &when.condition {
                    collect_expr(c, stack, d)?;
                }
                match &when.action {
                    MergeActionKind::Update { assignments } => collect_assignments(&m.target, assignments, stack, d)?,
                    MergeActionKind::Insert { columns, values, .. } => {
                        add_target_columns(&m.target, columns.iter().copied(), d);
                        for v in values {
                            collect_expr(v, stack, d)?;
                        }
                    }
                    MergeActionKind::Delete | MergeActionKind::DoNothing => {}
                }
            }
            &m.returning
        }
        other => return Err(not_a_query(other)),
    };
    for t in returning {
        collect_expr(&t.expr, stack, d)?;
    }
    Ok(())
}

fn collect_assignments<'q>(
    target: &TargetTable,
    list: &'q [Assignment],
    stack: &mut Vec<&'q [RangeEntry]>,
    d: &mut DepCollector,
) -> Result<()> {
    for a in list {
        add_target_columns(target, a.targets.iter().map(|t| t.attnum), d);
        collect_expr(&a.value, stack, d)?;
    }
    Ok(())
}

/// Columns written by a DML statement (PG: `find_expr_references_walker` over the target list of a
/// non-SELECT query).
fn add_target_columns(target: &TargetTable, attnums: impl Iterator<Item = i16>, d: &mut DepCollector) {
    if target.oid >= FIRST_NORMAL_OBJECT_ID {
        for attnum in attnums {
            d.add(ObjAddr { class: ObjClass::Relation, oid: target.oid, sub_id: i32::from(attnum) });
        }
    }
}
