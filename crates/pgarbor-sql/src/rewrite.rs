//! The catalog's `ExprRewriter`: re-deparse stored expressions after a rename (SQL-45, sonnet).
//! Implements amendment `pgarbor-catalog-04-sql-expression-rewriter`.
//!
//! PostgreSQL stores parsed trees, so `ALTER TABLE t RENAME b TO bb` leaves `pg_get_constraintdef`
//! printing `CHECK ((bb <> ''::text))` for free. PGArbor stores canonical TEXT, so every stored
//! expression whose `depends_on` mentions the renamed object must be re-deparsed.
//!
//! [`SqlExprRewriter`] implements `pgarbor_catalog::ddl::spec::ExprRewriter`:
//! `rewrite(expr, change, env)`:
//! 1. Decide whether `expr.sql` is an EXPRESSION or a VIEW QUERY (`expr.sql` starts with `" SELECT"` /
//!    `" VALUES"` / `" WITH"`, i.e. begins with a space + keyword and ends with `;`).
//! 2. Parse the OLD text (`parser::parse_expr_text` or `parse_one`).
//! 3. Rename-aware re-binding: bind the parsed text against a catalog view in which the change is
//!    ALREADY applied (`env` is the snapshot AFTER the rename, per the trait docs) — except that the old
//!    text still contains the OLD names, so first rewrite the AST: for `NameChange::Column{table, attnum,
//!    old, new}` replace column identifiers `old` that resolve to that column; for
//!    `Relation{oid, old, new}` replace relation names in `FROM` and in `regclass` string literals
//!    (`'old_seq'::regclass` -> `'new_seq'::regclass`, schema-qualified as the deparser would print);
//!    for `RelationSchema` / `Schema` re-qualify; for `Type`/`Function` replace names in casts / calls.
//!    The robust way: bind the OLD text with name resolution done through OIDs recorded in
//!    `depends_on` (rebind with a binder whose name lookup maps old names to the renamed objects), then
//!    deparse the bound tree with the NEW names (the deparser reads names from the catalog snapshot, so
//!    it prints new names automatically). Implement it that way: `binder::stored::bind_stored_expr_with_
//!    aliases` semantics = bind with an environment overlay `{old name -> oid}`.
//! 4. `deparse_expr` / `deparse_viewdef` -> new `sql`; `bound` stays `None`; `depends_on` unchanged
//!    (names are not part of dependencies).
//!
//! Oracle fixtures: after `ALTER TABLE t RENAME b TO bb`: `pg_get_constraintdef` -> `CHECK ((bb <> ''::text))`;
//! view `SELECT a, b AS b FROM t` -> ` SELECT a,\n    bb AS b\n   FROM t;` (output alias keeps the OLD
//! view column name `b` — the view's own column is not renamed); after `ALTER SEQUENCE s RENAME TO s2`:
//! default `nextval('s2'::regclass)`.
//!
//! ## How this implementation realises the design
//! * **No-op fast path.** The object's name (the old name, or the relation's current name for
//!   `RelationSchema`) must occur in the text, raw or with `"` doubled. Otherwise the text is returned
//!   unchanged (acceptance: an expression not mentioning the object is returned unchanged).
//! * **Name rewriting is token-level.** The `sqlparser` visitor API is not enabled in this workspace
//!   (`sqlparser` is built without the `visitor` feature), so the rewrite works on the tokenizer's output
//!   and splices the ORIGINAL source bytes back together, replacing only the tokens that change. Every
//!   other byte, including string literal escapes, is preserved.
//! * **Expressions** (CHECK, DEFAULT, index and generation expressions): `Column` changes are applied
//!   through an overlay. The binder scope is built from the post-change columns, but the changed column
//!   is named with its OLD name, so the old text binds to the same attnum. The deparser then prints the
//!   NEW name. Relation, schema, type and function names are rewritten at the token level, and
//!   `regclass` string literals are re-qualified. Owner-table detection is described on [`owner_table`].
//! * **View queries, policy conditions and SQL-standard routine bodies** after a relation or column was
//!   renamed or moved are bound in the catalog as it was before the change and printed with the names of the
//!   one after it ([`reprint`]): only that way does each name keep its object when the new name is also
//!   used elsewhere in the query. The view's column names come from its relation, so `bb AS b` keeps the
//!   old name.
//! * After a schema, type or function change those texts are rewritten at the token level, re-parsed and bound.
//!   The view's column names then come from the OLD text's projection list.
//! * **Text of older versions** is brought up to date by [`qualify_stored_definitions`].
use pgarbor_catalog::ddl::spec::{ExprRewriter, NameChange};
use pgarbor_catalog::model::{Function, Relation, Rule};
use pgarbor_catalog::snapshot::CatalogSnapshot;
use pgarbor_catalog::{CatalogEnv, ObjClass, ObjectAddress, StoredExpr};
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_types::context::IoConfig;
use pgarbor_types::text::format::quote_identifier;
use pgarbor_types::TypeId;
use sqlparser::ast::{Expr, ObjectNamePart, Query, SelectItem, SetExpr, Statement};
use sqlparser::tokenizer::Token;

#[path = "rewrite_tokens.rs"]
mod rewrite_tokens;
use rewrite_tokens::{apply_common_rules, at, lex, regclass_value, word_of};
#[cfg(test)]
use rewrite_tokens::split_qualified;

use crate::binder::context::{BindContext, BindSession, Binder, ExprCtx};
use crate::binder::ddl_policy::policy_ctx;
use crate::binder::ddl_trigger::reprint_condition;
use crate::binder::expr::bind_expr;
use crate::binder::routine::reprint_body;
use crate::binder::rule_ddl::reprint_rule;
use crate::binder::select::bind_subselect;
use crate::binder::stored::{bind_stored_expr, row_type_of, store_again, table_row_scope};
use crate::deparse::expr::deparse_expr;
use crate::deparse::query::{deparse_stored_viewdef, deparse_viewdef};
use crate::deparse::{DeparseCtx, DeparseOptions, TableColumns};
use crate::parser::{parse_one, Parsed};
use crate::source::SourceMap;

/// The rewriter handed to `CatalogTxn::rename_*` / `set_*_schema`.
// CONTRACT
#[derive(Clone, Copy, Debug, Default)]
pub struct SqlExprRewriter;

impl ExprRewriter for SqlExprRewriter {
    fn rewrite(&self, expr: &StoredExpr, change: &NameChange, env: &CatalogEnv) -> Result<StoredExpr> {
        rewrite_stored_expr(expr, change, env)
    }

    fn rewrite_query(&self, owner: Oid, expr: &StoredExpr, old: &CatalogEnv, new: &CatalogEnv) -> Result<StoredExpr> {
        let printed = reprint(owner, expr, old, new, false)?;
        let shapes = new.shapes_of_reprinted(&expr.shapes);
        Ok(StoredExpr { sql: printed.sql, bound: None, shapes, generated_aliases: printed.generated_aliases, ..expr.clone() })
    }

    fn rewrite_routine_body(
        &self,
        function: &Function,
        body: &StoredExpr,
        old: &CatalogEnv,
        new: &CatalogEnv,
    ) -> Result<StoredExpr> {
        let names = stored_names(old, &body.sql, &body.depends_on);
        let _casts = names.enter_stored_casts(body);
        // The rewritten text is stored: canonical I/O settings, as in `store_expr_as`.
        let io = IoConfig::default();
        let sql = with_binder(&names, &body.sql, |b| reprint_body(b, new, function, body, &io))?;
        Ok(StoredExpr { sql, bound: None, shapes: new.shapes_of_reprinted(&body.shapes), ..body.clone() })
    }

    fn rewrite_trigger_condition(&self, expr: &StoredExpr, change: &NameChange, env: &CatalogEnv) -> Result<StoredExpr> {
        if !mentions(&expr.sql, &needle_of(change, env)?) {
            return Ok(expr.clone());
        }
        let Some(table) = owner_table(change, &expr.depends_on) else {
            return rewrite_stored_expr(expr, change, env);
        };
        let rel = env.snapshot().relation(table).ok_or_else(|| {
            PgError::internal(format!("relation {table} not found while rewriting a trigger condition"))
        })?;
        let text = rename_objects(&expr.sql, change, env)?;
        let renamed = match change {
            NameChange::Column { attnum, old, .. } => Some((*attnum, old.as_str())),
            _ => None,
        };
        let sql = with_binder(&stored_names(env, &text, &expr.depends_on), &text, |b| {
            reprint_condition(b, env, &text, rel, renamed, DeparseOptions::default())
        })?;
        Ok(StoredExpr { sql, ..expr.clone() })
    }

    fn rewrite_rule(&self, table: Oid, rule: &Rule, old: &CatalogEnv, new: &CatalogEnv) -> Result<Rule> {
        reprint_rule(old, new, table, rule, DeparseOptions::default())
    }
}

struct Reprinted {
    sql: String,
    /// `StoredExpr::generated_aliases` of `sql`.
    generated_aliases: Vec<String>,
    bare_outer: bool,
}

/// The view query or policy condition `stored` of relation `owner`, bound in `old` and printed with the names
/// its objects have in `new`. With `bare_outer`, an unqualified name in a nested query is a column of the
/// outermost level ([`Binder::bare_outer`]); the second result says whether there was one.
fn reprint(
    owner: Oid,
    stored: &StoredExpr,
    old: &CatalogEnv,
    new: &CatalogEnv,
    bare_outer: bool,
) -> Result<Reprinted> {
    let rel = new
        .snapshot()
        .relation(owner)
        .ok_or_else(|| PgError::internal(format!("relation {owner} not found while rewriting its definition")))?;
    let column = |attnum: i16| rel.columns.iter().find(|c| c.attnum == attnum).map(|c| c.name.clone());
    let view_names = stored_names(old, &stored.sql, &stored.depends_on);
    // `bind_stored_expr` resolves a policy's names itself.
    let names = if rel.view.is_some() { &view_names } else { old };
    with_binder(names, &stored.sql, |b| {
        b.storing_definition = true;
        b.bare_outer = bare_outer.then_some(false);
        let sql = if rel.view.is_some() {
            let (query, layout) = stored_query(&stored.sql)?;
            b.table_layout = layout;
            let _casts = names.enter_stored_casts(stored);
            b.keep_virtual_columns = true;
            b.stored_src = Some(std::sync::Arc::new(SourceMap::new(&stored.sql)));
            let bound = bind_subselect(b, &query, &[])?;
            let names: Vec<String> = rel.columns.iter().filter(|c| !c.dropped).map(|c| c.name.clone()).collect();
            deparse_stored_viewdef(new, &bound, &names, DeparseOptions::default(), &IoConfig::default())?
        } else {
            let bound = bind_stored_expr(b, stored, owner, policy_ctx())?;
            (with_binder(new, &stored.sql, |printer| store_again(printer, &bound, Some(owner), &column))?.sql, Vec::new())
        };
        let (sql, generated_aliases) = sql;
        Ok(Reprinted { sql, generated_aliases, bare_outer: b.bare_outer == Some(true) })
    })
}

/// The env in which stored text binds: its names mean what its dependencies say, whatever the search_path. A
/// definition stored without any recorded dependencies has only that path to go by.
fn stored_names(env: &CatalogEnv, sql: &str, deps: &[ObjectAddress]) -> CatalogEnv {
    if deps.is_empty() {
        env.clone()
    } else {
        env.for_stored_text(sql, deps)
    }
}

/// The query and syntax-marker layout of a stored view definition.
fn stored_query(sql: &str) -> Result<(Box<Query>, Option<crate::table_layout::TableLayout>)> {
    let raw = parse_one(sql)?;
    if let Parsed::Ast(stmt) = raw.parsed
        && let Statement::Query(query) = *stmt {
            return Ok((query, raw.table_layout));
        }
    Err(PgError::internal("a stored view definition is not a query"))
}

/// Definitions stored before nested queries qualified their references to the outermost level (amendment
/// pgarbor-sql-10-outer-column-names), printed again with the qualifiers. `checked` is a snapshot that went
/// through here before: text it holds too needs no second look.
pub fn qualify_stored_definitions(
    snapshot: CatalogSnapshot,
    checked: Option<&CatalogSnapshot>,
) -> Result<CatalogSnapshot> {
    let mut fixed: Vec<Relation> = Vec::new();
    let env = CatalogEnv::with_default_path(snapshot.clone());
    for rel in snapshot.data().relations.values().filter(|r| r.view.is_some() || !r.policies.is_empty()) {
        if checked.and_then(|s| s.relation(rel.oid)).is_some_and(|r| r.view == rel.view && r.policies == rel.policies) {
            continue;
        }
        let mut changed = rel.clone();
        let policies = changed.policies.iter_mut().flat_map(|p| [&mut p.using, &mut p.with_check]).flatten();
        for expr in changed.view.iter_mut().map(|v| &mut v.query).chain(policies) {
            // A definition that no longer binds stays as it is; using it reports why.
            if let Ok(printed) = reprint(rel.oid, expr, &env, &env, true)
                && printed.bare_outer {
                    expr.sql = printed.sql;
                    expr.generated_aliases = printed.generated_aliases;
                }
        }
        if changed != *rel {
            fixed.push(changed);
        }
    }
    if fixed.is_empty() {
        return Ok(snapshot);
    }
    let mut data = snapshot.data().clone();
    data.relations.extend(fixed.into_iter().map(|r| (r.oid, r)));
    CatalogSnapshot::build(snapshot.version(), data)
}

/// Worker body (module docs). Kept as a free function so tests can call it directly.
pub fn rewrite_stored_expr(expr: &StoredExpr, change: &NameChange, env: &CatalogEnv) -> Result<StoredExpr> {
    let needle = needle_of(change, env)?;
    if !mentions(&expr.sql, &needle) {
        return Ok(expr.clone());
    }
    // A `ROW(...)` of a named type has the fields its text was written for.
    let _casts = env.enter_stored_casts(expr);
    let sql = if is_view_query(&expr.sql) {
        rewrite_view(&expr.sql, change, env, &expr.depends_on)?
    } else {
        rewrite_expression(&expr.sql, change, env, &expr.depends_on)?
    };
    Ok(StoredExpr { sql, bound: None, depends_on: expr.depends_on.clone(), casts: expr.casts.clone(), xml_names: expr.xml_names.clone(), shapes: env.shapes_of_reprinted(&expr.shapes), generated_aliases: expr.generated_aliases.clone(), null_const: expr.null_const })
}

// ---------------------------------------------------------------------------------------------
// Entry helpers
// ---------------------------------------------------------------------------------------------

/// The identifier text that must occur in an affected expression.
fn needle_of(change: &NameChange, env: &CatalogEnv) -> Result<String> {
    Ok(match change {
        NameChange::Column { old, .. }
        | NameChange::Relation { old, .. }
        | NameChange::Schema { old, .. }
        | NameChange::Type { old, .. }
        | NameChange::RegObject { old, .. }
        | NameChange::Function { old, .. } => old.clone(),
        NameChange::RelationSchema { oid, .. } => relation_name(env, *oid)?,
    })
}

/// True when `text` can contain `needle` as an identifier (raw or with `"` doubled).
fn mentions(text: &str, needle: &str) -> bool {
    text.contains(needle) || text.contains(&needle.replace('"', "\"\""))
}

/// A view query text starts with `SELECT`, `VALUES` or `WITH` (after the leading space of
/// `pg_get_viewdef`). Expression text never starts with those keywords.
fn is_view_query(sql: &str) -> bool {
    let head = sql.trim_start().split(|c: char| !c.is_ascii_alphabetic()).next().unwrap_or("");
    QUERY_START.iter().any(|k| head.eq_ignore_ascii_case(k))
}

const QUERY_START: &[&str] = &["SELECT", "VALUES", "WITH"];
// ---------------------------------------------------------------------------------------------
// Catalog lookups (all failures are internal: the snapshot must contain the renamed objects)
// ---------------------------------------------------------------------------------------------

fn relation_name(env: &CatalogEnv, oid: Oid) -> Result<String> {
    env.snapshot()
        .class_identity(oid)
        .map(|(_, name, _)| name.to_string())
        .ok_or_else(|| PgError::internal(format!("relation {oid} not found while rewriting a stored expression")))
}

fn relation_namespace(env: &CatalogEnv, oid: Oid) -> Result<Oid> {
    env.snapshot()
        .class_identity(oid)
        .map(|(namespace, _, _)| namespace)
        .ok_or_else(|| PgError::internal(format!("relation {oid} not found while rewriting a stored expression")))
}

fn namespace_name(env: &CatalogEnv, oid: Oid) -> Result<String> {
    env.snapshot()
        .namespace(oid)
        .map(|n| n.name.clone())
        .ok_or_else(|| PgError::internal(format!("schema {oid} not found while rewriting a stored expression")))
}

fn schema_name_of_relation(env: &CatalogEnv, oid: Oid) -> Result<String> {
    namespace_name(env, relation_namespace(env, oid)?)
}

/// `qualifier` absent, or equal to `expected`.
fn qualifier_is(qualifier: Option<&str>, expected: &str) -> bool {
    match qualifier {
        None => true,
        Some(q) => q == expected,
    }
}

/// `"schema"."name"` with each part quoted only when needed.
fn qualified(schema: &str, name: &str) -> Result<String> {
    Ok(format!("{}.{}", quote_identifier(schema)?, quote_identifier(name)?))
}

/// The table an expression is bound against. For `Column` changes the table is known. Otherwise the
/// first column dependency (`sub_id > 0`) names it, and a DEFAULT such as `nextval('s')` has none.
fn owner_table(change: &NameChange, depends_on: &[ObjectAddress]) -> Option<Oid> {
    if let NameChange::Column { table, .. } = change {
        return Some(*table);
    }
    depends_on.iter().find(|a| matches!(a.class, ObjClass::Relation) && a.sub_id > 0).map(|a| a.oid)
}

// ---------------------------------------------------------------------------------------------
// Expressions (CHECK, DEFAULT, index, generation)
// ---------------------------------------------------------------------------------------------

fn rewrite_expression(sql: &str, change: &NameChange, env: &CatalogEnv, depends_on: &[ObjectAddress]) -> Result<String> {
    let new_sql = rename_objects(sql, change, env)?;
    // An expression that reads only the whole row depends on no column: its `t.*` names the table.
    let owner = owner_table(change, depends_on).or_else(|| whole_row_owner(env, sql, change, depends_on));
    // A domain CHECK has no table whose columns could be renamed or bound: the token rules are all.
    let lx = lex(sql)?;
    let sig = lx.significant();
    if owner.is_none() && sig.iter().any(|(_, t)| matches!(t, Token::Word(w) if w.quote_style.is_none() && w.value == "VALUE")) {
        return Ok(new_sql);
    }
    let (owner_name, scope, post_names) = table_scope(env, owner, change)?;
    let (ast, markers) = crate::parser::parse_expr_with_markers(&new_sql)?;
    let bound = with_binder(&stored_names(env, &new_sql, depends_on), &new_sql, |b| {
        let row = owner.and_then(|oid| row_type_of(b, oid));
        table_row_scope(b, &stored_table_name(owner, change, &owner_name), &scope, row)?;
        let bound = b.with_extra_markers(markers, |b| bind_expr(b, &ast, ExprCtx::check()));
        b.scopes.pop();
        bound
    })?;
    let namer = TableColumns { names: post_names, table: owner_name, quote_all: false };
    let dctx = DeparseCtx { env, catalog: env, namer: &namer, opts: DeparseOptions::default(), io: &IoConfig::default() };
    deparse_expr(&dctx, &bound)
}

/// `sql` with the names of a changed relation, schema, type or function replaced.
fn rename_objects(sql: &str, change: &NameChange, env: &CatalogEnv) -> Result<String> {
    let lx = lex(sql)?;
    let sig = lx.significant();
    let mut repl = lx.blank();
    let regclass = |s: &str| regclass_value(s, change, env);
    apply_common_rules(&sig, change, &regclass, &mut repl)?;
    lx.render(&repl)
}

/// Run `f` with a throwaway binder over the text `sql`.
pub(crate) fn with_binder<T>(env: &CatalogEnv, sql: &str, f: impl FnOnce(&mut Binder) -> Result<T>) -> Result<T> {
    let ctx = BindContext {
        env,
        session: BindSession { database: String::new() },
        io_config: env.io_config().clone(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let src = SourceMap::new(sql);
    f(&mut Binder::new(&ctx, &src))
}

/// Column scope for the owner table: (table name, (name, type) in attnum order, names for the
/// deparser). For a `Column` change the OLD name is used in the scope, so the stored text still binds
/// to the same attnum. The deparser gets the NEW names.
type TableScope = (String, Vec<(String, TypeId)>, Vec<String>);

fn table_scope(
    env: &CatalogEnv,
    owner: Option<Oid>,
    change: &NameChange,
) -> Result<TableScope> {
    let Some(oid) = owner else {
        return Ok((String::new(), Vec::new(), Vec::new()));
    };
    let rel = env
        .snapshot()
        .relation(oid)
        .ok_or_else(|| PgError::internal(format!("relation {oid} not found while rewriting a stored expression")))?;
    let mut scope: Vec<(String, TypeId)> = rel.columns.iter().map(|c| (c.name.clone(), c.type_id)).collect();
    let post_names: Vec<String> = scope.iter().map(|(n, _)| n.clone()).collect();
    if let NameChange::Column { attnum, old, .. } = change {
        let slot = usize::try_from(i32::from(*attnum) - 1).ok().and_then(|i| scope.get_mut(i));
        match slot {
            Some(s) => s.0 = old.clone(),
            None => return Err(PgError::internal(format!("column {attnum} not found while rewriting a stored expression"))),
        }
    }
    Ok((rel.name.clone(), scope, post_names))
}

/// The table among `depends_on` that a whole-row reference `t.*` in `sql` names.
fn whole_row_owner(env: &CatalogEnv, sql: &str, change: &NameChange, depends_on: &[ObjectAddress]) -> Option<Oid> {
    let lx = lex(sql).ok()?;
    let sig = lx.significant();
    let rows: Vec<&str> = (0..sig.len())
        .filter(|j| matches!(at(&sig, j + 1), Some(Token::Period)) && matches!(at(&sig, j + 2), Some(Token::Mul)))
        .filter_map(|j| word_of(at(&sig, j)).map(|(name, _)| name))
        .collect();
    depends_on.iter().filter(|a| matches!(a.class, ObjClass::Relation)).map(|a| a.oid).find(|oid| {
        env.snapshot()
            .relation(*oid)
            .is_some_and(|rel| rows.contains(&stored_table_name(Some(*oid), change, &rel.name).as_str()))
    })
}

/// The name the stored text still calls its table by: a whole-row reference (`t.*`) spells it out.
fn stored_table_name(owner: Option<Oid>, change: &NameChange, current: &str) -> String {
    match change {
        NameChange::Relation { oid, old, .. } if owner == Some(*oid) => old.clone(),
        _ => current.to_string(),
    }
}

// ---------------------------------------------------------------------------------------------
// View queries
// ---------------------------------------------------------------------------------------------

/// Output names of the OLD view query, one per projection item (`None` when the name depends on
/// the expression and is taken from the bound query instead).
fn old_view_names(sql: &str) -> Result<Vec<Option<String>>> {
    let raw = parse_one(sql)?;
    match raw.parsed {
        Parsed::Ast(stmt) => match *stmt {
            Statement::Query(q) => Ok(projection_names(&q.body).unwrap_or_default()),
            _ => Err(PgError::internal("could not rewrite a stored view query")),
        },
        Parsed::Extra(_) => Err(PgError::internal("could not rewrite a stored view query")),
    }
}

fn projection_names(body: &SetExpr) -> Option<Vec<Option<String>>> {
    match body {
        SetExpr::Select(sel) => Some(sel.projection.iter().map(select_item_name).collect()),
        SetExpr::SetOperation { left, .. } => projection_names(left),
        SetExpr::Query(q) => projection_names(&q.body),
        _ => None,
    }
}

fn select_item_name(item: &SelectItem) -> Option<String> {
    match item {
        SelectItem::ExprWithAlias { alias, .. } => Some(alias.value.clone()),
        SelectItem::UnnamedExpr(e) => expr_output_name(e),
        _ => None,
    }
}

/// PostgreSQL's `FigureColname` for the forms that take their name from the expression itself.
fn expr_output_name(e: &Expr) -> Option<String> {
    match e {
        Expr::Identifier(id) => Some(id.value.clone()),
        Expr::CompoundIdentifier(parts) => parts.last().map(|p| p.value.clone()),
        Expr::Function(f) => match f.name.0.last() {
            Some(ObjectNamePart::Identifier(id)) => Some(id.value.clone()),
            _ => None,
        },
        Expr::Cast { expr, .. } => expr_output_name(expr),
        _ => None,
    }
}

/// Rewrite a view query text (old names to new names) and re-deparse it. The OLD output names are
/// kept as the view's column names, so the deparser prints `bb AS b`.
fn rewrite_view(sql: &str, change: &NameChange, env: &CatalogEnv, deps: &[ObjectAddress]) -> Result<String> {
    let old_names = old_view_names(sql)?;
    let lx = lex(sql)?;
    let sig = lx.significant();
    let mut repl = lx.blank();
    let regclass = |s: &str| regclass_value(s, change, env);
    apply_common_rules(&sig, change, &regclass, &mut repl)?;
    let new_sql = lx.render(&repl)?;
    bind_view(&new_sql, &old_names, env, deps)
}

/// Parse, bind and deparse a rewritten view query.
fn bind_view(sql: &str, old_names: &[Option<String>], env: &CatalogEnv, deps: &[ObjectAddress]) -> Result<String> {
    bind_view_with(sql, old_names, &stored_names(env, sql, deps), env, DeparseOptions::default(), &IoConfig::default())
}

/// The view query `sql` bound in `names` and printed for `env`, with the constants written under `io`.
pub(crate) fn bind_view_with(
    sql: &str,
    old_names: &[Option<String>],
    names: &CatalogEnv,
    env: &CatalogEnv,
    opts: DeparseOptions,
    io: &IoConfig,
) -> Result<String> {
    let (query, layout) = stored_query(sql)?;
    let ctx = BindContext {
        env: names,
        session: BindSession { database: String::new() },
        io_config: io.clone(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let src = SourceMap::new(sql);
    let mut b = Binder::new(&ctx, &src);
    b.table_layout = layout;
    // A definition names views and virtual generated columns; reading the view expands them.
    b.storing_definition = true;
    b.stored_src = Some(std::sync::Arc::new(SourceMap::new(sql)));
    b.keep_virtual_columns = true;
    let bq = bind_subselect(&mut b, &query, &[])?;
    let names: Vec<String> = if old_names.is_empty() {
        bq.output.iter().map(|c| c.name.clone()).collect()
    } else {
        if old_names.len() != bq.output.len() {
            return Err(PgError::internal("view column count changed while rewriting a stored view query"));
        }
        old_names
            .iter()
            .zip(bq.output.iter())
            .map(|(old, col)| old.clone().unwrap_or_else(|| col.name.clone()))
            .collect()
    };
    deparse_viewdef(env, &bq, &names, opts, io)
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
#[path = "rewrite_tests.rs"]
mod tests;
