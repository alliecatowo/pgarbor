//! `postgres_fdw`: remote PostgreSQL tables over protocol 3 (`contrib/postgres_fdw/`).
//!
//! Reuses PGArbor's existing wire client ([`super::pq::Conn`] via [`super::connect::open`]).
//! Ports:
//! * `option.c` — [`validate`] (`postgres_fdw_validator`), [`extract_extension_list`].
//! * `deparse.c` — basic filter pushdown ([`is_foreign_expr`], [`split_filter`]),
//!   [`deparse_select_stmt_for_rel`].
//! * `postgres_fdw.c` — [`PgFdwRows`] implementing [`ForeignRows`], [`scan`].
//! * `connection.c` — [`call_helper`].

use std::sync::Arc;

use pgarbor_catalog::acl::RoleGraph;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_sql::ir::{BoolOp, BoundExpr, ExprKind};
use pgarbor_types::text::format::{quote_identifier, quote_literal};
use pgarbor_types::{oids, Datum, TypeId};

use super::dblink::with_remote_styles;
use super::pq::{Conn, Outcome, Report};
use super::{invalid_option, split_options, ForeignRows};
use crate::context::ExecContext;
use crate::eval_cast;
use crate::plfunc::CallOutput;
use crate::runtime::{Executor, Row, Runtime};

/// Catalog OIDs for option validation contexts (`option.c`).
const SERVER: Oid = 1417; // pg_foreign_server
const USER_MAPPING: Oid = 1418; // pg_user_mapping
const TABLE: Oid = 3118; // pg_foreign_table
const COLUMN: Oid = 1249; // pg_attribute

/// Libpq options allowed on `pg_foreign_server` (`option.c` `InitPgFdwOptions`).
const SERVER_LIBPQ_OPTIONS: &[&str] = &[
    "service", "passfile", "channel_binding", "connect_timeout", "dbname", "host", "hostaddr", "port",
    "options", "application_name", "keepalives", "keepalives_idle", "keepalives_interval", "keepalives_count",
    "tcp_user_timeout", "sslmode", "sslnegotiation", "sslcompression", "sslcert", "sslkey", "sslcertmode",
    "sslrootcert", "sslcrl", "sslcrldir", "sslsni", "requirepeer", "require_auth", "min_protocol_version",
    "max_protocol_version", "ssl_min_protocol_version", "ssl_max_protocol_version", "gssencmode", "krbsrvname",
    "gsslib", "gssdelegation", "target_session_attrs", "load_balance_hosts",
];

/// Libpq options allowed on `pg_user_mapping` (`option.c` `InitPgFdwOptions`).
const MAPPING_LIBPQ_OPTIONS: &[&str] = &[
    "user", "password", "sslpassword", "sslcert", "sslkey", "gssdelegation",
];

/// Non-libpq options allowed on `pg_foreign_server` (`option.c` `non_libpq_options`).
const SERVER_EXTRA_OPTIONS: &[&str] = &[
    "use_remote_estimate", "fdw_startup_cost", "fdw_tuple_cost", "extensions", "updatable", "truncatable",
    "fetch_size", "batch_size", "async_capable", "parallel_commit", "parallel_abort", "keep_connections",
    "analyze_sampling", "use_scram_passthrough",
];

/// Non-libpq options allowed on `pg_user_mapping` (`option.c` `non_libpq_options`).
const MAPPING_EXTRA_OPTIONS: &[&str] = &["password_required", "use_scram_passthrough"];

/// Options allowed on `pg_foreign_table` (`option.c` `non_libpq_options`).
const TABLE_OPTIONS: &[&str] = &[
    "schema_name", "table_name", "use_remote_estimate", "updatable", "truncatable", "fetch_size",
    "batch_size", "async_capable", "analyze_sampling",
];

/// Options allowed on `pg_attribute` (`option.c` `non_libpq_options`).
const COLUMN_OPTIONS: &[&str] = &["column_name"];

/// Valid values for `analyze_sampling` (`option.c`).
const ANALYZE_SAMPLING_VALUES: &[&str] = &["off", "auto", "random", "system", "bernoulli"];

/// All valid option names for `catalog` (`option.c` `is_valid_option`).
fn valid_options(catalog: Oid) -> Vec<&'static str> {
    match catalog {
        SERVER => SERVER_LIBPQ_OPTIONS.iter().chain(SERVER_EXTRA_OPTIONS).copied().collect(),
        USER_MAPPING => MAPPING_LIBPQ_OPTIONS.iter().chain(MAPPING_EXTRA_OPTIONS).copied().collect(),
        TABLE => TABLE_OPTIONS.to_vec(),
        COLUMN => COLUMN_OPTIONS.to_vec(),
        _ => Vec::new(),
    }
}

fn is_superuser(cx: &ExecContext) -> Result<bool> {
    let env = &cx.se.env;
    Ok(RoleGraph::build(env.snapshot(), env.database())?.is_superuser(env.current_user()))
}

fn parse_bool_option(name: &str, value: &str) -> Result<bool> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "on" | "1" | "t" | "y" | "yes" => Ok(true),
        "false" | "off" | "0" | "f" | "n" | "no" => Ok(false),
        _ => Err(PgError::new(SqlState::SYNTAX_ERROR, format!("{name} requires a Boolean value"))),
    }
}

/// PG `postgres_fdw_validator` (`option.c`).
pub fn validate(cx: &mut ExecContext, options: &[String], catalog: Oid) -> Result<()> {
    let valid = valid_options(catalog);
    for (name, value) in split_options(options) {
        if !valid.contains(&name) {
            return Err(invalid_option(name, &valid));
        }
        match name {
            "use_remote_estimate" | "updatable" | "truncatable" | "async_capable" | "parallel_commit"
            | "parallel_abort" | "keep_connections" | "use_scram_passthrough" => {
                parse_bool_option(name, value)?;
            }
            "fdw_startup_cost" | "fdw_tuple_cost" => {
                let real_val = value.trim().parse::<f64>().map_err(|_| {
                    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid value for floating point option \"{name}\": {value}"))
                })?;
                if real_val.is_nan() || real_val < 0.0 {
                    return Err(PgError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        format!("\"{name}\" must be a floating point value greater than or equal to zero"),
                    ));
                }
            }
            "extensions" => { extract_extension_list(cx, value, true)?; }
            "fetch_size" | "batch_size" => {
                let int_val = value.trim().parse::<i32>().map_err(|_| {
                    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid value for integer option \"{name}\": {value}"))
                })?;
                if int_val <= 0 {
                    return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("\"{name}\" must be an integer value greater than zero")));
                }
            }
            "password_required" => {
                if !parse_bool_option(name, value)? && !is_superuser(cx)? {
                    return Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, "password_required=false is superuser-only").with_hint(
                        "User mappings with the password_required option set to false may only be created or modified by the superuser.",
                    ));
                }
            }
            "sslcert" | "sslkey" => {
                if catalog == USER_MAPPING && !is_superuser(cx)? {
                    return Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, "sslcert and sslkey are superuser-only").with_hint(
                        "User mappings with the sslcert or sslkey options set may only be created or modified by the superuser.",
                    ));
                }
            }
            "analyze_sampling" if !ANALYZE_SAMPLING_VALUES.contains(&value) => {
                return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid value for string option \"{name}\": {value}")));
            }
            _ => {}
        }
    }
    Ok(())
}

/// PG `ExtractExtensionList` (`option.c`).
pub fn extract_extension_list(cx: &ExecContext, extensions: &str, warn_on_missing: bool) -> Result<Vec<Oid>> {
    let mut oids_out = Vec::new();
    let trimmed = extensions.trim();
    if trimmed.is_empty() {
        return Ok(oids_out);
    }
    let snap = cx.se.env.snapshot();
    for raw in trimmed.split(',') {
        let name = raw.trim();
        let valid_ident = !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '"' | '$'));
        if !valid_ident {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "parameter \"extensions\" must be a list of extension names",
            ));
        }
        let unquoted = name.trim_matches('"');
        if let Some(ext) = snap.user_extensions().find(|e| e.name == unquoted) {
            oids_out.push(ext.oid);
        } else if let Some(b) = snap.builtin_extensions().find(|b| b.name == unquoted) {
            oids_out.push(b.oid);
        } else if warn_on_missing {
            cx.notice(
                PgError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!("extension \"{unquoted}\" is not installed"),
                )
                .with_severity(pgarbor_common::Severity::Warning),
            );
        }
    }
    Ok(oids_out)
}

/// Resolved remote table metadata and column mapping for a `postgres_fdw` foreign table.
#[derive(Clone, Debug)]
pub struct RemoteTableInfo {
    pub server_name: String,
    pub remote_schema: String,
    pub remote_table: String,
    /// `(attnum, local_col_index, remote_col_name, type_id, dropped)` in table attribute order.
    pub columns: Vec<(i16, usize, String, TypeId, bool)>,
}

impl RemoteTableInfo {
    /// Quoted remote relation name (`"schema"."table"`).
    pub fn qualified_name(&self) -> Result<String> {
        Ok(format!("{}.{}", quote_identifier(&self.remote_schema)?, quote_identifier(&self.remote_table)?))
    }

    /// Look up the remote column name for 1-based attribute number `attnum`.
    pub fn remote_column_name(&self, attnum: i16) -> Option<&str> {
        self.columns
            .iter()
            .find(|(a, _, _, _, dropped)| *a == attnum && !dropped)
            .map(|(_, _, name, _, _)| name.as_str())
    }
}

/// Resolve remote schema/table/columns/options for foreign table `table` (`deparse.c` / `option.c`).
pub fn table_info(cx: &ExecContext, table: Oid) -> Result<RemoteTableInfo> {
    let snap = cx.se.env.snapshot();
    let rel = snap.relation(table).ok_or_else(|| PgError::internal("foreign table vanished"))?;
    let foreign = rel.foreign.as_ref().ok_or_else(|| PgError::internal("foreign table has no server"))?;
    let server = snap
        .foreign_server(foreign.server)
        .ok_or_else(|| PgError::internal("foreign server vanished"))?;
    let ns_name = snap
        .namespace(rel.namespace)
        .map(|n| n.name.clone())
        .unwrap_or_else(|| "public".to_string());
    fn find_opt<'a>(opts: &'a [(String, String)], key: &str) -> Option<&'a str> {
        opts.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }
    let remote_schema = find_opt(&foreign.options, "schema_name")
        .unwrap_or(&ns_name)
        .to_string();
    let remote_table = find_opt(&foreign.options, "table_name")
        .unwrap_or(&rel.name)
        .to_string();
    let mut columns = Vec::with_capacity(rel.columns.len());
    for (idx, col) in rel.columns.iter().enumerate() {
        let remote_name = foreign
            .columns
            .get(&col.attnum)
            .and_then(|opts| find_opt(opts, "column_name"))
            .unwrap_or(&col.name)
            .to_string();
        columns.push((col.attnum, idx, remote_name, col.type_id, col.dropped));
    }
    Ok(RemoteTableInfo {
        server_name: server.name.clone(),
        remote_schema,
        remote_table,
        columns,
    })
}

/// Default cursor batch size when `fetch_size` is unset (PG `postgres_fdw.h`).
const DEFAULT_FETCH_SIZE: usize = 100;

/// Operators safe to push down to a remote PostgreSQL server (`shippable.c` basics).
///
/// Only built-in `pg_catalog` comparison operators with default (or unset) collation are shipped:
/// custom operators or non-default collations could produce different results on the remote server.
fn is_shippable_op_ref(op: &pgarbor_sql::ir::OpRef) -> bool {
    if op.op >= pgarbor_common::FIRST_NORMAL_OID {
        return false;
    }
    if op.collation != 0 && op.collation != oids::DEFAULT_COLLATION {
        return false;
    }
    let Some(b) = pgarbor_types::catalog_data::builtin_operator(op.op) else {
        return false;
    };
    b.name == op.name && b.proc == op.proc && matches!(b.name, "=" | "<>" | "!=" | "<" | "<=" | ">" | ">=")
}

/// PG `is_foreign_expr` (`deparse.c` basics): true when `expr` can be deparsed and pushed down.
pub fn is_foreign_expr(info: &RemoteTableInfo, expr: &BoundExpr) -> bool {
    match &expr.kind {
        ExprKind::Const(d) => is_shippable_datum(d),
        ExprKind::Column(c) => info.remote_column_name(c.attnum).is_some(),
        ExprKind::InputRef(slot) => {
            info.columns.iter().any(|(_, idx, _, _, dropped)| *idx == *slot as usize && !dropped)
        }
        ExprKind::NullTest(nt) => is_foreign_expr(info, &nt.arg),
        ExprKind::Bool(be) => be.args.iter().all(|a| is_foreign_expr(info, a)),
        ExprKind::Op(op) => {
            op.args.len() == 2 && is_shippable_op_ref(&op.op) && op.args.iter().all(|a| is_foreign_expr(info, a))
        }
        _ => false,
    }
}

fn is_shippable_datum(d: &Datum) -> bool {
    matches!(
        d,
        Datum::Null
            | Datum::Bool(_)
            | Datum::Int2(_)
            | Datum::Int4(_)
            | Datum::Int8(_)
            | Datum::Float4(_)
            | Datum::Float8(_)
            | Datum::Text(_)
            | Datum::Oid(_)
    )
}

/// Deparse a pushable [`BoundExpr`] into remote SQL (`deparse.c` `deparseExpr` basics).
pub fn deparse_expr(info: &RemoteTableInfo, expr: &BoundExpr) -> Result<Option<String>> {
    Ok(Some(match &expr.kind {
        ExprKind::Const(d) => deparse_datum(d, expr.ty)?,
        ExprKind::Column(c) => {
            let Some(name) = info.remote_column_name(c.attnum) else {
                return Ok(None);
            };
            quote_identifier(name)?
        }
        ExprKind::InputRef(slot) => {
            let Some((_, _, name, _, _)) = info
                .columns
                .iter()
                .find(|(_, idx, _, _, dropped)| *idx == *slot as usize && !dropped)
            else {
                return Ok(None);
            };
            quote_identifier(name)?
        }
        ExprKind::NullTest(nt) => {
            let Some(inner) = deparse_expr(info, &nt.arg)? else {
                return Ok(None);
            };
            let op = if nt.is_null { "IS NULL" } else { "IS NOT NULL" };
            format!("({inner} {op})")
        }
        ExprKind::Bool(be) => match be.op {
            BoolOp::Not => {
                let Some(arg) = be.args.first() else {
                    return Ok(None);
                };
                let Some(inner) = deparse_expr(info, arg)? else {
                    return Ok(None);
                };
                format!("(NOT {inner})")
            }
            BoolOp::And | BoolOp::Or => {
                let sep = if be.op == BoolOp::And { " AND " } else { " OR " };
                let mut parts = Vec::with_capacity(be.args.len());
                for arg in &be.args {
                    let Some(s) = deparse_expr(info, arg)? else {
                        return Ok(None);
                    };
                    parts.push(s);
                }
                format!("({})", parts.join(sep))
            }
        },
        ExprKind::Op(op) if op.args.len() == 2 && is_shippable_op_ref(&op.op) => {
            let Some(lhs) = deparse_expr(info, &op.args[0])? else {
                return Ok(None);
            };
            let Some(rhs) = deparse_expr(info, &op.args[1])? else {
                return Ok(None);
            };
            let op_sql = if op.op.name == "!=" { "<>" } else { op.op.name.as_str() };
            format!("({lhs} {op_sql} {rhs})")
        }
        _ => return Ok(None),
    }))
}

/// Deparse a literal datum to SQL text (`deparse.c` `deparseConst` basics).
fn deparse_datum(d: &Datum, ty: TypeId) -> Result<String> {
    Ok(match d {
        Datum::Null => "NULL".to_string(),
        Datum::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        Datum::Int2(n) => n.to_string(),
        Datum::Int4(n) => n.to_string(),
        Datum::Int8(n) => n.to_string(),
        Datum::Float4(f) => {
            if f.is_nan() {
                "'NaN'::real".to_string()
            } else if f.is_infinite() {
                if *f > 0.0 { "'Infinity'::real".to_string() } else { "'-Infinity'::real".to_string() }
            } else {
                f.to_string()
            }
        }
        Datum::Float8(f) => {
            if f.is_nan() {
                "'NaN'::double precision".to_string()
            } else if f.is_infinite() {
                if *f > 0.0 {
                    "'Infinity'::double precision".to_string()
                } else {
                    "'-Infinity'::double precision".to_string()
                }
            } else {
                f.to_string()
            }
        }
        Datum::Oid(o) => format!("{o}::oid"),
        Datum::Text(s) => quote_literal(s)?,
        _ => {
            let _ = ty;
            return Err(PgError::internal("unsupported datum variant in postgres_fdw deparse"));
        }
    })
}

/// Split a filter expression into `(pushed_sql, residual_local_filter)` for basic pushdown.
pub fn split_filter(info: &RemoteTableInfo, filter: Option<&BoundExpr>) -> Result<(Option<String>, Option<BoundExpr>)> {
    let Some(expr) = filter else {
        return Ok((None, None));
    };
    let mut remote_parts = Vec::new();
    let mut local_parts = Vec::new();
    let mut conjuncts = Vec::new();
    flatten_and(expr, &mut conjuncts);
    for c in conjuncts {
        if is_foreign_expr(info, c)
            && let Some(sql) = deparse_expr(info, c)? {
                remote_parts.push(sql);
                continue;
            }
        local_parts.push(c.clone());
    }
    let pushed = (!remote_parts.is_empty()).then(|| remote_parts.join(" AND "));
    let residual = match local_parts.len() {
        0 => None,
        1 => local_parts.pop(),
        _ => Some(BoundExpr::new(
            ExprKind::Bool(Box::new(pgarbor_sql::ir::BoolExpr { op: BoolOp::And, args: local_parts })),
            TypeId::of(oids::BOOL),
        )),
    };
    Ok((pushed, residual))
}

fn flatten_and<'a>(expr: &'a BoundExpr, out: &mut Vec<&'a BoundExpr>) {
    match &expr.kind {
        ExprKind::Bool(be) if be.op == BoolOp::And => {
            for arg in &be.args {
                flatten_and(arg, out);
            }
        }
        _ => out.push(expr),
    }
}

/// PG `deparseSelectStmtForRel` (`deparse.c` basics).
pub fn deparse_select_stmt_for_rel(info: &RemoteTableInfo, where_sql: Option<&str>) -> Result<String> {
    let rel = info.qualified_name()?;
    let mut cols = Vec::new();
    for (_, _, name, _, dropped) in &info.columns {
        if !dropped {
            cols.push(quote_identifier(name)?);
        }
    }
    let select_list = if cols.is_empty() { "NULL".to_string() } else { cols.join(", ") };
    let mut sql = format!("SELECT {select_list} FROM {rel}");
    if let Some(w) = where_sql {
        sql.push_str(" WHERE ");
        sql.push_str(w);
    }
    Ok(sql)
}

/// PG `pgfdw_report_error` (`connection.c`).
fn remote_error(report: &Report, server_name: &str) -> PgError {
    let code: Option<[u8; 5]> = report.field(b'C').and_then(|c| c.as_bytes().try_into().ok());
    let message = report
        .field(b'M')
        .unwrap_or("could not obtain message string for remote error");
    let mut error = PgError::new(SqlState(code.unwrap_or(*b"08006")), message);
    if let Some(detail) = report.field(b'D') {
        error = error.with_detail(detail);
    }
    if let Some(hint) = report.field(b'H') {
        error = error.with_hint(hint);
    }
    error.with_context_line(format!("remote SQL command on foreign server \"{server_name}\""))
}

fn resolve_fetch_size(cx: &ExecContext, table: Oid) -> usize {
    let snap = cx.se.env.snapshot();
    let parse = |opts: &[(String, String)]| {
        opts.iter().rfind(|(k, _)| k == "fetch_size").and_then(|(_, v)| v.trim().parse().ok()).filter(|&n| n > 0)
    };
    snap.relation(table)
        .and_then(|r| r.foreign.as_ref())
        .and_then(|f| parse(&f.options).or_else(|| snap.foreign_server(f.server).and_then(|s| parse(&s.options))))
        .unwrap_or(DEFAULT_FETCH_SIZE)
}

fn rowtype_mismatch() -> PgError {
    PgError::new(SqlState::DATATYPE_MISMATCH, "remote query result rowtype does not match the foreign table definition")
}

fn decode_remote_rows(
    cx: &mut ExecContext,
    width: usize,
    live_cols: &[(usize, TypeId)],
    remote_cols: usize,
    remote_rows: Vec<Vec<Option<String>>>,
    styles: &[(String, String)],
) -> Result<Vec<Row>> {
    if remote_cols != live_cols.len() {
        return Err(rowtype_mismatch());
    }
    with_remote_styles(cx, styles, |cx| {
        let (mut rt, mut out) = (Runtime::default(), Vec::with_capacity(remote_rows.len()));
        let mut sub_ex = Executor::new(&mut rt, cx);
        for rrow in remote_rows {
            sub_ex.check_interrupts()?;
            if rrow.len() != live_cols.len() {
                return Err(rowtype_mismatch());
            }
            let mut row = vec![Datum::Null; width];
            for (raw, &(idx, ty)) in rrow.iter().zip(live_cols) {
                let val = match raw.as_deref() {
                    Some(s) => pgarbor_types::io::input(&sub_ex.se().io_ctx(), ty, s)?,
                    None => Datum::Null,
                };
                eval_cast::check_domain_input(&mut sub_ex, ty, &val).map_err(PgError::from)?;
                if let Some(slot) = row.get_mut(idx) { *slot = val; }
            }
            out.push(row);
        }
        Ok(out)
    })
}

fn finish_cursor(conn: &mut Conn, cursor: &str, own_txn: bool, rollback: bool) {
    if rollback {
        if own_txn { let _ = conn.execute("ROLLBACK", &|| Ok(())); }
        return;
    }
    if let Ok(q) = quote_identifier(cursor) { let _ = conn.execute(&format!("CLOSE {q}"), &|| Ok(())); }
    if own_txn { let _ = conn.execute("COMMIT", &|| Ok(())); }
}

struct OpenScan {
    conn: Conn,
    cursor: String,
    own_txn: bool,
    rows: std::vec::IntoIter<Row>,
    eof: bool,
}

enum ScanState {
    Idle,
    Open(Box<OpenScan>),
    Done,
}

/// Running scan state for a `postgres_fdw` foreign table (`postgres_fdw.c` `PgFdwScanState`).
pub struct PgFdwRows {
    info: RemoteTableInfo,
    sql: String,
    fetch_size: usize,
    state: ScanState,
}

/// Begin a `postgres_fdw` scan with optional pushed-down WHERE SQL (`postgresBeginForeignScan`).
pub fn scan(cx: &ExecContext, table: Oid, pushed_where: Option<&str>) -> Result<PgFdwRows> {
    super::require_host()?;
    let info = table_info(cx, table)?;
    let sql = deparse_select_stmt_for_rel(&info, pushed_where)?;
    Ok(PgFdwRows { info, sql, fetch_size: resolve_fetch_size(cx, table), state: ScanState::Idle })
}

impl PgFdwRows {
    fn finish_state(&mut self, next: ScanState, rollback: bool) {
        if let ScanState::Open(s) = std::mem::replace(&mut self.state, next) {
            let OpenScan { mut conn, cursor, own_txn, .. } = *s;
            finish_cursor(&mut conn, &cursor, own_txn, rollback);
        }
    }

    fn open_cursor(&mut self, cx: &mut ExecContext) -> Result<()> {
        let mut conn = super::connect::open(cx, &self.info.server_name)?;
        let own_txn = conn.txn_status == b'I';
        if own_txn
            && let Outcome::Failed(r) = conn.execute("BEGIN", &|| cx.check_interrupts())? {
                return Err(remote_error(&r, &self.info.server_name));
            }
        let cursor = "pgarbor_fdw_c1".to_string();
        let declare = format!("DECLARE {} CURSOR FOR {}", quote_identifier(&cursor)?, self.sql);
        if let Outcome::Failed(r) = conn.execute(&declare, &|| cx.check_interrupts())? {
            finish_cursor(&mut conn, &cursor, own_txn, true);
            return Err(remote_error(&r, &self.info.server_name));
        }
        self.state = ScanState::Open(Box::new(OpenScan { conn, cursor, own_txn, rows: Vec::new().into_iter(), eof: false }));
        Ok(())
    }

    fn live_cols(&self) -> Vec<(usize, TypeId)> {
        self.info.columns.iter().filter(|c| !c.4).map(|c| (c.1, c.3)).collect()
    }
}

impl ForeignRows for PgFdwRows {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if matches!(self.state, ScanState::Done) { return Ok(None); }
        if matches!(self.state, ScanState::Idle) { self.open_cursor(ex.cx)?; }
        loop {
            match &mut self.state {
                ScanState::Open(s) => {
                    if let Some(row) = s.rows.next() { return Ok(Some(row)); }
                    if s.eof { break; }
                }
                _ => return Ok(None),
            }
            let (outcome, styles) = match &mut self.state {
                ScanState::Open(s) => {
                    let sql = format!("FETCH {} FROM {}", self.fetch_size, quote_identifier(&s.cursor)?);
                    (s.conn.execute(&sql, &|| ex.cx.check_interrupts()), s.conn.styles.clone())
                }
                _ => return Ok(None),
            };
            let outcome = outcome.inspect_err(|_| self.finish_state(ScanState::Done, true))?;
            match outcome {
                Outcome::Failed(r) => {
                    self.finish_state(ScanState::Done, true);
                    return Err(remote_error(&r, &self.info.server_name));
                }
                Outcome::Command(_) => break,
                Outcome::Rows { columns, rows: rrows } => {
                    let live = self.live_cols();
                    let decoded = decode_remote_rows(ex.cx, self.info.columns.len(), &live, columns.len(), rrows, &styles)
                        .inspect_err(|_| self.finish_state(ScanState::Done, true))?;
                    let hit_eof = decoded.len() < self.fetch_size;
                    if let ScanState::Open(s) = &mut self.state {
                        s.rows = decoded.into_iter();
                        s.eof = hit_eof;
                    }
                }
            }
        }
        self.finish_state(ScanState::Done, false);
        Ok(None)
    }

    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        self.finish_state(ScanState::Idle, false);
        Ok(())
    }
}

impl Drop for PgFdwRows {
    fn drop(&mut self) {
        self.finish_state(ScanState::Done, false);
    }
}

/// PG `postgres_fdw_get_connections_1_2` / `postgres_fdw_disconnect` / `postgres_fdw_disconnect_all`
/// helper dispatch (`connection.c`).
pub fn call_helper(cx: &mut ExecContext, symbol: &str, args: &[Datum]) -> Result<Option<CallOutput>> {
    match symbol {
        "postgres_fdw_get_connections" | "postgres_fdw_get_connections_1_2" => {
            super::require_host()?;
            let Some(session) = cx.txn.parallel_reader().map(|t| Arc::clone(t.session())) else {
                return Ok(Some(CallOutput::Set(Vec::new())));
            };
            let _ = (session, args);
            // Connections are currently opened per-operation via `super::connect::open`; once a
            // persistent `postgres_fdw` cache is attached to `Session`, populate rows from it.
            Ok(Some(CallOutput::Set(Vec::new())))
        }
        "postgres_fdw_disconnect" => {
            super::require_host()?;
            let Some(server) = args.first().and_then(Datum::as_str) else {
                return Err(PgError::internal("postgres_fdw_disconnect argument is not text"));
            };
            let snap = cx.se.env.snapshot();
            if snap.foreign_server_by_name(server).is_none() {
                return Err(PgError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!("server \"{server}\" does not exist"),
                ));
            }
            Ok(Some(CallOutput::Scalar(Datum::Bool(false))))
        }
        "postgres_fdw_disconnect_all" => {
            super::require_host()?;
            Ok(Some(CallOutput::Scalar(Datum::Bool(false))))
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_sql::ir::{BoolExpr, ColumnRef, NullTest, OpExpr, OpRef};
    use pgarbor_types::catalog_data::Volatility;

    fn sample_info() -> RemoteTableInfo {
        RemoteTableInfo {
            server_name: "srv".into(),
            remote_schema: "public".into(),
            remote_table: "remote_t".into(),
            columns: vec![
                (1, 0, "id".into(), TypeId::of(oids::INT4), false),
                (2, 1, "name".into(), TypeId::of(oids::TEXT), false),
                (3, 2, "gone".into(), TypeId::of(oids::INT4), true),
            ],
        }
    }

    #[test]
    fn option_validation_matches_pg187_contexts() {
        assert!(valid_options(SERVER).contains(&"host"));
        assert!(valid_options(SERVER).contains(&"fetch_size"));
        assert!(!valid_options(SERVER).contains(&"table_name"));
        assert!(valid_options(USER_MAPPING).contains(&"user"));
        assert!(valid_options(USER_MAPPING).contains(&"password_required"));
        assert!(valid_options(USER_MAPPING).contains(&"sslcert"));
        assert!(valid_options(SERVER).contains(&"sslcert"));
        assert!(valid_options(TABLE).contains(&"schema_name"));
        assert!(valid_options(TABLE).contains(&"table_name"));
        assert!(valid_options(COLUMN).contains(&"column_name"));
    }

    #[test]
    fn deparse_select_and_pushdown() {
        let info = sample_info();
        let col_id = BoundExpr::new(
            ExprKind::Column(ColumnRef { rt_index: 1, attnum: 1, levels_up: 0, pos: 0 }),
            TypeId::of(oids::INT4),
        );
        let eq = BoundExpr::new(
            ExprKind::Op(Box::new(OpExpr {
                op: OpRef { op: 96, proc: 65, name: "=".into(), volatility: Volatility::Immutable, strict: true, collation: 0 },
                args: vec![col_id.clone(), BoundExpr::constant(Datum::Int4(42), TypeId::of(oids::INT4))],
            })),
            TypeId::of(oids::BOOL),
        );
        let is_not_null = BoundExpr::new(
            ExprKind::NullTest(Box::new(NullTest { arg: col_id, is_null: false, row_semantics: false })),
            TypeId::of(oids::BOOL),
        );
        let both = BoundExpr::new(
            ExprKind::Bool(Box::new(BoolExpr { op: BoolOp::And, args: vec![eq, is_not_null] })),
            TypeId::of(oids::BOOL),
        );
        let (pushed, residual) = split_filter(&info, Some(&both)).expect("split");
        assert!(residual.is_none());
        let select = deparse_select_stmt_for_rel(&info, pushed.as_deref()).expect("select");
        assert_eq!(select, "SELECT id, name FROM public.remote_t WHERE (id = 42) AND (id IS NOT NULL)");
    }

    #[test]
    fn shippable_op_rejects_custom_and_non_default_collation() {
        let info = sample_info();
        let col = BoundExpr::new(
            ExprKind::Column(ColumnRef { rt_index: 1, attnum: 1, levels_up: 0, pos: 0 }),
            TypeId::of(oids::INT4),
        );
        let mk_op = |op: Oid, proc: Oid, name: &str, collation: Oid| {
            BoundExpr::new(
                ExprKind::Op(Box::new(OpExpr {
                    op: OpRef { op, proc, name: name.into(), volatility: Volatility::Immutable, strict: true, collation },
                    args: vec![col.clone(), BoundExpr::constant(Datum::Int4(1), TypeId::of(oids::INT4))],
                })),
                TypeId::of(oids::BOOL),
            )
        };
        assert!(is_foreign_expr(&info, &mk_op(96, 65, "=", 0)));
        assert!(is_foreign_expr(&info, &mk_op(96, 65, "=", oids::DEFAULT_COLLATION)));
        assert!(!is_foreign_expr(&info, &mk_op(pgarbor_common::FIRST_NORMAL_OID, 65, "=", 0)));
        assert!(!is_foreign_expr(&info, &mk_op(96, 99999, "=", 0)));
        assert!(!is_foreign_expr(&info, &mk_op(96, 65, "=", 950)));
    }

    #[test]
    fn decode_remote_rows_checks_width_and_applies_remote_styles() {
        use crate::context::{NoGuc, NoServices, SessionEnv};
        use crate::memtxn::MemTxn;
        use pgarbor_types::context::{DateOrder, IoConfig};
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().unwrap();
        let rng = std::cell::Cell::new(1u128);
        let mut io = IoConfig::default();
        io.date_order = DateOrder::Mdy;
        let se = SessionEnv::new(env, io, &NoGuc, &NoServices, &rng, 0, 0);
        let mut txn = MemTxn::new();
        let mut cx = ExecContext::new(&mut txn, se);
        let live = [(0usize, TypeId::of(oids::DATE))];
        let dmy = vec![("DateStyle".to_string(), "ISO, DMY".to_string())];
        let rows = decode_remote_rows(&mut cx, 1, &live, 1, vec![vec![Some("15/03/2026".into())]], &dmy).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(cx.se.io.date_order, DateOrder::Mdy, "DateStyle must be restored after decoding");
        let err = decode_remote_rows(&mut cx, 1, &live, 0, vec![], &dmy).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::DATATYPE_MISMATCH);
        let err = decode_remote_rows(&mut cx, 1, &live, 1, vec![vec![]], &dmy).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::DATATYPE_MISMATCH);
    }
}
