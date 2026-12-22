//! Token-level checks of PostgreSQL 18's expression and select-list grammar (`gram.y`) that `sqlparser`
//! does not make: argument counts of the function-like keywords, non-associative comparison operators,
//! an empty `DISTINCT` list, and array constructors that mix nested lists with plain elements.
//!
//! Every check reports the token at which bison stops and only rejects input PostgreSQL rejects.
use pgarbor_common::Result;
use sqlparser::tokenizer::{Token, TokenWithSpan};

use crate::source::SourceMap;
use crate::strict_check::is_reserved;
use crate::syntax_error::token_problem;

/// Run the checks for one query or DML statement (`toks` ends with `Token::EOF`).
pub fn check(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
    let sig: Vec<&TokenWithSpan> = toks.iter().filter(|t| !matches!(t.token, Token::Whitespace(_))).collect();
    let words: Vec<String> = sig.iter().map(|t| unquoted_word(&t.token)).collect();
    // Matched once for all the checks: a scan per clause is quadratic in nested queries.
    let partners = bracket_partners(&sig);
    let from_items = from_list_items(&sig, &words);
    let stops = [
        keyword_call_arity(&sig, &words, &partners, &from_items),
        empty_distinct(&sig, &words, &partners),
        chained_comparison(&sig, &words),
        mixed_array_levels(&sig, &words, &partners),
        second_slice_colon(&sig),
        type_keyword_call(&sig, &words, &partners),
        keyword_argument_name(&sig, &words),
        xmlexists_comma(&sig, &words),
    ];
    // Bison stops at the first offending token of the statement.
    match stops.into_iter().flatten().min() {
        Some(i) => Err(token_problem(sig[i], src)),
        None => Ok(()),
    }
}

/// A subscript has at most one colon (`indirection_el`), so `a[:2:]` stops at the second one.
fn second_slice_colon(sig: &[&TokenWithSpan]) -> Option<usize> {
    // For each open bracket: is it `[`, and has it had a colon.
    let mut levels: Vec<(bool, bool)> = Vec::new();
    for (i, t) in sig.iter().enumerate() {
        match t.token {
            Token::LBracket => levels.push((true, false)),
            Token::LParen | Token::LBrace => levels.push((false, false)),
            Token::RBracket | Token::RParen | Token::RBrace => {
                levels.pop();
            }
            Token::Colon => {
                if let Some((true, seen)) = levels.last_mut() {
                    if *seen {
                        return Some(i);
                    }
                    *seen = true;
                }
            }
            _ => {}
        }
    }
    None
}

/// A type keyword cannot name a function: in an expression `numeric(..)` can only be a type with its
/// modifiers before a string constant (`ConstTypename Sconst`), and `int(` not even that.
fn type_keyword_call(sig: &[&TokenWithSpan], words: &[String], partners: &[Option<usize>]) -> Option<usize> {
    // A PREPARE lists bare types between parentheses.
    if words.first().is_some_and(|w| w == "prepare") {
        return None;
    }
    (1..sig.len().saturating_sub(1)).find_map(|i| {
        let modifiers = match words[i].as_str() {
            "numeric" | "decimal" | "dec" | "float" | "varchar" | "char" | "character" | "bit" | "nchar" => true,
            "int" | "integer" | "smallint" | "bigint" | "boolean" | "real" => false,
            _ => return None,
        };
        // Only after a token that must be followed by an expression: elsewhere a type name is legal.
        let starts_expression = matches!(
            words[i - 1].as_str(),
            "select" | "where" | "and" | "or" | "not" | "on" | "having" | "when" | "then" | "else" | "by"
        ) || matches!(
            sig[i - 1].token,
            Token::LParen
                | Token::Comma
                | Token::Eq
                | Token::Neq
                | Token::Lt
                | Token::Gt
                | Token::LtEq
                | Token::GtEq
                | Token::Plus
                | Token::Minus
                | Token::Mul
                | Token::Div
                | Token::Mod
                | Token::StringConcat
        );
        if !starts_expression || !matches!(sig[i + 1].token, Token::LParen) {
            return None;
        }
        if !modifiers {
            return Some(i + 1);
        }
        let after = partners[i + 1]? + 1;
        let next = sig.get(after)?;
        let constant = matches!(
            next.token,
            Token::SingleQuotedString(_) | Token::EscapedStringLiteral(_) | Token::DollarQuotedString(_) | Token::UnicodeStringLiteral(_)
        );
        (!constant).then_some(after)
    })
}

/// A named argument's name is a `type_function_name`: neither a reserved nor a `col_name_keyword`.
fn keyword_argument_name(sig: &[&TokenWithSpan], words: &[String]) -> Option<usize> {
    (2..sig.len()).find(|&i| {
        matches!(sig[i].token, Token::RArrow | Token::Assignment)
            && matches!(sig[i - 2].token, Token::LParen | Token::Comma)
            && (is_reserved(&words[i - 1]) || COL_NAME_KEYWORDS.contains(&words[i - 1].as_str()))
    })
}

/// `XMLEXISTS (c_expr xmlexists_argument)` has no top-level comma.
fn xmlexists_comma(sig: &[&TokenWithSpan], words: &[String]) -> Option<usize> {
    (1..sig.len()).filter(|&i| words[i - 1] == "xmlexists" && opens_keyword_call(sig, i)).find_map(|open| {
        let mut depth = 0usize;
        for (i, t) in sig.iter().enumerate().skip(open) {
            match t.token {
                Token::LParen | Token::LBracket => depth += 1,
                Token::RParen | Token::RBracket => {
                    depth = depth.checked_sub(1)?;
                    if depth == 0 {
                        return None;
                    }
                }
                Token::Comma if depth == 1 => return Some(i),
                _ => {}
            }
        }
        None
    })
}

/// PostgreSQL 18's `col_name_keyword`.
const COL_NAME_KEYWORDS: &[&str] = &[
    "between", "bigint", "bit", "boolean", "char", "character", "coalesce", "dec", "decimal", "exists", "extract",
    "float", "greatest", "grouping", "inout", "int", "integer", "interval", "json", "json_array", "json_arrayagg",
    "json_exists", "json_object", "json_objectagg", "json_query", "json_scalar", "json_serialize", "json_table",
    "json_value", "least", "merge_action", "national", "nchar", "none", "normalize", "nullif", "numeric", "out",
    "overlay", "position", "precision", "real", "row", "setof", "smallint", "substring", "time", "timestamp",
    "treat", "trim", "values", "varchar", "xmlattributes", "xmlconcat", "xmlelement", "xmlexists", "xmlforest",
    "xmlnamespaces", "xmlparse", "xmlpi", "xmlroot", "xmlserialize", "xmltable",
];

fn unquoted_word(t: &Token) -> String {
    match t {
        Token::Word(w) if w.quote_style.is_none() => w.value.to_ascii_lowercase(),
        _ => String::new(),
    }
}

/// Is `sig[i]` the start of a call of the keyword at `i - 1` (`COALESCE (`, not `s.coalesce (`)?
fn opens_keyword_call(sig: &[&TokenWithSpan], i: usize) -> bool {
    matches!(sig[i].token, Token::LParen) && !(i >= 2 && matches!(sig[i - 2].token, Token::Period))
}

/// `COALESCE`, `GREATEST` and `LEAST` take a non-empty `expr_list`; `NULLIF` takes exactly two arguments.
/// One pass over the statement, so that nested calls stay linear; the stop is the first one bison meets.
fn keyword_call_arity(
    sig: &[&TokenWithSpan],
    words: &[String],
    partners: &[Option<usize>],
    from_items: &[bool],
) -> Option<usize> {
    // For each open bracket: the `NULLIF` call it opens and the commas of its argument list so far.
    let mut levels: Vec<Option<(usize, usize)>> = Vec::new();
    for (i, t) in sig.iter().enumerate() {
        // The call whose argument list this token makes invalid.
        let wrong = match t.token {
            Token::LParen | Token::LBracket => {
                let name = if i > 0 && opens_keyword_call(sig, i) { words[i - 1].as_str() } else { "" };
                levels.push((name == "nullif").then_some((i, 0)));
                let empty = matches!(sig.get(i + 1).map(|t| &t.token), Some(Token::RParen));
                (empty && matches!(name, "coalesce" | "greatest" | "least" | "nullif")).then_some((i, i + 1))
            }
            Token::RParen | Token::RBracket => match levels.pop().flatten() {
                Some((open, 0)) => Some((open, i)),
                _ => None,
            },
            Token::Comma => match levels.last_mut() {
                Some(Some((open, commas))) => {
                    *commas += 1;
                    (*commas == 2).then_some((*open, i))
                }
                _ => None,
            },
            _ => None,
        };
        if let Some((open, stop)) = wrong {
            if !names_statement(sig, words, open) && !names_relation(sig, words, partners, from_items, open) {
                return Some(stop);
            }
        }
    }
    None
}

/// For each bracket of `sig`, the index of the one that matches it.
fn bracket_partners(sig: &[&TokenWithSpan]) -> Vec<Option<usize>> {
    let mut partners = vec![None; sig.len()];
    let mut open = Vec::new();
    for (i, t) in sig.iter().enumerate() {
        match t.token {
            Token::LParen | Token::LBracket => open.push(i),
            Token::RParen | Token::RBracket => {
                if let Some(o) = open.pop() {
                    partners[o] = Some(i);
                    partners[i] = Some(o);
                }
            }
            _ => {}
        }
    }
    partners
}

/// Is the word before the `(` at `open` a prepared statement's name, in `PREPARE name (types) AS ..` or
/// `EXPLAIN .. EXECUTE name (params)`? An empty list is a syntax error in both.
fn names_statement(sig: &[&TokenWithSpan], words: &[String], open: usize) -> bool {
    if matches!(sig.get(open + 1).map(|t| &t.token), Some(Token::RParen)) {
        return false;
    }
    (open == 2 && words[0] == "prepare") || (open >= 2 && words[0] == "explain" && words[open - 2] == "execute")
}

/// Is the word before the `(` at `open` the name of a CTE, table or alias that has a column list,
/// rather than a keyword call? These names are `ColId`s, which these keywords are.
fn names_relation(
    sig: &[&TokenWithSpan],
    words: &[String],
    partners: &[Option<usize>],
    from_items: &[bool],
    open: usize,
) -> bool {
    // `WITH name (columns) AS [[NOT] MATERIALIZED] (`
    if let Some(close) = partners[open] {
        let body = |i: usize| matches!(sig.get(i).map(|t| &t.token), Some(Token::LParen))
            || words.get(i).is_some_and(|w| w == "materialized" || w == "not");
        if words.get(close + 1).is_some_and(|w| w == "as") && body(close + 2) {
            return true;
        }
    }
    let Some(mut before) = open.checked_sub(2) else { return false };
    if matches!(words[before].as_str(), "as" | "into") {
        return true;
    }
    // `function(..) WITH ORDINALITY name (columns)`.
    if words[before] == "ordinality" && before >= 2 && words[before - 1] == "with" && matches!(sig[before - 2].token, Token::RParen) {
        return true;
    }
    // An alias without `AS` follows a `)`; the only call that can is one after `DISTINCT ON (..)`.
    if matches!(sig[before].token, Token::RParen) {
        return !partners[before].is_some_and(|o| o >= 2 && words[o - 1] == "on" && words[o - 2] == "distinct");
    }
    // Or it follows a table name, itself after a word that introduces a table. The name may carry
    // the inheritance marker: `name * alias (columns)`.
    let starred = matches!(sig[before].token, Token::Mul) && before > 0;
    if starred {
        before -= 1;
    }
    // After a period any word is a name (`ColLabel`), reserved or not: `s.where`.
    let is_name = |i: usize| {
        let qualified = i > 0 && matches!(sig[i - 1].token, Token::Period);
        matches!(&sig[i].token, Token::Word(w) if qualified || w.quote_style.is_some() || !is_reserved(&words[i]))
    };
    if !is_name(before) {
        return false;
    }
    while before >= 2 && matches!(sig[before - 1].token, Token::Period) {
        before -= 2;
    }
    before.checked_sub(1).is_some_and(|i| {
        if starred {
            return from_items[i];
        }
        matches!(words[i].as_str(), "from" | "join" | "only" | "using" | "update") || matches!(sig[i].token, Token::Comma)
    })
}

/// For each word or `,` of `sig`: does it introduce an item of a query's FROM (or DELETE/MERGE USING)
/// list? Before `name *` this is what tells an inheritance marker from a multiplication.
/// One forward pass: looking back from every alias is quadratic in a long list.
fn from_list_items(sig: &[&TokenWithSpan], words: &[String]) -> Vec<bool> {
    // What the clause read so far says at each parenthesis level: `from` is the answer for a `FROM`
    // or `USING` still to come, `here` the answer for a `,` at this point.
    #[derive(Clone, Copy, Default)]
    struct Clause {
        here: bool,
        from: bool,
    }
    let mut clause = Clause::default();
    let mut outer = Vec::new();
    let mut items = Vec::with_capacity(sig.len());
    for (i, t) in sig.iter().enumerate() {
        match (&t.token, words[i].as_str()) {
            // A function's own FROM, as in `trim(x FROM y)`, has no query before it.
            (Token::LParen, _) => outer.push(std::mem::take(&mut clause)),
            // A bracketed group does not change the clause it is in.
            (Token::RParen, _) => clause = outer.pop().unwrap_or_default(),
            (Token::SemiColon, _) => clause = Clause::default(),
            (_, "from") if i > 0 && words[i - 1] == "distinct" => {}
            // Part of a qualified name (`s.set`, `s.select`), not the start of a clause.
            _ if i > 0 && matches!(sig[i - 1].token, Token::Period) => {}
            (_, "from" | "using") => clause.here = clause.from,
            (_, "select") => clause = Clause { here: false, from: true },
            (_, "delete" | "update" | "merge") => clause.from = true,
            (_, "where" | "having" | "returning") => clause.here = false,
            // `BY` is unreserved, so a table or alias may have the name. `SET` and `VALUES` may too, and
            // need no case: no comma of their lists is followed by `name * alias`.
            (_, "by") if i > 0 && matches!(words[i - 1].as_str(), "order" | "group") => clause.here = false,
            _ => {}
        }
        items.push(words[i] == "join" || (clause.here && (matches!(words[i].as_str(), "from" | "using") || matches!(t.token, Token::Comma))));
    }
    items
}

/// `SELECT DISTINCT [ON (..)]` needs a target list (unlike a plain `SELECT`, whose list may be empty).
fn empty_distinct(sig: &[&TokenWithSpan], words: &[String], partners: &[Option<usize>]) -> Option<usize> {
    for i in 1..sig.len() {
        if words[i] != "distinct" || words[i - 1] != "select" {
            continue;
        }
        let mut next = i + 1;
        if words.get(next).is_some_and(|w| w == "on") && matches!(sig.get(next + 1).map(|t| &t.token), Some(Token::LParen)) {
            next = partners[next + 1]? + 1;
        }
        let ends_list = match sig.get(next).map(|t| &t.token) {
            Some(Token::EOF | Token::RParen) => true,
            Some(Token::Word(_)) => matches!(
                words[next].as_str(),
                "from" | "where" | "group" | "having" | "window" | "union" | "intersect" | "except" | "order" | "limit"
                    | "offset" | "fetch" | "for" | "into"
            ),
            _ => false,
        };
        if ends_list {
            return Some(next);
        }
    }
    None
}

/// Comparison state of one parenthesis level.
#[derive(Default)]
struct Level {
    /// A comparison operator is still open: the expression to its right has not ended.
    compared: bool,
    /// Inside a `SET` list, before the `=` that assigns (not compares).
    assigning: bool,
    /// Inside a `SET` list.
    set_list: bool,
    /// `CASE` expressions still open: their `WHEN` does not start a clause.
    cases: u32,
}

/// `%nonassoc '<' '>' '=' LESS_EQUALS GREATER_EQUALS NOT_EQUALS`: `a < b < c` stops at the second one.
fn chained_comparison(sig: &[&TokenWithSpan], words: &[String]) -> Option<usize> {
    let mut levels = vec![Level::default()];
    for (i, t) in sig.iter().enumerate() {
        match t.token {
            Token::LParen | Token::LBracket => levels.push(Level::default()),
            Token::RParen | Token::RBracket => {
                levels.pop();
                if levels.is_empty() {
                    return None;
                }
            }
            _ => {
                let level = levels.last_mut()?;
                match t.token {
                    Token::Comma => {
                        level.compared = false;
                        level.assigning = level.set_list;
                    }
                    // `key : value` of a JSON constructor separates two expressions.
                    Token::Colon => level.compared = false,
                    Token::Eq if level.assigning => level.assigning = false,
                    Token::Eq | Token::Lt | Token::Gt | Token::LtEq | Token::GtEq | Token::Neq => {
                        if level.compared {
                            return Some(i);
                        }
                        level.compared = true;
                    }
                    // Any other reserved word ends the operand or binds looser than a comparison.
                    Token::Word(_) if is_reserved(&words[i]) || words[i] == "set" || words[i] == "is" => {
                        let previous = i.checked_sub(1).map(|p| words[p].as_str());
                        // `t.where` and `AS set` are names: they neither start nor end anything.
                        if previous == Some("as") || i > 0 && sig[i - 1].token == Token::Period {
                            continue;
                        }
                        let starts_clause = match words[i].as_str() {
                            "where" | "returning" => true,
                            // `IS [NOT] DISTINCT FROM` is an operator, not a FROM clause.
                            "from" => previous != Some("distinct"),
                            "when" => level.cases == 0,
                            _ => false,
                        };
                        if words[i] == "set" {
                            *level = Level { assigning: true, set_list: true, ..Level::default() };
                        } else if starts_clause {
                            *level = Level::default();
                        } else {
                            level.compared = false;
                            match words[i].as_str() {
                                "case" => level.cases += 1,
                                "end" => level.cases = level.cases.saturating_sub(1),
                                _ => {}
                            }
                        }
                    }
                    Token::SemiColon => *level = Level::default(),
                    _ => {}
                }
            }
        }
    }
    None
}

/// `array_expr: '[' expr_list ']' | '[' array_expr_list ']'`: the elements of one bracket level of an
/// `ARRAY[..]` constructor are either all nested lists or all expressions.
fn mixed_array_levels(sig: &[&TokenWithSpan], words: &[String], partners: &[Option<usize>]) -> Option<usize> {
    (1..sig.len())
        .filter(|&i| words[i - 1] == "array" && matches!(sig[i].token, Token::LBracket))
        .find_map(|open| mixed_array_level(sig, partners, open))
}

fn mixed_array_level(sig: &[&TokenWithSpan], closes: &[Option<usize>], open: usize) -> Option<usize> {
    let is_list = |i: usize| matches!(sig.get(i).map(|t| &t.token), Some(Token::LBracket));
    let mut pending = vec![(open + 1, closes[open]?, is_list(open + 1))];
    while let Some((mut i, end, nested)) = pending.pop() {
        while i < end {
            if is_list(i) != nested {
                return Some(i);
            }
            let nested_open = nested.then_some(i);
            while i < end && !matches!(sig[i].token, Token::Comma) {
                i = if matches!(sig[i].token, Token::LParen | Token::LBracket) {
                    closes[i]? + 1
                } else {
                    i + 1
                };
            }
            i += 1;
            if let Some(child) = nested_open {
                // Depth-first ordering matches the first syntax error PG would find.
                pending.push((i, end, nested));
                pending.push((child + 1, closes[child]?, is_list(child + 1)));
                break;
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use crate::parser::parse;

    fn stops_at(sql: &str, token: &str, pos: u32) {
        let e = parse(sql).expect_err(sql);
        assert_eq!(e.message, format!("syntax error at or near \"{token}\""), "{sql}");
        assert_eq!(e.position, Some(pos), "{sql}");
    }

    fn accepts(sql: &str) {
        if let Err(e) = parse(sql) {
            panic!("{sql}: {e:?}");
        }
    }

    #[test]
    fn keyword_calls_check_their_argument_count() {
        stops_at("SELECT COALESCE() AS x", ")", 17);
        stops_at("SELECT least ( )", ")", 16);
        stops_at("SELECT NULLIF(1)", ")", 16);
        stops_at("SELECT NULLIF(f(1, 2), ARRAY[1, 2], 3)", ",", 35);
        accepts("SELECT NULLIF(f(1, 2), 3), coalesce(1), s.least()");
        accepts("INSERT INTO nullif(a) VALUES (1)");
    }

    #[test]
    fn nested_keyword_calls_stop_at_the_first_offending_token() {
        stops_at("SELECT NULLIF(NULLIF(1), 2, 3)", ")", 23);
        stops_at("SELECT NULLIF(NULLIF(1, 2, 3))", ",", 26);
        stops_at("SELECT NULLIF(1, NULLIF(1), 3)", ")", 26);
        stops_at("SELECT coalesce(nullif(1, 2, 3), greatest())", ",", 28);
        accepts("SELECT NULLIF(NULLIF(NULLIF(1, 2), (3, 4)), ARRAY[NULLIF(5, 6), 7])");
    }

    #[test]
    fn column_lists_of_names_spelled_nullif_are_not_calls() {
        for sql in [
            "WITH nullif(x) AS (VALUES (1)) SELECT x FROM nullif",
            "WITH RECURSIVE nullif(x) AS (SELECT 1) SELECT x FROM nullif",
            "WITH a AS (SELECT 1), nullif(x) AS MATERIALIZED (VALUES (1)) SELECT x FROM nullif",
            "WITH nullif(x, y, z) AS NOT MATERIALIZED (VALUES (1, 2, 3)) SELECT x FROM nullif",
            "SELECT * FROM (VALUES (1)) AS nullif(x)",
            "SELECT * FROM (VALUES (1)) nullif(x)",
            "SELECT * FROM t nullif(x)",
            "SELECT * FROM s.t nullif(x)",
            "SELECT * FROM s.where nullif(x)",
            "SELECT * FROM s . select nullif(x)",
            "SELECT * FROM d.s.where nullif(x)",
            "SELECT * FROM u, s.where * nullif(x)",
            "SELECT * FROM t * nullif(x)",
            "SELECT * FROM s.t * nullif(x)",
            "SELECT * FROM u *, t * nullif(x)",
            "SELECT * FROM s.set, t * nullif(x)",
            "SELECT * FROM s.where, t * nullif(x)",
            "SELECT * FROM s.select, t * nullif(x)",
            "SELECT * FROM set, t * nullif(x)",
            "SELECT * FROM by, t * nullif(x)",
            "SELECT * FROM values, t * nullif(x)",
            "SELECT * FROM u JOIN t * nullif(x) ON true",
            "SELECT a, b FROM u JOIN v ON u.a = v.a, t * nullif(x)",
            "UPDATE u SET a = 1 FROM v, t * nullif(x)",
            "DELETE FROM u USING t * nullif(x)",
            "SELECT * FROM u, ONLY t nullif(x)",
            "SELECT * FROM u JOIN \"T\" nullif(x) ON true",
            "SELECT * FROM generate_series(1, 2) WITH ORDINALITY nullif(n)",
            "SELECT * FROM ROWS FROM (generate_series(1, 2)) WITH ORDINALITY nullif(n)",
        ] {
            accepts(sql);
        }
        stops_at("SELECT DISTINCT ON (a) nullif(x) FROM t", ")", 32);
        stops_at("SELECT a FROM t ORDER BY nullif(x)", ")", 34);
        stops_at("SELECT * FROM nullif(1)", ")", 23);
        for sql in [
            "SELECT a * nullif(x)",
            "SELECT 1, a * nullif(x) FROM t",
            "SELECT a IS DISTINCT FROM b * nullif(x)",
            "SELECT 1, a IS DISTINCT FROM b, c * nullif(x)",
            "SELECT trim(both 'a' FROM b * nullif(x))",
            "SELECT * FROM t WHERE a IN (1, b * nullif(x))",
            "SELECT * FROM t ORDER BY a, b * nullif(x)",
            "SELECT * FROM t GROUP BY a, b * nullif(x)",
            "INSERT INTO t SELECT * FROM s ON CONFLICT (a) DO UPDATE SET a = 1, b = c * nullif(x)",
        ] {
            assert!(parse(sql).is_err(), "{sql}");
        }
        stops_at("WITH c AS (SELECT nullif(x)) SELECT 1", ")", 27);
        stops_at("SELECT * FROM generate_series(1, 2) WITH ORDINALITY coalesce()", ")", 62);
    }

    #[test]
    fn comparisons_do_not_associate() {
        stops_at("SELECT 1 < 2 < 3", "<", 14);
        stops_at("SELECT * FROM t WHERE a = b + 1 <> c", "<>", 33);
        stops_at("UPDATE t SET a = b = c = d", "=", 24);
        accepts("SELECT (1 < 2) < true, a = b, c = d, 1 < 2 IS TRUE = b");
        accepts("SELECT 1 BETWEEN 0 AND 2 < true, a = ANY (x) = true, a = b OR c = d AND e = f");
        accepts("UPDATE t SET a = b = c, d = e = f WHERE a = b RETURNING a = b");
        accepts("UPDATE t SET a = b AND c, d = e = f");
        accepts("INSERT INTO t VALUES (1) ON CONFLICT (a) WHERE a = 1 DO UPDATE SET a = 1 = 1, b = 2 WHERE t.a = 3");
        accepts("SELECT CASE WHEN a = b THEN c = d ELSE e = f END FROM t JOIN u ON a = b JOIN v ON c = d");
        accepts("UPDATE t SET a = CASE WHEN true THEN 1 ELSE 0 END, b = 1 = 1");
        accepts("UPDATE t SET a = CASE x WHEN 1 THEN CASE WHEN y THEN 2 END WHEN t.end THEN 3 END, b = 1 = 1");
        accepts("UPDATE t SET a = x IS DISTINCT FROM y, b = 1 = 1, c = x IS NOT DISTINCT FROM y, d = 1 = 1");
        accepts("MERGE INTO t USING s ON t.a = s.a WHEN MATCHED THEN UPDATE SET a = 1, b = 2 WHEN NOT MATCHED AND s.a = 1 THEN DO NOTHING");
        stops_at("UPDATE t SET a = CASE WHEN true THEN 1 END, b = c = d = e", "=", 55);
    }

    #[test]
    fn keywords_used_as_names_keep_the_comparison_state() {
        accepts("UPDATE t SET a = t.where, b = 1 = 1");
        accepts("UPDATE t SET a = t.returning, b = 1 = 1");
        stops_at("SELECT a < t.where < 1 FROM t", "<", 20);
        stops_at("SELECT a < t.set < 1 FROM t", "<", 18);
        stops_at("SELECT a < t.and < 1 FROM t", "<", 18);
        stops_at("SELECT a = t.set, b = 1 = 1 FROM t", "=", 25);
        stops_at("SELECT a < 1 AS and < 2 FROM t", "<", 21);
    }

    #[test]
    fn a_colon_separates_comparison_operands() {
        accepts("SELECT JSON_OBJECT(1 = 1 : 2 = 2), JSON_OBJECTAGG(a < b : c > d) FROM t");
        stops_at("SELECT JSON_OBJECT(1 = 1 : 2 = 2 = 3)", "=", 34);
        stops_at("SELECT JSON_OBJECT(1 < 2 < 3 : 2)", "<", 26);
    }

    #[test]
    fn distinct_needs_a_target_list() {
        stops_at("SELECT DISTINCT FROM t", "FROM", 17);
        stops_at("SELECT DISTINCT ON (a) FROM t", "FROM", 24);
        accepts("SELECT DISTINCT ON (a) * FROM t");
        accepts("SELECT FROM t");
    }

    #[test]
    fn deep_distinct_on_precheck_matches_brackets_once() {
        use sqlparser::{dialect::PostgreSqlDialect, tokenizer::Tokenizer};
        // A scan for the closing bracket at every level takes minutes at this depth.
        let depth = 100_000;
        let sql = format!("{}1{}", "SELECT DISTINCT ON ((".repeat(depth), ")) 1".repeat(depth));
        let toks = Tokenizer::new(&PostgreSqlDialect {}, &sql)
            .tokenize_with_location().expect("tokenize");
        let started = std::time::Instant::now();
        assert!(super::check(&toks, &crate::source::SourceMap::new(&sql)).is_ok());
        assert!(started.elapsed() < std::time::Duration::from_secs(60), "{:?}", started.elapsed());
    }

    #[test]
    fn long_from_list_precheck_classifies_aliases_in_one_pass() {
        use sqlparser::{dialect::PostgreSqlDialect, tokenizer::Tokenizer};
        // A scan back to the SELECT for every alias takes minutes at this length.
        let sql = format!("SELECT * FROM {}t * nullif(a)", "t * nullif(a), ".repeat(100_000));
        let toks = Tokenizer::new(&PostgreSqlDialect {}, &sql)
            .tokenize_with_location().expect("tokenize");
        let started = std::time::Instant::now();
        assert!(super::check(&toks, &crate::source::SourceMap::new(&sql)).is_ok());
        assert!(started.elapsed() < std::time::Duration::from_secs(60), "{:?}", started.elapsed());
    }

    #[test]
    fn deep_array_precheck_uses_an_explicit_stack() {
        use sqlparser::{dialect::PostgreSqlDialect, tokenizer::Tokenizer};
        let sql = format!("SELECT ARRAY{}1{}", "[".repeat(20_000), "]".repeat(20_000));
        let toks = Tokenizer::new(&PostgreSqlDialect {}, &sql)
            .tokenize_with_location().expect("tokenize");
        assert!(super::check(&toks, &crate::source::SourceMap::new(&sql)).is_ok());
    }

    #[test]
    fn array_levels_do_not_mix() {
        stops_at("SELECT ARRAY[[1,2],3]", "3", 20);
        stops_at("SELECT ARRAY[1,[2]]", "[", 16);
        accepts("SELECT ARRAY[[1,2],[a[1],f(x[2], 3)]], ARRAY[]::int[], ARRAY[a[1], ARRAY[2]]");
    }
}
