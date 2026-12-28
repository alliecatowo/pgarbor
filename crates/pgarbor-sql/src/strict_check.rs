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

/// Run the checks for one statement chunk (`toks` ends with `Token::EOF`).
/// The index after the `AexprConst` that starts at `at`, if one does.
fn constant_end(sig: &[&TokenWithSpan], at: usize) -> Option<usize> {
    let is_string = |t: &Token| {
        matches!(
            t,
            Token::SingleQuotedString(_)
                | Token::EscapedStringLiteral(_)
                | Token::DollarQuotedString(_)
                | Token::UnicodeStringLiteral(_)
                | Token::NationalStringLiteral(_)
                | Token::SingleQuotedByteStringLiteral(_)
                | Token::HexStringLiteral(_)
        )
    };
    match &sig.get(at)?.token {
        t if is_string(t) => Some(at + 1),
        Token::Number(..) => Some(at + 1),
        Token::Word(w) if matches!(w.value.to_ascii_uppercase().as_str(), "TRUE" | "FALSE" | "NULL") => Some(at + 1),
        // `typename 'string'` (and `INTERVAL '1' DAY`): the words of the type, then the literal.
        Token::Word(w) => {
            let interval = w.value.eq_ignore_ascii_case("INTERVAL");
            let string = (at + 1..sig.len()).find(|&k| is_string(&sig[k].token))?;
            let ends = |k: usize| {
                matches!(&sig.get(k).map(|t| &t.token), Some(Token::Word(w)) if w.value.eq_ignore_ascii_case("DEFAULT") || w.value.eq_ignore_ascii_case("USING"))
            };
            if (at + 1..string).any(ends) {
                return None;
            }
            let mut end = string + 1;
            while interval && end < sig.len() && !ends(end) {
                end += 1;
            }
            Some(end)
        }
        _ => None,
    }
}

/// gram.y `common_table_expr`: a CYCLE clause follows the parenthesized body of a CTE, or the SEARCH clause that
/// follows that body (`SEARCH BREADTH FIRST BY cols SET col`). Anywhere else `cycle` is an ordinary name, as in
/// `ALTER ROLE cycle IN DATABASE d SET ...`.
fn cte_cycle_clause(sig: &[&TokenWithSpan], i: usize, word: &dyn Fn(usize) -> String) -> bool {
    // `k` closes the body of a CTE: `name [(cols)] AS [[NOT] MATERIALIZED] ( ... )`.
    let closes_cte_body = |k: usize| -> bool {
        if !matches!(sig.get(k).map(|t| &t.token), Some(Token::RParen)) {
            return false;
        }
        let mut depth = 0usize;
        let open = (0..k).rev().find(|&j| match sig[j].token {
            Token::RParen => {
                depth += 1;
                false
            }
            Token::LParen if depth == 0 => true,
            Token::LParen => {
                depth -= 1;
                false
            }
            _ => false,
        });
        let Some(open) = open else { return false };
        match word(open.saturating_sub(1)).as_str() {
            _ if open == 0 => false,
            "AS" => true,
            "MATERIALIZED" => open >= 2 && (word(open - 2) == "AS" || (word(open - 2) == "NOT" && open >= 3 && word(open - 3) == "AS")),
            _ => false,
        }
    };
    if i == 0 {
        return false;
    }
    if closes_cte_body(i - 1) {
        return true;
    }
    if i < 2 || word(i - 2) != "SET" || word(i - 1).is_empty() {
        return false;
    }
    let search = (0..i).rev().find(|&j| word(j) == "SEARCH");
    search.is_some_and(|s| {
        s >= 1
            && matches!(word(s + 1).as_str(), "BREADTH" | "DEPTH")
            && word(s + 2) == "FIRST"
            && word(s + 3) == "BY"
            && closes_cte_body(s - 1)
    })
}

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
    // `ORDER` is reserved: after a comma it cannot start another item of the list, such as one of `PARTITION BY`.
    for i in 0..sig.len() {
        if matches!(sig[i].token, Token::Comma) && word(i + 1) == "ORDER" && word(i + 2) == "BY" {
            return Err(at_token(sig[i + 1], src));
        }
    }
    // A function in `FROM` takes no `OVER` clause (`func_expr_windowless`): the word is its alias and a parenthesis
    // after it a list of column names.
    for i in 1..sig.len() {
        if word(i) != "OVER" || !matches!(sig[i - 1].token, Token::RParen) {
            continue;
        }
        if !matches!(sig.get(i + 1).map(|t| &t.token), Some(Token::LParen)) || !is_reserved(&word(i + 2).to_ascii_lowercase()) {
            continue;
        }
        let mut depth = 0usize;
        let open = (0..i).rev().find(|&j| {
            match sig[j].token {
                Token::RParen => depth += 1,
                Token::LParen => depth = depth.saturating_sub(1),
                _ => {}
            }
            depth == 0
        });
        // A FROM or JOIN keyword inside the argument list of a call (`extract(epoch FROM max(x) OVER (..))`) is not
        // a clause of the query: the innermost open parenthesis around it must open a subquery.
        let in_query_level = |k: usize| {
            let mut depth = 0usize;
            let outer = (0..k).rev().find(|&j| match sig[j].token {
                Token::RParen => {
                    depth += 1;
                    false
                }
                Token::LParen if depth == 0 => true,
                Token::LParen => {
                    depth -= 1;
                    false
                }
                _ => false,
            });
            outer.is_none_or(|j| matches!(word(j + 1).as_str(), "SELECT" | "WITH" | "VALUES" | "TABLE"))
        };
        // `IS DISTINCT FROM f() OVER (..)` compares with a window function.
        if let Some(open) = open
            && open >= 2
            && matches!(word(open - 2).as_str(), "FROM" | "JOIN")
            && (open < 3 || word(open - 3) != "DISTINCT")
            && in_query_level(open - 2)
        {
            return Err(at_token(sig[i + 2], src));
        }
    }
    // gram.y `PREPARE name [(types)] AS PreparableStmt`: any other statement keyword is a syntax error at it.
    if word(0) == "PREPARE" && word(1) != "TRANSACTION" {
        let mut depth = 0usize;
        for i in 1..sig.len().saturating_sub(1) {
            match sig[i].token {
                Token::LParen => depth += 1,
                Token::RParen => depth = depth.saturating_sub(1),
                _ => {}
            }
            if depth == 0 && i >= 2 && word(i) == "AS" {
                let next = word(i + 1);
                if !next.is_empty()
                    && !matches!(next.as_str(), "SELECT" | "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "VALUES" | "WITH" | "TABLE")
                {
                    return Err(at_token(sig[i + 1], src));
                }
                break;
            }
        }
    }
    // gram.y: every parenthesized list after WITH (`reloptions`, `definition`, COPY options) has at
    // least one item.
    for i in 0..sig.len().saturating_sub(2) {
        if word(i) == "WITH" && matches!(sig[i + 1].token, Token::LParen) && matches!(sig[i + 2].token, Token::RParen) {
            return Err(at_token(sig[i + 2], src));
        }
    }
    // gram.y `columnDef`: `WITH` is reserved, so it begins no element of a table's column list.
    if word(0) == "CREATE" && (1..5).any(|i| word(i) == "TABLE") {
        let open = sig.iter().position(|t| matches!(t.token, Token::LParen));
        // `CREATE TABLE t AS query` has no column list: its first parenthesis belongs to the query.
        let as_query = |open: usize| (0..open).any(|j| word(j) == "AS");
        if let Some(open) = open.filter(|&open| word(open + 1) == "WITH" && word(open.saturating_sub(1)) != "AS" && !as_query(open)) {
            return Err(at_token(sig[open + 1], src));
        }
        // The same list in CTAS (`CREATE TABLE t (a) AS query`): `USING` is reserved, so it begins no element.
        if let Some(open) = open.filter(|&open| word(open.saturating_sub(1)) != "AS" && !as_query(open)) {
            let mut depth = 1usize;
            let mut element_start = true;
            for (j, t) in sig.iter().enumerate().skip(open + 1) {
                match t.token {
                    Token::LParen => depth += 1,
                    Token::RParen => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    Token::Comma if depth == 1 => {
                        element_start = true;
                        continue;
                    }
                    _ => {}
                }
                if element_start && depth == 1 && word(j) == "USING" {
                    return Err(at_token(t, src));
                }
                element_start = false;
            }
        }
    }
    // gram.y `opt_cycle_clause`: `SET mark TO AexprConst DEFAULT AexprConst`, where a constant is a
    // literal or `typename 'string'`, never a cast, a sign or a parenthesis.
    for i in 0..sig.len() {
        if word(i) != "CYCLE" || !cte_cycle_clause(&sig, i, &word) {
            continue;
        }
        let Some(set) = (i + 2..sig.len()).find(|&k| word(k) == "SET") else { continue };
        if word(set + 2) != "TO" || !matches!(sig[set - 1].token, Token::Word(_)) {
            continue;
        }
        let mut at = set + 3;
        for next in ["DEFAULT", "USING"] {
            let Some(end) = constant_end(&sig, at) else {
                return Err(at_token(sig[at.min(sig.len() - 1)], src));
            };
            if word(end) != next {
                return Err(at_token(sig[end.min(sig.len() - 1)], src));
            }
            at = end + 1;
        }
    }
    // gram.y `relation_expr`: `ONLY` takes a relation name, never a function call.
    for i in 0..sig.len() {
        if !matches!(word(i).as_str(), "FROM" | "JOIN") || word(i + 1) != "ONLY" {
            continue;
        }
        let mut k = i + 2;
        while matches!(sig.get(k).map(|t| &t.token), Some(Token::Word(_))) {
            if !matches!(sig.get(k + 1).map(|t| &t.token), Some(Token::Period)) {
                if let Some(paren) = sig.get(k + 1).filter(|t| matches!(t.token, Token::LParen)) {
                    return Err(at_token(paren, src));
                }
                break;
            }
            k += 2;
        }
    }
    // gram.y `into_clause` / `insert_target`: the relation name after `INTO` (for `SELECT INTO`, after
    // `[TEMP] [TABLE]`) is a qualified name, which a reserved word cannot begin (`MERGE INTO ONLY t` is the exception).
    for i in 0..sig.len() {
        // After AS or a period, `into` is a label.
        let label = i > 0 && (word(i - 1) == "AS" || matches!(sig[i - 1].token, Token::Period));
        if word(i) != "INTO" || label {
            continue;
        }
        // `INSERT INTO` and `MERGE INTO` take no persistence words: `temp` there is the relation name.
        let target = i > 0 && matches!(word(i - 1).as_str(), "INSERT" | "MERGE");
        let mut k = i + 1;
        while !target && matches!(word(k).as_str(), "TEMP" | "TEMPORARY" | "LOCAL" | "GLOBAL" | "UNLOGGED" | "TABLE") {
            k += 1;
        }
        let name = word(k);
        if !name.is_empty() && name != "ONLY" && is_reserved(&name.to_ascii_lowercase()) {
            return Err(at_token(sig[k], src));
        }
    }
    // gram.y `CreateMatViewStmt` is `CREATE OptNoLog MATERIALIZED VIEW`: no TEMP, no OR REPLACE.
    if word(0) == "CREATE" {
        if let Some(m) = (1..5).find(|&i| word(i) == "MATERIALIZED" && word(i + 1) == "VIEW") {
            if (1..m).any(|i| matches!(word(i).as_str(), "TEMP" | "TEMPORARY")) {
                return Err(at_token(sig[m], src));
            }
        }
    }
    // PostgreSQL gram.y does not have the SQL-standard window null-treatment clause.
    for i in 0..sig.len().saturating_sub(1) {
        // `SELECT select`, `SELECT when`, ...: a reserved word that can neither begin nor follow a target list.
        if word(i) == "SELECT" && matches!(word(i + 1).as_str(), "SELECT" | "THEN" | "WHEN" | "ELSE") {
            return Err(at_token(sig[i + 1], src));
        }
    }
    for i in 1..sig.len().saturating_sub(1) {
        if matches!(sig[i - 1].token, Token::RParen)
            && matches!(word(i).as_str(), "IGNORE" | "RESPECT") && word(i + 1) == "NULLS" {
            return Err(at_token(sig[i + 1], src));
        }
        // Precision belongs to SECOND, not the other fields in an INTERVAL range.
        if word(i) == "TO" && matches!(word(i + 1).as_str(), "YEAR" | "MONTH" | "DAY" | "HOUR" | "MINUTE")
            && matches!(sig.get(i + 2).map(|t| &t.token), Some(Token::LParen))
            && (0..i).rev().take(4).any(|j| word(j) == "INTERVAL") {
            return Err(at_token(sig[i + 2], src));
        }
        if matches!(sig[i - 1].token, Token::LBracket) && matches!(sig[i].token, Token::RBracket)
            && matches!(sig[i + 1].token, Token::SingleQuotedString(_)) {
            return Err(at_token(sig[i], src));
        }
    }
    if word(0) == "CREATE" && matches!(word(1).as_str(), "INDEX" | "UNIQUE") {
        // At the index key-list level, operators/casts need an extra pair of parentheses.
        if let Some(on) = (1..sig.len()).find(|&i| word(i) == "ON") {
            if let Some(open) = (on + 1..sig.len()).find(|&i| matches!(sig[i].token, Token::LParen)) {
                let mut depth = 0usize;
                let mut closed = false;
                for t in &sig[open..] {
                    let after_parenthesis = std::mem::replace(&mut closed, matches!(t.token, Token::RParen));
                    match t.token {
                        Token::LParen => depth += 1,
                        Token::RParen => { depth = depth.saturating_sub(1); if depth == 0 { break; } }
                        // A field or element of a parenthesized expression is not an element either.
                        Token::Period | Token::LBracket if depth == 1 && after_parenthesis => {
                            return Err(at_token(t, src));
                        }
                        Token::DoubleColon | Token::StringConcat | Token::Plus | Token::Minus | Token::Mul | Token::Div
                        | Token::Mod | Token::Eq | Token::Neq | Token::Lt | Token::Gt | Token::LtEq | Token::GtEq
                        | Token::CustomBinaryOperator(_) if depth == 1 => {
                            return Err(at_token(t, src));
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    if word(0) == "CREATE" && word(1) == "TABLE" {
        // DEFAULT takes b_expr, which excludes a bare IN predicate (parenthesized a_expr is valid).
        let mut depth = 0usize;
        let mut default_depth = None;
        for (i, t) in sig.iter().enumerate() {
            match t.token {
                Token::LParen => depth += 1,
                Token::RParen => { if default_depth == Some(depth) { default_depth = None; } depth = depth.saturating_sub(1); }
                Token::Comma if default_depth == Some(depth) => default_depth = None,
                _ if word(i) == "DEFAULT" => default_depth = Some(depth),
                _ if word(i) == "IN" && default_depth == Some(depth) => return Err(at_token(t, src)),
                _ => {}
            }
        }
    }
    match word(0).as_str() {
        "LISTEN" | "NOTIFY" => {
            colid(&sig, 1, src)?;
        }
        "UNLISTEN" => {
            if !matches!(sig.get(1).map(|t| &t.token), Some(Token::Mul)) {
                colid(&sig, 1, src)?;
            }
        }
        // gram.y: `SAVEPOINT ColId`, `RELEASE [SAVEPOINT] ColId`, `ROLLBACK [WORK|TRANSACTION] TO [SAVEPOINT] ColId`.
        "SAVEPOINT" => {
            colid(&sig, 1, src)?;
        }
        "RELEASE" => {
            let at = if word(1) == "SAVEPOINT" { 2 } else { 1 };
            colid(&sig, at, src)?;
        }
        "ROLLBACK" => {
            let to = if matches!(word(1).as_str(), "WORK" | "TRANSACTION") { 2 } else { 1 };
            if word(to) == "TO" {
                let at = if word(to + 1) == "SAVEPOINT" { to + 2 } else { to + 1 };
                colid(&sig, at, src)?;
            }
        }
        "EXECUTE" => {
            let end = colid(&sig, 1, src)?;
            if matches!(sig.get(end).map(|t| &t.token), Some(Token::Period)) {
                return Err(at_token(sig[end], src));
            }
            if matches!(sig.get(end).map(|t| &t.token), Some(Token::LParen))
                && matches!(sig.get(end + 1).map(|t| &t.token), Some(Token::RParen))
            {
                return Err(at_token(sig[end + 1], src));
            }
        }
        "RESET" => {
            // `RESET TIME ZONE | TRANSACTION ISOLATION LEVEL | SESSION AUTHORIZATION` and `RESET ALL`
            // have their own rules in sqlparser; only `var_name` is checked here.
            let special = matches!(
                (word(1).as_str(), word(2).as_str()),
                ("TIME", "ZONE") | ("TRANSACTION", "ISOLATION") | ("SESSION", "AUTHORIZATION")
            );
            if !special && word(1) != "ALL" {
                let mut end = colid(&sig, 1, src)?;
                while matches!(sig.get(end).map(|t| &t.token), Some(Token::Period)) {
                    end = colid(&sig, end + 1, src)?;
                }
            }
        }
        "CREATE" if word(1) == "SCHEMA" => {
            // `CREATE SCHEMA [IF NOT EXISTS] ColId ...` or `... AUTHORIZATION RoleSpec ...`: a name that is
            // a reserved word (e.g. CURRENT_ROLE, only valid as a role_specification) is a syntax error.
            let start = if word(2) == "IF" && word(3) == "NOT" && word(4) == "EXISTS" { 5 } else { 2 };
            let at_eof = matches!(sig.get(start).map(|t| &t.token), None | Some(Token::EOF));
            if !at_eof && word(start) != "AUTHORIZATION" {
                colid(&sig, start, src)?;
            }
        }
        "CREATE" | "ALTER" | "DROP" if word(1) == "POLICY" => {
            let start = if word(2) == "IF" && word(3) == "EXISTS" { 4 } else { 2 };
            colid(&sig, start, src)?;
        }
        "DEALLOCATE" => {
            let start = if word(1) == "PREPARE" && !matches!(sig.get(2).map(|t| &t.token), Some(Token::EOF)) { 2 } else { 1 };
            if word(start) != "ALL" {
                colid(&sig, start, src)?;
            }
        }
        "SET" => {
            // `SET [SESSION | LOCAL] {SESSION AUTHORIZATION {name | DEFAULT} | ROLE name}` with
            // `name: NonReservedWord_or_Sconst`. `SET role = ..` and `SET role TO ..` are `var_name` forms.
            let scope = usize::from(word(1) == "LOCAL" || (word(1) == "SESSION" && word(2) != "AUTHORIZATION"));
            let (value, default_ok) = match (word(scope + 1).as_str(), word(scope + 2).as_str()) {
                ("SESSION", "AUTHORIZATION") => (scope + 3, true),
                ("ROLE", next) if next != "TO" => (scope + 2, false),
                _ => return Ok(()),
            };
            let ok = match sig.get(value).map(|t| &t.token) {
                Some(Token::Eq) => !default_ok,
                Some(Token::Word(_)) => {
                    let name = word(value).to_ascii_lowercase();
                    (default_ok && name == "default") || !is_reserved(&name)
                }
                Some(Token::SingleQuotedString(_) | Token::EscapedStringLiteral(_) | Token::DollarQuotedString(_) | Token::UnicodeStringLiteral(_)) => true,
                Some(_) => false,
                None => true,
            };
            if !ok {
                return Err(at_token(sig[value], src));
            }
        }
        "ALTER" if word(1) == "SCHEMA" => {
            let end = colid(&sig, 2, src)?;
            let next = word(end);
            if !matches!(next.as_str(), "RENAME" | "OWNER") {
                return Err(at_token(sig[end], src));
            }
        }
        _ => {}
    }
    Ok(())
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
                if let (Some(sign), Some(w)) = (sign, word) {
                    if w.value == "e" || w.value == "E" {
                        end = sign.span.end;
                    }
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
            return Err(match src.pos_of_span(role.span.clone()) {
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
mod tests {
    use crate::parser::parse;
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::tokenizer::Tokenizer;

    /// PG 18 `ProcessCopyOptions` and `transformCopyStmt` errors that sqlparser cannot report itself.
    /// PG error text and position for input that must be rejected.
    fn reject(sql: &str) -> (String, Option<u32>) {
        let e = parse(sql).expect_err(sql);
        assert_eq!(e.sqlstate.code(), "42601", "{sql}");
        (e.message.clone(), e.position)
    }

    /// `cycle` is a plain name outside a CTE, so a SET without DEFAULT after it is not a CYCLE clause. A CYCLE
    /// clause on a CTE body still needs its DEFAULT, and the error is at the token that should have been DEFAULT.
    #[test]
    fn cycle_is_a_clause_only_after_a_cte_body() {
        for sql in [
            "CREATE FUNCTION cycle2(cycle int) RETURNS int LANGUAGE sql SET work_mem TO '4MB' AS 'select 1'",
            "ALTER ROLE cycle IN DATABASE postgres SET work_mem TO '4MB'",
        ] {
            assert!(parse(sql).is_ok(), "{sql}");
        }
        let (_, pos) = reject("WITH RECURSIVE t(n) AS (SELECT 1) CYCLE n SET c TO '4MB' SELECT 1");
        assert_eq!(pos, Some(58));
    }

    /// `CREATE TABLE t AS query`: a WITH inside a parenthesis of the query is a scalar subquery, not a column list.
    #[test]
    fn with_in_a_scalar_subquery_of_create_table_as_is_valid() {
        assert!(parse("CREATE TABLE t AS SELECT (WITH q AS (SELECT 1 AS n) SELECT n FROM q) AS n").is_ok());
    }

    /// `OWNER TO RoleSpec`: `none` is a grammar error (42939, positioned at the name, no DETAIL) however
    /// it is quoted; the unquoted word `user` is a syntax error at its token.
    #[test]
    fn owner_to_rolespec_names() {
        for sql in ["alter table t owner to none", "alter schema s owner to \"none\"", "alter table t owner to NONE"] {
            let e = parse(sql).expect_err(sql);
            assert_eq!(e.sqlstate.code(), "42939", "{sql}");
            assert_eq!(e.message, "role name \"none\" is reserved", "{sql}");
            assert!(e.position.is_some(), "{sql}");
        }
        let e = parse("alter table t owner to user").expect_err("user");
        assert_eq!(e.sqlstate.code(), "42601");
        assert_eq!(e.message, "syntax error at or near \"user\"");
        assert!(parse("alter table t owner to \"user\"").is_ok());
    }

    #[test]
    fn string_after_a_parenthesis_depends_on_what_opened_it() {
        for sql in ["SELECT ((1)) 'a'", "SELECT f((1) 'a')", "SELECT (f(1)) 'a'"] {
            assert_eq!(reject(sql).0, "syntax error at or near \"'a'\"", "{sql}");
        }
        assert!(parse("SELECT varchar((3)) 'a'").is_ok());
        // Linear in the nesting depth: no rescan of the prefix at every `)`.
        let deep = format!("SELECT {}1{}", "(".repeat(100_000), ")".repeat(100_000));
        let src = crate::source::SourceMap::new(&deep);
        let tokens = Tokenizer::new(&PostgreSqlDialect {}, &deep).tokenize_with_location().expect("tokens");
        assert!(super::string_after_operand(&tokens, &src).is_ok());
    }

    #[test]
    fn unquoted_select_as_target_is_syntax_error() {
        assert_eq!(reject("SELECT select FROM t"), ("syntax error at or near \"select\"".into(), Some(8)));
        assert!(parse("SELECT \"select\" FROM t").is_ok());
    }

    #[test]
    fn copy_grammar_errors_match_postgres() {
        assert_eq!(reject("COPY (SELECT 1 AS a) FROM STDIN"), ("syntax error at or near \"FROM\"".into(), Some(22)));
        assert_eq!(
            reject("COPY t TO STDOUT WHERE a > 0"),
            ("WHERE clause not allowed with COPY TO".into(), Some(18))
        );
        // Option names and values are the binder's business (`binder::copy`).
        assert!(parse("COPY t FROM STDIN WITH (nosuch true)").is_ok());
        assert!(parse("COPY t FROM STDIN WITH (format csv, header true)").is_ok());
    }

    #[test]
    fn prepare_rejects_non_preparable_statement() {
        assert_eq!(reject("PREPARE p(text) AS NOTIFY $1"), ("syntax error at or near \"NOTIFY\"".into(), Some(20)));
        assert!(parse("PREPARE p AS SELECT 1").is_ok());
    }

    #[test]
    fn reserved_keyword_channel_is_syntax_error() {
        assert_eq!(reject("SELECT 1 AS x INTO UNION SELECT 2"), ("syntax error at or near \"UNION\"".into(), Some(20)));
        assert!(crate::parser::parse("SELECT 1 AS into INTO t").is_ok());
        for sql in ["INSERT INTO temp SELECT 1", "INSERT INTO unlogged SELECT 1", "INSERT INTO temporary DEFAULT VALUES"] {
            assert!(crate::parser::parse(sql).is_ok(), "{sql}");
        }
        assert_eq!(reject("INSERT INTO table t SELECT 1"), ("syntax error at or near \"table\"".into(), Some(13)));
        assert_eq!(reject("CREATE TEMP MATERIALIZED VIEW m AS SELECT 1"), ("syntax error at or near \"MATERIALIZED\"".into(), Some(13)));
        assert_eq!(reject("LISTEN select"), ("syntax error at or near \"select\"".into(), Some(8)));
        assert_eq!(reject("NOTIFY select"), ("syntax error at or near \"select\"".into(), Some(8)));
        assert_eq!(reject("UNLISTEN select"), ("syntax error at or near \"select\"".into(), Some(10)));
        assert!(parse("LISTEN \"select\"").is_ok());
        assert!(parse("UNLISTEN \"select\"").is_ok());
        assert_eq!(reject("SAVEPOINT select"), ("syntax error at or near \"select\"".into(), Some(11)));
        assert_eq!(reject("RELEASE select"), ("syntax error at or near \"select\"".into(), Some(9)));
        assert_eq!(reject("ROLLBACK WORK TO select"), ("syntax error at or near \"select\"".into(), Some(18)));
        assert!(parse("ROLLBACK TO SAVEPOINT \"select\"").is_ok());
        assert_eq!(reject("SAVEPOINT;"), ("syntax error at or near \";\"".into(), Some(10)));
        assert!(parse("LISTEN virtual").is_ok());
    }

    #[test]
    fn literal_and_empty_channels_are_syntax_errors() {
        assert_eq!(reject("LISTEN 'ch'"), ("syntax error at or near \"'ch'\"".into(), Some(8)));
        assert_eq!(reject("UNLISTEN 'keep_me'"), ("syntax error at or near \"'keep_me'\"".into(), Some(10)));
        assert_eq!(reject("NOTIFY \"\""), ("zero-length delimited identifier at or near \"\"\"\"".into(), Some(8)));
        assert!(parse("UNLISTEN *").is_ok());
    }

    #[test]
    fn execute_empty_parens_is_syntax_error_at_close_paren() {
        assert_eq!(reject("EXECUTE p()"), ("syntax error at or near \")\"".into(), Some(11)));
        assert!(parse("EXECUTE p").is_ok());
        assert!(parse("EXECUTE p(1)").is_ok());
    }

    #[test]
    fn reset_names_are_checked_as_var_name() {
        assert_eq!(reject("RESET 'timezone'"), ("syntax error at or near \"'timezone'\"".into(), Some(7)));
        assert_eq!(reject("RESET extra_float_digits, statement_timeout"), ("syntax error at or near \",\"".into(), Some(25)));
        assert!(parse("RESET ALL").is_ok());
        assert!(parse("RESET search_path").is_ok());
    }

    #[test]
    fn postgres_expression_grammar_boundaries() {
        reject("SELECT lag(x) IGNORE NULLS OVER () FROM t");
        reject("SELECT lag(x) RESPECT NULLS OVER () FROM t");
        reject("SELECT CAST('1' AS interval DAY TO MINUTE(2))");
        reject("SELECT int4[] '{1}'");
        reject("CREATE INDEX ON t (a || b)");
        reject("CREATE INDEX ON t (a::text)");
        reject("CREATE TABLE t(b bool DEFAULT 1 IN (1,2))");
        for sql in ["SELECT lag(x) OVER () FROM t", "SELECT CAST('1' AS interval DAY TO SECOND(2))", "CREATE INDEX ON t ((a || b))", "CREATE INDEX ON t (lower(a))", "CREATE TABLE t(b bool DEFAULT (1 IN (1,2)))"] {
            assert!(parse(sql).is_ok(), "{sql}");
        }
    }

    #[test]
    fn alter_schema_if_exists_is_syntax_error() {
        assert_eq!(reject("ALTER SCHEMA IF EXISTS s RENAME TO t"), ("syntax error at or near \"EXISTS\"".into(), Some(17)));
        assert!(parse("ALTER SCHEMA s RENAME TO t").is_ok());
    }

    #[test]
    fn create_schema_name_must_be_colid() {
        assert_eq!(reject("CREATE SCHEMA CURRENT_ROLE"), ("syntax error at or near \"CURRENT_ROLE\"".into(), Some(15)));
        assert!(parse("CREATE SCHEMA s").is_ok());
        assert!(parse("CREATE SCHEMA IF NOT EXISTS s").is_ok());
        assert!(parse("CREATE SCHEMA AUTHORIZATION CURRENT_ROLE").is_ok());
    }

    #[test]
    fn parameter_junk_and_string_after_operand_are_syntax_errors() {
        assert_eq!(reject("PREPARE p1 AS SELECT $1a"), ("trailing junk after parameter at or near \"$1a\"".into(), Some(22)));
        // The whole identifier run is the bad token, and a parameter number above INT_MAX is rejected by the scanner.
        assert_eq!(reject("SELECT $0_1"), ("trailing junk after parameter at or near \"$0_1\"".into(), Some(8)));
        assert_eq!(reject("SELECT $2147483648"), ("parameter number too large at or near \"$2147483648\"".into(), Some(8)));
        assert_eq!(reject("SELECT 0.0e+a"), ("trailing junk after numeric literal at or near \"0.0e+\"".into(), Some(8)));
        assert_eq!(reject("SELECT 'a' 'b'"), ("syntax error at or near \"'b'\"".into(), Some(12)));
        assert_eq!(reject("SELECT 1 'x'"), ("syntax error at or near \"'x'\"".into(), Some(10)));
        assert_eq!(reject("SELECT ('a') 'b'"), ("syntax error at or near \"'b'\"".into(), Some(14)));
        assert_eq!(reject("SELECT int4[] '{1}'"), ("syntax error at or near \"]\"".into(), Some(13)));
        // A typmod before a string is a typed literal, not a second operand.
        let message = parse("SELECT varchar(3) 'abc'").err().map(|e| e.into_inner().message);
        assert!(!message.is_some_and(|m| m.contains("'abc'")));
        // `DO LANGUAGE 'plpgsql' 'body'` is valid (dostmt_opt_list), so the check must not fire there.
        assert!(parse("DO LANGUAGE 'plpgsql' 'BEGIN END'").is_ok());
    }

    #[test]
    fn numeric_literal_trailing_junk_is_syntax_error() {
        assert_eq!(reject("SELECT 123abc"), ("trailing junk after numeric literal at or near \"123abc\"".into(), Some(8)));
        // PostgreSQL numerology.sql: `realfail2` takes the sign of a bare exponent.
        assert_eq!(reject("SELECT 0.0e+a"), ("trailing junk after numeric literal at or near \"0.0e+\"".into(), Some(8)));
        assert_eq!(reject("SELECT 1b"), ("trailing junk after numeric literal at or near \"1b\"".into(), Some(8)));
        assert_eq!(reject("SELECT 0b0x"), ("trailing junk after numeric literal at or near \"0b0x\"".into(), Some(8)));
        assert_eq!(reject("SELECT 0x0y"), ("trailing junk after numeric literal at or near \"0x0y\"".into(), Some(8)));
        assert_eq!(reject("SELECT 0b"), ("invalid binary integer at or near \"0b\"".into(), Some(8)));
        assert_eq!(reject("SELECT 0o"), ("invalid octal integer at or near \"0o\"".into(), Some(8)));
        assert_eq!(reject("SELECT 0x"), ("invalid hexadecimal integer at or near \"0x\"".into(), Some(8)));
        assert!(parse("SELECT 1 AS abc, 1.5e3, 0 AS b, 1 abc").is_ok());
        assert!(parse("SELECT X'1F', 0x1F").is_ok());
    }
}
