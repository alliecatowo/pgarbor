//! PREPARE / EXECUTE / DEALLOCATE, EXPLAIN, LISTEN/NOTIFY/UNLISTEN, LOCK, VACUUM/ANALYZE/REINDEX/
//! CLUSTER/CHECKPOINT (SQL-41). PG references: `prepare.c` (`PrepareQuery`, `ExecuteQuery`,
//! `EvaluateParams`), `explain.c` (`ExplainQuery`, option parsing `ExplainQuery` switch), `async.c`,
//! `lockcmds.c` (`LockTableCommand`), `vacuum.c`, `gram.y`.
//!
//! ## PREPARE (`Statement::Prepare { name, data_types, statement }`)
//! `data_types` -> declared parameter types (`types::resolve_data_type`); the inner statement is bound
//! with a FRESH parameter table seeded with those types (`BindContext::declared_params` semantic: build a
//! nested `ParamTable::new(&declared)` and swap it into the Binder while binding the inner statement via
//! `dispatch::bind_inner_statement(.., top_level = false)`; only `SELECT`, `INSERT`, `UPDATE`, `DELETE`,
//! `MERGE`, `VALUES` allowed: 42601 `syntax error at or near ...`-style `PREPARE` of other statements
//! is a grammar error). Result `BoundPrepare { name (folded), param_types (final, after inference;
//! 42P18 if unresolved), statement, text }`; `text` = the PREPARE statement's own source text
//! (what `pg_prepared_statements.statement` shows). Duplicate prepared-statement names (42P05
//! `prepared statement "x" already exists`) are the SESSION's check.
//! ## EXECUTE (`Statement::Execute { name, parameters, using, has_parentheses, immediate, into, output, default }`)
//! `parameters` bound with `ExprCtx::execute_args()` (no columns; sub-selects allowed; `$n` not allowed:
//! 42P02) -> `BoundExecute { name, args }`; coercion to the prepared statement's parameter types happens in
//! the session with [`coerce_execute_args`] (42804 `parameter $1 of type integer cannot be coerced to the
//! expected type text`, 42601? `wrong number of parameters for prepared statement "x"` 42601 DETAIL
//! `Expected 2 parameters but got 1.`; 26000 `prepared statement "x" does not exist`). `EXECUTE IMMEDIATE`,
//! `INTO`, `OUTPUT`, `DEFAULT`: 42601.
//! ## DEALLOCATE (`Statement::Deallocate { name, prepare }`) -> `Deallocate(Some(name))`; `DEALLOCATE ALL`
//! (name `ALL`) -> `Deallocate(None)`.
//!
//! ## EXPLAIN (`Statement::Explain { describe_alias, analyze, verbose, query_plan, estimate, statement,
//! format, options }`)
//! `describe_alias` DESCRIBE/DESC (MySQL) -> 42601. Options in the parenthesized list `(ANALYZE [bool],
//! VERBOSE, COSTS, SETTINGS, GENERIC_PLAN, BUFFERS, SERIALIZE, WAL, TIMING, SUMMARY, MEMORY, FORMAT
//! TEXT|XML|JSON|YAML)` and the legacy `EXPLAIN [ANALYZE] [VERBOSE] stmt`; unknown option: 42601
//! `unrecognized EXPLAIN option "x"`; `FORMAT bad`: 22023 `unrecognized value for EXPLAIN option
//! "format": "bad"` (both positioned at the option; oracle). Defaults in `ExplainOptions::default()` (`COSTS` on; `ANALYZE` implies
//! `TIMING`/`SUMMARY`/`BUFFERS` off here). The inner statement is bound with `dispatch::bind_inner_statement`
//! and must be plannable (`SELECT`, `INSERT`, `UPDATE`, `DELETE`, `VALUES`, `CREATE TABLE AS`, `EXECUTE`,
//! `DECLARE`, `REFRESH MATERIALIZED VIEW`); anything else is a grammar error 42601. Result
//! `Explain(Box<BoundExplain{options, statement}>)`.
//!
//! ## LISTEN / UNLISTEN / NOTIFY
//! `LISTEN ch` -> `Listen(ch)` (channel is an identifier, folded, max 63 bytes); `UNLISTEN ch|*` ->
//! `Unlisten`; `NOTIFY ch [, 'payload']` -> `Notify { channel, payload }` (payload must be a string literal;
//! > 7999 bytes: 22023 `payload string too long`; channel empty: 22023 `channel name cannot be empty`).
//! ## LOCK (`Statement::Lock(LockTableStmt { tables, lock_mode, nowait, only, .. })`)
//! `LOCK [TABLE] [ONLY] t,.. [IN mode MODE] [NOWAIT]` -> `Lock(BoundLock{tables, mode, nowait})`; default
//! mode ACCESS EXCLUSIVE; tables resolved (42P01), must be tables/views.
//! ## Maintenance
//! `VACUUM [(opts)|FULL|FREEZE|ANALYZE|VERBOSE] [t,..]`, `ANALYZE [t]` (`Statement::Analyze`),
//! `REINDEX ...`, `CLUSTER`, `CHECKPOINT` -> `Maintenance { kind, targets: Vec<Oid> }` (accepted, no
//! physical effect; targets resolved so missing tables still error 42P01). `VACUUM` cannot run inside
//! a transaction block (25001, session).
use pgarbor_catalog::RelKind;
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::catalog_data::CastContext;
use pgarbor_types::TypeId;
use sqlparser::ast::{Expr, Ident, Statement, UtilityOption, Value};

use sqlparser::tokenizer::Token;

use super::context::{BindContext, Binder, BoundArg, ExprCtx};
use super::params::ParamTable;
use super::{coerce, dispatch, expr, params, types};
use crate::diag;
use crate::ir::{
    BoundExecute, BoundExpr, BoundPrepare, BoundStatement, CoercionForm, ExplainFormat, ExplainOptions,
    ExplainSerialize, ExprKind,
};
use crate::names::QualName;

#[cfg(test)]
use pgarbor_catalog::CatalogEnv;
#[cfg(test)]
use crate::extra_stmt::MaintenanceOption;

// ---------------------------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------------------------

/// Position of an identifier.
pub(super) fn ident_pos(b: &Binder, id: &Ident) -> Option<u32> {
    b.pos_span(id.span)
}

/// An unquoted identifier spelled `word` (case-insensitive), e.g. the keyword `ALL`.
fn is_keyword(id: &Ident, word: &str) -> bool {
    id.quote_style.is_none() && id.value.eq_ignore_ascii_case(word)
}

/// `syntax error at or near "<token>"`, where the token is the word the query text has at
/// character position `pos` (PG prints the token as written).
pub(super) fn syntax_error_at(b: &Binder, pos: Option<u32>) -> PgError {
    let token: String = match pos {
        Some(p) => b
            .src
            .text()
            .chars()
            .skip(p.saturating_sub(1) as usize)
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect(),
        None => String::new(),
    };
    if token.is_empty() {
        PgError::syntax("syntax error", pos)
    } else {
        diag::syntax_error_near(&token, pos)
    }
}

/// 3-part names must name the connected database.
pub(super) fn check_database(b: &Binder, qn: &QualName) -> Result<()> {
    match &qn.catalog {
        Some(cat) if *cat != b.ctx.session.database => {
            Err(diag::cross_database_relation(&format!("{cat}.{}", qn.display()), qn.pos))
        }
        _ => Ok(()),
    }
}

/// Relation kinds that VACUUM / ANALYZE / CLUSTER / REINDEX TABLE act on.
pub(super) fn is_table_like(kind: RelKind) -> bool {
    matches!(kind, RelKind::Table | RelKind::PartitionedTable | RelKind::MatView)
}

/// Kind word of PG's `errdetail_relkind_not_supported`.
pub(super) fn kind_plural(kind: RelKind) -> &'static str {
    match kind {
        RelKind::Table | RelKind::PartitionedTable => "tables",
        RelKind::View => "views",
        RelKind::MatView => "materialized views",
        RelKind::Index => "indexes",
        RelKind::PartitionedIndex => "partitioned indexes",
        RelKind::Sequence => "sequences",
        RelKind::CompositeType => "composite types",
        RelKind::ForeignTable => "foreign tables",
        RelKind::Toast => "TOAST tables",
    }
}

/// A channel name: folded and truncated like any identifier (`b.ident`); empty is 22023.
pub(super) fn channel_name(b: &mut Binder, id: &Ident) -> Result<String> {
    let name = b.ident(id);
    if name.is_empty() {
        let pos = ident_pos(b, id);
        return Err(diag::with_position(
            PgError::new(SqlState::INVALID_PARAMETER_VALUE, "channel name cannot be empty"),
            pos,
        ));
    }
    Ok(name)
}

// ---------------------------------------------------------------------------------------------
// PREPARE / EXECUTE / DEALLOCATE
// ---------------------------------------------------------------------------------------------

/// Statements PREPARE accepts (PG `PreparableStmt`).
fn is_preparable(s: &Statement) -> bool {
    matches!(
        s,
        Statement::Query(_) | Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::Merge(_)
    )
}

/// `Binder::scratch` keys for PREPARE: the statement's 1-based character position and the whole
/// submitted query string.
pub(super) const PREPARE_POS_KEY: &str = "prepare position";
pub(super) const PREPARE_SOURCE_KEY: &str = "prepare query string";

/// 1-based character positions of the items of a PREPARE parameter type list, in the statement
/// that starts at character `start`.
fn prepare_type_positions(text: &str, src: &crate::source::SourceMap, start: u32) -> Vec<u32> {
    let mut out = Vec::new();
    // As the statement parser tokenizes: the body may hold an operator that a comment ends.
    let Ok(tokens) = crate::operator_cuts::tokenize(text, src) else { return out };
    // Token locations are line and column; errors want the character position.
    let breaks = text.chars().zip(1u64..).filter_map(|(c, next)| (c == '\n').then_some(next));
    let line_starts: Vec<u64> = std::iter::once(0).chain(breaks).collect();
    let mut depth = 0usize;
    let mut item_next = false;
    // Comments are whitespace tokens.
    for t in tokens.iter().filter(|t| !matches!(t.token, Token::Whitespace(_))) {
        if item_next {
            let line = usize::try_from(t.span.start.line).ok().and_then(|l| line_starts.get(l.checked_sub(1)?));
            let Some(before) = line.and_then(|l| u32::try_from(l + t.span.start.column.saturating_sub(1)).ok()) else { break };
            out.push(start + before);
            item_next = false;
        }
        match t.token {
            Token::LParen => {
                depth += 1;
                item_next = depth == 1;
            }
            Token::RParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    break;
                }
            }
            Token::Comma if depth == 1 => item_next = true,
            _ => {}
        }
    }
    out
}

/// PREPARE.
pub fn bind_prepare(b: &mut Binder, stmt: &Statement, stmt_text: &str) -> Result<BoundStatement> {
    let Statement::Prepare { name, data_types, statement } = stmt else {
        return Err(PgError::internal("bind_prepare called with a non-PREPARE statement"));
    };
    let inner: &Statement = statement.as_ref();
    if !is_preparable(inner) {
        return Err(syntax_error_at(b, b.pos(inner)));
    }
    let prepared_name = b.ident(name);
    let mut declared: Vec<TypeId> = Vec::with_capacity(data_types.len());
    let positions = b.scratch.get(PREPARE_POS_KEY).and_then(|p| p.parse::<u32>().ok()).map(|start| prepare_type_positions(stmt_text, b.src, start));
    for (i, dt) in data_types.iter().enumerate() {
        let pos = positions.as_ref().and_then(|p| p.get(i).copied());
        declared.push(types::resolve_data_type(b, dt, pos)?.id);
    }

    // The inner statement sees its own parameter table, seeded with the declared types.
    let saved = std::mem::replace(&mut b.params, ParamTable::new(&declared));
    let bound = bind_prepared_inner(b, inner);
    b.params = saved;
    let (bound_inner, param_types) = bound?;

    Ok(BoundStatement::Prepare(Box::new(BoundPrepare {
        name: prepared_name,
        param_types,
        statement: Box::new(bound_inner),
        depends_on_role: b.depends_on_role.get(),
        text: stmt_text.to_string(),
        query_string: b.scratch.get(PREPARE_SOURCE_KEY).cloned().unwrap_or_else(|| stmt_text.to_string()),
    })))
}

/// Bind the statement inside PREPARE and finalize its parameter types.
fn bind_prepared_inner(b: &mut Binder, inner: &Statement) -> Result<(BoundStatement, Vec<TypeId>)> {
    // Its `$n` are its own, not those of the routine that prepares it.
    let _variables = super::plhook::suspend();
    // PG rewrites a prepared statement by the rules of its target like any other.
    let levels = super::rule_rewrite::bind_levels(b, |b| dispatch::bind_inner_statement(b, inner, false))?;
    let bound = super::rule_rewrite::rewrite(b, levels)?;
    let final_types = params::finalize(b)?;
    Ok((bound, final_types))
}

/// First `$n` referenced inside a bound expression, if any.
fn first_param(e: &BoundExpr) -> Option<u32> {
    let mut found: Option<u32> = None;
    e.walk(&mut |x: &BoundExpr| {
        if found.is_some() {
            return false;
        }
        if let ExprKind::Param(n) = &x.kind {
            found = Some(*n);
            return false;
        }
        true
    });
    found
}

/// EXECUTE.
pub fn bind_execute(b: &mut Binder, stmt: &Statement) -> Result<BoundStatement> {
    let Statement::Execute { name, parameters, immediate, into, using, output, default, .. } = stmt else {
        return Err(PgError::internal("bind_execute called with a non-EXECUTE statement"));
    };
    if *immediate {
        return Err(diag::syntax_error_near("IMMEDIATE", None));
    }
    if !into.is_empty() {
        return Err(diag::syntax_error_near("INTO", None));
    }
    if !using.is_empty() {
        return Err(diag::syntax_error_near("USING", None));
    }
    if *output {
        return Err(diag::syntax_error_near("OUTPUT", None));
    }
    if *default {
        return Err(diag::syntax_error_near("DEFAULT", None));
    }
    let Some(name) = name else {
        return Err(diag::syntax_error_near(";", None));
    };
    let qn = b.qual(name)?;
    if qn.schema.is_some() || qn.catalog.is_some() {
        return Err(diag::syntax_error_near(".", qn.pos));
    }

    let mut args: Vec<BoundExpr> = Vec::with_capacity(parameters.len());
    let mut arg_positions: Vec<Option<u32>> = Vec::with_capacity(parameters.len());
    for arg_ast in parameters {
        arg_positions.push(b.pos(arg_ast));
        let arg = expr::bind_arg(b, arg_ast, ExprCtx::execute_args())?;
        if let Some(n) = first_param(&arg.expr) {
            let mut e = PgError::new(SqlState::UNDEFINED_PARAMETER, format!("there is no parameter ${n}"));
            e.position = b.pos(arg_ast);
            return Err(e);
        }
        args.push(arg.expr);
    }
    Ok(BoundStatement::Execute(Box::new(BoundExecute { name: qn.name, args, arg_positions })))
}

/// DEALLOCATE.
pub fn bind_deallocate(b: &mut Binder, stmt: &Statement) -> Result<BoundStatement> {
    let Statement::Deallocate { name, .. } = stmt else {
        return Err(PgError::internal("bind_deallocate called with a non-DEALLOCATE statement"));
    };
    if is_keyword(name, "all") {
        return Ok(BoundStatement::Deallocate(None));
    }
    Ok(BoundStatement::Deallocate(Some(b.ident(name))))
}

/// Coerce EXECUTE arguments to the prepared statement's parameter types (used by the session, which
/// owns the prepared statement table). Each arg: assignment-context coercion (PG `EvaluateParams` uses
/// `coerce_to_target_type` with `COERCION_ASSIGNMENT`); wrong count -> 42601 `wrong number of parameters
/// for prepared statement "name"` DETAIL `Expected N parameters but got M.`; type failure -> 42804
/// `parameter $1 of type integer cannot be coerced to the expected type text` HINT `You will need to
/// rewrite or cast the expression.` Pure over `BoundExpr` + the catalog env; no Binder state: it builds
/// a throwaway `Binder`.
pub fn coerce_execute_args(
    ctx: &BindContext,
    src: &crate::source::SourceMap,
    name: &str,
    args: Vec<BoundExpr>,
    param_types: &[TypeId],
) -> Result<Vec<BoundExpr>> {
    coerce_execute_args_at(ctx, src, name, args, param_types, &[])
}

/// [`coerce_execute_args`] with the source position of each argument (`positions[i]`, when known): a
/// coercion error such as 22P02 for `EXECUTE q('abc')` points at the argument's text, as PG does.
pub fn coerce_execute_args_at(
    ctx: &BindContext,
    src: &crate::source::SourceMap,
    name: &str,
    args: Vec<BoundExpr>,
    param_types: &[TypeId],
    positions: &[Option<u32>],
) -> Result<Vec<BoundExpr>> {
    if args.len() != param_types.len() {
        return Err(PgError::new(
            SqlState::SYNTAX_ERROR,
            format!("wrong number of parameters for prepared statement \"{name}\""),
        )
        .with_detail(format!("Expected {} parameters but got {}.", param_types.len(), args.len())));
    }
    let mut b = Binder::new(ctx, src);
    let mut out: Vec<BoundExpr> = Vec::with_capacity(args.len());
    for (i, (arg, target)) in args.into_iter().zip(param_types.iter().copied()).enumerate() {
        let given = arg.ty;
        let bound_arg = BoundArg::new(arg, None);
        let coerced = coerce::try_coerce(&mut b, &bound_arg, target, CastContext::Assignment, CoercionForm::Implicit)
            .map_err(|mut err| {
                if err.position.is_none() {
                    err.position = positions.get(i).copied().flatten();
                }
                err
            })?;
        match coerced {
            Some(coerced) => out.push(coerced),
            None => {
                let msg = format!(
                    "parameter ${} of type {} cannot be coerced to the expected type {}",
                    i + 1,
                    b.type_name(given),
                    b.type_name(target)
                );
                let mut err = PgError::new(SqlState::DATATYPE_MISMATCH, msg)
                    .with_hint("You will need to rewrite or cast the expression.");
                err.position = positions.get(i).copied().flatten();
                return Err(err);
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// EXPLAIN
// ---------------------------------------------------------------------------------------------

/// Statements EXPLAIN accepts (PG `ExplainableStmt`).
pub(super) fn is_explainable(s: &Statement) -> bool {
    match s {
        Statement::Query(_) | Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::Merge(_) => true,
        Statement::Execute { .. } | Statement::Declare { .. } => true,
        Statement::CreateTable(ct) => ct.query.is_some(),
        Statement::CreateView(cv) => cv.materialized,
        _ => false,
    }
}

/// `EXPLAIN option requires ANALYZE` (PG `ParseExplainOptionList`).
fn requires_analyze(opt: &str) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("EXPLAIN option {opt} requires ANALYZE"))
}

/// `unrecognized value for EXPLAIN option "x": "y"`, positioned at the option.
fn bad_option_value(name: &str, value: &str, pos: Option<u32>) -> PgError {
    diag::with_position(
        PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("unrecognized value for EXPLAIN option \"{name}\": \"{value}\""),
        ),
        pos,
    )
}

/// PG `defGetBoolean` spellings.
fn parse_bool_word(text: &str) -> Option<bool> {
    match text.to_ascii_lowercase().as_str() {
        "true" | "t" | "yes" | "y" | "on" | "1" => Some(true),
        "false" | "f" | "no" | "n" | "off" | "0" => Some(false),
        _ => None,
    }
}

/// PG `defGetBoolean`: a missing argument means true; anything else not boolean is 42601.
pub(super) fn option_bool(name: &str, arg: Option<&Expr>) -> Result<bool> {
    let not_boolean = || PgError::new(SqlState::SYNTAX_ERROR, format!("{name} requires a Boolean value"));
    match arg {
        None => Ok(true),
        Some(Expr::Value(v)) => match &v.value {
            Value::Boolean(flag) => Ok(*flag),
            Value::SingleQuotedString(text) => parse_bool_word(text).ok_or_else(not_boolean),
            // `defGetBoolean` T_Integer: only 0 and 1.
            Value::Number(text, _) => match text.as_str() {
                "1" => Ok(true),
                "0" => Ok(false),
                _ => Err(not_boolean()),
            },
            _ => Err(not_boolean()),
        },
        Some(Expr::Identifier(id)) => parse_bool_word(&id.value).ok_or_else(not_boolean),
        Some(_) => Err(not_boolean()),
    }
}

/// PG `defGetString`: an identifier (folded unless quoted) or a string literal.
fn option_text(name: &str, arg: Option<&Expr>) -> Result<String> {
    let missing = || PgError::new(SqlState::SYNTAX_ERROR, format!("{name} requires a parameter"));
    match arg {
        Some(Expr::Identifier(id)) => {
            if id.quote_style.is_some() {
                Ok(id.value.clone())
            } else {
                Ok(id.value.to_ascii_lowercase())
            }
        }
        Some(Expr::Value(v)) => match &v.value {
            Value::SingleQuotedString(text) => Ok(text.clone()),
            _ => Err(missing()),
        },
        _ => Err(missing()),
    }
}

/// Parenthesized EXPLAIN options (PG `ParseExplainOptionList`, explain_state.c). Defaults: COSTS on;
/// TIMING, BUFFERS and SUMMARY follow ANALYZE unless written explicitly.
pub(super) fn parse_explain_options(b: &Binder, list: &[UtilityOption]) -> Result<ExplainOptions> {
    let mut o = ExplainOptions::default();
    let mut timing: Option<bool> = None;
    let mut buffers: Option<bool> = None;
    let mut summary: Option<bool> = None;
    let mut generic_plan = false;
    let mut memory = false;

    for opt in list {
        let name = opt.name.value.to_ascii_lowercase();
        let pos = ident_pos(b, &opt.name);
        let arg = opt.arg.as_ref();
        match name.as_str() {
            "analyze" => o.analyze = option_bool(&name, arg)?,
            "verbose" => o.verbose = option_bool(&name, arg)?,
            "costs" => o.costs = option_bool(&name, arg)?,
            "buffers" => buffers = Some(option_bool(&name, arg)?),
            "wal" => o.wal = option_bool(&name, arg)?,
            "settings" => o.settings = option_bool(&name, arg)?,
            "generic_plan" => generic_plan = option_bool(&name, arg)?,
            "timing" => timing = Some(option_bool(&name, arg)?),
            "summary" => summary = Some(option_bool(&name, arg)?),
            "memory" => memory = option_bool(&name, arg)?,
            "serialize" => {
                o.serialize = match arg {
                    // SERIALIZE without an argument means TEXT.
                    None => Some(ExplainSerialize::Text),
                    Some(_) => {
                        let v = option_text(&name, arg)?;
                        match v.as_str() {
                            "off" | "none" => None,
                            "text" => Some(ExplainSerialize::Text),
                            "binary" => Some(ExplainSerialize::Binary),
                            _ => return Err(bad_option_value(&name, &v, pos)),
                        }
                    }
                };
            }
            "format" => {
                let v = option_text(&name, arg)?;
                o.format = match v.as_str() {
                    "text" => ExplainFormat::Text,
                    "xml" => ExplainFormat::Xml,
                    "json" => ExplainFormat::Json,
                    "yaml" => ExplainFormat::Yaml,
                    _ => return Err(bad_option_value(&name, &v, pos)),
                };
            }
            _ => {
                return Err(diag::with_position(
                    PgError::new(SqlState::SYNTAX_ERROR, format!("unrecognized EXPLAIN option \"{name}\"")),
                    pos,
                ));
            }
        }
    }

    if o.wal && !o.analyze {
        return Err(requires_analyze("WAL"));
    }
    o.timing = timing.unwrap_or(o.analyze);
    o.buffers = buffers.unwrap_or(o.analyze);
    o.summary = summary.unwrap_or(o.analyze);
    if o.timing && !o.analyze {
        return Err(requires_analyze("TIMING"));
    }
    if o.serialize.is_some() && !o.analyze {
        return Err(requires_analyze("SERIALIZE"));
    }
    if generic_plan && o.analyze {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "EXPLAIN options ANALYZE and GENERIC_PLAN cannot be used together",
        ));
    }
    o.memory = memory;
    // Marker read (and cleared) by `bind_explain`.
    o.unbound_param = generic_plan.then_some((0, None));
    Ok(o)
}

#[path = "utility_ops.rs"]
mod utility_ops;
#[path = "utility_maint.rs"]
mod utility_maint;

pub use utility_ops::{bind_explain, bind_lock, bind_maintenance, bind_notify, bind_vacuum};
pub(super) use utility_ops::explain_body_pos;
#[cfg(test)]
use utility_ops::{buffer_usage_limit_kb, check_buffer_usage_limit, def_get_boolean, MEMORY_UNITS_HINT};

#[cfg(test)]
#[path = "utility_tests.rs"]
mod tests;
