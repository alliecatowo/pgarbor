//! Transaction control, SET / RESET / SHOW, DISCARD (SQL-40). PG references: `gram.y`
//! (`TransactionStmt`, `VariableSetStmt`, `VariableShowStmt`, `VariableResetStmt`, `DiscardStmt`),
//! `utility.c`, `guc.c` (`ExtractSetVariableArgs`, `flatten_set_variable_args`), `xact.c`.
//!
//! These statements NEVER touch the catalog (they must also work in an aborted transaction).
//!
//! ## Transactions (`TransactionStmt`)
//! * `BEGIN [WORK|TRANSACTION] [modes]`, `START TRANSACTION [modes]` -> `Begin(TxnModes)`; modes:
//!   `ISOLATION LEVEL {READ UNCOMMITTED|READ COMMITTED|REPEATABLE READ|SERIALIZABLE}`, `READ ONLY|READ
//!   WRITE`, `[NOT] DEFERRABLE`, comma separated; sqlparser: `Statement::StartTransaction { modes:
//!   Vec<TransactionMode>, begin, transaction, modifier, statements, exception, has_end_keyword }`
//!   (non-PG modifiers `DEFERRED/IMMEDIATE/EXCLUSIVE`, `TRY` -> 42601).
//! * `COMMIT [WORK|TRANSACTION] [AND [NO] CHAIN]`, `END` -> `Commit{chain}`; `ROLLBACK/ABORT [AND [NO]
//!   CHAIN]` -> `Rollback{chain}`; `ROLLBACK [WORK] TO [SAVEPOINT] n` -> `RollbackToSavepoint(n)`;
//!   `SAVEPOINT n` -> `Savepoint(n)`; `RELEASE [SAVEPOINT] n` -> `ReleaseSavepoint(n)`. Savepoint names
//!   folded as identifiers. `COMMIT PREPARED`/`PREPARE TRANSACTION` are `ExtraStatement::TwoPhase`.
//! * `SET TRANSACTION modes` -> `SetTransaction(TxnModes)`; `SET TRANSACTION SNAPSHOT 'id'` -> `ImportSnapshot(id)`;
//!   `SET SESSION CHARACTERISTICS AS TRANSACTION modes` -> `SetSessionCharacteristics`.
//!
//! ## SET (`Statement::Set(Set::...)`)
//! * `SET [SESSION|LOCAL] name {TO|=} v1[, v2...]` (`Set::SingleAssignment { scope, variable, values }`)
//!   -> `Set(SetStmt { scope, name, value })`. `name` = qualified GUC name (`app.setting`) lower-cased;
//!   each value rendered per `flatten_set_variable_args`: string literal -> its contents; identifier ->
//!   as written folded? (PG keeps the identifier text with case as written for `SET x = Foo`? -> it stores
//!   `Foo`; quoted identifiers keep case, unquoted are folded by the lexer), numeric literal -> the literal
//!   text, `TRUE|FALSE|ON|OFF` -> `on`/`off`/`true`/`false` words as written, `DEFAULT` -> `SetValue::Default`,
//!   `SET x FROM CURRENT` -> `FromCurrent`. Multiple values form a list (`SET search_path = a, "B"` ->
//!   `["a","B"]`). `SET x TO` with no value: 42601.
//! * Special forms normalized: `SET TIME ZONE v` (`Set::SetTimeZone { local, value }`) -> `timezone`
//!   (`LOCAL`/`DEFAULT` -> Default; `INTERVAL '1 hour'`, numbers -> text), `SET NAMES 'x'` ->
//!   `client_encoding`, `SET SCHEMA 'x'` -> `search_path`, `SET SESSION AUTHORIZATION u|DEFAULT` ->
//!   `SetSessionAuthorization`, `SET [LOCAL|SESSION] ROLE r|NONE` -> `SetRole`, `RESET ROLE` ->
//!   `SetRole{None}`, `RESET SESSION AUTHORIZATION` -> `SetSessionAuthorization{None}`.
//! * `RESET name|ALL` -> `Reset(...)`. Unknown GUC names are validated by the SESSION at execution
//!   (42704 `unrecognized configuration parameter "x"`), not here, except placeholder names `a.b` which
//!   are always allowed. Non-PG forms (`Set::MultipleAssignments`, `ParenthesizedAssignments`,
//!   `SetSessionParam`, hivevar, `SET @x`): 42601.
//! * `SET CONSTRAINTS ALL|names DEFERRED|IMMEDIATE` (extra) -> `Noop { tag: "SET CONSTRAINTS" }` in v1 for
//!   `ALL IMMEDIATE`; `DEFERRED` is 0A000 until deferred constraints exist.
//!
//! ## SHOW (`Statement::ShowVariable { variable: Vec<Ident> }`)
//! `SHOW name` -> `Show(Some(name))` (qualified names joined with `.`, lower-cased; `SHOW ALL` ->
//! `Show(None)`; special spellings: `SHOW TIME ZONE` -> `timezone`, `SHOW TRANSACTION ISOLATION LEVEL` ->
//! `transaction_isolation`, `SHOW SESSION AUTHORIZATION` -> `session_authorization`). Unknown names are
//! the session's 42704. Other `Show*` statements are classified as foreign syntax before reaching here.
//!
//! ## DISCARD (`Statement::Discard { object_type }`) -> `Discard(DiscardKind::{All,Plans,Sequences,Temp})`
//! (`DISCARD ALL` inside a transaction block is the session's 25001).
use pgarbor_common::{PgError, Result};
use sqlparser::ast::{
    BeginTransactionKind, ContextModifier, DiscardObject, Expr, Ident, ObjectName, ObjectNamePart, Reset,
    Set, SetSessionAuthorizationParamKind, Statement, TransactionAccessMode, TransactionIsolationLevel,
    TransactionMode, TransactionModifier, UnaryOperator, Value,
};

use super::context::{Binder, ExprCtx};
use crate::diag;
use crate::extra_stmt::TxnCommandKind;
use crate::ir::ExprKind;
use pgarbor_types::Datum;
use crate::ir::{
    BoundStatement, ConstraintsSet, DiscardKind, IsolationLevel, SetScope, SetStmt, SetValue, TransactionStmt, TxnModes,
};

/// Outcome of rendering one `SET` argument: a value text, or the `DEFAULT` keyword (which PG turns
/// into a reset of the variable, `flatten_set_variable_args` returning NULL for an empty list).
enum Arg {
    Text(String),
    Default,
}

/// Scope of a `SET`: `None` and `SESSION` are session scope, `LOCAL` is transaction scope. `GLOBAL`
/// is not PG syntax (`syntax error at or near "GLOBAL"`).
fn scope_of(modifier: Option<&ContextModifier>, pos: Option<u32>) -> Result<SetScope> {
    match modifier {
        None | Some(ContextModifier::Session) => Ok(SetScope::Session),
        Some(ContextModifier::Local) => Ok(SetScope::Local),
        Some(ContextModifier::Global) => Err(diag::syntax_error_near("GLOBAL", pos)),
    }
}

/// Dotted, folded GUC name (`app.setting`). Each part goes through `Binder::ident` (fold + 63-byte
/// truncation NOTICE), like PG's `var_name: ColId | var_name '.' ColId`.
fn object_name_text(b: &mut Binder, name: &ObjectName, pos: Option<u32>) -> Result<String> {
    let mut out = String::new();
    for (i, part) in name.0.iter().enumerate() {
        match part {
            ObjectNamePart::Identifier(id) => {
                if i > 0 {
                    out.push('.');
                }
                out.push_str(&b.ident(id));
            }
            ObjectNamePart::Function(_) => return Err(diag::syntax("syntax error", pos)),
        }
    }
    if out.is_empty() {
        return Err(diag::syntax("syntax error", pos));
    }
    Ok(out)
}

/// True when `parts` is exactly the unquoted word sequence `words` (case-insensitive).
fn words_match(parts: &[Ident], words: &[&str]) -> bool {
    parts.len() == words.len()
        && parts
            .iter()
            .zip(words.iter())
            .all(|(id, w)| id.quote_style.is_none() && id.value.eq_ignore_ascii_case(w))
}

/// Render a numeric or string literal the way `SET` stores it. Integers and numerics keep the text
/// the client wrote; string literals give their contents; `TRUE`/`FALSE` give `true`/`false`.
fn render_value(v: &Value, pos: Option<u32>) -> Result<String> {
    match v {
        Value::Number(n, _) => Ok(n.to_string()),
        Value::SingleQuotedString(s) | Value::DoubleQuotedString(s) => Ok(s.clone()),
        Value::Boolean(true) => Ok("true".to_string()),
        Value::Boolean(false) => Ok("false".to_string()),
        _ => Err(diag::syntax("syntax error", pos)),
    }
}

/// Render one `SET` argument (PG `var_value` / `zone_value` / `NumericOnly`).
///
/// * bare identifiers are folded like any identifier (`Foo` -> `foo`, `"Foo"` stays `Foo`);
/// * unquoted `DEFAULT` gives [`Arg::Default`]; with `zone` (SET TIME ZONE) so does unquoted `LOCAL`;
/// * `+n` / `-n` numeric literals keep their sign;
/// * anything else is a syntax error (PG's grammar accepts no expressions here).
fn render_arg(b: &mut Binder, expr: &Expr, zone: bool) -> Result<Arg> {
    match expr {
        Expr::Identifier(id) => {
            let bare = id.quote_style.is_none();
            if bare && id.value.eq_ignore_ascii_case("default") {
                return Ok(Arg::Default);
            }
            if zone && bare && id.value.eq_ignore_ascii_case("local") {
                return Ok(Arg::Default);
            }
            Ok(Arg::Text(b.ident(id)))
        }
        Expr::Value(v) => Ok(Arg::Text(render_value(&v.value, b.pos(expr))?)),
        Expr::UnaryOp { op, expr: inner } if matches!(op, UnaryOperator::Minus | UnaryOperator::Plus) => {
            let sign = if matches!(op, UnaryOperator::Minus) { "-" } else { "" };
            match &**inner {
                Expr::Value(v) => match &v.value {
                    Value::Number(n, _) => Ok(Arg::Text(format!("{sign}{n}"))),
                    Value::SingleQuotedString(s) => Err(diag::syntax_error_near(&format!("'{}'", s.replace('\'', "''")), b.pos(&**inner))),
                    other => Err(diag::syntax_error_near(&other.to_string(), b.pos(&**inner))),
                },
                Expr::Nested(_) => Err(diag::syntax_error_near("(", b.pos(&**inner))),
                other => Err(diag::syntax_error_near(&other.to_string(), b.pos(&**inner))),
            }
        }
        Expr::BinaryOp { left, op, .. } => {
            Err(diag::syntax_error_near(&op.to_string(), super::expr::binary_op_pos(b.src, left)))
        }
        // `SET TIME ZONE INTERVAL '...'`: the value is the interval as an ISO offset.
        Expr::Interval(_) if zone => {
            let bound = crate::binder::expr_misc::bind_interval(b, expr, ExprCtx::values())?;
            let ExprKind::Const(Datum::Interval(iv)) = bound.kind else {
                return Err(diag::syntax_error_near("INTERVAL", b.pos(expr)));
            };
            Ok(Arg::Text(format_timezone_interval(b.env, &b.ctx.io_config, iv)?))
        }
        // `parser.rs::interval_precision_literals` rewrites `INTERVAL(p) 'str'` to `CAST('str' AS INTERVAL(p))`.
        // sqlparser spans `CAST` from its inner literal, so check the tokens immediately before it.
        Expr::Cast { expr: inner, data_type: sqlparser::ast::DataType::Interval { fields, precision }, .. }
            if zone && matches!(**inner, Expr::Value(_)) =>
        {
            let pos = b.pos(expr);
            let from_interval_literal = pos
                .and_then(|p| b.src.text().char_indices().nth(p.saturating_sub(1) as usize))
                .and_then(|(byte, _)| b.src.text().get(..byte))
                .and_then(|head| {
                    sqlparser::tokenizer::Tokenizer::new(&sqlparser::dialect::PostgreSqlDialect {}, head)
                        .tokenize()
                        .ok()
                })
                .is_some_and(|toks| {
                    use sqlparser::tokenizer::Token;
                    let sig: Vec<_> = toks.into_iter().filter(|t| !matches!(t, Token::Whitespace(_))).collect();
                    matches!(
                        sig.len().checked_sub(4).and_then(|i| sig.get(i..)),
                        Some([
                            Token::Word(w),
                            Token::LParen,
                            Token::Number(..),
                            Token::RParen,
                        ]) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case("interval")
                    )
                });
            if !from_interval_literal {
                return Err(diag::syntax_error_near(&expr.to_string(), pos));
            }
            let Expr::Value(value) = &**inner else {
                return Err(diag::syntax_error_near(&expr.to_string(), pos));
            };
            let clamped = crate::binder::expr_misc::clamp_interval_precision(b, *precision);
            let data_type = sqlparser::ast::DataType::Interval { fields: *fields, precision: clamped };
            let bound = crate::binder::literal::bind_typed_string(b, &data_type, value)?;
            let ExprKind::Const(Datum::Interval(iv)) = bound.kind else {
                return Err(diag::syntax_error_near("INTERVAL", pos));
            };
            Ok(Arg::Text(format_timezone_interval(b.env, &b.ctx.io_config, iv)?))
        }
        _ => Err(diag::syntax_error_near(&expr.to_string(), b.pos(expr))),
    }
}

/// Normalize a `SET TIME ZONE INTERVAL ...` value into PG's `INTERVAL '[-]HH:MM:SS'` text, or
/// reject months, days, or infinities with 22023.
pub(crate) fn format_timezone_interval(
    env: &dyn pgarbor_types::context::TypeEnv,
    io_config: &pgarbor_types::context::IoConfig,
    iv: pgarbor_types::Interval,
) -> Result<String> {
    if iv.months != 0 || iv.days != 0 || iv.is_infinite() {
        let shown = pgarbor_types::io::output(
            &pgarbor_types::context::IoCtx::new(env, io_config),
            pgarbor_types::TypeId::INTERVAL,
            &Datum::Interval(iv),
        )?;
        let err = PgError::new(
            pgarbor_common::SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid value for parameter \"TimeZone\": \"{shown}\""),
        );
        return Err(if iv.months != 0 {
            err.with_detail("Cannot specify months in time zone interval.")
        } else if iv.days != 0 {
            err.with_detail("Cannot specify days in time zone interval.")
        } else {
            err
        });
    }
    let secs = iv.micros.unsigned_abs() / 1_000_000;
    let sign = if iv.micros < 0 { "-" } else { "" };
    let text = format!("{sign}{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60);
    Ok(format!("INTERVAL '{text}'"))
}

/// The value of a `SET` (one or several arguments). A single `DEFAULT` is [`SetValue::Default`];
/// several arguments form a list, and `DEFAULT` inside a list is a syntax error.
fn set_value(b: &mut Binder, values: &[Expr], zone: bool, pos: Option<u32>) -> Result<SetValue> {
    match values {
        [] => Err(diag::syntax("syntax error", pos)),
        [single] => match render_arg(b, single, zone)? {
            Arg::Default => Ok(SetValue::Default),
            Arg::Text(t) => Ok(SetValue::Values(vec![t])),
        },
        many => {
            let mut out = Vec::with_capacity(many.len());
            for e in many {
                match render_arg(b, e, false)? {
                    Arg::Text(t) => out.push(t),
                    Arg::Default => return Err(diag::syntax("syntax error", b.pos(e))),
                }
            }
            Ok(SetValue::Values(out))
        }
    }
}

/// Position (1-based char offset) of the first whole-word, case-insensitive occurrence of `word` in the
/// statement text; the parser keeps no span for transaction modes.
fn word_pos(b: &Binder, word: &str) -> Option<u32> {
    let text = b.src.text();
    let lower = text.to_ascii_lowercase();
    let mut from = 0usize;
    while let Some(i) = lower[from..].find(word) {
        let start = from + i;
        let end = start + word.len();
        let before_ok = start == 0 || !lower.as_bytes()[start - 1].is_ascii_alphanumeric() && lower.as_bytes()[start - 1] != b'_';
        let after_ok = end >= lower.len() || !lower.as_bytes()[end].is_ascii_alphanumeric() && lower.as_bytes()[end] != b'_';
        if before_ok && after_ok {
            return Some(b.src.pos_of_byte(start));
        }
        from = end;
    }
    None
}

/// Transaction characteristics. PG applies the items in order, so the last one given wins
/// (`BEGIN READ ONLY, READ WRITE` is read-write). `SNAPSHOT` is not a PG isolation level.
fn txn_modes(modes: &[TransactionMode], pos: Option<u32>) -> Result<TxnModes> {
    let mut out = TxnModes::default();
    for mode in modes {
        match mode {
            TransactionMode::AccessMode(TransactionAccessMode::ReadOnly) => out.read_only = Some(true),
            TransactionMode::AccessMode(TransactionAccessMode::ReadWrite) => out.read_only = Some(false),
            TransactionMode::IsolationLevel(level) => {
                let iso = match level {
                    TransactionIsolationLevel::ReadUncommitted => IsolationLevel::ReadUncommitted,
                    TransactionIsolationLevel::ReadCommitted => IsolationLevel::ReadCommitted,
                    TransactionIsolationLevel::RepeatableRead => IsolationLevel::RepeatableRead,
                    TransactionIsolationLevel::Serializable => IsolationLevel::Serializable,
                    TransactionIsolationLevel::Snapshot => return Err(diag::syntax_error_near("SNAPSHOT", pos)),
                };
                out.isolation = Some(iso);
            }
        }
    }
    Ok(out)
}

/// Non-PG modifiers (`DEFERRED`, `IMMEDIATE`, `EXCLUSIVE`, `TRY`, `CATCH`) are syntax errors.
fn reject_modifier(modifier: &Option<TransactionModifier>, pos: Option<u32>) -> Result<()> {
    match modifier {
        None => Ok(()),
        Some(m) => Err(diag::syntax_error_near(&m.to_string(), pos)),
    }
}

/// BEGIN / START TRANSACTION / COMMIT / END / ROLLBACK / ABORT / SAVEPOINT / RELEASE.
pub fn bind_transaction(b: &mut Binder, stmt: &Statement) -> Result<BoundStatement> {
    let pos = b.pos(stmt);
    match stmt {
        Statement::StartTransaction { modes, begin, transaction, modifier, statements, exception, has_end_keyword } => {
            // BEGIN ... END blocks (scripting) are not PG transaction syntax.
            if !statements.is_empty() || exception.is_some() || *has_end_keyword {
                return Err(PgError::syntax("syntax error", pos));
            }
            reject_modifier(modifier, pos)?;
            match transaction {
                Some(BeginTransactionKind::Tran) => return Err(diag::syntax_error_near("TRAN", pos)),
                Some(BeginTransactionKind::Work) if !*begin => return Err(diag::syntax_error_near("WORK", pos)),
                _ => {}
            }
            let modes = txn_modes(modes, word_pos(b, "snapshot").or(pos))?;
            Ok(BoundStatement::Transaction(TransactionStmt::Begin(modes)))
        }
        // END is COMMIT (`end` only records the spelling).
        Statement::Commit { chain, modifier, .. } => {
            reject_modifier(modifier, pos)?;
            Ok(BoundStatement::Transaction(TransactionStmt::Commit { chain: *chain }))
        }
        Statement::Rollback { chain, savepoint } => match savepoint {
            None => Ok(BoundStatement::Transaction(TransactionStmt::Rollback { chain: *chain })),
            Some(name) => {
                // PG: `ROLLBACK [WORK] TO [SAVEPOINT] name` takes no AND CHAIN.
                if *chain {
                    return Err(diag::syntax_error_near("AND", pos));
                }
                let name = b.ident(name);
                Ok(BoundStatement::Transaction(TransactionStmt::RollbackToSavepoint(name)))
            }
        },
        Statement::Savepoint { name } => {
            let name = b.ident(name);
            Ok(BoundStatement::Transaction(TransactionStmt::Savepoint(name)))
        }
        Statement::ReleaseSavepoint { name } => {
            let name = b.ident(name);
            Ok(BoundStatement::Transaction(TransactionStmt::ReleaseSavepoint(name)))
        }
        _ => Err(PgError::internal("bind_transaction called with a non-transaction statement")),
    }
}

/// SET (all forms, including `SET TRANSACTION`) and RESET.
pub fn bind_set(b: &mut Binder, stmt: &Statement) -> Result<BoundStatement> {
    let pos = b.pos(stmt);
    match stmt {
        Statement::Set(set) => bind_set_stmt(b, set, pos),
        Statement::Reset(reset) => bind_reset(b, &reset.reset, pos),
        _ => Err(PgError::internal("bind_set called with a non-SET statement")),
    }
}

fn bind_set_stmt(b: &mut Binder, set: &Set, pos: Option<u32>) -> Result<BoundStatement> {
    match set {
        Set::SingleAssignment { scope, hivevar, variable, values } => {
            if *hivevar {
                return Err(diag::syntax("syntax error", pos));
            }
            let scope = scope_of(scope.as_ref(), pos)?;
            let name = object_name_text(b, variable, pos)?;
            let value = set_value(b, values, false, pos)?;
            Ok(BoundStatement::Set(SetStmt { scope, name, value }))
        }
        // `SET TIME ZONE v` is `SET timezone TO v`; LOCAL/DEFAULT reset it.
        Set::SetTimeZone { local, value } => {
            let scope = if *local { SetScope::Local } else { SetScope::Session };
            let value = match render_arg(b, value, true)? {
                Arg::Default => SetValue::Default,
                Arg::Text(t) => SetValue::Values(vec![t]),
            };
            Ok(BoundStatement::Set(SetStmt { scope, name: "timezone".to_string(), value }))
        }
        // `SET NAMES enc` is `SET client_encoding TO enc` (PG has no COLLATE here).
        Set::SetNames { charset_name, collation_name } => {
            if collation_name.is_some() {
                return Err(diag::syntax_error_near("COLLATE", pos));
            }
            let enc = b.ident(charset_name);
            Ok(BoundStatement::Set(SetStmt {
                scope: SetScope::Session,
                name: "client_encoding".to_string(),
                value: SetValue::Values(vec![enc]),
            }))
        }
        Set::SetNamesDefault {} => Ok(BoundStatement::Set(SetStmt {
            scope: SetScope::Session,
            name: "client_encoding".to_string(),
            value: SetValue::Default,
        })),
        Set::SetRole { context_modifier, role_name } => {
            let local = scope_of(context_modifier.as_ref(), pos)? == SetScope::Local;
            let role = role_name.as_ref().map(|r| b.ident(r));
            Ok(BoundStatement::SetRole { role, local })
        }
        Set::SetSessionAuthorization(param) => {
            let local = scope_of(Some(&param.scope), pos)? == SetScope::Local;
            let user = match &param.kind {
                SetSessionAuthorizationParamKind::Default => None,
                SetSessionAuthorizationParamKind::User(id) => Some(b.ident(id)),
            };
            Ok(BoundStatement::SetSessionAuthorization { user, local })
        }
        Set::SetTransaction { modes, snapshot, session } => {
            if let Some(id) = snapshot {
                let Value::SingleQuotedString(id) = &id.value else {
                    return Err(diag::syntax("syntax error", pos));
                };
                return Ok(BoundStatement::Transaction(TransactionStmt::ImportSnapshot(id.clone())));
            }
            if modes.is_empty() {
                return Err(PgError::syntax("syntax error at end of input", None));
            }
            let modes = txn_modes(modes, word_pos(b, "snapshot").or(pos))?;
            if *session {
                Ok(BoundStatement::Transaction(TransactionStmt::SetSessionCharacteristics(modes)))
            } else {
                Ok(BoundStatement::Transaction(TransactionStmt::SetTransaction(modes)))
            }
        }
        Set::ParenthesizedAssignments { .. } | Set::MultipleAssignments { .. } | Set::SetSessionParam(_) => {
            Err(diag::syntax("syntax error", pos))
        }
    }
}

/// RESET name | ALL, plus the RESET forms that map onto other statements.
fn bind_reset(b: &mut Binder, reset: &Reset, pos: Option<u32>) -> Result<BoundStatement> {
    match reset {
        Reset::ALL => Ok(BoundStatement::Reset(None)),
        Reset::SessionAuthorization => Ok(BoundStatement::SetSessionAuthorization { user: None, local: false }),
        Reset::ConfigurationParameter(name) => {
            let name = object_name_text(b, name, pos)?;
            Ok(BoundStatement::Reset(Some(name)))
        }
    }
}

/// The `SET` / `RESET` of an `ALTER SYSTEM`; `DEFAULT` removes the entry as RESET does.
pub fn bind_alter_system(b: &mut Binder, stmt: &Statement) -> Result<BoundStatement> {
    let (name, values) = match bind_set(b, stmt)? {
        BoundStatement::Set(SetStmt { name, value: SetValue::Values(v), .. }) => (Some(name), Some(v)),
        BoundStatement::Set(SetStmt { name, value: SetValue::Default, .. }) => (Some(name), None),
        BoundStatement::Reset(name) => (name, None),
        _ => return Err(diag::unsupported_construct("this form of ALTER SYSTEM", None)),
    };
    Ok(BoundStatement::AlterSystem { name, values })
}

/// SHOW.
pub fn bind_show(b: &mut Binder, stmt: &Statement) -> Result<BoundStatement> {
    let Statement::ShowVariable { variable } = stmt else {
        return Err(PgError::internal("bind_show called with a non-SHOW statement"));
    };
    if variable.len() == 1 && variable[0].quote_style.is_none() && variable[0].value.eq_ignore_ascii_case("all") {
        return Ok(BoundStatement::Show(None));
    }
    // Special spellings of PG's SHOW grammar.
    if words_match(variable, &["time", "zone"]) {
        return Ok(BoundStatement::Show(Some("timezone".to_string())));
    }
    if words_match(variable, &["transaction", "isolation", "level"]) {
        return Ok(BoundStatement::Show(Some("transaction_isolation".to_string())));
    }
    if words_match(variable, &["session", "authorization"]) {
        return Ok(BoundStatement::Show(Some("session_authorization".to_string())));
    }
    if variable.is_empty() {
        // `SHOW` with no name: the grammar needs a name, so the parser fails at end of input.
        return Err(crate::diag::syntax_error_eof(b.src.end_pos()));
    }
    let mut parts = Vec::with_capacity(variable.len());
    for id in variable {
        parts.push(b.ident(id));
    }
    Ok(BoundStatement::Show(Some(parts.join("."))))
}

/// `LOAD 'filename'`: PostgreSQL's grammar takes a string literal only.
pub fn bind_load(file: &Ident) -> Result<BoundStatement> {
    if file.quote_style != Some('\'') {
        return Err(PgError::new(pgarbor_common::SqlState::SYNTAX_ERROR, format!("syntax error at or near \"{file}\"")));
    }
    Ok(BoundStatement::Load(file.value.clone()))
}

/// DISCARD.
pub fn bind_discard(b: &mut Binder, stmt: &Statement) -> Result<BoundStatement> {
    let _ = b;
    match stmt {
        Statement::Discard { object_type } => {
            let kind = match object_type {
                DiscardObject::ALL => DiscardKind::All,
                DiscardObject::PLANS => DiscardKind::Plans,
                DiscardObject::SEQUENCES => DiscardKind::Sequences,
                DiscardObject::TEMP => DiscardKind::Temp,
            };
            Ok(BoundStatement::Discard(kind))
        }
        _ => Err(PgError::internal("bind_discard called with a non-DISCARD statement")),
    }
}

/// `BEGIN` / `START TRANSACTION` / `SET TRANSACTION` / `SET SESSION CHARACTERISTICS` carrying a
/// `[NOT] DEFERRABLE` mode (from `ExtraStatement::TransactionModes`).
pub fn bind_transaction_modes(
    kind: TxnCommandKind,
    isolation: Option<IsolationLevel>,
    read_only: Option<bool>,
    deferrable: Option<bool>,
) -> Result<BoundStatement> {
    let modes = TxnModes { isolation, read_only, deferrable };
    let stmt = match kind {
        TxnCommandKind::Begin | TxnCommandKind::StartTransaction => TransactionStmt::Begin(modes),
        TxnCommandKind::SetTransaction => TransactionStmt::SetTransaction(modes),
        TxnCommandKind::SetSessionCharacteristics => TransactionStmt::SetSessionCharacteristics(modes),
    };
    Ok(BoundStatement::Transaction(stmt))
}

/// `SET CONSTRAINTS` (from `ExtraStatement::SetConstraints`).
pub fn bind_set_constraints(b: &mut Binder, names: Option<&[ObjectName]>, deferred: bool) -> Result<BoundStatement> {
    let names = names.map(|names| names.iter().map(|n| b.qual(n)).collect::<Result<Vec<_>>>()).transpose()?;
    Ok(BoundStatement::SetConstraints(ConstraintsSet { names, deferred }))
}

#[cfg(test)]
#[path = "utility_session_tests.rs"]
mod tests;
