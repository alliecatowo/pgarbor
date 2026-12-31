//! `postgres_fdw` expression deparsing and filter splitting (`contrib/postgres_fdw/deparse.c`).

use pgarbor_common::{PgError, Result};
use pgarbor_sql::ir::{BoolOp, BoundExpr, ExprKind};
use pgarbor_types::text::format::{quote_identifier, quote_literal};
use pgarbor_types::{oids, Datum, TypeId};

use super::RemoteTableInfo;

/// Operators safe to push down to a remote PostgreSQL server (`shippable.c` basics).
///
/// Only built-in `pg_catalog` comparison operators with default (or unset) collation are shipped:
/// custom operators or non-default collations could produce different results on the remote server.
fn is_shippable_op_ref(op: &pgarbor_sql::ir::OpRef) -> bool {
    if op.op >= pgarbor_common::FIRST_NORMAL_OID {
        return false;
    }
    if op.collation != 0 && op.collation != oids::DEFAULT_COLLATION {
        return false;
    }
    let Some(b) = pgarbor_types::catalog_data::builtin_operator(op.op) else {
        return false;
    };
    b.name == op.name && b.proc == op.proc && matches!(b.name, "=" | "<>" | "!=" | "<" | "<=" | ">" | ">=")
}

/// PG `is_foreign_expr` (`deparse.c` basics): true when `expr` can be deparsed and pushed down.
pub fn is_foreign_expr(info: &RemoteTableInfo, expr: &BoundExpr) -> bool {
    match &expr.kind {
        ExprKind::Const(d) => is_shippable_datum(d),
        ExprKind::Column(c) => info.remote_column_name(c.attnum).is_some(),
        ExprKind::InputRef(slot) => {
            info.columns.iter().any(|(_, idx, _, _, dropped)| *idx == *slot as usize && !dropped)
        }
        ExprKind::NullTest(nt) => is_foreign_expr(info, &nt.arg),
        ExprKind::Bool(be) => be.args.iter().all(|a| is_foreign_expr(info, a)),
        ExprKind::Op(op) => {
            op.args.len() == 2 && is_shippable_op_ref(&op.op) && op.args.iter().all(|a| is_foreign_expr(info, a))
        }
        _ => false,
    }
}

fn is_shippable_datum(d: &Datum) -> bool {
    matches!(
        d,
        Datum::Null
            | Datum::Bool(_)
            | Datum::Int2(_)
            | Datum::Int4(_)
            | Datum::Int8(_)
            | Datum::Float4(_)
            | Datum::Float8(_)
            | Datum::Text(_)
            | Datum::Oid(_)
    )
}

/// Deparse a pushable [`BoundExpr`] into remote SQL (`deparse.c` `deparseExpr` basics).
pub fn deparse_expr(info: &RemoteTableInfo, expr: &BoundExpr) -> Result<Option<String>> {
    Ok(Some(match &expr.kind {
        ExprKind::Const(d) => deparse_datum(d, expr.ty)?,
        ExprKind::Column(c) => {
            let Some(name) = info.remote_column_name(c.attnum) else {
                return Ok(None);
            };
            quote_identifier(name)?
        }
        ExprKind::InputRef(slot) => {
            let Some((_, _, name, _, _)) = info
                .columns
                .iter()
                .find(|(_, idx, _, _, dropped)| *idx == *slot as usize && !dropped)
            else {
                return Ok(None);
            };
            quote_identifier(name)?
        }
        ExprKind::NullTest(nt) => {
            let Some(inner) = deparse_expr(info, &nt.arg)? else {
                return Ok(None);
            };
            let op = if nt.is_null { "IS NULL" } else { "IS NOT NULL" };
            format!("({inner} {op})")
        }
        ExprKind::Bool(be) => match be.op {
            BoolOp::Not => {
                let Some(arg) = be.args.first() else {
                    return Ok(None);
                };
                let Some(inner) = deparse_expr(info, arg)? else {
                    return Ok(None);
                };
                format!("(NOT {inner})")
            }
            BoolOp::And | BoolOp::Or => {
                let sep = if be.op == BoolOp::And { " AND " } else { " OR " };
                let mut parts = Vec::with_capacity(be.args.len());
                for arg in &be.args {
                    let Some(s) = deparse_expr(info, arg)? else {
                        return Ok(None);
                    };
                    parts.push(s);
                }
                format!("({})", parts.join(sep))
            }
        },
        ExprKind::Op(op) if op.args.len() == 2 && is_shippable_op_ref(&op.op) => {
            let Some(lhs) = deparse_expr(info, &op.args[0])? else {
                return Ok(None);
            };
            let Some(rhs) = deparse_expr(info, &op.args[1])? else {
                return Ok(None);
            };
            let op_sql = if op.op.name == "!=" { "<>" } else { op.op.name.as_str() };
            format!("({lhs} {op_sql} {rhs})")
        }
        _ => return Ok(None),
    }))
}

/// Deparse a literal datum to SQL text (`deparse.c` `deparseConst` basics).
fn deparse_datum(d: &Datum, ty: TypeId) -> Result<String> {
    Ok(match d {
        Datum::Null => "NULL".to_string(),
        Datum::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        Datum::Int2(n) => n.to_string(),
        Datum::Int4(n) => n.to_string(),
        Datum::Int8(n) => n.to_string(),
        Datum::Float4(f) => {
            if f.is_nan() {
                "'NaN'::real".to_string()
            } else if f.is_infinite() {
                if *f > 0.0 { "'Infinity'::real".to_string() } else { "'-Infinity'::real".to_string() }
            } else {
                f.to_string()
            }
        }
        Datum::Float8(f) => {
            if f.is_nan() {
                "'NaN'::double precision".to_string()
            } else if f.is_infinite() {
                if *f > 0.0 {
                    "'Infinity'::double precision".to_string()
                } else {
                    "'-Infinity'::double precision".to_string()
                }
            } else {
                f.to_string()
            }
        }
        Datum::Oid(o) => format!("{o}::oid"),
        Datum::Text(s) => quote_literal(s)?,
        _ => {
            let _ = ty;
            return Err(PgError::internal("unsupported datum variant in postgres_fdw deparse"));
        }
    })
}

/// Split a filter expression into `(pushed_sql, residual_local_filter)` for basic pushdown.
pub fn split_filter(info: &RemoteTableInfo, filter: Option<&BoundExpr>) -> Result<(Option<String>, Option<BoundExpr>)> {
    let Some(expr) = filter else {
        return Ok((None, None));
    };
    let mut remote_parts = Vec::new();
    let mut local_parts = Vec::new();
    let mut conjuncts = Vec::new();
    flatten_and(expr, &mut conjuncts);
    for c in conjuncts {
        if is_foreign_expr(info, c)
            && let Some(sql) = deparse_expr(info, c)? {
                remote_parts.push(sql);
                continue;
            }
        local_parts.push(c.clone());
    }
    let pushed = (!remote_parts.is_empty()).then(|| remote_parts.join(" AND "));
    let residual = match local_parts.len() {
        0 => None,
        1 => local_parts.pop(),
        _ => Some(BoundExpr::new(
            ExprKind::Bool(Box::new(pgarbor_sql::ir::BoolExpr { op: BoolOp::And, args: local_parts })),
            TypeId::of(oids::BOOL),
        )),
    };
    Ok((pushed, residual))
}

fn flatten_and<'a>(expr: &'a BoundExpr, out: &mut Vec<&'a BoundExpr>) {
    match &expr.kind {
        ExprKind::Bool(be) if be.op == BoolOp::And => {
            for arg in &be.args {
                flatten_and(arg, out);
            }
        }
        _ => out.push(expr),
    }
}

/// PG `deparseSelectStmtForRel` (`deparse.c` basics).
pub fn deparse_select_stmt_for_rel(info: &RemoteTableInfo, where_sql: Option<&str>) -> Result<String> {
    let rel = info.qualified_name()?;
    let mut cols = Vec::new();
    for (_, _, name, _, dropped) in &info.columns {
        if !dropped {
            cols.push(quote_identifier(name)?);
        }
    }
    let select_list = if cols.is_empty() { "NULL".to_string() } else { cols.join(", ") };
    let mut sql = format!("SELECT {select_list} FROM {rel}");
    if let Some(w) = where_sql {
        sql.push_str(" WHERE ");
        sql.push_str(w);
    }
    Ok(sql)
}
