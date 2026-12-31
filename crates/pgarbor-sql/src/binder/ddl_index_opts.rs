//! Index key options, predicates, WITH options, and validation helpers for [`super::ddl_index`].

use pgarbor_catalog::ext::opclass_does_not_exist;
use pgarbor_catalog::index_am;
use pgarbor_catalog::model::index::IndexMethod;
use pgarbor_catalog::{CatalogEnv, Relation, StoredExpr};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::cast::lookup::is_binary_coercible;
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::{oids, TypeEnv, TypeId};
use sqlparser::ast::{BinaryOperator, Expr, Ident, ObjectName, OrderByExpr, OrderBySort, Value, ValueWithSpan};

use super::super::context::{Binder, ExprCtx};
use super::super::expr;
use super::super::inline_volatility::inlined_volatility;
use super::super::stored;
use super::IndexAm;
use crate::diag::{self, ExprClause};
use crate::ir::{BoundExpr, ExprKind};
use crate::names::QualName;

/// `ASC|DESC` and explicit `NULLS FIRST|LAST`. `USING <operator>` ordering is not supported.
pub(super) fn sort_options(b: &Binder, oe: &OrderByExpr) -> Result<(bool, Option<bool>)> {
    let descending = match &oe.options.sort {
        None | Some(OrderBySort::Asc) => false,
        Some(OrderBySort::Desc) => true,
        Some(OrderBySort::Using(_)) => {
            return Err(unsupported("index column ordering with USING operator", b.pos(&oe.expr)));
        }
    };
    Ok((descending, oe.options.nulls_first))
}

/// `COLLATE name` -> collation OID (42704 `collation "x" for encoding "UTF8" does not exist` via the catalog).
pub(in crate::binder) fn resolve_collation(b: &mut Binder, n: &ObjectName, method: IndexMethod) -> Result<Oid> {
    let qn: QualName = b.qual(n)?;
    // A key column's COLLATE is looked up by ComputeIndexAttrs without a parse state, so an unknown
    // collation carries no position (only the expression form `(x COLLATE c)` is parsed in context).
    let oid = b.env.collation_oid(qn.schema_str(), &qn.name)?;
    check_key_collation(b, oid, method, qn.pos)?;
    Ok(oid)
}

/// Only btree entries are written under the collation of their key.
pub(in crate::binder) fn check_key_collation(b: &Binder, collation: Oid, method: IndexMethod, pos: Option<u32>) -> Result<()> {
    if method != IndexMethod::Btree && b.env.collation_info(collation).is_some_and(|c| !c.deterministic) {
        let what = "indexes other than btree with a nondeterministic collation";
        return Err(at(PgError::unimplemented("SQL-32", what), pos));
    }
    Ok(())
}

/// Operator class of `am` by name (PG `ResolveOpClass`). `key_type` (when known) must be
/// binary-coercible to the opclass input type (PG 42804 `operator class "x" does not accept data
/// type y`).
pub(super) fn resolve_opclass(b: &mut Binder, n: &ObjectName, key_type: Option<Oid>, am: IndexAm) -> Result<Oid> {
    let qn: QualName = b.qual(n)?;
    let env: &CatalogEnv = b.env;
    // PG raises these without parser_errposition: no POSITION field.
    let oid = env
        .lookup_opclass(am.oid(), qn.schema_str(), &qn.name)?
        .ok_or_else(|| opclass_does_not_exist(&qn.display(), &am.name(b)))?;
    let input = index_am::opclass_input_type(env, oid).ok_or_else(|| PgError::internal(format!("cache lookup failed for opclass {oid}")))?;
    check_opclass_type(b, &qn, key_type, input)?;
    Ok(oid)
}

fn check_opclass_type(b: &mut Binder, qn: &QualName, key_type: Option<Oid>, input_type: Oid) -> Result<()> {
    if let Some(kt) = key_type {
        let env: &dyn TypeEnv = b.env;
        if !is_binary_coercible(env, kt, input_type)? {
            let msg = format!("operator class \"{}\" does not accept data type {}", qn.display(), b.type_name(TypeId::of(kt)));
            return Err(PgError::new(SqlState::DATATYPE_MISMATCH, msg));
        }
    }
    Ok(())
}

/// INCLUDE columns: plain existing columns (42703 otherwise).
pub(super) fn bind_include(b: &mut Binder, rel: &Relation, names: &[Ident]) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(names.len());
    for id in names {
        let name = b.ident(id);
        if rel.column_by_name(&name).is_none() {
            if !is_system_column(&name) {
                return Err(diag::undefined_column(None, &name, None));
            }
            return Err(system_column_index_error());
        }
        out.push(name);
    }
    Ok(out)
}

/// `WHERE` predicate: boolean, immutable, stored as canonical text.
pub(super) fn bind_predicate(b: &mut Binder, rel: &Relation, e: &Expr) -> Result<StoredExpr> {
    let ec = ExprCtx { clause: ExprClause::IndexPredicate, ..ExprCtx::index_expr() };
    let names = |a: i16| column_name_for_attnum(rel, a);
    let mut refs: Vec<i16> = Vec::new();
    reject_system_expr(b, e, ec)?;
    let (bound, stored_expr) = stored::bind_ddl_expr(b, e, ec, None, Some(rel.oid), &mut refs, &names)?;
    if bound.ty.oid != oids::BOOL {
        let actual = b.type_name(bound.ty);
        return Err(diag::not_boolean("WHERE", &actual, b.pos(e)));
    }
    ensure_immutable(b, &bound, "index predicate")?;
    Ok(stored_expr)
}

/// `WITH (name = value, ...)` -> `name=value` strings. The access method (`index_am`) checks names and values.
pub(super) fn bind_with(b: &mut Binder, with: &[Expr]) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(with.len());
    for e in with {
        let pos = b.pos(e);
        let (id, value) = match e {
            Expr::BinaryOp { left, op: BinaryOperator::Eq, right } => match &**left {
                Expr::Identifier(id) => (id, value_text(b, right, pos)?),
                _ => return Err(diag::syntax("syntax error", pos)),
            },
            // `WITH (name)` is the boolean `true` (PG `defGetString` of a bare option).
            Expr::Identifier(id) => (id, "true".to_string()),
            _ => return Err(diag::syntax("syntax error", pos)),
        };
        out.push(format!("{}={value}", b.ident(id)));
    }
    Ok(out)
}

/// Literal text of a `WITH` option value (numbers, strings, booleans, bare words).
fn value_text(b: &mut Binder, e: &Expr, pos: Option<u32>) -> Result<String> {
    match e {
        Expr::Value(ValueWithSpan { value, .. }) => match value {
            Value::Number(n, _) => Ok(n.clone()),
            Value::SingleQuotedString(s) => Ok(s.clone()),
            Value::Boolean(v) => Ok(if *v { "true".to_string() } else { "false".to_string() }),
            _ => Err(diag::syntax("syntax error", pos)),
        },
        Expr::Identifier(id) => Ok(b.ident(id)),
        _ => Err(diag::syntax("syntax error", pos)),
    }
}

/// Immutability of an index expression or predicate (42P17). `what` is `index expression` or
/// `index predicate`.
pub(in crate::binder) fn ensure_immutable(b: &mut Binder, bound: &BoundExpr, what: &str) -> Result<()> {
    if inlined_volatility(b, bound)? == Volatility::Immutable {
        return Ok(());
    }
    Err(diag::invalid_object_definition(format!("functions in {what} must be marked IMMUTABLE"), None))
}

/// Column name of attnum `a` for stored-expression deparsing (dropped columns have no name).
pub(super) fn column_name_for_attnum(rel: &Relation, a: i16) -> Option<String> {
    rel.column(a).filter(|c| c.is_visible()).map(|c| c.name.clone())
}

/// System column names that the catalog resolves (its own 42704 applies to them).
/// indexcmds.c `DefineIndex`: system attributes (attnum < 0) cannot be index keys, INCLUDE columns or
/// referenced by index expressions and predicates.
pub(super) fn system_column_index_error() -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "index creation on system columns is not supported")
}

/// The first keyword of a parenthesized sub-select used as an index key, and its 1-based position
/// (the `(` that wraps the query is skipped). Position is `None` when the span is unknown.
pub(super) fn subquery_key_keyword(b: &Binder, e: &Expr) -> (String, Option<u32>) {
    let Some(start) = b.pos(e) else { return ("SELECT".to_string(), None) };
    let chars: Vec<char> = b.src.text().chars().collect();
    let mut i = (start as usize).saturating_sub(1);
    while chars.get(i).is_some_and(|c| *c == '(' || c.is_whitespace()) {
        i += 1;
    }
    let word: String = chars[i.min(chars.len())..].iter().take_while(|c| c.is_ascii_alphabetic()).collect();
    (word, Some(i as u32 + 1))
}

pub(in crate::binder) fn reject_system_expr(b: &mut Binder, e: &Expr, ec: ExprCtx) -> Result<()> {
    // Reject before storing/deparsing; the stored-expression namer only accepts user attributes. A system
    // column the expression binder does not read yet (0A000 "not supported by PGArbor yet") is the same
    // DefineIndex error PG gives for it, so it is replaced rather than passed through.
    let bound = expr::bind_expr(b, e, ec).map_err(|err| {
        let unread_system_column = err.sqlstate == SqlState::FEATURE_NOT_SUPPORTED
            && err.message.starts_with("system column \"")
            && err.message.ends_with("\" is not supported by PGArbor yet");
        if unread_system_column { system_column_index_error() } else { err }
    })?;
    if bound.any(&mut |n| matches!(&n.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum < 0)) {
        return Err(system_column_index_error());
    }
    Ok(())
}

pub(super) fn is_system_column(name: &str) -> bool {
    matches!(name, "ctid" | "xmin" | "xmax" | "cmin" | "cmax" | "tableoid")
}

pub(super) fn at(mut e: PgError, pos: Option<u32>) -> PgError {
    e.position = pos;
    e
}

/// 0A000 `<what> is not supported by PGArbor yet`.
pub(super) fn unsupported(what: &str, pos: Option<u32>) -> PgError {
    at(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("{what} is not supported by PGArbor yet")), pos)
}
