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
use crate::extra_stmt::{AlterTablespaceAction, GrantedRole, LargeObjectAction, RoutineSetting};
use crate::ir::stmt::TransactionStmt;
use pgarbor_catalog::ddl::tablespace::MovedKind;
use pgarbor_common::{PgError, Result, SqlState};
use sqlparser::ast::{ArgMode, DataType, Expr, ForValues, Ident, ObjectName, ObjectNamePart, OperateFunctionArg};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::keywords::Keyword;
use sqlparser::parser::{Parser, ParserError};
use sqlparser::tokenizer::{Token, TokenWithSpan};

#[path = "parser_ext.rs"]
mod ext;
#[path = "parser_trigger.rs"]
mod trigger;
#[path = "parser_routine.rs"]
pub mod routine;

use crate::diag;
use pgarbor_catalog::ddl::spec::IndexColumnSpec;
use crate::extra_stmt::{
    AlterDatabaseAction, AlterDefaultPrivileges, AlterDomainAction, AlterMatViewAction, AlterSequenceAction,
    ColumnAttrAction, DatabaseOption, DatabaseOptionValue, DefaultAclObject, ExtraStatement, MaintenanceOption, MaintenanceTarget, MatViewCmd,
    ParameterGrant,
    ReindexKind, RelOptionAction, RoleOptionAst, RoleOptionItem, RoleStmtKind, RoutineKind, SequenceOptionAst,
    TxnCommandKind,
};
use crate::nesting;
use crate::source::SourceMap;
use crate::syntax_error::location_from_message;

/// Does this chunk start with a keyword sequence that belongs to [`ExtraStatement`]?
///
/// Decision table over the first non-whitespace tokens (case-insensitive keywords):
/// * `REFRESH MATERIALIZED VIEW`, `REINDEX`, `CLUSTER`, `CHECKPOINT`, `SET CONSTRAINTS`,
///   `DO`, `DROP OWNED`, `REASSIGN OWNED`, `ALTER SEQUENCE`, `ALTER DOMAIN`, `ALTER DATABASE`,
///   `ALTER MATERIALIZED VIEW`, `ALTER OPERATOR` (not FAMILY/CLASS) -> true;
/// * recognized-unsupported PostgreSQL commands (the list in `extra_stmt` docs; also
///   `CREATE {RULE|CAST|TABLESPACE|FOREIGN TABLE|FOREIGN DATA WRAPPER|PUBLICATION|
///   SUBSCRIPTION|STATISTICS|LANGUAGE|ACCESS METHOD|TRANSFORM|AGGREGATE|CONVERSION|USER MAPPING|
///   [TRUSTED] [PROCEDURAL] LANGUAGE|TEMP...}`, `ALTER {SYSTEM|DEFAULT PRIVILEGES|RULE|PUBLICATION|
///   SUBSCRIPTION|EXTENSION|TABLESPACE|FOREIGN TABLE|...}`, `SECURITY LABEL`, `IMPORT FOREIGN
///   SCHEMA`, `PREPARE TRANSACTION`, `COMMIT PREPARED`, `ROLLBACK PREPARED`, `DROP {RULE|CAST|
///   FOREIGN TABLE|...}`) -> true (parsed to `Unsupported`);
/// * everything else -> false (handled by `sqlparser`).
/// `CREATE EXTENSION`, `CREATE POLICY`, `MERGE`, cursors are parsed by sqlparser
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

pub fn parse_extra(tokens: Vec<TokenWithSpan>, src: &SourceMap) -> Result<ExtraStatement> {
    // Extensibility statements (amendment pgarbor-sql-rewrite-rls-merge): `parser_ext`; trigger
    // statements (amendment triggers-01): `parser_trigger`.
    let is_trigger = trigger::is_trigger_statement(&tokens);
    if is_trigger || ext::is_ext_statement(&tokens) {
        // Statistics expressions and publication row filters are SQL expressions, so they take the
        // SQL/XML and SQL/JSON rewrites.
        let tokens = if head_words(&tokens).iter().any(|w| w == "STATISTICS" || w == "PUBLICATION") {
            let tokens = crate::parser_xml::rewrite(&tokens, src)?.unwrap_or(tokens);
            crate::parser_sqljson::rewrite(&tokens, src)?.unwrap_or(tokens)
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
        return parse_ctas_execute(tokens, at, src);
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
            Known::AlterOperator => parse_alter_operator(&mut cx),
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
            Known::CreateExtension => parse_create_extension_unsupported(&mut cx),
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
    /// `CREATE EXTENSION [IF NOT EXISTS] name` followed by options without `WITH` (always 0A000 after parsing).
    CreateExtension,
    /// `ALTER INDEX [IF EXISTS] name ALTER [COLUMN] {column|n} SET STATISTICS n` (always 0A000 after parsing).
    AlterIndexColumn,
    /// `ALTER INDEX IF EXISTS name RENAME TO new` (sqlparser's `ALTER INDEX .. RENAME` has no `IF EXISTS`).
    AlterIndexRename,
    /// `ALTER {TABLE|INDEX} name {ATTACH|DETACH} PARTITION ..` (always 0A000 after parsing).
    AlterPartitionCmd,
    /// `ALTER OPERATOR name (types) {SET (...) | OWNER TO | SET SCHEMA}` (always 0A000 after parsing).
    AlterOperator,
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

/// Leading keyword sequences of the fully parsed statements (checked first).
const KNOWN_HEADS: &[(&[&str], Known)] = &[
    (&["REFRESH", "MATERIALIZED", "VIEW"], Known::Refresh),
    (&["REINDEX"], Known::Reindex),
    (&["CLUSTER"], Known::Cluster),
    (&["CHECKPOINT"], Known::Checkpoint),
    (&["COMMIT", "PREPARED"], Known::TwoPhase),
    (&["ROLLBACK", "PREPARED"], Known::TwoPhase),
    (&["SET", "CONSTRAINTS"], Known::SetConstraints),
    (&["DO"], Known::Do),
    (&["DROP", "OWNED"], Known::DropOwned),
    (&["DROP", "DATABASE"], Known::DropDatabase),
    (&["CREATE", "TABLESPACE"], Known::Tablespace),
    (&["ALTER", "TABLESPACE"], Known::Tablespace),
    (&["DROP", "TABLESPACE"], Known::Tablespace),
    (&["CREATE", "DATABASE"], Known::CreateDatabase),
    (&["REASSIGN", "OWNED"], Known::ReassignOwned),
    (&["ALTER", "SEQUENCE"], Known::AlterSequence),
    (&["ALTER", "DOMAIN"], Known::AlterDomain),
    (&["ALTER", "DEFAULT", "PRIVILEGES"], Known::AlterDefaultPrivileges),
    (&["ALTER", "DATABASE"], Known::AlterDatabase),
    (&["ALTER", "MATERIALIZED", "VIEW"], Known::AlterMaterializedView),
    (&["COMMENT", "ON", "FUNCTION"], Known::CommentRoutine),
    (&["COMMENT", "ON", "PROCEDURE"], Known::CommentRoutine),
    (&["COMMENT", "ON", "ROUTINE"], Known::CommentRoutine),
    (&["COMMENT", "ON", "CONSTRAINT"], Known::CommentConstraint),
    (&["CREATE", "RULE"], Known::Rule),
    (&["ALTER", "RULE"], Known::Rule),
    (&["DROP", "RULE"], Known::Rule),
    (&["COMMENT", "ON", "RULE"], Known::Rule),
    (&["COMMENT", "ON", "LARGE"], Known::LargeObject),
    (&["ALTER", "LARGE"], Known::LargeObject),
];

/// Recognized PostgreSQL commands PGArbor does not implement; the feature text is the 0A000 subject.
const UNSUPPORTED_HEADS: &[(&[&str], &str)] = &[
    (&["CREATE", "CAST"], "CREATE CAST"),
    (&["CREATE", "PUBLICATION"], "CREATE PUBLICATION"),
    (&["CREATE", "SUBSCRIPTION"], "CREATE SUBSCRIPTION"),
    (&["CREATE", "AGGREGATE"], "CREATE AGGREGATE"),
    (&["CREATE", "CONVERSION"], "CREATE CONVERSION"),
    (&["CREATE", "DEFAULT", "CONVERSION"], "CREATE CONVERSION"),
    (&["ALTER", "TEXT", "SEARCH"], "ALTER TEXT SEARCH"),
    (&["ALTER", "PUBLICATION"], "ALTER PUBLICATION"),
    (&["ALTER", "SUBSCRIPTION"], "ALTER SUBSCRIPTION"),
    (&["ALTER", "EXTENSION"], "ALTER EXTENSION"),
    (&["ALTER", "ACCESS", "METHOD"], "ALTER ACCESS METHOD"),
    (&["ALTER", "CONVERSION"], "ALTER CONVERSION"),
    (&["DROP", "CAST"], "DROP CAST"),
    (&["DROP", "PUBLICATION"], "DROP PUBLICATION"),
    (&["DROP", "SUBSCRIPTION"], "DROP SUBSCRIPTION"),
    (&["DROP", "CONVERSION"], "DROP CONVERSION"),
    (&["DROP", "AGGREGATE"], "DROP AGGREGATE"),
];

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

/// Heads that need more than a fixed prefix: CREATE SEQUENCE with its optional persistence words,
/// CREATE ROLE|USER|GROUP, and every form of ALTER ROLE|USER but RENAME.
fn route_special(head: &[String]) -> Option<Known> {
    if at(head, 0, "CREATE") {
        let mut i = 1;
        while ["GLOBAL", "LOCAL", "TEMP", "TEMPORARY", "UNLOGGED"].iter().any(|w| at(head, i, w)) {
            i += 1;
        }
        if at(head, i, "SEQUENCE") {
            return Some(Known::CreateSequence);
        }
        if (at(head, 1, "ROLE") || at(head, 1, "GROUP") || at(head, 1, "USER")) && !user_mapping(head) {
            return Some(Known::CreateRole);
        }
    }
    if at(head, 0, "ALTER") && (at(head, 1, "ROLE") || at(head, 1, "USER")) && !user_mapping(head) {
        if head.len() >= 3 && !at(head, 3, "RENAME") {
            return Some(Known::AlterRole);
        }
    }
    if at(head, 0, "ALTER") && at(head, 1, "GROUP") {
        return Some(Known::AlterRole);
    }
    // `PREPARE transaction AS ...` and `PREPARE transaction (types) AS ...` name a prepared statement.
    if at(head, 0, "PREPARE") && at(head, 1, "TRANSACTION") && !at(head, 2, "AS") && !at(head, 2, "(") {
        return Some(Known::TwoPhase);
    }
    // `ALTER OPERATOR FAMILY` and `ALTER OPERATOR CLASS` are sqlparser's, not this form.
    if at(head, 0, "ALTER") && at(head, 1, "OPERATOR") && !at(head, 2, "FAMILY") && !at(head, 2, "CLASS") {
        return Some(Known::AlterOperator);
    }
    None
}

/// `{CREATE|ALTER|DROP} USER MAPPING FOR|IF ...` is a foreign-data command, not a role.
fn user_mapping(head: &[String]) -> bool {
    at(head, 1, "USER") && at(head, 2, "MAPPING") && (at(head, 3, "FOR") || at(head, 3, "IF"))
}

fn route(head: &[String]) -> Option<Route> {
    if let Some(k) = route_special(head) {
        return Some(Route::Known(k));
    }
    for (pat, k) in KNOWN_HEADS {
        if starts_with(head, pat) {
            return Some(Route::Known(*k));
        }
    }
    for (pat, feature) in UNSUPPORTED_HEADS {
        if starts_with(head, pat) {
            return Some(Route::Unsupported(*feature));
        }
    }
    None
}

/// `ALTER INDEX`, `ALTER VIEW` and `ALTER TYPE` forms whose target name may be qualified (`s.i`), so
/// the fixed-prefix table in [`route`] cannot see the action word. The word after the optional
/// `IF EXISTS` and the dotted name decides: `SET (` / `RESET (` for indexes and views, `SET TABLESPACE`
/// for indexes, `ALL IN TABLESPACE` for indexes, `SET SCHEMA` for types, `ALTER [COLUMN]` for indexes,
/// and `ADD|DROP|ALTER ATTRIBUTE` for composite types.
fn route_alter_target(tokens: &[TokenWithSpan]) -> Option<Known> {
    let sig: Vec<&Token> = tokens.iter().map(|t| &t.token).filter(|t| !matches!(t, Token::Whitespace(_))).collect();
    let word = |i: usize| -> Option<String> {
        match sig.get(i) {
            Some(Token::Word(w)) if w.quote_style.is_none() => Some(w.value.to_ascii_uppercase()),
            _ => None,
        }
    };
    let is = |i: usize, kw: &str| word(i).as_deref() == Some(kw);
    if is(0, "CREATE") && is(1, "EXTENSION") {
        let mut i = 2;
        if is(i, "IF") && is(i + 1, "NOT") && is(i + 2, "EXISTS") {
            i += 3;
        }
        // The name, then an option keyword with no `WITH` (sqlparser only accepts `WITH SCHEMA ..`).
        return (matches!(sig.get(i), Some(Token::Word(_)))
            && ["SCHEMA", "VERSION", "FROM", "CASCADE"].iter().any(|kw| is(i + 1, kw)))
        .then_some(Known::CreateExtension);
    }
    if !is(0, "ALTER") {
        return None;
    }
    let kind = if is(1, "INDEX") {
        "INDEX"
    } else if is(1, "VIEW") {
        "VIEW"
    } else if is(1, "TYPE") {
        "TYPE"
    } else if is(1, "TABLE") {
        "TABLE"
    } else {
        return None;
    };
    if matches!(kind, "INDEX" | "TABLE") && is(2, "ALL") && is(3, "IN") && is(4, "TABLESPACE") {
        return Some(Known::AlterAllInTablespace);
    }
    let mut i = 2;
    let mut has_if_exists = false;
    if is(i, "IF") && is(i + 1, "EXISTS") {
        i += 2;
        has_if_exists = true;
    }
    if kind == "TABLE" && is(i, "ONLY") {
        i += 1;
    }
    loop {
        if !matches!(sig.get(i), Some(Token::Word(_))) {
            return None;
        }
        i += 1;
        if !matches!(sig.get(i), Some(Token::Period)) {
            break;
        }
        i += 1;
    }
    // `name *` (the descendants too, which is the default).
    if kind == "TABLE" && matches!(sig.get(i), Some(Token::Mul)) && matches!(word(i + 1).as_deref(), Some("INHERIT" | "NO" | "OF" | "NOT")) {
        i += 1;
    }
    let lparen = matches!(sig.get(i + 1), Some(Token::LParen));
    let mut depth = 0usize;
    let listed = sig.iter().any(|t| {
        match t {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            Token::Comma => return depth == 0,
            _ => {}
        }
        false
    });
    match (kind, word(i).as_deref()) {
        ("INDEX", Some("SET")) if lparen || is(i + 1, "TABLESPACE") => Some(Known::AlterIndex),
        ("INDEX", Some("RESET")) if lparen => Some(Known::AlterIndex),
        ("INDEX", Some("ALTER")) => Some(Known::AlterIndexColumn),
        ("INDEX", Some("RENAME")) if has_if_exists && is(i + 1, "TO") => Some(Known::AlterIndexRename),
        ("INDEX", Some("ATTACH")) | ("TABLE", Some("ATTACH" | "DETACH")) if is(i + 1, "PARTITION") => {
            Some(Known::AlterPartitionCmd)
        }
        ("VIEW", Some("SET")) | ("VIEW", Some("RESET")) if lparen => Some(Known::AlterView),
        ("VIEW", Some("SET")) if is(i + 1, "TABLESPACE") => Some(Known::AlterView),
        ("VIEW", Some("ALTER")) => Some(Known::AlterViewColumnDefault),
        ("TYPE", Some("SET")) if is(i + 1, "SCHEMA") => Some(Known::AlterTypeSetSchema),
        ("TABLE", Some("SET")) if is(i + 1, "SCHEMA") => Some(Known::AlterTableSetSchema),
        ("TABLE", Some("RESET")) if lparen => Some(Known::AlterTableOptions),
        ("TABLE", Some("INHERIT")) if !listed => Some(Known::AlterTableInherit),
        ("TABLE", Some("NO")) if is(i + 1, "INHERIT") && !listed => Some(Known::AlterTableInherit),
        ("TABLE", Some("OF")) => Some(Known::AlterTableOf),
        ("TABLE", Some("NOT")) if is(i + 1, "OF") => Some(Known::AlterTableOf),
        // In a list of subcommands they are rewritten for the general ALTER TABLE parser instead.
        ("TABLE", Some("CLUSTER")) if is(i + 1, "ON") && !listed => Some(Known::AlterTableCluster),
        ("TABLE", Some("SET")) if is(i + 1, "WITHOUT") && is(i + 2, "CLUSTER") && !listed => {
            Some(Known::AlterTableCluster)
        }
        ("TYPE", Some("OWNER")) if is(i + 1, "TO") => Some(Known::AlterTypeOwner),
        ("VIEW", Some("OWNER")) if is(i + 1, "TO") => Some(Known::AlterViewOwner),
        ("VIEW", Some("RENAME")) => Some(Known::AlterViewRename),
        ("VIEW", Some("SET")) if is(i + 1, "SCHEMA") => Some(Known::AlterViewRename),
        ("TYPE", Some("RENAME")) if is(i + 1, "ATTRIBUTE") => Some(Known::AlterTypeRenameAttribute),
        _ => None,
    }
}


/// gram.y `AlterSystemStmt`: `SET name {TO | =} values` or `RESET {name | ALL}`.
fn parse_alter_system(mut cx: Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    cx.expect_word("SYSTEM")?;
    if is_word(&cx.p.peek_token(), "SET") {
        // Only the `name = values` form: no SESSION, LOCAL, TIME ZONE and the like.
        let mut i = 2;
        loop {
            if !matches!(cx.p.peek_nth_token(1).token, Token::Word(_)) {
                return Err(cx.fail_here());
            }
            match cx.p.peek_nth_token(i).token {
                Token::Period => i += 2,
                Token::Eq => break,
                _ if is_word(&cx.p.peek_nth_token(i), "TO") => break,
                _ => return Err(cx.fail_here()),
            }
        }
    } else if !is_word(&cx.p.peek_token(), "RESET") {
        return Err(cx.fail_here());
    }
    let statement = cx.p.parse_statement().map_err(|e| cx.parser_error(e))?;
    cx.finish()?;
    Ok(ExtraStatement::AlterSystem(Box::new(statement)))
}

fn unsupported(feature: &str) -> ExtraStatement {
    ExtraStatement::Unsupported { feature: feature.to_string() }
}

/// Result of a sub-grammar that may turn out to be a recognized-but-unsupported form.
enum Parsed<T> {
    Value(T),
    Unsupported(&'static str),
}

// ---------------------------------------------------------------------------------------------
// Cursor and error helpers
// ---------------------------------------------------------------------------------------------

/// PostgreSQL's hint for `RecursionLimitExceeded` (same text as `syntax_error`).
const RECURSION_HINT: &str = "Increase the configuration parameter \"max_stack_depth\" (currently 2048kB), after ensuring the platform's stack depth limit is adequate.";

/// Token cursor over one statement chunk. `tokens` is a copy of the chunk, used to find the token
/// named by a sqlparser error message.
struct Cx<'a> {
    p: Parser<'a>,
    tokens: Vec<TokenWithSpan>,
    src: &'a SourceMap,
}

fn is_word(t: &TokenWithSpan, kw: &str) -> bool {
    match &t.token {
        Token::Word(w) => w.quote_style.is_none() && w.value.eq_ignore_ascii_case(kw),
        _ => false,
    }
}

fn is_eof(t: &TokenWithSpan) -> bool {
    matches!(t.token, Token::EOF)
}

/// Syntax error at a token: `syntax error at or near "<source text>"`, or end-of-input for EOF.
pub(crate) fn fail_at_token(t: &TokenWithSpan, src: &SourceMap) -> PgError {
    if is_eof(t) {
        return diag::syntax_error_eof(src.end_pos());
    }
    let pos = src.pos_of_span(t.span.clone());
    match (src.byte_offset(t.span.start), src.byte_offset(t.span.end)) {
        (Some(s), Some(e)) => diag::syntax_error_near(src.slice(s, e), pos),
        _ => diag::syntax("syntax error", pos),
    }
}

/// 42601 `conflicting or redundant options` at a repeated option (PG `errorConflictingDefElem`).
fn conflicting(cx: &Cx<'_>, t: &TokenWithSpan) -> PgError {
    diag::syntax("conflicting or redundant options", cx.src.pos_of_span(t.span.clone()))
}

impl<'a> Cx<'a> {
    fn peek(&self) -> TokenWithSpan {
        self.p.peek_token()
    }

    fn fail_at(&self, t: &TokenWithSpan) -> PgError {
        fail_at_token(t, self.src)
    }

    fn fail_here(&self) -> PgError {
        self.fail_at(&self.peek())
    }

    /// Consume the next token if it is the unquoted keyword `kw`.
    fn word(&mut self, kw: &str) -> bool {
        if is_word(&self.p.peek_token(), kw) {
            self.p.next_token();
            true
        } else {
            false
        }
    }

    fn expect_word(&mut self, kw: &str) -> Result<()> {
        if self.word(kw) { Ok(()) } else { Err(self.fail_here()) }
    }

    fn token(&mut self, t: &Token) -> bool {
        self.p.consume_token(t)
    }

    fn expect_token(&mut self, t: &Token) -> Result<()> {
        if self.token(t) { Ok(()) } else { Err(self.fail_here()) }
    }

    /// Translate a sqlparser error. The offending token is the one named by the message location
    /// (`Expected: ..., found: X at Line: L, Column: C`); otherwise the cursor's next token.
    fn parser_error(&self, e: ParserError) -> PgError {
        match e {
            ParserError::RecursionLimitExceeded => {
                PgError::new(SqlState::STATEMENT_TOO_COMPLEX, "stack depth limit exceeded").with_hint(RECURSION_HINT)
            }
            ParserError::TokenizerError(msg) | ParserError::ParserError(msg) => {
                if let Some(loc) = location_from_message(&msg) {
                    if let Some(t) = self
                        .tokens
                        .iter()
                        .find(|t| t.span.start.line == loc.line && t.span.start.column == loc.column)
                    {
                        return self.fail_at(t);
                    }
                }
                self.fail_here()
            }
        }
    }

    fn lift<T>(&self, r: std::result::Result<T, ParserError>) -> Result<T> {
        r.map_err(|e| self.parser_error(e))
    }

    fn object_name(&mut self) -> Result<ObjectName> {
        let r = self.p.parse_object_name(false);
        self.lift(r)
    }

    fn ident(&mut self) -> Result<Ident> {
        let r = self.p.parse_identifier();
        self.lift(r)
    }

    fn expr(&mut self) -> Result<Expr> {
        let r = self.p.parse_expr();
        let mut e = self.lift(r)?;
        nesting::limit(&mut e)?;
        Ok(e)
    }

    fn data_type(&mut self) -> Result<DataType> {
        let r = self.p.parse_data_type();
        self.lift(r)
    }

    /// Require end of statement (the next token must be EOF).
    fn finish(&self) -> Result<()> {
        if is_eof(&self.peek()) { Ok(()) } else { Err(self.fail_here()) }
    }

    /// `item (, item)*`.
    fn comma_list<T, F>(&mut self, mut f: F) -> Result<Vec<T>>
    where
        F: FnMut(&mut Self) -> Result<T>,
    {
        let mut out = vec![f(self)?];
        while self.token(&Token::Comma) {
            out.push(f(self)?);
        }
        Ok(out)
    }

    /// Consume a standard, escape, unicode or dollar-quoted string constant (PG `Sconst`), returning
    /// its contents. Consumes nothing and returns `None` for any other token.
    fn string_const(&mut self) -> Option<String> {
        let t = self.peek();
        let s = match &t.token {
            Token::SingleQuotedString(s) | Token::EscapedStringLiteral(s) | Token::UnicodeStringLiteral(s) => s.clone(),
            Token::DollarQuotedString(d) => d.value.clone(),
            _ => return None,
        };
        self.p.next_token();
        Some(s)
    }

    /// PG `NumericOnly`: optional sign, then a number literal. The text keeps the sign.
    fn numeric(&mut self) -> Result<String> {
        let sign = if self.token(&Token::Plus) {
            "+"
        } else if self.token(&Token::Minus) {
            "-"
        } else {
            ""
        };
        let t = self.peek();
        match &t.token {
            Token::Number(digits, _) => {
                let text = format!("{sign}{digits}");
                self.p.next_token();
                Ok(text)
            }
            _ => Err(self.fail_at(&t)),
        }
    }

    /// PG `SignedIconst` as an `i32` (ALTER DATABASE CONNECTION LIMIT).
    fn signed_int(&mut self) -> Result<i32> {
        let t = self.peek();
        let text = self.numeric()?;
        let digits_only = text.bytes().all(|b| b.is_ascii_digit() || b == b'-' || b == b'+');
        if !digits_only {
            return Err(self.fail_at(&t));
        }
        text.parse::<i32>().map_err(|_| {
            PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, format!("value \"{text}\" is out of range for type integer"))
        })
    }

    /// PG `defGetBoolean` input: TRUE/FALSE/ON/OFF, a string, or 0/1.
    fn bool_value(&mut self, opt: &str) -> Result<bool> {
        let t = self.peek();
        let text = match &t.token {
            Token::Word(w) => {
                let v = w.value.to_ascii_lowercase();
                self.p.next_token();
                v
            }
            Token::Number(digits, _) => {
                let v = digits.clone();
                self.p.next_token();
                v
            }
            _ => match self.string_const() {
                Some(s) => s.to_ascii_lowercase(),
                None => return Err(self.fail_at(&t)),
            },
        };
        match text.as_str() {
            "true" | "t" | "yes" | "y" | "on" | "1" => Ok(true),
            "false" | "f" | "no" | "n" | "off" | "0" => Ok(false),
            _ => Err(PgError::syntax(format!("{opt} requires a Boolean value"), None)),
        }
    }
}

/// `IF EXISTS` (returns whether it was present).
fn parse_if_exists(cx: &mut Cx<'_>) -> Result<bool> {
    if cx.word("IF") {
        cx.expect_word("EXISTS")?;
        Ok(true)
    } else {
        Ok(false)
    }
}

/// Optional `CASCADE` / `RESTRICT` (PG `opt_drop_behavior`); returns true for CASCADE.
fn parse_drop_behavior(cx: &mut Cx<'_>) -> bool {
    if cx.word("CASCADE") {
        true
    } else {
        cx.word("RESTRICT");
        false
    }
}

/// PG `RoleSpec` as used by OWNER TO, DROP OWNED, REASSIGN OWNED: `CURRENT_USER`, `SESSION_USER`,
/// `CURRENT_ROLE` (kept as idents with their upper-case keyword text) or a role name.
fn role_spec(cx: &mut Cx<'_>) -> Result<Ident> {
    const ROLE_KEYWORDS: [&str; 3] = ["CURRENT_USER", "SESSION_USER", "CURRENT_ROLE"];
    let t = cx.peek();
    for kw in ROLE_KEYWORDS.iter() {
        if is_word(&t, kw) {
            cx.p.next_token();
            return Ok(Ident { value: (*kw).to_string(), quote_style: None, span: t.span.clone() });
        }
    }
    if let Token::Word(w) = &t.token {
        // `RoleSpec: NonReservedWord`. The name "none" is refused however it is written.
        let lower = w.value.to_ascii_lowercase();
        if w.quote_style.is_none() && crate::strict_check::is_reserved(&lower) {
            return Err(cx.fail_at(&t));
        }
        if w.value == "none" || (w.quote_style.is_none() && lower == "none") {
            let e = PgError::new(SqlState::RESERVED_NAME, "role name \"none\" is reserved");
            return Err(match cx.src.pos_of_span(t.span.clone()) {
                Some(p) => e.with_position(p),
                None => e,
            });
        }
    }
    cx.ident()
}

/// Case folding for GUC names and values: unquoted words are lower-cased (as PG's lexer does),
/// quoted ones are kept.
fn guc_part(id: &Ident) -> String {
    if id.quote_style.is_none() { id.value.to_ascii_lowercase() } else { id.value.clone() }
}

/// `a.b.c` GUC name (dotted parts joined with `.`).
fn dotted_name(cx: &mut Cx<'_>) -> Result<String> {
    let mut parts = vec![guc_part(&cx.ident()?)];
    while cx.token(&Token::Period) {
        parts.push(guc_part(&cx.ident()?));
    }
    Ok(parts.join("."))
}

/// The items of a parenthesized per-column option list (`(n = v, ..)`). A value in `RESET (..)` is refused later.
pub(crate) fn column_option_list(tokens: Vec<TokenWithSpan>, src: &SourceMap) -> Result<Vec<String>> {
    let dialect = PostgreSqlDialect {};
    let mut cx = Cx {
        p: crate::nesting::parser(&dialect, tokens.clone())?,
        tokens,
        src,
    };
    cx.expect_token(&Token::LParen)?;
    let items = cx.comma_list(|c| reloption_def(c))?;
    cx.expect_token(&Token::RParen)?;
    cx.finish()?;
    Ok(items)
}

/// PG `var_value`: string constant, word (case-folded when unquoted) or number.
fn var_value(cx: &mut Cx<'_>) -> Result<String> {
    if let Some(s) = cx.string_const() {
        return Ok(s);
    }
    let t = cx.peek();
    match &t.token {
        Token::Word(w) => {
            let v = if w.quote_style.is_none() { w.value.to_ascii_lowercase() } else { w.value.clone() };
            cx.p.next_token();
            Ok(v)
        }
        Token::Number(..) | Token::Plus | Token::Minus => cx.numeric(),
        _ => Err(cx.fail_at(&t)),
    }
}

// ---------------------------------------------------------------------------------------------
// Statements
// ---------------------------------------------------------------------------------------------

/// PG `RefreshMatViewStmt`: `REFRESH MATERIALIZED VIEW opt_concurrently qualified_name opt_with_data`
/// where `opt_with_data` is `WITH DATA | WITH NO DATA | empty` (default DATA).
fn parse_refresh(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("REFRESH")?;
    cx.expect_word("MATERIALIZED")?;
    cx.expect_word("VIEW")?;
    let concurrently = cx.word("CONCURRENTLY");
    let name = cx.object_name()?;
    let mut with_data = true;
    if cx.word("WITH") {
        if cx.word("NO") {
            with_data = false;
        }
        cx.expect_word("DATA")?;
    }
    cx.finish()?;
    Ok(ExtraStatement::RefreshMaterializedView { name, concurrently, with_data })
}

/// PG `ReindexStmt`: `REINDEX opt_reindex_option_list reindex_target opt_concurrently name`. The option list
/// is parsed like the VACUUM / ANALYZE one (`utility_option_elem`); its meaning is checked by the binder.
fn parse_reindex(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("REINDEX")?;
    let mut options = Vec::new();
    if cx.token(&Token::LParen) {
        options = cx.comma_list(maintenance_option)?;
        cx.expect_token(&Token::RParen)?;
    }
    let kind = if cx.word("INDEX") {
        ReindexKind::Index
    } else if cx.word("TABLE") {
        ReindexKind::Table
    } else if cx.word("SCHEMA") {
        ReindexKind::Schema
    } else if cx.word("DATABASE") {
        ReindexKind::Database
    } else if cx.word("SYSTEM") {
        ReindexKind::System
    } else {
        return Err(cx.fail_here());
    };
    let concurrently = cx.word("CONCURRENTLY");
    let name = match kind {
        ReindexKind::Index | ReindexKind::Table => Some(cx.object_name()?),
        ReindexKind::Schema => {
            let id = cx.ident()?;
            Some(ObjectName::from(vec![id]))
        }
        // `opt_single_name`: the name is optional for DATABASE and SYSTEM.
        ReindexKind::Database | ReindexKind::System => {
            if is_eof(&cx.peek()) {
                None
            } else {
                let id = cx.ident()?;
                Some(ObjectName::from(vec![id]))
            }
        }
    };
    cx.finish()?;
    Ok(ExtraStatement::Reindex { kind, options, name, concurrently })
}

/// PG `ClusterStmt`: `CLUSTER [VERBOSE] [qualified_name [USING name]]`, the parenthesized option form
/// and the pre-8.3 `CLUSTER [VERBOSE] index ON table`. Option names are checked as PG's grammar and
/// `cluster.c` do (unknown names are 42601 at the name); the last `verbose` wins.
fn parse_cluster(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("CLUSTER")?;
    let mut verbose = false;
    let parenthesized = cx.token(&Token::LParen);
    if parenthesized {
        loop {
            let t = cx.peek();
            let Token::Word(w) = &t.token else {
                return Err(cx.fail_at(&t));
            };
            let name = if w.quote_style.is_some() { w.value.clone() } else { w.value.to_ascii_lowercase() };
            if name != "verbose" {
                let e = PgError::syntax(format!("unrecognized CLUSTER option \"{name}\""), None);
                return Err(diag::with_position(e, cx.src.pos_of_span(t.span.clone())));
            }
            cx.p.next_token();
            verbose = matches!(cx.peek().token, Token::Comma | Token::RParen) || cx.bool_value("verbose")?;
            if !cx.token(&Token::Comma) {
                break;
            }
        }
        cx.expect_token(&Token::RParen)?;
    } else {
        verbose = cx.word("VERBOSE");
    }
    if is_eof(&cx.peek()) {
        return Ok(ExtraStatement::Cluster { table: None, index: None, verbose });
    }
    let start = cx.peek();
    let mut table = cx.object_name()?;
    let mut index = None;
    if !parenthesized && cx.word("ON") {
        // The index name comes first and cannot be qualified.
        let [ObjectNamePart::Identifier(first)] = table.0.as_slice() else {
            return Err(cx.fail_at(&start));
        };
        index = Some(first.clone());
        table = cx.object_name()?;
    } else if cx.word("USING") {
        index = Some(cx.ident()?);
    }
    cx.finish()?;
    Ok(ExtraStatement::Cluster { table: Some(table), index, verbose })
}

/// Does the chunk start with `VACUUM` (`Some(true)`) or `ANALYZE` / `ANALYSE` (`Some(false)`)?
fn maintenance_kind(tokens: &[TokenWithSpan]) -> Option<bool> {
    let first = tokens.iter().find(|t| !matches!(t.token, Token::Whitespace(_)))?;
    if is_word(first, "VACUUM") {
        return Some(true);
    }
    is_analyze(first).then_some(false)
}

/// PG `analyze_keyword`.
fn is_analyze(t: &TokenWithSpan) -> bool {
    is_word(t, "ANALYZE") || is_word(t, "ANALYSE")
}

/// PG `VacuumStmt` / `AnalyzeStmt` (gram.y): `VACUUM|ANALYZE (option [value], ...) [relation, ...]`, or the
/// legacy keywords FULL, FREEZE, VERBOSE, ANALYZE in exactly this order (ANALYZE: VERBOSE only), which PG
/// turns into options without a value.
fn parse_maintenance(cx: &mut Cx<'_>, vacuum: bool) -> Result<ExtraStatement> {
    cx.p.next_token();
    let mut options = Vec::new();
    if cx.token(&Token::LParen) {
        options = cx.comma_list(maintenance_option)?;
        cx.expect_token(&Token::RParen)?;
    } else {
        // PG's grammar reads each keyword at most once and in this order: `opt_full opt_freeze opt_verbose
        // opt_analyze`. `VACUUM ANALYZE FULL t` leaves FULL in the table position, which is a syntax error.
        let keywords: &[&str] = if vacuum { &["FULL", "FREEZE", "VERBOSE", "ANALYZE"] } else { &["VERBOSE"] };
        for kw in keywords {
            let t = cx.peek();
            if is_word(&t, kw) || (*kw == "ANALYZE" && is_analyze(&t)) {
                cx.p.next_token();
                let pos = cx.src.pos_of_span(t.span.clone());
                options.push(MaintenanceOption { name: kw.to_string(), value: None, pos });
            }
        }
    }
    let targets = if is_eof(&cx.peek()) { Vec::new() } else { cx.comma_list(maintenance_target)? };
    cx.finish()?;
    Ok(ExtraStatement::Maintenance { vacuum, options, targets })
}

/// PG `vacuum_relation`: `relation_expr opt_name_list`.
fn maintenance_target(cx: &mut Cx<'_>) -> Result<MaintenanceTarget> {
    // Keywords that belong before the relation list cannot name a relation (they are reserved for types
    // and functions, or fully reserved).
    let t = cx.peek();
    if ["FULL", "FREEZE", "VERBOSE"].iter().any(|kw| is_word(&t, kw)) || is_analyze(&t) {
        return Err(cx.fail_at(&t));
    }
    let only = cx.word("ONLY");
    let table = if only && cx.token(&Token::LParen) {
        let name = cx.object_name()?;
        cx.expect_token(&Token::RParen)?;
        name
    } else {
        cx.object_name()?
    };
    if !only {
        cx.token(&Token::Mul);
    }
    let mut columns = Vec::new();
    if cx.token(&Token::LParen) {
        columns = cx.comma_list(|c| c.ident())?;
        cx.expect_token(&Token::RParen)?;
    }
    Ok(MaintenanceTarget { table, only, columns })
}

/// One entry of a `VACUUM` / `ANALYZE` option list (PG `utility_option_elem`): `name [value]`. The name is
/// upper-cased. The value is a word (boolean spellings such as ON), a number with an optional sign, or a
/// string constant; it is kept as written and interpreted by the binder.
fn maintenance_option(cx: &mut Cx<'_>) -> Result<MaintenanceOption> {
    let t = cx.peek();
    let name = match &t.token {
        Token::Word(_) if is_analyze(&t) => "ANALYZE".to_string(),
        Token::Word(w) => w.value.to_ascii_uppercase(),
        _ => return Err(cx.fail_at(&t)),
    };
    cx.p.next_token();
    let pos = cx.src.pos_of_span(t.span.clone());
    let v = cx.peek();
    let value = match &v.token {
        Token::Comma | Token::RParen => None,
        Token::Word(w) => {
            let s = w.value.clone();
            cx.p.next_token();
            Some(s)
        }
        Token::Number(digits, _) => {
            let s = digits.clone();
            cx.p.next_token();
            Some(s)
        }
        Token::Plus | Token::Minus => Some(cx.numeric()?),
        _ => match cx.string_const() {
            Some(s) => Some(s),
            None => return Err(cx.fail_at(&v)),
        },
    };
    Ok(MaintenanceOption { name, value, pos })
}

/// PG `CommentStmt` for routines (gram.y): `COMMENT ON {FUNCTION|PROCEDURE|ROUTINE} function_with_argtypes
/// IS {Sconst|NULL}`, where the name may be followed by `( [arg, ...] )`.
/// `COMMENT ON CONSTRAINT name ON [DOMAIN] any_name IS {'text' | NULL}`.
fn parse_comment_constraint(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("COMMENT")?;
    cx.expect_word("ON")?;
    cx.expect_word("CONSTRAINT")?;
    let name = cx.ident()?;
    cx.expect_word("ON")?;
    let domain = cx.word("DOMAIN");
    let table = cx.object_name()?;
    cx.expect_word("IS")?;
    let comment = if cx.word("NULL") {
        None
    } else {
        match cx.string_const() {
            Some(s) => Some(s),
            None => return Err(cx.fail_here()),
        }
    };
    cx.finish()?;
    Ok(ExtraStatement::CommentConstraint { name, table, domain, comment })
}

fn parse_comment_routine(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("COMMENT")?;
    cx.expect_word("ON")?;
    let kind = if cx.word("FUNCTION") {
        RoutineKind::Function
    } else if cx.word("PROCEDURE") {
        RoutineKind::Procedure
    } else {
        cx.expect_word("ROUTINE")?;
        RoutineKind::Routine
    };
    let name = cx.object_name()?;
    let args = if cx.token(&Token::LParen) {
        let list = if cx.token(&Token::RParen) {
            Vec::new()
        } else {
            let list = cx.comma_list(comment_routine_arg)?;
            cx.expect_token(&Token::RParen)?;
            list
        };
        Some(list)
    } else {
        None
    };
    cx.expect_word("IS")?;
    let comment = if cx.word("NULL") {
        None
    } else {
        match cx.string_const() {
            Some(s) => Some(s),
            None => return Err(cx.fail_here()),
        }
    };
    cx.finish()?;
    Ok(ExtraStatement::CommentRoutine { kind, name, args, comment })
}

/// PG `ALTER LARGE OBJECT NumericOnly OWNER TO RoleSpec` and `COMMENT ON LARGE OBJECT NumericOnly IS
/// {Sconst|NULL}`.
fn parse_large_object(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    let comment = cx.word("COMMENT");
    if comment {
        cx.expect_word("ON")?;
    } else {
        cx.expect_word("ALTER")?;
    }
    cx.expect_word("LARGE")?;
    cx.expect_word("OBJECT")?;
    let oid = cx.numeric()?;
    let action = if comment {
        cx.expect_word("IS")?;
        if cx.word("NULL") {
            LargeObjectAction::Comment(None)
        } else {
            match cx.string_const() {
                Some(s) => LargeObjectAction::Comment(Some(s)),
                None => return Err(cx.fail_here()),
            }
        }
    } else {
        cx.expect_word("OWNER")?;
        cx.expect_word("TO")?;
        LargeObjectAction::OwnerTo(role_spec(cx)?)
    };
    cx.finish()?;
    Ok(ExtraStatement::LargeObject { oid, action })
}

/// One argument of a routine named by COMMENT (PG `func_arg` without a default): `[mode] [name] type`.
/// `name type` is told apart from a bare type by what follows the first parsed type.
fn comment_routine_arg(cx: &mut Cx<'_>) -> Result<OperateFunctionArg> {
    let mode = if cx.word("INOUT") {
        Some(ArgMode::InOut)
    } else if cx.word("IN") {
        Some(ArgMode::In)
    } else if cx.word("OUT") {
        Some(ArgMode::Out)
    } else if cx.word("VARIADIC") {
        Some(ArgMode::Variadic)
    } else {
        None
    };
    let first = cx.data_type()?;
    let (name, data_type) = if matches!(cx.peek().token, Token::Comma | Token::RParen) {
        (None, first)
    } else {
        // The first word was read as a one-part type name; the real type follows it.
        let id = match &first {
            DataType::Custom(obj, mods) if mods.is_empty() => match obj.0.as_slice() {
                [ObjectNamePart::Identifier(id)] => id.clone(),
                _ => return Err(cx.fail_here()),
            },
            _ => return Err(cx.fail_here()),
        };
        (Some(id), cx.data_type()?)
    };
    Ok(OperateFunctionArg { mode, name, data_type, default_expr: None })
}

/// PG `CheckPointStmt`: `CHECKPOINT` with no arguments.
/// `CREATE [persistence] TABLE [IF NOT EXISTS] name [(cols)] [options] AS EXECUTE name [(args)]`: sqlparser
/// rejects the `EXECUTE` source, so it is recognized here by the top-level `AS EXECUTE` word pair and
/// reported as unsupported rather than as a syntax error.
fn ctas_execute(tokens: &[TokenWithSpan]) -> Option<usize> {
    let at: Vec<usize> = (0..tokens.len()).filter(|&i| !matches!(tokens[i].token, Token::Whitespace(_))).collect();
    let sig: Vec<&Token> = at.iter().map(|&i| &tokens[i].token).collect();
    let word = |i: usize, kw: &str| match sig.get(i) {
        Some(Token::Word(w)) => w.quote_style.is_none() && w.value.eq_ignore_ascii_case(kw),
        _ => false,
    };
    let start = if word(0, "EXPLAIN") { (1..sig.len()).find(|&j| word(j, "CREATE"))? } else { 0 };
    if !word(start, "CREATE") {
        return None;
    }
    let mut i = start + 1;
    while ["GLOBAL", "LOCAL", "TEMP", "TEMPORARY", "UNLOGGED"].iter().any(|w| word(i, w)) {
        i += 1;
    }
    if !word(i, "TABLE") {
        return None;
    }
    let mut depth = 0usize;
    for j in i + 1..sig.len() {
        match sig[j] {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth == 0 && word(j, "AS") && word(j + 1, "EXECUTE") {
            return Some(at[j + 1]);
        }
    }
    None
}

/// Parse the two halves of `CREATE TABLE ... AS EXECUTE ...` (`at` is the `EXECUTE` token): the CREATE
/// TABLE AS around a placeholder query, and the EXECUTE up to any trailing `WITH [NO] DATA`.
fn parse_ctas_execute(tokens: Vec<TokenWithSpan>, at: usize, src: &SourceMap) -> Result<ExtraStatement> {
    let sig: Vec<usize> = (at..tokens.len())
        .filter(|&i| !matches!(tokens[i].token, Token::Whitespace(_) | Token::SemiColon | Token::EOF))
        .collect();
    let is = |i: usize, kw: &str| matches!(&tokens[i].token, Token::Word(w) if w.value.eq_ignore_ascii_case(kw));
    let end = match sig.as_slice() {
        [.., with, no, data] if is(*with, "WITH") && is(*no, "NO") && is(*data, "DATA") => *with,
        [.., with, data] if is(*with, "WITH") && is(*data, "DATA") => *with,
        _ => tokens.len(),
    };
    let span = tokens[at].span;
    let placeholder = |token: Token| TokenWithSpan { token, span };
    // `EXPLAIN [options]` in front of CREATE is parsed on its own, around a placeholder query.
    let is_create = |t: &TokenWithSpan| matches!(&t.token, Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case("CREATE"));
    let start = tokens[..at].iter().position(is_create).unwrap_or(0);
    let explain = if tokens[..start].iter().any(|t| !matches!(t.token, Token::Whitespace(_))) {
        let mut head = tokens[..start].to_vec();
        head.push(placeholder(Token::make_keyword("SELECT")));
        head.push(placeholder(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space)));
        head.push(placeholder(Token::make_word("NULL", None)));
        head.push(placeholder(Token::EOF));
        Some(Box::new(crate::parser::parse_ast_tokens(&head, src)?))
    } else {
        None
    };
    let mut create = tokens[start..at].to_vec();
    create.push(placeholder(Token::make_keyword("SELECT")));
    create.push(placeholder(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space)));
    create.push(placeholder(Token::make_word("NULL", None)));
    create.push(placeholder(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space)));
    create.extend(tokens[end..].iter().filter(|t| !matches!(t.token, Token::SemiColon)).cloned());
    // The CREATE half takes the same rewrites as any CREATE TABLE AS (a bare column-name list).
    let create = crate::parser::parse_ast_tokens(&create, src)?;
    let execute = tokens[at..end].to_vec();
    let one = |part: Vec<TokenWithSpan>| -> Result<sqlparser::ast::Statement> {
        let dialect = PostgreSqlDialect {};
        let mut cx = Cx {
            p: nesting::parser(&dialect, part.clone())?,
            tokens: part,
            src,
        };
        let parsed = cx.p.parse_statement();
        let statement = parsed.map_err(|_| cx.fail_here())?;
        cx.finish()?;
        Ok(statement)
    };
    Ok(ExtraStatement::CreateTableAsExecute { create: Box::new(create), execute: Box::new(one(execute)?), explain })
}

/// gram.y `TransactionStmt`: `PREPARE TRANSACTION Sconst`, `COMMIT PREPARED Sconst` and `ROLLBACK
/// PREPARED Sconst`.
fn parse_two_phase(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    let of: fn(String) -> TransactionStmt = if cx.word("PREPARE") {
        cx.expect_word("TRANSACTION")?;
        TransactionStmt::PrepareTransaction
    } else {
        let commit = cx.word("COMMIT");
        if !commit {
            cx.expect_word("ROLLBACK")?;
        }
        cx.expect_word("PREPARED")?;
        if commit { TransactionStmt::CommitPrepared } else { TransactionStmt::RollbackPrepared }
    };
    let gid = cx.string_const().ok_or_else(|| cx.fail_here())?;
    cx.finish()?;
    Ok(ExtraStatement::TwoPhase(of(gid)))
}

fn parse_checkpoint(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("CHECKPOINT")?;
    cx.finish()?;
    Ok(ExtraStatement::Checkpoint)
}

/// PG `AlterOperatorStmt` (gram.y): `ALTER OPERATOR any_operator oper_argtypes
/// { SET '(' operator_def_list ')' | OWNER TO RoleSpec | SET SCHEMA name }`, where `oper_argtypes` is
/// `(Typename, Typename)`, `(NONE, Typename)` or `(Typename, NONE)`. Executing it needs `pg_operator`
/// writes that PGArbor does not have, so a well-formed statement is 0A000. The option list is parsed
/// in the grammar's generic form (`ColLabel [= def_arg]`), so `MERGES = false` and `RESTRICT = NONE`
/// are syntax-valid as in PostgreSQL. The operator name arrives as one word (see `parser`).
fn parse_alter_operator(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    cx.expect_word("OPERATOR")?;
    cx.object_name()?;
    cx.expect_token(&Token::LParen)?;
    oper_argtype(cx)?;
    if !cx.token(&Token::Comma) {
        return Err(cx.fail_here());
    }
    oper_argtype(cx)?;
    cx.expect_token(&Token::RParen)?;
    if cx.word("OWNER") {
        cx.expect_word("TO")?;
        role_spec(cx)?;
    } else if cx.word("SET") {
        if cx.word("SCHEMA") {
            cx.object_name()?;
        } else {
            cx.expect_token(&Token::LParen)?;
            cx.comma_list(|c| operator_def(c))?;
            cx.expect_token(&Token::RParen)?;
        }
    } else {
        return Err(cx.fail_here());
    }
    cx.finish()?;
    Ok(unsupported("ALTER OPERATOR"))
}

/// One operand type of `oper_argtypes`: `NONE` or a type name.
fn oper_argtype(cx: &mut Cx<'_>) -> Result<()> {
    if cx.word("NONE") {
        Ok(())
    } else {
        cx.data_type().map(|_| ())
    }
}

/// PG `operator_def_elem`: `ColLabel '=' NONE | ColLabel '=' def_arg | ColLabel`. The attribute name
/// is checked as `AlterOperator` does (operatorcmds.c): unquoted names are lower-cased, and only
/// RESTRICT, JOIN, COMMUTATOR, NEGATOR, MERGES and HASHES can be set. MERGES and HASHES take a Boolean.
fn operator_def(cx: &mut Cx<'_>) -> Result<()> {
    let label = cx.peek();
    let Token::Word(w) = &label.token else {
        return Err(cx.fail_at(&label));
    };
    let name = if w.quote_style.is_some() { w.value.clone() } else { w.value.to_ascii_lowercase() };
    match name.as_str() {
        "restrict" | "join" | "commutator" | "negator" | "merges" | "hashes" => {}
        "leftarg" | "rightarg" | "function" | "procedure" => {
            return Err(PgError::syntax(format!("operator attribute \"{name}\" cannot be changed"), None));
        }
        _ => return Err(PgError::syntax(format!("operator attribute \"{name}\" not recognized"), None)),
    }
    cx.p.next_token();
    if cx.token(&Token::Eq) && !cx.word("NONE") {
        if matches!(name.as_str(), "merges" | "hashes") {
            cx.bool_value(&name)?;
        } else {
            def_arg(cx)?;
        }
    }
    Ok(())
}

/// PG `def_arg` (the value of an operator option): a dotted name or reserved word, a signed number,
/// or a string constant. Its meaning is checked by the binder, not here.
fn def_arg(cx: &mut Cx<'_>) -> Result<()> {
    let t = cx.peek();
    match &t.token {
        Token::Word(_) => {
            cx.p.next_token();
            while cx.token(&Token::Period) {
                cx.ident()?;
            }
            Ok(())
        }
        Token::Number(..) | Token::Plus | Token::Minus => cx.numeric().map(|_| ()),
        _ => {
            if cx.string_const().is_some() {
                Ok(())
            } else {
                Err(cx.fail_at(&t))
            }
        }
    }
}

/// Which transaction command this chunk is, when it is one that carries `[NOT] DEFERRABLE` (a word
/// at depth 0 anywhere after the head). `SET TRANSACTION SNAPSHOT` is never this form.
fn txn_deferrable_form(tokens: &[TokenWithSpan]) -> Option<TxnCommandKind> {
    let words: Vec<Option<String>> = tokens
        .iter()
        .filter(|t| !matches!(t.token, Token::Whitespace(_)))
        .map(|t| match &t.token {
            Token::Word(w) if w.quote_style.is_none() => Some(w.value.to_ascii_uppercase()),
            _ => None,
        })
        .collect();
    let w = |i: usize, s: &str| words.get(i).and_then(|x| x.as_deref()) == Some(s);
    // `SET TRANSACTION SNAPSHOT` takes a string literal; anything else is a syntax error at that token.
    if w(0, "SET") && w(1, "TRANSACTION") && w(2, "SNAPSHOT") {
        let next = tokens.iter().filter(|t| !matches!(t.token, Token::Whitespace(_))).nth(3);
        let is_string = next.is_some_and(|t| matches!(t.token, Token::SingleQuotedString(_) | Token::DollarQuotedString(_)));
        return (!is_string).then_some(TxnCommandKind::SetTransaction);
    }
    let kind = if w(0, "BEGIN") {
        TxnCommandKind::Begin
    } else if w(0, "START") && w(1, "TRANSACTION") {
        // Every START TRANSACTION goes through `parse_transaction_modes` so a malformed mode list is
        // reported at the same token as PG (sqlparser would point at the first mode keyword).
        return Some(TxnCommandKind::StartTransaction);
    } else if w(0, "SET") && w(1, "TRANSACTION") && !w(2, "SNAPSHOT") {
        TxnCommandKind::SetTransaction
    } else if w(0, "SET") && w(1, "SESSION") && w(2, "CHARACTERISTICS") {
        TxnCommandKind::SetSessionCharacteristics
    } else {
        return None;
    };
    // The SET forms always go through `parse_transaction_modes` so a malformed mode list is reported at
    // the same token as PG (an empty list is a syntax error at the end of input).
    if matches!(kind, TxnCommandKind::SetTransaction | TxnCommandKind::SetSessionCharacteristics) {
        return Some(kind);
    }
    (0..words.len()).any(|i| w(i, "DEFERRABLE")).then_some(kind)
}

/// PG `TransactionStmt` (`BEGIN` / `START TRANSACTION`) and `transaction_mode_list` with `[NOT] DEFERRABLE`.
fn parse_transaction_modes(cx: &mut Cx<'_>, kind: TxnCommandKind) -> Result<ExtraStatement> {
    use crate::ir::IsolationLevel;
    match kind {
        TxnCommandKind::Begin => {
            cx.expect_word("BEGIN")?;
            if !cx.word("TRANSACTION") {
                cx.word("WORK");
            }
        }
        TxnCommandKind::StartTransaction => {
            cx.expect_word("START")?;
            cx.expect_word("TRANSACTION")?;
        }
        TxnCommandKind::SetTransaction => {
            cx.expect_word("SET")?;
            cx.expect_word("TRANSACTION")?;
        }
        TxnCommandKind::SetSessionCharacteristics => {
            cx.expect_word("SET")?;
            cx.expect_word("SESSION")?;
            cx.expect_word("CHARACTERISTICS")?;
            cx.expect_word("AS")?;
            cx.expect_word("TRANSACTION")?;
        }
    }
    let mut isolation = None;
    let mut read_only = None;
    let mut deferrable = None;
    let mut first = true;
    if matches!(kind, TxnCommandKind::SetTransaction) && cx.word("SNAPSHOT") {
        // `SET TRANSACTION SNAPSHOT <non-string>` (string literals stay with sqlparser): fail at the operand.
        return Err(cx.fail_here());
    }
    loop {
        if cx.word("ISOLATION") {
            cx.expect_word("LEVEL")?;
            isolation = Some(if cx.word("READ") {
                if cx.word("UNCOMMITTED") {
                    IsolationLevel::ReadUncommitted
                } else if cx.word("COMMITTED") {
                    IsolationLevel::ReadCommitted
                } else {
                    return Err(cx.fail_here());
                }
            } else if cx.word("REPEATABLE") {
                cx.expect_word("READ")?;
                IsolationLevel::RepeatableRead
            } else if cx.word("SERIALIZABLE") {
                IsolationLevel::Serializable
            } else {
                return Err(cx.fail_here());
            });
        } else if cx.word("READ") {
            if cx.word("ONLY") {
                read_only = Some(true);
            } else if cx.word("WRITE") {
                read_only = Some(false);
            } else {
                return Err(cx.fail_here());
            }
        } else if cx.word("NOT") {
            cx.expect_word("DEFERRABLE")?;
            deferrable = Some(false);
        } else if cx.word("DEFERRABLE") {
            deferrable = Some(true);
        } else if first
            && (!is_eof(&cx.peek())
                || matches!(kind, TxnCommandKind::SetTransaction | TxnCommandKind::SetSessionCharacteristics))
        {
            // A malformed mode list (or a statement that mentions DEFERRABLE later on).
            return Err(cx.fail_here());
        } else {
            break;
        }
        first = false;
        cx.token(&Token::Comma);
    }
    cx.finish()?;
    Ok(ExtraStatement::TransactionModes { kind, isolation, read_only, deferrable })
}

/// PG `ConstraintsSetStmt`: `SET CONSTRAINTS (ALL | qualified_name_list) (DEFERRED | IMMEDIATE)`.
fn parse_set_constraints(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("SET")?;
    cx.expect_word("CONSTRAINTS")?;
    let names = if cx.word("ALL") { None } else { Some(cx.comma_list(|c| c.object_name())?) };
    let deferred = if cx.word("DEFERRED") {
        true
    } else if cx.word("IMMEDIATE") {
        false
    } else {
        return Err(cx.fail_here());
    };
    cx.finish()?;
    Ok(ExtraStatement::SetConstraints { names, deferred })
}

/// PG `DoStmt`: `DO dostmt_opt_list` where each item is a `Sconst` (the code) or
/// `LANGUAGE NonReservedWord_or_Sconst`, in any order. A repeated item is 42601
/// `conflicting or redundant options`, a missing code is 42601 `no inline code specified`.
fn parse_do(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("DO")?;
    let mut language: Option<Ident> = None;
    let mut code: Option<String> = None;
    let mut items = 0usize;
    loop {
        let t = cx.peek();
        if is_eof(&t) {
            break;
        }
        items += 1;
        if cx.word("LANGUAGE") {
            if language.is_some() {
                return Err(conflicting(cx, &t));
            }
            language = Some(language_name(cx)?);
        } else if let Some(s) = cx.string_const() {
            if code.is_some() {
                return Err(conflicting(cx, &t));
            }
            code = Some(s);
        } else {
            return Err(cx.fail_at(&t));
        }
    }
    if items == 0 {
        return Err(cx.fail_here());
    }
    let code = match code {
        Some(c) => c,
        None => return Err(PgError::syntax("no inline code specified", None)),
    };
    Ok(ExtraStatement::Do { language, code })
}

/// `NonReservedWord_or_Sconst` of a LANGUAGE item. A string language name is marked as quoted so
/// the binder keeps its case as PG does.
fn language_name(cx: &mut Cx<'_>) -> Result<Ident> {
    let t = cx.peek();
    if let Some(s) = cx.string_const() {
        return Ok(Ident { value: s, quote_style: Some('\''), span: t.span.clone() });
    }
    cx.ident()
}

/// PG `DropOwnedStmt`: `DROP OWNED BY role_list opt_drop_behavior`.
/// PG `AlterDefaultPrivilegesStmt` (gram.y): `ALTER DEFAULT PRIVILEGES [DefACLOption ...] DefACLAction`.
/// `DefACLOption` is `FOR {ROLE|USER} role_list` or `IN SCHEMA name_list` (each at most once). `DefACLAction`
/// is `GRANT privileges ON target TO grantees [WITH GRANT OPTION]` or `REVOKE [GRANT OPTION FOR]
/// privileges ON target FROM grantees [CASCADE|RESTRICT]`; `privileges` is `ALL [PRIVILEGES]` or a
/// name list with optional column lists; `target` is `TABLES | FUNCTIONS | ROUTINES | SEQUENCES |
/// TYPES | SCHEMAS | LARGE OBJECTS`. Singular `TABLE` and any other word are syntax errors.
fn parse_alter_default_privileges(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    cx.expect_word("DEFAULT")?;
    cx.expect_word("PRIVILEGES")?;
    let mut for_roles = Vec::new();
    let mut schemas = Vec::new();
    loop {
        if cx.word("FOR") {
            if !(cx.word("ROLE") || cx.word("USER")) {
                return Err(cx.fail_here());
            }
            if !for_roles.is_empty() {
                return Err(conflicting(cx, &cx.peek()));
            }
            for_roles.extend(cx.comma_list(role_spec)?);
        } else if cx.word("IN") {
            cx.expect_word("SCHEMA")?;
            if !schemas.is_empty() {
                return Err(conflicting(cx, &cx.peek()));
            }
            schemas.extend(cx.comma_list(|c| c.ident())?);
        } else {
            break;
        }
    }
    let (is_grant, grant_option_for) = if cx.word("GRANT") {
        (true, false)
    } else if cx.word("REVOKE") {
        let option_for = cx.word("GRANT");
        if option_for {
            cx.expect_word("OPTION")?;
            cx.expect_word("FOR")?;
        }
        (false, option_for)
    } else {
        return Err(cx.fail_here());
    };
    let (privileges, has_column_list) = privilege_list(cx)?;
    cx.expect_word("ON")?;
    let object = if cx.word("TABLES") {
        DefaultAclObject::Tables
    } else if cx.word("FUNCTIONS") || cx.word("ROUTINES") {
        DefaultAclObject::Functions
    } else if cx.word("SEQUENCES") {
        DefaultAclObject::Sequences
    } else if cx.word("TYPES") {
        DefaultAclObject::Types
    } else if cx.word("SCHEMAS") {
        DefaultAclObject::Schemas
    } else if cx.word("LARGE") {
        cx.expect_word("OBJECTS")?;
        DefaultAclObject::LargeObjects
    } else {
        return Err(cx.fail_here());
    };
    let grantees;
    let mut with_grant_option = false;
    let mut cascade = false;
    if is_grant {
        cx.expect_word("TO")?;
        grantees = cx.comma_list(|cx| { cx.word("GROUP"); role_spec(cx) })?;
        if cx.word("WITH") {
            cx.expect_word("GRANT")?;
            cx.expect_word("OPTION")?;
            with_grant_option = true;
        }
    } else {
        cx.expect_word("FROM")?;
        grantees = cx.comma_list(|cx| { cx.word("GROUP"); role_spec(cx) })?;
        cascade = parse_drop_behavior(cx);
    }
    cx.finish()?;
    Ok(ExtraStatement::AlterDefaultPrivileges(AlterDefaultPrivileges {
        for_roles,
        schemas,
        is_grant,
        grant_option_for,
        privileges,
        has_column_list,
        object,
        grantees,
        with_grant_option,
        cascade,
    }))
}

/// gram.y `privileges`: `ALL [PRIVILEGES]` (`None`) or privilege names, and whether one has a column list.
/// `ALTER SYSTEM` is one name of two words.
fn privilege_list(cx: &mut Cx<'_>) -> Result<(Option<Vec<Ident>>, bool)> {
    let mut has_column_list = false;
    if cx.word("ALL") {
        cx.word("PRIVILEGES");
        if cx.token(&Token::LParen) {
            has_column_list = true;
            cx.comma_list(|c| c.ident())?;
            cx.expect_token(&Token::RParen)?;
        }
        return Ok((None, has_column_list));
    }
    let names = cx.comma_list(|c| {
        let start = c.peek().span;
        if c.word("ALTER") {
            c.expect_word("SYSTEM")?;
            return Ok(Ident::with_span(start, "ALTER SYSTEM"));
        }
        let name = c.ident()?;
        if c.token(&Token::LParen) {
            has_column_list = true;
            c.comma_list(|c| c.ident())?;
            c.expect_token(&Token::RParen)?;
        }
        Ok(name)
    })?;
    Ok((Some(names), has_column_list))
}

/// Is the chunk a `GRANT` or `REVOKE` of privileges `ON PARAMETER name`? A table named `parameter`
/// (`ON parameter TO role`) is not: no name follows the word there.
fn is_parameter_grant(tokens: &[TokenWithSpan]) -> bool {
    let sig: Vec<&TokenWithSpan> = tokens.iter().filter(|t| !matches!(t.token, Token::Whitespace(_))).collect();
    let Some(first) = sig.first() else { return false };
    if !is_word(first, "GRANT") && !is_word(first, "REVOKE") {
        return false;
    }
    let Some(on) = sig.iter().position(|t| is_word(t, "ON")) else { return false };
    sig.get(on + 1).is_some_and(|t| is_word(t, "PARAMETER"))
        && sig.get(on + 2).is_some_and(|t| {
            matches!(t.token, Token::Word(_)) && !is_word(t, "TO") && !is_word(t, "FROM")
        })
}

/// `GRANT privileges ON PARAMETER name, ... TO role, ... [WITH GRANT OPTION] [GRANTED BY role]` and
/// `REVOKE [GRANT OPTION FOR] privileges ON PARAMETER name, ... FROM role, ... [GRANTED BY role]
/// [CASCADE | RESTRICT]`.
fn parse_parameter_grant(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    let is_grant = cx.word("GRANT");
    let mut grant_option = false;
    if !is_grant {
        cx.expect_word("REVOKE")?;
        if cx.word("GRANT") {
            cx.expect_word("OPTION")?;
            cx.expect_word("FOR")?;
            grant_option = true;
        }
    }
    let (privileges, has_column_list) = privilege_list(cx)?;
    cx.expect_word("ON")?;
    cx.expect_word("PARAMETER")?;
    let parameters = cx.comma_list(dotted_name)?;
    cx.expect_word(if is_grant { "TO" } else { "FROM" })?;
    let grantees = role_list(cx)?;
    if is_grant && cx.word("WITH") {
        cx.expect_word("GRANT")?;
        cx.expect_word("OPTION")?;
        grant_option = true;
    }
    let granted_by = parse_granted_by(cx)?;
    let cascade = !is_grant && parse_drop_behavior(cx);
    cx.finish()?;
    Ok(ExtraStatement::ParameterGrant(ParameterGrant {
        is_grant,
        grant_option,
        privileges,
        has_column_list,
        parameters,
        grantees,
        granted_by,
        cascade,
    }))
}

fn parse_drop_owned(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("DROP")?;
    cx.expect_word("OWNED")?;
    cx.expect_word("BY")?;
    let roles = cx.comma_list(role_spec)?;
    let cascade = parse_drop_behavior(cx);
    cx.finish()?;
    Ok(ExtraStatement::DropOwned { roles, cascade })
}

/// PG `DropdbStmt`: `DROP DATABASE [IF EXISTS] name [[WITH] (FORCE [, ...])]`.
fn parse_drop_database(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("DROP")?;
    cx.expect_word("DATABASE")?;
    let if_exists = cx.word("IF");
    if if_exists {
        cx.expect_word("EXISTS")?;
    }
    let name = cx.ident()?;
    let with = cx.word("WITH");
    let mut force = false;
    if cx.token(&Token::LParen) {
        cx.comma_list(|cx| cx.expect_word("FORCE"))?;
        cx.expect_token(&Token::RParen)?;
        force = true;
    } else if with {
        return Err(cx.fail_here());
    }
    cx.finish()?;
    Ok(ExtraStatement::DropDatabase { name, if_exists, force })
}

/// PG `ReassignOwnedStmt`: `REASSIGN OWNED BY role_list TO RoleSpec`.
fn parse_reassign_owned(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("REASSIGN")?;
    cx.expect_word("OWNED")?;
    cx.expect_word("BY")?;
    let old_roles = cx.comma_list(role_spec)?;
    cx.expect_word("TO")?;
    let new_role = role_spec(cx)?;
    cx.finish()?;
    Ok(ExtraStatement::ReassignOwned { old_roles, new_role })
}

/// PG `AlterSeqStmt` (`ALTER SEQUENCE [IF EXISTS] qualified_name SeqOptList`) plus the sequence
/// forms of `AlterTableStmt` (RENAME TO, OWNER TO, SET SCHEMA, SET LOGGED/UNLOGGED).
fn parse_alter_sequence(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    cx.expect_word("SEQUENCE")?;
    let if_exists = parse_if_exists(cx)?;
    let name = cx.object_name()?;
    let action = if cx.word("RENAME") {
        cx.expect_word("TO")?;
        AlterSequenceAction::RenameTo(cx.ident()?)
    } else if cx.word("OWNER") {
        cx.expect_word("TO")?;
        AlterSequenceAction::OwnerTo(role_spec(cx)?)
    } else if cx.word("SET") {
        if cx.word("SCHEMA") {
            AlterSequenceAction::SetSchema(cx.ident()?)
        } else if cx.word("LOGGED") {
            AlterSequenceAction::SetLogged(true)
        } else if cx.word("UNLOGGED") {
            AlterSequenceAction::SetLogged(false)
        } else {
            return Err(cx.fail_here());
        }
    } else {
        match seq_options(cx, false)? {
            Parsed::Value(opts) => {
                if opts.is_empty() {
                    return Err(cx.fail_here());
                }
                AlterSequenceAction::Options(opts)
            }
            Parsed::Unsupported(feature) => return Ok(unsupported(feature)),
        }
    };
    cx.finish()?;
    Ok(ExtraStatement::AlterSequence { if_exists, name, action })
}

/// PG `CreateSeqStmt`: `CREATE OptTemp SEQUENCE [IF NOT EXISTS] qualified_name OptSeqOptList`. The
/// options come in any order (`SeqOptElem`); repeats are a binder error (42601).
fn parse_create_sequence(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("CREATE")?;
    let (mut temporary, mut unlogged) = (false, false);
    loop {
        if cx.word("GLOBAL") || cx.word("LOCAL") {
            continue;
        } else if cx.word("TEMP") || cx.word("TEMPORARY") {
            temporary = true;
        } else if cx.word("UNLOGGED") {
            unlogged = true;
        } else {
            break;
        }
    }
    cx.expect_word("SEQUENCE")?;
    let if_not_exists = if cx.word("IF") {
        cx.expect_word("NOT")?;
        cx.expect_word("EXISTS")?;
        true
    } else {
        false
    };
    let name = cx.object_name()?;
    let options = match seq_options(cx, true)? {
        Parsed::Value(o) => o,
        Parsed::Unsupported(feature) => return Ok(unsupported(feature)),
    };
    cx.finish()?;
    Ok(ExtraStatement::CreateSequence { temporary, unlogged, if_not_exists, name, options })
}

/// PG `CreateRoleStmt` / `CreateUserStmt` / `CreateGroupStmt`:
/// `CREATE {ROLE|USER|GROUP} RoleId opt_with OptRoleList`.
fn parse_create_role(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("CREATE")?;
    let kind = if cx.word("ROLE") {
        RoleStmtKind::Role
    } else if cx.word("USER") {
        RoleStmtKind::User
    } else {
        cx.expect_word("GROUP")?;
        RoleStmtKind::Group
    };
    let name = cx.ident()?;
    cx.word("WITH");
    let options = role_options(cx, true)?;
    cx.finish()?;
    Ok(ExtraStatement::CreateRole { kind, name, options })
}

/// PG `AlterRoleStmt`: `ALTER {ROLE|USER} RoleSpec opt_with AlterOptRoleList`, and `AlterRoleSetStmt`:
/// `ALTER {ROLE|USER} {RoleSpec | ALL} [IN DATABASE name] SetResetClause`.
fn parse_alter_role(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    if cx.word("GROUP") {
        return parse_alter_group(cx);
    }
    if !cx.word("ROLE") {
        cx.expect_word("USER")?;
    }
    let all = is_word(&cx.peek(), "ALL");
    let name = if all { cx.ident()? } else { role_spec(cx)? };
    if ["IN", "SET", "RESET"].iter().any(|w| is_word(&cx.peek(), w)) {
        let database = if cx.word("IN") {
            cx.expect_word("DATABASE")?;
            Some(cx.ident()?)
        } else {
            None
        };
        let change = match stored_setting(cx)? {
            Parsed::Value(change) => change,
            Parsed::Unsupported(feature) => return Ok(unsupported(feature)),
        };
        cx.finish()?;
        return Ok(ExtraStatement::AlterRoleSetting { name, database, change });
    }
    if all {
        return Err(cx.fail_here());
    }
    cx.word("WITH");
    let options = role_options(cx, false)?;
    cx.finish()?;
    Ok(ExtraStatement::AlterRole { name, options, drop_members: false })
}

/// PG `AlterGroupStmt` and the GROUP form of `RenameStmt`, after `ALTER GROUP`.
fn parse_alter_group(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    let name = role_spec(cx)?;
    if cx.word("RENAME") {
        cx.expect_word("TO")?;
        let new_name = role_spec(cx)?;
        cx.finish()?;
        return Ok(ExtraStatement::RenameGroup { name, new_name });
    }
    let drop_members = !cx.word("ADD");
    if drop_members {
        cx.expect_word("DROP")?;
    }
    cx.expect_word("USER")?;
    let pos = cx.src.pos_of_span(cx.peek().span);
    let members = role_list(cx)?;
    cx.finish()?;
    let options = vec![RoleOptionItem { option: RoleOptionAst::RoleMembers(members), pos }];
    Ok(ExtraStatement::AlterRole { name, options, drop_members })
}

/// PG `SignedIconst` as `i32`: optional sign, then an integer token that fits `int` (a larger one
/// is lexed as a numeric constant, hence a syntax error at the number).
fn signed_iconst(cx: &mut Cx<'_>) -> Result<i32> {
    let neg = if cx.token(&Token::Minus) {
        true
    } else {
        cx.token(&Token::Plus);
        false
    };
    let t = cx.peek();
    match &t.token {
        Token::Number(digits, _) if digits.bytes().all(|b| b.is_ascii_digit()) => match digits.parse::<i32>() {
            Ok(v) => {
                cx.p.next_token();
                Ok(if neg { -v } else { v })
            }
            Err(_) => Err(cx.fail_at(&t)),
        },
        _ => Err(cx.fail_at(&t)),
    }
}

/// `role_list`.
fn role_list(cx: &mut Cx<'_>) -> Result<Vec<Ident>> {
    cx.comma_list(role_spec)
}

/// PG `OptRoleList` (`create = true`, `CreateOptRoleElem`) or `AlterOptRoleList` (`AlterOptRoleElem`):
/// options in any order up to the end of the statement.
fn role_options(cx: &mut Cx<'_>, create: bool) -> Result<Vec<RoleOptionItem>> {
    let mut out = Vec::new();
    loop {
        let t = cx.peek();
        if is_eof(&t) {
            break;
        }
        let pos = cx.src.pos_of_span(t.span.clone());
        let option = if cx.word("PASSWORD") {
            if cx.word("NULL") {
                RoleOptionAst::Password(None)
            } else {
                match cx.string_const() {
                    Some(s) => RoleOptionAst::Password(Some(s)),
                    None => return Err(cx.fail_here()),
                }
            }
        } else if cx.word("ENCRYPTED") {
            cx.expect_word("PASSWORD")?;
            match cx.string_const() {
                Some(s) => RoleOptionAst::Password(Some(s)),
                None => return Err(cx.fail_here()),
            }
        } else if cx.word("UNENCRYPTED") {
            cx.expect_word("PASSWORD")?;
            if cx.string_const().is_none() {
                return Err(cx.fail_here());
            }
            let e = PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "UNENCRYPTED PASSWORD is no longer supported")
                .with_hint("Remove UNENCRYPTED to store the password in encrypted form instead.");
            return Err(diag::with_position(e, pos));
        } else if cx.word("INHERIT") {
            RoleOptionAst::Inherit(true)
        } else if cx.word("CONNECTION") {
            cx.expect_word("LIMIT")?;
            RoleOptionAst::ConnectionLimit(signed_iconst(cx)?)
        } else if cx.word("VALID") {
            cx.expect_word("UNTIL")?;
            match cx.string_const() {
                Some(s) => RoleOptionAst::ValidUntil(s),
                None => return Err(cx.fail_here()),
            }
        } else if cx.word("USER") {
            RoleOptionAst::RoleMembers(role_list(cx)?)
        } else if create && cx.word("SYSID") {
            let n = cx.peek();
            match &n.token {
                Token::Number(d, _) if d.bytes().all(|b| b.is_ascii_digit()) && d.parse::<i32>().is_ok() => {
                    cx.p.next_token();
                    RoleOptionAst::Sysid
                }
                _ => return Err(cx.fail_at(&n)),
            }
        } else if create && cx.word("ADMIN") {
            RoleOptionAst::AdminMembers(role_list(cx)?)
        } else if create && cx.word("ROLE") {
            RoleOptionAst::RoleMembers(role_list(cx)?)
        } else if create && cx.word("IN") {
            if !(cx.word("ROLE") || cx.word("GROUP")) {
                return Err(cx.fail_here());
            }
            RoleOptionAst::AddRoleTo(role_list(cx)?)
        } else if let Token::Word(w) = &t.token {
            // The IDENT production: a plain identifier naming a boolean attribute.
            let word = w.value.to_ascii_lowercase();
            let (which, on) = match word.as_str() {
                "superuser" => (0, true),
                "nosuperuser" => (0, false),
                "createrole" => (1, true),
                "nocreaterole" => (1, false),
                "replication" => (2, true),
                "noreplication" => (2, false),
                "createdb" => (3, true),
                "nocreatedb" => (3, false),
                "login" => (4, true),
                "nologin" => (4, false),
                "bypassrls" => (5, true),
                "nobypassrls" => (5, false),
                "noinherit" => (6, false),
                _ => {
                    // Any identifier that is not a keyword reaches the IDENT action and is reported
                    // there; a keyword in this position is an ordinary syntax error.
                    // SYSID is a PostgreSQL keyword that sqlparser does not list.
                    let pg_keyword = word == "sysid";
                    if w.quote_style.is_some() || (w.keyword == Keyword::NoKeyword && !pg_keyword) {
                        // An unquoted name is folded to lower case by the lexer (PG `downcase_identifier`).
                        let shown = if w.quote_style.is_some() { w.value.clone() } else { w.value.to_ascii_lowercase() };
                        let e = PgError::syntax(format!("unrecognized role option \"{shown}\""), None);
                        return Err(diag::with_position(e, pos));
                    }
                    return Err(cx.fail_at(&t));
                }
            };
            cx.p.next_token();
            match which {
                0 => RoleOptionAst::Superuser(on),
                1 => RoleOptionAst::CreateRole(on),
                2 => RoleOptionAst::Replication(on),
                3 => RoleOptionAst::CreateDb(on),
                4 => RoleOptionAst::Login(on),
                5 => RoleOptionAst::BypassRls(on),
                _ => RoleOptionAst::Inherit(on),
            }
        } else {
            return Err(cx.fail_at(&t));
        };
        out.push(RoleOptionItem { option, pos });
    }
    Ok(out)
}

/// Is the next token the start of a `NumericOnly`?
fn starts_numeric(cx: &Cx<'_>) -> bool {
    matches!(cx.peek().token, Token::Number(..) | Token::Plus | Token::Minus)
}

/// PG `SeqOptList` items, in written order, until a token that is not a sequence option (the
/// caller's `finish` reports it). `LOGGED`, `UNLOGGED` and `SEQUENCE NAME` are grammar items PG
/// accepts in this list but PGArbor does not implement.
fn seq_options(cx: &mut Cx<'_>, for_create: bool) -> Result<Parsed<Vec<SequenceOptionAst>>> {
    let mut out = Vec::new();
    loop {
        if is_eof(&cx.peek()) {
            break;
        }
        if cx.word("AS") {
            out.push(SequenceOptionAst::As(cx.data_type()?));
        } else if cx.word("CACHE") {
            out.push(SequenceOptionAst::Cache(cx.numeric()?));
        } else if cx.word("CYCLE") {
            out.push(SequenceOptionAst::Cycle(true));
        } else if cx.word("NO") {
            if cx.word("CYCLE") {
                out.push(SequenceOptionAst::Cycle(false));
            } else if cx.word("MAXVALUE") {
                out.push(SequenceOptionAst::MaxValue(None));
            } else if cx.word("MINVALUE") {
                out.push(SequenceOptionAst::MinValue(None));
            } else {
                return Err(cx.fail_here());
            }
        } else if cx.word("INCREMENT") {
            cx.word("BY");
            out.push(SequenceOptionAst::IncrementBy(cx.numeric()?));
        } else if cx.word("MAXVALUE") {
            out.push(SequenceOptionAst::MaxValue(Some(cx.numeric()?)));
        } else if cx.word("MINVALUE") {
            out.push(SequenceOptionAst::MinValue(Some(cx.numeric()?)));
        } else if cx.word("OWNED") {
            cx.expect_word("BY")?;
            // `OWNED BY NONE` (a single unqualified word NONE, sequence.c) detaches the sequence.
            let none = is_word(&cx.peek(), "NONE") && !matches!(cx.p.peek_nth_token(1).token, Token::Period);
            if none {
                cx.p.next_token();
                out.push(SequenceOptionAst::OwnedBy(None));
            } else {
                out.push(SequenceOptionAst::OwnedBy(Some(cx.object_name()?)));
            }
        } else if cx.word("START") {
            cx.word("WITH");
            out.push(SequenceOptionAst::StartWith(cx.numeric()?));
        } else if cx.word("RESTART") {
            if cx.word("WITH") {
                out.push(SequenceOptionAst::Restart(Some(cx.numeric()?)));
            } else if starts_numeric(cx) {
                out.push(SequenceOptionAst::Restart(Some(cx.numeric()?)));
            } else {
                out.push(SequenceOptionAst::Restart(None));
            }
        } else if cx.word("LOGGED") {
            if !for_create {
                return Ok(Parsed::Unsupported("ALTER SEQUENCE ... LOGGED"));
            }
            out.push(SequenceOptionAst::Logged(true));
        } else if cx.word("UNLOGGED") {
            if !for_create {
                return Ok(Parsed::Unsupported("ALTER SEQUENCE ... UNLOGGED"));
            }
            out.push(SequenceOptionAst::Logged(false));
        } else if cx.word("SEQUENCE") {
            if !for_create {
                return Ok(Parsed::Unsupported("ALTER SEQUENCE ... SEQUENCE NAME"));
            }
            cx.expect_word("NAME")?;
            cx.object_name()?;
            out.push(SequenceOptionAst::SequenceName);
        } else {
            break;
        }
    }
    Ok(Parsed::Value(out))
}

/// PG `AlterDomainStmt`: SET/DROP DEFAULT, SET/DROP NOT NULL, ADD [CONSTRAINT n] CHECK (expr)
/// [NOT VALID], DROP CONSTRAINT [IF EXISTS], RENAME CONSTRAINT, VALIDATE CONSTRAINT, RENAME TO,
/// OWNER TO, SET SCHEMA.
/// `CHECK constraints cannot be marked ENFORCED` / `NOT ENFORCED` at the attribute, for ALTER DOMAIN.
fn domain_check_enforceability_error(cx: &Cx<'_>, attr: &TokenWithSpan, what: &str) -> PgError {
    let mut e = PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("CHECK constraints cannot be marked {what}"));
    e.position = cx.src.pos_of_span(attr.span.clone());
    e
}

fn parse_alter_domain(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    cx.expect_word("DOMAIN")?;
    let name = cx.object_name()?;
    let action = if cx.word("SET") {
        if cx.word("DEFAULT") {
            AlterDomainAction::SetDefault(cx.expr()?)
        } else if cx.word("NOT") {
            cx.expect_word("NULL")?;
            AlterDomainAction::SetNotNull
        } else if cx.word("SCHEMA") {
            AlterDomainAction::SetSchema(cx.ident()?)
        } else {
            return Err(cx.fail_here());
        }
    } else if cx.word("DROP") {
        if cx.word("DEFAULT") {
            AlterDomainAction::DropDefault
        } else if cx.word("NOT") {
            cx.expect_word("NULL")?;
            AlterDomainAction::DropNotNull
        } else if cx.word("CONSTRAINT") {
            let if_exists = parse_if_exists(cx)?;
            let cname = cx.ident()?;
            let cascade = parse_drop_behavior(cx);
            AlterDomainAction::DropConstraint { name: cname, if_exists, cascade }
        } else {
            return Err(cx.fail_here());
        }
    } else if cx.word("ADD") {
        let cname = if cx.word("CONSTRAINT") { Some(cx.ident()?) } else { None };
        if cx.word("NOT") {
            cx.expect_word("NULL")?;
            let not = cx.peek();
            if cx.word("NOT") {
                cx.expect_word("VALID")?;
                let mut e = PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "NOT NULL constraints cannot be marked NOT VALID");
                e.position = cx.src.pos_of_span(not.span.clone());
                return Err(e);
            }
            cx.finish()?;
            return Ok(ExtraStatement::AlterDomain { name, action: AlterDomainAction::AddNotNull { name: cname } });
        }
        if !cx.word("CHECK") {
            // Other domain constraint forms exist in the grammar; PGArbor implements CHECK only.
            if cname.is_some() {
                return Ok(unsupported("ALTER DOMAIN ... ADD constraint other than CHECK"));
            }
            return Err(cx.fail_here());
        }
        cx.expect_token(&Token::LParen)?;
        let expr = cx.expr()?;
        cx.expect_token(&Token::RParen)?;
        // PG gram.y `processCASbits` without an `is_enforced` slot: a domain CHECK cannot be marked
        // ENFORCED or NOT ENFORCED, and the error is reported at that attribute.
        let mut not_valid = false;
        loop {
            let attr = cx.peek();
            if cx.word("NOT") {
                if cx.word("ENFORCED") {
                    return Err(domain_check_enforceability_error(cx, &attr, "NOT ENFORCED"));
                }
                cx.expect_word("VALID")?;
                not_valid = true;
            } else if cx.word("ENFORCED") {
                return Err(domain_check_enforceability_error(cx, &attr, "ENFORCED"));
            } else {
                break;
            }
        }
        AlterDomainAction::AddCheck { name: cname, expr, not_valid }
    } else if cx.word("RENAME") {
        if cx.word("CONSTRAINT") {
            let old = cx.ident()?;
            cx.expect_word("TO")?;
            let new = cx.ident()?;
            AlterDomainAction::RenameConstraint { old, new }
        } else {
            cx.expect_word("TO")?;
            AlterDomainAction::RenameTo(cx.ident()?)
        }
    } else if cx.word("VALIDATE") {
        cx.expect_word("CONSTRAINT")?;
        AlterDomainAction::ValidateConstraint(cx.ident()?)
    } else if cx.word("OWNER") {
        cx.expect_word("TO")?;
        AlterDomainAction::OwnerTo(role_spec(cx)?)
    } else {
        return Err(cx.fail_here());
    };
    cx.finish()?;
    Ok(ExtraStatement::AlterDomain { name, action })
}

/// gram.y `SetResetClause`: a setting stored for a role or a database.
fn stored_setting(cx: &mut Cx<'_>) -> Result<Parsed<RoutineSetting>> {
    if cx.word("RESET") {
        return Ok(Parsed::Value(routine::reset_clause(cx)?));
    }
    cx.expect_word("SET")?;
    let (first, next) = (cx.peek(), cx.p.peek_nth_token(1));
    if is_word(&first, "TRANSACTION") && !routine::starts_assignment(&next) {
        return Ok(Parsed::Unsupported("SET TRANSACTION as a stored setting"));
    }
    if is_word(&first, "SESSION") && is_word(&next, "CHARACTERISTICS") {
        return Ok(Parsed::Unsupported("SET SESSION CHARACTERISTICS as a stored setting"));
    }
    if is_word(&first, "CATALOG") && routine::is_string(&next) {
        let e = PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "current database cannot be changed");
        return Err(diag::with_position(e, cx.src.pos_of_span(next.span)));
    }
    Ok(Parsed::Value(routine::set_clause(cx)?))
}

/// The value of a CREATE DATABASE option: gram.y `NumericOnly` or `opt_boolean_or_string`.
fn database_option_value(cx: &mut Cx<'_>) -> Result<DatabaseOptionValue> {
    let first = cx.peek();
    if let Token::Word(w) = &first.token {
        let text = if w.quote_style.is_some() { w.value.clone() } else { w.value.to_ascii_lowercase() };
        cx.p.next_token();
        return Ok(DatabaseOptionValue::Text(text));
    }
    if let Some(s) = cx.string_const() {
        return Ok(DatabaseOptionValue::Text(s));
    }
    let negative = cx.token(&Token::Minus);
    if !negative {
        cx.token(&Token::Plus);
    }
    let number = cx.peek();
    let Token::Number(digits, _) = &number.token else {
        return Err(cx.fail_at(&number));
    };
    cx.p.next_token();
    let text = if negative { format!("-{digits}") } else { digits.clone() };
    Ok(match text.parse::<i32>() {
        Ok(n) => DatabaseOptionValue::Integer(n.into()),
        Err(_) => DatabaseOptionValue::Text(text),
    })
}

/// PG `CreatedbStmt`: any identifier is an option name (the binder rejects unknown ones).
fn parse_create_database(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("CREATE")?;
    cx.expect_word("DATABASE")?;
    let name = cx.ident()?;
    let options = createdb_options(cx)?;
    Ok(ExtraStatement::CreateDatabase { name, options })
}

/// PG `[WITH] createdb_opt_list`, up to the end of the statement.
fn createdb_options(cx: &mut Cx<'_>) -> Result<Vec<DatabaseOption>> {
    cx.word("WITH");
    let mut options = Vec::new();
    while !is_eof(&cx.peek()) {
        let pos = cx.src.pos_of_span(cx.peek().span);
        let name = if cx.word("CONNECTION") {
            cx.expect_word("LIMIT")?;
            "connection_limit".to_string()
        } else {
            let id = cx.ident()?;
            if id.quote_style.is_some() { id.value } else { id.value.to_ascii_lowercase() }
        };
        cx.token(&Token::Eq);
        let value = if cx.word("DEFAULT") { DatabaseOptionValue::Default } else { database_option_value(cx)? };
        options.push(DatabaseOption { name, value, pos });
    }
    Ok(options)
}

/// PG `AlterDatabaseStmt` (RENAME TO is `RenameStmt`, OWNER TO is `AlterOwnerStmt`), the
/// `alterdb_opt_item` list, and `AlterDatabaseSetStmt` (SET / RESET).
fn parse_alter_database(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    cx.expect_word("DATABASE")?;
    let name = cx.ident()?;
    let action = if cx.word("RENAME") {
        cx.expect_word("TO")?;
        AlterDatabaseAction::RenameTo(cx.ident()?)
    } else if cx.word("OWNER") {
        cx.expect_word("TO")?;
        AlterDatabaseAction::OwnerTo(role_spec(cx)?)
    } else if is_word(&cx.peek(), "SET") && is_word(&cx.p.peek_nth_token(1), "TABLESPACE") {
        cx.expect_word("SET")?;
        cx.expect_word("TABLESPACE")?;
        AlterDatabaseAction::SetTablespace(cx.ident()?)
    } else if is_word(&cx.peek(), "SET") || is_word(&cx.peek(), "RESET") {
        match stored_setting(cx)? {
            Parsed::Value(change) => AlterDatabaseAction::Setting(change),
            Parsed::Unsupported(feature) => return Ok(unsupported(feature)),
        }
    } else if cx.word("REFRESH") {
        cx.expect_word("COLLATION")?;
        cx.expect_word("VERSION")?;
        AlterDatabaseAction::RefreshCollationVersion
    } else {
        AlterDatabaseAction::Options(createdb_options(cx)?)
    };
    cx.finish()?;
    Ok(ExtraStatement::AlterDatabase { name, action })
}

/// `ALTER MATERIALIZED VIEW [IF EXISTS] name action [, action ...]` (PG `AlterTableStmt` with
/// `OBJECT_MATVIEW`). `RENAME [COLUMN] / RENAME TO`, `SET SCHEMA` and `OWNER TO` are single actions;
/// the storage-parameter, column-attribute and CLUSTER subcommands form a comma-separated list.
/// Subcommands PGArbor does not implement are reported as unsupported.
fn parse_alter_matview(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    cx.expect_word("MATERIALIZED")?;
    cx.expect_word("VIEW")?;
    let if_exists = parse_if_exists(cx)?;
    let name = cx.object_name()?;
    if cx.word("RENAME") {
        let action = if cx.word("TO") {
            AlterMatViewAction::RenameTo(cx.ident()?)
        } else {
            cx.word("COLUMN");
            let old = cx.ident()?;
            cx.expect_word("TO")?;
            let new = cx.ident()?;
            AlterMatViewAction::RenameColumn { old, new }
        };
        cx.finish()?;
        return Ok(ExtraStatement::AlterMaterializedView { if_exists, name, action });
    }
    if cx.word("OWNER") {
        cx.expect_word("TO")?;
        let action = AlterMatViewAction::OwnerTo(role_spec(cx)?);
        cx.finish()?;
        return Ok(ExtraStatement::AlterMaterializedView { if_exists, name, action });
    }
    let items = cx.comma_list(|c| matview_item(c))?;
    if let Some(feature) = items.iter().find_map(|i| match i {
        MatViewItem::Unsupported(f) => Some(*f),
        _ => None,
    }) {
        while !is_eof(&cx.peek()) {
            cx.p.next_token();
        }
        return Ok(unsupported(feature));
    }
    cx.finish()?;
    if let [MatViewItem::SetSchema(schema)] = items.as_slice() {
        let action = AlterMatViewAction::SetSchema(schema.clone());
        return Ok(ExtraStatement::AlterMaterializedView { if_exists, name, action });
    }
    let mut cmds = Vec::with_capacity(items.len());
    for item in items {
        match item {
            MatViewItem::Cmd(cmd) => cmds.push(cmd),
            // `SET SCHEMA` cannot be combined with other subcommands (PG grammar).
            MatViewItem::SetSchema(_) => return Err(cx.fail_here()),
            MatViewItem::Unsupported(_) => return Err(cx.fail_here()),
        }
    }
    Ok(ExtraStatement::AlterMaterializedViewCmds { if_exists, name, cmds })
}

/// One comma-separated item of `ALTER MATERIALIZED VIEW`: a bound subcommand, `SET SCHEMA` (standalone
/// only), or a form PGArbor does not implement (reported by its feature text).
enum MatViewItem {
    Cmd(MatViewCmd),
    SetSchema(Ident),
    Unsupported(&'static str),
}

/// One subcommand of `ALTER MATERIALIZED VIEW` (PG `alter_table_cmd`): `CLUSTER ON`, `SET WITHOUT
/// CLUSTER`, `SET (..)`, `RESET (..)`, `ALTER [COLUMN] c ...`; `SET SCHEMA` is standalone.
fn matview_item(cx: &mut Cx<'_>) -> Result<MatViewItem> {
    if cx.word("CLUSTER") {
        cx.expect_word("ON")?;
        return Ok(MatViewItem::Cmd(MatViewCmd::ClusterOn(Some(cx.ident()?))));
    }
    if cx.word("ALTER") {
        cx.word("COLUMN");
        let column = cx.ident()?;
        let action = column_attr_action(cx)?;
        return Ok(MatViewItem::Cmd(MatViewCmd::Column { column, action }));
    }
    if cx.word("RESET") {
        cx.expect_token(&Token::LParen)?;
        let names = cx.comma_list(|c| reloption_def(c))?;
        cx.expect_token(&Token::RParen)?;
        return Ok(MatViewItem::Cmd(MatViewCmd::Options(RelOptionAction::ResetOptions(names))));
    }
    if cx.word("NO") || cx.word("DEPENDS") {
        // `DEPENDS ON EXTENSION` / `NO DEPENDS ON EXTENSION`: extension dependencies are not tracked.
        return Ok(MatViewItem::Unsupported("ALTER MATERIALIZED VIEW ... DEPENDS ON EXTENSION"));
    }
    cx.expect_word("SET")?;
    if cx.word("SCHEMA") {
        return Ok(MatViewItem::SetSchema(cx.ident()?));
    }
    if cx.word("WITHOUT") {
        cx.expect_word("CLUSTER")?;
        return Ok(MatViewItem::Cmd(MatViewCmd::ClusterOn(None)));
    }
    if cx.word("ACCESS") {
        cx.expect_word("METHOD")?;
        let name = if cx.word("DEFAULT") { None } else { Some(cx.ident()?) };
        return Ok(MatViewItem::Cmd(MatViewCmd::AccessMethod(name)));
    }
    if cx.word("TABLESPACE") {
        return Ok(MatViewItem::Cmd(MatViewCmd::Tablespace(cx.ident()?)));
    }
    cx.expect_token(&Token::LParen)?;
    let options = cx.comma_list(|c| reloption_def(c))?;
    cx.expect_token(&Token::RParen)?;
    Ok(MatViewItem::Cmd(MatViewCmd::Options(RelOptionAction::SetOptions(options))))
}

/// The action after `ALTER [COLUMN] c` in `ALTER MATERIALIZED VIEW` (PG `AT_SetStatistics`,
/// `AT_SetStorage`, `AT_SetCompression`, `AT_SetOptions`, `AT_ResetOptions`).
fn column_attr_action(cx: &mut Cx<'_>) -> Result<ColumnAttrAction> {
    if cx.word("RESET") {
        cx.expect_token(&Token::LParen)?;
        let names = cx.comma_list(|c| reloption_def(c))?;
        cx.expect_token(&Token::RParen)?;
        return Ok(ColumnAttrAction::ResetOptions(names));
    }
    cx.expect_word("SET")?;
    if cx.word("STATISTICS") {
        return Ok(ColumnAttrAction::Statistics(cx.signed_int()?));
    }
    if cx.word("STORAGE") {
        return Ok(ColumnAttrAction::Storage(cx.ident()?));
    }
    if cx.word("COMPRESSION") {
        let method = if cx.word("DEFAULT") { Ident::new("default") } else { cx.ident()? };
        return Ok(ColumnAttrAction::Compression(method));
    }
    cx.expect_token(&Token::LParen)?;
    let options = cx.comma_list(|c| reloption_def(c))?;
    cx.expect_token(&Token::RParen)?;
    Ok(ColumnAttrAction::Options(options))
}

/// `CREATE`, `DROP` and `ALTER TABLESPACE` (gram.y `CreateTableSpaceStmt`, `DropTableSpaceStmt`,
/// `AlterTblSpcStmt` and the rename and owner forms).
fn parse_tablespace(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    let statement = if cx.word("CREATE") {
        cx.expect_word("TABLESPACE")?;
        let name = cx.ident()?;
        let owner = if cx.word("OWNER") { Some(role_spec(cx)?) } else { None };
        cx.expect_word("LOCATION")?;
        let location = cx.string_const().ok_or_else(|| cx.fail_here())?;
        let options = if cx.word("WITH") { tablespace_options(cx)? } else { Vec::new() };
        ExtraStatement::CreateTablespace { name, owner, location, options }
    } else if cx.word("DROP") {
        cx.expect_word("TABLESPACE")?;
        let if_exists = parse_if_exists(cx)?;
        ExtraStatement::DropTablespace { name: cx.ident()?, if_exists }
    } else {
        cx.expect_word("ALTER")?;
        cx.expect_word("TABLESPACE")?;
        let name = cx.ident()?;
        let action = if cx.word("RENAME") {
            cx.expect_word("TO")?;
            AlterTablespaceAction::RenameTo(cx.ident()?)
        } else if cx.word("OWNER") {
            cx.expect_word("TO")?;
            AlterTablespaceAction::OwnerTo(role_spec(cx)?)
        } else if cx.word("SET") {
            AlterTablespaceAction::SetOptions(tablespace_options(cx)?)
        } else {
            cx.expect_word("RESET")?;
            AlterTablespaceAction::ResetOptions(tablespace_options(cx)?)
        };
        ExtraStatement::AlterTablespace { name, action }
    };
    cx.finish()?;
    Ok(statement)
}

fn tablespace_options(cx: &mut Cx<'_>) -> Result<Vec<String>> {
    cx.expect_token(&Token::LParen)?;
    let options = cx.comma_list(|c| reloption_def(c))?;
    cx.expect_token(&Token::RParen)?;
    Ok(options)
}

/// `ALTER {TABLE | INDEX | MATERIALIZED VIEW} ALL IN TABLESPACE from [OWNED BY role, ...] SET TABLESPACE to
/// [NOWAIT]` (gram.y `AlterTableMoveAllStmt`).
fn parse_alter_all_in_tablespace(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    let kind = if cx.word("TABLE") {
        MovedKind::Table
    } else if cx.word("INDEX") {
        MovedKind::Index
    } else {
        cx.expect_word("MATERIALIZED")?;
        cx.expect_word("VIEW")?;
        MovedKind::MatView
    };
    cx.expect_word("ALL")?;
    cx.expect_word("IN")?;
    cx.expect_word("TABLESPACE")?;
    let from = cx.ident()?;
    let owners = if cx.word("OWNED") {
        cx.expect_word("BY")?;
        role_list(cx)?
    } else {
        Vec::new()
    };
    cx.expect_word("SET")?;
    cx.expect_word("TABLESPACE")?;
    let to = cx.ident()?;
    let nowait = cx.word("NOWAIT");
    cx.finish()?;
    Ok(ExtraStatement::AlterAllInTablespace { kind, from, owners, to, nowait })
}

/// `ALTER INDEX [IF EXISTS] name action, ...` with `SET (..)`, `RESET (..)` or `SET TABLESPACE t`
/// (PG `AlterTableStmt` with `OBJECT_INDEX`).
fn parse_alter_index(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    cx.expect_word("INDEX")?;
    let if_exists = parse_if_exists(cx)?;
    let name = cx.object_name()?;
    let actions = cx.comma_list(|c| rel_option_action(c, true))?;
    cx.finish()?;
    Ok(ExtraStatement::AlterIndex { if_exists, name, actions })
}

/// `ALTER VIEW [IF EXISTS] name action, ...` with `SET (..)` / `RESET (..)` (PG `AlterTableStmt` with
/// `OBJECT_VIEW`; the column and default forms stay unparsed, as before).
fn parse_alter_view(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    cx.expect_word("VIEW")?;
    let if_exists = parse_if_exists(cx)?;
    let name = cx.object_name()?;
    let actions = cx.comma_list(|c| rel_option_action(c, true))?;
    cx.finish()?;
    Ok(ExtraStatement::AlterView { if_exists, name, actions })
}

/// `ALTER VIEW [IF EXISTS] name ALTER [COLUMN] c SET DEFAULT e | DROP DEFAULT` (PG `AlterTableStmt`
/// with `OBJECT_VIEW` and `AT_ColumnDefault`).
fn parse_alter_view_column_default(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    cx.expect_word("VIEW")?;
    let if_exists = parse_if_exists(cx)?;
    let name = cx.object_name()?;
    cx.expect_word("ALTER")?;
    cx.word("COLUMN");
    let column = cx.ident()?;
    let default = if cx.word("DROP") {
        cx.expect_word("DEFAULT")?;
        None
    } else {
        cx.expect_word("SET")?;
        cx.expect_word("DEFAULT")?;
        Some(cx.expr()?)
    };
    cx.finish()?;
    Ok(ExtraStatement::AlterViewColumnDefault { if_exists, name, column, default })
}

/// `ALTER TYPE name SET SCHEMA new` (PG `AlterObjectSchemaStmt`).
fn parse_alter_type_set_schema(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    cx.expect_word("TYPE")?;
    let name = cx.object_name()?;
    cx.expect_word("SET")?;
    cx.expect_word("SCHEMA")?;
    let schema = cx.ident()?;
    cx.finish()?;
    Ok(ExtraStatement::AlterTypeSetSchema { name, schema })
}

/// `ALTER TYPE name OWNER TO role` (PG `AlterOwnerStmt`; the role may be `CURRENT_USER` etc.).
fn parse_alter_type_owner(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    cx.expect_word("TYPE")?;
    let name = cx.object_name()?;
    cx.expect_word("OWNER")?;
    cx.expect_word("TO")?;
    let role = role_spec(cx)?;
    cx.finish()?;
    Ok(ExtraStatement::AlterTypeOwner { name, role })
}

/// `ALTER TABLE [IF EXISTS] [ONLY] name SET SCHEMA s` (PG `AlterObjectSchemaStmt`, `OBJECT_TABLE`).
fn parse_alter_table_set_schema(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    cx.expect_word("TABLE")?;
    let if_exists = parse_if_exists(cx)?;
    cx.word("ONLY");
    let name = cx.object_name()?;
    cx.expect_word("SET")?;
    cx.expect_word("SCHEMA")?;
    let schema = cx.ident()?;
    cx.finish()?;
    Ok(ExtraStatement::AlterTableSetSchema { if_exists, name, schema })
}

/// `ALTER TABLE [IF EXISTS] [ONLY] name CLUSTER ON index` or `SET WITHOUT CLUSTER` (PG `AT_ClusterOn`,
/// `AT_DropCluster`).
fn parse_alter_table_cluster(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    cx.expect_word("TABLE")?;
    let if_exists = parse_if_exists(cx)?;
    cx.word("ONLY");
    let name = cx.object_name()?;
    let index = if cx.word("CLUSTER") {
        cx.expect_word("ON")?;
        Some(cx.ident()?)
    } else {
        cx.expect_word("SET")?;
        cx.expect_word("WITHOUT")?;
        cx.expect_word("CLUSTER")?;
        None
    };
    cx.finish()?;
    Ok(ExtraStatement::AlterTableCluster { if_exists, name, index })
}

/// `ALTER TABLE [IF EXISTS] [ONLY] name [NO] INHERIT parent` (PG `AT_AddInherit`, `AT_DropInherit`).
fn parse_alter_table_inherit(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    cx.expect_word("TABLE")?;
    let if_exists = parse_if_exists(cx)?;
    let only = cx.word("ONLY");
    let name = cx.object_name()?;
    if !only && cx.peek().token == Token::Mul {
        cx.p.next_token();
    }
    let inherit = !cx.word("NO");
    cx.expect_word("INHERIT")?;
    let parent = cx.object_name()?;
    cx.finish()?;
    Ok(ExtraStatement::AlterTableInherit { if_exists, name, parent, inherit })
}

/// `ALTER TABLE [IF EXISTS] [ONLY] name OF type` and `NOT OF` (PG `AT_AddOf`, `AT_DropOf`).
fn parse_alter_table_of(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    cx.expect_word("TABLE")?;
    let if_exists = parse_if_exists(cx)?;
    let only = cx.word("ONLY");
    let name = cx.object_name()?;
    if !only && cx.peek().token == Token::Mul {
        cx.p.next_token();
    }
    let drop = cx.word("NOT");
    cx.expect_word("OF")?;
    let of_type = if drop { None } else { Some(cx.object_name()?) };
    if cx.peek().token == Token::Comma {
        return Ok(unsupported("ALTER TABLE ... OF with other subcommands"));
    }
    cx.finish()?;
    Ok(ExtraStatement::AlterTableOf { if_exists, name, of_type })
}

/// `CREATE EXTENSION [IF NOT EXISTS] name [WITH] {SCHEMA s | VERSION v | FROM v | CASCADE} ...`
/// (PG `CreateExtensionStmt`), for the forms without `WITH` that sqlparser rejects. Parsed for its
/// syntax; extensions are not installable yet, so the statement is 0A000.
fn parse_create_extension_unsupported(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("CREATE")?;
    cx.expect_word("EXTENSION")?;
    if cx.word("IF") {
        cx.expect_word("NOT")?;
        cx.expect_word("EXISTS")?;
    }
    cx.ident()?;
    cx.word("WITH");
    // PG `CreateExtension` rejects a repeated option (`errorConflictingDefElem`) after the whole
    // statement parsed; remember the first repeat and its token.
    let mut seen = [false; 4];
    let mut conflict: Option<TokenWithSpan> = None;
    loop {
        let t = cx.peek();
        let which = if cx.word("SCHEMA") {
            cx.ident()?;
            0
        } else if cx.word("VERSION") || cx.word("FROM") {
            // `NonReservedWord_or_Sconst`
            if matches!(cx.peek().token, Token::SingleQuotedString(_)) {
                cx.p.next_token();
            } else {
                cx.ident()?;
            }
            if is_word(&t, "VERSION") { 1 } else { 2 }
        } else if cx.word("CASCADE") {
            3
        } else {
            break;
        };
        if seen[which] && conflict.is_none() {
            conflict = Some(t);
        }
        seen[which] = true;
    }
    cx.finish()?;
    if let Some(t) = conflict {
        return Err(conflicting(cx, &t));
    }
    Ok(unsupported("CREATE EXTENSION"))
}

/// Is the chunk a role-membership `GRANT` / `REVOKE` (no `ON` keyword: `GRANT r TO m`)? Returns whether it
/// is a GRANT (`true`) or a REVOKE (`false`). sqlparser has no AST for the role form, and a privilege
/// grant always has an `ON` (`ON` is reserved, so no role is named that unquoted).
fn role_grant_form(tokens: &[TokenWithSpan]) -> Option<bool> {
    let mut words = tokens.iter().filter_map(|t| match &t.token {
        Token::Whitespace(_) => None,
        Token::Word(w) if w.quote_style.is_none() => Some(Some(w.value.to_ascii_uppercase())),
        _ => Some(None),
    });
    let grant = match words.next()?.as_deref() {
        Some("GRANT") => true,
        Some("REVOKE") => false,
        _ => return None,
    };
    let mut has_on = false;
    let mut has_to = false;
    for w in words {
        match w.as_deref() {
            Some("ON") => has_on = true,
            Some("TO") if grant => has_to = true,
            Some("FROM") if !grant => has_to = true,
            _ => {}
        }
    }
    (!has_on && has_to).then_some(grant)
}

/// gram.y `privilege` where it names a role: `ColId`, or one of the reserved words that are privileges, with an
/// optional column list (refused when the statement runs).
fn granted_role(cx: &mut Cx<'_>) -> Result<GrantedRole> {
    let t = cx.peek();
    let mut name = cx.ident()?;
    if let (Token::Word(w), None) = (&t.token, name.quote_style) {
        let lower = w.value.to_ascii_lowercase();
        if lower == "alter" && cx.word("SYSTEM") {
            name.value = "alter system".to_string();
            return Ok(GrantedRole { name, columns: false });
        }
        if crate::strict_check::NON_COLID_KEYWORDS.contains(&lower.as_str())
            && !matches!(lower.as_str(), "select" | "references" | "create")
        {
            return Err(cx.fail_at(&t));
        }
    }
    let columns = cx.token(&Token::LParen);
    if columns {
        cx.comma_list(|c| c.ident())?;
        cx.expect_token(&Token::RParen)?;
    }
    Ok(GrantedRole { name, columns })
}

/// gram.y `privilege_list` of role names. `ALL [PRIVILEGES]` starts the other forms of the statement, which go on
/// with `ON`.
fn granted_roles(cx: &mut Cx<'_>) -> Result<Vec<GrantedRole>> {
    if cx.word("ALL") {
        cx.word("PRIVILEGES");
        return Err(cx.fail_here());
    }
    cx.comma_list(granted_role)
}

/// `GRANT role, ... TO role, ... [WITH option, ...] [GRANTED BY role]` and
/// `REVOKE [name OPTION FOR] role, ... FROM role, ... [GRANTED BY role] [CASCADE | RESTRICT]`.
fn parse_grant_role(cx: &mut Cx<'_>, grant: bool) -> Result<ExtraStatement> {
    cx.expect_word(if grant { "GRANT" } else { "REVOKE" })?;
    if grant {
        let roles = granted_roles(cx)?;
        cx.expect_word("TO")?;
        let grantees = role_list(cx)?;
        let mut options = Vec::new();
        if cx.word("WITH") {
            options = cx.comma_list(|c| {
                let name = c.ident()?;
                let value = if c.word("OPTION") || c.word("TRUE") {
                    true
                } else if c.word("FALSE") {
                    false
                } else {
                    return Err(c.fail_here());
                };
                Ok((name, value))
            })?;
        }
        let grantor = parse_granted_by(cx)?;
        cx.finish()?;
        return Ok(ExtraStatement::GrantRole { roles, grantees, options, grantor });
    }
    // `REVOKE name OPTION FOR role ..` versus `REVOKE role [, role ...] ..`: the word after the name decides.
    let mut option_for = None;
    if is_word(&cx.p.peek_nth_token(1), "OPTION") {
        // `REVOKE GRANT OPTION FOR` takes privileges on an object, so `ON` is missing.
        if cx.word("GRANT") {
            cx.expect_word("OPTION")?;
            cx.expect_word("FOR")?;
            granted_roles(cx)?;
            return Err(cx.fail_here());
        }
        option_for = Some(granted_role(cx)?.name);
        cx.expect_word("OPTION")?;
        cx.expect_word("FOR")?;
    }
    let roles = granted_roles(cx)?;
    cx.expect_word("FROM")?;
    let grantees = role_list(cx)?;
    let grantor = parse_granted_by(cx)?;
    let cascade = if cx.word("CASCADE") {
        true
    } else {
        cx.word("RESTRICT");
        false
    };
    cx.finish()?;
    Ok(ExtraStatement::RevokeRole { option_for, roles, grantees, grantor, cascade })
}

/// gram.y `opt_granted_by`.
fn parse_granted_by(cx: &mut Cx<'_>) -> Result<Option<Ident>> {
    if cx.word("GRANTED") {
        cx.expect_word("BY")?;
        return Ok(Some(role_spec(cx)?));
    }
    Ok(None)
}

/// `ALTER TABLE [IF EXISTS] [ONLY] name RESET (name, ...) [, action ...] (PG `AT_ResetRelOptions`).
fn parse_alter_table_options(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    cx.expect_word("TABLE")?;
    let if_exists = parse_if_exists(cx)?;
    cx.word("ONLY");
    let name = cx.object_name()?;
    let actions = cx.comma_list(|c| rel_option_action(c, false))?;
    cx.finish()?;
    Ok(ExtraStatement::AlterTableOptions { if_exists, name, actions })
}

/// `ALTER VIEW [IF EXISTS] name OWNER TO role` (PG `AlterTableStmt` with `OBJECT_VIEW`, `AT_ChangeOwner`).
fn parse_alter_view_owner(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    cx.expect_word("VIEW")?;
    let if_exists = parse_if_exists(cx)?;
    let name = cx.object_name()?;
    cx.expect_word("OWNER")?;
    cx.expect_word("TO")?;
    let role = role_spec(cx)?;
    cx.finish()?;
    Ok(ExtraStatement::AlterViewOwner { if_exists, name, role })
}

/// `ALTER VIEW [IF EXISTS] name RENAME TO new` or `RENAME [COLUMN] old TO new` (PG `RenameStmt`).
fn parse_alter_view_rename(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    cx.expect_word("VIEW")?;
    let if_exists = parse_if_exists(cx)?;
    let name = cx.object_name()?;
    let action = if cx.word("SET") {
        cx.expect_word("SCHEMA")?;
        AlterMatViewAction::SetSchema(cx.ident()?)
    } else if cx.word("RENAME") && cx.word("TO") {
        AlterMatViewAction::RenameTo(cx.ident()?)
    } else {
        cx.word("COLUMN");
        let old = cx.ident()?;
        cx.expect_word("TO")?;
        let new = cx.ident()?;
        AlterMatViewAction::RenameColumn { old, new }
    };
    cx.finish()?;
    Ok(ExtraStatement::AlterViewRename { if_exists, name, action })
}

/// `ALTER TYPE name RENAME ATTRIBUTE old TO new [CASCADE | RESTRICT]` (PG `RenameStmt`, `OBJECT_ATTRIBUTE`).
fn parse_alter_type_rename_attribute(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    cx.expect_word("TYPE")?;
    let name = cx.object_name()?;
    cx.expect_word("RENAME")?;
    cx.expect_word("ATTRIBUTE")?;
    let old = cx.ident()?;
    cx.expect_word("TO")?;
    let new = cx.ident()?;
    let cascade = if cx.word("CASCADE") {
        true
    } else {
        cx.word("RESTRICT");
        false
    };
    cx.finish()?;
    Ok(ExtraStatement::AlterTypeRenameAttribute { name, old, new, cascade })
}

/// `ALTER INDEX [IF EXISTS] name ALTER [COLUMN] {column|n} SET STATISTICS n` (PG `AT_SetStatistics`),
/// and `ALTER INDEX [IF EXISTS] name ALTER [COLUMN] column {SET | RESET} (opts)` (PG `AT_SetOptions`,
/// `AT_ResetOptions`). The statistics target is not stored yet, so that form is 0A000; the option forms
/// are refused for every index by the binder.
fn parse_alter_index_column(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    cx.expect_word("INDEX")?;
    let if_exists = parse_if_exists(cx)?;
    let name = cx.object_name()?;
    cx.expect_word("ALTER")?;
    cx.word("COLUMN");
    // The grammar takes a bare column number only for SET STATISTICS.
    let numbered = matches!(cx.peek().token, Token::Number(..));
    let column = if numbered {
        let token = cx.peek();
        let text = cx.numeric()?;
        if !text.bytes().all(|b| b.is_ascii_digit()) {
            return Err(cx.fail_at(&token));
        }
        match text.parse::<i16>() {
            Ok(n) if n > 0 => IndexColumnSpec::Number(n),
            _ => {
                let e = PgError::new(SqlState::INVALID_PARAMETER_VALUE, "column number must be in range from 1 to 32767");
                return Err(diag::with_position(e, cx.src.pos_of_span(token.span.clone())));
            }
        }
    } else {
        let column = cx.ident()?;
        if cx.word("RESET") {
            cx.expect_token(&Token::LParen)?;
            cx.comma_list(|c| dotted_name(c))?;
            cx.expect_token(&Token::RParen)?;
            cx.finish()?;
            return Ok(ExtraStatement::AlterIndexColumnOptions { if_exists, name, set: false });
        }
        IndexColumnSpec::Name(if column.quote_style.is_some() { column.value } else { column.value.to_ascii_lowercase() })
    };
    cx.expect_word("SET")?;
    if !numbered && matches!(cx.peek().token, Token::LParen) {
        cx.expect_token(&Token::LParen)?;
        cx.comma_list(|c| reloption_def(c))?;
        cx.expect_token(&Token::RParen)?;
        cx.finish()?;
        return Ok(ExtraStatement::AlterIndexColumnOptions { if_exists, name, set: true });
    }
    cx.expect_word("STATISTICS")?;
    let target = if cx.word("DEFAULT") { -1 } else { cx.signed_int()? };
    cx.finish()?;
    Ok(ExtraStatement::AlterIndexColumnStatistics { if_exists, name, column, target })
}

/// `ALTER INDEX IF EXISTS name RENAME TO new` (PG `RenameStmt`, `OBJECT_INDEX`, `missing_ok`).
fn parse_alter_index_rename(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    cx.expect_word("INDEX")?;
    let if_exists = parse_if_exists(cx)?;
    let name = cx.object_name()?;
    cx.expect_word("RENAME")?;
    cx.expect_word("TO")?;
    let new_name = cx.ident()?;
    cx.finish()?;
    Ok(ExtraStatement::AlterIndexRename { if_exists, name, new_name })
}

/// `ALTER TABLE [IF EXISTS] [ONLY] name {ATTACH PARTITION p {FOR VALUES ..|DEFAULT} | DETACH PARTITION p
/// [CONCURRENTLY|FINALIZE]}` and `ALTER INDEX name ATTACH PARTITION p` (PG `partition_cmd`,
/// `AT_AttachPartition` / `AT_DetachPartition` / `AT_AttachPartitionIndex`). DETACH takes CONCURRENTLY or FINALIZE.
fn parse_alter_partition_cmd(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    let is_index = cx.word("INDEX");
    if !is_index {
        cx.expect_word("TABLE")?;
    }
    let if_exists = parse_if_exists(cx)?;
    // PG: `ALTER INDEX IF EXISTS` has no partition command.
    if is_index && if_exists {
        while !is_word(&cx.peek(), "ATTACH") && !is_eof(&cx.peek()) {
            cx.p.next_token();
        }
        return Err(cx.fail_here());
    }
    if !is_index {
        cx.word("ONLY");
    }
    let name = cx.object_name()?;
    let attach = cx.word("ATTACH");
    if !attach {
        cx.expect_word("DETACH")?;
    }
    cx.expect_word("PARTITION")?;
    let partition = cx.object_name()?;
    if !attach {
        let mode = if cx.word("CONCURRENTLY") {
            crate::ir::DetachMode::Concurrently
        } else if cx.word("FINALIZE") {
            crate::ir::DetachMode::Finalize
        } else {
            crate::ir::DetachMode::Plain
        };
        if is_index || !is_eof(&cx.peek()) {
            return Err(cx.fail_here());
        }
        return Ok(ExtraStatement::DetachPartition { if_exists, name, partition, mode });
    }
    if is_index {
        return Ok(ExtraStatement::AttachIndexPartition { name, partition });
    }
    let for_values = Box::new(partition_for_values(cx)?);
    Ok(ExtraStatement::AttachPartition { if_exists, name, partition, for_values })
}

/// The bound of ATTACH PARTITION, which must end the command. sqlparser only parses it as part of
/// `CREATE TABLE ... PARTITION OF`, so the tokens of the bound alone are parsed behind such a head;
/// taking more would let it read other `CREATE TABLE` clauses, which would then be lost.
fn partition_for_values(cx: &mut Cx<'_>) -> Result<sqlparser::ast::ForValues> {
    let dialect = sqlparser::dialect::PostgreSqlDialect {};
    let head = sqlparser::tokenizer::Tokenizer::new(&dialect, "CREATE TABLE c PARTITION OF p ")
        .tokenize_with_location();
    let mut tokens = head.map_err(|_| cx.fail_here())?;
    let word = |cx: &mut Cx<'_>, tokens: &mut Vec<TokenWithSpan>, w: &str| {
        let found = is_word(&cx.peek(), w);
        if found {
            tokens.push(cx.p.next_token());
        }
        found
    };
    let group = |cx: &mut Cx<'_>, tokens: &mut Vec<TokenWithSpan>| {
        if cx.peek().token != Token::LParen {
            return Err(cx.fail_here());
        }
        let mut depth = 0usize;
        loop {
            match cx.peek().token {
                Token::LParen => depth += 1,
                Token::RParen => depth -= 1,
                Token::EOF => return Err(cx.fail_here()),
                _ => {}
            }
            tokens.push(cx.p.next_token());
            if depth == 0 {
                return Ok(());
            }
        }
    };
    if !word(cx, &mut tokens, "DEFAULT") {
        if !(word(cx, &mut tokens, "FOR") && word(cx, &mut tokens, "VALUES")) {
            return Err(cx.fail_here());
        }
        if word(cx, &mut tokens, "FROM") {
            group(cx, &mut tokens)?;
            if !word(cx, &mut tokens, "TO") {
                return Err(cx.fail_here());
            }
        } else if !(word(cx, &mut tokens, "IN") || word(cx, &mut tokens, "WITH")) {
            return Err(cx.fail_here());
        }
        group(cx, &mut tokens)?;
    }
    if !is_eof(&cx.peek()) {
        return Err(cx.fail_here());
    }
    let mut parser = nesting::parser(&dialect, tokens)?;
    let parsed = parser.parse_statement();
    let complete = parser.peek_token().token == Token::EOF;
    match parsed {
        Ok(sqlparser::ast::Statement::CreateTable(ct)) if complete => ct.for_values.ok_or_else(|| cx.fail_here()),
        _ => Err(cx.fail_here()),
    }
}

/// One subcommand of ALTER INDEX / ALTER VIEW: `RESET (name, ...)`, `SET (name [= value], ...)`, or
/// `SET TABLESPACE name` when `tablespace` is allowed (PG `alter_table_cmd` storage-parameter forms).
fn rel_option_action(cx: &mut Cx<'_>, tablespace: bool) -> Result<RelOptionAction> {
    if cx.word("RESET") {
        cx.expect_token(&Token::LParen)?;
        let names = cx.comma_list(|c| reloption_def(c))?;
        cx.expect_token(&Token::RParen)?;
        return Ok(RelOptionAction::ResetOptions(names));
    }
    cx.expect_word("SET")?;
    if tablespace && cx.word("TABLESPACE") {
        return Ok(RelOptionAction::SetTablespace(cx.ident()?));
    }
    cx.expect_token(&Token::LParen)?;
    let options = cx.comma_list(|c| reloption_def(c))?;
    cx.expect_token(&Token::RParen)?;
    Ok(RelOptionAction::SetOptions(options))
}

/// PG `def_elem` of a storage-parameter list: `name [= def_arg]`, returned as `name=value`, or as the
/// bare `name` when there is no value.
fn reloption_def(cx: &mut Cx<'_>) -> Result<String> {
    let name = dotted_name(cx)?;
    if !cx.token(&Token::Eq) {
        return Ok(name);
    }
    let value = var_value(cx)?;
    Ok(format!("{name}={value}"))
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use sqlparser::tokenizer::{Location, Span, Tokenizer};

    /// Tokenize a chunk and terminate it with EOF, as `parser::parse` does.
    fn lex(sql: &str) -> Vec<TokenWithSpan> {
        let dialect = PostgreSqlDialect {};
        let mut toks = Tokenizer::new(&dialect, sql).tokenize_with_location().expect("tokenize");
        let end = toks.last().map(|t| t.span.end).unwrap_or(Location { line: 1, column: 1 });
        toks.push(TokenWithSpan::new(Token::EOF, Span::new(end, end)));
        toks
    }

    fn run(sql: &str) -> Result<ExtraStatement> {
        let src = SourceMap::new(sql);
        parse_extra(lex(sql), &src)
    }

    #[test]
    fn import_foreign_schema_parses_its_filter_and_options() {
        use crate::ext_stmt::{ExtStmt, ForeignStmt, ImportLimit};
        let ExtraStatement::Ext(ExtStmt::Foreign(ForeignStmt::ImportSchema { limit, local_schema, options, .. })) =
            ok("IMPORT FOREIGN SCHEMA s1 EXCEPT (t1, t2) FROM SERVER s9 INTO public OPTIONS (option1 'value1')")
        else {
            panic!("IMPORT FOREIGN SCHEMA is not parsed as a foreign statement");
        };
        assert_eq!(limit, ImportLimit::Except(vec![ident("t1"), ident("t2")]));
        assert_eq!(local_schema, ident("public"));
        assert_eq!(options.len(), 1);
        let ExtraStatement::Ext(ExtStmt::Foreign(ForeignStmt::ImportSchema { limit, .. })) =
            ok("IMPORT FOREIGN SCHEMA s1 FROM SERVER s9 INTO public")
        else {
            panic!("IMPORT FOREIGN SCHEMA is not parsed as a foreign statement");
        };
        assert_eq!(limit, ImportLimit::All);
    }

    #[test]
    fn alter_database_forms_parse_to_their_actions() {
        let db = |action| ExtraStatement::AlterDatabase { name: "d".into(), action };
        assert_eq!(
            ok("ALTER DATABASE d"),
            db(AlterDatabaseAction::Options(vec![]))
        );
        assert_eq!(ok("ALTER DATABASE d RESET ALL"), db(AlterDatabaseAction::Setting(RoutineSetting::ResetAll)));
        assert_eq!(
            ok("ALTER DATABASE d SET TABLESPACE pg_default"),
            db(AlterDatabaseAction::SetTablespace("pg_default".into()))
        );
        assert!(run("ALTER DATABASE d SET TABLESPACE").is_err());
        assert!(run("ALTER DATABASE d SET enable_indexscan").is_err());
    }

    #[test]
    fn create_transform_element_list_follows_gram_y() {
        let _ = ok("CREATE TRANSFORM FOR t LANGUAGE sql (FROM SQL WITH FUNCTION f(internal), TO SQL WITH FUNCTION g(internal))");
        let _ = ok("CREATE OR REPLACE TRANSFORM FOR t LANGUAGE sql (TO SQL WITH FUNCTION g(internal))");
        let _ = ok("DROP TRANSFORM IF EXISTS FOR t LANGUAGE sql CASCADE");
        // A side may be given only once, and the list cannot be empty.
        let dup = err("CREATE TRANSFORM FOR t LANGUAGE sql (FROM SQL WITH FUNCTION f(internal), FROM SQL WITH FUNCTION f(internal))");
        assert_eq!(dup.sqlstate, SqlState::SYNTAX_ERROR);
        let empty = err("CREATE TRANSFORM FOR t LANGUAGE sql ()");
        assert_eq!(empty.sqlstate, SqlState::SYNTAX_ERROR);
    }

    #[test]
    fn alter_table_cluster_forms() {
        assert_eq!(
            ok("ALTER TABLE IF EXISTS ONLY s.t CLUSTER ON t_idx"),
            ExtraStatement::AlterTableCluster { if_exists: true, name: name(&["s", "t"]), index: Some(ident("t_idx")) }
        );
        assert_eq!(
            ok("ALTER TABLE t SET WITHOUT CLUSTER"),
            ExtraStatement::AlterTableCluster { if_exists: false, name: name(&["t"]), index: None }
        );
    }

    #[test]
    fn create_language_clauses_follow_gram_order() {
        let stmt = ok("CREATE OR REPLACE TRUSTED PROCEDURAL LANGUAGE 'mylang' HANDLER h.f INLINE i NO VALIDATOR");
        assert!(matches!(
            stmt,
            ExtraStatement::Ext(crate::ext_stmt::ExtStmt::CreateLanguage {
                or_replace: true,
                trusted: true,
                handler: _,
                inline: Some(_),
                validator: None,
                ..
            })
        ));
        let e = err("CREATE LANGUAGE x HANDLER h VALIDATOR v INLINE i");
        assert_eq!(e.sqlstate.code(), "42601");
    }

    #[test]
    fn drop_aggregate_parses() {
        assert!(matches!(
            ok("DROP AGGREGATE IF EXISTS nosuch(integer)"),
            ExtraStatement::Ext(crate::ext_stmt::ExtStmt::DropAggregate { .. })
        ));
    }

    fn ok(sql: &str) -> ExtraStatement {
        match run(sql) {
            Ok(s) => s,
            Err(e) => panic!("{sql}: unexpected error {}", e.message),
        }
    }

    fn err(sql: &str) -> PgError {
        match run(sql) {
            Ok(s) => panic!("{sql}: expected an error, got {s:?}"),
            Err(e) => e,
        }
    }

    fn name(parts: &[&str]) -> ObjectName {
        ObjectName::from(parts.iter().map(|p| Ident::new(*p)).collect::<Vec<_>>())
    }

    fn ident(s: &str) -> Ident {
        Ident::new(s)
    }

    fn granted(s: &str) -> GrantedRole {
        GrantedRole { name: Ident::new(s), columns: false }
    }

    fn is_extra(sql: &str) -> bool {
        is_extra_statement(&lex(sql)).expect("is_extra_statement")
    }

    #[test]
    fn attach_partition_takes_nothing_after_the_bound() {
        for bound in ["DEFAULT", "FOR VALUES IN (1, (2))", "FOR VALUES FROM (0) TO (10)", "FOR VALUES WITH (MODULUS 2, REMAINDER 0)"] {
            ok(&format!("ALTER TABLE p ATTACH PARTITION c {bound}"));
            for tail in ["partition by range (id)", "tablespace t", "with (fillfactor=10)", "using heap", "on commit drop", "(a int)"] {
                let sql = format!("ALTER TABLE p ATTACH PARTITION c {bound} {tail}");
                let e = err(&sql);
                let near = tail.split_whitespace().next().filter(|w| !w.starts_with('(')).unwrap_or("(");
                assert_eq!(e.message, format!("syntax error at or near \"{near}\""), "{sql}");
                assert_eq!(e.position, Some(34 + bound.len() as u32 + 1), "{sql}");
            }
        }
    }

    #[test]
    fn alter_index_view_type_routing() {
        assert!(is_extra("ALTER INDEX s.i SET (fillfactor = 75)"));
        assert!(is_extra("ALTER INDEX IF EXISTS i SET TABLESPACE pg_default"));
        assert!(is_extra("ALTER INDEX ALL IN TABLESPACE pg_default SET TABLESPACE pg_default NOWAIT"));
        assert!(is_extra("ALTER VIEW v RESET (check_option)"));
        assert!(is_extra("ALTER VIEW IF EXISTS s.v ALTER COLUMN c SET DEFAULT 1"));
        assert!(is_extra("ALTER TEXT SEARCH CONFIGURATION c ALTER MAPPING FOR asciiword WITH d"));
        assert!(is_extra("ALTER TYPE s.t SET SCHEMA c"));
        assert!(!is_extra("ALTER INDEX i RENAME TO j"));
        assert!(!is_extra("ALTER TYPE t RENAME TO u"));
        assert!(is_extra("ALTER INDEX IF EXISTS i RENAME TO j"));
        assert!(is_extra("ALTER VIEW IF EXISTS v SET SCHEMA s"));
        assert!(is_extra("ALTER INDEX p ATTACH PARTITION c"));
        assert!(is_extra("ALTER TABLE ONLY p ATTACH PARTITION c FOR VALUES FROM (0) TO (10)"));
        assert!(is_extra("ALTER TABLE p DETACH PARTITION c CONCURRENTLY"));
    }

    #[test]
    fn alter_index_rename_view_set_schema_and_partition_cmds_parse() {
        assert_eq!(
            ok("ALTER INDEX IF EXISTS s.i RENAME TO j"),
            ExtraStatement::AlterIndexRename { if_exists: true, name: name(&["s", "i"]), new_name: ident("j") }
        );
        assert_eq!(
            ok("ALTER VIEW v SET SCHEMA s"),
            ExtraStatement::AlterViewRename {
                if_exists: false,
                name: name(&["v"]),
                action: AlterMatViewAction::SetSchema(ident("s")),
            }
        );
        assert!(matches!(ok("ALTER TABLE p ATTACH PARTITION c FOR VALUES FROM (0) TO (10)"), ExtraStatement::AttachPartition { .. }));
        assert!(!matches!(ok("ALTER TABLE p DETACH PARTITION c CONCURRENTLY"), ExtraStatement::Unsupported { .. }));
        assert_eq!(
            ok("ALTER INDEX p ATTACH PARTITION c"),
            ExtraStatement::AttachIndexPartition { name: name(&["p"]), partition: name(&["c"]) }
        );
    }

    #[test]
    fn alter_index_view_type_parse() {
        assert_eq!(
            ok("ALTER INDEX IF EXISTS s.i SET (fillfactor = 'abc', deduplicate_items), RESET (x)"),
            ExtraStatement::AlterIndex {
                if_exists: true,
                name: name(&["s", "i"]),
                actions: vec![
                    RelOptionAction::SetOptions(vec!["fillfactor=abc".into(), "deduplicate_items".into()]),
                    RelOptionAction::ResetOptions(vec!["x".into()]),
                ],
            }
        );
        assert_eq!(
            ok("ALTER INDEX i SET TABLESPACE pg_default"),
            ExtraStatement::AlterIndex {
                if_exists: false,
                name: name(&["i"]),
                actions: vec![RelOptionAction::SetTablespace(ident("pg_default"))],
            }
        );
        assert_eq!(
            ok("ALTER INDEX ALL IN TABLESPACE a SET TABLESPACE b NOWAIT"),
            ExtraStatement::AlterAllInTablespace { kind: MovedKind::Index, from: ident("a"), owners: Vec::new(), to: ident("b"), nowait: true }
        );
        assert_eq!(
            ok("ALTER VIEW v SET (check_option = LOCAL)"),
            ExtraStatement::AlterView {
                if_exists: false,
                name: name(&["v"]),
                actions: vec![RelOptionAction::SetOptions(vec!["check_option=local".into()])],
            }
        );
        assert!(matches!(
            ok("ALTER VIEW IF EXISTS s.v ALTER c DROP DEFAULT"),
            ExtraStatement::AlterViewColumnDefault { if_exists: true, default: None, .. }
        ));
        assert!(matches!(
            ok("ALTER VIEW v ALTER COLUMN c SET DEFAULT 1"),
            ExtraStatement::AlterViewColumnDefault { if_exists: false, default: Some(_), .. }
        ));
        assert!(matches!(
            ok("ALTER VIEW v RENAME TO w"),
            ExtraStatement::AlterViewRename { if_exists: false, action: AlterMatViewAction::RenameTo(_), .. }
        ));
        assert!(matches!(
            ok("ALTER VIEW IF EXISTS v RENAME a TO b"),
            ExtraStatement::AlterViewRename { if_exists: true, action: AlterMatViewAction::RenameColumn { .. }, .. }
        ));
        assert!(matches!(
            ok("ALTER TYPE t RENAME ATTRIBUTE a TO b CASCADE"),
            ExtraStatement::AlterTypeRenameAttribute { cascade: true, .. }
        ));
        assert_eq!(
            ok("ALTER TYPE customers.email SET SCHEMA other"),
            ExtraStatement::AlterTypeSetSchema { name: name(&["customers", "email"]), schema: ident("other") }
        );
        assert_eq!(
            ok("ALTER TYPE email OWNER TO CURRENT_ROLE"),
            ExtraStatement::AlterTypeOwner { name: name(&["email"]), role: ident("CURRENT_ROLE") }
        );
        assert_eq!(
            ok("ALTER VIEW IF EXISTS v OWNER TO joe"),
            ExtraStatement::AlterViewOwner { if_exists: true, name: name(&["v"]), role: ident("joe") }
        );
    }

    #[test]
    fn role_membership_rejects_group_noise_word() {
        assert_eq!(err("GRANT a TO GROUP b").message, "syntax error at or near \"GROUP\"");
        assert_eq!(err("REVOKE a FROM GROUP b").message, "syntax error at or near \"GROUP\"");
        assert!(matches!(ok("REASSIGN OWNED BY CURRENT_ROLE TO m"), ExtraStatement::ReassignOwned { .. }));
    }

    #[test]
    fn role_membership_takes_names_and_not_role_keywords() {
        for (sql, near) in [
            ("GRANT current_user TO c", "current_user"),
            ("GRANT a, session_user TO c", "session_user"),
            ("GRANT user TO c", "user"),
            ("REVOKE a, current_role FROM c", "current_role"),
            ("REVOKE ADMIN OPTION FOR current_user FROM a", "current_user"),
            ("GRANT ALL TO c", "TO"),
            ("GRANT a TO user", "user"),
        ] {
            let e = err(sql);
            assert_eq!(e.message, format!("syntax error at or near \"{near}\""), "{sql}");
            assert_eq!(e.position, sql.rfind(near).map(|p| p as u32 + 1), "{sql}");
        }
        ok("GRANT \"current_user\", none, select TO current_user, session_user");
        for sql in ["GRANT a TO none", "REVOKE a FROM \"none\""] {
            let e = err(sql);
            assert_eq!((e.sqlstate, e.message.as_str()), (SqlState::RESERVED_NAME, "role name \"none\" is reserved"), "{sql}");
        }
        let ExtraStatement::GrantRole { roles, .. } = ok("GRANT a (x, y), b TO c") else { panic!("GRANT of roles") };
        assert_eq!(roles.iter().map(|r| r.columns).collect::<Vec<_>>(), [true, false]);
    }

    #[test]
    fn role_membership_grant_revoke_and_misc_alter_forms() {
        assert!(!is_extra("GRANT SELECT ON t TO r"));
        assert_eq!(
            ok("GRANT a, b TO m WITH ADMIN OPTION, INHERIT FALSE GRANTED BY g"),
            ExtraStatement::GrantRole {
                roles: vec![granted("a"), granted("b")],
                grantees: vec![ident("m")],
                options: vec![(ident("ADMIN"), true), (ident("INHERIT"), false)],
                grantor: Some(ident("g")),
            }
        );
        assert_eq!(
            ok("REVOKE ADMIN OPTION FOR a FROM m CASCADE"),
            ExtraStatement::RevokeRole {
                option_for: Some(ident("ADMIN")),
                roles: vec![granted("a")],
                grantees: vec![ident("m")],
                grantor: None,
                cascade: true,
            }
        );
        assert_eq!(
            ok("REVOKE a, b FROM m"),
            ExtraStatement::RevokeRole {
                option_for: None,
                roles: vec![granted("a"), granted("b")],
                grantees: vec![ident("m")],
                grantor: None,
                cascade: false,
            }
        );
        assert!(matches!(
            ok("ALTER TABLE IF EXISTS t RESET (fillfactor)"),
            ExtraStatement::AlterTableOptions { if_exists: true, .. }
        ));
        // Parsed by `parser_ext`, which runs it.
        let parsed = crate::parser::parse("ALTER INDEX i NO DEPENDS ON EXTENSION plpgsql").expect("parses");
        assert!(format!("{parsed:?}").contains("DependsOnExtension"), "{parsed:?}");
        assert!(is_extra("ALTER PROCEDURAL LANGUAGE plpgsql RENAME TO x"));
    }

    /// `IF EXISTS` belongs to the other forms of these ALTERs, so PostgreSQL fails at DEPENDS.
    #[test]
    fn depends_on_extension_takes_no_if_exists() {
        for (sql, at) in [
            ("ALTER INDEX IF EXISTS i DEPENDS ON EXTENSION plpgsql", "DEPENDS"),
            ("ALTER INDEX IF EXISTS s.i NO DEPENDS ON EXTENSION plpgsql", "DEPENDS"),
            ("ALTER MATERIALIZED VIEW IF EXISTS m DEPENDS ON EXTENSION plpgsql", "DEPENDS"),
            ("ALTER FUNCTION IF EXISTS f() DEPENDS ON EXTENSION plpgsql", "EXISTS"),
        ] {
            let error = crate::parser::parse(sql).expect_err(sql);
            let position = sql.find(at).map(|i| i as u32 + 1);
            assert_eq!((error.message, error.position), (format!("syntax error at or near \"{at}\""), position), "{sql}");
        }
    }

    #[test]
    fn alter_table_set_schema_and_create_extension_without_with() {
        assert_eq!(
            ok("ALTER TABLE IF EXISTS ONLY a.t SET SCHEMA s"),
            ExtraStatement::AlterTableSetSchema { if_exists: true, name: name(&["a", "t"]), schema: ident("s") }
        );
        assert!(matches!(
            ok("CREATE EXTENSION hstore SCHEMA addons"),
            ExtraStatement::Ext(crate::ext_stmt::ExtStmt::CreateExtension { .. })
        ));
        assert!(is_extra("create extension if not exists x version '1.0' cascade"));
        assert!(is_extra("create extension x with schema s"));
    }

    #[test]
    fn text_search_mapping_forms_use_their_own_sub_grammar() {
        use crate::ext_stmt::{ExtStmt, TsMappingAst};
        assert_eq!(
            ok("ALTER TEXT SEARCH CONFIGURATION public.onlystop ALTER MAPPING FOR asciiword WITH my_stop"),
            ExtraStatement::Ext(ExtStmt::MapTsConfig {
                name: name(&["public", "onlystop"]),
                tokens: vec![ident("asciiword")],
                action: TsMappingAst::Set { overwrite: true, dictionaries: vec![name(&["my_stop"])] },
            })
        );
        assert_eq!(err("ALTER TEXT SEARCH CONFIGURATION c ALTER MAPPING FOR asciiword").sqlstate, SqlState::SYNTAX_ERROR);
        let parsed = ok("ALTER TEXT SEARCH DICTIONARY d (STOPWORDS = english)");
        let ExtraStatement::Ext(ExtStmt::AlterTsDictionaryOptions { name: n, defs }) = parsed else {
            return assert!(false, "expected AlterTsDictionaryOptions");
        };
        assert_eq!(n, name(&["d"]));
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].name, "stopwords");
    }

    #[test]
    fn create_table_as_execute_parses_both_halves() {
        assert!(matches!(
            ok("CREATE TEMP TABLE r ON COMMIT DROP AS EXECUTE p('2002-01-01')"),
            ExtraStatement::CreateTableAsExecute { .. }
        ));
        assert!(matches!(
            ok("CREATE TABLE r (a) AS EXECUTE q WITH NO DATA;"),
            ExtraStatement::CreateTableAsExecute { .. }
        ));
        assert!(is_extra("CREATE TABLE IF NOT EXISTS r (a) AS EXECUTE q WITH NO DATA"));
        assert!(!is_extra("CREATE TABLE r AS SELECT 1"));
    }

    #[test]
    fn statistics_mapping_and_attribute_dispatch() {
        assert!(is_extra("ALTER INDEX coord_idx ALTER COLUMN 3 SET STATISTICS 1000"));
        assert!(is_extra("ALTER TEXT SEARCH CONFIGURATION my_config DROP MAPPING IF EXISTS FOR word"));
        assert!(is_extra("ALTER TYPE compfoo ALTER ATTRIBUTE f1 TYPE text, ADD ATTRIBUTE f4 int, DROP ATTRIBUTE f2"));
        assert_eq!(err("ALTER TEXT SEARCH CONFIGURATION c SET (x = 1)").sqlstate, SqlState::SYNTAX_ERROR);
        assert!(!is_extra("ALTER TYPE t ADD VALUE 'x'"));
        assert!(matches!(
            ok("ALTER INDEX coord_idx ALTER COLUMN 3 SET STATISTICS DEFAULT"),
            ExtraStatement::AlterIndexColumnStatistics { column: IndexColumnSpec::Number(3), target: -1, .. }
        ));
        assert_eq!(err("ALTER INDEX i ALTER COLUMN 0 SET STATISTICS 1").sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert!(matches!(
            ok("ALTER TYPE compfoo ALTER ATTRIBUTE f4 SET DATA TYPE bigint"),
            ExtraStatement::Ext(crate::ext_stmt::ExtStmt::AlterTypeAttributes { .. })
        ));
        assert!(matches!(
            ok("ALTER TEXT SEARCH CONFIGURATION my_config ALTER MAPPING FOR asciiword, word REPLACE swedish WITH english"),
            ExtraStatement::Ext(crate::ext_stmt::ExtStmt::MapTsConfig { .. })
        ));
        assert!(matches!(
            ok("ALTER TEXT SEARCH CONFIGURATION my_config ALTER MAPPING REPLACE swedish WITH english"),
            ExtraStatement::Ext(crate::ext_stmt::ExtStmt::MapTsConfig { .. })
        ));
        assert!(matches!(
            ok("ALTER TEXT SEARCH CONFIGURATION my_config ADD MAPPING FOR asciiword WITH simple"),
            ExtraStatement::Ext(crate::ext_stmt::ExtStmt::MapTsConfig { .. })
        ));
        assert_eq!(err("ALTER INDEX i ALTER COLUMN 1 SET STATISTICS").sqlstate, SqlState::SYNTAX_ERROR);
    }

    #[test]
    fn detection_table() {
        assert!(is_extra("refresh materialized view v"));
        assert!(is_extra("  -- note\n REINDEX TABLE t"));
        assert!(is_extra("CREATE OR REPLACE RULE r AS ON INSERT TO t DO INSTEAD NOTHING"));
        assert!(is_extra("create trusted procedural language x"));
        assert!(is_extra("DROP FOREIGN DATA WRAPPER w"));
        assert!(is_extra("ALTER DEFAULT PRIVILEGES GRANT ALL ON TABLES TO r"));
        assert!(is_extra("COMMIT PREPARED 'x'"));
        assert!(!is_extra("refresh view v"));
        assert!(!is_extra("select 1"));
        assert!(!is_extra("create table t (a int)"));
        assert!(!is_extra("alter table t add column a int"));
        assert!(!is_extra("drop table t"));
        assert!(!is_extra("commit"));
        assert!(is_extra("create extension hstore"));
        assert!(!is_extra("set search_path to a"));
    }

    #[test]
    fn refresh_matview_forms() {
        assert_eq!(
            ok("REFRESH MATERIALIZED VIEW CONCURRENTLY s.v WITH NO DATA"),
            ExtraStatement::RefreshMaterializedView { name: name(&["s", "v"]), concurrently: true, with_data: false }
        );
        assert_eq!(
            ok("refresh materialized view v"),
            ExtraStatement::RefreshMaterializedView { name: name(&["v"]), concurrently: false, with_data: true }
        );
        assert_eq!(
            ok("REFRESH MATERIALIZED VIEW v WITH DATA"),
            ExtraStatement::RefreshMaterializedView { name: name(&["v"]), concurrently: false, with_data: true }
        );
        // "REFRESH MATERIALIZED VIEW v WITH NO" is 35 characters; end of input is position 36.
        let e = err("REFRESH MATERIALIZED VIEW v WITH NO");
        assert_eq!(e.message, "syntax error at end of input");
        assert_eq!(e.position, Some(36));
    }

    #[test]
    fn reindex_option_list() {
        let ExtraStatement::Reindex { kind, options, name: target, concurrently } =
            ok("REINDEX (VERBOSE, tablespace pg_default) TABLE t")
        else {
            panic!("expected REINDEX");
        };
        assert_eq!(kind, ReindexKind::Table);
        assert_eq!(target, Some(name(&["t"])));
        assert!(!concurrently);
        let names: Vec<&str> = options.iter().map(|o| o.name.as_str()).collect();
        assert_eq!(names, ["VERBOSE", "TABLESPACE"]);
        assert_eq!(options[1].value.as_deref(), Some("pg_default"));
    }

    #[test]
    fn reindex_forms() {
        assert_eq!(
            ok("REINDEX DATABASE CONCURRENTLY"),
            ExtraStatement::Reindex { kind: ReindexKind::Database, options: Vec::new(), name: None, concurrently: true }
        );
        assert_eq!(
            ok("REINDEX TABLE s.t"),
            ExtraStatement::Reindex { kind: ReindexKind::Table, options: Vec::new(), name: Some(name(&["s", "t"])), concurrently: false }
        );
        assert_eq!(
            ok("REINDEX SCHEMA x"),
            ExtraStatement::Reindex { kind: ReindexKind::Schema, options: Vec::new(), name: Some(name(&["x"])), concurrently: false }
        );
        assert_eq!(
            ok("REINDEX SYSTEM"),
            ExtraStatement::Reindex { kind: ReindexKind::System, options: Vec::new(), name: None, concurrently: false }
        );
        let e = err("REINDEX SCHEMA");
        assert_eq!(e.message, "syntax error at end of input");
        assert_eq!(e.position, Some(15));
        let e = err("REINDEX TABLE t extra");
        assert_eq!(e.message, "syntax error at or near \"extra\"");
        assert_eq!(e.position, Some(17));
    }

    #[test]
    fn cluster_forms() {
        assert_eq!(ok("CLUSTER"), ExtraStatement::Cluster { table: None, index: None, verbose: false });
        assert_eq!(ok("CLUSTER (VERBOSE OFF, VERBOSE)"), ExtraStatement::Cluster { table: None, index: None, verbose: true });
        assert_eq!(
            ok("CLUSTER VERBOSE i ON t"),
            ExtraStatement::Cluster { table: Some(name(&["t"])), index: Some(ident("i")), verbose: true }
        );
        assert_eq!(
            ok("CLUSTER t USING i"),
            ExtraStatement::Cluster { table: Some(name(&["t"])), index: Some(ident("i")), verbose: false }
        );
        assert_eq!(ok("CLUSTER t"), ExtraStatement::Cluster { table: Some(name(&["t"])), index: None, verbose: false });
        assert_eq!(ok("CLUSTER VERBOSE"), ExtraStatement::Cluster { table: None, index: None, verbose: true });
        assert_eq!(
            ok("CLUSTER (VERBOSE OFF) t"),
            ExtraStatement::Cluster { table: Some(name(&["t"])), index: None, verbose: false }
        );
        let e = err("CLUSTER (Bogus) t");
        assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR);
        assert_eq!(e.message, "unrecognized CLUSTER option \"bogus\"");
        assert_eq!(e.position, Some(10));
    }

    #[test]
    fn checkpoint_and_trailing_tokens() {
        assert_eq!(ok("CHECKPOINT"), ExtraStatement::Checkpoint);
        let e = err("CHECKPOINT x");
        assert_eq!(e.message, "syntax error at or near \"x\"");
        assert_eq!(e.position, Some(12));
        assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR);
    }

    #[test]
    fn set_constraints_forms() {
        assert_eq!(
            ok("SET CONSTRAINTS ALL DEFERRED"),
            ExtraStatement::SetConstraints { names: None, deferred: true }
        );
        assert_eq!(
            ok("SET CONSTRAINTS a.b, c IMMEDIATE"),
            ExtraStatement::SetConstraints { names: Some(vec![name(&["a", "b"]), name(&["c"])]), deferred: false }
        );
        let e = err("SET CONSTRAINTS a");
        assert_eq!(e.message, "syntax error at end of input");
        assert_eq!(e.position, Some(18));
    }

    #[test]
    fn maintenance_option_lists_and_routine_comment_args() {
        let maintenance = |sql: &str| match ok(sql) {
            ExtraStatement::Maintenance { vacuum, options, targets } => (vacuum, options, targets),
            other => panic!("{sql} parses as {other:?}"),
        };
        let (vacuum, options, targets) = maintenance("VACUUM (ANALYZE, verbose off) vst (v, w), ONLY s.p, q *");
        assert!(vacuum);
        let shown: Vec<(&str, Option<&str>)> = options.iter().map(|o| (o.name.as_str(), o.value.as_deref())).collect();
        assert_eq!(shown, vec![("ANALYZE", None), ("VERBOSE", Some("off"))]);
        let target = |table, only, columns| MaintenanceTarget { table, only, columns };
        assert_eq!(
            targets,
            vec![
                target(name(&["vst"]), false, vec![ident("v"), ident("w")]),
                target(name(&["s", "p"]), true, vec![]),
                target(name(&["q"]), false, vec![]),
            ]
        );
        let (vacuum, options, targets) = maintenance("analyse verbose");
        assert_eq!((vacuum, options.len(), targets.len()), (false, 1, 0));
        // The legacy keywords have a fixed order.
        assert_eq!(maintenance("VACUUM FULL FREEZE ANALYZE t").1.len(), 3);
        assert_eq!(err("VACUUM ANALYZE FULL t").position, Some(16));
        assert_eq!(err("VACUUM SORT ONLY t").position, Some(13));

        let ExtraStatement::CommentRoutine { kind, args, comment, .. } =
            ok("COMMENT ON ROUTINE cmt(x int, OUT text) IS NULL")
        else {
            panic!("COMMENT ON ROUTINE parses");
        };
        assert_eq!(kind, RoutineKind::Routine);
        assert_eq!(args.map(|a| a.len()), Some(2));
        assert_eq!(comment, None);
        assert!(matches!(ok("COMMENT ON FUNCTION f IS 'x'"), ExtraStatement::CommentRoutine { args: None, .. }));
        assert!(matches!(
            ok("COMMENT ON FUNCTION f() IS 'x'"),
            ExtraStatement::CommentRoutine { args: Some(ref a), .. } if a.is_empty()
        ));
    }

    #[test]
    fn comment_on_constraint_forms() {
        let ExtraStatement::CommentConstraint { domain, comment, .. } = ok("COMMENT ON CONSTRAINT c ON t IS 'x'")
        else {
            panic!("COMMENT ON CONSTRAINT parses");
        };
        assert!(!domain);
        assert_eq!(comment.as_deref(), Some("x"));
        assert!(matches!(
            ok("COMMENT ON CONSTRAINT c ON DOMAIN d IS NULL"),
            ExtraStatement::CommentConstraint { domain: true, comment: None, .. }
        ));
        let e = err("COMMENT ON CONSTRAINT c t IS 'x'");
        assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR);
    }

    #[test]
    fn do_forms() {
        assert_eq!(
            ok("DO $$ begin end $$ LANGUAGE plpgsql"),
            ExtraStatement::Do { language: Some(ident("plpgsql")), code: " begin end ".into() }
        );
        assert_eq!(
            ok("DO LANGUAGE plpgsql 'x'"),
            ExtraStatement::Do { language: Some(ident("plpgsql")), code: "x".into() }
        );
        assert_eq!(ok("DO 'x'"), ExtraStatement::Do { language: None, code: "x".into() });
        let e = err("DO LANGUAGE plpgsql");
        assert_eq!(e.message, "no inline code specified");
        assert_eq!(e.position, None);
        let e = err("DO 'a' 'b'");
        assert_eq!(e.message, "conflicting or redundant options");
        assert_eq!(e.position, Some(8));
        let e = err("DO");
        assert_eq!(e.message, "syntax error at end of input");
        assert_eq!(e.position, Some(3));
    }

    #[test]
    fn drop_database_options() {
        let force = |sql: &str| match ok(sql) {
            ExtraStatement::DropDatabase { force, .. } => force,
            other => panic!("unexpected {other:?}"),
        };
        assert!(!force("DROP DATABASE d"));
        assert!(force("DROP DATABASE IF EXISTS d WITH (FORCE)"));
        assert!(force("DROP DATABASE d (force, force)"));
    }

    #[test]
    fn drop_and_reassign_owned() {
        assert_eq!(
            ok("DROP OWNED BY a, CURRENT_USER CASCADE"),
            ExtraStatement::DropOwned { roles: vec![ident("a"), ident("CURRENT_USER")], cascade: true }
        );
        assert_eq!(
            ok("DROP OWNED BY a"),
            ExtraStatement::DropOwned { roles: vec![ident("a")], cascade: false }
        );
        assert_eq!(
            ok("REASSIGN OWNED BY a TO b"),
            ExtraStatement::ReassignOwned { old_roles: vec![ident("a")], new_role: ident("b") }
        );
    }

    #[test]
    fn alter_sequence_options_in_order() {
        assert_eq!(
            ok("ALTER SEQUENCE IF EXISTS s RESTART WITH 5 OWNED BY t.c"),
            ExtraStatement::AlterSequence {
                if_exists: true,
                name: name(&["s"]),
                action: AlterSequenceAction::Options(vec![
                    SequenceOptionAst::Restart(Some("5".into())),
                    SequenceOptionAst::OwnedBy(Some(name(&["t", "c"]))),
                ]),
            }
        );
        assert_eq!(
            ok("ALTER SEQUENCE s INCREMENT BY -5 MINVALUE - 100 NO MAXVALUE NO CYCLE CACHE 3"),
            ExtraStatement::AlterSequence {
                if_exists: false,
                name: name(&["s"]),
                action: AlterSequenceAction::Options(vec![
                    SequenceOptionAst::IncrementBy("-5".into()),
                    SequenceOptionAst::MinValue(Some("-100".into())),
                    SequenceOptionAst::MaxValue(None),
                    SequenceOptionAst::Cycle(false),
                    SequenceOptionAst::Cache("3".into()),
                ]),
            }
        );
        assert_eq!(
            ok("ALTER SEQUENCE s START 7 RESTART"),
            ExtraStatement::AlterSequence {
                if_exists: false,
                name: name(&["s"]),
                action: AlterSequenceAction::Options(vec![
                    SequenceOptionAst::StartWith("7".into()),
                    SequenceOptionAst::Restart(None),
                ]),
            }
        );
        assert_eq!(
            ok("ALTER SEQUENCE s OWNED BY NONE"),
            ExtraStatement::AlterSequence {
                if_exists: false,
                name: name(&["s"]),
                action: AlterSequenceAction::Options(vec![SequenceOptionAst::OwnedBy(None)]),
            }
        );
        assert_eq!(
            ok("ALTER SEQUENCE s SET UNLOGGED"),
            ExtraStatement::AlterSequence {
                if_exists: false,
                name: name(&["s"]),
                action: AlterSequenceAction::SetLogged(false),
            }
        );
        assert_eq!(
            ok("ALTER SEQUENCE s RENAME TO t"),
            ExtraStatement::AlterSequence {
                if_exists: false,
                name: name(&["s"]),
                action: AlterSequenceAction::RenameTo(ident("t")),
            }
        );
        // "ALTER SEQUENCE s" is 16 characters; end of input is position 17.
        let e = err("ALTER SEQUENCE s");
        assert_eq!(e.message, "syntax error at end of input");
        assert_eq!(e.position, Some(17));
    }

    #[test]
    fn transaction_modes_with_deferrable() {
        match ok("BEGIN ISOLATION LEVEL SERIALIZABLE, READ ONLY NOT DEFERRABLE") {
            ExtraStatement::TransactionModes { kind, isolation, read_only, deferrable } => {
                assert_eq!(kind, TxnCommandKind::Begin);
                assert_eq!(isolation, Some(crate::ir::IsolationLevel::Serializable));
                assert_eq!(read_only, Some(true));
                assert_eq!(deferrable, Some(false));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn alter_domain_forms() {
        // PG: a domain CHECK cannot be marked ENFORCED, and the error is at the attribute.
        let e = err("ALTER DOMAIN d ADD CONSTRAINT c CHECK (VALUE > 0) ENFORCED");
        assert_eq!(e.message, "CHECK constraints cannot be marked ENFORCED");
        assert_eq!(e.sqlstate.code(), "0A000");
        let e = err("ALTER DOMAIN d ADD CONSTRAINT c CHECK (VALUE > 0) NOT ENFORCED");
        assert_eq!(e.message, "CHECK constraints cannot be marked NOT ENFORCED");
        match ok("ALTER DOMAIN d ADD CONSTRAINT c CHECK (VALUE > 0) NOT VALID") {
            ExtraStatement::AlterDomain {
                name: n,
                action: AlterDomainAction::AddCheck { name: Some(c), expr: Expr::BinaryOp { .. }, not_valid: true },
            } => {
                assert_eq!(n, name(&["d"]));
                assert_eq!(c, ident("c"));
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(
            ok("ALTER DOMAIN d DROP CONSTRAINT IF EXISTS c CASCADE"),
            ExtraStatement::AlterDomain {
                name: name(&["d"]),
                action: AlterDomainAction::DropConstraint { name: ident("c"), if_exists: true, cascade: true },
            }
        );
        assert_eq!(
            ok("ALTER DOMAIN d SET NOT NULL"),
            ExtraStatement::AlterDomain { name: name(&["d"]), action: AlterDomainAction::SetNotNull }
        );
        assert_eq!(
            ok("ALTER DOMAIN d RENAME CONSTRAINT a TO b"),
            ExtraStatement::AlterDomain {
                name: name(&["d"]),
                action: AlterDomainAction::RenameConstraint { old: ident("a"), new: ident("b") },
            }
        );
    }

    #[test]
    fn alter_database_forms() {
        assert_eq!(
            ok("ALTER DATABASE d WITH CONNECTION LIMIT -1 IS_TEMPLATE true"),
            ExtraStatement::AlterDatabase {
                name: ident("d"),
                action: AlterDatabaseAction::Options(vec![
                    DatabaseOption { name: "connection_limit".into(), value: DatabaseOptionValue::Integer(-1), pos: Some(23) },
                    DatabaseOption { name: "is_template".into(), value: DatabaseOptionValue::Text("true".into()), pos: Some(43) },
                ]),
            }
        );
        assert_eq!(
            ok("ALTER DATABASE d ALLOW_CONNECTIONS off"),
            ExtraStatement::AlterDatabase {
                name: ident("d"),
                action: AlterDatabaseAction::Options(vec![DatabaseOption {
                    name: "allow_connections".into(),
                    value: DatabaseOptionValue::Text("off".into()),
                    pos: Some(18),
                }]),
            }
        );
        assert_eq!(
            ok("ALTER DATABASE d SET search_path TO a, B"),
            ExtraStatement::AlterDatabase {
                name: ident("d"),
                action: AlterDatabaseAction::Setting(RoutineSetting::Set {
                    name: "search_path".into(),
                    values: vec!["a".into(), "b".into()],
                }),
            }
        );
        assert_eq!(
            ok("ALTER DATABASE d RESET work_mem"),
            ExtraStatement::AlterDatabase {
                name: ident("d"),
                action: AlterDatabaseAction::Setting(RoutineSetting::Reset { name: "work_mem".into() }),
            }
        );
        assert_eq!(
            ok("ALTER DATABASE d SET timezone FROM CURRENT"),
            ExtraStatement::AlterDatabase {
                name: ident("d"),
                action: AlterDatabaseAction::Setting(RoutineSetting::FromCurrent { name: "timezone".into() }),
            }
        );
        assert_eq!(
            ok("ALTER DATABASE d RENAME TO e"),
            ExtraStatement::AlterDatabase { name: ident("d"), action: AlterDatabaseAction::RenameTo(ident("e")) }
        );
        // PG's option list may be empty.
        assert_eq!(ok("ALTER DATABASE d WITH"), ok("ALTER DATABASE d"));
        let role = |database: Option<&str>, change: RoutineSetting| ExtraStatement::AlterRoleSetting {
            name: ident("r"),
            database: database.map(ident),
            change,
        };
        let one = |name: &str, value: &str| RoutineSetting::Set { name: name.into(), values: vec![value.into()] };
        assert_eq!(ok("ALTER ROLE r SET ROLE Other"), role(None, one("role", "other")));
        assert_eq!(ok("ALTER USER r IN DATABASE d SET role = 'x'"), role(Some("d"), one("role", "x")));
        assert_eq!(ok("ALTER ROLE r SET SCHEMA 'q'"), role(None, one("search_path", "q")));
        assert_eq!(
            ok("ALTER ROLE r SET SESSION AUTHORIZATION DEFAULT"),
            role(None, RoutineSetting::Reset { name: "session_authorization".into() })
        );
        assert_eq!(ok("ALTER ROLE r IN DATABASE d RESET ALL"), role(Some("d"), RoutineSetting::ResetAll));
    }

    #[test]
    fn alter_materialized_view_forms() {
        assert_eq!(
            ok("ALTER MATERIALIZED VIEW IF EXISTS v RENAME COLUMN a TO b"),
            ExtraStatement::AlterMaterializedView {
                if_exists: true,
                name: name(&["v"]),
                action: AlterMatViewAction::RenameColumn { old: ident("a"), new: ident("b") },
            }
        );
        assert_eq!(
            ok("ALTER MATERIALIZED VIEW v OWNER TO CURRENT_USER"),
            ExtraStatement::AlterMaterializedView {
                if_exists: false,
                name: name(&["v"]),
                action: AlterMatViewAction::OwnerTo(ident("CURRENT_USER")),
            }
        );
        assert_eq!(
            ok("ALTER MATERIALIZED VIEW v SET (fillfactor = 70)"),
            ExtraStatement::AlterMaterializedViewCmds {
                if_exists: false,
                name: name(&["v"]),
                cmds: vec![MatViewCmd::Options(RelOptionAction::SetOptions(vec!["fillfactor=70".into()]))],
            }
        );
        assert_eq!(
            ok("ALTER MATERIALIZED VIEW v SET ACCESS METHOD DEFAULT"),
            ExtraStatement::AlterMaterializedViewCmds {
                if_exists: false,
                name: name(&["v"]),
                cmds: vec![MatViewCmd::AccessMethod(None)],
            }
        );
        assert_eq!(
            ok("ALTER MATERIALIZED VIEW v CLUSTER ON i, ALTER COLUMN a SET STATISTICS -1, ALTER a SET COMPRESSION DEFAULT"),
            ExtraStatement::AlterMaterializedViewCmds {
                if_exists: false,
                name: name(&["v"]),
                cmds: vec![
                    MatViewCmd::ClusterOn(Some(ident("i"))),
                    MatViewCmd::Column { column: ident("a"), action: ColumnAttrAction::Statistics(-1) },
                    MatViewCmd::Column {
                        column: ident("a"),
                        action: ColumnAttrAction::Compression(ident("default")),
                    },
                ],
            }
        );
    }

    #[test]
    fn alter_default_privileges_parses_every_clause() {
        for sql in [
            "ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO GROUP readers",
            "ALTER DEFAULT PRIVILEGES REVOKE SELECT ON TABLES FROM GROUP readers",
        ] {
            assert!(matches!(ok(sql), ExtraStatement::AlterDefaultPrivileges(ref s)
                if s.grantees == vec![ident("readers")]));
        }
        for sql in [
            "ALTER DEFAULT PRIVILEGES FOR ROLE a FOR USER b GRANT SELECT ON TABLES TO r",
            "ALTER DEFAULT PRIVILEGES IN SCHEMA a IN SCHEMA b GRANT SELECT ON TABLES TO r",
        ] {
            assert_eq!(err(sql).message, "conflicting or redundant options");
        }

        assert!(matches!(
            ok("ALTER DEFAULT PRIVILEGES FOR ROLE a, b IN SCHEMA s GRANT ALL ON TABLES TO r WITH GRANT OPTION"),
            ExtraStatement::AlterDefaultPrivileges(ref s)
                if s.is_grant && s.with_grant_option && !s.grant_option_for && s.privileges.is_none()
                    && s.for_roles.len() == 2 && s.schemas.len() == 1
                    && s.object == DefaultAclObject::Tables && s.grantees.len() == 1 && !s.cascade
        ));
        assert!(matches!(
            ok("ALTER DEFAULT PRIVILEGES REVOKE GRANT OPTION FOR SELECT (a), usage ON ROUTINES FROM PUBLIC CASCADE"),
            ExtraStatement::AlterDefaultPrivileges(ref s)
                if !s.is_grant && s.grant_option_for && s.has_column_list && s.cascade
                    && s.object == DefaultAclObject::Functions && s.privileges.as_ref().is_some_and(|p| p.len() == 2)
                    && s.for_roles.is_empty() && s.schemas.is_empty()
        ));
        assert!(matches!(
            ok("ALTER DEFAULT PRIVILEGES GRANT SELECT ON LARGE OBJECTS TO PUBLIC"),
            ExtraStatement::AlterDefaultPrivileges(ref s) if s.object == DefaultAclObject::LargeObjects
        ));
        assert!(run("ALTER DEFAULT PRIVILEGES").is_err());
        assert!(run("ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLE TO PUBLIC").is_err());
        assert!(run("ALTER DEFAULT PRIVILEGES REVOKE SELECT ON TABLES FROM PUBLIC CASCADE RESTRICT").is_err());
        assert!(run("ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO PUBLIC CASCADE").is_err());
    }

    #[test]
    fn security_label_grammar() {
        let provider = |sql: &str| match ok(sql) {
            ExtraStatement::Ext(crate::ext_stmt::ExtStmt::SecurityLabel { provider, .. }) => provider.map(|p| p.value),
            other => panic!("{sql}: {other:?}"),
        };
        assert_eq!(provider("SECURITY LABEL ON TABLE t IS 'x'"), None);
        assert_eq!(provider("security label for 'p' on column s.t.c is null").as_deref(), Some("p"));
        for object in [
            "MATERIALIZED VIEW v", "FOREIGN DATA WRAPPER w", "EVENT TRIGGER e", "ACCESS METHOD m", "PROCEDURAL LANGUAGE l",
            "TEXT SEARCH PARSER p", "STATISTICS s", "LARGE OBJECT 12", "AGGREGATE a(*)", "FUNCTION f(int, text)",
            "ROLE r", "DATABASE d", "DOMAIN d", "TYPE t", "SCHEMA s", "COLLATION c", "CONVERSION c",
        ] {
            assert_eq!(provider(&format!("SECURITY LABEL ON {object} IS 'x'")), None);
        }
        for (sql, token) in [
            ("SECURITY LABEL ON OPERATOR +(int, int) IS 'x'", "OPERATOR"),
            ("SECURITY LABEL ON CAST (int AS text) IS 'x'", "CAST"),
            ("SECURITY LABEL ON TEXT SEARCH t IS 'x'", "t"),
            ("SECURITY LABEL ON TABLE t IS 5", "5"),
        ] {
            assert_eq!(err(sql).message, format!("syntax error at or near \"{token}\""), "{sql}");
        }
    }

    #[test]
    fn unrouted_chunk_is_syntax_error_at_first_token() {
        let sql = "reindex_nothing x";
        let e = err(sql);
        assert_eq!(e.message, "syntax error at or near \"reindex_nothing\"");
        assert_eq!(e.position, Some(1));
    }

    #[test]
    fn sequence_and_role_routing() {
        assert!(is_extra("create sequence s"));
        assert!(is_extra("create temp sequence s"));
        assert!(is_extra("create unlogged sequence s"));
        assert!(is_extra("create role r"));
        assert!(is_extra("create user u"));
        assert!(is_extra("create group g"));
        assert!(is_extra("alter role r login"));
        assert!(is_extra("alter user r with password 'x'"));
        assert!(is_extra("alter role r"));
        // Stored settings are read here too, so every value form PostgreSQL has is accepted.
        assert!(is_extra("alter role r set work_mem = '1MB'"));
        assert!(is_extra("alter role r reset all"));
        assert!(is_extra("alter role all in database d set a = 1"));
        assert!(is_extra("alter role r in database d set a = 1"));
        // Forms sqlparser still owns.
        assert!(!is_extra("alter role r rename to s"));
        assert!(!is_extra("create table t (a int)"));
        assert!(!is_extra("create unlogged table t (a int)"));
        // USER MAPPING is a foreign-data command, not a role.
        assert!(matches!(ok("create user mapping for u server s"), ExtraStatement::Ext(crate::ext_stmt::ExtStmt::Foreign(_))));
    }

    #[test]
    fn create_sequence_options_any_order() {
        let ExtraStatement::CreateSequence { temporary, unlogged, if_not_exists, name: n, options } =
            ok("create sequence if not exists s.q cycle increment by -2 as int start 5 no minvalue owned by none restart")
        else {
            panic!("not a CREATE SEQUENCE");
        };
        assert!(!temporary && !unlogged && if_not_exists);
        assert_eq!(n, name(&["s", "q"]));
        assert_eq!(options.len(), 7);
        assert_eq!(options[0], SequenceOptionAst::Cycle(true));
        assert_eq!(options[1], SequenceOptionAst::IncrementBy("-2".into()));
        assert_eq!(options[3], SequenceOptionAst::StartWith("5".into()));
        assert_eq!(options[5], SequenceOptionAst::OwnedBy(None));
        assert_eq!(options[6], SequenceOptionAst::Restart(None));
        let e = err("create sequence s increment");
        assert_eq!(e.message, "syntax error at end of input");
        let e = err("create sequence s foo");
        assert_eq!(e.message, "syntax error at or near \"foo\"");
    }

    #[test]
    fn role_options_parse_signed_and_unordered() {
        let ExtraStatement::CreateRole { kind, name: n, options } =
            ok("create user u with in role a, b connection limit -2 noinherit admin c password null sysid 3")
        else {
            panic!("not a CREATE ROLE");
        };
        assert_eq!(kind, RoleStmtKind::User);
        assert_eq!(n, ident("u"));
        let opts: Vec<RoleOptionAst> = options.into_iter().map(|i| i.option).collect();
        assert_eq!(
            opts,
            vec![
                RoleOptionAst::AddRoleTo(vec![ident("a"), ident("b")]),
                RoleOptionAst::ConnectionLimit(-2),
                RoleOptionAst::Inherit(false),
                RoleOptionAst::AdminMembers(vec![ident("c")]),
                RoleOptionAst::Password(None),
                RoleOptionAst::Sysid,
            ]
        );
        let ExtraStatement::AlterRole { name: n, options, drop_members: false } = ok("alter role r connection limit +7 nologin") else {
            panic!("not an ALTER ROLE");
        };
        assert_eq!(n, ident("r"));
        assert_eq!(options[0].option, RoleOptionAst::ConnectionLimit(7));
        assert_eq!(options[0].pos, Some(14));
        assert_eq!(options[1].option, RoleOptionAst::Login(false));
        // CREATE-only options are syntax errors in ALTER ROLE.
        assert_eq!(err("alter role r sysid 3").message, "syntax error at or near \"sysid\"");
        let e = err("alter role r connection limit 2147483648");
        assert_eq!(e.message, "syntax error at or near \"2147483648\"");
        let e = err("create role r bogus");
        assert_eq!(e.message, "unrecognized role option \"bogus\"");
        assert_eq!(e.position, Some(15));
    }
}
