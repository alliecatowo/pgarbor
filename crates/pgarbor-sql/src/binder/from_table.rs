//! Named FROM items, view expansion, derived tables, and TABLESAMPLE (SQL-17).
use pgarbor_catalog::model::RelKind;
use pgarbor_catalog::{CatalogEnv, Relation};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::{oids, TypeId};
use sqlparser::ast::{
    Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments, ObjectName, ObjectNamePart, Query, SetExpr,
    Statement, TableAlias,
};

use super::{
    apply_column_aliases, at, check_database, column_mark, hide_earlier_items, is_plain_query, range_columns,
    register_entry, relation_range_entry, select_access, stored_text_error,
};
use crate::binder::context::{Binder, ExprCtx};
use crate::binder::{coerce, cte, expr, scope, select, values};
use crate::diag;
use crate::ir::{
    AccessNeeded, FromItem, QueryBody, RangeColumn, RangeEntry, RangeKind, SampleMethod, TableSample,
};
use crate::parser;

/// A named FROM item: a CTE of the visible WITH clauses, else a catalog relation (views expand).
pub(super) fn bind_named_table(b: &mut Binder, name: &ObjectName, alias: Option<&TableAlias>) -> Result<FromItem> {
    let qn = b.qual(name)?;
    let pos = qn.pos;
    check_database(b, &qn)?;
    let alias_name: Option<String> = alias.map(|a| b.ident(&a.name));

    if qn.schema.is_none() && qn.catalog.is_none()
        && let Some(cr) = cte::find_cte(b, &qn.name, pos)? {
            let kind = RangeKind::Cte { cte_index: cr.cte_index, levels_up: cr.levels_up, recursive_self: cr.recursive_self, collations: cr.collations, frame: cr.frame };
            let mut entry = RangeEntry {
                kind,
                alias: alias_name.clone().unwrap_or_else(|| qn.name.clone()),
                columns: range_columns(&cr.columns),
                lateral: false,
                visible: true,
                written_alias: false,
                access: AccessNeeded::default(),
            };
            if let Some(a) = alias {
                crate::binder::cte_search::check_self_aliases(b, cr.frame, cr.cte_index, cr.recursive_self, &entry.alias, a)?;
                apply_column_aliases(b, &mut entry, a)?;
            }
            let item = register_entry(b, entry)?;
            if let FromItem::Range(rt) = &item {
                if cr.recursive_self {
                    crate::binder::cte_search::apply_hidden_star(b, cr.frame, cr.cte_index, *rt);
                } else {
                    // PG markTargetListOrigin RTE_CTE: everything but a self reference.
                    b.scope_mut()?.cte_origins.push((*rt, cr.columns.iter().map(|c| c.origin).collect()));
                }
            }
            return Ok(item);
        }

    if qn.schema.is_none() && qn.catalog.is_none() && !b.storing_definition
        && let Some(table) = crate::binder::plhook::transition_table(b.src, &qn.name) {
            let rel = b
                .env
                .snapshot()
                .relation(table.relation)
                .ok_or_else(|| PgError::internal(format!("table of transition table \"{}\" not found", qn.name)))?;
            let mut entry = relation_range_entry(b, rel, Some(alias_name.as_deref().unwrap_or(&qn.name)), false)?;
            entry.kind = RangeKind::Transition { name: qn.name.clone(), table };
            entry.access = AccessNeeded::default();
            if let Some(a) = alias {
                apply_column_aliases(b, &mut entry, a)?;
            }
            return register_entry(b, entry);
        }

    let env: &CatalogEnv = b.env;
    // `SELECT * FROM seq`: a sequence reads as a one-row relation (last_value, log_cnt, is_called).
    if let Ok(Some(pgarbor_catalog::snapshot::ClassRef::Sequence(seq_oid))) = env.lookup_class(qn.schema.as_deref(), &qn.name)
        && let Some(seq) = env.snapshot().sequence(seq_oid) {
            let schema = env
                .snapshot()
                .namespace(seq.namespace)
                .map(|n| n.name.clone())
                .ok_or_else(|| PgError::internal(format!("namespace of sequence \"{}\" not found", seq.name)))?;
            let columns = vec![
                RangeColumn { name: "last_value".to_string(), ty: TypeId::of(oids::INT8), dropped: false, mark: Default::default() },
                RangeColumn { name: "log_cnt".to_string(), ty: TypeId::of(oids::INT8), dropped: false, mark: Default::default() },
                RangeColumn { name: "is_called".to_string(), ty: TypeId::of(oids::BOOL), dropped: false, mark: Default::default() },
            ];
            let mut entry = RangeEntry {
                kind: RangeKind::Relation {
                    oid: seq_oid,
                    schema,
                    name: seq.name.clone(),
                    rel_kind: RelKind::Sequence,
                    only: false,
                    pseudo: None,
                    sample: None,
                },
                alias: alias_name.clone().unwrap_or_else(|| seq.name.clone()),
                columns,
                lateral: false,
                visible: true,
                written_alias: alias.is_some(),
                access: AccessNeeded { check_as: b.check_as, ..select_access() },
            };
            if let Some(a) = alias {
                apply_column_aliases(b, &mut entry, a)?;
            }
            return register_entry(b, entry);
        }
    // Naming a schema needs USAGE on it (PG `LookupExplicitNamespace`); a stored view or rule
    // was checked when it was defined.
    if let Some(schema) = qn.schema.as_deref()
        && b.expanding_views.is_empty() && b.check_as.is_none() {
            match env.namespace_for_use(schema) {
                Err(e) if e.sqlstate == SqlState::INSUFFICIENT_PRIVILEGE => return Err(at(e, pos)),
                _ => {}
            }
        }
    let rel = match env.resolve_relation(qn.schema.as_deref(), &qn.name) {
        Ok(rel) => rel,
        Err(e) if qn.schema.is_none() && qn.catalog.is_none() && cte::is_future_cte(b, &qn.name) => {
            // PG `errorMissingRTE`: a WITH item that cannot be referenced from here (forward or self reference).
            let e = e
                .with_detail(format!(
                    "There is a WITH item named \"{}\", but it cannot be referenced from this part of the query.",
                    qn.name
                ))
                .with_hint("Use WITH RECURSIVE, or re-order the WITH items to remove forward references.");
            return Err(at(e, pos));
        }
        Err(e) => return Err(at(e, pos)),
    };
    // Virtual system views (oid < FIRST_NORMAL_OID) are served by their vrel producer; their stored
    // definition is for pg_get_viewdef only (vrel/mod.rs). Expand `information_schema.column_udt_usage`
    // (oid 13376) from its stored PG 18.7 SQL view definition so planner PHVs preserve references to its
    // underlying base relations (e.g. `c.relname`).
    // Text that is only stored (a view's query, `keep_virtual_columns`) names the views it reads: they are expanded when
    // it is read, so making a view costs the same whatever is below it.
    const IS_COLUMN_UDT_USAGE: Oid = 13376;
    let stored_only = b.storing_definition || b.keep_virtual_columns;
    if rel.kind == RelKind::View && (!rel.is_virtual() || rel.oid == IS_COLUMN_UDT_USAGE) && !stored_only {
        return expand_view(b, rel, alias_name, alias, pos);
    }
    if rel.kind == RelKind::CompositeType {
        let e = PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("cannot open relation \"{}\"", qn.name))
            .with_detail("This operation is not supported for composite types.");
        return Err(at(e, pos));
    }
    let only = crate::names::is_only_marked(name, b.table_layout.as_ref());
    if !only {
        b.inherited.push(rel.oid);
    }
    let mut entry = relation_range_entry(b, rel, alias_name.as_deref(), only)?;
    entry.written_alias = alias.is_some() && !alias_name.as_deref().is_some_and(|a| b.env.stored_alias_is_generated(a));
    if let Some(a) = alias {
        apply_column_aliases(b, &mut entry, a)?;
    }
    // Row-level security: the table reads through its SELECT policies (binder::rls).
    // Stored text takes no policy: they apply when it is read.
    let entry = if stored_only { entry } else { crate::binder::rls::wrap_select(b, rel, entry)? };
    register_entry(b, entry)
}

/// Expand a view: re-parse its stored definition and bind it as a sub-select whose output names
/// are the view's column names (PG `ApplyRetrieveRule`, here at bind time).
fn expand_view(
    b: &mut Binder,
    rel: &Relation,
    alias_name: Option<String>,
    alias: Option<&TableAlias>,
    pos: Option<u32>,
) -> Result<FromItem> {
    let bound = bind_view_query(b, rel, pos)?;
    let mut columns = range_columns(&bound.output);
    if let Some(shape) = b.env.stored_shape(rel.oid) {
        for (attnum, column) in (1i16..).zip(columns.iter_mut()) {
            column.mark = column_mark(Some(&shape), attnum, false);
        }
    }
    let mut entry = RangeEntry {
        kind: RangeKind::Subquery { query: Box::new(bound) },
        alias: alias_name.unwrap_or_else(|| rel.name.clone()),
        columns,
        lateral: false,
        visible: true,
        written_alias: alias.is_some(),
        access: AccessNeeded { check_as: b.check_as, view: Some(rel.oid), ..select_access() },
    };
    if let Some(a) = alias {
        apply_column_aliases(b, &mut entry, a)?;
    }
    register_entry(b, entry)
}

/// Bind the stored definition of view `rel`; its output has the names of the view's columns.
pub(in crate::binder) fn bind_view_query(b: &mut Binder, rel: &Relation, pos: Option<u32>) -> Result<crate::ir::BoundQuery> {
    let view = rel
        .view
        .as_ref()
        .ok_or_else(|| PgError::internal(format!("view \"{}\" has no definition", rel.name)))?;
    if b.expanding_views.contains(&rel.oid) {
        let e = PgError::new(
            SqlState::INVALID_OBJECT_DEFINITION,
            format!("infinite recursion detected in rules for relation \"{}\"", rel.name),
        );
        return Err(at(e, pos));
    }
    // Inside another stored query (matview refresh), this view's names are its own dependencies.
    let _stored = b.env.enter_stored(&view.query.sql, &view.query.depends_on);
    let _casts = b.env.enter_stored_casts(&view.query);
    let raw = parser::parse_one(&view.query.sql).map_err(stored_text_error)?;
    let query: &Query = match raw.as_ast() {
        Some(Statement::Query(q)) => q,
        _ => {
            return Err(PgError::internal(format!(
                "stored definition of view \"{}\" is not a query",
                rel.name
            )))
        }
    };
    let names: Vec<String> = rel.columns.iter().filter(|c| !c.dropped).map(|c| c.name.clone()).collect();

    // A direct reference from the statement being bound (not one made while expanding another
    // view) is a Normal dependency on the view itself, as PG's rewriter records it. The base
    // relations the view expands to are reached transitively through that view.
    if b.expanding_views.is_empty() {
        let dep = pgarbor_catalog::ObjectAddress::new(pgarbor_catalog::ObjClass::Relation, rel.oid);
        if !b.deps.contains(&dep) {
            b.deps.push(dep);
        }
    }
    // Only a statement that would run the view is refused, not one that stores a reference to it.
    if !b.storing_definition {
        b.env.check_view_access(rel.oid, &rel.name)?;
    }
    if !b.views.contains(&rel.oid) {
        b.views.push(rel.oid);
    }
    b.expanding_views.push(rel.oid);
    // PG `setRuleCheckAsUser`: the view's relations are checked as its owner, unless it is
    // `security_invoker`, which checks them as the current user even below another view.
    let check_as = (!crate::binder::ddl_view::is_security_invoker(rel)).then_some(rel.owner);
    let depth = std::mem::take(&mut b.depth);
    let stored = std::sync::Arc::new(crate::source::SourceMap::new(&view.query.sql));
    let outer_src = b.stored_src.replace(stored);
    let outer_layout = std::mem::replace(&mut b.table_layout, raw.table_layout.clone());
    let bound = b
        .with_check_as(check_as, |b| b.in_stored_text(|b| select::bind_subselect(b, query, &names)))
        .map_err(stored_text_error);
    b.table_layout = outer_layout;
    b.depth = depth;
    b.stored_src = outer_src;
    b.expanding_views.pop();
    let mut bound = bound?;
    // PG reports a view as the owner of its columns: `markTargetListOrigin` takes the view relation
    // at parse time and does not drill down into it, so the origin is the view itself, not the
    // base column its definition reads.
    for (i, col) in bound.output.iter_mut().enumerate() {
        col.origin = Some(crate::ir::ColumnOrigin { table: rel.oid, attnum: i16::try_from(i + 1).unwrap_or(i16::MAX) });
    }
    Ok(bound)
}

/// A derived table: `(SELECT ...)`, `(VALUES ...)` or `LATERAL (...)`.
pub(super) fn bind_derived(b: &mut Binder, subquery: &Query, lateral: bool, alias: Option<&TableAlias>) -> Result<FromItem> {
    if is_plain_query(subquery)
        && let SetExpr::Values(values_body) = &*subquery.body {
            let bv = values::bind_values_body(b, values_body, None)?;
            let columns = range_columns(&values::values_output_columns(&bv, &[]));
            let alias_name = match alias {
                Some(a) => b.ident(&a.name),
                None => "*VALUES*".to_string(),
            };
            let mut entry = RangeEntry {
                kind: RangeKind::Values { values: bv },
                alias: alias_name,
                columns,
                lateral,
                visible: true,
                written_alias: false,
                access: AccessNeeded::default(),
            };
            if let Some(a) = alias {
                apply_column_aliases(b, &mut entry, a)?;
            }
            return register_derived(b, entry, alias.is_some());
        }
    let bq = select::bind_subselect(b, subquery, &[])?;
    let columns = range_columns(&bq.output);
    let one_column = alias.is_some_and(|a| a.name.quote_style == Some(crate::parser_sqljson::ONE_COLUMN_ALIAS));
    if one_column && columns.len() != 1 {
        return Err(diag::subquery_one_column(None));
    }
    let alias_name = match alias {
        Some(a) => b.ident(&a.name),
        None => "unnamed_subquery".to_string(),
    };
    let mut entry = RangeEntry {
        kind: RangeKind::Subquery { query: Box::new(bq) },
        alias: alias_name,
        columns,
        lateral,
        visible: true,
        written_alias: false,
        access: AccessNeeded::default(),
    };
    if let Some(a) = alias {
        crate::binder::cte_search::check_wrapper_columns(b, &entry.alias, entry.columns.len(), a.columns.len())?;
        apply_column_aliases(b, &mut entry, a)?;
    }
    register_derived(b, entry, alias.is_some())
}

/// Register a sub-select or VALUES item. Without an alias it has no name to refer to or to clash
/// with (PG `addRangeTableEntryForSubquery`).
fn register_derived(b: &mut Binder, entry: RangeEntry, named: bool) -> Result<FromItem> {
    if named {
        return register_entry(b, entry);
    }
    // Nor can a locking clause name it, whatever name it is printed under.
    let entry = RangeEntry { visible: false, ..entry };
    let rt = scope::add_range_entry(b, entry)?;
    scope::add_namespace_for_range(b, rt, false, true)?;
    if let Some(ns) = b.scope_mut()?.namespace.last_mut() {
        ns.lateral_ok = true;
        ns.lateral_only = false;
    }
    Ok(FromItem::Range(rt))
}

/// A `TABLESAMPLE` clause as carried by the parser's marker table hints.
pub(super) struct SampleClause<'a> {
    method: &'a Function,
    repeatable: Option<&'a Function>,
}

pub(super) fn tablesample_hints<'a>(b: &Binder, hints: &'a [Expr]) -> Option<SampleClause<'a>> {
    use crate::table_layout::SyntaxMarker;
    let marked = |e: &Expr, want: SyntaxMarker| {
        matches!(e, Expr::Function(f) if f.name.0.first().and_then(|p| p.as_ident()).is_some_and(|i| b.syntax_marker(i.span) == Some(&want)))
    };
    match hints {
        [m @ Expr::Function(method), rest @ ..] if marked(m, SyntaxMarker::Tablesample) => {
            let repeatable = match rest {
                [] => None,
                [r @ Expr::Function(f)] if marked(r, SyntaxMarker::Repeatable) => Some(f),
                _ => return None,
            };
            Some(SampleClause { method, repeatable })
        }
        _ => None,
    }
}

/// The plain expression list of a marker call (PG `expr_list`).
fn sample_args(f: &Function) -> Result<Vec<&Expr>> {
    let bad = || diag::syntax_error_near("(", None);
    match &f.args {
        FunctionArguments::List(l) if l.duplicate_treatment.is_none() && l.clauses.is_empty() => l
            .args
            .iter()
            .map(|a| match a {
                FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Ok(e),
                _ => Err(bad()),
            })
            .collect(),
        _ => Err(bad()),
    }
}

/// The table of a range entry, which row security may have put into a sub-select. The planner takes it out again
/// (`secured_table`), so what is stored there belongs to the level of `entry` itself.
fn sampled_table(entry: &mut RangeEntry) -> Option<&mut RangeKind> {
    if !entry.access.rls_wrapper {
        return Some(&mut entry.kind);
    }
    let RangeKind::Subquery { query } = &mut entry.kind else { return None };
    let QueryBody::Select(sel) = &mut query.body else { return None };
    sel.range_table.first_mut().map(|table| &mut table.kind)
}

/// PG `transformRangeTableSample`: check the relation kind, the method and the argument count, then
/// bind the arguments, which see no other item of this FROM level.
pub(super) fn bind_tablesample(b: &mut Binder, item: &FromItem, rel_pos: Option<u32>, clause: SampleClause<'_>) -> Result<()> {
    let wrong_object = || {
        at(
            PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                "TABLESAMPLE clause can only be applied to tables and materialized views",
            ),
            rel_pos,
        )
    };
    let FromItem::Range(rt) = item else { return Err(wrong_object()) };
    let index = (*rt as usize).checked_sub(1).ok_or_else(|| PgError::internal("invalid range table index"))?;
    match b.scope_mut()?.range_table.get_mut(index).and_then(sampled_table) {
        Some(RangeKind::Relation {
            rel_kind: RelKind::Table | RelKind::MatView | RelKind::PartitionedTable, ..
        }) => {}
        _ => return Err(wrong_object()),
    }

    let names = &clause.method.name.0[1..];
    let method_pos = names.first().and_then(|p| p.as_ident()).and_then(|i| b.pos(&ObjectName(vec![ObjectNamePart::Identifier(i.clone())])));
    let parts: Vec<String> = names.iter().filter_map(|p| p.as_ident()).map(|i| b.ident(i)).collect();
    let (method, arg_type) = match parts.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["bernoulli"] | ["pg_catalog", "bernoulli"] => (SampleMethod::Bernoulli, TypeId::of(oids::FLOAT4)),
        ["system"] | ["pg_catalog", "system"] => (SampleMethod::System, TypeId::of(oids::FLOAT4)),
        other => {
            // Check installed `tsm_system_rows` / `tsm_system_time` extension handlers.
            let (target_schema, target_name) = match other {
                [name] => (None, *name),
                [schema, name] => (Some(*schema), *name),
                _ => {
                    return Err(at(
                        PgError::new(SqlState::UNDEFINED_OBJECT, format!("tablesample method {} does not exist", parts.join("."))),
                        method_pos,
                    ));
                }
            };
            let snap = b.env.snapshot();
            let handler_sym = b.env.path().effective_for_relations.iter().find_map(|ns_oid| {
                let ns_match = match target_schema {
                    Some(s) => snap.namespace(*ns_oid).is_some_and(|n| n.name == s),
                    None => true,
                };
                if !ns_match {
                    return None;
                }
                snap.functions_in_namespace(*ns_oid, target_name).into_iter().find_map(|f| {
                    if matches!(f.body.as_str(), "tsm_system_rows_handler" | "tsm_system_time_handler") {
                        Some(f.body.as_str())
                    } else {
                        None
                    }
                })
            });
            let Some(sym) = handler_sym else {
                return Err(at(
                    PgError::new(SqlState::UNDEFINED_OBJECT, format!("tablesample method {} does not exist", parts.join("."))),
                    method_pos,
                ));
            };
            if clause.repeatable.is_some() {
                return Err(at(
                    PgError::new(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        format!("tablesample method {} does not support REPEATABLE", parts.join(".")),
                    ),
                    method_pos,
                ));
            }
            if sym == "tsm_system_rows_handler" {
                (SampleMethod::SystemRows, TypeId::of(oids::INT8))
            } else {
                (SampleMethod::SystemTime, TypeId::of(oids::FLOAT8))
            }
        }
    };
    let args = sample_args(clause.method)?;
    let [percent] = args.as_slice() else {
        return Err(at(
            PgError::new(
                SqlState::INVALID_TABLESAMPLE_ARGUMENT,
                format!("tablesample method {} requires 1 argument, not {}", method.name(), args.len()),
            ),
            method_pos,
        ));
    };
    let seed = match clause.repeatable.map(sample_args).transpose()?.as_deref() {
        None => None,
        Some([e]) => Some(*e),
        Some(_) => return Err(diag::syntax_error_near(",", None)),
    };

    let (base, saved) = hide_earlier_items(b)?;
    // A LATERAL subquery could see the items before this relation, so errors suggest it.
    let hint_base = b.lateral_hint_items.len();
    let level = b.scopes.len() - 1;
    let earlier = saved.len().saturating_sub(1);
    b.lateral_hint_items.extend(
        saved.iter().take(earlier).enumerate().filter_map(|(offset, &(only, ok))| (!only || ok).then_some((level, base + offset))),
    );
    let bound = (|| {
        let arg = expr::bind_arg(b, percent, ExprCtx::function_in_from())?;
        let percent = coerce::coerce_to_specific(b, &arg, arg_type, "TABLESAMPLE")?;
        let repeatable = match seed {
            Some(e) => {
                let arg = expr::bind_arg(b, e, ExprCtx::function_in_from())?;
                Some(coerce::coerce_to_specific(b, &arg, TypeId::of(oids::FLOAT8), "REPEATABLE")?)
            }
            None => None,
        };
        Ok::<_, PgError>(TableSample { method, percent, repeatable })
    })();
    b.lateral_hint_items.truncate(hint_base);
    for (item, (only, ok)) in b.scope_mut()?.namespace.iter_mut().skip(base).zip(saved) {
        item.lateral_only = only;
        item.lateral_ok = ok;
    }
    let bound = bound?;
    if let Some(RangeKind::Relation { sample, .. }) = b.scope_mut()?.range_table.get_mut(index).and_then(sampled_table) {
        *sample = Some(Box::new(bound));
    }
    Ok(())
}
