//! Hand parser for `CREATE [OR REPLACE] FUNCTION | PROCEDURE` and `ALTER FUNCTION | PROCEDURE | ROUTINE`
//! (gram.y `CreateFunctionStmt`, `AlterFunctionStmt`, `func_arg`, `createfunc_opt_item`,
//! `opt_routine_body`). `sqlparser` 0.63 reads only part of this grammar and keeps no positions for
//! attributes and parameters, which PostgreSQL reports in most definition errors.
//!
//! Expressions (`DEFAULT`, `RETURN`) and the statements of a `BEGIN ATOMIC` body go back through
//! [`stage_statement`], so they get every rewriting pass and keep positions in the submitted text.
use pgarbor_catalog::model::FuncVolatility;
use pgarbor_common::{PgError, SqlState};
use sqlparser::ast::{DataType, Expr};

use super::*;
use crate::diag;
use crate::extra_stmt::{
    AlterRoutine, AlterRoutineAction, CreateRoutine, RoutineOption, RoutineOptionKind, RoutineParam,
    RoutineParamMode, RoutineReturns, RoutineString,
};
use crate::parser::pct_type_refs;

#[path = "parser_routine_body.rs"]
mod body;

pub use body::routine_body;
pub(super) use body::{is_string, reset_clause, set_clause, starts_assignment};
use body::{raw_index, sole_expr, staged_select_with_layout};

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
pub fn parse_create_routine(
    tokens: Vec<TokenWithSpan>,
    raw: &[TokenWithSpan],
    src: &SourceMap,
    syntax_markers: &mut Vec<crate::table_layout::SyntaxMarkerEntry>,
) -> Result<ExtraStatement> {
    let dialect = PostgreSqlDialect {};
    let mut cx = cursor(&dialect, pct_type_refs(tokens, syntax_markers), src)?;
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
    let params = param_list(&mut cx, Some(raw), Some(syntax_markers))?;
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
    let args = if matches!(cx.peek().token, Token::LParen) { Some(param_list(&mut cx, None, None)?) } else { None };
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
fn param_list(
    cx: &mut Cx<'_>,
    raw: Option<&[TokenWithSpan]>,
    mut syntax_markers: Option<&mut Vec<crate::table_layout::SyntaxMarkerEntry>>,
) -> Result<Vec<RoutineParam>> {
    cx.expect_token(&Token::LParen)?;
    if cx.token(&Token::RParen) {
        return Ok(Vec::new());
    }
    let params = cx.comma_list(|cx| {
        let mut param = func_arg(cx)?;
        if let Some(raw) = raw
            && (cx.word("DEFAULT") || cx.token(&Token::Eq)) {
                param.default = Some(default_expr(cx, raw, syntax_markers.as_deref_mut())?);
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
fn default_expr(
    cx: &mut Cx<'_>,
    raw: &[TokenWithSpan],
    syntax_markers: Option<&mut Vec<crate::table_layout::SyntaxMarkerEntry>>,
) -> Result<Expr> {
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
    let (query, layout) = staged_select_with_layout(stmt, None, Some(&end), cx.src)?;
    if let (Some(dst), Some(layout)) = (syntax_markers, layout) {
        dst.extend(layout.syntax_markers);
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extra_stmt::RoutineSetting;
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
