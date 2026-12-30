//! EXPLAIN, LISTEN/UNLISTEN/NOTIFY, LOCK TABLE, and VACUUM/ANALYZE/maintenance dispatch.
use pgarbor_catalog::acl::RoleGraph;
use pgarbor_catalog::errors;
use pgarbor_catalog::model::acl_mode;
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_catalog::{CatalogEnv, RelKind};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use sqlparser::ast::{DescribeAlias, LockTableMode, ObjectName, Statement};

use super::super::{dispatch, plhook, rule_rewrite};
use super::utility_maint::{bind_cluster, bind_reindex, reindex_options};
use super::{
    bind_execute, channel_name, check_database, is_explainable, kind_plural, option_bool, parse_explain_options,
    syntax_error_at, Binder,
};
use crate::diag;
use crate::extra_stmt::{ExtraStatement, MaintenanceOption, MaintenanceTarget};
use crate::ir::{
    BoundExplain, BoundLock, BoundStatement, BoundVacuum, ExplainOptions, IndexCleanup, LockMode, MaintenanceKind,
    VacuumTarget,
};

/// `pg_maintain` predefined role (builtin oid 6337).
const PG_MAINTAIN: Oid = 6337;

/// Longest NOTIFY payload in bytes. PG rejects `strlen(payload) >= NOTIFY_PAYLOAD_MAX_LENGTH` (8000).
const NOTIFY_PAYLOAD_MAX_BYTES: usize = 7999;

/// 1-based character position of the first token after the EXPLAIN option header of `text` (the
/// statement text, which starts at character `start`). The header is `EXPLAIN`, an optional
/// parenthesized option list, then the legacy words ANALYZE / ANALYSE / VERBOSE (PG `gram.y`
/// `ExplainStmt`). Byte scanning only stops at ASCII bytes, so the cut point is a char boundary.
pub(in crate::binder) fn explain_body_pos(text: &str, start: u32) -> Option<u32> {
    fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        i
    }
    fn skip_word(bytes: &[u8], mut i: usize) -> usize {
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
        i
    }
    let bytes = text.as_bytes();
    let n = bytes.len();
    // The leading EXPLAIN keyword.
    let mut i = skip_word(bytes, skip_ws(bytes, 0));
    loop {
        i = skip_ws(bytes, i);
        if i < n && bytes[i] == b'(' {
            let mut depth = 0usize;
            while i < n {
                match bytes[i] {
                    b'(' => depth += 1,
                    b')' => depth = depth.saturating_sub(1),
                    _ => {}
                }
                i += 1;
                if depth == 0 {
                    break;
                }
            }
            continue;
        }
        let end = skip_word(bytes, i);
        let word = text.get(i..end).unwrap_or("");
        if !word.is_empty() && ["ANALYZE", "ANALYSE", "VERBOSE"].iter().any(|w| word.eq_ignore_ascii_case(w)) {
            i = end;
            continue;
        }
        break;
    }
    let i = skip_ws(bytes, i);
    let chars = text.get(..i)?.chars().count();
    start.checked_add(u32::try_from(chars).ok()?)
}

/// EXPLAIN.
pub fn bind_explain(b: &mut Binder, stmt: &Statement) -> Result<BoundStatement> {
    let Statement::Explain { describe_alias, analyze, verbose, query_plan, estimate, statement, format, options } =
        stmt
    else {
        return Err(PgError::internal("bind_explain called with a non-EXPLAIN statement"));
    };
    if !matches!(describe_alias, DescribeAlias::Explain) {
        let token = if matches!(describe_alias, DescribeAlias::Desc) { "DESC" } else { "DESCRIBE" };
        return Err(diag::syntax_error_near(token, None));
    }
    if *query_plan {
        return Err(diag::syntax_error_near("QUERY", None));
    }
    if *estimate {
        return Err(diag::syntax_error_near("ESTIMATE", None));
    }
    if format.is_some() {
        return Err(diag::syntax_error_near("FORMAT", None));
    }
    let inner: &Statement = statement.as_ref();
    if !is_explainable(inner) {
        // Statements without a span (e.g. DROP) fall back to the token after the EXPLAIN header.
        let body_pos = b.scratch.get(dispatch::EXPLAIN_BODY_POS_KEY).and_then(|p| p.parse::<u32>().ok());
        let pos = b.pos(inner).or(body_pos);
        return Err(syntax_error_at(b, pos));
    }
    // EXPLAIN DECLARE explains the query of the cursor, as PG `ExplainOneUtility` does for DeclareCursorStmt.
    let declared: Statement;
    let inner: &Statement = match inner {
        Statement::Declare { stmts } => match stmts.as_slice() {
            [sqlparser::ast::Declare { for_query: Some(query), .. }] => {
                declared = Statement::Query(query.clone());
                &declared
            }
            _ => return Err(diag::unsupported_construct("DECLARE (cursors)", None)),
        },
        other => other,
    };
    // PG `ExplainQuery` checks the option list when the statement runs, after the statement was analyzed
    // (`transformExplainStmt`). A bad list is therefore kept and raised by the executor, once the body binds.
    let (mut explain_options, option_error) = match options {
        Some(list) => match parse_explain_options(b, list) {
            Ok(o) => (o, None),
            Err(e) => {
                // EXECUTE has no body to analyze: its name and arguments must not be looked at.
                if matches!(inner, Statement::Execute { .. }) {
                    return Err(e);
                }
                // The body still binds as GENERIC_PLAN says (its `$n` stay unbound). A bad value of that one
                // option is an error of the analysis itself (`transformExplainStmt`), so it is raised here.
                let generic = list.iter().rev().find(|o| o.name.value.eq_ignore_ascii_case("generic_plan"));
                let generic = generic.map(|o| option_bool("generic_plan", o.arg.as_ref())).transpose()?;
                let o = ExplainOptions { unbound_param: (generic == Some(true)).then_some((0, None)), ..ExplainOptions::default() };
                (o, Some(e))
            }
        },
        None => {
            // Legacy `EXPLAIN [ANALYZE] [VERBOSE] stmt`: the same defaults as the option list.
            let mut o = ExplainOptions::default();
            o.analyze = *analyze;
            o.verbose = *verbose;
            o.timing = o.analyze;
            o.buffers = o.analyze;
            o.summary = o.analyze;
            (o, None)
        }
    };
    let bound = if matches!(inner, Statement::Execute { .. }) {
        plhook::without_variables(b.src, || bind_execute(b, inner))?
    } else {
        // GENERIC_PLAN keeps the `$n` of the statement unbound (see `parse_explain_options`).
        let generic = explain_options.unbound_param.is_some();
        let bind_inner = |b: &mut Binder| {
            let levels = rule_rewrite::bind_levels(b, |b| dispatch::bind_inner_statement(b, inner, false))?;
            rule_rewrite::rewrite(b, levels)
        };
        if generic {
            plhook::unlimited_params(b.src, || bind_inner(b))?
        } else {
            bind_inner(b)?
        }
    };
    let mut bound = bound;
    // The query a materialized view stores keeps its views unexpanded; the plan to explain is that of
    // the query as it would run.
    if let (Statement::CreateView(cv), BoundStatement::CreateView(view)) = (inner, &mut bound) {
        let query = Statement::Query(cv.query.clone());
        let levels = rule_rewrite::bind_levels(b, |b| dispatch::bind_inner_statement(b, &query, false))?;
        if let BoundStatement::Query(q) = rule_rewrite::rewrite(b, levels)? {
            view.query = q;
        }
    }
    if explain_options.unbound_param.is_some() {
        // GENERIC_PLAN: unbound parameters are what it is for.
        explain_options.unbound_param = None;
    } else {
        explain_options.unbound_param = b.first_param_ref;
    }
    explain_options.cursor = b.explained_cursor;
    Ok(BoundStatement::Explain(Box::new(BoundExplain {
        options: explain_options,
        statement: Box::new(bound),
        option_error,
    })))
}

// ---------------------------------------------------------------------------------------------
// LISTEN / UNLISTEN / NOTIFY
// ---------------------------------------------------------------------------------------------

/// LISTEN / UNLISTEN / NOTIFY.
pub fn bind_notify(b: &mut Binder, stmt: &Statement) -> Result<BoundStatement> {
    match stmt {
        Statement::LISTEN { channel } => Ok(BoundStatement::Listen(channel_name(b, channel)?)),
        Statement::UNLISTEN { channel } => {
            if channel.quote_style.is_none() && channel.value == "*" {
                Ok(BoundStatement::Unlisten(None))
            } else {
                Ok(BoundStatement::Unlisten(Some(channel_name(b, channel)?)))
            }
        }
        Statement::NOTIFY { channel, payload } => {
            let name = channel_name(b, channel)?;
            if let Some(text) = payload
                && text.len() > NOTIFY_PAYLOAD_MAX_BYTES {
                    return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "payload string too long"));
                }
            Ok(BoundStatement::Notify { channel: name, payload: payload.clone() })
        }
        _ => Err(PgError::internal("bind_notify called with a non-LISTEN/NOTIFY statement")),
    }
}

// ---------------------------------------------------------------------------------------------
// LOCK TABLE
// ---------------------------------------------------------------------------------------------

fn lock_mode_of(mode: &LockTableMode) -> LockMode {
    match mode {
        LockTableMode::AccessShare => LockMode::AccessShare,
        LockTableMode::RowShare => LockMode::RowShare,
        LockTableMode::RowExclusive => LockMode::RowExclusive,
        LockTableMode::ShareUpdateExclusive => LockMode::ShareUpdateExclusive,
        LockTableMode::Share => LockMode::Share,
        LockTableMode::ShareRowExclusive => LockMode::ShareRowExclusive,
        LockTableMode::Exclusive => LockMode::Exclusive,
        LockTableMode::AccessExclusive => LockMode::AccessExclusive,
    }
}

/// LOCK TABLE. `ONLY` leaves out the named table's inheritance children; a view's sources follow the
/// `ONLY` written in its own query (PG `LockViewRecurse`).
pub fn bind_lock(b: &mut Binder, stmt: &Statement) -> Result<BoundStatement> {
    let Statement::Lock(lock) = stmt else {
        return Err(PgError::internal("bind_lock called with a non-LOCK statement"));
    };
    let mode = match &lock.lock_mode {
        None => LockMode::AccessExclusive,
        Some(m) => lock_mode_of(m),
    };
    let mut tables: Vec<Oid> = Vec::with_capacity(lock.tables.len());
    let mut recursive: Vec<Oid> = Vec::new();
    let mut names = Vec::with_capacity(lock.tables.len());
    for target in &lock.tables {
        // LockTableCommand uses RangeVarGetRelidExtended(missing_ok = false): errors carry no
        // parse position, and a missing explicit schema is 3F000.
        let qn = b.qual(&target.name)?;
        check_database(b, &qn)?;
        let env: &CatalogEnv = b.env;
        if let Some(s) = qn.schema.as_deref()
            && s != "pg_temp" && env.lookup_namespace(s).is_none() {
                return Err(PgError::new(SqlState::INVALID_SCHEMA_NAME, format!("schema \"{s}\" does not exist")));
            }
        let not_lockable = |name: &str, plural: &str| {
            PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("cannot lock relation \"{name}\""))
                .with_detail(format!("This operation is not supported for {plural}."))
        };
        match env.lookup_class(qn.schema.as_deref(), &qn.name)? {
            None => {
                let shown = match qn.schema.as_deref() {
                    Some(s) => format!("{s}.{}", qn.name),
                    None => qn.name.clone(),
                };
                return Err(PgError::new(SqlState::UNDEFINED_TABLE, format!("relation \"{shown}\" does not exist")));
            }
            Some(ClassRef::Index(_)) | Some(ClassRef::SystemIndex(_)) => {
                return Err(not_lockable(&qn.name, "indexes"));
            }
            Some(ClassRef::Sequence(_)) => return Err(not_lockable(&qn.name, "sequences")),
            Some(ClassRef::Relation(_)) => {}
        }
        let rel = env.resolve_relation(qn.schema.as_deref(), &qn.name)?.clone();
        match rel.kind {
            RelKind::Table | RelKind::PartitionedTable | RelKind::View => {
                tables.push(rel.oid);
                names.push((qn.schema.clone(), qn.name.clone()));
                if rel.kind == RelKind::View {
                    // Expanding the query records which relations it reads with their children.
                    b.inherited.clear();
                    match super::super::view_dml::bind_view_query(b, &rel) {
                        // PG locks a self-referencing view without complaint.
                        Err(e) if e.sqlstate != SqlState::INVALID_OBJECT_DEFINITION => return Err(e),
                        _ => {}
                    }
                    recursive.append(&mut b.inherited);
                } else if !target.only {
                    recursive.push(rel.oid);
                }
            }
            kind => return Err(not_lockable(&rel.name, kind_plural(kind))),
        }
    }
    Ok(BoundStatement::Lock(BoundLock { tables, names, recursive, mode, nowait: lock.nowait }))
}

// ---------------------------------------------------------------------------------------------
// VACUUM / ANALYZE / REINDEX / CLUSTER / CHECKPOINT
// ---------------------------------------------------------------------------------------------

/// VACUUM / ANALYZE and the extras REINDEX / CLUSTER / CHECKPOINT.
pub fn bind_maintenance(b: &mut Binder, stmt: Option<&Statement>, extra: Option<&ExtraStatement>) -> Result<BoundStatement> {
    // `VACUUM` and `ANALYZE` are parsed as `ExtraStatement::Maintenance` (see [`bind_vacuum`]).
    if stmt.is_some() {
        return Err(PgError::internal("bind_maintenance called with an unexpected statement"));
    }
    match extra {
        Some(ExtraStatement::Reindex { kind, options, name, concurrently }) => {
            bind_reindex(b, *kind, options, name.as_ref(), *concurrently).map_err(|error| tablespace_first(b, options, error))
        }
        Some(ExtraStatement::Cluster { table, index, verbose }) => {
            bind_cluster(b, table.as_ref(), index.as_ref(), *verbose)
        }
        Some(ExtraStatement::Checkpoint) => {
            Ok(BoundStatement::Maintenance { kind: MaintenanceKind::Checkpoint, targets: Vec::new(), tablespace: None })
        }
        _ => Err(PgError::internal("bind_maintenance called with an unexpected statement")),
    }
}

/// Options of `ANALYZE (...)` and `VACUUM (...)` accepted by PG's `ExecVacuum` (names are upper-cased).
const ANALYZE_OPTIONS: &[&str] = &["VERBOSE", "SKIP_LOCKED", "BUFFER_USAGE_LIMIT"];
const VACUUM_OPTIONS: &[&str] = &[
    "ANALYZE",
    "FULL",
    "FREEZE",
    "VERBOSE",
    "SKIP_LOCKED",
    "DISABLE_PAGE_SKIPPING",
    "INDEX_CLEANUP",
    "PROCESS_MAIN",
    "PROCESS_TOAST",
    "TRUNCATE",
    "PARALLEL",
    "SKIP_DATABASE_STATS",
    "ONLY_DATABASE_STATS",
    "BUFFER_USAGE_LIMIT",
];

/// `VACUUM` / `ANALYZE` (`ExtraStatement::Maintenance`), checked the way PG's `ExecVacuum` checks them:
/// option names (42601), `BUFFER_USAGE_LIMIT` (22023), boolean values (42601), the combinations, then the
/// relation names. Relation kinds, privileges and columns are checked per table when the executor reaches
/// it, which also writes the `VERBOSE` line of each table (the buffer and WAL statistics PG adds after it
/// are not produced).
pub fn bind_vacuum(
    b: &mut Binder,
    vacuum: bool,
    options: &[MaintenanceOption],
    targets: &[MaintenanceTarget],
) -> Result<BoundStatement> {
    let word = if vacuum { "VACUUM" } else { "ANALYZE" };
    let allowed = if vacuum { VACUUM_OPTIONS } else { ANALYZE_OPTIONS };
    let mut analyze = !vacuum;
    let mut verbose = false;
    let mut skip_locked = false;
    let mut full = false;
    let mut buffer_set = false;
    let mut freeze = false;
    let mut disable_page_skipping = false;
    let mut process_main = true;
    let mut process_toast = true;
    let mut truncate = None;
    let mut index_cleanup = None;
    let mut only_database_stats = false;
    let mut skip_database_stats = false;
    let mut nworkers: i64 = 0;
    for opt in options {
        let name = opt.name.as_str();
        if !allowed.contains(&name) {
            let shown = opt.name.to_ascii_lowercase();
            return Err(diag::syntax(format!("unrecognized {word} option \"{shown}\""), opt.pos));
        }
        match name {
            "BUFFER_USAGE_LIMIT" => {
                check_buffer_usage_limit(opt)?;
                buffer_set = true;
            }
            "VERBOSE" => verbose = def_get_boolean(opt)?,
            "SKIP_LOCKED" => skip_locked = def_get_boolean(opt)?,
            "ANALYZE" => analyze = def_get_boolean(opt)?,
            "FULL" => full = def_get_boolean(opt)?,
            "FREEZE" => freeze = def_get_boolean(opt)?,
            "DISABLE_PAGE_SKIPPING" => disable_page_skipping = def_get_boolean(opt)?,
            "PROCESS_TOAST" => process_toast = def_get_boolean(opt)?,
            "SKIP_DATABASE_STATS" => skip_database_stats = def_get_boolean(opt)?,
            "ONLY_DATABASE_STATS" => only_database_stats = def_get_boolean(opt)?,
            "PROCESS_MAIN" => process_main = def_get_boolean(opt)?,
            "TRUNCATE" => truncate = Some(def_get_boolean(opt)?),
            // INDEX_CLEANUP: no value, or AUTO in any case, is auto; any other value is a boolean (vacuum.c
            // ExecVacuum, `get_vacoptval_from_boolean`).
            "INDEX_CLEANUP" => {
                let auto = opt.value.as_deref().is_none_or(|v| v.eq_ignore_ascii_case("auto"));
                index_cleanup = Some(match auto || def_get_boolean(opt)? {
                    _ if auto => IndexCleanup::Auto,
                    true => IndexCleanup::On,
                    false => IndexCleanup::Off,
                });
            }
            // PARALLEL changes no observable result here; the worker count is still validated and kept for the
            // FULL check below.
            "PARALLEL" => nworkers = parallel_workers(opt)?,
            _ => {}
        }
    }
    // PG ExecVacuum: FULL with workers, then FULL with DISABLE_PAGE_SKIPPING or without PROCESS_TOAST.
    if full && nworkers > 0 {
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "VACUUM FULL cannot be performed in parallel"));
    }
    if buffer_set && full && !analyze {
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "BUFFER_USAGE_LIMIT cannot be specified for VACUUM FULL"));
    }
    if full && disable_page_skipping {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            "VACUUM option DISABLE_PAGE_SKIPPING cannot be used with FULL",
        ));
    }
    if full && !process_toast {
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "PROCESS_TOAST required with VACUUM FULL"));
    }
    // PG ExecVacuum, ONLY_DATABASE_STATS: no table work, so no table list and no option that changes the
    // table work (ANALYZE, FULL, FREEZE, SKIP_LOCKED, SKIP_DATABASE_STATS). VERBOSE and PROCESS_MAIN/TOAST pass.
    if only_database_stats {
        if !targets.is_empty() {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                "ONLY_DATABASE_STATS cannot be specified with a list of tables",
            ));
        }
        if analyze || full || freeze || skip_locked || skip_database_stats {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                "ONLY_DATABASE_STATS cannot be specified with other VACUUM options",
            ));
        }
    }
    if !analyze && targets.iter().any(|t| !t.columns.is_empty()) {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            "ANALYZE option must be specified when a column list is provided",
        ));
    }
    let mut bound = Vec::with_capacity(targets.len());
    for t in targets {
        let qn = b.qual(&t.table)?;
        check_database(b, &qn)?;
        let env: &CatalogEnv = b.env;
        let class = env.lookup_class(qn.schema.as_deref(), &qn.name)?;
        let oid = match class {
            Some(ClassRef::Relation(o) | ClassRef::Index(o) | ClassRef::Sequence(o) | ClassRef::SystemIndex(o)) => o,
            None => {
                let shown = qn.schema.as_deref().map_or_else(|| qn.name.clone(), |s| format!("{s}.{}", qn.name));
                return Err(PgError::new(SqlState::UNDEFINED_TABLE, format!("relation \"{shown}\" does not exist")));
            }
        };
        bound.push(VacuumTarget { relation: oid, only: t.only, columns: t.columns.iter().map(|c| b.ident(c)).collect() });
    }
    Ok(BoundStatement::Vacuum(Box::new(BoundVacuum {
        vacuum,
        analyze,
        full,
        skip_locked,
        only_database_stats,
        freeze,
        skip_database_stats,
        process_main,
        process_toast,
        truncate,
        index_cleanup,
        parallel_workers: nworkers,
        verbose: verbose.then(|| b.ctx.session.database.clone()),
        targets: bound,
    })))
}

/// `PARALLEL n` (PG `ExecVacuum`): a value is required, read as an integer (`defGetInt32`) and must lie in
/// 0 through `MAX_PARALLEL_WORKER_LIMIT` (1024). All failures are 42601.
fn parallel_workers(opt: &MaintenanceOption) -> Result<i64> {
    let Some(text) = opt.value.as_deref() else {
        return Err(diag::syntax("parallel option requires a value between 0 and 1024", opt.pos));
    };
    let Ok(n) = text.parse::<i64>() else {
        return Err(diag::syntax("parallel requires an integer value", opt.pos));
    };
    if !(0..=1024).contains(&n) {
        return Err(diag::syntax("parallel workers for vacuum must be between 0 and 1024", opt.pos));
    }
    Ok(n)
}

/// PG `defGetBoolean` (commands/define.c): no value means true; otherwise the integers 1 and 0, or the
/// strings TRUE/FALSE and ON/OFF in any case. Any other value is 42601 `<option> requires a Boolean value`.
pub(super) fn def_get_boolean(opt: &MaintenanceOption) -> Result<bool> {
    let Some(text) = opt.value.as_deref() else {
        return Ok(true);
    };
    match text.to_ascii_lowercase().as_str() {
        "true" | "on" | "1" => Ok(true),
        "false" | "off" | "0" => Ok(false),
        // PG defGetBoolean: a plain 42601 with no cursor position.
        _ => Err(PgError::new(
            SqlState::SYNTAX_ERROR,
            format!("{} requires a Boolean value", opt.name.to_ascii_lowercase()),
        )),
    }
}

/// `BUFFER_USAGE_LIMIT` (PG `parse_int` with `GUC_UNIT_KB`, then the range check of `ExecVacuum`): 0, or
/// 128 kB through 16 GB (16777216 kB).
pub(super) fn check_buffer_usage_limit(opt: &MaintenanceOption) -> Result<()> {
    let Some(text) = opt.value.as_deref() else {
        return Err(diag::syntax("BUFFER_USAGE_LIMIT requires a parameter", opt.pos));
    };
    // PG `parse_int` sets a HINT only for an out-of-int-range value (`Value exceeds integer range.`) and for a
    // number followed by an unknown unit (the memory units hint). Text without a number gets none.
    let hint = match buffer_usage_limit_kb(text) {
        Some(0) => return Ok(()),
        Some(kb) if (128..=16_777_216).contains(&kb) => return Ok(()),
        Some(kb) => (kb < i64::from(i32::MIN) || kb > i64::from(i32::MAX)).then_some("Value exceeds integer range."),
        None => {
            let s = text.trim();
            let end = s.find(|c: char| !(c.is_ascii_digit() || matches!(c, '+' | '-' | '.'))).unwrap_or(s.len());
            s[..end].parse::<f64>().is_ok().then_some(MEMORY_UNITS_HINT)
        }
    };
    let err = PgError::new(
        SqlState::INVALID_PARAMETER_VALUE,
        "BUFFER_USAGE_LIMIT option must be 0 or between 128 kB and 16777216 kB",
    );
    Err(match hint {
        Some(h) => err.with_hint(h),
        None => err,
    })
}

/// PG `memory_units_hint` (guc.c): the HINT for a memory size with an unknown unit.
pub(super) const MEMORY_UNITS_HINT: &str = "Valid units for this parameter are \"B\", \"kB\", \"MB\", \"GB\", and \"TB\".";

/// Size in kB of a `parse_int` memory string (a decimal number, then B, kB, MB, GB or TB; no unit means
/// kB), rounded as PG rounds it. None when the text does not parse.
pub(super) fn buffer_usage_limit_kb(text: &str) -> Option<i64> {
    let s = text.trim();
    let end = s.find(|c: char| !(c.is_ascii_digit() || matches!(c, '+' | '-' | '.'))).unwrap_or(s.len());
    let value: f64 = s[..end].parse().ok()?;
    let factor = match s[end..].trim() {
        "" | "kB" => 1.0,
        "B" => 1.0 / 1024.0,
        "MB" => 1024.0,
        "GB" => 1024.0 * 1024.0,
        "TB" => 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    let kb = (value * factor).round();
    if kb.is_finite() { Some(kb as i64) } else { None }
}

/// Index named by `REINDEX INDEX` (42809 when the name is not an index).
/// The index REINDEX names. Its table decides who may maintain it (PG `RangeVarCallbackForReindexIndex`).
pub(super) fn index_oid(b: &mut Binder, name: &ObjectName) -> Result<Oid> {
    let qn = b.qual(name)?;
    check_database(b, &qn)?;
    let env: &CatalogEnv = b.env;
    match env.resolve_class(qn.schema.as_deref(), &qn.name) {
        Ok(ClassRef::Index(oid)) | Ok(ClassRef::SystemIndex(oid)) => {
            const PG_CLASS: Oid = 1259;
            let snap = env.snapshot();
            // The system catalogs have one owner: any of them stands for the table of a system index.
            match snap.relation(snap.index(oid).map_or(PG_CLASS, |index| index.table)) {
                Some(table) if !env.has_relation_privilege(table, acl_mode::MAINTAIN)? => {
                    Err(errors::permission_denied_for("index", &qn.name))
                }
                _ => Ok(oid),
            }
        }
        // ExecReindex errors carry no parse position (RangeVar locations are not reported).
        Ok(_) => Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{}\" is not an index", qn.name))),
        Err(e) => Err(e),
    }
}

/// What a REINDEX that cannot run inside a transaction block is called there.
pub(super) fn reindex_command(command: &'static str, concurrently: bool) -> &'static str {
    if concurrently { "REINDEX CONCURRENTLY" } else { command }
}

/// Whether the current user may reindex a whole schema or database of `owner` (PG `ReindexMultipleTables`):
/// its owner or a member of pg_maintain.
pub(super) fn may_reindex_all(env: &CatalogEnv, owner: Option<Oid>) -> Result<bool> {
    let user = env.current_user();
    let roles = RoleGraph::build(env.snapshot(), env.database())?;
    Ok(roles.is_superuser(user)
        || roles.has_privs_of_role(user, PG_MAINTAIN)?
        || match owner {
            Some(owner) => roles.has_privs_of_role(user, owner)?,
            None => false,
        })
}

/// PG `ExecReindex` looks the tablespace up before the name of the target, so its error comes before
/// `error` of the target. A statement without one of those looks it up when it runs, after the event triggers.
fn tablespace_first(b: &Binder, options: &[MaintenanceOption], error: PgError) -> PgError {
    let Ok(Some(name)) = reindex_options(options).map(|o| o.tablespace) else { return error };
    let (snap, database) = (b.env.snapshot(), b.env.database());
    let Some(space) = snap.tablespace_by_name(&name) else { return pgarbor_catalog::errors::tablespace_does_not_exist(&name) };
    if space.oid == snap.default_tablespace_of(database) {
        return error;
    }
    match snap.may_create_in_tablespace(space, database, b.env.current_user()) {
        Ok(true) => error,
        Ok(false) => pgarbor_catalog::errors::permission_denied_for("tablespace", &name),
        Err(e) => e,
    }
}
