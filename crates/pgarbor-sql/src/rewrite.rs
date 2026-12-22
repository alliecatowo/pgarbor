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
//! * **View queries** are rewritten at the token level with a scan of the FROM clause (table items,
//!   aliases, subqueries, parenthesised join groups). The rewritten text is re-parsed and bound with
//!   `binder::select::bind_subselect`. The view's column names come from the OLD text's projection list
//!   (explicit alias, or the column/function name), so `bb AS b` keeps the old name.
//! * **Known limits** are reported as `PgError::unimplemented("SQL-45", ..)` when they can change the
//!   meaning of a stored expression, for example an unqualified column that could belong to several FROM
//!   items when a subquery is present. Unqualified column names that provably belong to something else
//!   are left unchanged.
use pgarbor_catalog::ddl::spec::{ExprRewriter, NameChange};
use pgarbor_catalog::model::{Function, Rule};
use pgarbor_catalog::{CatalogEnv, ObjClass, ObjectAddress, StoredExpr};
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_types::context::IoConfig;
use pgarbor_types::text::format::quote_identifier;
use pgarbor_types::TypeId;
use sqlparser::ast::{Expr, ObjectNamePart, SelectItem, SetExpr, Statement};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::tokenizer::{Token, TokenWithSpan, Tokenizer};

use crate::binder::context::{BindContext, BindSession, Binder, ExprCtx};
use crate::binder::ddl_trigger::reprint_condition;
use crate::binder::expr::bind_expr;
use crate::binder::routine::reprint_body;
use crate::binder::rule_ddl::reprint_rule;
use crate::binder::select::bind_subselect;
use crate::binder::ddl_policy::policy_ctx;
use crate::binder::stored::{bind_stored_expr, row_type_of, store_expr, table_row_scope};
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
        let sql = with_binder(&stored_names_env(&text, env, &expr.depends_on), &text, |b| {
            reprint_condition(b, env, &text, rel, renamed)
        })?;
        Ok(StoredExpr { sql, ..expr.clone() })
    }

    fn rewrite_routine_body(
        &self,
        body: &StoredExpr,
        function: &Function,
        old_name: &str,
        old: &CatalogEnv,
        new: &CatalogEnv,
    ) -> Result<StoredExpr> {
        if !mentions(&body.sql, old_name) {
            return Ok(body.clone());
        }
        let names = old.for_stored_text(&body.sql, &body.depends_on);
        let sql = with_binder(&names, &body.sql, |b| reprint_body(b, new, function, body))?;
        Ok(StoredExpr { sql, bound: None, ..body.clone() })
    }

    fn rewrite_policy_condition(
        &self,
        table: Oid,
        expr: &StoredExpr,
        old_name: &str,
        old: &CatalogEnv,
        new: &CatalogEnv,
    ) -> Result<StoredExpr> {
        let lx = lex(&expr.sql)?;
        if !mentions(&expr.sql, old_name) || !lx.significant().iter().any(|(_, t)| is_kw(Some(t), &["select"])) {
            return Ok(expr.clone());
        }
        let rel = new
            .snapshot()
            .relation(table)
            .ok_or_else(|| PgError::internal(format!("relation {table} not found while rewriting a policy")))?;
        let column = |attnum: i16| rel.columns.iter().find(|c| c.attnum == attnum).map(|c| c.name.clone());
        with_binder(old, &expr.sql, |b| {
            let bound = bind_stored_expr(b, expr, table, policy_ctx())?;
            with_binder(new, &expr.sql, |printer| store_expr(printer, &bound, Some(table), &column))
        })
    }

    fn rewrite_rule(&self, table: Oid, rule: &Rule, old_name: &str, old: &CatalogEnv, new: &CatalogEnv) -> Result<Rule> {
        if !rule.exec_qual.iter().chain(&rule.exec_actions).any(|text| mentions(text, old_name)) {
            return Ok(rule.clone());
        }
        reprint_rule(old, new, table, rule, DeparseOptions::default())
    }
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
const CLAUSE_END: &[&str] = &[
    "WHERE",
    "GROUP",
    "HAVING",
    "ORDER",
    "LIMIT",
    "OFFSET",
    "FETCH",
    "WINDOW",
    "UNION",
    "EXCEPT",
    "INTERSECT",
    "RETURNING",
];
/// Keywords that can follow a relation name in a FROM item and therefore are not an alias.
const NOT_ALIAS: &[&str] = &[
    "ON",
    "USING",
    "WHERE",
    "JOIN",
    "LEFT",
    "RIGHT",
    "FULL",
    "INNER",
    "CROSS",
    "NATURAL",
    "ORDER",
    "GROUP",
    "HAVING",
    "LIMIT",
    "OFFSET",
    "FETCH",
    "WINDOW",
    "UNION",
    "EXCEPT",
    "INTERSECT",
    "FOR",
    "TABLESAMPLE",
    "LATERAL",
    "FROM",
    "SELECT",
    "VALUES",
    "WITH",
    "AS",
];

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
    // Only a policy holds sublinks: `rewrite_policy_condition` binds and prints those again.
    if sig.iter().any(|(_, t)| is_kw(Some(t), &["select"])) {
        return Ok(sql.to_string());
    }
    let (owner_name, scope, post_names) = table_scope(env, owner, change)?;
    let ast = parse_expr_text(&new_sql)?;
    let bound = with_binder(&stored_names_env(&new_sql, env, depends_on), &new_sql, |b| {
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bare {
    /// Rename bare column references.
    Rename,
    /// Bare references belong to another FROM item; leave them.
    Keep,
    /// Cannot decide without a full name resolver; error when a candidate exists.
    Unknown,
}

/// One FROM item (table or function), with sig indices of its tokens.
struct FromItem {
    schema_j: Option<usize>,
    name_j: usize,
    schema: Option<String>,
    name: String,
    alias: Option<String>,
    is_rel: bool,
}

impl FromItem {
    /// The name column references use: the alias if present, else the relation name.
    fn refname(&self) -> String {
        self.alias.clone().unwrap_or_else(|| self.name.clone())
    }
}

struct FromScan {
    items: Vec<FromItem>,
    /// FROM items that are not plain relations (subqueries, function calls).
    unknown: usize,
    /// Sig indices that are table, schema or alias names (never column references).
    excluded: Vec<bool>,
}

#[derive(Clone, Copy)]
struct Frame {
    /// The parenthesis opens a query (`SELECT`/`VALUES`/`WITH`) or a join group.
    query: bool,
    /// Inside a FROM clause at this level.
    from_active: bool,
    /// The next token starts a FROM item.
    expect_item: bool,
}

/// Scan every FROM clause of the query, nested ones included (canonical view text gives them
/// unique reference names).
fn scan_from(sig: &Sig<'_>) -> FromScan {
    let mut scan = FromScan { items: Vec::new(), unknown: 0, excluded: vec![false; sig.len()] };
    let mut stack = vec![Frame { query: true, from_active: false, expect_item: false }];
    let mut j = 0usize;
    while j < sig.len() {
        let top = stack.len() - 1;
        let tok = sig[j].1;
        let mut next = j + 1;
        match tok {
            Token::LParen => {
                let query = is_kw(at(sig, j + 1), QUERY_START);
                if stack[top].expect_item {
                    stack[top].expect_item = false;
                    if query {
                        scan.unknown += 1;
                        stack.push(Frame { query: true, from_active: false, expect_item: false });
                    } else {
                        stack.push(Frame { query: true, from_active: true, expect_item: true });
                    }
                } else {
                    stack.push(Frame { query, from_active: false, expect_item: false });
                }
            }
            Token::RParen => {
                if stack.len() > 1 {
                    stack.pop();
                }
            }
            Token::Comma => {
                if stack[top].from_active {
                    stack[top].expect_item = true;
                }
            }
            Token::Word(w) => {
                let up = if w.quote_style.is_none() { w.value.to_ascii_uppercase() } else { String::new() };
                match up.as_str() {
                    "FROM" => {
                        if stack[top].query {
                            stack[top].from_active = true;
                            stack[top].expect_item = true;
                        }
                    }
                    "JOIN" => {
                        if stack[top].from_active {
                            stack[top].expect_item = true;
                        }
                    }
                    "ON" | "USING" => stack[top].expect_item = false,
                    _ if CLAUSE_END.contains(&up.as_str()) => {
                        stack[top].from_active = false;
                        stack[top].expect_item = false;
                    }
                    _ if stack[top].expect_item && !is_kw(Some(tok), &["LATERAL", "ONLY"]) => {
                        let (schema_j, name_j) =
                            if matches!(at(sig, j + 1), Some(Token::Period)) && word_of(at(sig, j + 2)).is_some() {
                                (Some(j), j + 2)
                            } else {
                                (None, j)
                            };
                        let schema = schema_j.and_then(|sj| word_of(at(sig, sj)).map(|(v, _)| v.to_string()));
                        let name = word_of(at(sig, name_j)).map(|(v, _)| v.to_string()).unwrap_or_default();
                        let mut k = name_j + 1;
                        let is_func = matches!(at(sig, k), Some(Token::LParen));
                        let mut alias: Option<String> = None;
                        let mut alias_j: Option<usize> = None;
                        if !is_func {
                            let explicit = is_kw(at(sig, k), &["AS"]);
                            if explicit {
                                k += 1;
                            }
                            if let Some((v, _)) = word_of(at(sig, k)) {
                                if explicit || !is_kw(at(sig, k), NOT_ALIAS) {
                                    alias = Some(v.to_string());
                                    alias_j = Some(k);
                                    k += 1;
                                }
                            }
                        }
                        if let Some(sj) = schema_j {
                            scan.excluded[sj] = true;
                        }
                        scan.excluded[name_j] = true;
                        if let Some(aj) = alias_j {
                            scan.excluded[aj] = true;
                        }
                        if is_func {
                            scan.unknown += 1;
                        } else {
                            scan.items.push(FromItem { schema_j, name_j, schema, name, alias, is_rel: true });
                        }
                        stack[top].expect_item = false;
                        next = k;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        j = next;
    }
    scan
}

/// A bare column reference position: not qualified, not a cast target, not an output alias, not a
/// call.
fn is_column_position(sig: &Sig<'_>, j: usize) -> bool {
    !matches!(before(sig, j), Some(Token::Period) | Some(Token::DoubleColon))
        && !is_kw(before(sig, j), &["AS"])
        && !matches!(at(sig, j + 1), Some(Token::Period) | Some(Token::LParen))
}

/// Dispatch the view-only rules by change kind.
fn apply_view_rules(sig: &Sig<'_>, scan: &FromScan, change: &NameChange, env: &CatalogEnv, repl: &mut [Option<String>]) -> Result<()> {
    match change {
        NameChange::Column { table, old, new, .. } => column_view_rules(sig, scan, *table, old, new, env, repl),
        NameChange::Relation { oid, old, new } => relation_view_rules(sig, scan, *oid, old, new, env, repl),
        NameChange::RelationSchema { oid, old_schema, new_schema } => {
            relation_schema_view_rules(sig, scan, *oid, *old_schema, *new_schema, env, repl)
        }
        NameChange::Schema { .. }
        | NameChange::Type { .. }
        | NameChange::RegObject { .. }
        | NameChange::Function { .. } => Ok(()),
    }
}

/// Renames of column `old` (of `table`) inside a view query.
fn column_view_rules(
    sig: &Sig<'_>,
    scan: &FromScan,
    table: Oid,
    old: &str,
    new: &str,
    env: &CatalogEnv,
    repl: &mut [Option<String>],
) -> Result<()> {
    let relname = relation_name(env, table)?;
    let ns_name = schema_name_of_relation(env, table)?;
    let changed: Vec<usize> = scan
        .items
        .iter()
        .enumerate()
        .filter(|(_, it)| it.is_rel && it.name == relname && qualifier_is(it.schema.as_deref(), &ns_name))
        .map(|(k, _)| k)
        .collect();
    let refnames: Vec<String> = changed.iter().map(|&k| scan.items[k].refname()).collect();
    let mode = bare_mode(scan, &changed, old, env);
    for j in 0..sig.len() {
        if scan.excluded[j] || !name_is(Some(sig[j].1), old) {
            continue;
        }
        if matches!(before(sig, j), Some(Token::Period)) {
            // Qualified reference: `ref.old`.
            let qualifier = j.checked_sub(2).and_then(|k| word_of(at(sig, k))).map(|(v, _)| v);
            if let Some(q) = qualifier {
                if refnames.iter().any(|r| r.as_str() == q) {
                    repl[sig[j].0] = Some(quote_identifier(new)?);
                }
            }
            continue;
        }
        if is_column_position(sig, j) {
            match mode {
                Bare::Rename => repl[sig[j].0] = Some(quote_identifier(new)?),
                Bare::Keep => {}
                Bare::Unknown => {
                    return Err(PgError::unimplemented(
                        "SQL-45",
                        format!("renaming unqualified column \"{old}\" in a view whose FROM clause has subqueries or several relations"),
                    ))
                }
            }
        }
    }
    Ok(())
}

/// Whether an unqualified column named `old` belongs to the changed table.
fn bare_mode(scan: &FromScan, changed: &[usize], old: &str, env: &CatalogEnv) -> Bare {
    if scan.unknown > 0 {
        return Bare::Unknown;
    }
    match changed {
        [] => Bare::Keep,
        [only] => {
            for (k, it) in scan.items.iter().enumerate() {
                if k == *only {
                    continue;
                }
                match env.resolve_relation(it.schema.as_deref(), &it.name) {
                    Ok(rel) => {
                        if rel.columns.iter().any(|c| !c.dropped && c.name.as_str() == old) {
                            return Bare::Unknown;
                        }
                    }
                    Err(_) => return Bare::Unknown,
                }
            }
            Bare::Rename
        }
        _ => Bare::Unknown,
    }
}

/// Renames of relation `old` (now `new`) inside a view query.
fn relation_view_rules(
    sig: &Sig<'_>,
    scan: &FromScan,
    oid: Oid,
    old: &str,
    new: &str,
    env: &CatalogEnv,
    repl: &mut [Option<String>],
) -> Result<()> {
    let ns_name = schema_name_of_relation(env, oid)?;
    let mut unaliased = false;
    for it in &scan.items {
        if it.is_rel && it.name.as_str() == old && qualifier_is(it.schema.as_deref(), &ns_name) {
            repl[sig[it.name_j].0] = Some(quote_identifier(new)?);
            if it.alias.is_none() {
                unaliased = true;
            }
        }
    }
    if unaliased {
        // Column qualifiers `old.col` now refer to the new reference name.
        for j in 0..sig.len() {
            if scan.excluded[j] || !name_is(Some(sig[j].1), old) {
                continue;
            }
            let qualifier = matches!(at(sig, j + 1), Some(Token::Period))
                && !matches!(before(sig, j), Some(Token::Period));
            if qualifier {
                repl[sig[j].0] = Some(quote_identifier(new)?);
            }
        }
    }
    Ok(())
}

/// Renames of a relation moved to another schema inside a view query.
fn relation_schema_view_rules(
    sig: &Sig<'_>,
    scan: &FromScan,
    oid: Oid,
    old_schema: Oid,
    new_schema: Oid,
    env: &CatalogEnv,
    repl: &mut [Option<String>],
) -> Result<()> {
    let relname = relation_name(env, oid)?;
    let old_name = namespace_name(env, old_schema)?;
    let new_name = namespace_name(env, new_schema)?;
    for it in &scan.items {
        if it.is_rel && it.name == relname && qualifier_is(it.schema.as_deref(), &old_name) {
            match it.schema_j {
                Some(sj) => repl[sig[sj].0] = Some(quote_identifier(&new_name)?),
                None => {
                    repl[sig[it.name_j].0] =
                        Some(format!("{}.{}", quote_identifier(&new_name)?, quote_identifier(&relname)?))
                }
            }
        }
    }
    Ok(())
}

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
    let scan = scan_from(&sig);
    let regclass = |s: &str| regclass_value(s, change, env);
    apply_common_rules(&sig, change, &regclass, &mut repl)?;
    apply_view_rules(&sig, &scan, change, &stored_names_env(sql, env, deps), &mut repl)?;
    let new_sql = lx.render(&repl)?;
    bind_view(&new_sql, &old_names, env, deps)
}

/// Parse, bind and deparse a rewritten view query.
fn bind_view(sql: &str, old_names: &[Option<String>], env: &CatalogEnv, deps: &[ObjectAddress]) -> Result<String> {
    bind_view_with(sql, old_names, env, &stored_names_env(sql, env, deps), DeparseOptions::default())
}

/// The env that binds stored text: it means what its dependencies say, whatever the renaming session's
/// search_path. A definition stored without any recorded dependencies has only that path to go by.
fn stored_names_env(sql: &str, env: &CatalogEnv, deps: &[ObjectAddress]) -> CatalogEnv {
    if deps.is_empty() {
        env.clone()
    } else {
        env.for_stored_text(sql, deps)
    }
}

/// `rule` of relation `table` with the texts `pg_get_ruledef(oid, true)` prints.
pub fn pretty_rule(env: &CatalogEnv, table: Oid, rule: &Rule) -> Result<Rule> {
    let opts = DeparseOptions { pretty_paren: true, ..DeparseOptions::default() };
    reprint_rule(env, env, table, rule, opts)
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
    let (sql, deps) = (&view.query.sql, &view.query.depends_on);
    let text = if deps.is_empty() {
        bind_view_with(sql, &names, env, env, opts)?
    } else {
        bind_view_with(sql, &names, env, &env.for_stored_text(sql, deps), opts)?
    };
    Ok(Some(text))
}

fn bind_view_with(
    sql: &str,
    old_names: &[Option<String>],
    env: &CatalogEnv,
    names: &CatalogEnv,
    opts: DeparseOptions,
) -> Result<String> {
    let raw = parse_one(sql)?;
    let query = match raw.parsed {
        Parsed::Ast(stmt) => match *stmt {
            Statement::Query(q) => q,
            _ => return Err(PgError::internal("could not bind a rewritten view query")),
        },
        Parsed::Extra(_) => return Err(PgError::internal("could not bind a rewritten view query")),
    };
    let ctx = BindContext {
        env: names,
        session: BindSession { database: String::new() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let src = SourceMap::new(sql);
    let mut b = Binder::new(&ctx, &src);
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
    fn from_scan_finds_items_aliases_and_subqueries() -> Result<()> {
        let text = " SELECT a,\n    x.n\n   FROM (scr_tmp.t\n     LEFT JOIN ( SELECT u.a AS n\n           FROM scr_tmp.u) x ON ((x.n = t.a))),\n     scr_tmp.u uu\n  WHERE (uu.d = 1);";
        let lx = lex(text)?;
        let sig = lx.significant();
        let scan = scan_from(&sig);
        assert_eq!(scan.unknown, 1);
        assert!(scan.items.iter().any(|i| i.name == "t" && i.alias.is_none()));
        assert!(scan.items.iter().any(|i| i.name == "u" && i.alias.as_deref() == Some("uu")));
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
