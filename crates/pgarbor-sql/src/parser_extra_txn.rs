//! Transaction, maintenance, comment, large-object, DO, and CTAS-EXECUTE parsers.
use super::{
    conflicting, is_eof, is_word, role_spec, Cx,
};
use crate::diag;
use crate::extra_stmt::{
    ExtraStatement, LargeObjectAction, MaintenanceOption, MaintenanceTarget, ReindexKind,
    RoutineKind, TxnCommandKind,
};
use crate::ir::stmt::TransactionStmt;
use crate::nesting;
use crate::source::SourceMap;
use pgarbor_common::{PgError, Result};
use sqlparser::ast::{ArgMode, DataType, Ident, ObjectName, ObjectNamePart, OperateFunctionArg};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::tokenizer::{Token, TokenWithSpan};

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

/// PG `CheckPointStmt`: `CHECKPOINT` with no arguments.
/// `CREATE [persistence] TABLE [IF NOT EXISTS] name [(cols)] [options] AS EXECUTE name [(args)]`: sqlparser
/// rejects the `EXECUTE` source, so it is recognized here by the top-level `AS EXECUTE` word pair and
/// reported as unsupported rather than as a syntax error.
pub(super) fn ctas_execute(tokens: &[TokenWithSpan]) -> Option<usize> {
    let at: Vec<usize> = (0..tokens.len()).filter(|&i| !matches!(tokens[i].token, Token::Whitespace(_))).collect();
    let sig: Vec<&Token> = at.iter().map(|&i| &tokens[i].token).collect();
    let word = |i: usize, kw: &str| match sig.get(i) {
        Some(Token::Word(w)) => w.quote_style.is_none() && w.value.eq_ignore_ascii_case(kw),
        _ => false,
    };
    let start = if word(0, "EXPLAIN") { (1..sig.len()).find(|&j| word(j, "CREATE"))? } else { 0 };
    if !word(start, "CREATE") {
        return None;
    }
    let mut i = start + 1;
    while ["GLOBAL", "LOCAL", "TEMP", "TEMPORARY", "UNLOGGED"].iter().any(|w| word(i, w)) {
        i += 1;
    }
    if !word(i, "TABLE") {
        return None;
    }
    let mut depth = 0usize;
    for j in i + 1..sig.len() {
        match sig[j] {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth == 0 && word(j, "AS") && word(j + 1, "EXECUTE") {
            return Some(at[j + 1]);
        }
    }
    None
}

/// Parse the two halves of `CREATE TABLE ... AS EXECUTE ...` (`at` is the `EXECUTE` token): the CREATE
/// TABLE AS around a placeholder query, and the EXECUTE up to any trailing `WITH [NO] DATA`.
pub(super) fn parse_ctas_execute(
    tokens: Vec<TokenWithSpan>,
    at: usize,
    src: &SourceMap,
    syntax_markers: &mut Vec<crate::table_layout::SyntaxMarkerEntry>,
) -> Result<ExtraStatement> {
    let sig: Vec<usize> = (at..tokens.len())
        .filter(|&i| !matches!(tokens[i].token, Token::Whitespace(_) | Token::SemiColon | Token::EOF))
        .collect();
    let is = |i: usize, kw: &str| matches!(&tokens[i].token, Token::Word(w) if w.value.eq_ignore_ascii_case(kw));
    let end = match sig.as_slice() {
        [.., with, no, data] if is(*with, "WITH") && is(*no, "NO") && is(*data, "DATA") => *with,
        [.., with, data] if is(*with, "WITH") && is(*data, "DATA") => *with,
        _ => tokens.len(),
    };
    let span = tokens[at].span;
    let placeholder = |token: Token| TokenWithSpan { token, span };
    // `EXPLAIN [options]` in front of CREATE is parsed on its own, around a placeholder query.
    let is_create = |t: &TokenWithSpan| matches!(&t.token, Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case("CREATE"));
    let start = tokens[..at].iter().position(is_create).unwrap_or(0);
    let explain = if tokens[..start].iter().any(|t| !matches!(t.token, Token::Whitespace(_))) {
        let mut head = tokens[..start].to_vec();
        head.push(placeholder(Token::make_keyword("SELECT")));
        head.push(placeholder(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space)));
        head.push(placeholder(Token::make_word("NULL", None)));
        head.push(placeholder(Token::EOF));
        let (stmt, markers) = crate::parser::parse_ast_tokens_with_markers(&head, src)?;
        syntax_markers.extend(markers);
        Some(Box::new(stmt))
    } else {
        None
    };
    let mut create = tokens[start..at].to_vec();
    create.push(placeholder(Token::make_keyword("SELECT")));
    create.push(placeholder(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space)));
    create.push(placeholder(Token::make_word("NULL", None)));
    create.push(placeholder(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space)));
    create.extend(tokens[end..].iter().filter(|t| !matches!(t.token, Token::SemiColon)).cloned());
    // The CREATE half takes the same rewrites as any CREATE TABLE AS (a bare column-name list).
    let (create, markers) = crate::parser::parse_ast_tokens_with_markers(&create, src)?;
    syntax_markers.extend(markers);
    let execute = tokens[at..end].to_vec();
    let one = |part: Vec<TokenWithSpan>| -> Result<sqlparser::ast::Statement> {
        let dialect = PostgreSqlDialect {};
        let mut cx = Cx {
            p: nesting::parser(&dialect, part.clone())?,
            tokens: part,
            src,
        };
        let parsed = cx.p.parse_statement();
        let statement = parsed.map_err(|_| cx.fail_here())?;
        cx.finish()?;
        Ok(statement)
    };
    Ok(ExtraStatement::CreateTableAsExecute { create: Box::new(create), execute: Box::new(one(execute)?), explain })
}

/// gram.y `TransactionStmt`: `PREPARE TRANSACTION Sconst`, `COMMIT PREPARED Sconst` and `ROLLBACK
/// PREPARED Sconst`.
pub(super) fn parse_two_phase(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    let of: fn(String) -> TransactionStmt = if cx.word("PREPARE") {
        cx.expect_word("TRANSACTION")?;
        TransactionStmt::PrepareTransaction
    } else {
        let commit = cx.word("COMMIT");
        if !commit {
            cx.expect_word("ROLLBACK")?;
        }
        cx.expect_word("PREPARED")?;
        if commit { TransactionStmt::CommitPrepared } else { TransactionStmt::RollbackPrepared }
    };
    let gid = cx.string_const().ok_or_else(|| cx.fail_here())?;
    cx.finish()?;
    Ok(ExtraStatement::TwoPhase(of(gid)))
}

pub(super) fn parse_checkpoint(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("CHECKPOINT")?;
    cx.finish()?;
    Ok(ExtraStatement::Checkpoint)
}

/// Which transaction command this chunk is, when it is one that carries `[NOT] DEFERRABLE` (a word
/// at depth 0 anywhere after the head). `SET TRANSACTION SNAPSHOT` is never this form.
pub(super) fn txn_deferrable_form(tokens: &[TokenWithSpan]) -> Option<TxnCommandKind> {
    let words: Vec<Option<String>> = tokens
        .iter()
        .filter(|t| !matches!(t.token, Token::Whitespace(_)))
        .map(|t| match &t.token {
            Token::Word(w) if w.quote_style.is_none() => Some(w.value.to_ascii_uppercase()),
            _ => None,
        })
        .collect();
    let w = |i: usize, s: &str| words.get(i).and_then(|x| x.as_deref()) == Some(s);
    // `SET TRANSACTION SNAPSHOT` takes a string literal; anything else is a syntax error at that token.
    if w(0, "SET") && w(1, "TRANSACTION") && w(2, "SNAPSHOT") {
        let next = tokens.iter().filter(|t| !matches!(t.token, Token::Whitespace(_))).nth(3);
        let is_string = next.is_some_and(|t| matches!(t.token, Token::SingleQuotedString(_) | Token::DollarQuotedString(_)));
        return (!is_string).then_some(TxnCommandKind::SetTransaction);
    }
    let kind = if w(0, "BEGIN") {
        TxnCommandKind::Begin
    } else if w(0, "START") && w(1, "TRANSACTION") {
        // Every START TRANSACTION goes through `parse_transaction_modes` so a malformed mode list is
        // reported at the same token as PG (sqlparser would point at the first mode keyword).
        return Some(TxnCommandKind::StartTransaction);
    } else if w(0, "SET") && w(1, "TRANSACTION") && !w(2, "SNAPSHOT") {
        TxnCommandKind::SetTransaction
    } else if w(0, "SET") && w(1, "SESSION") && w(2, "CHARACTERISTICS") {
        TxnCommandKind::SetSessionCharacteristics
    } else {
        return None;
    };
    // The SET forms always go through `parse_transaction_modes` so a malformed mode list is reported at
    // the same token as PG (an empty list is a syntax error at the end of input).
    if matches!(kind, TxnCommandKind::SetTransaction | TxnCommandKind::SetSessionCharacteristics) {
        return Some(kind);
    }
    (0..words.len()).any(|i| w(i, "DEFERRABLE")).then_some(kind)
}

/// PG `TransactionStmt` (`BEGIN` / `START TRANSACTION`) and `transaction_mode_list` with `[NOT] DEFERRABLE`.
pub(super) fn parse_transaction_modes(cx: &mut Cx<'_>, kind: TxnCommandKind) -> Result<ExtraStatement> {
    use crate::ir::IsolationLevel;
    match kind {
        TxnCommandKind::Begin => {
            cx.expect_word("BEGIN")?;
            if !cx.word("TRANSACTION") {
                cx.word("WORK");
            }
        }
        TxnCommandKind::StartTransaction => {
            cx.expect_word("START")?;
            cx.expect_word("TRANSACTION")?;
        }
        TxnCommandKind::SetTransaction => {
            cx.expect_word("SET")?;
            cx.expect_word("TRANSACTION")?;
        }
        TxnCommandKind::SetSessionCharacteristics => {
            cx.expect_word("SET")?;
            cx.expect_word("SESSION")?;
            cx.expect_word("CHARACTERISTICS")?;
            cx.expect_word("AS")?;
            cx.expect_word("TRANSACTION")?;
        }
    }
    let mut isolation = None;
    let mut read_only = None;
    let mut deferrable = None;
    let mut first = true;
    if matches!(kind, TxnCommandKind::SetTransaction) && cx.word("SNAPSHOT") {
        // `SET TRANSACTION SNAPSHOT <non-string>` (string literals stay with sqlparser): fail at the operand.
        return Err(cx.fail_here());
    }
    loop {
        if cx.word("ISOLATION") {
            cx.expect_word("LEVEL")?;
            isolation = Some(if cx.word("READ") {
                if cx.word("UNCOMMITTED") {
                    IsolationLevel::ReadUncommitted
                } else if cx.word("COMMITTED") {
                    IsolationLevel::ReadCommitted
                } else {
                    return Err(cx.fail_here());
                }
            } else if cx.word("REPEATABLE") {
                cx.expect_word("READ")?;
                IsolationLevel::RepeatableRead
            } else if cx.word("SERIALIZABLE") {
                IsolationLevel::Serializable
            } else {
                return Err(cx.fail_here());
            });
        } else if cx.word("READ") {
            if cx.word("ONLY") {
                read_only = Some(true);
            } else if cx.word("WRITE") {
                read_only = Some(false);
            } else {
                return Err(cx.fail_here());
            }
        } else if cx.word("NOT") {
            cx.expect_word("DEFERRABLE")?;
            deferrable = Some(false);
        } else if cx.word("DEFERRABLE") {
            deferrable = Some(true);
        } else if first
            && (!is_eof(&cx.peek())
                || matches!(kind, TxnCommandKind::SetTransaction | TxnCommandKind::SetSessionCharacteristics))
        {
            // A malformed mode list (or a statement that mentions DEFERRABLE later on).
            return Err(cx.fail_here());
        } else {
            break;
        }
        first = false;
        cx.token(&Token::Comma);
    }
    cx.finish()?;
    Ok(ExtraStatement::TransactionModes { kind, isolation, read_only, deferrable })
}

/// PG `ConstraintsSetStmt`: `SET CONSTRAINTS (ALL | qualified_name_list) (DEFERRED | IMMEDIATE)`.
pub(super) fn parse_set_constraints(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("SET")?;
    cx.expect_word("CONSTRAINTS")?;
    let names = if cx.word("ALL") { None } else { Some(cx.comma_list(|c| c.object_name())?) };
    let deferred = if cx.word("DEFERRED") {
        true
    } else if cx.word("IMMEDIATE") {
        false
    } else {
        return Err(cx.fail_here());
    };
    cx.finish()?;
    Ok(ExtraStatement::SetConstraints { names, deferred })
}

/// PG `DoStmt`: `DO dostmt_opt_list` where each item is a `Sconst` (the code) or
/// `LANGUAGE NonReservedWord_or_Sconst`, in any order. A repeated item is 42601
/// `conflicting or redundant options`, a missing code is 42601 `no inline code specified`.
pub(super) fn parse_do(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("DO")?;
    let mut language: Option<Ident> = None;
    let mut code: Option<String> = None;
    let mut items = 0usize;
    loop {
        let t = cx.peek();
        if is_eof(&t) {
            break;
        }
        items += 1;
        if cx.word("LANGUAGE") {
            if language.is_some() {
                return Err(conflicting(cx, &t));
            }
            language = Some(language_name(cx)?);
        } else if let Some(s) = cx.string_const() {
            if code.is_some() {
                return Err(conflicting(cx, &t));
            }
            code = Some(s);
        } else {
            return Err(cx.fail_at(&t));
        }
    }
    if items == 0 {
        return Err(cx.fail_here());
    }
    let code = match code {
        Some(c) => c,
        None => return Err(PgError::syntax("no inline code specified", None)),
    };
    Ok(ExtraStatement::Do { language, code })
}

/// `NonReservedWord_or_Sconst` of a LANGUAGE item. A string language name is marked as quoted so
/// the binder keeps its case as PG does.
pub(super) fn language_name(cx: &mut Cx<'_>) -> Result<Ident> {
    let t = cx.peek();
    if let Some(s) = cx.string_const() {
        return Ok(Ident { value: s, quote_style: Some('\''), span: t.span });
    }
    cx.ident()
}
