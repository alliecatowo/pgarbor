//! Clause-level and statement-head checks extracted from [`super::check`].
use pgarbor_common::Result;
use sqlparser::tokenizer::{Token, TokenWithSpan};

use super::{at_token, colid, is_reserved};
use crate::source::SourceMap;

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

pub(super) fn check_query_clauses(sig: &[&TokenWithSpan], src: &SourceMap, word: &dyn Fn(usize) -> String) -> Result<()> {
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
    Ok(())
}

pub(super) fn check_ddl_and_cte_clauses(sig: &[&TokenWithSpan], src: &SourceMap, word: &dyn Fn(usize) -> String) -> Result<()> {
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
        if word(i) != "CYCLE" || !cte_cycle_clause(sig, i, word) {
            continue;
        }
        let Some(set) = (i + 2..sig.len()).find(|&k| word(k) == "SET") else { continue };
        if word(set + 2) != "TO" || !matches!(sig[set - 1].token, Token::Word(_)) {
            continue;
        }
        let mut at = set + 3;
        for next in ["DEFAULT", "USING"] {
            let Some(end) = constant_end(sig, at) else {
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
    Ok(())
}

pub(super) fn check_expr_and_index_clauses(sig: &[&TokenWithSpan], src: &SourceMap, word: &dyn Fn(usize) -> String) -> Result<()> {
    // gram.y `CreateMatViewStmt` is `CREATE OptNoLog MATERIALIZED VIEW`: no TEMP, no OR REPLACE.
    if word(0) == "CREATE"
        && let Some(m) = (1..5).find(|&i| word(i) == "MATERIALIZED" && word(i + 1) == "VIEW")
            && (1..m).any(|i| matches!(word(i).as_str(), "TEMP" | "TEMPORARY")) {
                return Err(at_token(sig[m], src));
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
        if let Some(on) = (1..sig.len()).find(|&i| word(i) == "ON")
            && let Some(open) = (on + 1..sig.len()).find(|&i| matches!(sig[i].token, Token::LParen)) {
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
    Ok(())
}

pub(super) fn check_statement_heads(sig: &[&TokenWithSpan], src: &SourceMap, word: &dyn Fn(usize) -> String) -> Result<()> {
    match word(0).as_str() {
        "LISTEN" | "NOTIFY" => {
            colid(sig, 1, src)?;
        }
        "UNLISTEN" => {
            if !matches!(sig.get(1).map(|t| &t.token), Some(Token::Mul)) {
                colid(sig, 1, src)?;
            }
        }
        // gram.y: `SAVEPOINT ColId`, `RELEASE [SAVEPOINT] ColId`, `ROLLBACK [WORK|TRANSACTION] TO [SAVEPOINT] ColId`.
        "SAVEPOINT" => {
            colid(sig, 1, src)?;
        }
        "RELEASE" => {
            let at = if word(1) == "SAVEPOINT" { 2 } else { 1 };
            colid(sig, at, src)?;
        }
        "ROLLBACK" => {
            let to = if matches!(word(1).as_str(), "WORK" | "TRANSACTION") { 2 } else { 1 };
            if word(to) == "TO" {
                let at = if word(to + 1) == "SAVEPOINT" { to + 2 } else { to + 1 };
                colid(sig, at, src)?;
            }
        }
        "EXECUTE" => {
            let end = colid(sig, 1, src)?;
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
                let mut end = colid(sig, 1, src)?;
                while matches!(sig.get(end).map(|t| &t.token), Some(Token::Period)) {
                    end = colid(sig, end + 1, src)?;
                }
            }
        }
        "CREATE" if word(1) == "SCHEMA" => {
            // `CREATE SCHEMA [IF NOT EXISTS] ColId ...` or `... AUTHORIZATION RoleSpec ...`: a name that is
            // a reserved word (e.g. CURRENT_ROLE, only valid as a role_specification) is a syntax error.
            let start = if word(2) == "IF" && word(3) == "NOT" && word(4) == "EXISTS" { 5 } else { 2 };
            let at_eof = matches!(sig.get(start).map(|t| &t.token), None | Some(Token::EOF));
            if !at_eof && word(start) != "AUTHORIZATION" {
                colid(sig, start, src)?;
            }
        }
        "CREATE" | "ALTER" | "DROP" if word(1) == "POLICY" => {
            let start = if word(2) == "IF" && word(3) == "EXISTS" { 4 } else { 2 };
            colid(sig, start, src)?;
        }
        "DEALLOCATE" => {
            let start = if word(1) == "PREPARE" && !matches!(sig.get(2).map(|t| &t.token), Some(Token::EOF)) { 2 } else { 1 };
            if word(start) != "ALL" {
                colid(sig, start, src)?;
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
            let end = colid(sig, 2, src)?;
            let next = word(end);
            if !matches!(next.as_str(), "RENAME" | "OWNER") {
                return Err(at_token(sig[end], src));
            }
        }
        _ => {}
    }
    Ok(())
}
