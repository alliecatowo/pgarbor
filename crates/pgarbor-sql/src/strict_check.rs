//! Token-level grammar checks for statements whose operands `sqlparser` accepts more loosely than
//! PostgreSQL 18's `gram.y`. Each check runs before the statement goes to `sqlparser` and only
//! rejects input that PostgreSQL's grammar rejects, at the token where bison would report the
//! error (`syntax error at or near "tok"`, or `syntax error at end of input`). Valid input falls
//! through unchanged, so the AST path stays the single source of truth for everything else.
//!
//! Productions (PostgreSQL 18 `src/backend/parser/gram.y`):
//! * `LISTEN ColId`, `UNLISTEN {ColId | '*'}`, `NOTIFY ColId notify_payload`;
//! * `EXECUTE name execute_param_clause` with `name: ColId` and `'(' expr_list ')'` (non-empty);
//! * `RESET var_name` with `var_name: ColId | var_name '.' ColId`;
//! * `ALTER SCHEMA name {RENAME TO | OWNER TO}`.
//!
//! `ColId` is an identifier, an unreserved keyword or a column-name keyword; reserved and
//! type-or-function-name keywords (`kwlist.h`) must be quoted.
use pgarbor_common::{PgError, Result, SqlState};
use sqlparser::tokenizer::{Location, Token, TokenWithSpan};

use crate::diag;
use crate::source::SourceMap;
use crate::syntax_error::token_problem;

/// Reserved and type_func_name keywords of PostgreSQL 18 (`src/include/parser/kwlist.h`), lower case.
/// These are not valid unquoted `ColId`s.
pub(crate) const NON_COLID_KEYWORDS: &[&str] = &[
    "all", "analyse", "analyze", "and", "any", "array", "as", "asc", "asymmetric", "authorization",
    "binary", "both", "case", "cast", "check", "collate", "collation", "column", "concurrently",
    "constraint", "create", "cross", "current_catalog", "current_date", "current_role",
    "current_schema", "current_time", "current_timestamp", "current_user", "default", "deferrable",
    "desc", "distinct", "do", "else", "end", "except", "false", "fetch", "for", "foreign", "freeze",
    "from", "full", "grant", "group", "having", "ilike", "in", "initially", "inner", "intersect",
    "into", "is", "isnull", "join", "lateral", "leading", "left", "like", "limit", "localtime",
    "localtimestamp", "natural", "not", "notnull", "null", "offset", "on", "only", "or", "order",
    "outer", "overlaps", "placing", "primary", "references", "returning", "right", "select",
    "session_user", "similar", "some", "symmetric", "system_user", "table", "tablesample", "then",
    "to", "trailing", "true", "union", "unique", "user", "using", "variadic", "verbose", "when",
    "where", "window", "with",
];

/// The members of [`NON_COLID_KEYWORDS`] that are `type_func_name_keyword`s (usable as a `NonReservedWord`).
const TYPE_FUNC_NAME_KEYWORDS: &[&str] = &[
    "authorization", "binary", "collation", "concurrently", "cross", "current_schema", "freeze", "full", "ilike",
    "inner", "is", "isnull", "join", "left", "like", "natural", "notnull", "outer", "overlaps", "right", "similar",
    "tablesample", "verbose",
];

/// Is this lower-case word a `reserved_keyword` of PostgreSQL 18?
pub(crate) fn is_reserved(lower: &str) -> bool {
    NON_COLID_KEYWORDS.contains(&lower) && !TYPE_FUNC_NAME_KEYWORDS.contains(&lower)
}

#[path = "strict_check_rules.rs"]
mod rules;

/// Run the checks for one statement chunk (`toks` ends with `Token::EOF`).
pub fn check(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
    numeric_junk(toks, src)?;
    param_junk(toks, src)?;
    string_after_operand(toks, src)?;
    let sig: Vec<&TokenWithSpan> = toks.iter().filter(|t| !matches!(t.token, Token::Whitespace(_))).collect();
    let word = |i: usize| -> String {
        match sig.get(i).map(|t| &t.token) {
            Some(Token::Word(w)) if w.quote_style.is_none() => w.value.to_ascii_uppercase(),
            _ => String::new(),
        }
    };
    owner_to_rolespec(&sig, src)?;
    rules::check_query_clauses(&sig, src, &word)?;
    rules::check_ddl_and_cte_clauses(&sig, src, &word)?;
    rules::check_expr_and_index_clauses(&sig, src, &word)?;
    rules::check_statement_heads(&sig, src, &word)
}

/// PostgreSQL's scanner (`scan.l`: `integer_junk`, `numeric_junk`, `real_junk`, `hexfail`, `octfail`,
/// `binfail`) reads a numeric literal that runs straight into identifier characters as one bad token,
/// and rejects a bare `0x` / `0o` / `0b` prefix. sqlparser splits `123abc` into a number and a word,
/// so this runs on the raw token stream (whitespace and comments are tokens, so "directly followed by"
/// means the next token with an adjacent source span, including staged routine bodies). The longest scanner match wins: a junk match always covers the whole
/// identifier run, so it beats `hexfail` / `octfail` / `binfail` except when the run is exactly the
/// prefix (`0b`, `0b_`, `0o`, `0x`), where the earlier prefix rule wins.
fn numeric_junk(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
    for (k, t) in toks.iter().enumerate() {
        // Junk touches the number; callers may pass tokens with the whitespace already removed.
        let word = match toks.get(k + 1).filter(|n| n.span.start == t.span.end).map(|n| &n.token) {
            Some(Token::Word(w)) if w.quote_style.is_none() && w.value.starts_with(is_ident_start) => Some(w),
            _ => None,
        };
        let junk = |end: Location| -> pgarbor_common::PgError {
            let text = token_text(src, t.span.start, end);
            diag::syntax(format!("trailing junk after numeric literal at or near \"{text}\""), src.char_pos(t.span.start))
        };
        match &t.token {
            // `0b` / `0o` reach the tokenizer as `0` + word. A well-formed digit run (`0b101`) falls
            // through unchanged; a bare prefix (optionally with one `_`) is `binfail` / `octfail`;
            // anything else is trailing junk.
            Token::Number(n, _) if n == "0" && word.is_some_and(|w| is_radix_word(&w.value)) => {
                let w = match word {
                    Some(w) => w,
                    None => continue,
                };
                if radix_digits_ok(&w.value[1..], radix_of(&w.value)) {
                    continue;
                }
                if matches!(w.value.as_str(), "b" | "B" | "o" | "O" | "b_" | "B_" | "o_" | "O_") {
                    let what = if radix_of(&w.value) == 2 { "binary" } else { "octal" };
                    let text = token_text(src, t.span.start, toks[k + 1].span.end);
                    return Err(diag::syntax(format!("invalid {what} integer at or near \"{text}\""), src.char_pos(t.span.start)));
                }
                return Err(junk(toks[k + 1].span.end));
            }
            // `123L`: the tokenizer keeps the `L` suffix on the number, which PostgreSQL scans as junk.
            Token::Number(_, true) => return Err(junk(t.span.end)),
            // `0.0e+a`: the tokenizer keeps a bare exponent marker on the number and splits off the sign;
            // scan.l `realfail2` (`{real}[Ee][-+]`) takes the sign too.
            Token::Number(..)
                if token_text(src, t.span.start, t.span.end).ends_with(['e', 'E'])
                    && toks.get(k + 1).is_some_and(|s| s.span.start == t.span.end && matches!(s.token, Token::Plus | Token::Minus)) =>
            {
                return Err(junk(toks[k + 1].span.end));
            }
            Token::Number(..) if word.is_some() => {
                let mut end = toks[k + 1].span.end;
                // `0.0e+a`: scan.l's `realfail` (`{numeric}[Ee][-+]`) reads the sign after a bare
                // exponent marker, and it is longer than the `numeric_junk` match `0.0e`.
                let sign = toks.get(k + 2).filter(|s| s.span.start == end && matches!(s.token, Token::Plus | Token::Minus));
                if let (Some(sign), Some(w)) = (sign, word)
                    && (w.value == "e" || w.value == "E") {
                        end = sign.span.end;
                    }
                return Err(junk(end));
            }
            Token::HexStringLiteral(digits) if is_hex_prefix(src, &t.span) => {
                if word.is_some() {
                    return Err(junk(toks[k + 1].span.end));
                }
                if digits.is_empty() {
                    let text = token_text(src, t.span.start, t.span.end);
                    return Err(diag::syntax(format!("invalid hexadecimal integer at or near \"{text}\""), src.char_pos(t.span.start)));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// scan.l `param_junk` (`\$[0-9]+{ident_start}`): a parameter run straight into an identifier
/// character is one bad token, `trailing junk after parameter`, whatever the grammar would say. The
/// token runs on through every identifier character (`$0_1` is the whole token). scan.l `{param}`
/// reads the number with `pg_strtoint32_safe`: a number above 2147483647 is `parameter number too large`.
fn param_junk(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
    for t in toks {
        let Token::Placeholder(text) = &t.token else { continue };
        let digits = match text.strip_prefix('$') {
            Some(rest) => rest.chars().take_while(|c| c.is_ascii_digit()).count(),
            None => 0,
        };
        if digits == 0 {
            continue;
        }
        if text.chars().nth(digits + 1).is_some_and(is_ident_start) {
            // The run is read from the statement: the tokenizer may split it (`$0_` then `1`).
            let Some(start) = src.byte_offset(t.span.start) else { continue };
            let near: String = src.slice(start, usize::MAX).chars().take_while(|&c| is_ident_cont(c)).collect();
            return Err(diag::syntax(format!("trailing junk after parameter at or near \"{near}\""), src.char_pos(t.span.start)));
        }
        if text[1..1 + digits].parse::<i32>().is_err() {
            return Err(diag::syntax(format!("parameter number too large at or near \"{text}\""), src.char_pos(t.span.start)));
        }
    }
    Ok(())
}

/// A string constant token of any quoting.
fn is_string(token: &Token) -> bool {
    matches!(
        token,
        Token::SingleQuotedString(_)
            | Token::NationalStringLiteral(_)
            | Token::EscapedStringLiteral(_)
            | Token::UnicodeStringLiteral(_)
            | Token::HexStringLiteral(_)
            | Token::SingleQuotedByteStringLiteral(_)
    )
}

/// gram.y has no production where a string constant is a column label, and an operand (constant,
/// `)`, `]`, parameter) is never directly followed by another string constant, except in `DO`
/// (`dostmt_opt_list`). sqlparser reads `'a' 'b'` as `'a' AS 'b'` and then fails at a later string,
/// so the error is raised here at the second string. Only statements whose operands are expressions
/// are checked, so `DO LANGUAGE 'x' 'body'` keeps working. A `)` that closes `name(...)` is left to
/// the parser: `varchar(3) 'abc'` and `func_name(args) 'str'` are typed literals.
fn string_after_operand(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
    let sig: Vec<&TokenWithSpan> = toks.iter().filter(|t| !matches!(t.token, Token::Whitespace(_))).collect();
    let expr_statement = match sig.first().map(|t| &t.token) {
        Some(Token::Word(w)) if w.quote_style.is_none() => matches!(
            w.value.to_ascii_uppercase().as_str(),
            "SELECT" | "VALUES" | "TABLE" | "WITH" | "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "PREPARE" | "EXPLAIN" | "DECLARE"
        ),
        _ => false,
    };
    if !expr_statement {
        return Ok(());
    }
    // For each open `(`, whether it follows a word other than the statement's leading keyword, so it
    // may start a type modifier or a call's argument list. A stack keeps the whole check linear.
    let mut named = Vec::new();
    for (i, pair) in sig.windows(2).enumerate() {
        match pair[0].token {
            Token::LParen => named.push(i > 1 && matches!(sig[i - 1].token, Token::Word(_))),
            Token::RParen if named.pop() == Some(true) => continue,
            _ => {}
        }
        // Empty brackets (`int4[] 'x'`) already fail at the `]`, which the parser reports.
        if pair[0].token == Token::RBracket && i > 0 && sig[i - 1].token == Token::LBracket {
            continue;
        }
        if is_string(&pair[1].token)
            && (is_string(&pair[0].token)
                || matches!(
                    pair[0].token,
                    Token::Number(..) | Token::RParen | Token::RBracket | Token::Placeholder(_)
                ))
        {
            return Err(at_token(pair[1], src));
        }
    }
    Ok(())
}

/// Identifier start characters of PostgreSQL's scanner (`ident_start`).
fn is_ident_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_' || !c.is_ascii()
}

/// Identifier continuation characters of PostgreSQL's scanner (`ident_cont`), which include `$`.
fn is_ident_cont(c: char) -> bool {
    is_ident_start(c) || c.is_ascii_digit() || c == '$'
}

/// `b` / `o` (either case) followed by the rest of an identifier run: a candidate radix literal.
fn is_radix_word(value: &str) -> bool {
    matches!(value.as_bytes().first(), Some(b'b' | b'B' | b'o' | b'O'))
}

/// Radix of a `is_radix_word` value.
fn radix_of(value: &str) -> u32 {
    if matches!(value.as_bytes().first(), Some(b'b' | b'B')) { 2 } else { 8 }
}

/// Digits of a `0b` / `0o` literal: `(_?digit)+` in `scan.l`, so underscores only sit between digits.
fn radix_digits_ok(body: &str, radix: u32) -> bool {
    let mut digits = 0usize;
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '_' {
            match chars.peek() {
                Some(n) if n.is_digit(radix) => continue,
                _ => return false,
            }
        }
        if !c.is_digit(radix) {
            return false;
        }
        digits += 1;
    }
    digits > 0
}

/// Is the token a `0x` / `0X` hexadecimal integer (rather than a bit string `X'..'`)?
fn is_hex_prefix(src: &SourceMap, span: &sqlparser::tokenizer::Span) -> bool {
    let raw = token_text(src, span.start, span.end);
    raw.len() >= 2 && raw.as_bytes()[0] == b'0' && matches!(raw.as_bytes()[1], b'x' | b'X')
}

/// Source text between two locations (exclusive end, as `syntax_error::token_source`).
fn token_text(src: &SourceMap, start: Location, end: Location) -> &str {
    match (src.byte_offset(start), src.byte_offset(end)) {
        (Some(s), Some(e)) => src.slice(s, e),
        _ => "",
    }
}

/// Check a `ColId` at `sig[i]` and any `'.' ColId` continuation after it when `dotted` is set by the
/// caller; returns the index of the first token after the name. EOF and non-identifiers are errors.
pub(crate) fn colid(sig: &[&TokenWithSpan], i: usize, src: &SourceMap) -> Result<usize> {
    let t = match sig.get(i) {
        Some(t) => *t,
        None => return Err(diag::syntax_error_eof(src.end_pos())),
    };
    match &t.token {
        Token::EOF => return Err(at_token(t, src)),
        Token::Word(w) if w.quote_style == Some('"') && !w.value.is_empty() => {}
        Token::Word(w) if w.quote_style == Some('"') => return Err(at_token(t, src)),
        Token::Word(w) if w.quote_style.is_none() => {
            let lower = w.value.to_ascii_lowercase();
            if NON_COLID_KEYWORDS.contains(&lower.as_str()) {
                return Err(at_token(t, src));
            }
        }
        _ => return Err(at_token(t, src)),
    }
    Ok(i + 1)
}

/// `OWNER TO RoleSpec` (gram.y `RoleSpec`): the name `none` is refused by the grammar itself, quoted or
/// not, at the name's token (42939, no DETAIL); the unquoted reserved word `user` is a syntax error at
/// that token. Both run before any catalog lookup, as PostgreSQL's parser does.
fn owner_to_rolespec(sig: &[&TokenWithSpan], src: &SourceMap) -> Result<()> {
    for i in 0..sig.len().saturating_sub(2) {
        let is_word = |t: &TokenWithSpan, kw: &str| match &t.token {
            Token::Word(w) => w.quote_style.is_none() && w.value.eq_ignore_ascii_case(kw),
            _ => false,
        };
        if !(is_word(sig[i], "OWNER") && is_word(sig[i + 1], "TO")) {
            continue;
        }
        let role = sig[i + 2];
        let Token::Word(w) = &role.token else { continue };
        if w.value.eq_ignore_ascii_case("none") {
            let e = PgError::new(SqlState::RESERVED_NAME, "role name \"none\" is reserved");
            return Err(match src.pos_of_span(role.span) {
                Some(p) => e.with_position(p),
                None => e,
            });
        }
        if w.quote_style.is_none() && w.value.eq_ignore_ascii_case("user") {
            return Err(at_token(role, src));
        }
    }
    Ok(())
}

pub(crate) fn at_token(t: &TokenWithSpan, src: &SourceMap) -> pgarbor_common::PgError {
    token_problem(t, src)
}

#[cfg(test)]
#[path = "strict_check_tests.rs"]
mod tests;
