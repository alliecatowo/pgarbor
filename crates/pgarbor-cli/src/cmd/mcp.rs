//! `pgarbor mcp`: pure synchronous stdio JSON-RPC 2.0 server implementing the Model Context
//! Protocol (MCP) for AI coding agents.
//!
//! Exposes 7 database tools over line-delimited JSON-RPC 2.0:
//! - `pgarbor_query`: execute SQL and return columns + rows as structured JSON.
//! - `pgarbor_schema`: list tables, views, indexes, and column types.
//! - `pgarbor_explain`: return `EXPLAIN` (optionally `ANALYZE`) output.
//! - `pgarbor_branch_list`: list all branches.
//! - `pgarbor_branch_create`: create an instant zero-copy CoW branch.
//! - `pgarbor_branch_diff`: diff schema changes between two branches.
//! - `pgarbor_branch_reset`: reset a branch to another branch's head.
//!
//! Zero async runtime, zero new dependencies (`serde_json` only).

use std::io::{self, BufRead, Write};

use pgarbor::{
    render_diff, ColumnInfo, Database, Datum, DiffBase, Session, SessionOptions, StatementResult,
};
use pgarbor_branches::{BranchRef, ResetTarget};
use pgarbor_common::{PgError, SqlState};
use serde_json::{json, Map, Value};

use crate::cli::McpArgs;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::open::{open_database, OpenSpec};
use crate::render::datum_to_json;

const PROTOCOL_VERSION: &str = "2024-11-05";
const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

pub fn run(_ctx: &mut Ctx, args: &McpArgs) -> CliResult<Exit> {
    if args.create && args.read_only {
        return Err(CliError::usage("--create and --read-only cannot be used together"));
    }
    let spec = OpenSpec {
        read_only: args.read_only,
        create: args.create,
        ..OpenSpec::existing()
    };
    let db = open_database(&args.file, &spec)?;
    let default_branch = match resolve_default_branch(&db, args.branch.as_deref()) {
        Ok(branch) => branch,
        Err(err) => {
            let _ = db.close();
            return Err(err);
        }
    };

    let stdin = io::stdin();
    let stdout = io::stdout();
    let res = serve_io(&db, &default_branch, args.read_only, stdin.lock(), stdout.lock());
    let close_res = db.close().map_err(CliError::from);
    res?;
    close_res?;
    Ok(Exit::OK)
}

fn resolve_default_branch(db: &Database, explicit: Option<&str>) -> CliResult<String> {
    let branches = db.list_branches(false).map_err(CliError::from)?;
    if let Some(name) = explicit {
        if branches.iter().any(|b| b.name == name) {
            return Ok(name.to_string());
        }
        return Err(CliError::not_found(format!("branch \"{name}\" does not exist")));
    }
    if let Some(def) = branches.iter().find(|b| b.is_default) {
        return Ok(def.name.clone());
    }
    if let Some(first) = branches.first() {
        return Ok(first.name.clone());
    }
    Err(CliError::usage("database has no active branches"))
}

/// Serve line-delimited JSON-RPC 2.0 MCP requests from `reader` and write responses to `writer`.
pub fn serve_io<R: BufRead, W: Write>(
    db: &Database,
    default_branch: &str,
    read_only: bool,
    mut reader: R,
    mut writer: W,
) -> CliResult<()> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| CliError::io("could not read MCP request from stdin", &e))?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(response) = handle_line(db, default_branch, read_only, trimmed) {
            let encoded = serde_json::to_string(&response)
                .map_err(|e| CliError::internal(format!("JSON serialization failed: {e}")))?;
            writeln!(writer, "{encoded}")
                .map_err(|e| CliError::io("could not write MCP response to stdout", &e))?;
            writer
                .flush()
                .map_err(|e| CliError::io("could not flush MCP response to stdout", &e))?;
        }
    }
    Ok(())
}

/// Process a single JSON-RPC 2.0 message line. Returns `None` for notifications.
pub fn handle_line(db: &Database, default_branch: &str, read_only: bool, line: &str) -> Option<Value> {
    let value: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(err) => {
            return Some(rpc_error(Value::Null, PARSE_ERROR, format!("parse error: {err}")));
        }
    };

    let Some(obj) = value.as_object() else {
        return Some(rpc_error(Value::Null, INVALID_REQUEST, "request must be a JSON object"));
    };

    let id = obj.get("id").cloned();
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return Some(rpc_error(
            id.unwrap_or(Value::Null),
            INVALID_REQUEST,
            "missing or invalid \"method\" field",
        ));
    };

    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Some(rpc_error(
            id.unwrap_or(Value::Null),
            INVALID_REQUEST,
            "\"jsonrpc\" must be \"2.0\"",
        ));
    }

    // Notifications carry no `id` and receive no response.
    let Some(req_id) = id else {
        return None;
    };

    let params = obj.get("params");

    match method {
        "initialize" => {
            let client_version = params
                .and_then(Value::as_object)
                .and_then(|p| p.get("protocolVersion"))
                .and_then(Value::as_str)
                .unwrap_or(PROTOCOL_VERSION);
            Some(rpc_ok(
                req_id,
                json!({
                    "protocolVersion": client_version,
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "pgarbor-mcp",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }),
            ))
        }
        "notifications/initialized" => None,
        "ping" => Some(rpc_ok(req_id, json!({}))),
        "tools/list" => Some(rpc_ok(req_id, json!({ "tools": tool_definitions() }))),
        "tools/call" => Some(handle_tool_call(db, default_branch, read_only, req_id, params)),
        _ => Some(rpc_error(req_id, METHOD_NOT_FOUND, format!("method not found: {method}"))),
    }
}

fn rpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn rpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into()
        }
    })
}

fn tool_ok(payload: Value) -> Value {
    let text = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": false
    })
}

fn tool_err(payload: Value) -> Value {
    let text = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": true
    })
}

fn pg_error_value(err: &PgError) -> Value {
    json!({
        "error": err.message,
        "sqlstate": err.sqlstate.code(),
        "detail": err.detail,
        "hint": err.hint
    })
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "pgarbor_query",
            "description": "Execute SQL against a PGArbor branch and return columns and rows as JSON.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sql": { "type": "string", "description": "SQL statement(s) to execute." },
                    "branch": { "type": "string", "description": "Optional target branch name." }
                },
                "required": ["sql"]
            }
        },
        {
            "name": "pgarbor_schema",
            "description": "Inspect tables, views, indexes, and column types in a PGArbor branch.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "schema": { "type": "string", "description": "Optional schema name filter." },
                    "branch": { "type": "string", "description": "Optional target branch name." }
                }
            }
        },
        {
            "name": "pgarbor_explain",
            "description": "Return the EXPLAIN plan (optionally with ANALYZE) for a SQL query.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sql": { "type": "string", "description": "SQL query to explain." },
                    "analyze": { "type": "boolean", "description": "Run EXPLAIN (ANALYZE) when true." },
                    "branch": { "type": "string", "description": "Optional target branch name." }
                },
                "required": ["sql"]
            }
        },
        {
            "name": "pgarbor_branch_list",
            "description": "List branches in the PGArbor database.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "include_deleted": { "type": "boolean", "description": "Include deleted retained branches." }
                }
            }
        },
        {
            "name": "pgarbor_branch_create",
            "description": "Create an instant zero-copy copy-on-write branch.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Name of the new branch." },
                    "from": { "type": "string", "description": "Optional source branch name." }
                },
                "required": ["name"]
            }
        },
        {
            "name": "pgarbor_branch_diff",
            "description": "Compare schema changes between two branches.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "from": { "type": "string", "description": "Base branch name." },
                    "to": { "type": "string", "description": "Target branch name." }
                },
                "required": ["from", "to"]
            }
        },
        {
            "name": "pgarbor_branch_reset",
            "description": "Reset a branch head to match another branch.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Branch to reset." },
                    "to": { "type": "string", "description": "Source branch to reset to." }
                },
                "required": ["name", "to"]
            }
        }
    ])
}

fn handle_tool_call(
    db: &Database,
    default_branch: &str,
    read_only: bool,
    req_id: Value,
    params: Option<&Value>,
) -> Value {
    let Some(params_obj) = params.and_then(Value::as_object) else {
        return rpc_error(req_id, INVALID_PARAMS, "tools/call requires a params object");
    };
    let Some(name) = params_obj.get("name").and_then(Value::as_str) else {
        return rpc_error(req_id, INVALID_PARAMS, "tools/call requires a string \"name\"");
    };
    let empty_map = Map::new();
    let args = match params_obj.get("arguments") {
        None | Some(Value::Null) => &empty_map,
        Some(Value::Object(m)) => m,
        Some(_) => {
            return rpc_error(req_id, INVALID_PARAMS, "tools/call \"arguments\" must be an object");
        }
    };

    let result = match name {
        "pgarbor_query" => call_query(db, default_branch, read_only, args),
        "pgarbor_schema" => call_schema(db, default_branch, read_only, args),
        "pgarbor_explain" => call_explain(db, default_branch, read_only, args),
        "pgarbor_branch_list" => call_branch_list(db, args),
        "pgarbor_branch_create" => call_branch_create(db, default_branch, read_only, args),
        "pgarbor_branch_diff" => call_branch_diff(db, args),
        "pgarbor_branch_reset" => call_branch_reset(db, read_only, args),
        _ => {
            return rpc_error(req_id, INVALID_PARAMS, format!("unknown tool: {name}"));
        }
    };

    match result {
        Ok(val) => rpc_ok(req_id, val),
        Err(msg) => rpc_error(req_id, INVALID_PARAMS, msg),
    }
}

fn req_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing or non-string required argument \"{key}\""))
}

fn opt_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_str()
            .map(Some)
            .ok_or_else(|| format!("argument \"{key}\" must be a string")),
    }
}

fn opt_bool(args: &Map<String, Value>, key: &str) -> Result<bool, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(v) => v
            .as_bool()
            .ok_or_else(|| format!("argument \"{key}\" must be a boolean")),
    }
}

fn open_session(db: &Database, branch: &str, read_only: bool) -> Result<Session, Value> {
    let mut session = db
        .session(
            branch,
            SessionOptions {
                user: "postgres".into(),
                database: "postgres".into(),
                application_name: "pgarbor mcp".into(),
                ..SessionOptions::default()
            },
        )
        .map_err(|e| tool_err(pg_error_value(&e)))?;
    if read_only {
        let out = session.simple_query_raw("SET default_transaction_read_only = on");
        if let Some(err) = out.error {
            session.close();
            return Err(tool_err(pg_error_value(&err)));
        }
    }
    Ok(session)
}

fn rows_payload(
    session: &Session,
    columns: &[ColumnInfo],
    rows: &[Vec<Datum>],
) -> Result<(Vec<Value>, Vec<Value>), CliError> {
    let col_json: Vec<Value> = columns
        .iter()
        .map(|c| json!({ "name": c.name, "type_oid": c.type_oid }))
        .collect();
    let mut row_json = Vec::with_capacity(rows.len());
    for row in rows {
        let mut vals = Vec::with_capacity(row.len());
        for (col, datum) in columns.iter().zip(row) {
            vals.push(datum_to_json(session, col, datum)?);
        }
        row_json.push(Value::Array(vals));
    }
    Ok((col_json, row_json))
}

fn call_query(
    db: &Database,
    default_branch: &str,
    read_only: bool,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let sql = req_str(args, "sql")?;
    let branch = opt_str(args, "branch")?.unwrap_or(default_branch);
    let mut session = match open_session(db, branch, read_only) {
        Ok(s) => s,
        Err(err_val) => return Ok(err_val),
    };

    let output = session.simple_query_raw(sql);
    if let Some(err) = output.error {
        session.close();
        return Ok(tool_err(pg_error_value(&err)));
    }

    let mut statements = Vec::with_capacity(output.statements.len());
    let mut last_cols: Vec<Value> = Vec::new();
    let mut last_rows: Vec<Value> = Vec::new();
    let mut last_tag: Option<String> = None;

    for stmt in &output.statements {
        for res in stmt.earlier.iter().chain(std::iter::once(&stmt.result)) {
            match res {
                StatementResult::Empty => {}
                StatementResult::Command { tag } => {
                    last_tag = Some(tag.clone());
                    statements.push(json!({ "tag": tag }));
                }
                StatementResult::Rows { columns, rows, tag } => {
                    let (cols, vals) = match rows_payload(&session, columns, rows) {
                        Ok(pair) => pair,
                        Err(e) => {
                            session.close();
                            return Ok(tool_err(json!({ "error": e.message })));
                        }
                    };
                    last_cols = cols.clone();
                    last_rows = vals.clone();
                    last_tag = Some(tag.clone());
                    statements.push(json!({
                        "tag": tag,
                        "columns": cols,
                        "rows": vals,
                        "row_count": vals.len()
                    }));
                }
            }
        }
    }

    session.close();
    Ok(tool_ok(json!({
        "branch": branch,
        "tag": last_tag,
        "columns": last_cols,
        "rows": last_rows,
        "row_count": last_rows.len(),
        "statements": statements
    })))
}

fn sql_quote_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn text_col(session: &Session, col: &ColumnInfo, val: &Datum) -> String {
    match datum_to_json(session, col, val) {
        Ok(Value::String(s)) => s,
        Ok(Value::Null) => String::new(),
        Ok(other) => other.to_string(),
        Err(_) => String::new(),
    }
}

fn bool_col(session: &Session, col: &ColumnInfo, val: &Datum) -> bool {
    matches!(datum_to_json(session, col, val), Ok(Value::Bool(true)))
}

fn call_schema(
    db: &Database,
    default_branch: &str,
    read_only: bool,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let schema_filter = opt_str(args, "schema")?;
    let branch = opt_str(args, "branch")?.unwrap_or(default_branch);
    let mut session = match open_session(db, branch, read_only) {
        Ok(s) => s,
        Err(err_val) => return Ok(err_val),
    };

    let ns_pred = match schema_filter {
        Some(s) => format!("n.nspname = {}", sql_quote_literal(s)),
        None => "n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg_toast%'".to_string(),
    };
    let idx_pred = match schema_filter {
        Some(s) => format!("schemaname = {}", sql_quote_literal(s)),
        None => "schemaname NOT IN ('pg_catalog', 'information_schema') AND schemaname NOT LIKE 'pg_toast%'".to_string(),
    };

    // Tables and columns.
    let col_sql = format!(
        "SELECT n.nspname, c.relname, a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull, a.attnum \
         FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         LEFT JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped \
         WHERE {ns_pred} AND c.relkind IN ('r', 'p') \
         ORDER BY n.nspname, c.relname, a.attnum"
    );
    let col_out = session.simple_query_raw(&col_sql);
    if let Some(err) = col_out.error {
        session.close();
        return Ok(tool_err(pg_error_value(&err)));
    }
    let mut tables_map: std::collections::BTreeMap<(String, String), Vec<Value>> =
        std::collections::BTreeMap::new();
    for stmt in &col_out.statements {
        if let StatementResult::Rows { columns, rows, .. } = &stmt.result {
            for row in rows {
                if columns.len() < 6 || row.len() < 6 {
                    continue;
                }
                let sname = text_col(&session, &columns[0], &row[0]);
                let tname = text_col(&session, &columns[1], &row[1]);
                let cols_vec = tables_map.entry((sname, tname)).or_default();
                if !matches!(row[2], Datum::Null) {
                    let pos = datum_to_json(&session, &columns[5], &row[5]).unwrap_or(Value::Null);
                    cols_vec.push(json!({
                        "name": text_col(&session, &columns[2], &row[2]),
                        "type": text_col(&session, &columns[3], &row[3]),
                        "not_null": bool_col(&session, &columns[4], &row[4]),
                        "position": pos
                    }));
                }
            }
        }
    }
    let tables: Vec<Value> = tables_map
        .into_iter()
        .map(|((schema, name), columns)| json!({ "schema": schema, "name": name, "columns": columns }))
        .collect();

    // Views (regular + materialized).
    let view_sql = format!(
        "SELECT n.nspname, c.relname, c.relkind \
         FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE {ns_pred} AND c.relkind IN ('v', 'm') \
         ORDER BY n.nspname, c.relname"
    );
    let view_out = session.simple_query_raw(&view_sql);
    if let Some(err) = view_out.error {
        session.close();
        return Ok(tool_err(pg_error_value(&err)));
    }
    let mut views = Vec::new();
    for stmt in &view_out.statements {
        if let StatementResult::Rows { columns, rows, .. } = &stmt.result {
            for row in rows {
                if columns.len() < 3 || row.len() < 3 {
                    continue;
                }
                let kind = text_col(&session, &columns[2], &row[2]);
                views.push(json!({
                    "schema": text_col(&session, &columns[0], &row[0]),
                    "name": text_col(&session, &columns[1], &row[1]),
                    "materialized": kind == "m"
                }));
            }
        }
    }

    // Indexes.
    let idx_sql = format!(
        "SELECT schemaname, tablename, indexname, indexdef \
         FROM pg_catalog.pg_indexes \
         WHERE {idx_pred} \
         ORDER BY schemaname, tablename, indexname"
    );
    let idx_out = session.simple_query_raw(&idx_sql);
    if let Some(err) = idx_out.error {
        session.close();
        return Ok(tool_err(pg_error_value(&err)));
    }
    let mut indexes = Vec::new();
    for stmt in &idx_out.statements {
        if let StatementResult::Rows { columns, rows, .. } = &stmt.result {
            for row in rows {
                if columns.len() < 4 || row.len() < 4 {
                    continue;
                }
                indexes.push(json!({
                    "schema": text_col(&session, &columns[0], &row[0]),
                    "table": text_col(&session, &columns[1], &row[1]),
                    "name": text_col(&session, &columns[2], &row[2]),
                    "definition": text_col(&session, &columns[3], &row[3])
                }));
            }
        }
    }

    session.close();
    Ok(tool_ok(json!({
        "branch": branch,
        "tables": tables,
        "views": views,
        "indexes": indexes
    })))
}

fn call_explain(
    db: &Database,
    default_branch: &str,
    read_only: bool,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let sql = req_str(args, "sql")?.trim();
    if sql.is_empty() {
        return Err("argument \"sql\" must not be empty".to_string());
    }
    let analyze = opt_bool(args, "analyze")?;
    let branch = opt_str(args, "branch")?.unwrap_or(default_branch);
    let mut session = match open_session(db, branch, read_only) {
        Ok(s) => s,
        Err(err_val) => return Ok(err_val),
    };

    let explain_sql = if analyze {
        format!("EXPLAIN (ANALYZE) {sql}")
    } else {
        format!("EXPLAIN {sql}")
    };
    let output = session.simple_query_raw(&explain_sql);
    if let Some(err) = output.error {
        session.close();
        return Ok(tool_err(pg_error_value(&err)));
    }
    let mut lines = Vec::new();
    for stmt in &output.statements {
        if let StatementResult::Rows { columns, rows, .. } = &stmt.result {
            for row in rows {
                if let (Some(col), Some(val)) = (columns.first(), row.first()) {
                    lines.push(text_col(&session, col, val));
                }
            }
        }
    }
    session.close();
    let text = lines.join("\n");
    Ok(tool_ok(json!({
        "branch": branch,
        "analyze": analyze,
        "plan": lines,
        "text": text
    })))
}

fn call_branch_list(db: &Database, args: &Map<String, Value>) -> Result<Value, String> {
    let include_deleted = opt_bool(args, "include_deleted")?;
    match db.list_branches(include_deleted) {
        Ok(branches) => {
            let items: Vec<Value> = branches
                .into_iter()
                .map(|b| {
                    json!({
                        "name": b.name,
                        "id": b.id,
                        "parent": b.parent,
                        "is_default": b.is_default,
                        "deleted": b.deleted,
                        "head_seq": b.head_seq,
                        "snapshots": b.snapshots,
                        "created_unix_ms": b.created_unix_ms,
                        "updated_unix_ms": b.updated_unix_ms
                    })
                })
                .collect();
            Ok(tool_ok(json!({ "branches": items })))
        }
        Err(err) => Ok(tool_err(pg_error_value(&err))),
    }
}

fn call_branch_create(
    db: &Database,
    default_branch: &str,
    read_only: bool,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let name = req_str(args, "name")?;
    let from = opt_str(args, "from")?.unwrap_or(default_branch);
    if read_only {
        return Ok(tool_err(pg_error_value(&PgError::new(
            SqlState::READ_ONLY_SQL_TRANSACTION,
            "branch creation is not permitted in read-only mode",
        ))));
    }
    match db.create_branch(name, from) {
        Ok(info) => Ok(tool_ok(json!({
            "name": info.name,
            "id": info.id,
            "parent": info.parent,
            "from": from,
            "head_seq": info.head_seq
        }))),
        Err(err) => Ok(tool_err(pg_error_value(&err))),
    }
}

fn call_branch_diff(db: &Database, args: &Map<String, Value>) -> Result<Value, String> {
    let from = req_str(args, "from")?;
    let to = req_str(args, "to")?;
    match db.diff_branch(to, &DiffBase::Branch(BranchRef::name(from.to_string()))) {
        Ok(diff) => {
            let rendered = render_diff(&diff.schema);
            Ok(tool_ok(json!({
                "from": from,
                "to": to,
                "branch": diff.branch,
                "base_seq": diff.base_seq,
                "head_seq": diff.head_seq,
                "schema": diff.schema,
                "rendered": rendered
            })))
        }
        Err(err) => Ok(tool_err(pg_error_value(&err))),
    }
}

fn call_branch_reset(
    db: &Database,
    read_only: bool,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let name = req_str(args, "name")?;
    let to = req_str(args, "to")?;
    if read_only {
        return Ok(tool_err(pg_error_value(&PgError::new(
            SqlState::READ_ONLY_SQL_TRANSACTION,
            "branch reset is not permitted in read-only mode",
        ))));
    }
    match db.reset_branch(name, ResetTarget::Branch(BranchRef::name(to.to_string())), false) {
        Ok(info) => Ok(tool_ok(json!({
            "name": info.name,
            "id": info.id,
            "head_seq": info.head_seq,
            "reset_to": to
        }))),
        Err(err) => Ok(tool_err(pg_error_value(&err))),
    }
}
