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
use pgarbor_common::{PgError, Result, SqlState};
use sqlparser::ast::{DataType, Expr, Ident, ObjectName};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::{Parser, ParserError};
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

use crate::diag;
use crate::extra_stmt::{ExtraStatement, RoutineKind};
use crate::nesting;
use crate::source::SourceMap;
use crate::syntax_error::location_from_message;
use sqlparser::keywords::Keyword;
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
    let pos = src.pos_of_span(t.span);
    match (src.byte_offset(t.span.start), src.byte_offset(t.span.end)) {
        (Some(s), Some(e)) => diag::syntax_error_near(src.slice(s, e), pos),
        _ => diag::syntax("syntax error", pos),
    }
}

/// 42601 `conflicting or redundant options` at a repeated option (PG `errorConflictingDefElem`).
fn conflicting(cx: &Cx<'_>, t: &TokenWithSpan) -> PgError {
    diag::syntax("conflicting or redundant options", cx.src.pos_of_span(t.span))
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
                if let Some(loc) = location_from_message(&msg)
                    && let Some(t) = self
                        .tokens
                        .iter()
                        .find(|t| t.span.start.line == loc.line && t.span.start.column == loc.column)
                    {
                        return self.fail_at(t);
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
            return Ok(Ident { value: (*kw).to_string(), quote_style: None, span: t.span });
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
            return Err(match cx.src.pos_of_span(t.span) {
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
// Tests
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
#[path = "parser_extra_tests.rs"]
mod tests;
