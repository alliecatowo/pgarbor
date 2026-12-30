//! Deparsing and dependency-collection helpers for [`super`].
use pgarbor_catalog::model::common::ObjClass;
use pgarbor_catalog::model::Relation;
use pgarbor_catalog::{CatalogEnv, ObjectAddress};
use pgarbor_common::{Oid, Result, FIRST_NORMAL_OID};
use pgarbor_types::text::format::quote_identifier;
use pgarbor_types::{Datum, TypeEnv};

use crate::deparse::expr::{deparse_expr, wrapped_under_conversion};
use crate::deparse::query::{node_operators, reg_constant_dependency, sublink_dependencies};
use crate::deparse::{ColumnNamer, DeparseCtx, DeparseOptions};
use crate::ir::{BoundExpr, ColumnRef, ExprKind, OuterRef};
use crate::nesting;
use crate::parser::parse_expr_text;

/// The text of a domain CHECK, whose one column is the value being checked: PostgreSQL writes it as the
/// keyword `VALUE`, unquoted, which folds back to the `value` scope column when the text is bound again.
pub(crate) fn deparse_domain_check(env: &CatalogEnv, bound: &BoundExpr, opts: DeparseOptions) -> Result<String> {
    struct DomainValue;
    impl ColumnNamer for DomainValue {
        fn column(&self, col: &ColumnRef) -> Option<String> {
            (col.levels_up == 0 && col.rt_index == 1 && col.attnum == 1).then(|| "VALUE".to_string())
        }
        fn input_ref(&self, _index: u32) -> Option<String> {
            None
        }
        fn outer_ref(&self, _outer: &OuterRef) -> Option<String> {
            None
        }
    }
    let ctx = DeparseCtx { env: env as &dyn TypeEnv, catalog: env, namer: &DomainValue, opts, io: env.io_config() };
    nesting::readable(deparse_expr(&ctx, bound)?, parse_expr_text)
}

/// `bound`, an expression over the columns of `rel` or, without one, over none, printed for `env`.
pub(crate) fn print_relation_expr(
    env: &CatalogEnv,
    bound: &BoundExpr,
    rel: Option<&Relation>,
    opts: DeparseOptions,
) -> Result<String> {
    let names = |attnum: i16| rel.and_then(|r| r.column(attnum)).map(|c| c.name.clone());
    let table = rel.map(|r| r.name.as_str());
    let namer = StoredColumnNamer { table, names: &names, row: table.map(quote_identifier).transpose()? };
    let ctx = DeparseCtx { env: env as &dyn TypeEnv, catalog: env, namer: &namer, opts, io: env.io_config() };
    nesting::readable(crate::deparse::query::deparse_expr_in_lines(&ctx, bound)?, parse_expr_text)
}

/// [`print_relation_expr`] for an expression whose result a column takes through an implicit conversion (a default):
/// PG stores the conversion and, without showing it, parenthesizes what it converts.
pub(crate) fn print_converted_expr(env: &CatalogEnv, bound: &BoundExpr, rel: &Relation, opts: DeparseOptions) -> Result<String> {
    let text = print_relation_expr(env, bound, Some(rel), opts)?;
    let names = |attnum: i16| rel.column(attnum).map(|c| c.name.clone());
    let namer = StoredColumnNamer { table: Some(&rel.name), names: &names, row: Some(quote_identifier(&rel.name)?) };
    let ctx = DeparseCtx { env: env as &dyn TypeEnv, catalog: env, namer: &namer, opts, io: env.io_config() };
    Ok(if wrapped_under_conversion(&ctx, bound) { format!("({text})") } else { text })
}

/// Renders `Column{levels_up 0, rt 1, attnum}` as the quoted name the caller provides. Anything else
/// (outer levels, other range entries, system columns, plan-time nodes) is not representable in a
/// stored table expression and yields `None`, which makes the deparser fail with XX000.
pub(super) struct StoredColumnNamer<'n> {
    /// The table, which qualifies its columns in the sub-selects of a policy.
    pub(super) table: Option<&'n str>,
    pub(super) names: &'n dyn Fn(i16) -> Option<String>,
    /// Quoted name of the table, for its whole row.
    pub(super) row: Option<String>,
}

impl ColumnNamer for StoredColumnNamer<'_> {
    fn column(&self, col: &ColumnRef) -> Option<String> {
        if col.levels_up != 0 || col.rt_index != 1 {
            return None;
        }
        // ruleutils prints a system column by its name. Policies may name any of them, generation
        // expressions `tableoid` only (the binder refuses the others).
        if col.attnum < 0 {
            return super::super::scope::system_name(col.attnum).map(str::to_string);
        }
        if col.attnum == 0 {
            return self.row.as_ref().map(|table| format!("{table}.*"));
        }
        let name = (self.names)(col.attnum)?;
        quote_identifier(&name).ok()
    }
    fn outer_column(&self, col: &ColumnRef) -> Option<String> {
        if col.attnum == 0 {
            return self.column(col);
        }
        Some(format!("{}.{}", quote_identifier(self.table?).ok()?, self.column(col)?))
    }
    fn column_name(&self, col: &ColumnRef) -> Option<String> {
        if col.attnum < 0 {
            return super::super::scope::system_name(col.attnum).map(str::to_string);
        }
        (self.names)(col.attnum)
    }
    fn refnames(&self) -> Vec<String> {
        self.table.map(str::to_string).into_iter().collect()
    }
    fn input_ref(&self, _index: u32) -> Option<String> {
        None
    }
    fn outer_ref(&self, _outer: &OuterRef) -> Option<String> {
        None
    }
}

pub(super) fn push_dep(out: &mut Vec<ObjectAddress>, addr: ObjectAddress) {
    if !out.contains(&addr) {
        out.push(addr);
    }
}

/// Pre-order visit: the node's own dependencies first, then its children left to right, so the
/// resulting order is first occurrence.
pub(super) fn visit_deps(env: &pgarbor_catalog::CatalogEnv, e: &BoundExpr, table: Option<Oid>, out: &mut Vec<ObjectAddress>) -> Result<()> {
    let user = |oid: Oid| oid >= FIRST_NORMAL_OID;
    for op in node_operators(&e.kind).into_iter().filter(|op| user(op.op)) {
        push_dep(out, ObjectAddress::new(ObjClass::Operator, op.op));
    }
    match &e.kind {
        // A table being created: the catalog records its columns, and the whole row only from here.
        ExprKind::Column(c) if table.is_none() => {
            if c.levels_up == 0 && c.rt_index == 1 && c.attnum == 0 {
                push_dep(out, ObjectAddress::relation(pgarbor_catalog::ddl::spec::SELF_REL));
            }
        }
        ExprKind::Column(c) => {
            if let Some(t) = table
                && c.levels_up == 0 && c.rt_index == 1 {
                    if c.attnum > 0 {
                        push_dep(out, ObjectAddress::column(t, c.attnum));
                    } else if c.attnum == 0 {
                        push_dep(out, ObjectAddress::relation(t));
                    }
                }
        }
        ExprKind::Const(Datum::Oid(_)) if e.ty.oid == pgarbor_types::oids::REGROLE => {
            return Err(super::regrole_constant_error())
        }
        // The table being created names itself: the catalog fills in its OID.
        ExprKind::Const(Datum::Oid(o))
            if e.ty.oid == pgarbor_types::oids::REGCLASS && *o == pgarbor_catalog::pending::PENDING_RELATION =>
        {
            push_dep(out, ObjectAddress::relation(pgarbor_catalog::ddl::spec::SELF_REL));
        }
        ExprKind::Const(Datum::Oid(o)) => {
            if let Some(dep) = reg_constant_dependency(env, e.ty.oid, *o) {
                push_dep(out, dep);
            }
        }
        ExprKind::SubLink(sl) => {
            for dep in sublink_dependencies(env, &sl.subquery, table)? {
                push_dep(out, dep);
            }
        }
        ExprKind::FuncCall(f) => {
            if user(f.func) {
                push_dep(out, ObjectAddress::proc(f.func));
            }
        }
        ExprKind::Cast(c) => {
            for func in c.plan.user_functions() {
                push_dep(out, ObjectAddress::proc(func));
            }
        }
        ExprKind::Collate(c) => {
            if user(c.collation) {
                push_dep(out, ObjectAddress::new(ObjClass::Collation, c.collation));
            }
        }
        ExprKind::Op(o) => {
            if user(o.op.proc) {
                push_dep(out, ObjectAddress::proc(o.op.proc));
            }
        }
        ExprKind::Aggref(a) => {
            if user(a.agg) {
                push_dep(out, ObjectAddress::proc(a.agg));
            }
        }
        ExprKind::WindowFunc(w)
            if user(w.func) => {
                push_dep(out, ObjectAddress::proc(w.func));
            }
        _ => {}
    }
    // User types of any non-column node (casts, constants, arrays, enum/domain/composite results).
    // Column types are already owned by the table's own column entry, so columns add no edge here.
    if crate::deparse::query::records_result_type(&e.kind) && user(e.ty.oid) {
        push_dep(out, ObjectAddress::type_(e.ty.oid));
    }
    let mut failure = None;
    e.for_each_child(&mut |c| {
        if failure.is_none() {
            failure = visit_deps(env, c, table, out).err();
        }
    });
    failure.map_or(Ok(()), Err)
}
