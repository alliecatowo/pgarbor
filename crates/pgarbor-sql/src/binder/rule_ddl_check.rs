//! Rule RETURNING/result-list checks, dependency extraction, deparsing, and reprinting.

use pgarbor_catalog::model::{Relation, Rule};
use pgarbor_catalog::search_path::SearchPath;
use pgarbor_catalog::{CatalogEnv, ObjClass, ObjectAddress};
use pgarbor_common::{Oid, PgError, Result};

use super::super::context::{BindContext, Binder};
use super::super::rule_walk;
use super::super::type_usage;
use super::{bind_action, bind_qual, invalid_definition, unsupported_definition, RowUse};
use crate::deparse::query::{deparse_expr_avoiding, deparse_rule_action, query_dependencies};
use crate::deparse::{DeparseCtx, DeparseOptions, RangeColumns};
use crate::ir::{
    BoundExpr, BoundQuery, BoundSelect, BoundStatement, CteBody, InsertSource, QueryBody, RangeEntry, RangeKind,
    TargetEntry,
};
use crate::nesting;
use crate::parser::parse_expr_text;

fn returning(stmt: &BoundStatement) -> &[TargetEntry] {
    match stmt {
        BoundStatement::Insert(i) => &i.returning,
        BoundStatement::Update(u) => &u.returning,
        BoundStatement::Delete(d) => &d.returning,
        _ => &[],
    }
}

/// `ev_qual` / `ev_action` RETURNING rules of `DefineQueryRewrite`.
pub(super) fn check_returning(
    b: &Binder,
    rel: &Relation,
    actions: &[BoundStatement],
    conditional: bool,
    instead: bool,
) -> Result<()> {
    let mut seen = false;
    for action in actions {
        let list = returning(action);
        if list.is_empty() {
            continue;
        }
        if conditional {
            return Err(unsupported_definition("RETURNING lists are not supported in conditional rules"));
        }
        if !instead {
            return Err(unsupported_definition("RETURNING lists are not supported in non-INSTEAD rules"));
        }
        if seen {
            return Err(unsupported_definition("cannot have multiple RETURNING lists in a rule"));
        }
        seen = true;
        check_result_list(b, rel, list.iter().filter(|t| !t.junk).map(|t| (t.name.as_str(), t.expr.ty)), false)?;
    }
    Ok(())
}

/// PG `checkRuleResultList`: the list must produce the relation's columns. A view's `_RETURN` rule
/// (`is_select`) must also match their names.
pub(super) fn check_result_list<'a>(
    b: &Binder,
    rel: &Relation,
    list: impl Iterator<Item = (&'a str, pgarbor_types::TypeId)>,
    is_select: bool,
) -> Result<()> {
    let what = if is_select { "SELECT rule's target list" } else { "RETURNING list" };
    let entry = if is_select { "SELECT rule's target entry" } else { "RETURNING list's entry" };
    let columns: Vec<_> = rel.columns.iter().filter(|c| !c.dropped).collect();
    let mut n = 0usize;
    for (name, ty) in list {
        let Some(col) = columns.get(n) else {
            return Err(invalid_definition(format!("{what} has too many entries")));
        };
        n += 1;
        if is_select && col.name != name {
            return Err(invalid_definition(format!("{entry} {n} has different column name from column \"{}\"", col.name))
                .with_detail(format!("SELECT target entry is named \"{name}\".")));
        }
        if col.type_id.oid != ty.oid {
            let want = pgarbor_types::names::format_type(b.env, col.type_id.oid, -1)?;
            let have = pgarbor_types::names::format_type(b.env, ty.oid, -1)?;
            return Err(invalid_definition(format!("{entry} {n} has different type from column \"{}\"", col.name))
                .with_detail(format!(
                    "{} has type {have}, but column has type {want}.",
                    if is_select { "SELECT target entry" } else { "RETURNING list entry" }
                )));
        }
        if is_select && col.type_id.typmod != ty.typmod {
            return Err(invalid_definition(format!("{entry} {n} has different size from column \"{}\"", col.name)));
        }
    }
    if n < columns.len() {
        return Err(invalid_definition(format!("{what} has too few entries")));
    }
    Ok(())
}

/// Every object the condition and actions name, found by binding them into one synthetic query.
pub(super) fn dependencies(
    env: &CatalogEnv,
    rows: &[RangeEntry],
    qual: Option<&BoundExpr>,
    actions: &[BoundStatement],
) -> Result<Vec<ObjectAddress>> {
    let query_over = |sel: BoundSelect| BoundQuery {
        ctes: Vec::new(),
        body: QueryBody::Select(Box::new(sel)),
        output: Vec::new(),
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_with_ties: false,
        limit_all: false,
        locking: Vec::new(),
    };
    let target = |expr: &BoundExpr| TargetEntry { expr: expr.clone(), name: String::new(), junk: false, origin: None };
    let nested = |query: BoundQuery| -> Result<RangeEntry> {
        let mut entry = rows.first().cloned().ok_or_else(|| PgError::internal("rule without a row entry"))?;
        entry.kind = RangeKind::Subquery { query: Box::new(query) };
        Ok(entry)
    };
    let mut deps: Vec<ObjectAddress> = Vec::new();
    let mut add = |found: Vec<ObjectAddress>| {
        for d in found {
            if !deps.contains(&d) {
                deps.push(d);
            }
        }
    };
    if let Some(q) = qual {
        let mut sel = BoundSelect::empty();
        sel.range_table = rows.to_vec();
        sel.where_ = Some(q.clone());
        let q = query_over(sel);
        type_usage::require_in_query(env, &q, &[])?;
        add(query_dependencies(env, &q)?);
    }
    for action in actions {
        let mut inner = BoundSelect::empty();
        let mut written: Vec<(Oid, Vec<i16>)> = Vec::new();
        match action {
            BoundStatement::Query(q) => {
                inner.range_table.push(nested((**q).clone())?);
            }
            BoundStatement::Insert(i) => {
                inner.range_table = i.range_table.clone();
                match &i.source {
                    InsertSource::Values(values) => inner.target_list.extend(values.iter().flatten().map(target)),
                    InsertSource::Query(q) => inner.range_table.push(nested((**q).clone())?),
                    InsertSource::DefaultValues => {}
                }
                inner.target_list.extend(i.returning.iter().map(|t| target(&t.expr)));
                written.push((i.target.oid, i.columns.clone()));
            }
            BoundStatement::Update(u) => {
                inner.range_table = u.range_table.clone();
                inner.from = u.from.clone();
                inner.where_ = u.where_.clone();
                inner.target_list.extend(u.assignments.iter().map(|a| target(&a.value)));
                inner.target_list.extend(u.returning.iter().map(|t| target(&t.expr)));
                written.push((u.target.oid, u.assignments.iter().flat_map(|a| a.targets.iter().map(|t| t.attnum)).collect()));
            }
            BoundStatement::Delete(d) => {
                inner.range_table = d.range_table.clone();
                inner.from = d.using.clone();
                inner.where_ = d.where_.clone();
                inner.target_list.extend(d.returning.iter().map(|t| target(&t.expr)));
                written.push((d.target.oid, Vec::new()));
            }
            _ => {}
        }
        for (table, columns) in written {
            add(vec![ObjectAddress::relation(table)]);
            add(columns.iter().map(|a| ObjectAddress::column(table, *a)).collect());
        }
        let mut outer = BoundSelect::empty();
        outer.range_table = rows.to_vec();
        outer.range_table.push(nested(query_over(inner))?);
        let q = query_over(outer);
        type_usage::require_in_query(env, &q, &[])?;
        add(query_dependencies(env, &q)?.into_iter().filter(|d| d.class != ObjClass::Rewrite).collect());
    }
    Ok(deps)
}

pub(super) fn deparse_qual(
    env: &CatalogEnv,
    rows: &[String],
    actions: &[BoundStatement],
    qual: &BoundExpr,
    opts: DeparseOptions,
) -> Result<String> {
    // PG `make_ruledef` prints the condition in the scope of the first action, whose target relation
    // therefore takes its name.
    let target = match actions.first() {
        Some(BoundStatement::Insert(i)) => Some(i.target.oid),
        Some(BoundStatement::Update(u)) => Some(u.target.oid),
        Some(BoundStatement::Delete(d)) => Some(d.target.oid),
        _ => None,
    };
    let taken: Vec<String> = target.and_then(|oid| env.snapshot().relation(oid)).map(|r| r.name.clone()).into_iter().collect();
    let namer = RangeColumns {
        scopes: vec![vec![("old".to_string(), rows.to_vec()), ("new".to_string(), rows.to_vec())]],
        qualify: true,
        quote_all: false,
    };
    let ctx = DeparseCtx { env, catalog: env, namer: &namer, opts, io: &pgarbor_types::IoConfig::default() };
    nesting::readable(deparse_expr_avoiding(&ctx, qual, &taken, crate::deparse::query::PRETTYINDENT_STD)?, parse_expr_text)
}

/// The stored texts of `rule` on relation `table` after a rename: bound against `old`, where the old
/// names resolve, and printed against `new` with `opts`.
pub(crate) fn reprint_rule(
    old: &CatalogEnv,
    new: &CatalogEnv,
    table: Oid,
    rule: &Rule,
    opts: DeparseOptions,
) -> Result<Rule> {
    let missing = || PgError::internal(format!("relation {table} not found while rewriting a rule"));
    let rel = old.snapshot().relation(table).ok_or_else(missing)?;
    let row_names: Vec<String> =
        new.snapshot().relation(table).ok_or_else(missing)?.columns.iter().map(|c| c.name.clone()).collect();
    let qualified = new.with_current_user(new.current_user(), &SearchPath { items: Vec::new() })?;
    let ctx = BindContext {
        env: old,
        session: crate::binder::context::BindSession { database: String::new() },
        io_config: pgarbor_types::context::IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let mut out = rule.clone();
    out.actions.clear();
    out.exec_actions.clear();
    let mut bound_actions = Vec::new();
    for text in &rule.exec_actions {
        let part = bind_action(&ctx, rel, text, true)?;
        out.actions.push(deparse_rule_action(new, &part.bound.stmt, &row_names, opts, &pgarbor_types::IoConfig::default())?);
        out.exec_actions.push(deparse_rule_action(&qualified, &part.bound.stmt, &row_names, DeparseOptions::default(), &pgarbor_types::IoConfig::default())?);
        bound_actions.push(part.bound.stmt.clone());
    }
    if let Some(text) = &rule.exec_qual {
        let part = bind_qual(&ctx, rel, None, text)?;
        out.qual = Some(deparse_qual(new, &row_names, &bound_actions, &part.bound, opts)?);
        out.exec_qual = Some(deparse_qual(&qualified, &row_names, &bound_actions, &part.bound, DeparseOptions::default())?);
    }
    Ok(out)
}

/// A WITH query of an action runs apart from the rows the rule is about, so it cannot read them (PG
/// `transformRuleStmt`). Like its statement it is one level below OLD and NEW.
pub(super) fn check_with_queries(actions: &mut [BoundStatement]) -> Result<()> {
    let mut use_of = RowUse::default();
    for action in actions {
        let ctes = match action {
            BoundStatement::Query(q) => &mut q.ctes,
            BoundStatement::Insert(i) => &mut i.ctes,
            BoundStatement::Update(u) => &mut u.ctes,
            BoundStatement::Delete(d) => &mut d.ctes,
            _ => continue,
        };
        for cte in ctes {
            let mut note = |e: &mut BoundExpr, depth| {
                use_of.note(e, depth, 1);
                Ok(false)
            };
            match &mut cte.body {
                CteBody::Query(q) => rule_walk::walk_query(std::sync::Arc::make_mut(q), 0, &mut note)?,
                CteBody::Modify(stmt) => rule_walk::walk_stmt(stmt, 0, &mut note)?,
            }
        }
    }
    for (used, row) in [(use_of.old, "OLD"), (use_of.new, "NEW")] {
        if used {
            return Err(unsupported_definition(&format!("cannot refer to {row} within WITH query")));
        }
    }
    Ok(())
}
