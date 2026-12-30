//! Statement-head routing and ALTER SYSTEM / TABLE / INDEX / VIEW / TYPE / PARTITION parsers.
use super::obj::{rel_option_action, reloption_def};
use super::{
    at, dotted_name, is_eof, is_word, parse_if_exists, role_spec, starts_with, unsupported, Cx,
    Known, Route,
};
use crate::diag;
use crate::extra_stmt::{AlterMatViewAction, ExtraStatement};
use crate::nesting;
use pgarbor_catalog::ddl::spec::IndexColumnSpec;
use pgarbor_common::{PgError, Result, SqlState};
use sqlparser::tokenizer::{Token, TokenWithSpan};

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
/// (All other extensibility DDL is routed earlier by `parser_ext::is_ext_statement`.)
const UNSUPPORTED_HEADS: &[(&[&str], &str)] = &[
    (&["ALTER", "ACCESS", "METHOD"], "ALTER ACCESS METHOD"),
];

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
    if at(head, 0, "ALTER") && (at(head, 1, "ROLE") || at(head, 1, "USER")) && !user_mapping(head)
        && head.len() >= 3 && !at(head, 3, "RENAME") {
            return Some(Known::AlterRole);
        }
    if at(head, 0, "ALTER") && at(head, 1, "GROUP") {
        return Some(Known::AlterRole);
    }
    // `PREPARE transaction AS ...` and `PREPARE transaction (types) AS ...` name a prepared statement.
    if at(head, 0, "PREPARE") && at(head, 1, "TRANSACTION") && !at(head, 2, "AS") && !at(head, 2, "(") {
        return Some(Known::TwoPhase);
    }
    None
}

/// `{CREATE|ALTER|DROP} USER MAPPING FOR|IF ...` is a foreign-data command, not a role.
fn user_mapping(head: &[String]) -> bool {
    at(head, 1, "USER") && at(head, 2, "MAPPING") && (at(head, 3, "FOR") || at(head, 3, "IF"))
}

pub(super) fn route(head: &[String]) -> Option<Route> {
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
            return Some(Route::Unsupported(feature));
        }
    }
    None
}

/// `ALTER INDEX`, `ALTER VIEW` and `ALTER TYPE` forms whose target name may be qualified (`s.i`), so
/// the fixed-prefix table in [`route`] cannot see the action word. The word after the optional
/// `IF EXISTS` and the dotted name decides: `SET (` / `RESET (` for indexes and views, `SET TABLESPACE`
/// for indexes, `ALL IN TABLESPACE` for indexes, `SET SCHEMA` for types, `ALTER [COLUMN]` for indexes,
/// and `ADD|DROP|ALTER ATTRIBUTE` for composite types.
pub(super) fn route_alter_target(tokens: &[TokenWithSpan]) -> Option<Known> {
    let sig: Vec<&Token> = tokens.iter().map(|t| &t.token).filter(|t| !matches!(t, Token::Whitespace(_))).collect();
    let word = |i: usize| -> Option<String> {
        match sig.get(i) {
            Some(Token::Word(w)) if w.quote_style.is_none() => Some(w.value.to_ascii_uppercase()),
            _ => None,
        }
    };
    let is = |i: usize, kw: &str| word(i).as_deref() == Some(kw);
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
pub(super) fn parse_alter_system(mut cx: Cx<'_>) -> Result<ExtraStatement> {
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

/// `ALTER INDEX [IF EXISTS] name action, ...` with `SET (..)`, `RESET (..)` or `SET TABLESPACE t`
/// (PG `AlterTableStmt` with `OBJECT_INDEX`).
pub(super) fn parse_alter_index(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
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
pub(super) fn parse_alter_view(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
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
pub(super) fn parse_alter_view_column_default(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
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
pub(super) fn parse_alter_type_set_schema(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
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
pub(super) fn parse_alter_type_owner(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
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
pub(super) fn parse_alter_table_set_schema(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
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
pub(super) fn parse_alter_table_cluster(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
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
pub(super) fn parse_alter_table_inherit(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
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
pub(super) fn parse_alter_table_of(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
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

/// `ALTER TABLE [IF EXISTS] [ONLY] name RESET (name, ...) [, action ...] (PG `AT_ResetRelOptions`).
pub(super) fn parse_alter_table_options(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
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
pub(super) fn parse_alter_view_owner(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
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
pub(super) fn parse_alter_view_rename(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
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
pub(super) fn parse_alter_type_rename_attribute(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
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
pub(super) fn parse_alter_index_column(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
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
                return Err(diag::with_position(e, cx.src.pos_of_span(token.span)));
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
pub(super) fn parse_alter_index_rename(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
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
pub(super) fn parse_alter_partition_cmd(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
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
