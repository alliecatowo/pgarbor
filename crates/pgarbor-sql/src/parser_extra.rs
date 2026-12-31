//! Hand parser for PostgreSQL statements `sqlparser` lacks (SQL-02). See `extra_stmt` for the AST.
//!
//! Called by `parser::parse` with the token vector of ONE statement chunk (already terminated by
//! `Token::EOF`). The functions use `sqlparser::parser::Parser` as a token cursor:
//! `Parser::new(&PostgreSqlDialect{}).with_tokens_with_locations(tokens)`, then the public helpers
//! `parse_keyword`, `parse_keywords`, `parse_one_of_keywords`, `expect_keyword`, `consume_token`,
//! `parse_object_name(false)`, `parse_identifier()`, `parse_literal_string()`, `parse_expr()`,
//! `parse_data_type()`, `parse_comma_separated(..)`, `peek_token()`, `next_token()`.
//!
//! Keywords are matched as unquoted words, case-insensitively, through local helpers. Several
//! PostgreSQL keywords used here (`CONCURRENTLY`, `ALLOW_CONNECTIONS`, `IS_TEMPLATE`, `NONE`, ...)
//! are not in sqlparser's keyword list, so `Parser::parse_keyword` cannot match them.
//!
//! Grammar sources: `src/backend/parser/gram.y` (PostgreSQL 18.6). Productions are cited per
//! function; the code is written from the grammar, not copied from it.
use pgarbor_common::Result;
use sqlparser::ast::Ident;
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::tokenizer::{Token, TokenWithSpan};

#[path = "parser_ext.rs"]
mod ext;
#[path = "parser_trigger.rs"]
mod trigger;
#[path = "parser_routine.rs"]
pub mod routine;
#[path = "parser_extra_txn.rs"]
mod txn;
#[path = "parser_extra_role.rs"]
mod role;
#[path = "parser_extra_alter.rs"]
mod alter;
#[path = "parser_extra_obj.rs"]
mod obj;
#[path = "parser_extra_cx.rs"]
mod cx;

use crate::extra_stmt::{ExtraStatement, RoutineKind};
use crate::nesting;
use crate::source::SourceMap;
use sqlparser::keywords::Keyword;
pub(crate) use cx::fail_at_token;
use cx::{conflicting, dotted_name, is_eof, is_word, parse_drop_behavior, parse_if_exists, role_spec, var_value, Cx};
use alter::{
    parse_alter_index, parse_alter_index_column, parse_alter_index_rename, parse_alter_partition_cmd,
    parse_alter_system, parse_alter_table_cluster, parse_alter_table_inherit, parse_alter_table_of,
    parse_alter_table_options, parse_alter_table_set_schema, parse_alter_type_owner,
    parse_alter_type_rename_attribute, parse_alter_type_set_schema, parse_alter_view,
    parse_alter_view_column_default, parse_alter_view_owner, parse_alter_view_rename, route,
    route_alter_target,
};
use obj::{
    parse_alter_all_in_tablespace, parse_alter_database, parse_alter_domain, parse_alter_matview,
    parse_alter_sequence, parse_create_database, parse_create_sequence, parse_tablespace,
};
use role::{
    is_parameter_grant, parse_alter_default_privileges, parse_alter_role, parse_create_role,
    parse_drop_database, parse_drop_owned, parse_grant_role, parse_parameter_grant,
    parse_reassign_owned, role_grant_form,
};
use txn::{
    ctas_execute, language_name, maintenance_kind, parse_checkpoint, parse_cluster,
    parse_comment_constraint, parse_comment_routine, parse_ctas_execute, parse_do,
    parse_large_object, parse_maintenance, parse_refresh, parse_reindex, parse_set_constraints,
    parse_transaction_modes, parse_two_phase, txn_deferrable_form,
};
pub(crate) use obj::column_option_list;

/// Does this chunk start with a keyword sequence that belongs to [`ExtraStatement`]?
///
/// Decision table over the first non-whitespace tokens (case-insensitive keywords):
/// * `REFRESH MATERIALIZED VIEW`, `REINDEX`, `CLUSTER`, `CHECKPOINT`, `SET CONSTRAINTS`,
///   `DO`, `DROP OWNED`, `REASSIGN OWNED`, `ALTER SEQUENCE`, `ALTER DOMAIN`, `ALTER DATABASE`,
///   `ALTER MATERIALIZED VIEW` -> true;
/// * recognized-unsupported PostgreSQL commands (the list in `extra_stmt` docs; also
///   `CREATE {RULE|CAST|TABLESPACE|FOREIGN TABLE|FOREIGN DATA WRAPPER|PUBLICATION|
///   SUBSCRIPTION|STATISTICS|LANGUAGE|ACCESS METHOD|TRANSFORM|AGGREGATE|CONVERSION|USER MAPPING|
///   [TRUSTED] [PROCEDURAL] LANGUAGE|TEMP...}`, `ALTER {SYSTEM|DEFAULT PRIVILEGES|RULE|PUBLICATION|
///   SUBSCRIPTION|EXTENSION|TABLESPACE|FOREIGN TABLE|...}`, `SECURITY LABEL`, `IMPORT FOREIGN
///   SCHEMA`, `PREPARE TRANSACTION`, `COMMIT PREPARED`, `ROLLBACK PREPARED`, `DROP {RULE|CAST|
///   FOREIGN TABLE|...}`) -> true (parsed to `Unsupported`);
/// * everything else -> false (handled by `sqlparser`).
///
/// `CREATE POLICY`, `MERGE`, cursors are parsed by sqlparser
/// and rejected by `classify`, not here.
pub fn is_extra_statement(tokens: &[TokenWithSpan]) -> Result<bool> {
    if ext::is_ext_statement(tokens) || trigger::is_trigger_statement(tokens) {
        return Ok(true);
    }
    let head = head_words(tokens);
    Ok(route(&head).is_some()
        || starts_with(&head, &["ALTER", "SYSTEM"])
        || txn_deferrable_form(tokens).is_some()
        || route_alter_target(tokens).is_some()
        || role_grant_form(tokens).is_some()
        || is_parameter_grant(tokens)
        || maintenance_kind(tokens).is_some()
        || ctas_execute(tokens).is_some())
}

/// Parse the chunk (tokens end with EOF) into an [`ExtraStatement`].
///
/// Grammar references: `src/backend/parser/gram.y` productions `RefreshMatViewStmt`, `ReindexStmt`,
/// `ClusterStmt`, `CheckPointStmt`, `ConstraintsSetStmt`, `DoStmt`, `AlterSeqStmt` (+ `SeqOptElem`),
/// `AlterDomainStmt`, `AlterDatabaseStmt`/`AlterDatabaseSetStmt`, `DropOwnedStmt`,
/// `ReassignOwnedStmt`, `AlterTableStmt` (ALTER MATERIALIZED VIEW forms).
/// Syntax errors are returned through `syntax_error::translate_parser_error`-compatible PgErrors
/// (`syntax error at or near "tok"` with `src.pos_of_span(tok.span)`); trailing tokens before EOF are
/// a syntax error at the first extra token. `DO`: the code is the single string literal (any form
/// `Parser::parse_literal_string` accepts, incl. `$$..$$`), optional `LANGUAGE ident` before or after.
/// Numbers in `SequenceOptionAst` keep sign and digits as text (`- 5` with the unary minus folded in).
/// `SERVER name [OPTIONS (...)]` up to the end of the statement.
pub(crate) fn parse_server_clause(
    tokens: Vec<TokenWithSpan>,
    src: &SourceMap,
) -> Result<(Ident, Vec<crate::ext_stmt::OptionElem>)> {
    let dialect = PostgreSqlDialect {};
    let mut cx = Cx {
        p: nesting::parser(&dialect, tokens.clone())?,
        tokens,
        src,
    };
    ext::server_clause(&mut cx)
}

/// `OPTIONS (name 'value', ...)`, all of `tokens`.
pub(crate) fn parse_option_list(tokens: Vec<TokenWithSpan>, src: &SourceMap) -> Result<Vec<crate::ext_stmt::OptionElem>> {
    let dialect = PostgreSqlDialect {};
    let mut cx = Cx {
        p: nesting::parser(&dialect, tokens.clone())?,
        tokens,
        src,
    };
    ext::create_options(&mut cx)
}

/// Does ALTER [FOREIGN] TABLE have an `OPTIONS (...)` action?
pub(crate) fn alters_table_options(tokens: &[TokenWithSpan]) -> bool {
    ext::alters_table_options(tokens)
}

pub fn parse_extra(
    tokens: Vec<TokenWithSpan>,
    src: &SourceMap,
    syntax_markers: &mut Vec<crate::table_layout::SyntaxMarkerEntry>,
) -> Result<ExtraStatement> {
    // Extensibility statements (amendment pgarbor-sql-rewrite-rls-merge): `parser_ext`; trigger
    // statements (amendment triggers-01): `parser_trigger`.
    let is_trigger = trigger::is_trigger_statement(&tokens);
    if is_trigger || ext::is_ext_statement(&tokens) {
        // Statistics expressions and publication row filters are SQL expressions, so they take the
        // SQL/XML and SQL/JSON rewrites.
        let tokens = if head_words(&tokens).iter().any(|w| w == "STATISTICS" || w == "PUBLICATION") {
            let tokens = crate::parser_xml::rewrite(&tokens, src, syntax_markers)?.unwrap_or(tokens);
            crate::parser_sqljson::rewrite(&tokens, src, syntax_markers)?.unwrap_or(tokens)
        } else {
            tokens
        };
        let dialect = PostgreSqlDialect {};
        let mut cx = Cx {
            p: nesting::parser(&dialect, tokens.clone())?,
            tokens,
            src,
        };
        return if is_trigger {
            trigger::parse(&mut cx).map(ExtraStatement::Trigger)
        } else {
            ext::parse(&mut cx).map(ExtraStatement::Ext)
        };
    }
    if let Some(at) = ctas_execute(&tokens) {
        return parse_ctas_execute(tokens, at, src, syntax_markers);
    }
    let head = head_words(&tokens);
    if starts_with(&head, &["ALTER", "SYSTEM"]) {
        let dialect = PostgreSqlDialect {};
        let cx = Cx { p: nesting::parser(&dialect, tokens.clone())?, tokens, src };
        return parse_alter_system(cx);
    }
    let route = route(&head).or_else(|| route_alter_target(&tokens).map(Route::Known));
    let maintenance = maintenance_kind(&tokens);
    let dialect = PostgreSqlDialect {};
    let mut cx = Cx {
        p: nesting::parser(&dialect, tokens.clone())?,
        tokens,
        src,
    };
    if let Some(vacuum) = maintenance {
        return parse_maintenance(&mut cx, vacuum);
    }
    if let Some(kind) = txn_deferrable_form(&cx.tokens) {
        return parse_transaction_modes(&mut cx, kind);
    }
    if let Some(grant) = role_grant_form(&cx.tokens) {
        return parse_grant_role(&mut cx, grant);
    }
    if is_parameter_grant(&cx.tokens) {
        return parse_parameter_grant(&mut cx);
    }
    match route {
        None => Err(cx.fail_here()),
        Some(Route::Unsupported(feature)) => Ok(unsupported(feature)),
        Some(Route::Known(k)) => match k {
            Known::Refresh => parse_refresh(&mut cx),
            Known::Reindex => parse_reindex(&mut cx),
            Known::Cluster => parse_cluster(&mut cx),
            Known::Checkpoint => parse_checkpoint(&mut cx),
            Known::TwoPhase => parse_two_phase(&mut cx),
            Known::SetConstraints => parse_set_constraints(&mut cx),
            Known::Do => parse_do(&mut cx),
            Known::DropOwned => parse_drop_owned(&mut cx),
            Known::DropDatabase => parse_drop_database(&mut cx),
            Known::Tablespace => parse_tablespace(&mut cx),
            Known::AlterAllInTablespace => parse_alter_all_in_tablespace(&mut cx),
            Known::ReassignOwned => parse_reassign_owned(&mut cx),
            Known::AlterSequence => parse_alter_sequence(&mut cx),
            Known::CreateSequence => parse_create_sequence(&mut cx),
            Known::CreateRole => parse_create_role(&mut cx),
            Known::AlterRole => parse_alter_role(&mut cx),
            Known::AlterDomain => parse_alter_domain(&mut cx),
            Known::AlterDefaultPrivileges => parse_alter_default_privileges(&mut cx),
            Known::AlterDatabase => parse_alter_database(&mut cx),
            Known::CreateDatabase => parse_create_database(&mut cx),
            Known::AlterMaterializedView if is_word(&cx.p.peek_nth_token(3), "ALL") => parse_alter_all_in_tablespace(&mut cx),
            Known::AlterMaterializedView => parse_alter_matview(&mut cx),
            Known::AlterIndex => parse_alter_index(&mut cx),
            Known::AlterView => parse_alter_view(&mut cx),
            Known::AlterViewColumnDefault => parse_alter_view_column_default(&mut cx),
            Known::AlterTypeSetSchema => parse_alter_type_set_schema(&mut cx),
            Known::AlterTypeOwner => parse_alter_type_owner(&mut cx),
            Known::AlterViewOwner => parse_alter_view_owner(&mut cx),
            Known::AlterViewRename => parse_alter_view_rename(&mut cx),
            Known::AlterTypeRenameAttribute => parse_alter_type_rename_attribute(&mut cx),
            Known::AlterTableSetSchema => parse_alter_table_set_schema(&mut cx),
            Known::AlterTableOptions => parse_alter_table_options(&mut cx),
            Known::AlterTableCluster => parse_alter_table_cluster(&mut cx),
            Known::AlterTableInherit => parse_alter_table_inherit(&mut cx),
            Known::AlterTableOf => parse_alter_table_of(&mut cx),
            Known::AlterIndexColumn => parse_alter_index_column(&mut cx),
            Known::AlterIndexRename => parse_alter_index_rename(&mut cx),
            Known::AlterPartitionCmd => parse_alter_partition_cmd(&mut cx),
            Known::CommentRoutine => parse_comment_routine(&mut cx),
            Known::CommentConstraint => parse_comment_constraint(&mut cx),
            Known::Rule => crate::rule_syntax::parse(&cx.tokens, cx.src).map(|r| ExtraStatement::Rule(Box::new(r))),
            Known::LargeObject => parse_large_object(&mut cx),
        },
    }
}

// ---------------------------------------------------------------------------------------------

// Statement head routing (no parsing; works on the token slice before the cursor exists)
// ---------------------------------------------------------------------------------------------

/// Statement kinds this module parses fully.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Known {
    AlterDefaultPrivileges,
    Refresh,
    Reindex,
    Cluster,
    Checkpoint,
    TwoPhase,
    SetConstraints,
    Do,
    DropOwned,
    DropDatabase,
    Tablespace,
    AlterAllInTablespace,
    ReassignOwned,
    AlterSequence,
    AlterDomain,
    AlterDatabase,
    AlterMaterializedView,
    /// `ALTER INDEX [IF EXISTS] name {SET|RESET (...) | SET TABLESPACE t, ...}` and
    /// `ALTER INDEX ALL IN TABLESPACE t SET TABLESPACE u`.
    AlterIndex,
    /// `ALTER VIEW [IF EXISTS] name {SET|RESET (...)}, ...`.
    AlterView,
    /// `ALTER VIEW [IF EXISTS] name ALTER [COLUMN] c {SET DEFAULT e | DROP DEFAULT}`.
    AlterViewColumnDefault,
    /// `ALTER TYPE name SET SCHEMA s`.
    AlterTypeSetSchema,
    /// `ALTER TYPE name OWNER TO role`.
    AlterTypeOwner,
    /// `ALTER VIEW [IF EXISTS] name OWNER TO role`.
    AlterViewOwner,
    AlterViewRename,
    AlterTypeRenameAttribute,
    /// `ALTER TABLE [IF EXISTS] [ONLY] name RESET (..)` (sqlparser has no such ALTER TABLE action).
    AlterTableOptions,
    /// `ALTER TABLE [IF EXISTS] [ONLY] name SET SCHEMA s` (sqlparser has no such ALTER TABLE action).
    AlterTableSetSchema,
    /// `ALTER TABLE [IF EXISTS] [ONLY] name CLUSTER ON idx` / `SET WITHOUT CLUSTER`.
    AlterTableCluster,
    AlterTableInherit,
    /// `ALTER TABLE [IF EXISTS] [ONLY] name OF type` / `NOT OF`.
    AlterTableOf,
    /// `ALTER INDEX [IF EXISTS] name ALTER [COLUMN] {column|n} SET STATISTICS n` (always 0A000 after parsing).
    AlterIndexColumn,
    /// `ALTER INDEX IF EXISTS name RENAME TO new` (sqlparser's `ALTER INDEX .. RENAME` has no `IF EXISTS`).
    AlterIndexRename,
    /// `ALTER {TABLE|INDEX} name {ATTACH|DETACH} PARTITION ..` (always 0A000 after parsing).
    AlterPartitionCmd,
    /// `CREATE [GLOBAL|LOCAL] [TEMP|TEMPORARY|UNLOGGED] SEQUENCE ...` (options in any order).
    CreateSequence,
    /// `CREATE {ROLE|USER|GROUP} ...` (options in any order, signed numbers).
    CreateRole,
    /// `ALTER {ROLE|USER} name [WITH] options` (not RENAME / SET / RESET / IN DATABASE).
    AlterRole,
    /// `COMMENT ON {FUNCTION|PROCEDURE|ROUTINE} name [(argument list)] IS ...` (sqlparser has no
    /// argument list for COMMENT, and no ROUTINE object kind).
    CommentRoutine,
    /// `COMMENT ON CONSTRAINT`: sqlparser does not parse the object kind.
    CommentConstraint,
    Rule,
    CreateDatabase,
    /// `ALTER LARGE OBJECT` and `COMMENT ON LARGE OBJECT` (not in sqlparser).
    LargeObject,
}

/// Where a chunk goes: a fully parsed statement, or a recognized-but-unsupported feature name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    Known(Known),
    Unsupported(&'static str),
}

/// Upper-cased unquoted words of the chunk's first significant tokens (`(` for itself, `""` for any other token),
/// normalized so that `CREATE OR REPLACE` and `CREATE [TRUSTED] [PROCEDURAL] LANGUAGE` match the
/// plain patterns. Whitespace and comments are skipped.
fn head_words(tokens: &[TokenWithSpan]) -> Vec<String> {
    let mut head: Vec<String> = tokens
        .iter()
        .filter(|t| !matches!(t.token, Token::Whitespace(_)))
        .take(6)
        .map(|t| match &t.token {
            Token::Word(w) if w.quote_style.is_none() => w.value.to_ascii_uppercase(),
            Token::LParen => "(".to_string(),
            _ => String::new(),
        })
        .collect();
    if head.len() >= 3 && head[0] == "CREATE" && head[1] == "OR" && head[2] == "REPLACE" {
        head.drain(1..3);
    }
    if at(&head, 0, "CREATE") {
        while at(&head, 1, "TRUSTED") || at(&head, 1, "PROCEDURAL") {
            head.remove(1);
        }
    }
    // gram.y `ALTER opt_procedural LANGUAGE` / `DROP opt_procedural LANGUAGE`.
    if (at(&head, 0, "ALTER") || at(&head, 0, "DROP")) && at(&head, 1, "PROCEDURAL") && at(&head, 2, "LANGUAGE") {
        head.remove(1);
    }
    head
}

fn at(head: &[String], i: usize, kw: &str) -> bool {
    head.get(i).is_some_and(|h| h.as_str() == kw)
}

fn starts_with(head: &[String], pat: &[&str]) -> bool {
    head.len() >= pat.len() && pat.iter().zip(head.iter()).all(|(p, h)| h.as_str() == *p)
}

fn unsupported(feature: &str) -> ExtraStatement {
    ExtraStatement::Unsupported { feature: feature.to_string() }
}

/// Result of a sub-grammar that may turn out to be a recognized-but-unsupported form.
enum Parsed<T> {
    Value(T),
    Unsupported(&'static str),
}

#[cfg(test)]
#[path = "parser_extra_tests.rs"]
mod tests;
