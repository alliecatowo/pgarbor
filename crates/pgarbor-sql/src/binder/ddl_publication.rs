//! The object list of CREATE and ALTER PUBLICATION (PG `ObjectsInPublicationToOids`, `OpenTableList`,
//! `TransformPubWhereClauses`): names become OIDs, tables take their inheritance children along, and
//! row filters are bound, checked and stored.

use std::ops::ControlFlow;

use pgarbor_catalog::ddl::ext_spec::PubTableSpec;
use pgarbor_catalog::model::RelKind;
use pgarbor_catalog::StoredExpr;
use pgarbor_common::{Oid, PgError, Result, SqlState, FIRST_NORMAL_OID};
use pgarbor_types::cast::CastStep;
use pgarbor_types::oids;
use pgarbor_types::catalog_data::Volatility;
use sqlparser::ast::{Expr, Ident};

use super::context::{Binder, BoundArg, ExprCtx};
use super::stored::{bind_relation_expr, store_expr};
use crate::diag::ExprClause;
use crate::ext_stmt::PublicationObject;
use crate::ir::{BoundExpr, ExprKind, OpRef};

/// Resolve `objects`. `via_root` is the publication's `publish_via_partition_root` when row filters
/// are to be bound, and `None` for DROP, which only refuses them.
pub(super) fn bind_objects(
    b: &mut Binder,
    objects: &[PublicationObject],
    via_root: Option<bool>,
) -> Result<(Vec<PubTableSpec>, Vec<Oid>)> {
    let mut schemas = Vec::new();
    for object in objects {
        let PublicationObject::Schema(name) = object else { continue };
        let schema = match name {
            Some(name) => {
                let name = b.ident(name);
                b.env.snapshot().namespace_by_name(&name).map(|n| n.oid).ok_or_else(|| {
                    PgError::new(SqlState::INVALID_SCHEMA_NAME, format!("schema \"{name}\" does not exist"))
                })?
            }
            None => *b.env.path().explicit.first().ok_or_else(|| {
                PgError::new(SqlState::INVALID_SCHEMA_NAME, "no schema has been selected for CURRENT_SCHEMA")
            })?,
        };
        if !schemas.contains(&schema) {
            schemas.push(schema);
        }
    }

    // `OpenTableList`: each table once, followed by the children it takes along.
    let mut opened: Vec<OpenedTable<'_>> = Vec::new();
    for object in objects {
        let PublicationObject::Table { name, only, columns, filter } = object else { continue };
        let Some(table) = super::ddl_policy::named_relation(b, name, false)? else { continue };
        let (columns, filter) = (columns.as_deref(), filter.as_deref());
        if opened.iter().any(|o| o.0 == table) {
            redundant(b, &opened, table, columns.is_some(), filter.is_some())?;
            continue;
        }
        opened.push((table, columns, filter));
        let snap = b.env.snapshot();
        if *only || snap.relation(table).is_some_and(|r| r.kind == RelKind::PartitionedTable) {
            continue;
        }
        let mut pending = snap.inheritance_children(table);
        let mut next = 0;
        while let Some(&child) = pending.get(next) {
            next += 1;
            for grandchild in snap.inheritance_children(child) {
                if !pending.contains(&grandchild) {
                    pending.push(grandchild);
                }
            }
        }
        for child in pending {
            if opened.iter().any(|o| o.0 == child) {
                redundant(b, &opened, child, columns.is_some(), filter.is_some())?;
                continue;
            }
            opened.push((child, columns, filter));
        }
    }

    let mut tables = Vec::with_capacity(opened.len());
    for (relid, columns, filter) in opened {
        let qual = match (filter, via_root) {
            (Some(filter), Some(via_root)) => Some(bind_filter(b, relid, filter, via_root)?),
            _ => None,
        };
        let columns = columns.map(|c| c.iter().map(|i| b.ident(i)).collect());
        tables.push(PubTableSpec { relid, columns, qual, has_where: filter.is_some() });
    }
    Ok((tables, schemas))
}

type OpenedTable<'a> = (Oid, Option<&'a [Ident]>, Option<&'a Expr>);

/// A table named twice is allowed only when neither mention has a row filter or a column list.
fn redundant(
    b: &Binder,
    opened: &[OpenedTable<'_>],
    table: Oid,
    columns: bool,
    filter: bool,
) -> Result<()> {
    let first = opened.iter().find(|o| o.0 == table);
    let what = if filter || first.is_some_and(|o| o.2.is_some()) {
        "WHERE clauses"
    } else if columns || first.is_some_and(|o| o.1.is_some()) {
        "column lists"
    } else {
        return Ok(());
    };
    let name = b.env.snapshot().relation(table).map(|r| r.name.clone()).unwrap_or_default();
    Err(PgError::new(SqlState::DUPLICATE_OBJECT, format!("conflicting or redundant {what} for table \"{name}\"")))
}

fn bind_filter(b: &mut Binder, table: Oid, filter: &Expr, via_root: bool) -> Result<StoredExpr> {
    let env = b.env;
    let rel = env.snapshot().relation(table).ok_or_else(|| PgError::internal("publication table vanished"))?;
    if !via_root && rel.kind == RelKind::PartitionedTable {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("cannot use publication WHERE clause for relation \"{}\"", rel.name),
        )
        .with_detail("WHERE clause cannot be used for a partitioned table when publish_via_partition_root is false."));
    }
    let ctx = ExprCtx {
        clause: ExprClause::Where,
        aggs_ok: false,
        windows_ok: false,
        srf_ok: false,
        sublinks_ok: true,
        columns_ok: true,
    };
    let storing = std::mem::replace(&mut b.storing_definition, true);
    let bound = bind_relation_expr(b, filter, table, ctx);
    b.storing_definition = storing;
    let bound = bound?;
    let bound = if bound.ty.oid == oids::BOOL {
        bound
    } else {
        let pos = b.pos(filter);
        super::coerce::coerce_to_boolean(b, &BoundArg::new(bound, pos), "PUBLICATION WHERE")?
    };
    check_simple_filter(b, table, filter, ctx)?;
    let names: Vec<(i16, String)> = rel.columns.iter().map(|c| (c.attnum, c.name.clone())).collect();
    let namer = move |a: i16| names.iter().find(|(n, _)| *n == a).map(|(_, s)| s.clone());
    store_expr(b, &bound, Some(table), &namer)
}

/// PG `check_simple_rowfilter_expr`. The bound tree does not keep where each node was written, so each
/// expression of the parse tree is bound on its own, outermost first, and the node it makes is judged.
fn check_simple_filter(b: &mut Binder, table: Oid, filter: &Expr, ctx: ExprCtx) -> Result<()> {
    let mut nodes = Vec::new();
    let _ = sqlparser::ast::visit_expressions(filter, |e| {
        if !matches!(e, Expr::Nested(_)) {
            nodes.push(e.clone());
        }
        ControlFlow::<()>::Continue(())
    });
    for node in &nodes {
        // A part that means something only inside its parent has nothing of its own to judge.
        let Ok(mut bound) = bind_relation_expr(b, node, table, ctx) else { continue };
        let collation = super::collation::assign_over_relation(b, table, &mut bound)?;
        let input = match &bound.kind {
            ExprKind::Op(op) => op.op.collation,
            _ => 0,
        };
        let mut collation = if collation >= FIRST_NORMAL_OID { collation } else { input };
        // An operator whose order is the code point order does not keep which collation was asked for,
        // so the operand that names one is asked instead.
        if let Expr::BinaryOp { left, right, .. } = node {
            for operand in [left, right].into_iter().filter(|o| matches!(***o, Expr::Collate { .. })) {
                let mut operand = bind_relation_expr(b, operand, table, ctx)?;
                let named = super::collation::assign_over_relation(b, table, &mut operand)?;
                if named >= FIRST_NORMAL_OID && named != oids::INDETERMINATE_COLLATION {
                    collation = named;
                }
            }
        }
        if let Some(detail) = refused_node(&bound, collation) {
            let mut e = PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "invalid publication WHERE expression")
                .with_detail(detail);
            e.position = b.pos(node);
            return Err(e);
        }
    }
    Ok(())
}

/// Why a row filter may not hold this node, if it may not.
fn refused_node(e: &BoundExpr, collation: Oid) -> Option<&'static str> {
    const SIMPLE: &str = "Only columns, constants, built-in operators, built-in data types, built-in collations, and immutable built-in functions are allowed.";
    const FUNCTION: &str = "User-defined or built-in mutable functions are not allowed.";
    let user = |oid: Oid| oid >= FIRST_NORMAL_OID && oid != oids::INDETERMINATE_COLLATION;
    let mut mutable = false;
    match &e.kind {
        ExprKind::Column(c) if c.attnum < 0 => return Some("System columns are not allowed."),
        ExprKind::Op(op) if user(op.op.op) => return Some("User-defined operators are not allowed."),
        ExprKind::Op(op) => mutable = op.op.volatility != Volatility::Immutable,
        ExprKind::FuncCall(f) => mutable = f.volatility != Volatility::Immutable || user(f.func),
        ExprKind::Cast(c) => {
            for step in &c.plan.steps {
                match step {
                    CastStep::ViaIo { .. } => return Some(SIMPLE),
                    CastStep::Func { proc, volatility, .. } => {
                        mutable |= *volatility != Volatility::Immutable || user(*proc);
                    }
                    _ => {}
                }
            }
        }
        ExprKind::Column(_)
        | ExprKind::Const(_)
        | ExprKind::Bool(_)
        | ExprKind::NullTest(_)
        | ExprKind::BooleanTest(_)
        | ExprKind::DistinctFrom(_)
        | ExprKind::NullIf(_)
        | ExprKind::Case(_)
        | ExprKind::CaseTestValue
        | ExprKind::Coalesce(_)
        | ExprKind::MinMax(_)
        | ExprKind::Array(_)
        | ExprKind::Row(_)
        | ExprKind::RowCompare(_)
        | ExprKind::ScalarArrayOp(_)
        | ExprKind::Collate(_)
        | ExprKind::Xml(_) => {}
        _ => return Some(SIMPLE),
    }
    // Every operator the node applies is checked, as PG `check_simple_rowfilter_expr` checks the opno of each
    // OpExpr, DistinctExpr, NullIfExpr and ScalarArrayOpExpr, and each opno of a RowCompareExpr. These operators
    // are not operands the walk visits, so the node's own operator refs are checked here.
    let ops: Vec<&OpRef> = match &e.kind {
        ExprKind::DistinctFrom(d) => vec![&d.eq],
        ExprKind::NullIf(n) => vec![&n.eq],
        ExprKind::ScalarArrayOp(s) => vec![&s.op],
        ExprKind::RowCompare(r) => r.ops.iter().chain(&r.eq_ops).collect(),
        _ => Vec::new(),
    };
    for op in ops {
        if user(op.op) {
            return Some("User-defined operators are not allowed.");
        }
        mutable |= op.volatility != Volatility::Immutable;
    }
    if user(e.ty.oid) {
        Some("User-defined types are not allowed.")
    } else if mutable {
        Some(FUNCTION)
    } else if user(collation) {
        Some("User-defined collations are not allowed.")
    } else {
        None
    }
}
