//! [`SqlPrinter`]: stored definitions bound again and printed with the names the asking session needs
//! (`pgarbor_catalog::printer`, amendment pgarbor-catalog-definition-printer).
use pgarbor_catalog::model::{Relation, Rule, TypeDef};
use pgarbor_catalog::printer::{DefinitionPrinter, PrintStyle, TextOwner};
use pgarbor_catalog::{CatalogEnv, SearchPath, StoredExpr};
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_types::{oids, TypeEnv, TypeId};
use pgarbor_types::catalog_data::CastContext;

use crate::binder::coerce::coerce_strict;
use crate::binder::context::{Binder, BoundArg, ExprCtx};
use crate::ir::{BoundExpr, CoercionForm, ExprKind};
use crate::binder::ddl_policy::policy_ctx;
use crate::binder::ddl_trigger::reprint_condition;
use crate::binder::expr::bind_expr;
use crate::binder::routine::reprint_body;
use crate::binder::rule_ddl::reprint_rule;
use crate::binder::stored::{
    bind_relation_expr, deparse_domain_check, print_converted_expr, print_relation_expr, table_expr_scope,
    with_transition_scope,
};
use crate::deparse::DeparseOptions;
use crate::nodetree::TreeWriter;
use crate::parser::parse_expr_with_markers;
use pgarbor_types::Datum;
use crate::rewrite::{bind_view_with, with_binder};

/// Installed in every session environment (`CatalogEnv::with_printer`).
#[derive(Clone, Copy, Debug, Default)]
pub struct SqlPrinter;

impl DefinitionPrinter for SqlPrinter {
    fn print(&self, env: &CatalogEnv, owner: TextOwner<'_>, stored: &StoredExpr, style: PrintStyle) -> Result<String> {
        // Printing a definition takes no privilege on what it names.
        let reader = env.with_full_privileges();
        let recorded = print_as(&reader.for_stored_text(&stored.sql, &stored.depends_on), env, owner, stored, style);
        let printed = match recorded {
            // Text of older versions has no dependencies on record; only the path can say what it names.
            Err(_) if stored.depends_on.is_empty() => print_as(&reader, env, owner, stored, style),
            printed => printed,
        };
        printed.map_err(unplaced)
    }

    fn node_tree(&self, env: &CatalogEnv, owner: TextOwner<'_>, stored: &StoredExpr, target: Option<TypeId>) -> Result<String> {
        // As `print`: the text is bound with the names it was written with, and takes no privilege.
        let reader = env.with_full_privileges();
        let written = tree_as(&reader.for_stored_text(&stored.sql, &stored.depends_on), env, owner, stored, target);
        match written {
            Err(_) if stored.depends_on.is_empty() => tree_as(&reader, env, owner, stored, target),
            written => written,
        }
    }

    fn const_node(&self, env: &CatalogEnv, value: &Datum, ty: TypeId, collation: Oid) -> Result<String> {
        let own = env.type_info(ty.oid).map_or(0, |t| t.collation);
        let collation = if collation == 0 { own } else { collation };
        TreeWriter::new(env, Vec::new(), false).constant(value, ty, collation)
    }

    fn restyle(&self, env: &CatalogEnv, rel: Oid, text: &str, style: PrintStyle) -> Result<String> {
        let owner = if rel == 0 { TextOwner::Constant } else { TextOwner::Relation(rel) };
        let stored = StoredExpr { sql: text.to_string(), ..StoredExpr::default() };
        print_as(&env.with_full_privileges(), env, owner, &stored, style).map_err(unplaced)
    }

    fn check_relations(&self, text: &str) -> Result<()> {
        if reads_new_row(text)? {
            return Err(PgError::new(
                pgarbor_common::SqlState::INVALID_PARAMETER_VALUE,
                "expression contains variables of more than one relation",
            ));
        }
        Ok(())
    }

    fn print_rule(&self, env: &CatalogEnv, table: Oid, rule: &Rule, style: PrintStyle) -> Result<Rule> {
        // The executable texts are written for an empty search_path.
        let reader = env.with_full_privileges();
        let reader = reader.with_current_user(reader.current_user(), &SearchPath { items: Vec::new() })?;
        reprint_rule(&reader, env, table, rule, options(style)).map_err(unplaced)
    }
}

/// A `ROW(...)` is written for the attributes its composite type had. Converting it to `ty` again puts
/// them where the type has them now.
fn placed_row(b: &mut Binder, bound: BoundExpr, ty: Oid) -> Result<BoundExpr> {
    let composite = b.env.type_info(ty).is_some_and(|t| matches!(t.typtype, b'c' | b'd'));
    if !(composite && bound.ty.oid == oids::RECORD && matches!(bound.kind, ExprKind::Row(_))) {
        return Ok(bound);
    }
    let arg = BoundArg::new(bound, None);
    coerce_strict(b, &arg, TypeId::of(ty), CastContext::Assignment, CoercionForm::Implicit)
}

/// Whether `text` reads a column of the `new` row of a trigger condition. PG gives that row its own range
/// table entry (varno 2), so `pg_get_expr` over a relation cannot show it. Only an unquoted `new` followed by
/// a dot names the row; a quoted or bare `new` is a column of the relation.
fn reads_new_row(text: &str) -> Result<bool> {
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::tokenizer::{Token, Tokenizer};
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, text)
        .tokenize()
        .map_err(|e| PgError::internal(format!("stored expression does not tokenize: {e}")))?;
    let significant: Vec<&Token> = tokens.iter().filter(|t| !matches!(t, Token::Whitespace(_))).collect();
    Ok(significant.windows(2).any(|w| {
        matches!(w[0], Token::Word(word) if word.quote_style.is_none() && word.value.eq_ignore_ascii_case("new"))
            && matches!(w[1], Token::Period)
    }))
}

/// A position in stored text says nothing about the statement that asked.
fn unplaced(mut e: PgError) -> PgError {
    e.position = None;
    e
}

fn options(style: PrintStyle) -> DeparseOptions {
    DeparseOptions { pretty_paren: style.pretty, wrap_column: style.wrap_column, ..DeparseOptions::default() }
}

fn relation(env: &CatalogEnv, oid: Oid) -> Result<&Relation> {
    env.snapshot()
        .relation(oid)
        .ok_or_else(|| PgError::internal(format!("could not open relation with OID {oid} for its definition")))
}

/// `stored` bound with the names of `names` and printed for `env`.
fn print_as(
    names: &CatalogEnv,
    env: &CatalogEnv,
    owner: TextOwner<'_>,
    stored: &StoredExpr,
    style: PrintStyle,
) -> Result<String> {
    let opts = options(style);
    let sql = stored.sql.as_str();
    let _casts = names.enter_stored_casts(stored);
    if let TextOwner::View(view) = owner {
        let columns: Vec<Option<String>> =
            relation(env, view)?.columns.iter().filter(|c| !c.dropped).map(|c| Some(c.name.clone())).collect();
        return bind_view_with(sql, &columns, names, env, opts, env.io_config());
    }
    with_binder(names, sql, |b: &mut Binder| {
        b.storing_definition = true;
        match owner {
            TextOwner::Relation(oid) => {
                let (ast, markers) = parse_expr_with_markers(sql)?;
                let mut bound = b.with_extra_markers(markers, |b| bind_relation_expr(b, &ast, oid, policy_ctx()))?;
                let rel = relation(env, oid)?;
                // A column default that is a `ROW(...)` is printed for the column's type as it is now.
                let column = rel.columns.iter().find(|c| c.default.as_ref().is_some_and(|d| d.expr == *stored));
                if let Some(column) = column {
                    bound = placed_row(b, bound, column.type_id.oid)?;
                }
                // `pg_get_expr` gets the text alone: a default is one that a column lists this way.
                let converted = opts.pretty_paren
                    && rel.columns.iter().any(|c| {
                        c.type_id.oid != bound.ty.oid
                            && c.default.as_ref().is_some_and(|d| env.list_stored(owner, &d.expr) == sql)
                    });
                match converted {
                    true => print_converted_expr(env, &bound, rel, opts),
                    false => print_relation_expr(env, &bound, Some(rel), opts),
                }
            }
            TextOwner::Constant => {
                let (ast, markers) = parse_expr_with_markers(sql)?;
                let bound = b.with_extra_markers(markers, |b| bind_expr(b, &ast, policy_ctx()))?;
                print_relation_expr(env, &bound, None, opts)
            }
            TextOwner::Argument(ty) => {
                let (ast, markers) = parse_expr_with_markers(sql)?;
                let bound = b.with_extra_markers(markers, |b| bind_expr(b, &ast, policy_ctx()))?;
                let bound = placed_row(b, bound, ty)?;
                print_relation_expr(env, &bound, None, opts)
            }
            TextOwner::Domain(oid) => {
                let base = match env.snapshot().type_obj(oid).map(|t| &t.def) {
                    Some(TypeDef::Domain { base, .. }) => *base,
                    _ => return Err(PgError::internal(format!("type {oid} is not a domain"))),
                };
                table_expr_scope(b, "domain", &[("value".to_string(), base)])?;
                let bound = parse_expr_with_markers(sql)
                    .and_then(|(ast, markers)| b.with_extra_markers(markers, |b| bind_expr(b, &ast, ExprCtx::check())));
                b.scopes.pop();
                deparse_domain_check(env, &bound?, opts)
            }
            TextOwner::Trigger(oid) => reprint_condition(b, env, sql, relation(env, oid)?, None, opts),
            TextOwner::Routine(f) => {
                let io = b.ctx.io_config.clone();
                reprint_body(b, env, f, stored, &io)
            }
            TextOwner::View(_) => Err(PgError::internal("a view query is printed by itself")),
        }
    })
}

/// `stored` bound with the names of `names` and written as a `pg_node_tree`.
fn tree_as(
    names: &CatalogEnv,
    env: &CatalogEnv,
    owner: TextOwner<'_>,
    stored: &StoredExpr,
    target: Option<TypeId>,
) -> Result<String> {
    let sql = stored.sql.as_str();
    let _casts = names.enter_stored_casts(stored);
    with_binder(names, sql, |b: &mut Binder| {
        b.storing_definition = true;
        let converted = |b: &mut Binder, bound: BoundExpr| match &target {
            Some(to) if to.oid != bound.ty.oid || to.typmod != bound.ty.typmod => {
                let arg = BoundArg::new(bound, None);
                coerce_strict(b, &arg, *to, CastContext::Assignment, CoercionForm::Implicit)
            }
            _ => Ok(bound),
        };
        match owner {
            TextOwner::Relation(oid) => {
                let (ast, markers) = parse_expr_with_markers(sql)?;
                let bound = b.with_extra_markers(markers, |b| bind_relation_expr(b, &ast, oid, policy_ctx()))?;
                let bound = converted(b, bound)?;
                TreeWriter::new(env, vec![relation(env, oid)?], false).expr(&bound)
            }
            TextOwner::Constant | TextOwner::Argument(_) => {
                let (ast, markers) = parse_expr_with_markers(sql)?;
                let bound = b.with_extra_markers(markers, |b| bind_expr(b, &ast, policy_ctx()))?;
                let bound = converted(b, bound)?;
                TreeWriter::new(env, Vec::new(), false).expr(&bound)
            }
            TextOwner::Domain(oid) => {
                let base = match env.snapshot().type_obj(oid).map(|t| &t.def) {
                    Some(TypeDef::Domain { base, .. }) => *base,
                    _ => return Err(PgError::internal(format!("type {oid} is not a domain"))),
                };
                table_expr_scope(b, "domain", &[("value".to_string(), base)])?;
                let bound = parse_expr_with_markers(sql)
                    .and_then(|(ast, markers)| b.with_extra_markers(markers, |b| bind_expr(b, &ast, ExprCtx::check())));
                b.scopes.pop();
                TreeWriter::new(env, Vec::new(), true).expr(&bound?)
            }
            TextOwner::Trigger(oid) => {
                let rel = relation(env, oid)?;
                let (ast, markers) = parse_expr_with_markers(sql)?;
                let bound = b.with_extra_markers(markers, |b| {
                    with_transition_scope(b, rel, None, |b| bind_expr(b, &ast, ExprCtx::check()))
                })?;
                TreeWriter::new(env, vec![rel, rel], false).expr(&bound)
            }
            TextOwner::Routine(_) | TextOwner::View(_) => {
                Err(PgError::unimplemented("DDL-NODE-TREE", "pg_node_tree of a query is not supported"))
            }
        }
    })
}
