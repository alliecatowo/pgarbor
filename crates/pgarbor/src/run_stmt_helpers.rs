use pgarbor_catalog::ddl::drop_stmt::DropKind;
use pgarbor_common::time::{SystemTime, UNIX_EPOCH};
use pgarbor_common::{PgError, SqlState};
use pgarbor_plan::Plan;
use pgarbor_sql::classify::{classify_parsed, StmtClass, StmtFamily};
use pgarbor_sql::extra_stmt::ExtraStatement;
use pgarbor_sql::ir::{BoundExpr, BoundStatement, ExprKind, InsertSource, MaintenanceKind, RangeEntry, RangeKind};
use pgarbor_sql::RawStatement;
use pgarbor_types::Datum;

/// Statements that need a statement snapshot before binding (module docs, step 3). Transaction control,
/// SET/RESET/SHOW (incl. SET ROLE, SET TRANSACTION), LISTEN/UNLISTEN/NOTIFY, LOCK TABLE and CHECKPOINT
/// ([`statement_reads_in_passing`]) take none, so `SET TRANSACTION ISOLATION LEVEL` stays legal after them
/// (PG `PlannedStmtRequiresSnapshot`). Everything else (data, catalog, PREPARE which binds its inner
/// statement, EXECUTE, DEALLOCATE, DISCARD, ...) takes one. Statements that do not classify as handled take
/// one too, so their binder error is raised against a fresh catalog.
pub(crate) fn statement_needs_snapshot(raw: &RawStatement) -> bool {
    // `TransactionModes` is BEGIN / START TRANSACTION / SET TRANSACTION parsed by the extra parser:
    // transaction control, which must not take a snapshot (SET TRANSACTION checks FirstSnapshotSet).
    if matches!(raw.as_extra(), Some(ExtraStatement::TransactionModes { .. } | ExtraStatement::Checkpoint)) {
        return false;
    }
    !matches!(
        classify_parsed(&raw.parsed),
        StmtClass::Handled(
            StmtFamily::Transaction
                | StmtFamily::Set
                | StmtFamily::Show
                | StmtFamily::Notify
                | StmtFamily::Lock
        )
    )
}

/// LOCK TABLE looks its tables up in the current catalog without taking the transaction's snapshot, and
/// CHECKPOINT the role's rights.
pub(crate) fn statement_reads_in_passing(raw: &RawStatement) -> bool {
    if matches!(raw.as_extra(), Some(ExtraStatement::Checkpoint)) {
        return true;
    }
    matches!(classify_parsed(&raw.parsed), StmtClass::Handled(StmtFamily::Lock))
}

/// Command name of a bound statement for 25006 messages (`cannot execute {name} in a read-only
/// transaction`). Session-level statements never reach the executor and fall back to `statement`.
pub(super) fn command_name(stmt: &BoundStatement) -> &'static str {
    use BoundStatement as S;
    match stmt {
        S::Query(_) => "SELECT",
        S::Insert(_) => "INSERT",
        S::Update(_) => "UPDATE",
        S::Delete(_) => "DELETE",
        S::Merge(_) => "MERGE",
        S::CreateTableAs(c) if c.select_into => "SELECT INTO",
        S::CreateTableAs(_) => "CREATE TABLE AS",
        S::Truncate(_) => "TRUNCATE",
        S::CreateSchema { .. } => "CREATE SCHEMA",
        S::CreateTable(t) if t.kind == pgarbor_catalog::model::RelKind::ForeignTable => "CREATE FOREIGN TABLE",
        S::CreateTable(_) => "CREATE TABLE",
        S::CreateIndex(_) => "CREATE INDEX",
        S::CreateView(_) => "CREATE VIEW",
        S::CreateSequence(_) => "CREATE SEQUENCE",
        S::CreateEnum(_) | S::CreateComposite(_) => "CREATE TYPE",
        S::CreateDomain(_) => "CREATE DOMAIN",
        S::Trigger(t) => t.tag(),
        S::CreateFunction(_) => "CREATE FUNCTION",
        S::CreateRole(_) => "CREATE ROLE",
        S::CreateDatabase(_) => "CREATE DATABASE",
        S::AlterTable(_) => "ALTER TABLE",
        S::Alter(action) => action.tag(),
        S::Drop(d) => drop_command(d.kind),
        S::DropDatabase { .. } => "DROP DATABASE",
        S::CreateTablespace(_) => "CREATE TABLESPACE",
        S::DropTablespace { .. } => "DROP TABLESPACE",
        S::Comment { .. } => "COMMENT",
        S::Ext(e) => e.tag(),
        S::Grant { revoke: true, .. } | S::RevokeRole { .. } => "REVOKE",
        S::Grant { .. } | S::GrantRole(_) => "GRANT",
        S::AlterDefaultPrivileges(_) => "ALTER DEFAULT PRIVILEGES",
        S::ParameterGrant(g) if g.revoke => "REVOKE",
        S::ParameterGrant(_) => "GRANT",
        S::ReassignOwned { .. } => "REASSIGN OWNED",
        S::DropOwned { .. } => "DROP OWNED",
        S::RefreshMatView { .. } => "REFRESH MATERIALIZED VIEW",
        S::Maintenance { kind, .. } => maintenance_command(kind),
        S::Copy(_) => "COPY",
        S::Lock(_) => "LOCK TABLE",
        S::SetConstraints(_) => "SET CONSTRAINTS",
        S::Do(_) => "DO",
        S::Call(_) => "CALL",
        S::Explain(_) => "EXPLAIN",
        _ => "statement",
    }
}

pub(super) fn drop_command(kind: DropKind) -> &'static str {
    match kind {
        DropKind::Table => "DROP TABLE",
        DropKind::View => "DROP VIEW",
        DropKind::MaterializedView => "DROP MATERIALIZED VIEW",
        DropKind::Index => "DROP INDEX",
        DropKind::Sequence => "DROP SEQUENCE",
        DropKind::ForeignTable => "DROP FOREIGN TABLE",
        DropKind::Type => "DROP TYPE",
        DropKind::Domain => "DROP DOMAIN",
        DropKind::Schema => "DROP SCHEMA",
        DropKind::Function => "DROP FUNCTION",
        DropKind::Procedure => "DROP PROCEDURE",
        DropKind::Routine => "DROP ROUTINE",
        DropKind::Aggregate => "DROP AGGREGATE",
        DropKind::Role => "DROP ROLE",
    }
}

pub(super) fn maintenance_command(kind: &MaintenanceKind) -> &'static str {
    match kind {
        MaintenanceKind::Reindex | MaintenanceKind::ReindexConcurrently { .. } | MaintenanceKind::ReindexMultiple(_) | MaintenanceKind::ReindexEmptySchema { .. } | MaintenanceKind::ReindexNotOwner { .. } => "REINDEX",
        MaintenanceKind::Cluster { .. } => "CLUSTER",
        MaintenanceKind::Checkpoint => "CHECKPOINT",
    }
}

pub(crate) fn catalog_lock_keys() -> [&'static [u8]; 2] {
    static KEYS: std::sync::OnceLock<(Vec<u8>, Vec<u8>)> = std::sync::OnceLock::new();
    let (local, shared) = KEYS.get_or_init(|| {
        (pgarbor_catalog::ddl_lock_key(), pgarbor_catalog::shared_ddl_lock_key())
    });
    [local.as_slice(), shared.as_slice()]
}

fn is_single_target_rt(range_table: &[RangeEntry], target_oid: pgarbor_common::Oid) -> bool {
    matches!(
        range_table,
        [RangeEntry { kind: RangeKind::Relation { oid, sample: None, .. }, .. }] if *oid == target_oid
    )
}

/// Returns `true` when `expr` cannot produce any `ObjClass::Relation` dependency or lookup error
/// in `pgarbor_sql::deparse::query::statement_dependencies` on a single-target range table.
fn expr_has_no_relation_deps(expr: &BoundExpr) -> bool {
    let mut ok = true;
    expr.walk(&mut |node| {
        if !ok {
            return false;
        }
        match &node.kind {
            ExprKind::SubLink(_)
            | ExprKind::SubPlan(_)
            | ExprKind::FieldSelect(_)
            | ExprKind::Const(Datum::Oid(_))
            | ExprKind::Xml(_) => {
                ok = false;
                false
            }
            ExprKind::Column(c) if c.attnum >= 1 && (c.levels_up != 0 || c.rt_index != 1) => {
                ok = false;
                false
            }
            _ => true,
        }
    });
    ok
}

/// Fast path for `lock_prepared`: returns `Some(target_oid)` when a bound DML statement can only
/// lock its single target relation with `RowExclusive` (matching `statement_dependencies` with
/// zero `CatalogEnv` clone, zero AST dep collector allocations, and zero `Vec` allocation).
pub(super) fn simple_dml_lock_oid(bound: &BoundStatement) -> Option<pgarbor_common::Oid> {
    match bound {
        BoundStatement::Update(u)
            if u.ctes.is_empty()
                && u.from.is_empty()
                && is_single_target_rt(&u.range_table, u.target.oid)
                && u.assignments.iter().all(|a| expr_has_no_relation_deps(&a.value))
                && u.where_.as_ref().is_none_or(expr_has_no_relation_deps)
                && u.returning.iter().all(|t| expr_has_no_relation_deps(&t.expr)) =>
        {
            Some(u.target.oid)
        }
        BoundStatement::Delete(d)
            if d.ctes.is_empty()
                && d.using.is_empty()
                && is_single_target_rt(&d.range_table, d.target.oid)
                && d.where_.as_ref().is_none_or(expr_has_no_relation_deps)
                && d.returning.iter().all(|t| expr_has_no_relation_deps(&t.expr)) =>
        {
            Some(d.target.oid)
        }
        BoundStatement::Insert(i)
            if i.ctes.is_empty()
                && i.on_conflict.is_none()
                && is_single_target_rt(&i.range_table, i.target.oid)
                && match &i.source {
                    InsertSource::DefaultValues => true,
                    InsertSource::Values(rows) => {
                        rows.iter().flatten().all(expr_has_no_relation_deps)
                    }
                    InsertSource::Query(_) => false,
                }
                && i.returning.iter().all(|t| expr_has_no_relation_deps(&t.expr)) =>
        {
            Some(i.target.oid)
        }
        _ => None,
    }
}

/// Wall-clock milliseconds since the unix epoch for `pg_stat_activity` (0 if the clock is before 1970).
pub(super) fn now_unix_us() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_micros() as u64).unwrap_or(0)
}

pub(super) fn now_unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Lightweight wasm32-clean sampling decision for `auto_explain.sample_rate`.
pub(super) fn should_sample_auto_explain(rate: f64) -> bool {
    use std::sync::atomic::{AtomicU64, Ordering};
    if rate <= 0.0 {
        return false;
    }
    if rate >= 1.0 {
        return true;
    }
    static COUNTER: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);
    let mut x = COUNTER.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x = x ^ (x >> 31);
    let frac = (x as f64) / ((u64::MAX as f64) + 1.0);
    frac < rate
}

fn json_escape_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub(super) fn format_auto_explain_notice(
    cfg: crate::guc::AutoExplainConfig,
    query_text: &str,
    plan: &Plan,
    planning_ms: f64,
    elapsed_ms: f64,
    actuals: Option<Vec<pgarbor_plan::explain_fmt::NodeActual>>,
    query_id: Option<i64>,
) -> Option<PgError> {
    use pgarbor_plan::explain_fmt::{render_analyze, ActualStats, ExplainSession, PlanningUsage, TriggerReport};
    use pgarbor_sql::ir::{ExplainFormat, ExplainOptions};

    let format = match cfg.log_format {
        "xml" => ExplainFormat::Xml,
        "json" => ExplainFormat::Json,
        "yaml" => ExplainFormat::Yaml,
        _ => ExplainFormat::Text,
    };
    let use_analyze = cfg.log_analyze && actuals.is_some();
    let opts = ExplainOptions {
        analyze: use_analyze,
        verbose: cfg.log_verbose,
        costs: true,
        buffers: cfg.log_buffers,
        timing: use_analyze,
        summary: use_analyze,
        format,
        ..ExplainOptions::default()
    };
    let explain_session = ExplainSession {
        query_id: if cfg.log_verbose { query_id } else { None },
        planning: PlanningUsage { ms: planning_ms, ..PlanningUsage::default() },
        ..ExplainSession::default()
    };
    let lines = match actuals {
        Some(nodes) if use_analyze => {
            let actual = ActualStats {
                nodes,
                triggers: TriggerReport::default(),
                execution_ms: elapsed_ms,
                serialization: None,
            };
            render_analyze(plan, &opts, &explain_session, &actual).ok()?
        }
        _ => pgarbor_plan::explain_plan(plan, &opts, &explain_session).ok()?,
    };
    let body = match format {
        ExplainFormat::Json => {
            let joined = lines.join("\n");
            let trimmed = joined.trim();
            let inner = trimmed
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .map(str::trim)
                .unwrap_or(trimmed);
            let qjson = json_escape_string(query_text);
            if let Some(rest) = inner.strip_prefix('{') {
                format!("{{\n  \"Query Text\": {qjson},{rest}")
            } else {
                inner.to_string()
            }
        }
        ExplainFormat::Xml => lines.join("\n"),
        ExplainFormat::Text | ExplainFormat::Yaml => {
            format!("Query Text: {query_text}\n{}", lines.join("\n"))
        }
    };
    let message = format!("duration: {elapsed_ms:.3} ms  plan:\n{body}");
    Some(PgError::new(SqlState::SUCCESSFUL_COMPLETION, message).with_severity(cfg.log_level))
}
