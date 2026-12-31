//! CREATE / ALTER / DROP / COMMENT ON RULE binding. PG references: `rewriteDefine.c` (`DefineRule`,
//! `DefineQueryRewrite`, `checkRuleResultList`), `parse_utilcmd.c` (`transformRuleStmt`).
//!
//! A rule's condition and actions are bound one query level below a level holding the OLD and NEW rows
//! (range entries 1 and 2), then stored as deparsed text: once as `pg_get_ruledef` prints it and once
//! fully qualified, which is what the rewriter (`rule_rewrite`) binds again.
use pgarbor_catalog::ddl::rule::{missing_rule, RETURN_RULE};
use pgarbor_catalog::model::{RelKind, Relation, Rule};
use pgarbor_catalog::search_path::SearchPath;
use pgarbor_catalog::{CatalogEnv, ObjClass, ObjectAddress, StoredExpr};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use sqlparser::ast::{Ident, ObjectName, SelectItem, SetExpr, Statement};

use super::context::{BindContext, Binder, ExprCtx};
use super::expr::bind_boolean;
use super::from::relation_range_entry;
use super::rule_rewrite::{bind_levels, Levels};
use super::rule_walk;
use super::scope::{add_namespace_for_range, add_range_entry, QueryScope, ScopeKind};
use super::select::bind_subselect;
use crate::deparse::query::{deparse_expr_avoiding, deparse_rule_action, deparse_viewdef, query_dependencies};
use crate::deparse::{DeparseCtx, DeparseOptions, RangeColumns};
use crate::ir::{
    BoundExpr, BoundQuery, BoundSelect, BoundStatement, ExprKind, InsertSource, QueryBody, RangeEntry, RangeKind,
    RuleStmt, TargetEntry,
};
use crate::ir::CteBody;
use crate::nesting;
use crate::parser::{self, parse, parse_expr_text, Parsed};
use crate::rule_syntax::{RuleEvent, RuleSyntax};

/// Range-table index of the OLD row in the level above a rule's condition and actions.
pub const OLD_RT: u32 = 1;
/// Range-table index of the NEW row.
pub const NEW_RT: u32 = 2;

fn invalid_definition(message: impl Into<String>) -> PgError {
    PgError::new(SqlState::INVALID_OBJECT_DEFINITION, message)
}

fn unsupported_definition(message: &str) -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, message)
}

fn relation(b: &mut Binder, name: &ObjectName) -> Result<Relation> {
    let qn = b.qual(name)?;
    Ok(b.env.resolve_relation(qn.schema.as_deref(), &qn.name)?.clone())
}

/// Push the level holding the OLD and NEW rows of `rel`, referenced only by qualified names.
fn push_old_new(b: &mut Binder, rel: &Relation, bare_columns_of: Option<RuleEvent>) -> Result<()> {
    b.scopes.push(QueryScope::new(ScopeKind::Select));
    for name in ["old", "new"] {
        let entry = relation_range_entry(b, rel, Some(name), false)?;
        let idx = add_range_entry(b, entry)?;
        let bare = match bare_columns_of {
            Some(RuleEvent::Insert) => name == "new",
            Some(RuleEvent::Delete | RuleEvent::Select) => name == "old",
            Some(RuleEvent::Update) => true,
            None => false,
        };
        add_namespace_for_range(b, idx, true, bare)?;
    }
    Ok(())
}

/// Which of OLD and NEW a condition or action refers to.
#[derive(Default)]
struct RowUse {
    old: bool,
    new: bool,
}

impl RowUse {
    /// `level` is the depth of the OLD/NEW level relative to the walked tree's root.
    fn note(&mut self, e: &BoundExpr, depth: u32, level: u32) {
        if let ExprKind::Column(c) = &e.kind
            && c.levels_up == depth + level {
                self.old |= c.rt_index == OLD_RT;
                self.new |= c.rt_index == NEW_RT;
            }
    }

    fn check(&self, event: RuleEvent) -> Result<()> {
        if event == RuleEvent::Insert && self.old {
            return Err(invalid_definition("ON INSERT rule cannot use OLD"));
        }
        if event == RuleEvent::Delete && self.new {
            return Err(invalid_definition("ON DELETE rule cannot use NEW"));
        }
        Ok(())
    }
}

/// A rule condition or action bound below the OLD/NEW level.
pub struct BoundPart<T> {
    pub bound: T,
    /// The range table of the OLD/NEW level.
    pub rows: Vec<RangeEntry>,
    pub notices: Vec<PgError>,
}

/// Bind the padded condition text of a rule on `rel`: its references to OLD and NEW are at
/// `levels_up = 0`.
pub fn bind_qual(ctx: &BindContext, rel: &Relation, event: Option<RuleEvent>, text: &str) -> Result<BoundPart<BoundExpr>> {
    // The padding in front of the condition leaves room for the keyword without moving a position.
    // A select list item ends at `old.*`, so a condition holding one is parsed as a parenthesised
    // expression, where operators may follow it.
    let (keyword, close) = if text.contains(".*") { ("SELECT (", "\n)") } else { ("SELECT ", "") };
    let mut sql = text.to_string();
    let width = keyword.len();
    let room = sql.char_indices().nth(width).map(|(i, _)| i).filter(|_| sql.chars().take(width).all(char::is_whitespace));
    match room {
        Some(end) => sql.replace_range(..end, keyword),
        None => sql = format!("{keyword}{sql}"),
    }
    sql.push_str(close);
    let raw = parser::parse_one(&sql)?;
    let expr = match raw.as_ast() {
        Some(Statement::Query(q)) => match q.body.as_ref() {
            SetExpr::Select(s) => match s.projection.as_slice() {
                [SelectItem::UnnamedExpr(e)] if s.from.is_empty() && s.selection.is_none() => match e {
                    sqlparser::ast::Expr::Nested(inner) if !close.is_empty() => Some(inner.as_ref().clone()),
                    e => Some(e.clone()),
                },
                _ => None,
            },
            _ => None,
        },
        _ => None,
    };
    let expr = expr.ok_or_else(|| PgError::new(SqlState::SYNTAX_ERROR, "syntax error in rule WHERE condition"))?;
    let mut b = Binder::new(ctx, &raw.source);
    b.table_layout = raw.table_layout.clone();
    b.check_as = Some(rel.owner);
    // Unqualified columns in the condition resolve against the rows the event has.
    push_old_new(&mut b, rel, event)?;
    let bound = bind_boolean(&mut b, &expr, ExprCtx::where_(), "WHERE");
    let scope = b.scopes.pop().ok_or_else(|| PgError::internal("rule condition scope missing"))?;
    Ok(BoundPart { bound: bound?, rows: scope.range_table, notices: b.notices })
}

/// PG 18.7 `gram.y:11011-11017` (`RuleActionStmt`): only SELECT, INSERT, UPDATE, DELETE, and NOTIFY
/// are grammatically valid rule actions; anything else raises 42601 at the first token.
fn invalid_rule_action(text: &str, src: &crate::source::SourceMap) -> PgError {
    use sqlparser::tokenizer::{Token, Tokenizer};
    if let Ok(toks) = Tokenizer::new(&sqlparser::dialect::PostgreSqlDialect {}, text).tokenize_with_location() {
        let Some(tok) = toks.into_iter().find(|t| !matches!(t.token, Token::Whitespace(_) | Token::EOF)) else {
            return crate::diag::syntax_error_eof(src.end_pos());
        };
        let near = match (src.byte_offset(tok.span.start), src.byte_offset(tok.span.end)) {
            (Some(s), Some(e)) => src.slice(s, e).to_string(),
            _ => tok.token.to_string(),
        };
        return crate::diag::syntax_error_near(&near, src.char_pos(tok.span.start));
    }
    let trimmed = text.trim_start();
    let Some(tok) = trimmed.split_whitespace().next() else { return crate::diag::syntax_error_eof(src.end_pos()) };
    let pos = u32::try_from(text[..text.len() - trimmed.len()].chars().count().saturating_add(1)).ok();
    crate::diag::syntax_error_near(tok, pos)
}

/// Bind the padded text of one action of a rule on `rel`: its references to OLD and NEW point one level
/// above the statement. `storing`: the action is bound to be stored as text, so it keeps naming the views it
/// names; their own rules, quals and check options apply when it runs.
pub(super) fn bind_action(ctx: &BindContext, rel: &Relation, text: &str, storing: bool) -> Result<BoundPart<Levels>> {
    let raw = parser::parse_one(text)?;
    let mut b = Binder::new(ctx, &raw.source);
    b.identity_groups = raw.identity_groups.iter().cloned().collect();
    b.overriding = raw.overriding;
    b.table_layout = raw.table_layout.clone();
    b.check_as = Some(rel.owner);
    b.storing_definition = storing;
    let ast = match &raw.parsed {
        Parsed::Ast(ast)
            if matches!(
                ast.as_ref(),
                Statement::Query(_) | Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::NOTIFY { .. }
            ) => ast,
        Parsed::Ast(_) | Parsed::Extra(_) => return Err(invalid_rule_action(text, &raw.source)),
    };
    let mut rows = Vec::new();
    let bound = bind_levels(&mut b, |b| {
        push_old_new(b, rel, None)?;
        let bound = super::dispatch::bind_inner_statement(b, ast, false);
        let scope = b.scopes.pop().ok_or_else(|| PgError::internal("rule action scope missing"))?;
        rows = scope.range_table;
        bound
    })?;
    if b.params.max_referenced > 0 {
        return Err(crate::diag::no_such_parameter(b.params.max_referenced, None));
    }
    match &bound.stmt {
        BoundStatement::Query(_)
        | BoundStatement::Insert(_)
        | BoundStatement::Update(_)
        | BoundStatement::Delete(_)
        | BoundStatement::Notify { .. } => {}
        BoundStatement::Merge(_) => {
            // `WITH ... MERGE` parses as `Statement::Query` in sqlparser; point 42601 at `MERGE`.
            let pos = text.to_ascii_uppercase().find("MERGE").and_then(|i| u32::try_from(text[..i].chars().count() + 1).ok());
            return Err(crate::diag::syntax_error_near("MERGE", pos));
        }
        _ => return Err(invalid_rule_action(text, &raw.source)),
    }
    // PG transformSetOperationTree: a member of a set operation cannot refer to OLD or NEW, which
    // belong to the action's own query level.
    if matches!(&bound.stmt, BoundStatement::Query(q) if matches!(q.body, QueryBody::SetOp(_))) {
        let mut probe = bound.stmt.clone();
        let mut refers = false;
        rule_walk::walk_stmt(&mut probe, 0, &mut |e, depth| {
            refers |= matches!(&e.kind, ExprKind::Column(c) if c.levels_up > depth && (c.rt_index == OLD_RT || c.rt_index == NEW_RT));
            Ok(refers)
        })?;
        if refers {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                "UNION/INTERSECT/EXCEPT member statement cannot refer to other relations of same query level",
            ));
        }
    }
    Ok(BoundPart { bound, rows, notices: b.notices })
}

fn returning(stmt: &BoundStatement) -> &[TargetEntry] {
    match stmt {
        BoundStatement::Insert(i) => &i.returning,
        BoundStatement::Update(u) => &u.returning,
        BoundStatement::Delete(d) => &d.returning,
        _ => &[],
    }
}

/// `ev_qual` / `ev_action` RETURNING rules of `DefineQueryRewrite`.
fn check_returning(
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
fn check_result_list<'a>(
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
fn dependencies(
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
        super::type_usage::require_in_query(env, &q, &[])?;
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
        super::type_usage::require_in_query(env, &q, &[])?;
        add(query_dependencies(env, &q)?.into_iter().filter(|d| d.class != ObjClass::Rewrite).collect());
    }
    Ok(deps)
}

fn deparse_qual(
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
fn check_with_queries(actions: &mut [BoundStatement]) -> Result<()> {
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

/// Bind one rule command.
pub fn bind_rule(b: &mut Binder, rule: &RuleSyntax) -> Result<BoundStatement> {
    match rule {
        RuleSyntax::Create { or_replace, name, event, table, qual, instead, actions } => {
            bind_create(
                b,
                CreateRule {
                    or_replace: *or_replace,
                    name,
                    event: *event,
                    table,
                    qual: qual.as_deref(),
                    instead: *instead,
                    actions,
                },
            )
        }
        RuleSyntax::Rename { name, table, new_name } => {
            let rel = relation(b, table)?;
            Ok(BoundStatement::Rule(Box::new(RuleStmt::Rename {
                table: rel.oid,
                name: b.ident(name),
                new_name: b.ident(new_name),
            })))
        }
        RuleSyntax::Drop { if_exists, name, table } => {
            let name = b.ident(name);
            let schema = b.qual(table)?.schema;
            if let Some(schema) = schema.filter(|s| b.env.namespace_oid(s).is_err()) {
                let message = format!("schema \"{schema}\" does not exist");
                if *if_exists {
                    let notices = vec![PgError::notice(format!("{message}, skipping"))];
                    return Ok(BoundStatement::Noop { tag: "DROP RULE".to_string(), notices });
                }
                return Err(PgError::new(SqlState::INVALID_SCHEMA_NAME, message));
            }
            match relation(b, table) {
                Ok(rel) => Ok(BoundStatement::Rule(Box::new(RuleStmt::Drop { table: rel.oid, name, if_exists: *if_exists }))),
                Err(e) if *if_exists && (e.sqlstate == SqlState::UNDEFINED_TABLE || e.sqlstate == SqlState::INVALID_SCHEMA_NAME) => {
                    Ok(BoundStatement::Noop { tag: "DROP RULE".to_string(), notices: vec![PgError::notice(format!("{}, skipping", e.message))] })
                }
                Err(e) => Err(e),
            }
        }
        RuleSyntax::Comment { name, table, comment } => {
            let rel = relation(b, table)?;
            let name = b.ident(name);
            let oid = if rel.kind == RelKind::View && name == RETURN_RULE {
                Some(rel.oid)
            } else {
                rel.rules.iter().find(|r| r.name == name).map(|r| r.oid)
            };
            let oid = oid.ok_or_else(|| missing_rule(&name, &rel.name))?;
            Ok(BoundStatement::Comment {
                addr: ObjectAddress::new(ObjClass::Rewrite, oid),
                text: comment.clone().filter(|c| !c.is_empty()),
            })
        }
    }
}

struct CreateRule<'a> {
    or_replace: bool,
    name: &'a Ident,
    event: RuleEvent,
    table: &'a ObjectName,
    qual: Option<&'a str>,
    instead: bool,
    actions: &'a [String],
}

fn bind_create(b: &mut Binder, spec: CreateRule<'_>) -> Result<BoundStatement> {
    let CreateRule { or_replace, name, event, table, qual, instead, actions } = spec;
    let rel = relation(b, table)?;
    let name = b.ident(name);
    if event == RuleEvent::Select {
        return bind_select_rule(b, or_replace, &name, &rel, qual.is_some(), instead, actions);
    }
    if rel.kind == RelKind::View && name == RETURN_RULE {
        return Err(invalid_definition(format!("non-view rule for \"{}\" must not be named \"_RETURN\"", rel.name)));
    }
    let mut use_of = RowUse::default();
    let mut rows: Vec<RangeEntry> = Vec::new();
    let mut bound_actions = Vec::with_capacity(actions.len());
    for text in actions {
        let mut part = bind_action(b.ctx, &rel, text, true)?;
        b.notices.append(&mut part.notices);
        rule_walk::walk_stmt(&mut part.bound.stmt, 0, &mut |e, depth| {
            use_of.note(e, depth, 1);
            Ok(false)
        })?;
        rows = part.rows;
        bound_actions.push(part.bound.stmt);
    }
    let bound_qual = match qual {
        Some(text) => {
            let mut part = bind_qual(b.ctx, &rel, Some(event), text)?;
            b.notices.append(&mut part.notices);
            rule_walk::walk_expr(&mut part.bound, 0, &mut |e, depth| {
                use_of.note(e, depth, 0);
                Ok(false)
            })?;
            rows = part.rows;
            Some(part.bound)
        }
        None => None,
    };
    use_of.check(event)?;
    check_with_queries(&mut bound_actions)?;
    if bound_qual.is_some() && bound_actions.iter().any(|a| matches!(a, BoundStatement::Notify { .. })) {
        return Err(invalid_definition(
            "rules with WHERE conditions can only have SELECT, INSERT, UPDATE, or DELETE actions",
        ));
    }
    check_returning(b, &rel, &bound_actions, bound_qual.is_some(), instead)?;

    if rows.is_empty() {
        rows = vec![relation_range_entry(b, &rel, Some("old"), false)?, relation_range_entry(b, &rel, Some("new"), false)?];
    }
    let row_names: Vec<String> = rel.columns.iter().map(|c| c.name.clone()).collect();
    let qualified = b.env.with_current_user(b.env.current_user(), &SearchPath { items: Vec::new() })?;
    let mut stored = Rule {
        oid: 0,
        name,
        event: event.code(),
        instead,
        enabled: b'O',
        qual: None,
        actions: Vec::with_capacity(bound_actions.len()),
        exec_qual: None,
        exec_actions: Vec::with_capacity(bound_actions.len()),
        depends_on: dependencies(b.env, &rows, bound_qual.as_ref(), &bound_actions)?,
    };
    if let Some(q) = &bound_qual {
        stored.qual = Some(deparse_qual(b.env, &row_names, &bound_actions, q, DeparseOptions::default())?);
        stored.exec_qual = Some(deparse_qual(&qualified, &row_names, &bound_actions, q, DeparseOptions::default())?);
    }
    for action in &bound_actions {
        let io = pgarbor_types::IoConfig::default();
        stored.actions.push(nesting::readable(deparse_rule_action(b.env, action, &row_names, DeparseOptions::default(), &io)?, parse)?);
        stored.exec_actions.push(nesting::readable(deparse_rule_action(&qualified, action, &row_names, DeparseOptions::default(), &io)?, parse)?);
    }
    Ok(BoundStatement::Rule(Box::new(RuleStmt::Create { table: rel.oid, rule: Box::new(stored), or_replace })))
}

fn bind_select_rule(
    b: &mut Binder,
    or_replace: bool,
    name: &str,
    rel: &Relation,
    conditional: bool,
    instead: bool,
    actions: &[String],
) -> Result<BoundStatement> {
    if rel.kind != RelKind::View {
        return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("relation \"{}\" cannot have ON SELECT rules", rel.name))
            .with_detail(format!("This operation is not supported for {}.", match rel.kind {
                RelKind::MatView => "materialized views",
                RelKind::PartitionedTable => "partitioned tables",
                _ => "tables",
            })));
    }
    if actions.is_empty() {
        return Err(unsupported_definition("INSTEAD NOTHING rules on SELECT are not implemented")
            .with_hint("Use views instead."));
    }
    if actions.len() > 1 {
        return Err(unsupported_definition("multiple actions for rules on SELECT are not implemented"));
    }
    let not_instead_select = || unsupported_definition("rules on SELECT must have action INSTEAD SELECT");
    let raw = parser::parse_one(&actions[0])?;
    let query = match raw.as_ast() {
        Some(Statement::Query(q)) if instead => q.clone(),
        _ => return Err(not_instead_select()),
    };
    if conditional {
        return Err(unsupported_definition("event qualifications are not implemented for rules on SELECT"));
    }
    if name != RETURN_RULE {
        return Err(invalid_definition(format!("view rule for \"{}\" must be named \"_RETURN\"", rel.name)));
    }
    let mark = b.deps.len();
    let mut sub = Binder::new(b.ctx, &raw.source);
    sub.table_layout = raw.table_layout.clone();
    let mut bq = bind_subselect(&mut sub, &query, &[])?;
    b.notices.append(&mut sub.notices);
    check_result_list(b, rel, bq.output.iter().map(|c| (c.name.as_str(), c.ty)), true)?;
    let names: Vec<String> = bq.output.iter().map(|c| c.name.clone()).collect();
    for (out, name) in bq.output.iter_mut().zip(&names) {
        out.name.clone_from(name);
    }
    let sql = nesting::readable(deparse_viewdef(b.env, &bq, &names, DeparseOptions::default(), &pgarbor_types::IoConfig::default())?, parse)?;
    super::type_usage::require_in_query(b.env, &bq, &[])?;
    let mut depends_on = query_dependencies(b.env, &bq)?;
    for dep in sub.deps.split_off(mark.min(sub.deps.len())) {
        if !depends_on.contains(&dep) {
            depends_on.push(dep);
        }
    }
    let mut stored = StoredExpr::new(sql);
    stored.depends_on = depends_on;
    Ok(BoundStatement::Rule(Box::new(RuleStmt::ReplaceViewQuery { view: rel.oid, query: stored, or_replace })))
}

#[cfg(test)]
#[path = "rule_ddl_tests.rs"]
mod tests;
