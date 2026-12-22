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
use pgarbor_catalog::model::types::TypeDef;
use pgarbor_catalog::model::{Function, Relation, Rule};
use pgarbor_catalog::snapshot::{CatalogSnapshot, UserTypeRef};
use pgarbor_catalog::{CatalogEnv, ObjClass, ObjectAddress, StoredExpr};
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_types::context::IoConfig;
use pgarbor_types::text::format::quote_identifier;
use pgarbor_types::TypeId;
use sqlparser::ast::{Expr, ObjectNamePart, Query, SelectItem, SetExpr, Statement};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::tokenizer::{Token, TokenWithSpan, Tokenizer};

use crate::binder::context::{BindContext, BindSession, Binder, ExprCtx};
use crate::binder::ddl_policy::policy_ctx;
use crate::binder::ddl_trigger::reprint_condition;
use crate::binder::expr::bind_expr;
use crate::binder::routine::reprint_body;
use crate::binder::rule_ddl::reprint_rule;
use crate::binder::select::bind_subselect;
use crate::binder::coerce::coerce_assignment;
use crate::binder::context::BoundArg;
use crate::binder::stored::{
    bind_stored_expr, deparse_domain_check_with, row_type_of, store_expr, table_expr_scope, table_row_scope,
};
use crate::deparse::expr::deparse_expr;
use crate::deparse::query::deparse_viewdef;
use crate::deparse::{DeparseCtx, DeparseOptions, TableColumns};
use crate::parser::{parse_expr_text, parse_one, Parsed};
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
        let (sql, _) = reprint(owner, expr, old, new, false)?;
        Ok(StoredExpr { sql, bound: None, ..expr.clone() })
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
        let sql = with_binder(&names, &body.sql, |b| reprint_body(b, new, function, body))?;
        Ok(StoredExpr { sql, bound: None, ..body.clone() })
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
            reprint_condition(b, env, &text, rel, renamed)
        })?;
        Ok(StoredExpr { sql, ..expr.clone() })
    }

    fn rewrite_rule(&self, table: Oid, rule: &Rule, old: &CatalogEnv, new: &CatalogEnv) -> Result<Rule> {
        reprint_rule(old, new, table, rule, DeparseOptions::default())
    }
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
) -> Result<(String, bool)> {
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
            let query = stored_query(&stored.sql)?;
            let _casts = names.enter_stored_casts(stored);
            b.keep_virtual_columns = true;
            let bound = bind_subselect(b, &query, &[])?;
            let names: Vec<String> = rel.columns.iter().filter(|c| !c.dropped).map(|c| c.name.clone()).collect();
            deparse_viewdef(new, &bound, &names, DeparseOptions::default())?
        } else {
            let bound = bind_stored_expr(b, stored, owner, policy_ctx())?;
            with_binder(new, &stored.sql, |printer| store_expr(printer, &bound, Some(owner), &column))?.sql
        };
        Ok((sql, b.bare_outer == Some(true)))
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

/// The query of a stored view definition.
fn stored_query(sql: &str) -> Result<Box<Query>> {
    if let Parsed::Ast(stmt) = parse_one(sql)?.parsed {
        if let Statement::Query(query) = *stmt {
            return Ok(query);
        }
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
            if let Ok((sql, true)) = reprint(rel.oid, expr, &env, &env, true) {
                expr.sql = sql;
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
    let sql = if is_view_query(&expr.sql) {
        rewrite_view(&expr.sql, change, env, &expr.depends_on)?
    } else {
        rewrite_expression(&expr.sql, change, env, &expr.depends_on)?
    };
    Ok(StoredExpr { sql, bound: None, depends_on: expr.depends_on.clone(), casts: expr.casts.clone(), xml_names: expr.xml_names.clone(), null_const: expr.null_const })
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
        .relation(oid)
        .map(|r| r.name.clone())
        .ok_or_else(|| PgError::internal(format!("relation {oid} not found while rewriting a stored expression")))
}

fn relation_namespace(env: &CatalogEnv, oid: Oid) -> Result<Oid> {
    env.snapshot()
        .relation(oid)
        .map(|r| r.namespace)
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
// Lexing: tokens with byte offsets, so unchanged text is copied byte-for-byte
// ---------------------------------------------------------------------------------------------

struct Lexed<'t> {
    text: &'t str,
    toks: Vec<TokenWithSpan>,
    /// Byte offset of each token in `text`.
    starts: Vec<usize>,
}

fn lex(text: &str) -> Result<Lexed<'_>> {
    let dialect = PostgreSqlDialect {};
    let mut tokenizer = Tokenizer::new(&dialect, text);
    let toks = tokenizer
        .tokenize_with_location()
        .map_err(|e| PgError::internal(format!("could not parse stored expression \"{text}\": {e:?}")))?;
    let map = SourceMap::new(text);
    let mut starts = Vec::with_capacity(toks.len());
    for t in &toks {
        let off = if matches!(t.token, Token::EOF) {
            text.len()
        } else {
            map.byte_offset(t.span.start)
                .ok_or_else(|| PgError::internal(format!("could not locate a token of \"{text}\"")))?
        };
        starts.push(off);
    }
    Ok(Lexed { text, toks, starts })
}

impl<'t> Lexed<'t> {
    /// No replacements.
    fn blank(&self) -> Vec<Option<String>> {
        vec![None; self.toks.len()]
    }

    /// Significant tokens (not whitespace or comments, not EOF) as (token index, token).
    fn significant(&self) -> Vec<(usize, &Token)> {
        self.toks
            .iter()
            .enumerate()
            .filter(|(_, t)| !matches!(t.token, Token::Whitespace(_) | Token::EOF))
            .map(|(i, t)| (i, &t.token))
            .collect()
    }

    /// Re-emit the text, replacing the tokens with a `Some` replacement.
    fn render(&self, repl: &[Option<String>]) -> Result<String> {
        let mut out = String::with_capacity(self.text.len() + 16);
        for (i, r) in repl.iter().enumerate() {
            match r {
                Some(s) => out.push_str(s),
                None => {
                    let start = self.starts.get(i).copied().unwrap_or(self.text.len());
                    let end = self.starts.get(i + 1).copied().unwrap_or(self.text.len());
                    let piece = self
                        .text
                        .get(start..end)
                        .ok_or_else(|| PgError::internal("could not rewrite a stored expression"))?;
                    out.push_str(piece);
                }
            }
        }
        Ok(out)
    }
}

type Sig<'a> = [(usize, &'a Token)];

fn at<'a>(sig: &Sig<'a>, k: usize) -> Option<&'a Token> {
    sig.get(k).map(|p| p.1)
}

fn before<'a>(sig: &Sig<'a>, j: usize) -> Option<&'a Token> {
    j.checked_sub(1).and_then(|k| at(sig, k))
}

/// (value, quoted) of a word token.
fn word_of(t: Option<&Token>) -> Option<(&str, bool)> {
    match t {
        Some(Token::Word(w)) => Some((w.value.as_str(), w.quote_style.is_some())),
        _ => None,
    }
}

/// An unquoted keyword from `list`.
fn is_kw(t: Option<&Token>, list: &[&str]) -> bool {
    match word_of(t) {
        Some((v, false)) => list.iter().any(|k| v.eq_ignore_ascii_case(k)),
        _ => false,
    }
}

/// A word equal to the identifier `name`.
fn name_is(t: Option<&Token>, name: &str) -> bool {
    matches!(word_of(t), Some((v, _)) if v == name)
}

/// `'text'` with the value's quotes doubled.
fn sql_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

// ---------------------------------------------------------------------------------------------
// Common rules: regclass literals, type names, schema qualifiers, function names
// ---------------------------------------------------------------------------------------------

/// Rules that apply to expressions and view queries alike. `regclass` maps the text of a
/// `'...'::regclass` literal to its new text (`None` = unchanged).
fn apply_common_rules(
    sig: &Sig<'_>,
    change: &NameChange,
    regclass: &dyn Fn(&str) -> Result<Option<String>>,
    repl: &mut [Option<String>],
) -> Result<()> {
    for j in 0..sig.len() {
        let (idx, tok) = sig[j];
        match tok {
            Token::SingleQuotedString(s) => {
                let cast_to_regclass = matches!(at(sig, j + 1), Some(Token::DoubleColon))
                    && is_kw(at(sig, j + 2), &["regclass"]);
                if cast_to_regclass {
                    if let Some(value) = regclass(s.as_str())? {
                        repl[idx] = Some(sql_literal(&value));
                    }
                }
                if let NameChange::RegObject { regtype, old_schema, old, new_schema, new } = change {
                    if matches!(at(sig, j + 1), Some(Token::DoubleColon)) && is_kw(at(sig, j + 2), &[regtype]) {
                        if let Some(value) = reg_object_value(s, [old_schema, old, new_schema, new])? {
                            repl[idx] = Some(sql_literal(&value));
                        }
                    }
                }
            }
            Token::Word(_) => match change {
                NameChange::Schema { old, new, .. } => {
                    let qualifier = matches!(at(sig, j + 1), Some(Token::Period))
                        && !matches!(before(sig, j), Some(Token::Period));
                    if name_is(Some(tok), old) && qualifier {
                        repl[idx] = Some(quote_identifier(new)?);
                    }
                }
                NameChange::Type { old_schema, old, new_schema, new, .. } => {
                    if name_is(Some(tok), old) && type_name_position(sig, j) {
                        let found = |k: usize| type_name_position(sig, k);
                        rename_object(sig, j, [old_schema, old, new_schema, new], &found, repl)?;
                    }
                }
                NameChange::Function { old_schema, old, new_schema, new, .. } => {
                    let call = |k: usize| {
                        matches!(at(sig, k + 1), Some(Token::LParen))
                            && !matches!(before(sig, k), Some(Token::DoubleColon))
                    };
                    if name_is(Some(tok), old) && call(j) {
                        rename_object(sig, j, [old_schema, old, new_schema, new], &call, repl)?;
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    Ok(())
}

/// The schema written before the name at `j`, with its sig index.
fn qualifier_of<'a>(sig: &Sig<'a>, j: usize) -> Option<(usize, &'a str)> {
    if !matches!(before(sig, j), Some(Token::Period)) {
        return None;
    }
    let k = j.checked_sub(2)?;
    word_of(at(sig, k)).map(|(v, _)| (k, v))
}

/// Rewrite the reference at `j` to the object that moved from `old_schema.old` to `new_schema.new`.
/// `position` says whether a name sits where such an object is written. Another schema's object of
/// the same name is left alone: a different qualifier is one, and so is an unqualified name when the
/// text also spells the changed object with its schema (one text prints one object one way).
fn rename_object(
    sig: &Sig<'_>,
    j: usize,
    [old_schema, old, new_schema, new]: [&String; 4],
    position: &dyn Fn(usize) -> bool,
    repl: &mut [Option<String>],
) -> Result<()> {
    let Some(&(idx, _)) = sig.get(j) else { return Ok(()) };
    match qualifier_of(sig, j) {
        Some((k, schema)) => {
            if schema == old_schema.as_str() {
                repl[idx] = Some(quote_identifier(new)?);
                if old_schema != new_schema {
                    if let Some(&(schema_idx, _)) = sig.get(k) {
                        repl[schema_idx] = Some(quote_identifier(new_schema)?);
                    }
                }
            }
        }
        None => {
            let spelled_qualified = (0..sig.len()).any(|k| {
                name_is(at(sig, k), old)
                    && position(k)
                    && qualifier_of(sig, k).is_some_and(|(_, q)| q == old_schema.as_str())
            });
            if spelled_qualified {
                return Ok(());
            }
            // A moved object is qualified unless the name may be a built-in one.
            let builtin = pgarbor_types::registry::type_by_name(old).is_some()
                || pgarbor_types::catalog_data::procs_named(old).next().is_some();
            repl[idx] = Some(if old_schema != new_schema && !builtin {
                qualified(new_schema, new)?
            } else {
                quote_identifier(new)?
            });
        }
    }
    Ok(())
}

/// A word that is the type name after `::`, possibly schema-qualified (`::s.mood`).
fn type_name_position(sig: &Sig<'_>, j: usize) -> bool {
    match before(sig, j) {
        Some(Token::DoubleColon) => !matches!(at(sig, j + 1), Some(Token::Period)),
        Some(Token::Period) => j
            .checked_sub(3)
            .is_some_and(|k| matches!(at(sig, k), Some(Token::DoubleColon))),
        _ => false,
    }
}

/// The new text of a `'...'::regclass` literal for a relation or schema change, or `None` when the
/// literal does not name the changed object. Output is always schema-qualified: the deparser prints
/// the unqualified form again when it is visible in the search path.
fn regclass_value(s: &str, change: &NameChange, env: &CatalogEnv) -> Result<Option<String>> {
    let Some(parts) = split_qualified(s) else {
        return Ok(None);
    };
    let (qual, last) = match parts.as_slice() {
        [only] => (None, only.as_str()),
        [q, last] => (Some(q.as_str()), last.as_str()),
        _ => return Ok(None),
    };
    match change {
        NameChange::Relation { oid, old, new } => {
            let schema = schema_name_of_relation(env, *oid)?;
            if last == old.as_str() && qualifier_is(qual, &schema) {
                Ok(Some(qualified(&schema, new)?))
            } else {
                Ok(None)
            }
        }
        NameChange::RelationSchema { oid, old_schema, new_schema } => {
            let name = relation_name(env, *oid)?;
            let old_schema_name = namespace_name(env, *old_schema)?;
            if last == name && qualifier_is(qual, &old_schema_name) {
                let new_schema_name = namespace_name(env, *new_schema)?;
                Ok(Some(qualified(&new_schema_name, &name)?))
            } else {
                Ok(None)
            }
        }
        NameChange::Schema { old, new, .. } => match qual {
            Some(q) if q == old.as_str() => Ok(Some(qualified(new, last)?)),
            _ => Ok(None),
        },
        _ => Ok(None),
    }
}

/// The new text of a `'...'::regconfig` or `::regdictionary` literal, or `None` when the literal
/// does not name the object that moved from `old_schema.old`.
fn reg_object_value(s: &str, [old_schema, old, new_schema, new]: [&String; 4]) -> Result<Option<String>> {
    let Some(parts) = split_qualified(s) else {
        return Ok(None);
    };
    Ok(match parts.as_slice() {
        [name] if name == old && old_schema == new_schema => Some(quote_identifier(new)?),
        [name] if name == old => Some(qualified(new_schema, new)?),
        [schema, name] if schema == old_schema && name == old => Some(qualified(new_schema, new)?),
        _ => None,
    })
}

/// Split `public."My Seq"` into unquoted parts (unquoted parts fold to lower case, as regclass input
/// does). `None` for malformed text or empty parts.
fn split_qualified(s: &str) -> Option<Vec<String>> {
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(c);
            }
        } else if c == '"' {
            in_quotes = true;
        } else if c == '.' {
            parts.push(std::mem::take(&mut cur));
        } else {
            cur.push(c.to_ascii_lowercase());
        }
    }
    if in_quotes {
        return None;
    }
    parts.push(cur);
    if parts.is_empty() || parts.len() > 3 || parts.iter().any(|p| p.is_empty()) {
        return None;
    }
    Some(parts)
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
    let ast = parse_expr_text(&new_sql)?;
    let bound = with_binder(&stored_names(env, &new_sql, depends_on), &new_sql, |b| {
        let row = owner.and_then(|oid| row_type_of(b, oid));
        table_row_scope(b, &stored_table_name(owner, change, &owner_name), &scope, row)?;
        let bound = bind_expr(b, &ast, ExprCtx::check());
        b.scopes.pop();
        bound
    })?;
    let namer = TableColumns { names: post_names, table: owner_name };
    let dctx = DeparseCtx { env, catalog: env, namer: &namer, opts: DeparseOptions::default() };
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
fn with_binder<T>(env: &CatalogEnv, sql: &str, f: impl FnOnce(&mut Binder) -> Result<T>) -> Result<T> {
    let ctx = BindContext {
        env,
        session: BindSession { database: String::new() },
        io_config: IoConfig::default(),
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
fn table_scope(
    env: &CatalogEnv,
    owner: Option<Oid>,
    change: &NameChange,
) -> Result<(String, Vec<(String, TypeId)>, Vec<String>)> {
    let Some(oid) = owner else {
        return Ok((String::new(), Vec::new(), Vec::new()));
    };
    let rel = env
        .snapshot()
        .relation(oid)
        .ok_or_else(|| PgError::internal(format!("relation {oid} not found while rewriting a stored expression")))?;
    let mut scope: Vec<(String, TypeId)> = rel.columns.iter().map(|c| (c.name.clone(), c.type_id.clone())).collect();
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
    bind_view_with(sql, old_names, env, deps, DeparseOptions::default())
}

/// `rule` of relation `table` with the texts `pg_get_ruledef(oid, true)` prints.
pub fn pretty_rule(env: &CatalogEnv, table: Oid, rule: &Rule) -> Result<Rule> {
    let opts = DeparseOptions { pretty_paren: true, ..DeparseOptions::default() };
    reprint_rule(env, env, table, rule, opts)
}

/// The stored expression(s) over the columns of `table`, or over `VALUE` of `domain`, with only the
/// parentheses that pretty printing keeps. Parentheses carry no meaning of their own, so text that
/// does not bind again (partition bounds, sub-selects) is returned as stored.
/// `target` is the column type a DEFAULT is assigned to: the stored text leaves that implicit
/// conversion out, and pretty printing keeps the parentheses under it.
pub fn pretty_expr(env: &CatalogEnv, table: Oid, domain: Oid, expr: &StoredExpr, target: Option<TypeId>) -> String {
    let parts: Result<Vec<String>> =
        split_list(&expr.sql).and_then(|parts| {
            parts.iter().map(|sql| pretty_one_expr(env, table, domain, sql, &expr.depends_on, target)).collect()
        });
    parts.map_or_else(|_| expr.sql.clone(), |parts| parts.join(", "))
}

/// The expressions of a comma-separated list (`pg_index.indexprs`).
fn split_list(sql: &str) -> Result<Vec<&str>> {
    let lx = lex(sql)?;
    let mut depth = 0usize;
    let mut start = 0;
    let mut parts = Vec::new();
    let mut chars = sql.char_indices().peekable();
    // Quoted text is one token, so only commas that are tokens of their own count.
    let commas = lx.significant().iter().filter(|(_, t)| matches!(t, Token::Comma)).count();
    if commas == 0 {
        return Ok(vec![sql]);
    }
    let mut quote = None;
    while let Some((at, c)) = chars.next() {
        match (quote, c) {
            (Some(q), _) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(c),
            (None, '(' | '[') => depth += 1,
            (None, ')' | ']') => depth = depth.saturating_sub(1),
            (None, ',') if depth == 0 => {
                parts.push(sql[start..at].trim());
                start = at + 1;
            }
            _ => {}
        }
    }
    parts.push(sql[start..].trim());
    Ok(parts)
}

fn pretty_one_expr(
    env: &CatalogEnv,
    table: Oid,
    domain: Oid,
    sql: &str,
    deps: &[ObjectAddress],
    target: Option<TypeId>,
) -> Result<String> {
    let opts = DeparseOptions { pretty_paren: true, ..DeparseOptions::default() };
    let ast = parse_expr_text(sql)?;
    let names = stored_names(env, sql, deps);
    if domain != 0 {
        let base = env.snapshot().user_type(domain).and_then(|t| match t {
            UserTypeRef::Type(oid) => env.snapshot().type_obj(oid),
            _ => None,
        });
        let Some(TypeDef::Domain { base, .. }) = base.map(|t| &t.def) else {
            return Err(PgError::internal(format!("cache lookup failed for domain {domain}")));
        };
        return with_binder(&names, sql, |b| {
            table_expr_scope(b, "value", &[("value".to_string(), base.clone())])?;
            let bound = bind_expr(b, &ast, ExprCtx::check())?;
            deparse_domain_check_with(b, &bound, opts)
        });
    }
    let (table_name, scope, column_names) = table_scope_of(env, table)?;
    let bound = with_binder(&names, sql, |b| {
        let row = row_type_of(b, table);
        table_row_scope(b, &table_name, &scope, row)?;
        let bound = bind_expr(b, &ast, ExprCtx::check())?;
        match target {
            Some(ty) => coerce_assignment(b, &BoundArg::new(bound, None), "", ty),
            None => Ok(bound),
        }
    })?;
    let namer = TableColumns { names: column_names, table: table_name };
    deparse_expr(&DeparseCtx { env, catalog: env, namer: &namer, opts }, &bound)
}

/// A table's name, its columns in attnum order, and their names.
fn table_scope_of(env: &CatalogEnv, table: Oid) -> Result<(String, Vec<(String, TypeId)>, Vec<String>)> {
    let rel = env
        .snapshot()
        .relation(table)
        .ok_or_else(|| PgError::internal(format!("cache lookup failed for relation {table}")))?;
    let scope: Vec<(String, TypeId)> = rel.columns.iter().map(|c| (c.name.clone(), c.type_id)).collect();
    let names = scope.iter().map(|(name, _)| name.clone()).collect();
    Ok((rel.name.clone(), scope, names))
}

/// `pg_get_viewdef(rel, true)`, or with a wrap column `pg_get_viewdef(rel, wrap_column)`: the stored
/// query of view `rel` printed without redundant parentheses. `None` when `rel` is not a stored view.
pub fn pretty_viewdef(env: &CatalogEnv, rel: Oid, wrap_column: usize) -> Result<Option<String>> {
    let snap = env.snapshot();
    let Some(relation) = snap.relation(rel) else { return Ok(None) };
    let Some(view) = &relation.view else { return Ok(None) };
    let names: Vec<Option<String>> =
        relation.columns.iter().filter(|c| !c.dropped).map(|c| Some(c.name.clone())).collect();
    let opts = DeparseOptions { pretty_paren: true, wrap_column, ..DeparseOptions::default() };
    bind_view_with(&view.query.sql, &names, env, &view.query.depends_on, opts).map(Some)
}

fn bind_view_with(
    sql: &str,
    old_names: &[Option<String>],
    env: &CatalogEnv,
    deps: &[ObjectAddress],
    opts: DeparseOptions,
) -> Result<String> {
    let names = stored_names(env, sql, deps);
    let query = stored_query(sql)?;
    let ctx = BindContext {
        env: &names,
        session: BindSession { database: String::new() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let src = SourceMap::new(sql);
    let mut b = Binder::new(&ctx, &src);
    // A definition names a virtual generated column; reading the view expands it.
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
    deparse_viewdef(env, &bq, &names, opts)
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn no_regclass(_: &str) -> Result<Option<String>> {
        Ok(None)
    }

    /// Apply the common rules with no regclass handling, then render.
    fn common(text: &str, change: &NameChange) -> Result<String> {
        let lx = lex(text)?;
        let sig = lx.significant();
        let mut repl = lx.blank();
        apply_common_rules(&sig, change, &no_regclass, &mut repl)?;
        lx.render(&repl)
    }

    /// [`qualify_stored_definitions`] runs on each load, so it would hide a printer that leaves a qualifier out:
    /// what is printed now must not need it, and must mean the same when it is read back.
    #[test]
    fn printed_queries_need_no_repair() {
        let tables: &[(&str, &[(&str, Oid)])] = &[("t", &[("id", 23), ("v", 23)]), ("other", &[("id", 23), ("k", 23)])];
        let (env, _) = pgarbor_catalog::testing::with_tables(tables).unwrap();
        let print = |sql: &str, bare_outer: Option<bool>| {
            with_binder(&env, sql, |b| {
                b.storing_definition = true;
                b.bare_outer = bare_outer;
                let bound = bind_subselect(b, &*stored_query(sql)?, &[])?;
                let names: Vec<String> = bound.output.iter().map(|c| c.name.clone()).collect();
                Ok((deparse_viewdef(&env, &bound, &names, DeparseOptions::default())?, b.bare_outer))
            })
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
        };
        for (sql, part) in [
            ("SELECT id FROM t WHERE EXISTS (SELECT 1 FROM other WHERE other.id = t.id)", "(other.id = t.id)"),
            ("SELECT id FROM t WHERE id IN (SELECT t.id FROM other WHERE other.id = t.id)", "(other.id = t.id)"),
            ("SELECT id, (SELECT max(k) FROM other WHERE other.id = t.id) AS m FROM t", "(other.id = t.id)"),
            ("SELECT id FROM t WHERE EXISTS (SELECT 1 FROM other WHERE other.id = (t.*).id)", "(other.id = t.id)"),
            ("SELECT id FROM t WHERE EXISTS (SELECT 1 FROM t i WHERE i.id = t.id)", "(i.id = t.id)"),
            ("SELECT -id AS id FROM t ORDER BY t.id", "ORDER BY t.id"),
            ("SELECT -id AS id FROM t ORDER BY (t).id", "ORDER BY t.id"),
            ("SELECT -id AS id FROM t ORDER BY (t.*).id", "ORDER BY t.id"),
            ("SELECT -id AS id FROM t ORDER BY (t::t).id", "ORDER BY t.id"),
            ("SELECT DISTINCT ON ((t.*).id) -id AS id FROM t", "DISTINCT ON (t.id)"),
            ("SELECT (t.*).id FROM t ORDER BY (t.*).id", " SELECT id\n   FROM t\n  ORDER BY id"),
        ] {
            let (text, _) = print(sql, None);
            assert!(text.contains(part), "{sql}: {text}");
            assert_eq!(print(&text, None).0, text, "read back: {sql}");
            assert_eq!(print(&text, Some(false)), (text.clone(), Some(false)), "repaired: {sql}");
        }
    }

    #[test]
    fn split_qualified_handles_quotes() {
        assert_eq!(split_qualified("s2"), Some(vec!["s2".to_string()]));
        assert_eq!(split_qualified("Public.S2"), Some(vec!["public".to_string(), "s2".to_string()]));
        assert_eq!(
            split_qualified("public.\"My\"\"Seq\""),
            Some(vec!["public".to_string(), "My\"Seq".to_string()])
        );
        assert_eq!(split_qualified("\"unterminated"), None);
        assert_eq!(split_qualified("a..b"), None);
        assert_eq!(split_qualified("a."), None);
    }

    #[test]
    fn view_detection_and_mention_check() {
        assert!(is_view_query(" SELECT a,\n    bb AS b\n   FROM t;"));
        assert!(is_view_query(" VALUES (1)"));
        assert!(!is_view_query("((bb <> ''::text))"));
        assert!(!is_view_query("nextval('s2'::regclass)"));
        assert!(mentions("CHECK ((b <> ''::text))", "b"));
        assert!(!mentions("(a > 1)", "b"));
        assert!(mentions("\"Odd\"\"Name\" > 1", "Odd\"Name"));
    }

    #[test]
    fn lexer_round_trips_bytes_exactly() -> Result<()> {
        let texts = [
            " SELECT a,\n    bb AS b\n   FROM t;",
            "(('é'::text || b) <> E'\\n'::text)",
            "nextval('s2'::regclass)",
        ];
        for text in texts {
            let lx = lex(text)?;
            assert_eq!(lx.render(&lx.blank())?, text);
        }
        Ok(())
    }

    #[test]
    fn schema_rename_requalifies_function_and_type_names() -> Result<()> {
        let change = NameChange::Schema { oid: 16400, old: "s".to_string(), new: "Sx".to_string() };
        assert_eq!(common("s.f(x) + 1", &change)?, "\"Sx\".f(x) + 1");
        assert_eq!(common("'a'::s.mood", &change)?, "'a'::\"Sx\".mood");
        Ok(())
    }

    #[test]
    fn text_search_renames_follow_reg_literals() -> Result<()> {
        let change = NameChange::RegObject {
            regtype: "regconfig",
            old_schema: "public".to_string(),
            old: "c1".to_string(),
            new_schema: "public".to_string(),
            new: "c2".to_string(),
        };
        assert_eq!(common("to_tsvector('c1'::regconfig, 'c1')", &change)?, "to_tsvector('c2'::regconfig, 'c1')");
        assert_eq!(common("'s.c1'::regconfig", &change)?, "'s.c1'::regconfig");
        Ok(())
    }

    #[test]
    fn function_and_type_renames_touch_only_their_positions() -> Result<()> {
        let func = NameChange::Function {
            oid: 16400,
            old_schema: "s".to_string(),
            old: "f".to_string(),
            new_schema: "s".to_string(),
            new: "g".to_string(),
        };
        assert_eq!(common("f(b) + lower(f)", &func)?, "g(b) + lower(f)");
        let ty = NameChange::Type {
            oid: 16401,
            old_schema: "s".to_string(),
            old: "mood".to_string(),
            new_schema: "s".to_string(),
            new: "mood2".to_string(),
        };
        assert_eq!(common("('a'::mood)", &ty)?, "('a'::mood2)");
        assert_eq!(common("(mood = 'a')", &ty)?, "(mood = 'a')");
        assert_eq!(common("s.f() + two.f() + f()", &func)?, "s.g() + two.f() + f()");
        let moved = NameChange::Function {
            oid: 16400,
            old_schema: "a".to_string(),
            old: "f".to_string(),
            new_schema: "b".to_string(),
            new: "f".to_string(),
        };
        assert_eq!(common("a.f() + two.f()", &moved)?, "b.f() + two.f()");
        assert_eq!(common("f() + 1", &moved)?, "b.f() + 1");
        Ok(())
    }

    #[test]
    fn projection_names_follow_aliases_and_column_names() {
        let cast = Expr::Cast {
            kind: sqlparser::ast::CastKind::DoubleColon,
            expr: Box::new(Expr::Identifier(sqlparser::ast::Ident::new("b"))),
            data_type: sqlparser::ast::DataType::Text,
            format: None,
        };
        assert_eq!(expr_output_name(&cast), Some("b".to_string()));
        assert_eq!(expr_output_name(&Expr::Identifier(sqlparser::ast::Ident::new("a"))), Some("a".to_string()));
    }

    #[test]
    fn unmentioned_expression_is_unchanged() -> Result<()> {
        // The fast path returns before any parsing or catalog access for the needle check.
        let change = NameChange::Column { table: 16384, attnum: 2, old: "b".to_string(), new: "bb".to_string() };
        assert!(!mentions("(a > 1)", "b"));
        assert_eq!(common("(a > 1)", &change)?, "(a > 1)");
        Ok(())
    }
}
