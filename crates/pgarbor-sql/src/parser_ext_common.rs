//! Shared low-level cursor helpers, type/attribute rules, operator names, definitions, and
//! aggregate signatures for [`super`].
use super::super::{is_eof, is_word, parse_drop_behavior, parse_if_exists, role_spec, Cx};
use super::OP_CHARS;
use crate::diag;
use crate::ext_stmt::*;
use crate::strict_check::NON_COLID_KEYWORDS;
use pgarbor_common::{PgError, Result, SqlState};
use sqlparser::ast::{
    ArgMode, DataType, Ident, ObjectName, ObjectNamePart, OperateFunctionArg,
    UserDefinedTypeCompositeAttributeDef, UserDefinedTypeRepresentation,
};
use sqlparser::tokenizer::{Token, TokenWithSpan};

/// `CREATE TYPE name` ... (gram.y `DefineStmt`).
pub(super) fn create_type_body(cx: &mut Cx<'_>) -> Result<CreateTypeBody> {
    if is_eof(&cx.peek()) {
        return Ok(CreateTypeBody::Shell);
    }
    if !cx.word("AS") {
        return Ok(CreateTypeBody::Base(definition(cx)?));
    }
    if cx.word("RANGE") {
        return Ok(CreateTypeBody::Range(definition(cx)?));
    }
    let is_enum = cx.word("ENUM");
    cx.expect_token(&Token::LParen)?;
    let empty = cx.peek().token == Token::RParen;
    let listed = if is_enum {
        let labels = if empty { Vec::new() } else { cx.comma_list(enum_label)? };
        UserDefinedTypeRepresentation::Enum { labels }
    } else {
        let attributes = if empty { Vec::new() } else { cx.comma_list(composite_attribute)? };
        UserDefinedTypeRepresentation::Composite { attributes }
    };
    cx.expect_token(&Token::RParen)?;
    Ok(CreateTypeBody::Listed(listed))
}

fn enum_label(cx: &mut Cx<'_>) -> Result<Ident> {
    Ok(Ident::with_quote('\'', sconst(cx)?))
}

/// `TableFuncElement`: `ColId Typename [COLLATE any_name]`.
fn composite_attribute(cx: &mut Cx<'_>) -> Result<UserDefinedTypeCompositeAttributeDef> {
    let name = attribute_name(cx)?;
    let (data_type, collation) = attribute_type(cx)?;
    Ok(UserDefinedTypeCompositeAttributeDef { name, data_type, collation })
}

/// `ColId`: a reserved word is a syntax error.
fn attribute_name(cx: &mut Cx<'_>) -> Result<Ident> {
    let t = cx.peek();
    match &t.token {
        Token::Word(w)
            if w.quote_style.is_none() && RESERVED_DEF_WORDS.contains(&w.value.to_ascii_lowercase().as_str()) =>
        {
            Err(cx.fail_at(&t))
        }
        _ => cx.ident(),
    }
}

/// `Typename [COLLATE any_name]`.
fn attribute_type(cx: &mut Cx<'_>) -> Result<(DataType, Option<ObjectName>)> {
    let t = cx.peek();
    if !matches!(t.token, Token::Word(_)) {
        return Err(cx.fail_at(&t));
    }
    let data_type = cx.data_type()?;
    let collation = if cx.word("COLLATE") { Some(cx.object_name()?) } else { None };
    Ok((data_type, collation))
}

/// gram.y `alter_type_cmd`.
pub(super) fn attribute_action(cx: &mut Cx<'_>) -> Result<AttributeAction> {
    let kind = if cx.word("ADD") {
        cx.expect_word("ATTRIBUTE")?;
        let name = attribute_name(cx)?;
        let (data_type, collation) = attribute_type(cx)?;
        AttributeChange::Add { name, data_type, collation }
    } else if cx.word("DROP") {
        cx.expect_word("ATTRIBUTE")?;
        AttributeChange::Drop { if_exists: parse_if_exists(cx)?, name: attribute_name(cx)? }
    } else {
        cx.expect_word("ALTER")?;
        cx.expect_word("ATTRIBUTE")?;
        let name = attribute_name(cx)?;
        if cx.word("SET") {
            cx.expect_word("DATA")?;
        }
        cx.expect_word("TYPE")?;
        let (data_type, collation) = attribute_type(cx)?;
        AttributeChange::AlterType { name, data_type, collation }
    };
    Ok(AttributeAction { kind, cascade: parse_drop_behavior(cx) })
}

// ------------------------------------------------------------------------------------------------
// small helpers

pub(super) fn at_word(cx: &Cx<'_>, kw: &str) -> bool {
    is_word(&cx.peek(), kw)
}

pub(super) fn pos_here(cx: &Cx<'_>) -> Option<u32> {
    let t = cx.peek();
    cx.src.pos_of_span(t.span)
}

pub(super) fn if_not_exists(cx: &mut Cx<'_>) -> Result<bool> {
    if at_word(cx, "IF") {
        cx.expect_word("IF")?;
        cx.expect_word("NOT")?;
        cx.expect_word("EXISTS")?;
        Ok(true)
    } else {
        Ok(false)
    }
}

pub(super) fn sconst(cx: &mut Cx<'_>) -> Result<String> {
    match cx.string_const() {
        Some(s) => Ok(s),
        None => Err(cx.fail_here()),
    }
}

/// `Iconst`.
pub(super) fn iconst(cx: &mut Cx<'_>) -> Result<i32> {
    let t = cx.peek();
    match &t.token {
        Token::Number(n, _) if n.bytes().all(|b| b.is_ascii_digit()) => {
            let v = n.parse::<i32>().map_err(|_| cx.fail_at(&t))?;
            cx.p.next_token();
            Ok(v)
        }
        _ => Err(cx.fail_at(&t)),
    }
}

/// Source text of a token.
fn token_text(cx: &Cx<'_>, t: &TokenWithSpan) -> Option<String> {
    let s = cx.src.byte_offset(t.span.start)?;
    let e = cx.src.byte_offset(t.span.end)?;
    Some(cx.src.slice(s, e).to_string())
}

/// Is the token made only of operator characters (by its source text)?
pub(super) fn op_token_text(cx: &Cx<'_>, t: &TokenWithSpan) -> Option<String> {
    if matches!(t.token, Token::EOF | Token::Whitespace(_) | Token::LParen | Token::RParen | Token::Comma) {
        return None;
    }
    match &t.token {
        Token::Word(w) if w.quote_style.is_some() => return None,
        Token::Word(w) if !w.value.chars().all(|c| OP_CHARS.contains(c)) => return None,
        _ => {}
    }
    let text = token_text(cx, t)?;
    if !text.is_empty() && text.chars().all(|c| OP_CHARS.contains(c)) {
        Some(text)
    } else {
        None
    }
}

/// `all_Op`: read one operator (adjacent operator-character tokens), applying the lexer rules.
fn all_op(cx: &mut Cx<'_>) -> Result<(String, Option<u32>)> {
    let first = cx.peek();
    let pos = cx.src.pos_of_span(first.span);
    let mut toks: Vec<(String, TokenWithSpan)> = Vec::new();
    // Collect adjacent operator tokens without consuming.
    let mut idx = 0usize;
    loop {
        let t = cx.p.peek_nth_token(idx);
        let Some(text) = op_token_text(cx, &t) else { break };
        if let Some((_, prev)) = toks.last()
            && prev.span.end != t.span.start {
                break;
            }
        // A comment start ends the operator (`--`, `/*`): the tokenizer already split them out.
        toks.push((text, t));
        idx += 1;
    }
    if toks.is_empty() {
        return Err(cx.fail_at(&first));
    }
    let full: String = toks.iter().map(|(s, _)| s.as_str()).collect();
    // PG scan.l: trim trailing '+'/'-' of a multi-char operator without special characters.
    let mut keep = full.len();
    if full.len() > 1 && !full.chars().any(|c| "~!@#^&|`?%".contains(c)) {
        let b = full.as_bytes();
        while keep > 1 && (b[keep - 1] == b'+' || b[keep - 1] == b'-') {
            keep -= 1;
        }
    }
    let mut consumed = 0usize;
    let mut n = 0usize;
    for (s, _) in &toks {
        if consumed + s.len() > keep {
            break;
        }
        consumed += s.len();
        n += 1;
    }
    if consumed != keep || n == 0 {
        return Err(cx.fail_at(&toks[n.min(toks.len() - 1)].1));
    }
    for _ in 0..n {
        cx.p.next_token();
    }
    let mut name = full[..keep].to_string();
    if name == "!=" {
        name = "<>".to_string();
    }
    Ok((name, pos))
}

/// `any_operator`: `[ColId .]* all_Op`.
pub(super) fn oper_name(cx: &mut Cx<'_>) -> Result<OperName> {
    let pos = pos_here(cx);
    let mut schema: Option<Ident> = None;
    loop {
        let t = cx.peek();
        match &t.token {
            Token::Word(w) if op_token_text(cx, &t).is_none() => {
                let next = cx.p.peek_nth_token(1);
                if !matches!(next.token, Token::Period) {
                    // PG reads a name as ColId and then needs `.`: a non-keyword name is accepted
                    // and the error lands on the token after it (`IF EXISTS` in a list is `IF` then
                    // `EXISTS`); a reserved or type_func_name keyword fails on itself.
                    if w.quote_style.is_some() || !NON_COLID_KEYWORDS.contains(&w.value.to_ascii_lowercase().as_str()) {
                        return Err(cx.fail_at(&next));
                    }
                    return Err(cx.fail_at(&t));
                }
                if schema.is_some() {
                    // catalog.schema.op: PG accepts it grammatically; keep the last two parts.
                }
                schema = Some(Ident { value: w.value.clone(), quote_style: w.quote_style, span: t.span });
                cx.p.next_token();
                cx.p.next_token();
            }
            _ => break,
        }
    }
    let first = cx.peek();
    let (name, _) = all_op(cx)?;
    // `=>` is its own token in PG's grammar and `/*` always opens a comment: neither is an operator name.
    if name == "=>" || name.contains("/*") || name.contains("--") {
        return Err(cx.fail_at(&first));
    }
    Ok(OperName { schema, name, pos })
}

/// `qual_all_Op`: `all_Op | OPERATOR ( any_operator )`.
fn qual_all_op(cx: &mut Cx<'_>) -> Result<OperName> {
    if at_word(cx, "OPERATOR") && matches!(cx.p.peek_nth_token(1).token, Token::LParen) {
        cx.p.next_token();
        cx.p.next_token();
        let n = oper_name(cx)?;
        cx.expect_token(&Token::RParen)?;
        Ok(n)
    } else {
        let pos = pos_here(cx);
        let (name, _) = all_op(cx)?;
        Ok(OperName { schema: None, name, pos })
    }
}

/// `oper_argtypes`.
pub(super) fn oper_argtypes(cx: &mut Cx<'_>) -> Result<(OperArg, OperArg)> {
    cx.expect_token(&Token::LParen)?;
    let left = oper_arg(cx)?;
    if !cx.token(&Token::Comma) {
        let t = cx.peek();
        // A lone `(NONE)` is read as the start of `NONE, type`, so it fails at the `)`.
        if matches!(t.token, Token::RParen) && left.is_some() {
            return Err(diag::syntax("missing argument", cx.src.pos_of_span(t.span))
                .with_hint("Use NONE to denote the missing argument of a unary operator."));
        }
        return Err(cx.fail_at(&t));
    }
    let right = oper_arg(cx)?;
    if left.is_none() && right.is_none() {
        // `(NONE, NONE)` is not in the grammar.
        return Err(cx.fail_here());
    }
    cx.expect_token(&Token::RParen)?;
    Ok((left, right))
}

pub(super) fn oper_arg(cx: &mut Cx<'_>) -> Result<OperArg> {
    if at_word(cx, "NONE") {
        cx.p.next_token();
        Ok(None)
    } else {
        Ok(Some(cx.data_type()?))
    }
}

/// `operator_with_argtypes`.
pub(super) fn oper_sig(cx: &mut Cx<'_>) -> Result<OperSig> {
    let name = oper_name(cx)?;
    let (left, right) = oper_argtypes(cx)?;
    Ok(OperSig { name, left, right })
}

/// `definition`: `( def_elem [, ...] )`.
pub(super) fn definition(cx: &mut Cx<'_>) -> Result<Vec<DefElem>> {
    cx.expect_token(&Token::LParen)?;
    let list = cx.comma_list(def_elem)?;
    cx.expect_token(&Token::RParen)?;
    Ok(list)
}

/// `def_elem`: `ColLabel [= def_arg]`.
fn def_elem(cx: &mut Cx<'_>) -> Result<DefElem> {
    let t = cx.peek();
    let pos = cx.src.pos_of_span(t.span);
    let name = match &t.token {
        Token::Word(w) if op_token_text(cx, &t).is_none() => {
            if w.quote_style.is_some() {
                w.value.clone()
            } else {
                w.value.to_ascii_lowercase()
            }
        }
        _ => return Err(cx.fail_at(&t)),
    };
    cx.p.next_token();
    let (arg, arg_pos) = if cx.token(&Token::Eq) {
        let arg_pos = cx.src.pos_of_span(cx.peek().span);
        (Some(def_arg(cx)?), arg_pos)
    } else {
        (None, None)
    };
    Ok(DefElem { name, arg, pos, arg_pos })
}

/// Reserved keywords that `def_arg` accepts as plain strings (a subset: the ones that can appear).
const RESERVED_DEF_WORDS: &[&str] = &[
    "all", "analyse", "analyze", "and", "any", "array", "as", "asc", "asymmetric", "both", "case", "cast", "check",
    "collate", "column", "constraint", "create", "current_catalog", "current_date", "current_role", "current_time",
    "current_timestamp", "current_user", "default", "deferrable", "desc", "distinct", "do", "else", "end", "except",
    "false", "fetch", "for", "foreign", "from", "grant", "group", "having", "in", "initially", "intersect", "into",
    "lateral", "leading", "limit", "localtime", "localtimestamp", "not", "null", "offset", "on", "only", "or",
    "order", "placing", "primary", "references", "returning", "select", "session_user", "some", "symmetric",
    "system_user", "table", "then", "to", "trailing", "true", "union", "unique", "user", "using", "variadic", "when",
    "where", "window", "with",
];

/// `def_arg`.
pub(super) fn def_arg(cx: &mut Cx<'_>) -> Result<DefArg> {
    let t = cx.peek();
    if let Some(s) = cx.string_const() {
        return Ok(DefArg::String(s));
    }
    match &t.token {
        Token::Number(..) => return Ok(DefArg::Number(cx.numeric()?)),
        Token::Plus | Token::Minus if matches!(cx.p.peek_nth_token(1).token, Token::Number(..)) => {
            return Ok(DefArg::Number(cx.numeric()?));
        }
        _ => {}
    }
    if op_token_text(cx, &t).is_some() {
        return Ok(DefArg::Operator(qual_all_op(cx)?));
    }
    if let Token::Word(w) = &t.token
        && w.quote_style.is_none() {
            let lower = w.value.to_ascii_lowercase();
            if lower == "operator" && matches!(cx.p.peek_nth_token(1).token, Token::LParen) {
                return Ok(DefArg::Operator(qual_all_op(cx)?));
            }
            if lower == "none" {
                cx.p.next_token();
                return Ok(DefArg::Keyword(lower));
            }
            if lower == "setof" && matches!(cx.p.peek_nth_token(1).token, Token::Word(_)) {
                cx.p.next_token();
                return Ok(DefArg::Setof(cx.data_type()?));
            }
            let next = cx.p.peek_nth_token(1);
            let ends = matches!(next.token, Token::Comma | Token::RParen | Token::EOF);
            if ends && RESERVED_DEF_WORDS.contains(&lower.as_str()) {
                cx.p.next_token();
                return Ok(DefArg::Keyword(lower));
            }
        }
    // A `Typename` whose type modifiers are expressions (`balkifnull(int8, int4)`, the function form
    // some options take): PG's grammar accepts any expression list there, and the name is all that
    // the option reads (`defGetQualifiedName`, `typenameTypeId`), so the expressions are parsed and
    // not kept. Numeric and string modifiers stay type modifiers.
    if let Token::Word(_) = t.token {
        let modifiers_are_expressions = matches!(cx.p.peek_nth_token(1).token, Token::LParen)
            && !matches!(cx.p.peek_nth_token(2).token, Token::Number(..) | Token::SingleQuotedString(_));
        if modifiers_are_expressions {
            let name = cx.object_name()?;
            cx.expect_token(&Token::LParen)?;
            loop {
                cx.expr()?;
                if !cx.token(&Token::Comma) {
                    break;
                }
            }
            cx.expect_token(&Token::RParen)?;
            return Ok(DefArg::Type(DataType::Custom(name, Vec::new())));
        }
    }
    Ok(DefArg::Type(cx.data_type()?))
}

/// `[IN|OUT|INOUT|VARIADIC] [name] type`, ending before `,`, `)` or `ORDER`.
pub(super) fn func_arg(cx: &mut Cx<'_>) -> Result<OperateFunctionArg> {
    let mode = if cx.word("INOUT") {
        Some(ArgMode::InOut)
    } else if cx.word("IN") {
        if cx.word("OUT") { Some(ArgMode::InOut) } else { Some(ArgMode::In) }
    } else if cx.word("OUT") {
        Some(ArgMode::Out)
    } else if cx.word("VARIADIC") {
        Some(ArgMode::Variadic)
    } else {
        None
    };
    let first = cx.data_type()?;
    let ends = |cx: &Cx<'_>| matches!(cx.peek().token, Token::Comma | Token::RParen) || at_word(cx, "ORDER");
    let (name, data_type) = if ends(cx) {
        (None, first)
    } else {
        let id = match &first {
            DataType::Custom(obj, mods) if mods.is_empty() => match obj.0.as_slice() {
                [ObjectNamePart::Identifier(id)] => id.clone(),
                _ => return Err(cx.fail_here()),
            },
            _ => return Err(cx.fail_here()),
        };
        (Some(id), cx.data_type()?)
    };
    Ok(OperateFunctionArg { mode, name, data_type, default_expr: None })
}

/// `aggr_arg`: a `func_arg` whose mode is IN or VARIADIC (or none).
fn aggr_arg(cx: &mut Cx<'_>) -> Result<OperateFunctionArg> {
    let pos = pos_here(cx);
    let a = func_arg(cx)?;
    if matches!(a.mode, Some(ArgMode::Out) | Some(ArgMode::InOut)) {
        let e = PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "aggregates cannot have output arguments");
        return Err(match pos {
            Some(p) => e.with_position(p),
            None => e,
        });
    }
    Ok(a)
}

/// `aggr_args`.
pub(super) fn aggr_args(cx: &mut Cx<'_>) -> Result<AggrArgs> {
    cx.expect_token(&Token::LParen)?;
    if cx.token(&Token::Mul) {
        cx.expect_token(&Token::RParen)?;
        return Ok(AggrArgs { args: Vec::new(), order_by_at: -1, star: true });
    }
    if cx.word("ORDER") {
        cx.expect_word("BY")?;
        let args = cx.comma_list(aggr_arg)?;
        cx.expect_token(&Token::RParen)?;
        return Ok(AggrArgs { args, order_by_at: 0, star: false });
    }
    let mut direct = cx.comma_list(aggr_arg)?;
    if cx.word("ORDER") {
        let order_pos = pos_here(cx);
        cx.expect_word("BY")?;
        let ordered = cx.comma_list(aggr_arg)?;
        cx.expect_token(&Token::RParen)?;
        // PG makeOrderedSetArgs.
        let ndirect = direct.len() as i32;
        if let Some(last) = direct.last()
            && last.mode == Some(ArgMode::Variadic) {
                let first_ordered = &ordered[0];
                if ordered.len() != 1
                    || first_ordered.mode != Some(ArgMode::Variadic)
                    || first_ordered.data_type != last.data_type
                {
                    let e = PgError::new(
                        SqlState::SYNTAX_ERROR,
                        "an ordered-set aggregate with a VARIADIC direct argument must have one VARIADIC aggregated argument of the same data type",
                    );
                    return Err(match order_pos {
                        Some(p) => e.with_position(p),
                        None => e,
                    });
                }
                return Ok(AggrArgs { args: direct, order_by_at: ndirect, star: false });
            }
        direct.extend(ordered);
        return Ok(AggrArgs { args: direct, order_by_at: ndirect, star: false });
    }
    cx.expect_token(&Token::RParen)?;
    Ok(AggrArgs { args: direct, order_by_at: -1, star: false })
}

/// `aggregate_with_argtypes`.
pub(super) fn agg_sig(cx: &mut Cx<'_>) -> Result<AggSig> {
    let pos = pos_here(cx);
    let name = cx.object_name()?;
    let args = aggr_args(cx)?;
    Ok(AggSig { name, args, pos })
}

/// RENAME TO / OWNER TO / SET SCHEMA.
pub(super) fn alter_act(cx: &mut Cx<'_>, rename: bool, owner: bool, schema: bool) -> Result<AlterAct> {
    if rename && cx.word("RENAME") {
        cx.expect_word("TO")?;
        return Ok(AlterAct::Rename(cx.ident()?));
    }
    if owner && cx.word("OWNER") {
        cx.expect_word("TO")?;
        return Ok(AlterAct::Owner(role_spec(cx)?));
    }
    if schema && cx.word("SET") {
        cx.expect_word("SCHEMA")?;
        return Ok(AlterAct::SetSchema(cx.ident()?));
    }
    Err(cx.fail_here())
}
