//! Bare-word helpers, routine keyword rewrites, operator runs, and lexical normalization.

use super::*;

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
pub(super) fn mark_negative_bit_length(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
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
pub(super) fn names_a_type(toks: &[TokenWithSpan], period: usize, close: usize) -> bool {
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
pub(super) fn collation_for_as_function(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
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
pub(super) fn alter_function_parallel_value(toks: &[TokenWithSpan]) -> Result<()> {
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
                if let Some(Token::Word(w)) = sig.get(i + 1)
                    && w.quote_style.is_none()
                        && !matches!(w.value.to_ascii_uppercase().as_str(), "SAFE" | "RESTRICTED" | "UNSAFE")
                    {
                        return Err(PgError::new(
                            pgarbor_common::SqlState::SYNTAX_ERROR,
                            "parameter \"parallel\" must be SAFE, RESTRICTED, or UNSAFE",
                        ));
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
pub(super) fn alter_procedure_as_function(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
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
pub(super) fn create_procedure_as_function(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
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
pub(super) fn quoted_language_as_identifier(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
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
pub(super) fn begin_atomic_body(toks: &[TokenWithSpan]) -> Option<usize> {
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
pub(super) fn drop_routine_as_function(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut out = toks.to_vec();
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    if let [a, b, ..] = sig.as_slice()
        && bare_word(&toks[*a].token).as_deref() == Some("DROP") && bare_word(&toks[*b].token).as_deref() == Some("ROUTINE") {
            out[*b] = TokenWithSpan::new(Token::make_keyword("FUNCTION"), toks[*b].span);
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
pub(super) fn merge_operator_names(toks: Vec<TokenWithSpan>, src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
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
pub(super) fn operator_symbol(t: &TokenWithSpan, src: &SourceMap) -> bool {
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
pub(super) fn operator_name_follows(out: &[TokenWithSpan]) -> bool {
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
pub(super) fn not_before_exists(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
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
pub(super) fn in_parens(toks: Vec<TokenWithSpan>, groups: &[(usize, usize)]) -> Vec<TokenWithSpan> {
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
pub(super) fn grouping_elements_in_parens(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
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
pub(super) fn values_subqueries(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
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
pub(super) fn set_role_as_parameter(mut toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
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
pub(super) fn spell_operator_runs(toks: Vec<TokenWithSpan>, src: &SourceMap) -> Result<Vec<TokenWithSpan>> {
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
pub(super) fn pg_operator_pieces(run: &str) -> Vec<(usize, usize)> {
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
pub(super) fn shift(loc: sqlparser::tokenizer::Location, bytes: usize) -> sqlparser::tokenizer::Location {
    sqlparser::tokenizer::Location { line: loc.line, column: loc.column + bytes as u64 }
}

/// The token sqlparser produces for an operator spelled alone, when it is a single token.
pub(super) fn single_operator_token(piece: &str) -> Option<Token> {
    let dialect = PostgreSqlDialect {};
    let toks = Tokenizer::new(&dialect, piece).tokenize().ok()?;
    match toks.as_slice() {
        [t] if *t != Token::Spaceship => Some(t.clone()),
        _ => None,
    }
}
