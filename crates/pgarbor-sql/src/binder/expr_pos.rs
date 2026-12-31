//! Cast binding, operator/keyword source positions, and expression helpers split from `expr.rs`.
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::catalog_data::CastContext;
use sqlparser::ast::{BinaryOperator, CastKind, DataType, Expr, Spanned};

use super::super::context::{Binder, BoundArg, ExprCtx};
use super::super::{coerce, expr_misc, expr_ops, expr_sublink, types};
use super::bind_expr;
use crate::diag;
use crate::ir::{BoundExpr, CoercionForm, ExprKind};
use crate::source::SourceMap;

/// `CAST(e AS t)` / `e::t` (module docs). The operand is bound first (as PG `transformTypeCast`
/// does), then the type is resolved, then the explicit coercion is applied.
pub fn bind_cast(
    b: &mut Binder,
    kind: &CastKind,
    operand: &Expr,
    data_type: &DataType,
    pos: Option<u32>,
    ec: ExprCtx,
) -> Result<BoundExpr> {
    // `ARRAY[]::T[]`: the empty array takes the cast's type (see `expr_misc::cast_empty_array`).
    // Parentheses around the constructor change nothing.
    let mut bare = operand;
    while let Expr::Nested(inner) = bare {
        bare = inner;
    }
    if let Expr::Array(arr) = bare
        && arr.named && arr.elem.is_empty() {
            let type_pos = type_pos_after(b.src, operand).or(pos);
            let target = types::resolve_data_type(b, data_type, type_pos)?.id;
            if let Some(empty) = expr_misc::cast_empty_array(b, target) {
                // `check_valid_oidvector`: a vector type has exactly one dimension, which an empty
                // array lacks.
                if let Some(name) = match target.oid {
                    pgarbor_types::oids::OIDVECTOR => Some("oidvector"),
                    pgarbor_types::oids::INT2VECTOR => Some("int2vector"),
                    _ => None,
                } {
                    let msg = format!("array is not a valid {name}");
                    return Err(PgError::new(SqlState::DATATYPE_MISMATCH, msg));
                }
                return Ok(empty);
            }
        }
    // `ARRAY[..]::T[]` (PG transformTypeCast): each element is coerced to `T` on its own, with no common
    // type of the elements first; the cast to the named type (a domain, a typmod) follows. Not through
    // parentheses: stored text prints a cast of a whole array value as `(ARRAY[..])::T[]`, and reading
    // it back must not move the cast into the elements. Elements of a composite type are the exception:
    // `record[]` has no cast to an array of them, so only the elements can be converted.
    let mut array_operand = None;
    if let Expr::Array(arr) = bare
        && arr.named && !arr.elem.is_empty() {
            let type_pos = type_pos_after(b.src, operand).or(pos);
            let target = types::resolve_data_type(b, data_type, type_pos)?.id;
            let env = b.env as &dyn pgarbor_types::TypeEnv;
            let (base, typmod) = pgarbor_types::registry::base_type_and_typmod(env, target.oid, target.typmod);
            let element = pgarbor_types::registry::element_type_of(env, base).filter(|element| {
                let under = pgarbor_types::registry::base_type_and_typmod(env, *element, -1).0;
                matches!(operand, Expr::Array(_)) || env.type_info(under).is_some_and(|t| t.typtype == b'c')
            });
            if let Some(element) = element {
                let element = pgarbor_types::TypeId::new(element, typmod);
                let base = pgarbor_types::TypeId::new(base, typmod);
                array_operand = Some(expr_misc::bind_array_as(b, &arr.elem, base, element, arg_pos(b, operand), ec)?);
            }
        }
    // A row constructor cast to a composite type keeps its unknown literals unknown, so each is read
    // as its field's type.
    let row_fields = match array_operand {
        Some(_) => None,
        None => expr_misc::row_literal_elems(operand),
    };
    let operand_expr = match row_fields {
        Some(fields) => {
            let target = types::resolve_data_type(b, data_type, type_pos_after(b.src, operand).or(pos))?.id;
            if pgarbor_types::TypeEnv::composite_fields(b.env, target.oid).is_some() {
                expr_misc::bind_row_literal_as(b, &fields, target, ec)?
            } else {
                bind_expr(b, operand, ec)?
            }
        }
        None => match array_operand {
            Some(array) => array,
            None => bind_expr(b, operand, ec)?,
        },
    };
    let arg = BoundArg::new(operand_expr, arg_pos(b, operand));
    let separator = cast_separator_after(b.src, operand);
    let type_pos = separator.map(|i| cast_target_position(b.src, i)).or(pos);
    let resolved = types::resolve_data_type(b, data_type, type_pos)?;
    if resolved.id.oid == pgarbor_types::oids::TRIGGER
        && arg.is_unknown()
        && matches!(arg.expr.kind, ExprKind::Const(_))
    {
        return Err(diag::with_position(
            PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cannot accept a value of type trigger"),
            arg.pos,
        ));
    }
    // A missing cast pathway is reported at the cast itself. Input errors during an available cast still
    // use the operand location carried by BoundArg.
    // Not even an untyped constant has a path to `internal`.
    let coerced = if resolved.id.oid == pgarbor_types::oids::INTERNAL && arg.is_unknown() {
        None
    } else {
        coerce::try_coerce(b, &arg, resolved.id, CastContext::Explicit, CoercionForm::Explicit)?
    };
    // PG `coerce_type_typmod`: a cast naming no type modifier still forgets the operand's one, with a
    // `RelabelType`, so `numeric(18,3)` cast to `numeric` is a plain `numeric`. The typmod of a
    // `record` names its column types, which a cast to `record` keeps.
    if resolved.id.typmod < 0 && resolved.id.oid != pgarbor_types::oids::RECORD && !arg.is_unknown() && arg.ty().oid == resolved.id.oid && arg.ty().typmod >= 0
        && let Some(e) = coerced.as_ref().filter(|e| e.ty == arg.ty()) {
            let env = b.env as &dyn pgarbor_types::TypeEnv;
            let plan = pgarbor_types::cast::plan_cast(env, e.ty, resolved.id, CastContext::Explicit)?;
            return Ok(coerce::make_cast_node(e.clone(), plan, CoercionForm::Explicit));
        }
    coerced.ok_or_else(|| {
            // `CAST(x AS t)` is reported at CAST, `x::t` at the `::`.
            let cast_pos = match kind {
                CastKind::DoubleColon => separator
                    .filter(|&i| b.src.text()[i..].starts_with("::"))
                    .map(|i| b.src.pos_of_byte(i))
                    .or(arg.pos),
                _ => cast_keyword_pos(b.src, operand).or(arg.pos),
            };
            diag::cannot_cast(&b.type_name(arg.ty()), &b.type_name(resolved.id), cast_pos)
    })
}

/// Sub-links are forbidden in some clauses (`cannot use subquery in {clause}`, 0A000).
pub(super) fn check_sublink(ec: ExprCtx, pos: Option<u32>) -> Result<()> {
    // `expr_sublink` words the clause as PG `transformSubLink` does (`index predicate`, `check constraint`).
    expr_sublink::check_sublinks_allowed(ec, pos)
}

/// The operand of `x LIKE ALL (..)`. The parser reads it as a call of `all`, which is a reserved
/// word and so can name no function.
pub(super) fn all_operand(pattern: &Expr) -> Option<Expr> {
    let Expr::Function(f) = pattern else { return None };
    let [sqlparser::ast::ObjectNamePart::Identifier(name)] = f.name.0.as_slice() else { return None };
    if name.quote_style.is_some() || !name.value.eq_ignore_ascii_case("all") {
        return None;
    }
    match &f.args {
        sqlparser::ast::FunctionArguments::Subquery(q) => Some(Expr::Subquery(q.clone())),
        sqlparser::ast::FunctionArguments::List(list) => match list.args.as_slice() {
            [sqlparser::ast::FunctionArg::Unnamed(sqlparser::ast::FunctionArgExpr::Expr(e))] => Some(e.clone()),
            _ => None,
        },
        sqlparser::ast::FunctionArguments::None => None,
    }
}

/// `left op ANY (..)` / `left op ALL (..)`: a subquery right side goes to `expr_sublink`, anything
/// else to the array form in `expr_ops`.
pub(super) fn bind_any_all(
    b: &mut Binder,
    left: &Expr,
    op: &BinaryOperator,
    right: &Expr,
    is_all: bool,
    ec: ExprCtx,
) -> Result<BoundExpr> {
    let op_pos = binary_op_pos(b.src, left);
    let marked = expr_ops::marked_quantifier(b, op, right);
    let operand = match &marked {
        Some((_, _, [operand])) => {
            let mut operand: &Expr = operand;
            // `ANY ((SELECT ..))` is a sub-query too.
            while let Expr::Nested(inner) = operand {
                operand = inner;
            }
            operand
        }
        _ => right,
    };
    if let Expr::Subquery(q) = operand {
        let name = marked.as_ref().map(|(name, ..)| name.as_str());
        return expr_sublink::bind_any_all_subquery(
            b,
            expr_sublink::QuantifiedSubquery { left, op, marked: name, query: q, is_all, op_pos },
            ec,
        );
    }
    expr_ops::bind_any_all_array(b, left, op, right, is_all, op_pos, ec)
}

/// Position of the first character of `e`, looking through parentheses.
pub(super) fn arg_pos(b: &Binder, e: &Expr) -> Option<u32> {
    let mut inner = e;
    while let Expr::Nested(x) = inner {
        inner = &**x;
    }
    // The span of `ARRAY[..]` begins after its keyword.
    if matches!(inner, Expr::Array(array) if array.named) {
        return operand_start(b.src, inner).map(|at| b.src.pos_of_byte(at));
    }
    b.pos(inner)
}

fn is_blank(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r')
}

/// Byte index of the character just after the (inclusive) end of the span of `e`.
fn byte_after_end(src: &SourceMap, e: &Expr) -> Option<usize> {
    let off = src.byte_offset(e.span().end)?;
    let text = src.text();
    Some(match text.get(off..).and_then(|rest| rest.chars().next()) {
        // Some spans end just before the operand's last character and others just after it. An operator character
        // at `off` is the operator itself, so it is not stepped over.
        Some(c) if !matches!(c, '+' | '-' | '*' | '/' | '<' | '>' | '=' | '~' | '!' | '@' | '#' | '%' | '^' | '&' | '|' | '?') => {
            off + c.len_utf8()
        }
        _ => off,
    })
}

/// Skip blanks and closing parentheses starting at byte index `i` (ASCII only, so `i` stays on a
/// character boundary).
fn skip_blank(text: &str, mut i: usize) -> usize {
    let bytes = text.as_bytes();
    while i < bytes.len() && (is_blank(bytes[i]) || bytes[i] == b')') {
        i += 1;
    }
    i
}

/// A bare `NULL` literal, looking through parentheses.
pub(in crate::binder) fn is_null_literal(e: &Expr) -> bool {
    let mut inner = e;
    while let Expr::Nested(x) = inner {
        inner = x;
    }
    matches!(inner, Expr::Value(v) if matches!(v.value, sqlparser::ast::Value::Null))
}

/// Comparison operators are `%nonassoc` in the grammar, so an unparenthesized comparison may not
/// take another comparison as its left operand (`1 < 2 < 3`): the second operator is a syntax error.
pub(super) fn check_nonassoc_comparison(
    b: &Binder,
    left: &Expr,
    op: &BinaryOperator,
    op_pos: Option<u32>,
) -> Result<()> {
    fn is_comparison(op: &BinaryOperator) -> bool {
        matches!(
            op,
            BinaryOperator::Eq
                | BinaryOperator::NotEq
                | BinaryOperator::Lt
                | BinaryOperator::LtEq
                | BinaryOperator::Gt
                | BinaryOperator::GtEq
        )
    }
    let Expr::BinaryOp { op: inner, .. } = left else {
        return Ok(());
    };
    if !is_comparison(op) || !is_comparison(inner) {
        return Ok(());
    }
    // The operator's own spelling: `<>` and `!=` both bind as `NotEq`, so read the source.
    let spelled = binary_op_byte(b.src, left).map(|i| {
        let rest = &b.src.text()[i..];
        &rest[..rest.bytes().take_while(|c| matches!(c, b'<' | b'>' | b'=' | b'!')).count()]
    });
    let token = match (spelled, op) {
        (Some(t), _) if !t.is_empty() => t,
        (_, BinaryOperator::Eq) => "=",
        (_, BinaryOperator::Lt) => "<",
        (_, BinaryOperator::LtEq) => "<=",
        (_, BinaryOperator::Gt) => ">",
        (_, BinaryOperator::GtEq) => ">=",
        _ => "<>",
    };
    Err(diag::syntax_error_near(token, op_pos))
}

/// Position of a binary operator token: the first token after the left operand's text.
pub(in crate::binder) fn binary_op_pos(src: &SourceMap, left: &Expr) -> Option<u32> {
    binary_op_byte(src, left).map(|i| src.pos_of_byte(i))
}

/// Byte index of the binary operator token that follows the left operand `left`.
fn binary_op_byte(src: &SourceMap, left: &Expr) -> Option<usize> {
    let text = src.text();
    let bytes = text.as_bytes();
    let mut i = skip_blank(text, byte_after_end(src, left)?);
    // sqlparser's span of `x::type` ends at `x`, so the cast suffix (`::type`, possibly chained)
    // still precedes the operator: step over it. A type name never contains an operator character
    // outside parentheses, so the first such character at depth 0 starts the operator.
    // `byte_after_end` may have stepped one character past the span end (it assumes an inclusive
    // end), so also accept a cast whose first colon is the character just before `i`.
    if i > 0 && bytes.get(i - 1) == Some(&b':') && bytes.get(i) == Some(&b':') {
        i -= 1;
    }
    while text.get(i..).is_some_and(|r| r.starts_with("::")) {
        i += 2;
        let mut depth = 0i32;
        while i < bytes.len() {
            let c = bytes[i];
            if depth <= 0 && keyword_operator_at(text, i) {
                break;
            }
            match c {
                b'(' | b'[' => depth += 1,
                b')' | b']' => depth -= 1,
                b'+' | b'-' | b'*' | b'/' | b'<' | b'>' | b'=' | b'~' | b'!' | b'@' | b'#' | b'%' | b'^' | b'&'
                | b'|' | b'?'
                    if depth <= 0 =>
                {
                    break;
                }
                _ => {}
            }
            i += 1;
        }
    }
    Some(i)
}

/// Does a word that can only be an operator (never part of a type name) start at byte `i`?
fn keyword_operator_at(text: &str, i: usize) -> bool {
    const WORDS: [&str; 12] =
        ["IN", "NOT", "LIKE", "ILIKE", "SIMILAR", "BETWEEN", "IS", "ISNULL", "NOTNULL", "AND", "OR", "OPERATOR"];
    let is_word = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'$' | b'"' | b'.') || c >= 0x80;
    let bytes = text.as_bytes();
    if i == 0 || is_word(bytes[i - 1]) {
        return false;
    }
    let len = bytes[i..].iter().take_while(|&&c| is_word(c)).count();
    text.get(i..i + len).is_some_and(|word| WORDS.iter().any(|w| w.eq_ignore_ascii_case(word)))
}

/// Position of the `IN` keyword of `left IN (subquery)` (PG `SubLink.location` for IN is the keyword;
/// `NOT IN` reports the `NOT` token). Scans the text after the left operand, outside parentheses, for
/// the first whole word `in`, so a cast suffix on the operand is stepped over. `None` when not found.
pub(super) fn in_keyword_pos(src: &SourceMap, left: &Expr, negated: bool) -> Option<u32> {
    let bytes = src.text().as_bytes();
    let is_word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let mut i = byte_after_end(src, left)?;
    let mut depth = 0i32;
    while i + 1 < bytes.len() {
        match bytes[i] {
            b'(' => depth += 1,
            b')' => depth -= 1,
            b'i' | b'I'
                if depth == 0
                    && matches!(bytes[i + 1], b'n' | b'N')
                    && (i == 0 || !is_word(bytes[i - 1]))
                    && bytes.get(i + 2).is_none_or(|c| !is_word(*c)) =>
            {
                let mut at = i;
                if negated {
                    let mut j = i;
                    while j > 0 && is_blank(bytes[j - 1]) {
                        j -= 1;
                    }
                    if j >= 3
                        && bytes[j - 3..j].eq_ignore_ascii_case(b"not")
                        && (j == 3 || !is_word(bytes[j - 4]))
                    {
                        at = j - 3;
                    }
                }
                return Some(src.pos_of_byte(at));
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Byte offset where `operand` starts in the source, including its own prefix operators and opening
/// parentheses: sqlparser's spans of `UnaryOp` and `Nested` cover only the expression inside.
fn operand_start(src: &SourceMap, operand: &Expr) -> Option<usize> {
    use sqlparser::ast::UnaryOperator as U;
    let bytes = src.text().as_bytes();
    let (inner, parens) = match operand {
        Expr::Nested(inner) => (inner, true),
        Expr::UnaryOp { op, expr } if !matches!(op, U::Not) => (expr, false),
        // The span of `ARRAY[..]` may begin at the bracket or at an element.
        Expr::Array(array) if array.named => {
            let at = src.byte_offset(operand.span().start)?.min(bytes.len());
            let mut before = bytes[..at].windows(5).rposition(|w| w.eq_ignore_ascii_case(b"array"));
            // Each array written as the first element has its own keyword, nearer than the outer one.
            let mut first = array.elem.first();
            while let Some(element) = first {
                first = match element {
                    Expr::Array(inner) if inner.named => {
                        before = before.and_then(|near| bytes[..near].windows(5).rposition(|w| w.eq_ignore_ascii_case(b"array")));
                        inner.elem.first()
                    }
                    Expr::Cast { expr, .. } => Some(expr),
                    _ => None,
                };
            }
            return Some(before.filter(|_| !bytes[at..].get(..5).is_some_and(|w| w.eq_ignore_ascii_case(b"array"))).unwrap_or(at));
        }
        _ => return Some(src.byte_offset(operand.span().start)?.min(bytes.len())),
    };
    let mut i = operand_start(src, inner)?;
    while i > 0 && is_blank(bytes[i - 1]) {
        i -= 1;
    }
    if parens {
        return Some(if i > 0 && bytes[i - 1] == b'(' { i - 1 } else { i });
    }
    let end = i;
    while i > 0 && "+-*/<>=~!@#%^&|`?".contains(bytes[i - 1] as char) {
        i -= 1;
    }
    Some(i + last_operator_piece(src.text().get(i..end)?))
}

/// Byte offset, within a run of operator characters, of the last operator PG's scan.l lexes from it
/// (trailing `+`/`-` are trimmed from multi-character operators without any of `~!@#^&|`?%`).
fn last_operator_piece(run: &str) -> usize {
    let mut start = 0usize;
    let mut last = 0usize;
    while start < run.len() {
        let rest = &run[start..];
        let mut len = rest.len();
        if len > 1 && !rest.chars().any(|c| "~!@#^&|`?%".contains(c)) {
            while len > 1 && (rest.as_bytes()[len - 1] == b'+' || rest.as_bytes()[len - 1] == b'-') {
                len -= 1;
            }
        }
        last = start;
        start += len;
    }
    last
}

/// Position of a prefix operator token: the run of non-blank text that ends just before the
/// operand (skipping blanks and opening parentheses).
pub(super) fn unary_op_pos(src: &SourceMap, operand: &Expr) -> Option<u32> {
    let bytes = src.text().as_bytes();
    let mut i = operand_start(src, operand)?;
    while i > 0 && (is_blank(bytes[i - 1]) || bytes[i - 1] == b'(') {
        i -= 1;
    }
    let end = i;
    while i > 0 && !(is_blank(bytes[i - 1]) || bytes[i - 1] == b'(') {
        i -= 1;
    }
    if i == end {
        None
    } else {
        Some(src.pos_of_byte(i))
    }
}

/// The prefix operator written as `OPERATOR([schema.]op)` straight before `operand`, as the operator name the
/// resolver looks up (`op` for `pg_catalog` or no schema, else `schema.op`, which no built-in operator has)
/// and the position of the `OPERATOR` keyword. `parser::prefix_qualified_operators` replaces such a spelling by
/// one plain prefix token, so the AST operator is not used.
pub(super) fn qualified_prefix_operator(src: &SourceMap, operand: &Expr) -> Option<(String, Option<u32>)> {
    let text = src.text();
    let bytes = text.as_bytes();
    let mut i = operand_start(src, operand)?;
    while i > 0 && is_blank(bytes[i - 1]) {
        i -= 1;
    }
    if i == 0 || bytes[i - 1] != b')' {
        return None;
    }
    let close = i - 1;
    let open = text.get(..close)?.rfind('(')?;
    let before = text.get(..open)?.trim_end();
    let kw_len = "OPERATOR".len();
    if before.len() < kw_len || !before.is_char_boundary(before.len() - kw_len) {
        return None;
    }
    let kw_start = before.len() - kw_len;
    if !before[kw_start..].eq_ignore_ascii_case("OPERATOR") {
        return None;
    }
    if before[..kw_start].chars().next_back().is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    let body = text.get(open + 1..close)?.trim();
    let (schema, op) = match body.rfind('.') {
        Some(dot) => (body[..dot].trim(), body[dot + 1..].trim()),
        None => ("", body),
    };
    if op.is_empty() || !op.chars().all(|c| "+-*/<>=~!@#%^&|`?".contains(c)) {
        return None;
    }
    let name = if schema.is_empty() || schema.eq_ignore_ascii_case("pg_catalog") {
        op.to_string()
    } else {
        format!("{schema}.{op}")
    };
    Some((name, Some(src.pos_of_byte(kw_start))))
}

/// The name and position of a user prefix operator that the parser replaced by a plain `-` token
/// (`parser::spell_operator_runs`): the operator characters right before the operand, when they are
/// not a plain minus (amendment pgarbor-sql-05).
pub(super) fn custom_prefix_operator(src: &SourceMap, op: &sqlparser::ast::UnaryOperator, operand: &Expr) -> Option<(String, Option<u32>)> {
    if !matches!(op, sqlparser::ast::UnaryOperator::Minus) {
        return None;
    }
    let text = src.text();
    let bytes = text.as_bytes();
    let mut i = operand_start(src, operand)?;
    while i > 0 && is_blank(bytes[i - 1]) {
        i -= 1;
    }
    let end = i;
    while i > 0 && "+-*/<>=~!@#%^&|`?".contains(bytes[i - 1] as char) {
        i -= 1;
    }
    let run = text.get(i..end)?;
    if run.is_empty() || run.contains("*/") || run.contains("--") {
        return None;
    }
    // The last operator lexed from the run applies to the operand.
    let last = last_operator_piece(run);
    let name = &run[last..];
    if name.len() < 2 && matches!(name, "-" | "+" | "~" | "@" | "#" | "!") {
        return None;
    }
    if matches!(name, "|/" | "||/" | "!!" | "@-@" | "?-" | "?|") {
        return None;
    }
    Some((name.to_string(), Some(src.pos_of_byte(i + last))))
}

/// Position of the `COLLATE` keyword of `operand COLLATE name`: the first token after the operand's
/// text (PG reports collation conflicts at the COLLATE clause, `CollateClause.location`).
pub(in crate::binder) fn collate_keyword_pos(src: &SourceMap, operand: &Expr) -> Option<u32> {
    let text = src.text();
    let i = skip_blank(text, byte_after_end(src, operand)?);
    let tok = text.get(i..i + "COLLATE".len())?;
    if tok.eq_ignore_ascii_case("COLLATE") {
        Some(src.pos_of_byte(i))
    } else {
        None
    }
}

/// Position of the `COLLATE` keyword written directly before the collation name `name` (a column
/// definition `col type COLLATE name`; PG reports column collation errors at `CollateClause.location`).
pub(in crate::binder) fn collate_keyword_before(src: &SourceMap, name: &sqlparser::ast::ObjectName) -> Option<u32> {
    let start = src.byte_offset(name.0.first()?.as_ident()?.span.start)?;
    let head = src.text().get(..start)?.trim_end();
    let kw = head.len().checked_sub("COLLATE".len())?;
    let tok = head.get(kw..)?;
    tok.eq_ignore_ascii_case("COLLATE").then(|| src.pos_of_byte(kw))
}

/// Position of the type name of a cast: after `::`, or after `AS` in `CAST(e AS t)`.
pub(super) fn type_pos_after(src: &SourceMap, operand: &Expr) -> Option<u32> {
    cast_separator_after(src, operand).map(|i| cast_target_position(src, i))
}

/// Position of the `CAST` keyword of `CAST(operand AS t)`. The operand's span starts at its innermost
/// first token, so the parentheses and `CAST`s that open the operand itself are stepped over.
fn cast_keyword_pos(src: &SourceMap, operand: &Expr) -> Option<u32> {
    fn leading_casts(e: &Expr) -> usize {
        match e {
            Expr::Cast { kind: CastKind::DoubleColon, expr, .. } | Expr::Nested(expr) => leading_casts(expr),
            Expr::Cast { expr, .. } => 1 + leading_casts(expr),
            Expr::BinaryOp { left, .. } => leading_casts(left),
            _ => 0,
        }
    }
    // A typed literal (`point '(1,2)'`, `time with time zone '01:02-08'`) has a span that starts at its
    // string, so the type name written before that string is stepped over as well, whatever its
    // number of words; an `INTERVAL` literal has the one word `interval`.
    let mut type_words = match operand {
        Expr::TypedString { .. } => usize::MAX,
        Expr::Interval(_) => 1,
        _ => 0,
    };
    let bytes = src.text().as_bytes();
    let mut own = leading_casts(operand);
    let mut i = src.byte_offset(operand.span().start)?.min(bytes.len());
    loop {
        while i > 0 && (is_blank(bytes[i - 1]) || bytes[i - 1] == b'(') {
            i -= 1;
        }
        let end = i;
        while i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_') {
            i -= 1;
        }
        let word = src.text().get(i..end)?;
        if word.is_empty() {
            return None;
        }
        if word.eq_ignore_ascii_case("CAST") {
            if own == 0 {
                return Some(src.pos_of_byte(i));
            }
            own -= 1;
            type_words = 0;
        } else if word.eq_ignore_ascii_case("ROW") {
            type_words = 0;
        } else if type_words > 0 {
            type_words -= 1;
        } else {
            return None;
        }
    }
}

fn cast_target_position(src: &SourceMap, separator: usize) -> u32 {
    src.pos_of_byte(skip_blank(src.text(), separator + 2))
}

fn cast_separator_after(src: &SourceMap, operand: &Expr) -> Option<usize> {
    let text = src.text();
    // sqlparser's span of `x::t` ends at `x`, so the separator of an enclosing cast is the next one
    // after the inner cast's (a type name never contains `::` or the word AS).
    if let Expr::Cast { kind: CastKind::DoubleColon, expr, .. } = operand {
        let inner = cast_separator_after(src, expr)? + 2;
        let rest = text.get(inner..)?.as_bytes();
        let word = |b: Option<&u8>| b.is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_');
        return (0..rest.len()).map(|i| (i, &rest[i..])).find_map(|(i, tail)| {
            let is_as = tail.len() >= 2
                && tail[..2].eq_ignore_ascii_case(b"AS")
                && i > 0
                && !word(rest.get(i - 1))
                && !word(tail.get(2));
            (tail.starts_with(b"::") || is_as).then_some(inner + i)
        });
    }
    let span_end = src.byte_offset(operand.span().end)?;
    [Some(span_end), byte_after_end(src, operand)]
        .into_iter()
        .flatten()
        .map(|i| skip_blank(text, i))
        .find(|&i| text.get(i..i + 2).is_some_and(|tok| tok == "::" || tok.eq_ignore_ascii_case("AS")))
}

