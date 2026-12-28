//! `pgarbor mcp`: pure synchronous stdio JSON-RPC 2.0 server implementing the Model Context
//! Protocol (MCP) for AI coding agents.
//!
//! Exposes 13 database tools over line-delimited JSON-RPC 2.0:
//! - `pgarbor_query`: execute SQL and return columns + rows as structured JSON.
//! - `pgarbor_schema`: list tables, views, indexes, and column types.
//! - `pgarbor_explain`: return `EXPLAIN` (optionally `ANALYZE`) output.
//! - `pgarbor_branch_list`: list all branches.
//! - `pgarbor_branch_create`: create an instant zero-copy CoW branch.
//! - `pgarbor_branch_diff`: diff schema changes between two branches.
//! - `pgarbor_branch_reset`: reset a branch to another branch's head.
//! - `pgarbor_vector_search`: read-only pgvector similarity search with optional HNSW iterative scan and hybrid BM25 + RRF reranking.
//! - `pgarbor_branch_ephemeral_query`: run SQL/DDL on an isolated scratch branch, return results + diff, and always delete the scratch branch.
//! - `pgarbor_migration_dry_run`: fork an ephemeral branch, run migration SQL, return table/schema diff summary, and unconditionally delete the scratch branch.
//! - `pgarbor_branch_undo`: safely rewind a branch to a target or prior history point while saving a safety backup branch first.
//! - `pgarbor_branch_delete`: delete a non-default, non-protected branch cleanly (respects `--read-only`).
//! - `pgarbor_branch_status`: return rich status for one or all branches (head seq, parent, default/protected flags, expiry, page/diff summary).
//!
//! Zero async runtime, zero new dependencies (`serde_json` only).

use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicU64, Ordering};

use pgarbor::{
    render_diff, ChangeKind, ColumnInfo, Database, Datum, DiffBase, Session, SessionOptions,
    StatementResult,
};
use pgarbor_branches::options::AtTarget;
use pgarbor_branches::{BranchRef, PurgeFilter, ResetTarget};
use pgarbor_common::{BranchId, PgError, SqlState};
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
        },
        {
            "name": "pgarbor_vector_search",
            "description": "Run a read-only pgvector similarity search with optional WHERE filter, HNSW iterative scan mode, and hybrid BM25 + RRF lexical reranking.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "table": { "type": "string", "description": "Target table name (optionally schema-qualified as schema.table)." },
                    "vector_column": { "type": "string", "description": "Vector column name to search." },
                    "query_vector": { "type": "array", "items": { "type": "number" }, "description": "Query embedding vector as a JSON array of numbers." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 1000, "description": "Maximum number of rows to return (default 10)." },
                    "metric": { "type": "string", "enum": ["l2", "cosine", "ip", "l1"], "description": "Distance metric: l2 (<->), cosine (<=>), ip (<#>), or l1 (<+>). Default cosine." },
                    "filter": { "type": "string", "description": "Optional read-only SQL WHERE predicate fragment." },
                    "iterative_scan": { "type": "string", "enum": ["off", "relaxed_order", "strict_order"], "description": "Optional hnsw.iterative_scan mode." },
                    "text_column": { "type": "string", "description": "Optional text or tsvector column for hybrid BM25 + RRF reranking." },
                    "text_query": { "type": "string", "description": "Optional lexical query paired with text_column for hybrid BM25 + RRF reranking." },
                    "branch": { "type": "string", "description": "Optional target branch name." }
                },
                "required": ["table", "vector_column", "query_vector"]
            }
        },
        {
            "name": "pgarbor_branch_ephemeral_query",
            "description": "Execute SQL or DDL on a unique scratch branch forked from a base branch, return query results and schema diff, and always delete the scratch branch before returning.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sql": { "type": "string", "description": "SQL/DDL experiment to execute on the scratch branch." },
                    "from": { "type": "string", "description": "Optional base branch name (defaults to current default branch)." },
                    "diff": { "type": "boolean", "description": "Include schema diff between base and scratch branch (default true)." }
                },
                "required": ["sql"]
            }
        },
        {
            "name": "pgarbor_migration_dry_run",
            "description": "Fork an ephemeral branch, execute migration SQL, compute table/schema diff against the source branch, and unconditionally delete the ephemeral branch.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sql": { "type": "string", "description": "Migration SQL to dry-run." },
                    "branch": { "type": "string", "description": "Optional source branch name (defaults to default branch)." }
                },
                "required": ["sql"]
            }
        },
        {
            "name": "pgarbor_branch_undo",
            "description": "Safely rewind a branch to a target timestamp/LSN/snapshot/branch or prior history point while saving a safety backup branch first.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "branch": { "type": "string", "description": "Branch to rewind." },
                    "to": { "type": "string", "description": "Optional timestamp (with offset), LSN, snapshot label, or branch name to rewind to." },
                    "undo_backup": { "type": "string", "description": "Optional name for the safety backup branch storing the previous head." }
                },
                "required": ["branch"]
            }
        },
        {
            "name": "pgarbor_branch_delete",
            "description": "Delete a non-default, non-protected branch cleanly (respects --read-only).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "branch": { "type": "string", "description": "Name of the branch to delete." }
                },
                "required": ["branch"]
            }
        },
        {
            "name": "pgarbor_branch_status",
            "description": "Return rich status for one or all branches (head commit seq, parent, default/protected flags, expiry, page and diff summary).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "branch": { "type": "string", "description": "Optional branch name; omit to return status for all active branches." }
                }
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
        "pgarbor_vector_search" => call_vector_search(db, default_branch, args),
        "pgarbor_branch_ephemeral_query" => call_branch_ephemeral_query(db, default_branch, read_only, args),
        "pgarbor_migration_dry_run" => call_migration_dry_run(db, default_branch, read_only, args),
        "pgarbor_branch_undo" => call_branch_undo(db, read_only, args),
        "pgarbor_branch_delete" => call_branch_delete(db, read_only, args),
        "pgarbor_branch_status" => call_branch_status(db, args),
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

fn validate_simple_ident(ident: &str, field: &str) -> Result<String, String> {
    let mut chars = ident.chars();
    let Some(first) = chars.next() else {
        return Err(format!("argument \"{field}\" must not be empty"));
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return Err(format!("argument \"{field}\" contains invalid identifier \"{ident}\""));
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(format!("argument \"{field}\" contains invalid identifier \"{ident}\""));
    }
    Ok(format!("\"{ident}\""))
}

fn validate_table_name(table: &str) -> Result<(Option<String>, String, String), String> {
    let parts: Vec<&str> = table.split('.').collect();
    match parts.as_slice() {
        [tbl] => {
            let qtbl = validate_simple_ident(tbl, "table")?;
            Ok((None, (*tbl).to_string(), qtbl))
        }
        [schema, tbl] => {
            let qschema = validate_simple_ident(schema, "table")?;
            let qtbl = validate_simple_ident(tbl, "table")?;
            Ok((Some((*schema).to_string()), (*tbl).to_string(), format!("{qschema}.{qtbl}")))
        }
        _ => Err(format!("argument \"table\" must be \"table\" or \"schema.table\", got \"{table}\"")),
    }
}

fn validate_read_only_filter(filter: &str) -> Result<(), PgError> {
    if filter.contains(';') || filter.contains("--") || filter.contains("/*") || filter.contains("*/") {
        return Err(PgError::new(
            SqlState::READ_ONLY_SQL_TRANSACTION,
            "filter must be a single read-only SQL WHERE predicate without semicolons or comments",
        ));
    }
    const FORBIDDEN: &[&str] = &[
        "insert", "update", "delete", "merge", "drop", "create", "alter", "truncate", "copy",
        "grant", "revoke", "do", "call", "set", "reset", "vacuum", "analyze", "reindex", "lock",
        "into", "commit", "rollback", "begin", "savepoint", "prepare", "execute", "deallocate",
        "discard", "load", "listen", "notify", "unlisten", "cluster", "checkpoint",
    ];
    let mut token = String::new();
    let mut in_single = false;
    let mut chars = filter.chars().peekable();
    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                } else {
                    in_single = false;
                }
            }
            continue;
        }
        if ch == '\'' {
            if !token.is_empty() {
                let lower = token.to_ascii_lowercase();
                if FORBIDDEN.contains(&lower.as_str()) {
                    return Err(PgError::new(
                        SqlState::READ_ONLY_SQL_TRANSACTION,
                        format!("forbidden keyword \"{token}\" in read-only vector search filter"),
                    ));
                }
                token.clear();
            }
            in_single = true;
        } else if ch.is_ascii_alphanumeric() || ch == '_' {
            token.push(ch);
        } else if !token.is_empty() {
            let lower = token.to_ascii_lowercase();
            if FORBIDDEN.contains(&lower.as_str()) {
                return Err(PgError::new(
                    SqlState::READ_ONLY_SQL_TRANSACTION,
                    format!("forbidden keyword \"{token}\" in read-only vector search filter"),
                ));
            }
            token.clear();
        }
    }
    if in_single {
        return Err(PgError::new(SqlState::SYNTAX_ERROR, "unterminated string literal in filter"));
    }
    if !token.is_empty() {
        let lower = token.to_ascii_lowercase();
        if FORBIDDEN.contains(&lower.as_str()) {
            return Err(PgError::new(
                SqlState::READ_ONLY_SQL_TRANSACTION,
                format!("forbidden keyword \"{token}\" in read-only vector search filter"),
            ));
        }
    }
    Ok(())
}

fn format_vector_literal(args: &Map<String, Value>) -> Result<String, String> {
    let arr = args
        .get("query_vector")
        .and_then(Value::as_array)
        .ok_or_else(|| "missing or non-array required argument \"query_vector\"".to_string())?;
    if arr.is_empty() {
        return Err("argument \"query_vector\" must not be empty".to_string());
    }
    let mut parts = Vec::with_capacity(arr.len());
    for (idx, val) in arr.iter().enumerate() {
        let Some(num) = val.as_f64() else {
            return Err(format!("argument \"query_vector[{idx}]\" must be a finite number"));
        };
        if !num.is_finite() {
            return Err(format!("argument \"query_vector[{idx}]\" must be a finite number"));
        }
        parts.push(num.to_string());
    }
    Ok(format!("'[{}]'", parts.join(",")))
}

fn opt_u64(args: &Map<String, Value>, key: &str, default: u64, min: u64, max: u64) -> Result<u64, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => {
            let Some(n) = v.as_u64() else {
                return Err(format!("argument \"{key}\" must be an integer between {min} and {max}"));
            };
            if n < min || n > max {
                return Err(format!("argument \"{key}\" must be between {min} and {max}"));
            }
            Ok(n)
        }
    }
}

fn call_vector_search(
    db: &Database,
    default_branch: &str,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let table_raw = req_str(args, "table")?;
    let (schema_opt, raw_tbl, qtable) = validate_table_name(table_raw)?;
    let vec_col_raw = req_str(args, "vector_column")?;
    let qvec_col = validate_simple_ident(vec_col_raw, "vector_column")?;
    let vec_lit = format_vector_literal(args)?;
    let limit = opt_u64(args, "limit", 10, 1, 1000)?;
    let metric = opt_str(args, "metric")?.unwrap_or("cosine");
    let op = match metric {
        "l2" => "<->",
        "cosine" => "<=>",
        "ip" => "<#>",
        "l1" => "<+>",
        other => return Err(format!("unsupported metric \"{other}\": expected l2, cosine, ip, or l1")),
    };
    let iterative_scan = opt_str(args, "iterative_scan")?;
    if let Some(mode) = iterative_scan {
        if !matches!(mode, "off" | "relaxed_order" | "strict_order") {
            return Err(format!(
                "unsupported iterative_scan \"{mode}\": expected off, relaxed_order, or strict_order"
            ));
        }
    }
    let filter = opt_str(args, "filter")?.map(str::trim).filter(|s| !s.is_empty());
    if let Some(pred) = filter {
        if let Err(err) = validate_read_only_filter(pred) {
            return Ok(tool_err(pg_error_value(&err)));
        }
    }
    let text_col_opt = opt_str(args, "text_column")?;
    let text_query_opt = opt_str(args, "text_query")?;
    let hybrid = match (text_col_opt, text_query_opt) {
        (None, None) => None,
        (Some(col), Some(q)) => {
            let qcol = validate_simple_ident(col, "text_column")?;
            let qtrim = q.trim();
            if qtrim.is_empty() {
                return Err("argument \"text_query\" must not be empty".to_string());
            }
            Some((col.to_string(), qcol, qtrim.to_string()))
        }
        _ => {
            return Err("arguments \"text_column\" and \"text_query\" must be provided together".to_string());
        }
    };
    let branch = opt_str(args, "branch")?.unwrap_or(default_branch);

    // Always execute vector searches on a read-only session.
    let mut session = match open_session(db, branch, true) {
        Ok(s) => s,
        Err(err_val) => return Ok(err_val),
    };
    if let Some(mode) = iterative_scan {
        let out = session.simple_query_raw(&format!("SET hnsw.iterative_scan = {mode}"));
        if let Some(err) = out.error {
            session.close();
            return Ok(tool_err(pg_error_value(&err)));
        }
    }

    let where_clause = match filter {
        Some(pred) => format!("WHERE ({pred})"),
        None => String::new(),
    };

    let sql = match &hybrid {
        None => {
            format!(
                "SELECT t.*, (t.{qvec_col} {op} {vec_lit}::vector) AS distance \
                 FROM {qtable} t \
                 {where_clause} \
                 ORDER BY t.{qvec_col} {op} {vec_lit}::vector \
                 LIMIT {limit}"
            )
        }
        Some((raw_text_col, qtext_col, text_query)) => {
            // Check whether text_column is already a tsvector or plain text.
            let ns_pred = match &schema_opt {
                Some(s) => format!("n.nspname = {}", sql_quote_literal(s)),
                None => "pg_catalog.pg_table_is_visible(c.oid)".to_string(),
            };
            let type_sql = format!(
                "SELECT format_type(a.atttypid, a.atttypmod) \
                 FROM pg_catalog.pg_attribute a \
                 JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 WHERE {ns_pred} AND c.relname = {} AND a.attname = {} AND a.attnum > 0 AND NOT a.attisdropped",
                sql_quote_literal(&raw_tbl),
                sql_quote_literal(raw_text_col),
            );
            let mut is_tsvector = false;
            let type_out = session.simple_query_raw(&type_sql);
            if let Some(err) = type_out.error {
                session.close();
                return Ok(tool_err(pg_error_value(&err)));
            }
            for stmt in &type_out.statements {
                if let StatementResult::Rows { columns, rows, .. } = &stmt.result {
                    if let (Some(col), Some(row)) = (columns.first(), rows.first()) {
                        if let Some(val) = row.first() {
                            is_tsvector = text_col(&session, col, val) == "tsvector";
                        }
                    }
                }
            }
            let tsv_expr = if is_tsvector {
                format!("t.{qtext_col}")
            } else {
                format!("to_tsvector('english', coalesce(t.{qtext_col}::text, ''))")
            };
            let cand_limit = (limit.saturating_mul(4)).max(40);
            let tsq = format!("plainto_tsquery('english', {})", sql_quote_literal(text_query));
            format!(
                "WITH filtered AS (\
                    SELECT t.ctid AS _rid, {tsv_expr} AS _tsv, \
                           (t.{qvec_col} {op} {vec_lit}::vector) AS _dist \
                    FROM {qtable} t \
                    {where_clause}\
                 ), \
                 stats AS (\
                    SELECT GREATEST(coalesce(avg(GREATEST(length(_tsv), 1)::float8), 1.0), 1.0) AS avgdl \
                    FROM filtered\
                 ), \
                 vec_ranked AS (\
                    SELECT _rid, _dist, \
                           (row_number() OVER (ORDER BY _dist ASC))::int AS rnk \
                    FROM filtered \
                    ORDER BY _dist ASC \
                    LIMIT {cand_limit}\
                 ), \
                 bm25_scored AS (\
                    SELECT f._rid, \
                           bm25_score(f._tsv, {tsq}, GREATEST(length(f._tsv), 1), s.avgdl) AS _bm25 \
                    FROM filtered f CROSS JOIN stats s \
                    WHERE bm25_score(f._tsv, {tsq}, GREATEST(length(f._tsv), 1), s.avgdl) > 0\
                 ), \
                 bm25_ranked AS (\
                    SELECT _rid, _bm25, \
                           (row_number() OVER (ORDER BY _bm25 DESC))::int AS rnk \
                    FROM bm25_scored \
                    ORDER BY _bm25 DESC \
                    LIMIT {cand_limit}\
                 ), \
                 fused AS (\
                    SELECT coalesce(v._rid, b._rid) AS _rid, \
                           v._dist AS distance, \
                           coalesce(b._bm25, 0.0) AS bm25_score, \
                           rrf_score(v.rnk, b.rnk) AS rrf_score \
                    FROM vec_ranked v \
                    FULL OUTER JOIN bm25_ranked b ON b._rid = v._rid\
                 ) \
                 SELECT t.*, f.distance, f.bm25_score, f.rrf_score \
                 FROM fused f \
                 JOIN {qtable} t ON t.ctid = f._rid \
                 ORDER BY f.rrf_score DESC, f.distance ASC NULLS LAST \
                 LIMIT {limit}"
            )
        }
    };

    let output = session.simple_query_raw(&sql);
    if let Some(err) = output.error {
        session.close();
        return Ok(tool_err(pg_error_value(&err)));
    }
    let mut out_cols = Vec::new();
    let mut out_rows = Vec::new();
    if let Some(stmt) = output.statements.last() {
        if let StatementResult::Rows { columns, rows, .. } = &stmt.result {
            match rows_payload(&session, columns, rows) {
                Ok((cols, vals)) => {
                    out_cols = cols;
                    out_rows = vals;
                }
                Err(e) => {
                    session.close();
                    return Ok(tool_err(json!({ "error": e.message })));
                }
            }
        }
    }
    session.close();
    Ok(tool_ok(json!({
        "branch": branch,
        "table": table_raw,
        "vector_column": vec_col_raw,
        "metric": metric,
        "iterative_scan": iterative_scan,
        "hybrid": hybrid.is_some(),
        "limit": limit,
        "columns": out_cols,
        "rows": out_rows,
        "row_count": out_rows.len(),
        "sql": sql
    })))
}

static EPHEMERAL_BRANCH_SEQ: AtomicU64 = AtomicU64::new(1);

fn call_branch_ephemeral_query(
    db: &Database,
    default_branch: &str,
    read_only: bool,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let sql = req_str(args, "sql")?;
    let base_branch = opt_str(args, "from")?.unwrap_or(default_branch);
    let include_diff = match args.get("diff") {
        None | Some(Value::Null) => true,
        Some(v) => v.as_bool().ok_or_else(|| "argument \"diff\" must be a boolean".to_string())?,
    };
    if read_only {
        return Ok(tool_err(pg_error_value(&PgError::new(
            SqlState::READ_ONLY_SQL_TRANSACTION,
            "ephemeral branch query is not permitted in read-only mode",
        ))));
    }

    let seq = EPHEMERAL_BRANCH_SEQ.fetch_add(1, Ordering::Relaxed);
    let scratch = format!("__mcp_ephemeral_{}_{}", std::process::id(), seq);
    if let Err(err) = db.create_branch(&scratch, base_branch) {
        return Ok(tool_err(pg_error_value(&err)));
    }

    let mut query_error: Option<Value> = None;
    let mut statements = Vec::new();
    let mut last_cols: Vec<Value> = Vec::new();
    let mut last_rows: Vec<Value> = Vec::new();
    let mut last_tag: Option<String> = None;

    match open_session(db, &scratch, false) {
        Ok(mut session) => {
            let output = session.simple_query_raw(sql);
            if let Some(err) = output.error {
                query_error = Some(pg_error_value(&err));
            } else {
                for stmt in &output.statements {
                    for res in stmt.earlier.iter().chain(std::iter::once(&stmt.result)) {
                        match res {
                            StatementResult::Empty => {}
                            StatementResult::Command { tag } => {
                                last_tag = Some(tag.clone());
                                statements.push(json!({ "tag": tag }));
                            }
                            StatementResult::Rows { columns, rows, tag } => {
                                match rows_payload(&session, columns, rows) {
                                    Ok((cols, vals)) => {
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
                                    Err(e) => {
                                        query_error = Some(json!({ "error": e.message }));
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    if query_error.is_some() {
                        break;
                    }
                }
            }
            session.close();
        }
        Err(err_val) => {
            let _ = db.delete_branch(&scratch, true);
            return Ok(err_val);
        }
    }

    let diff_value = if include_diff && query_error.is_none() {
        match db.diff_branch(&scratch, &DiffBase::Branch(BranchRef::name(base_branch.to_string()))) {
            Ok(diff) => json!({
                "base_seq": diff.base_seq,
                "head_seq": diff.head_seq,
                "schema": diff.schema,
                "rendered": render_diff(&diff.schema)
            }),
            Err(err) => json!({ "error": err.message, "sqlstate": err.sqlstate.code() }),
        }
    } else {
        Value::Null
    };

    // Always delete the scratch branch before returning.
    let cleanup = db.delete_branch(&scratch, true);
    let (deleted, cleanup_error) = match cleanup {
        Ok(_) => (true, Value::Null),
        Err(err) => (false, pg_error_value(&err)),
    };

    if let Some(mut err_payload) = query_error {
        if let Some(obj) = err_payload.as_object_mut() {
            obj.insert("base_branch".into(), json!(base_branch));
            obj.insert("scratch_branch".into(), json!(scratch));
            obj.insert("deleted".into(), json!(deleted));
            if !cleanup_error.is_null() {
                obj.insert("cleanup_error".into(), cleanup_error);
            }
        }
        return Ok(tool_err(err_payload));
    }

    Ok(tool_ok(json!({
        "base_branch": base_branch,
        "scratch_branch": scratch,
        "deleted": deleted,
        "cleanup_error": cleanup_error,
        "tag": last_tag,
        "columns": last_cols,
        "rows": last_rows,
        "row_count": last_rows.len(),
        "statements": statements,
        "diff": diff_value
    })))
}

fn delete_and_purge_scratch(db: &Database, scratch: &str) {
    if let Ok(info) = db.delete_branch(scratch, true) {
        if let Some(id) = BranchId::parse(&info.id) {
            let _ = db.engine().branches().purge_deleted(&PurgeFilter::Id(id));
        }
    }
}

fn table_parent_name(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((parent, _)) => parent,
        None => name,
    }
}

fn call_migration_dry_run(
    db: &Database,
    default_branch: &str,
    read_only: bool,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let sql = req_str(args, "sql")?;
    let base_branch = opt_str(args, "branch")?.unwrap_or(default_branch);
    if read_only {
        return Ok(tool_err(pg_error_value(&PgError::new(
            SqlState::READ_ONLY_SQL_TRANSACTION,
            "migration dry run is not permitted in read-only mode",
        ))));
    }

    let seq = EPHEMERAL_BRANCH_SEQ.fetch_add(1, Ordering::Relaxed);
    let scratch = format!("__mcp_dryrun_{}_{}", std::process::id(), seq);
    if let Err(err) = db.create_branch(&scratch, base_branch) {
        return Ok(tool_err(pg_error_value(&err)));
    }

    let mut statements_executed = 0usize;
    let mut error_msg: Option<String> = None;
    let mut sqlstate: Option<String> = None;

    match open_session(db, &scratch, false) {
        Ok(mut session) => {
            let output = session.simple_query_raw(sql);
            for stmt in &output.statements {
                for res in stmt.earlier.iter().chain(std::iter::once(&stmt.result)) {
                    if !matches!(res, StatementResult::Empty) {
                        statements_executed += 1;
                    }
                }
            }
            if let Some(err) = output.error {
                error_msg = Some(err.message.clone());
                sqlstate = Some(err.sqlstate.code().to_string());
            }
            session.close();
        }
        Err(err_val) => {
            delete_and_purge_scratch(db, &scratch);
            return Ok(err_val);
        }
    }

    let mut tables_added = Vec::new();
    let mut tables_removed = Vec::new();
    let mut modified_set = std::collections::BTreeSet::new();
    let mut diff_summary = String::new();

    if error_msg.is_none() {
        if let Ok(diff) = db.diff_branch(&scratch, &DiffBase::Branch(BranchRef::name(base_branch.to_string()))) {
            diff_summary = render_diff(&diff.schema);
            let mut added_set = std::collections::BTreeSet::new();
            let mut removed_set = std::collections::BTreeSet::new();
            for change in &diff.schema {
                if change.object_type == "table" {
                    match change.kind {
                        ChangeKind::Added => {
                            added_set.insert(change.name.clone());
                        }
                        ChangeKind::Removed => {
                            removed_set.insert(change.name.clone());
                        }
                        ChangeKind::Modified => {
                            modified_set.insert(change.name.clone());
                        }
                    }
                }
            }
            for change in &diff.schema {
                if matches!(change.object_type, "column" | "constraint") {
                    let tbl = table_parent_name(&change.name);
                    if !added_set.contains(tbl) && !removed_set.contains(tbl) {
                        modified_set.insert(tbl.to_string());
                    }
                }
            }
            tables_added = added_set.into_iter().collect();
            tables_removed = removed_set.into_iter().collect();
        }
    }

    // Unconditionally remove the ephemeral branch (even on SQL error).
    delete_and_purge_scratch(db, &scratch);

    let tables_modified: Vec<String> = modified_set.into_iter().collect();
    let ok = error_msg.is_none();
    let mut payload = json!({
        "ok": ok,
        "statements_executed": statements_executed,
        "tables_added": tables_added,
        "tables_removed": tables_removed,
        "tables_modified": tables_modified,
        "diff_summary": diff_summary
    });
    if let (Some(err), Some(obj)) = (error_msg, payload.as_object_mut()) {
        obj.insert("error".into(), json!(err));
        if let Some(code) = sqlstate {
            obj.insert("sqlstate".into(), json!(code));
        }
    }
    Ok(tool_ok(payload))
}

fn default_undo_backup_name(branch: &str) -> String {
    let suffix = format!(
        "-undo-{}-{}",
        crate::humanize::now_unix_ms(),
        EPHEMERAL_BRANCH_SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let max_prefix = pgarbor_branches::name::MAX_NAME_LEN.saturating_sub(suffix.len());
    let mut prefix = branch.to_string();
    if prefix.len() > max_prefix {
        prefix.truncate(max_prefix);
        prefix = prefix.trim_end_matches(['-', '/']).to_string();
    }
    if prefix.is_empty() {
        format!("undo-{}-{}", crate::humanize::now_unix_ms(), EPHEMERAL_BRANCH_SEQ.fetch_add(1, Ordering::Relaxed))
    } else {
        format!("{prefix}{suffix}")
    }
}

fn call_branch_undo(
    db: &Database,
    read_only: bool,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let branch = req_str(args, "branch")?;
    let to_opt = opt_str(args, "to")?;
    let undo_backup = opt_str(args, "undo_backup")?;
    if read_only {
        return Ok(tool_err(pg_error_value(&PgError::new(
            SqlState::READ_ONLY_SQL_TRANSACTION,
            "branch undo is not permitted in read-only mode",
        ))));
    }

    let mgr = db.engine().branches();
    let rec = match mgr.get(&BranchRef::name(branch)) {
        Ok(r) => r,
        Err(err) => return Ok(tool_err(pg_error_value(&err))),
    };
    let backup_name = undo_backup
        .map(str::to_string)
        .unwrap_or_else(|| default_undo_backup_name(branch));

    let outcome = match to_opt {
        Some(target_str) => {
            if let Ok(at_target) = AtTarget::parse(target_str) {
                mgr.reset_at(&BranchRef::name(branch), &at_target, &backup_name, false)
                    .map(|(report, undo)| (target_str.to_string(), report, undo))
            } else if rec.snapshot(target_str).is_some() {
                mgr.reset_with_undo(
                    &BranchRef::name(branch),
                    &ResetTarget::Snapshot(target_str.to_string()),
                    &backup_name,
                    false,
                )
                .map(|(report, undo)| (target_str.to_string(), report, undo))
            } else if mgr.get(&BranchRef::name(target_str)).is_ok() {
                mgr.reset_with_undo(
                    &BranchRef::name(branch),
                    &ResetTarget::Branch(BranchRef::name(target_str)),
                    &backup_name,
                    false,
                )
                .map(|(report, undo)| (target_str.to_string(), report, undo))
            } else {
                Err(PgError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!(
                        "undo target \"{target_str}\" is not a valid timestamp/LSN, snapshot on \"{branch}\", or active branch"
                    ),
                ))
            }
        }
        None => {
            let points = match mgr.history_points(&BranchRef::name(branch)) {
                Ok(p) => p,
                Err(err) => return Ok(tool_err(pg_error_value(&err))),
            };
            let Some(prior) = points.iter().rfind(|p| p.commit_seq < rec.head_seq) else {
                return Ok(tool_err(pg_error_value(
                    &PgError::new(
                        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                        format!("branch \"{branch}\" has no prior commit, snapshot, or fork point to undo to"),
                    )
                    .with_hint("Pass \"to\" or create a snapshot before making changes."),
                )));
            };
            let at_target = AtTarget::Lsn(prior.lsn);
            let label = AtTarget::format_lsn(prior.lsn);
            mgr.reset_at(&BranchRef::name(branch), &at_target, &backup_name, false)
                .map(|(report, undo)| (label, report, undo))
        }
    };

    match outcome {
        Ok((restored_to, report, undo_rec)) => Ok(tool_ok(json!({
            "branch": report.branch.name,
            "restored_to": restored_to,
            "backup_branch": undo_rec.name,
            "backup_branch_id": undo_rec.id.to_hyphenated(),
            "head_seq": report.branch.head_seq.0
        }))),
        Err(err) => Ok(tool_err(pg_error_value(&err))),
    }
}

fn call_branch_delete(
    db: &Database,
    read_only: bool,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let branch = req_str(args, "branch")?;
    if read_only {
        return Ok(tool_err(pg_error_value(&PgError::new(
            SqlState::READ_ONLY_SQL_TRANSACTION,
            "branch deletion is not permitted in read-only mode",
        ))));
    }

    let mgr = db.engine().branches();
    let rec = match mgr.get(&BranchRef::name(branch)) {
        Ok(r) => r,
        Err(err) => return Ok(tool_err(pg_error_value(&err))),
    };
    if let Ok(Some(def)) = mgr.default_branch() {
        if def.id == rec.id {
            return Ok(tool_err(pg_error_value(&pgarbor_branches::error::cannot_delete_default(branch))));
        }
    }
    if mgr.is_protected(&rec.id).unwrap_or(false) {
        return Ok(tool_err(pg_error_value(
            &PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("cannot delete protected branch \"{branch}\""),
            )
            .with_hint(format!("Unprotect it first with: pgarbor branch unprotect {branch}.")),
        )));
    }
    match db.delete_branch(branch, false) {
        Ok(info) => Ok(tool_ok(json!({
            "branch": info.name,
            "id": info.id,
            "deleted": true,
            "retained": true
        }))),
        Err(err) => Ok(tool_err(pg_error_value(&err))),
    }
}

fn call_branch_status(db: &Database, args: &Map<String, Value>) -> Result<Value, String> {
    let target = opt_str(args, "branch")?;
    let branches = match db.list_branches(false) {
        Ok(b) => b,
        Err(err) => return Ok(tool_err(pg_error_value(&err))),
    };
    let mgr = db.engine().branches();
    let spaces = mgr.space().ok().map(|(s, _)| s);

    let build_status = |info: &pgarbor::BranchInfo| -> Value {
        let bid = BranchId::parse(&info.id);
        let protected = bid
            .as_ref()
            .and_then(|id| mgr.is_protected(id).ok())
            .unwrap_or(info.is_default);
        let dx = bid.as_ref().and_then(|id| mgr.dx_meta(id).ok());
        let pages = bid.as_ref().and_then(|id| {
            spaces.as_ref().and_then(|all| {
                all.iter().find(|s| &s.id == id).map(|s| {
                    json!({
                        "pages": s.pages,
                        "exclusive_pages": s.exclusive_pages,
                        "bytes": s.bytes,
                        "exclusive_bytes": s.exclusive_bytes
                    })
                })
            })
        });
        let diff_summary = match db.diff_branch(&info.name, &DiffBase::ForkPoint) {
            Ok(d) => json!({
                "has_fork_point": true,
                "base_seq": d.base_seq,
                "head_seq": d.head_seq,
                "change_count": d.schema.len(),
                "rendered": render_diff(&d.schema)
            }),
            Err(_) => json!({
                "has_fork_point": false,
                "change_count": 0,
                "rendered": ""
            }),
        };
        json!({
            "name": info.name,
            "id": info.id,
            "parent": info.parent,
            "is_default": info.is_default,
            "protected": protected,
            "head_seq": info.head_seq,
            "snapshots": info.snapshots,
            "created_unix_ms": info.created_unix_ms,
            "updated_unix_ms": info.updated_unix_ms,
            "expires_unix_ms": dx.as_ref().and_then(|m| m.expires_unix_ms),
            "ephemeral": dx.as_ref().is_some_and(|m| m.ephemeral),
            "from_past": dx.as_ref().is_some_and(|m| m.from_past),
            "last_connected_unix_ms": dx.as_ref().and_then(|m| m.last_connected_unix_ms),
            "port": dx.as_ref().and_then(|m| m.port),
            "pages": pages,
            "diff_summary": diff_summary
        })
    };

    if let Some(name) = target {
        let Some(info) = branches.iter().find(|b| b.name == name) else {
            return Ok(tool_err(pg_error_value(&pgarbor_branches::error::branch_not_found(name))));
        };
        return Ok(tool_ok(build_status(info)));
    }

    let items: Vec<Value> = branches.iter().map(build_status).collect();
    Ok(tool_ok(json!({ "branches": items })))
}
