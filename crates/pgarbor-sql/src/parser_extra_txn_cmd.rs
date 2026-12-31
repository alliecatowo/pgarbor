//! Transaction control, checkpoint, CTAS-EXECUTE, SET CONSTRAINTS, and DO parsers.
use super::super::{conflicting, is_eof, Cx};
use crate::extra_stmt::{ExtraStatement, TxnCommandKind};
use crate::ir::stmt::TransactionStmt;
use crate::nesting;
use crate::source::SourceMap;
use pgarbor_common::{PgError, Result};
use sqlparser::ast::Ident;
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::tokenizer::{Token, TokenWithSpan};

/// PG `CheckPointStmt`: `CHECKPOINT` with no arguments.
/// `CREATE [persistence] TABLE [IF NOT EXISTS] name [(cols)] [options] AS EXECUTE name [(args)]`: sqlparser
/// rejects the `EXECUTE` source, so it is recognized here by the top-level `AS EXECUTE` word pair and
/// reported as unsupported rather than as a syntax error.
pub(in super::super) fn ctas_execute(tokens: &[TokenWithSpan]) -> Option<usize> {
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
pub(in super::super) fn parse_ctas_execute(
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
pub(in super::super) fn parse_two_phase(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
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

pub(in super::super) fn parse_checkpoint(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("CHECKPOINT")?;
    cx.finish()?;
    Ok(ExtraStatement::Checkpoint)
}

/// Which transaction command this chunk is, when it is one that carries `[NOT] DEFERRABLE` (a word
/// at depth 0 anywhere after the head). `SET TRANSACTION SNAPSHOT` is never this form.
pub(in super::super) fn txn_deferrable_form(tokens: &[TokenWithSpan]) -> Option<TxnCommandKind> {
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
pub(in super::super) fn parse_transaction_modes(cx: &mut Cx<'_>, kind: TxnCommandKind) -> Result<ExtraStatement> {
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
pub(in super::super) fn parse_set_constraints(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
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
pub(in super::super) fn parse_do(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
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
pub(in super::super) fn language_name(cx: &mut Cx<'_>) -> Result<Ident> {
    let t = cx.peek();
    if let Some(s) = cx.string_const() {
        return Ok(Ident { value: s, quote_style: Some('\''), span: t.span });
    }
    cx.ident()
}
