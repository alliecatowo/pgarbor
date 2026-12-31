//! `SET` / `RESET` routine attribute clauses and SQL-standard routine bodies
//! (`RETURN expr`, `BEGIN ATOMIC ... END`) for `parser_routine`.
use sqlparser::ast::{Query, SelectItem, SetExpr, Statement};
use sqlparser::tokenizer::{Span, Word};

use super::*;
use crate::extra_stmt::{RoutineBody, RoutineSetting, RoutineStmt};
use crate::parser::{stage_statement, Parsed};

/// An identifier or keyword as PostgreSQL folds it.
fn folded(id: &Ident) -> String {
    if id.quote_style.is_some() { id.value.clone() } else { id.value.to_ascii_lowercase() }
}

/// gram.y `var_name`.
fn var_name(cx: &mut Cx<'_>) -> Result<String> {
    let mut name = folded(&cx.ident()?);
    while cx.token(&Token::Period) {
        name.push('.');
        name.push_str(&folded(&cx.ident()?));
    }
    Ok(name)
}

/// gram.y `NonReservedWord_or_Sconst`.
fn word_or_string(cx: &mut Cx<'_>) -> Result<String> {
    match cx.string_const() {
        Some(s) => Ok(s),
        None => Ok(folded(&cx.ident()?)),
    }
}

/// gram.y `var_value`: a word, a string or a signed number.
fn var_value(cx: &mut Cx<'_>) -> Result<String> {
    match cx.peek().token {
        Token::Number(..) | Token::Plus | Token::Minus => {
            let text = cx.numeric()?;
            Ok(text.strip_prefix('+').map(str::to_string).unwrap_or(text))
        }
        _ => word_or_string(cx),
    }
}

/// gram.y `set_rest_more`, after `SET`.
pub(in crate::parser_extra) fn set_clause(cx: &mut Cx<'_>) -> Result<RoutineSetting> {
    let one = |name: &str, value: String| RoutineSetting::Set { name: name.to_string(), values: vec![value] };
    let first = cx.peek();
    let next = cx.p.peek_nth_token(1);
    if is_word(&first, "TIME") && is_word(&next, "ZONE") {
        cx.expect_word("TIME")?;
        cx.expect_word("ZONE")?;
        if cx.word("DEFAULT") || cx.word("LOCAL") {
            return Ok(RoutineSetting::Reset { name: "timezone".to_string() });
        }
        if cx.word("INTERVAL") {
            let (value, clamped) = timezone_interval(cx)?;
            return Ok(match clamped {
                Some(precision) => RoutineSetting::SetClampedInterval {
                    name: "timezone".to_string(),
                    values: vec![value],
                    precision,
                },
                None => one("timezone", value),
            });
        }
        return Ok(one("timezone", var_value(cx)?));
    }
    if is_word(&first, "SCHEMA") && is_string(&next) {
        cx.expect_word("SCHEMA")?;
        return Ok(one("search_path", word_or_string(cx)?));
    }
    if is_word(&first, "NAMES") && !starts_assignment(&next) {
        cx.expect_word("NAMES")?;
        if cx.word("DEFAULT") || !is_string(&cx.peek()) {
            return Ok(RoutineSetting::Reset { name: "client_encoding".to_string() });
        }
        return Ok(one("client_encoding", word_or_string(cx)?));
    }
    if is_word(&first, "ROLE") && !starts_assignment(&next) {
        cx.expect_word("ROLE")?;
        return Ok(one("role", word_or_string(cx)?));
    }
    if is_word(&first, "SESSION") && is_word(&next, "AUTHORIZATION") {
        cx.expect_word("SESSION")?;
        cx.expect_word("AUTHORIZATION")?;
        if cx.word("DEFAULT") {
            return Ok(RoutineSetting::Reset { name: "session_authorization".to_string() });
        }
        return Ok(one("session_authorization", word_or_string(cx)?));
    }
    if is_word(&first, "XML") && is_word(&next, "OPTION") {
        cx.expect_word("XML")?;
        cx.expect_word("OPTION")?;
        let value = if cx.word("DOCUMENT") {
            "DOCUMENT"
        } else {
            cx.expect_word("CONTENT")?;
            "CONTENT"
        };
        return Ok(one("xmloption", value.to_string()));
    }
    let name = var_name(cx)?;
    if cx.word("FROM") {
        cx.expect_word("CURRENT")?;
        return Ok(RoutineSetting::FromCurrent { name });
    }
    if !cx.word("TO") {
        cx.expect_token(&Token::Eq)?;
    }
    if cx.word("DEFAULT") {
        return Ok(RoutineSetting::Reset { name });
    }
    Ok(RoutineSetting::Set { name, values: cx.comma_list(var_value)? })
}

/// gram.y `zone_value` `ConstInterval` forms: `INTERVAL (p) 's'` or `INTERVAL 's' [HOUR [TO MINUTE]]`.
/// Returns the formatted interval text and the original precision if it exceeded `MAX_INTERVAL_PRECISION`.
fn timezone_interval(cx: &mut Cx<'_>) -> Result<(String, Option<i32>)> {
    use pgarbor_types::context::{IoConfig, IoCtx};
    use pgarbor_types::datetime::{interval_fields as ivf, MAX_INTERVAL_PRECISION};
    use pgarbor_types::registry::BuiltinTypeEnv;
    use pgarbor_types::{Datum, TypeId};

    let precision = if cx.token(&Token::LParen) {
        let num = cx.peek();
        let Token::Number(digits, _) = &num.token else {
            return Err(cx.fail_at(&num));
        };
        let p: i32 = digits.parse().map_err(|_| cx.fail_at(&num))?;
        cx.p.next_token();
        cx.expect_token(&Token::RParen)?;
        Some(p)
    } else {
        None
    };
    let text = cx.string_const().ok_or_else(|| cx.fail_here())?;
    let mut clamped_precision = None;
    let typmod = if let Some(p) = precision {
        // PG 18.7 `intervaltypmodin` (`timestamp.c:1103-1114`) warns and clamps precision > 6 to 6.
        // Negative values are already rejected by the parser as `syntax error at or near "-"`.
        let clamped = p.min(MAX_INTERVAL_PRECISION);
        if clamped < 0 {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("interval({p}) precision must be between 0 and {MAX_INTERVAL_PRECISION}"),
            ));
        }
        if p > MAX_INTERVAL_PRECISION {
            clamped_precision = Some(p);
        }
        (ivf::FULL_RANGE << 16) | clamped
    } else {
        let opt_span = cx.peek().span;
        if cx.word("HOUR") {
            if cx.word("TO") {
                if !cx.word("MINUTE") {
                    return Err(diag::syntax(
                        "time zone interval must be HOUR or HOUR TO MINUTE",
                        cx.src.pos_of_span(opt_span),
                    ));
                }
                ((ivf::HOUR | ivf::MINUTE) << 16) | ivf::FULL_PRECISION
            } else {
                (ivf::HOUR << 16) | ivf::FULL_PRECISION
            }
        } else if matches!(
            cx.peek().token,
            Token::Word(ref w)
                if w.quote_style.is_none()
                    && matches!(
                        w.value.to_ascii_uppercase().as_str(),
                        "YEAR" | "MONTH" | "DAY" | "MINUTE" | "SECOND"
                    )
        ) {
            return Err(diag::syntax(
                "time zone interval must be HOUR or HOUR TO MINUTE",
                cx.src.pos_of_span(opt_span),
            ));
        } else {
            -1
        }
    };
    let io_config = IoConfig::default();
    let io_ctx = IoCtx::new(&BuiltinTypeEnv, &io_config);
    let ty = TypeId::new(pgarbor_types::oids::INTERVAL, typmod);
    let Datum::Interval(iv) = pgarbor_types::datetime::interval::input(&io_ctx, ty, &text)? else {
        return Err(PgError::internal("interval input did not return an interval"));
    };
    let text = crate::binder::utility_session::format_timezone_interval(&BuiltinTypeEnv, &io_config, iv)?;
    Ok((text, clamped_precision))
}

/// gram.y `VariableResetStmt`, after `RESET`.
pub(in crate::parser_extra) fn reset_clause(cx: &mut Cx<'_>) -> Result<RoutineSetting> {
    if cx.word("ALL") {
        return Ok(RoutineSetting::ResetAll);
    }
    let two = |cx: &mut Cx<'_>, a: &str, b: &str| -> Result<bool> {
        let both = is_word(&cx.peek(), a) && is_word(&cx.p.peek_nth_token(1), b);
        if both {
            cx.expect_word(a)?;
            cx.expect_word(b)?;
        }
        Ok(both)
    };
    let name = if two(cx, "TIME", "ZONE")? {
        "timezone".to_string()
    } else if two(cx, "SESSION", "AUTHORIZATION")? {
        "session_authorization".to_string()
    } else if two(cx, "TRANSACTION", "ISOLATION")? {
        cx.expect_word("LEVEL")?;
        "transaction_isolation".to_string()
    } else {
        var_name(cx)?
    };
    Ok(RoutineSetting::Reset { name })
}

pub(in crate::parser_extra) fn is_string(t: &TokenWithSpan) -> bool {
    matches!(
        t.token,
        Token::SingleQuotedString(_) | Token::EscapedStringLiteral(_) | Token::UnicodeStringLiteral(_) | Token::DollarQuotedString(_)
    )
}

/// `TO`, `=`, `.` or `FROM` after a word: the word is an ordinary parameter name.
pub(in crate::parser_extra) fn starts_assignment(t: &TokenWithSpan) -> bool {
    matches!(t.token, Token::Eq | Token::Period) || is_word(t, "TO") || is_word(t, "FROM")
}

// ---------------------------------------------------------------- bodies

/// Index in `raw` of the token that starts where `t` does.
pub(super) fn raw_index(raw: &[TokenWithSpan], t: &TokenWithSpan) -> Result<usize> {
    raw.iter()
        .position(|r| r.span.start == t.span.start && !matches!(r.token, Token::Whitespace(_)))
        .ok_or_else(|| PgError::internal("routine definition token not found in the submitted text"))
}

/// gram.y `opt_routine_body`; `raw` starts at `RETURN` or `BEGIN` and ends with the statement.
pub fn routine_body(raw: &[TokenWithSpan], src: &SourceMap) -> Result<RoutineBody> {
    let toks: Vec<TokenWithSpan> =
        raw.iter().filter(|t| !matches!(t.token, Token::Whitespace(_) | Token::EOF)).cloned().collect();
    let first = toks.first().ok_or_else(|| PgError::internal("routine body without tokens"))?;
    if is_word(first, "RETURN") {
        return Ok(RoutineBody::Return(Box::new(return_stmt(&toks, None, src)?)));
    }
    if !is_word(first, "BEGIN") {
        return Err(fail_at_token(first, src));
    }
    match toks.get(1) {
        Some(t) if is_word(t, "ATOMIC") => {}
        Some(t) => return Err(fail_at_token(t, src)),
        None => return Err(diag::syntax_error_eof(src.end_pos())),
    }
    let mut out = Vec::new();
    let mut i = 2;
    loop {
        let Some(t) = toks.get(i) else { return Err(diag::syntax_error_eof(src.end_pos())) };
        if matches!(t.token, Token::SemiColon) {
            i += 1;
            continue;
        }
        if is_word(t, "END") {
            return match toks.get(i + 1) {
                None => Ok(RoutineBody::Atomic(out)),
                Some(extra) => Err(fail_at_token(extra, src)),
            };
        }
        let mut depth = 0usize;
        let end = (i..toks.len()).find(|&k| match toks[k].token {
            Token::LParen => {
                depth += 1;
                false
            }
            Token::RParen => {
                depth = depth.saturating_sub(1);
                false
            }
            Token::SemiColon => depth == 0,
            _ => false,
        });
        let stop = end.unwrap_or(toks.len());
        let stmt = &toks[i..stop];
        out.push(if is_word(t, "RETURN") {
            return_stmt(stmt, toks.get(stop), src)?
        } else {
            body_stmt(stmt, toks.get(stop), src)?
        });
        // Every statement of the body ends with `;`.
        let Some(end) = end else { return Err(diag::syntax_error_eof(src.end_pos())) };
        i = end + 1;
    }
}

/// An end-of-input error inside a nested construct is an error at the token that follows it.
fn at_next(e: PgError, next: Option<&TokenWithSpan>, src: &SourceMap) -> PgError {
    match next {
        Some(t) if e.sqlstate == SqlState::SYNTAX_ERROR && e.message == "syntax error at end of input" => fail_at_token(t, src),
        _ => e,
    }
}

fn body_stmt(stmt: &[TokenWithSpan], next: Option<&TokenWithSpan>, src: &SourceMap) -> Result<RoutineStmt> {
    let staged = stage_statement(src, stmt, 0, stmt.len()).map_err(|e| at_next(e, next, src))?;
    Ok(RoutineStmt {
        is_return: false,
        parsed: staged.parsed,
        overriding: staged.overriding,
        cte_overriding: staged.cte_overriding,
        table_layout: staged.table_layout,
        text: staged.text,
        byte_start: staged.byte_start,
    })
}

/// `RETURN a_expr`: parsed as `SELECT a_expr`, then checked to be nothing more than that.
fn return_stmt(stmt: &[TokenWithSpan], next: Option<&TokenWithSpan>, src: &SourceMap) -> Result<RoutineStmt> {
    let (keyword, expr) = stmt.split_first().ok_or_else(|| PgError::internal("empty RETURN statement"))?;
    if expr.is_empty() {
        return Err(match next {
            Some(t) => fail_at_token(t, src),
            None => diag::syntax_error_eof(src.end_pos()),
        });
    }
    let (query, table_layout) = staged_select_with_layout(expr, Some(keyword.span), next, src)?;
    sole_expr(&query, expr, src)?;
    let last = stmt.last().unwrap_or(keyword);
    let (Some(byte_start), Some(byte_end)) = (src.byte_offset(keyword.span.start), src.byte_offset(last.span.end)) else {
        return Err(PgError::internal("RETURN statement without a source span"));
    };
    Ok(RoutineStmt {
        is_return: true,
        parsed: Parsed::Ast(Box::new(Statement::Query(query))),
        overriding: None,
        cte_overriding: Vec::new(),
        table_layout,
        text: src.slice(byte_start, byte_end).to_string(),
        byte_start,
    })
}

/// Stage `SELECT <expr>`. The `SELECT` keyword takes the span `at`, or the start of the expression.
pub(super) fn staged_select(
    expr: &[TokenWithSpan],
    at: Option<Span>,
    next: Option<&TokenWithSpan>,
    src: &SourceMap,
) -> Result<Box<Query>> {
    staged_select_with_layout(expr, at, next, src).map(|(q, _)| q)
}

fn staged_select_with_layout(
    expr: &[TokenWithSpan],
    at: Option<Span>,
    next: Option<&TokenWithSpan>,
    src: &SourceMap,
) -> Result<(Box<Query>, Option<crate::table_layout::TableLayout>)> {
    let first = expr.first().ok_or_else(|| PgError::internal("empty expression"))?;
    let span = at.unwrap_or_else(|| Span::new(first.span.start, first.span.start));
    let select = Word { value: "SELECT".to_string(), quote_style: None, keyword: Keyword::SELECT };
    let mut toks = Vec::with_capacity(expr.len() + 1);
    toks.push(TokenWithSpan::new(Token::Word(select), span));
    toks.extend_from_slice(expr);
    let staged = stage_statement(src, &toks, 0, toks.len()).map_err(|e| at_next(e, next, src))?;
    match staged.parsed {
        Parsed::Ast(stmt) => match *stmt {
            Statement::Query(q) => Ok((q, staged.table_layout)),
            _ => Err(fail_at_token(first, src)),
        },
        Parsed::Extra(_) => Err(fail_at_token(first, src)),
    }
}

/// Clause words that can follow a select list but not an `a_expr`.
const AFTER_EXPR_WORDS: [&str; 16] = [
    "AS", "INTO", "FROM", "WHERE", "GROUP", "HAVING", "WINDOW", "ORDER", "LIMIT", "OFFSET", "FETCH", "FOR", "UNION",
    "INTERSECT", "EXCEPT", "USING",
];

/// The expression of a `SELECT <expr>` built from `expr`. Anything that a select list allows beyond one
/// plain expression is a syntax error at the token where the expression ends.
pub(super) fn sole_expr(query: &Query, expr: &[TokenWithSpan], src: &SourceMap) -> Result<Expr> {
    if let SetExpr::Select(select) = &*query.body {
        let bare = Statement::Query(Box::new(query.clone())).to_string();
        if let ([SelectItem::UnnamedExpr(e)], None) = (select.projection.as_slice(), &select.distinct)
            && bare == format!("SELECT {e}") {
                return Ok(e.clone());
            }
        if let [SelectItem::ExprWithAlias { alias, .. }, ..] = select.projection.as_slice() {
            let named = expr.iter().position(|t| t.span.start == alias.span.start);
            if let Some(k) = named {
                let written_as = k > 0 && is_word(&expr[k - 1], "AS");
                return Err(fail_at_token(&expr[if written_as { k - 1 } else { k }], src));
            }
        }
    }
    let mut depth = 0usize;
    for (k, t) in expr.iter().enumerate() {
        match t.token {
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
            Token::Comma if depth == 0 => return Err(fail_at_token(t, src)),
            Token::Word(_) if depth == 0 && AFTER_EXPR_WORDS.iter().any(|w| is_word(t, w)) => {
                // `IS DISTINCT FROM` is part of an expression.
                if k > 0 && is_word(t, "FROM") && is_word(&expr[k - 1], "DISTINCT") {
                    continue;
                }
                return Err(fail_at_token(t, src));
            }
            _ => {}
        }
    }
    Err(expr.first().map_or_else(|| diag::syntax_error_eof(src.end_pos()), |t| fail_at_token(t, src)))
}
