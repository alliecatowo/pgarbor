//! Relation-kind permissions, action names, literal/sequence/reloption helpers, and constant
//! folding for `ddl_alter`.

use pgarbor_catalog::ddl::spec::{ColumnSpec, SeqBound, SequenceOptions as CatSeqOpts, SerialKind};
use pgarbor_catalog::ddl::trigger::TriggerSelector;
use pgarbor_catalog::model::RelKind;
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::cast::{apply_cast, cast_datum};
use pgarbor_types::catalog_data::{builtin_proc, CastContext, ImplModule, Volatility};
use pgarbor_types::context::{FuncCtx, TestSession, TypeEnv};
use pgarbor_types::io::output_opt;
use pgarbor_types::{registry, Datum, TypeId};
use sqlparser::ast::{
    AlterColumnOperation, AlterTableOperation, ColumnOption, DataType, Expr, Ident, ObjectNamePart,
    SequenceOptions as AstSeqOpt, SqlOption, UnaryOperator, Value,
};

use super::super::context::Binder;
use super::syntax_at;
use crate::ir::{AlterAction, AlterRelKeyword, BoundExpr, BoundStatement, ExprKind, SqlValueOp};
use crate::table_layout::{AlterOpMarker, TableLayout};

// ---------------------------------------------------------------------------------------------
// Relation kinds and ATSimplePermissions
// ---------------------------------------------------------------------------------------------

/// `kind_plural` of PG `errdetail_relkind_not_supported`.
pub(in crate::binder) fn kind_plural(kind: RelKind) -> &'static str {
    match kind {
        RelKind::View => "views",
        RelKind::MatView => "materialized views",
        RelKind::Index => "indexes",
        RelKind::PartitionedIndex => "partitioned indexes",
        RelKind::Sequence => "sequences",
        RelKind::CompositeType => "composite types",
        RelKind::ForeignTable => "foreign tables",
        _ => "tables",
    }
}

/// ALTER FOREIGN TABLE arrives as ALTER TABLE: give it its own keyword, and refuse other kinds of relation.
pub(in crate::binder) fn require_foreign_table(env: &CatalogEnv, stmt: &mut BoundStatement) -> Result<()> {
    let (rel, keyword) = match stmt {
        BoundStatement::AlterTable(t) => (t.relation, &mut t.keyword),
        BoundStatement::Alter(action) => match action.as_mut() {
            AlterAction::RenameRelation { rel, keyword, .. }
            | AlterAction::SetRelationSchema { rel, keyword, .. }
            | AlterAction::RelationOwner { rel, keyword, .. } => (*rel, keyword),
            _ => return Ok(()),
        },
        _ => return Ok(()),
    };
    let snap = env.snapshot();
    let relation = snap.relation(rel).ok_or_else(|| PgError::internal(format!("could not open relation with OID {rel}")))?;
    if relation.kind != RelKind::ForeignTable {
        return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{}\" is not a foreign table", relation.name)));
    }
    *keyword = AlterRelKeyword::ForeignTable;
    Ok(())
}

pub(super) fn is_keyword(name: &Ident, keyword: &str) -> bool {
    name.quote_style.is_none() && name.value.eq_ignore_ascii_case(keyword)
}

/// `ALL`, `USER` or a trigger name.
pub(super) fn trigger_selector(b: &mut Binder, name: &Ident) -> TriggerSelector {
    if is_keyword(name, "ALL") {
        TriggerSelector::All
    } else if is_keyword(name, "USER") {
        TriggerSelector::User
    } else {
        TriggerSelector::Name(b.ident(name))
    }
}

/// The action word of a subcommand that is written as `VALIDATE CONSTRAINT "<placeholder>"`.
fn marked_action_word(layout: Option<&TableLayout>, name: &Ident) -> &'static str {
    match layout.and_then(|l| l.alter_op(name.span)) {
        Some(AlterOpMarker::Cluster(Some(_))) => "CLUSTER ON",
        Some(AlterOpMarker::Cluster(None)) => "SET WITHOUT CLUSTER",
        Some(AlterOpMarker::Inherit { inherit: true, .. }) => "INHERIT",
        Some(AlterOpMarker::Inherit { inherit: false, .. }) => "NO INHERIT",
        Some(AlterOpMarker::OfType(Some(_))) => "OF",
        Some(AlterOpMarker::OfType(None)) => "NOT OF",
        Some(AlterOpMarker::AlterConstraint { .. }) => "ALTER CONSTRAINT",
        Some(AlterOpMarker::SetAccessMethod(_)) => "SET ACCESS METHOD",
        Some(AlterOpMarker::SetTablespace(_)) => "SET TABLESPACE",
        Some(AlterOpMarker::WithoutOids) => "SET WITHOUT OIDS",
        _ => "VALIDATE CONSTRAINT",
    }
}

/// The same for `ALTER COLUMN c SET DEFAULT <placeholder>`.
fn marked_column_action_word(layout: Option<&TableLayout>, value: &Expr) -> &'static str {
    let span = match value {
        Expr::Identifier(id) => Some(id.span),
        Expr::Function(f) => match f.name.0.first() {
            Some(ObjectNamePart::Identifier(id)) => Some(id.span),
            _ => None,
        },
        _ => None,
    };
    let Some(marker) = span.and_then(|s| layout.and_then(|l| l.alter_op(s))) else {
        return "ALTER COLUMN ... SET DEFAULT";
    };
    match marker {
        AlterOpMarker::SetExpression => "ALTER COLUMN ... SET EXPRESSION",
        AlterOpMarker::DropExpression { .. } => "ALTER COLUMN ... DROP EXPRESSION",
        AlterOpMarker::DropIdentity { .. } => "ALTER COLUMN ... DROP IDENTITY",
        AlterOpMarker::SetStatistics(_) => "ALTER COLUMN ... SET STATISTICS",
        AlterOpMarker::SetStorage(_) => "ALTER COLUMN ... SET STORAGE",
        AlterOpMarker::SetCompression(_) => "ALTER COLUMN ... SET COMPRESSION",
        AlterOpMarker::IdentityAlter(_) | AlterOpMarker::ColumnOptions { reset: false, .. } => "ALTER COLUMN ... SET",
        AlterOpMarker::ColumnOptions { reset: true, .. } => "ALTER COLUMN ... RESET",
        _ => "ALTER COLUMN ... SET DEFAULT",
    }
}

/// The action word of PG `alter_table_type_to_string`, used in `ALTER action X cannot be performed`.
fn action_word(layout: Option<&TableLayout>, op: &AlterTableOperation) -> &'static str {
    match op {
        AlterTableOperation::AddColumn { .. } => "ADD COLUMN",
        AlterTableOperation::DropColumn { .. } => "DROP COLUMN",
        AlterTableOperation::RenameColumn { .. } => "RENAME COLUMN",
        AlterTableOperation::AddConstraint { .. } => "ADD CONSTRAINT",
        AlterTableOperation::DropConstraint { .. } => "DROP CONSTRAINT",
        AlterTableOperation::RenameConstraint { .. } => "RENAME CONSTRAINT",
        AlterTableOperation::ValidateConstraint { name } => marked_action_word(layout, name),
        AlterTableOperation::AlterColumn { op, .. } => match op {
            AlterColumnOperation::SetDataType { .. } => "ALTER COLUMN ... SET DATA TYPE",
            AlterColumnOperation::SetNotNull => "ALTER COLUMN ... SET NOT NULL",
            AlterColumnOperation::DropNotNull => "ALTER COLUMN ... DROP NOT NULL",
            AlterColumnOperation::SetDefault { value } => marked_column_action_word(layout, value),
            AlterColumnOperation::DropDefault => "ALTER COLUMN ... SET DEFAULT",
            AlterColumnOperation::AddGenerated { .. } => "ALTER COLUMN ... ADD IDENTITY",
        },
        AlterTableOperation::SetLogged => "SET LOGGED",
        AlterTableOperation::SetUnlogged => "SET UNLOGGED",
        AlterTableOperation::ReplicaIdentity { .. } => "REPLICA IDENTITY",
        AlterTableOperation::EnableRowLevelSecurity => "ENABLE ROW SECURITY",
        AlterTableOperation::DisableRowLevelSecurity => "DISABLE ROW SECURITY",
        AlterTableOperation::ForceRowLevelSecurity => "FORCE ROW SECURITY",
        AlterTableOperation::NoForceRowLevelSecurity => "NO FORCE ROW SECURITY",
        AlterTableOperation::SetOptionsParens { .. } => "SET",
        AlterTableOperation::EnableTrigger { name } if is_keyword(name, "ALL") => "ENABLE TRIGGER ALL",
        AlterTableOperation::EnableTrigger { name } if is_keyword(name, "USER") => "ENABLE TRIGGER USER",
        AlterTableOperation::EnableTrigger { .. } => "ENABLE TRIGGER",
        AlterTableOperation::DisableTrigger { name } if is_keyword(name, "ALL") => "DISABLE TRIGGER ALL",
        AlterTableOperation::DisableTrigger { name } if is_keyword(name, "USER") => "DISABLE TRIGGER USER",
        AlterTableOperation::DisableTrigger { .. } => "DISABLE TRIGGER",
        AlterTableOperation::EnableAlwaysTrigger { .. } => "ENABLE ALWAYS TRIGGER",
        AlterTableOperation::EnableReplicaTrigger { .. } => "ENABLE REPLICA TRIGGER",
        _ => "ALTER TABLE",
    }
}

/// `ATSimplePermissions`: the action word when `kind` does not support `op`, `None` when it does.
/// Renames and owner changes are allowed on every non-composite relation.
pub(in crate::binder) fn disallowed_action(layout: Option<&TableLayout>, kind: RelKind, op: &AlterTableOperation) -> Option<&'static str> {
    let moves = matches!(
        op,
        AlterTableOperation::ValidateConstraint { name }
            if matches!(layout.and_then(|l| l.alter_op(name.span)), Some(AlterOpMarker::SetTablespace(_)))
    );
    match kind {
        RelKind::MatView | RelKind::Index | RelKind::PartitionedIndex if moves => None,
        RelKind::Table | RelKind::PartitionedTable | RelKind::Toast => None,
        // The catalog decides which forms of ALTER COLUMN a foreign table takes.
        RelKind::ForeignTable if matches!(
            op,
            AlterTableOperation::AddColumn { .. }
                | AlterTableOperation::DropColumn { .. }
                | AlterTableOperation::AlterColumn { .. }
                | AlterTableOperation::RenameColumn { .. }
                | AlterTableOperation::AddConstraint { .. }
                | AlterTableOperation::DropConstraint { .. }
                | AlterTableOperation::ValidateConstraint { .. }
                | AlterTableOperation::RenameConstraint { .. }
                | AlterTableOperation::EnableTrigger { .. }
                | AlterTableOperation::DisableTrigger { .. }
                | AlterTableOperation::EnableAlwaysTrigger { .. }
                | AlterTableOperation::EnableReplicaTrigger { .. }
        ) => None,
        RelKind::View if matches!(
            op,
            AlterTableOperation::AlterColumn { op: AlterColumnOperation::SetDefault { .. } | AlterColumnOperation::DropDefault, .. }
        ) =>
        {
            None
        }
        RelKind::View | RelKind::MatView => match op {
            AlterTableOperation::RenameColumn { .. }
            | AlterTableOperation::RenameTable { .. }
            | AlterTableOperation::SetOptionsParens { .. }
            | AlterTableOperation::OwnerTo { .. } => None,
            _ => Some(action_word(layout, op)),
        },
        _ => match op {
            AlterTableOperation::RenameTable { .. } | AlterTableOperation::OwnerTo { .. } => None,
            _ => Some(action_word(layout, op)),
        },
    }
}

// ---------------------------------------------------------------------------------------------
// Literal helpers: sequence options, reloptions, constant folding
// ---------------------------------------------------------------------------------------------

/// Parse a signed integer literal matching [`int_literal`] semantics.
pub(super) fn parse_signed_i64(text: &str) -> Result<i64> {
    let err = || PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "bigint out of range");
    if let Some(rest) = text.strip_prefix('-') {
        rest.parse::<i64>().map_err(|_| err())?.checked_neg().ok_or_else(err)
    } else if let Some(rest) = text.strip_prefix('+') {
        rest.parse::<i64>().map_err(|_| err())
    } else {
        text.parse::<i64>().map_err(|_| err())
    }
}

/// PG `NumericOnly`: an integer literal, optionally signed.
pub(super) fn int_literal(e: &Expr) -> Result<i64> {
    match e {
        Expr::Value(v) => match &v.value {
            Value::Number(text, _) => text.parse::<i64>().map_err(|_| {
                PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "bigint out of range")
            }),
            _ => Err(syntax_at("")),
        },
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => {
            let v = int_literal(expr)?;
            v.checked_neg().ok_or_else(|| {
                PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "bigint out of range")
            })
        }
        Expr::UnaryOp {
            op: UnaryOperator::Plus,
            expr,
        } => int_literal(expr),
        _ => Err(syntax_at("")),
    }
}

/// Sequence options written on an identity column (`GENERATED ... AS IDENTITY (START WITH 10 ...)`).
pub(super) fn seq_options(opts: &[AstSeqOpt]) -> Result<CatSeqOpts> {
    let mut out = CatSeqOpts::default();
    for o in opts {
        match o {
            AstSeqOpt::IncrementBy(e, _) => out.increment = Some(int_literal(e)?),
            AstSeqOpt::MinValue(None) => out.minvalue = Some(SeqBound::Default),
            AstSeqOpt::MinValue(Some(e)) => out.minvalue = Some(SeqBound::Value(int_literal(e)?)),
            AstSeqOpt::MaxValue(None) => out.maxvalue = Some(SeqBound::Default),
            AstSeqOpt::MaxValue(Some(e)) => out.maxvalue = Some(SeqBound::Value(int_literal(e)?)),
            AstSeqOpt::StartWith(e, _) => out.start = Some(int_literal(e)?),
            AstSeqOpt::Cache(e) => out.cache = Some(int_literal(e)?),
            AstSeqOpt::Cycle(flag) => out.cycle = Some(*flag),
        }
    }
    Ok(out)
}

/// Text of a reloption value (`fillfactor = 70`, `autovacuum = on`).
pub(super) fn option_value_text(e: &Expr) -> Result<String> {
    match e {
        Expr::Value(v) => match &v.value {
            Value::Number(text, _) => Ok(text.clone()),
            Value::SingleQuotedString(s) | Value::DoubleQuotedString(s) => Ok(s.clone()),
            Value::Boolean(flag) => Ok(if *flag {
                "true".to_string()
            } else {
                "false".to_string()
            }),
            _ => Err(syntax_at("")),
        },
        Expr::Identifier(id) => Ok(id.value.clone()),
        _ => Err(syntax_at("")),
    }
}

/// `SET (name = value, ...)` as `name=value` strings (the catalog's reloptions form).
pub(super) fn reloption_strings(b: &mut Binder, opts: &[SqlOption]) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(opts.len());
    for o in opts {
        match o {
            SqlOption::KeyValue { key, value } => {
                let k = b.ident(key);
                let v = option_value_text(value)?;
                out.push(format!("{k}={v}"));
            }
            SqlOption::Ident(id) => {
                let k = b.ident(id);
                out.push(k);
            }
            _ => return Err(syntax_at("")),
        }
    }
    Ok(out)
}

fn is_builtin_callable(oid: Oid) -> bool {
    match builtin_proc(oid) {
        Some(p) => !matches!(p.module, ImplModule::External),
        None => false,
    }
}

fn fold_ctx<'x>(
    b: &'x Binder,
    ts: &'x TestSession,
    arg_types: &'x [TypeId],
    result: TypeId,
) -> FuncCtx<'x> {
    FuncCtx {
        env: b.env as &dyn TypeEnv,
        io: &b.ctx.io_config,
        session: ts,
        arg_types,
        result_type: result,
        collation: 0,
    }
}

fn fold_call(
    b: &Binder,
    ts: &TestSession,
    stable: bool,
    proc_oid: Oid,
    args: &[BoundExpr],
    result: TypeId,
) -> Result<Option<Datum>> {
    let mut vals: Vec<Datum> = Vec::with_capacity(args.len());
    let mut tys: Vec<TypeId> = Vec::with_capacity(args.len());
    for a in args {
        match fold_const(b, ts, stable, a)? {
            Some(v) => vals.push(v),
            None => return Ok(None),
        }
        tys.push(a.ty);
    }
    let ctx = fold_ctx(b, ts, &tys, result);
    Ok(Some(pgarbor_types::func::call(proc_oid, &vals, &ctx)?))
}

/// Whether a call of volatility `v` may be folded: immutable ones always, stable ones when the
/// caller evaluates at statement time (a partition bound is evaluated once, by DDL).
fn foldable(v: Volatility, stable: bool) -> bool {
    matches!(v, Volatility::Immutable) || (stable && matches!(v, Volatility::Stable))
}

/// Evaluates a partition bound expression at DDL time (PG `transformPartitionBoundValue` runs
/// `evaluate_expr`): constants, built-in functions and operators, including stable ones such as
/// `current_timestamp`, which see the statement's time. `None` when a row or a volatile call is needed.
pub(in crate::binder) fn fold_bound_value(b: &Binder, e: &BoundExpr) -> Result<Option<Datum>> {
    let ts = TestSession { now: b.ctx.statement_timestamp, ..TestSession::default() };
    fold_const(b, &ts, true, e)
}

/// Evaluates a bound expression that needs no row, when it is built from constants, immutable
/// built-in functions and casts. `None` when it cannot be folded here (the default is then
/// evaluated per row by the executor).
fn fold_const(b: &Binder, ts: &TestSession, stable: bool, e: &BoundExpr) -> Result<Option<Datum>> {
    match &e.kind {
        ExprKind::Const(d) => Ok(Some(d.clone())),
        ExprKind::Cast(c) => {
            let v = match fold_const(b, ts, stable, &c.arg)? {
                Some(v) => v,
                None => return Ok(None),
            };
            if !c.plan.user_functions().is_empty() {
                return Ok(None);
            }
            let no_types: [TypeId; 0] = [];
            let ctx = fold_ctx(b, ts, &no_types, e.ty);
            Ok(Some(apply_cast(&c.plan, v, &ctx)?))
        }
        ExprKind::FuncCall(f) => {
            if !foldable(f.volatility, stable)
                || f.retset
                || !is_builtin_callable(f.func)
            {
                return Ok(None);
            }
            fold_call(b, ts, stable, f.func, &f.args, e.ty)
        }
        ExprKind::Op(o) => {
            if !foldable(o.op.volatility, stable) || !is_builtin_callable(o.op.proc)
            {
                return Ok(None);
            }
            fold_call(b, ts, stable, o.op.proc, &o.args, e.ty)
        }
        // A domain without constraints adds nothing to check (PG `DomainHasConstraints`), so its
        // value is still a constant missing value; a constrained one is rewritten per row.
        // The statement's time, cast to the value function's type (PG `ExecEvalSQLValueFunction`).
        ExprKind::SqlValue(
            SqlValueOp::CurrentDate
            | SqlValueOp::CurrentTime
            | SqlValueOp::CurrentTimestamp
            | SqlValueOp::LocalTime
            | SqlValueOp::LocalTimestamp,
        ) if stable => {
            let ctx = fold_ctx(b, ts, &[TypeId::TIMESTAMPTZ], e.ty);
            Ok(Some(cast_datum(Datum::TimestampTz(ts.now), TypeId::TIMESTAMPTZ, e.ty, CastContext::Explicit, &ctx)?))
        }
        ExprKind::CoerceToDomain(c) if !domain_has_constraints(b, c.domain) => fold_const(b, ts, stable, &c.arg),
        _ => Ok(None),
    }
}

/// Whether `domain`, or a domain it is built on, has NOT NULL or a CHECK. Anything that is not a
/// user domain counts as constrained.
pub(in crate::binder) fn domain_has_constraints(b: &Binder, domain: Oid) -> bool {
    use pgarbor_catalog::model::TypeDef;
    let snap = b.env.snapshot();
    let mut cur = domain;
    for _ in 0..64 {
        let Some(obj) = snap.type_obj(cur) else { return true };
        let TypeDef::Domain { base, not_null, .. } = &obj.def else { return true };
        if *not_null || snap.domain_constraints(cur).iter().any(|c| c.kind == pgarbor_catalog::ConstraintKind::Check) {
            return true;
        }
        if !snap.type_obj(base.oid).is_some_and(|t| t.is_domain()) {
            return false;
        }
        cur = base.oid;
    }
    true
}

/// How the rows that exist get the value of an added column whose default is `default` (PG
/// `ATExecAddColumn`): the table is rewritten for a volatile default and for a domain with constraints, which
/// check NULL too; otherwise they read one missing value, which the executor computes when the binder cannot.
pub(super) fn fill_existing_rows(b: &Binder, spec: &mut ColumnSpec, default: Option<&BoundExpr>) -> Result<()> {
    let ty = spec.type_id.oid;
    let constrained = registry::type_info(b.env, ty)?.is_domain() && domain_has_constraints(b, ty);
    if constrained || default.is_some_and(|d| d.volatility() == Volatility::Volatile) {
        spec.default_is_volatile = true;
        return Ok(());
    }
    let Some(default) = default else { return Ok(()) };
    let (fast, unknown) = fast_default_of(b, default)?;
    spec.fast_default = fast;
    spec.default_is_stable = unknown;
    Ok(())
}

/// `(fast_default, default_is_volatile)` for an ADD COLUMN default (PG stores a non-volatile
/// constant as the column's missing value; anything else is rewritten per row).
fn fast_default_of(b: &Binder, e: &BoundExpr) -> Result<(Option<String>, bool)> {
    if matches!(e.volatility(), Volatility::Volatile) {
        return Ok((None, true));
    }
    let ts = TestSession {
        now: b.ctx.statement_timestamp,
        ..TestSession::default()
    };
    match fold_const(b, &ts, false, e)? {
        None => Ok((None, true)),
        Some(Datum::Null) => Ok((None, false)),
        Some(d) => {
            let ctx = b.io_ctx();
            let text = output_opt(&ctx, e.ty, &d)?;
            Ok((text, false))
        }
    }
}


/// `serial`, `serial2/4/8`, `smallserial`, `bigserial` (arrive as custom type names).
pub(super) fn serial_kind(dt: &DataType) -> Option<SerialKind> {
    if let DataType::Custom(name, mods) = dt {
        if !mods.is_empty() || name.0.len() != 1 {
            return None;
        }
        if let Some(ObjectNamePart::Identifier(id)) = name.0.first() {
            return match id.value.to_ascii_lowercase().as_str() {
                "serial" | "serial4" => Some(SerialKind::Int),
                "bigserial" | "serial8" => Some(SerialKind::Big),
                "smallserial" | "serial2" => Some(SerialKind::Small),
                _ => None,
            };
        }
    }
    None
}

/// Keyword that starts a column option, for the syntax error of a non-PG column option.
pub(super) fn option_keyword(option: &ColumnOption) -> &'static str {
    match option {
        ColumnOption::Comment(_) => "COMMENT",
        ColumnOption::OnUpdate(_) => "ON",
        ColumnOption::CharacterSet(_) => "CHARACTER",
        ColumnOption::Materialized(_) => "MATERIALIZED",
        ColumnOption::Alias(_) => "ALIAS",
        ColumnOption::Invisible => "INVISIBLE",
        _ => "",
    }
}

/// Keyword of a MySQL/Hive/ClickHouse/Snowflake-only ALTER TABLE operation (for the 42601).
pub(super) fn foreign_keyword(op: &AlterTableOperation) -> &'static str {
    match op {
        AlterTableOperation::ChangeColumn { .. } => "CHANGE",
        AlterTableOperation::ModifyColumn { .. } => "MODIFY",
        AlterTableOperation::ClusterBy { .. } => "CLUSTER",
        AlterTableOperation::Algorithm { .. } => "ALGORITHM",
        AlterTableOperation::Lock { .. } => "LOCK",
        AlterTableOperation::AutoIncrement { .. } => "AUTO_INCREMENT",
        AlterTableOperation::DropIndex { .. } => "INDEX",
        AlterTableOperation::DropPrimaryKey { .. } => "PRIMARY",
        AlterTableOperation::DropForeignKey { .. } => "FOREIGN",
        AlterTableOperation::SwapWith { .. } => "SWAP",
        _ => "",
    }
}
