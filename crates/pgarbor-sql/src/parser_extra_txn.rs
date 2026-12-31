//! Transaction, maintenance, comment, large-object, DO, and CTAS-EXECUTE parsers.
use super::{
    is_eof, is_word, role_spec, Cx,
};
use crate::diag;
use crate::extra_stmt::{
    ExtraStatement, LargeObjectAction, MaintenanceOption, MaintenanceTarget, ReindexKind,
    RoutineKind,
};
use pgarbor_common::{PgError, Result};
use sqlparser::ast::{ArgMode, DataType, ObjectName, ObjectNamePart, OperateFunctionArg};
use sqlparser::tokenizer::{Token, TokenWithSpan};

#[path = "parser_extra_txn_cmd.rs"]
mod cmd;
pub(super) use cmd::{
    ctas_execute, language_name, parse_checkpoint, parse_ctas_execute, parse_do,
    parse_set_constraints, parse_transaction_modes, parse_two_phase, txn_deferrable_form,
};

/// PG `RefreshMatViewStmt`: `REFRESH MATERIALIZED VIEW opt_concurrently qualified_name opt_with_data`
/// where `opt_with_data` is `WITH DATA | WITH NO DATA | empty` (default DATA).
pub(super) fn parse_refresh(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("REFRESH")?;
    cx.expect_word("MATERIALIZED")?;
    cx.expect_word("VIEW")?;
    let concurrently = cx.word("CONCURRENTLY");
    let name = cx.object_name()?;
    let mut with_data = true;
    if cx.word("WITH") {
        if cx.word("NO") {
            with_data = false;
        }
        cx.expect_word("DATA")?;
    }
    cx.finish()?;
    Ok(ExtraStatement::RefreshMaterializedView { name, concurrently, with_data })
}

/// PG `ReindexStmt`: `REINDEX opt_reindex_option_list reindex_target opt_concurrently name`. The option list
/// is parsed like the VACUUM / ANALYZE one (`utility_option_elem`); its meaning is checked by the binder.
pub(super) fn parse_reindex(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("REINDEX")?;
    let mut options = Vec::new();
    if cx.token(&Token::LParen) {
        options = cx.comma_list(maintenance_option)?;
        cx.expect_token(&Token::RParen)?;
    }
    let kind = if cx.word("INDEX") {
        ReindexKind::Index
    } else if cx.word("TABLE") {
        ReindexKind::Table
    } else if cx.word("SCHEMA") {
        ReindexKind::Schema
    } else if cx.word("DATABASE") {
        ReindexKind::Database
    } else if cx.word("SYSTEM") {
        ReindexKind::System
    } else {
        return Err(cx.fail_here());
    };
    let concurrently = cx.word("CONCURRENTLY");
    let name = match kind {
        ReindexKind::Index | ReindexKind::Table => Some(cx.object_name()?),
        ReindexKind::Schema => {
            let id = cx.ident()?;
            Some(ObjectName::from(vec![id]))
        }
        // `opt_single_name`: the name is optional for DATABASE and SYSTEM.
        ReindexKind::Database | ReindexKind::System => {
            if is_eof(&cx.peek()) {
                None
            } else {
                let id = cx.ident()?;
                Some(ObjectName::from(vec![id]))
            }
        }
    };
    cx.finish()?;
    Ok(ExtraStatement::Reindex { kind, options, name, concurrently })
}

/// PG `ClusterStmt`: `CLUSTER [VERBOSE] [qualified_name [USING name]]`, the parenthesized option form
/// and the pre-8.3 `CLUSTER [VERBOSE] index ON table`. Option names are checked as PG's grammar and
/// `cluster.c` do (unknown names are 42601 at the name); the last `verbose` wins.
pub(super) fn parse_cluster(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("CLUSTER")?;
    let mut verbose;
    let parenthesized = cx.token(&Token::LParen);
    if parenthesized {
        loop {
            let t = cx.peek();
            let Token::Word(w) = &t.token else {
                return Err(cx.fail_at(&t));
            };
            let name = if w.quote_style.is_some() { w.value.clone() } else { w.value.to_ascii_lowercase() };
            if name != "verbose" {
                let e = PgError::syntax(format!("unrecognized CLUSTER option \"{name}\""), None);
                return Err(diag::with_position(e, cx.src.pos_of_span(t.span)));
            }
            cx.p.next_token();
            verbose = matches!(cx.peek().token, Token::Comma | Token::RParen) || cx.bool_value("verbose")?;
            if !cx.token(&Token::Comma) {
                break;
            }
        }
        cx.expect_token(&Token::RParen)?;
    } else {
        verbose = cx.word("VERBOSE");
    }
    if is_eof(&cx.peek()) {
        return Ok(ExtraStatement::Cluster { table: None, index: None, verbose });
    }
    let start = cx.peek();
    let mut table = cx.object_name()?;
    let mut index = None;
    if !parenthesized && cx.word("ON") {
        // The index name comes first and cannot be qualified.
        let [ObjectNamePart::Identifier(first)] = table.0.as_slice() else {
            return Err(cx.fail_at(&start));
        };
        index = Some(first.clone());
        table = cx.object_name()?;
    } else if cx.word("USING") {
        index = Some(cx.ident()?);
    }
    cx.finish()?;
    Ok(ExtraStatement::Cluster { table: Some(table), index, verbose })
}

/// Does the chunk start with `VACUUM` (`Some(true)`) or `ANALYZE` / `ANALYSE` (`Some(false)`)?
pub(super) fn maintenance_kind(tokens: &[TokenWithSpan]) -> Option<bool> {
    let first = tokens.iter().find(|t| !matches!(t.token, Token::Whitespace(_)))?;
    if is_word(first, "VACUUM") {
        return Some(true);
    }
    is_analyze(first).then_some(false)
}

/// PG `analyze_keyword`.
fn is_analyze(t: &TokenWithSpan) -> bool {
    is_word(t, "ANALYZE") || is_word(t, "ANALYSE")
}

/// PG `VacuumStmt` / `AnalyzeStmt` (gram.y): `VACUUM|ANALYZE (option [value], ...) [relation, ...]`, or the
/// legacy keywords FULL, FREEZE, VERBOSE, ANALYZE in exactly this order (ANALYZE: VERBOSE only), which PG
/// turns into options without a value.
pub(super) fn parse_maintenance(cx: &mut Cx<'_>, vacuum: bool) -> Result<ExtraStatement> {
    cx.p.next_token();
    let mut options = Vec::new();
    if cx.token(&Token::LParen) {
        options = cx.comma_list(maintenance_option)?;
        cx.expect_token(&Token::RParen)?;
    } else {
        // PG's grammar reads each keyword at most once and in this order: `opt_full opt_freeze opt_verbose
        // opt_analyze`. `VACUUM ANALYZE FULL t` leaves FULL in the table position, which is a syntax error.
        let keywords: &[&str] = if vacuum { &["FULL", "FREEZE", "VERBOSE", "ANALYZE"] } else { &["VERBOSE"] };
        for kw in keywords {
            let t = cx.peek();
            if is_word(&t, kw) || (*kw == "ANALYZE" && is_analyze(&t)) {
                cx.p.next_token();
                let pos = cx.src.pos_of_span(t.span);
                options.push(MaintenanceOption { name: kw.to_string(), value: None, pos });
            }
        }
    }
    let targets = if is_eof(&cx.peek()) { Vec::new() } else { cx.comma_list(maintenance_target)? };
    cx.finish()?;
    Ok(ExtraStatement::Maintenance { vacuum, options, targets })
}

/// PG `vacuum_relation`: `relation_expr opt_name_list`.
fn maintenance_target(cx: &mut Cx<'_>) -> Result<MaintenanceTarget> {
    // Keywords that belong before the relation list cannot name a relation (they are reserved for types
    // and functions, or fully reserved).
    let t = cx.peek();
    if ["FULL", "FREEZE", "VERBOSE"].iter().any(|kw| is_word(&t, kw)) || is_analyze(&t) {
        return Err(cx.fail_at(&t));
    }
    let only = cx.word("ONLY");
    let table = if only && cx.token(&Token::LParen) {
        let name = cx.object_name()?;
        cx.expect_token(&Token::RParen)?;
        name
    } else {
        cx.object_name()?
    };
    if !only {
        cx.token(&Token::Mul);
    }
    let mut columns = Vec::new();
    if cx.token(&Token::LParen) {
        columns = cx.comma_list(|c| c.ident())?;
        cx.expect_token(&Token::RParen)?;
    }
    Ok(MaintenanceTarget { table, only, columns })
}

/// One entry of a `VACUUM` / `ANALYZE` option list (PG `utility_option_elem`): `name [value]`. The name is
/// upper-cased. The value is a word (boolean spellings such as ON), a number with an optional sign, or a
/// string constant; it is kept as written and interpreted by the binder.
fn maintenance_option(cx: &mut Cx<'_>) -> Result<MaintenanceOption> {
    let t = cx.peek();
    let name = match &t.token {
        Token::Word(_) if is_analyze(&t) => "ANALYZE".to_string(),
        Token::Word(w) => w.value.to_ascii_uppercase(),
        _ => return Err(cx.fail_at(&t)),
    };
    cx.p.next_token();
    let pos = cx.src.pos_of_span(t.span);
    let v = cx.peek();
    let value = match &v.token {
        Token::Comma | Token::RParen => None,
        Token::Word(w) => {
            let s = w.value.clone();
            cx.p.next_token();
            Some(s)
        }
        Token::Number(digits, _) => {
            let s = digits.clone();
            cx.p.next_token();
            Some(s)
        }
        Token::Plus | Token::Minus => Some(cx.numeric()?),
        _ => match cx.string_const() {
            Some(s) => Some(s),
            None => return Err(cx.fail_at(&v)),
        },
    };
    Ok(MaintenanceOption { name, value, pos })
}

/// PG `CommentStmt` for routines (gram.y): `COMMENT ON {FUNCTION|PROCEDURE|ROUTINE} function_with_argtypes
/// IS {Sconst|NULL}`, where the name may be followed by `( [arg, ...] )`.
/// `COMMENT ON CONSTRAINT name ON [DOMAIN] any_name IS {'text' | NULL}`.
pub(super) fn parse_comment_constraint(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("COMMENT")?;
    cx.expect_word("ON")?;
    cx.expect_word("CONSTRAINT")?;
    let name = cx.ident()?;
    cx.expect_word("ON")?;
    let domain = cx.word("DOMAIN");
    let table = cx.object_name()?;
    cx.expect_word("IS")?;
    let comment = if cx.word("NULL") {
        None
    } else {
        match cx.string_const() {
            Some(s) => Some(s),
            None => return Err(cx.fail_here()),
        }
    };
    cx.finish()?;
    Ok(ExtraStatement::CommentConstraint { name, table, domain, comment })
}

pub(super) fn parse_comment_routine(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("COMMENT")?;
    cx.expect_word("ON")?;
    let kind = if cx.word("FUNCTION") {
        RoutineKind::Function
    } else if cx.word("PROCEDURE") {
        RoutineKind::Procedure
    } else {
        cx.expect_word("ROUTINE")?;
        RoutineKind::Routine
    };
    let name = cx.object_name()?;
    let args = if cx.token(&Token::LParen) {
        let list = if cx.token(&Token::RParen) {
            Vec::new()
        } else {
            let list = cx.comma_list(comment_routine_arg)?;
            cx.expect_token(&Token::RParen)?;
            list
        };
        Some(list)
    } else {
        None
    };
    cx.expect_word("IS")?;
    let comment = if cx.word("NULL") {
        None
    } else {
        match cx.string_const() {
            Some(s) => Some(s),
            None => return Err(cx.fail_here()),
        }
    };
    cx.finish()?;
    Ok(ExtraStatement::CommentRoutine { kind, name, args, comment })
}

/// PG `ALTER LARGE OBJECT NumericOnly OWNER TO RoleSpec` and `COMMENT ON LARGE OBJECT NumericOnly IS
/// {Sconst|NULL}`.
pub(super) fn parse_large_object(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    let comment = cx.word("COMMENT");
    if comment {
        cx.expect_word("ON")?;
    } else {
        cx.expect_word("ALTER")?;
    }
    cx.expect_word("LARGE")?;
    cx.expect_word("OBJECT")?;
    let oid = cx.numeric()?;
    let action = if comment {
        cx.expect_word("IS")?;
        if cx.word("NULL") {
            LargeObjectAction::Comment(None)
        } else {
            match cx.string_const() {
                Some(s) => LargeObjectAction::Comment(Some(s)),
                None => return Err(cx.fail_here()),
            }
        }
    } else {
        cx.expect_word("OWNER")?;
        cx.expect_word("TO")?;
        LargeObjectAction::OwnerTo(role_spec(cx)?)
    };
    cx.finish()?;
    Ok(ExtraStatement::LargeObject { oid, action })
}

/// One argument of a routine named by COMMENT (PG `func_arg` without a default): `[mode] [name] type`.
/// `name type` is told apart from a bare type by what follows the first parsed type.
fn comment_routine_arg(cx: &mut Cx<'_>) -> Result<OperateFunctionArg> {
    let mode = if cx.word("INOUT") {
        Some(ArgMode::InOut)
    } else if cx.word("IN") {
        Some(ArgMode::In)
    } else if cx.word("OUT") {
        Some(ArgMode::Out)
    } else if cx.word("VARIADIC") {
        Some(ArgMode::Variadic)
    } else {
        None
    };
    let first = cx.data_type()?;
    let (name, data_type) = if matches!(cx.peek().token, Token::Comma | Token::RParen) {
        (None, first)
    } else {
        // The first word was read as a one-part type name; the real type follows it.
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
