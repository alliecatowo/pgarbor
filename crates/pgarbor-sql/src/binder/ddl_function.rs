//! CALL and DO, and the compile-time checks of a PL/pgSQL body (functioncmds.c `ExecuteCallStmt`,
//! `ExecuteDoStmt`; pl_comp.c). `CREATE FUNCTION | PROCEDURE` is in [`super::routine`].
//!
//! `bind_call(b, stmt)` (`Statement::Call(FunctionCall)`): resolve a PROCEDURE by name + argument types
//! (`resolve_function` with kind Procedure; 42883 `procedure p(integer) does not exist`; a function
//! called with CALL: 42809 `f(integer) is not a procedure` HINT `To call a function, use SELECT.`) ->
//! `BoundStatement::Call(BoundCall{procedure, name, args})`, args coerced; OUT args as NULL placeholders.
//! `CALL` resolves against procedure candidates first (`resolve_function`); a matching non-procedure
//! gives 42809, otherwise 42883 / 42725 are re-worded as `procedure ...`. OUT parameters are supplied
//! by the caller as placeholders (positional calls): they are dropped for matching and re-inserted as
//! NULL in the bound argument list.
//!
//! `bind_do(b, ..)`: `DO [LANGUAGE l] 'code'` -> `BoundStatement::Do(BoundDo{language, code})`
//! (`language` defaults to `plpgsql`; unknown language 42704).
use pgarbor_catalog::ext::LanguageEngine;
use pgarbor_catalog::model::{ArgMode, FuncArg, FuncKind, FuncVolatility, Function, Language};
use pgarbor_catalog::{CatalogEnv, StoredExpr};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::{CastContext, ProcKind};
use pgarbor_types::oids;
use pgarbor_types::registry::{is_array_type, is_polymorphic};
use pgarbor_types::resolve::coerce::can_coerce_type;
use pgarbor_types::resolve::func::{resolve_function, signature_string, FuncCall, FuncCandidate, ResolvedFunc};
use pgarbor_types::resolve::polymorphic::{enforce_generic_type_consistency, undetermined_result_detail};
use pgarbor_types::TypeId;
use sqlparser::ast::{
    ArgMode as SqlArgMode, CreateFunction, CreateFunctionBody, DataType, Expr, FunctionArg, FunctionArgExpr,
    FunctionArguments, FunctionBehavior, FunctionCalledOnNull, FunctionDefinitionSetParam, FunctionParallel,
    FunctionReturnType, FunctionSecurity, FunctionSetValue, Ident, ObjectName, ObjectNamePart,
    OperateFunctionArg, ProcedureParam, Statement, Value,
};

use super::coerce::{coerce_strict, coerce_to_specific};
use super::routine::{find_language, BodySource};
use super::context::{Binder, BoundArg, ExprCtx};
use super::expr::{bind_arg, bind_expr};
use super::params::ParamTable;
use super::select::{bind_query, QueryCtx};
use super::stored::{bind_ddl_expr, store_expr, table_expr_scope};
use super::types::resolve_data_type;
use crate::diag::{syntax_error_near, ExprClause};
use super::expr_func::{is_variadic_marker, variadic_call};
use crate::diag;
use crate::ir::{ArrayExpr, BoundCall, BoundCreateFunction, BoundDo, BoundExpr, BoundStatement, CoercionForm, ExprKind, OutputColumn};
use crate::parser::{parse, parse_expr_text, Parsed, RawStatement, UNNAMED_PARAM_MARKER};

/// `pg_language` OIDs (builtin::LANGUAGES).
const LANG_INTERNAL: Oid = 12;
const LANG_C: Oid = 13;
const LANG_SQL: Oid = 14;

/// SQLSTATE 42P13 `invalid_function_definition`.
pub(super) const INVALID_FUNCTION_DEFINITION: SqlState = SqlState(*b"42P13");

/// The position of a `VARIADIC` argument. PG places `ARRAY[..]` at its keyword, which the parser's
/// span of the constructor leaves out.
fn variadic_pos(b: &Binder, e: &Expr) -> Option<u32> {
    let pos = b.pos(e)?;
    if !matches!(e, Expr::Array(a) if a.named) {
        return Some(pos);
    }
    let head: String = b.src.text().chars().take(pos.saturating_sub(1) as usize).collect();
    let head = head.trim_end().strip_suffix('[').map(str::trim_end).unwrap_or(&head);
    let keyword = head.len().checked_sub("ARRAY".len()).and_then(|at| head.get(at..).map(|word| (at, word)));
    match keyword {
        Some((at, word)) if word.eq_ignore_ascii_case("ARRAY") => u32::try_from(head[..at].chars().count() + 1).ok(),
        _ => Some(pos),
    }
}

/// CALL.
pub fn bind_call(b: &mut Binder, stmt: &Statement) -> Result<BoundStatement> {
    let Statement::Call(func) = stmt else {
        return Err(PgError::internal("bind_call: statement is not CALL"));
    };
    bind_call_function(b, func)
}

/// DO (from `ExtraStatement::Do`).
pub fn bind_do(b: &mut Binder, language: Option<&Ident>, code: &str) -> Result<BoundStatement> {
    let name = match language {
        Some(id) => b.ident(id),
        None => "plpgsql".to_string(),
    };
    let lang = find_language(b.env, &name)?;
    // PG ExecuteDoStmt: a language without an inline handler cannot run DO blocks.
    if lang.inline_handler == 0 {
        // The privilege check comes first; for the other languages it is made at execution.
        let graph = pgarbor_catalog::acl::RoleGraph::build(b.env.snapshot(), b.env.database())?;
        pgarbor_catalog::ddl::ext_language::require_code_in_language(&graph, b.env.current_user(), &lang)?;
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("language \"{name}\" does not support inline code execution"),
        ));
    }
    Ok(BoundStatement::Do(BoundDo { language: name, code: code.to_string() }))
}

// ---------------------------------------------------------------- small helpers

pub(super) fn invalid_fn_def(msg: impl Into<String>) -> PgError {
    PgError::new(INVALID_FUNCTION_DEFINITION, msg)
}

/// 0A000 for syntax that PGArbor accepts from sqlparser but does not implement yet.
fn unsupported(what: &str) -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("{what} is not supported by PGArbor yet"))
}

fn at(mut e: PgError, pos: Option<u32>) -> PgError {
    if pos.is_some() {
        e.position = pos;
    }
    e
}

/// Run `f` with an empty table scope pushed, so column references fail with the normal errors
/// instead of XX000 `no open query scope`. The scope is popped on every path.
pub(super) fn with_empty_scope<T>(b: &mut Binder<'_>, f: impl FnOnce(&mut Binder<'_>) -> Result<T>) -> Result<T> {
    table_expr_scope(b, "", &[])?;
    let r = f(b);
    b.scopes.pop();
    r
}

/// Bind a stored default of a catalog function (used when CALL omits a trailing argument).
fn bind_stored_default(b: &mut Binder<'_>, sd: &StoredExpr, ty: Oid) -> Result<BoundExpr> {
    let _names = b.env.enter_stored(&sd.sql, &sd.depends_on);
    b.in_stored_text(|b| {
        with_empty_scope(b, |b| {
            let e = parse_expr_text(&sd.sql)?;
            let bound = bind_expr(b, &e, ExprCtx::column_default())?;
            coerce_strict(b, &BoundArg::new(bound, None), TypeId::of(ty), CastContext::Assignment, CoercionForm::Implicit)
        })
    })
}

/// One token of a PL/pgSQL body, as far as the FETCH check needs it. Comments are dropped; quoted strings
/// and quoted identifiers are reduced to their opening character.
#[derive(Debug, PartialEq)]
enum PlTok {
    /// Lower-cased unquoted word.
    Word(String),
    /// Any other character.
    Other(char),
}

fn is_pl_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Index of the closing `$` of a dollar-quote opening tag starting at `i` (`$$` or `$tag$`, the tag not
/// starting with a digit and not preceded by an identifier character).
fn dollar_tag_end(chars: &[char], i: usize) -> Option<usize> {
    if chars.get(i) != Some(&'$') || (i > 0 && is_pl_ident_char(chars[i - 1])) {
        return None;
    }
    let mut j = i + 1;
    while j < chars.len() && is_pl_ident_char(chars[j]) {
        j += 1;
    }
    let digit_start = chars.get(i + 1).is_some_and(|d| d.is_ascii_digit());
    (chars.get(j) == Some(&'$') && !digit_start).then_some(j)
}

fn tok_is_word(tok: &PlTok, word: &str) -> bool {
    matches!(tok, PlTok::Word(w) if w.as_str() == word)
}

/// Tokens of a PL/pgSQL body, each with the char index of its first character.
fn plpgsql_tokens(text: &str) -> Vec<(usize, PlTok)> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c.is_whitespace() {
            i += 1;
        } else if c == '-' && next == Some('-') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            // Block comments nest (scan.l `xcdepth`).
            let mut depth = 1usize;
            i += 2;
            while depth > 0 && i < chars.len() {
                if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
        } else if c == '\'' || c == '"' {
            out.push((i, PlTok::Other(c)));
            i += 1;
            while i < chars.len() {
                if chars[i] == c {
                    if chars.get(i + 1) == Some(&c) {
                        i += 2;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            i += 1;
        } else if let Some(tag_end) = dollar_tag_end(&chars, i) {
            // Dollar-quoted string `$tag$ ... $tag$` (`$$ ... $$` when the tag is empty).
            let tag: Vec<char> = chars[i..=tag_end].to_vec();
            out.push((i, PlTok::Other('$')));
            let mut k = tag_end + 1;
            while k < chars.len() && !chars[k..].starts_with(&tag) {
                k += 1;
            }
            i = (k + tag.len()).min(chars.len());
        } else if c.is_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len() && is_pl_ident_char(chars[i]) {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect::<String>().to_lowercase();
            out.push((start, PlTok::Word(word)));
        } else {
            out.push((i, PlTok::Other(c)));
            i += 1;
        }
    }
    out
}

/// Whether the tokens after a FETCH keyword name a direction that can return several rows (pl_gram.y
/// `read_fetch_direction` / `complete_direction`: ALL, FORWARD|BACKWARD with anything but FROM|IN after
/// it, or a bare count expression). A bare word is not decided here: it may be a variable or a cursor.
fn fetch_direction_is_multi(after: &[(usize, PlTok)]) -> bool {
    let word_at = |i: usize| match after.get(i) {
        Some((_, PlTok::Word(w))) => Some(w.as_str()),
        _ => None,
    };
    match after.first() {
        Some((_, PlTok::Word(w))) => match w.as_str() {
            "all" => true,
            "forward" | "backward" => !matches!(word_at(1), Some("from" | "in")),
            _ => false,
        },
        Some((_, PlTok::Other(c))) => c.is_ascii_digit() || matches!(*c, '(' | '$' | '\'' | '-' | '+'),
        None => false,
    }
}

/// Char index (in `text`) of the first FETCH statement whose direction can return several rows: the
/// compile-time check of pl_gram.y `stmt_fetch` ("FETCH statement cannot return multiple rows").
/// Only FETCH at a statement start is considered (after `;`, `BEGIN`, `THEN`, `ELSE` or `LOOP`).
fn plpgsql_multi_row_fetch(text: &str) -> Option<usize> {
    let toks = plpgsql_tokens(text);
    for (k, (at, tok)) in toks.iter().enumerate() {
        if !tok_is_word(tok, "fetch") {
            continue;
        }
        let stmt_start = match k.checked_sub(1).map(|p| &toks[p].1) {
            None => true,
            Some(PlTok::Other(';')) => true,
            Some(PlTok::Word(w)) => matches!(w.as_str(), "begin" | "then" | "else" | "loop"),
            Some(PlTok::Other(_)) => false,
        };
        if stmt_start && fetch_direction_is_multi(&toks[k + 1..]) {
            return Some(*at);
        }
    }
    None
}

/// Name of a top-level DECLARE item `name CONSTANT ...` (pl_gram.y `decl_statement`), if it is one.
fn constant_decl_name(decl: &[(usize, PlTok)]) -> Option<&str> {
    match decl {
        [(_, PlTok::Word(name)), (_, second), ..] if tok_is_word(second, "constant") => Some(name.as_str()),
        _ => None,
    }
}

/// Char index and name of the first assignment to a `CONSTANT` variable of the top-level DECLARE section:
/// PG `check_assignable` (pl_gram.y), raised while the body is compiled. Only a plain name at a statement
/// start (after `;`, `BEGIN`, `THEN`, `ELSE` or `LOOP`) followed by `:=` or `=` is an assignment, so a named
/// argument `f(c := 1)` is not matched. A body with a nested DECLARE is not checked, because a nested block
/// may redeclare the name (known gap).
fn plpgsql_constant_assignment(text: &str) -> Option<(usize, String)> {
    let toks = plpgsql_tokens(text);
    if !toks.first().is_some_and(|(_, t)| tok_is_word(t, "declare")) {
        return None;
    }
    let begin = toks.iter().position(|(_, t)| tok_is_word(t, "begin"))?;
    if toks[begin + 1..].iter().any(|(_, t)| tok_is_word(t, "declare")) {
        return None;
    }
    // A duplicate declaration is an earlier compile error, so the body is not reached.
    if plpgsql_duplicate_declaration(text).is_some() {
        return None;
    }
    // Declarations up to BEGIN, split at `;` outside parentheses.
    let mut consts: Vec<&str> = Vec::new();
    let mut depth = 0i32;
    let mut decl_start = 1;
    for k in 1..begin {
        match &toks[k].1 {
            PlTok::Other('(') => depth += 1,
            PlTok::Other(')') => depth -= 1,
            PlTok::Other(';') if depth == 0 => {
                let mut first = decl_start;
                while first < k && tok_is_word(&toks[first].1, "declare") {
                    first += 1;
                }
                consts.extend(constant_decl_name(&toks[first..k]));
                decl_start = k + 1;
            }
            _ => {}
        }
    }
    if consts.is_empty() {
        return None;
    }
    for k in begin + 1..toks.len() {
        let (at, tok) = &toks[k];
        let PlTok::Word(name) = tok else { continue };
        if !consts.contains(&name.as_str()) {
            continue;
        }
        let stmt_start = match k.checked_sub(1).map(|p| &toks[p].1) {
            Some(PlTok::Other(';')) => true,
            Some(PlTok::Word(w)) => matches!(w.as_str(), "begin" | "then" | "else" | "loop"),
            _ => false,
        };
        let assigns = match toks.get(k + 1) {
            Some((_, PlTok::Other('='))) => true,
            Some((colon, PlTok::Other(':'))) => {
                matches!(toks.get(k + 2), Some((eq, PlTok::Other('='))) if *eq == colon + 1)
            }
            _ => false,
        };
        if stmt_start && assigns {
            return Some((*at, name.clone()));
        }
    }
    None
}

/// Char index (of the `NOT` keyword) and name of a declaration in `decl` (the tokens of one DECLARE item, without
/// its `;`) that is `NOT NULL` with no default: PG pl_gram.y `decl_statement` rejects it at compile time. The
/// `NOT NULL` of a declaration follows its type, so it is default-less when nothing follows it. A `NOT NULL`
/// after `=`, `:=` or `DEFAULT` belongs to the default expression. Aliases and cursors are skipped.
fn not_null_without_default(decl: &[(usize, PlTok)]) -> Option<(usize, String)> {
    let [(_, PlTok::Word(name)), rest @ ..] = decl else {
        return None;
    };
    if rest.iter().any(|(_, t)| tok_is_word(t, "alias") || tok_is_word(t, "cursor")) {
        return None;
    }
    for (j, (at, tok)) in rest.iter().enumerate() {
        if matches!(tok, PlTok::Other('=')) || tok_is_word(tok, "default") {
            return None;
        }
        if tok_is_word(tok, "not") && rest.get(j + 1).is_some_and(|(_, t)| tok_is_word(t, "null")) {
            return (j + 2 == rest.len()).then(|| (*at, name.clone()));
        }
    }
    None
}

/// First top-level DECLARE item (in order) that is `NOT NULL` without a default, see [`not_null_without_default`].
/// A DECLARE section with a leading label or a nested block is not checked (known gap).
fn plpgsql_not_null_without_default(text: &str) -> Option<(usize, String)> {
    let toks = plpgsql_tokens(text);
    if !toks.first().is_some_and(|(_, t)| tok_is_word(t, "declare")) {
        return None;
    }
    let begin = toks.iter().position(|(_, t)| tok_is_word(t, "begin")).unwrap_or(toks.len());
    let mut item_start = 1;
    for k in 1..begin {
        if matches!(toks[k].1, PlTok::Other(';')) {
            if let Some(hit) = not_null_without_default(&toks[item_start..k]) {
                return Some(hit);
            }
            item_start = k + 1;
        }
    }
    None
}

/// Char index and length of the first top-level `UNION`, `INTERSECT` or `EXCEPT` in a PL/pgSQL expression. pl_gram.y
/// reads an expression with the `PLpgSQL_Expr` grammar (gram.y), a simple SELECT without set operations, so such a
/// keyword is a syntax error at that keyword. The expressions checked are the right side of an assignment
/// (`x := ...`, `x = ...`), `RETURN expr` (not `RETURN QUERY` / `RETURN NEXT`) and the condition of `IF`, `ELSIF`
/// or `WHILE`. A keyword inside parentheses (a subquery) or inside a CASE expression is not reported.
fn plpgsql_expr_set_op(text: &str) -> Option<(usize, usize)> {
    let toks = plpgsql_tokens(text);
    for (k, (_, tok)) in toks.iter().enumerate() {
        let stmt_start = match k.checked_sub(1).map(|p| &toks[p].1) {
            None => true,
            Some(PlTok::Other(';')) => true,
            Some(PlTok::Word(w)) => matches!(w.as_str(), "begin" | "then" | "else" | "loop"),
            Some(PlTok::Other(_)) => false,
        };
        if !stmt_start {
            continue;
        }
        // First token of the expression, and a keyword that ends it besides `;`.
        let (first, stop) = match tok {
            PlTok::Word(w) if matches!(w.as_str(), "if" | "elsif") => (k + 1, Some("then")),
            PlTok::Word(w) if w.as_str() == "while" => (k + 1, Some("loop")),
            PlTok::Word(w) if w.as_str() == "return" => {
                if matches!(toks.get(k + 1), Some((_, PlTok::Word(n))) if matches!(n.as_str(), "query" | "next")) {
                    continue;
                }
                (k + 1, None)
            }
            PlTok::Word(_) => match (toks.get(k + 1), toks.get(k + 2)) {
                (Some((_, PlTok::Other('='))), _) => (k + 2, None),
                (Some((colon, PlTok::Other(':'))), Some((eq, PlTok::Other('=')))) if *eq == colon + 1 => (k + 3, None),
                _ => continue,
            },
            PlTok::Other(_) => continue,
        };
        let mut depth = 0i32;
        let mut case_depth = 0u32;
        for (at, t) in &toks[first..] {
            match t {
                PlTok::Other('(') => depth += 1,
                PlTok::Other(')') => depth -= 1,
                PlTok::Other(';') => break,
                PlTok::Word(w) if depth == 0 => match w.as_str() {
                    "case" => case_depth += 1,
                    "end" => case_depth = case_depth.saturating_sub(1),
                    "union" | "intersect" | "except" if case_depth == 0 => return Some((*at, w.chars().count())),
                    s if case_depth == 0 && Some(s) == stop => break,
                    _ => {}
                },
                _ => {}
            }
        }
    }
    None
}

/// Char index of the `;` when a PL/pgSQL body starts with `BEGIN` directly followed by `;` (pl_gram.y `pl_block`
/// expects a declaration or a statement after BEGIN, so the `;` is the syntax error). Labels are not stripped.
fn plpgsql_begin_semicolon(text: &str) -> Option<usize> {
    let toks = plpgsql_tokens(text);
    match (toks.first(), toks.get(1)) {
        (Some((_, first)), Some((at, PlTok::Other(';')))) if tok_is_word(first, "begin") => Some(*at),
        _ => None,
    }
}

/// Block labels of a top-level PL/pgSQL body (pl_gram.y `pl_block` -> `check_labels`): the leading `<< label >>` and
/// the label after the final `END`. Returns the char index and name of the END label, and the block's label, when
/// the END label differs from it (or the block has no label). A quoted label is not checked (known gap), and a
/// nested block is not checked.
fn plpgsql_end_label_mismatch(text: &str) -> Option<(usize, String, Option<String>)> {
    let toks = plpgsql_tokens(text);
    let start_label = match toks.as_slice() {
        [(_, PlTok::Other('<')), (_, PlTok::Other('<')), (_, PlTok::Word(l)), (_, PlTok::Other('>')), (_, PlTok::Other('>')), ..] => {
            Some(l.clone())
        }
        [(_, PlTok::Other('<')), (_, PlTok::Other('<')), ..] => return None,
        _ => None,
    };
    let mut end = toks.len();
    if matches!(toks.last(), Some((_, PlTok::Other(';')))) {
        end -= 1;
    }
    let [.., (_, PlTok::Word(end_kw)), (at, PlTok::Word(label))] = &toks[..end] else {
        return None;
    };
    if end_kw.as_str() != "end" || matches!(label.as_str(), "if" | "loop" | "case") {
        return None;
    }
    if start_label.as_deref() == Some(label.as_str()) {
        return None;
    }
    Some((*at, label.clone(), start_label))
}

/// Words that cannot be a block end label (PG pl_reserved_kwlist.h): after a subblock's END, one of these is not a label.
const PLPGSQL_RESERVED_WORDS: &[&str] = &[
    "all", "begin", "by", "case", "declare", "else", "end", "execute", "for", "foreach", "from", "if", "in", "into", "loop",
    "not", "null", "or", "strict", "then", "to", "using", "when", "while",
];

/// Label of the block whose first token (`BEGIN`, or `DECLARE` of its section) is `toks[k]`: a `<< label >>` just before it.
fn plpgsql_block_label_before(toks: &[(usize, PlTok)], k: usize) -> Option<String> {
    match k.checked_sub(5).and_then(|s| toks.get(s..k)) {
        Some([(_, PlTok::Other('<')), (_, PlTok::Other('<')), (_, PlTok::Word(l)), (_, PlTok::Other('>')), (_, PlTok::Other('>'))]) => {
            Some(l.clone())
        }
        _ => None,
    }
}

/// Char index and error of a subblock END whose end label is wrong (pl_gram.y `pl_block` -> `check_labels`, run when the
/// subblock's END is parsed). After the END of a subblock, a word that is not reserved is its end label: it must be the
/// subblock's own label, else PG reports it (`RETURN` after an unterminated subblock END is taken as a label). The
/// outermost block is checked by `plpgsql_end_label_mismatch`. Open IF, LOOP and CASE constructs are tracked on the
/// stack so an END that closes them (`END IF`, `END LOOP`, `END CASE`) or a CASE expression's END is not a block END.
fn plpgsql_nested_end_label(text: &str) -> Option<(usize, PgError)> {
    let toks = plpgsql_tokens(text);
    // One entry per open construct: `Some((label, outermost))` for a block, `None` for IF, LOOP and CASE.
    let mut open: Vec<Option<(Option<String>, bool)>> = Vec::new();
    let mut declare_label: Option<String> = None;
    for (k, (_, tok)) in toks.iter().enumerate() {
        let PlTok::Word(word) = tok else { continue };
        let prev = k.checked_sub(1).map(|p| &toks[p].1);
        let after_end = matches!(prev, Some(PlTok::Word(w)) if w.as_str() == "end");
        let stmt_start = match prev {
            None | Some(PlTok::Other(';')) => true,
            Some(PlTok::Word(w)) => matches!(w.as_str(), "begin" | "then" | "else" | "loop"),
            Some(PlTok::Other(_)) => false,
        };
        match word.as_str() {
            "declare" => declare_label = plpgsql_block_label_before(&toks, k),
            "begin" => {
                let label = declare_label.take().or_else(|| plpgsql_block_label_before(&toks, k));
                let outermost = open.is_empty();
                open.push(Some((label, outermost)));
            }
            "loop" | "case" if !after_end => open.push(None),
            "if" if !after_end && stmt_start => open.push(None),
            "end" => {
                let popped = open.pop().flatten();
                let closes_statement = match toks.get(k + 1) {
                    Some((_, PlTok::Word(w))) => matches!(w.as_str(), "if" | "loop" | "case"),
                    _ => false,
                };
                if closes_statement {
                    continue;
                }
                let Some((label, false)) = popped else { continue };
                let Some((name_at, PlTok::Word(name))) = toks.get(k + 1) else { continue };
                if PLPGSQL_RESERVED_WORDS.contains(&name.as_str()) {
                    continue;
                }
                let msg = match &label {
                    Some(start) if start == name => continue,
                    Some(start) => format!("end label \"{name}\" differs from block's label \"{start}\""),
                    None => format!("end label \"{name}\" specified for unlabeled block"),
                };
                return Some((*name_at, PgError::new(SqlState::SYNTAX_ERROR, msg)));
            }
            _ => {}
        }
    }
    None
}

/// Name (lower-cased) and char index of each top-level DECLARE item of `toks[..begin]`, in order. The first
/// token of an item is its name; items are split at `;` outside parentheses. Expects `toks[0]` to be DECLARE.
fn declared_names(toks: &[(usize, PlTok)], begin: usize) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut item_start = 1;
    for k in 1..begin {
        match &toks[k].1 {
            PlTok::Other('(') => depth += 1,
            PlTok::Other(')') => depth -= 1,
            PlTok::Other(';') if depth == 0 => {
                // pl_gram.y `decl_stmt` accepts useless extra `DECLARE` keywords before an item.
                let mut first = item_start;
                while first < k && tok_is_word(&toks[first].1, "declare") {
                    first += 1;
                }
                if let Some((at, PlTok::Word(name))) = toks.get(first).filter(|_| first < k) {
                    out.push((*at, name.as_str()));
                }
                item_start = k + 1;
            }
            _ => {}
        }
    }
    out
}

/// Char index (of the name) and name of the first top-level DECLARE item whose name an earlier item of the same
/// section already declared. PG pl_gram.y reports it while the declarations compile ("duplicate declaration").
/// Names are compared as unquoted identifiers (lower-cased); a nested block is not checked.
fn plpgsql_duplicate_declaration(text: &str) -> Option<(usize, String)> {
    let toks = plpgsql_tokens(text);
    if !toks.first().is_some_and(|(_, t)| tok_is_word(t, "declare")) {
        return None;
    }
    let begin = toks.iter().position(|(_, t)| tok_is_word(t, "begin")).unwrap_or(toks.len());
    let mut seen: Vec<&str> = Vec::new();
    for (at, name) in declared_names(&toks, begin) {
        if seen.contains(&name) {
            return Some((at, name.to_string()));
        }
        seen.push(name);
    }
    None
}

/// Char index and error of the first `OPEN name` of the body on a cursor declared at top level with an explicit
/// query whose arguments do not match its declaration: PG pl_gram.y `read_cursor_args` reports "has arguments",
/// "has no arguments", "not enough arguments" and "too many arguments" (42601) while the OPEN parses. The index
/// is that of the token PG's cursor sits on (the token after the name, the `(`, the closing `)` or the surplus
/// `,`). Only unquoted names are handled.
fn plpgsql_cursor_args(text: &str) -> Option<(usize, PgError)> {
    let toks = plpgsql_tokens(text);
    if !toks.first().is_some_and(|(_, t)| tok_is_word(t, "declare")) {
        return None;
    }
    let begin = toks.iter().position(|(_, t)| tok_is_word(t, "begin"))?;
    // (name, declared argument count) of each cursor declaration.
    let mut cursors: Vec<(&str, usize)> = Vec::new();
    let mut depth = 0i32;
    let mut item_start = 1;
    for k in 1..begin {
        match &toks[k].1 {
            PlTok::Other('(') => depth += 1,
            PlTok::Other(')') => depth -= 1,
            PlTok::Other(';') if depth == 0 => {
                let item = &toks[item_start..k];
                item_start = k + 1;
                let Some((_, PlTok::Word(name))) = item.first() else { continue };
                let Some(c) = item.iter().take(4).position(|(_, t)| tok_is_word(t, "cursor")) else { continue };
                if c == 0 {
                    continue;
                }
                let mut nargs = 0;
                if matches!(item.get(c + 1), Some((_, PlTok::Other('(')))) {
                    let mut d = 0i32;
                    nargs = 1;
                    for (_, t) in &item[c + 1..] {
                        match t {
                            PlTok::Other('(') => d += 1,
                            PlTok::Other(')') => {
                                d -= 1;
                                if d == 0 {
                                    break;
                                }
                            }
                            PlTok::Other(',') if d == 1 => nargs += 1,
                            _ => {}
                        }
                    }
                }
                cursors.push((name.as_str(), nargs));
            }
            _ => {}
        }
    }
    if cursors.is_empty() {
        return None;
    }
    let syntax = |msg: String| PgError::new(SqlState::SYNTAX_ERROR, msg);
    for k in begin + 1..toks.len() {
        if !tok_is_word(&toks[k].1, "open") || !plpgsql_stmt_start(&toks, k) {
            continue;
        }
        let Some((_, PlTok::Word(name))) = toks.get(k + 1) else { continue };
        let Some(&(_, nargs)) = cursors.iter().find(|(n, _)| *n == name.as_str()) else { continue };
        let Some((next_at, next)) = toks.get(k + 2) else { continue };
        let is_paren = matches!(next, PlTok::Other('('));
        if nargs == 0 {
            if is_paren {
                return Some((*next_at, syntax(format!("cursor \"{name}\" has no arguments"))));
            }
            continue;
        }
        if !is_paren {
            return Some((*next_at, syntax(format!("cursor \"{name}\" has arguments"))));
        }
        let mut d = 0i32;
        let mut commas = 0usize;
        for (at, t) in &toks[k + 2..] {
            match t {
                PlTok::Other('(') => d += 1,
                PlTok::Other(')') => {
                    d -= 1;
                    if d == 0 {
                        if commas + 1 < nargs {
                            return Some((*at, syntax(format!("not enough arguments for cursor \"{name}\""))));
                        }
                        break;
                    }
                }
                PlTok::Other(',') if d == 1 => {
                    commas += 1;
                    if commas == nargs {
                        return Some((*at, syntax(format!("too many arguments for cursor \"{name}\""))));
                    }
                }
                PlTok::Other(';') => break,
                _ => {}
            }
        }
    }
    None
}

/// Whether the token at `k` starts a statement: it follows `;`, `BEGIN`, `THEN`, `ELSE` or `LOOP`.
fn plpgsql_stmt_start(toks: &[(usize, PlTok)], k: usize) -> bool {
    match k.checked_sub(1).map(|p| &toks[p].1) {
        Some(PlTok::Other(';')) => true,
        Some(PlTok::Word(w)) => matches!(w.as_str(), "begin" | "then" | "else" | "loop"),
        _ => false,
    }
}

/// Whether the tokens after `toks[k]` are the assignment operator `:=`. A bare `=` is not used: after THEN or
/// ELSE it may be a SQL comparison inside a CASE expression.
fn plpgsql_assign_op_after(toks: &[(usize, PlTok)], k: usize) -> bool {
    match (toks.get(k + 1), toks.get(k + 2)) {
        (Some((colon, PlTok::Other(':'))), Some((eq, PlTok::Other('=')))) => *eq == colon + 1,
        _ => false,
    }
}

/// Special variables of the PL/pgSQL namespace (FOUND, SQLSTATE, SQLERRM, NEW/OLD, TG_* and PG_* names); they are
/// never reported as undeclared, so the check stays on the ordinary variables.
fn plpgsql_builtin_var(name: &str) -> bool {
    matches!(name, "found" | "sqlstate" | "sqlerrm" | "new" | "old") || name.starts_with("pg_") || name.starts_with("tg_")
}

/// Char index and name of the first assignment `name := ...` (or `name = ...`) at a statement start of the body
/// whose name is not a known variable: PG pl_gram.y `plpgsql_parse_word` reports it while the body compiles
/// ("\"name\" is not a known variable"). Known variables are the parameters (`params`, lower-cased here), the
/// top-level DECLARE names, FOR/FOREACH loop variables and the special variables. A body with a labelled DECLARE
/// section or a nested DECLARE is not checked, because its block structure is not tracked (known gap).
fn plpgsql_undeclared_assignment(text: &str, params: &[&str]) -> Option<(usize, String)> {
    let toks = plpgsql_tokens(text);
    let begin = toks.iter().position(|(_, t)| tok_is_word(t, "begin"))?;
    if toks[begin + 1..].iter().any(|(_, t)| tok_is_word(t, "declare")) {
        return None;
    }
    let declares = toks[..begin].iter().any(|(_, t)| tok_is_word(t, "declare"));
    if declares && !toks.first().is_some_and(|(_, t)| tok_is_word(t, "declare")) {
        return None;
    }
    let mut known: Vec<String> = params.iter().map(|p| p.to_lowercase()).collect();
    if declares {
        known.extend(declared_names(&toks, begin).into_iter().map(|(_, n)| n.to_string()));
    }
    for k in 0..toks.len() {
        if tok_is_word(&toks[k].1, "for") || tok_is_word(&toks[k].1, "foreach") {
            if let Some((_, PlTok::Word(w))) = toks.get(k + 1) {
                known.push(w.clone());
            }
        }
    }
    for k in begin + 1..toks.len() {
        let (at, tok) = &toks[k];
        let PlTok::Word(name) = tok else { continue };
        if !plpgsql_stmt_start(&toks, k) || !plpgsql_assign_op_after(&toks, k) {
            continue;
        }
        if known.iter().any(|n| n == name) || plpgsql_builtin_var(name) {
            continue;
        }
        return Some((*at, name.clone()));
    }
    None
}

/// Words that can start a PL/pgSQL statement: its own keywords and the SQL command keywords a statement may begin with.
const PLPGSQL_STMT_WORDS: &[&str] = &[
    "abort", "alter", "analyse", "analyze", "assert", "begin", "call", "case", "checkpoint", "close", "cluster",
    "comment", "commit", "continue", "copy", "create", "deallocate", "declare", "delete", "discard", "do", "drop",
    "else", "elseif", "elsif", "end", "exception", "exit", "execute", "explain", "fetch", "for", "foreach", "get", "grant", "if",
    "import", "insert", "listen", "load", "lock", "loop", "merge", "move", "notify", "null", "open", "perform",
    "prepare", "raise", "reassign", "refresh", "reindex", "release", "reset", "return", "revoke", "rollback",
    "savepoint", "security", "select", "set", "show", "start", "table", "truncate", "unlisten", "update", "vacuum",
    "values", "when", "while", "with",
];

/// Char index and error of the first statement of a PL/pgSQL body that the statement grammar rejects without the SQL
/// parser: a statement word that is neither a PL/pgSQL nor a SQL command keyword (`SELEC 1;`) is a syntax error at that
/// word. Only the words after `;`, `BEGIN` or `LOOP` are statement starts (a word after `THEN` or `ELSE` may be a CASE
/// expression), and DECLARE sections are skipped. The error's position is not set.
fn plpgsql_statement_syntax(text: &str) -> Option<(usize, PgError)> {
    let toks = plpgsql_tokens(text);
    let chars: Vec<char> = text.chars().collect();
    let mut in_declare = false;
    for (k, (at, tok)) in toks.iter().enumerate() {
        let PlTok::Word(word) = tok else { continue };
        match word.as_str() {
            "declare" => in_declare = true,
            "begin" => in_declare = false,
            _ => {}
        }
        if in_declare {
            continue;
        }
        if word.as_str() == "return" {
            if let Some(found) = return_expr_syntax(&chars, &toks, k) {
                return Some(found);
            }
            continue;
        }
        let stmt_start = match k.checked_sub(1).map(|p| &toks[p].1) {
            Some(PlTok::Other(';')) => true,
            // The `loop` of `END LOOP label` opens nothing: the word after it is the end label.
            Some(PlTok::Word(w)) if w.as_str() == "loop" => {
                !matches!(k.checked_sub(2).map(|p| &toks[p].1), Some(PlTok::Word(e)) if e.as_str() == "end")
            }
            Some(PlTok::Word(w)) => w.as_str() == "begin",
            _ => false,
        };
        if !stmt_start || PLPGSQL_STMT_WORDS.contains(&word.as_str()) {
            continue;
        }
        // A plain name followed by an assignment target part (`:=`, `=`, `.field`, `[subscript]`) is an assignment.
        let assigned = match toks.get(k + 1) {
            Some((_, PlTok::Other(c))) => matches!(*c, ':' | '=' | '.' | '['),
            _ => false,
        };
        if assigned {
            continue;
        }
        let token: String = chars.iter().skip(*at).take_while(|c| is_pl_ident_char(**c)).collect();
        return Some((*at, syntax_error_near(&token, None)));
    }
    None
}

/// Syntax error of the RETURN statement at `toks[k]`. PL/pgSQL reads the expression up to the `;` and parses it as
/// `SELECT <expr>`, so the SQL parser's 42601 error is reported. The char index is the body token at the error, or the
/// `;` when the expression ends early (`syntax error at end of input`). `RETURN QUERY` and `RETURN NEXT` are not
/// expressions, and an empty `RETURN;` has none.
fn return_expr_syntax(chars: &[char], toks: &[(usize, PlTok)], k: usize) -> Option<(usize, PgError)> {
    if matches!(toks.get(k + 1), Some((_, PlTok::Word(w))) if matches!(w.as_str(), "query" | "next")) {
        return None;
    }
    let after = toks[k].0 + "return".len();
    let semi = toks[k + 1..].iter().find(|(_, t)| matches!(t, PlTok::Other(';')))?.0;
    let expr: String = chars.iter().skip(after).take(semi.saturating_sub(after)).collect();
    if expr.trim().is_empty() {
        return None;
    }
    let err = parse(&format!("SELECT {expr}")).err()?;
    if err.sqlstate != SqlState::SYNTAX_ERROR {
        return None;
    }
    // "SELECT " is 7 characters and positions are 1-based, so the offset in the expression is `position - 8`.
    let idx = match err.position {
        Some(p) => (after + (p as usize).saturating_sub(8)).min(semi),
        None => semi,
    };
    Some((idx, err))
}

/// SQLSTATE 22005 `error_in_assignment`.
const ERROR_IN_ASSIGNMENT: SqlState = SqlState(*b"22005");

/// Char index of the `/*` that opens a block comment left unterminated in a PL/pgSQL body (PG scan.l). Block comments
/// nest, so an unmatched opener swallows the rest of the body. Quoted strings, dollar-quoted strings and `--` line
/// comments are skipped the way the scanner skips them, so an opener inside them is not a comment.
fn plpgsql_unterminated_comment(text: &str) -> Option<usize> {
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '-' && chars.get(i + 1) == Some(&'-') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            let start = i;
            let mut depth = 1usize;
            i += 2;
            while depth > 0 && i < chars.len() {
                if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if depth > 0 {
                return Some(start);
            }
        } else if c == '\'' || c == '"' {
            i += 1;
            while i < chars.len() {
                if chars[i] == c {
                    if chars.get(i + 1) == Some(&c) {
                        i += 2;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            i += 1;
        } else if let Some(tag_end) = dollar_tag_end(&chars, i) {
            let tag: Vec<char> = chars[i..=tag_end].to_vec();
            let mut k = tag_end + 1;
            while k < chars.len() && !chars[k..].starts_with(&tag) {
                k += 1;
            }
            i = k + tag.len();
        } else {
            i += 1;
        }
    }
    None
}

/// PL/pgSQL compile of a body (`check_plpgsql_compile`), after the lexical check of PG scan.l: an unterminated block
/// comment is raised when the scanner reaches it, so only the text before it is compiled first, and the comment's
/// `unterminated /* comment` 42601 error follows if none of those checks fail.
pub(super) fn check_plpgsql_body(b: &Binder<'_>, f: &Function, src: &BodySource, lang: &Language) -> Result<()> {
    if lang.engine() != LanguageEngine::PlPgSql {
        return Ok(());
    }
    let text = src.text.as_str();
    let names: Vec<&str> = f.args.iter().map(|a| a.name.as_str()).collect();
    let Some(open) = plpgsql_unterminated_comment(text) else {
        check_plpgsql_compile(src, text, &names)?;
    // The real parser has the last word (EXIT / CONTINUE label rules and whatever the scans above miss).
    let parsed = crate::plpgsql::parse_body(text);
    if let Ok(parsed_fn) = &parsed {
        check_plpgsql_type_anchors(b, &parsed_fn.block, &names, &f.name)?;
        check_plpgsql_returns(f, src, &parsed_fn.block)?;
    }
    if let Err(pe) = parsed {
        let mut err = pe.error;
        err.position = None;
        err.internal_position = None;
        err.internal_query = None;
        if let Some(off) = pe.offset {
            let idx = text.get(..off.min(text.len())).map_or(0, |s| s.chars().count());
            err.position = src.position(idx);
        } else {
            // A compile error without a cursor (PG `plpgsql_error_callback`): CONTEXT names the line.
            let line = text.get(..pe.near.min(text.len())).map_or(1, |s| s.matches('\n').count() + 1);
            err = err.with_context_line(format!("compilation of PL/pgSQL function \"{}\" near line {line}", f.name));
        }
        return Err(err);
    }
        return Ok(());
    };
    let before: String = text.chars().take(open).collect();
    check_plpgsql_compile(src, &before, &names)?;
    let near: String = text.chars().skip(open).collect();
    Err(PgError::syntax(
        format!("unterminated /* comment at or near \"{near}\""),
        src.position(open),
    ))
}

/// PG refuses a RETURN that does not fit the routine while it compiles the body.
fn check_plpgsql_returns(f: &Function, src: &BodySource, block: &crate::plpgsql::PlBlock) -> Result<()> {
    let has_out = f.args.iter().any(|a| matches!(a.mode, ArgMode::Out | ArgMode::InOut | ArgMode::Table));
    let is_procedure = f.kind == FuncKind::Procedure;
    // A procedure and a function with OUT parameters take no value whatever their result type is.
    let shape = crate::plpgsql::ReturnShape {
        retset: f.retset,
        has_out,
        is_procedure,
        is_void: f.ret == pgarbor_types::oids::VOID,
    };
    let Some((offset, mut err)) = shape.check_block(block, &src.text) else { return Ok(()) };
    let idx = src.text.get(..offset.min(src.text.len())).map_or(0, |s| s.chars().count());
    err.position = src.position(idx);
    Err(err)
}

/// PL/pgSQL compile-time checks made without a PL/pgSQL parser (the PL/pgSQL interpreter is not
/// implemented, so only the duplicate declaration rule, the NOT NULL default rule, the undeclared assignment rule,
/// the statement syntax and RETURN expression rules, the FETCH direction rule, the CONSTANT assignment rule and the
/// top-level set-operation rule are enforced; other
/// bodies are stored unchecked). The earliest error in the body is reported, as PG compiles in order.
fn check_plpgsql_compile(src: &BodySource, text: &str, names: &[&str]) -> Result<()> {
    // pl_gram.y `pl_block`: a `;` right after the opening BEGIN is a syntax error. No earlier token can fail, so
    // this is the first body error whenever it is present.
    if let Some(idx) = plpgsql_begin_semicolon(text) {
        return Err(syntax_error_near(";", src.position(idx)));
    }
    // Declarations compile before the body, so the NOT NULL and duplicate rules are checked first, in order.
    let not_null = plpgsql_not_null_without_default(text);
    if let Some((idx, name)) = plpgsql_duplicate_declaration(text).filter(|(d, _)| not_null.as_ref().map_or(true, |(n, _)| d < n)) {
        let mut err = PgError::new(SqlState::SYNTAX_ERROR, format!("duplicate declaration at or near \"{name}\""));
        err.position = src.position(idx);
        return Err(err);
    }
    if let Some((idx, name)) = not_null {
        let msg = format!("variable \"{name}\" must have a default value, since it's declared NOT NULL");
        let mut err = PgError::new(SqlState::NULL_VALUE_NOT_ALLOWED, msg);
        err.position = src.position(idx);
        return Err(err);
    }
    let fetch = plpgsql_multi_row_fetch(text);
    let before_fetch = |idx: usize| fetch.map_or(true, |f| idx < f);
    // An undeclared assignment is raised when its statement compiles, so it is the earliest body error when it
    // comes first (the other checks below are filtered against it).
    let undeclared = plpgsql_undeclared_assignment(text, names);
    let before_undeclared = |idx: usize| undeclared.as_ref().map_or(true, |(u, _)| idx < *u);
    // A statement syntax error, or a wrong subblock END label, is raised when its statement is parsed, so the checks
    // after it are not reported.
    let syntax = match (plpgsql_statement_syntax(text), plpgsql_nested_end_label(text)) {
        (Some(s), Some(n)) => Some(if n.0 < s.0 { n } else { s }),
        (s, n) => s.or(n),
    };
    let syntax = match (syntax, plpgsql_cursor_args(text)) {
        (Some(s), Some(c)) => Some(if c.0 < s.0 { c } else { s }),
        (s, c) => s.or(c),
    };
    let before_syntax = |idx: usize| syntax.as_ref().map_or(true, |(s, _)| idx < *s);
    let constant = plpgsql_constant_assignment(text)
        .filter(|(idx, _)| before_fetch(*idx) && before_undeclared(*idx) && before_syntax(*idx));
    // A top-level set operation is a syntax error at compile time, in statement order with the other checks.
    let set_op = plpgsql_expr_set_op(text).filter(|&(idx, _)| {
        before_fetch(idx)
            && before_undeclared(idx)
            && before_syntax(idx)
            && constant.as_ref().map_or(true, |(c, _)| idx < *c)
    });
    if let Some((idx, len)) = set_op {
        let token: String = text.chars().skip(idx).take(len).collect();
        return Err(syntax_error_near(&token, src.position(idx)));
    }
    if let Some((idx, name)) = undeclared.filter(|(u, _)| {
        before_fetch(*u)
            && before_syntax(*u)
            && constant.as_ref().map_or(true, |(c, _)| u < c)
            && set_op.map_or(true, |(s, _)| *u < s)
    }) {
        let mut err = PgError::new(SqlState::SYNTAX_ERROR, format!("\"{name}\" is not a known variable"));
        err.position = src.position(idx);
        return Err(err);
    }
    if let Some((idx, name)) = constant {
        let mut err = PgError::new(ERROR_IN_ASSIGNMENT, format!("variable \"{name}\" is declared CONSTANT"));
        err.position = src.position(idx);
        return Err(err);
    }
    if let Some(idx) = fetch.filter(|f| before_syntax(*f)) {
        let mut err = PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "FETCH statement cannot return multiple rows");
        err.position = src.position(idx);
        return Err(err);
    }
    if let Some((idx, mut err)) = syntax {
        err.position = src.position(idx);
        return Err(err);
    }
    // check_labels runs when the outermost block's END is parsed, after every statement of the body.
    if let Some((idx, label, block)) = plpgsql_end_label_mismatch(text) {
        let msg = match block {
            Some(start) => format!("end label \"{label}\" differs from block's label \"{start}\""),
            None => format!("end label \"{label}\" specified for unlabeled block"),
        };
        let mut err = PgError::new(SqlState::SYNTAX_ERROR, msg);
        err.position = src.position(idx);
        return Err(err);
    }
    Ok(())
}

/// `table.column%TYPE` anchors of a block's declarations must name an existing column (the compile of
/// PG's validator resolves them): 42703 `column "c" of relation "t" does not exist`. Anchors whose
/// first name is a variable or parameter, or that do not name a relation, are left to run time.
fn check_plpgsql_type_anchors(b: &Binder<'_>, block: &crate::plpgsql::PlBlock, params: &[&str], fname: &str) -> Result<()> {
    use crate::plpgsql::{PlDecl, PlType};
    let mut declared: Vec<&str> = params.to_vec();
    for d in &block.decls {
        match d {
            PlDecl::Var { name, ty: PlType::VarType { name: path, .. }, line, .. } => {
                if path.len() >= 2 && !declared.contains(&path[0].as_str()) {
                    let (schema, table, column) = match path.as_slice() {
                        [t, c] => (None, t.as_str(), c.as_str()),
                        [s, t, c] => (Some(s.as_str()), t.as_str(), c.as_str()),
                        _ => (None, "", ""),
                    };
                    if !table.is_empty() {
                        let found = b.env.resolve_relation(schema, table);
                        if let Err(e) = &found {
                            if e.sqlstate == SqlState::INSUFFICIENT_PRIVILEGE {
                                let line = format!("compilation of PL/pgSQL function \"{fname}\" near line {line}");
                                return Err(e.clone().with_context_line(line));
                            }
                        }
                        if let Ok(rel) = found {
                            if rel.column_by_name(column).is_none() {
                                return Err(PgError::new(
                                    SqlState::UNDEFINED_COLUMN,
                                    format!("column \"{column}\" of relation \"{}\" does not exist", rel.name),
                                )
                                .with_context_line(format!("compilation of PL/pgSQL function \"{fname}\" near line {line}")));
                            }
                        }
                    }
                }
                declared.push(name.as_str());
            }
            PlDecl::Var { name, .. } | PlDecl::Alias { name, .. } | PlDecl::Cursor { name, .. } => declared.push(name.as_str()),
        }
    }
    for st in &block.body {
        if let crate::plpgsql::PlStmtKind::Block(inner) = &st.kind {
            check_plpgsql_type_anchors(b, inner, &declared, fname)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- CALL

/// Number of declared parameters that are OUT-only, when the call lists one value per declared
/// parameter (PG: CALL requires placeholders for OUT arguments).
/// Which call arguments are OUT-parameter placeholders of candidate `c` (PG 14+: CALL passes every
/// OUT argument). Positional arguments take the declared positions; a named argument is a
/// placeholder when it names an OUT parameter. `None` when `c` has no OUT parameter or the call does
/// not supply each of them exactly once.
fn out_placeholders(env: &CatalogEnv, c: &FuncCandidate, names: &[Option<String>]) -> Option<Vec<bool>> {
    let f = env.snapshot().function(c.oid)?;
    let nout = f.args.iter().filter(|a| a.mode == ArgMode::Out).count();
    if nout == 0 {
        return None;
    }
    let mut drop = Vec::with_capacity(names.len());
    for (i, n) in names.iter().enumerate() {
        let is_out = match n {
            None => f.args.get(i).is_some_and(|a| a.mode == ArgMode::Out),
            Some(n) => f.args.iter().any(|a| a.mode == ArgMode::Out && a.name == *n),
        };
        drop.push(is_out);
    }
    if drop.iter().filter(|d| **d).count() != nout {
        return None;
    }
    Some(drop)
}

/// PG matches CALL arguments against all arguments including OUT ones: each argument supplied for
/// an OUT parameter must convert to its type implicitly.
fn out_args_coercible(env: &CatalogEnv, c: &FuncCandidate, names: &[Option<String>], arg_oids: &[Oid], drop: &[bool]) -> bool {
    let Some(f) = env.snapshot().function(c.oid) else { return false };
    for (i, d) in drop.iter().enumerate() {
        if !*d {
            continue;
        }
        let decl = match &names[i] {
            None => f.args.get(i),
            Some(n) => f.args.iter().find(|a| a.mode == ArgMode::Out && a.name == *n),
        };
        let Some(decl) = decl else { return false };
        if !can_coerce_type(env, &[arg_oids[i]], &[decl.type_oid], CastContext::Implicit).unwrap_or(false) {
            return false;
        }
    }
    true
}

/// Types of every declared argument (IN and OUT, in order): PG's `proallargtypes` view of a procedure.
fn all_arg_types(env: &CatalogEnv, oid: Oid) -> Vec<Oid> {
    env.snapshot().function(oid).map(|f| f.args.iter().map(|a| a.type_oid).collect()).unwrap_or_default()
}

/// True when procedure candidate `c` has OUT parameters.
fn has_out_params(env: &CatalogEnv, c: &FuncCandidate) -> bool {
    env.snapshot().function(c.oid).is_some_and(|f| f.args.iter().any(|a| a.mode == ArgMode::Out))
}

fn bind_call_function(b: &mut Binder<'_>, func: &sqlparser::ast::Function) -> Result<BoundStatement> {
    let env: &CatalogEnv = b.env;
    let qn = b.qual(&func.name)?;
    let name_pos = b.pos(&func.name);
    let list: &[FunctionArg] = match &func.args {
        FunctionArguments::List(l) => l.args.as_slice(),
        FunctionArguments::None => {
            // `CALL p` without parentheses: the grammar needs the argument list.
            let len = b.src.text().chars().count() as u32;
            return Err(PgError::syntax("syntax error at end of input", Some(len + 1)));
        }
        FunctionArguments::Subquery(_) => return Err(unsupported("CALL with a subquery argument")),
    };

    let ctx = ExprCtx {
        clause: ExprClause::Other("CALL arguments"),
        aggs_ok: false,
        windows_ok: false,
        srf_ok: false,
        sublinks_ok: true,
        columns_ok: true,
    };
    // `CALL p(VARIADIC arr)`: the keyword is only allowed on the last argument (PG grammar).
    let variadic_kw = variadic_call(func, name_pos)?;
    let mut args: Vec<BoundArg> = Vec::with_capacity(list.len());
    let mut names: Vec<Option<String>> = Vec::with_capacity(list.len());
    let mut seen_named = false;
    for a in list {
        if is_variadic_marker(a) {
            // The VARIADIC marker is a positional argument that also sets the keyword flag.
            let (FunctionArg::Named { arg: FunctionArgExpr::Expr(e), .. }
            | FunctionArg::ExprNamed { arg: FunctionArgExpr::Expr(e), .. }) = a
            else {
                return Err(unsupported("this CALL argument form"));
            };
            if seen_named {
                return Err(diag::syntax("positional argument cannot follow named argument", variadic_pos(b, e)));
            }
            args.push(bind_arg(b, e, ctx)?);
            names.push(None);
            continue;
        }
        match a {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => {
                if seen_named {
                    return Err(diag::syntax("positional argument cannot follow named argument", b.pos(e)));
                }
                args.push(bind_arg(b, e, ctx)?);
                names.push(None);
            }
            FunctionArg::Named { name, arg: FunctionArgExpr::Expr(e), .. }
            | FunctionArg::ExprNamed { name: Expr::Identifier(name), arg: FunctionArgExpr::Expr(e), .. } => {
                seen_named = true;
                let n = b.ident(name);
                args.push(bind_arg(b, e, ctx)?);
                names.push(Some(n));
            }
            _ => return Err(unsupported("this CALL argument form")),
        }
    }
    let named = names.iter().any(|n| n.is_some());
    let arg_oids: Vec<Oid> = args.iter().map(|a| a.ty().oid).collect();
    // PG `func_signature_string` keeps the written qualifier: `procedure s1.p(integer) does not exist`.
    let sig = if named {
        // PG `func_signature_string`: named arguments print as `name => type`.
        let parts: Vec<String> = names
            .iter()
            .zip(arg_oids.iter())
            .map(|(n, t)| {
                let tn = pgarbor_types::names::display_name(env, *t);
                match n {
                    Some(n) => format!("{n} => {tn}"),
                    None => tn,
                }
            })
            .collect();
        format!("{}({})", qn.display(), parts.join(", "))
    } else {
        signature_string(env, &qn.display(), &arg_oids)?
    };
    let call = FuncCall {
        name: qn.name.clone(),
        arg_types: arg_oids.clone(),
        arg_names: names.clone(),
        variadic_keyword: variadic_kw,
    };
    let all = env.function_candidates(qn.schema.as_deref(), &qn.name).map_err(|e| at(e, name_pos))?;
    let all_procs: Vec<FuncCandidate> = all.iter().filter(|c| matches!(c.kind, ProcKind::Procedure)).cloned().collect();
    // Procedures with OUT parameters only match calls that pass their OUT arguments (second pass).
    let procs: Vec<FuncCandidate> = all_procs.iter().filter(|c| !has_out_params(env, c)).cloned().collect();

    // Procedures first; then procedures with OUT placeholders dropped (positional calls only).
    let no_drop = vec![false; args.len()];
    let mut plan: Option<(ResolvedFunc, Vec<bool>)> = None;
    let mut first_err: Option<PgError> = None;
    match resolve_function(env, &call, &procs) {
        Ok(r) => plan = Some((r, no_drop)),
        Err(e) => first_err = Some(e),
    }
    if let Some((r, _)) = &plan {
        // An OUT-parameter overload with the same full argument list as the match is equally good.
        let chosen = all_arg_types(env, r.oid);
        for c in all_procs.iter().filter(|c| c.oid != r.oid) {
            let Some(drop) = out_placeholders(env, c, &names) else { continue };
            if out_args_coercible(env, c, &names, &arg_oids, &drop) && all_arg_types(env, c.oid) == chosen {
                return Err(at(
                    PgError::new(SqlState::AMBIGUOUS_FUNCTION, format!("procedure {sig} is not unique"))
                        .with_hint("Could not choose a best candidate procedure. You might need to add explicit type casts."),
                    name_pos,
                ));
            }
        }
    }
    if plan.is_none() {
        for c in all_procs.iter() {
            let Some(drop) = out_placeholders(env, c, &names) else {
                continue;
            };
            if !out_args_coercible(env, c, &names, &arg_oids, &drop) {
                continue;
            }
            let kept_types: Vec<Oid> =
                arg_oids.iter().zip(drop.iter()).filter(|(_, d)| !**d).map(|(t, _)| *t).collect();
            let kept_names: Vec<Option<String>> =
                names.iter().zip(drop.iter()).filter(|(_, d)| !**d).map(|(n, _)| n.clone()).collect();
            let sc = FuncCall {
                name: qn.name.clone(),
                arg_types: kept_types.clone(),
                arg_names: kept_names,
                variadic_keyword: false,
            };
            if let Ok(r) = resolve_function(env, &sc, std::slice::from_ref(c)) {
                plan = Some((r, drop));
                break;
            }
        }
    }
    let (resolved, drop) = match plan {
        Some(p) => p,
        None => {
            // A function (not a procedure) matches: PG reports the kind first.
            if let Ok(r) = resolve_function(env, &call, &all) {
                if !matches!(r.kind, ProcKind::Procedure) {
                    return Err(at(
                        PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("{sig} is not a procedure"))
                            .with_hint("To call a function, use SELECT."),
                        name_pos,
                    ));
                }
            }
            if let Some(e) = first_err {
                if e.sqlstate != SqlState::UNDEFINED_FUNCTION && e.sqlstate != SqlState::AMBIGUOUS_FUNCTION {
                    return Err(at(e, name_pos));
                }
                if e.sqlstate == SqlState::AMBIGUOUS_FUNCTION {
                    return Err(at(
                        PgError::new(SqlState::AMBIGUOUS_FUNCTION, format!("procedure {sig} is not unique"))
                            .with_hint("Could not choose a best candidate procedure. You might need to add explicit type casts."),
                        name_pos,
                    ));
                }
            }
            return Err(at(
                PgError::new(SqlState::UNDEFINED_FUNCTION, format!("procedure {sig} does not exist")).with_hint(
                    "No procedure matches the given name and argument types. You might need to add explicit type casts.",
                ),
                name_pos,
            ));
        }
    };
    let target = env
        .snapshot()
        .function(resolved.oid)
        .ok_or_else(|| PgError::internal(format!("CALL target {} is not a catalog procedure", resolved.oid)))?;

    // The supplied argument of each OUT / INOUT parameter, in declared order: the argument named
    // after it, else the one at its position (positional arguments come first).
    let supplied: Vec<(Option<usize>, &FuncArg)> = target
        .args
        .iter()
        .enumerate()
        .filter(|(_, a)| matches!(a.mode, ArgMode::Out | ArgMode::InOut))
        .map(|(d, decl)| {
            let by_name = names.iter().position(|n| n.as_deref() == Some(decl.name.as_str()));
            (by_name.or_else(|| (d < names.len() && names[d].is_none()).then_some(d)), decl)
        })
        .collect();
    let outputs: Vec<BoundExpr> = supplied
        .iter()
        .map(|(at, decl)| match at.and_then(|j| args.get(j)) {
            Some(a) => a.expr.clone(),
            None => BoundExpr::null(TypeId::of(decl.type_oid)),
        })
        .collect();

    let kept: Vec<BoundArg> =
        args.iter().zip(drop.iter()).filter(|(_, d)| !**d).map(|(a, _)| a.clone()).collect();

    // Input-side arguments: supplied (coerced) or filled from the stored default.
    let in_decl: Vec<&FuncArg> = target
        .args
        .iter()
        .filter(|a| matches!(a.mode, ArgMode::In | ArgMode::InOut | ArgMode::Variadic))
        .collect();
    let mut in_exprs: Vec<BoundExpr> = Vec::with_capacity(in_decl.len());
    for (p, decl) in in_decl.iter().enumerate() {
        if resolved.nvariadic > 0 && p + 1 == in_decl.len() {
            // Expanded VARIADIC call: the trailing arguments become the elements of the variadic array,
            // packed the way a function call packs them (binder `expr_func`).
            let nvariadic = resolved.nvariadic;
            let elem = resolved
                .coerce_to
                .get(p)
                .copied()
                .ok_or_else(|| PgError::internal("CALL: variadic element type missing"))?;
            let mut elements: Vec<BoundExpr> = Vec::with_capacity(nvariadic);
            for j in p..p + nvariadic {
                let arg = kept.get(j).ok_or_else(|| PgError::internal("CALL: variadic argument missing"))?;
                elements.push(coerce_strict(b, arg, TypeId::of(elem), CastContext::Implicit, CoercionForm::Implicit)?);
            }
            let arr = pgarbor_types::registry::array_type_of(env, elem)
                .ok_or_else(|| PgError::internal("CALL: no array type for the variadic element type"))?;
            let arr_expr = crate::ir::ArrayExpr { elements, elem_type: elem, multidims: false };
            in_exprs.push(BoundExpr::new(crate::ir::ExprKind::Array(Box::new(arr_expr)), TypeId::of(arr)));
            continue;
        }
        let idx = resolved.arg_order.get(p).copied().unwrap_or(usize::MAX);
        if idx != usize::MAX && idx < kept.len() {
            let ty = resolved.coerce_to.get(idx).copied().unwrap_or(decl.type_oid);
            let expr = coerce_strict(b, &kept[idx], TypeId::of(ty), CastContext::Implicit, CoercionForm::Implicit)?;
            in_exprs.push(expr);
        } else {
            let sd = decl
                .default
                .as_ref()
                .ok_or_else(|| PgError::internal("CALL: missing argument without a default"))?;
            in_exprs.push(bind_stored_default(b, sd, decl.type_oid)?);
        }
    }

    // PG transformCallStmt: each OUT argument is coerced to its declared type, a polymorphic one
    // resolved from the input arguments. That coercion is what types an unknown parameter or literal
    // supplied for it; the supplied value itself is never evaluated (it stays in `outputs`).
    let in_actual: Vec<Oid> = in_exprs.iter().map(|e| e.ty.oid).collect();
    let in_declared: Vec<Oid> = in_decl.iter().map(|d| d.type_oid).collect();
    let mut out_types: Vec<TypeId> = Vec::new();
    for (at, decl) in &supplied {
        if decl.mode != ArgMode::Out {
            continue;
        }
        let ty = if is_polymorphic(decl.type_oid) {
            TypeId::of(enforce_generic_type_consistency(env, &in_actual, &in_declared, decl.type_oid)?.1)
        } else {
            TypeId::of(decl.type_oid)
        };
        if let Some(a) = at.and_then(|j| args.get(j)) {
            coerce_strict(b, a, ty, CastContext::Implicit, CoercionForm::Implicit)?;
        }
        out_types.push(ty);
    }

    // Full declared list: OUT positions become typed NULL placeholders.
    let mut ins = in_exprs.into_iter();
    let mut out_types = out_types.into_iter();
    let mut all_args: Vec<BoundExpr> = Vec::with_capacity(target.args.len());
    for a in target.args.iter() {
        match a.mode {
            ArgMode::Out => match out_types.next() {
                Some(ty) => all_args.push(BoundExpr::null(ty)),
                None => return Err(PgError::internal("CALL: OUT argument type missing")),
            },
            ArgMode::Table => all_args.push(BoundExpr::null(TypeId::of(a.type_oid))),
            _ => match ins.next() {
                Some(e) => all_args.push(e),
                None => return Err(PgError::internal("CALL: argument count mismatch")),
            },
        }
    }
    let columns = target
        .args
        .iter()
        .enumerate()
        .filter(|(_, a)| matches!(a.mode, ArgMode::Out | ArgMode::InOut))
        .map(|(i, a)| {
            let resolved_type = all_args.get(i).filter(|_| is_polymorphic(a.type_oid)).map(|e| e.ty);
            OutputColumn {
                name: if a.name.is_empty() { format!("column{}", i + 1) } else { a.name.clone() },
                ty: resolved_type.unwrap_or(TypeId::of(a.type_oid)),
                origin: None,
            }
        })
        .collect();
    Ok(BoundStatement::Call(Box::new(BoundCall { procedure: resolved.oid, name: qn.name, args: all_args, outputs, columns })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plpgsql_statement_and_return_syntax() {
        let misspelled = "\nBEGIN\n  SELEC 1;\n  RETURN 1;\nEND;\n";
        let (idx, err) = plpgsql_statement_syntax(misspelled).unwrap();
        assert_eq!(idx, misspelled.find("SELEC").unwrap());
        assert_eq!(err.message, "syntax error at or near \"SELEC\"");

        let dangling = "\nBEGIN\n  RETURN 1 +;\nEND;\n";
        let (idx, err) = plpgsql_statement_syntax(dangling).unwrap();
        assert_eq!(idx, dangling.find(';').unwrap());
        assert_eq!(err.message, "syntax error at end of input");

        let ok = "\nDECLARE\n  n int := 0;\nBEGIN\n  n := n + 1;\n  PERFORM f(n);\n  RETURN QUERY SELECT 1;\n  \
                  RETURN NEXT;\n  CASE n WHEN 1 THEN n := 2; ELSE n := 3; END CASE;\n  RETURN CASE WHEN n > 1 THEN 1 ELSE 0 END;\nEND;\n";
        assert!(plpgsql_statement_syntax(ok).is_none());
    }

    #[test]
    fn plpgsql_fetch_multi_row_directions() {
        let at_fetch = |t: &str| t.find("FETCH");
        let multi = "BEGIN FETCH FORWARD 2 FROM c INTO r; END";
        assert_eq!(plpgsql_multi_row_fetch(multi), at_fetch(multi));
        let all = "BEGIN FETCH ALL FROM c INTO r; END";
        assert_eq!(plpgsql_multi_row_fetch(all), at_fetch(all));
        let count = "BEGIN FETCH 2 FROM c INTO r; END";
        assert_eq!(plpgsql_multi_row_fetch(count), at_fetch(count));
        for single in [
            "BEGIN FETCH FORWARD FROM c INTO r; END",
            "BEGIN FETCH BACKWARD FROM c INTO r; END",
            "BEGIN FETCH RELATIVE n FROM c INTO r; END",
            "BEGIN FETCH NEXT FROM c INTO r; END",
            "BEGIN -- FETCH ALL FROM c\n MOVE ALL FROM c; END",
            "BEGIN RETURN 'fetch all'; END",
        ] {
            assert_eq!(plpgsql_multi_row_fetch(single), None, "{single}");
        }
    }

    #[test]
    fn plpgsql_not_null_needs_default() {
        let text = "\nDECLARE n int NOT NULL;\nBEGIN RETURN 1; END ";
        assert_eq!(plpgsql_not_null_without_default(text), Some((text.find("NOT").unwrap(), "n".to_string())));
        for ok in [
            "DECLARE n int NOT NULL DEFAULT NULL; BEGIN RETURN 1; END",
            "DECLARE n int NOT NULL := 1; BEGIN RETURN 1; END",
            "DECLARE b boolean := x IS NOT NULL; BEGIN RETURN 1; END",
            "DECLARE c CURSOR FOR SELECT 1 WHERE x IS NOT NULL; BEGIN RETURN 1; END",
            "DECLARE n int; BEGIN n := 1; IF n IS NOT NULL THEN RETURN 1; END IF; END",
        ] {
            assert_eq!(plpgsql_not_null_without_default(ok), None, "{ok}");
        }
    }

    #[test]
    fn constant_assignment_is_found_at_statement_start() {
        let text = "\nDECLARE c CONSTANT int := 5;\nBEGIN c := 6; RETURN c; END ";
        assert_eq!(plpgsql_constant_assignment(text), Some((text.find("c := 6").unwrap(), "c".to_string())));
        assert!(plpgsql_constant_assignment("DECLARE c CONSTANT int := 5; BEGIN c = 6; END").is_some());
        for single in [
            "DECLARE c CONSTANT int := 5; BEGIN RETURN c * 2; END",
            "DECLARE c CONSTANT int := 5; BEGIN f(c := 6); END",
            "DECLARE x int := 5; BEGIN x := 6; END",
            "BEGIN c := 6; END",
            "DECLARE c CONSTANT int := 5; BEGIN -- c := 6\n RETURN c; END",
            "DECLARE c CONSTANT int := 5; DECLARE c int; BEGIN c := 6; END",
        ] {
            assert_eq!(plpgsql_constant_assignment(single), None, "{single}");
        }
    }

    #[test]
    fn plpgsql_top_level_set_operation_in_expression() {
        let assign = "DECLARE v int; BEGIN v := 1 UNION SELECT 2; RETURN v; END";
        assert_eq!(plpgsql_expr_set_op(assign), Some((assign.find("UNION").unwrap(), 5)));
        let cond = "BEGIN IF id > 0 FROM t WHERE id = 1 UNION SELECT id FROM t THEN NULL; END IF; END";
        assert_eq!(plpgsql_expr_set_op(cond), Some((cond.find("UNION").unwrap(), 5)));
        for ok in [
            "BEGIN RETURN QUERY SELECT 1 UNION SELECT 2; END",
            "BEGIN SELECT 1 UNION SELECT 2 INTO x; END",
            "BEGIN v := (SELECT 1 UNION SELECT 2); END",
            "BEGIN IF CASE WHEN a THEN 1 ELSE 2 END = 1 THEN NULL; END IF; END",
        ] {
            assert_eq!(plpgsql_expr_set_op(ok), None, "{ok}");
        }
    }

    #[test]
    fn plpgsql_undeclared_assignment_is_found() {
        let text = "BEGIN zzz := 1; RETURN 1; END";
        assert_eq!(plpgsql_undeclared_assignment(text, &[]), Some((text.find("zzz").unwrap(), "zzz".to_string())));
        for ok in [
            "BEGIN RETURN CASE WHEN a THEN b = c ELSE false END; END",
            "DECLARE x int; BEGIN x := 1; RETURN x; END",
            "BEGIN p := 1; RETURN p; END",
            "BEGIN PERFORM f(c := 1); RETURN 1; END",
            "BEGIN rec.f := 1; RETURN 1; END",
            "BEGIN FOUND := true; RETURN 1; END",
            "BEGIN FOR i IN 1..3 LOOP i := i; END LOOP; RETURN 1; END",
            "BEGIN -- zzz := 1\n RETURN 1; END",
            "DECLARE x int; BEGIN BEGIN DECLARE y int; END; zzz := 1; RETURN 1; END",
        ] {
            assert_eq!(plpgsql_undeclared_assignment(ok, &["p"]), None, "{ok}");
        }
    }

    #[test]
    fn plpgsql_duplicate_declaration_is_found() {
        let text = "\nDECLARE x int; x int;\nBEGIN RETURN 1; END ";
        let second = text.rfind('x').unwrap();
        assert_eq!(plpgsql_duplicate_declaration(text), Some((second, "x".to_string())));
        for ok in [
            "DECLARE x int; y int; BEGIN RETURN 1; END",
            "DECLARE x int; BEGIN DECLARE x int; RETURN 1; END",
            "BEGIN RETURN 1; END",
        ] {
            assert_eq!(plpgsql_duplicate_declaration(ok), None, "{ok}");
        }
    }

    #[test]
    fn plpgsql_cursor_args_are_checked() {
        let msg = |t: &str| plpgsql_cursor_args(t).map(|(_, e)| e.message);
        let decl = "DECLARE c CURSOR (g int, h int) FOR SELECT 1; d CURSOR FOR SELECT 2; BEGIN ";
        assert_eq!(msg(&format!("{decl}OPEN c; END")), Some("cursor \"c\" has arguments".to_string()));
        assert_eq!(msg(&format!("{decl}OPEN c(1); END")), Some("not enough arguments for cursor \"c\"".to_string()));
        assert_eq!(msg(&format!("{decl}OPEN c(1, 2, 3); END")), Some("too many arguments for cursor \"c\"".to_string()));
        assert_eq!(msg(&format!("{decl}OPEN d(1); END")), Some("cursor \"d\" has no arguments".to_string()));
        assert_eq!(msg(&format!("{decl}OPEN c(1, 2); OPEN d; END")), None);
    }

    #[test]
    fn plpgsql_begin_semicolon_is_found() {
        let text = "\nBEGIN;\n  RETURN 1;\nEND ";
        assert_eq!(plpgsql_begin_semicolon(text), Some(text.find(';').unwrap()));
        for ok in ["BEGIN RETURN 1; END", "DECLARE x int; BEGIN; END", "BEGIN -- ;\n RETURN 1; END"] {
            assert_eq!(plpgsql_begin_semicolon(ok), None, "{ok}");
        }
    }

    #[test]
    fn plpgsql_unterminated_nested_comment_is_found() {
        // Block comments nest, so the inner `*/` only closes the nested comment and the outer one stays open.
        let text = "\n/* unterminated /* nested */\nBEGIN RETURN 1; END ";
        assert_eq!(plpgsql_unterminated_comment(text), Some(1));
        assert_eq!(plpgsql_unterminated_comment("BEGIN /* a /* b */ c */ RETURN 1; END"), None);
        assert_eq!(plpgsql_unterminated_comment("BEGIN RETURN '/*' ; END"), None);
        assert_eq!(plpgsql_unterminated_comment("BEGIN -- /*\n RETURN 1; END"), None);
        assert_eq!(plpgsql_unterminated_comment("BEGIN RETURN $$/*$$; END"), None);
    }

    #[test]
    fn plpgsql_end_label_mismatch_is_found() {
        let text = "\n<< a >>\nBEGIN\n  RETURN 1;\nEND b ";
        assert_eq!(plpgsql_end_label_mismatch(text), Some((text.rfind('b').unwrap(), "b".to_string(), Some("a".to_string()))));
        let unlabeled = "\nBEGIN RETURN 1; END b ";
        assert_eq!(plpgsql_end_label_mismatch(unlabeled), Some((unlabeled.rfind('b').unwrap(), "b".to_string(), None)));
        for ok in ["<< a >>\nBEGIN RETURN 1; END a", "<< a >>\nBEGIN RETURN 1; END a;", "BEGIN RETURN 1; END;", "BEGIN RETURN 1; END"] {
            assert_eq!(plpgsql_end_label_mismatch(ok), None, "{ok}");
        }
    }

    #[test]
    fn plpgsql_end_loop_label_is_not_a_statement() {
        assert!(plpgsql_statement_syntax("BEGIN <<a>> LOOP EXIT a; END LOOP a; END").is_none());
    }

    #[test]
    fn plpgsql_nested_end_label_is_found() {
        let text = "BEGIN BEGIN RETURN 1; END RETURN 0; END";
        let (idx, err) = plpgsql_nested_end_label(text).unwrap();
        assert_eq!(idx, text.find("RETURN 0").unwrap());
        assert_eq!(err.message, "end label \"return\" specified for unlabeled block");
        let labeled = "BEGIN << a >> BEGIN RETURN 1; END b; END";
        let (idx, err) = plpgsql_nested_end_label(labeled).unwrap();
        assert_eq!(idx, labeled.find('b').unwrap());
        assert_eq!(err.message, "end label \"b\" differs from block's label \"a\"");
        for ok in [
            "BEGIN BEGIN RETURN 1; END; RETURN 0; END",
            "BEGIN << a >> BEGIN RETURN 1; END a; END",
            "BEGIN << a >> DECLARE x int := 1; BEGIN RETURN x; END a; END",
            "BEGIN IF true THEN BEGIN RETURN 1; END; END IF; RETURN 0; END",
            "BEGIN RETURN CASE WHEN true THEN 1 END; END",
            "BEGIN BEGIN RETURN CASE WHEN true THEN 1 ELSE 2 END; END; END",
            "BEGIN BEGIN RETURN 1; END; END",
        ] {
            assert_eq!(plpgsql_nested_end_label(ok).map(|(i, _)| i), None, "{ok}");
        }
    }
}

#[cfg(test)]
mod call_argument_tests {
    use super::super::context::{BindContext, BindSession};
    use super::*;
    use crate::parser::{parse, Parsed};
    use crate::source::SourceMap;
    use pgarbor_catalog::testing;
    use pgarbor_types::context::IoConfig;

    #[test]
    fn call_positional_after_named_is_42601_at_the_positional_argument() {
        let sql = "CALL p_def(a => 1, 2)";
        let mut stmts = parse(sql).expect("test SQL parses");
        let parsed = stmts.remove(0).parsed;
        let Parsed::Ast(stmt) = &parsed else { panic!("CALL is a plain statement") };
        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        let ctx = BindContext {
            env: &env,
            session: BindSession { database: "postgres".to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let src = SourceMap::new(sql);
        let mut b = Binder::new(&ctx, &src);
        let err = bind_call(&mut b, &**stmt).expect_err("a positional argument after a named one must fail");
        assert_eq!(err.sqlstate, SqlState::SYNTAX_ERROR);
        assert_eq!(err.message, "positional argument cannot follow named argument");
        assert_eq!(err.position, Some(20));
    }
}
