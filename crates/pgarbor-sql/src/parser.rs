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

/// Stage the statement in `tokens[start..end]`. PostgreSQL's parser sees the `;` that ends a statement, so
/// a statement that stops too early is a syntax error at that `;`.
pub(crate) fn stage_statement(src: &SourceMap, tokens: &[TokenWithSpan], start: usize, end: usize) -> Result<Staged> {
    if let Some(err) = cursor::explain_grammar_error(src, tokens, start, end) {
        return Err(err);
    }
    if let Some(staged) = cursor::stage_explained(src, tokens, start, end)? {
        return Ok(staged);
    }
    stage_tokens(src, tokens, start, end).map_err(|e| match next_significant(tokens, end) {
        Some(i) if matches!(tokens[i].token, Token::SemiColon) && diag::is_syntax_error_eof(&e) => {
            syntax_error::token_problem(&tokens[i], src)
        }
        _ => e,
    })
}

fn stage_tokens(
    src: &SourceMap,
    tokens: &[TokenWithSpan],
    start: usize,
    end: usize,
) -> Result<Staged> {
    let elements = schema_elements::split(&tokens[start..end]);
    if let Some((first_element, _)) = elements.first() {
        return stage_create_schema(src, tokens, start, end, start + first_element, &elements);
    }
    let first = &tokens[start];
    let last = &tokens[end - 1];
    let (byte_start, first_end) = token_bytes(src, &first.span)?;
    let (_, byte_end) = token_bytes(src, &last.span)?;
    let pos = src.char_pos(first.span.start).ok_or_else(|| PgError::internal("statement without position"))?;

    // Chunk tokens plus a terminating EOF located at the end of the last token. A chunk closed by
    // `;` keeps that `;`'s span on its EOF (zero-width otherwise): PG reads the `;` as the token that
    // broke the statement, so an error found at the EOF is reported at the `;` (syntax_error::parser_problem).
    let mut toks: Vec<TokenWithSpan> = tokens[start..end].to_vec();
    let eof_loc = last.span.end;
    let eof_span = match tokens[end..].iter().find(|t| !matches!(t.token, Token::Whitespace(_))) {
        Some(t) if matches!(t.token, Token::SemiColon) => t.span,
        _ => Span::new(eof_loc, eof_loc),
    };
    toks.push(TokenWithSpan::new(Token::EOF, eof_span));
    let toks = pg_lexical_tokens(toks);
    let toks = unicode_escapes(toks, src)?;
    lexical_problem(&toks, src)?;
    reject_set_placeholder(&toks, src)?;
    reject_copy_format_json(&toks, src)?;
    if let Some(copy) = copy_stmt::parse(src, &toks, 0, toks.len() - 1)? {
        return Ok(Staged {
            parsed: Parsed::Extra(ExtraStatement::Copy(Box::new(copy))),
            identity_groups: Vec::new(),
            fk_set_groups: Vec::new(),
            view_trailer: None,
            index_opclass_opts: Vec::new(),
            overriding: None,
            cte_overriding: Vec::new(),
            table_layout: None,
            schema_elements: Vec::new(),
            explained_cursor: None,
            text: src.slice(byte_start, byte_end).to_string(),
            byte_start,
            byte_end,
            pos,
            first_text: src.slice(byte_start, first_end).to_string(),
        });
    }

    let toks = deallocate_prepare_name(toks);
    let toks = merge_operator_names(toks, src)?;
    let toks = spell_operator_runs(toks, src)?;
    let toks = prefix_qualified_operators(toks, src);
    let toks = parenthesize_operator_subscripts(toks);
    let toks = mark_tablesample(toks, src)?;
    let toks = at_local(toks);
    let toks = drop_group_as_role(toks);
    let toks = set_role_as_parameter(toks);
    let toks = legacy_named_arguments(toks);
    let toks = join_composite_compare_ops(toks);
    let toks = values_subqueries(toks);
    let toks = not_before_exists(toks);

    let (toks, foreign) = crate::foreign_table::extract(toks, src)?;
    let toks = crate::foreign_table::without_foreign(&toks, "DROP").unwrap_or(toks);
    let toks = if is_foreign_table_alter(&toks) { crate::foreign_table::without_foreign(&toks, "ALTER").unwrap_or(toks) } else { toks };

    let mut identity_groups = Vec::new();
    let mut fk_set_groups = Vec::new();
    let mut view_trailer = None;
    let mut index_opclass_opts = Vec::new();
    let mut overriding = None;
    let mut cte_overriding = Vec::new();
    let mut table_layout = None;
    let parsed = if parser_extra::routine::is_create_routine(&toks) {
        Parsed::Extra(parser_extra::routine::parse_create_routine(toks, &tokens[start..end], src)?)
    } else if parser_extra::routine::is_alter_routine(&toks) {
        Parsed::Extra(parser_extra::routine::parse_alter_routine(toks, src)?)
    } else if parser_extra::is_extra_statement(&toks)? {
        Parsed::Extra(parser_extra::parse_extra(toks, src)?)
    } else {
        let (toks, ov) = extract_insert_overriding(toks, src)?;
        overriding = ov;
        let (toks, cte_ov) = extract_cte_overriding(toks, src)?;
        cte_overriding = cte_ov;
        policy_as_option(&toks, src)?;
        // The OVERRIDING clauses of MERGE INSERT actions are read per action by the binder.
        let (toks, _) = merge_insert_forms(toks);
        let (toks, layout) = table_layout::extract(toks, src)?;
        table_layout = layout;
        if foreign.is_some() {
            table_layout.get_or_insert_with(TableLayout::default).foreign = foreign;
        }
        strict_check::check(&toks, src)?;
        misplaced_key_enforced(&toks, src)?;
        index_if_not_exists_needs_name(&toks, src)?;
        if is_query_statement(&toks) {
            crate::expr_syntax::check(&toks, src)?;
        }
        // Locking clauses also occur inside CREATE VIEW / CREATE TABLE AS queries.
        let toks = crate::locking::rewrite(toks, src)?;
        let toks = crate::parser_hier::mark_only_relations(toks);
        let toks = crate::parser_hier::partition_column_types(toks);
        let toks = crate::parser_returning::mark_returning_options(toks, src)?;
        let toks = strip_drop_index_concurrently(toks)?;
        let toks = utility_dollar_text(toks);
        let toks = pct_type_refs(toks);
        let toks = strip_legacy_operator_options(toks);
        let toks = interval_precision_literals(toks);
        let toks = function_cost_attrs(toks);
        let toks = strip_frame_exclusion(prepare_frame_offsets(mark_group_quantifier(rewrite_fetch_expression(toks))));
        let toks = create_table_oids(toks, src)?;
        let toks = crate::temporal_keys::mark(toks, src)?;
        let toks = flatten_nested_grouping_sets(grouping_elements_in_parens(toks));
        let toks = unwrap_left_joins(toks);
        let (toks, opclass_opts) = gist_siglen_params(toks, src)?;
        index_opclass_opts = opclass_opts;
        let toks = storage_parameters(toks);
        let toks = public_before_grantees(toks);
        let toks = only_parenthesized_names(toks);
        let toks = not_valid_last(toks);
        reject_include_expressions(&toks)?;
        let (toks, trailer) = view_trailer_opts::extract(&toks);
        recursive_view_needs_columns(&toks, src)?;
        let recursive = recursive_view(&toks);
        let is_recursive_view = recursive.is_some();
        let toks = recursive.unwrap_or(toks);
        if is_recursive_view {
            if let Some(at) = trailer.as_ref().and_then(|t| t.check_option_at) {
                let mut e = PgError::new(
                    pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED,
                    "WITH CHECK OPTION not supported on recursive views",
                );
                e.position = src.char_pos(at);
                return Err(e);
            }
        }
        view_trailer = trailer;
        let (ast_toks, groups) = identity_opts::extract(&toks, src)?;
        identity_groups = groups;
        if let Some((at, set_default)) = fk_set_opts::update_column_list(&ast_toks) {
            let action = if set_default { "SET DEFAULT" } else { "SET NULL" };
            let mut e = PgError::new(
                pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED,
                format!("a column list with {action} is only supported for ON DELETE actions"),
            );
            e.position = src.pos_of_span(ast_toks[at].span);
            return Err(e);
        }
        let (ast_toks, set_groups) = fk_set_opts::extract(&ast_toks);
        fk_set_groups = set_groups;
        Parsed::Ast(Box::new(parse_ast_chunk(&ast_toks, src)?))
    };

    Ok(Staged {
        parsed,
        identity_groups,
        fk_set_groups,
        view_trailer,
        index_opclass_opts,
        overriding,
        cte_overriding,
        table_layout,
        schema_elements: Vec::new(),
        explained_cursor: None,
        text: src.slice(byte_start, byte_end).to_string(),
        byte_start,
        byte_end,
        pos,
        first_text: src.slice(byte_start, first_end).to_string(),
    })
}

/// Is this a query or DML statement (possibly under `EXPLAIN` or `PREPARE`), where `=` between operands
/// always is an operator or a `SET` assignment?
fn is_query_statement(toks: &[TokenWithSpan]) -> bool {
    let first = toks.iter().find(|t| !matches!(t.token, Token::Whitespace(_) | Token::LParen));
    let head = first.and_then(|t| bare_word(&t.token));
    matches!(
        head.as_deref(),
        Some("SELECT" | "VALUES" | "WITH" | "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "EXPLAIN" | "PREPARE")
    )
}

/// `CREATE SCHEMA ... schema_element ...`: the header (up to token `at`) and every element are staged
/// as statements of their own; `elements` are token ranges relative to `start`.
fn stage_create_schema(
    src: &SourceMap,
    tokens: &[TokenWithSpan],
    start: usize,
    end: usize,
    at: usize,
    elements: &[(usize, usize)],
) -> Result<Staged> {
    let (_, header_end) = trim_range(tokens, start, at).ok_or_else(|| PgError::internal("empty CREATE SCHEMA"))?;
    let header: Vec<String> = tokens[start..header_end].iter().filter_map(|t| bare_word(&t.token)).collect();
    let mut staged = stage_statement(src, tokens, start, header_end)?;
    for &(s, e) in elements {
        let (s, e) = (start + s, start + e);
        schema_elements::check_element(&tokens[s..e], src)?;
        let element = stage_statement(src, tokens, s, e)?;
        schema_elements::check_parsed_element(&element.parsed, &tokens[s..e], src)?;
        staged.schema_elements.push(element);
    }
    if header.windows(3).any(|w| w[0] == "IF" && w[1] == "NOT" && w[2] == "EXISTS") {
        let err = PgError::new(
            pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED,
            "CREATE SCHEMA IF NOT EXISTS cannot include schema elements",
        );
        return Err(match src.char_pos(tokens[at].span.start) {
            Some(pos) => err.with_position(pos),
            None => err,
        });
    }
    let (_, byte_end) = token_bytes(src, &tokens[end - 1].span)?;
    staged.text = src.slice(staged.byte_start, byte_end).to_string();
    staged.byte_end = byte_end;
    Ok(staged)
}

/// A parsed chunk before the support check (kept separate so every grammar error of the string
/// is reported before any "unsupported" error, as PostgreSQL's grammar phase does).
pub(crate) struct Staged {
    pub(crate) parsed: Parsed,
    identity_groups: Vec<IdentityGroup>,
    fk_set_groups: Vec<FkSetGroup>,
    view_trailer: Option<ViewTrailer>,
    index_opclass_opts: Vec<IndexOpclassOpts>,
    pub(crate) overriding: Option<crate::ir::stmt::Overriding>,
    pub(crate) cte_overriding: CteOverriding,
    table_layout: Option<TableLayout>,
    schema_elements: Vec<Staged>,
    explained_cursor: Option<crate::ir::stmt::CursorPlan>,
    pub(crate) text: String,
    pub(crate) byte_start: usize,
    byte_end: usize,
    pos: u32,
    first_text: String,
}

impl Staged {
    fn finish(self, src: &Arc<SourceMap>, index: usize) -> Result<RawStatement> {
        // A DECLARE is a cursor command: the session and PL/pgSQL run it (`cursor.rs`, `cursor_commands`), and a
        // SQL-language body runs it the same way. Only the binder refuses one, so a stray DECLARE stays 0A000 there.
        let is_declare = matches!(&self.parsed, Parsed::Ast(ast) if matches!(**ast, Statement::Declare { .. }));
        if !is_declare {
            classify::check_supported(&self.parsed, &self.first_text, Some(self.pos))?;
        }
        Ok(RawStatement {
            parsed: self.parsed,
            identity_groups: self.identity_groups,
            fk_set_groups: self.fk_set_groups,
            view_trailer: self.view_trailer,
            index_opclass_opts: self.index_opclass_opts,
            overriding: self.overriding,
            cte_overriding: self.cte_overriding,
            table_layout: self.table_layout,
            schema_elements: self
                .schema_elements
                .into_iter()
                .map(|e| e.finish(src, index))
                .collect::<Result<Vec<_>>>()?,
            explained_cursor: self.explained_cursor,
            text: self.text,
            byte_start: self.byte_start,
            byte_end: self.byte_end,
            pos: self.pos,
            index,
            source: Arc::clone(src),
        })
    }
}

/// Byte range of a token span inside the query text (`SourceMap::byte_offset` of start and end).
fn token_bytes(src: &SourceMap, span: &Span) -> Result<(usize, usize)> {
    match (src.byte_offset(span.start), src.byte_offset(span.end)) {
        (Some(s), Some(e)) => Ok((s, e)),
        _ => Err(PgError::internal("token location outside the query text")),
    }
}

/// The storage parameters of `WITH (..)` in CREATE TABLE, INDEX and VIEW, and of ALTER TABLE's `SET (..)` and
/// `RESET (..)` actions (not of a parenthesis after those words in a query or an expression), in the form sqlparser 0.63
/// takes: the three tokens of `toast.name` become one quoted name, and `name` alone, which means true, gets a value
/// where one is set.
fn storage_parameters(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let create = match word(0).as_deref() {
        Some("CREATE") => true,
        Some("ALTER") => false,
        _ => return toks,
    };
    let is_kind = |k: usize| match word(k).as_deref() {
        Some("TABLE") => true,
        Some("INDEX" | "VIEW") => create,
        _ => false,
    };
    if !(1..sig.len().min(6)).any(is_kind) {
        return toks;
    }
    let first_action = crate::foreign_table::first_alter_action(&toks, &sig);
    // The items of the lists, as ranges of `sig`, and whether a parameter without a value is set to true.
    let mut items: Vec<(std::ops::Range<usize>, bool)> = Vec::new();
    let mut list: Option<(usize, bool)> = None;
    let mut start = 0;
    let mut depth = 0usize;
    for k in 0..sig.len() {
        match &toks[sig[k]].token {
            Token::LParen => {
                let before = k.checked_sub(1).and_then(word);
                let opens_list = depth == 0
                    && match before.as_deref() {
                        Some("WITH") => create,
                        Some("SET" | "RESET") => {
                            !create && (k - 1 == first_action || matches!(toks[sig[k - 2]].token, Token::Comma))
                        }
                        _ => false,
                    };
                depth += 1;
                if opens_list {
                    list = Some((depth, before.as_deref() != Some("RESET")));
                    start = k + 1;
                }
            }
            // The query of CREATE TABLE AS has no storage parameters.
            Token::Word(_) if create && depth == 0 && word(k).as_deref() == Some("AS") => break,
            token @ (Token::RParen | Token::Comma) => {
                let closes = matches!(token, Token::RParen);
                if let Some((_, sets)) = list.filter(|(d, _)| *d == depth) {
                    items.push((start..k, sets));
                    start = k + 1;
                    if closes {
                        list = None;
                    }
                }
                depth = depth.saturating_sub(usize::from(closes));
            }
            _ => {}
        }
    }
    let mut out = toks;
    for (item, sets) in items.into_iter().rev() {
        let at = |n: usize| (item.start + n < item.end).then(|| sig[item.start + n]);
        let name = |n: usize| match at(n).map(|i| &out[i].token) {
            Some(Token::Word(w)) => Some(if w.quote_style.is_none() { w.value.to_ascii_lowercase() } else { w.value.clone() }),
            _ => None,
        };
        let dotted = at(1).is_some_and(|i| matches!(out[i].token, Token::Period));
        let (last, merged) = match (name(0), name(2)) {
            (Some(namespace), Some(base)) if dotted => (2, Some(format!("{namespace}.{base}"))),
            (Some(_), _) if !dotted => (0, None),
            _ => continue,
        };
        let (Some(first), Some(end)) = (at(0), at(last)) else { continue };
        let span = Span::new(out[first].span.start, out[end].span.end);
        if sets && item.len() == last + 1 {
            let value = [Token::Eq, Token::make_keyword("TRUE")];
            out.splice(end + 1..end + 1, value.map(|token| TokenWithSpan::new(token, span)));
        }
        if let Some(merged) = merged {
            out.splice(first..=end, [TokenWithSpan::new(Token::make_word(&merged, Some('"')), span)]);
        }
    }
    out
}

/// The operator class options of one index key of a `CREATE INDEX` (see `gist_siglen_params`): `key` is
/// the key's position in the index column list, `options` the `(name, value)` pairs as written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexOpclassOpts {
    pub key: usize,
    pub options: Vec<(String, String)>,
}

/// `CREATE INDEX .. USING gist (col [opclass] (siglen = n))`: gram.y `index_elem` has no operator-class
/// parameter list in sqlparser 0.63, and `DEFAULT` is not an operator class name (syntax error at it).
/// For the GiST `tsvector_ops` class the parameter list is validated here like PG's reloption parser
/// (`parse_one_reloption`: 22023) and removed from the tokens; it is returned per key so the binder records
/// it (`pg_get_indexdef` prints it). The index builds no signature, so the length changes no result.
fn gist_siglen_params(toks: Vec<TokenWithSpan>, src: &SourceMap) -> Result<(Vec<TokenWithSpan>, Vec<IndexOpclassOpts>)> {
    let mut opts = Vec::new();
    let toks = gist_siglen_strip(toks, src, &mut opts)?;
    Ok((toks, opts))
}

fn gist_siglen_strip(toks: Vec<TokenWithSpan>, src: &SourceMap, opts: &mut Vec<IndexOpclassOpts>) -> Result<Vec<TokenWithSpan>> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if word(0).as_deref() != Some("CREATE") {
        return Ok(toks);
    }
    let Some(on) = (1..sig.len().min(12)).find(|&k| word(k).as_deref() == Some("ON")) else { return Ok(toks) };
    if !(1..on).any(|k| word(k).as_deref() == Some("INDEX")) {
        return Ok(toks);
    }
    let Some(lp) = (on + 1..sig.len()).find(|&k| matches!(toks[sig[k]].token, Token::LParen)) else {
        return Ok(toks);
    };
    let gist = (on + 1..lp).any(|k| word(k).as_deref() == Some("GIST"));
    let mut remove = vec![false; toks.len()];
    let mut depth = 0usize;
    let mut k = lp;
    // Position of the index key being scanned: the commas before it at depth 1.
    let mut key_no = 0usize;
    while k < sig.len() {
        match &toks[sig[k]].token {
            Token::LParen => {
                // The name before the parenthesis may be schema-qualified: `(s.f(col))` is a function call,
                // so look at what precedes the whole name.
                let mut first = k.saturating_sub(1);
                while first >= 2 && matches!(toks[sig[first - 1]].token, Token::Period) {
                    first -= 2;
                }
                if depth == 1
                    && matches!(toks[sig[k - 1]].token, Token::Word(_))
                    && !matches!(toks[sig[first.saturating_sub(1)]].token, Token::LParen | Token::Comma)
                {
                    let mut d = 0usize;
                    let mut end = None;
                    for m in k..sig.len() {
                        match toks[sig[m]].token {
                            Token::LParen => d += 1,
                            Token::RParen => {
                                d = d.saturating_sub(1);
                                if d == 0 {
                                    end = Some(m);
                                    break;
                                }
                            }
                            _ => {}
                        }
                    }
                    let Some(end) = end else { return Ok(toks) };
                    let using = (on + 1..lp).find(|&m| word(m).as_deref() == Some("USING")).and_then(|m| word(m + 1));
                    let tsvector_gist = gist && word(k - 1).as_deref() == Some("TSVECTOR_OPS");
                    // Only the GiST tsvector_ops class has an options support procedure among the
                    // built-in classes; btree, hash and GIN classes have none, and neither does
                    // the GiST tsquery_ops class.
                    let no_opt_am = match using.as_deref() {
                        None | Some("BTREE") | Some("HASH") | Some("GIN") => true,
                        Some("GIST") => !tsvector_gist,
                        _ => false,
                    };
                    // Extension classes with options, which PGArbor does not implement.
                    let extension_options = word(k - 1).is_some_and(|w| {
                        matches!(w.as_str(), "GIST__INT_OPS" | "GIST__INTBIG_OPS" | "GIST_TRGM_OPS" | "GIST_LTREE_OPS" | "GIST__LTREE_OPS" | "GIST_HSTORE_OPS")
                    });
                    if extension_options && end > k + 1 {
                        return Err(PgError::unimplemented("CAT-EXT-05", "options of an extension's operator class"));
                    }
                    if no_opt_am && end > k + 1 {
                        // index_opclass_options: the access method's opclass has no options support procedure.
                        if let Token::Word(w) = &toks[sig[k - 1]].token {
                            return Err(PgError::new(
                                pgarbor_common::SqlState::INVALID_PARAMETER_VALUE,
                                format!(
                                    "operator class {} has no options",
                                    if w.quote_style.is_none() { w.value.to_ascii_lowercase() } else { w.value.clone() }
                                ),
                            ));
                        }
                    }
                    if using.as_deref() == Some("BRIN") && end > k + 1 {
                        let options = opclass_option_list(&toks, &sig[k + 1..end], src)?;
                        opts.push(IndexOpclassOpts { key: key_no, options });
                        for r in remove[sig[k]..=sig[end]].iter_mut() {
                            *r = true;
                        }
                    }
                    if gist && word(k - 1).as_deref() == Some("TSVECTOR_OPS") {
                        let options = validate_tsvector_gist_options(&toks, &sig[k + 1..end], src)?;
                        opts.push(IndexOpclassOpts { key: key_no, options });
                        for r in remove[sig[k]..=sig[end]].iter_mut() {
                            *r = true;
                        }
                    }
                    k = end + 1;
                    continue;
                }
                depth += 1;
            }
            Token::RParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    break;
                }
            }
            Token::Comma if depth == 1 => key_no += 1,
            Token::Word(_) if depth == 1 && word(k).as_deref() == Some("DEFAULT") => {
                return Err(syntax_error::token_problem(&toks[sig[k]], src));
            }
            _ => {}
        }
        k += 1;
    }
    if !remove.iter().any(|r| *r) {
        return Ok(toks);
    }
    Ok(toks.into_iter().enumerate().filter(|(i, _)| !remove[*i]).map(|(_, t)| t).collect())
}

/// The `name = value` list of an operator class (`sig` holds the token indexes between the parentheses),
/// as `(name, value)` pairs. The catalog checks names and values against the class.
fn opclass_option_list(toks: &[TokenWithSpan], sig: &[usize], src: &SourceMap) -> Result<Vec<(String, String)>> {
    let bad = |m: usize| match sig.get(m) {
        Some(&i) => syntax_error::token_problem(&toks[i], src),
        None => diag::syntax_error_near(")", None),
    };
    let token = |m: usize| sig.get(m).map(|&i| &toks[i].token);
    let mut out = Vec::new();
    let mut m = 0;
    while m < sig.len() {
        let name = match token(m) {
            Some(Token::Word(w)) if w.quote_style.is_none() => w.value.to_ascii_lowercase(),
            Some(Token::Word(w)) => w.value.clone(),
            _ => return Err(bad(m)),
        };
        m += 1;
        let mut value = String::from("true");
        if matches!(token(m), Some(Token::Eq)) {
            m += 1;
            value.clear();
            if matches!(token(m), Some(Token::Minus)) {
                value.push('-');
                m += 1;
            }
            match token(m) {
                Some(Token::Number(n, _)) => value.push_str(n),
                Some(Token::SingleQuotedString(v)) => value.push_str(v),
                Some(Token::Word(w)) => value.push_str(&w.value),
                _ => return Err(bad(m)),
            }
            m += 1;
        }
        out.push((name, value));
        if m < sig.len() {
            if !matches!(token(m), Some(Token::Comma)) {
                return Err(bad(m));
            }
            m += 1;
        }
    }
    Ok(out)
}

/// The `name = value` list of a GiST `tsvector_ops` class (`sig` holds the token indexes between the
/// parentheses): only `siglen`, an integer in 1..=2024.
fn validate_tsvector_gist_options(toks: &[TokenWithSpan], sig: &[usize], src: &SourceMap) -> Result<Vec<(String, String)>> {
    let bad = |m: usize| match sig.get(m) {
        Some(&i) => syntax_error::token_problem(&toks[i], src),
        None => diag::syntax_error_near(")", None),
    };
    let mut m = 0;
    let mut given = false;
    let mut out = Vec::new();
    while m < sig.len() {
        let key = match &toks[sig[m]].token {
            Token::Word(w) => w.value.clone(),
            _ => return Err(bad(m)),
        };
        if !matches!(sig.get(m + 1).map(|&i| &toks[i].token), Some(Token::Eq)) {
            return Err(bad(m + 1));
        }
        m += 2;
        let mut text = String::new();
        if matches!(sig.get(m).map(|&i| &toks[i].token), Some(Token::Minus)) {
            text.push('-');
            m += 1;
        }
        match sig.get(m).map(|&i| &toks[i].token) {
            Some(Token::Number(n, _)) => text.push_str(n),
            Some(Token::SingleQuotedString(v)) => text.push_str(v),
            Some(Token::Word(w)) => text.push_str(&w.value),
            _ => return Err(bad(m)),
        }
        m += 1;
        if key.eq_ignore_ascii_case("siglen") {
            if std::mem::replace(&mut given, true) {
                return Err(PgError::new(
                    pgarbor_common::SqlState::INVALID_PARAMETER_VALUE,
                    "parameter \"siglen\" specified more than once",
                ));
            }
            let Ok(v) = text.trim().parse::<i64>() else {
                return Err(PgError::new(
                    pgarbor_common::SqlState::INVALID_PARAMETER_VALUE,
                    format!("invalid value for integer option \"siglen\": {text}"),
                ));
            };
            if !(1..=2024).contains(&v) {
                return Err(PgError::new(
                    pgarbor_common::SqlState::INVALID_PARAMETER_VALUE,
                    format!("value {text} out of bounds for option \"siglen\""),
                )
                .with_detail("Valid values are between \"1\" and \"2024\"."));
            }
            out.push(("siglen".to_string(), text.trim().to_string()));
        } else {
            return Err(PgError::new(
                pgarbor_common::SqlState::INVALID_PARAMETER_VALUE,
                format!("unrecognized parameter \"{key}\""),
            ));
        }
        if m < sig.len() {
            if !matches!(toks[sig[m]].token, Token::Comma) {
                return Err(bad(m));
            }
            m += 1;
        }
    }
    Ok(out)
}

/// Index of the `)` matching the `(` at `open` in `s`.
fn gs_matching_paren(s: &[TokenWithSpan], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (m, t) in s.iter().enumerate().skip(open) {
        match t.token {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(m);
                }
            }
            _ => {}
        }
    }
    None
}

/// Ranges `[a, b)` of `s[from..to]` split at the commas of nesting depth zero.
fn gs_split_commas(s: &[TokenWithSpan], from: usize, to: usize) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut depth = 0usize;
    let mut start = from;
    for m in from..to {
        match s[m].token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            Token::Comma if depth == 0 => {
                ranges.push((start, m));
                start = m + 1;
            }
            _ => {}
        }
    }
    ranges.push((start, to));
    ranges
}

/// Expand the elements of the `GROUPING SETS (...)` body `s[from..to]` into `out`: a nested
/// `GROUPING SETS (..)` contributes its own elements (gram.y `group_by_item`). Returns false when the body
/// is not of that shape (the caller keeps the tokens).
fn gs_expand(s: &[TokenWithSpan], from: usize, to: usize, out: &mut Vec<Vec<TokenWithSpan>>, changed: &mut bool) -> bool {
    let word = |k: usize| s.get(k).and_then(|t| bare_word(&t.token));
    for (a, b) in gs_split_commas(s, from, to) {
        if a >= b {
            return false;
        }
        let closes_at_end = |open: usize| gs_matching_paren(s, open) == Some(b - 1);
        let is_gs = word(a).as_deref() == Some("GROUPING")
            && word(a + 1).as_deref() == Some("SETS")
            && matches!(s.get(a + 2).map(|t| &t.token), Some(Token::LParen))
            && closes_at_end(a + 2);
        if is_gs {
            if a + 3 >= b - 1 || !gs_expand(s, a + 3, b - 1, out, changed) {
                return false;
            }
            *changed = true;
        } else {
            out.push(s[a..b].to_vec());
        }
    }
    true
}

/// `FROM ((((a JOIN b ..) JOIN c ..) JOIN d ..) JOIN e ..)`: parentheses around the left side of a join say what the
/// grammar does without them, and PG builds the same tree. sqlparser 0.63 reads every one of them as a sub-query first and
/// goes through all inside it again, so a deep nest takes time that grows with its square. They are left out here when
/// there are many. A pair is such a side when a join follows it and it holds a join itself and is not a query, whose
/// parentheses are its own (gram.y `select_with_parens`).
fn unwrap_left_joins(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    /// Nests up to this deep cost nothing to read again.
    const FEW: usize = 16;
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let is = |k: usize, token: &Token| sig.get(k).is_some_and(|&i| toks[i].token == *token);
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let mut dropped = std::collections::HashSet::new();
    let mut k = 0;
    while k < sig.len() {
        let first = k + 1;
        let deep = (is(k, &Token::Comma) || is(first, &Token::LParen) && word(k).as_deref() == Some("FROM"))
            && (first..=first + FEW).all(|j| is(j, &Token::LParen));
        if !deep {
            k += 1;
            continue;
        }
        // The pairs still open, with whether a join and a SELECT have been seen directly inside, up to the end
        // of the first one.
        let mut open: Vec<(usize, bool, bool)> = Vec::new();
        let leading = (first..sig.len()).find(|&j| !is(j, &Token::LParen)).unwrap_or(sig.len());
        k = first;
        while k < sig.len() {
            if is(k, &Token::LParen) {
                open.push((k, false, false));
            } else if is(k, &Token::RParen) {
                let Some((start, joined, query)) = open.pop() else { break };
                let join = matches!(word(k + 1).as_deref(), Some("JOIN" | "CROSS" | "INNER" | "LEFT" | "RIGHT" | "FULL" | "NATURAL"));
                if start < leading && joined && !query && join {
                    dropped.extend([sig[start], sig[k]]);
                }
                if open.is_empty() {
                    break;
                }
            } else if let Some((_, joined, query)) = open.last_mut() {
                *joined |= word(k).as_deref() == Some("JOIN");
                *query |= word(k).as_deref() == Some("SELECT");
            }
            k += 1;
        }
    }
    if dropped.is_empty() {
        return toks;
    }
    toks.into_iter().enumerate().filter(|(i, _)| !dropped.contains(i)).map(|(_, t)| t).collect()
}

/// `GROUP BY GROUPING SETS (a, GROUPING SETS (b, CUBE (c)), ROLLUP (d, e))`: sqlparser 0.63 reads only
/// plain expressions and tuples as grouping-set elements. The elements of a nested `GROUPING SETS` are put
/// into the list around it, as PostgreSQL does; a nested `CUBE` or `ROLLUP` parses as a function call, which
/// the binder reads (`binder::group`). Statements without a nested list are returned unchanged.
fn flatten_nested_grouping_sets(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let has_gs = toks.windows(1).any(|w| bare_word(&w[0].token).as_deref() == Some("SETS"));
    if !has_gs {
        return toks;
    }
    let s: Vec<TokenWithSpan> = toks.iter().filter(|t| !matches!(t.token, Token::Whitespace(_))).cloned().collect();
    let word = |k: usize| s.get(k).and_then(|t| bare_word(&t.token));
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(s.len());
    let mut changed = false;
    let mut k = 0;
    while k < s.len() {
        if word(k).as_deref() == Some("GROUPING")
            && word(k + 1).as_deref() == Some("SETS")
            && matches!(s.get(k + 2).map(|t| &t.token), Some(Token::LParen))
        {
            if let Some(close) = gs_matching_paren(&s, k + 2) {
                let mut elems: Vec<Vec<TokenWithSpan>> = Vec::new();
                let mut ch = false;
                if close > k + 3 && gs_expand(&s, k + 3, close, &mut elems, &mut ch) && ch {
                    out.extend(s[k..k + 3].iter().cloned());
                    for (i, e) in elems.into_iter().enumerate() {
                        if i > 0 {
                            out.push(TokenWithSpan::new(Token::Comma, Span::empty()));
                        }
                        out.extend(e);
                    }
                    out.push(s[close].clone());
                    k = close + 1;
                    changed = true;
                    continue;
                }
            }
        }
        out.push(s[k].clone());
        k += 1;
    }
    if changed {
        out
    } else {
        toks
    }
}

/// Window frame `EXCLUDE CURRENT ROW | GROUP | TIES | NO OTHERS` (gram.y `opt_window_exclusion_clause`).
/// sqlparser 0.63 `WindowFrame` has no exclusion field, so the clause is removed from the tokens here
/// (only directly after a frame bound, i.e. after `PRECEDING`, `FOLLOWING` or `CURRENT ROW`) and the
/// binder re-reads it from the query text (`binder::window::frame_exclusion`).
/// `COPY ... (HEADER on, FREEZE on)`: gram.y `copy_generic_opt_arg` takes `opt_boolean_or_string`,
/// which includes the reserved word `ON`; sqlparser 0.63 does not, so a bare `ON` option value is
/// replaced by the equivalent `true` (copy.c `defGetBoolean` treats both alike).
/// gram.y `OptWith` (`WITH OIDS` / `WITHOUT OIDS`, CREATE TABLE only): the legacy spellings of the storage
/// options `WITH (oids = true)` / `WITH (oids = false)`. sqlparser has neither, so the clause is rewritten
/// to the option form; the binder rejects `oids = true` (0A000) and accepts `oids = false`.
fn create_table_oids(toks: Vec<TokenWithSpan>, src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if word(0).as_deref() != Some("CREATE") {
        return Ok(toks);
    }
    let mut table_kw = 1;
    while matches!(word(table_kw).as_deref(), Some("TEMP" | "TEMPORARY" | "LOCAL" | "GLOBAL" | "UNLOGGED")) {
        table_kw += 1;
    }
    if word(table_kw).as_deref() != Some("TABLE") {
        return Ok(toks);
    }
    // (sig index of WITHOUT, value of oids)
    let mut found: Vec<(usize, bool)> = Vec::new();
    let mut depth = 0usize;
    for k in 0..sig.len() {
        match &toks[sig[k]].token {
            _ if depth == 0 && word(k).as_deref() == Some("AS") => break,
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ if depth == 0 && word(k + 1).as_deref() == Some("OIDS") => match word(k).as_deref() {
                // gram.y `OptWith` has no `WITH OIDS`: the OIDS after WITH is a syntax error there.
                Some("WITH") => {
                    let at = sig[k + 1];
                    let err = PgError::new(
                        pgarbor_common::SqlState::SYNTAX_ERROR,
                        format!("syntax error at or near \"{}\"", toks[at].token),
                    );
                    return Err(match src.char_pos(toks[at].span.start) {
                        Some(pos) => err.with_position(pos),
                        None => err,
                    });
                }
                Some("WITHOUT") => found.push((k, false)),
                _ => {}
            },
            _ => {}
        }
    }
    // A value-less `WITH (oids)` means `oids = true`, which sqlparser cannot spell.
    let bare: Vec<usize> = (2..sig.len())
        .filter(|&k| {
            word(k).as_deref() == Some("OIDS")
                && word(k - 2).as_deref() == Some("WITH")
                && toks[sig[k - 1]].token == Token::LParen
                && sig.get(k + 1).is_some_and(|&i| matches!(toks[i].token, Token::RParen | Token::Comma))
        })
        .map(|k| sig[k])
        .collect();
    if !bare.is_empty() {
        let mut out = Vec::with_capacity(toks.len() + 2 * bare.len());
        for (i, t) in toks.into_iter().enumerate() {
            let span = t.span;
            out.push(t);
            if bare.contains(&i) {
                out.push(TokenWithSpan::new(Token::Eq, span));
                out.push(TokenWithSpan::new(
                    Token::Word(Word { value: "true".to_string(), quote_style: None, keyword: Keyword::TRUE }),
                    span,
                ));
            }
        }
        return Ok(out);
    }
    if found.is_empty() {
        return Ok(toks);
    }
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len() + 4 * found.len());
    let mut next = 0usize;
    let mut i = 0usize;
    while i < toks.len() {
        if let Some(&(k, value)) = found.get(next).filter(|(k, _)| sig[*k] == i) {
            let span = toks[i].span;
            let word_tok = |s: &str, keyword: Keyword| TokenWithSpan::new(Token::Word(Word { value: s.to_string(), quote_style: None, keyword }), span);
            out.push(word_tok("WITH", Keyword::WITH));
            out.push(TokenWithSpan::new(Token::LParen, span));
            out.push(word_tok("oids", Keyword::NoKeyword));
            out.push(TokenWithSpan::new(Token::Eq, span));
            out.push(if value { word_tok("true", Keyword::TRUE) } else { word_tok("false", Keyword::FALSE) });
            out.push(TokenWithSpan::new(Token::RParen, span));
            // Skip the OIDS word that follows (the next significant token).
            let oids_at = sig[k + 1];
            i += 1;
            while i <= oids_at {
                i += 1;
            }
            next += 1;
            continue;
        }
        out.push(toks[i].clone());
        i += 1;
    }
    Ok(out)
}

/// Marker identifier that leads the items of a `GROUP BY DISTINCT` clause.
pub const GROUP_DISTINCT_MARKER: &str = "\0pgarbor group distinct\0";

/// gram.y `group_clause`: `GROUP BY set_quantifier group_by_list`, which sqlparser does not read.
/// `ALL` is the default and is dropped; `DISTINCT` becomes a leading marker item for the binder.
fn mark_group_quantifier(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let mut found: Vec<(usize, bool)> = Vec::new();
    for k in 2..sig.len() {
        let distinct = match word(k).as_deref() {
            Some("DISTINCT") => true,
            Some("ALL") => false,
            _ => continue,
        };
        // Without an item after it the clause is left for the parser to reject.
        let has_item = sig.get(k + 1).is_some_and(|&i| !matches!(toks[i].token, Token::SemiColon | Token::RParen))
            && !matches!(word(k + 1).as_deref(), Some("HAVING" | "ORDER" | "WINDOW" | "LIMIT" | "OFFSET" | "FETCH" | "FOR" | "UNION" | "INTERSECT" | "EXCEPT"));
        if has_item && word(k - 1).as_deref() == Some("BY") && word(k - 2).as_deref() == Some("GROUP") {
            found.push((sig[k], distinct));
        }
    }
    if found.is_empty() {
        return toks;
    }
    let mut out = Vec::with_capacity(toks.len() + found.len());
    for (i, t) in toks.into_iter().enumerate() {
        match found.iter().find(|(at, _)| *at == i) {
            Some((_, true)) => {
                out.push(TokenWithSpan::new(Token::make_word(GROUP_DISTINCT_MARKER, Some('"')), t.span));
                out.push(TokenWithSpan::new(Token::Comma, t.span));
            }
            Some((_, false)) => {}
            None => out.push(t),
        }
    }
    out
}

/// Name of the marker call that stands for the count of `FETCH FIRST (c_expr) ROWS WITH TIES`.
pub const FETCH_TIES_MARKER: &str = "\0pgarbor fetch with ties\0";

/// gram.y `select_fetch_first_value` is any `c_expr`, sqlparser reads only a literal. The
/// parenthesized spelling (which view definitions print) becomes `LIMIT (..)`, the count of a
/// `WITH TIES` clause inside a marker call.
fn rewrite_fetch_expression(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    // (FETCH, FIRST, open paren, close paren, last token of the clause, with ties)
    let mut found: Vec<(usize, usize, usize, usize, usize, bool)> = Vec::new();
    for k in 0..sig.len() {
        if word(k).as_deref() != Some("FETCH")
            || !matches!(word(k + 1).as_deref(), Some("FIRST" | "NEXT"))
            || !sig.get(k + 2).is_some_and(|&i| matches!(toks[i].token, Token::LParen))
        {
            continue;
        }
        let mut depth = 0usize;
        let close = (k + 2..sig.len()).find(|&j| {
            match toks[sig[j]].token {
                Token::LParen => depth += 1,
                Token::RParen => depth = depth.saturating_sub(1),
                _ => {}
            }
            depth == 0
        });
        let Some(close) = close.filter(|&c| matches!(word(c + 1).as_deref(), Some("ROW" | "ROWS"))) else { continue };
        let (end, ties) = match (word(close + 2).as_deref(), word(close + 3).as_deref()) {
            (Some("ONLY"), _) => (close + 2, false),
            (Some("WITH"), Some("TIES")) => (close + 3, true),
            _ => continue,
        };
        found.push((sig[k], sig[k + 1], sig[k + 2], sig[close], sig[end], ties));
    }
    if found.is_empty() {
        return toks;
    }
    let mut out = Vec::with_capacity(toks.len() + 2 * found.len());
    for (i, t) in toks.into_iter().enumerate() {
        let span = t.span;
        let word_token = |s: &str, keyword| {
            TokenWithSpan::new(Token::Word(Word { value: s.to_string(), quote_style: None, keyword }), span)
        };
        match found.iter().find(|f| f.0 <= i && i <= f.4) {
            None => out.push(t),
            Some(&(fetch, _, open, close, _, ties)) => {
                if i == fetch {
                    out.push(word_token("LIMIT", Keyword::LIMIT));
                } else if i >= open && i <= close {
                    if i == open && ties {
                        out.push(TokenWithSpan::new(Token::make_word(FETCH_TIES_MARKER, Some('"')), span));
                    }
                    out.push(t);
                } else if matches!(t.token, Token::Whitespace(_)) {
                    out.push(t);
                }
            }
        }
    }
    out
}

/// sqlparser reads a string literal that begins a frame bound as an INTERVAL and every UNBOUNDED as a keyword; gram.y reads any
/// `a_expr` there. The literal is put in parentheses, and UNBOUNDED before anything but PRECEDING or FOLLOWING is a name.
fn prepare_frame_offsets(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let mut wrap: Vec<usize> = Vec::new();
    // `UNBOUNDED` is only special right before PRECEDING or FOLLOWING; elsewhere it is a name.
    let mut names: Vec<usize> = Vec::new();
    for k in 0..sig.len() {
        if !matches!(word(k).as_deref(), Some("ROWS" | "RANGE" | "GROUPS")) {
            continue;
        }
        let mut depth = 0usize;
        let mut found = Vec::new();
        let mut frame = false;
        for j in k + 1..sig.len() {
            match &toks[sig[j]].token {
                Token::LParen => depth += 1,
                Token::RParen if depth == 0 => break,
                Token::RParen => depth -= 1,
                Token::SemiColon => break,
                Token::SingleQuotedString(_)
                    if depth == 0 && matches!(word(j - 1).as_deref(), Some("ROWS" | "RANGE" | "GROUPS" | "BETWEEN" | "AND")) =>
                {
                    found.push(sig[j]);
                }
                Token::Word(_)
                    if word(j).as_deref() == Some("UNBOUNDED") && !matches!(word(j + 1).as_deref(), Some("PRECEDING" | "FOLLOWING")) =>
                {
                    names.push(sig[j]);
                }
                _ => frame |= depth == 0 && matches!(word(j).as_deref(), Some("PRECEDING" | "FOLLOWING")),
            }
        }
        if frame {
            wrap.extend(found);
        }
    }
    if wrap.is_empty() && names.is_empty() {
        return toks;
    }
    let mut out = Vec::with_capacity(toks.len() + 2 * wrap.len());
    for (i, mut t) in toks.into_iter().enumerate() {
        if let (Token::Word(w), true) = (&mut t.token, names.contains(&i)) {
            w.keyword = Keyword::NoKeyword;
        }
        let span = t.span;
        let wrapped = wrap.contains(&i);
        if wrapped {
            out.push(TokenWithSpan::new(Token::LParen, span));
        }
        out.push(t);
        if wrapped {
            out.push(TokenWithSpan::new(Token::RParen, span));
        }
    }
    out
}

fn strip_frame_exclusion(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let mut remove = vec![false; toks.len()];
    let mut any = false;
    for k in 1..sig.len() {
        if word(k).as_deref() != Some("EXCLUDE") {
            continue;
        }
        if !matches!(word(k - 1).as_deref(), Some("PRECEDING" | "FOLLOWING" | "ROW")) {
            continue;
        }
        let len = match (word(k + 1).as_deref(), word(k + 2).as_deref()) {
            (Some("CURRENT"), Some("ROW")) | (Some("NO"), Some("OTHERS")) => 3,
            (Some("GROUP" | "TIES"), _) => 2,
            _ => continue,
        };
        for r in remove[sig[k]..=sig[k + len - 1]].iter_mut() {
            *r = true;
        }
        any = true;
    }
    if !any {
        return toks;
    }
    toks.into_iter().enumerate().filter(|(i, _)| !remove[*i]).map(|(_, t)| t).collect()
}

fn is_concurrent_index_drop(tokens: &[TokenWithSpan]) -> bool {
    let mut words = tokens.iter().filter(|t| !matches!(t.token, Token::Whitespace(_)));
    ["DROP", "INDEX", "CONCURRENTLY"].iter().all(|word| {
        matches!(words.next().map(|t| &t.token), Some(Token::Word(w)) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(word))
    })
}

/// `DROP INDEX CONCURRENTLY [IF EXISTS] name`: sqlparser 0.63 has no `CONCURRENTLY` here. The keyword is
/// removed (the drop itself is the same operation). PG's `DropCommand` rejects the multi-name and
/// `CASCADE` forms with 0A000, which is raised here from the tokens.
/// gram.y `IndexStmt`: the name is optional only without `IF NOT EXISTS`, so `CREATE [UNIQUE] INDEX
/// [CONCURRENTLY] IF NOT EXISTS ON ...` is a syntax error at `ON`. sqlparser reads `ON` as the index name
/// in that form and reports a later token, so the error is raised here at the `ON` token.
fn index_if_not_exists_needs_name(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
    let sig: Vec<&TokenWithSpan> = toks.iter().filter(|t| !matches!(t.token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|t| bare_word(&t.token));
    if word(0).as_deref() != Some("CREATE") {
        return Ok(());
    }
    let mut k = 1;
    if word(k).as_deref() == Some("UNIQUE") {
        k += 1;
    }
    if word(k).as_deref() != Some("INDEX") {
        return Ok(());
    }
    k += 1;
    if word(k).as_deref() == Some("CONCURRENTLY") {
        k += 1;
    }
    let if_not_exists = word(k).as_deref() == Some("IF")
        && word(k + 1).as_deref() == Some("NOT")
        && word(k + 2).as_deref() == Some("EXISTS");
    if !if_not_exists {
        return Ok(());
    }
    k += 3;
    match sig.get(k) {
        Some(on) if word(k).as_deref() == Some("ON") => {
            Err(syntax_error::token_problem(on, src))
        }
        _ => Ok(()),
    }
}

fn strip_drop_index_concurrently(toks: Vec<TokenWithSpan>) -> Result<Vec<TokenWithSpan>> {
    if !is_concurrent_index_drop(&toks) {
        return Ok(toks);
    }
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let mut depth = 0usize;
    for &i in &sig[3..] {
        match &toks[i].token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            Token::Comma if depth == 0 => {
                return Err(PgError::new(
                    pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED,
                    "DROP INDEX CONCURRENTLY does not support dropping multiple objects",
                ));
            }
            _ => {}
        }
        if depth == 0 && bare_word(&toks[i].token).as_deref() == Some("CASCADE") {
            return Err(PgError::new(
                pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED,
                "DROP INDEX CONCURRENTLY does not support CASCADE",
            ));
        }
    }
    let at = sig[2];
    Ok(toks.into_iter().enumerate().filter(|(i, _)| *i != at).map(|(_, t)| t).collect())
}

/// Marker `SET` parameter names that stand for the `COST n`, `ROWS n` and `[NOT] LEAKPROOF` attributes of
/// `CREATE FUNCTION` (names contain a NUL, which PostgreSQL identifiers cannot). sqlparser 0.63 has no AST
/// for them, so [`function_cost_attrs`] rewrites each into `SET "<marker>" TO <number>` and the binder
/// (`ddl_function::take_attr_markers`) takes them out of `set_params` again.
pub const FN_ATTR_COST: &str = "\0pgarbor function attribute cost";
pub const FN_ATTR_ROWS: &str = "\0pgarbor function attribute rows";
pub const FN_ATTR_LEAKPROOF: &str = "\0pgarbor function attribute leakproof";

/// `CREATE [OR REPLACE] FUNCTION|PROCEDURE name (args) .. COST n | ROWS n | [NOT] LEAKPROOF ..`: see
/// [`FN_ATTR_COST`]. Only the attribute words between the argument list and the body (`BEGIN`/`RETURN`)
/// are looked at; `LEAKPROOF` becomes `1` and `NOT LEAKPROOF` `0`.
fn function_cost_attrs(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if word(0).as_deref() != Some("CREATE") {
        return toks;
    }
    let mut k = 1;
    if word(k).as_deref() == Some("OR") && word(k + 1).as_deref() == Some("REPLACE") {
        k += 2;
    }
    if !matches!(word(k).as_deref(), Some("FUNCTION" | "PROCEDURE")) {
        return toks;
    }
    let Some(open) = (k..sig.len()).find(|&m| matches!(toks[sig[m]].token, Token::LParen)) else { return toks };
    let mut depth = 0usize;
    let mut close = None;
    for m in open..sig.len() {
        match toks[sig[m]].token {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    close = Some(m);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(close) = close else { return toks };
    let mut replace: Vec<(usize, Vec<Token>)> = Vec::new();
    let mut remove: Vec<usize> = Vec::new();
    let mut depth = 0usize;
    let mut m = close + 1;
    while m < sig.len() {
        let t = &toks[sig[m]].token;
        match t {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth == 0 {
            match word(m).as_deref() {
                Some("BEGIN" | "RETURN") => break,
                Some(w @ ("COST" | "ROWS")) => {
                    if let Some(Token::Number(n, _)) = sig.get(m + 1).map(|&i| &toks[i].token) {
                        let marker = if w == "COST" { FN_ATTR_COST } else { FN_ATTR_ROWS };
                        replace.push((sig[m], marker_set(marker, Token::Number(n.clone(), false))));
                        remove.push(sig[m + 1]);
                        m += 1;
                    }
                }
                Some("LEAKPROOF") => {
                    let negated = m > close + 1 && word(m - 1).as_deref() == Some("NOT");
                    if negated {
                        remove.push(sig[m - 1]);
                    }
                    let flag = Token::Number(if negated { "0" } else { "1" }.to_string(), false);
                    replace.push((sig[m], marker_set(FN_ATTR_LEAKPROOF, flag)));
                }
                _ => {}
            }
        }
        m += 1;
    }
    if replace.is_empty() {
        return toks;
    }
    let mut out = Vec::with_capacity(toks.len() + replace.len() * 3);
    for (i, t) in toks.into_iter().enumerate() {
        if remove.contains(&i) {
            continue;
        }
        match replace.iter().find(|(at, _)| *at == i) {
            Some((_, new)) => out.extend(new.iter().map(|n| TokenWithSpan::new(n.clone(), t.span))),
            None => out.push(t),
        }
    }
    out
}

/// `SET "<marker>" TO <value>` as tokens.
fn marker_set(marker: &str, value: Token) -> Vec<Token> {
    let kw = |s: &str, keyword: Keyword| Token::Word(Word { value: s.to_string(), quote_style: None, keyword });
    vec![
        kw("SET", Keyword::SET),
        Token::Word(Word { value: marker.to_string(), quote_style: Some('"'), keyword: Keyword::NoKeyword }),
        kw("TO", Keyword::TO),
        value,
    ]
}

/// `INTERVAL (p) 'str'` (gram.y `ConstInterval '(' Iconst ')' Sconst`, a cast of the constant):
/// sqlparser drops the precision, so the tokens become `CAST('str' AS INTERVAL (p))`.
fn interval_precision_literals(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let starts: Vec<usize> = sig
        .windows(5)
        .filter(|w| {
            bare_word(&toks[w[0]].token).as_deref() == Some("INTERVAL")
                && matches!(toks[w[1]].token, Token::LParen)
                && matches!(toks[w[2]].token, Token::Number(..))
                && matches!(toks[w[3]].token, Token::RParen)
                && matches!(
                    toks[w[4]].token,
                    Token::SingleQuotedString(_) | Token::EscapedStringLiteral(_) | Token::DollarQuotedString(_)
                )
        })
        .map(|w| w[0])
        .collect();
    if starts.is_empty() {
        return toks;
    }
    let kw = |s: &str, keyword: Keyword| Token::Word(Word { value: s.to_string(), quote_style: None, keyword });
    let mut out = Vec::with_capacity(toks.len() + 8 * starts.len());
    let mut i = 0;
    while i < toks.len() {
        if !starts.contains(&i) {
            out.push(toks[i].clone());
            i += 1;
            continue;
        }
        let Some(at) = sig.iter().position(|&s| s == i) else { return toks };
        let value = sig[at + 4];
        let (head, literal) = (toks[i].span, toks[value].span);
        let space = TokenWithSpan::new(Token::Whitespace(Whitespace::Space), literal);
        out.push(TokenWithSpan::new(kw("CAST", Keyword::CAST), head));
        out.push(TokenWithSpan::new(Token::LParen, head));
        out.push(toks[value].clone());
        out.push(space.clone());
        out.push(TokenWithSpan::new(kw("AS", Keyword::AS), literal));
        out.push(space);
        out.extend_from_slice(&toks[i..value]);
        out.push(TokenWithSpan::new(Token::RParen, literal));
        i = value + 1;
    }
    out
}

/// `CREATE OPERATOR op (.., SORT1 = x, SORT2 = x, LTCMP = x, GTCMP = x, ..)`: the obsolete sort options
/// (gram.y accepts any `def_elem` name; `DefineOperator` ignores these four except that they imply
/// `MERGES`) are not in sqlparser 0.63's option list. They are removed from the tokens so the statement
/// parses and reaches the support check like any other `CREATE OPERATOR`.
fn strip_legacy_operator_options(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if word(0).as_deref() != Some("CREATE") || word(1).as_deref() != Some("OPERATOR") {
        return toks;
    }
    if matches!(word(2).as_deref(), Some("CLASS" | "FAMILY")) {
        return toks;
    }
    let Some(open) = (2..sig.len()).find(|&k| matches!(toks[sig[k]].token, Token::LParen)) else { return toks };
    // Elements of the option list: (first, last) sig positions, split at depth-1 commas.
    let mut elements: Vec<(usize, usize)> = Vec::new();
    let mut depth = 0usize;
    let mut first = open + 1;
    for k in open..sig.len() {
        match toks[sig[k]].token {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    if k > first {
                        elements.push((first, k - 1));
                    }
                    break;
                }
            }
            Token::Comma if depth == 1 => {
                if k > first {
                    elements.push((first, k - 1));
                }
                first = k + 1;
            }
            _ => {}
        }
    }
    // Also dropped: any other attribute name. `DefineOperator` only warns `operator attribute "x" not
    // recognized` for those (the statement is 0A000 here anyway), while sqlparser rejects them.
    let strippable = |w: Option<&str>| {
        w.is_some_and(|w| {
            !matches!(
                w,
                "FUNCTION" | "PROCEDURE" | "LEFTARG" | "RIGHTARG" | "COMMUTATOR" | "NEGATOR" | "RESTRICT" | "JOIN" | "HASHES" | "MERGES"
            )
        })
    };
    let mut remove: Vec<usize> = Vec::new();
    let kept = elements
        .iter()
        .filter(|(s, _)| !strippable(word(*s).as_deref()))
        .count();
    if kept == elements.len() || kept == 0 {
        return toks;
    }
    for (n, (s, e)) in elements.iter().enumerate() {
        if strippable(word(*s).as_deref()) {
            remove.extend((*s..=*e).map(|k| sig[k]));
            // The comma before the element when a kept element precedes it, else the one after it.
            let kept_before = elements[..n]
                .iter()
                .any(|(bs, _)| !strippable(word(*bs).as_deref()));
            if kept_before {
                remove.push(sig[*s - 1]);
            } else if n + 1 < elements.len() {
                remove.push(sig[*e + 1]);
            }
        }
    }
    toks.into_iter().enumerate().filter(|(i, _)| !remove.contains(i)).map(|(_, t)| t).collect()
}

/// Prefix of the synthetic type name that stands for a `rel.col%TYPE` reference (gram.y `GenericType` with
/// `'%' TYPE_P`). sqlparser 0.63 cannot read the reference, so [`pct_type_refs`] turns it into one quoted
/// identifier `<PCT_TYPE_MARKER><part>\u{1}<part>...` and `binder::types::resolve_data_type` resolves it.
pub const PCT_TYPE_MARKER: &str = "\0pgarbor pct type ";

/// `CREATE FUNCTION|PROCEDURE` parameter and return types written `name.name[.name]%TYPE`: see
/// [`PCT_TYPE_MARKER`]. Unquoted parts are lower-cased like identifiers; quoted parts keep their text.
pub(crate) fn pct_type_refs(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if word(0).as_deref() != Some("CREATE") {
        return toks;
    }
    let mut k = 1;
    if word(k).as_deref() == Some("OR") && word(k + 1).as_deref() == Some("REPLACE") {
        k += 2;
    }
    if !matches!(word(k).as_deref(), Some("FUNCTION" | "PROCEDURE")) {
        return toks;
    }
    // (first raw index, last raw index, replacement token)
    let mut repl: Vec<(usize, usize, TokenWithSpan)> = Vec::new();
    for m in 1..sig.len().saturating_sub(1) {
        if !matches!(toks[sig[m]].token, Token::Mod) || word(m + 1).as_deref() != Some("TYPE") {
            continue;
        }
        // Walk back over `word (. word)*`.
        let mut parts: Vec<String> = Vec::new();
        let mut start = m;
        let mut p = m;
        loop {
            let Some(Token::Word(w)) = p.checked_sub(1).and_then(|q| sig.get(q)).map(|&i| &toks[i].token) else { break };
            parts.push(if w.quote_style.is_some() { w.value.clone() } else { w.value.to_ascii_lowercase() });
            start = p - 1;
            p -= 1;
            if p >= 1 && matches!(toks[sig[p - 1]].token, Token::Period) {
                p -= 1;
            } else {
                break;
            }
        }
        if parts.len() < 2 {
            continue;
        }
        parts.reverse();
        let word = Word { value: format!("{PCT_TYPE_MARKER}{}", parts.join("\u{1}")), quote_style: Some('"'), keyword: Keyword::NoKeyword };
        let span = Span::new(toks[sig[start]].span.start, toks[sig[m + 1]].span.end);
        repl.push((sig[start], sig[m + 1], TokenWithSpan::new(Token::Word(word), span)));
    }
    if repl.is_empty() {
        return toks;
    }
    let mut out = Vec::with_capacity(toks.len());
    for (i, t) in toks.into_iter().enumerate() {
        if let Some((_, _, new)) = repl.iter().find(|(a, _, _)| *a == i) {
            out.push(new.clone());
        } else if !repl.iter().any(|(a, b, _)| i > *a && i <= *b) {
            out.push(t);
        }
    }
    out
}

/// Name of the marker function that carries the `COLLATE` clause of `ALTER COLUMN ... TYPE`.
pub const ALTER_TYPE_COLLATE_MARKER: &str = "\0pgarbor type collate";

/// `ALTER TABLE ... ALTER [COLUMN] c [SET DATA] TYPE t COLLATE name [USING e]`: sqlparser has no
/// place for the collation, so it moves into `USING "<marker>"(name [, e])`, which
/// `binder::ddl_alter` unwraps.
fn alter_column_type_collation(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> =
        (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_) | Token::EOF)).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let kind = |k: usize| sig.get(k).map(|&i| &toks[i].token);
    if word(0).as_deref() != Some("ALTER") || word(1).as_deref() != Some("TABLE") {
        return toks;
    }
    // The end of the action holding position `k`: a comma or semicolon outside parentheses and
    // brackets, or `stop`.
    let action_end = |mut k: usize, stop: Option<&str>| {
        let mut depth = 0i32;
        while let Some(t) = kind(k) {
            match t {
                Token::LParen | Token::LBracket => depth += 1,
                Token::RParen | Token::RBracket => depth -= 1,
                Token::Comma | Token::SemiColon if depth == 0 => break,
                _ if depth == 0 && stop.is_some() && word(k).as_deref() == stop => break,
                _ => {}
            }
            k += 1;
        }
        k
    };
    // Raw token ranges to drop and raw positions to insert tokens before.
    let mut drop: Vec<(usize, usize)> = Vec::new();
    // A token that keeps a span of its own says where it was written; the others take that of their place.
    let mut insert: Vec<(usize, Vec<(Token, Option<Span>)>)> = Vec::new();
    let mut k = 2;
    while k < sig.len() {
        if word(k).as_deref() != Some("ALTER") {
            k += 1;
            continue;
        }
        let mut t = k + 1;
        if word(t).as_deref() == Some("COLUMN") {
            t += 1;
        }
        t += 1;
        if word(t).as_deref() == Some("SET") && word(t + 1).as_deref() == Some("DATA") {
            t += 2;
        }
        if word(t).as_deref() != Some("TYPE") {
            k += 1;
            continue;
        }
        let head_end = action_end(t + 1, Some("USING"));
        let mut depth = 0i32;
        let collate = (t + 1..head_end).find(|&c| {
            match kind(c) {
                Some(Token::LParen) => depth += 1,
                Some(Token::RParen) => depth -= 1,
                _ => {}
            }
            depth == 0 && word(c).as_deref() == Some("COLLATE")
        });
        let end = action_end(t + 1, None);
        if let Some(c) = collate.filter(|&c| c + 1 < head_end) {
            let name: Vec<(Token, Option<Span>)> =
                (c + 1..head_end).filter_map(|n| sig.get(n).map(|&i| (toks[i].token.clone(), Some(toks[i].span)))).collect();
            drop.push((sig[c], sig[head_end - 1]));
            let space = Token::Whitespace(sqlparser::tokenizer::Whitespace::Space);
            let marker = Token::Word(Word {
                value: ALTER_TYPE_COLLATE_MARKER.to_string(),
                quote_style: Some('"'),
                keyword: Keyword::NoKeyword,
            });
            let mut open = vec![(marker, None), (Token::LParen, None)];
            open.extend(name);
            let has_using = word(head_end).as_deref() == Some("USING") && head_end + 1 < end;
            let at = sig.get(end).copied().unwrap_or_else(|| sig[end - 1] + 1);
            if has_using {
                open.push((Token::Comma, None));
                open.insert(0, (space, None));
                insert.push((sig[head_end] + 1, open));
                insert.push((at, vec![(Token::RParen, None)]));
            } else {
                open.splice(0..0, [(space.clone(), None), (Token::make_keyword("USING"), None), (space, None)]);
                open.push((Token::RParen, None));
                insert.push((at, open));
            }
        }
        k = end.max(k + 1);
    }
    if insert.is_empty() {
        return toks;
    }
    let mut out = Vec::with_capacity(toks.len() + 8);
    for i in 0..=toks.len() {
        let span = toks.get(i).or_else(|| toks.last()).map(|t| t.span).unwrap_or_else(Span::empty);
        for (_, new) in insert.iter().filter(|(at, _)| *at == i) {
            out.extend(new.iter().map(|(t, own)| TokenWithSpan::new(t.clone(), own.unwrap_or(span))));
        }
        if let Some(t) = toks.get(i) {
            if !drop.iter().any(|(a, b)| i >= *a && i <= *b) {
                out.push(t.clone());
            }
        }
    }
    out
}

/// gram.y `CREATE ... RECURSIVE VIEW qualified_name '(' columnList ')' AS`: a recursive view written
/// without its column list fails with a syntax error at the `AS` that follows the name.
fn recursive_view_needs_columns(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
    let sig: Vec<usize> =
        (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_) | Token::EOF)).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let kind = |k: usize| sig.get(k).map(|&i| &toks[i].token);
    if word(0).as_deref() != Some("CREATE") {
        return Ok(());
    }
    let mut r = 1;
    while matches!(word(r).as_deref(), Some("OR" | "REPLACE" | "TEMP" | "TEMPORARY" | "UNLOGGED" | "LOCAL" | "GLOBAL")) {
        r += 1;
    }
    if word(r).as_deref() != Some("RECURSIVE") || word(r + 1).as_deref() != Some("VIEW") {
        return Ok(());
    }
    // qualified_name: word ('.' word)*
    let mut k = r + 2;
    if !matches!(kind(k), Some(Token::Word(_))) {
        return Ok(());
    }
    k += 1;
    while matches!(kind(k), Some(Token::Period)) && matches!(kind(k + 1), Some(Token::Word(_))) {
        k += 2;
    }
    if word(k).as_deref() == Some("AS") {
        return Err(syntax_error::token_problem(&toks[sig[k]], src));
    }
    Ok(())
}

/// `CREATE [OR REPLACE] [TEMP] RECURSIVE VIEW v (cols) [WITH (..)] AS query` is
/// `CREATE VIEW v (cols) AS WITH RECURSIVE v (cols) AS (query) SELECT cols FROM v` (gram.y
/// `makeRecursiveViewSelect`; the CTE and the final `FROM` use the unqualified view name). sqlparser 0.63
/// has no `RECURSIVE VIEW`, so the tokens are rewritten. `toks` ends with EOF (kept last). A chunk that is
/// not a well-formed recursive view comes back unchanged.
fn recursive_view(toks: &[TokenWithSpan]) -> Option<Vec<TokenWithSpan>> {
    let sig: Vec<usize> =
        (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_) | Token::EOF)).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if word(0).as_deref() != Some("CREATE") {
        return None;
    }
    let mut r = 1;
    while matches!(word(r).as_deref(), Some("OR" | "REPLACE" | "TEMP" | "TEMPORARY" | "UNLOGGED" | "LOCAL" | "GLOBAL")) {
        r += 1;
    }
    if word(r).as_deref() != Some("RECURSIVE") || word(r + 1).as_deref() != Some("VIEW") {
        return None;
    }
    // Name: words and periods up to the column list.
    let mut k = r + 2;
    let mut name_last = None;
    while k < sig.len() && matches!(toks[sig[k]].token, Token::Word(_) | Token::Period) {
        if matches!(toks[sig[k]].token, Token::Word(_)) {
            name_last = Some(k);
        }
        k += 1;
    }
    let Some(name_last) = name_last else { return None };
    if !matches!(sig.get(k).map(|&i| &toks[i].token), Some(Token::LParen)) {
        return None;
    }
    let cols_open = k;
    let mut depth = 0usize;
    let mut cols_close = None;
    while k < sig.len() {
        match toks[sig[k]].token {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    cols_close = Some(k);
                    break;
                }
            }
            _ => {}
        }
        k += 1;
    }
    let Some(cols_close) = cols_close else { return None };
    // Optional `WITH (reloptions)`, then AS.
    let mut a = cols_close + 1;
    if word(a).as_deref() == Some("WITH") && matches!(sig.get(a + 1).map(|&i| &toks[i].token), Some(Token::LParen)) {
        let mut d = 0usize;
        a += 1;
        while a < sig.len() {
            match toks[sig[a]].token {
                Token::LParen => d += 1,
                Token::RParen => {
                    d = d.saturating_sub(1);
                    if d == 0 {
                        break;
                    }
                }
                _ => {}
            }
            a += 1;
        }
        a += 1;
    }
    if word(a).as_deref() != Some("AS") || a + 1 >= sig.len() {
        return None;
    }
    let span = toks[sig[a]].span;
    let tk = |t: Token| TokenWithSpan::new(t, span);
    let kw = |s: &str, keyword: Keyword| tk(Token::Word(Word { value: s.to_string(), quote_style: None, keyword }));
    let name = toks[sig[name_last]].clone();
    let cols: Vec<TokenWithSpan> = (cols_open..=cols_close).map(|k| toks[sig[k]].clone()).collect();
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len() + 2 * cols.len() + 12);
    let as_at = sig[a];
    for (i, t) in toks.iter().enumerate() {
        if i == sig[r] {
            continue;
        }
        if matches!(t.token, Token::EOF) {
            // Close the CTE and add the final SELECT.
            out.push(tk(Token::RParen));
            out.push(kw("SELECT", Keyword::SELECT));
            out.extend(cols[1..cols.len() - 1].iter().cloned());
            out.push(kw("FROM", Keyword::FROM));
            out.push(name.clone());
        }
        out.push(t.clone());
        if i == as_at {
            out.push(kw("WITH", Keyword::WITH));
            out.push(kw("RECURSIVE", Keyword::RECURSIVE));
            out.push(name.clone());
            out.extend(cols.iter().cloned());
            out.push(kw("AS", Keyword::AS));
            out.push(tk(Token::LParen));
        }
    }
    Some(out)
}

/// Utility statements whose string constants sqlparser 0.63 reads with `parse_literal_string`, which
/// rejects `$$text$$`. gram.y takes any `Sconst` there, dollar-quoted included, so the token becomes a
/// plain string token with the same value: the text of `COMMENT ON .. IS`, every constant of
/// `CREATE TYPE` / `ALTER TYPE` (enum labels, as node-pg-migrate writes them) and of `SET`.
/// Statements with function bodies are left alone.
fn utility_dollar_text(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token)).unwrap_or_default();
    let (comment, every) = match (word(0).as_str(), word(1).as_str()) {
        ("COMMENT", _) => (true, false),
        ("SET", _) | ("CREATE" | "ALTER", "TYPE") => (false, true),
        _ => return toks,
    };
    let is_follows: Vec<bool> = (0..sig.len()).map(|k| k > 0 && word(k - 1) == "IS").collect();
    let mut toks = toks;
    for (k, &i) in sig.iter().enumerate() {
        if !(every || comment && is_follows[k]) {
            continue;
        }
        let value = match &toks[i].token {
            Token::DollarQuotedString(d) => d.value.clone(),
            _ => continue,
        };
        toks[i].token = Token::SingleQuotedString(value);
    }
    toks
}

/// Uppercased value of an unquoted word token, `None` for every other token.
/// sqlparser 0.63 keeps the `PUBLIC` grantee kind for the grantees after it, so `TO PUBLIC, r` fails to
/// parse. A `PUBLIC` followed by a comma in a grantee list is read as the name `"public"`, which
/// means the same to PostgreSQL.
fn public_before_grantees(mut toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let (mut start, mut acl, mut grantees) = (true, false, false);
    for (k, &i) in sig.iter().enumerate() {
        let word = bare_word(&toks[i].token);
        if start {
            acl = matches!(word.as_deref(), Some("GRANT" | "REVOKE" | "ALTER"));
            grantees = false;
        }
        start = matches!(toks[i].token, Token::SemiColon);
        if matches!(word.as_deref(), Some("TO" | "FROM")) {
            grantees = acl;
        } else if grantees
            && word.as_deref() == Some("PUBLIC")
            && matches!(sig.get(k + 1).map(|&n| &toks[n].token), Some(Token::Comma))
        {
            if let Token::Word(w) = &mut toks[i].token {
                w.value = "public".to_string();
                w.quote_style = Some('"');
                w.keyword = sqlparser::keywords::Keyword::NoKeyword;
            }
        }
    }
    toks
}

pub(crate) fn bare_word(t: &Token) -> Option<String> {
    match t {
        Token::Word(w) if w.quote_style.is_none() => Some(w.value.to_ascii_uppercase()),
        _ => None,
    }
}

/// PostgreSQL accepts a signed constant as the length of `bit` and `varbit`, then rejects it with
/// 22023 `length for type bit must be at least 1`. sqlparser 0.63 takes only an unsigned one, so a
/// negative length becomes 0, which the type rejects with the same error. A schema-qualified name before
/// `(-1)` may also call a function, so it is rewritten only where [`names_a_type`] says it is a type.
fn mark_negative_bit_length(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut out = toks.to_vec();
    for (i, t) in toks.iter().enumerate() {
        if !matches!(bare_word(&t.token).as_deref(), Some("BIT" | "VARBIT" | "VARYING")) {
            continue;
        }
        let before = toks[..i].iter().rposition(|t| !matches!(t.token, Token::Whitespace(_)));
        let qualifier = before.filter(|&j| toks[j].token == Token::Period);
        let mut previous = i;
        let is_bit = loop {
            if bare_word(&toks[i].token).as_deref() != Some("VARYING") {
                break true;
            }
            let Some(j) = previous.checked_sub(1) else { break false };
            previous = j;
            if !matches!(toks[j].token, Token::Whitespace(_)) {
                break bare_word(&toks[j].token).as_deref() == Some("BIT");
            }
        };
        let Some(open) = next_significant(toks, i + 1).filter(|&j| is_bit && toks[j].token == Token::LParen) else {
            continue;
        };
        let Some(minus) = next_significant(toks, open + 1).filter(|&j| toks[j].token == Token::Minus) else {
            continue;
        };
        let Some(number) = next_significant(toks, minus + 1)
            .filter(|&j| matches!(&toks[j].token, Token::Number(n, _) if n.parse::<i32>().is_ok()))
        else {
            continue;
        };
        let close = next_significant(toks, number + 1).filter(|&j| toks[j].token == Token::RParen);
        if close.is_some_and(|close| qualifier.is_none_or(|period| names_a_type(toks, period, close))) {
            out[minus].token = Token::Whitespace(sqlparser::tokenizer::Whitespace::Space);
            out[number].token = Token::Number("0".to_string(), false);
        }
    }
    out
}

/// Is the qualified name whose last `.` is at `period`, with modifiers closing at `close`, written as a
/// type: after `::`, `AS`, `TYPE`, `RETURNS` or `SETOF`, after the name of a column or parameter, or
/// before the string of a typed literal?
fn names_a_type(toks: &[TokenWithSpan], period: usize, close: usize) -> bool {
    if next_significant(toks, close + 1).is_some_and(|j| matches!(toks[j].token, Token::SingleQuotedString(_))) {
        return true;
    }
    let mut before = toks[..period].iter().rev().filter(|t| !matches!(t.token, Token::Whitespace(_))).map(|t| &t.token);
    // Step back over `schema` and any further `database.` qualifiers.
    let mut previous = loop {
        before.next();
        match before.next() {
            Some(Token::Period) => continue,
            other => break other,
        }
    };
    if previous == Some(&Token::DoubleColon) {
        return true;
    }
    let Some(Token::Word(name)) = previous.take() else { return false };
    if name.quote_style.is_none() {
        if matches!(name.value.to_ascii_uppercase().as_str(), "AS" | "TYPE" | "RETURNS" | "SETOF") {
            return true;
        }
        if crate::strict_check::is_reserved(&name.value.to_ascii_lowercase()) {
            return false;
        }
    }
    match before.next() {
        Some(Token::LParen | Token::Comma) => true,
        Some(t) => matches!(bare_word(t).as_deref(), Some("ADD" | "COLUMN" | "EXISTS")),
        None => false,
    }
}

/// Name of the marker argument that stands for a `VARIADIC` call argument (PG `func_arg_expr`
/// after `VARIADIC`). sqlparser 0.63 has no `VARIADIC expr` argument form, so [`mark_variadic_args`]
/// rewrites the keyword into a synthetic named argument: a synthetic identifier containing a NUL,
/// which PostgreSQL identifiers cannot contain. The binder recognizes it and clears it
/// (`expr_func::variadic_call`).
pub const VARIADIC_MARKER: &str = "\0pgarbor variadic";

/// Name of the call that wraps the lower bound of `x BETWEEN SYMMETRIC low AND high` (PG `a_expr BETWEEN SYMMETRIC
/// b_expr AND a_expr`). sqlparser 0.63 has no SYMMETRIC flag, so [`mark_between_symmetric`] drops the keyword and
/// wraps the lower bound in `"<marker>"(low)`; `expr_ops::bind_between` unwraps it and builds the symmetric
/// expansion. The name holds a NUL, which no PostgreSQL identifier can.
pub const SYMMETRIC_MARKER: &str = "\0pgarbor symmetric";

/// Name of the marker that stands for an unnamed `CREATE PROCEDURE` parameter (PG accepts
/// `CREATE PROCEDURE p(integer)`, while sqlparser's `ProcedureParam` always has a name). Inserted by
/// [`unnamed_procedure_params`] with the same technique as [`VARIADIC_MARKER`]; the binder maps it
/// back to an empty parameter name (`ddl_function::create_procedure`).
pub const UNNAMED_PARAM_MARKER: &str = "\0pgarbor unnamed";

/// `COLLATION FOR (expr)` (PG gram.y `COLLATION FOR '(' a_expr ')'`) is parsed as the call `pg_collation_for(expr)`:
/// sqlparser has no such form. The two keywords become one function name here, and the binder recognizes the
/// name (`expr_func::bind_special_function`).
fn collation_for_as_function(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let mut out = toks.to_vec();
    let mut drop = vec![false; toks.len()];
    for k in 0..sig.len().saturating_sub(2) {
        let (a, b, c) = (sig[k], sig[k + 1], sig[k + 2]);
        if bare_word(&toks[a].token).as_deref() == Some("COLLATION")
            && bare_word(&toks[b].token).as_deref() == Some("FOR")
            && matches!(toks[c].token, Token::LParen)
        {
            out[a] = TokenWithSpan::new(Token::make_word("pg_collation_for", None), toks[a].span);
            for d in drop.iter_mut().take(b + 1).skip(a + 1) {
                *d = true;
            }
        }
    }
    out.into_iter().zip(drop).filter(|(_, d)| !d).map(|(t, _)| t).collect()
}

/// `ALTER FUNCTION|PROCEDURE|ROUTINE ... PARALLEL <word>`: the PG grammar takes any identifier and
/// `interpret_func_parallel` rejects it (42601 `parameter "parallel" must be SAFE, RESTRICTED, or UNSAFE`,
/// no position), whereas sqlparser fails with a syntax error at the word.
fn alter_function_parallel_value(toks: &[TokenWithSpan]) -> Result<()> {
    let sig: Vec<&Token> =
        toks.iter().map(|t| &t.token).filter(|t| !matches!(t, Token::Whitespace(_))).collect();
    let is_alter = matches!(
        (sig.first().and_then(|t| bare_word(t)), sig.get(1).and_then(|t| bare_word(t))),
        (Some(a), Some(o)) if a == "ALTER" && matches!(o.as_str(), "FUNCTION" | "PROCEDURE" | "ROUTINE")
    );
    if !is_alter {
        return Ok(());
    }
    // Skip the name and argument list: actions start after the matching close parenthesis.
    let mut depth = 0usize;
    let mut i = 2;
    while i < sig.len() {
        match sig[i] {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            t if depth == 0 && i > 2 && bare_word(t).as_deref() == Some("PARALLEL") => {
                if let Some(Token::Word(w)) = sig.get(i + 1) {
                    if w.quote_style.is_none()
                        && !matches!(w.value.to_ascii_uppercase().as_str(), "SAFE" | "RESTRICTED" | "UNSAFE")
                    {
                        return Err(PgError::new(
                            pgarbor_common::SqlState::SYNTAX_ERROR,
                            "parameter \"parallel\" must be SAFE, RESTRICTED, or UNSAFE",
                        ));
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    Ok(())
}

/// `ALTER PROCEDURE` and `ALTER ROUTINE` are parsed as `ALTER FUNCTION` (sqlparser has no procedure or
/// routine form): the keyword is rewritten here, and the binder recognizes the form from the statement
/// text ([`is_alter_procedure_text`], [`is_alter_routine_text`]).
fn alter_procedure_as_function(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut out = toks.to_vec();
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    if let [a, b, ..] = sig.as_slice() {
        let object = bare_word(&toks[*b].token);
        if bare_word(&toks[*a].token).as_deref() == Some("ALTER") && matches!(object.as_deref(), Some("PROCEDURE" | "ROUTINE")) {
            out[*b] = TokenWithSpan::new(Token::make_keyword("FUNCTION"), toks[*b].span);
        }
    }
    out
}

/// `CREATE [OR REPLACE] PROCEDURE` is parsed as `CREATE [OR REPLACE] FUNCTION`. sqlparser's own
/// `CREATE PROCEDURE` is the T-SQL form (a statement-block body); PostgreSQL's procedure takes the function
/// grammar (`AS 'text'`, `AS $$..$$`, `LANGUAGE`, `SECURITY`). The binder recognizes the form from the
/// statement text ([`is_create_procedure_text`]) and creates a procedure.
fn create_procedure_as_function(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut out = toks.to_vec();
    let words: Vec<(usize, String)> = (0..toks.len()).filter_map(|i| bare_word(&toks[i].token).map(|w| (i, w))).take(4).collect();
    let names: Vec<&str> = words.iter().map(|(_, w)| w.as_str()).collect();
    let at = match names.as_slice() {
        ["CREATE", "PROCEDURE", ..] => words[1].0,
        ["CREATE", "OR", "REPLACE", "PROCEDURE", ..] => words[3].0,
        _ => return out,
    };
    out[at] = TokenWithSpan::new(Token::make_keyword("FUNCTION"), toks[at].span);
    out
}

/// Does this statement text start with `CREATE [OR REPLACE] PROCEDURE` (the first unquoted words)? The binder
/// uses it, because the AST is `CREATE FUNCTION` for both forms (see [`create_procedure_as_function`]).
pub fn is_create_procedure_text(text: &str) -> bool {
    let dialect = PostgreSqlDialect {};
    let Ok(toks) = Tokenizer::new(&dialect, text).tokenize() else {
        return false;
    };
    let words: Vec<String> = toks
        .iter()
        .filter_map(|t| match t {
            Token::Word(w) if w.quote_style.is_none() => Some(w.value.to_ascii_uppercase()),
            _ => None,
        })
        .take(4)
        .collect();
    let names: Vec<&str> = words.iter().map(String::as_str).collect();
    matches!(names.as_slice(), ["CREATE", "PROCEDURE", ..] | ["CREATE", "OR", "REPLACE", "PROCEDURE", ..])
}

/// `LANGUAGE 'name'` (PG `NonReservedWord_or_Sconst`) in `CREATE [OR REPLACE] FUNCTION|PROCEDURE` becomes a
/// double-quoted name, so the language is matched exactly as written (`'SQL'` is not `sql`). sqlparser reads
/// the `LANGUAGE` item as an identifier only.
fn quoted_language_as_identifier(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let head: Vec<String> = toks.iter().filter_map(|t| bare_word(&t.token)).take(4).collect();
    let head_refs: Vec<&str> = head.iter().map(String::as_str).collect();
    if !is_function_header(&head_refs) {
        return toks.to_vec();
    }
    let mut out = Vec::with_capacity(toks.len());
    let mut after_language = false;
    for t in toks {
        match &t.token {
            Token::Whitespace(_) => {
                out.push(t.clone());
                continue;
            }
            Token::SingleQuotedString(name) if after_language => {
                let word = Word { value: name.clone(), quote_style: Some('"'), keyword: Keyword::NoKeyword };
                out.push(TokenWithSpan::new(Token::Word(word), t.span));
            }
            _ => out.push(t.clone()),
        }
        after_language = bare_word(&t.token).as_deref() == Some("LANGUAGE");
    }
    out
}

/// Index of the `BEGIN` of a `BEGIN ATOMIC` body of `CREATE [OR REPLACE] FUNCTION|PROCEDURE` (the SQL-standard
/// body). sqlparser 0.63 has no such body, so the caller reports it as 0A000 (SQL-37), not a syntax error.
fn begin_atomic_body(toks: &[TokenWithSpan]) -> Option<usize> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let head: Vec<String> = sig.iter().filter_map(|&i| bare_word(&toks[i].token)).take(4).collect();
    let head_refs: Vec<&str> = head.iter().map(String::as_str).collect();
    if !is_function_header(&head_refs) {
        return None;
    }
    sig.windows(2)
        .find(|w| bare_word(&toks[w[0]].token).as_deref() == Some("BEGIN") && bare_word(&toks[w[1]].token).as_deref() == Some("ATOMIC"))
        .map(|w| w[0])
}

/// `DROP ROUTINE` is parsed as `DROP FUNCTION` (sqlparser has no ROUTINE form for DROP): the keyword is
/// rewritten here, and the binder recognizes the form from the statement text ([`is_drop_routine_text`]).
fn drop_routine_as_function(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut out = toks.to_vec();
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    if let [a, b, ..] = sig.as_slice() {
        if bare_word(&toks[*a].token).as_deref() == Some("DROP") && bare_word(&toks[*b].token).as_deref() == Some("ROUTINE") {
            out[*b] = TokenWithSpan::new(Token::make_keyword("FUNCTION"), toks[*b].span);
        }
    }
    out
}

/// Joins the operator name of `CREATE|ALTER|DROP OPERATOR` into one word token.
///
/// PostgreSQL's lexer reads a run of operator characters as ONE operator (`===`, `====`), but
/// sqlparser splits such a run into several tokens (`==` then `=`), and its operator-name parser
/// takes exactly one token. In these statements, a run of directly adjacent operator tokens that
/// follows `OPERATOR`, `IF EXISTS`, or `COMMUTATOR =` / `NEGATOR =` (PG `any_operator`, `all_Op`)
/// becomes one word token whose text is the operator name. Any other statement is returned unchanged,
/// so an expression such as `x = -1` is never touched.
fn merge_operator_names(toks: Vec<TokenWithSpan>, src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
    let mut sig = toks.iter().filter(|t| !matches!(t.token, Token::Whitespace(_)));
    let is_operator_ddl = matches!(sig.next().and_then(|t| bare_word(&t.token)).as_deref(), Some("CREATE" | "ALTER" | "DROP"))
        && matches!(sig.next().and_then(|t| bare_word(&t.token)).as_deref(), Some("OPERATOR"));
    if !is_operator_ddl {
        return Ok(toks);
    }
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        if operator_symbol(&toks[i], src) && operator_name_follows(&out) {
            let mut end = i + 1;
            while end < toks.len() && operator_symbol(&toks[end], src) && toks[end].span.start == toks[end - 1].span.end {
                end += 1;
            }
            let (start_byte, _) = token_bytes(src, &toks[i].span)?;
            let (_, end_byte) = token_bytes(src, &toks[end - 1].span)?;
            let name = src.slice(start_byte, end_byte);
            let span = Span::new(toks[i].span.start, toks[end - 1].span.end);
            out.push(TokenWithSpan::new(Token::make_word(name, None), span));
            i = end;
        } else {
            out.push(toks[i].clone());
            i += 1;
        }
    }
    Ok(out)
}

/// Is this token made only of operator characters (`=`, `==`, `<>`, `!`, `->`, ...)?
fn operator_symbol(t: &TokenWithSpan, src: &SourceMap) -> bool {
    match token_bytes(src, &t.span) {
        Ok((s, e)) => {
            let text = src.slice(s, e);
            !text.is_empty() && text.chars().all(|c| "+-*/<>=~!@#%^&|`?".contains(c))
        }
        Err(_) => false,
    }
}

/// Does an operator name start at the next token, given the tokens already emitted? True after
/// `OPERATOR`, after `EXISTS` (`DROP OPERATOR IF EXISTS`), and after `=` in `COMMUTATOR = ` or
/// `NEGATOR = `.
fn operator_name_follows(out: &[TokenWithSpan]) -> bool {
    let mut sig = out.iter().rev().filter(|t| !matches!(t.token, Token::Whitespace(_)));
    match sig.next() {
        Some(last) if matches!(last.token, Token::Eq) => {
            matches!(sig.next().and_then(|t| bare_word(&t.token)).as_deref(), Some("COMMUTATOR" | "NEGATOR"))
        }
        Some(last) => matches!(bare_word(&last.token).as_deref(), Some("OPERATOR" | "EXISTS")),
        None => false,
    }
}

/// `NOT EXISTS (...) IS NULL` is `NOT (EXISTS (...) IS NULL)`: every operator but `AND` and `OR` binds tighter
/// than `NOT` (gram.y). sqlparser takes `NOT EXISTS (...)` as one operand, so an `EXISTS` with such an operator
/// behind it goes in parentheses, which hide it from that rule.
fn not_before_exists(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let word = |i: usize| bare_word(&toks[i].token);
    let significant: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let mut groups = Vec::new();
    for (at, w) in significant.windows(3).enumerate() {
        let exists = word(w[1]).as_deref() == Some("EXISTS") && matches!(toks[w[2]].token, Token::LParen);
        if !exists || word(w[0]).as_deref() != Some("NOT") {
            continue;
        }
        // `IF NOT EXISTS` is no expression.
        if at > 0 && word(significant[at - 1]).as_deref() == Some("IF") {
            continue;
        }
        let Some(close) = closing_paren(&toks, w[2]) else { continue };
        let operator = match next_significant(&toks, close + 1).map(|next| (&toks[next].token, word(next))) {
            Some((Token::Word(_), Some(next))) => matches!(
                next.as_str(),
                "IS" | "ISNULL" | "NOTNULL" | "NOT" | "IN" | "LIKE" | "ILIKE" | "SIMILAR" | "BETWEEN" | "COLLATE" | "AT"
                    | "OPERATOR"
            ),
            Some((Token::Word(_), None) | (Token::EOF | Token::RParen | Token::RBracket | Token::Comma, _)) => false,
            Some((Token::SemiColon | Token::Colon, _)) | None => false,
            Some(_) => true,
        };
        if operator {
            groups.push((w[1], close));
        }
    }
    in_parens(toks, &groups)
}

/// `toks` with a pair of parentheses around the tokens from the first to the second index of each group.
fn in_parens(toks: Vec<TokenWithSpan>, groups: &[(usize, usize)]) -> Vec<TokenWithSpan> {
    if groups.is_empty() {
        return toks;
    }
    let mut out = Vec::with_capacity(toks.len() + 2 * groups.len());
    for (i, t) in toks.into_iter().enumerate() {
        let span = t.span;
        out.extend(groups.iter().filter(|g| g.0 == i).map(|_| synth(Token::LParen, span)));
        out.push(t);
        out.extend(groups.iter().filter(|g| g.1 == i).map(|_| synth(Token::RParen, span)));
    }
    out
}

/// An element of `CUBE`, `ROLLUP` or `GROUPING SETS` that begins with a parenthesis but goes on after it,
/// `ROLLUP ((a) + 1)`, or that is a sub-select goes in parentheses: sqlparser reads the first ones as the
/// list of the element's expressions.
fn grouping_elements_in_parens(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let mut groups = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        if !matches!(bare_word(&t.token).as_deref(), Some("CUBE" | "ROLLUP" | "SETS")) {
            continue;
        }
        let Some(open) = next_significant(&toks, i + 1).filter(|&k| matches!(toks[k].token, Token::LParen)) else { continue };
        let Some(close) = closing_paren(&toks, open) else { continue };
        for (from, to) in gs_split_commas(&toks, open + 1, close) {
            let Some(first) = next_significant(&toks, from).filter(|&k| k < to) else { continue };
            let last = (first..to).rfind(|&k| !matches!(toks[k].token, Token::Whitespace(_)));
            if let (Token::LParen, Some(last)) = (&toks[first].token, last) {
                let select = next_significant(&toks, first + 1).and_then(|k| bare_word(&toks[k].token));
                let select = matches!(select.as_deref(), Some("SELECT" | "WITH" | "VALUES" | "TABLE"));
                if select || closing_paren(&toks, first).is_some_and(|end| end != last) {
                    groups.push((first, last));
                }
            }
        }
    }
    in_parens(toks, &groups)
}

/// `(VALUES ...)` written where an expression is expected is a subquery (gram.y `select_with_parens`),
/// which sqlparser reads as a call of a function `values`. It becomes `(SELECT * FROM (VALUES ...) AS
/// "*VALUES*")`, which returns the same columns. Only positions that cannot start a FROM item are rewritten.
fn values_subqueries(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let word = |i: usize, w: &str| bare_word(&toks[i].token).as_deref() == Some(w);
    let significant: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    // The matching `)` of every `(`, and the parentheses to rewrite, all indexed by token: a statement
    // may hold thousands of these subqueries.
    let mut close_of = vec![None; toks.len()];
    let mut unclosed = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        match t.token {
            Token::LParen => unclosed.push(i),
            Token::RParen => {
                if let Some(open) = unclosed.pop() {
                    close_of[open] = Some(i);
                }
            }
            _ => {}
        }
    }
    let mut opens = vec![false; toks.len()];
    let mut closes = vec![false; toks.len()];
    let mut rewrites = 0usize;
    for w in significant.windows(4) {
        let (before, open, first, row) = (w[0], w[1], w[2], w[3]);
        let expression_position = matches!(
            toks[before].token,
            Token::Eq | Token::Neq | Token::Lt | Token::Gt | Token::LtEq | Token::GtEq | Token::Plus | Token::Minus
        ) || ["SELECT", "LIMIT", "OFFSET", "WHERE", "THEN", "ELSE"].iter().any(|k| word(before, k));
        // Without a row, `values` is a column name.
        let values = word(first, "VALUES") && matches!(toks[row].token, Token::LParen);
        if !expression_position || !matches!(toks[open].token, Token::LParen) || !values {
            continue;
        }
        if let Some(close) = close_of[open] {
            opens[open] = true;
            closes[close] = true;
            rewrites += 1;
        }
    }
    if rewrites == 0 {
        return toks;
    }
    let mut out = Vec::with_capacity(toks.len() + rewrites * 16);
    for (i, t) in toks.iter().enumerate() {
        let span = t.span;
        let at = |token| TokenWithSpan::new(token, span);
        let space = || at(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space));
        if closes[i] {
            out.extend([at(Token::RParen), space(), at(Token::make_keyword("AS")), space()]);
            out.push(at(Token::make_word("*VALUES*", Some('"'))));
        }
        out.push(t.clone());
        if opens[i] {
            out.extend([at(Token::make_keyword("SELECT")), space(), at(Token::Mul), space()]);
            out.extend([at(Token::make_keyword("FROM")), space(), at(Token::LParen)]);
        }
    }
    out
}

/// `SET [LOCAL | SESSION] ROLE { TO | = } value` assigns the `role` parameter like any other (PG
/// `generic_set`), while sqlparser only reads `SET ROLE name | NONE`: the word is quoted so that it parses
/// as a parameter name.
fn set_role_as_parameter(mut toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let mut found = Vec::new();
    for k in 0..sig.len() {
        let starts = k == 0 || toks[sig[k - 1]].token == Token::SemiColon;
        if !starts || word(k).as_deref() != Some("SET") {
            continue;
        }
        let role = k + if matches!(word(k + 1).as_deref(), Some("LOCAL" | "SESSION")) { 2 } else { 1 };
        let assigns = sig.get(role + 1).is_some_and(|&i| toks[i].token == Token::Eq)
            || word(role + 1).as_deref() == Some("TO");
        if word(role).as_deref() == Some("ROLE") && assigns {
            found.push(sig[role]);
        }
    }
    for i in found {
        toks[i].token = Token::make_word("role", Some('"'));
    }
    toks
}

/// Spells the operator runs that PostgreSQL's lexer reads as one operator (`===`, `!==`, `=!`).
///
/// sqlparser's tokenizer special-cases `=` and `!`, so a run that starts with them splits into
/// several tokens (`==` then `=`, `!=` then `=`). Outside operator DDL (see [`merge_operator_names`]):
/// * a split run after an operand (`flag === true`, `x !== y`) becomes one `Token::CustomBinaryOperator`,
///   which the binder resolves by name;
/// * a split run inside `OPERATOR( ... )` (`OPERATOR(schema.===)`) becomes one word, like a name part.
///
/// Runs that sqlparser already reads as one token, runs with `+`, `-`, `*` or `/` (PostgreSQL trims a
/// trailing `+`/`-` from a multi-character operator, so `x=-1` keeps its meaning), and runs that do not
/// follow an operand are left unchanged, so their errors stay as before.
fn spell_operator_runs(toks: Vec<TokenWithSpan>, src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut in_operator_paren = false;
    let mut i = 0;
    while i < toks.len() {
        if operator_symbol(&toks[i], src) {
            // The run of adjacent operator-character tokens, re-lexed with PG's rules (amendment
            // pgarbor-sql-05): every PG operator piece becomes one token.
            let mut end = i + 1;
            while end < toks.len() && operator_symbol(&toks[end], src) && toks[end].span.start == toks[end - 1].span.end {
                end += 1;
            }
            let (start_byte, _) = token_bytes(src, &toks[i].span)?;
            let (_, end_byte) = token_bytes(src, &toks[end - 1].span)?;
            let full = src.slice(start_byte, end_byte).to_string();
            // sqlparser may glue a trailing comment to an operator (`<>/**/1`): the comment ends the
            // operator and is dropped like whitespace.
            let comment_at = [full.find("--"), full.find("/*")].into_iter().flatten().min();
            let run = match comment_at {
                Some(c) if c > 0 && (full[c..].starts_with("--") || full.ends_with("*/")) => full[..c].to_string(),
                _ => full.clone(),
            };
            let pieces = pg_operator_pieces(&run);
            let aligned = pieces.len() == end - i
                && pieces.iter().zip(&toks[i..end]).all(|((a, b), t)| {
                    token_bytes(src, &t.span).map(|(s, e)| s - start_byte == *a && e - start_byte == *b).unwrap_or(false)
                });
            // sqlparser's own `<=>` is MySQL's operator; PostgreSQL has only an ordinary operator of that name.
            if aligned && !matches!(toks[i].token, Token::CustomBinaryOperator(_) | Token::Spaceship) && end - i == 1 {
                // A plain single token: nothing to re-spell.
            } else if run.is_empty() || run.contains("--") || run.contains("/*") {
                // Comment starts are the tokenizer's business.
            } else {
                for (a, b) in &pieces {
                    let piece = &run[*a..*b];
                    let span = Span::new(shift(toks[i].span.start, *a), shift(toks[i].span.start, *b));
                    let token = if in_operator_paren {
                        Token::make_word(piece, None)
                    } else if follows_operand(&out) {
                        single_operator_token(piece).unwrap_or_else(|| Token::CustomBinaryOperator(piece.to_string()))
                    } else if NATIVE_PREFIX_OPERATORS.contains(&piece) || operator_name_follows(&out) {
                        single_operator_token(piece).unwrap_or_else(|| Token::CustomBinaryOperator(piece.to_string()))
                    } else {
                        // A user prefix operator: a plain `-` stands in for it; the binder reads the name
                        // from the source text (`binder::expr::custom_prefix_operator`).
                        Token::Minus
                    };
                    out.push(TokenWithSpan::new(token, span));
                }
                i = end;
                continue;
            }
        }
        match &toks[i].token {
            Token::LParen if last_significant(&out).and_then(bare_word).as_deref() == Some("OPERATOR") => {
                in_operator_paren = true;
            }
            Token::RParen => in_operator_paren = false,
            _ => {}
        }
        out.push(toks[i].clone());
        i += 1;
    }
    Ok(out)
}

/// PG scan.l `{operator}` applied repeatedly to a run of operator characters: byte ranges of the
/// operators lexed from it (a multi-character operator without any of `~!@#^&|`?%` loses trailing
/// `+`/`-` characters, which start the next operator).
fn pg_operator_pieces(run: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start = 0usize;
    while start < run.len() {
        let rest = &run[start..];
        let mut len = rest.len();
        if len > 1 && !rest.chars().any(|c| "~!@#^&|`?%".contains(c)) {
            while len > 1 && (rest.as_bytes()[len - 1] == b'+' || rest.as_bytes()[len - 1] == b'-') {
                len -= 1;
            }
        }
        out.push((start, start + len));
        start += len;
    }
    out
}

/// A location `bytes` ASCII characters to the right.
fn shift(loc: sqlparser::tokenizer::Location, bytes: usize) -> sqlparser::tokenizer::Location {
    sqlparser::tokenizer::Location { line: loc.line, column: loc.column + bytes as u64 }
}

/// The token sqlparser produces for an operator spelled alone, when it is a single token.
fn single_operator_token(piece: &str) -> Option<Token> {
    let dialect = PostgreSqlDialect {};
    let toks = Tokenizer::new(&dialect, piece).tokenize().ok()?;
    match toks.as_slice() {
        [t] if *t != Token::Spaceship => Some(t.clone()),
        _ => None,
    }
}

/// Reject parameter placeholders (`$1`, ...) in positions where PostgreSQL's `SET`, `RESET`,
/// `SHOW`, and `ALTER DATABASE|ROLE|USER ... SET` grammars forbid them, preserving exact PG 18.7
/// `42601 syntax error at or near "$n"` and the token's position.
fn reject_set_placeholder(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
    let sig: Vec<usize> = (0..toks.len())
        .filter(|&i| !matches!(toks[i].token, Token::Whitespace(_) | Token::EOF))
        .collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let is_placeholder = |k: usize| matches!(sig.get(k).map(|&i| &toks[i].token), Some(Token::Placeholder(_)));
    let err = |k: usize| syntax_error::token_problem(&toks[sig[k]], src);

    match word(0).as_deref() {
        Some("RESET" | "SHOW") => {
            if is_placeholder(1) {
                return Err(err(1));
            }
        }
        Some("SET") => {
            let mut k = 1;
            if matches!(word(k).as_deref(), Some("LOCAL" | "SESSION")) {
                k += 1;
            }
            if word(k).as_deref() == Some("TIME") && word(k + 1).as_deref() == Some("ZONE") {
                let mut v = k + 2;
                if matches!(sig.get(v).map(|&i| &toks[i].token), Some(Token::Plus | Token::Minus)) {
                    v += 1;
                }
                if is_placeholder(v) {
                    return Err(err(v));
                }
            }
            if word(k).as_deref() == Some("SESSION") && word(k + 1).as_deref() == Some("AUTHORIZATION")
                && is_placeholder(k + 2)
            {
                return Err(err(k + 2));
            }
            if word(k).as_deref() == Some("ROLE") && is_placeholder(k + 1) {
                return Err(err(k + 1));
            }
            if matches!(word(k).as_deref(), Some("NAMES" | "SCHEMA")) && is_placeholder(k + 1) {
                return Err(err(k + 1));
            }
            if word(k).as_deref() == Some("XML") && word(k + 1).as_deref() == Some("OPTION")
                && is_placeholder(k + 2)
            {
                return Err(err(k + 2));
            }
            if word(k).as_deref() == Some("CONSTRAINTS") {
                for j in (k + 1)..sig.len() {
                    if is_placeholder(j)
                        && (matches!(word(j - 1).as_deref(), Some("ALL"))
                            || matches!(sig.get(j - 1).map(|&i| &toks[i].token), Some(Token::Comma | Token::Word(_))))
                    {
                        return Err(err(j));
                    }
                }
            }
            // Check generic `SET var { = | TO } val [, val ...]`, plus `TRANSACTION ISOLATION LEVEL $n`.
            let mut in_value_list = false;
            for j in k..sig.len() {
                let prev = sig[j - 1];
                let prev_word = bare_word(&toks[prev].token);
                let is_assign = matches!(toks[prev].token, Token::Eq)
                    || prev_word.as_deref() == Some("TO");
                if is_assign {
                    in_value_list = true;
                    if is_placeholder(j) {
                        return Err(err(j));
                    }
                } else if in_value_list && matches!(toks[prev].token, Token::Comma) && is_placeholder(j) {
                    return Err(err(j));
                } else if prev_word.as_deref() == Some("LEVEL") && is_placeholder(j) {
                    return Err(err(j));
                } else if matches!(toks[prev].token, Token::SemiColon) {
                    in_value_list = false;
                }
            }
        }
        Some("ALTER") if matches!(word(1).as_deref(), Some("DATABASE" | "ROLE" | "USER")) => {
            if let Some(set_k) = (2..sig.len()).find(|&j| word(j).as_deref() == Some("SET")) {
                let mut in_value_list = false;
                for j in (set_k + 1)..sig.len() {
                    let prev = sig[j - 1];
                    let is_assign = matches!(toks[prev].token, Token::Eq)
                        || bare_word(&toks[prev].token).as_deref() == Some("TO");
                    if is_assign {
                        in_value_list = true;
                        if is_placeholder(j) {
                            return Err(err(j));
                        }
                    } else if in_value_list && matches!(toks[prev].token, Token::Comma) && is_placeholder(j) {
                        return Err(err(j));
                    }
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// PostgreSQL 18.7 rejects unquoted `FORMAT json` (any case) in `COPY` generic option lists with
/// `42601 syntax error at or near "FORMAT"` (preserving the exact casing of the `FORMAT` token) at
/// that token's position. Quoted forms (`FORMAT "json"`, `FORMAT 'json'`, `"format" json`,
/// `FORMAT (json)`) still fall through to `binder::copy` (`22023 COPY format ... not recognized`).
fn reject_copy_format_json(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
    let sig: Vec<usize> = (0..toks.len())
        .filter(|&i| !matches!(toks[i].token, Token::Whitespace(_) | Token::EOF))
        .collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if word(0).as_deref() != Some("COPY") {
        return Ok(());
    }
    let mut k = 1;
    if word(k).as_deref() == Some("BINARY") {
        k += 1;
    }
    // Skip query source `(...)` or `qualified_name [(cols)]`.
    if matches!(sig.get(k).map(|&i| &toks[i].token), Some(Token::LParen)) {
        let mut depth = 0usize;
        while let Some(&idx) = sig.get(k) {
            match toks[idx].token {
                Token::LParen => depth += 1,
                Token::RParen => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        k += 1;
                        break;
                    }
                }
                _ => {}
            }
            k += 1;
        }
    } else {
        if !matches!(sig.get(k).map(|&i| &toks[i].token), Some(Token::Word(_))) {
            return Ok(());
        }
        k += 1;
        while matches!(sig.get(k).map(|&i| &toks[i].token), Some(Token::Period)) {
            k += 2;
        }
        if matches!(sig.get(k).map(|&i| &toks[i].token), Some(Token::LParen)) {
            let mut depth = 0usize;
            while let Some(&idx) = sig.get(k) {
                match toks[idx].token {
                    Token::LParen => depth += 1,
                    Token::RParen => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            k += 1;
                            break;
                        }
                    }
                    _ => {}
                }
                k += 1;
            }
        }
    }
    if !matches!(word(k).as_deref(), Some("FROM" | "TO")) {
        return Ok(());
    }
    k += 1;
    if word(k).as_deref() == Some("PROGRAM") {
        k += 1;
    }
    // Skip target (`STDIN` / `STDOUT` / string literal).
    if k >= sig.len() {
        return Ok(());
    }
    k += 1;
    if word(k).as_deref() == Some("WITH") {
        k += 1;
    }
    if !matches!(sig.get(k).map(|&i| &toks[i].token), Some(Token::LParen)) {
        return Ok(());
    }
    // Walk top-level options inside `(...)`.
    k += 1;
    let mut depth = 1usize;
    let mut at_option_start = true;
    while k < sig.len() && depth > 0 {
        let tok = &toks[sig[k]];
        match tok.token {
            Token::LParen => {
                depth += 1;
                at_option_start = false;
            }
            Token::RParen => {
                depth -= 1;
                at_option_start = false;
            }
            Token::Comma if depth == 1 => {
                at_option_start = true;
            }
            _ if depth == 1 && at_option_start => {
                if word(k).as_deref() == Some("FORMAT") && word(k + 1).as_deref() == Some("JSON") {
                    return Err(syntax_error::token_problem(tok, src));
                }
                at_option_start = false;
            }
            _ => {
                at_option_start = false;
            }
        }
        k += 1;
    }
    Ok(())
}

/// Tokens PostgreSQL's scanner rejects or splits differently wherever they stand: a zero-length delimited
/// identifier, and `$` that starts neither a parameter (`$1`) nor a dollar quote.
fn lexical_problem(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
    for t in toks {
        match &t.token {
            Token::Word(w) if w.quote_style == Some('"') && w.value.is_empty() => {
                return Err(syntax_error::token_problem(t, src));
            }
            Token::Placeholder(p) if p.strip_prefix('$').is_some_and(|n| !n.starts_with(|c: char| c.is_ascii_digit())) => {
                return Err(diag::syntax_error_near("$", src.char_pos(t.span.start)));
            }
            _ => {}
        }
    }
    Ok(())
}

/// `DEALLOCATE PREPARE` alone names the prepared statement "prepare" (gram.y `DEALLOCATE name`); sqlparser
/// always reads the word as the optional keyword.
fn deallocate_prepare_name(mut toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).take(3).collect();
    if let [first, name, end] = sig[..] {
        let word = |i: usize| bare_word(&toks[i].token);
        if word(first).as_deref() == Some("DEALLOCATE")
            && word(name).as_deref() == Some("PREPARE")
            && matches!(toks[end].token, Token::EOF)
        {
            let word = Word { value: "prepare".into(), quote_style: Some('"'), keyword: Keyword::NoKeyword };
            toks[name].token = Token::Word(word);
        }
    }
    toks
}

/// `U&"..."` and `U&'...'` (scan.l `xui`, `xus`): a delimited identifier or string with Unicode escapes
/// (`\XXXX`, `\+XXXXXX`, the escape character doubled for itself), optionally followed by `UESCAPE 'c'` to
/// change the escape character. sqlparser tokenizes only the string form, so the identifier arrives as `U`,
/// `&`, and a quoted word. The run becomes one quoted word, or one plain string, holding the decoded text.
fn unicode_escapes(toks: Vec<TokenWithSpan>, src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        let is_u = matches!(&toks[i].token, Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case("u"));
        let adjacent = |a: usize, b: usize| toks[a].span.end == toks[b].span.start;
        let is_string = matches!(toks[i].token, Token::UnicodeStringLiteral(_));
        let is_identifier = is_u
            && i + 2 < toks.len()
            && matches!(toks[i + 1].token, Token::Ampersand)
            && matches!(&toks[i + 2].token, Token::Word(w) if w.quote_style == Some('"'))
            && adjacent(i, i + 1)
            && adjacent(i + 1, i + 2);
        if !is_string && !is_identifier {
            out.push(toks[i].clone());
            i += 1;
            continue;
        }
        let body_at = if is_string { i } else { i + 2 };
        let mut last = body_at;
        let mut escape = '\\';
        let uescape = next_significant(&toks, last + 1)
            .filter(|&k| bare_word(&toks[k].token).as_deref() == Some("UESCAPE"))
            .and_then(|k| next_significant(&toks, k + 1));
        if let Some(q) = uescape {
            let Token::SingleQuotedString(text) = &toks[q].token else {
                let (from, to) = token_bytes(src, &toks[q].span)?;
                let msg = "UESCAPE must be followed by a simple string literal";
                return Err(diag::unterminated(msg, src.slice(from, to), src.char_pos(toks[q].span.start)));
            };
            let mut chars = text.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) if !c.is_ascii_hexdigit() && !c.is_whitespace() && !matches!(c, '+' | '\'' | '"') => {
                    escape = c;
                    last = q;
                }
                _ => {
                    let (from, to) = token_bytes(src, &toks[q].span)?;
                    let msg = "invalid Unicode escape character";
                    return Err(diag::unterminated(msg, src.slice(from, to), src.char_pos(toks[q].span.start)));
                }
            }
        }
        let (start, end) = token_bytes(src, &toks[body_at].span)?;
        let raw = src.slice(start, end);
        let quote = if is_string { '\'' } else { '"' };
        let open = raw.find(quote).map_or(0, |at| at + 1);
        let continued = is_string.then(|| crate::binder::literal::quoted_segments(raw, open.saturating_sub(1), false)).flatten();
        // PostgreSQL decodes the token text, in which a doubled quote is already one character, and
        // reports offsets in that text.
        let body = continued.map_or_else(|| raw.get(open..raw.len().saturating_sub(1)).unwrap_or_default().to_string(), |parts| parts.concat());
        let body = body.replace([quote, quote].iter().collect::<String>().as_str(), &quote.to_string());
        let text = decode_unicode_escapes(&body, escape, src.encoding())
            .map_err(|(error, at)| diag::with_position(error, Some(src.pos_of_byte(start + open + at))))?;
        let token = if is_string {
            Token::SingleQuotedString(text)
        } else {
            Token::Word(Word { value: text, quote_style: Some('"'), keyword: Keyword::NoKeyword })
        };
        out.push(TokenWithSpan::new(token, Span::new(toks[i].span.start, toks[last].span.end)));
        i = last + 1;
    }
    Ok(out)
}

const INVALID_UNICODE_ESCAPE: &str = "invalid Unicode escape";

/// Decode the escapes of the text of a `U&` literal (surrogate pairs combine into one character). An error
/// carries the byte offset PostgreSQL reports: the escape itself, or the place where the second half of a
/// surrogate pair is missing.
fn decode_unicode_escapes(body: &str, escape: char, encoding: i32) -> std::result::Result<String, (PgError, usize)> {
    const PAIR: &str = "invalid Unicode surrogate pair";
    const VALUE: &str = "invalid Unicode escape value";
    let chars: Vec<(usize, char)> = body.char_indices().collect();
    let hex = |from: usize, n: usize| -> Option<u32> {
        chars.get(from..from + n)?.iter().try_fold(0u32, |v, (_, c)| Some(v * 16 + c.to_digit(16)?))
    };
    let mut out = String::with_capacity(body.len());
    let mut high: Option<u32> = None;
    let mut i = 0;
    while i < chars.len() {
        let (at, c) = chars[i];
        let doubled = c == escape && chars.get(i + 1).is_some_and(|&(_, next)| next == c);
        if c != escape || doubled {
            if high.is_some() {
                return Err((diag::syntax(PAIR, None), at));
            }
            out.push(c);
            i += if doubled { 2 } else { 1 };
            continue;
        }
        let long = chars.get(i + 1).is_some_and(|&(_, next)| next == '+');
        let (from, n) = if long { (i + 2, 6) } else { (i + 1, 4) };
        let code = hex(from, n).ok_or_else(|| {
            let hint = "Unicode escapes must be \\XXXX or \\+XXXXXX.";
            (diag::syntax(INVALID_UNICODE_ESCAPE, None).with_hint(hint), at)
        })?;
        if code == 0 || code > 0x10FFFF {
            return Err((diag::syntax(VALUE, None), at));
        }
        i = from + n;
        let code = match (high.take(), code) {
            (Some(h), 0xDC00..=0xDFFF) => 0x10000 + ((h - 0xD800) << 10) + (code - 0xDC00),
            (Some(_), _) | (None, 0xDC00..=0xDFFF) => return Err((diag::syntax(PAIR, None), at)),
            (None, 0xD800..=0xDBFF) => {
                high = Some(code);
                continue;
            }
            (None, _) => code,
        };
        let c = char::from_u32(code).ok_or_else(|| (diag::syntax(VALUE, None), at))?;
        out.push(unicode_to_server(encoding, c).map_err(|e| (e, at))?);
    }
    match high {
        Some(_) => Err((diag::syntax(PAIR, None), body.len())),
        None => Ok(out),
    }
}

/// `name := value` (gram.y `param_name COLON_EQUALS a_expr`, the pre-9.5 named-argument notation) means
/// `name => value`; sqlparser rejects `:=` in PostgreSQL call arguments.
fn legacy_named_arguments(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    for t in toks {
        if matches!(t.token, Token::Assignment) && matches!(last_significant(&out), Some(Token::Word(_))) {
            out.push(TokenWithSpan::new(Token::RArrow, t.span));
        } else {
            out.push(t);
        }
    }
    out
}

/// PostgreSQL's subscript `[ a_expr ]` takes any expression, but sqlparser reads a subscript with a
/// precedence floor at the PostgreSQL "other operator" level, so such an operator ends the subscript
/// early: `x[3 OPERATOR(pg_catalog.-) 1]` and `x[1 | 0]` were syntax errors. A bracket that follows an
/// operand, holds such an operator at its top level and no top-level comma or colon is wrapped in
/// parentheses, which parses to the same expression.
fn parenthesize_operator_subscripts(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        if matches!(toks[i].token, Token::LBracket) && follows_operand(&out) {
            if let Some((close, has_operator)) = scan_subscript(&toks, i) {
                if has_operator {
                    out.push(toks[i].clone());
                    out.push(TokenWithSpan::wrap(Token::LParen));
                    out.extend(toks[i + 1..close].iter().cloned());
                    out.push(TokenWithSpan::wrap(Token::RParen));
                    out.push(toks[close].clone());
                    i = close + 1;
                    continue;
                }
            }
        }
        out.push(toks[i].clone());
        i += 1;
    }
    out
}

/// The index of the `]` that closes the bracket at `toks[open]`, and whether the bracket holds an
/// operator of PostgreSQL's other-operator level at its top level. None for a top-level comma or
/// colon (an array constructor or a slice), or when the brackets do not close.
fn scan_subscript(toks: &[TokenWithSpan], open: usize) -> Option<(usize, bool)> {
    let mut depth = 0usize;
    let mut has_operator = false;
    for (j, t) in toks.iter().enumerate().skip(open + 1) {
        match &t.token {
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen => depth = depth.checked_sub(1)?,
            Token::RBracket if depth == 0 => return Some((j, has_operator)),
            Token::RBracket => depth -= 1,
            Token::Comma | Token::Colon if depth == 0 => return None,
            _ if depth == 0 && is_other_level_operator(&t.token) => has_operator = true,
            _ => {}
        }
    }
    None
}

/// Tokens that sqlparser gives PostgreSQL's other-operator precedence (`OPERATOR(..)` is a word).
fn is_other_level_operator(token: &Token) -> bool {
    matches!(
        token,
        Token::CustomBinaryOperator(_)
            | Token::StringConcat
            | Token::Sharp
            | Token::ShiftLeft
            | Token::ShiftRight
            | Token::Pipe
            | Token::Ampersand
            | Token::Caret
            | Token::Overlap
            | Token::Question
            | Token::ExclamationMark
    ) || bare_word(token).as_deref() == Some("OPERATOR")
}

/// Stands one plain prefix token (`-`, spanning the whole spelling) in for a prefix `OPERATOR([schema.]op)`:
/// sqlparser only reads `OPERATOR(..)` as a binary operator. The binder recovers the schema and operator
/// name from the source text (`binder::expr::qualified_prefix_operator`) and resolves it by name.
fn prefix_qualified_operators(toks: Vec<TokenWithSpan>, src: &SourceMap) -> Vec<TokenWithSpan> {
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        if bare_word(&toks[i].token).as_deref() == Some("OPERATOR") && !follows_operand(&out) {
            if let Some(span) = prefix_operator_extent(&toks, i, src) {
                out.push(TokenWithSpan::new(Token::Minus, span.0));
                i = span.1 + 1;
                continue;
            }
        }
        out.push(toks[i].clone());
        i += 1;
    }
    out
}

/// For `OPERATOR` at `toks[at]` followed by `( [schema .] op )` and then the start of an operand: the span of
/// the whole spelling and the index of its closing parenthesis.
fn prefix_operator_extent(toks: &[TokenWithSpan], at: usize, src: &SourceMap) -> Option<(Span, usize)> {
    let open = next_significant(toks, at + 1)?;
    if !matches!(toks[open].token, Token::LParen) {
        return None;
    }
    let close = (open + 1..toks.len()).find(|&k| matches!(toks[k].token, Token::RParen))?;
    let after = next_significant(toks, close + 1)?;
    if matches!(toks[after].token, Token::RParen | Token::RBracket | Token::Comma | Token::SemiColon | Token::EOF) {
        return None;
    }
    let (_, body_start) = token_bytes(src, &toks[open].span).ok()?;
    let (body_end, _) = token_bytes(src, &toks[close].span).ok()?;
    let body = src.slice(body_start, body_end).trim();
    let (schema, op) = match body.rfind('.') {
        Some(dot) => (body[..dot].trim(), body[dot + 1..].trim()),
        None => ("", body),
    };
    let op_ok = !op.is_empty() && op.chars().all(|c| "+-*/<>=~!@#%^&|`?".contains(c));
    let schema_ok = schema.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '$' | '.' | '"' | ' '));
    if !op_ok || !schema_ok {
        return None;
    }
    Some((Span::new(toks[at].span.start, toks[close].span.end), close))
}


/// Prefix operators sqlparser parses itself (kept as its own tokens).
const NATIVE_PREFIX_OPERATORS: [&str; 12] = ["-", "+", "~", "|/", "||/", "@", "!!", "#", "@-@", "?-", "?|", "!"];

/// Clause words that cannot end an operand, so an operator after one of them is not a binary operator.
const OPERAND_BREAKING_WORDS: [&str; 20] = [
    "SELECT", "WHERE", "AND", "OR", "NOT", "ON", "WHEN", "THEN", "ELSE", "CASE", "BY", "HAVING", "SET", "RETURNING",
    "AS", "IN", "IS", "VALUES", "FROM", "JOIN",
];

/// The last token already emitted that is not whitespace.
fn last_significant(out: &[TokenWithSpan]) -> Option<&Token> {
    out.iter().rev().map(|t| &t.token).find(|t| !matches!(t, Token::Whitespace(_)))
}

/// Does the last significant token already emitted end an operand, so that a following operator is binary?
fn follows_operand(out: &[TokenWithSpan]) -> bool {
    // `t.*` (a qualified star, PG `columnref` with `.*` indirection) is an operand: its `*` follows
    // a period and is not a multiplication, so an operator after it is binary.
    let mut tail = out.iter().rev().map(|t| &t.token).filter(|t| !matches!(t, Token::Whitespace(_)));
    if let (Some(Token::Mul), Some(Token::Period)) = (tail.next(), tail.next()) {
        return true;
    }
    match last_significant(out) {
        Some(
            Token::RParen
            | Token::RBracket
            | Token::Number(..)
            | Token::Placeholder(_)
            | Token::SingleQuotedString(_)
            | Token::EscapedStringLiteral(_)
            | Token::UnicodeStringLiteral(_)
            | Token::NationalStringLiteral(_)
            | Token::DollarQuotedString(_)
            | Token::SingleQuotedByteStringLiteral(_)
            | Token::HexStringLiteral(_),
        ) => true,
        Some(Token::Word(w)) => {
            w.quote_style.is_some() || !OPERAND_BREAKING_WORDS.contains(&w.value.to_ascii_uppercase().as_str())
        }
        _ => false,
    }
}

/// Does this statement text start with `ALTER PROCEDURE` (the first two unquoted words)? Used by the
/// binder, which sees `ALTER FUNCTION` in the AST for both forms (see [`alter_procedure_as_function`]).
pub fn is_alter_procedure_text(text: &str) -> bool {
    verb_object_text(text, "ALTER", "PROCEDURE")
}

/// Does this statement text start with `ALTER ROUTINE` (the first two unquoted words)? The binder then
/// resolves any routine kind (PG `OBJECT_ROUTINE`), see [`alter_procedure_as_function`].
pub fn is_alter_routine_text(text: &str) -> bool {
    verb_object_text(text, "ALTER", "ROUTINE")
}

/// Does this statement text start with `DROP ROUTINE` (the first two unquoted words)? The binder then
/// resolves any routine kind (PG `OBJECT_ROUTINE`), see [`drop_routine_as_function`].
pub fn is_drop_routine_text(text: &str) -> bool {
    verb_object_text(text, "DROP", "ROUTINE")
}

/// Does this statement text start with `DROP DOMAIN` (the first two unquoted words)? The binder then reads a
/// `DROP TYPE` AST (from [`drop_domain_list_as_type`]) as a domain drop.
pub fn is_drop_domain_text(text: &str) -> bool {
    verb_object_text(text, "DROP", "DOMAIN")
}

/// Is `text` an `<verb> FOREIGN TABLE` statement? The parser takes the FOREIGN out.
pub fn is_foreign_table_text(text: &str, verb: &str) -> bool {
    let dialect = PostgreSqlDialect {};
    Tokenizer::new(&dialect, text)
        .tokenize_with_location()
        .is_ok_and(|toks| crate::foreign_table::without_foreign(&toks, verb).is_some())
}

/// ALTER FOREIGN TABLE without an OPTIONS action, which `parser_extra` reads itself.
fn is_foreign_table_alter(toks: &[TokenWithSpan]) -> bool {
    !parser_extra::alters_table_options(toks)
}

/// Do the first two unquoted words of `text` read `<verb> <object>`?
fn verb_object_text(text: &str, verb: &str, object: &str) -> bool {
    let dialect = PostgreSqlDialect {};
    let Ok(toks) = Tokenizer::new(&dialect, text).tokenize() else {
        return false;
    };
    let words: Vec<String> = toks
        .iter()
        .filter_map(|t| match t {
            Token::Word(w) if w.quote_style.is_none() => Some(w.value.to_ascii_uppercase()),
            _ => None,
        })
        .take(2)
        .collect();
    matches!(words.as_slice(), [a, b] if a == verb && b == object)
}

/// `ROUTINE`, `ROUTINES` and `PROCEDURES` object-kind keywords of GRANT/REVOKE, as (token index, keyword).
/// sqlparser 0.63 has none of them: `ON ROUTINE name` (any routine kind), `ALL ROUTINES IN SCHEMA s` (functions
/// and procedures) and `ALL PROCEDURES IN SCHEMA s`. `ROUTINE` counts only right after `ON` and before a name, so `ON routine TO r` and
/// `ON routine.t` still name a table (PG keeps ROUTINE unreserved).
fn routine_object_keywords(toks: &[TokenWithSpan]) -> Vec<(usize, &'static str)> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let mut out = Vec::new();
    if !matches!(sig.first().and_then(|&i| bare_word(&toks[i].token)).as_deref(), Some("GRANT" | "REVOKE")) {
        return out;
    }
    for (k, &i) in sig.iter().enumerate() {
        let prev = k.checked_sub(1).and_then(|p| bare_word(&toks[sig[p]].token));
        let next = sig.get(k + 1).map(|&j| &toks[j].token);
        let next_word = next.and_then(bare_word);
        match bare_word(&toks[i].token).as_deref() {
            Some("ROUTINE")
                if prev.as_deref() == Some("ON")
                    && matches!(next, Some(Token::Word(_)))
                    && !matches!(next_word.as_deref(), Some("TO" | "FROM")) =>
            {
                out.push((i, "ROUTINE"));
            }
            Some("ROUTINES") if prev.as_deref() == Some("ALL") && next_word.as_deref() == Some("IN") => {
                out.push((i, "ROUTINES"));
            }
            Some("PROCEDURES") if prev.as_deref() == Some("ALL") && next_word.as_deref() == Some("IN") => {
                out.push((i, "PROCEDURES"));
            }
            _ => {}
        }
    }
    out
}

/// Rewrite the keywords of [`routine_object_keywords`] into the sqlparser forms: `ROUTINE` becomes
/// `FUNCTION`, the others become `FUNCTIONS`. The binder reads the original keyword back from the
/// statement text ([`grant_routine_text`], `dispatch::GRANT_ROUTINE_KEY`).
fn routine_grant_as_function(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut out = toks.to_vec();
    for (i, keyword) in routine_object_keywords(toks) {
        let replacement = if keyword == "ROUTINE" { "FUNCTION" } else { "FUNCTIONS" };
        out[i] = TokenWithSpan::new(Token::make_keyword(replacement), toks[i].span);
    }
    out
}

/// Stands for the empty signature `f()` of a GRANT or REVOKE, which sqlparser's list of argument types
/// cannot tell from a name written without one.
pub const NO_ARGUMENTS_TYPE: &str = "pgarbor no arguments";

/// `GRANT | REVOKE ... ON FUNCTION | PROCEDURE | ROUTINE f([argmode] [argname] type, ...)`: only the
/// types of the input arguments identify a routine (gram.y `function_with_argtypes`), and sqlparser
/// reads nothing but types, so modes, names and OUT arguments are removed.
fn grant_signature_types(toks: &[TokenWithSpan], src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if !matches!(word(0).as_deref(), Some("GRANT" | "REVOKE")) {
        return Ok(toks.to_vec());
    }
    let Some(on) = (1..sig.len()).find(|&k| {
        word(k).as_deref() == Some("ON") && matches!(word(k + 1).as_deref(), Some("FUNCTION" | "PROCEDURE" | "ROUTINE"))
    }) else {
        return Ok(toks.to_vec());
    };
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut copied = 0;
    let mut k = on + 2;
    while k < sig.len() && !matches!(word(k).as_deref(), Some("TO" | "FROM")) {
        if toks[sig[k]].token != Token::LParen {
            k += 1;
            continue;
        }
        let Some(close) = closing_paren(toks, sig[k]) else { break };
        let next = sig.partition_point(|&i| i <= close);
        let list = &toks[sig[k] + 1..close];
        // An empty entry in a list (`f(, int)`) is a syntax error: leave the text as written.
        if has_empty_entry(list) {
            k = next;
            continue;
        }
        let kept = match signature_types(list, sig[k] + 1) {
            Ok(kept) => kept,
            Err(at) => {
                let err = PgError::new(pgarbor_common::SqlState::SYNTAX_ERROR, format!("syntax error at or near \"{}\"", toks[at].token));
                return Err(match src.char_pos(toks[at].span.start) {
                    Some(pos) => err.with_position(pos),
                    None => err,
                });
            }
        };
        out.extend_from_slice(&toks[copied..=sig[k]]);
        for (n, arg) in kept.iter().enumerate() {
            if n > 0 {
                out.push(TokenWithSpan::new(Token::Comma, toks[close].span));
            }
            out.extend_from_slice(arg);
        }
        if kept.is_empty() {
            out.push(TokenWithSpan::new(Token::make_word(NO_ARGUMENTS_TYPE, Some('"')), toks[close].span));
        }
        copied = close;
        k = next;
    }
    out.extend_from_slice(&toks[copied..]);
    Ok(out)
}

/// True when a comma-delimited argument list has an empty entry and more than one entry. `f()` has
/// one entry with no tokens and is allowed; `f(, int)` and `f(int,)` are not.
fn has_empty_entry(list: &[TokenWithSpan]) -> bool {
    let mut depth = 0usize;
    let mut entries = 1usize;
    let mut empty = true;
    let mut any_empty = false;
    for t in list {
        match t.token {
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
            Token::Comma if depth == 0 => {
                any_empty |= empty;
                entries += 1;
                empty = true;
                continue;
            }
            _ => {}
        }
        if !matches!(t.token, Token::Whitespace(_)) {
            empty = false;
        }
    }
    any_empty |= empty;
    entries > 1 && any_empty
}

/// The input argument types of a routine signature list, in order. `base` is the index of the list's
/// first token; Err holds the index of the token where PostgreSQL reports the syntax error. An all-blank
/// list is `f()`, which has no types.
fn signature_types(list: &[TokenWithSpan], base: usize) -> std::result::Result<Vec<&[TokenWithSpan]>, usize> {
    if list.iter().all(|t| matches!(t.token, Token::Whitespace(_))) {
        return Ok(Vec::new());
    }
    let mut kept = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    for i in 0..=list.len() {
        let end = i == list.len();
        if !end {
            match list[i].token {
                Token::LParen | Token::LBracket => depth += 1,
                Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
                _ => {}
            }
            if !(depth == 0 && list[i].token == Token::Comma) {
                continue;
            }
        }
        match signature_arg(&list[start..i]) {
            SignatureArg::Out => {}
            SignatureArg::Input(arg) => kept.push(arg),
            SignatureArg::Malformed(offset) => return Err(base + start + offset),
        }
        start = i + 1;
    }
    Ok(kept)
}

/// One entry of a routine signature: an OUT argument, an input argument's type, or a malformed entry
/// (the offset of the token where PostgreSQL reports the error).
enum SignatureArg<'a> {
    Out,
    Input(&'a [TokenWithSpan]),
    Malformed(usize),
}

/// The type tokens of one argument of a routine signature; a malformed entry has a mode or name with no type.
fn signature_arg(mut arg: &[TokenWithSpan]) -> SignatureArg<'_> {
    let total = arg.len();
    fn skip_space(mut t: &[TokenWithSpan]) -> &[TokenWithSpan] {
        while t.first().is_some_and(|t| matches!(t.token, Token::Whitespace(_))) {
            t = &t[1..];
        }
        t
    }
    fn is_type(t: &[TokenWithSpan]) -> bool {
        let dialect = PostgreSqlDialect {};
        let mut parser = Parser::new(&dialect).with_tokens_with_locations(t.to_vec());
        parser.parse_data_type().is_ok() && parser.peek_token().token == Token::EOF
    }
    let mut out = false;
    let mut named = false;
    loop {
        arg = skip_space(arg);
        // A mode or name with no type ends at the separator after it, which is where PostgreSQL stops.
        let Some(first) = arg.first() else { return SignatureArg::Malformed(total) };
        match bare_word(&first.token).as_deref() {
            Some("OUT") => out = true,
            Some("IN" | "INOUT" | "VARIADIC") => {}
            // A second word that is not part of the type makes the first the argument's name, which must be an identifier.
            _ if !named && !is_type(arg) && skip_space(&arg[1..]).first().is_some() => {
                if !matches!(first.token, Token::Word(_)) {
                    return SignatureArg::Malformed(total - arg.len());
                }
                named = true;
            }
            _ => break,
        }
        arg = &arg[1..];
    }
    if out { SignatureArg::Out } else { SignatureArg::Input(arg) }
}

/// Joins schema and name in the one identifier sqlparser allows after `CREATE DOMAIN ... COLLATE`.
pub const COLLATION_QUALIFIER: char = '\u{1}';

/// `CREATE DOMAIN d AS t COLLATE schema.name`: sqlparser takes a bare identifier there, so the two
/// parts become one quoted identifier that the binder splits at [`COLLATION_QUALIFIER`].
fn qualified_domain_collation(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if word(0).as_deref() != Some("CREATE") || word(1).as_deref() != Some("DOMAIN") {
        return toks.to_vec();
    }
    let part = |k: usize| match &toks[sig[k]].token {
        Token::Word(w) if w.quote_style.is_none() => Some(w.value.to_ascii_lowercase()),
        Token::Word(w) => Some(w.value.clone()),
        _ => None,
    };
    let mut depth = 0usize;
    for k in 2..sig.len().saturating_sub(3) {
        match toks[sig[k]].token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ => {}
        }
        // The domain's own COLLATE, not one inside a CHECK or DEFAULT expression.
        if depth != 0 || word(k).as_deref() != Some("COLLATE") || toks[sig[k + 2]].token != Token::Period {
            continue;
        }
        let (Some(schema), Some(name)) = (part(k + 1), part(k + 3)) else { continue };
        let joined = format!("{schema}{COLLATION_QUALIFIER}{name}");
        let span = Span::new(toks[sig[k + 1]].span.start, toks[sig[k + 3]].span.end);
        let mut out = toks[..sig[k + 1]].to_vec();
        out.push(TokenWithSpan::new(Token::make_word(&joined, Some('"')), span));
        out.extend_from_slice(&toks[sig[k + 3] + 1..]);
        return out;
    }
    toks.to_vec()
}

/// The routine object keyword of a GRANT/REVOKE statement text: `"routine"` for `ON ROUTINE`,
/// `"all routines"` or `"all procedures"` for `ALL ROUTINES | PROCEDURES IN SCHEMA`, `None` for every other statement.
pub fn grant_routine_text(text: &str) -> Option<&'static str> {
    let dialect = PostgreSqlDialect {};
    let toks = Tokenizer::new(&dialect, text).tokenize_with_location().ok()?;
    if language_privilege_statement(&toks).is_some() {
        return Some("language");
    }
    if let Some((_, kind)) = type_privilege_statement(&toks) {
        return Some(kind);
    }
    if large_object_privilege_statement(&toks).is_some() {
        return Some("large object");
    }
    if let Some((_, kind)) = schema_like_privilege_statement(&toks) {
        return Some(kind);
    }
    routine_object_keywords(&toks).first().map(|(_, keyword)| match *keyword {
        "ROUTINE" => "routine",
        "ROUTINES" => "all routines",
        _ => "all procedures",
    })
}

/// `GRANT | REVOKE [GRANT OPTION FOR] ALL [PRIVILEGES] (a, b) ON ..`: sqlparser knows no column list after ALL, so
/// it becomes the four privileges a column has, each with the list. PostgreSQL treats both alike (`ExecGrant_Attribute`).
fn all_column_privileges(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let token = |k: usize| sig.get(k).map(|&i| &toks[i].token);
    let word = |k: usize| token(k).and_then(bare_word);
    if !matches!(word(0).as_deref(), Some("GRANT" | "REVOKE")) {
        return toks.to_vec();
    }
    let all = if word(1).as_deref() == Some("GRANT") && word(3).as_deref() == Some("FOR") { 4 } else { 1 };
    let open = if word(all + 1).as_deref() == Some("PRIVILEGES") { all + 2 } else { all + 1 };
    if word(all).as_deref() != Some("ALL") || token(open) != Some(&Token::LParen) {
        return toks.to_vec();
    }
    let Some(close) = (open..sig.len()).find(|&k| token(k) == Some(&Token::RParen)) else { return toks.to_vec() };
    let mut out = toks[..sig[all]].to_vec();
    let span = toks[sig[all]].span;
    for (n, privilege) in ["SELECT", "INSERT", "UPDATE", "REFERENCES"].into_iter().enumerate() {
        if n > 0 {
            out.push(TokenWithSpan::new(Token::Comma, span));
        }
        out.push(TokenWithSpan::new(Token::make_keyword(privilege), span));
        out.extend_from_slice(&toks[sig[open]..=sig[close]]);
    }
    out.extend_from_slice(&toks[sig[close] + 1..]);
    out
}

/// `GRANT|REVOKE .. ON FUNCTION|PROCEDURE|ROUTINE f(..), g(..) ..`: the token ranges of the routines after the
/// first, each with the comma before it. sqlparser knows only one.
fn further_routines(toks: &[TokenWithSpan]) -> std::result::Result<Vec<std::ops::Range<usize>>, usize> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let mut found = Vec::new();
    if !matches!(word(0).as_deref(), Some("GRANT" | "REVOKE")) {
        return Ok(found);
    }
    let Some(on) = (1..sig.len()).find(|&k| word(k).as_deref() == Some("ON")) else { return Ok(found) };
    // `ON routine.t` and `ON function, u` name tables: the keyword is an object kind only before a name.
    let name_follows = sig.get(on + 2).is_some_and(|&i| matches!(toks[i].token, Token::Word(_)));
    if !name_follows || !matches!(word(on + 1).as_deref(), Some("FUNCTION" | "PROCEDURE" | "ROUTINE")) {
        return Ok(found);
    }
    let mut depth = 0usize;
    // The comma that opens the routine being scanned, and the `sig` position just after it.
    let mut open: Option<(usize, usize)> = None;
    for k in on + 2..sig.len() {
        let i = sig[k];
        match &toks[i].token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            Token::Comma if depth == 0 => {
                if let Some((from, start)) = open.replace((i, k + 1)) {
                    found.push(routine_range(toks, from, &sig[start..=k])?);
                }
            }
            t if depth == 0 && matches!(bare_word(t).as_deref(), Some("TO" | "FROM")) => {
                if let Some((from, start)) = open {
                    found.push(routine_range(toks, from, &sig[start..=k])?);
                }
                return Ok(found);
            }
            _ => {}
        }
    }
    Ok(Vec::new())
}

/// One later routine of a GRANT/REVOKE list, from the comma before it (`from`) to the token that ends it
/// (`seg`'s last entry: the next comma, TO or FROM). Its name must be `ColId ( . ColId )*` with an optional
/// argument list, as PostgreSQL's `function_with_argtypes` takes it. `Err` is the first token that is not.
fn routine_range(toks: &[TokenWithSpan], from: usize, seg: &[usize]) -> std::result::Result<std::ops::Range<usize>, usize> {
    let end = seg.len() - 1;
    let tok = |p: usize| &toks[seg[p]].token;
    let mut p = 0;
    loop {
        if p >= end || !matches!(tok(p), Token::Word(_)) {
            return Err(seg[p]);
        }
        p += 1;
        if p < end && matches!(tok(p), Token::Period) {
            p += 1;
        } else {
            break;
        }
    }
    if p < end && matches!(tok(p), Token::LParen) {
        let mut depth = 0usize;
        let close = (p..end).find(|&q| {
            match tok(q) {
                Token::LParen => depth += 1,
                Token::RParen => depth = depth.saturating_sub(1),
                _ => {}
            }
            depth == 0
        });
        match close {
            Some(q) => p = q + 1,
            None => return Err(seg[end]),
        }
    }
    if p < end {
        return Err(seg[p]);
    }
    Ok(from..seg[end])
}

/// The routines after the first that a GRANT/REVOKE statement names, each as a GRANT of its own for the
/// binder to look up.
pub fn grant_further_routines(text: &str) -> Vec<String> {
    let Ok(toks) = Tokenizer::new(&PostgreSqlDialect {}, text).tokenize_with_location() else { return Vec::new() };
    let entry = |range: std::ops::Range<usize>| toks[range].iter().skip(1).map(|t| t.token.to_string()).collect::<String>();
    further_routines(&toks).unwrap_or_default().into_iter().map(|range| format!("GRANT EXECUTE ON FUNCTION {} TO PUBLIC", entry(range))).collect()
}

/// `SET LOCAL|SESSION SESSION AUTHORIZATION ..` (gram.y `SET set_scope SESSION AUTHORIZATION`): sqlparser
/// reads `AUTHORIZATION` right after the scope keyword, so the second `SESSION` is dropped.
fn set_scoped_session_authorization(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).take(4).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if word(0).as_deref() == Some("SET")
        && matches!(word(1).as_deref(), Some("LOCAL" | "SESSION"))
        && word(2).as_deref() == Some("SESSION")
        && word(3).as_deref() == Some("AUTHORIZATION")
    {
        let drop_at = sig[2];
        return toks.iter().enumerate().filter(|(i, _)| *i != drop_at).map(|(_, t)| t.clone()).collect();
    }
    toks.to_vec()
}

/// `SET [LOCAL|SESSION] SCHEMA 'x'` and `SET [LOCAL|SESSION] XML OPTION DOCUMENT|CONTENT` (gram.y
/// `set_rest_more`): sqlparser knows neither, so they become `SET search_path TO 'x'` and
/// `SET xmloption TO DOCUMENT|CONTENT`.
fn set_schema_and_xml_option(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).take(6).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if word(0).as_deref() != Some("SET") {
        return toks.to_vec();
    }
    let k = if matches!(word(1).as_deref(), Some("LOCAL" | "SESSION")) { 2 } else { 1 };
    let name_at = |kw: &str| word(k).as_deref() == Some(kw);
    if name_at("SCHEMA") && matches!(sig.get(k + 1).map(|&i| &toks[i].token), Some(Token::SingleQuotedString(_))) {
        let at = sig[k];
        let mut out = Vec::with_capacity(toks.len() + 1);
        for (i, t) in toks.iter().enumerate() {
            if i == at {
                out.push(TokenWithSpan::new(Token::make_word("search_path", None), t.span));
                out.push(TokenWithSpan::new(Token::make_keyword("TO"), Span::new(t.span.end, t.span.end)));
            } else {
                out.push(t.clone());
            }
        }
        return out;
    }
    if name_at("XML")
        && word(k + 1).as_deref() == Some("OPTION")
        && matches!(word(k + 2).as_deref(), Some("DOCUMENT" | "CONTENT"))
    {
        let (xml, option) = (sig[k], sig[k + 1]);
        return toks
            .iter()
            .enumerate()
            .map(|(i, t)| {
                if i == xml {
                    TokenWithSpan::new(Token::make_word("xmloption", None), t.span)
                } else if i == option {
                    TokenWithSpan::new(Token::make_keyword("TO"), t.span)
                } else {
                    t.clone()
                }
            })
            .collect();
    }
    toks.to_vec()
}

/// `NOTIFY channel, $$payload$$`: PG's payload is any `Sconst`, but sqlparser 0.63 `parse_notify` reads the
/// payload with `parse_literal_string`, which rejects dollar-quoted strings. The payload token (right after
/// the comma that follows the channel) becomes a plain single-quoted string with the same contents.
fn notify_dollar_payload(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let mut out = toks.to_vec();
    if sig.len() >= 4
        && bare_word(&toks[sig[0]].token).as_deref() == Some("NOTIFY")
        && matches!(toks[sig[2]].token, Token::Comma)
    {
        let at = sig[3];
        if let Token::DollarQuotedString(d) = &toks[at].token {
            out[at] = TokenWithSpan::new(Token::SingleQuotedString(d.value.clone()), toks[at].span);
        }
    }
    out
}

/// Value of a word token used as an identifier (unquoted words fold to lower case).
fn ident_text(t: &Token) -> Option<String> {
    match t {
        Token::Word(w) => Some(if w.quote_style.is_some() { w.value.clone() } else { w.value.to_ascii_lowercase() }),
        _ => None,
    }
}

/// The `USING access_method` and `TABLESPACE name` clauses of `CREATE TABLE [AS]` and `CREATE MATERIALIZED
/// VIEW` (gram.y `OptAccessMethod`, `OptTableSpace`). sqlparser reads neither on these statements, so they are
/// removed, and the names travel as leading parts of the table name. The built-in index methods are refused
/// here: 55000 `access method "btree" is not of type TABLE`.
fn table_storage_clauses(toks: &[TokenWithSpan], src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let words: Vec<String> = sig.iter().take(8).map(|&i| bare_word(&toks[i].token).unwrap_or_default()).collect();
    let mut k = 1;
    if words.first().map(String::as_str) != Some("CREATE") {
        return Ok(toks.to_vec());
    }
    while matches!(words.get(k).map(String::as_str), Some("OR" | "REPLACE" | "GLOBAL" | "LOCAL" | "TEMP" | "TEMPORARY" | "UNLOGGED")) {
        k += 1;
    }
    let is_table = words.get(k).map(String::as_str) == Some("TABLE");
    let is_matview = words.get(k).map(String::as_str) == Some("MATERIALIZED") && words.get(k + 1).map(String::as_str) == Some("VIEW");
    if !is_table && !is_matview {
        return Ok(toks.to_vec());
    }
    let mut depth = 0usize;
    let mut remove: Vec<usize> = Vec::new();
    let mut user_am: Option<String> = None;
    let mut tablespace: Option<String> = None;
    // gram.y order: `USING am`, then the options (`WITH (...)`, `ON COMMIT`), then `TABLESPACE name`, last.
    let (mut am_seen, mut options_seen, mut tablespace_seen) = (false, false, false);
    // The relation name is not a clause: `public.tablespace` names a table called tablespace, so the scan
    // starts after the name, which is one identifier or several joined by dots.
    let is_name = |n: usize| sig.get(n).is_some_and(|&j| ident_text(&toks[j].token).is_some());
    let mut n = if is_table { k + 1 } else { k + 2 };
    if words.get(n).map(String::as_str) == Some("IF") {
        n += 3;
    }
    if is_name(n) {
        n += 1;
        while sig.get(n).is_some_and(|&j| matches!(toks[j].token, Token::Period)) && is_name(n + 1) {
            n += 2;
        }
    }
    while n < sig.len() {
        let i = sig[n];
        match &toks[i].token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            t if depth == 0 => match bare_word(t).as_deref() {
                Some("AS") => break,
                Some("WITH" | "ON") => {
                    if tablespace_seen {
                        return Err(unexpected_token(toks, i, src));
                    }
                    options_seen = true;
                }
                Some(kw @ ("USING" | "TABLESPACE")) => {
                    let misplaced = if kw == "USING" { am_seen || options_seen || tablespace_seen } else { tablespace_seen };
                    if misplaced {
                        return Err(unexpected_token(toks, i, src));
                    }
                    if let Some(name) = sig.get(n + 1).and_then(|&j| ident_text(&toks[j].token)) {
                        if kw == "USING" {
                            match name.as_str() {
                                "btree" | "hash" | "gist" | "gin" | "spgist" | "brin" => {
                                    return Err(PgError::new(
                                        pgarbor_common::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                                        format!("access method \"{name}\" is not of type TABLE"),
                                    ));
                                }
                                // The catalog resolves the name, `heap` too: it overrides
                                // `default_table_access_method` and the method of a parent.
                                _ => user_am = Some(name.clone()),
                            }
                        } else {
                            tablespace = Some(name);
                        }
                        if kw == "USING" {
                            am_seen = true;
                        } else {
                            tablespace_seen = true;
                        }
                        remove.push(i);
                        remove.push(sig[n + 1]);
                        n += 1;
                    } else if let (true, Some(&at)) = (n > k + 1, sig.get(n + 1)) {
                        return Err(unexpected_token(toks, at, src));
                    }
                }
                _ => {}
            },
            _ => {}
        }
        n += 1;
    }
    if remove.is_empty() {
        return Ok(toks.to_vec());
    }
    let mut out: Vec<TokenWithSpan> =
        toks.iter().enumerate().filter(|(i, _)| !remove.contains(i)).map(|(_, t)| t.clone()).collect();
    let markers = [(TABLE_AM_MARKER, user_am), (TABLESPACE_MARKER, tablespace)];
    // `MATERIALIZED VIEW` is one word longer than `TABLE`.
    let name_at = if is_matview { k + 2 } else { k + 1 };
    let after = if words.get(name_at).map(String::as_str) == Some("IF") { name_at + 3 } else { name_at };
    if let Some(&at) = sig.get(after) {
        // Nothing is removed before the name, so its index is unchanged.
        for (marker, name) in markers {
            if let Some(name) = name {
                insert_name_part(&mut out, at, &format!("{marker}{name}"));
            }
        }
    }
    Ok(out)
}

/// Puts `part` in front of the name that starts at token `at`.
fn insert_name_part(toks: &mut Vec<TokenWithSpan>, at: usize, part: &str) {
    let Some(span) = toks.get(at).map(|t| t.span) else { return };
    let part = Token::make_word(part, Some('"'));
    toks.splice(at..at, [TokenWithSpan::new(part, span), TokenWithSpan::new(Token::Period, span)]);
}

/// The `TABLESPACE name` of `CREATE INDEX`, which sqlparser does not read: removed, and carried as a part of the
/// table name.
fn index_tablespace_clause(toks: Vec<TokenWithSpan>, src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_) | Token::EOF)).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let index_at = if word(1).as_deref() == Some("UNIQUE") { 2 } else { 1 };
    if word(0).as_deref() != Some("CREATE") || word(index_at).as_deref() != Some("INDEX") {
        return Ok(toks);
    }
    let Some(on) = (index_at + 1..sig.len()).find(|&k| word(k).as_deref() == Some("ON")) else { return Ok(toks) };
    let table = if word(on + 1).as_deref() == Some("ONLY") { on + 2 } else { on + 1 };
    let mut k = table;
    let mut seen_keys = false;
    while k < sig.len() {
        if matches!(toks[sig[k]].token, Token::LParen) {
            seen_keys = true;
            let next = after_group(&toks, &sig, k);
            if next == k {
                break;
            }
            k = next;
            continue;
        }
        match word(k).as_deref() {
            Some("WHERE") if seen_keys => break,
            Some("TABLESPACE") if seen_keys => {
                let Some(name) = sig.get(k + 1).and_then(|&i| ident_text(&toks[i].token)) else {
                    return Err(unexpected_token(&toks, sig.get(k + 1).copied().unwrap_or(toks.len() - 1), src));
                };
                // The grammar puts TABLESPACE after INCLUDE and WITH and before WHERE: anything else after it is
                // a syntax error at that token, as PostgreSQL reports it.
                if let Some(&after) = sig.get(k + 2) {
                    let ends = matches!(toks[after].token, Token::SemiColon) || word(k + 2).as_deref() == Some("WHERE");
                    if !ends {
                        return Err(unexpected_token(&toks, after, src));
                    }
                }
                let mut out = toks.clone();
                out.drain(sig[k]..=sig[k + 1]);
                insert_name_part(&mut out, sig[table], &format!("{TABLESPACE_MARKER}{name}"));
                return Ok(out);
            }
            _ => {}
        }
        k += 1;
    }
    Ok(toks)
}

/// Prefix of the marker name part that carries the `TABLESPACE name` clause of a CREATE statement.
pub const TABLESPACE_MARKER: &str = "\0pgarbor tablespace ";

/// Prefix of the marker name part that carries `CREATE TABLE ... USING <user access method>`.
pub const TABLE_AM_MARKER: &str = "\0pgarbor table am ";

/// Name of the marker role that stands for the `MAINTAIN` privilege (PG 17+) in a GRANT/REVOKE privilege
/// list: sqlparser 0.63 has no such action, so [`maintain_privilege_marker`] rewrites it into the action
/// `ROLE "<marker>"`, which `binder::ddl_grant::privilege_bits` maps back to the MAINTAIN acl bit.
pub const MAINTAIN_PRIVILEGE_MARKER: &str = "\0pgarbor maintain";

/// Like [`MAINTAIN_PRIVILEGE_MARKER`], for the parameter privileges `SET` and `ALTER SYSTEM`. PostgreSQL accepts
/// the names for every object kind and then reports 0LP01 for the kinds that lack them.
pub const SET_PRIVILEGE_MARKER: &str = "\0pgarbor set";
pub const ALTER_SYSTEM_PRIVILEGE_MARKER: &str = "\0pgarbor alter system";

/// Rewrite the unquoted `MAINTAIN`, `SET` and `ALTER SYSTEM` privileges of a GRANT/REVOKE privilege list (a word at depth zero before
/// the `ON` keyword, right after the verb, `FOR` or a comma) into `ROLE "<marker>"`.
/// Statements without a top-level `ON` (role membership grants) are unchanged, so a role named `maintain`
/// still works there.
fn maintain_privilege_marker(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    if !matches!(sig.first().and_then(|&i| bare_word(&toks[i].token)).as_deref(), Some("GRANT" | "REVOKE")) {
        return toks.to_vec();
    }
    let mut depth = 0usize;
    let mut on_at = None;
    for (k, &i) in sig.iter().enumerate() {
        match &toks[i].token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            t if depth == 0 && bare_word(t).as_deref() == Some("ON") => {
                on_at = Some(k);
                break;
            }
            _ => {}
        }
    }
    let Some(on_at) = on_at else { return toks.to_vec() };
    let mut out = toks.to_vec();
    let mut depth = 0usize;
    let mut found = Vec::new();
    for (k, &i) in sig.iter().enumerate().take(on_at) {
        match &toks[i].token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            t if depth == 0 && k > 0 && matches!(bare_word(t).as_deref(), Some("MAINTAIN" | "TEMP" | "SET" | "ALTER")) => {
                let prev = &toks[sig[k - 1]].token;
                let prev_ok = matches!(prev, Token::Comma) || matches!(bare_word(prev).as_deref(), Some("GRANT" | "REVOKE" | "FOR"));
                let ends = |k: usize| sig.get(k).is_some_and(|&j| matches!(toks[j].token, Token::Comma) || bare_word(&toks[j].token).as_deref() == Some("ON"));
                let word = bare_word(t);
                let marker = match word.as_deref() {
                    Some("TEMP") => None,
                    Some("SET") => Some(SET_PRIVILEGE_MARKER),
                    Some("ALTER") => Some(ALTER_SYSTEM_PRIVILEGE_MARKER),
                    _ => Some(MAINTAIN_PRIVILEGE_MARKER),
                };
                // `SYSTEM`, the second word of its privilege.
                let system = sig.get(k + 1).filter(|&&j| bare_word(&toks[j].token).as_deref() == Some("SYSTEM")).copied();
                let next_ok = if word.as_deref() == Some("ALTER") { system.is_some() && ends(k + 2) } else { ends(k + 1) };
                if prev_ok && next_ok {
                    found.push((i, marker, system.filter(|_| word.as_deref() == Some("ALTER"))));
                }
            }
            _ => {}
        }
    }
    // Replace from the back so earlier indexes stay valid.
    for &(i, marker, system) in found.iter().rev() {
        let span = toks[i].span;
        let Some(marker) = marker else {
            // sqlparser only knows `TEMPORARY`; PG accepts `TEMP` as a synonym privilege name.
            out[i] = TokenWithSpan::new(Token::make_keyword("TEMPORARY"), span);
            continue;
        };
        if let Some(j) = system {
            out.remove(j);
        }
        out[i] = TokenWithSpan::new(Token::make_keyword("ROLE"), span);
        out.insert(i + 1, marker_word(marker, span));
    }
    out
}

/// Suffix of the function name `JSON_OBJECT` / `JSON_OBJECTAGG` when the call carried `WITH UNIQUE KEYS`.
/// sqlparser 0.63 cannot parse that clause, so [`mark_json_unique_keys`] removes it and renames the
/// function to a quoted identifier ending in this marker (it holds a NUL, which PostgreSQL identifiers
/// cannot contain); `binder::expr_json` recognizes it.
pub const JSON_UNIQUE_KEYS_MARKER: &str = "\0pgarbor json unique keys";

/// Remove `WITH UNIQUE [KEYS]` / `WITHOUT UNIQUE [KEYS]` from `JSON_OBJECT(..)` and `JSON_OBJECTAGG(..)`
/// calls. `WITH` additionally renames the function with [`JSON_UNIQUE_KEYS_MARKER`]; `WITHOUT` is the
/// default and is simply dropped.
fn mark_json_unique_keys(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if !(0..sig.len()).any(|k| word(k).as_deref() == Some("UNIQUE")) {
        return toks.to_vec();
    }
    let mut dropped = vec![false; toks.len()];
    let mut renamed: Vec<usize> = Vec::new();
    // One entry per open parenthesis: the index of the JSON constructor name before it, if any.
    let mut stack: Vec<Option<usize>> = Vec::new();
    for k in 0..sig.len() {
        match &toks[sig[k]].token {
            Token::LParen => {
                let name = match k.checked_sub(1).and_then(|p| word(p)).as_deref() {
                    Some("JSON_OBJECT" | "JSON_OBJECTAGG") => Some(sig[k - 1]),
                    _ => None,
                };
                stack.push(name);
            }
            Token::RParen => {
                stack.pop();
            }
            _ => {
                let Some(Some(name)) = stack.last().copied() else { continue };
                let with = match word(k).as_deref() {
                    Some("WITH") => true,
                    Some("WITHOUT") => false,
                    _ => continue,
                };
                if word(k + 1).as_deref() != Some("UNIQUE") {
                    continue;
                }
                let mut last = k + 1;
                if word(k + 2).as_deref() == Some("KEYS") {
                    last = k + 2;
                }
                for &i in &sig[k..=last] {
                    dropped[i] = true;
                }
                if with {
                    renamed.push(name);
                }
            }
        }
    }
    let mut out = Vec::with_capacity(toks.len());
    for (i, t) in toks.iter().enumerate() {
        if dropped[i] {
            continue;
        }
        match (&t.token, renamed.contains(&i)) {
            (Token::Word(w), true) => {
                let value = format!("{}{}", w.value.to_ascii_lowercase(), JSON_UNIQUE_KEYS_MARKER);
                let word = Word { value, quote_style: Some('"'), keyword: Keyword::NoKeyword };
                out.push(TokenWithSpan::new(Token::Word(word), t.span));
            }
            _ => out.push(t.clone()),
        }
    }
    out
}

/// `CREATE [GLOBAL|LOCAL] [TEMP|TEMPORARY|UNLOGGED] TABLE name (col, col) ... AS query`: PostgreSQL names
/// the query's output columns with a bare-name list (gram.y `create_as_target`, `opt_column_list`). sqlparser
/// 0.63 reads only typed column definitions, so the list is cut out of the tokens here (see
/// [`parse_ast_tokens`]) and its names are attached by [`attach_ctas_column_names`].
/// Returns the token indices of the `(` and of the `)` (both inclusive, into `toks`) and the names.
fn ctas_column_name_list(toks: &[TokenWithSpan]) -> Option<(usize, usize, Vec<sqlparser::ast::Ident>)> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let tok = |k: usize| sig.get(k).map(|&i| &toks[i].token);
    let word = |k: usize| tok(k).and_then(bare_word);
    // `EXPLAIN [options]` in front of the CREATE is skipped: the list belongs to the explained statement.
    let start = if word(0).as_deref() == Some("EXPLAIN") { (1..sig.len()).find(|&j| word(j).as_deref() == Some("CREATE"))? } else { 0 };
    if word(start).as_deref() != Some("CREATE") {
        return None;
    }
    let mut k = start + 1;
    while matches!(word(k).as_deref(), Some("GLOBAL" | "LOCAL" | "TEMP" | "TEMPORARY" | "UNLOGGED")) {
        k += 1;
    }
    if word(k).as_deref() != Some("TABLE") {
        return None;
    }
    k += 1;
    if word(k).as_deref() == Some("IF") && word(k + 1).as_deref() == Some("NOT") && word(k + 2).as_deref() == Some("EXISTS") {
        k += 3;
    }
    // `qualified_name`. Whatever follows it is not part of the name: in `CREATE TABLE t AS SELECT f(a) AS b`
    // the parenthesis belongs to the query.
    if !matches!(tok(k), Some(Token::Word(_))) {
        return None;
    }
    k += 1;
    while matches!(tok(k), Some(Token::Period)) && matches!(tok(k + 1), Some(Token::Word(_))) {
        k += 2;
    }
    if !matches!(tok(k), Some(Token::LParen)) {
        return None;
    }
    let from = sig[k];
    k += 1;
    let mut names = Vec::new();
    loop {
        let Some(Token::Word(w)) = tok(k) else {
            return None;
        };
        names.push(w.clone().into_ident(toks[sig[k]].span));
        k += 1;
        match tok(k) {
            Some(Token::Comma) => k += 1,
            Some(Token::RParen) => break,
            _ => return None,
        }
    }
    let to = sig[k];
    k += 1;
    if (k..sig.len()).any(|j| bare_word(&toks[sig[j]].token).as_deref() == Some("AS")) {
        Some((from, to, names))
    } else {
        None
    }
}

/// gram.y `CREATE TABLE qualified_name '(' OptTableElementList ')' ..`: a parenthesized list that is not a bare
/// name list is the table-element form, and that form takes no `AS`. Returns the index in `toks` of the first
/// `AS` after the closing parenthesis (outside parentheses), when the list is not a CTAS name list.
fn ctas_as_after_element_list(toks: &[TokenWithSpan]) -> Option<usize> {
    if ctas_column_name_list(toks).is_some() {
        return None;
    }
    let sig: Vec<usize> =
        (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_) | Token::EOF)).collect();
    let tok = |k: usize| sig.get(k).map(|&i| &toks[i].token);
    let word = |k: usize| tok(k).and_then(bare_word);
    let start = if word(0).as_deref() == Some("EXPLAIN") {
        (1..sig.len()).find(|&j| word(j).as_deref() == Some("CREATE"))?
    } else {
        0
    };
    if word(start).as_deref() != Some("CREATE") {
        return None;
    }
    let mut k = start + 1;
    while matches!(word(k).as_deref(), Some("GLOBAL" | "LOCAL" | "TEMP" | "TEMPORARY" | "UNLOGGED")) {
        k += 1;
    }
    if word(k).as_deref() != Some("TABLE") {
        return None;
    }
    k += 1;
    if word(k).as_deref() == Some("IF") && word(k + 1).as_deref() == Some("NOT") && word(k + 2).as_deref() == Some("EXISTS") {
        k += 3;
    }
    if !matches!(tok(k), Some(Token::Word(_))) {
        return None;
    }
    k += 1;
    while matches!(tok(k), Some(Token::Period)) && matches!(tok(k + 1), Some(Token::Word(_))) {
        k += 2;
    }
    if !matches!(tok(k), Some(Token::LParen)) {
        return None;
    }
    // The element list ends at the parenthesis that closes the first `(`.
    let mut depth = 0usize;
    let mut close = k;
    loop {
        match tok(close)? {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            _ => {}
        }
        close += 1;
    }
    let mut depth = 0usize;
    for m in close + 1..sig.len() {
        match tok(m)? {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ if depth == 0 && word(m).as_deref() == Some("AS") => return Some(sig[m]),
            _ => {}
        }
    }
    None
}

/// Stands for the empty target list of `SELECT INTO t FROM ..`, which sqlparser 0.63 reads only before FROM.
const NO_TARGETS_MARKER: &str = "\0pgarbor no targets\0";

/// Put [`NO_TARGETS_MARKER`] between `SELECT` and an `INTO` that follows it, outside parentheses. The flag says
/// whether there was one; [`drop_no_targets_marker`] then takes it out of the parsed statement.
fn select_into_targets(toks: Vec<TokenWithSpan>) -> (Vec<TokenWithSpan>, bool) {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if !matches!(word(0).as_deref(), Some("SELECT" | "WITH" | "EXPLAIN")) {
        return (toks, false);
    }
    let mut depth = 0usize;
    for (k, &i) in sig.iter().enumerate() {
        match &toks[i].token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            Token::Word(_) if depth == 0 && word(k).as_deref() == Some("SELECT") && word(k + 1).as_deref() == Some("INTO") => {
                let marker = TokenWithSpan::new(Token::make_word(NO_TARGETS_MARKER, Some('"')), toks[i].span);
                let mut out = toks;
                out.insert(i + 1, marker);
                return (out, true);
            }
            _ => {}
        }
    }
    (toks, false)
}

fn drop_no_targets_marker(stmt: &mut Statement) {
    let query = match stmt {
        Statement::Query(q) => q,
        Statement::Explain { statement, .. } => return drop_no_targets_marker(statement),
        _ => return,
    };
    let mut body = &mut *query.body;
    while let sqlparser::ast::SetExpr::SetOperation { left, .. } = body {
        body = left;
    }
    if let sqlparser::ast::SetExpr::Select(select) = body {
        let is_marker = |item: &sqlparser::ast::SelectItem| matches!(item, sqlparser::ast::SelectItem::UnnamedExpr(Expr::Identifier(id)) if id.value == NO_TARGETS_MARKER);
        select.projection.retain(|item| !is_marker(item));
    }
}

/// Attach the names of a CTAS column list (see [`ctas_column_name_list`]) as untyped column definitions. This
/// is the `CreateTable.columns` form that `bind_create_table_as` reads as the output column names.
fn attach_ctas_column_names(stmt: &mut Statement, names: Vec<sqlparser::ast::Ident>) {
    if let Statement::Explain { statement, .. } = stmt {
        return attach_ctas_column_names(statement, names);
    }
    if let Statement::CreateTable(ct) = stmt {
        ct.columns = names
            .into_iter()
            .map(|name| sqlparser::ast::ColumnDef {
                name,
                data_type: sqlparser::ast::DataType::Unspecified,
                options: Vec::new(),
            })
            .collect();
    }
}

/// `DROP DOMAIN name [, name ...]` with more than one name is parsed as `DROP TYPE` (sqlparser's `DropDomain`
/// takes one name): the keyword is rewritten here, and the binder recognizes the form from the statement text
/// ([`is_drop_domain_text`]). A single name keeps sqlparser's `DropDomain`.
fn drop_domain_list_as_type(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut out = toks.to_vec();
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    if let [a, b, rest @ ..] = sig.as_slice() {
        let is_drop_domain = bare_word(&toks[*a].token).as_deref() == Some("DROP")
            && bare_word(&toks[*b].token).as_deref() == Some("DOMAIN");
        let has_comma = rest.iter().any(|&i| matches!(toks[i].token, Token::Comma));
        if is_drop_domain && has_comma {
            out[*b] = TokenWithSpan::new(Token::make_keyword("TYPE"), toks[*b].span);
        }
        // `DROP GROUP` is another spelling of `DROP ROLE`, which sqlparser knows.
        if bare_word(&toks[*a].token).as_deref() == Some("DROP") && bare_word(&toks[*b].token).as_deref() == Some("GROUP") {
            out[*b] = TokenWithSpan::new(Token::make_keyword("ROLE"), toks[*b].span);
        }
    }
    out
}

/// `CREATE DOMAIN name [AS] type`: gram.y makes `AS` optional while sqlparser requires it. Inserts `AS` after
/// the (possibly qualified) domain name when it is missing.
fn domain_optional_as(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let is = |k: usize, w: &str| sig.get(k).is_some_and(|&i| bare_word(&toks[i].token).as_deref() == Some(w));
    if !(is(0, "CREATE") && is(1, "DOMAIN")) {
        return toks.to_vec();
    }
    // Skip the name: word (. word)*.
    let mut k = 2;
    if !sig.get(k).is_some_and(|&i| matches!(toks[i].token, Token::Word(_))) {
        return toks.to_vec();
    }
    k += 1;
    while sig.get(k).is_some_and(|&i| matches!(toks[i].token, Token::Period))
        && sig.get(k + 1).is_some_and(|&i| matches!(toks[i].token, Token::Word(_)))
    {
        k += 2;
    }
    let Some(&next) = sig.get(k) else {
        return toks.to_vec();
    };
    if is(k, "AS") || matches!(toks[next].token, Token::EOF | Token::SemiColon) {
        return toks.to_vec();
    }
    let span = toks[next].span;
    let mut out = Vec::with_capacity(toks.len() + 2);
    out.extend_from_slice(&toks[..next]);
    out.push(TokenWithSpan::new(Token::make_keyword("AS"), span));
    out.push(TokenWithSpan::new(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space), span));
    out.extend_from_slice(&toks[next..]);
    out
}

/// Marker identifier standing for a domain `NOT NULL` constraint inside `CHECK (marker)` (sqlparser's
/// `CREATE DOMAIN` constraint list is table constraints only). Inserted by [`domain_null_constraints`];
/// the binder (`ddl_objects::bind_create_domain`) maps it back. It contains a NUL, so SQL cannot spell it.
pub const DOMAIN_NOT_NULL_MARKER: &str = "\0pgarbor domain not null";

/// Marker identifier standing for a domain `NULL` constraint (see [`DOMAIN_NOT_NULL_MARKER`]).
pub const DOMAIN_NULL_MARKER: &str = "\0pgarbor domain null";

/// Markers for the qualifiers `DefineDomain` refuses.
pub const DOMAIN_NOT_NULL_NO_INHERIT_MARKER: &str = "\0pgarbor domain not null no inherit";
pub const DOMAIN_CHECK_NO_INHERIT_MARKER: &str = "\0pgarbor domain check no inherit";
pub const DOMAIN_UNIQUE_MARKER: &str = "\0pgarbor domain unique";
pub const DOMAIN_PRIMARY_MARKER: &str = "\0pgarbor domain primary key";
pub const DOMAIN_FOREIGN_MARKER: &str = "\0pgarbor domain foreign key";
pub const DOMAIN_EXCLUSION_MARKER: &str = "\0pgarbor domain exclusion";
pub const DOMAIN_DEFERRABILITY_MARKER: &str = "\0pgarbor domain deferrability";
pub const DOMAIN_GENERATED_MARKER: &str = "\0pgarbor domain generated";
pub const DOMAIN_ENFORCEABILITY_MARKER: &str = "\0pgarbor domain enforceability";
pub const DOMAIN_SECOND_DEFAULT_MARKER: &str = "\0pgarbor domain second default";

/// `CREATE DOMAIN` accepts `[CONSTRAINT n] NOT NULL`, `NULL`, and `DEFAULT` after the constraints (gram.y
/// `ColQualList`), while sqlparser parses only `DEFAULT` then table constraints. Rewrites
/// `NOT NULL` / `NULL` into `CHECK (marker)` and moves the `DEFAULT` clause before the first constraint.
fn domain_null_constraints(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let is = |k: usize, w: &str| sig.get(k).is_some_and(|&i| bare_word(&toks[i].token).as_deref() == Some(w));
    if !(is(0, "CREATE") && is(1, "DOMAIN")) {
        return toks.to_vec();
    }
    // Pass 1: replace by CHECK (marker) every depth-0 qualifier that sqlparser cannot read: NOT NULL,
    // NULL, and those that `DefineDomain` refuses.
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    // A word after a period is a field of a qualified name (`public.generated()`), never a qualifier.
    let after_dot = |k: usize| k > 0 && sig.get(k - 1).is_some_and(|&i| toks[i].token == Token::Period);
    let starts_qualifier = |k: usize| !after_dot(k) && match word(k).as_deref() {
        // Not the `DEFAULT` of `GENERATED BY DEFAULT` or of a referential `SET DEFAULT`.
        Some("DEFAULT") => !matches!(word(k.wrapping_sub(1)).as_deref(), Some("BY" | "SET")),
        Some("CONSTRAINT" | "CHECK" | "UNIQUE" | "PRIMARY" | "REFERENCES" | "EXCLUDE") => true,
        Some("DEFERRABLE" | "INITIALLY" | "GENERATED" | "ENFORCED") => true,
        Some("NOT") => matches!(word(k + 1).as_deref(), Some("NULL" | "DEFERRABLE" | "ENFORCED")),
        _ => false,
    };
    // Where the qualifier that starts at `k` and has no fixed length ends (exclusive).
    let next_qualifier = |mut k: usize| {
        let mut depth = 0usize;
        k += 1;
        while k < sig.len() {
            match &toks[sig[k]].token {
                Token::LParen => depth += 1,
                Token::RParen => depth = depth.saturating_sub(1),
                Token::SemiColon | Token::EOF => break,
                _ if depth == 0 && starts_qualifier(k) => break,
                _ => {}
            }
            k += 1;
        }
        k
    };
    // (first token idx, last token idx, marker, token whose position is reported)
    let mut repl: Vec<(usize, usize, &'static str, usize)> = Vec::new();
    let mut inserts: Vec<(usize, &'static str, usize)> = Vec::new(); // (after token idx, marker, position)
    let mut depth = 0usize;
    // The name and the base type are no qualifiers, whatever unreserved words they are.
    let after_name = |mut k: usize| {
        while sig.get(k + 1).is_some_and(|&i| toks[i].token == Token::Period) {
            k += 2;
        }
        k + 1
    };
    let name_end = after_name(2);
    let mut k = after_name(if word(name_end).as_deref() == Some("AS") { name_end + 1 } else { name_end });
    let mut seen_default = false;
    // The first token of the last CHECK constraint, its CONSTRAINT name included.
    let mut check_start: Option<usize> = None;
    while k < sig.len() {
        let i = sig[k];
        // A named constraint is reported at its CONSTRAINT keyword.
        let at = if word(k.wrapping_sub(2)).as_deref() == Some("CONSTRAINT") { sig[k - 2] } else { i };
        match &toks[i].token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ if depth > 0 => {}
            _ => {
                let prev = Some(&toks[sig[k - 1]].token);
                let prev_word = prev.and_then(bare_word);
                let fixed = |len: usize, marker| (sig[k + len - 1], marker, len);
                let refused = match (word(k).as_deref(), word(k + 1).as_deref()) {
                    _ if after_dot(k) => None,
                    (Some("NOT"), Some("NULL")) if prev_word.as_deref() != Some("IS") => {
                        if word(k + 2).as_deref() == Some("NO") && word(k + 3).as_deref() == Some("INHERIT") {
                            Some(fixed(4, DOMAIN_NOT_NULL_NO_INHERIT_MARKER))
                        } else {
                            Some(fixed(2, DOMAIN_NOT_NULL_MARKER))
                        }
                    }
                    (Some("NOT"), Some("DEFERRABLE")) => Some(fixed(2, DOMAIN_DEFERRABILITY_MARKER)),
                    (Some("NOT"), Some("ENFORCED")) => Some(fixed(2, DOMAIN_ENFORCEABILITY_MARKER)),
                    (Some("DEFERRABLE"), _) => Some(fixed(1, DOMAIN_DEFERRABILITY_MARKER)),
                    (Some("INITIALLY"), Some("DEFERRED" | "IMMEDIATE")) => Some(fixed(2, DOMAIN_DEFERRABILITY_MARKER)),
                    (Some("ENFORCED"), _) => Some(fixed(1, DOMAIN_ENFORCEABILITY_MARKER)),
                    (Some("NO"), Some("INHERIT")) => {
                        if let Some(start) = check_start {
                            inserts.push((sig[k + 1], DOMAIN_CHECK_NO_INHERIT_MARKER, start));
                            repl.push((i, sig[k + 1], "", i));
                            k += 1;
                        }
                        None
                    }
                    (Some(w @ ("UNIQUE" | "PRIMARY" | "REFERENCES" | "EXCLUDE" | "GENERATED")), _) => {
                        let marker = match w {
                            "UNIQUE" => DOMAIN_UNIQUE_MARKER,
                            "PRIMARY" => DOMAIN_PRIMARY_MARKER,
                            "REFERENCES" => DOMAIN_FOREIGN_MARKER,
                            "EXCLUDE" => DOMAIN_EXCLUSION_MARKER,
                            _ => DOMAIN_GENERATED_MARKER,
                        };
                        let end = next_qualifier(k);
                        Some((sig[end - 1], marker, end - k))
                    }
                    (Some("DEFAULT"), _) if seen_default && starts_qualifier(k) => {
                        let end = next_qualifier(k);
                        Some((sig[end - 1], DOMAIN_SECOND_DEFAULT_MARKER, end - k))
                    }
                    (Some("DEFAULT"), _) => {
                        seen_default = true;
                        None
                    }
                    (Some("CHECK"), _) => {
                        check_start = Some(at);
                        None
                    }
                    (Some("NULL"), _) => {
                        const STOP: &[&str] = &[
                            "DEFAULT", "AND", "OR", "NOT", "IS", "DISTINCT", "FROM", "THEN", "ELSE", "WHEN", "IN", "LIKE",
                            "ILIKE", "BETWEEN", "CASE", "AS", "ESCAPE", "SIMILAR",
                        ];
                        let operand_end = match prev {
                            Some(Token::Word(w)) => {
                                w.quote_style.is_some() || !STOP.contains(&w.value.to_ascii_uppercase().as_str())
                            }
                            Some(Token::RParen | Token::RBracket | Token::Number(..) | Token::SingleQuotedString(_)) => true,
                            _ => false,
                        };
                        operand_end.then(|| fixed(1, DOMAIN_NULL_MARKER))
                    }
                    _ => None,
                };
                if let Some((last, marker, len)) = refused {
                    repl.push((i, last, marker, at));
                    k += len - 1;
                }
            }
        }
        k += 1;
    }
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len() + repl.len() * 3);
    let push_marker = |out: &mut Vec<TokenWithSpan>, marker: &str, at: usize| {
        let span = toks[at].span;
        let word = Word { value: marker.to_string(), quote_style: Some('"'), keyword: Keyword::NoKeyword };
        out.push(TokenWithSpan::new(Token::make_keyword("CHECK"), span));
        out.push(TokenWithSpan::new(Token::LParen, span));
        out.push(TokenWithSpan::new(Token::Word(word), span));
        out.push(TokenWithSpan::new(Token::RParen, span));
    };
    let mut i = 0;
    while i < toks.len() {
        if let Some(&(first, last, marker, at)) = repl.iter().find(|r| r.0 == i) {
            if !marker.is_empty() {
                push_marker(&mut out, marker, at);
            }
            for &(after, marker, at) in inserts.iter().filter(|x| x.0 >= first && x.0 <= last) {
                debug_assert_eq!(after, last);
                push_marker(&mut out, marker, at);
            }
            i = last + 1;
        } else {
            out.push(toks[i].clone());
            i += 1;
        }
    }
    // Pass 2: move a DEFAULT clause that follows a constraint before the first constraint.
    let sig2: Vec<usize> = (0..out.len()).filter(|&i| !matches!(out[i].token, Token::Whitespace(_))).collect();
    let mut depth = 0usize;
    let mut first_constraint: Option<usize> = None;
    let mut default_at: Option<usize> = None;
    let mut default_end: Option<usize> = None;
    for &i in sig2.iter().skip(2) {
        match &out[i].token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ if depth > 0 => {}
            Token::EOF | Token::SemiColon => {
                if default_at.is_some() && default_end.is_none() {
                    default_end = Some(i);
                }
            }
            t => match bare_word(t).as_deref() {
                Some("CONSTRAINT") | Some("CHECK") => {
                    if first_constraint.is_none() {
                        first_constraint = Some(i);
                    }
                    if default_at.is_some() && default_end.is_none() {
                        default_end = Some(i);
                    }
                }
                Some("DEFAULT") if default_at.is_none() => default_at = Some(i),
                _ => {}
            },
        }
    }
    let (Some(fc), Some(ds)) = (first_constraint, default_at) else {
        return out;
    };
    if ds < fc {
        return out;
    }
    let de = default_end.unwrap_or(out.len());
    let mut moved: Vec<TokenWithSpan> = Vec::with_capacity(out.len());
    moved.extend_from_slice(&out[..fc]);
    moved.extend_from_slice(&out[ds..de]);
    moved.extend_from_slice(&out[fc..ds]);
    moved.extend_from_slice(&out[de..]);
    moved
}

/// `CREATE|DROP|ALTER FUNCTION|PROCEDURE name(p OUT type, ..)`: PG `func_arg` also accepts the mode AFTER the
/// parameter name (`param_name arg_class func_type`), while sqlparser only takes it before. Swap the two
/// tokens (spans stay in place) so the parameter reads `OUT p type`.
fn param_name_before_mode(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let words: Vec<String> = sig.iter().filter_map(|&i| bare_word(&toks[i].token)).take(4).collect();
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    if !matches!(words.as_slice(), ["CREATE" | "DROP" | "ALTER", "FUNCTION" | "PROCEDURE" | "ROUTINE", ..] | ["CREATE", "OR", "REPLACE", "FUNCTION" | "PROCEDURE", ..]) {
        return toks.to_vec();
    }
    let Some(kind_at) = sig.iter().position(|&i| matches!(bare_word(&toks[i].token).as_deref(), Some("FUNCTION" | "PROCEDURE" | "ROUTINE"))) else {
        return toks.to_vec();
    };
    let mut k = kind_at + 1;
    while k < sig.len() && matches!(toks[sig[k]].token, Token::Word(_) | Token::Period) {
        k += 1;
    }
    if k >= sig.len() || !matches!(toks[sig[k]].token, Token::LParen) {
        return toks.to_vec();
    }
    let is_mode = |i: usize| matches!(bare_word(&toks[i].token).as_deref(), Some("IN" | "OUT" | "INOUT" | "VARIADIC"));
    let mut swaps: Vec<(usize, usize)> = Vec::new();
    let mut item: Vec<usize> = Vec::new();
    let mut depth = 0usize;
    for &i in &sig[k + 1..] {
        let closes_item = match toks[i].token {
            Token::LParen => {
                depth += 1;
                false
            }
            Token::RParen if depth == 0 => true,
            Token::RParen => {
                depth -= 1;
                false
            }
            Token::Comma if depth == 0 => true,
            _ => false,
        };
        if !closes_item {
            item.push(i);
            continue;
        }
        if let [a, b, _, ..] = item.as_slice() {
            if matches!(toks[*a].token, Token::Word(_)) && !is_mode(*a) && is_mode(*b) {
                swaps.push((*a, *b));
            }
        }
        item.clear();
        if matches!(toks[i].token, Token::RParen) {
            break;
        }
    }
    if swaps.is_empty() {
        return toks.to_vec();
    }
    let mut out = toks.to_vec();
    for (a, b) in swaps {
        let ta = out[a].token.clone();
        out[a].token = out[b].token.clone();
        out[b].token = ta;
    }
    out
}

/// Insert [`UNNAMED_PARAM_MARKER`] before the type of each unnamed parameter of
/// `CREATE [OR REPLACE] PROCEDURE name(...)`. A parameter is unnamed when the text after its optional
/// mode (IN/OUT/INOUT) and before any `DEFAULT`/`=` is exactly one data type: `integer`,
/// `double precision`, `t`. `x integer` and `x double precision` are named.
fn unnamed_procedure_params(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let head: Vec<String> = sig.iter().filter_map(|&i| bare_word(&toks[i].token)).take(4).collect();
    let head_refs: Vec<&str> = head.iter().map(String::as_str).collect();
    if !matches!(head_refs.as_slice(), ["CREATE", "PROCEDURE", ..] | ["CREATE", "OR", "REPLACE", "PROCEDURE", ..]) {
        return toks.to_vec();
    }
    // The name (`word [. word]*`) follows PROCEDURE; the parameter list opens at the next `(`.
    let Some(proc_at) = sig.iter().position(|&i| bare_word(&toks[i].token).as_deref() == Some("PROCEDURE")) else {
        return toks.to_vec();
    };
    let mut k = proc_at + 1;
    while k < sig.len() && matches!(toks[sig[k]].token, Token::Word(_) | Token::Period) {
        k += 1;
    }
    if k >= sig.len() || !matches!(toks[sig[k]].token, Token::LParen) {
        return toks.to_vec();
    }
    // Split the list on top-level commas; each item is a list of significant token indexes.
    let mut marks: Vec<usize> = Vec::new();
    let mut item: Vec<usize> = Vec::new();
    let mut depth = 0usize;
    for &i in &sig[k + 1..] {
        let closes_list = match toks[i].token {
            Token::LParen => {
                depth += 1;
                false
            }
            Token::RParen if depth == 0 => true,
            Token::RParen => {
                depth -= 1;
                false
            }
            Token::Comma if depth == 0 => true,
            _ => false,
        };
        if !closes_list {
            item.push(i);
            continue;
        }
        if let Some(at) = unnamed_param_at(toks, &item) {
            marks.push(at);
        }
        item.clear();
        if matches!(toks[i].token, Token::RParen) {
            break;
        }
    }
    let mut out = Vec::with_capacity(toks.len() + marks.len());
    for (i, t) in toks.iter().enumerate() {
        if marks.contains(&i) {
            let word = Word { value: UNNAMED_PARAM_MARKER.to_string(), quote_style: Some('"'), keyword: Keyword::NoKeyword };
            out.push(TokenWithSpan::new(Token::Word(word), t.span));
        }
        out.push(t.clone());
    }
    out
}

/// Token index where the unnamed marker goes for one parameter (its type), `None` when the parameter
/// is named or has no type. `item` holds significant token indexes of the parameter.
fn unnamed_param_at(toks: &[TokenWithSpan], item: &[usize]) -> Option<usize> {
    let mode_len = match item.first().and_then(|&i| bare_word(&toks[i].token)).as_deref() {
        Some("IN" | "OUT" | "INOUT") => 1,
        _ => 0,
    };
    let type_toks: Vec<usize> = item
        .get(mode_len..)?
        .iter()
        .copied()
        .take_while(|&i| !matches!(toks[i].token, Token::Eq) && bare_word(&toks[i].token).as_deref() != Some("DEFAULT"))
        .collect();
    let first = *type_toks.first()?;
    let last = *type_toks.last()?;
    let mut parts: Vec<TokenWithSpan> = type_toks.iter().map(|&i| toks[i].clone()).collect();
    parts.push(TokenWithSpan::new(Token::EOF, Span::new(toks[last].span.end, toks[last].span.end)));
    let dialect = PostgreSqlDialect {};
    let mut p = nesting::parser(&dialect, parts).ok()?;
    let is_type_only = p.parse_data_type().is_ok() && matches!(p.peek_token().token, Token::EOF);
    if is_type_only {
        Some(first)
    } else {
        None
    }
}

/// Insert `= TRUE` after each bare option name in the `WITH (...)` list of `CREATE [OR REPLACE]
/// [TEMP|TEMPORARY] [RECURSIVE] [MATERIALIZED] VIEW` (PG `def_elem` without `= arg`, which means
/// boolean true). sqlparser's PostgreSQL option list requires `name = value`, so the bare form is
/// rewritten here; the binder then reads the same value it reads for `name = true`.
fn bare_view_options(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let Some(&first) = sig.first() else {
        return toks.to_vec();
    };
    let word = |k: usize| bare_word(&toks[sig[k]].token);
    if bare_word(&toks[first].token).as_deref() != Some("CREATE") {
        return toks.to_vec();
    }
    let mut view_k = 1;
    while view_k < sig.len() && matches!(word(view_k).as_deref(), Some("OR" | "REPLACE" | "TEMP" | "TEMPORARY" | "RECURSIVE" | "MATERIALIZED")) {
        view_k += 1;
    }
    if view_k >= sig.len() || word(view_k).as_deref() != Some("VIEW") {
        return toks.to_vec();
    }
    // The `WITH (` that follows the view name, before the query (`AS`).
    let with_at = (view_k + 1..sig.len())
        .take_while(|&k| word(k).as_deref() != Some("AS"))
        .find(|&k| word(k).as_deref() == Some("WITH") && sig.get(k + 1).is_some_and(|&j| matches!(toks[j].token, Token::LParen)));
    let Some(with_at) = with_at else {
        return toks.to_vec();
    };
    // Each top-level item of the list that is a single word is a bare option name.
    let mut bare: Vec<usize> = Vec::new();
    let mut item: Vec<usize> = Vec::new();
    let mut depth = 0usize;
    for &i in &sig[with_at + 2..] {
        let closes_item = depth == 0 && matches!(toks[i].token, Token::Comma | Token::RParen);
        if !closes_item {
            match toks[i].token {
                Token::LParen => depth += 1,
                Token::RParen => depth -= 1,
                _ => {}
            }
            item.push(i);
            continue;
        }
        if let [only] = item.as_slice() {
            if matches!(toks[*only].token, Token::Word(_)) {
                bare.push(*only);
            }
        }
        item.clear();
        if matches!(toks[i].token, Token::RParen) {
            break;
        }
    }
    if bare.is_empty() {
        return toks.to_vec();
    }
    let mut out = Vec::with_capacity(toks.len() + 2 * bare.len());
    for (i, t) in toks.iter().enumerate() {
        out.push(t.clone());
        if bare.contains(&i) {
            out.push(TokenWithSpan::new(Token::Eq, t.span));
            out.push(TokenWithSpan::new(Token::make_keyword("TRUE"), t.span));
        }
    }
    out
}

/// Rewrite each `VARIADIC` keyword that starts a call argument (directly after `(` or `,`) into the
/// marker argument [`VARIADIC_MARKER`]. The name of `VARIADIC name => expr` goes into the marker
/// ([`variadic_name`]). Nothing may follow the argument (gram.y `func_application`). Only statements other than `CREATE`/`ALTER`/`DROP` are
/// rewritten: there `VARIADIC` is an argument mode in a function signature, which sqlparser parses.
fn mark_variadic_args(toks: &[TokenWithSpan], src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
    let head: Vec<String> = toks.iter().filter_map(|t| bare_word(&t.token)).take(4).collect();
    let words: Vec<&str> = head.iter().map(String::as_str).collect();
    if is_function_header(&words) || matches!(words.as_slice(), ["ALTER" | "DROP", "FUNCTION" | "PROCEDURE" | "ROUTINE", ..]) {
        return Ok(toks.to_vec());
    }
    let mut out = Vec::with_capacity(toks.len());
    let mut prev: Option<&Token> = None;
    let mut named = None;
    for (i, t) in toks.iter().enumerate() {
        if named == Some(i) {
            continue;
        }
        if matches!(t.token, Token::Whitespace(_)) {
            out.push(t.clone());
            continue;
        }
        let starts_arg = matches!(prev, Some(Token::LParen | Token::Comma));
        if starts_arg && bare_word(&t.token).as_deref() == Some("VARIADIC") {
            if let Some(comma) = argument_end(toks, i + 1).filter(|&end| toks[end].token == Token::Comma) {
                return Err(unexpected_token(toks, comma, src));
            }
            let name = next_significant(toks, i + 1).and_then(|n| match (&toks[n].token, next_significant(toks, n + 1)) {
                (Token::Word(w), Some(arrow)) if toks[arrow].token == Token::RArrow => Some((n, w)),
                _ => None,
            });
            match name {
                // The arrow follows in the text.
                Some((n, w)) => {
                    let quote = if w.quote_style.is_some() { '"' } else { ' ' };
                    out.push(marker_word(&format!("{VARIADIC_MARKER}{quote}{}", w.value), toks[n].span));
                    named = Some(n);
                }
                None => {
                    out.push(marker_word(VARIADIC_MARKER, t.span));
                    out.push(TokenWithSpan::new(Token::RArrow, t.span));
                }
            }
        } else {
            out.push(t.clone());
        }
        prev = Some(&t.token);
    }
    Ok(out)
}

/// The comma, closing parenthesis or `ORDER BY` that ends the argument at `from`.
fn argument_end(toks: &[TokenWithSpan], from: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, t) in toks.iter().enumerate().skip(from) {
        match t.token {
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen | Token::Comma if depth == 0 => return Some(i),
            Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
            Token::SemiColon => return None,
            // The sort keys are not arguments. After a dot the word names a column instead.
            _ if depth == 0
                && bare_word(&t.token).as_deref() == Some("ORDER")
                && next_significant(toks, i + 1).is_some_and(|n| bare_word(&toks[n].token).as_deref() == Some("BY")) =>
            {
                return Some(i);
            }
            _ => {}
        }
    }
    None
}

/// The parameter name in a marker of [`mark_variadic_args`], as it was written.
pub(crate) fn variadic_name(marker: &sqlparser::ast::Ident) -> Option<sqlparser::ast::Ident> {
    let name = marker.value.strip_prefix(VARIADIC_MARKER)?;
    let quote_style = name.starts_with('"').then_some('"');
    let value = name.get(1..).filter(|n| !n.is_empty())?;
    Some(sqlparser::ast::Ident { value: value.to_string(), quote_style, span: marker.span })
}

/// Rewrite `BETWEEN SYMMETRIC low AND high` into `BETWEEN "<SYMMETRIC_MARKER>"(low) AND high`. The lower bound
/// (a PG `b_expr`, so it holds no depth-0 `AND`) ends at the first `AND` outside brackets; when none is found
/// the tokens are left as written and fail as a syntax error at `SYMMETRIC`.
fn mark_between_symmetric(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut out = Vec::with_capacity(toks.len() + 2);
    let mut i = 0;
    while i < toks.len() {
        out.push(toks[i].clone());
        let is_between = bare_word(&toks[i].token).as_deref() == Some("BETWEEN");
        let sym = if is_between { next_significant(toks, i + 1) } else { None };
        let Some(sym) = sym.filter(|&k| bare_word(&toks[k].token).as_deref() == Some("SYMMETRIC")) else {
            i += 1;
            continue;
        };
        let (mut depth, mut case_depth, mut and_at) = (0usize, 0usize, None);
        for (k, t) in toks.iter().enumerate().skip(sym + 1) {
            match &t.token {
                Token::LParen | Token::LBracket => depth += 1,
                Token::RParen | Token::RBracket => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                }
                _ if depth == 0 => match bare_word(&t.token).as_deref() {
                    Some("CASE") => case_depth += 1,
                    Some("END") => case_depth = case_depth.saturating_sub(1),
                    Some("AND") if case_depth == 0 => { and_at = Some(k); break; }
                    _ => {}
                },
                _ => {}
            }
        }
        let Some(and_at) = and_at else {
            i += 1;
            continue;
        };
        out.extend(toks[i + 1..sym].iter().cloned());
        out.push(marker_word(SYMMETRIC_MARKER, toks[sym].span));
        out.push(TokenWithSpan::new(Token::LParen, toks[sym].span));
        out.extend(mark_between_symmetric(&toks[sym + 1..and_at]));
        out.push(TokenWithSpan::new(Token::RParen, toks[and_at].span));
        i = and_at;
    }
    out
}

/// Rewrite the `TRIM` argument forms sqlparser 0.63 cannot express into calls of `ltrim`/`rtrim`/`btrim`
/// (gram.y `trim_list: a_expr FROM expr_list | FROM expr_list | expr_list`, where `TRIM LEADING|TRAILING|BOTH
/// trim_list` is a call of that function on the list): `TRIM([where] FROM list)` and `TRIM(where list, with, commas)`.
/// The plain `TRIM(x)`, `TRIM(x FROM y)` and `TRIM(where x FROM y)` forms are left to sqlparser.
fn trim_list_forms(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut out = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        let open = if bare_word(&toks[i].token).as_deref() == Some("TRIM") {
            next_significant(toks, i + 1).filter(|&p| matches!(toks[p].token, Token::LParen))
        } else {
            None
        };
        let Some(open) = open else {
            out.push(toks[i].clone());
            i += 1;
            continue;
        };
        let mut first = next_significant(toks, open + 1);
        let where_word = first
            .and_then(|k| bare_word(&toks[k].token))
            .filter(|w| matches!(w.as_str(), "BOTH" | "LEADING" | "TRAILING"));
        if where_word.is_some() {
            first = first.and_then(|k| next_significant(toks, k + 1));
        }
        let from_first = first.is_some_and(|k| bare_word(&toks[k].token).as_deref() == Some("FROM"));
        let mut depth = 0usize;
        let (mut close, mut has_comma, mut has_from) = (None, false, false);
        for (k, t) in toks.iter().enumerate().skip(open + 1) {
            match &t.token {
                Token::LParen | Token::LBracket => depth += 1,
                Token::RParen | Token::RBracket => {
                    if depth == 0 {
                        close = Some(k);
                        break;
                    }
                    depth -= 1;
                }
                Token::Comma if depth == 0 => has_comma = true,
                _ if depth == 0 && k > first.unwrap_or(open) && bare_word(&t.token).as_deref() == Some("FROM") => has_from = true,
                _ => {}
            }
        }
        // One operand: `TRIM([where] x)`, which sqlparser reads, so the call stays the SQL syntax.
        if let (Some(from), true, false) = (first, from_first, has_comma) {
            out.extend_from_slice(&toks[i..from]);
            i = from + 1;
            continue;
        }
        let rewrite = from_first || (where_word.is_some() && has_comma && !has_from);
        let (Some(close), Some(first), true) = (close, first, rewrite) else {
            out.push(toks[i].clone());
            i += 1;
            continue;
        };
        let name = match where_word.as_deref() {
            Some("LEADING") => "ltrim",
            Some("TRAILING") => "rtrim",
            _ => "btrim",
        };
        let args_from = if from_first { first + 1 } else { first };
        out.push(TokenWithSpan::new(Token::make_word(name, None), toks[i].span));
        out.push(toks[open].clone());
        out.extend(trim_list_forms(&toks[args_from..close]));
        out.push(toks[close].clone());
        i = close + 1;
    }
    out
}

/// Name of the function that stands for `ROWS FROM (f(..), g(..))` in a FROM list. sqlparser 0.63 has
/// no `ROWS FROM`, so [`mark_rows_from`] rewrites `ROWS FROM` into a call of this (NUL-bearing, hence
/// impossible in a PostgreSQL identifier) table function whose arguments are the member functions;
/// the binder (`from::bind_rows_from`) expands it into one function scan with several functions.
pub const ROWS_FROM_MARKER: &str = "\0pgarbor rows from";

/// Name of the wrapper call that carries a `ROWS FROM` member's column definition list
/// (`f(..) AS (a int, b text)`): argument 0 is the member call, every further argument is
/// `column => CAST(NULL AS type)`.
pub const ROWS_FROM_COLDEF_MARKER: &str = "\0pgarbor rows from coldef";

/// Name of the identifier that stands for the `*` of `(expr).*` (PG `indirection_el: '.' '*'` after a
/// parenthesized expression). sqlparser 0.63's PostgreSQL dialect rejects the form, so [`mark_paren_star`]
/// rewrites `).*` into `)."<marker>"`; the select-list binder turns that field access back into a star
/// expansion of the expression.
pub const STAR_MARKER: &str = "\0pgarbor star";

/// Column name `COPY ... FORCE_QUOTE *` is rewritten to (`FORCE_QUOTE ("<marker>")`); the COPY binder turns it
/// back into `force_quote_all`.
pub const FORCE_QUOTE_ALL_MARKER: &str = "\0pgarbor force_quote_all";

/// A quoted marker word token carrying `span`.
fn marker_word(name: &str, span: Span) -> TokenWithSpan {
    let word = Word { value: name.to_string(), quote_style: Some('"'), keyword: Keyword::NoKeyword };
    TokenWithSpan::new(Token::Word(word), span)
}

/// Rewrite `).*` (a star after a parenthesized expression, `(c).*`, `(f(x)).*`) into `)."<STAR_MARKER>"`.
fn mark_paren_star(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut out = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        out.push(toks[i].clone());
        if matches!(toks[i].token, Token::RParen) {
            let period = next_significant(toks, i + 1).filter(|&p| matches!(toks[p].token, Token::Period));
            let star = period
                .and_then(|p| next_significant(toks, p + 1))
                .filter(|&m| matches!(toks[m].token, Token::Mul));
            if let (Some(p), Some(m)) = (period, star) {
                out.extend(toks[i + 1..=p].iter().cloned());
                out.push(marker_word(STAR_MARKER, toks[m].span));
                i = m + 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// `t.* IS DISTINCT FROM u.*`, `t.*::text`, `ARRAY[t.*]`: a whole-row star that is an operand or an array
/// element is the composite value (PG `columnref`, which only expands a star that is a whole target item).
/// sqlparser ends an expression at the `*`, so the reference is parenthesized there.
fn parenthesize_operand_star(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let is_operator = |j: usize| {
        // Every other punctuation that can follow is an operator, one the user made (`<<<`) included.
        !matches!(toks[j].token, Token::Comma | Token::RParen | Token::RBracket | Token::SemiColon | Token::Period | Token::Word(_) | Token::EOF)
            || matches!(
                bare_word(&toks[j].token).as_deref(),
                Some("IS" | "ISNULL" | "NOTNULL" | "IN" | "NOT" | "BETWEEN" | "AND" | "OR" | "WHEN" | "THEN" | "ELSE" | "END" | "OPERATOR")
            )
    };
    let significant: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let token = |k: usize| significant.get(k).map(|&i| &toks[i].token);
    let mut opens = Vec::new();
    let mut closes = Vec::new();
    // Whether each open parenthesis or bracket is a bracket.
    let mut brackets: Vec<bool> = Vec::new();
    for k in 0..significant.len() {
        match token(k) {
            Some(Token::LBracket) => brackets.push(true),
            Some(Token::LParen) => brackets.push(false),
            Some(Token::RBracket | Token::RParen) => drop(brackets.pop()),
            _ => {}
        }
        let star = k >= 2 && matches!(token(k), Some(Token::Mul)) && matches!(token(k - 1), Some(Token::Period));
        let element = brackets.last() == Some(&true);
        if !star || !(element || significant.get(k + 1).is_some_and(|&j| is_operator(j))) {
            continue;
        }
        // Back over the qualifier: `name`, `schema.name`, `db.schema.name`.
        let mut first = k - 2;
        while first >= 2 && matches!(token(first - 1), Some(Token::Period)) {
            first -= 2;
        }
        if matches!(token(first), Some(Token::Word(_))) {
            opens.push(significant[first]);
            closes.push(significant[k]);
        }
    }
    if opens.is_empty() {
        return toks;
    }
    let mut out = Vec::with_capacity(toks.len() + 2 * opens.len());
    for (i, t) in toks.iter().enumerate() {
        if opens.binary_search(&i).is_ok() {
            out.push(TokenWithSpan { token: Token::LParen, span: t.span });
        }
        out.push(t.clone());
        if closes.binary_search(&i).is_ok() {
            out.push(TokenWithSpan { token: Token::RParen, span: t.span });
        }
    }
    out
}

/// `ORDER BY c.*` (an ORDER BY item that is a table alias with `.*`) is the whole-row reference `c` in PG
/// (`transformColumnRef` outside a target list), which is also what `ORDER BY c` means. sqlparser rejects
/// the `*`, so the `.*` of such an item is dropped. Only a single-word qualifier directly at an item start of
/// an ORDER BY list (same paren depth as the `ORDER BY`) is rewritten.
fn strip_order_by_whole_row_star(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut out = Vec::with_capacity(toks.len());
    // Paren depth of every ORDER BY list that is still open.
    let mut regions: Vec<i32> = Vec::new();
    let mut depth: i32 = 0;
    let mut i = 0;
    while i < toks.len() {
        let t = &toks[i];
        match &t.token {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth -= 1;
                regions.retain(|&d| d <= depth);
            }
            Token::SemiColon => regions.clear(),
            _ => {}
        }
        let word = bare_word(&t.token);
        if let Some(w) = word.as_deref() {
            if w == "ORDER" {
                if let Some(by) = next_significant(toks, i + 1).filter(|&j| bare_word(&toks[j].token).as_deref() == Some("BY")) {
                    out.extend(toks[i..=by].iter().cloned());
                    regions.push(depth);
                    i = by + 1;
                    continue;
                }
            } else if matches!(w, "LIMIT" | "OFFSET" | "FETCH" | "FOR" | "UNION" | "INTERSECT" | "EXCEPT") {
                regions.retain(|&d| d != depth);
            }
        }
        let item_start = regions.last() == Some(&depth)
            && matches!(&t.token, Token::Word(_))
            && out
                .iter()
                .rev()
                .find(|x| !matches!(x.token, Token::Whitespace(_)))
                .map(|x| matches!(x.token, Token::Comma) || bare_word(&x.token).as_deref() == Some("BY"))
                .unwrap_or(false);
        if item_start {
            let period = next_significant(toks, i + 1).filter(|&j| matches!(toks[j].token, Token::Period));
            let star = period.and_then(|j| next_significant(toks, j + 1)).filter(|&j| matches!(toks[j].token, Token::Mul));
            if let Some(m) = star {
                out.push(t.clone());
                i = m + 1;
                continue;
            }
        }
        out.push(t.clone());
        i += 1;
    }
    out
}

/// `EXTERNAL SECURITY DEFINER|INVOKER` (gram.y `opt_external`, SQL-standard noise word in function
/// attributes) means `SECURITY DEFINER|INVOKER`; sqlparser only knows the latter, so `EXTERNAL` is dropped
/// when it directly precedes `SECURITY`.
fn drop_external_security(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut out = Vec::with_capacity(toks.len());
    for (i, t) in toks.iter().enumerate() {
        if bare_word(&t.token).as_deref() == Some("EXTERNAL")
            && next_significant(toks, i + 1).is_some_and(|j| bare_word(&toks[j].token).as_deref() == Some("SECURITY"))
        {
            continue;
        }
        out.push(t.clone());
    }
    out
}

/// If `toks[i..]` starts a `ROWS FROM ( func(..) ..` table function, the indexes of its `(` and its
/// matching `)`. A leading `(SELECT`/`(VALUES`/`(t1 JOIN ..` is a column named `rows` followed by FROM.
fn rows_from_at(toks: &[TokenWithSpan], i: usize) -> Option<(usize, usize)> {
    if bare_word(&toks[i].token).as_deref() != Some("ROWS") {
        return None;
    }
    let from = next_significant(toks, i + 1).filter(|&j| bare_word(&toks[j].token).as_deref() == Some("FROM"))?;
    let open = next_significant(toks, from + 1).filter(|&j| matches!(toks[j].token, Token::LParen))?;
    let mut k = next_significant(toks, open + 1)?;
    if !matches!(toks[k].token, Token::Word(_)) {
        return None;
    }
    // `name (` or `schema . name (`: a function call.
    loop {
        k = next_significant(toks, k + 1)?;
        match toks[k].token {
            Token::LParen => break,
            Token::Period => {
                let w = next_significant(toks, k + 1)?;
                if !matches!(toks[w].token, Token::Word(_)) {
                    return None;
                }
                k = w;
            }
            _ => return None,
        }
    }
    let mut depth = 0usize;
    for (j, t) in toks.iter().enumerate().skip(open) {
        match t.token {
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen | Token::RBracket => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some((open, j));
                }
            }
            _ => {}
        }
    }
    None
}

/// Rewrite `ROWS FROM (f(..) [AS (coldefs)], ..)` into `"<ROWS_FROM_MARKER>"(f(..), ..)`; a member with a
/// column definition list becomes `"<ROWS_FROM_COLDEF_MARKER>"(f(..), col => CAST(NULL AS type), ..)`.
fn mark_rows_from(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut out = Vec::with_capacity(toks.len() + 8);
    let mut i = 0;
    while i < toks.len() {
        let Some((open, close)) = rows_from_at(toks, i) else {
            out.push(toks[i].clone());
            i += 1;
            continue;
        };
        out.push(marker_word(ROWS_FROM_MARKER, toks[i].span));
        out.push(toks[open].clone());
        let mut j = open + 1;
        while j <= close {
            // One member: up to the next top-level comma or the closing parenthesis.
            let mut depth = 0usize;
            let mut k = j;
            let mut as_at: Option<usize> = None;
            while k < close {
                match toks[k].token {
                    Token::LParen | Token::LBracket => depth += 1,
                    Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
                    Token::Comma if depth == 0 => break,
                    _ => {}
                }
                if depth == 0 && as_at.is_none() && bare_word(&toks[k].token).as_deref() == Some("AS") {
                    as_at = Some(k);
                }
                k += 1;
            }
            match as_at.and_then(|a| rows_from_coldef(toks, j, a, k)) {
                Some(rewritten) => out.extend(rewritten),
                None => out.extend(toks[j..k].iter().cloned()),
            }
            if k < close {
                out.push(toks[k].clone());
            }
            j = k + 1;
        }
        out.push(toks[close].clone());
        i = close + 1;
    }
    out
}

/// The wrapper call for the `ROWS FROM` member `toks[start..end]` whose `AS` is at `as_at`; `None` when the
/// tokens after `AS` are not a parenthesized `name type, ..` list (the member is then left as written and
/// sqlparser reports the syntax error).
fn rows_from_coldef(toks: &[TokenWithSpan], start: usize, as_at: usize, end: usize) -> Option<Vec<TokenWithSpan>> {
    let open = next_significant(toks, as_at + 1).filter(|&p| p < end && matches!(toks[p].token, Token::LParen))?;
    let mut close = None;
    let mut depth = 0usize;
    for (j, t) in toks.iter().enumerate().take(end).skip(open) {
        match t.token {
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen | Token::RBracket => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    close = Some(j);
                    break;
                }
            }
            _ => {}
        }
    }
    let close = close?;
    let span = toks[as_at].span;
    let mut out = vec![marker_word(ROWS_FROM_COLDEF_MARKER, span), synth(Token::LParen, span)];
    out.extend(toks[start..as_at].iter().cloned());
    let mut j = open + 1;
    while j < close {
        let mut depth = 0usize;
        let mut k = j;
        while k < close {
            match toks[k].token {
                Token::LParen | Token::LBracket => depth += 1,
                Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
                Token::Comma if depth == 0 => break,
                _ => {}
            }
            k += 1;
        }
        let name = next_significant(toks, j).filter(|&n| n < k && matches!(toks[n].token, Token::Word(_)))?;
        let ty = next_significant(toks, name + 1).filter(|&t| t < k)?;
        out.push(synth(Token::Comma, toks[name].span));
        out.push(toks[name].clone());
        out.push(synth(Token::RArrow, toks[name].span));
        out.push(synth(Token::make_keyword("CAST"), toks[name].span));
        out.push(synth(Token::LParen, toks[name].span));
        out.push(synth(Token::make_keyword("NULL"), toks[name].span));
        out.push(synth(Token::make_keyword("AS"), toks[name].span));
        out.extend(toks[ty..k].iter().cloned());
        out.push(synth(Token::RParen, toks[name].span));
        j = k + 1;
    }
    out.push(synth(Token::RParen, toks[close].span));
    Some(out)
}

/// A synthetic token carrying `span`.
fn synth(token: Token, span: Span) -> TokenWithSpan {
    TokenWithSpan::new(token, span)
}

/// `a_expr AT LOCAL` (gram.y, PG 18): the session time zone. sqlparser has no such form, so it is rewritten to
/// `AT TIME ZONE current_setting('TimeZone')`, which converts to the same zone.
/// `DROP GROUP role` is the legacy spelling of `DROP ROLE role` (PG `DropRoleStmt` takes both keywords).
/// sqlparser knows only `ROLE`, so the word is rewritten in place; the span keeps error positions.
fn drop_group_as_role(mut toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    if let Some(first) = next_significant(&toks, 0).filter(|&d| bare_word(&toks[d].token).as_deref() == Some("DROP")) {
        if let Some(g) = next_significant(&toks, first + 1).filter(|&g| bare_word(&toks[g].token).as_deref() == Some("GROUP")) {
            let span = toks[g].span;
            toks[g] = TokenWithSpan::new(Token::make_word("ROLE", None), span);
        }
    }
    toks
}

fn at_local(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        if bare_word(&toks[i].token).as_deref() == Some("AT") {
            if let Some(n) = next_significant(&toks, i + 1).filter(|&n| bare_word(&toks[n].token).as_deref() == Some("LOCAL")) {
                let span = toks[n].span;
                out.push(toks[i].clone());
                out.push(TokenWithSpan::new(Token::make_word("TIME", None), span));
                out.push(TokenWithSpan::new(Token::make_word("ZONE", None), span));
                out.push(TokenWithSpan::new(Token::make_word("current_setting", None), span));
                out.push(TokenWithSpan::new(Token::LParen, span));
                out.push(TokenWithSpan::new(Token::SingleQuotedString("TimeZone".to_string()), span));
                out.push(TokenWithSpan::new(Token::RParen, span));
                i = n + 1;
                continue;
            }
        }
        out.push(toks[i].clone());
        i += 1;
    }
    out
}

/// Marker qualifiers for the table hints that carry a `TABLESAMPLE` clause to the binder. They contain a
/// NUL, so user SQL cannot spell them.
pub const TABLESAMPLE_MARKER: &str = "\0pgarbor tablesample";
pub const REPEATABLE_MARKER: &str = "\0pgarbor repeatable";

/// sqlparser knows only fixed method names, one argument and a literal seed, so `relation [alias]
/// TABLESAMPLE method(args) [REPEATABLE (seed)]` becomes the table hint
/// `WITH ("<TABLESAMPLE_MARKER>".method(args) [, "<REPEATABLE_MARKER>"(seed)])`, which sits in the same
/// place. A clause after a subquery or function call is PostgreSQL's syntax error.
fn mark_tablesample(toks: Vec<TokenWithSpan>, src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        let error_at = |token: &TokenWithSpan, near: &str| {
            let mut e = diag::syntax_error_near(near, None);
            e.position = src.char_pos(token.span.start);
            e
        };
        if let Some(close) = empty_tablesample_at(&toks, i) {
            return Err(error_at(&toks[close], ")"));
        }
        let Some((open, close)) = tablesample_at(&toks, i) else {
            out.push(toks[i].clone());
            i += 1;
            continue;
        };
        if !follows_relation(&out) {
            return Err(error_at(&toks[i], bare_word_as_written(&toks[i].token)));
        }
        let span = toks[i].span;
        let punct = |t: Token| TokenWithSpan::new(t, span);
        out.push(TokenWithSpan::new(Token::make_keyword("WITH"), span));
        out.push(punct(Token::LParen));
        out.push(marker_word(TABLESAMPLE_MARKER, span));
        out.push(punct(Token::Period));
        out.extend(toks[i + 1..=close].iter().cloned());
        i = close + 1;
        let repeat = next_significant(&toks, i).filter(|&j| bare_word(&toks[j].token).as_deref() == Some("REPEATABLE"));
        if let Some((kw, arg_open, arg_close)) = repeat.and_then(|kw| {
            let o = next_significant(&toks, kw + 1).filter(|&p| matches!(toks[p].token, Token::LParen))?;
            Some((kw, o, closing_paren(&toks, o)?))
        }) {
            out.push(punct(Token::Comma));
            out.push(marker_word(REPEATABLE_MARKER, toks[kw].span));
            out.extend(toks[arg_open..=arg_close].iter().cloned());
            i = arg_close + 1;
        }
        debug_assert!(open < close);
        out.push(punct(Token::RParen));
    }
    Ok(out)
}

/// `TABLESAMPLE name[.name] ( non-empty )` at `i`: the argument list's parentheses.
fn tablesample_at(toks: &[TokenWithSpan], i: usize) -> Option<(usize, usize)> {
    if bare_word(&toks[i].token).as_deref() != Some("TABLESAMPLE") {
        return None;
    }
    if is_column_label(toks, i) {
        return None;
    }
    let mut k = next_significant(toks, i + 1)?;
    // A reserved word after it starts the next clause, so `tablesample` was a column label:
    // `SELECT 1 tablesample FROM (...)`.
    if bare_word(&toks[k].token).is_some_and(|w| {
        matches!(w.as_str(), "EXCEPT" | "FROM" | "INTERSECT" | "RETURNING" | "UNION" | "WHERE" | "WINDOW")
    }) {
        return None;
    }
    loop {
        if !matches!(toks[k].token, Token::Word(_)) {
            return None;
        }
        k = next_significant(toks, k + 1)?;
        match toks[k].token {
            Token::Period => k = next_significant(toks, k + 1)?,
            Token::LParen => break,
            _ => return None,
        }
    }
    let close = closing_paren(toks, k)?;
    next_significant(toks, k + 1).filter(|&j| j < close)?;
    Some((k, close))
}

/// The `)` of `TABLESAMPLE name ()`: the grammar requires at least one argument.
fn empty_tablesample_at(toks: &[TokenWithSpan], i: usize) -> Option<usize> {
    if bare_word(&toks[i].token).as_deref() != Some("TABLESAMPLE") || is_column_label(toks, i) {
        return None;
    }
    let name = next_significant(toks, i + 1).filter(|&j| matches!(toks[j].token, Token::Word(_)))?;
    let open = next_significant(toks, name + 1).filter(|&j| matches!(toks[j].token, Token::LParen))?;
    next_significant(toks, open + 1).filter(|&j| matches!(toks[j].token, Token::RParen))
}

/// Whether the word at `i` follows `AS` or `.`, where any keyword is a name.
fn is_column_label(toks: &[TokenWithSpan], i: usize) -> bool {
    let previous = toks[..i].iter().rev().find(|t| !matches!(t.token, Token::Whitespace(_)));
    previous.is_some_and(|t| matches!(t.token, Token::Period) || bare_word(&t.token).as_deref() == Some("AS"))
}

fn bare_word_as_written(token: &Token) -> &str {
    match token {
        Token::Word(w) => &w.value,
        _ => "TABLESAMPLE",
    }
}

fn closing_paren(toks: &[TokenWithSpan], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (k, t) in toks.iter().enumerate().skip(open) {
        match t.token {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(k);
                }
            }
            _ => {}
        }
    }
    None
}

/// Whether the tokens so far can end a `relation_expr opt_alias_clause`, as opposed to a subquery or
/// function call (with or without alias).
fn follows_relation(out: &[TokenWithSpan]) -> bool {
    let sig: Vec<&Token> = out.iter().map(|t| &t.token).filter(|t| !matches!(t, Token::Whitespace(_))).collect();
    let mut end = sig.len();
    // Walk back over `[AS] alias [(columns)]` to the closing parenthesis, if any.
    let is_word = |i: usize| matches!(sig.get(i), Some(Token::Word(_)));
    let word_is = |i: usize, w: &str| matches!(sig.get(i), Some(Token::Word(x)) if x.quote_style.is_none() && x.value.eq_ignore_ascii_case(w));
    if end > 0 && is_word(end - 1) {
        end -= 1;
        if end > 0 && word_is(end - 1, "AS") {
            end -= 1;
        }
    }
    if end == 0 || !matches!(sig[end - 1], Token::RParen) {
        return true;
    }
    let mut depth = 0usize;
    let mut q = end;
    while q > 0 {
        q -= 1;
        match sig[q] {
            Token::RParen => depth += 1,
            Token::LParen => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            _ => {}
        }
    }
    if q == 0 {
        return false;
    }
    // `ONLY (t)`, or a column alias list after `relation [AS] alias`.
    if word_is(q - 1, "ONLY") {
        return true;
    }
    q >= 2
        && is_word(q - 1)
        && (matches!(sig[q - 2], Token::Mul)
            // `ONLY (t) alias (columns)`
            || (matches!(sig[q - 2], Token::RParen) && q >= 5 && word_is(q - 5, "ONLY"))
            || (is_word(q - 2) && !["FROM", "JOIN", "LATERAL"].iter().any(|w| word_is(q - 2, w))))
}

/// Index of the next token at or after `from` that is not whitespace or a comment.
fn next_significant(toks: &[TokenWithSpan], from: usize) -> Option<usize> {
    (from..toks.len()).find(|&j| !matches!(toks[j].token, Token::Whitespace(_)))
}

/// Name of the marker identifier that stands for the indirection (subscript or field) of a column in an
/// UPDATE `SET` target (`SET a[2] = ..`, `SET c.f = ..`) or an INSERT column list (`INSERT INTO t
/// (b[1:3], c.x)`). sqlparser 0.63 parses neither form there, so [`mark_subscript_targets`] rewrites
/// them: in a `SET` target the indirection becomes `.<marker>` (a qualified name the binder rejects
/// with 0A000 SQL-14), and in an INSERT column list the whole entry becomes one quoted identifier that
/// `update_delete`/`insert` reject with 0A000. Like the other markers it holds a NUL, which PostgreSQL
/// identifiers cannot contain.
pub const SUBSCRIPT_TARGET_MARKER: &str = "\0pgarbor subscript target";

/// Prefix of the identifier that stands for one indirected INSERT column-list entry (`INSERT INTO t
/// (b[1:3], c.x)`). The identifier is this prefix followed by the entry's source text, which
/// `binder::insert` parses with [`parse_expr_text`] into the column name and its subscripts and fields.
/// It extends [`SUBSCRIPT_TARGET_MARKER`], so a check for that prefix finds both forms.
pub const INSERT_TARGET_MARKER: &str = "\0pgarbor subscript target\0insert: ";

/// Function name that carries a subscripted SET assignment. `SET p[1] = v` is rewritten to
/// `p."<marker>" = "<this>"(p[1], v)` so that the subscripts and the value keep their source positions.
pub const SUBSCRIPT_ASSIGN_MARKER: &str = "\0pgarbor subscript assign";

/// One indirected target found by [`scan_target_list`]: (name token index, first suffix token index,
/// last suffix token index, INSERT column list (the whole entry is replaced)).
type IndirectedTarget = (usize, usize, usize, bool);

/// Whether an `INSERT INTO` is anywhere in the statement: it may follow `WITH`, `EXPLAIN` or
/// `PREPARE`, or be inside a CTE.
fn has_insert(toks: &[TokenWithSpan]) -> bool {
    let mut words = toks.iter().filter(|t| !matches!(t.token, Token::Whitespace(_))).map(|t| bare_word(&t.token));
    let mut previous = None;
    words.any(|word| std::mem::replace(&mut previous, word.clone()).as_deref() == Some("INSERT") && word.as_deref() == Some("INTO"))
}

/// Whether the `ON <word>` whose word is at `conflict` opens INSERT's `ON CONFLICT` clause, not a join
/// condition that starts with a function or column named `conflict`: the clause reads `DO`,
/// `(..) DO` or `(..) WHERE predicate DO`.
fn is_conflict_clause(toks: &[TokenWithSpan], conflict: usize) -> bool {
    let word = |i: usize| bare_word(&toks[i].token);
    if word(conflict).as_deref() != Some("CONFLICT") {
        return false;
    }
    let Some(open) = next_significant(toks, conflict + 1) else { return false };
    if !matches!(toks[open].token, Token::LParen) {
        // `ON CONFLICT DO ..` or `ON CONFLICT ON CONSTRAINT name DO ..`.
        return matches!(word(open).as_deref(), Some("DO" | "ON"));
    }
    let mut depth = 0usize;
    let close = (open..toks.len()).find(|&i| {
        match toks[i].token {
            Token::LParen => depth += 1,
            Token::RParen => depth -= 1,
            _ => {}
        }
        depth == 0
    });
    let Some(after) = close.and_then(|c| next_significant(toks, c + 1)) else { return false };
    match word(after).as_deref() {
        Some("DO") => true,
        // A join condition may be followed by WHERE too: the clause's own predicate ends in DO.
        Some("WHERE") => {
            let mut depth = 0usize;
            for i in after + 1..toks.len() {
                match toks[i].token {
                    Token::LParen => depth += 1,
                    Token::RParen if depth == 0 => return false,
                    Token::RParen => depth -= 1,
                    Token::SemiColon => return false,
                    _ if depth > 0 => {}
                    _ => match word(i).as_deref() {
                        Some("DO") => return true,
                        Some("ON") if next_significant(toks, i + 1).is_some_and(|n| word(n).as_deref() == Some("CONFLICT")) => {
                            return false
                        }
                        _ => {}
                    },
                }
            }
            false
        }
        _ => false,
    }
}

/// sqlparser reads the `ON` of `ON CONFLICT` as a column label where it follows the select list of
/// the inserted query (`ON` is no label in PostgreSQL). `LIMIT ALL`, which leaves no trace in the
/// tree, closes such a list; after any other clause the word is not at risk.
fn end_select_list_before_on_conflict(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    if !has_insert(&toks) {
        return toks;
    }
    let found: Vec<usize> = (0..toks.len())
        .filter(|&on| {
            bare_word(&toks[on].token).as_deref() == Some("ON")
                && next_significant(&toks, on + 1).is_some_and(|c| is_conflict_clause(&toks, c))
                && follows_select_list(&toks[..on])
        })
        .collect();
    if found.is_empty() {
        return toks;
    }
    let mut out = Vec::with_capacity(toks.len() + 4 * found.len());
    let mut at = 0;
    for on in found {
        out.extend_from_slice(&toks[at..on]);
        let span = toks[on].span;
        for word in ["LIMIT", "ALL"] {
            out.push(TokenWithSpan::new(Token::make_keyword(word), span));
            out.push(TokenWithSpan::new(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space), span));
        }
        at = on;
    }
    out.extend_from_slice(&toks[at..]);
    out
}

/// Whether the last clause of the query that `toks` ends in is its select list.
fn follows_select_list(toks: &[TokenWithSpan]) -> bool {
    let mut depth = 0usize;
    let mut words = toks.iter().rev().filter(|t| !matches!(t.token, Token::Whitespace(_))).peekable();
    while let Some(t) = words.next() {
        match t.token {
            Token::RParen => depth += 1,
            Token::LParen if depth == 0 => return false,
            Token::LParen => depth -= 1,
            _ if depth > 0 => {}
            _ => match bare_word(&t.token).as_deref() {
                Some("SELECT") => return true,
                // Not the `FROM` of `IS DISTINCT FROM`.
                Some("FROM") if words.peek().is_some_and(|p| bare_word(&p.token).as_deref() == Some("DISTINCT")) => {}
                Some("FROM" | "WHERE" | "GROUP" | "HAVING" | "WINDOW" | "ORDER" | "LIMIT" | "OFFSET" | "FETCH" | "VALUES") => return false,
                _ => {}
            },
        }
    }
    false
}

/// Name of the marker identifier that stands for one expression element of an `INSERT .. ON CONFLICT
/// (elem, ..)` inference list (PG `index_elem` with an expression, `gram.y`). sqlparser 0.63's
/// `ConflictTarget::Columns` takes identifiers only, so [`mark_conflict_expressions`] replaces such an
/// element with one quoted identifier: this prefix followed by the element's source text, which
/// `binder::on_conflict` parses and binds. Like the other markers it holds a NUL.
pub const CONFLICT_EXPR_MARKER: &str = "\0pgarbor conflict expr\0";

/// Marker identifier standing for the missing inference specification of `ON CONFLICT DO UPDATE`
/// (PG `transformOnConflictArbiter`). Its span is the `ON` keyword, so the binder can position the
/// 42601 error there. Like the other markers it holds a NUL.
pub const CONFLICT_NO_TARGET_MARKER: &str = "\0pgarbor conflict no-target\0";

/// Insert a [`CONFLICT_NO_TARGET_MARKER`] inference list into every `ON CONFLICT DO UPDATE` of an INSERT
/// that has none, so that `ON CONFLICT (marker) DO UPDATE` parses and the binder can report the error at
/// the `ON` keyword. `ON CONFLICT DO NOTHING` and other statements are unchanged.
/// A column-level `PRIMARY KEY` or `UNIQUE` followed by `ENFORCED` or `NOT ENFORCED`: PG's
/// `transformConstraintAttrs` allows enforceability only after a CHECK or FOREIGN KEY, so the attribute is
/// misplaced (42601, at the attribute). A table constraint `UNIQUE (cols) NOT ENFORCED` is left alone.
fn misplaced_key_enforced(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    for k in 0..sig.len() {
        let key_end = match word(k).as_deref() {
            Some("UNIQUE") => k + 1,
            Some("PRIMARY") if word(k + 1).as_deref() == Some("KEY") => k + 2,
            _ => continue,
        };
        // `t.unique enforced` is a column and its alias.
        if k > 0 && (matches!(toks[sig[k - 1]].token, Token::Period) || word(k - 1).as_deref() == Some("AS")) {
            continue;
        }
        let (what, at) = match word(key_end).as_deref() {
            Some("ENFORCED") => ("ENFORCED", key_end),
            Some("NOT") if word(key_end + 1).as_deref() == Some("ENFORCED") => ("NOT ENFORCED", key_end),
            _ => continue,
        };
        let mut e = PgError::syntax(format!("misplaced {what} clause"), None);
        e.position = src.pos_of_span(toks[sig[at]].span);
        return Err(e);
    }
    Ok(())
}

/// gram.y `relation_expr`: `ONLY '(' qualified_name ')'` names the same relation as `ONLY qualified_name`. ONLY is
/// reserved, so a bare `ONLY (` is always this form, and the parentheses are dropped before sqlparser reads it.
fn only_parenthesized_names(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let mut remove: Vec<usize> = Vec::new();
    for (k, &i) in sig.iter().enumerate() {
        if bare_word(&toks[i].token).as_deref() != Some("ONLY") {
            continue;
        }
        let Some(&open) = sig.get(k + 1) else { continue };
        if !matches!(toks[open].token, Token::LParen) {
            continue;
        }
        let mut n = k + 2;
        let close = loop {
            if !sig.get(n).is_some_and(|&j| ident_text(&toks[j].token).is_some()) {
                break None;
            }
            n += 1;
            match sig.get(n) {
                Some(&j) if matches!(toks[j].token, Token::Period) => n += 1,
                Some(&j) if matches!(toks[j].token, Token::RParen) => break Some(j),
                _ => break None,
            }
        };
        if let Some(close) = close {
            remove.push(open);
            remove.push(close);
        }
    }
    if remove.is_empty() {
        return toks;
    }
    toks.into_iter().enumerate().filter(|(i, _)| !remove.contains(i)).map(|(_, t)| t).collect()
}

/// gram.y `ConstraintAttributeSpec` takes `NOT VALID` among the other attributes in any order, but sqlparser
/// reads `NOT VALID` only after a whole table constraint. In an ALTER TABLE action, a `NOT VALID` that is
/// followed by another attribute (`NOT VALID NOT ENFORCED`) moves to the end of its action, where sqlparser
/// reads it.
fn not_valid_last(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if word(0).as_deref() != Some("ALTER") || word(1).as_deref() != Some("TABLE") {
        return toks;
    }
    let attribute_after = |k: usize| {
        matches!(word(k).as_deref(), Some("NOT" | "ENFORCED" | "DEFERRABLE" | "INITIALLY" | "DEFERRED" | "IMMEDIATE"))
    };
    // The first action follows `ALTER TABLE [IF EXISTS] [ONLY] name [*]`, where name may be `ONLY (name)`.
    let mut action = {
        let is = |j: usize, t: fn(&Token) -> bool| sig.get(j).is_some_and(|&i| t(&toks[i].token));
        let mut j = 2;
        if word(j).as_deref() == Some("IF") && word(j + 1).as_deref() == Some("EXISTS") {
            j += 2;
        }
        let only = word(j).as_deref() == Some("ONLY");
        if only {
            j += 1;
        }
        if only && is(j, |t| matches!(t, Token::LParen)) {
            let mut depth = 0i32;
            while j < sig.len() {
                match toks[sig[j]].token {
                    Token::LParen => depth += 1,
                    Token::RParen => depth -= 1,
                    _ => {}
                }
                j += 1;
                if depth == 0 {
                    break;
                }
            }
        } else {
            j += 1;
            while is(j, |t| matches!(t, Token::Period)) {
                j += 2;
            }
        }
        if is(j, |t| matches!(t, Token::Mul)) {
            j += 1;
        }
        j
    };
    // Each (start, end) pair in significant tokens: `NOT VALID` at start, the action's end token at end.
    let mut moves: Vec<(usize, usize, usize)> = Vec::new();
    let mut k = 0;
    // Constraint attributes stand outside every parenthesis; `NOT valid` inside one is an expression.
    let mut level = 0i32;
    while k + 2 < sig.len() {
        match toks[sig[k]].token {
            Token::LParen => level += 1,
            Token::RParen => level -= 1,
            Token::Comma if level == 0 => action = k + 1,
            _ => {}
        }
        // Only ADD CONSTRAINT and ALTER CONSTRAINT actions take constraint attributes. In `ALTER COLUMN c TYPE t
        // USING NOT c NOT IN (...)` the `NOT c` is an expression, and it stays where it is.
        let constraint_action = (word(action).as_deref() == Some("ADD") && word(action + 1).as_deref() != Some("COLUMN"))
            || (word(action).as_deref() == Some("ALTER") && word(action + 1).as_deref() == Some("CONSTRAINT"));
        let not_valid = word(k).as_deref() == Some("NOT") && word(k + 1).as_deref() == Some("VALID");
        if level == 0 && not_valid && constraint_action && attribute_after(k + 2) {
            let mut depth = 0i32;
            let mut end = k + 2;
            while end < sig.len() {
                match &toks[sig[end]].token {
                    Token::LParen => depth += 1,
                    Token::RParen if depth == 0 => break,
                    Token::RParen => depth -= 1,
                    Token::Comma | Token::SemiColon if depth == 0 => break,
                    _ => {}
                }
                end += 1;
            }
            moves.push((k, k + 1, end));
            k = end;
        } else {
            k += 1;
        }
    }
    if moves.is_empty() {
        return toks;
    }
    // Insert each moved pair before the token that ends its action (`sig.len()` = end of the statement).
    let mut skip = vec![false; sig.len()];
    let mut insert_before: Vec<Vec<(usize, usize)>> = vec![Vec::new(); sig.len() + 1];
    for (start, valid, end) in moves {
        skip[start] = true;
        skip[valid] = true;
        insert_before[end].push((start, valid));
    }
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let space = |span| TokenWithSpan::new(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space), span);
    for (p, &i) in sig.iter().enumerate() {
        for &(start, valid) in &insert_before[p] {
            out.push(space(toks[i].span));
            out.push(toks[sig[start]].clone());
            out.push(space(toks[i].span));
            out.push(toks[sig[valid]].clone());
        }
        if !skip[p] {
            out.push(toks[i].clone());
        }
    }
    for &(start, valid) in &insert_before[sig.len()] {
        out.push(space(toks[sig[sig.len() - 1]].span));
        out.push(toks[sig[start]].clone());
        out.push(space(toks[sig[sig.len() - 1]].span));
        out.push(toks[sig[valid]].clone());
    }
    out
}

fn mark_conflict_without_target(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let is_insert = has_insert(toks);
    if !is_insert {
        return toks.to_vec();
    }
    // (conflict token index, ON token span) for each bare `ON CONFLICT DO UPDATE`.
    let mut sites: Vec<(usize, Span)> = Vec::new();
    for on in 0..toks.len() {
        if bare_word(&toks[on].token).as_deref() != Some("ON") {
            continue;
        }
        let Some(conflict) = next_significant(toks, on + 1) else { continue };
        if !is_conflict_clause(toks, conflict) {
            continue;
        }
        let Some(do_kw) = next_significant(toks, conflict + 1) else { continue };
        if bare_word(&toks[do_kw].token).as_deref() != Some("DO") {
            continue;
        }
        let Some(update) = next_significant(toks, do_kw + 1) else { continue };
        if bare_word(&toks[update].token).as_deref() == Some("UPDATE") {
            sites.push((conflict, toks[on].span));
        }
    }
    if sites.is_empty() {
        return toks.to_vec();
    }
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len() + 3 * sites.len());
    let mut at = 0usize;
    for (conflict, on_span) in sites {
        out.extend_from_slice(&toks[at..=conflict]);
        out.push(TokenWithSpan::new(Token::LParen, on_span));
        out.push(TokenWithSpan::new(Token::make_word(CONFLICT_NO_TARGET_MARKER, Some('"')), on_span));
        out.push(TokenWithSpan::new(Token::RParen, on_span));
        at = conflict + 1;
    }
    out.extend_from_slice(&toks[at..]);
    out
}

/// Marks the opening of a nonempty inference list. sqlparser has no span for ConflictTarget.
pub const CONFLICT_TARGET_MARKER: &str = "\0pgarbor conflict target\0";

fn mark_conflict_target_positions(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut sites = Vec::new();
    for on in 0..toks.len() {
        if bare_word(&toks[on].token).as_deref() != Some("ON") {
            continue;
        }
        let Some(conflict) = next_significant(toks, on + 1) else { continue };
        if !is_conflict_clause(toks, conflict) {
            continue;
        }
        let Some(open) = next_significant(toks, conflict + 1) else { continue };
        if matches!(toks[open].token, Token::LParen)
            && next_significant(toks, open + 1).is_some_and(|first| !matches!(toks[first].token, Token::RParen | Token::EOF))
        {
            sites.push(open);
        }
    }
    let mut out = Vec::with_capacity(toks.len() + 2 * sites.len());
    let mut at = 0;
    for open in sites {
        let span = toks[open].span;
        out.extend_from_slice(&toks[at..=open]);
        out.push(TokenWithSpan::new(Token::make_word(CONFLICT_TARGET_MARKER, Some('"')), span));
        out.push(TokenWithSpan::new(Token::Comma, span));
        at = open + 1;
    }
    out.extend_from_slice(&toks[at..]);
    out
}

/// Rewrite the expression elements of the `ON CONFLICT (elem, ..)` inference lists of an INSERT into
/// [`CONFLICT_EXPR_MARKER`] identifiers. A plain identifier element is left alone, and so is an element
/// sqlparser does not read as one expression (its syntax error is reported as before). An element with
/// trailing index options (operator class, ordering) is 0A000 SQL-27. Other statements are unchanged.
fn mark_conflict_expressions(toks: &[TokenWithSpan], src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
    let is_insert = has_insert(toks);
    if !is_insert {
        return Ok(toks.to_vec());
    }
    // (first, last) significant token index of each expression element, with its marker token.
    let mut found: Vec<(usize, usize, TokenWithSpan)> = Vec::new();
    for on in 0..toks.len() {
        if bare_word(&toks[on].token).as_deref() != Some("ON") {
            continue;
        }
        let Some(conflict) = next_significant(toks, on + 1) else { continue };
        if !is_conflict_clause(toks, conflict) {
            continue;
        }
        let Some(open) = next_significant(toks, conflict + 1) else { continue };
        if matches!(toks[open].token, Token::LParen) {
            scan_conflict_elements(toks, open, src, &mut found)?;
        }
    }
    if found.is_empty() {
        return Ok(toks.to_vec());
    }
    found.sort_unstable_by_key(|f| f.0);
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut at = 0usize;
    for (first, last, marker) in found {
        out.extend_from_slice(&toks[at..first]);
        out.push(marker);
        at = last + 1;
    }
    out.extend_from_slice(&toks[at..]);
    Ok(out)
}

/// The name in `schema.substring(...)` is that of an ordinary function (gram.y `func_name`): only without a schema
/// do these words open a call with a syntax of its own.
fn qualified_function_names(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut out = toks.to_vec();
    for i in 1..out.len() {
        let called = next_significant(toks, i + 1).is_some_and(|open| matches!(toks[open].token, Token::LParen));
        if !matches!(toks[i - 1].token, Token::Period) || !called {
            continue;
        }
        if let Token::Word(w) = &mut out[i].token {
            if matches!(
                w.keyword,
                Keyword::SUBSTRING | Keyword::SUBSTR | Keyword::POSITION | Keyword::OVERLAY | Keyword::TRIM | Keyword::EXTRACT | Keyword::CEIL | Keyword::FLOOR
            ) {
                w.keyword = Keyword::NoKeyword;
            }
        }
    }
    out
}

/// `substring(string SIMILAR pattern ESCAPE escape)` (gram.y `substr_list`) is the three-argument call
/// `substring(string, pattern, escape)`: inside a `substring(..)` call, a depth-1 `SIMILAR` (not
/// `SIMILAR TO`) and the `ESCAPE` after it become `FROM` and `FOR`, the same call to PostgreSQL, which
/// sqlparser 0.63 can read.
fn substring_similar_args(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut out: Vec<TokenWithSpan> = toks.to_vec();
    let mut i = 0usize;
    while i < toks.len() {
        if bare_word(&toks[i].token).as_deref() != Some("SUBSTRING") {
            i += 1;
            continue;
        }
        let Some(open) = next_significant(toks, i + 1) else { break };
        if !matches!(toks[open].token, Token::LParen) {
            i += 1;
            continue;
        }
        let mut depth = 0usize;
        let mut after_similar = false;
        let mut k = open;
        while k < toks.len() {
            match &toks[k].token {
                Token::LParen | Token::LBracket => depth += 1,
                Token::RParen | Token::RBracket => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        break;
                    }
                }
                Token::Word(_) if depth == 1 => {
                    let w = bare_word(&toks[k].token);
                    if w.as_deref() == Some("SIMILAR") {
                        let next_is_to = next_significant(toks, k + 1)
                            .is_some_and(|n| bare_word(&toks[n].token).as_deref() == Some("TO"));
                        if !next_is_to {
                            out[k].token = Token::make_keyword("FROM");
                            after_similar = true;
                        }
                    } else if after_similar && w.as_deref() == Some("ESCAPE") {
                        out[k].token = Token::make_keyword("FOR");
                        after_similar = false;
                    }
                }
                _ => {}
            }
            k += 1;
        }
        i = open + 1;
    }
    out
}

/// Name prefix of the marker identifier that stands for the `WHERE index_predicate` of an `ON CONFLICT
/// (cols) WHERE pred` inference clause. sqlparser 0.63 has no field for it, so [`mark_conflict_where`]
/// removes the predicate and appends this prefix plus the predicate's source text as one more element
/// of the inference list; `binder::on_conflict` parses and binds it.
pub const CONFLICT_WHERE_MARKER: &str = "\0pgarbor conflict where\0";

/// Move the `WHERE index_predicate` that follows an `ON CONFLICT (..)` inference list into the list as a
/// [`CONFLICT_WHERE_MARKER`] element. Other statements, and clauses without a predicate, are unchanged.
fn mark_conflict_where(toks: &[TokenWithSpan], src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
    let is_insert = has_insert(toks);
    if !is_insert {
        return Ok(toks.to_vec());
    }
    // (close paren index, last predicate token index, marker token)
    let mut found: Vec<(usize, usize, TokenWithSpan)> = Vec::new();
    for on in 0..toks.len() {
        if bare_word(&toks[on].token).as_deref() != Some("ON") {
            continue;
        }
        let Some(conflict) = next_significant(toks, on + 1) else { continue };
        if !is_conflict_clause(toks, conflict) {
            continue;
        }
        let Some(open) = next_significant(toks, conflict + 1) else { continue };
        if !matches!(toks[open].token, Token::LParen) {
            continue;
        }
        let mut depth = 0usize;
        let mut close = None;
        let mut i = open;
        while i < toks.len() {
            match toks[i].token {
                Token::LParen | Token::LBracket => depth += 1,
                Token::RParen | Token::RBracket => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        close = Some(i);
                        break;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        let Some(close) = close else { continue };
        let Some(wh) = next_significant(toks, close + 1) else { continue };
        if bare_word(&toks[wh].token).as_deref() != Some("WHERE") {
            continue;
        }
        let Some(first) = next_significant(toks, wh + 1) else { continue };
        // The predicate ends before the depth-0 `DO` that starts the action.
        let mut depth = 0usize;
        let mut last = None;
        let mut end = None;
        let mut k = first;
        while k < toks.len() {
            match &toks[k].token {
                Token::Whitespace(_) => {}
                Token::LParen | Token::LBracket => depth += 1,
                Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
                Token::Word(_) if depth == 0 && bare_word(&toks[k].token).as_deref() == Some("DO") => {
                    end = Some(k);
                    break;
                }
                _ => {}
            }
            if !matches!(toks[k].token, Token::Whitespace(_)) {
                last = Some(k);
            }
            k += 1;
        }
        let (Some(last), Some(_)) = (last, end) else { continue };
        if last < first {
            continue;
        }
        let (start, _) = token_bytes(src, &toks[first].span)?;
        let (_, stop) = token_bytes(src, &toks[last].span)?;
        let marker = format!("{CONFLICT_WHERE_MARKER}{}", src.slice(start, stop));
        let span = Span::new(toks[first].span.start, toks[last].span.end);
        found.push((close, last, TokenWithSpan::new(Token::make_word(&marker, Some('"')), span)));
    }
    if found.is_empty() {
        return Ok(toks.to_vec());
    }
    found.sort_unstable_by_key(|f| f.0);
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut at = 0usize;
    for (close, last, marker) in found {
        out.extend_from_slice(&toks[at..close]);
        let span = marker.span;
        out.push(TokenWithSpan::new(Token::Comma, span));
        out.push(marker);
        out.push(TokenWithSpan::new(Token::RParen, span));
        at = last + 1;
    }
    out.extend_from_slice(&toks[at..]);
    Ok(out)
}

/// Visit the elements of the inference list whose `(` is token `open` (module of
/// [`mark_conflict_expressions`]). Elements are separated by depth-0 commas and end at the matching `)`.
fn scan_conflict_elements(
    toks: &[TokenWithSpan],
    open: usize,
    src: &SourceMap,
    found: &mut Vec<(usize, usize, TokenWithSpan)>,
) -> Result<()> {
    let mut elem: Option<(usize, usize)> = None;
    let mut depth = 0usize;
    let mut i = open + 1;
    while i < toks.len() {
        let t = &toks[i].token;
        if matches!(t, Token::Whitespace(_)) {
            i += 1;
            continue;
        }
        if depth == 0 && matches!(t, Token::RParen | Token::Comma) {
            if let Some((first, last)) = elem.take() {
                conflict_element(toks, first, last, src, found)?;
            }
            if matches!(t, Token::RParen) {
                break;
            }
            i += 1;
            continue;
        }
        match t {
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
            _ => {}
        }
        elem = Some(elem.map_or((i, i), |(first, _)| (first, i)));
        i += 1;
    }
    Ok(())
}

/// gram.y `index_elem`: an element is a column, a function call or a parenthesized expression. Anything
/// else is a syntax error at the first token that does not fit.
fn check_conflict_element_form(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
    let dialect = PostgreSqlDialect {};
    let mut parser = Parser::new(&dialect).with_tokens_with_locations(toks.to_vec());
    let Ok(prefix) = parser.parse_prefix() else { return Ok(()) };
    let wrong = match &prefix {
        Expr::BinaryOp { .. } | Expr::UnaryOp { .. } | Expr::Value(_) | Expr::Case { .. } | Expr::Exists { .. } => {
            Some(0)
        }
        // A function call may end in clauses of its own; what follows it is an option word.
        _ => {
            let next = parser.peek_token();
            let infix = match &next.token {
                Token::EOF => false,
                Token::Word(w) => matches!(w.value.to_ascii_uppercase().as_str(), "AND" | "OR" | "NOT" | "IS" | "IN" | "LIKE" | "BETWEEN" | "AT"),
                _ => true,
            };
            infix.then(|| toks.iter().position(|t| t.span == next.span)).flatten()
        }
    };
    let Some(at) = wrong else { return Ok(()) };
    let err = PgError::new(pgarbor_common::SqlState::SYNTAX_ERROR, format!("syntax error at or near \"{}\"", toks[at].token));
    Err(match src.char_pos(toks[at].span.start) {
        Some(pos) => err.with_position(pos),
        None => err,
    })
}

/// One inference element spanning tokens `first..=last`: a plain identifier is kept; anything else must
/// parse as one expression and is recorded for replacement by a [`CONFLICT_EXPR_MARKER`] identifier.
fn conflict_element(
    toks: &[TokenWithSpan],
    first: usize,
    last: usize,
    src: &SourceMap,
    found: &mut Vec<(usize, usize, TokenWithSpan)>,
) -> Result<()> {
    if first == last && matches!(toks[first].token, Token::Word(_)) {
        return Ok(());
    }
    let dialect = PostgreSqlDialect {};
    let mut elem_toks: Vec<TokenWithSpan> = toks[first..=last].to_vec();
    elem_toks.push(TokenWithSpan::new(Token::EOF, Span::new(toks[last].span.end, toks[last].span.end)));
    let elem_toks_len = elem_toks.len() - 1;
    check_conflict_element_form(&elem_toks, src)?;
    let mut parser = nesting::parser(&dialect, elem_toks)?;
    if parser.parse_expr().is_err() {
        return Ok(());
    }
    // gram.y `index_elem_options` after the expression (which took any COLLATE): an operator class and an
    // ordering, which analysis checks.
    let expr_end = first + parser.index().min(elem_toks_len);
    let mut opclass = String::new();
    // gram.y reads `NULLS` as the ordering only before `FIRST` or `LAST`; elsewhere it is a plain name.
    let nulls_order = |parser: &sqlparser::parser::Parser| {
        matches!(&parser.peek_nth_token(0).token, Token::Word(w) if w.keyword == Keyword::NULLS)
            && matches!(&parser.peek_nth_token(1).token, Token::Word(w) if matches!(w.keyword, Keyword::FIRST | Keyword::LAST))
    };
    if matches!(&parser.peek_token().token, Token::Word(w) if !matches!(w.value.to_ascii_uppercase().as_str(), "ASC" | "DESC"))
        && !nulls_order(&parser)
    {
        if let Ok(name) = parser.parse_object_name(false) {
            opclass = name.to_string();
        }
    }
    let mut order = "";
    if parser.parse_one_of_keywords(&[Keyword::ASC, Keyword::DESC]).is_some() {
        order = "ASC/DESC";
    }
    if nulls_order(&parser) {
        parser.next_token();
        parser.next_token();
        if order.is_empty() {
            order = "NULLS FIRST/LAST";
        }
    }
    let next = parser.peek_token();
    if matches!(&next.token, Token::Word(w) if w.keyword == Keyword::NULLS) {
        let err = PgError::new(pgarbor_common::SqlState::SYNTAX_ERROR, format!("syntax error at or near \"{}\"", next.token));
        return Err(match src.char_pos(next.span.start) {
            Some(pos) => err.with_position(pos),
            None => err,
        });
    }
    if !matches!(parser.peek_token().token, Token::EOF) {
        let err = PgError::unimplemented("SQL-01", "ON CONFLICT inference element with operator class parameters");
        return Err(match src.char_pos(toks[first].span.start) {
            Some(pos) => err.with_position(pos),
            None => err,
        });
    }
    let (start, _) = token_bytes(src, &toks[first].span)?;
    let (_, end) = token_bytes(src, &toks[last].span)?;
    let marker = if opclass.is_empty() && order.is_empty() {
        format!("{CONFLICT_EXPR_MARKER}{}", src.slice(start, end))
    } else {
        let expr_last = toks[..expr_end].iter().rposition(|t| !matches!(t.token, Token::Whitespace(_))).unwrap_or(first);
        let (_, expr_stop) = token_bytes(src, &toks[expr_last].span)?;
        format!("{CONFLICT_EXPR_MARKER}{}\0{opclass}\0{order}", src.slice(start, expr_stop))
    };
    let span = Span::new(toks[first].span.start, toks[last].span.end);
    found.push((first, last, TokenWithSpan::new(Token::make_word(&marker, Some('"')), span)));
    Ok(())
}

/// The first significant token of the statement that the indirected-target rewrite looks at. `EXPLAIN`
/// options (`(..)`, `ANALYZE`, `VERBOSE`) come before the explained statement, so that statement is the head.
fn statement_head(toks: &[TokenWithSpan]) -> Option<usize> {
    let head = next_significant(toks, 0)?;
    if bare_word(&toks[head].token).as_deref() != Some("EXPLAIN") {
        return Some(head);
    }
    let mut at = next_significant(toks, head + 1)?;
    if matches!(toks[at].token, Token::LParen) {
        let mut depth = 0usize;
        loop {
            match toks[at].token {
                Token::LParen => depth += 1,
                Token::RParen => {
                    depth = depth.checked_sub(1)?;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            at = next_significant(toks, at + 1)?;
        }
        return next_significant(toks, at + 1);
    }
    while matches!(bare_word(&toks[at].token).as_deref(), Some("ANALYZE" | "ANALYSE" | "VERBOSE")) {
        at = next_significant(toks, at + 1)?;
    }
    Some(at)
}

/// Record the indirected targets of the UPDATE, INSERT or MERGE whose keyword is token `head`; `toks` ends
/// where that statement does.
fn scan_statement_targets(toks: &[TokenWithSpan], head: usize, found: &mut Vec<IndirectedTarget>) {
    match bare_word(&toks[head].token).as_deref() {
        Some("UPDATE") => {
            if let Some(set) = find_depth0_word(toks, head + 1, "SET") {
                scan_target_list(toks, set + 1, &["WHERE", "FROM", "RETURNING"], false, found);
            }
        }
        Some("INSERT") => {
            if let Some(open) = insert_column_list_open(toks, head) {
                scan_target_list(toks, open, &[], true, found);
            }
            if let Some(do_at) = find_depth0_word(toks, head + 1, "DO") {
                if let Some(upd) = next_significant(toks, do_at + 1) {
                    if bare_word(&toks[upd].token).as_deref() == Some("UPDATE") {
                        if let Some(set) = find_depth0_word(toks, upd + 1, "SET") {
                            scan_target_list(toks, set + 1, &["WHERE", "RETURNING"], false, found);
                        }
                    }
                }
            }
        }
        Some("MERGE") => {
            let mut at = head + 1;
            while let Some(upd) = find_depth0_word(toks, at, "UPDATE") {
                if let Some(set) = next_significant(toks, upd + 1).filter(|&set| bare_word(&toks[set].token).as_deref() == Some("SET")) {
                    scan_target_list(toks, set + 1, &["RETURNING"], false, found);
                }
                at = upd + 1;
            }
            let mut at = head + 1;
            while let Some(ins) = find_depth0_word(toks, at, "INSERT") {
                if let Some(open) = next_significant(toks, ins + 1).filter(|&k| toks[k].token == Token::LParen) {
                    scan_target_list(toks, open + 1, &[], true, found);
                }
                at = ins + 1;
            }
        }
        _ => {}
    }
}

/// The data-modifying statements a command holds, as (keyword, end): the command itself, also below
/// `PREPARE .. AS` and `EXPLAIN`, and those of a `WITH` list, main statement and bodies alike.
fn data_modifying_statements(toks: &[TokenWithSpan]) -> Vec<(usize, usize)> {
    let head = statement_head(toks).and_then(|head| match bare_word(&toks[head].token).as_deref() {
        Some("PREPARE") => next_significant(toks, find_depth0_word(toks, head + 1, "AS")? + 1),
        _ => Some(head),
    });
    let mut out = Vec::new();
    let mut pending: Vec<(usize, usize)> = head.map(|head| (head, toks.len())).into_iter().collect();
    while let Some((head, end)) = pending.pop() {
        match bare_word(&toks[head].token).as_deref() {
            Some("UPDATE" | "INSERT" | "MERGE") => out.push((head, end)),
            Some("WITH") => {
                // The bodies are parenthesized; the main statement is the first of these words outside them.
                let mut depth = 0usize;
                let mut open = 0usize;
                for i in head + 1..end {
                    match toks[i].token {
                        Token::LParen => {
                            if depth == 0 {
                                open = i;
                            }
                            depth += 1;
                        }
                        Token::RParen => {
                            depth = depth.saturating_sub(1);
                            if depth == 0 {
                                pending.extend(next_significant(toks, open + 1).filter(|&k| k < i).map(|k| (k, i)));
                            }
                        }
                        _ if depth == 0 => {
                            if matches!(bare_word(&toks[i].token).as_deref(), Some("SELECT" | "UPDATE" | "INSERT" | "DELETE" | "MERGE")) {
                                // `SEARCH .. SET column` is a word of the list itself, never one of these.
                                pending.push((i, end));
                                break;
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Rewrite the indirected column targets of UPDATE `SET` lists, of INSERT column lists and of the
/// `ON CONFLICT .. DO UPDATE SET` list of an INSERT, so that sqlparser accepts them (see
/// [`SUBSCRIPT_TARGET_MARKER`]). Every other token is unchanged, so a statement without such a target
/// is returned as it is.
fn mark_subscript_targets(toks: &[TokenWithSpan], src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
    let mut found: Vec<IndirectedTarget> = Vec::new();
    for (head, end) in data_modifying_statements(toks) {
        scan_statement_targets(&toks[..end], head, &mut found);
    }
    if found.is_empty() {
        return Ok(toks.to_vec());
    }
    found.sort_unstable();
    // A MERGE list runs on into the clauses after it, which are scanned again.
    found.dedup();
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len() + 2 * found.len());
    let mut at = 0usize;
    for (name, first, last, whole_entry) in found {
        if whole_entry {
            let (start, _) = token_bytes(src, &toks[name].span)?;
            let (_, end) = token_bytes(src, &toks[last].span)?;
            let marker = format!("{INSERT_TARGET_MARKER}{}", src.slice(start, end));
            out.extend_from_slice(&toks[at..name]);
            out.push(TokenWithSpan::new(Token::make_word(&marker, Some('"')), toks[name].span));
        } else {
            out.extend_from_slice(&toks[at..first]);
            out.push(TokenWithSpan::new(Token::Period, toks[first].span));
            out.push(TokenWithSpan::new(Token::make_word(SUBSCRIPT_TARGET_MARKER, Some('"')), toks[first].span));
            if let Some((eq, end)) = assigned_value_extent(toks, last) {
                let span = toks[eq].span;
                out.extend_from_slice(&toks[last + 1..=eq]);
                out.push(TokenWithSpan::new(Token::make_word(SUBSCRIPT_ASSIGN_MARKER, Some('"')), span));
                out.push(TokenWithSpan::new(Token::LParen, span));
                out.extend_from_slice(&toks[name..=last]);
                out.push(TokenWithSpan::new(Token::Comma, span));
                out.extend_from_slice(&toks[eq + 1..end]);
                out.push(TokenWithSpan::new(Token::RParen, span));
                at = end;
                continue;
            }
        }
        at = last + 1;
    }
    out.extend_from_slice(&toks[at..]);
    Ok(out)
}

/// The `=` that follows the SET target ending at token `last`, and the index just past its value: the
/// next depth-0 comma, semicolon, unmatched `)` or clause keyword. `None` when no value follows.
fn assigned_value_extent(toks: &[TokenWithSpan], last: usize) -> Option<(usize, usize)> {
    let eq = next_significant(toks, last + 1).filter(|&k| matches!(toks[k].token, Token::Eq))?;
    let mut depth = 0usize;
    let mut previous: Option<String> = None;
    let mut end = eq + 1;
    let mut cases = 0usize;
    while let Some(t) = toks.get(end) {
        match &t.token {
            Token::EOF => break,
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen | Token::RBracket if depth == 0 => break,
            Token::RParen | Token::RBracket => depth -= 1,
            Token::Comma | Token::SemiColon if depth == 0 => break,
            _ => {}
        }
        if !matches!(t.token, Token::Whitespace(_)) {
            let word = bare_word(&t.token);
            // `IS [NOT] DISTINCT FROM` is an operator, not the FROM clause.
            match word.as_deref() {
                Some("CASE") => cases += 1,
                Some("END") => cases = cases.saturating_sub(1),
                _ => {}
            }
            let clause = match word.as_deref() {
                Some("WHERE" | "RETURNING") => true,
                // The next clause of a MERGE, as opposed to a branch of CASE.
                Some("WHEN") => cases == 0,
                Some("FROM") => previous.as_deref() != Some("DISTINCT"),
                _ => false,
            };
            if depth == 0 && clause {
                break;
            }
            previous = word;
        }
        end += 1;
    }
    next_significant(toks, eq + 1).filter(|&first| first < end).map(|_| (eq, end))
}

/// Scan one comma-separated target list starting at token `start`. The list ends at the first depth-0
/// word in `stops`, at a depth-0 `)` (the enclosing list), or at the end of the tokens. An entry that
/// begins with an indirected column name is recorded in `found`; `insert_list` selects the INSERT
/// column-list form (dotted field names too, whole-entry replacement).
fn scan_target_list(
    toks: &[TokenWithSpan],
    start: usize,
    stops: &[&str],
    insert_list: bool,
    found: &mut Vec<IndirectedTarget>,
) {
    let mut depth = 0usize;
    let mut entry_start = true;
    let mut i = start;
    while i < toks.len() {
        let t = &toks[i].token;
        if matches!(t, Token::Whitespace(_)) {
            i += 1;
            continue;
        }
        if depth == 0 {
            if matches!(t, Token::RParen) {
                return;
            }
            if bare_word(t).is_some_and(|w| stops.contains(&w.as_str())) {
                return;
            }
            if entry_start {
                // A SET target that only selects fields parses as a qualified name; one with a
                // subscript anywhere in its path (`c.tags[2]`, `l[1].z`) needs the rewrite.
                let subscripted =
                    |&(first, last): &(usize, usize)| toks[first..=last].iter().any(|t| t.token == Token::LBracket);
                // `(a[1], b) = ..`: a subscripted entry of a multiple-column item travels as its text.
                if !insert_list && matches!(t, Token::LParen) {
                    let mut inner = Vec::new();
                    scan_target_list(toks, i + 1, &[], true, &mut inner);
                    inner.retain(|&(_, first, last, _)| subscripted(&(first, last)));
                    found.append(&mut inner);
                }
                if let Some((first, last)) = indirection_extent(toks, i).filter(|e| insert_list || subscripted(e)) {
                    found.push((i, first, last, insert_list));
                    i = last + 1;
                    entry_start = false;
                    continue;
                }
            }
        }
        entry_start = false;
        match t {
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
            Token::Comma if depth == 0 => entry_start = true,
            _ => {}
        }
        i += 1;
    }
}

/// Extent of the indirection that follows the column name at token `i`: `[..]` groups and `.name`
/// parts. Returns (first suffix token, last suffix token), or `None` when there is none.
fn indirection_extent(toks: &[TokenWithSpan], i: usize) -> Option<(usize, usize)> {
    if !matches!(toks[i].token, Token::Word(_)) {
        return None;
    }
    let mut last = i;
    let mut first: Option<usize> = None;
    while let Some(k) = next_significant(toks, last + 1) {
        let end = match toks[k].token {
            Token::LBracket => match bracket_close(toks, k) {
                Some(close) => close,
                None => break,
            },
            Token::Period => match next_significant(toks, k + 1) {
                Some(w) if matches!(toks[w].token, Token::Word(_)) => w,
                _ => break,
            },
            _ => break,
        };
        first.get_or_insert(k);
        last = end;
    }
    first.map(|f| (f, last))
}

/// Index of the `]` that closes the `[` at token `open`.
fn bracket_close(toks: &[TokenWithSpan], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (j, t) in toks.iter().enumerate().skip(open) {
        match t.token {
            Token::LBracket => depth += 1,
            Token::RBracket => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(j);
                }
            }
            _ => {}
        }
    }
    None
}

/// Index of the first token at or after `from` that is the unquoted word `word` (uppercase) at parenthesis
/// and bracket depth zero.
fn find_depth0_word(toks: &[TokenWithSpan], from: usize, word: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (i, t) in toks.iter().enumerate().skip(from) {
        match t.token {
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth == 0 && bare_word(&t.token).as_deref() == Some(word) {
            return Some(i);
        }
    }
    None
}

/// For an INSERT whose table name is followed directly by a column list, the token index just after that
/// list's `(`. A `VALUES`, `SELECT`, `WITH`, `TABLE` or `DEFAULT` keyword before the `(`, or a query inside
/// the parentheses, means there is no column list.
fn insert_column_list_open(toks: &[TokenWithSpan], head: usize) -> Option<usize> {
    let into = find_depth0_word(toks, head + 1, "INTO")?;
    let mut k = next_significant(toks, into + 1)?;
    loop {
        match &toks[k].token {
            Token::LParen => {
                let first = next_significant(toks, k + 1)?;
                let query_start = matches!(
                    bare_word(&toks[first].token).as_deref(),
                    Some("SELECT" | "WITH" | "VALUES" | "TABLE")
                );
                return if query_start { None } else { Some(k + 1) };
            }
            Token::Period => {}
            Token::Word(w) => {
                let keyword = w.quote_style.is_none()
                    && matches!(w.value.to_ascii_uppercase().as_str(), "VALUES" | "SELECT" | "DEFAULT" | "WITH" | "TABLE" | "OVERRIDING");
                if keyword {
                    return None;
                }
            }
            _ => return None,
        }
        k = next_significant(toks, k + 1)?;
    }
}

/// gram.y `RowSecurityDefaultPermissive`: `CREATE POLICY name ON table AS <ident>` accepts any identifier
/// and rejects everything but PERMISSIVE / RESTRICTIVE with 42601 `unrecognized row security option`.
fn policy_as_option(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_) | Token::EOF)).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if word(0).as_deref() != Some("CREATE") || word(1).as_deref() != Some("POLICY") {
        return Ok(());
    }
    // CREATE POLICY name ON qualified.name AS opt
    let mut k = 3;
    if word(k).as_deref() != Some("ON") {
        return Ok(());
    }
    k += 2;
    while sig.get(k).is_some_and(|&i| matches!(toks[i].token, Token::Period)) {
        k += 2;
    }
    if word(k).as_deref() != Some("AS") {
        return Ok(());
    }
    let Some(&opt_at) = sig.get(k + 1) else { return Ok(()) };
    let Token::Word(w) = &toks[opt_at].token else { return Ok(()) };
    let folded = if w.quote_style.is_none() { w.value.to_ascii_lowercase() } else { w.value.clone() };
    if folded == "permissive" || folded == "restrictive" {
        return Ok(());
    }
    let mut e = PgError::new(
        pgarbor_common::SqlState::SYNTAX_ERROR,
        format!("unrecognized row security option \"{folded}\""),
    )
    .with_hint("Only PERMISSIVE or RESTRICTIVE policies are supported currently.");
    if let Some(pos) = src.char_pos(toks[opt_at].span.start) {
        e = e.with_position(pos);
    }
    Err(e)
}

/// Per MERGE `INSERT` action: its `OVERRIDING` clause, and whether it is `INSERT DEFAULT VALUES`.
pub(crate) type MergeInsertForms = Vec<(Option<crate::ir::stmt::Overriding>, bool)>;

/// MERGE INSERT actions (gram.y `merge_insert`) that sqlparser 0.63 cannot parse: `THEN INSERT DEFAULT VALUES`
/// becomes `THEN INSERT VALUES (DEFAULT)` (same effect with the implicit column list: the first column gets its
/// default, every other column too), and `THEN INSERT [(cols)] OVERRIDING {SYSTEM|USER} VALUE` loses the clause,
/// which is returned for the binder (one clause per statement; the last one wins).
fn merge_insert_forms(toks: Vec<TokenWithSpan>) -> (Vec<TokenWithSpan>, MergeInsertForms) {
    let has_merge = toks.iter().any(|t| bare_word(&t.token).as_deref() == Some("MERGE"));
    if !has_merge {
        return (toks, Vec::new());
    }
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len() + 2);
    let mut overriding_of_insert = Vec::new();
    let mut default_values_of_insert = Vec::new();
    let mut i = 0usize;
    while i < toks.len() {
        let is_insert = bare_word(&toks[i].token).as_deref() == Some("INSERT")
            && out
                .iter()
                .rev()
                .find(|t| !matches!(t.token, Token::Whitespace(_)))
                .is_some_and(|t| bare_word(&t.token).as_deref() == Some("THEN"))
            && next_significant(&toks, i + 1).is_some_and(|n| {
                matches!(toks[n].token, Token::LParen) || matches!(bare_word(&toks[n].token).as_deref(), Some("DEFAULT" | "OVERRIDING" | "VALUES"))
            });
        if !is_insert {
            out.push(toks[i].clone());
            i += 1;
            continue;
        }
        out.push(toks[i].clone());
        overriding_of_insert.push(None);
        default_values_of_insert.push(false);
        let mut k = next_significant(&toks, i + 1);
        // `DEFAULT VALUES`
        if let Some(d) = k {
            if bare_word(&toks[d].token).as_deref() == Some("DEFAULT") {
                if let Some(v) = next_significant(&toks, d + 1) {
                    if bare_word(&toks[v].token).as_deref() == Some("VALUES") {
                        let span = toks[d].span;
                        out.push(TokenWithSpan::new(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space), span));
                        out.push(TokenWithSpan::new(Token::make_keyword("VALUES"), toks[v].span));
                        out.push(TokenWithSpan::new(Token::LParen, span));
                        out.push(TokenWithSpan::new(Token::make_keyword("DEFAULT"), span));
                        out.push(TokenWithSpan::new(Token::RParen, toks[v].span));
                        if let Some(last) = default_values_of_insert.last_mut() {
                            *last = true;
                        }
                        i = v + 1;
                        continue;
                    }
                }
            }
        }
        // Optional column list, copied through.
        let mut j = i + 1;
        if let Some(lp) = k {
            if matches!(toks[lp].token, Token::LParen) {
                let mut depth = 0usize;
                let mut close = None;
                let mut q = lp;
                while q < toks.len() {
                    match toks[q].token {
                        Token::LParen => depth += 1,
                        Token::RParen => {
                            depth = depth.saturating_sub(1);
                            if depth == 0 {
                                close = Some(q);
                                break;
                            }
                        }
                        _ => {}
                    }
                    q += 1;
                }
                if let Some(c) = close {
                    out.extend(toks[j..=c].iter().cloned());
                    j = c + 1;
                    k = next_significant(&toks, j);
                }
            }
        }
        if let Some(ov) = k {
            if bare_word(&toks[ov].token).as_deref() == Some("OVERRIDING") {
                let kind_at = next_significant(&toks, ov + 1);
                let kind = match kind_at.and_then(|x| bare_word(&toks[x].token)).as_deref() {
                    Some("SYSTEM") => Some(crate::ir::stmt::Overriding::System),
                    Some("USER") => Some(crate::ir::stmt::Overriding::User),
                    _ => None,
                };
                let value_at = kind_at.and_then(|x| next_significant(&toks, x + 1));
                if let (Some(kind), Some(v)) = (kind, value_at) {
                    if bare_word(&toks[v].token).as_deref() == Some("VALUE") {
                        if let Some(last) = overriding_of_insert.last_mut() {
                            *last = Some(kind);
                        }
                        j = v + 1;
                    }
                }
            }
        }
        i = j;
    }
    (out, overriding_of_insert.into_iter().zip(default_values_of_insert).collect())
}

/// The `OVERRIDING` of each `INSERT` action of the MERGE that starts at `merge_at` in `text`, in order: the
/// actions up to the end of that statement, a `;` or the parenthesis that closes around it. Empty if `text`
/// does not tokenize.
pub(crate) fn merge_insert_overriding(text: &str, merge_at: sqlparser::tokenizer::Location) -> MergeInsertForms {
    let Ok(toks) = Tokenizer::new(&PostgreSqlDialect {}, text).tokenize_with_location() else { return Vec::new() };
    let at = |t: &TokenWithSpan| (t.span.start.line, t.span.start.column);
    let start = (merge_at.line, merge_at.column);
    let mut depth = 0usize;
    let own: Vec<TokenWithSpan> = toks
        .into_iter()
        .skip_while(|t| at(t) < start)
        .take_while(|t| match t.token {
            Token::LParen => {
                depth += 1;
                true
            }
            Token::RParen => depth.checked_sub(1).map(|d| depth = d).is_some(),
            Token::SemiColon => depth > 0,
            _ => true,
        })
        .collect();
    merge_insert_forms(own).1
}

/// `OVERRIDING` clauses of data-modifying CTEs, keyed by where their `INSERT` keyword starts.
pub(crate) type CteOverriding = Vec<(sqlparser::tokenizer::Location, crate::ir::stmt::Overriding)>;

/// [`extract_insert_overriding`] for every `AS [[NOT] MATERIALIZED] (INSERT ...)`.
fn extract_cte_overriding(toks: Vec<TokenWithSpan>, src: &SourceMap) -> Result<(Vec<TokenWithSpan>, CteOverriding)> {
    let mut found = Vec::new();
    let mut clauses: Vec<Range<usize>> = Vec::new();
    let mut at = next_significant(&toks, 0);
    let mut previous = None;
    while let Some(i) = at {
        if matches!(toks[i].token, Token::LParen) && matches!(previous.as_deref(), Some("AS" | "MATERIALIZED")) {
            if let Some(body) = next_significant(&toks, i + 1) {
                if let Some((clause, overriding)) = find_insert_overriding(&toks[body..], src)? {
                    found.push((toks[body].span.start, overriding));
                    clauses.push(body + clause.start..body + clause.end);
                }
            }
        }
        previous = bare_word(&toks[i].token);
        at = next_significant(&toks, i + 1);
    }
    Ok((remove_ranges(toks, &clauses), found))
}

/// `toks` without the tokens in `ranges`, which are ascending and disjoint.
fn remove_ranges(mut toks: Vec<TokenWithSpan>, ranges: &[Range<usize>]) -> Vec<TokenWithSpan> {
    if !ranges.is_empty() {
        let mut ranges = ranges.iter().peekable();
        let mut i = 0;
        toks.retain(|_| {
            while ranges.next_if(|r| r.end <= i).is_some() {}
            let keep = !ranges.peek().is_some_and(|r| r.contains(&i));
            i += 1;
            keep
        });
    }
    toks
}

/// gram.y `insert_rest`: `INSERT INTO t [AS a] [(cols)] OVERRIDING {SYSTEM|USER} VALUE <select>`. sqlparser 0.63
/// has no such clause, so the three tokens are removed here and returned as an [`Overriding`](crate::ir::stmt::Overriding)
/// for the binder. `DEFAULT VALUES` takes no OVERRIDING clause (syntax error at `DEFAULT`). A chunk that is not an
/// INSERT, or has no clause directly after the target, comes back unchanged.
fn extract_insert_overriding(
    toks: Vec<TokenWithSpan>,
    src: &SourceMap,
) -> Result<(Vec<TokenWithSpan>, Option<crate::ir::stmt::Overriding>)> {
    Ok(match find_insert_overriding(&toks, src)? {
        Some((clause, kind)) => (remove_ranges(toks, &[clause]), Some(kind)),
        None => (toks, None),
    })
}

/// Where the clause of the `INSERT` that starts `toks` is, and what it says.
fn find_insert_overriding(
    toks: &[TokenWithSpan],
    src: &SourceMap,
) -> Result<Option<(Range<usize>, crate::ir::stmt::Overriding)>> {
    let Some(head) = next_significant(toks, 0) else { return Ok(None) };
    if bare_word(&toks[head].token).as_deref() != Some("INSERT") {
        return Ok(None);
    }
    let Some(into) = next_significant(toks, head + 1) else { return Ok(None) };
    if bare_word(&toks[into].token).as_deref() != Some("INTO") {
        return Ok(None);
    }
    // Target name: word (. word)*
    let mut k = next_significant(toks, into + 1);
    while let Some(i) = k {
        if !matches!(toks[i].token, Token::Word(_)) {
            return Ok(None);
        }
        k = next_significant(toks, i + 1);
        match k {
            Some(d) if matches!(toks[d].token, Token::Period) => k = next_significant(toks, d + 1),
            _ => break,
        }
    }
    // Optional `AS alias`.
    if let Some(i) = k {
        if bare_word(&toks[i].token).as_deref() == Some("AS") {
            k = next_significant(toks, i + 1).and_then(|a| next_significant(toks, a + 1));
        }
    }
    // Optional column list.
    if let Some(i) = k {
        if matches!(toks[i].token, Token::LParen) {
            let first = next_significant(toks, i + 1);
            let query_start = first.is_some_and(|f| {
                matches!(bare_word(&toks[f].token).as_deref(), Some("SELECT" | "WITH" | "VALUES" | "TABLE"))
            });
            if query_start {
                return Ok(None);
            }
            let mut depth = 0usize;
            let mut j = i;
            let mut close = None;
            while j < toks.len() {
                match toks[j].token {
                    Token::LParen => depth += 1,
                    Token::RParen => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            close = Some(j);
                            break;
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            k = close.and_then(|c| next_significant(toks, c + 1));
        }
    }
    let Some(ov) = k else { return Ok(None) };
    if bare_word(&toks[ov].token).as_deref() != Some("OVERRIDING") {
        return Ok(None);
    }
    let kind_at = next_significant(toks, ov + 1);
    let kind = match kind_at.and_then(|i| bare_word(&toks[i].token)).as_deref() {
        Some("SYSTEM") => crate::ir::stmt::Overriding::System,
        Some("USER") => crate::ir::stmt::Overriding::User,
        _ => return Ok(None),
    };
    let Some(value_at) = kind_at.and_then(|i| next_significant(toks, i + 1)) else { return Ok(None) };
    if bare_word(&toks[value_at].token).as_deref() != Some("VALUE") {
        return Ok(None);
    }
    if let Some(after) = next_significant(toks, value_at + 1) {
        if bare_word(&toks[after].token).as_deref() == Some("DEFAULT") {
            return Err(syntax_error::token_problem(&toks[after], src));
        }
    }
    Ok(Some((ov..value_at + 1, kind)))
}

/// A leading `TABLE name` accepts no FROM-clause continuation (gram.y `TABLE relation_expr`): `WHERE`, `GROUP BY`,
/// `HAVING`, `WINDOW`, an alias, a join or a sample after the name is a syntax error at that token. The rewrite to
/// `SELECT * FROM name` would otherwise accept them.
fn reject_table_command_clauses(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
    let Some(j) = next_significant(toks, 0) else { return Ok(()) };
    if bare_word(&toks[j].token).as_deref() != Some("TABLE") {
        return Ok(());
    }
    let mut k = next_significant(toks, j + 1);
    if let Some(i) = k {
        if bare_word(&toks[i].token).as_deref() == Some("ONLY") {
            k = next_significant(toks, i + 1);
        }
    }
    // Qualified name: word (. word)*
    while let Some(i) = k {
        if !matches!(toks[i].token, Token::Word(_)) {
            return Ok(());
        }
        k = next_significant(toks, i + 1);
        match k {
            Some(d) if matches!(toks[d].token, Token::Period) => k = next_significant(toks, d + 1),
            _ => break,
        }
    }
    if let Some(i) = k {
        if matches!(toks[i].token, Token::Mul) {
            k = next_significant(toks, i + 1);
        }
    }
    if let Some(i) = k {
        let bad = matches!(
            bare_word(&toks[i].token).as_deref(),
            Some(
                "WHERE" | "GROUP" | "HAVING" | "WINDOW" | "AS" | "JOIN" | "CROSS" | "NATURAL" | "INNER" | "LEFT" | "RIGHT"
                    | "FULL" | "TABLESAMPLE" | "USING" | "ON"
            )
        );
        if bad || matches!(toks[i].token, Token::Comma) {
            return Err(syntax_error::token_problem(&toks[i], src));
        }
    }
    Ok(())
}

/// `MERGE INTO name *` (gram.y `relation_expr`): the explicit star asks for descendants, which is already the
/// default, and sqlparser does not read it. `ONLY name *` keeps the star, so it stays a syntax error.
fn strip_merge_target_star(mut toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let word = |toks: &[TokenWithSpan], k: usize, w: &str| bare_word(&toks[k].token).as_deref() == Some(w);
    let mut i = 0;
    while i < toks.len() {
        let into = if word(&toks, i, "MERGE") { next_significant(&toks, i + 1) } else { None };
        i += 1;
        let Some(into) = into.filter(|&k| word(&toks, k, "INTO")) else { continue };
        let Some(mut k) = next_significant(&toks, into + 1) else { continue };
        if word(&toks, k, "ONLY") {
            continue;
        }
        while let Some(next) = next_significant(&toks, k + 1) {
            match toks[next].token {
                Token::Period => match next_significant(&toks, next + 1) {
                    Some(part) => k = part,
                    None => break,
                },
                Token::Mul => {
                    toks.remove(next);
                    break;
                }
                _ => break,
            }
        }
    }
    toks
}

/// `MERGE ... USING a JOIN b ON x ON y`: the source is any `table_ref` (gram.y `MergeStmt`), but sqlparser reads one
/// table only there. Parentheses around the join, up to the `ON` of the MERGE itself, give it that.
fn parenthesize_merge_join(mut toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let mut i = 0;
    while i < toks.len() {
        // `merge` is also a column name: only `MERGE INTO` starts the statement.
        let merge = bare_word(&toks[i].token).as_deref() == Some("MERGE")
            && next_significant(&toks, i + 1).is_some_and(|k| bare_word(&toks[k].token).as_deref() == Some("INTO"));
        i += 1;
        if !merge {
            continue;
        }
        let (mut depth, mut using, mut on, mut joined) = (0i32, None, None, false);
        for (k, t) in toks.iter().enumerate().skip(i) {
            match t.token {
                Token::LParen => depth += 1,
                Token::RParen => depth -= 1,
                Token::SemiColon if depth == 0 => break,
                _ if depth == 0 => match bare_word(&t.token).as_deref() {
                    Some("USING") if using.is_none() => using = Some(k),
                    // `SELECT merge INTO t FROM ...`: the statement's own USING comes before any FROM.
                    Some("FROM") if using.is_none() => break,
                    Some("JOIN") if using.is_some() => joined = true,
                    Some("ON") if using.is_some() => on = Some(k),
                    // The first WHEN after the condition; one in the condition is inside a CASE.
                    Some("WHEN") if on.is_some() => break,
                    _ => {}
                },
                _ => {}
            }
            if depth < 0 {
                break;
            }
        }
        if let (Some(using), Some(on), true) = (using, on, joined) {
            let span = toks[using].span;
            toks.insert(on, TokenWithSpan { token: Token::RParen, span });
            toks.insert(using + 1, TokenWithSpan { token: Token::LParen, span });
        }
    }
    toks
}

/// `TRUNCATE ... { RESTART | CONTINUE }` requires `IDENTITY` (gram.y `opt_restart_seqs`): PostgreSQL reads
/// the first word and fails at whatever follows it, where sqlparser stops at the word itself.
fn reject_truncate_identity_tail(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
    let Some(first) = next_significant(toks, 0) else { return Ok(()) };
    if bare_word(&toks[first].token).as_deref() != Some("TRUNCATE") {
        return Ok(());
    }
    let mut prev = first;
    while let Some(i) = next_significant(toks, prev + 1) {
        // Directly after these, the word is a table name.
        let names_table = matches!(toks[prev].token, Token::Comma | Token::Period)
            || matches!(bare_word(&toks[prev].token).as_deref(), Some("TRUNCATE" | "TABLE" | "ONLY"));
        if !names_table && matches!(bare_word(&toks[i].token).as_deref(), Some("RESTART" | "CONTINUE")) {
            return match next_significant(toks, i + 1) {
                Some(n) if bare_word(&toks[n].token).as_deref() == Some("IDENTITY") => Ok(()),
                Some(n) => Err(syntax_error::token_problem(&toks[n], src)),
                None => Err(diag::syntax_error_eof(src.end_pos())),
            };
        }
        prev = i;
    }
    Ok(())
}

/// PostgreSQL `TABLE name [clauses]` (gram.y simple_select) is `SELECT * FROM name [clauses]`. sqlparser
/// reads TABLE only inside a query body, and its table form consumes three tokens (so `ORDER BY` after
/// the name is lost), so a leading TABLE is rewritten to `SELECT * FROM` before parsing.
fn table_statement_as_select(toks: &[TokenWithSpan]) -> Option<Vec<TokenWithSpan>> {
    let j = next_significant(toks, 0)?;
    if bare_word(&toks[j].token).as_deref() != Some("TABLE") {
        return None;
    }
    let span = toks[j].span;
    let mut out = Vec::with_capacity(toks.len() + 2);
    out.extend_from_slice(&toks[..j]);
    out.push(TokenWithSpan::new(Token::make_keyword("SELECT"), span));
    out.push(TokenWithSpan::new(Token::Mul, span));
    out.push(TokenWithSpan::new(Token::make_keyword("FROM"), span));
    out.extend_from_slice(&toks[j + 1..]);
    Some(out)
}

/// `( VALUES ...` in expression position (after `ANY`, `ALL`, `SOME` or an operator, see
/// [`opens_expression`]): sqlparser 0.63 reads the parenthesized right operand as a
/// sub-query only when `SELECT` or `WITH` follows the `(` (`peek_sub_query`). A bare `VALUES` list is then parsed
/// as one expression, and the operand fails at the comma after its first row. Each such list is rewritten to
/// `( SELECT * FROM ( VALUES ... ) )`, the `select_with_parens` form PostgreSQL's gram.y reads.
fn values_quantified_operand(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut out = Vec::with_capacity(toks.len() + 8);
    // One entry per open parenthesis: `true` when a `SELECT * FROM (` wrapper was inserted after it.
    let mut open: Vec<bool> = Vec::new();
    // Bare word (upper case) of the previous significant token.
    let mut prev: Option<String> = None;
    // True when the previous significant token leaves the parenthesis in expression position
    // (`SELECT (VALUES ..)`, `1 + (VALUES ..)`, `IN (VALUES ..)`) rather than in a FROM/JOIN/AS query slot.
    let mut prev_opens_expression = false;
    // The clause state of each parenthesis level, the outermost one first. A comma is an expression
    // separator in a target list (`SELECT 1, (VALUES ..)`) or inside a parenthesis that holds expressions,
    // but a list in FROM (`FROM a, (VALUES ..) v`) is a query slot.
    let mut levels: Vec<Level> = vec![Level::default()];
    for (i, t) in toks.iter().enumerate() {
        match t.token {
            Token::LParen => {
                let quantified = matches!(prev.as_deref(), Some("ANY" | "ALL" | "SOME"));
                let in_expression = quantified || prev_opens_expression;
                levels.push(Level { expression: in_expression, target: false });
                let wrap = in_expression
                    && next_significant(toks, i + 1).is_some_and(|j| {
                        // VALUES is also a column name, `(values)`: a list opens with its first row.
                        bare_word(&toks[j].token).as_deref() == Some("VALUES")
                            && next_significant(toks, j + 1).is_some_and(|k| matches!(toks[k].token, Token::LParen))
                    });
                out.push(t.clone());
                if wrap {
                    out.push(TokenWithSpan::new(Token::make_keyword("SELECT"), t.span));
                    out.push(TokenWithSpan::new(Token::Mul, t.span));
                    out.push(TokenWithSpan::new(Token::make_keyword("FROM"), t.span));
                    out.push(TokenWithSpan::new(Token::LParen, t.span));
                }
                open.push(wrap);
            }
            Token::RParen => {
                if open.pop() == Some(true) {
                    out.push(TokenWithSpan::new(Token::RParen, t.span));
                }
                out.push(t.clone());
                if levels.len() > 1 {
                    levels.pop();
                }
            }
            _ => out.push(t.clone()),
        }
        if matches!(t.token, Token::Whitespace(_)) {
            continue;
        }
        let Some(level) = levels.last_mut() else { continue };
        if let Some(word) = bare_word(&t.token) {
            match word.as_str() {
                "SELECT" => level.target = true,
                "FROM" | "WHERE" | "GROUP" | "HAVING" | "WINDOW" | "ORDER" | "LIMIT" | "OFFSET" | "FETCH" | "UNION"
                | "INTERSECT" | "EXCEPT" | "INTO" | "VALUES" | "RETURNING" => level.target = false,
                _ => {}
            }
        }
        prev_opens_expression = match t.token {
            // The parenthesis just opened holds expressions or a query, as decided above.
            Token::LParen => level.expression,
            Token::Comma => level.target || level.expression,
            _ => opens_expression(&t.token),
        };
        prev = bare_word(&t.token);
    }
    out
}

/// What [`values_quantified_operand`] knows about one parenthesis level.
#[derive(Default)]
struct Level {
    /// The parenthesis was opened where an expression is expected, so its contents are expressions.
    expression: bool,
    /// A target list is being written at this level (after `SELECT`, before `FROM` and the like).
    target: bool,
}


/// Name of the placeholder table that [`mark_empty_select_list`] adds; [`nesting::limit`] takes it away.
pub(crate) const NO_FROM_MARKER: &str = "\0pgarbor no from";

/// `SELECT` may have no target list (gram.y `opt_target_list`), but sqlparser 0.63 accepts that only
/// before FROM. Give the other ones a placeholder FROM.
fn mark_empty_select_list(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let word = |i: Option<usize>| i.and_then(|i| bare_word(&toks[i].token));
    let mut out = Vec::with_capacity(toks.len());
    // Whether a SELECT or RETURNING was seen at each level of parentheses: `AS SELECT` after one is a column label.
    let mut selects = vec![false];
    let mut first = None;
    let (mut previous, mut marked) = (None, None);
    for (i, t) in toks.iter().enumerate() {
        out.push(t.clone());
        if matches!(t.token, Token::Whitespace(_)) {
            continue;
        }
        if first.is_none() {
            first = word(Some(i));
        }
        match t.token {
            Token::LParen => selects.push(false),
            Token::RParen if selects.len() > 1 => {
                selects.pop();
            }
            Token::SemiColon => {
                selects = vec![false];
                first = None;
            }
            _ => {}
        }
        let starts = word(Some(i)).as_deref() == Some("SELECT")
            && !previous.is_some_and(|p: usize| matches!(toks[p].token, Token::Period | Token::Comma))
            && match word(previous).as_deref() {
                Some("AS") => selects.last() == Some(&false),
                // `CREATE POLICY ... FOR SELECT`, `CREATE RULE ... AS ON SELECT`.
                Some("FOR" | "ON") => first.as_deref() != Some("CREATE"),
                Some("GRANT" | "REVOKE") => false,
                _ => true,
            };
        if starts {
            if let Some(top) = selects.last_mut() {
                *top = true;
            }
            marked = Some(i);
        } else if word(Some(i)).as_deref() == Some("RETURNING") {
            if let Some(top) = selects.last_mut() {
                *top = true;
            }
        } else if word(Some(i)).as_deref() == Some("ALL") && previous.is_some() && previous == marked {
            marked = Some(i);
        }
        previous = Some(i);
        if marked == Some(i) && ends_select_list(&toks, i + 1) {
            out.push(TokenWithSpan::new(Token::make_keyword("FROM"), t.span));
            out.push(marker_word(NO_FROM_MARKER, t.span));
        }
    }
    out
}

/// Whether the target list of a SELECT ends at token `at`, for a reason other than FROM.
fn ends_select_list(toks: &[TokenWithSpan], at: usize) -> bool {
    let Some(next) = next_significant(toks, at) else { return true };
    match &toks[next].token {
        Token::EOF | Token::SemiColon | Token::RParen => true,
        token => matches!(
            bare_word(token).as_deref(),
            Some(
                "WHERE" | "GROUP" | "HAVING" | "WINDOW" | "UNION" | "INTERSECT" | "EXCEPT" | "ORDER" | "LIMIT" | "OFFSET"
                    | "FETCH" | "FOR" | "RETURNING"
            )
        ),
    }
}

/// Name of the placeholder CTE that [`mark_parenthesized_set_operand`] adds; the binder ignores it.
pub(crate) const PARENTHESIZED_QUERY_MARKER: &str = "\0pgarbor parenthesized query";

/// `((SELECT ..) UNION ..)` in expression position is a sub-query (gram.y `select_with_parens`), but
/// sqlparser 0.63 sees no `SELECT` or `WITH` after the first `(` and reads an expression. A placeholder
/// WITH list after that `(` sends it to the query parser without changing the query's shape.
fn mark_parenthesized_set_operand(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut out = Vec::with_capacity(toks.len());
    let mut prev_opens_expression = false;
    for (i, t) in toks.iter().enumerate() {
        out.push(t.clone());
        if t.token == Token::LParen && prev_opens_expression && is_compound_query_operand(toks, i) {
            out.push(TokenWithSpan::new(Token::make_keyword("WITH"), t.span));
            out.push(marker_word(PARENTHESIZED_QUERY_MARKER, t.span));
            out.push(TokenWithSpan::new(Token::make_keyword("AS"), t.span));
            out.push(TokenWithSpan::new(Token::LParen, t.span));
            out.push(TokenWithSpan::new(Token::make_keyword("SELECT"), t.span));
            out.push(TokenWithSpan::new(Token::Number("1".into(), false), t.span));
            out.push(TokenWithSpan::new(Token::RParen, t.span));
        }
        if !matches!(t.token, Token::Whitespace(_)) {
            prev_opens_expression = opens_expression(&t.token);
        }
    }
    out
}

/// Whether the parenthesis at `open` holds a query whose first operand is itself parenthesized and is
/// followed by a set operator or a query tail.
fn is_compound_query_operand(toks: &[TokenWithSpan], open: usize) -> bool {
    let mut first = next_significant(toks, open + 1);
    if !first.is_some_and(|j| toks[j].token == Token::LParen) {
        return false;
    }
    while let Some(j) = first.filter(|&j| toks[j].token == Token::LParen) {
        first = next_significant(toks, j + 1);
    }
    if !first.is_some_and(|j| matches!(bare_word(&toks[j].token).as_deref(), Some("SELECT" | "VALUES"))) {
        return false;
    }
    let mut depth = 0usize;
    for t in &toks[open + 1..] {
        match t.token {
            Token::LParen => depth += 1,
            Token::RParen => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
            }
            _ if depth == 0
                && matches!(
                    bare_word(&t.token).as_deref(),
                    Some("UNION" | "INTERSECT" | "EXCEPT" | "ORDER" | "LIMIT" | "OFFSET" | "FETCH")
                ) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

/// Whether a `(` after `tok` starts an expression operand: after an operator, or after
/// one of the keywords that introduce an expression. Identifiers and other words (`FROM`, `JOIN`, `AS`,
/// table names) do not: sqlparser parses those query slots itself.
fn opens_expression(tok: &Token) -> bool {
    match tok {
        Token::Word(w) if w.quote_style.is_none() => matches!(
            w.value.to_ascii_uppercase().as_str(),
            "SELECT" | "WHERE" | "AND" | "OR" | "NOT" | "ON" | "WHEN" | "THEN" | "ELSE" | "IN" | "EXISTS" | "HAVING"
                | "RETURNING" | "BY" | "SET" | "IS"
        ),
        // `,`, `(`, `)` and `;` can also precede a query slot (`FROM a, (VALUES ..)`, `((VALUES ..) x)`,
        // `INSERT INTO t (a) (VALUES ..)`), so they say nothing about the parenthesis that follows.
        Token::Word(_) | Token::EOF | Token::Comma | Token::LParen | Token::RParen | Token::SemiColon => false,
        _ => true,
    }
}

/// Prefix of the marker identifier; the rest of it is the operator's name, schema-qualified as written.
pub(crate) const QUANTIFIED_OPERATOR_MARKER: &str = "\0pgarbor quantified operator\0";

/// Whether `tok` is an operator that sqlparser's `op ANY (array)` parser rejects (`?`, `@>`, `&&`, `*`, ...).
/// It takes only the comparison, regular-expression and LIKE operators.
fn needs_quantified_marker(tok: &Token) -> bool {
    if matches!(tok, Token::Word(_) | Token::Whitespace(_)) {
        return false;
    }
    let op = tok.to_string();
    !op.is_empty()
        && op.chars().all(|c| "+-*/<>=~!@#%^&|`?".contains(c))
        && !matches!(
            op.as_str(),
            "=" | "<>" | "!=" | "<" | ">" | "<=" | ">=" | "~" | "~*" | "!~" | "!~*" | "~~" | "~~*" | "!~~" | "!~~*"
        )
}

/// Read the operator syntax in `OPERATOR([schema.]op)`, including a quoted schema identifier.
/// Returns the name used by the binder and the index of the closing parenthesis.
fn quantified_qualified_operator(toks: &[TokenWithSpan], src: &SourceMap, i: usize) -> Option<(String, usize)> {
    let open = next_significant(toks, i + 1)?;
    if !matches!(toks[open].token, Token::LParen) {
        return None;
    }
    let first = next_significant(toks, open + 1)?;
    let next = next_significant(toks, first + 1)?;
    let (schema, op, close) = if matches!(toks[next].token, Token::Period) {
        let schema = ident_text(&toks[first].token)?;
        let op = next_significant(toks, next + 1)?;
        (Some(schema), op, next_significant(toks, op + 1)?)
    } else {
        (None, first, next)
    };
    if !matches!(toks[close].token, Token::RParen) || !operator_symbol(&toks[op], src) {
        return None;
    }
    let name = toks[op].token.to_string();
    Some((schema.map_or_else(|| name.clone(), |schema| format!("{schema}.{name}")), close))
}

/// sqlparser 0.63's quantified expression parser accepts regex operators but rejects most other operators.
/// Use a regex token to reach that parser and carry the original operator and its location to
/// the binder in a marked tuple, so that stored definitions keep it too.
fn mark_quantified_operator(toks: &[TokenWithSpan], src: &SourceMap) -> Vec<TokenWithSpan> {
    let mut out = Vec::with_capacity(toks.len());
    let mut open = Vec::new();
    let mut marked_parens: Vec<(usize, Span, String, bool)> = Vec::new();
    let mut skip_through = None;
    for (i, t) in toks.iter().enumerate() {
        if skip_through.is_some_and(|end| i <= end) {
            continue;
        }
        let qualified = bare_word(&t.token).as_deref() == Some("OPERATOR");
        let candidate = if qualified {
            quantified_qualified_operator(toks, src, i)
        } else {
            needs_quantified_marker(&t.token).then(|| (t.token.to_string(), i))
        };
        if let Some((name, end)) = candidate {
            if let Some(paren) = next_significant(toks, end + 1)
                .filter(|&j| matches!(bare_word(&toks[j].token).as_deref(), Some("ANY" | "ALL" | "SOME")))
                .and_then(|j| next_significant(toks, j + 1))
                .filter(|&j| matches!(toks[j].token, Token::LParen))
            {
                let mut rhs = next_significant(toks, paren + 1);
                while let Some(j) = rhs.filter(|&j| matches!(toks[j].token, Token::LParen)) {
                    rhs = next_significant(toks, j + 1);
                }
                if let Some(j) = rhs.filter(|&j| !matches!(toks[j].token, Token::RParen | Token::EOF)) {
                    // A sub-query takes parentheses of its own to be an element of the tuple.
                    let query = matches!(bare_word(&toks[j].token).as_deref(), Some("SELECT" | "WITH" | "VALUES" | "TABLE"));
                    marked_parens.push((paren, t.span, name, query));
                    skip_through = Some(end);
                    out.push(TokenWithSpan::new(Token::Tilde, t.span));
                    continue;
                }
            }
        }
        match t.token {
            Token::LParen => {
                let marker = marked_parens.iter().position(|(p, ..)| *p == i).map(|idx| marked_parens.remove(idx));
                open.push(marker.as_ref().map_or(0, |(.., query)| 1 + usize::from(*query)));
                if let Some((_, span, name, query)) = marker {
                    out.push(t.clone());
                    out.push(TokenWithSpan::new(Token::LParen, t.span));
                    out.push(marker_word(&format!("{QUANTIFIED_OPERATOR_MARKER}{name}"), span));
                    out.push(TokenWithSpan::new(Token::Comma, t.span));
                    if query {
                        out.push(TokenWithSpan::new(Token::LParen, t.span));
                    }
                    continue;
                }
            }
            Token::RParen => {
                for _ in 0..open.pop().unwrap_or(0) {
                    out.push(TokenWithSpan::new(Token::RParen, t.span));
                }
            }
            _ => {}
        }
        out.push(t.clone());
    }
    out
}

/// For `GENERATED ALWAYS AS (` starting at token `i`, the index of the `)` closing that parenthesis.
fn generated_expr_close(toks: &[TokenWithSpan], i: usize) -> Option<usize> {
    let always = next_significant(toks, i + 1)?;
    if bare_word(&toks[always].token).as_deref() != Some("ALWAYS") {
        return None;
    }
    let as_kw = next_significant(toks, always + 1)?;
    if bare_word(&toks[as_kw].token).as_deref() != Some("AS") {
        return None;
    }
    let open = next_significant(toks, as_kw + 1)?;
    if !matches!(toks[open].token, Token::LParen) {
        return None;
    }
    let mut depth = 0usize;
    for (j, t) in toks.iter().enumerate().skip(open) {
        match t.token {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(j);
                }
            }
            _ => {}
        }
    }
    None
}

/// PG's grammar reads `GENERATED BY DEFAULT AS (expr)` and then refuses it: only identity columns
/// may be BY DEFAULT.
fn reject_generated_by_default(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
    let is = |i: usize, word: &str| bare_word(&toks[i].token).as_deref() == Some(word);
    for i in 0..toks.len() {
        if !is(i, "GENERATED") {
            continue;
        }
        let Some(by) = next_significant(toks, i + 1).filter(|&k| is(k, "BY")) else { continue };
        let Some(default) = next_significant(toks, by + 1).filter(|&k| is(k, "DEFAULT")) else { continue };
        let Some(as_kw) = next_significant(toks, default + 1).filter(|&k| is(k, "AS")) else { continue };
        let open = next_significant(toks, as_kw + 1);
        if open.is_some_and(|k| matches!(toks[k].token, Token::LParen)) {
            let error = PgError::new(
                pgarbor_common::SqlState::SYNTAX_ERROR,
                "for a generated column, GENERATED ALWAYS must be specified",
            );
            return Err(diag::with_position(error, src.char_pos(toks[by].span.start)));
        }
    }
    Ok(())
}

/// sqlparser 0.63 reads `GENERATED ALWAYS AS (expr)` under the PostgreSQL dialect only when `STORED`
/// follows the expression, so the default kind (PG 18: VIRTUAL) and an explicit `VIRTUAL` fail at
/// the next token. Each such clause is rewritten to end with a `STORED` token (replacing `VIRTUAL`
/// when present) and its kind is recorded, in source order, as `true` for VIRTUAL.
/// [`restore_virtual_generated`] then undoes the rewrite on the AST.
fn mark_virtual_generated(toks: &[TokenWithSpan]) -> (Vec<TokenWithSpan>, Vec<bool>) {
    let mut out = Vec::with_capacity(toks.len() + 4);
    let mut flags = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        let close = match bare_word(&toks[i].token).as_deref() {
            Some("GENERATED") => generated_expr_close(toks, i),
            _ => None,
        };
        let Some(close) = close else {
            out.push(toks[i].clone());
            i += 1;
            continue;
        };
        out.extend_from_slice(&toks[i..=close]);
        match next_significant(toks, close + 1) {
            Some(k) if bare_word(&toks[k].token).as_deref() == Some("STORED") => {
                out.extend_from_slice(&toks[close + 1..=k]);
                flags.push(false);
                i = k + 1;
            }
            Some(k) if bare_word(&toks[k].token).as_deref() == Some("VIRTUAL") => {
                out.extend_from_slice(&toks[close + 1..k]);
                out.push(TokenWithSpan::new(Token::make_keyword("STORED"), toks[k].span));
                flags.push(true);
                i = k + 1;
            }
            _ => {
                out.push(TokenWithSpan::new(Token::make_keyword("STORED"), toks[close].span));
                flags.push(true);
                i = close + 1;
            }
        }
    }
    (out, flags)
}

/// Undo [`mark_virtual_generated`] on the parsed statement: every generated-expression option of
/// the statement's column definitions (CREATE TABLE columns and ALTER TABLE ADD COLUMN), in source
/// order, must match one recorded flag; flagged ones become `GENERATED ALWAYS AS (..) VIRTUAL`.
fn restore_virtual_generated(stmt: &mut Statement, flags: &[bool]) -> Result<()> {
    let mut defs: Vec<&mut sqlparser::ast::ColumnDef> = Vec::new();
    match stmt {
        Statement::CreateTable(ct) => defs.extend(ct.columns.iter_mut()),
        Statement::AlterTable(at) => {
            for op in at.operations.iter_mut() {
                if let AlterTableOperation::AddColumn { column_def, .. } = op {
                    defs.push(column_def);
                }
            }
        }
        _ => {}
    }
    let mut gens: Vec<&mut ColumnOption> = Vec::new();
    for def in defs {
        for opt in def.options.iter_mut() {
            if matches!(opt.option, ColumnOption::Generated { generation_expr: Some(_), .. }) {
                gens.push(&mut opt.option);
            }
        }
    }
    if gens.len() != flags.len() {
        return Err(PgError::internal("generated column clauses do not match the statement"));
    }
    for (opt, is_virtual) in gens.into_iter().zip(flags.iter().copied()) {
        if !is_virtual {
            continue;
        }
        if let ColumnOption::Generated { generated_as, generation_expr_mode, .. } = opt {
            *generated_as = GeneratedAs::Always;
            *generation_expr_mode = Some(GeneratedExpressionMode::Virtual);
        }
    }
    Ok(())
}

/// Column-level `UNIQUE NULLS [NOT] DISTINCT` (PG gram.y `ColConstraintElem`). sqlparser 0.63 accepts the
/// clause only on table constraints, so the three tokens after a column-level `UNIQUE` are removed and
/// one flag per column-level `UNIQUE` is returned (`Some(true)` = `NOT DISTINCT`, `Some(false)` =
/// `DISTINCT`, `None` = not written); [`restore_column_unique_nulls`] puts them back on the AST.
/// A `UNIQUE` followed by `(`, `INDEX`, `CONCURRENTLY` or `USING` is not column-level.
fn mark_column_unique_nulls(toks: &[TokenWithSpan]) -> (Vec<TokenWithSpan>, Vec<Option<bool>>) {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_) | Token::EOF)).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let mut flags = Vec::new();
    let mut drop = vec![false; toks.len()];
    for k in 0..sig.len() {
        if word(k).as_deref() != Some("UNIQUE") {
            continue;
        }
        let mut j = k + 1;
        let mut written = None;
        if word(j).as_deref() == Some("NULLS") {
            if word(j + 1).as_deref() == Some("NOT") && word(j + 2).as_deref() == Some("DISTINCT") {
                written = Some(true);
                j += 3;
            } else if word(j + 1).as_deref() == Some("DISTINCT") {
                written = Some(false);
                j += 2;
            } else {
                continue;
            }
        }
        let table_level = sig.get(j).is_some_and(|&i| matches!(toks[i].token, Token::LParen))
            || matches!(word(j).as_deref(), Some("INDEX" | "CONCURRENTLY" | "USING"));
        if table_level {
            continue;
        }
        flags.push(written);
        if written.is_some() {
            for &i in &sig[k + 1..j] {
                drop[i] = true;
            }
        }
    }
    if flags.iter().all(Option::is_none) {
        return (toks.to_vec(), Vec::new());
    }
    let kept = toks.iter().enumerate().filter(|(i, _)| !drop[*i]).map(|(_, t)| t.clone()).collect();
    (kept, flags)
}

/// Re-attach the flags of [`mark_column_unique_nulls`] to the column-level `UNIQUE` options, in order.
fn restore_column_unique_nulls(stmt: &mut Statement, flags: &[Option<bool>]) -> Result<()> {
    if flags.is_empty() {
        return Ok(());
    }
    let mut defs: Vec<&mut sqlparser::ast::ColumnDef> = Vec::new();
    match stmt {
        Statement::CreateTable(ct) => defs.extend(ct.columns.iter_mut()),
        Statement::AlterTable(at) => {
            for op in at.operations.iter_mut() {
                if let AlterTableOperation::AddColumn { column_def, .. } = op {
                    defs.push(column_def);
                }
            }
        }
        _ => {}
    }
    let mut uniques = Vec::new();
    for def in defs {
        for opt in def.options.iter_mut() {
            if let ColumnOption::Unique(u) = &mut opt.option {
                uniques.push(u);
            }
        }
    }
    if uniques.len() != flags.len() {
        return Err(PgError::internal("UNIQUE column constraints do not match the statement"));
    }
    for (u, flag) in uniques.into_iter().zip(flags.iter().copied()) {
        match flag {
            Some(true) => u.nulls_distinct = sqlparser::ast::NullsDistinctOption::NotDistinct,
            Some(false) => u.nulls_distinct = sqlparser::ast::NullsDistinctOption::Distinct,
            None => {}
        }
    }
    Ok(())
}

/// Marker names of the calls that stand for `ALTER COLUMN c SET EXPRESSION AS (e)` and
/// `ALTER COLUMN c DROP EXPRESSION [IF EXISTS]` (PG 17+). sqlparser 0.63 has neither subcommand, so
/// [`mark_expression_alters`] rewrites them into `SET DEFAULT <marker>(..)`, and the binder
/// (`ddl_alter`) recognizes the marker name. Like [`VARIADIC_MARKER`], each holds a NUL, which
/// PostgreSQL identifiers cannot contain.
pub const SET_EXPRESSION_MARKER: &str = "\0pgarbor set expression";
pub const DROP_EXPRESSION_MARKER: &str = "\0pgarbor drop expression";
pub const DROP_EXPRESSION_IF_EXISTS_MARKER: &str = "\0pgarbor drop expression if exists";
/// Markers of `ALTER COLUMN c DROP IDENTITY [IF EXISTS]`, rewritten like the expression subcommands.
pub const DROP_IDENTITY_MARKER: &str = "\0pgarbor drop identity";
pub const DROP_IDENTITY_IF_EXISTS_MARKER: &str = "\0pgarbor drop identity if exists";
/// Marker of the call that stands for `ALTER COLUMN c SET STATISTICS n` (`n` is the sole argument).
/// sqlparser 0.63 has no statistics subcommand; [`expression_alter_at`] rewrites it like the
/// expression subcommands, and the binder (`ddl_alter`) reads the integer argument.
pub const SET_STATISTICS_MARKER: &str = "\0pgarbor set statistics";
/// Marker of the call that stands for `ALTER COLUMN c SET STORAGE {PLAIN|EXTERNAL|EXTENDED|MAIN}`; the
/// one argument is the storage mode as a string literal (sqlparser 0.63 has no storage subcommand).
pub const SET_STORAGE_MARKER: &str = "\0pgarbor set storage";
/// Marker of the call that stands for `ALTER COLUMN c SET COMPRESSION method`.
pub const SET_COMPRESSION_MARKER: &str = "\0pgarbor set compression";
/// Marker of the call that stands for the identity items of `ALTER COLUMN c SET GENERATED ...`,
/// `SET <sequence option>` and `RESTART [WITH n]` (PG `alter_identity_column_option_list`). Its
/// arguments are one call per item, named [`IDENTITY_OPTION_PREFIX`] plus the item key (see
/// [`identity_alter_at`]); the binder (`ddl_alter`) reads them. sqlparser 0.63 has no such clause.
pub const IDENTITY_ALTER_MARKER: &str = "\0pgarbor alter identity";
/// Prefix of the item calls inside [`IDENTITY_ALTER_MARKER`]: `<prefix><key>(value?)`.
pub const IDENTITY_OPTION_PREFIX: &str = "\0pgarbor identity ";
/// `ALTER COLUMN c SET (..)` / `RESET (..)`: the arguments are the option items as strings.
pub const SET_COLUMN_OPTIONS_MARKER: &str = "\0pgarbor alter options";
pub const RESET_COLUMN_OPTIONS_MARKER: &str = "\0pgarbor alter reset options";
/// `CLUSTER ON index` / `SET WITHOUT CLUSTER` inside a subcommand list, written as `VALIDATE CONSTRAINT
/// "<marker>"`; for the former `q` or `u` (the name was quoted or not) and the index name follow.
pub const CLUSTER_MARKER: &str = "\0pgarbor cluster";

/// `[NO] INHERIT parent` inside a subcommand list, written the same way; `i` (inherit) or `n` (no
/// inherit) and the parent's name follow.
pub const INHERIT_MARKER: &str = "\0pgarbor inherit";

/// `OF type` (the type's name follows) and `NOT OF` (nothing follows), written the same way.
pub const OF_TYPE_MARKER: &str = "\0pgarbor of type:";

/// `SET WITHOUT OIDS`, written the same way.
pub const WITHOUT_OIDS_MARKER: &str = "\0pgarbor without oids";

/// `VALIDATE CONSTRAINT "<marker>"`, which stands for a subcommand sqlparser lacks.
fn marked_subcommand(marker: &str, span: Span) -> Vec<TokenWithSpan> {
    let space = || TokenWithSpan::new(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space), span);
    vec![
        TokenWithSpan::new(Token::make_keyword("VALIDATE"), span),
        space(),
        TokenWithSpan::new(Token::make_keyword("CONSTRAINT"), span),
        space(),
        alter_marker(marker, span),
    ]
}

/// Does a subcommand of `ALTER TABLE` start at token `i`: after a comma or after the table's name?
fn starts_subcommand(toks: &[TokenWithSpan], i: usize) -> bool {
    let word = |k: usize, w: &str| toks.get(k).and_then(|t| bare_word(&t.token)).as_deref() == Some(w);
    let before: Vec<usize> = (0..i).filter(|&k| !matches!(toks[k].token, Token::Whitespace(_))).collect();
    let starts_list = || {
        let mut k = 2;
        if before.get(k).is_some_and(|&t| word(t, "IF")) {
            k += 2;
        }
        if before.get(k).is_some_and(|&t| word(t, "ONLY")) {
            k += 1;
        }
        k += 1;
        while before.get(k).is_some_and(|&t| matches!(toks[t].token, Token::Period)) {
            k += 2;
        }
        if before.get(k).is_some_and(|&t| matches!(toks[t].token, Token::Mul)) {
            k += 1;
        }
        k == before.len()
    };
    before.last().is_some_and(|&t| matches!(toks[t].token, Token::Comma)) || starts_list()
}

/// A possibly qualified name that ends a subcommand, from token `at`: its text and last token.
fn subcommand_name(toks: &[TokenWithSpan], at: usize) -> Option<(usize, String)> {
    let mut last = at;
    let mut name = String::new();
    loop {
        let Token::Word(w) = &toks.get(last)?.token else { return None };
        name.push_str(&w.to_string());
        match next_significant(toks, last + 1).filter(|&k| matches!(toks.get(k).map(|t| &t.token), Some(Token::Period))) {
            Some(dot) => {
                name.push('.');
                last = next_significant(toks, dot + 1)?;
            }
            None => break,
        }
    }
    ends_subcommand(toks, last).then_some((last, name))
}

/// Is token `last` the last one of its subcommand?
fn ends_subcommand(toks: &[TokenWithSpan], last: usize) -> bool {
    next_significant(toks, last + 1)
        .and_then(|k| toks.get(k))
        .is_none_or(|t| matches!(t.token, Token::Comma | Token::SemiColon | Token::EOF))
}

/// `OF type`, `NOT OF` or `SET WITHOUT OIDS` as a whole subcommand starting at token `i`.
fn of_type_alter_at(toks: &[TokenWithSpan], i: usize) -> Option<(usize, Vec<TokenWithSpan>)> {
    let word = |k: usize, w: &str| toks.get(k).and_then(|t| bare_word(&t.token)).as_deref() == Some(w);
    if !(word(i, "OF") || word(i, "NOT") || word(i, "SET")) || !starts_subcommand(toks, i) {
        return None;
    }
    let next = next_significant(toks, i + 1)?;
    let (last, marker) = if word(i, "OF") {
        let (last, name) = subcommand_name(toks, next)?;
        (last, format!("{OF_TYPE_MARKER}{name}"))
    } else if word(i, "NOT") && word(next, "OF") {
        (next, OF_TYPE_MARKER.to_string())
    } else if word(i, "SET") && word(next, "WITHOUT") {
        (next_significant(toks, next + 1).filter(|&k| word(k, "OIDS"))?, WITHOUT_OIDS_MARKER.to_string())
    } else {
        return None;
    };
    ends_subcommand(toks, last).then(|| (last, marked_subcommand(&marker, toks[i].span)))
}

fn alter_marker(name: &str, span: Span) -> TokenWithSpan {
    TokenWithSpan::new(Token::Word(Word { value: name.to_string(), quote_style: Some('"'), keyword: Keyword::NoKeyword }), span)
}

/// `ALTER [COLUMN] c {SET | RESET} (..)` with `ALTER` at token `i` (see [`expression_alter_at`]).
fn column_options_at(toks: &[TokenWithSpan], i: usize, src: &SourceMap) -> Result<Option<(usize, Vec<TokenWithSpan>)>> {
    let word = |k: usize, w: &str| bare_word(&toks[k].token).as_deref() == Some(w);
    let head = || -> Option<(usize, usize, usize)> {
        if !word(i, "ALTER") {
            return None;
        }
        let mut column = next_significant(toks, i + 1)?;
        if word(column, "COLUMN") {
            column = next_significant(toks, column + 1)?;
        }
        if !matches!(toks[column].token, Token::Word(_)) {
            return None;
        }
        let verb = next_significant(toks, column + 1)?;
        let open = next_significant(toks, verb + 1)?;
        ((word(verb, "SET") || word(verb, "RESET")) && matches!(toks[open].token, Token::LParen)).then_some((verb, open, column))
    };
    let Some((verb, open, _)) = head() else { return Ok(None) };
    let mut depth = 0usize;
    let close = (open..toks.len()).find(|&k| {
        match toks[k].token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ => {}
        }
        depth == 0
    });
    let Some(close) = close else { return Ok(None) };
    let reset = word(verb, "RESET");
    let items = crate::parser_extra::column_option_list(toks[open..=close].to_vec(), src)?;
    let span = toks[verb].span;
    let mut out = toks[i..verb].to_vec();
    out.push(TokenWithSpan::new(Token::make_keyword("SET"), span));
    out.push(TokenWithSpan::new(Token::make_keyword("DEFAULT"), span));
    out.push(alter_marker(if reset { RESET_COLUMN_OPTIONS_MARKER } else { SET_COLUMN_OPTIONS_MARKER }, span));
    out.push(TokenWithSpan::new(Token::LParen, span));
    for (n, item) in items.into_iter().enumerate() {
        if n > 0 {
            out.push(TokenWithSpan::new(Token::Comma, span));
        }
        out.push(TokenWithSpan::new(Token::SingleQuotedString(item), span));
    }
    out.push(TokenWithSpan::new(Token::RParen, span));
    Ok(Some((close, out)))
}

/// `CLUSTER ON index` or `SET WITHOUT CLUSTER` starting at token `i`.
fn cluster_alter_at(toks: &[TokenWithSpan], i: usize) -> Option<(usize, Vec<TokenWithSpan>)> {
    let word = |k: usize, w: &str| bare_word(&toks[k].token).as_deref() == Some(w);
    let first = next_significant(toks, i + 1)?;
    let (last, name) = if word(i, "CLUSTER") && word(first, "ON") {
        let index = next_significant(toks, first + 1)?;
        let Token::Word(w) = &toks[index].token else { return None };
        let quoted = if w.quote_style.is_some() { 'q' } else { 'u' };
        (index, format!("{CLUSTER_MARKER}{quoted}{}", w.value))
    } else if word(i, "SET") && word(first, "WITHOUT") {
        let cluster = next_significant(toks, first + 1).filter(|&k| word(k, "CLUSTER"))?;
        (cluster, CLUSTER_MARKER.to_string())
    } else {
        return None;
    };
    let span = toks[i].span;
    let space = || TokenWithSpan::new(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space), span);
    let out = vec![
        TokenWithSpan::new(Token::make_keyword("VALIDATE"), span),
        space(),
        TokenWithSpan::new(Token::make_keyword("CONSTRAINT"), span),
        space(),
        alter_marker(&name, span),
    ];
    Some((last, out))
}

/// `[NO] INHERIT parent` as a whole subcommand of a list, starting at token `i`.
fn inherit_alter_at(toks: &[TokenWithSpan], i: usize) -> Option<(usize, Vec<TokenWithSpan>)> {
    let word = |k: usize, w: &str| toks.get(k).and_then(|t| bare_word(&t.token)).as_deref() == Some(w);
    let no = word(i, "NO");
    let keyword = if no { next_significant(toks, i + 1)? } else { i };
    if !word(keyword, "INHERIT") {
        return None;
    }
    if !starts_subcommand(toks, i) {
        return None;
    }
    let (last, parent) = subcommand_name(toks, next_significant(toks, keyword + 1)?)?;
    let marker = format!("{INHERIT_MARKER}{}{parent}", if no { 'n' } else { 'i' });
    Some((last, marked_subcommand(&marker, toks[i].span)))
}

/// Rewrite the expression subcommands of `ALTER TABLE` (see the marker constants) into
/// `SET DEFAULT <marker>(e)` and `SET DEFAULT <marker>()`. Every other statement is unchanged.
fn mark_expression_alters(toks: &[TokenWithSpan], src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
    let head: Vec<String> = toks.iter().filter_map(|t| bare_word(&t.token)).take(2).collect();
    if !matches!(head.as_slice(), [a, b] if a == "ALTER" && b == "TABLE") {
        return Ok(toks.to_vec());
    }
    let toks = &crate::added_column_options::mark(toks, src)?;
    let mut out = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        let marked = match column_options_at(toks, i, src)? {
            Some(marked) => Some(marked),
            None => expression_alter_at(toks, i).or_else(|| cluster_alter_at(toks, i)).or_else(|| inherit_alter_at(toks, i)).or_else(|| of_type_alter_at(toks, i)).or_else(|| identity_alter_at(toks, i)),
        };
        match marked {
            Some((last, replacement)) => {
                out.extend(replacement);
                i = last + 1;
            }
            None => {
                out.push(toks[i].clone());
                i += 1;
            }
        }
    }
    Ok(out)
}

/// For `ALTER [COLUMN] c SET EXPRESSION AS`, `ALTER [COLUMN] c DROP EXPRESSION [IF EXISTS]` or
/// `ALTER [COLUMN] c SET STATISTICS n` with `ALTER` at token `i`: the index of the last token the
/// rewrite replaces, and the replacement. The parenthesized expression after `AS` (and the number
/// of `SET STATISTICS`) stays in the token stream.
fn expression_alter_at(toks: &[TokenWithSpan], i: usize) -> Option<(usize, Vec<TokenWithSpan>)> {
    let word = |k: usize, w: &str| bare_word(&toks[k].token).as_deref() == Some(w);
    if !word(i, "ALTER") {
        return None;
    }
    let mut j = next_significant(toks, i + 1)?;
    if word(j, "COLUMN") {
        j = next_significant(toks, j + 1)?;
    }
    if !matches!(toks[j].token, Token::Word(_)) {
        return None;
    }
    let verb = next_significant(toks, j + 1)?;
    let object = next_significant(toks, verb + 1)?;
    let span = toks[verb].span;
    let marker = |name: &str| TokenWithSpan::new(Token::Word(Word { value: name.to_string(), quote_style: Some('"'), keyword: Keyword::NoKeyword }), span);
    // `ALTER [COLUMN] c ` stays; only the subcommand from the verb on is rewritten.
    let prefixed = |rest: Vec<TokenWithSpan>| -> Vec<TokenWithSpan> {
        let mut out: Vec<TokenWithSpan> = toks[i..verb].to_vec();
        out.extend(rest);
        out
    };
    if word(verb, "SET") && word(object, "STATISTICS") {
        // `SET STATISTICS SignedIconst`: an optional sign, then the number. Both stay in the call.
        let first = next_significant(toks, object + 1)?;
        let last = if matches!(toks[first].token, Token::Minus) { next_significant(toks, first + 1)? } else { first };
        if !matches!(toks[last].token, Token::Number(_, _)) {
            return None;
        }
        let mut replacement = vec![
            TokenWithSpan::new(Token::make_keyword("SET"), span),
            TokenWithSpan::new(Token::make_keyword("DEFAULT"), span),
            marker(SET_STATISTICS_MARKER),
            TokenWithSpan::new(Token::LParen, span),
        ];
        replacement.extend(toks[first..=last].iter().cloned());
        replacement.push(TokenWithSpan::new(Token::RParen, span));
        return Some((last, prefixed(replacement)));
    }
    if word(verb, "SET") && word(object, "STORAGE") {
        // `SET STORAGE mode`: only the four storage words are rewritten; anything else stays a syntax error.
        let mode = next_significant(toks, object + 1)?;
        let name = match &toks[mode].token {
            Token::Word(w) => w.value.to_ascii_lowercase(),
            _ => return None,
        };
        if !matches!(name.as_str(), "plain" | "external" | "extended" | "main" | "default") {
            return None;
        }
        let replacement = vec![
            TokenWithSpan::new(Token::make_keyword("SET"), span),
            TokenWithSpan::new(Token::make_keyword("DEFAULT"), span),
            marker(SET_STORAGE_MARKER),
            TokenWithSpan::new(Token::LParen, span),
            TokenWithSpan::new(Token::SingleQuotedString(name), span),
            TokenWithSpan::new(Token::RParen, span),
        ];
        return Some((mode, prefixed(replacement)));
    }
    if word(verb, "SET") && word(object, "COMPRESSION") {
        // `SET COMPRESSION ColId | DEFAULT`: the binder checks the name.
        let method = next_significant(toks, object + 1)?;
        let name = match &toks[method].token {
            Token::Word(w) if w.quote_style.is_some() => w.value.clone(),
            Token::Word(w) => w.value.to_ascii_lowercase(),
            _ => return None,
        };
        let replacement = vec![
            TokenWithSpan::new(Token::make_keyword("SET"), span),
            TokenWithSpan::new(Token::make_keyword("DEFAULT"), span),
            marker(SET_COMPRESSION_MARKER),
            TokenWithSpan::new(Token::LParen, span),
            TokenWithSpan::new(Token::SingleQuotedString(name), span),
            TokenWithSpan::new(Token::RParen, span),
        ];
        return Some((method, prefixed(replacement)));
    }
    if word(verb, "SET") && word(object, "EXPRESSION") {
        let as_kw = next_significant(toks, object + 1)?;
        if !word(as_kw, "AS") {
            return None;
        }
        let replacement = vec![TokenWithSpan::new(Token::make_keyword("SET"), span), TokenWithSpan::new(Token::make_keyword("DEFAULT"), span), marker(SET_EXPRESSION_MARKER)];
        return Some((as_kw, prefixed(replacement)));
    }
    if word(verb, "DROP") && (word(object, "EXPRESSION") || word(object, "IDENTITY")) {
        let identity = word(object, "IDENTITY");
        let mut last = object;
        let mut name = if identity { DROP_IDENTITY_MARKER } else { DROP_EXPRESSION_MARKER };
        if let Some(if_kw) = next_significant(toks, object + 1).filter(|&k| word(k, "IF")) {
            if let Some(exists) = next_significant(toks, if_kw + 1).filter(|&k| word(k, "EXISTS")) {
                last = exists;
                name = if identity { DROP_IDENTITY_IF_EXISTS_MARKER } else { DROP_EXPRESSION_IF_EXISTS_MARKER };
            }
        }
        let replacement = vec![
            TokenWithSpan::new(Token::make_keyword("SET"), span),
            TokenWithSpan::new(Token::make_keyword("DEFAULT"), span),
            marker(name),
            TokenWithSpan::new(Token::LParen, span),
            TokenWithSpan::new(Token::RParen, span),
        ];
        return Some((last, prefixed(replacement)));
    }
    None
}

/// The index of the next significant token after `from` when it is the word `w` (else `from`).
fn opt_word(toks: &[TokenWithSpan], from: usize, w: &str) -> usize {
    match next_significant(toks, from + 1) {
        Some(n) if bare_word(&toks[n].token).as_deref() == Some(w) => n,
        _ => from,
    }
}

/// The index of the next significant token after `from`, when it is the number `[+|-]n` (its first
/// and last token indexes).
fn number_span(toks: &[TokenWithSpan], from: usize) -> Option<(usize, usize)> {
    let first = next_significant(toks, from)?;
    let last = if matches!(toks[first].token, Token::Minus | Token::Plus) { next_significant(toks, first + 1)? } else { first };
    matches!(toks[last].token, Token::Number(_, _)).then_some((first, last))
}

/// One identity item of `ALTER COLUMN c` (PG `alter_identity_column_option`) starting at token `k`:
/// `SET GENERATED {ALWAYS | BY DEFAULT}`, `SET <sequence option>` (`INCREMENT [BY] n`, `START [WITH]
/// n`, `MINVALUE n | NO MINVALUE`, `MAXVALUE n | NO MAXVALUE`, `CACHE n`, `[NO] CYCLE`) or
/// `RESTART [[WITH] n]`. Returns the index of the item's last token and its call
/// `<IDENTITY_OPTION_PREFIX><key>(value?)`. `None` when the token does not start an item.
fn identity_item_at(toks: &[TokenWithSpan], k: usize) -> Option<(usize, Vec<TokenWithSpan>)> {
    let word = |k: usize, w: &str| bare_word(&toks[k].token).as_deref() == Some(w);
    let set = word(k, "SET");
    if !set && !word(k, "RESTART") {
        return None;
    }
    let head = if set { next_significant(toks, k + 1)? } else { k };
    // `last` is the item's last keyword token; `value` is the number that follows it, if the item takes one.
    let (key, last, value): (&str, usize, Option<(usize, usize)>) = if !set {
        // `RESTART [WITH] [n]`: the number is optional, and `WITH` must be followed by it.
        let last = opt_word(toks, head, "WITH");
        match number_span(toks, last + 1) {
            Some(span) => ("restart", span.1, Some(span)),
            None if last == head => ("restart", head, None),
            None => return None,
        }
    } else {
        match bare_word(&toks[head].token)?.as_str() {
            "GENERATED" => {
                let kind = next_significant(toks, head + 1)?;
                if word(kind, "ALWAYS") {
                    ("always", kind, None)
                } else if word(kind, "BY") {
                    let default = next_significant(toks, kind + 1)?;
                    if !word(default, "DEFAULT") {
                        return None;
                    }
                    ("by default", default, None)
                } else {
                    return None;
                }
            }
            "INCREMENT" | "START" => {
                let key = if word(head, "INCREMENT") { "increment" } else { "start" };
                let last = opt_word(toks, head, if key == "increment" { "BY" } else { "WITH" });
                (key, last, Some(number_span(toks, last + 1)?))
            }
            "MINVALUE" | "MAXVALUE" | "CACHE" => {
                let key = match bare_word(&toks[head].token)?.as_str() {
                    "MINVALUE" => "minvalue",
                    "MAXVALUE" => "maxvalue",
                    _ => "cache",
                };
                (key, head, Some(number_span(toks, head + 1)?))
            }
            "CYCLE" => ("cycle", head, None),
            "NO" => {
                let what = next_significant(toks, head + 1)?;
                match bare_word(&toks[what].token)?.as_str() {
                    "CYCLE" => ("no cycle", what, None),
                    "MINVALUE" => ("no minvalue", what, None),
                    "MAXVALUE" => ("no maxvalue", what, None),
                    _ => return None,
                }
            }
            _ => return None,
        }
    };
    let span = toks[k].span;
    let mut call = vec![
        TokenWithSpan::new(Token::Word(Word { value: format!("{IDENTITY_OPTION_PREFIX}{key}"), quote_style: Some('"'), keyword: Keyword::NoKeyword }), span),
        TokenWithSpan::new(Token::LParen, span),
    ];
    if let Some((first, last_number)) = value {
        call.extend(toks[first..=last_number].iter().cloned());
    }
    call.push(TokenWithSpan::new(Token::RParen, span));
    Some((value.map_or(last, |(_, end)| end), call))
}

/// For `ALTER [COLUMN] c SET GENERATED ...`, `ALTER [COLUMN] c SET <sequence option>` and `ALTER
/// [COLUMN] c RESTART` (one or more items, see [`identity_item_at`]) with `ALTER` at token `i`: the
/// index of the last token the rewrite replaces, and the replacement. The replacement keeps
/// `ALTER [COLUMN] c` and writes `SET DEFAULT <IDENTITY_ALTER_MARKER>(<item calls>)`.
fn identity_alter_at(toks: &[TokenWithSpan], i: usize) -> Option<(usize, Vec<TokenWithSpan>)> {
    let word = |k: usize, w: &str| bare_word(&toks[k].token).as_deref() == Some(w);
    if !word(i, "ALTER") {
        return None;
    }
    let mut j = next_significant(toks, i + 1)?;
    if word(j, "COLUMN") {
        j = next_significant(toks, j + 1)?;
    }
    if !matches!(toks[j].token, Token::Word(_)) {
        return None;
    }
    let mut last = j;
    let mut items: Vec<Vec<TokenWithSpan>> = Vec::new();
    while let Some(next) = next_significant(toks, last + 1) {
        match identity_item_at(toks, next) {
            Some((end, call)) => {
                items.push(call);
                last = end;
            }
            None => break,
        }
    }
    if items.is_empty() {
        return None;
    }
    let span = toks[i].span;
    let mut replacement: Vec<TokenWithSpan> = toks[i..=j].to_vec();
    replacement.push(TokenWithSpan::new(Token::make_keyword("SET"), span));
    replacement.push(TokenWithSpan::new(Token::make_keyword("DEFAULT"), span));
    replacement.push(TokenWithSpan::new(Token::Word(Word { value: IDENTITY_ALTER_MARKER.to_string(), quote_style: Some('"'), keyword: Keyword::NoKeyword }), span));
    replacement.push(TokenWithSpan::new(Token::LParen, span));
    for (n, call) in items.into_iter().enumerate() {
        if n > 0 {
            replacement.push(TokenWithSpan::new(Token::Comma, span));
        }
        replacement.extend(call);
    }
    replacement.push(TokenWithSpan::new(Token::RParen, span));
    Some((last, replacement))
}

/// Index of the `SET` keyword of a `CREATE [OR REPLACE] PROCEDURE` clause (PG `opt_createproc_opt_list`,
/// `SET configuration_parameter`). The clause follows the parameter list and comes before the body
/// (`AS` or `BEGIN ATOMIC`). sqlparser 0.63 has no such clause, and PGArbor does not apply it on CALL
/// yet (lease SQL-37), so the caller reports it as 0A000.
fn procedure_set_clause(toks: &[TokenWithSpan]) -> Option<usize> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let head: Vec<String> = sig.iter().take(4).filter_map(|&i| bare_word(&toks[i].token)).collect();
    let is_procedure = matches!(head.as_slice(), [a, b, ..] if a == "CREATE" && b == "PROCEDURE")
        || matches!(head.as_slice(), [a, b, c, d, ..] if a == "CREATE" && b == "OR" && c == "REPLACE" && d == "PROCEDURE");
    if !is_procedure {
        return None;
    }
    let open = sig.iter().position(|&i| matches!(toks[i].token, Token::LParen))?;
    let mut depth = 0usize;
    for &i in &sig[open..] {
        match toks[i].token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ if depth == 0 => match bare_word(&toks[i].token).as_deref() {
                Some("SET") => return Some(i),
                Some("AS" | "BEGIN") => return None,
                _ => {}
            },
            _ => {}
        }
    }
    None
}

/// `FROM f(..) AS (a int, b text)`: PG's `func_alias_clause` allows a column definition list without
/// an alias name, and the range entry is then called after the function. sqlparser needs the name, so
/// the function's own is written in.
fn unnamed_column_definition_alias(mut toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word_at = |n: usize| match &toks[sig[n]].token {
        Token::Word(w) => Some(w),
        _ => None,
    };
    let mut names: Vec<(usize, TokenWithSpan)> = Vec::new();
    // Matching `(` of every `)`, by significant-token number.
    let mut open = Vec::new();
    let mut opener = std::collections::HashMap::new();
    // The innermost `(` around each significant token. The members of `ROWS FROM (..)` take a
    // column definition list without an alias name, so none is written directly inside its parens.
    let mut enclosing = Vec::with_capacity(sig.len());
    let rows_from: std::collections::HashSet<usize> =
        (0..toks.len()).filter_map(|i| rows_from_at(&toks, i)).map(|(open, _)| open).collect();
    for n in 0..sig.len() {
        enclosing.push(open.last().copied());
        match toks[sig[n]].token {
            Token::LParen => open.push(n),
            Token::RParen => {
                if let Some(o) = open.pop() {
                    opener.insert(n, o);
                }
            }
            _ => {}
        }
    }
    for n in 1..sig.len().saturating_sub(3) {
        if !word_at(n).is_some_and(|w| w.keyword == Keyword::AS) || toks[sig[n + 1]].token != Token::LParen {
            continue;
        }
        // A column definition starts with a name and a type; a query does not.
        let defines_columns = word_at(n + 2).is_some_and(|w| {
            !matches!(
                w.keyword,
                Keyword::SELECT | Keyword::WITH | Keyword::VALUES | Keyword::TABLE | Keyword::INSERT
                    | Keyword::UPDATE | Keyword::DELETE | Keyword::MERGE
            )
        }) && word_at(n + 3).is_some();
        let Some(&paren) = opener.get(&(n - 1)) else { continue };
        if !defines_columns || paren == 0 || word_at(paren - 1).is_none() {
            continue;
        }
        let mut first = paren - 1;
        while first >= 2 && toks[sig[first - 1]].token == Token::Period {
            first -= 2;
        }
        let in_from = first > 0
            && !enclosing[first].is_some_and(|p| rows_from.contains(&sig[p]))
            && (toks[sig[first - 1]].token == Token::Comma
                || word_at(first - 1).is_some_and(|w| matches!(w.keyword, Keyword::FROM | Keyword::JOIN | Keyword::LATERAL)));
        if in_from {
            names.push((sig[n] + 1, toks[sig[paren - 1]].clone()));
        }
    }
    for (at, name) in names.into_iter().rev() {
        let space = TokenWithSpan::new(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space), name.span);
        toks.splice(at..at, [space.clone(), name, space]);
    }
    toks
}

/// `GRANT` or `REVOKE` of a privilege on types or domains (`ON TYPE name`, `ON DOMAIN name`): the token
/// index of the keyword and `"type"` / `"domain"`. A table named `type` or `domain` (`ON type TO role`,
/// `ON domain.t`) does not match: no name follows the keyword there.
fn type_privilege_statement(toks: &[TokenWithSpan]) -> Option<(usize, &'static str)> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if !matches!(word(0).as_deref(), Some("GRANT" | "REVOKE")) {
        return None;
    }
    let on = (0..sig.len()).find(|&k| word(k).as_deref() == Some("ON"))?;
    let kind = match word(on + 1).as_deref() {
        Some("TYPE") => "type",
        Some("DOMAIN") => "domain",
        _ => return None,
    };
    let named = sig.get(on + 2).is_some_and(|&i| matches!(toks[i].token, Token::Word(_)))
        && !matches!(word(on + 2).as_deref(), Some("TO" | "FROM"));
    named.then(|| (sig[on + 1], kind))
}

/// A GRANT/REVOKE privilege that carries a column list although it is not a column privilege
/// (`GRANT DELETE (a) ON t ...`): PG `ExecuteGrantStmt` rejects it with 0LP01
/// `invalid privilege type DELETE for column`. Returns the privilege's PG spelling.
fn non_column_privilege_with_columns(toks: &[TokenWithSpan]) -> Option<&'static str> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    if !matches!(sig.first().and_then(|&i| bare_word(&toks[i].token)).as_deref(), Some("GRANT" | "REVOKE")) {
        return None;
    }
    let mut depth = 0usize;
    for (k, &i) in sig.iter().enumerate() {
        match &toks[i].token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            t if depth == 0 => match bare_word(t).as_deref() {
                Some("ON") => return None,
                Some(w @ ("DELETE" | "TRUNCATE" | "TRIGGER" | "USAGE" | "EXECUTE" | "CONNECT" | "TEMP" | "TEMPORARY" | "MAINTAIN")) => {
                    let opens = sig.get(k + 1).is_some_and(|&j| matches!(toks[j].token, Token::LParen));
                    if opens {
                        return Some(match w {
                            "DELETE" => "DELETE",
                            "TRUNCATE" => "TRUNCATE",
                            "TRIGGER" => "TRIGGER",
                            "USAGE" => "USAGE",
                            "EXECUTE" => "EXECUTE",
                            "CONNECT" => "CONNECT",
                            "MAINTAIN" => "MAINTAIN",
                            _ => "TEMPORARY",
                        });
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    None
}

/// `GRANT` or `REVOKE` on a language (`ON LANGUAGE name`). Returns the first privilege of the list that
/// languages cannot hold (only `USAGE` and `ALL` exist for them), as PG `ExecGrant_Language` words it,
/// or `None` when the statement is not a language grant or all privileges are valid.
fn language_privilege_statement(toks: &[TokenWithSpan]) -> Option<std::result::Result<(), pgarbor_common::PgError>> {
    let words: Vec<String> = toks
        .iter()
        .filter(|t| !matches!(t.token, Token::Whitespace(_)))
        .map(|t| match &t.token {
            Token::Word(w) if w.quote_style.is_none() => w.value.to_ascii_uppercase(),
            Token::Word(_) => String::from("(quoted)"),
            Token::Comma => String::from(","),
            _ => String::new(),
        })
        .collect();
    if !matches!(words.first().map(String::as_str), Some("GRANT" | "REVOKE")) {
        return None;
    }
    let on_at = words.iter().position(|w| w == "ON")?;
    if words.get(on_at + 1).map(String::as_str) != Some("LANGUAGE") || words.get(on_at + 2).map_or(true, |w| w.is_empty()) {
        return None;
    }
    let mut start = 1;
    if words.get(1).map(String::as_str) == Some("GRANT") && words.get(2).map(String::as_str) == Some("OPTION") {
        start = 4; // REVOKE GRANT OPTION FOR
    }
    for w in &words[start.min(on_at)..on_at] {
        if w.is_empty() || matches!(w.as_str(), "," | "USAGE" | "ALL" | "PRIVILEGES" | "FOR") {
            continue;
        }
        let name = if w == "TEMP" { "TEMPORARY" } else { w.as_str() };
        return Some(Err(pgarbor_common::PgError::new(pgarbor_common::SqlState(*b"0LP01"), format!("invalid privilege type {name} for language"))));
    }
    Some(Ok(()))
}

/// `GRANT` or `REVOKE ... ON {FOREIGN DATA WRAPPER | FOREIGN SERVER | TABLESPACE} name [, ...]`: the statement
/// with the object kind spelled `SCHEMA`, and the kind.
fn schema_like_privilege_statement(toks: &[TokenWithSpan]) -> Option<(Vec<TokenWithSpan>, &'static str)> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if !matches!(word(0).as_deref(), Some("GRANT" | "REVOKE")) {
        return None;
    }
    let on = (0..sig.len()).find(|&k| word(k).as_deref() == Some("ON"))?;
    let (rest, kind) = match (word(on + 1).as_deref(), word(on + 2).as_deref(), word(on + 3).as_deref()) {
        (Some("FOREIGN"), Some("DATA"), Some("WRAPPER")) => (2, "foreign-data wrapper"),
        (Some("FOREIGN"), Some("SERVER"), _) => (1, "foreign server"),
        // `GRANT .. ON tablespace TO r` names a table: the word is not reserved.
        (Some("TABLESPACE"), next, _) if !matches!(next, Some("TO" | "FROM")) => {
            sig.get(on + 2).filter(|&&i| matches!(toks[i].token, Token::Word(_)))?;
            (0, "tablespace")
        }
        _ => return None,
    };
    let mut out = toks.to_vec();
    out[sig[on + 1]].token = Token::make_keyword("SCHEMA");
    for k in 0..rest {
        out[sig[on + 2 + k]].token = Token::Whitespace(sqlparser::tokenizer::Whitespace::Space);
    }
    Some((out, kind))
}

/// sqlparser has no `ON LANGUAGE`: parse it as `ON SCHEMA`. The binder reads the original keyword back from
/// the statement text ([`grant_routine_text`]).
/// `GRANT` or `REVOKE ... ON LARGE OBJECT oid [, ...]`: the statement with `LARGE OBJECT` spelled `SCHEMA`
/// and each OID (PG `NumericOnly`, so possibly signed) quoted as a name, or `None` for other statements.
fn large_object_privilege_statement(toks: &[TokenWithSpan]) -> Option<Vec<TokenWithSpan>> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if !matches!(word(0).as_deref(), Some("GRANT" | "REVOKE")) {
        return None;
    }
    let on = (0..sig.len()).find(|&k| word(k).as_deref() == Some("ON"))?;
    // The signed text of the number that starts at `k`, and where its digits are. A `+` says nothing.
    let number = |k: usize| {
        let (sign, at) = match toks[*sig.get(k)?].token {
            Token::Plus => ("", k + 1),
            Token::Minus => ("-", k + 1),
            _ => ("", k),
        };
        match &toks[*sig.get(at)?].token {
            Token::Number(digits, _) => Some((format!("{sign}{digits}"), at)),
            _ => None,
        }
    };
    if word(on + 1).as_deref() != Some("LARGE") || word(on + 2).as_deref() != Some("OBJECT") || number(on + 3).is_none() {
        return None;
    }
    let mut out = toks.to_vec();
    out[sig[on + 1]].token = Token::make_keyword("SCHEMA");
    out[sig[on + 2]].token = Token::Whitespace(sqlparser::tokenizer::Whitespace::Space);
    let mut k = on + 3;
    while let Some((text, at)) = number(k) {
        if at > k {
            out[sig[k]].token = Token::Whitespace(sqlparser::tokenizer::Whitespace::Space);
        }
        out[sig[at]].token = Token::make_word(&text, Some('"'));
        if !sig.get(at + 1).is_some_and(|&i| matches!(toks[i].token, Token::Comma)) {
            break;
        }
        k = at + 2;
    }
    Some(out)
}

fn keyword_as_schema(mut toks: Vec<TokenWithSpan>, at: usize) -> Vec<TokenWithSpan> {
    if let Some(t) = toks.get_mut(at) {
        t.token = Token::make_keyword("SCHEMA");
    }
    toks
}

fn language_grant_as_schema(mut toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let keyword = toks.iter_mut().find(|t| matches!(&t.token, Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case("LANGUAGE")));
    if let Some(t) = keyword {
        t.token = Token::make_keyword("SCHEMA");
    }
    toks
}

/// Is `word` the tail of a PostgreSQL octal or binary integer literal after its `0`: `o`/`b` (either case),
/// then digits of that radix with single underscores between digits (scan.l `octinteger`, `bininteger`:
/// `0[oO](_?{octdigit})+`). sqlparser reads `0o273` as the number `0` followed by the word `o273`.
fn is_radix_tail(word: &str) -> bool {
    let mut chars = word.chars();
    let radix = match chars.next() {
        Some('b' | 'B') => 2,
        Some('o' | 'O') => 8,
        // sqlparser tokenizes only a lowercase `0x` prefix itself; `0XFFFF` arrives as `0` + `XFFFF`.
        Some('X') => 16,
        _ => return false,
    };
    let (mut seen_digit, mut prev_underscore) = (false, false);
    for c in chars {
        if c == '_' {
            if prev_underscore {
                return false;
            }
            prev_underscore = true;
        } else if c.to_digit(radix).is_some() {
            seen_digit = true;
            prev_underscore = false;
        } else {
            return false;
        }
    }
    seen_digit && !prev_underscore
}

/// PostgreSQL lexical forms that sqlparser tokenizes differently, normalized before parsing:
/// * `0b101` / `0o17` (binary and octal integers, scan.l) arrive as `0` + a word; they become one
///   `Number` token whose text keeps the prefix (the binder converts it, `literal::number_to_const`);
/// * adjacent string constants separated by whitespace that contains a newline (`'foo'\n'bar'`) are one
///   constant (scan.l `quotecontinue`); a block comment or no newline between them is not continuation;
/// * the postfix operators `ISNULL` and `NOTNULL` after an operand become `IS NULL` / `IS NOT NULL`.
fn pg_lexical_tokens(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    use sqlparser::tokenizer::Whitespace;
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        match &toks[i].token {
            Token::Number(n, _) if n.as_str() == "0" => {
                if let Some(next) = toks.get(i + 1) {
                    if let Token::Word(w) = &next.token {
                        if w.quote_style.is_none() && next.span.start == toks[i].span.end && is_radix_tail(&w.value) {
                            let span = Span::new(toks[i].span.start, next.span.end);
                            out.push(TokenWithSpan::new(Token::Number(format!("0{}", w.value), false), span));
                            i += 2;
                            continue;
                        }
                    }
                }
            }
            Token::SingleQuotedString(first)
            | Token::NationalStringLiteral(first)
            | Token::EscapedStringLiteral(first)
            | Token::UnicodeStringLiteral(first)
            | Token::HexStringLiteral(first)
            | Token::SingleQuotedByteStringLiteral(first) => {
                let mut value = first.clone();
                let mut last = i;
                let mut k = i + 1;
                loop {
                    let mut newline = false;
                    let mut ok = true;
                    let mut j = k;
                    while let Some(Token::Whitespace(ws)) = toks.get(j).map(|t| &t.token) {
                        match ws {
                            Whitespace::Space | Whitespace::Tab => {}
                            Whitespace::Newline | Whitespace::SingleLineComment { .. } => newline = true,
                            Whitespace::MultiLineComment(_) => ok = false,
                        }
                        j += 1;
                    }
                    match toks.get(j).map(|t| &t.token) {
                        Some(Token::SingleQuotedString(more)) if ok && newline => {
                            value.push_str(more);
                            last = j;
                            k = j + 1;
                        }
                        _ => break,
                    }
                }
                if last > i {
                    let span = Span::new(toks[i].span.start, toks[last].span.end);
                    let token = match &toks[i].token {
                        Token::NationalStringLiteral(_) => Token::NationalStringLiteral(value),
                        Token::EscapedStringLiteral(_) => Token::EscapedStringLiteral(value),
                        Token::UnicodeStringLiteral(_) => Token::UnicodeStringLiteral(value),
                        Token::HexStringLiteral(_) => Token::HexStringLiteral(value),
                        Token::SingleQuotedByteStringLiteral(_) => Token::SingleQuotedByteStringLiteral(value),
                        _ => Token::SingleQuotedString(value),
                    };
                    out.push(TokenWithSpan::new(token, span));
                    i = last + 1;
                    continue;
                }
            }
            Token::Word(w) if w.quote_style.is_none() => {
                let negated = w.value.eq_ignore_ascii_case("notnull");
                if (negated || w.value.eq_ignore_ascii_case("isnull"))
                    && follows_operand(&out)
                    && !next_significant(&toks, i + 1).is_some_and(|k| matches!(toks[k].token, Token::LParen))
                {
                    let span = toks[i].span;
                    let mut words = vec!["IS"];
                    if negated {
                        words.push("NOT");
                    }
                    words.push("NULL");
                    for (n, word) in words.into_iter().enumerate() {
                        if n > 0 {
                            out.push(TokenWithSpan::new(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space), span));
                        }
                        out.push(TokenWithSpan::new(Token::make_word(word, None), span));
                    }
                    i += 1;
                    continue;
                }
            }
            _ => {}
        }
        out.push(toks[i].clone());
        i += 1;
    }
    out
}

/// Qualifier of the extra `USING` list entry that carries a join alias (no user identifier can hold
/// a NUL-free control character written this way by accident).
pub(crate) const USING_ALIAS_MARKER: &str = "\u{1}using_alias";

/// `JOIN ... USING (cols) AS alias` (PG 14 `join_using_alias`), which sqlparser cannot carry. Only a
/// plain column-name list matches, so `MERGE ... USING (SELECT ..) AS s` is untouched.
fn mark_using_alias(mut toks: Vec<TokenWithSpan>, src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
    let mut i = 0;
    while i < toks.len() {
        i += 1;
        if bare_word(&toks[i - 1].token).as_deref() != Some("USING") {
            continue;
        }
        let Some(open) = next_significant(&toks, i) else { continue };
        if !matches!(toks[open].token, Token::LParen) {
            continue;
        }
        let mut k = open + 1;
        let mut names = 0;
        let close = loop {
            let Some(w) = next_significant(&toks, k) else { break None };
            if !matches!(toks[w].token, Token::Word(_)) {
                break None;
            }
            if names == 0 && matches!(bare_word(&toks[w].token).as_deref(), Some("SELECT" | "VALUES" | "WITH" | "TABLE")) {
                break None;
            }
            names += 1;
            let Some(sep) = next_significant(&toks, w + 1) else { break None };
            match toks[sep].token {
                Token::Comma => k = sep + 1,
                Token::RParen => break Some(sep),
                _ => break None,
            }
        };
        let Some(close) = close else { continue };
        let Some(as_at) = next_significant(&toks, close + 1) else { continue };
        if bare_word(&toks[as_at].token).as_deref() != Some("AS") {
            continue;
        }
        let Some(alias) = next_significant(&toks, as_at + 1) else { continue };
        let Token::Word(word) = &toks[alias].token else { continue };
        // The alias is a `ColId`. The marker entry below would take any keyword, so look at it now.
        if word.quote_style.is_none()
            && crate::strict_check::NON_COLID_KEYWORDS.contains(&word.value.to_ascii_lowercase().as_str())
        {
            return Err(crate::strict_check::at_token(&toks[alias], src));
        }
        // `(a, b) AS x` becomes `(a, b, "<marker>".x)`; the binder takes the entry back out.
        let (as_span, close_span) = (toks[as_at].span, toks[close].span);
        let mut name = toks[alias].clone();
        if let Token::Word(word) = &mut name.token {
            word.keyword = Keyword::NoKeyword;
        }
        let entry = [
            TokenWithSpan::new(Token::Comma, close_span),
            TokenWithSpan::new(Token::make_word(USING_ALIAS_MARKER, Some('"')), close_span),
            TokenWithSpan::new(Token::Period, as_span),
            name,
            TokenWithSpan::new(Token::RParen, close_span),
        ];
        toks.splice(close..=alias, entry);
    }
    Ok(toks)
}

/// Function name standing for `CURRENT OF` in `WHERE CURRENT OF cursor`; its argument is the cursor's name.
pub const CURRENT_OF_MARKER: &str = "\0pgarbor current of";

/// Rewrite the `WHERE CURRENT OF cursor` of an UPDATE or DELETE (gram.y `where_or_current_clause`)
/// into `WHERE "<CURRENT_OF_MARKER>"(cursor)`. It is the whole WHERE clause: anywhere else, and in
/// front of more conditions, the words stay as they are and are a syntax error.
fn mark_where_current_of(toks: &[TokenWithSpan], src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
    let word = |k: usize, w: &str| bare_word(&toks[k].token).as_deref() == Some(w);
    let mut out = Vec::with_capacity(toks.len() + 2);
    // Per open parenthesis, once its statement has started: that statement takes the clause.
    let mut positioned = vec![None];
    let mut previous: Option<usize> = None;
    let mut i = 0;
    while i < toks.len() {
        match &toks[i].token {
            Token::Whitespace(_) => {
                out.push(toks[i].clone());
                i += 1;
                continue;
            }
            Token::LParen => positioned.push(None),
            Token::RParen if positioned.len() > 1 => {
                positioned.pop();
            }
            Token::SemiColon => positioned = vec![None],
            _ => {}
        }
        // Most of these keywords are unreserved and name columns, tables and CTEs too. One starts a
        // statement only here: first, around a parenthesis (a CTE's body or what follows the WITH
        // list), or after the words of EXPLAIN, PREPARE, CREATE RULE and BEGIN ATOMIC.
        let starts = previous.is_none_or(|p| {
            matches!(toks[p].token, Token::SemiColon | Token::LParen | Token::RParen)
                || ["EXPLAIN", "ANALYZE", "ANALYSE", "VERBOSE", "AS", "ATOMIC", "ALSO", "INSTEAD"].iter().any(|w| word(p, w))
        });
        if let Some(top @ None) = positioned.last_mut().filter(|_| starts) {
            if word(i, "UPDATE") || word(i, "DELETE") {
                *top = Some(true);
            } else if ["SELECT", "INSERT", "MERGE", "DO"].iter().any(|w| word(i, w)) {
                *top = Some(false);
            }
        }
        previous = Some(i);
        out.push(toks[i].clone());
        i += 1;
        if !word(i - 1, "WHERE") || positioned.last() != Some(&Some(true)) {
            continue;
        }
        let Some(current) = next_significant(toks, i) else { continue };
        let Some(of) = next_significant(toks, current + 1) else { continue };
        let Some(name) = next_significant(toks, of + 1) else { continue };
        if !word(current, "CURRENT") || !word(of, "OF") {
            continue;
        }
        if !matches!(toks[name].token, Token::Word(_)) {
            return Err(unexpected_token(toks, name, src));
        }
        if let Some(after) = next_significant(toks, name + 1) {
            if !matches!(toks[after].token, Token::SemiColon | Token::RParen | Token::EOF) && !word(after, "RETURNING") {
                return Err(unexpected_token(toks, after, src));
            }
        }
        out.push(synth(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space), toks[current].span));
        out.push(marker_word(CURRENT_OF_MARKER, toks[current].span));
        out.push(synth(Token::LParen, toks[of].span));
        out.push(toks[name].clone());
        out.push(synth(Token::RParen, toks[name].span));
        previous = Some(name);
        i = name + 1;
    }
    Ok(out)
}

/// 42601 at a token, or at the end of the text.
pub(crate) fn unexpected_token(toks: &[TokenWithSpan], at: usize, src: &SourceMap) -> PgError {
    if matches!(toks[at].token, Token::EOF) {
        return PgError::new(pgarbor_common::SqlState::SYNTAX_ERROR, "syntax error at end of input");
    }
    let err = PgError::new(pgarbor_common::SqlState::SYNTAX_ERROR, format!("syntax error at or near \"{}\"", toks[at].token));
    match src.char_pos(toks[at].span.start) {
        Some(pos) => err.with_position(pos),
        None => err,
    }
}

/// Prefix of the name of the placeholder item that carries the `SEARCH` / `CYCLE` clauses of the CTE
/// before it (see [`mark_cte_search_cycle`]; folded back by `binder::cte_search`).
pub const CTE_SEARCH_CYCLE_MARKER: &str = "\0pgarbor search cycle";

/// Remove the `SEARCH` / `CYCLE` marker separators `\x1e` and `\x1f` from a field, reversibly.
fn escape_marker_field(field: &str) -> String {
    field.replace('\x1b', "\x1b0").replace('\x1e', "\x1b1").replace('\x1f', "\x1b2")
}

/// The inverse of [`escape_marker_field`].
pub(crate) fn unescape_marker_field(field: &str) -> String {
    field.replace("\x1b1", "\x1e").replace("\x1b2", "\x1f").replace("\x1b0", "\x1b")
}

/// `WITH [RECURSIVE] q AS (...) SEARCH {BREADTH|DEPTH} FIRST BY cols SET col` and `... CYCLE cols SET col
/// [TO v DEFAULT d] USING path` (gram.y `opt_search_clause`, `opt_cycle_clause`). sqlparser has neither, so
/// the clauses become an extra item `, "name" AS (SELECT 1)`, the name holding their parts: separated by `\x1f`, a
/// `search` record is (`S`, position, `B`|`D`, column, columns..) and a `cycle` record is (`C`, position,
/// mark, path, `TO` text, `DEFAULT` text, its position, columns..), records separated by `\x1e`. Names and texts are escaped
/// ([`escape_marker_field`]), since quoted names and literals may hold either separator. Anything else is left
/// for the parser to reject.
fn mark_cte_search_cycle(toks: Vec<TokenWithSpan>, src: &SourceMap) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_) | Token::EOF)).collect();
    let tok = |k: usize| sig.get(k).map(|&i| &toks[i].token);
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let is = |k: usize, w: &str| word(k).as_deref() == Some(w);
    let name = |k: usize| tok(k).and_then(ident_text).map(|n| escape_marker_field(&n));
    let pos = |k: usize| sig.get(k).and_then(|&i| src.char_pos(toks[i].span.start)).unwrap_or(0);
    // `a, b, c SET`: the names and the index of `SET`.
    let names_then_set = |mut k: usize| -> Option<(Vec<String>, usize)> {
        let mut names = Vec::new();
        loop {
            names.push(name(k)?);
            if matches!(tok(k + 1), Some(Token::Comma)) {
                k += 2;
            } else {
                return is(k + 1, "SET").then_some((names, k + 1));
            }
        }
    };
    let text = |from: usize, to: usize| -> String {
        let written: String = sig[from..to].iter().map(|&i| format!("{} ", toks[i].token)).collect();
        escape_marker_field(&written)
    };
    let search = |k: usize| -> Option<(String, usize)> {
        let order = match word(k + 1).as_deref() {
            Some("BREADTH") => "B",
            Some("DEPTH") => "D",
            _ => return None,
        };
        if !is(k, "SEARCH") || !is(k + 2, "FIRST") || !is(k + 3, "BY") {
            return None;
        }
        let (cols, set) = names_then_set(k + 4)?;
        let record = format!("S\x1f{}\x1f{order}\x1f{}\x1f{}", pos(k), name(set + 1)?, cols.join("\x1f"));
        Some((record, set + 2))
    };
    let cycle = |k: usize| -> Option<(String, usize)> {
        if !is(k, "CYCLE") {
            return None;
        }
        let (cols, set) = names_then_set(k + 1)?;
        let mark = name(set + 1)?;
        let mut at = set + 2;
        let (mut to, mut default) = ("TRUE".to_string(), "FALSE".to_string());
        let mut default_at = 0;
        if is(at, "TO") {
            let split = (at + 1..sig.len()).find(|&j| is(j, "DEFAULT"))?;
            let using = (split + 1..sig.len()).find(|&j| is(j, "USING"))?;
            default_at = pos(split + 1);
            to = text(at + 1, split);
            default = text(split + 1, using);
            at = using;
        }
        if !is(at, "USING") {
            return None;
        }
        let record = format!("C\x1f{}\x1f{mark}\x1f{}\x1f{to}\x1f{default}\x1f{default_at}\x1f{}", pos(k), name(at + 1)?, cols.join("\x1f"));
        Some((record, at + 2))
    };
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut copied = 0usize;
    for k in 1..sig.len() {
        if sig[k] < copied || !matches!(tok(k - 1), Some(Token::RParen)) {
            continue;
        }
        let mut records = Vec::new();
        let mut end = k;
        if let Some((record, next)) = search(end) {
            records.push(record);
            end = next;
        }
        if let Some((record, next)) = cycle(end) {
            records.push(record);
            end = next;
        }
        if records.is_empty() {
            continue;
        }
        let span = toks[sig[k]].span;
        let marker = format!("{CTE_SEARCH_CYCLE_MARKER}\x1e{}", records.join("\x1e"));
        out.extend_from_slice(&toks[copied..sig[k]]);
        out.push(TokenWithSpan::new(Token::Comma, span));
        out.push(marker_word(&marker, span));
        out.push(TokenWithSpan::new(Token::make_keyword("AS"), span));
        out.push(TokenWithSpan::new(Token::LParen, span));
        out.push(TokenWithSpan::new(Token::make_keyword("SELECT"), span));
        out.push(TokenWithSpan::new(Token::Number("1".into(), false), span));
        out.push(TokenWithSpan::new(Token::RParen, span));
        copied = sig[end - 1] + 1;
    }
    out.extend_from_slice(&toks[copied..]);
    out
}

/// Prefix of the constraint name of a `VALIDATE CONSTRAINT` item that stands for `ALTER CONSTRAINT`
/// (see [`mark_alter_constraint`]).
pub const ALTER_CONSTRAINT_MARKER: &str = "\0pgarbor alter constraint:";

/// Marker identifier standing for a table constraint `NOT NULL column` inside `CHECK (marker + column)`.
pub const TABLE_NOT_NULL_MARKER: &str = "\0pgarbor table not null";

/// A column's `[CONSTRAINT n] NOT NULL NO INHERIT`, which sqlparser lacks, becomes the table constraint
/// `[CONSTRAINT n] NOT NULL column NO INHERIT` behind that column (PG collects both in one list).
fn column_not_null_no_inherit(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_) | Token::EOF)).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let head: Vec<String> = (0..6).filter_map(word).collect();
    if head.first().is_none_or(|w| w != "CREATE") || head.iter().all(|w| w != "TABLE") {
        return toks;
    }
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut moved: Vec<TokenWithSpan> = Vec::new();
    let (mut copied, mut depth, mut column) = (0usize, 0i32, 0usize);
    for k in 0..sig.len() {
        let at = sig[k];
        let ends = depth == 1 && matches!(toks[at].token, Token::Comma | Token::RParen);
        if ends && !moved.is_empty() {
            out.extend_from_slice(&toks[copied..at]);
            out.append(&mut moved);
            copied = at;
        }
        // Brackets nest too: the comma of `DEFAULT ARRAY[1, 2]` separates array elements, not table elements.
        match toks[at].token {
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen | Token::RBracket => depth -= 1,
            _ => {}
        }
        if depth == 1 && matches!(toks[at].token, Token::LParen | Token::Comma) {
            column = k + 1;
        }
        let no_inherit = ["NOT", "NULL", "NO", "INHERIT"].iter().enumerate().all(|(n, w)| word(k + n).as_deref() == Some(*w));
        if depth != 1 || !no_inherit {
            continue;
        }
        let start = if k >= 2 && word(k - 2).as_deref() == Some("CONSTRAINT") { k - 2 } else { k };
        // At the head of an element this is the table constraint itself.
        if start <= column || sig[start] < copied {
            continue;
        }
        let name = toks[sig[column]].clone();
        let space = TokenWithSpan::new(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space), name.span);
        moved.push(TokenWithSpan::new(Token::Comma, name.span));
        for &i in &sig[start..k + 2] {
            moved.extend([toks[i].clone(), space.clone()]);
        }
        moved.extend([name, space.clone(), toks[sig[k + 2]].clone(), space, toks[sig[k + 3]].clone()]);
        out.extend_from_slice(&toks[copied..sig[start]]);
        copied = sig[k + 3] + 1;
    }
    out.extend_from_slice(&toks[copied..]);
    out
}

/// PG 18 table constraint `[CONSTRAINT n] NOT NULL column [NO INHERIT] [NOT VALID]`, which sqlparser
/// lacks, becomes a CHECK holding a marker. CREATE TABLE ignores `NOT VALID` there.
fn mark_table_not_null(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_) | Token::EOF)).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let head: Vec<String> = (0..6).filter_map(word).collect();
    let create = head.first().is_some_and(|w| w == "CREATE") && head.iter().any(|w| w == "TABLE");
    let alter = head.first().is_some_and(|w| w == "ALTER") && head.iter().skip(1).take(2).any(|w| w == "TABLE");
    if !create && !alter {
        return toks;
    }
    let mut depth = 0i32;
    // (first token replaced, the column name, replacement)
    let mut edits: Vec<(usize, usize)> = Vec::new();
    for k in 0..sig.len() {
        match toks[sig[k]].token {
            Token::LParen => depth += 1,
            Token::RParen => depth -= 1,
            _ => {}
        }
        if word(k).as_deref() != Some("NOT") || word(k + 1).as_deref() != Some("NULL") {
            continue;
        }
        if !sig.get(k + 2).is_some_and(|&i| matches!(toks[i].token, Token::Word(_))) {
            continue;
        }
        let start = if k >= 2 && word(k - 2).as_deref() == Some("CONSTRAINT") { k - 2 } else { k };
        let Some(before) = start.checked_sub(1) else { continue };
        let element = if create {
            depth == 1 && matches!(toks[sig[before]].token, Token::LParen | Token::Comma)
        } else {
            depth == 0 && word(before).as_deref() == Some("ADD")
        };
        if element {
            edits.push((sig[k], sig[k + 2]));
        }
    }
    if edits.is_empty() {
        return toks;
    }
    let mut out = Vec::with_capacity(toks.len() + 8 * edits.len());
    let mut i = 0;
    let mut edits = edits.into_iter().peekable();
    while i < toks.len() {
        let Some((from, column)) = edits.next_if(|&(from, _)| from == i) else {
            out.push(toks[i].clone());
            i += 1;
            continue;
        };
        let span = toks[from].span;
        let space = || TokenWithSpan::new(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space), span);
        for token in [
            Token::make_word("CHECK", None),
            Token::LParen,
            Token::make_word(TABLE_NOT_NULL_MARKER, Some('"')),
            Token::Plus,
        ] {
            out.push(TokenWithSpan::new(token, span));
            out.push(space());
        }
        out.push(toks[column].clone());
        out.push(TokenWithSpan::new(Token::RParen, toks[column].span));
        i = column + 1;
        if !create {
            // gram.y takes the attributes in any order; sqlparser wants NO INHERIT before NOT VALID.
            let rest: Vec<usize> =
                (i..toks.len()).filter(|&j| !matches!(toks[j].token, Token::Whitespace(_))).take(4).collect();
            let words: Vec<String> = rest.iter().filter_map(|&j| bare_word(&toks[j].token)).collect();
            if words == ["NOT", "VALID", "NO", "INHERIT"] {
                let space = out.last().map(|t| TokenWithSpan::new(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space), t.span));
                for &j in &[rest[2], rest[3], rest[0], rest[1]] {
                    out.extend(space.clone());
                    out.push(toks[j].clone());
                }
                i = rest[3] + 1;
            }
        }
        if create {
            // Drop a trailing NOT VALID, after an optional NO INHERIT.
            let mut rest = (i..toks.len()).filter(|&j| !matches!(toks[j].token, Token::Whitespace(_)));
            let mut next = rest.next();
            let is = |j: Option<usize>, w: &str| j.and_then(|j| bare_word(&toks[j].token)).as_deref() == Some(w);
            if is(next, "NO") {
                rest.next();
                next = rest.next();
            }
            if is(next, "NOT") {
                let valid = rest.next();
                if let (Some(not), Some(valid)) = (next, valid.filter(|_| is(valid, "VALID"))) {
                    out.extend_from_slice(&toks[i..not]);
                    i = valid + 1;
                }
            }
        }
    }
    out
}

/// `ALTER TABLE t ALTER CONSTRAINT name { [NOT] ENFORCED | [NOT] DEFERRABLE | INITIALLY .. }` (gram.y
/// `AlterConstraintStmt`, `ConstraintAttributeSpec`). sqlparser lacks it, so the item becomes
/// `VALIDATE CONSTRAINT "<marker>DIE Q:name"`: one flag each for deferrable, initially deferred, enforced and
/// inherit (`y`, `n`, or `-` when not written) and one for a quoted name. `NOT VALID` is refused here.
fn mark_alter_constraint(toks: Vec<TokenWithSpan>, src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_) | Token::EOF)).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if word(0).as_deref() != Some("ALTER") || word(1).as_deref() != Some("TABLE") {
        return Ok(toks);
    }
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut copied = 0usize;
    for k in 2..sig.len() {
        if word(k).as_deref() != Some("ALTER") || word(k + 1).as_deref() != Some("CONSTRAINT") {
            continue;
        }
        let Some(&name_at) = sig.get(k + 2) else { continue };
        let Token::Word(name) = &toks[name_at].token else { continue };
        let pos = |j: usize| sig.get(j).and_then(|&i| src.char_pos(toks[i].span.start));
        let conflict = |j: usize| {
            PgError::syntax("conflicting constraint properties", pos(j))
        };
        // [deferrable, initially deferred, enforced, inherit]
        let mut flags: [Option<bool>; 4] = [None; 4];
        let mut j = k + 3;
        let mut last = k + 2;
        // `INHERIT` is a form of its own; `NO INHERIT` is one of the attributes.
        if word(j).as_deref() == Some("INHERIT") {
            flags[3] = Some(true);
            last = j;
            j += 1;
            if !matches!(sig.get(j).map(|&i| &toks[i].token), None | Some(Token::Comma | Token::SemiColon)) {
                let written = sig.get(j).map(|&i| toks[i].token.to_string()).unwrap_or_default();
                return Err(PgError::syntax(format!("syntax error at or near \"{written}\""), pos(j)));
            }
        }
        while flags[3] != Some(true) && j < sig.len() {
            let not = word(j).as_deref() == Some("NOT");
            let at = j + usize::from(not || word(j).as_deref() == Some("NO"));
            if word(j).as_deref() == Some("NO") && word(at).as_deref() != Some("INHERIT") {
                // gram.y takes `NO` only in `NO INHERIT`: `NO DEFERRABLE` fails at the word after `NO`.
                let msg = match sig.get(at).map(|&i| toks[i].token.to_string()) {
                    Some(written) => format!("syntax error at or near \"{written}\""),
                    None => "syntax error at end of input".to_owned(),
                };
                return Err(PgError::syntax(msg, pos(at)));
            }
            if not && word(at).as_deref() == Some("VALID") {
                let err = PgError::new(pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED, "constraints cannot be altered to be NOT VALID");
                return Err(match pos(j) {
                    Some(p) => err.with_position(p),
                    None => err,
                });
            }
            let (slot, value, end) = match word(at).as_deref() {
                Some("INHERIT") if word(j).as_deref() == Some("NO") => (3, false, at),
                Some("DEFERRABLE") => (0, !not, at),
                Some("ENFORCED") => (2, !not, at),
                Some("INITIALLY") if !not => match word(at + 1).as_deref() {
                    Some("DEFERRED") => (1, true, at + 1),
                    Some("IMMEDIATE") => (1, false, at + 1),
                    _ => break,
                },
                _ => break,
            };
            if flags[slot].is_some_and(|v| v != value) {
                return Err(conflict(j));
            }
            flags[slot] = Some(value);
            if flags[0] == Some(false) && flags[1] == Some(true) {
                return Err(PgError::syntax("constraint declared INITIALLY DEFERRED must be DEFERRABLE", pos(j)));
            }
            last = end;
            j = end + 1;
        }
        if !matches!(sig.get(j).map(|&i| &toks[i].token), None | Some(Token::Comma | Token::SemiColon)) {
            let err = PgError::unimplemented("SQL-01", "this form of ALTER TABLE ALTER CONSTRAINT");
            return Err(match pos(k + 1) {
                Some(p) => err.with_position(p),
                None => err,
            });
        }
        let flag = |f: Option<bool>| match f {
            Some(true) => 'y',
            Some(false) => 'n',
            None => '-',
        };
        let marked = format!(
            "{ALTER_CONSTRAINT_MARKER}{}{}{}{}{}:{}",
            flag(flags[0]),
            flag(flags[1]),
            flag(flags[2]),
            flag(flags[3]),
            flag(Some(name.quote_style.is_some())),
            name.value
        );
        out.extend_from_slice(&toks[copied..sig[k]]);
        out.push(TokenWithSpan::new(Token::make_keyword("VALIDATE"), toks[sig[k]].span));
        out.extend_from_slice(&toks[sig[k] + 1..name_at]);
        out.push(TokenWithSpan::new(Token::make_word(&marked, Some('"')), toks[name_at].span));
        copied = sig[last] + 1;
    }
    out.extend_from_slice(&toks[copied..]);
    Ok(out)
}

/// Prefix of the constraint name of a `VALIDATE CONSTRAINT` item that stands for `SET ACCESS METHOD`
/// (see [`mark_set_access_method`]). The method name follows; nothing follows for `DEFAULT`.
pub const SET_ACCESS_METHOD_MARKER: &str = "\0pgarbor set access method:";

/// The same for `SET TABLESPACE`; the tablespace name follows.
pub const SET_TABLESPACE_MARKER: &str = "\0pgarbor set tablespace:";

/// `ALTER TABLE t SET ACCESS METHOD { name | DEFAULT }` (gram.y `AT_SetAccessMethod`) and `SET TABLESPACE name`.
/// sqlparser lacks them, so the item becomes `VALIDATE CONSTRAINT "<marker>name"`.
fn mark_set_access_method(toks: Vec<TokenWithSpan>, src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_) | Token::EOF)).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if word(0).as_deref() != Some("ALTER") || word(1).as_deref() != Some("TABLE") {
        return Ok(toks);
    }
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut copied = 0usize;
    for k in 2..sig.len() {
        // A method named `set` belongs to the clause before it and starts no clause of its own.
        if sig[k] < copied || word(k).as_deref() != Some("SET") {
            continue;
        }
        let (marker, name_k) = match (word(k + 1).as_deref(), word(k + 2).as_deref()) {
            (Some("ACCESS"), Some("METHOD")) => (SET_ACCESS_METHOD_MARKER, k + 3),
            (Some("TABLESPACE"), _) => (SET_TABLESPACE_MARKER, k + 2),
            _ => continue,
        };
        let Some(&name_at) = sig.get(name_k) else {
            if marker == SET_TABLESPACE_MARKER {
                return Err(unexpected_token(&toks, toks.len() - 1, src));
            }
            continue;
        };
        let name = if marker == SET_ACCESS_METHOD_MARKER && word(name_k).as_deref() == Some("DEFAULT") {
            String::new()
        } else {
            match ident_text(&toks[name_at].token) {
                Some(n) => n,
                None => continue,
            }
        };
        let span = toks[sig[k]].span;
        out.extend_from_slice(&toks[copied..sig[k]]);
        out.push(TokenWithSpan::new(Token::make_keyword("VALIDATE"), span));
        out.push(TokenWithSpan::new(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space), span));
        out.push(TokenWithSpan::new(Token::make_keyword("CONSTRAINT"), span));
        out.push(TokenWithSpan::new(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space), span));
        out.push(TokenWithSpan::new(Token::make_word(&format!("{marker}{name}"), Some('"')), toks[name_at].span));
        copied = name_at + 1;
    }
    out.extend_from_slice(&toks[copied..]);
    Ok(out)
}

/// PostgreSQL takes no indirection after an `ARRAY[..]` constructor (gram.y `ARRAY array_expr` is a `c_expr`
/// without `opt_indirection`), so `ARRAY[1,2][1]` is a syntax error at the `[`. sqlparser reads the subscript
/// onto any expression, so it is rejected here.
fn reject_array_constructor_subscript(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
    for i in 0..toks.len() {
        if bare_word(&toks[i].token).as_deref() != Some("ARRAY") {
            continue;
        }
        let Some(open) = next_significant(toks, i + 1) else { continue };
        if !matches!(toks[open].token, Token::LBracket) {
            continue;
        }
        let Some(close) = bracket_close(toks, open) else { continue };
        let Some(next) = next_significant(toks, close + 1) else { continue };
        if matches!(toks[next].token, Token::LBracket) {
            return Err(diag::syntax_error_near("[", src.char_pos(toks[next].span.start)));
        }
    }
    Ok(())
}

/// `CREATE [UNIQUE] INDEX .. INCLUDE (elements)`: gram.y accepts an expression as an included element
/// (`index_elem`), and PG's `DefineIndex` rejects it as 0A000 with no position. sqlparser's `INCLUDE`
/// takes bare identifiers only, so the statement is rejected here when a group element contains a `(`.
/// Only that first `INCLUDE (` group of the index statement is examined.
fn reject_include_expressions(toks: &[TokenWithSpan]) -> Result<()> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_) | Token::EOF)).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let is_lparen = |k: usize| sig.get(k).is_some_and(|&i| matches!(toks[i].token, Token::LParen));
    if word(0).as_deref() != Some("CREATE") {
        return Ok(());
    }
    // `INDEX` is unreserved, so it counts only here: elsewhere it can name the object being created.
    let index_at = if word(1).as_deref() == Some("UNIQUE") { 2 } else { 1 };
    if word(index_at).as_deref() != Some("INDEX") {
        return Ok(());
    }
    // The key group comes before the INCLUDE clause. Skip it (and every other
    // parenthesized group) so calls named include inside expressions do not match.
    let mut k = index_at + 1;
    let mut inc = None;
    let mut seen_keys = false;
    while k < sig.len() {
        if seen_keys && word(k).as_deref() == Some("WHERE") {
            break;
        }
        if seen_keys && word(k).as_deref() == Some("INCLUDE") && is_lparen(k + 1) {
            inc = Some(k);
            break;
        }
        if is_lparen(k) {
            seen_keys = true;
            let next = after_group(toks, &sig, k);
            if next == k { break; }
            k = next;
        } else {
            k += 1;
        }
    }
    let Some(inc) = inc else { return Ok(()) };
    let end = after_group(toks, &sig, inc + 1).saturating_sub(1);
    if (inc + 2..end).any(is_lparen) {
        return Err(expression_in_include());
    }
    Ok(())
}

fn expression_in_include() -> PgError {
    PgError::new(pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED, "expressions are not supported in included columns")
}

/// Significant index just after the `)` that closes the `(` at significant index `open`; `open` itself
/// when the parentheses never balance.
fn after_group(toks: &[TokenWithSpan], sig: &[usize], open: usize) -> usize {
    let mut depth = 0usize;
    for k in open..sig.len() {
        match toks[sig[k]].token {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return k + 1;
                }
            }
            _ => {}
        }
    }
    open
}

/// Is this the head of `CREATE [OR REPLACE] FUNCTION|PROCEDURE` (the first significant words)?
fn is_function_header(head: &[&str]) -> bool {
    matches!(
        head,
        ["CREATE", "FUNCTION" | "PROCEDURE", ..] | ["CREATE", "OR", "REPLACE", "FUNCTION" | "PROCEDURE", ..]
    )
}

/// Split the token stream on top-level `;` (module docs, step 3). Returns the non-empty chunks as
/// half-open token index ranges, each trimmed to its first and last non-whitespace token. Inside a
/// `CREATE FUNCTION|PROCEDURE ... BEGIN ATOMIC ... END` body the semicolons do not split.
fn split_statements(tokens: &[TokenWithSpan]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut end = tokens.len();
    // Significant (non-whitespace) leading words of the current chunk, at most four.
    let mut head: Vec<String> = Vec::new();
    let mut prev_begin = false;
    let mut atomic_open = false;
    let mut case_depth = 0usize;
    // Parenthesis depth of the current chunk. A `CREATE [OR REPLACE] RULE` action list
    // `DO ALSO ( stmt; stmt )` keeps its semicolons inside parentheses, so they do not split.
    let mut paren_depth = 0usize;
    for (i, t) in tokens.iter().enumerate() {
        let rule_head: Vec<&str> = head.iter().map(String::as_str).collect();
        let rule_chunk = matches!(rule_head.as_slice(), ["CREATE", "RULE", ..] | ["CREATE", "OR", "REPLACE", "RULE", ..]);
        match &t.token {
            Token::EOF => {
                end = i;
                break;
            }
            Token::Whitespace(_) => continue,
            Token::SemiColon if !atomic_open && !(rule_chunk && paren_depth > 0) => {
                if let Some(r) = trim_range(tokens, start, i) {
                    out.push(r);
                }
                start = i + 1;
                head.clear();
                prev_begin = false;
                case_depth = 0;
                paren_depth = 0;
                continue;
            }
            Token::LParen => paren_depth += 1,
            Token::RParen => paren_depth = paren_depth.saturating_sub(1),
            _ => {}
        }
        let word = bare_word(&t.token);
        let name: &str = word.as_deref().unwrap_or("");
        if head.len() < 4 {
            head.push(name.to_string());
        }
        if atomic_open {
            match name {
                "CASE" => case_depth += 1,
                "END" => {
                    if case_depth == 0 {
                        atomic_open = false;
                    } else {
                        case_depth -= 1;
                    }
                }
                _ => {}
            }
        } else if prev_begin && name == "ATOMIC" {
            let head_refs: Vec<&str> = head.iter().map(String::as_str).collect();
            if is_function_header(&head_refs) {
                atomic_open = true;
                case_depth = 0;
            }
        }
        prev_begin = name == "BEGIN";
    }
    if let Some(r) = trim_range(tokens, start, end) {
        out.push(r);
    }
    out
}

/// Half-open range `[first, last + 1)` of the non-whitespace tokens in `tokens[start..end]`.
fn trim_range(tokens: &[TokenWithSpan], start: usize, end: usize) -> Option<(usize, usize)> {
    let mut first = None;
    let mut last = None;
    for (i, t) in tokens.iter().enumerate().take(end).skip(start) {
        if !matches!(t.token, Token::Whitespace(_)) {
            if first.is_none() {
                first = Some(i);
            }
            last = Some(i);
        }
    }
    match (first, last) {
        (Some(f), Some(l)) => Some((f, l + 1)),
        _ => None,
    }
}

/// Joins `*` with a directly following `=`, `<>`, `<`, `<=`, `>` or `>=` into one operator token. PostgreSQL's
/// lexer reads `*=`, `*<>`, `*<`, `*<=`, `*>`, `*>=` (the record binary comparisons, `catalog_data::operators`)
/// as one operator each, but sqlparser's `*` never starts an operator name, so the run splits into two tokens.
/// Only these exact spellings are joined: `2 * -1`, `count(*)` and `t.*` keep their tokens.
fn join_composite_compare_ops(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        if matches!(toks[i].token, Token::Mul) {
            if let Some(next) = toks.get(i + 1) {
                let suffix = match next.token {
                    Token::Eq => Some("="),
                    Token::Neq => Some("<>"),
                    Token::Lt => Some("<"),
                    Token::LtEq => Some("<="),
                    Token::Gt => Some(">"),
                    Token::GtEq => Some(">="),
                    _ => None,
                };
                if let (Some(suffix), true) = (suffix, next.span.start == toks[i].span.end) {
                    let span = Span::new(toks[i].span.start, next.span.end);
                    out.push(TokenWithSpan::new(Token::CustomBinaryOperator(format!("*{suffix}")), span));
                    i += 2;
                    continue;
                }
            }
        }
        out.push(toks[i].clone());
        i += 1;
    }
    out
}

/// Rewrites PostgreSQL's typed literal `type_name 'text'` (gram.y `ConstTypename Sconst`, where the type is any
/// identifier) into `CAST('text' AS type_name)`. sqlparser reads `type 'text'` only for its built-in type
/// keywords; for any other word it takes the word as a column name, so `inet '10.0.0.1' = x` fails at `=`.
/// Only plain words qualify (quoted, not a keyword, or `name`), so a clause keyword such as `SELECT 'a'` or
/// `AND 'b'` never becomes a type. Used only when the chunk fails to parse as written ([`parse_ast_chunk`]).
/// `None` when the tokens hold no such pair.
fn typed_literal_as_cast(toks: &[TokenWithSpan], applies: impl Fn(&str) -> bool) -> Option<Vec<TokenWithSpan>> {
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len() + 4);
    let mut changed = false;
    let mut i = 0;
    while i < toks.len() {
        if let Token::Word(w) = &toks[i].token {
            let plain = (w.quote_style.is_some() || matches!(w.keyword, Keyword::NoKeyword | Keyword::NAME))
                && applies(&w.value);
            if let (true, Some(j)) = (plain, next_significant(toks, i + 1)) {
                if matches!(toks[j].token, Token::SingleQuotedString(_)) {
                    out.push(TokenWithSpan::new(Token::make_keyword("CAST"), toks[i].span));
                    out.push(TokenWithSpan::new(Token::LParen, toks[i].span));
                    out.push(toks[j].clone());
                    out.push(TokenWithSpan::new(Token::make_keyword("AS"), toks[j].span));
                    out.push(toks[i].clone());
                    out.push(TokenWithSpan::new(Token::RParen, toks[j].span));
                    changed = true;
                    i = j + 1;
                    continue;
                }
            }
        }
        out.push(toks[i].clone());
        i += 1;
    }
    changed.then_some(out)
}

/// `RESET TIME ZONE` is `RESET timezone` (gram.y `generic_reset`), which sqlparser cannot read.
fn reset_time_zone(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let mut out = toks.to_vec();
    if word(0).as_deref() == Some("RESET") && word(1).as_deref() == Some("TIME") && word(2).as_deref() == Some("ZONE") {
        out[sig[1]].token = Token::make_word("timezone", None);
        out.remove(sig[2]);
    }
    out
}

/// Builtin types sqlparser has no typed-literal syntax for. It reads `inet '...'` as a column with a
/// string alias, which parses, so these are rewritten before parsing ([`typed_literal_as_cast`]).
fn is_alias_prone_type(name: &str) -> bool {
    [
        "inet", "cidr", "macaddr", "macaddr8", "money", "pg_lsn", "pg_snapshot", "txid_snapshot", "tid", "oid", "xid", "xid8",
        "cid", "int2vector", "oidvector", "jsonpath", "int4range", "int8range", "numrange", "daterange", "tsrange", "tstzrange",
        "int4multirange", "int8multirange", "nummultirange", "datemultirange", "tsmultirange", "tstzmultirange",
    ]
        .iter()
        .chain(&["int4range", "int8range", "numrange", "daterange", "tsrange", "tstzrange"])
        .chain(&["int4multirange", "int8multirange", "nummultirange", "datemultirange", "tsmultirange", "tstzmultirange"])
        .any(|t| name.eq_ignore_ascii_case(t))
}

/// Parse one chunk (tokens end with EOF) with sqlparser; the whole chunk must be one statement. A chunk that
/// fails as written is retried with its typed literals rewritten ([`typed_literal_as_cast`]); the retry is used
/// only when it parses, otherwise the original error is returned.
fn parse_ast_chunk(toks: &[TokenWithSpan], src: &SourceMap) -> Result<Statement> {
    let err = match parse_ast_tokens(toks, src) {
        Ok(stmt) => return Ok(stmt),
        Err(err) => err,
    };
    let typed = typed_literal_as_cast(toks, |_| true);
    let nested = cast_collate_as_nested(typed.as_deref().unwrap_or(toks));
    let Some(rewritten) = nested.or(typed) else {
        return Err(err);
    };
    parse_ast_tokens(&rewritten, src).or(Err(err))
}

/// Sig index just past the type that follows the `::` at sig index `colons` (gram.y `Typename`: a possibly
/// qualified name, the multi-word spellings, an optional `(modifiers)` and `[]` suffixes). `None` when no type
/// name follows.
fn cast_type_end(toks: &[TokenWithSpan], sig: &[usize], colons: usize) -> Option<usize> {
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let mut k = colons + 1;
    if !matches!(sig.get(k).map(|&i| &toks[i].token), Some(Token::Word(_))) {
        return None;
    }
    k += 1;
    while matches!(sig.get(k).map(|&i| &toks[i].token), Some(Token::Period))
        && matches!(sig.get(k + 1).map(|&i| &toks[i].token), Some(Token::Word(_)))
    {
        k += 2;
    }
    let before = word(k - 1);
    match (before.as_deref(), word(k).as_deref()) {
        (Some("DOUBLE"), Some("PRECISION")) | (Some("CHARACTER" | "CHAR" | "BIT"), Some("VARYING")) => k += 1,
        _ => {}
    }
    let time_zone = |k: usize| {
        matches!(word(k).as_deref(), Some("WITH" | "WITHOUT"))
            && word(k + 1).as_deref() == Some("TIME")
            && word(k + 2).as_deref() == Some("ZONE")
    };
    if time_zone(k) {
        k += 3;
    }
    if matches!(sig.get(k).map(|&i| &toks[i].token), Some(Token::LParen)) {
        let mut depth = 0usize;
        loop {
            match sig.get(k).map(|&i| &toks[i].token) {
                Some(Token::LParen) => depth += 1,
                Some(Token::RParen) => depth = depth.checked_sub(1)?,
                Some(_) => {}
                None => return None,
            }
            k += 1;
            if depth == 0 {
                break;
            }
        }
        if time_zone(k) {
            k += 3;
        }
    }
    while matches!(sig.get(k).map(|&i| &toks[i].token), Some(Token::LBracket)) {
        k += 1;
        if matches!(sig.get(k).map(|&i| &toks[i].token), Some(Token::Number(..))) {
            k += 1;
        }
        if !matches!(sig.get(k).map(|&i| &toks[i].token), Some(Token::RBracket)) {
            return None;
        }
        k += 1;
    }
    Some(k)
}

/// Sig index of the first token of the cast operand that ends at sig index `end`: a literal, a name, a call, a
/// parenthesized group or an `ARRAY[..]` constructor, extended leftwards over `.` paths, subscripts and further
/// `::type` casts. `None` for anything else.
fn cast_operand_start(toks: &[TokenWithSpan], sig: &[usize], end: usize) -> Option<usize> {
    // Not a function name when it precedes a parenthesized group: clause and operator words.
    const NOT_CALL: &[&str] = &[
        "AND", "OR", "NOT", "IN", "ON", "WHERE", "SELECT", "WHEN", "THEN", "ELSE", "BY", "FROM", "AS", "IS", "LIKE", "ILIKE",
        "BETWEEN", "ANY", "ALL", "SOME", "EXISTS", "JOIN", "USING", "HAVING", "LIMIT", "OFFSET", "SET", "RETURNING",
        "VALUES", "DISTINCT", "UNION", "EXCEPT", "INTERSECT", "ESCAPE", "SIMILAR", "OVER", "WITH", "DO", "INTO", "CASE", "DEFAULT",
    ];
    let tok = |k: usize| &toks[sig[k]].token;
    // Start of the open bracket matching the closing one at `close`.
    let open_of = |close: usize| -> Option<usize> {
        let mut depth = 0usize;
        let mut k = close;
        loop {
            match tok(k) {
                Token::RParen | Token::RBracket | Token::RBrace => depth += 1,
                Token::LParen | Token::LBracket | Token::LBrace => {
                    depth = depth.checked_sub(1)?;
                    if depth == 0 {
                        return Some(k);
                    }
                }
                _ => {}
            }
            k = k.checked_sub(1)?;
        }
    };
    let atom_start = |e: usize| -> Option<usize> {
        match tok(e) {
            Token::Word(_)
            | Token::Number(..)
            | Token::SingleQuotedString(_)
            | Token::EscapedStringLiteral(_)
            | Token::UnicodeStringLiteral(_)
            | Token::DollarQuotedString(_)
            | Token::Placeholder(_) => Some(e),
            Token::RParen => {
                let open = open_of(e)?;
                match open.checked_sub(1).map(|p| tok(p)) {
                    Some(Token::Word(w)) if !NOT_CALL.contains(&w.value.to_ascii_uppercase().as_str()) || w.quote_style.is_some() => {
                        Some(open - 1)
                    }
                    _ => Some(open),
                }
            }
            Token::RBracket => {
                let open = open_of(e)?;
                match open.checked_sub(1).map(|p| tok(p)) {
                    Some(Token::Word(_) | Token::RParen | Token::RBracket) => Some(open - 1),
                    _ => Some(open),
                }
            }
            _ => None,
        }
    };
    let mut s = atom_start(end)?;
    // A call or subscript start returned the name token or the open bracket; walk further left over the
    // operand chain: `a.b`, `a[1]`, `x::t`.
    loop {
        let Some(p) = s.checked_sub(1) else { break };
        match tok(p) {
            Token::Period if p >= 1 => s = atom_start(p - 1)?,
            Token::DoubleColon if p >= 1 => s = atom_start(p - 1)?,
            _ => break,
        }
    }
    Some(s)
}

/// `expr::type COLLATE name` (PG `a_expr COLLATE any_name`, where `expr::type` is the operand): sqlparser reads
/// `COLLATE` only straight after a primary, so after `::type` the keyword is a syntax error. The cast and its
/// operand are wrapped in parentheses, which does not change the grammar's reading. The inserted tokens are
/// zero-width. Used only when the chunk fails to parse as written ([`parse_ast_chunk`]); `None` when no
/// `::type COLLATE` pair is present.
fn cast_collate_as_nested(toks: &[TokenWithSpan]) -> Option<Vec<TokenWithSpan>> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let mut opens = vec![0usize; toks.len()];
    let mut closes = vec![0usize; toks.len()];
    let mut changed = false;
    for c in 1..sig.len() {
        if !matches!(toks[sig[c]].token, Token::DoubleColon) {
            continue;
        }
        let Some(end) = cast_type_end(toks, &sig, c) else { continue };
        if sig.get(end).and_then(|&i| bare_word(&toks[i].token)).as_deref() != Some("COLLATE") {
            continue;
        }
        let Some(start) = cast_operand_start(toks, &sig, c - 1) else { continue };
        opens[sig[start]] += 1;
        closes[sig[end - 1]] += 1;
        changed = true;
    }
    if !changed {
        return None;
    }
    let mut out = Vec::with_capacity(toks.len() + 4);
    for (i, t) in toks.iter().enumerate() {
        for _ in 0..opens[i] {
            out.push(TokenWithSpan::new(Token::LParen, Span::new(t.span.start, t.span.start)));
        }
        out.push(t.clone());
        for _ in 0..closes[i] {
            out.push(TokenWithSpan::new(Token::RParen, Span::new(t.span.end, t.span.end)));
        }
    }
    Some(out)
}

/// Expression-level token rewrites shared by statement parsing ([`parse_ast_tokens`]) and
/// stand-alone stored expression parsing ([`parse_expr_on_stack`]).
///
/// The rewrite order preserves the invariants relied upon by `parse_ast_tokens` and `stage_tokens`:
/// - `typed_literal_as_cast` rewrites alias-prone PG typed literals (`inet '...'`) into `CAST(...)`.
/// - `at_local`, `parenthesize_operator_subscripts`, `legacy_named_arguments`,
///   `join_composite_compare_ops`, `not_before_exists`, and `interval_precision_literals` are also
///   run in `stage_tokens` for `parser_extra` and are idempotent here.
/// - `substring_similar_args` runs before `qualified_function_names` so schema-qualified names are
///   demoted to ordinary calls only after unqualified `SUBSTRING(... SIMILAR ... ESCAPE ...)` is
///   rewritten.
/// - `parser_from_expr::mark` runs before `collation_for_as_function` so it still recognizes
///   `COLLATION FOR (...)` as a special FROM-item expression.
/// - `parser_xml::rewrite` runs before `mark_variadic_args`, `mark_between_symmetric`, and
///   `trim_list_forms`.
/// - `mark_json_unique_keys` runs before `parser_sqljson::rewrite`.
/// - `mark_paren_star` runs before `parenthesize_operand_star`.
/// - `values_quantified_operand` and `mark_parenthesized_set_operand` run before
///   `mark_quantified_operator`.
fn rewrite_expr_tokens(toks: &[TokenWithSpan], src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
    let toks = typed_literal_as_cast(toks, is_alias_prone_type).unwrap_or_else(|| toks.to_vec());
    let toks = at_local(toks);
    let toks = parenthesize_operator_subscripts(toks);
    let toks = legacy_named_arguments(toks);
    let toks = join_composite_compare_ops(toks);
    let toks = not_before_exists(toks);
    let toks = interval_precision_literals(toks);
    let toks = qualified_function_names(&substring_similar_args(&toks));
    let toks = crate::parser_from_expr::mark(&toks);
    let toks = crate::parser_xml::rewrite(&toks, src)?.unwrap_or(toks);
    let toks = mark_variadic_args(&toks, src)?;
    let toks = mark_between_symmetric(&toks);
    let toks = trim_list_forms(&toks);
    let toks = collation_for_as_function(&toks);
    let toks = mark_negative_bit_length(&toks);
    let toks = mark_json_unique_keys(&toks);
    let toks = crate::parser_sqljson::rewrite(&toks, src)?.unwrap_or(toks);
    let toks = mark_paren_star(&toks);
    let toks = parenthesize_operand_star(toks);
    let toks = values_quantified_operand(&toks);
    let toks = mark_parenthesized_set_operand(&toks);
    let toks = mark_quantified_operator(&toks, src);
    Ok(toks)
}

/// The sqlparser parse of one chunk (see [`parse_ast_chunk`]).
pub(crate) fn parse_ast_tokens(toks: &[TokenWithSpan], src: &SourceMap) -> Result<Statement> {
    if let Some(at) = ctas_as_after_element_list(toks) {
        // The element form is read first, so its own errors come before the `AS` that cannot follow it.
        let mut head = toks[..at].to_vec();
        head.push(TokenWithSpan::new(Token::EOF, toks[at].span));
        parse_ast_tokens(&head, src)?;
        let near = match &toks[at].token {
            Token::Word(w) => w.value.clone(),
            _ => "AS".to_string(),
        };
        return Err(diag::syntax_error_near(&near, src.char_pos(toks[at].span.start)));
    }
    let (toks, ctas_names) = match ctas_column_name_list(toks) {
        Some((from, to, names)) => {
            let kept: Vec<TokenWithSpan> = toks[..from].iter().chain(&toks[to + 1..]).cloned().collect();
            (kept, Some(names))
        }
        None => (toks.to_vec(), None),
    };
    let toks = reset_time_zone(&toks);
    let toks = signed_connection_limit(&toks);
    let toks = mark_subscript_targets(&toks, src)?;
    let toks = mark_conflict_expressions(&toks, src)?;
    let toks = mark_conflict_target_positions(&toks);
    let toks = mark_conflict_without_target(&toks);
    let toks = mark_conflict_where(&toks, src)?;
    let toks = end_select_list_before_on_conflict(toks);
    // Run before `rewrite_expr_tokens` so `mark_variadic_args` does not rewrite `VARIADIC` inside
    // a GRANT/REVOKE function signature.
    let toks = grant_signature_types(&toks, src)?;
    let toks = rewrite_expr_tokens(&toks, src)?;
    let toks = param_name_before_mode(&toks);
    let toks = unnamed_procedure_params(&toks);
    let toks = bare_view_options(&toks);
    let (toks, no_targets) = select_into_targets(toks);
    alter_function_parallel_value(&toks)?;
    let toks = alter_procedure_as_function(&toks);
    let toks = drop_routine_as_function(&toks);
    let toks = routine_grant_as_function(&toks);
    let toks = all_column_privileges(&toks);
    let toks = qualified_domain_collation(&toks);
    let toks = maintain_privilege_marker(&toks);
    let toks = set_scoped_session_authorization(&toks);
    let toks = set_schema_and_xml_option(&toks);
    let toks = notify_dollar_payload(&toks);
    let toks = index_tablespace_clause(table_storage_clauses(&toks, src)?, src)?;
    let toks = alter_column_type_collation(toks);
    let toks = drop_domain_list_as_type(&toks);
    let toks = domain_optional_as(&toks);
    let toks = domain_null_constraints(&toks);
    if let Some(at) = procedure_set_clause(&toks) {
        let err = PgError::unimplemented("SQL-01", "CREATE PROCEDURE with a SET clause");
        return Err(match src.char_pos(toks[at].span.start) {
            Some(pos) => err.with_position(pos),
            None => err,
        });
    }
    if let Some(at) = begin_atomic_body(&toks) {
        let err = PgError::unimplemented("SQL-01", "BEGIN ATOMIC function and procedure bodies");
        return Err(match src.char_pos(toks[at].span.start) {
            Some(pos) => err.with_position(pos),
            None => err,
        });
    }
    let toks = create_procedure_as_function(&toks);
    let toks = quoted_language_as_identifier(&toks);
    let toks = unnamed_column_definition_alias(toks);
    if let Some(name) = non_column_privilege_with_columns(&toks) {
        return Err(pgarbor_common::PgError::new(
            pgarbor_common::SqlState(*b"0LP01"),
            format!("invalid privilege type {name} for column"),
        ));
    }
    let toks = match language_privilege_statement(&toks) {
        Some(Err(e)) => return Err(e),
        Some(Ok(())) => language_grant_as_schema(toks),
        None => toks,
    };
    let mut toks = toks;
    let further = further_routines(&toks).map_err(|at| {
        let err = PgError::new(pgarbor_common::SqlState::SYNTAX_ERROR, format!("syntax error at or near \"{}\"", toks[at].token));
        match src.char_pos(toks[at].span.start) {
            Some(pos) => err.with_position(pos),
            None => err,
        }
    })?;
    for range in further.into_iter().rev() {
        toks.drain(range);
    }
    let toks = large_object_privilege_statement(&toks).unwrap_or(toks);
    let toks = schema_like_privilege_statement(&toks).map_or(toks, |(rewritten, _)| rewritten);
    // sqlparser has no TYPE / DOMAIN object kinds: parse them as schema names; the binder reads the
    // kind back from the statement text ([`grant_routine_text`]).
    let toks = match type_privilege_statement(&toks) {
        Some((at, _)) => keyword_as_schema(toks, at),
        None => toks,
    };
    let toks = mark_rows_from(&toks);
    let toks = drop_external_security(&toks);
    let toks = strip_order_by_whole_row_star(&toks);
    let toks = strip_merge_target_star(toks);
    let toks = parenthesize_merge_join(toks);
    reject_truncate_identity_tail(&toks, src)?;
    let toks = mark_expression_alters(&toks, src)?;
    let toks = mark_where_current_of(&toks, src)?;
    let toks = mark_using_alias(toks, src)?;
    let toks = mark_cte_search_cycle(toks, src);
    let toks = mark_alter_constraint(toks, src)?;
    let toks = crate::parser_hier::strip_alter_table_descendants(toks);
    let toks = column_not_null_no_inherit(toks);
    let toks = mark_table_not_null(toks);
    let toks = mark_set_access_method(toks, src)?;
    reject_array_constructor_subscript(&toks, src)?;
    let toks = mark_empty_select_list(toks);
    let (toks, unique_nulls) = mark_column_unique_nulls(&toks);
    reject_generated_by_default(&toks, src)?;
    let (toks, virtual_flags) = mark_virtual_generated(&toks);
    reject_table_command_clauses(&toks, src)?;
    let table_select = table_statement_as_select(&toks);
    let toks = table_select.as_deref().unwrap_or(toks.as_slice());
    let dialect = PostgreSqlDialect {};
    let head: Vec<_> = toks.iter().filter_map(|t| bare_word(&t.token)).take(3).collect();
    let is_sequence = matches!(head.as_slice(), [a,b,..] if a == "CREATE" && b == "SEQUENCE")
        || matches!(head.as_slice(), [a,b,c] if a == "CREATE" && matches!(b.as_str(), "TEMP" | "TEMPORARY") && c == "SEQUENCE");
    // `xid8 '7616'` is a typed literal (PostgreSQL's `func_name Sconst`), which sqlparser reads as an
    // alias or stops before. The spelling is used when it parses whole; other statements are unchanged.
    let typed = nesting::spell_typed_literals(toks).filter(|spelled| parses_whole(&dialect, spelled.clone(), is_sequence));
    let toks = typed.as_deref().unwrap_or(toks);
    let mut parser = nesting::parser(&dialect, toks.to_vec())?;
    let parsed = if is_sequence { parse_sequence_flexible(&mut parser) } else { parser.parse_statement() };
    let mut stmt = match parsed {
        Ok(s) => s,
        Err(e) => {
            let err = syntax_error::translate_parser_error(&e, src, toks)?;
            return Err(err);
        }
    };
    let next = parser.peek_token();
    if !matches!(next.token, Token::EOF) {
        let (s, e) = token_bytes(src, &next.span)?;
        let near = src.slice(s, e).to_string();
        return Err(diag::syntax_error_near(&near, src.char_pos(next.span.start)));
    }
    nesting::limit(&mut stmt)?;
    if let Some(names) = ctas_names {
        attach_ctas_column_names(&mut stmt, names);
    }
    if no_targets {
        drop_no_targets_marker(&mut stmt);
    }
    restore_virtual_generated(&mut stmt, &virtual_flags)?;
    restore_column_unique_nulls(&mut stmt, &unique_nulls)?;
    Ok(stmt)
}

/// Whether `toks` parse as one statement with nothing after it (the statement path's own rule).
fn parses_whole(dialect: &PostgreSqlDialect, toks: Vec<TokenWithSpan>, is_sequence: bool) -> bool {
    let Ok(mut p) = nesting::parser(dialect, toks) else { return false };
    let parsed = if is_sequence { parse_sequence_flexible(&mut p) } else { p.parse_statement() };
    parsed.is_ok() && matches!(p.peek_token().token, Token::EOF)
}

// sqlparser 0.63 fixes SeqOptList order; PG gram.y permits any order and repetitions
// (repetitions are rejected by binding, before any catalog changes).
fn parse_sequence_flexible(p: &mut Parser<'_>) -> std::result::Result<Statement, sqlparser::parser::ParserError> {
    use sqlparser::keywords::Keyword as K;
    use sqlparser::ast::SequenceOptions as O;
    p.expect_keyword_is(K::CREATE)?;
    let temporary = p.parse_keyword(K::TEMP) || p.parse_keyword(K::TEMPORARY);
    p.expect_keyword_is(K::SEQUENCE)?;
    let if_not_exists = p.parse_keywords(&[K::IF,K::NOT,K::EXISTS]);
    let name=p.parse_object_name(false)?;
    let mut data_type=None;let mut owned_by=None;let mut sequence_options=Vec::new();
    loop {
        if p.parse_keyword(K::AS) {
            if data_type.is_some() { return Err(sqlparser::parser::ParserError::ParserError("conflicting or redundant options".into())); }
            data_type=Some(p.parse_data_type()?);
        } else if p.parse_keyword(K::INCREMENT) {
            let by=p.parse_keyword(K::BY);sequence_options.push(O::IncrementBy(p.parse_number()?,by));
        } else if p.parse_keyword(K::MINVALUE) {sequence_options.push(O::MinValue(Some(p.parse_number()?)));}
        else if p.parse_keyword(K::MAXVALUE) {sequence_options.push(O::MaxValue(Some(p.parse_number()?)));}
        else if p.parse_keyword(K::START) {let with=p.parse_keyword(K::WITH);sequence_options.push(O::StartWith(p.parse_number()?,with));}
        else if p.parse_keyword(K::CACHE) {sequence_options.push(O::Cache(p.parse_number()?));}
        else if p.parse_keyword(K::CYCLE) {sequence_options.push(O::Cycle(false));}
        else if p.parse_keyword(K::NO) {
            if p.parse_keyword(K::MINVALUE) {sequence_options.push(O::MinValue(None));}
            else if p.parse_keyword(K::MAXVALUE) {sequence_options.push(O::MaxValue(None));}
            else {p.expect_keyword_is(K::CYCLE)?;sequence_options.push(O::Cycle(true));}
        } else if p.parse_keyword(K::OWNED) {
            p.expect_keyword_is(K::BY)?;
            if owned_by.is_some() {return Err(sqlparser::parser::ParserError::ParserError("conflicting or redundant options".into()));}
            owned_by=Some(p.parse_object_name(false)?);
        } else {break;}
    }
    Ok(Statement::CreateSequence {temporary,if_not_exists,name,data_type,sequence_options,owned_by})
}
// The role parser's numeric-value path omits unary signs. Fold only the signed
// CONNECTION LIMIT literal; retain its original source span and every other token.
fn signed_connection_limit(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut out=Vec::with_capacity(toks.len());let mut i=0;
    let significant: Vec<_>=toks.iter().enumerate().filter(|(_,t)|!matches!(t.token,Token::Whitespace(_))).collect();
    while i<significant.len() {
        let (_,t)=significant[i];
        if i>=2 && bare_word(&significant[i-2].1.token).as_deref()==Some("CONNECTION")
            && bare_word(&significant[i-1].1.token).as_deref()==Some("LIMIT")
            && matches!(t.token,Token::Minus | Token::Plus) {
            if let Some((_,next))=significant.get(i+1) {
                if let Token::Number(n,long)=&next.token {
                    let sign=if matches!(t.token,Token::Minus) {"-"} else {""};
                    out.push(TokenWithSpan::new(Token::Number(format!("{sign}{n}"),*long),Span::new(t.span.start,next.span.end)));
                    i+=2;continue;
                }
            }
        }
        out.push(t.clone());i+=1;
    }
    out
}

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
mod tests {
    use super::*;

    /// The tokens of `sql` after `not_valid_last`: unquoted words upper-cased, brackets and commas as written.
    fn tokens_after_not_valid_last(sql: &str) -> Vec<String> {
        let dialect = PostgreSqlDialect {};
        let tokens = Tokenizer::new(&dialect, sql).tokenize_with_location().expect("tokenizes");
        not_valid_last(tokens)
            .iter()
            .filter_map(|t| match &t.token {
                Token::LParen => Some("(".to_string()),
                Token::RParen => Some(")".to_string()),
                Token::Comma => Some(",".to_string()),
                other => bare_word(other),
            })
            .collect()
    }

    #[test]
    fn column_unique_takes_no_enforceability() {
        let sql = "CREATE TABLE UNIQUE_NOTEN_TBL(i int UNIQUE NOT ENFORCED);";
        let tokens = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location().expect("tokenizes");
        let err = misplaced_key_enforced(&tokens, &SourceMap::new(sql)).expect_err("misplaced");
        assert_eq!(err.message, "misplaced NOT ENFORCED clause");
        assert_eq!(err.position, Some(44));
        let table = "CREATE TABLE t(i int, UNIQUE (i) NOT ENFORCED)";
        let tokens = Tokenizer::new(&PostgreSqlDialect {}, table).tokenize_with_location().expect("tokenizes");
        assert!(misplaced_key_enforced(&tokens, &SourceMap::new(table)).is_ok());
    }

    #[test]
    fn not_valid_moves_after_the_other_attributes_of_its_action() {
        assert_eq!(
            tokens_after_not_valid_last("ALTER TABLE t ADD CONSTRAINT c FOREIGN KEY (a) REFERENCES p NOT VALID NOT ENFORCED, ADD CHECK (true)"),
            ["ALTER", "TABLE", "T", "ADD", "CONSTRAINT", "C", "FOREIGN", "KEY", "(", "A", ")", "REFERENCES", "P", "NOT", "ENFORCED", "NOT", "VALID", ",", "ADD", "CHECK", "(", "TRUE", ")"]
        );
        // Without another attribute after it, `NOT VALID` stays where it is.
        assert_eq!(
            tokens_after_not_valid_last("ALTER TABLE t ADD CHECK (true) NOT VALID"),
            ["ALTER", "TABLE", "T", "ADD", "CHECK", "(", "TRUE", ")", "NOT", "VALID"]
        );
    }

    /// The storage-clause scan of `CREATE TABLE [AS]` stops at the AS that starts the query, so an unquoted
    /// `tablespace` or `using` in the query's select list is a column.
    #[test]
    fn tablespace_word_in_a_select_list_is_a_column() {
        for sql in [
            "CREATE TABLE dst AS SELECT tablespace, id FROM src",
            "CREATE MATERIALIZED VIEW mv AS SELECT tablespace, id FROM src",
            "CREATE TABLE dst TABLESPACE pg_default AS SELECT tablespace, id FROM src",
        ] {
            assert!(parse(sql).is_ok(), "{sql}");
        }
    }

    #[test]
    fn not_valid_inside_an_alter_column_expression_stays_put() {
        // `USING NOT valid NOT IN (true)` is an expression: the first NOT is not a constraint attribute.
        assert_eq!(
            tokens_after_not_valid_last("ALTER TABLE t ALTER COLUMN valid TYPE boolean USING NOT valid NOT IN (true)"),
            ["ALTER", "TABLE", "T", "ALTER", "COLUMN", "VALID", "TYPE", "BOOLEAN", "USING", "NOT", "VALID", "NOT", "IN", "(", "TRUE", ")"]
        );
    }

    /// Tokenize and split without running the extra-statement or AST parsers, so these tests do
    /// not depend on `parser_extra` (SQL-02) or the syntax-error translation (SQL-03).
    fn chunk_texts(sql: &str) -> Vec<(String, u32)> {
        let src = SourceMap::new(sql);
        let dialect = PostgreSqlDialect {};
        let tokens = Tokenizer::new(&dialect, sql).tokenize_with_location().expect("tokenizes");
        split_statements(&tokens)
            .into_iter()
            .map(|(s, e)| {
                let (b0, _) = token_bytes(&src, &tokens[s].span).expect("start");
                let (_, b1) = token_bytes(&src, &tokens[e - 1].span).expect("end");
                let pos = src.char_pos(tokens[s].span.start).expect("pos");
                (src.slice(b0, b1).to_string(), pos)
            })
            .collect()
    }

    #[test]
    fn set_access_method_named_set_starts_no_second_clause() {
        let err = parse("ALTER TABLE t SET ACCESS METHOD set ACCESS METHOD heap").expect_err("syntax error");
        assert_eq!(err.sqlstate, pgarbor_common::SqlState::SYNTAX_ERROR);
        assert_eq!(err.message, "syntax error at or near \"ACCESS\"");
        assert!(parse("ALTER TABLE t SET ACCESS METHOD set").is_ok());
    }

    #[test]
    fn splits_on_semicolons_with_positions() {
        assert_eq!(
            chunk_texts("select 1; select 2"),
            vec![("select 1".to_string(), 1), ("select 2".to_string(), 11)]
        );
    }

    #[test]
    fn semicolons_inside_literals_do_not_split() {
        assert_eq!(chunk_texts("select ';'; select 2").len(), 2);
        assert_eq!(chunk_texts("select $$a;b$$").len(), 1);
        assert_eq!(chunk_texts("select 'x;y' /* ; */ ").len(), 1);
    }

    #[test]
    fn empty_statements_are_dropped() {
        assert!(chunk_texts("").is_empty());
        assert!(chunk_texts(";;").is_empty());
        assert!(chunk_texts("-- c").is_empty());
        assert!(chunk_texts("  ;  -- c\n ; ").is_empty());
    }

    #[test]
    fn position_counts_across_newlines() {
        let v = chunk_texts("select 1;\nselect from from");
        assert_eq!(v.len(), 2);
        assert_eq!(v[1], ("select from from".to_string(), 11));
    }

    #[test]
    fn begin_atomic_body_is_one_statement() {
        let v = chunk_texts("create function f() returns int language sql begin atomic select 1; select 2; end");
        assert_eq!(v.len(), 1);
        assert!(v[0].0.ends_with("select 2; end"));
        let v = chunk_texts(
            "create or replace function f() returns int language sql begin atomic select case when true then 1 end; end; select 3",
        );
        assert_eq!(v.len(), 2);
        assert_eq!(v[1].0, "select 3");
    }

    #[test]
    fn quoted_begin_atomic_does_not_join() {
        // Not a function header: the semicolon still splits.
        assert_eq!(chunk_texts("select 'begin atomic'; select 2").len(), 2);
    }

    /// Indirected SET targets and INSERT column entries are marked; subscripts in values, query bodies and
    /// An indirected INSERT column entry is one marker identifier carrying its source text, so the
    /// binder can parse the subscripts and fields; a whole column name is left alone.
    #[test]
    fn insert_column_entry_carries_its_source_text() {
        let sql = "insert into t (k, b[1:3], c . x, d) values (1, '{}', 5, 6)";
        let dialect = PostgreSqlDialect {};
        let toks = Tokenizer::new(&dialect, sql).tokenize_with_location().expect("tokenizes");
        let marked = mark_subscript_targets(&toks, &SourceMap::new(sql)).expect("marks");
        let texts: Vec<String> = marked
            .iter()
            .filter_map(|t| match &t.token {
                Token::Word(w) => w.value.strip_prefix(INSERT_TARGET_MARKER).map(str::to_string),
                _ => None,
            })
            .collect();
        assert_eq!(texts, vec!["b[1:3]".to_string(), "c . x".to_string()]);
    }

    /// WHERE clauses are expressions and stay as they are.
    #[test]
    fn subscripted_targets_are_marked_only_in_target_lists() {
        let marked = |sql: &str| -> bool {
            let dialect = PostgreSqlDialect {};
            let toks = Tokenizer::new(&dialect, sql).tokenize_with_location().expect("tokenizes");
            mark_subscript_targets(&toks, &SourceMap::new(sql))
                .expect("marks")
                .iter()
                .any(|t| matches!(&t.token, Token::Word(w) if w.value.starts_with(SUBSCRIPT_TARGET_MARKER)))
        };
        assert!(marked("update t set a[2] = 1, b[1:2][3] = 4 where k = 1"));
        assert!(marked("insert into t (k, b[1:3][1:3]) values (1, '{}')"));
        assert!(marked("insert into t (k, c.x) values (1, 5)"));
        assert!(marked("insert into t (k) values (1) on conflict (k) do update set b[1] = 2"));
        assert!(!marked("update t set c.x = 9 where a[1] = 2"));
        assert!(!marked("insert into t values (a[1])"));
        assert!(!marked("insert into t (select a[1] from u)"));
        assert!(!marked("select a[1], b[2:3] from t"));
        // EXPLAIN options come before the explained UPDATE, which is still a target list.
        assert!(marked("explain (verbose, costs off) update t set a[1].r = 1 where a[1].i > 0"));
        assert!(marked("explain analyze update t set a[1] = 1"));
        assert!(!marked("explain (verbose) select a[1] from t"));
    }

    /// `COLLATION FOR (expr)` becomes the call `pg_collation_for(expr)`; other `COLLATION` uses are untouched.
    #[test]
    fn index_if_not_exists_requires_name() {
        let e = parse("CREATE INDEX IF NOT EXISTS ON t (a)").err().expect("syntax error");
        assert_eq!(e.message, "syntax error at or near \"ON\"");
        assert_eq!(e.position, Some(28));
        assert!(parse("CREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS i ON t (a)").is_ok());
    }

    #[test]
    fn collation_for_rewrites_to_function_name() {
        let lex = |sql: &str| {
            Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location().expect("test SQL tokenizes")
        };
        let words = |toks: &[TokenWithSpan]| -> Vec<String> { toks.iter().filter_map(|t| bare_word(&t.token)).collect() };
        let out = collation_for_as_function(&lex("SELECT COLLATION FOR (1) AS c"));
        assert_eq!(words(&out), vec!["SELECT", "PG_COLLATION_FOR", "AS", "C"]);
        let plain = lex("SELECT collation_name FROM pg_collation");
        assert_eq!(collation_for_as_function(&plain).len(), plain.len());
    }

    /// `expr::type COLLATE name` parses (the cast and its operand are wrapped); a column-level `COLLATE` and a
    /// `COLLATE` after a clause keyword are left alone.
    #[test]
    fn collate_after_cast_parses() {
        assert!(parse_one("SELECT NULL::text COLLATE \"C\" < 'a' COLLATE \"C\" AS c").is_ok());
        assert!(parse_one("SELECT array_sort('{b,a}'::text[] COLLATE \"C\")").is_ok());
        assert!(parse_one("SELECT lower(x)::varchar(5) COLLATE \"C\", (y)::text COLLATE \"C\" FROM t").is_ok());
        assert!(parse_one("SELECT 1::int::text COLLATE \"C\"").is_ok());
        assert!(parse_expr_text("(x = ('z'::text COLLATE \"C\"))").is_ok());
        let lex = |sql: &str| {
            Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location().expect("test SQL tokenizes")
        };
        assert!(cast_collate_as_nested(&lex("CREATE TABLE t (a int, b text COLLATE \"C\")")).is_none());
        assert!(cast_collate_as_nested(&lex("SELECT a::text FROM t ORDER BY b COLLATE \"C\"")).is_none());
    }

    /// Expression elements of an ON CONFLICT inference list parse as gram.y's `index_elem` allows.
    #[test]
    fn clauses_sqlparser_cannot_read_parse() {
        for sql in [
            "select a from t group by distinct rollup(a), rollup(a)",
            "select a from t group by all a",
            "select a from t order by a fetch first (1 + 1) rows with ties",
            "select a from t offset 1 fetch next (2) rows only",
            "select sum(a) over (order by a range between '1' preceding and '1'::int following) from t",
            "with w as (select 1) insert into m(id) values (1) on conflict (id) where v > 0 do nothing",
        ] {
            assert!(parse(sql).is_ok(), "{sql}");
        }
    }

    #[test]
    fn conflict_expression_elements_parse() {
        assert!(parse("insert into t values (21, 'QUINCE') on conflict (lower(fruit)) do update set fruit = excluded.fruit").is_ok());
        assert!(parse("insert into t values (1, 2) on conflict ((a + 1), b) do nothing").is_ok());
        // Ordering is left to analysis (42P10); an expression needs its parentheses.
        assert!(parse("insert into t values (1) on conflict ((a + 1) desc) do nothing").is_ok());
        let err = parse("insert into t values (1) on conflict (a + 1 desc) do nothing").err().expect("rejected");
        assert_eq!((err.sqlstate.code(), err.message.as_str()), ("42601", "syntax error at or near \"+\""));
    }

    #[test]
    fn gist_siglen_is_recorded_per_key() {
        let stmts = parse("CREATE INDEX i ON d USING GIST (a, tsv tsvector_ops (siglen = 1024))").unwrap();
        assert_eq!(
            stmts[0].index_opclass_opts,
            vec![IndexOpclassOpts { key: 1, options: vec![("siglen".to_string(), "1024".to_string())] }]
        );
        let plain = parse("CREATE INDEX i ON d USING GIST (a tsvector_ops, b)").unwrap();
        assert!(plain[0].index_opclass_opts.is_empty());
    }

    /// GiST `tsvector_ops (siglen = n)`: range errors are 22023, `DEFAULT (..)` is a syntax error.
    #[test]
    fn gist_siglen_validation() {
        let code = |sql: &str| parse(sql).err().map(|e| e.sqlstate.code().to_string());
        assert_eq!(code("CREATE INDEX i ON d USING GIST (tsv tsvector_ops (siglen = 0))").as_deref(), Some("22023"));
        assert_eq!(code("CREATE INDEX i ON d USING GIST (tsv tsvector_ops (siglen = 2025))").as_deref(), Some("22023"));
        assert_eq!(code("CREATE INDEX i ON d USING GIST (tsv tsvector_ops (siglen = 'abc'))").as_deref(), Some("22023"));
        assert_eq!(code("CREATE INDEX i ON d USING GIST (tsv DEFAULT (siglen = 100))").as_deref(), Some("42601"));
        assert!(parse("CREATE INDEX i ON d USING GIST (tsv tsvector_ops (siglen = 2024))").is_ok());
        assert_eq!(code("CREATE INDEX i ON d (a) INCLUDE (lower(b))").as_deref(), Some("0A000"));
        assert!(parse("CREATE INDEX i ON d (a) INCLUDE (b, c)").is_ok());
        // Opclasses without an options support procedure reject any parameter list: GIN classes,
        // and the GiST tsquery_ops class.
        assert_eq!(code("CREATE INDEX i ON d USING GIN (tsv tsvector_ops (siglen = 10))").as_deref(), Some("22023"));
        assert_eq!(code("CREATE INDEX i ON d USING GIST (q tsquery_ops (siglen = 50))").as_deref(), Some("22023"));
    }

    /// SQL/JSON parse-analysis errors: WITH WRAPPER + OMIT QUOTES, bad top-level ON ERROR, double ORDINALITY.

    /// Nested `GROUPING SETS`, `CUBE` and `ROLLUP` elements inside `GROUPING SETS` parse (flattened).
    #[test]
    fn nested_grouping_sets_parse() {
        for sql in [
            "SELECT sum(c) FROM t GROUP BY GROUPING SETS ((), GROUPING SETS ((), GROUPING SETS (())))",
            "SELECT a FROM t GROUP BY GROUPING SETS (a, GROUPING SETS (a, CUBE (b)))",
            "SELECT a FROM t GROUP BY GROUPING SETS (ROLLUP (a, (b, c)), d)",
        ] {
            assert!(parse(sql).is_ok(), "{sql}");
        }
    }

    /// `ON CONFLICT (cols) WHERE pred`, `substring(x SIMILAR p ESCAPE e)` and the SQL/XML call forms parse.
    #[test]
    fn conflict_where_substring_similar_and_xml_parse() {
        assert!(parse("insert into t values (1, true) on conflict (a) where ok do nothing").is_ok());
        assert!(parse("insert into t values (1, true) on conflict (a) where (ok and a > 0) do update set a = 2").is_ok());
        assert!(parse("select substring('foobar' similar '%#\"o_b#\"%' escape '#')").is_ok());
        assert!(parse("select 'a' similar to 'a' escape '#'").is_ok());
        assert!(parse("select xmlelement(name foo, xmlattributes('x' as bar)), xmlpi(name foo, 'bar')").is_ok());
    }

    #[test]
    fn parse_column_unique_nulls_not_distinct() {
        let sql = "CREATE TABLE t (i int UNIQUE NULLS NOT DISTINCT, j int UNIQUE, k int UNIQUE NULLS DISTINCT)";
        assert!(parse_one(sql).is_ok());
    }

    #[test]
    fn between_symmetric_and_trim_list_forms_parse() {
        assert!(parse("select 2 between symmetric 3 and 1, 2 not between symmetric (1 + 2) and 1").is_ok());
        assert!(parse("select x between symmetric 1 and 2 and y > 0 from t").is_ok());
        assert!(parse("select trim(both from 'ab', 'a'), trim(leading from 'ab'), trim(trailing 'ab', 'b')").is_ok());
        assert!(parse("select trim('a' from 'ab'), trim(both 'a' from 'ab'), trim('ab')").is_ok());
        assert!(parse("select substring('Thomas' for 2)").is_ok());
    }

    #[test]
    fn stored_expr_text_applies_expression_rewrites() {
        for expr in [
            "TRIM(BOTH FROM x)",
            "TRIM(LEADING FROM x)",
            "TRIM(TRAILING FROM x)",
            "TRIM(BOTH FROM x, 'a')",
            "TRIM(LEADING x, 'a')",
            "TRIM(TRAILING x, 'a')",
            "TRIM(BOTH ' ' FROM TRIM(LEADING FROM x))",
            "(x AT LOCAL)",
            "now() AT LOCAL", "COLLATION FOR (x)", "COLLATION FOR (a || b)",
            "SUBSTRING(x SIMILAR '%#\"o_b#\"%' ESCAPE '#')",
            "SUBSTRING(TRIM(BOTH FROM x) SIMILAR 'a%' ESCAPE '#')",
            "x BETWEEN SYMMETRIC 3 AND 1", "x NOT BETWEEN SYMMETRIC (1 + 2) AND 1",
            "x BETWEEN SYMMETRIC TRIM(BOTH FROM a) AND TRIM(BOTH FROM b)",
            "2 BETWEEN SYMMETRIC CASE WHEN true AND true THEN 1 ELSE 0 END AND 3",
            "x + ANY (ARRAY[y * ANY (ARRAY[1])])",
            "EXISTS (SELECT 1 FROM CAST(x AS text))",
            "EXISTS (SELECT 1 FROM SUBSTRING(x FROM 1 FOR 2))",
            "EXISTS (SELECT 1 FROM COLLATION FOR (x))",
            "EXISTS (SELECT 1 FROM TRIM(BOTH FROM x))",
            "pg_catalog.substring(x, 1, 2)",
            "pg_catalog.trim(x)",
            "inet '10.0.0.1' = x",
            "oid '42' = y",
            "xid8 '7616' = z",
            "INTERVAL (3) '1 second'",
            "x[1 | 0]",
            "NOT EXISTS (SELECT 1) IS NULL",
            "f(a := 1)",
            "f(VARIADIC ARRAY[1, 2])",
            "(r).*",
            "t.* IS DISTINCT FROM u.*",
            "x = ANY (VALUES (1), (2))",
            "x = ANY ((SELECT 1 UNION SELECT 2))",
            "(x = ('z'::text COLLATE \"C\"))",
            "JSON_OBJECT('a': 1 WITH UNIQUE KEYS)",
            "XMLELEMENT(NAME foo, x)",
            "x *= y",
        ] {
            assert!(parse_expr_text(expr).is_ok(), "parse_expr_text failed for: {expr}");
        }
    }

    #[test]
    fn window_frame_exclusion_parses() {
        assert!(parse("select sum(v) over (order by id rows between 1 preceding and 1 following exclude current row) from f").is_ok());
        assert!(parse("select sum(v) over (order by id groups current row exclude no others) from f").is_ok());
        assert!(parse("select sum(v) over (order by id range unbounded preceding exclude ties) from f").is_ok());
        assert!(parse("select sum(v) over (order by id exclude ties) from f").is_err());
        assert!(parse("select sum(v) over (rows between unbounded(1) preceding and unbounded.x following) from f").is_ok());
        assert!(parse("select sum(v) over (rows unbounded) from f").is_err());
    }

    #[test]
    fn row_locking_strengths_parse_inside_and_outside_queries() {
        assert!(parse("select * from a, b for key share of a, b skip locked").is_ok());
        assert!(parse("create view v as select * from t for no key update").is_ok());
        assert!(parse("create table c as select * from t for key share of t").is_ok());
        // Refused when the query is analysed, after the errors that come first.
        assert!(parse("select * from t for update of public.t").is_ok());
        assert!(parse("select * from t for update of a.b.c.d").is_err());
    }

    #[test]
    fn parse_two_statements() {
        let v = parse("select 1; select 2").expect("parses");
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].text, "select 1");
        assert_eq!(v[1].text, "select 2");
        assert_eq!(v[0].pos, 1);
        assert_eq!(v[1].pos, 11);
        assert_eq!(v[1].index, 1);
    }

    #[test]
    fn parse_empty_strings_yield_nothing() {
        assert!(parse("").expect("parses").is_empty());
        assert!(parse(";;").expect("parses").is_empty());
        assert!(parse("-- c").expect("parses").is_empty());
    }

    #[test]
    fn parse_literal_semicolons() {
        assert_eq!(parse("select ';'; select 2").expect("parses").len(), 2);
        assert_eq!(parse("select $$a;b$$").expect("parses").len(), 1);
    }

    #[test]
    fn parse_syntax_error_fails_whole_string() {
        let err = parse("select 1; select 2 3").expect_err("syntax error");
        assert_eq!(err.sqlstate.code(), "42601");
        assert_eq!(err.message, "syntax error at or near \"3\"");
        assert_eq!(err.position, Some(20));
    }

    #[test]
    fn parse_select_1_2_is_42601_at_10() {
        let err = parse("select 1 2").expect_err("syntax error");
        assert_eq!(err.sqlstate.code(), "42601");
        assert_eq!(err.message, "syntax error at or near \"2\"");
        assert_eq!(err.position, Some(10));
    }

    #[test]
    #[ignore = "missing: BEGIN ATOMIC function bodies (0A000, SQL-01)"]
    fn parse_begin_atomic_is_one_statement() {
        let v = parse("create function f() returns int language sql begin atomic select 1; select 2; end")
            .expect("parses");
        assert_eq!(v.len(), 1);
    }

    #[test]
    fn parse_refresh_is_extra() {
        let v = parse("refresh materialized view v").expect("parses");
        assert!(v[0].as_extra().is_some());
    }

    #[test]
    fn view_trailing_clauses_are_side_channel() {
        let mat = parse("CREATE MATERIALIZED VIEW m AS SELECT 1 WITH NO DATA").expect("parses");
        assert!(matches!(mat[0].as_ast(), Some(Statement::CreateView { .. })));
        assert_eq!(mat[0].view_trailer.as_ref().and_then(|t| t.with_data), Some(false));
        let data = parse("create materialized view m as select 1 with data").expect("parses");
        assert_eq!(data[0].view_trailer.as_ref().and_then(|t| t.with_data), Some(true));
        let local = parse("CREATE VIEW v AS SELECT a FROM t WITH LOCAL CHECK OPTION").expect("parses");
        assert_eq!(local[0].view_trailer.as_ref().and_then(|t| t.check_option.as_deref()), Some("local"));
        let bare = parse("CREATE VIEW v AS SELECT a FROM t WHERE a > 0 WITH CHECK OPTION").expect("parses");
        assert_eq!(bare[0].view_trailer.as_ref().and_then(|t| t.check_option.as_deref()), Some("cascaded"));
        // PostgreSQL grammar: WITH [NO] DATA only after a materialized view's query, WITH CHECK OPTION only
        // after a plain view's query; anything else is a syntax error at the WITH.
        assert!(parse("CREATE VIEW v AS SELECT 1 WITH NO DATA").is_err());
        assert!(parse("CREATE MATERIALIZED VIEW m AS SELECT 1 WITH CHECK OPTION").is_err());
    }

    #[test]
    fn parse_virtual_generated_and_expression_alters() {
        assert!(parse_one("CREATE TABLE t (a int, b int GENERATED ALWAYS AS (a * 2) VIRTUAL)").is_ok());
        assert!(parse_one("ALTER TABLE t ALTER COLUMN b SET EXPRESSION AS (a * 3)").is_ok());
        assert!(parse_one("ALTER TABLE t ALTER b DROP EXPRESSION IF EXISTS").is_ok());
    }

    #[test]
    fn alter_identity_items_parse_as_marker_call() {
        let set = parse("ALTER TABLE t ALTER COLUMN id SET GENERATED ALWAYS").expect("parse");
        assert!(matches!(set[0].as_ast(), Some(Statement::AlterTable(_))));
        let items = parse("ALTER TABLE itest6 ALTER COLUMN a SET GENERATED BY DEFAULT SET INCREMENT BY 2 SET START WITH 100 RESTART");
        assert!(items.is_ok());
        assert!(parse("ALTER TABLE t ALTER COLUMN a RESTART WITH 5").is_ok());
        assert!(parse("ALTER TABLE t ALTER COLUMN a SET NO MINVALUE SET CYCLE").is_ok());
        // A bare `SET` of a non-identity item keeps its own parse path.
        assert!(parse("ALTER TABLE t ALTER COLUMN a SET NOT NULL").is_ok());
    }

    #[test]
    fn not_without_null_in_column_list_is_reported_after_not() {
        // errors.sql: PostgreSQL reports the token after NOT (bison ColConstraintElem).
        for (sql, near) in [
            ("CREATE TABLE foo(id INT4 NOT NUL, id4 INT4)", "NUL"),
            ("CREATE TABLE foo(id INT4 NOT)", ")"),
            ("CREATE TEMP TABLE foo (id INT4 UNIQUE NOT NUL)", "NUL"),
        ] {
            let err = parse_one(sql).err();
            assert_eq!(err.map(|e| e.into_inner().message), Some(format!("syntax error at or near \"{near}\"")), "{sql}");
        }
    }

    #[test]
    fn where_current_of_is_the_whole_clause_of_update_and_delete() {
        for sql in [
            "DELETE FROM t WHERE CURRENT OF c",
            "UPDATE t SET a = 1 WHERE CURRENT OF \"C c\" RETURNING a",
            "WITH q AS (DELETE FROM t WHERE CURRENT OF c RETURNING a) SELECT * FROM q",
            // Unreserved keywords as names do not start another statement.
            "UPDATE t SET insert = 1 WHERE CURRENT OF c",
            "UPDATE t SET a = 1, merge = 2 WHERE CURRENT OF c",
            "UPDATE t SET (merge, insert) = (1, 2) WHERE CURRENT OF c",
            "UPDATE insert merge SET a = merge.insert WHERE CURRENT OF c",
            "DELETE FROM insert WHERE CURRENT OF c",
            "WITH insert AS (SELECT 1), merge AS (SELECT 2) DELETE FROM t WHERE CURRENT OF c",
            "EXPLAIN ANALYZE VERBOSE UPDATE t SET a = 1 WHERE CURRENT OF c",
            "EXPLAIN (COSTS OFF) DELETE FROM t WHERE CURRENT OF c",
            "PREPARE p AS UPDATE t SET a = 1 WHERE CURRENT OF c",
        ] {
            assert!(parse_one(sql).is_ok(), "{sql}");
        }
        for (sql, near) in [
            ("SELECT * FROM t WHERE CURRENT OF c", "OF"),
            ("SELECT delete FROM t WHERE CURRENT OF c", "OF"),
            ("DELETE FROM t WHERE CURRENT OF c AND a = 1", "AND"),
            ("DELETE FROM t WHERE a = 1 AND CURRENT OF c", "OF"),
            ("DELETE FROM t WHERE CURRENT OF 'x'", "'x'"),
            ("INSERT INTO t VALUES (1) ON CONFLICT DO UPDATE SET a = 1 WHERE CURRENT OF c", "OF"),
        ] {
            let err = parse_one(sql).err();
            assert_eq!(err.as_ref().map(|e| e.sqlstate), Some(pgarbor_common::SqlState::SYNTAX_ERROR), "{sql}");
            assert_eq!(err.map(|e| e.into_inner().message), Some(format!("syntax error at or near \"{near}\"")), "{sql}");
        }
    }


    #[test]
    fn nested_array_literal_and_subscripted_set_target_parse() {
        assert!(parse_one("SELECT ARRAY[[1,2],[3,4]]").is_ok());
        assert!(parse_one("UPDATE sa SET jf['a'][0] = '1' WHERE id = 1").is_ok());
    }

    #[test]
    fn subscript_after_array_constructor_is_syntax_error_at_bracket() {
        let err = parse_one("SELECT ARRAY[10,20,30][4]").err();
        assert!(err.is_some_and(|e| e.sqlstate == pgarbor_common::SqlState::SYNTAX_ERROR && e.position == Some(23)));
        assert!(parse_one("SELECT (ARRAY[10,20,30])[2]").is_ok());
    }

    #[test]
    fn insert_overriding_clause_is_extracted() {
        let cte = parse("WITH a AS (INSERT INTO t OVERRIDING SYSTEM VALUE VALUES (1)), \
            b AS MATERIALIZED (INSERT INTO t (x) OVERRIDING USER VALUE VALUES (1)) SELECT 1").unwrap();
        let kinds: Vec<_> = cte[0].cte_overriding.iter().map(|(_, k)| *k).collect();
        assert_eq!(kinds, [Overriding::System, Overriding::User]);
        use crate::ir::stmt::Overriding;
        let sys = parse("INSERT INTO t (a) OVERRIDING SYSTEM VALUE VALUES (1)").unwrap();
        assert_eq!(sys[0].overriding, Some(Overriding::System));
        let user = parse("INSERT INTO t OVERRIDING USER VALUE SELECT 1").unwrap();
        assert_eq!(user[0].overriding, Some(Overriding::User));
        assert!(parse("INSERT INTO t OVERRIDING SYSTEM VALUE DEFAULT VALUES").is_err());
        assert_eq!(parse("INSERT INTO t VALUES (1)").unwrap()[0].overriding, None);
    }

    #[test]
    fn parse_one_requires_exactly_one() {
        assert!(parse_one("select 1; select 2").is_err());
        assert!(parse_one("select 1").is_ok());
    }

    #[test]
    fn explain_refuses_a_body_that_is_not_explainable_at_its_first_word() {
        // PG ExplainableStmt has no PREPARE or COMMIT: the error is at the word after EXPLAIN [options].
        for (sql, word, pos) in [
            ("explain prepare transaction 'x'", "prepare", 9),
            ("explain commit prepared 'x'", "commit", 9),
            ("explain analyze verbose commit", "commit", 25),
        ] {
            let err = parse_one(sql).expect_err(sql);
            assert_eq!(err.message, format!("syntax error at or near \"{word}\""), "{sql}");
            assert_eq!(err.position, Some(pos), "{sql}");
        }
    }

    #[test]
    fn expr_text_round_trips() {
        for s in [
            "nextval('s'::regclass)",
            "'x'::character varying",
            "(a > 0)",
            "ARRAY[1, 2]",
            "(a)::text",
        ] {
            assert!(parse_expr_text(s).is_ok(), "failed: {s}");
        }
        assert!(parse_expr_text("a > 0 extra junk )").is_err());
    }

    #[test]
    fn parenthesized_set_operand_and_quantified_arithmetic_subquery_parse() {
        for sql in [
            "SELECT ((SELECT 2) UNION SELECT 2)",
            "SELECT 1 IN ((SELECT 1) EXCEPT SELECT 2)",
            "SELECT 1 + ANY (SELECT 1)",
        ] {
            assert_eq!(parse(sql).expect(sql).len(), 1);
        }
    }

    #[test]
    fn quantified_values_operand_parses() {
        let stmts = parse("SELECT (1, 2) < ANY (VALUES (1, 3), (0, 9)) AS ra, (1, 2) = ALL (VALUES (1, NULL::int)) AS rd")
            .expect("parse");
        assert_eq!(stmts.len(), 1);
    }

    #[test]
    fn scalar_values_rewrite_is_linear_in_wide_statements() {
        let rows = 40_000;
        let sql = format!("VALUES {}", vec!["(1 + (VALUES (1 + (VALUES (2)))))"; rows].join(", "));
        let toks = Tokenizer::new(&PostgreSqlDialect {}, &sql).tokenize_with_location().expect("tokens");
        let started = std::time::Instant::now();
        let out = values_subqueries(toks);
        assert!(started.elapsed() < std::time::Duration::from_secs(10), "{:?}", started.elapsed());
        let added = out.iter().filter(|t| bare_word(&t.token).as_deref() == Some("FROM")).count();
        assert_eq!(added, rows * 2);
    }

    #[test]
    fn values_in_expression_parens_parse_as_subqueries() {
        let stmts = parse("SELECT (VALUES (7)) AS v, 1 + (VALUES (10)) AS w, 2 IN (VALUES (1), (2))").expect("parse");
        assert_eq!(stmts.len(), 1);
    }

    #[test]
    fn parenthesized_column_named_values_is_not_a_subquery() {
        // VALUES is a col_name_keyword: it starts a list only when a row's `(` follows it.
        for sql in [
            "SELECT (values) FROM t",
            "SELECT (values)[1], 1 + (values /* c */) FROM t",
            "SELECT 1 = ANY (values), 1 = ALL (values), 1 = SOME (values) FROM t",
            "SELECT 1 FROM t WHERE (values) IS NULL",
        ] {
            assert_eq!(parse(sql).expect(sql).len(), 1, "{sql}");
        }
    }

    #[test]
    fn ctas_column_names_attach_as_untyped_columns() {
        let stmt = parse_one("CREATE TABLE ctas_ok (ii, jj) AS SELECT 1, 2").expect("parse");
        assert!(matches!(stmt.as_ast(), Some(Statement::CreateTable(ct)) if ct.columns.len() == 2));
    }

    #[test]
    fn explained_ctas_column_names_attach_to_the_explained_table() {
        let stmt = parse_one("EXPLAIN (ANALYZE, COSTS OFF) CREATE TABLE ctas_ok (ii, jj) AS SELECT 1, 2").expect("parse");
        assert!(matches!(
            stmt.as_ast(),
            Some(Statement::Explain { statement, .. }) if matches!(&**statement, Statement::CreateTable(ct) if ct.columns.len() == 2)
        ));
    }

    #[test]
    fn generated_clause_kinds_parse() {
        let sql = "CREATE TABLE t (a int, v int GENERATED ALWAYS AS (a * 10) VIRTUAL, s int GENERATED ALWAYS AS (a) STORED, w int GENERATED ALWAYS AS (a) NOT NULL)";
        let stmts = parse(sql).expect("parse");
        let Some(Statement::CreateTable(ct)) = stmts[0].as_ast() else { panic!("expected CREATE TABLE") };
        let modes: Vec<_> = ct
            .columns
            .iter()
            .filter_map(|c| {
                c.options.iter().find_map(|o| match &o.option {
                    ColumnOption::Generated { generation_expr_mode, .. } => Some(*generation_expr_mode),
                    _ => None,
                })
            })
            .collect();
        assert_eq!(
            modes,
            vec![
                Some(GeneratedExpressionMode::Virtual),
                Some(GeneratedExpressionMode::Stored),
                Some(GeneratedExpressionMode::Virtual),
            ]
        );
        let alter = parse("ALTER TABLE t ADD COLUMN b int GENERATED ALWAYS AS (a * 10) VIRTUAL NOT NULL").expect("parse");
        assert!(matches!(alter[0].as_ast(), Some(Statement::AlterTable(_))));
    }

    #[test]
    fn table_statement_parses_as_query() {
        let stmts = parse("TABLE gtestc ORDER BY f1").expect("parse");
        assert!(matches!(stmts[0].as_ast(), Some(Statement::Query(_))));
    }

    #[test]
    fn operator_names_with_repeated_symbols_parse() {
        // PostgreSQL reads `===` and `====` as one operator name, so these parse (no 42601).
        assert!(parse_one("ALTER OPERATOR === (boolean, real) SET (MERGES = false)").is_ok());
        assert!(parse_one("CREATE OPERATOR === (LEFTARG = boolean, RIGHTARG = real, PROCEDURE = f, COMMUTATOR = ====)").is_ok());
        let e = parse_one("ALTER OPERATOR === (boolean, real) SET (MERGES = )").err().expect("syntax error");
        assert_eq!(e.sqlstate.code(), "42601");
        // An unknown CREATE OPERATOR attribute is only a WARNING in PostgreSQL, so it parses.
        assert!(parse_one("CREATE OPERATOR #@%# (rightarg = int8, procedure = dbl, invalid_att = int8)").is_ok());
        // `SET SCHEMA 'x'` and `SET XML OPTION` are special SET spellings.
        assert!(parse("SET SCHEMA 'x'").is_ok());
        assert!(parse("SET XML OPTION DOCUMENT").is_ok());
        // `NONE` resets RESTRICT and JOIN; a quoted attribute name is case-sensitive and rejected (42601)
        // by the catalog layer, not the grammar.
        assert!(parse_one("ALTER OPERATOR === (boolean, boolean) SET (RESTRICT = NONE, JOIN = NONE)").is_ok());
        assert!(parse_one("ALTER OPERATOR === (boolean, boolean) SET (\"Restrict\" = contsel)").is_ok());
        // Outside operator DDL the tokens are untouched: `= -1` stays an expression.
        assert!(parse("SELECT 1 WHERE 2 = -1").is_ok());
    }

    #[test]
    fn typed_literals_of_custom_types_and_composite_compare_ops_parse() {
        // `inet '...'` and `name '...'` are typed literals (gram.y ConstTypename Sconst), not column aliases.
        assert!(parse("SELECT inet '10.0.0.1' = cidr '10.0.0.1/32' AS a, name 'x' = name 'x ' AS b").is_ok());
        // `*=` and `*<>` are single record comparison operators.
        assert!(parse("SELECT ROW(1, 2)::bin_pair *= ROW(1, 2)::bin_pair AS s, ROW(1, 2)::bin_pair *<> ROW(1, 3)::bin_pair AS d").is_ok());
        // A plain alias after an expression is still a syntax error, and `*` stays multiplication.
        assert!(parse("SELECT 1 foo 'bar'").is_err());
        assert!(parse("SELECT 2 * -1, count(*) FROM t").is_ok());
    }

    #[test]
    fn operator_runs_in_expressions_parse() {
        // A split run after an operand is one binary operator; inside OPERATOR( ... ) it is one name part.
        let q = parse_one("SELECT true === NULL::boolean, ('((0,0),(2,2))'::box) !== ('((0,0),(1,1))'::box)").expect("parse");
        assert!(matches!(q.as_ast(), Some(Statement::Query(_))));
        assert!(parse("SELECT 2::int8 OPERATOR(cmd_ao_dst2.===) 2::int8").is_ok());
        assert!(parse("SELECT 1 WHERE 2=-1").is_ok());
    }

    fn is_create(s: &RawStatement) -> bool {
        matches!(s.parsed, Parsed::Extra(crate::extra_stmt::ExtraStatement::CreateRoutine(_)))
    }

    fn is_alter(s: &RawStatement) -> bool {
        matches!(s.parsed, Parsed::Extra(crate::extra_stmt::ExtraStatement::AlterRoutine(_)))
    }

    #[test]
        fn alter_procedure_parses_as_alter_function_and_unnamed_params_parse() {
        let alter = parse("ALTER PROCEDURE p(integer, x double precision) RENAME TO q").expect("parse");
        assert!(is_alter(&alter[0]));
        assert!(is_alter_procedure_text("  alter /* c */ procedure p(integer)"));
        assert!(!is_alter_procedure_text("ALTER FUNCTION p(integer) RENAME TO q"));
    }

    #[test]
    fn alter_column_set_statistics_parses_as_marker_call() {
        let stmt = parse("ALTER TABLE an_st ALTER COLUMN b SET STATISTICS -1").expect("parse");
        assert!(matches!(stmt[0].as_ast(), Some(Statement::AlterTable(_))));
        let zero = parse("ALTER TABLE an_st ALTER b SET STATISTICS 0").expect("parse");
        assert!(matches!(zero[0].as_ast(), Some(Statement::AlterTable(_))));
        assert!(parse("ALTER TABLE an_st ALTER b SET STATISTICS").is_err());
    }

    #[test]
    fn alter_column_set_storage_parses_as_marker_call() {
        let stmt = parse("ALTER TABLE an_st ALTER COLUMN b SET STORAGE external").expect("parse");
        assert!(matches!(stmt[0].as_ast(), Some(Statement::AlterTable(_))));
        // Only the four storage modes are rewritten; another word is still a syntax error.
        assert!(parse("ALTER TABLE an_st ALTER b SET STORAGE bogus").is_err());
    }

    #[test]
    fn parameter_grants_parse() {
        assert!(parse_one("CREATE PROCEDURE wm(INOUT v text) LANGUAGE plpgsql SET work_mem = '1MB' AS $$ BEGIN END $$").is_ok());
        assert!(parse_one("GRANT SET ON PARAMETER work_mem TO dpd_g").is_ok());
        // A table named parameter is not a parameter privilege.
        assert!(parse_one("GRANT SELECT ON parameter TO dpd_g").is_ok());
    }

    #[test]
    fn alter_routine_parses_as_alter_function_for_any_routine_kind() {
        let alter = parse("ALTER ROUTINE foo(integer) STABLE PARALLEL SAFE SECURITY DEFINER").expect("parse");
        assert!(is_alter(&alter[0]));
        assert!(is_alter_routine_text("  alter /* c */ routine foo"));
        assert!(!is_alter_routine_text("ALTER PROCEDURE foo RENAME TO bar"));
        assert!(!is_alter_procedure_text("ALTER ROUTINE foo RENAME TO bar"));
    }

    #[test]
    fn unnamed_int_procedure_param_parses() {
        let create = parse("CREATE PROCEDURE pdup(int) LANGUAGE sql AS 'SELECT 1'").expect("parse");
        assert!(is_create(&create[0]));
        assert!(is_create_procedure_text("  create /* c */ or replace procedure pdup(int)"));
        assert!(!is_create_procedure_text("CREATE FUNCTION pdup(int) LANGUAGE sql AS 'SELECT 1'"));
        let drop = parse("DROP PROCEDURE pdup(int), pdup(int)").expect("parse");
        assert!(matches!(drop[0].as_ast(), Some(Statement::DropProcedure { .. })));
    }

    #[test]
    fn external_security_force_quote_star_and_order_by_star_parse() {
        let f = parse("CREATE FUNCTION sdf(int) RETURNS int LANGUAGE sql EXTERNAL SECURITY DEFINER AS 'select 1'").expect("parse");
        assert!(is_create(&f[0]));
        let c = parse("COPY (SELECT 1) TO STDOUT (FORMAT csv, FORCE_QUOTE *)").expect("parse");
        assert!(matches!(&c[0].parsed, Parsed::Extra(ExtraStatement::Copy(c)) if c.options[1].arg == Some(crate::extra_stmt::CopyArg::Star)));
        let o = parse("SELECT * FROM t c ORDER BY c.*, c.a").expect("parse");
        assert!(matches!(o[0].as_ast(), Some(Statement::Query(_))));
    }

    #[test]
    fn function_param_mode_after_name_parses() {
        let create = parse("CREATE FUNCTION dup (f1 anyelement, f2 out anyelement, f3 out anyarray) AS 'select $1, array[$1,$1]' LANGUAGE sql").expect("parse");
        assert!(is_create(&create[0]));
    }

    #[test]
    fn drop_function_mode_after_name_parses() {
        parse("DROP FUNCTION dfunc(a variadic int[])").expect("parse");
    }

    #[test]
    fn drop_routine_parses_as_drop_function() {
        let drop = parse("DROP ROUTINE am(IN text, IN text) CASCADE").expect("parse");
        assert!(matches!(drop[0].as_ast(), Some(Statement::DropFunction(_))));
        assert!(is_drop_routine_text("  drop /* c */ routine am"));
        assert!(!is_drop_routine_text("DROP FUNCTION am"));
        assert!(!is_drop_routine_text("ALTER ROUTINE am RENAME TO bm"));
    }

    #[test]
    fn create_procedure_string_body_and_quoted_language_parse() {
        let create = parse("CREATE PROCEDURE lq() LANGUAGE 'SQL' AS 'SELECT 1'").expect("parse");
        assert!(is_create(&create[0]));
        let dollar = parse("CREATE PROCEDURE lp() LANGUAGE plpgsql AS $$ BEGIN NULL; END $$").expect("parse");
        assert!(is_create(&dollar[0]));
        assert!(parse_one("CREATE PROCEDURE ab() LANGUAGE sql BEGIN ATOMIC SELECT 1; END").is_ok_and(|s| is_create(&s)));
    }

    #[test]
    fn bare_view_option_name_parses_as_true_option() {
        let view = parse("CREATE VIEW sbx WITH (security_barrier, check_option = local) AS SELECT 1").expect("parse");
        assert!(matches!(view[0].as_ast(), Some(Statement::CreateView { .. })));
        let text = Tokenizer::new(&PostgreSqlDialect {}, "CREATE VIEW v WITH (security_barrier) AS SELECT 1")
            .tokenize_with_location()
            .expect("tokenize");
        let out = bare_view_options(&text);
        let eq = out.iter().filter(|t| matches!(t.token, Token::Eq)).count();
        assert_eq!(eq, 1);
        let untouched = Tokenizer::new(&PostgreSqlDialect {}, "CREATE TABLE t (a int) WITH (fillfactor)")
            .tokenize_with_location()
            .expect("tokenize");
        assert_eq!(bare_view_options(&untouched).len(), untouched.len());
    }

    #[test]
    fn unnamed_procedure_params_get_marker_only_when_type_only() {
        let toks = Tokenizer::new(&PostgreSqlDialect {}, "CREATE PROCEDURE p(integer, IN x int, double precision, t DEFAULT 1)")
            .tokenize_with_location()
            .expect("tokenize");
        let out = unnamed_procedure_params(&toks);
        let marked: Vec<String> = out
            .iter()
            .enumerate()
            .filter(|(_, t)| matches!(&t.token, Token::Word(w) if w.value == UNNAMED_PARAM_MARKER))
            .map(|(i, _)| match &out[i + 1].token {
                Token::Word(w) => w.value.clone(),
                _ => String::new(),
            })
            .collect();
        assert_eq!(marked, vec!["integer".to_string(), "double".to_string(), "t".to_string()]);
    }

    #[test]
    fn create_rule_action_list_semicolons_do_not_split() {
        // `DO ALSO ( stmt; stmt )`: the semicolon inside the parentheses belongs to the rule.
        let sql = "CREATE RULE r AS ON UPDATE TO t DO ALSO (UPDATE u SET a = 1; UPDATE v SET b = 2); SELECT 1";
        let toks = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location().expect("tokenize");
        let ranges = split_statements(&toks);
        assert_eq!(ranges.len(), 2);
        let (first, last) = ranges[0];
        assert!(matches!(&toks[first].token, Token::Word(w) if w.value == "CREATE"));
        assert!(matches!(&toks[last - 1].token, Token::RParen));
    }



    #[test]
    fn json_unique_keys_clause_parses() {
        assert!(parse("SELECT JSON_OBJECTAGG(k : v ABSENT ON NULL WITH UNIQUE KEYS) FROM t").is_ok());
        assert!(parse("SELECT JSON_OBJECT('a' VALUE 1 WITHOUT UNIQUE KEYS)").is_ok());
        assert!(parse("CREATE UNIQUE INDEX i ON t (a)").is_ok());
    }



    #[test]
    fn sql_json_table_alias_is_not_mistaken_for_a_cte() {
        let sql = r#"SELECT * FROM JSON_VALUE('{"n":7}', '$.n' RETURNING int) AS materialized(n)"#;
        assert!(parse(sql).is_ok(), "{sql}");
    }

    #[test]
    fn a_cte_may_be_named_like_a_json_function() {
        for name in ["json_value", "json_query", "json_table", "json", "json_object"] {
            for sql in [
                format!("WITH {name}(a) AS (SELECT 1) SELECT a FROM {name}"),
                format!("WITH RECURSIVE {name}(a) AS MATERIALIZED (SELECT 1) SELECT a FROM {name}"),
                format!("WITH first AS (SELECT 1), {name}(a) AS NOT MATERIALIZED (SELECT 1) SELECT a FROM {name}"),
            ] {
                assert!(parse(&sql).is_ok(), "{sql}");
            }
        }
    }

    #[test]
    fn returning_with_old_new_alias_parses() {
        assert!(parse("DELETE FROM t RETURNING WITH (OLD AS o, NEW AS n) o.a, n.a").is_ok());
        let r = parse("DELETE FROM t RETURNING WITH (OLD o) o.a");
        assert!(matches!(r, Err(ref e) if e.message == "syntax error at or near \"o\""));
    }


    #[test]
    fn cte_search_and_cycle_clauses_parse() {
        for tail in [
            "SEARCH BREADTH FIRST BY id SET o",
            "CYCLE id SET c USING p",
            "SEARCH DEPTH FIRST BY id, x SET o CYCLE id SET c TO 'Y' DEFAULT 'N' USING p",
        ] {
            let sql = format!("WITH RECURSIVE s(id, x) AS (SELECT 1, 2 UNION ALL SELECT id, x FROM s) {tail} SELECT * FROM s");
            assert!(parse(&sql).is_ok(), "{sql}");
        }
    }

    #[test]
    fn create_table_of_type_parses() {
        for sql in ["CREATE TABLE tt OF pt", "CREATE TEMP TABLE IF NOT EXISTS s.tt OF pt (a WITH OPTIONS NOT NULL)"] {
            assert!(parse(sql).is_ok(), "{sql}");
        }
    }

    #[test]
    fn select_into_takes_an_empty_target_list() {
        for sql in ["SELECT INTO t FROM s", "WITH q AS (SELECT 1) SELECT INTO TEMP TABLE t FROM q", "SELECT INTO t"] {
            let stmt = parse(sql).expect("parse");
            let Some(Statement::Query(q)) = stmt[0].as_ast() else { panic!("{sql}") };
            assert!(matches!(&*q.body, sqlparser::ast::SetExpr::Select(s) if s.projection.is_empty() && s.into.is_some()), "{sql}");
        }
    }

    #[test]
    fn the_operator_right_of_or_overlaps_ends_where_its_characters_do() {
        assert!(parse("SELECT box '(1,1),(0,0)' &>box '(1,1),(0,0)', a &>b, a &>/*x*/ b FROM t").is_ok());
        assert!(parse("CREATE OPERATOR CLASS c FOR TYPE box USING gist AS OPERATOR 4 &>, OPERATOR 5 >>").is_ok());
    }

    #[test]
    fn storage_parameters_may_have_a_namespace_and_no_value() {
        let options = |sql: &str| match parse(sql).expect("parse")[0].as_ast() {
            Some(Statement::CreateTable(ct)) => ct.table_options.to_string(),
            Some(Statement::AlterTable(a)) => a.operations.iter().map(|o| o.to_string()).collect(),
            Some(Statement::CreateIndex(i)) => i.with.iter().map(|o| o.to_string()).collect::<Vec<_>>().join(", "),
            _ => panic!("{sql}"),
        };
        assert_eq!(
            options("CREATE TABLE t (a int) WITH (fillfactor, toast.autovacuum_enabled, nn.x = 2)"),
            "WITH (fillfactor = true, \"toast.autovacuum_enabled\" = true, \"nn.x\" = 2)"
        );
        assert_eq!(options("ALTER TABLE t SET (autovacuum_enabled, fillfactor = 32)"), "SET (autovacuum_enabled = true, fillfactor = 32)");
        assert_eq!(options("CREATE INDEX i ON t (a) WITH (nn.fillfactor = 2, fastupdate)"), "\"nn.fillfactor\" = 2, fastupdate = true");
        assert!(parse("CREATE TABLE p1 PARTITION OF p FOR VALUES WITH (MODULUS 4, REMAINDER 0)").is_ok());
    }

    #[test]
    fn typed_element_list_takes_no_as_and_fails_at_that_as() {
        // gram.y: `(a int)` is the table-element form, which cannot be followed by AS (oracle: at or near "as").
        let err = parse("CREATE TABLE w (a int) AS SELECT 1").err().expect("typed list takes no AS");
        assert_eq!(err.message, "syntax error at or near \"AS\"");
        assert_eq!(err.position, Some(24));
        let err = parse("CREATE TABLE w(a int) WITH (fillfactor=10) AS SELECT 1").err().expect("WITH does not change it");
        assert_eq!(err.message, "syntax error at or near \"AS\"");
        // A bare name list is still a CTAS column list.
        assert!(parse("CREATE TABLE w (a) AS SELECT 1").is_ok());
    }

    #[test]
    fn ctas_with_column_name_list_parses_as_untyped_columns() {
        let stmt = parse("CREATE TEMP TABLE temptest (col) ON COMMIT DELETE ROWS AS SELECT 1").expect("parse");
        assert!(matches!(stmt[0].as_ast(), Some(Statement::CreateTable(ct)) if ct.columns.len() == 1 && ct.query.is_some()));
        assert!(parse("CREATE TABLE renamed (a, b) AS SELECT 1 AS x, 'two' AS y").is_ok());
        for sql in ["CREATE TEMP TABLE g AS SELECT lower(a) AS b FROM t", "CREATE TABLE s.g AS SELECT f(a, b) AS c"] {
            let stmt = parse(sql).expect("parse");
            assert!(matches!(stmt[0].as_ast(), Some(Statement::CreateTable(ct)) if ct.columns.is_empty()), "{sql}");
        }
    }

    #[test]
    fn create_domain_null_constraints_and_late_default() {
        for sql in [
            "CREATE DOMAIN d AS int NOT NULL DEFAULT NULL",
            "CREATE DOMAIN d AS int DEFAULT 1 NOT NULL CHECK (VALUE > 0)",
            "CREATE DOMAIN d AS int CONSTRAINT c NOT NULL NULL",
            "CREATE DOMAIN d varchar(5)",
            "CREATE DOMAIN s.d int NOT NULL",
            "CREATE DOMAIN positiveint int4 CHECK (VALUE > 0)",
        ] {
            let list = parse(sql).expect("parse");
            assert!(matches!(list[0].as_ast(), Some(Statement::CreateDomain(_))), "{sql}");
        }
    }

    /// A qualifier word after a period is a field of a function name in the DEFAULT, not a constraint.
    /// The comma of `ARRAY[1, 2]` is not a table element: the NOT NULL NO INHERIT attribute moves behind column `a`.
    #[test]
    fn not_null_no_inherit_after_an_array_literal_names_the_column() {
        let sql = "CREATE TABLE t (a integer[] DEFAULT ARRAY[1, 2] NOT NULL NO INHERIT, b int)";
        let tokens = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location().expect("tokenizes");
        let words: Vec<String> = column_not_null_no_inherit(tokens).iter().filter_map(|t| bare_word(&t.token)).collect();
        assert!(words.windows(5).any(|w| w.join(" ") == "NOT NULL A NO INHERIT"), "{words:?}");
    }

    /// PostgreSQL 18.6 accepts a NOT NULL NO INHERIT column constraint on a column added by ALTER TABLE.
    #[test]
    fn alter_add_column_not_null_no_inherit_parses() {
        for sql in [
            "ALTER TABLE tb ADD COLUMN a integer NOT NULL NO INHERIT",
            "ALTER TABLE tb ADD COLUMN c integer[] DEFAULT ARRAY[1, 2] NOT NULL NO INHERIT",
        ] {
            assert!(parse(sql).is_ok(), "{sql}");
        }
    }

    #[test]
    fn domain_default_with_a_qualified_function_keeps_the_call() {
        for sql in [
            "CREATE DOMAIN d AS integer DEFAULT public.generated()",
            "CREATE DOMAIN d AS integer DEFAULT public.generated() NOT NULL",
            "CREATE DOMAIN d AS integer NOT NULL DEFAULT public.generated()",
        ] {
            let list = parse(sql).expect("parse");
            assert!(matches!(list[0].as_ast(), Some(Statement::CreateDomain(_))), "{sql}");
        }
    }

    #[test]
    fn drop_domain_name_list_parses_as_drop_type_rewrite() {
        let list = parse("DROP DOMAIN IF EXISTS d_two, no_such_domain").expect("parse");
        assert!(matches!(list[0].as_ast(), Some(Statement::Drop { .. })));
        let single = parse("DROP DOMAIN d_one").expect("parse");
        assert!(matches!(single[0].as_ast(), Some(Statement::DropDomain(_))));
        assert!(is_drop_domain_text("  drop /* c */ domain d"));
    }

    #[test]
    fn table_command_rejects_where_but_allows_order_by() {
        assert!(parse("TABLE t ORDER BY id LIMIT 2").is_ok());
        assert!(parse("TABLE s.t").is_ok());
        let err = parse("TABLE t WHERE id = 1").err().map(|e| e.into_inner().message);
        assert_eq!(err.as_deref(), Some("syntax error at or near \"WHERE\""));
    }

    #[test]
    fn invalid_grant_privilege_forms_report_pg_errors() {
        let lang = parse_one("GRANT EXECUTE ON LANGUAGE sql TO r").err().map(|e| (e.sqlstate.code().to_string(), e.into_inner().message));
        assert_eq!(lang, Some(("0LP01".to_string(), "invalid privilege type EXECUTE for language".to_string())));
        let col = parse_one("GRANT DELETE (a) ON t TO r").err().map(|e| (e.sqlstate.code().to_string(), e.into_inner().message));
        assert_eq!(col, Some(("0LP01".to_string(), "invalid privilege type DELETE for column".to_string())));
        assert!(parse_one("GRANT TEMP ON SCHEMA s TO r").is_ok());
    }

    #[test]
    fn tables_named_like_routine_keywords_keep_every_target() {
        // PG gram.y: `routine`, `function` and `procedure` are unreserved; before `.` or `,` they name a table.
        assert!(parse_one("GRANT SELECT ON routine.t, public.u TO r").is_ok());
        assert!(grant_further_routines("GRANT SELECT ON routine.t, public.u TO r").is_empty());
        assert!(grant_further_routines("REVOKE SELECT ON function, public.u FROM r").is_empty());
        assert!(grant_further_routines("GRANT SELECT ON procedure TO r").is_empty());
        assert_eq!(grant_further_routines("GRANT EXECUTE ON ROUTINE routine.f(), public.g TO r").len(), 1);
    }

    #[test]
    fn later_routine_names_are_syntax_checked_before_they_are_removed() {
        // PG gram.y `function_with_argtypes`: each later routine is `func_name [ ( args ) ]`; the error names the
        // first token that is not part of it, at its position.
        let err = |sql: &str| parse_one(sql).err().map(|e| { let e = e.into_inner(); (e.sqlstate.code().to_string(), e.message, e.position) });
        let syntax = |at: &str, pos: u32| Some(("42601".to_string(), format!("syntax error at or near \"{at}\""), Some(pos)));
        assert_eq!(err("GRANT EXECUTE ON FUNCTION f(), 42 TO PUBLIC"), syntax("42", 32));
        assert_eq!(err("GRANT EXECUTE ON FUNCTION f(), g x TO r"), syntax("x", 34));
        assert_eq!(err("GRANT EXECUTE ON ROUTINE f(), g. TO r"), syntax("TO", 34));
        assert_eq!(err("GRANT EXECUTE ON FUNCTION f(), TO r"), syntax("TO", 32));
        assert!(parse_one("GRANT EXECUTE ON FUNCTION f(), \"public\".g(int), h TO r").is_ok());
    }

    #[test]
    fn empty_routine_signature_entry_is_a_syntax_error() {
        // PG gram.y: `func_args` takes no empty entries; only `f()` names a routine with no arguments.
        let err = |sql: &str| parse_one(sql).err().map(|e| (e.sqlstate.code().to_string(), e.into_inner().message));
        let syntax = |at: &str| Some(("42601".to_string(), format!("syntax error at or near \"{at}\"")));
        assert_eq!(err("GRANT EXECUTE ON FUNCTION f(, int) TO r"), syntax(","));
        assert_eq!(err("GRANT EXECUTE ON FUNCTION f(int,) TO r"), syntax(")"));
        assert!(parse_one("GRANT EXECUTE ON FUNCTION f() TO r").is_ok());
        assert!(parse_one("GRANT EXECUTE ON FUNCTION f(OUT x int, int) TO r").is_ok());
    }

    #[test]
    fn malformed_routine_signature_entry_is_not_the_empty_signature() {
        // PostgreSQL 18.6: `f(IN)` and `f(OUT)` are syntax errors at ")"; `f(1 int)` at "1". `f(OUT int)` is `f()`.
        let err = |sql: &str| parse_one(sql).err().map(|e| (e.sqlstate.code().to_string(), e.into_inner().message));
        let syntax = |at: &str| Some(("42601".to_string(), format!("syntax error at or near \"{at}\"")));
        assert_eq!(err("GRANT EXECUTE ON FUNCTION f(IN) TO r"), syntax(")"));
        assert_eq!(err("GRANT EXECUTE ON FUNCTION f(OUT) TO r"), syntax(")"));
        assert_eq!(err("GRANT EXECUTE ON FUNCTION f(1 int) TO r"), syntax("1"));
        assert_eq!(err("REVOKE EXECUTE ON FUNCTION f(IN) FROM r"), syntax(")"));
        assert_eq!(err("GRANT EXECUTE ON FUNCTION f(IN, int) TO r"), syntax(","));
        assert_eq!(err("GRANT EXECUTE ON FUNCTION f(int, OUT) TO r"), syntax(")"));
        assert_eq!(err("GRANT EXECUTE ON FUNCTION f(int, 2 text) TO r"), syntax("2"));
        assert!(parse_one("GRANT EXECUTE ON FUNCTION f(OUT int) TO r").is_ok());
        assert!(parse_one("GRANT EXECUTE ON FUNCTION f(IN int) TO r").is_ok());
    }

    #[test]
    fn index_include_rejects_expressions_but_not_names() {
        assert!(parse("CREATE INDEX i ON t (include(lower(a)))").is_ok());
        assert!(parse("CREATE INDEX i ON t (a) WHERE include(lower(a))").is_ok());
        let err = parse_one("CREATE INDEX i ON t (x) INCLUDE (lower(y))").err().map(|e| (e.sqlstate.code().to_string(), e.into_inner().message));
        assert_eq!(err, Some(("0A000".to_string(), "expressions are not supported in included columns".to_string())));
        assert!(parse_one("CREATE INDEX i ON t (x) INCLUDE (y, z)").is_ok());
        assert!(parse_one("CREATE INDEX i ON t (x) INCLUDE (lower)").is_ok());
        assert!(parse_one("CREATE UNIQUE INDEX i ON t (x) INCLUDE (lower(y))").is_err());
        // `index` is an unreserved word, so it can name a table; this is not an index statement.
        assert!(parse_one("CREATE TABLE index AS SELECT (1) AS a, include(abs(2)) AS b").is_ok());
    }

    #[test]
    fn maintain_privilege_is_marked_only_in_privilege_lists() {
        let toks = |sql: &str| {
            let dialect = PostgreSqlDialect {};
            Tokenizer::new(&dialect, sql).tokenize_with_location().unwrap_or_default()
        };
        let marked = |sql: &str| maintain_privilege_marker(&toks(sql)).len() != toks(sql).len();
        assert!(marked("REVOKE MAINTAIN ON t FROM r"));
        assert!(marked("GRANT SELECT, MAINTAIN ON t TO r"));
        assert!(!marked("GRANT maintain TO r"));
        assert!(!marked("GRANT SELECT (maintain) ON t TO r"));
    }

    #[test]
    fn type_and_domain_grants_parse_and_notify_accepts_dollar_payload() {
        for sql in ["GRANT USAGE ON TYPE public.e TO r", "REVOKE USAGE ON DOMAIN public.d FROM PUBLIC"] {
            assert!(parse_one(sql).is_ok(), "{sql}");
        }
        // A table named type is still a table.
        let table = parse_one("GRANT SELECT ON type TO r").err();
        assert!(!table.is_some_and(|e| e.sqlstate == pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED));
        assert!(parse_one("NOTIFY ch, $$dollar 'quoted' payload$$").is_ok());
        assert!(parse_one("NOTIFY ch, U&'\\0061'").is_ok());
    }

    #[test]
    fn grant_routine_keyword_is_read_from_text() {
        assert_eq!(grant_routine_text("GRANT EXECUTE ON ROUTINE f TO r"), Some("routine"));
        assert_eq!(grant_routine_text("REVOKE EXECUTE ON ALL ROUTINES IN SCHEMA s FROM PUBLIC"), Some("all routines"));
        assert_eq!(grant_routine_text("GRANT EXECUTE ON ALL PROCEDURES IN SCHEMA s TO r"), Some("all procedures"));
        assert_eq!(grant_routine_text("GRANT SELECT ON routine TO r"), None);
        assert_eq!(grant_routine_text("GRANT EXECUTE ON FUNCTION f TO r"), None);
    }

    #[test]
    fn create_schema_if_not_exists_takes_no_elements() {
        let e = parse("CREATE SCHEMA IF NOT EXISTS s20 CREATE SEQUENCE seq20").err().expect("unsupported");
        assert_eq!(e.sqlstate.code(), "0A000");
        assert_eq!(e.message, "CREATE SCHEMA IF NOT EXISTS cannot include schema elements");
        assert_eq!(e.position, Some(33));
    }

    #[test]
    fn a_query_at_the_bottom_of_a_deep_join_keeps_its_parentheses() {
        let sql = format!(
            "SELECT 1 FROM {}(SELECT a.id FROM a JOIN b USING (id)) JOIN c ON true){}",
            "(".repeat(17),
            " JOIN d ON true)".repeat(16)
        );
        let toks = Tokenizer::new(&PostgreSqlDialect {}, &sql).tokenize_with_location().expect("tokenizes");
        let kept: String = unwrap_left_joins(toks).iter().map(|t| t.token.to_string()).collect();
        assert!(kept.contains("(SELECT a.id FROM a JOIN b USING (id)) JOIN c"), "{kept}");
        parse(&sql).expect("parses");
    }

    #[test]
    fn pg_lexical_forms_are_normalized() {
        let norm = |sql: &str| -> String {
            let toks = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location().expect("tokenizes");
            pg_lexical_tokens(toks).iter().map(|t| t.token.to_string()).collect()
        };
        assert_eq!(norm("select 0b_10_01, 0O273"), "select 0b_10_01, 0O273");
        assert_eq!(norm("select 'foo'\n'bar'"), "select 'foobar'");
        assert_eq!(norm("select 'foo' 'bar'"), "select 'foo' 'bar'");
        assert_eq!(norm("select 1 isnull, 2 NOTNULL"), "select 1 IS NULL, 2 IS NOT NULL");
        assert_eq!(norm("select isnull(1)"), "select isnull(1)");
        assert_eq!(norm("select 0b12"), "select 0b12");
    }

    #[test]
    fn doc_lexical_and_call_forms_parse() {
        assert!(parse("SELECT 0XFFFF, 0x42f").is_ok());
        let e = parse("SELECT 1__0").err().expect("junk");
        assert_eq!(e.message, "trailing junk after numeric literal at or near \"1__0\"");
        assert!(parse("SELECT OPERATOR(pg_catalog.@) '-4.5', 1 OPERATOR(pg_catalog.+) 2, OPERATOR(pg_catalog.-) 5").is_ok());
        // A subscript takes any a_expr: an other-level operator inside `[ ]` does not end it early.
        assert!(parse("SELECT (ARRAY[10, 20, 30])[3 OPERATOR(pg_catalog.-) 1], (ARRAY[10, 20, 30])[1 | 0]").is_ok());
        assert!(parse("SELECT ARRAY[1 OPERATOR(pg_catalog.+) 1, 5], (ARRAY[1, 2])[1:2]").is_ok());
        assert!(parse("SELECT f(a := 1, b := 2)").is_ok());
        assert!(parse("CREATE TABLE u_t (U&\"d\\0061t\\+000061\" int4)").is_ok());
        assert!(parse("SELECT 1 AS U&\"a!!b\" UESCAPE '!'").is_ok());
        let e = parse("SELECT U&\"x\\zz\"").err().expect("bad escape");
        assert_eq!(e.sqlstate.code(), "42601");
        assert!(parse("ALTER TABLE fk ALTER CONSTRAINT fk_ne ENFORCED").is_ok());
        assert!(parse("ALTER TABLE fk ALTER CONSTRAINT fk_ne NO INHERIT").is_ok());
        let e = parse("ALTER TABLE fk ALTER CONSTRAINT fk_ne NOT VALID").err().expect("refused");
        assert_eq!(e.sqlstate.code(), "0A000");
        // PostgreSQL 18.6: `NO` is only `NO INHERIT`; the error names the word after it.
        let e = parse("ALTER TABLE fk ALTER CONSTRAINT fk_ne NO DEFERRABLE").err().expect("refused");
        assert_eq!((e.sqlstate.code(), e.message.as_str()), ("42601", "syntax error at or near \"DEFERRABLE\""));
        let e = parse("ALTER TABLE fk ALTER CONSTRAINT fk_ne NO").err().expect("refused");
        assert_eq!((e.sqlstate.code(), e.message.as_str()), ("42601", "syntax error at end of input"));
    }

    #[test]
    fn join_using_alias_parses() {
        assert_eq!(parse("select * from a join b using (i) as x where x.i = 1").expect("parses").len(), 1);
        // The alias is a `ColId`: a quoted or column-name keyword, not a reserved or type-function one.
        for alias in ["\"select\"", "between"] {
            let sql = format!("select * from a join b using (i) as {alias}");
            assert_eq!(parse(&sql).expect(&sql).len(), 1, "{sql}");
        }
        for alias in ["SeLeCt", "left"] {
            let err = parse(&format!("select * from a join b using (i) as {alias}")).expect_err(alias);
            assert_eq!(err.message, format!("syntax error at or near \"{alias}\""));
            assert_eq!(err.position, Some(37));
        }
    }

    #[test]
    fn rows_from_and_paren_star_parse() {
        for sql in [
            "select * from rows from (generate_series(1,3), generate_series(10,11)) with ordinality as g(i,j,o)",
            "select * from rows from (json_to_recordset('[]') as (a integer, b numeric(10,2)), generate_series(1,3)) as x(p,q,r,s)",
            "select (c).* from t c",
            "select (f(x)).* from t",
            "select a, rows from (select 1 as rows) s",
        ] {
            assert_eq!(parse(sql).expect(sql).len(), 1, "{sql}");
        }
    }
    #[test]
    fn pg_only_clauses_reach_the_ast() {
        for sql in [
            "DROP INDEX CONCURRENTLY IF EXISTS i",
            "COMMENT ON TABLE t IS $$a 'b' -- c$$",
            "CREATE FUNCTION f(int) RETURNS int LANGUAGE sql IMMUTABLE COST 7 AS 'select $1'",
            "CREATE FUNCTION f(int) RETURNS SETOF int LANGUAGE sql ROWS 5 NOT LEAKPROOF AS 'select $1'",
            "CREATE PROCEDURE p(x t.id%TYPE, y s.t.label%TYPE) LANGUAGE sql AS 'select 1'",
            "CREATE RECURSIVE VIEW public.v (n) AS VALUES (1) UNION ALL SELECT n+1 FROM v WHERE n < 100",
        ] {
            assert_eq!(parse(sql).expect(sql).len(), 1, "{sql}");
        }
    }

    #[test]
    fn drop_index_concurrently_rejects_lists_and_cascade() {
        for sql in ["DROP INDEX CONCURRENTLY a, b", "DROP INDEX CONCURRENTLY a CASCADE"] {
            let e = parse(sql).err().expect(sql);
            assert_eq!(e.sqlstate, pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED, "{sql}");
        }
    }

    #[test]
    fn legacy_operator_options_are_not_syntax_errors() {
        // The obsolete SORT1/LTCMP options parse; the catalog layer rejects them.
        assert!(parse("CREATE OPERATOR ## (LEFTARG = int8, PROCEDURE = f, SORT1 = int8lt, LTCMP = int8lt)").is_ok());
    }

    #[test]
    fn recursive_view_with_check_option_is_rejected() {
        let e = parse("CREATE RECURSIVE VIEW v (n) AS VALUES (1) WITH CHECK OPTION").err().expect("rejected");
        assert_eq!(e.message, "WITH CHECK OPTION not supported on recursive views");
    }
}

#[cfg(test)]
mod tablesample_tests {
    use super::{follows_relation, mark_tablesample};
    use crate::source::SourceMap;
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::tokenizer::Tokenizer;

    #[test]
    fn tablesample_as_a_column_label_is_left_alone() {
        for sql in [
            "SELECT 1 AS tablesample FROM (VALUES (1)) AS v(x)",
            "SELECT 1 tablesample FROM (VALUES (1)) AS v(x)",
            "SELECT v.tablesample FROM (SELECT 1) v",
        ] {
            let toks = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location().unwrap_or_default();
            assert!(!toks.is_empty());
            let marked = mark_tablesample(toks.clone(), &SourceMap::new(sql));
            assert!(marked.is_ok_and(|out| out == toks), "{sql}");
        }
    }

    #[test]
    fn tablesample_follows_relations_only() {
        for (prefix, relation) in [
            ("FROM t", true),
            ("FROM s.t AS x(a, b)", true),
            ("FROM t * x", true),
            ("FROM ONLY (t) x(a)", true),
            ("FROM ONLY (t)", true),
            ("FROM (SELECT 1) AS q", false),
            ("FROM (SELECT 1) q(a)", false),
            ("FROM f(1)", false),
            ("JOIN generate_series(1, 2) g", false),
        ] {
            let toks = Tokenizer::new(&PostgreSqlDialect {}, prefix).tokenize_with_location().unwrap_or_default();
            assert!(!toks.is_empty());
            assert_eq!(follows_relation(&toks), relation, "{prefix}");
        }
    }
}

#[cfg(test)]
mod unnamed_column_definition_alias_tests {
    use super::parse_one;

    #[test]
    fn column_definitions_need_no_alias_name() {
        assert!(parse_one("SELECT * FROM public.f(111) AS (f1 int, f2 text)").is_ok());
        assert!(parse_one("WITH a(x) AS (SELECT 1), b(y) AS (VALUES (2)) SELECT * FROM a, b").is_ok());
    }
}

#[cfg(test)]
mod at_minus_tests {
    use super::*;

    #[test]
    fn at_minus_does_not_swallow_the_next_character() {
        for sql in ["SELECT 2 @- 3", "SELECT @-(-5)", "SELECT @- -5", "SELECT '@- ', 1 <@-2 /* @- */"] {
            let src = SourceMap::new(sql);
            let tokens = tokenize_batch(sql, &src).expect("tokenizes");
            let text: String = tokens
                .iter()
                .filter_map(|t| token_bytes(&src, &t.span).ok())
                .map(|(start, end)| src.slice(start, end))
                .collect();
            assert_eq!(text, sql);
        }
    }
}

#[cfg(test)]
mod operator_scan_tests {
    use super::*;

    #[test]
    fn comment_opener_ends_an_operator() {
        let sql = "select 1 ~/* x";
        let err = tokenize_batch(sql, &SourceMap::new(sql)).unwrap_err();
        assert_eq!(err.message, "unterminated /* comment at or near \"/* x\"");
        assert_eq!(err.position, Some(11));
    }

    #[test]
    fn every_comment_after_an_operator_is_split() {
        // Quotes in such a comment are not literals, and literals keep their text.
        for (sql, statements) in [
            ("select ~/*'*/ 1", 1),
            ("select 1 +--'\n2", 1),
            ("select 1 +/* /* ' */ */ 2, 3 -/*x*/- 4", 1),
            ("select a$$+/*'*/1 from (select 1 a$$) s", 1),
            ("select '~/*', \"+/*\", $q$ +/* $q$, e'\\' +/*'; select 2", 2),
        ] {
            assert_eq!(parse(sql).unwrap_or_else(|e| panic!("{sql}: {}", e.message)).len(), statements, "{sql}");
        }
        assert_eq!(parse(&"select ~/* x */ 1;".repeat(20_000)).expect("long batch").len(), 20_000);
        let sql = "select 1;\nselect é +/*y*/ 'z";
        let err = tokenize_batch(sql, &SourceMap::new(sql)).unwrap_err();
        assert_eq!(err.position, Some(27));
    }
}

#[cfg(test)]
mod language_grant_tests {
    #[test]
    fn language_grant_keeps_its_object_keyword() {
        assert_eq!(super::grant_routine_text("GRANT USAGE ON LANGUAGE l TO r"), Some("language"));
        assert_eq!(super::grant_routine_text("GRANT USAGE ON SCHEMA s TO r"), None);
    }
}

#[cfg(test)]
mod grant_object_kind_tests {
    use super::grant_routine_text;

    #[test]
    fn type_domain_and_large_object_grants_are_told_apart_from_tables_of_those_names() {
        assert_eq!(grant_routine_text("GRANT USAGE ON TYPE s.t TO r"), Some("type"));
        assert_eq!(grant_routine_text("REVOKE USAGE ON DOMAIN d FROM PUBLIC"), Some("domain"));
        assert_eq!(grant_routine_text("GRANT SELECT ON LARGE OBJECT 1, 2 TO r"), Some("large object"));
        assert_eq!(grant_routine_text("GRANT SELECT ON type TO r"), None);
        assert_eq!(grant_routine_text("GRANT SELECT ON large TO r"), None);
    }
}

#[cfg(test)]
mod continuation_tests {
    #[test]
    fn every_quoted_literal_kind_continues_on_a_new_line() {
        for sql in ["select E'a'\n'\\'b'", "select B'1'\n'0'", "select X'1'\n'f'", "select N'a'\n'b'", "select U&'a'\n'b'"] {
            assert!(super::parse(sql).is_ok(), "{sql}");
        }
        assert!(super::parse("select E'a' 'b'").is_err());
    }
}

#[cfg(test)]
mod grantee_and_index_tests {
    use super::*;

    #[test]
    fn public_first_grantee_and_qualified_index_function_parse() {
        for sql in [
            "REVOKE SELECT ON t FROM PUBLIC, r1",
            "GRANT SELECT ON t TO public, r1",
            "CREATE INDEX ON t (s.f(a))",
        ] {
            assert!(parse(sql).is_ok(), "{sql}");
        }
    }
}

#[cfg(test)]
mod merge_insert_default_values_tests {
    use super::*;

    #[test]
    fn merge_insert_default_values_is_reported_per_action() {
        let text = "MERGE INTO t USING s ON true WHEN NOT MATCHED THEN INSERT DEFAULT VALUES WHEN NOT MATCHED THEN INSERT (a) VALUES (1)";
        let at = sqlparser::tokenizer::Location { line: 1, column: 1 };
        assert_eq!(merge_insert_overriding(text, at), vec![(None, true), (None, false)]);
    }
}

#[cfg(test)]
mod wave4_syntax_error_tests {
    use super::*;

    #[test]
    fn set_placeholder_matches_pg187_error_and_position() {
        let cases = [
            ("SET search_path = $1", "$1", 19),
            ("SET search_path TO $1", "$1", 20),
            ("SET search_path = 'public', $1", "$1", 29),
            ("SET LOCAL work_mem TO $1", "$1", 23),
            ("SET SESSION work_mem = $1", "$1", 24),
            ("SET TIME ZONE $1", "$1", 15),
            ("SET TIME ZONE +$1", "$1", 16),
            ("SET ROLE $1", "$1", 10),
            ("SET SESSION AUTHORIZATION $1", "$1", 27),
            ("SET foo.bar = $1", "$1", 15),
            ("SET NAMES $1", "$1", 11),
            ("SET SCHEMA $1", "$1", 12),
            ("SET XML OPTION $1", "$1", 16),
            ("RESET $1", "$1", 7),
            ("SHOW $1", "$1", 6),
            ("ALTER DATABASE postgres SET search_path = $1", "$1", 43),
            ("ALTER ROLE postgres SET search_path = $1", "$1", 39),
        ];
        for (sql, near, pos) in cases {
            let err = parse(sql).expect_err(sql);
            assert_eq!(err.sqlstate.code(), "42601", "{sql}");
            assert_eq!(err.message, format!("syntax error at or near \"{near}\""), "{sql}");
            assert_eq!(err.position, Some(pos), "{sql}");
        }
        assert!(parse("UPDATE t SET a = $1").is_ok());
    }

    #[test]
    fn copy_format_json_matches_pg187_error_case_and_position() {
        let cases = [
            ("COPY (SELECT 1) TO STDOUT (FORMAT json)", "FORMAT", 28),
            ("COPY (SELECT 1) TO STDOUT (format json)", "format", 28),
            ("COPY (SELECT 1) TO STDOUT (Format json)", "Format", 28),
            ("COPY (SELECT 1) TO STDOUT (FORMAT JSON)", "FORMAT", 28),
            ("COPY (SELECT 1) TO STDOUT (FORMAT text, FORMAT json)", "FORMAT", 41),
            ("COPY t TO STDOUT (FORMAT json)", "FORMAT", 19),
            ("COPY t FROM STDIN WITH (FORMAT json)", "FORMAT", 25),
        ];
        for (sql, near, pos) in cases {
            let err = parse(sql).expect_err(sql);
            assert_eq!(err.sqlstate.code(), "42601", "{sql}");
            assert_eq!(err.message, format!("syntax error at or near \"{near}\""), "{sql}");
            assert_eq!(err.position, Some(pos), "{sql}");
        }
        // Quoted and non-json forms still parse and reach the COPY binder (22023).
        for sql in [
            "COPY (SELECT 1) TO STDOUT (FORMAT \"json\")",
            "COPY (SELECT 1) TO STDOUT (FORMAT 'json')",
            "COPY (SELECT 1) TO STDOUT (\"format\" json)",
            "COPY (SELECT 1) TO STDOUT (FORMAT (json))",
            "COPY (SELECT 1) TO STDOUT (FORMAT jsonb)",
        ] {
            assert!(parse(sql).is_ok(), "{sql}");
        }
    }

    #[test]
    fn keyword_case_is_preserved_in_index_and_recursive_view_errors() {
        let err = parse("CREATE INDEX IF NOT EXISTS on t (a)").expect_err("index");
        assert_eq!(err.sqlstate.code(), "42601");
        assert_eq!(err.message, "syntax error at or near \"on\"");
        assert_eq!(err.position, Some(28));

        let err = parse("CREATE INDEX IF NOT EXISTS ON t (a)").expect_err("index upper");
        assert_eq!(err.message, "syntax error at or near \"ON\"");

        let err = parse("CREATE RECURSIVE VIEW v as SELECT 1").expect_err("rec view");
        assert_eq!(err.sqlstate.code(), "42601");
        assert_eq!(err.message, "syntax error at or near \"as\"");
        assert_eq!(err.position, Some(25));
    }
}
