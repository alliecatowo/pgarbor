//! Hand parser for `CREATE [OR REPLACE] FUNCTION | PROCEDURE` and `ALTER FUNCTION | PROCEDURE | ROUTINE`
//! (gram.y `CreateFunctionStmt`, `AlterFunctionStmt`, `func_arg`, `createfunc_opt_item`,
//! `opt_routine_body`). `sqlparser` 0.63 reads only part of this grammar and keeps no positions for
//! attributes and parameters, which PostgreSQL reports in most definition errors.
//!
//! Expressions (`DEFAULT`, `RETURN`) and the statements of a `BEGIN ATOMIC` body go back through
//! [`stage_statement`], so they get every rewriting pass and keep positions in the submitted text.
use pgarbor_catalog::model::FuncVolatility;
use sqlparser::ast::{Query, SelectItem, SetExpr, Statement};
use sqlparser::tokenizer::{Span, Word};

use super::*;
use crate::extra_stmt::{
    AlterRoutine, AlterRoutineAction, CreateRoutine, RoutineBody, RoutineOption, RoutineOptionKind, RoutineParam,
    RoutineParamMode, RoutineReturns, RoutineSetting, RoutineStmt, RoutineString,
};
use crate::parser::{pct_type_refs, stage_statement, Parsed};

/// Is this chunk `CREATE [OR REPLACE] FUNCTION | PROCEDURE`?
pub fn is_create_routine(tokens: &[TokenWithSpan]) -> bool {
    let head = head_words(tokens);
    at(&head, 0, "CREATE") && (at(&head, 1, "FUNCTION") || at(&head, 1, "PROCEDURE"))
}

/// Is this chunk `ALTER FUNCTION | PROCEDURE | ROUTINE`?
pub fn is_alter_routine(tokens: &[TokenWithSpan]) -> bool {
    let head = head_words(tokens);
    at(&head, 0, "ALTER") && ["FUNCTION", "PROCEDURE", "ROUTINE"].iter().any(|w| at(&head, 1, w))
}

fn cursor<'a>(dialect: &'a PostgreSqlDialect, tokens: Vec<TokenWithSpan>, src: &'a SourceMap) -> Result<Cx<'a>> {
    Ok(Cx {
        p: nesting::parser(dialect, tokens.clone())?,
        tokens,
        src,
    })
}

/// Parse `CREATE [OR REPLACE] FUNCTION | PROCEDURE`. `tokens` went through the lexical passes and end with
/// EOF; `raw` is the same chunk as tokenized, from which nested statements and expressions are staged.
pub fn parse_create_routine(tokens: Vec<TokenWithSpan>, raw: &[TokenWithSpan], src: &SourceMap) -> Result<ExtraStatement> {
    let dialect = PostgreSqlDialect {};
    let mut cx = cursor(&dialect, pct_type_refs(tokens), src)?;
    cx.expect_word("CREATE")?;
    let or_replace = cx.word("OR");
    if or_replace {
        cx.expect_word("REPLACE")?;
    }
    let is_procedure = cx.word("PROCEDURE");
    if !is_procedure {
        cx.expect_word("FUNCTION")?;
    }
    let name = cx.object_name()?;
    let params = param_list(&mut cx, Some(raw))?;
    // `RETURNS NULL ON NULL INPUT` is an attribute, not a result type.
    let returns = if !is_procedure && is_word(&cx.peek(), "RETURNS") && !is_word(&cx.p.peek_nth_token(1), "NULL") {
        cx.expect_word("RETURNS")?;
        Some(returns_clause(&mut cx)?)
    } else {
        None
    };
    let mut options = Vec::new();
    let mut body = None;
    loop {
        let t = cx.peek();
        if is_eof(&t) {
            break;
        }
        if is_word(&t, "RETURN") || is_word(&t, "BEGIN") {
            let from = raw_index(raw, &t)?;
            body = Some(routine_body(&raw[from..], src)?);
            break;
        }
        options.push(create_option(&mut cx)?);
    }
    Ok(ExtraStatement::CreateRoutine(Box::new(CreateRoutine { or_replace, is_procedure, name, params, returns, options, body })))
}

/// Parse `ALTER FUNCTION | PROCEDURE | ROUTINE name [(args)] ...`.
pub fn parse_alter_routine(tokens: Vec<TokenWithSpan>, src: &SourceMap) -> Result<ExtraStatement> {
    let dialect = PostgreSqlDialect {};
    let mut cx = cursor(&dialect, tokens, src)?;
    cx.expect_word("ALTER")?;
    let kind = if cx.word("FUNCTION") {
        RoutineKind::Function
    } else if cx.word("PROCEDURE") {
        RoutineKind::Procedure
    } else {
        cx.expect_word("ROUTINE")?;
        RoutineKind::Routine
    };
    let name = cx.object_name()?;
    let args = if matches!(cx.peek().token, Token::LParen) { Some(param_list(&mut cx, None)?) } else { None };
    let action = alter_action(&mut cx)?;
    cx.finish()?;
    Ok(ExtraStatement::AlterRoutine(Box::new(AlterRoutine { kind, name, args, action })))
}

fn alter_action(cx: &mut Cx<'_>) -> Result<AlterRoutineAction> {
    if cx.word("RENAME") {
        cx.expect_word("TO")?;
        return Ok(AlterRoutineAction::RenameTo(cx.ident()?));
    }
    if cx.word("OWNER") {
        cx.expect_word("TO")?;
        return Ok(AlterRoutineAction::OwnerTo(role_spec(cx)?));
    }
    // `SET SCHEMA name` moves the routine; `SET SCHEMA 'name'` sets search_path (gram.y `set_rest_more`).
    if is_word(&cx.peek(), "SET") && is_word(&cx.p.peek_nth_token(1), "SCHEMA")
        && let Token::Word(_) = cx.p.peek_nth_token(2).token {
            cx.expect_word("SET")?;
            cx.expect_word("SCHEMA")?;
            return Ok(AlterRoutineAction::SetSchema(cx.ident()?));
        }
    let remove = is_word(&cx.peek(), "NO") && is_word(&cx.p.peek_nth_token(1), "DEPENDS");
    if remove {
        cx.expect_word("NO")?;
    }
    if remove || is_word(&cx.peek(), "DEPENDS") {
        cx.expect_word("DEPENDS")?;
        cx.expect_word("ON")?;
        cx.expect_word("EXTENSION")?;
        return Ok(AlterRoutineAction::DependsOnExtension { extension: cx.ident()?, remove });
    }
    let mut options = Vec::new();
    while let Some(option) = common_option(cx)? {
        options.push(option);
    }
    if options.is_empty() {
        return Err(cx.fail_here());
    }
    cx.word("RESTRICT");
    Ok(AlterRoutineAction::Options(options))
}

// ---------------------------------------------------------------- parameters

/// `( [func_arg [, ...]] )`. Defaults are part of the grammar only where `raw` is given.
fn param_list(cx: &mut Cx<'_>, raw: Option<&[TokenWithSpan]>) -> Result<Vec<RoutineParam>> {
    cx.expect_token(&Token::LParen)?;
    if cx.token(&Token::RParen) {
        return Ok(Vec::new());
    }
    let params = cx.comma_list(|cx| {
        let mut param = func_arg(cx)?;
        if let Some(raw) = raw
            && (cx.word("DEFAULT") || cx.token(&Token::Eq)) {
                param.default = Some(default_expr(cx, raw)?);
            }
        Ok(param)
    })?;
    cx.expect_token(&Token::RParen)?;
    Ok(params)
}

/// gram.y `arg_class`.
fn arg_class(cx: &mut Cx<'_>) -> Option<RoutineParamMode> {
    if cx.word("IN") {
        Some(if cx.word("OUT") { RoutineParamMode::InOut } else { RoutineParamMode::In })
    } else if cx.word("OUT") {
        Some(RoutineParamMode::Out)
    } else if cx.word("INOUT") {
        Some(RoutineParamMode::InOut)
    } else if cx.word("VARIADIC") {
        Some(RoutineParamMode::Variadic)
    } else {
        None
    }
}

/// gram.y `func_arg`: `[mode] [name] type` or `name mode type`.
fn func_arg(cx: &mut Cx<'_>) -> Result<RoutineParam> {
    let first = cx.peek();
    let pos = cx.src.pos_of_span(first.span);
    let leading = arg_class(cx);
    let name = if starts_param_name(cx) { Some(cx.ident()?) } else { None };
    let mode = match leading {
        Some(mode) => mode,
        None if name.is_some() => arg_class(cx).unwrap_or(RoutineParamMode::Default),
        None => RoutineParamMode::Default,
    };
    let (data_type, setof, type_pos) = func_type(cx)?;
    Ok(RoutineParam { name, mode, data_type, setof, default: None, pos, type_pos })
}

/// Type words that PostgreSQL's grammar never accepts as a parameter name (`col_name_keyword`s).
const TYPE_ONLY_WORDS: [&str; 21] = [
    "BIGINT", "BIT", "BOOLEAN", "CHAR", "CHARACTER", "DEC", "DECIMAL", "FLOAT", "INT", "INTEGER", "INTERVAL", "NATIONAL",
    "NCHAR", "NUMERIC", "REAL", "SETOF", "SMALLINT", "TIME", "TIMESTAMP", "VARCHAR", "JSON",
];

/// Whether the next word names the parameter, i.e. another type or mode follows it.
fn starts_param_name(cx: &Cx<'_>) -> bool {
    let first = cx.peek();
    if !matches!(first.token, Token::Word(_)) || TYPE_ONLY_WORDS.iter().any(|w| is_word(&first, w)) {
        return false;
    }
    let next = cx.p.peek_nth_token(1);
    if is_word(&first, "DOUBLE") && is_word(&next, "PRECISION") {
        return false;
    }
    match next.token {
        Token::Word(_) => !(is_word(&next, "DEFAULT") || is_word(&next, "ARRAY")),
        _ => false,
    }
}

/// gram.y `func_type`: the type, whether it was written `SETOF`, and its position.
fn func_type(cx: &mut Cx<'_>) -> Result<(DataType, bool, Option<u32>)> {
    let setof = cx.word("SETOF");
    let t = cx.peek();
    let data_type = cx.data_type()?;
    Ok((data_type, setof, cx.src.pos_of_span(t.span)))
}

/// `RETURNS` has been read: a type, or `TABLE (column type, ...)`.
fn returns_clause(cx: &mut Cx<'_>) -> Result<RoutineReturns> {
    if !cx.word("TABLE") {
        let (data_type, setof, _) = func_type(cx)?;
        return Ok(RoutineReturns::Type { data_type, setof });
    }
    cx.expect_token(&Token::LParen)?;
    let columns = cx.comma_list(|cx| {
        let pos = cx.src.pos_of_span(cx.peek().span);
        let name = Some(cx.ident()?);
        let (data_type, setof, type_pos) = func_type(cx)?;
        Ok(RoutineParam { name, mode: RoutineParamMode::Default, data_type, setof, default: None, pos, type_pos })
    })?;
    cx.expect_token(&Token::RParen)?;
    Ok(RoutineReturns::Table(columns))
}

/// The expression after `DEFAULT` or `=`: everything up to the `,` or `)` that ends the parameter.
fn default_expr(cx: &mut Cx<'_>, raw: &[TokenWithSpan]) -> Result<Expr> {
    let first = cx.peek();
    let mut depth = 0usize;
    loop {
        let t = cx.peek();
        match t.token {
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen | Token::RBracket if depth > 0 => depth -= 1,
            Token::Comma | Token::RParen if depth == 0 => break,
            Token::EOF => return Err(cx.fail_at(&t)),
            _ => {}
        }
        cx.p.next_token();
    }
    let end = cx.peek();
    if first.span.start == end.span.start {
        return Err(cx.fail_at(&end));
    }
    let stmt = &raw[raw_index(raw, &first)?..raw_index(raw, &end)?];
    let query = staged_select(stmt, None, Some(&end), cx.src)?;
    sole_expr(&query, stmt, cx.src)
}

// ---------------------------------------------------------------- attributes

/// gram.y `createfunc_opt_item`.
fn create_option(cx: &mut Cx<'_>) -> Result<RoutineOption> {
    let pos = cx.src.pos_of_span(cx.peek().span);
    let kind = if cx.word("AS") {
        let body = routine_string(cx)?;
        let link = if cx.token(&Token::Comma) { Some(routine_string(cx)?) } else { None };
        RoutineOptionKind::As(body, link)
    } else if cx.word("LANGUAGE") {
        RoutineOptionKind::Language(language_name(cx)?)
    } else if cx.word("TRANSFORM") {
        RoutineOptionKind::Transform(cx.comma_list(|cx| {
            cx.expect_word("FOR")?;
            cx.expect_word("TYPE")?;
            cx.data_type()
        })?)
    } else if cx.word("WINDOW") {
        RoutineOptionKind::Window
    } else {
        return common_option(cx)?.ok_or_else(|| cx.fail_here());
    };
    Ok(RoutineOption { kind, pos })
}

/// gram.y `common_func_opt_item`; consumes nothing and returns `None` when no attribute starts here.
fn common_option(cx: &mut Cx<'_>) -> Result<Option<RoutineOption>> {
    let pos = cx.src.pos_of_span(cx.peek().span);
    let kind = if cx.word("CALLED") {
        for w in ["ON", "NULL", "INPUT"] {
            cx.expect_word(w)?;
        }
        RoutineOptionKind::Strict(false)
    } else if cx.word("RETURNS") {
        for w in ["NULL", "ON", "NULL", "INPUT"] {
            cx.expect_word(w)?;
        }
        RoutineOptionKind::Strict(true)
    } else if cx.word("STRICT") {
        RoutineOptionKind::Strict(true)
    } else if cx.word("IMMUTABLE") {
        RoutineOptionKind::Volatility(FuncVolatility::Immutable)
    } else if cx.word("STABLE") {
        RoutineOptionKind::Volatility(FuncVolatility::Stable)
    } else if cx.word("VOLATILE") {
        RoutineOptionKind::Volatility(FuncVolatility::Volatile)
    } else if is_word(&cx.peek(), "EXTERNAL") || is_word(&cx.peek(), "SECURITY") {
        cx.word("EXTERNAL");
        cx.expect_word("SECURITY")?;
        if cx.word("DEFINER") {
            RoutineOptionKind::SecurityDefiner(true)
        } else {
            cx.expect_word("INVOKER")?;
            RoutineOptionKind::SecurityDefiner(false)
        }
    } else if cx.word("LEAKPROOF") {
        RoutineOptionKind::Leakproof(true)
    } else if cx.word("NOT") {
        cx.expect_word("LEAKPROOF")?;
        RoutineOptionKind::Leakproof(false)
    } else if cx.word("COST") {
        RoutineOptionKind::Cost(cx.numeric()?)
    } else if cx.word("ROWS") {
        RoutineOptionKind::Rows(cx.numeric()?)
    } else if cx.word("SUPPORT") {
        RoutineOptionKind::Support(cx.object_name()?)
    } else if cx.word("PARALLEL") {
        RoutineOptionKind::Parallel(cx.ident()?)
    } else if cx.word("SET") {
        RoutineOptionKind::Set(set_clause(cx)?)
    } else if cx.word("RESET") {
        RoutineOptionKind::Set(reset_clause(cx)?)
    } else {
        return Ok(None);
    };
    Ok(Some(RoutineOption { kind, pos }))
}

fn routine_string(cx: &mut Cx<'_>) -> Result<RoutineString> {
    let span = cx.peek().span;
    let value = cx.string_const().ok_or_else(|| cx.fail_here())?;
    Ok(RoutineString { value, span })
}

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
pub(super) fn set_clause(cx: &mut Cx<'_>) -> Result<RoutineSetting> {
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
pub(super) fn reset_clause(cx: &mut Cx<'_>) -> Result<RoutineSetting> {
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

pub(super) fn is_string(t: &TokenWithSpan) -> bool {
    matches!(
        t.token,
        Token::SingleQuotedString(_) | Token::EscapedStringLiteral(_) | Token::UnicodeStringLiteral(_) | Token::DollarQuotedString(_)
    )
}

/// `TO`, `=`, `.` or `FROM` after a word: the word is an ordinary parameter name.
pub(super) fn starts_assignment(t: &TokenWithSpan) -> bool {
    matches!(t.token, Token::Eq | Token::Period) || is_word(t, "TO") || is_word(t, "FROM")
}

// ---------------------------------------------------------------- bodies

/// Index in `raw` of the token that starts where `t` does.
fn raw_index(raw: &[TokenWithSpan], t: &TokenWithSpan) -> Result<usize> {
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
        return Ok(RoutineBody::Return(return_stmt(&toks, None, src)?));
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
    Ok(RoutineStmt { is_return: false, parsed: staged.parsed, overriding: staged.overriding, cte_overriding: staged.cte_overriding, text: staged.text, byte_start: staged.byte_start })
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
    let query = staged_select(expr, Some(keyword.span), next, src)?;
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
        text: src.slice(byte_start, byte_end).to_string(),
        byte_start,
    })
}

/// Stage `SELECT <expr>`. The `SELECT` keyword takes the span `at`, or the start of the expression.
fn staged_select(
    expr: &[TokenWithSpan],
    at: Option<Span>,
    next: Option<&TokenWithSpan>,
    src: &SourceMap,
) -> Result<Box<Query>> {
    let first = expr.first().ok_or_else(|| PgError::internal("empty expression"))?;
    let span = at.unwrap_or_else(|| Span::new(first.span.start, first.span.start));
    let select = Word { value: "SELECT".to_string(), quote_style: None, keyword: Keyword::SELECT };
    let mut toks = Vec::with_capacity(expr.len() + 1);
    toks.push(TokenWithSpan::new(Token::Word(select), span));
    toks.extend_from_slice(expr);
    let staged = stage_statement(src, &toks, 0, toks.len()).map_err(|e| at_next(e, next, src))?;
    match staged.parsed {
        Parsed::Ast(stmt) => match *stmt {
            Statement::Query(q) => Ok(q),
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
fn sole_expr(query: &Query, expr: &[TokenWithSpan], src: &SourceMap) -> Result<Expr> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use sqlparser::tokenizer::{Location, Span, Tokenizer};

    fn parse_set(sql: &str) -> Result<RoutineSetting> {
        let dialect = PostgreSqlDialect {};
        let mut toks = Tokenizer::new(&dialect, sql).tokenize_with_location().expect("tokenize");
        let end = toks.last().map(|t| t.span.end).unwrap_or(Location { line: 1, column: 1 });
        toks.push(TokenWithSpan::new(Token::EOF, Span::new(end, end)));
        let src = SourceMap::new(sql);
        let mut cx = cursor(&dialect, toks, &src)?;
        cx.expect_word("SET")?;
        let setting = set_clause(&mut cx)?;
        cx.finish()?;
        Ok(setting)
    }

    #[test]
    fn set_time_zone_interval_normalizes() {
        assert_eq!(
            parse_set("SET TIME ZONE INTERVAL '2 hours'").unwrap(),
            RoutineSetting::Set { name: "timezone".into(), values: vec!["INTERVAL '02:00:00'".into()] }
        );
        assert_eq!(
            parse_set("SET TIME ZONE INTERVAL '-05:30'").unwrap(),
            RoutineSetting::Set { name: "timezone".into(), values: vec!["INTERVAL '-05:30:00'".into()] }
        );
        assert_eq!(
            parse_set("SET TIME ZONE INTERVAL '2:30' HOUR").unwrap(),
            RoutineSetting::Set { name: "timezone".into(), values: vec!["INTERVAL '02:00:00'".into()] }
        );
        assert_eq!(
            parse_set("SET TIME ZONE INTERVAL '2:30:45' HOUR TO MINUTE").unwrap(),
            RoutineSetting::Set { name: "timezone".into(), values: vec!["INTERVAL '02:30:00'".into()] }
        );
        assert_eq!(
            parse_set("SET TIME ZONE INTERVAL(0) '01:00:00.7'").unwrap(),
            RoutineSetting::Set { name: "timezone".into(), values: vec!["INTERVAL '01:00:01'".into()] }
        );
        assert_eq!(
            parse_set("SET TIME ZONE INTERVAL(40000) '01:00'").unwrap(),
            RoutineSetting::SetClampedInterval {
                name: "timezone".into(),
                values: vec!["INTERVAL '01:00:00'".into()],
                precision: 40000,
            }
        );
    }

    #[test]
    fn set_time_zone_interval_rejects_bad_units_and_ranges() {
        let err = parse_set("SET TIME ZONE INTERVAL '1 day'").unwrap_err();
        assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(err.detail.as_deref(), Some("Cannot specify days in time zone interval."));
        let err = parse_set("SET TIME ZONE INTERVAL '1 year'").unwrap_err();
        assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(err.detail.as_deref(), Some("Cannot specify months in time zone interval."));
        let err = parse_set("SET TIME ZONE INTERVAL '1 day' DAY").unwrap_err();
        assert_eq!(err.sqlstate, SqlState::SYNTAX_ERROR);
        assert_eq!(err.message, "time zone interval must be HOUR or HOUR TO MINUTE");
        let err = parse_set("SET TIME ZONE INTERVAL '1:00' HOUR TO SECOND").unwrap_err();
        assert_eq!(err.sqlstate, SqlState::SYNTAX_ERROR);
        assert_eq!(err.message, "time zone interval must be HOUR or HOUR TO MINUTE");
        let err = parse_set("SET TIME ZONE INTERVAL(-1) '01:00'").unwrap_err();
        assert_eq!(err.sqlstate, SqlState::SYNTAX_ERROR);
        assert_eq!(err.message, "syntax error at or near \"-\"");
    }
}
