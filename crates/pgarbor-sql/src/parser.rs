//! SQL text -> statements: the `sqlparser` 0.63 adapter (SQL-01). Entry point [`parse`].
//!
//! ## Contract (ARCHITECTURE §10)
//! `parse(sql)` takes the text of ONE simple-Query message (or one Parse message) and returns its
//! statements in order. It runs the PostgreSQL grammar phase for the WHOLE string before anything is
//! executed, like PG's `pg_parse_query`: a syntax error in statement 3 fails the call and statements
//! 1 and 2 are never run. Semantic errors (unknown table, type mismatch) are NOT detected here;
//! they come from the binder when each statement is executed.
//!
//! ## Algorithm (follow exactly)
//! 1. Build `SourceMap::new(sql)` and wrap it in an `Arc`.
//! 2. Tokenize the whole string once: `Tokenizer::new(&PostgreSqlDialect {}, sql)
//!    .tokenize_with_location()`. A `TokenizerError { message, location }` is translated by
//!    `syntax_error::translate_tokenizer_error` and returned (e.g. `unterminated quoted string`).
//!    Token locations are therefore absolute positions in the full string, so every later error
//!    position is already PG-style (`SourceMap::char_pos`).
//! 3. Split the token vector on top-level `Token::SemiColon`. Splitting on tokens (not on text)
//!    makes `;` inside string literals, dollar-quoted bodies (`$$ ... ; ... $$`), quoted identifiers
//!    and comments irrelevant. Comments/whitespace tokens (`Token::Whitespace`) are kept inside a
//!    chunk (they are skipped by the parser) but a chunk containing only whitespace/comments is an
//!    EMPTY statement and is dropped (PG: `select 1;;select 2` runs two statements; the empty string
//!    or `;` or `-- comment` parses to ZERO statements -> the caller sends EmptyQueryResponse).
//!    BEGIN ATOMIC bodies of `CREATE FUNCTION` contain `;` before the final `END`: when the chunk
//!    starts with `CREATE [OR REPLACE] FUNCTION|PROCEDURE` and contains the keyword sequence
//!    `BEGIN ATOMIC`, keep joining chunks until the matching `END` token has been consumed.
//! 4. For each chunk: record the byte range of its first to last non-whitespace token (use
//!    `SourceMap::byte_offset(span.start)` / `span.end`), `text = slice`, `pos = char_pos(first.start)`.
//!    Append a `Token::EOF` token (location = end of the chunk's last token) and run:
//!    * if `parser_extra::is_extra_statement(&tokens)?` -> `Parsed::Extra(parser_extra::parse_extra(..)?)`;
//!    * else `nesting::parser(&PostgreSqlDialect {}, tokens)?.parse_statement()`. After it returns `Ok`, the next
//!      token must be `EOF`; otherwise raise a syntax error AT that token (`select 1 2`).
//!    * a `ParserError` is translated by `syntax_error::translate_parser_error(err, &src, &tokens)`.
//!    * `Parsed::Ast(Box<Statement>)` on success. Then run `classify::check_supported(stmt, pos)`:
//!      `NotPostgres` -> 42601 at the first token, `Unsupported(feature)` -> 0A000 (so unsupported
//!      statements fail at parse time exactly like PG's grammar rejects foreign syntax; the PG
//!      "recognized but unsupported by PGArbor" 0A000 variants are raised here too, positioned at
//!      the statement start).
//! 5. PostgreSQL keywords as bare identifiers: `PostgreSqlDialect` already allows non-reserved
//!    keywords as identifiers; verify with the tests below, do not special-case.
//!
//! ## Literal and identifier notes the binder relies on
//! * `$1` tokenizes as `Token::Placeholder("$1")`; the AST holds `Value::Placeholder`.
//! * `E'..'` strings arrive as `Value::EscapedStringLiteral` with escapes UNprocessed (the binder's
//!   `literal` module decodes them), `U&'..'` as `UnicodeStringLiteral`, `$tag$..$tag$` as
//!   `DollarQuotedString`.
//! * Identifier case is preserved by sqlparser; the binder folds with `names::fold_ident`.
//!
//! ## Tests required (in `#[cfg(test)]`)
//! `select 1; select 2` -> 2 statements with correct `text` and `pos` (second pos = 11);
//! `select ';'; select 2` -> 2; `select $$a;b$$` -> 1; empty / `;;` / `-- x` -> 0; `select 1 2` ->
//! 42601 `syntax error at or near "2"` position 10; `select 1;\nselect from from` -> position counted
//! across the newline; `refresh materialized view v` -> `Parsed::Extra`; `show tables` handled as
//! `Parsed::Ast(ShowVariable)` or rejected per `classify` (document which); `create function f() ...
//! begin atomic select 1; select 2; end` -> 1 statement.
use std::ops::Range;
use std::sync::Arc;

use pgarbor_common::stack::borrowed;
use pgarbor_common::{PgError, Result};
use pgarbor_types::text::encoding::{unicode_to_server, UTF8};
use crate::binder::literal::decode_escape_string;
use sqlparser::ast::{AlterTableOperation, ColumnOption, Expr, GeneratedAs, GeneratedExpressionMode, Statement};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;
use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::{Span, Token, TokenWithSpan, Tokenizer, Whitespace, Word};

use crate::extra_stmt::RoutineBody;
use crate::classify;
use crate::diag;
use crate::extra_stmt::ExtraStatement;
use crate::fk_set_opts::{self, FkSetGroup};
use crate::identity_opts::{self, IdentityGroup};
use crate::parser_extra;
use crate::schema_elements;
use crate::table_layout::{self, TableLayout};
use crate::nesting;
use crate::source::SourceMap;
use crate::strict_check;
use crate::syntax_error;
use crate::view_trailer_opts::{self, ViewTrailer};

/// A parsed statement: a `sqlparser` AST or one of the hand-parsed extras.
// CONTRACT
#[allow(clippy::large_enum_variant, reason = "Public CONTRACT enum Parsed; boxing ExtraStatement would break downstream crates.")]
#[derive(Clone, Debug, PartialEq)]
pub enum Parsed {
    Ast(Box<Statement>),
    Extra(ExtraStatement),
}

/// One statement of a submitted query string.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct RawStatement {
    pub parsed: Parsed,
    /// Exact source text of the statement: from its first to its last non-whitespace token, without
    /// the terminating `;` (what `pg_stat_activity.query` / `pg_prepared_statements.statement` show
    /// for a multi-statement string is the WHOLE string; callers wanting that use `source.text()`).
    pub text: String,
    /// Identity option lists of this statement, one per `AS IDENTITY` in source order (see
    /// `identity_opts`). The binder consumes them in the same order.
    pub identity_groups: Vec<IdentityGroup>,
    /// `ON DELETE SET NULL|SET DEFAULT` occurrences of this statement, in source order (see `fk_set_opts`).
    /// The binder consumes the ones that belong to the foreign keys it binds.
    pub fk_set_groups: Vec<FkSetGroup>,
    /// Trailing `WITH [NO] DATA` / `WITH [CASCADED|LOCAL] CHECK OPTION` of a `CREATE [MATERIALIZED] VIEW`
    /// (see `view_trailer_opts`); `None` for every other statement.
    pub view_trailer: Option<ViewTrailer>,
    /// Operator class options of the index keys of a `CREATE INDEX` (`gist_siglen_params`); empty otherwise.
    pub index_opclass_opts: Vec<IndexOpclassOpts>,
    /// `OVERRIDING {SYSTEM|USER} VALUE` of an `INSERT` statement (see `extract_insert_overriding`);
    /// `None` for every other statement.
    pub overriding: Option<crate::ir::stmt::Overriding>,
    /// The same clause of the `INSERT`s that are CTE bodies, by the position of their keyword.
    pub cte_overriding: CteOverriding,
    /// Clauses and positions of a CREATE TABLE / ALTER TABLE that the AST does not carry.
    pub table_layout: Option<TableLayout>,
    /// Schema elements of a `CREATE SCHEMA` statement, in written order (see `schema_elements`); empty
    /// for every other statement.
    pub schema_elements: Vec<RawStatement>,
    /// `EXPLAIN DECLARE name CURSOR FOR query`: `parsed` explains the query, which is to be planned as that
    /// of a cursor.
    pub explained_cursor: Option<crate::ir::stmt::CursorPlan>,
    /// Byte range of `text` inside `source.text()`.
    pub byte_start: usize,
    pub byte_end: usize,
    /// 1-based character position of the statement start in the whole query string.
    pub pos: u32,
    /// 0-based ordinal among the non-empty statements.
    pub index: usize,
    /// The whole submitted string; shared by all statements of one `parse` call. The binder takes
    /// positions from it so errors in statement N count characters of statements 1..N-1.
    pub source: Arc<SourceMap>,
}

impl RawStatement {
    /// The sqlparser DROP AST cannot represent CONCURRENTLY. Recover the modifier
    /// from this statement alone for the pre-bind transaction check.
    pub fn drops_index_concurrently(&self) -> Result<bool> {
        if !matches!(self.as_ast(), Some(Statement::Drop { object_type: sqlparser::ast::ObjectType::Index, .. })) {
            return Ok(false);
        }
        let tokens = Tokenizer::new(&PostgreSqlDialect {}, &self.text)
            .tokenize_with_location()
            .map_err(|_| PgError::internal("could not tokenize parsed DROP INDEX"))?;
        Ok(is_concurrent_index_drop(&tokens))
    }

    /// Completion tags for syntax distinctions intentionally shared by bound session statements.
    pub fn session_completion_tag(&self) -> Option<&'static str> {
        if let Parsed::Extra(ExtraStatement::TransactionModes { kind: crate::extra_stmt::TxnCommandKind::StartTransaction, .. }) =
            &self.parsed
        {
            return Some("START TRANSACTION");
        }
        match self.as_ast()? {
            Statement::StartTransaction { begin: false, .. } => Some("START TRANSACTION"),
            Statement::Reset(_) => Some("RESET"),
            _ => None,
        }
    }
    /// Whether this is LOCK TABLE. A name with too many parts is an error of the grammar, so it comes first.
    pub fn locks_tables(&self, encoding: i32) -> Result<bool> {
        let Some(Statement::Lock(lock)) = self.as_ast() else { return Ok(false) };
        for table in &lock.tables {
            crate::names::qual_name(&table.name, &self.source, encoding, &mut Vec::new())?;
        }
        Ok(true)
    }

    /// The sqlparser statement, if this is not an extra.
    pub fn as_ast(&self) -> Option<&Statement> {
        match &self.parsed {
            Parsed::Ast(s) => Some(s),
            Parsed::Extra(_) => None,
        }
    }
    /// The extra statement, if this is one.
    pub fn as_extra(&self) -> Option<&ExtraStatement> {
        match &self.parsed {
            Parsed::Extra(e) => Some(e),
            Parsed::Ast(_) => None,
        }
    }
}

#[path = "cursor.rs"]
pub mod cursor;
#[path = "parser_copy.rs"]
mod copy_stmt;

/// Parse a query string into statements (module docs). Zero statements = empty query.
///
/// Errors: 42601 syntax errors / unterminated literals (see `syntax_error`), 0A000 for recognized
/// but unsupported statements (`classify`), 54001 nesting too deep.
pub fn parse(sql: &str) -> Result<Vec<RawStatement>> {
    parse_in(UTF8, sql)
}

/// [`parse`] for text in a database with `encoding`, whose `E''` escapes stand for bytes of it.
pub fn parse_in(encoding: i32, sql: &str) -> Result<Vec<RawStatement>> {
    borrowed(|| {
        let src = Arc::new(SourceMap::new(sql).with_encoding(encoding));
        let tokens = tokenize_batch(sql, &src)?;
        parse_ranges(src, &tokens, split_statements(&tokens))
    })
}

/// The session settings that change how a client's query string is lexed. Stored definitions are
/// always written with standard strings and are read with [`parse`].
#[derive(Clone, Copy, Debug)]
pub struct Lexing {
    pub standard_conforming_strings: bool,
    pub escape_string_warning: bool,
    /// `backslash_quote` other than `off`: `\'` may stand for a quote.
    pub backslash_quote: bool,
    /// `pg_enc` number of the database encoding, which may lack the character of a Unicode escape.
    pub encoding: i32,
}

impl Default for Lexing {
    fn default() -> Self {
        Lexing { standard_conforming_strings: true, escape_string_warning: true, backslash_quote: true, encoding: UTF8 }
    }
}

/// [`parse`] for a query string sent by a client; lexer warnings are appended to `warnings`.
pub fn parse_client(sql: &str, lexing: Lexing, warnings: &mut Vec<PgError>) -> Result<Vec<RawStatement>> {
    let src = Arc::new(SourceMap::new(sql).with_encoding(lexing.encoding));
    let tokens = tokenize_client(sql, &src, lexing, warnings)?;
    parse_ranges(src, &tokens, split_statements(&tokens))
}

pub(crate) fn tokenize_client(
    sql: &str,
    src: &SourceMap,
    lexing: Lexing,
    warnings: &mut Vec<PgError>,
) -> Result<Vec<TokenWithSpan>> {
    if !lexing.backslash_quote {
        crate::legacy_strings::forbid_backslash_quote(sql, src, lexing.standard_conforming_strings)?;
    }
    if lexing.standard_conforming_strings {
        return tokenize_batch(sql, src);
    }
    let masked = crate::legacy_strings::mask(sql, src, lexing.escape_string_warning, warnings)?;
    let dialect = PostgreSqlDialect {};
    let tokens = match Tokenizer::new(&dialect, &masked.text).tokenize_with_location() {
        Ok(t) => t,
        Err(e) => return Err(syntax_error::translate_tokenizer_error(&e.message, e.location, src)?),
    };
    let mut tokens = scan_operators(tokens, &SourceMap::new(&masked.text))?;
    for t in &mut tokens {
        if matches!(t.token, Token::SingleQuotedString(_) | Token::NationalStringLiteral(_)) {
            let (start, _) = token_bytes(src, &t.span)?;
            if let Some(value) = masked.values.get(&start) {
                t.token = Token::SingleQuotedString(value.clone());
            }
        }
    }
    Ok(tokens)
}

/// The statements of a stored SQL-standard routine body (`RETURN expr` or `BEGIN ATOMIC ... END`,
/// written by `deparse_routine_body`), ready to bind.
pub fn parse_routine_body(sql: &str) -> Result<Vec<RawStatement>> {
    parse_routine_body_in(UTF8, sql)
}

/// [`parse_routine_body`] in a database with `encoding`.
pub fn parse_routine_body_in(encoding: i32, sql: &str) -> Result<Vec<RawStatement>> {
    borrowed(|| {
        let (body, src) = parse_routine_body_form(encoding, sql)?;
        Ok(match body {
            RoutineBody::Return(stmt) => vec![stmt.to_raw(&src)],
            RoutineBody::Atomic(stmts) => stmts.iter().map(|s| s.to_raw(&src)).collect(),
        })
    })
}

/// [`parse_routine_body`] keeping which form the body has.
pub(crate) fn parse_routine_body_form(encoding: i32, sql: &str) -> Result<(RoutineBody, Arc<SourceMap>)> {
    let src = Arc::new(SourceMap::new(sql).with_encoding(encoding));
    let tokens = tokenize_batch(sql, &src)?;
    let body = crate::parser_extra::routine::routine_body(&tokens, &src)?;
    Ok((body, src))
}

/// The values of the `E''` strings that were masked for the tokenizer, decoded from the source as PostgreSQL's lexer
/// does.
fn decode_masked_strings(tokens: &mut [TokenWithSpan], masked: &str, src: &SourceMap) -> Result<()> {
    for t in tokens {
        if !matches!(t.token, Token::EscapedStringLiteral(_)) {
            continue;
        }
        let (start, end) = token_bytes(src, &t.span)?;
        let source = src.slice(start, end);
        if masked.get(start..end) != Some(source) {
            let body = source.get(2..source.len().saturating_sub(1)).unwrap_or_default();
            // PostgreSQL gives no position for bytes that are not text in the encoding.
            match decode_escape_string(body, src.encoding(), Some(src.pos_of_byte(start))) {
                Ok(value) => t.token = Token::EscapedStringLiteral(value),
                Err(mut e) if e.sqlstate == pgarbor_common::SqlState::CHARACTER_NOT_IN_REPERTOIRE => {
                    // A continuation may hold the rest of a character: the binder decodes the literal whole.
                    if crate::legacy_strings::continuation(src.text().as_bytes(), end).is_none() {
                        e.position = None;
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

fn tokenize_batch(sql: &str, src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
    let masked = crate::legacy_strings::mask_escapes(sql);
    let sql = masked.as_deref().unwrap_or(sql);
    // Step 2: tokenize the whole string once; locations are absolute in `sql`.
    let tokenize = |text: &str| -> Result<Vec<TokenWithSpan>> {
        let mut tokens = crate::operator_cuts::tokenize(text, src)?;
        if masked.is_some() {
            decode_masked_strings(&mut tokens, sql, src)?;
        }
        Ok(tokens)
    };
    // sqlparser's `@-` branch consumes the character after the operator, or fails on it. Lex those
    // places as `^-` (two one-character tokens); `spell_operator_runs` reads the real name from the
    // source text.
    let candidates: Vec<usize> = sql
        .match_indices("@-")
        .map(|(at, _)| at)
        .filter(|&at| {
            let in_longer_operator = sql[..at].ends_with(|c: char| "+-*/<>=~!@#%^&|`?".contains(c));
            !in_longer_operator && !sql[at + 2..].starts_with('@')
        })
        .collect();
    if candidates.is_empty() {
        return scan_operators(tokenize(sql)?, src);
    }
    let patch = |places: &[usize]| {
        let mut text = sql.to_owned();
        for &at in places {
            text.replace_range(at..at + 1, "^");
        }
        text
    };
    // With every candidate patched, the ones that start a token are operators; the others lie
    // inside a literal, quoted name or comment and must keep their text.
    let token_starts: std::collections::HashSet<usize> = tokenize(&patch(&candidates))?
        .iter()
        .filter_map(|token| src.byte_offset(token.span.start))
        .collect();
    let operators: Vec<usize> = candidates.into_iter().filter(|at| token_starts.contains(at)).collect();
    scan_operators(tokenize(&patch(&operators))?, src)
}

/// scan.l refuses an operator of `NAMEDATALEN` or more characters, which the tokenizer does not.
/// (The other `{operator}` rule, that a comment opener ends an operator, is `operator_cuts`.)
fn scan_operators(tokens: Vec<TokenWithSpan>, src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
    // Before the passes over the tokens, whose work grows with the depth.
    nesting::check_tokens(&tokens)?;
    for t in &tokens {
        if matches!(t.token, Token::Whitespace(_) | Token::EOF) {
            continue;
        }
        let (start, end) = token_bytes(src, &t.span)?;
        let text = src.slice(start, end);
        if text.len() >= 64 && text.bytes().all(|c| b"~!@#^&|`?+-*/%<>=".contains(&c)) {
            return Err(diag::unterminated("operator too long", text, Some(src.pos_of_byte(start))));
        }
    }
    Ok(tokens)
}

fn parse_ranges(
    src: Arc<SourceMap>,
    tokens: &[TokenWithSpan],
    ranges: impl IntoIterator<Item = (usize, usize)>,
) -> Result<Vec<RawStatement>> {
    // Grammar-check every chunk before checking statement support.
    let staged = ranges.into_iter()
        .map(|(start, end)| stage_statement(&src, tokens, start, end))
        .collect::<Result<Vec<_>>>()?;
    staged.into_iter().enumerate()
        .map(|(index, statement)| statement.finish(&src, index))
        .collect()
}

#[path = "parser_rewrite_stage.rs"]
mod rewrite_stage;
#[path = "parser_rewrite_storage.rs"]
mod rewrite_storage;
#[path = "parser_rewrite_ddl_fn.rs"]
mod rewrite_ddl_fn;
#[path = "parser_rewrite_lex.rs"]
mod rewrite_lex;
#[path = "parser_rewrite_unicode_ops.rs"]
mod rewrite_unicode_ops;
#[path = "parser_rewrite_grant_routine.rs"]
mod rewrite_grant_routine;
#[path = "parser_rewrite_domain_ctas.rs"]
mod rewrite_domain_ctas;
#[path = "parser_rewrite_from_view.rs"]
mod rewrite_from_view;
#[path = "parser_rewrite_tablesample_conflict.rs"]
mod rewrite_tablesample_conflict;
#[path = "parser_rewrite_conflict_expr.rs"]
mod rewrite_conflict_expr;
#[path = "parser_rewrite_targets_merge.rs"]
mod rewrite_targets_merge;
#[path = "parser_rewrite_query_gen.rs"]
mod rewrite_query_gen;
#[path = "parser_rewrite_alter.rs"]
mod rewrite_alter;
#[path = "parser_rewrite_markers.rs"]
mod rewrite_markers;
#[path = "parser_rewrite_constraints_expr.rs"]
mod rewrite_constraints_expr;
#[path = "parser_rewrite_expr.rs"]
mod rewrite_expr;

use self::rewrite_stage::*;
use self::rewrite_storage::*;
use self::rewrite_ddl_fn::*;
use self::rewrite_lex::*;
use self::rewrite_unicode_ops::*;
use self::rewrite_grant_routine::*;
use self::rewrite_domain_ctas::*;
use self::rewrite_from_view::*;
use self::rewrite_tablesample_conflict::*;
use self::rewrite_conflict_expr::*;
use self::rewrite_targets_merge::*;
use self::rewrite_query_gen::*;
use self::rewrite_alter::*;
use self::rewrite_markers::*;
use self::rewrite_constraints_expr::*;
use self::rewrite_expr::*;

pub use self::rewrite_storage::{IndexOpclassOpts, GROUP_DISTINCT_MARKER, FETCH_TIES_MARKER};
pub use self::rewrite_ddl_fn::{FN_ATTR_COST, FN_ATTR_ROWS, FN_ATTR_LEAKPROOF, PCT_TYPE_MARKER, ALTER_TYPE_COLLATE_MARKER};
pub use self::rewrite_lex::{VARIADIC_MARKER, SYMMETRIC_MARKER, UNNAMED_PARAM_MARKER, is_create_procedure_text};
pub use self::rewrite_grant_routine::{
    is_alter_procedure_text,
    is_alter_routine_text,
    is_drop_routine_text,
    is_drop_domain_text,
    is_foreign_table_text,
    NO_ARGUMENTS_TYPE,
    COLLATION_QUALIFIER,
    grant_routine_text,
    grant_further_routines,
};
pub use self::rewrite_domain_ctas::{
    TABLESPACE_MARKER,
    TABLE_AM_MARKER,
    MAINTAIN_PRIVILEGE_MARKER,
    SET_PRIVILEGE_MARKER,
    ALTER_SYSTEM_PRIVILEGE_MARKER,
    JSON_UNIQUE_KEYS_MARKER,
    DOMAIN_NOT_NULL_MARKER,
    DOMAIN_NULL_MARKER,
    DOMAIN_NOT_NULL_NO_INHERIT_MARKER,
    DOMAIN_CHECK_NO_INHERIT_MARKER,
    DOMAIN_UNIQUE_MARKER,
    DOMAIN_PRIMARY_MARKER,
    DOMAIN_FOREIGN_MARKER,
    DOMAIN_EXCLUSION_MARKER,
    DOMAIN_DEFERRABILITY_MARKER,
    DOMAIN_GENERATED_MARKER,
    DOMAIN_ENFORCEABILITY_MARKER,
    DOMAIN_SECOND_DEFAULT_MARKER,
};
pub use self::rewrite_from_view::{ROWS_FROM_MARKER, ROWS_FROM_COLDEF_MARKER, STAR_MARKER, FORCE_QUOTE_ALL_MARKER};
pub use self::rewrite_tablesample_conflict::{
    TABLESAMPLE_MARKER,
    REPEATABLE_MARKER,
    SUBSCRIPT_TARGET_MARKER,
    INSERT_TARGET_MARKER,
    SUBSCRIPT_ASSIGN_MARKER,
    CONFLICT_EXPR_MARKER,
    CONFLICT_NO_TARGET_MARKER,
};
pub use self::rewrite_conflict_expr::{CONFLICT_TARGET_MARKER, CONFLICT_WHERE_MARKER};
pub use self::rewrite_alter::{
    SET_EXPRESSION_MARKER,
    DROP_EXPRESSION_MARKER,
    DROP_EXPRESSION_IF_EXISTS_MARKER,
    DROP_IDENTITY_MARKER,
    DROP_IDENTITY_IF_EXISTS_MARKER,
    SET_STATISTICS_MARKER,
    SET_STORAGE_MARKER,
    SET_COMPRESSION_MARKER,
    IDENTITY_ALTER_MARKER,
    IDENTITY_OPTION_PREFIX,
    SET_COLUMN_OPTIONS_MARKER,
    RESET_COLUMN_OPTIONS_MARKER,
    CLUSTER_MARKER,
    INHERIT_MARKER,
    OF_TYPE_MARKER,
    WITHOUT_OIDS_MARKER,
};
pub use self::rewrite_markers::{CURRENT_OF_MARKER, CTE_SEARCH_CYCLE_MARKER};
pub use self::rewrite_constraints_expr::{ALTER_CONSTRAINT_MARKER, TABLE_NOT_NULL_MARKER, SET_ACCESS_METHOD_MARKER, SET_TABLESPACE_MARKER};

pub(crate) use self::rewrite_stage::{stage_statement, Staged};
pub(crate) use self::rewrite_ddl_fn::{pct_type_refs};
pub(crate) use self::rewrite_lex::{bare_word};
pub(crate) use self::rewrite_from_view::{variadic_name};
pub(crate) use self::rewrite_targets_merge::{MergeInsertForms, merge_insert_overriding, CteOverriding};
pub(crate) use self::rewrite_query_gen::{NO_FROM_MARKER, PARENTHESIZED_QUERY_MARKER, QUANTIFIED_OPERATOR_MARKER};
pub(crate) use self::rewrite_markers::{USING_ALIAS_MARKER, unexpected_token, unescape_marker_field};
pub(crate) use self::rewrite_expr::{parse_ast_tokens};

/// Parse text that must contain exactly ONE statement (used for re-binding stored view
/// definitions, PREPARE inner text, EXECUTE of cached text): any other count is an internal error
/// (XX000 `expected one statement, found N`).
pub fn parse_one(sql: &str) -> Result<RawStatement> {
    let mut v = parse(sql)?;
    if v.len() != 1 {
        return Err(PgError::internal(format!("expected one statement, found {}", v.len())));
    }
    Ok(v.remove(0))
}

/// Parse a stand-alone expression (catalog `StoredExpr::sql` of column defaults, CHECK
/// constraints, index expressions): internally `parse_one("SELECT <expr>")` and extraction of the
/// single target expression, with positions meaningless (`None`) because the text is not user input.
///
/// Algorithm: `Parser::new(&PostgreSqlDialect{}).try_with_sql(sql)?.parse_expr()`, then require
/// `EOF`; errors -> `XX000 could not parse stored expression "<sql>"`.
pub fn parse_expr_text(sql: &str) -> Result<Expr> {
    borrowed(|| parse_expr_on_stack(sql))
}

fn parse_expr_on_stack(sql: &str) -> Result<Expr> {
    let dialect = PostgreSqlDialect {};
    let fail = || PgError::internal(format!("could not parse stored expression \"{sql}\""));
    // Operators are spelled as in a statement, so a stored `a !<! b` reads back as one operator.
    let src = SourceMap::new(sql);
    let tokens = tokenize_batch(sql, &src).map_err(|e| if e.sqlstate == pgarbor_common::SqlState::STATEMENT_TOO_COMPLEX { e } else { fail() })?;
    let tokens = prefix_qualified_operators(spell_operator_runs(tokens, &src)?, &src);
    let tokens = rewrite_expr_tokens(&tokens, &src)?;
    let tokens = cast_collate_as_nested(&tokens).unwrap_or(tokens);
    let mut parser = nesting::parser(&dialect, tokens)?;
    let mut expr = parser.parse_expr().map_err(|e| match e {
        sqlparser::parser::ParserError::RecursionLimitExceeded => pgarbor_common::stack::depth_error(),
        _ => fail(),
    })?;
    nesting::limit(&mut expr)?;
    if !matches!(parser.peek_token().token, Token::EOF) {
        return Err(fail());
    }
    Ok(expr)
}

#[cfg(test)]
#[path = "parser_tests.rs"]
mod tests;
