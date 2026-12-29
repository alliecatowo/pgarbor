//! `pgarbor mcp`: pure synchronous stdio JSON-RPC 2.0 server implementing the Model Context
//! Protocol (MCP 2025-11-25) for AI coding agents.
//!
//! Supports protocol negotiation across `["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"]`,
//! tool annotations, hybrid protected-branch safety with automatic pre-mutation safety snapshots,
//! optional JSONL audit logging, `--setup` client config generation, MCP resources & templates,
//! and MCP prompts.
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
//! Zero async runtime, zero new dependencies.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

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

const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &[
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
];
const DEFAULT_PROTOCOL_VERSION: &str = "2025-11-25";
const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const RESOURCE_NOT_FOUND: i64 = -32002;

/// Runtime configuration for the MCP server.
#[derive(Debug, Clone)]
pub struct McpConfig {
    pub default_branch: String,
    pub read_only: bool,
    pub allow_protected_writes: bool,
    pub protected_branches: BTreeSet<String>,
    pub audit_log: Option<PathBuf>,
}

impl McpConfig {
    pub fn new(default_branch: impl Into<String>, read_only: bool) -> Self {
        Self {
            default_branch: default_branch.into(),
            read_only,
            allow_protected_writes: false,
            protected_branches: BTreeSet::new(),
            audit_log: None,
        }
    }
}

pub fn run(ctx: &mut Ctx, args: &McpArgs) -> CliResult<Exit> {
    if let Some(client) = args.setup.as_deref() {
        return run_setup(ctx, args, client);
    }
    if args.create && args.read_only {
        return Err(CliError::usage("--create and --read-only cannot be used together"));
    }
    let mut audit_file = match args.audit_log.as_deref() {
        Some(path) => Some(open_audit_log(path)?),
        None => None,
    };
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
    let config = McpConfig {
        default_branch,
        read_only: args.read_only,
        allow_protected_writes: args.allow_protected_writes,
        protected_branches: args.protect.iter().cloned().collect(),
        audit_log: args.audit_log.clone(),
    };

    let stdin = io::stdin();
    let stdout = io::stdout();
    let res = serve_io_with_audit(&db, &config, stdin.lock(), stdout.lock(), audit_file.as_mut());
    let close_res = db.close().map_err(CliError::from);
    res?;
    close_res?;
    Ok(Exit::OK)
}

fn open_audit_log(path: &Path) -> CliResult<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    opts.open(path)
        .map_err(|e| CliError::io(&format!("could not open MCP audit log \"{}\"", path.display()), &e))
}

fn append_audit_entry(
    audit_file: &mut File,
    tool: &str,
    branch: Option<&str>,
    is_protected: bool,
    undo_snapshot: Option<&str>,
    duration_ms: u64,
    is_error: bool,
) {
    let record = json!({
        "timestamp_ms": crate::humanize::now_unix_ms(),
        "tool": tool,
        "branch": branch,
        "is_protected": is_protected,
        "undo_snapshot": undo_snapshot,
        "duration_ms": duration_ms,
        "is_error": is_error
    });
    if let Ok(line) = serde_json::to_string(&record) {
        let _ = writeln!(audit_file, "{line}");
        let _ = audit_file.flush();
    }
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
    reader: R,
    writer: W,
) -> CliResult<()> {
    let config = McpConfig::new(default_branch, read_only);
    serve_io_with_audit(db, &config, reader, writer, None)
}

const MAX_MCP_LINE_BYTES: usize = 16 * 1024 * 1024;

/// Read a single newline-delimited request without exceeding `max_bytes`.
/// Returns `Ok(None)` on EOF, `Ok(Some(true))` for a normal line, or `Ok(Some(false))`
/// when the line exceeded `max_bytes` (the remainder of the oversized line is drained).
fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    buf: &mut String,
    max_bytes: usize,
) -> io::Result<Option<bool>> {
    use std::io::Read as _;
    buf.clear();
    let limit = max_bytes.saturating_add(1) as u64;
    let n = reader.take(limit).read_line(buf)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > max_bytes && !buf.ends_with('\n') {
        // Discard the rest of the oversized line without buffering it.
        loop {
            let chunk = reader.fill_buf()?;
            if chunk.is_empty() {
                break;
            }
            if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
                reader.consume(pos + 1);
                break;
            }
            let len = chunk.len();
            reader.consume(len);
        }
        buf.clear();
        return Ok(Some(false));
    }
    Ok(Some(true))
}

/// Serve line-delimited JSON-RPC 2.0 MCP requests with full [`McpConfig`] and optional audit log.
pub fn serve_io_with_audit<R: BufRead, W: Write>(
    db: &Database,
    config: &McpConfig,
    mut reader: R,
    mut writer: W,
    mut audit_file: Option<&mut File>,
) -> CliResult<()> {
    let mut line = String::new();
    loop {
        match read_bounded_line(&mut reader, &mut line, MAX_MCP_LINE_BYTES)
            .map_err(|e| CliError::io("could not read MCP request from stdin", &e))?
        {
            None => break,
            Some(false) => {
                let err_resp = rpc_error(
                    Value::Null,
                    INVALID_REQUEST,
                    format!("MCP request line exceeds maximum size of {MAX_MCP_LINE_BYTES} bytes"),
                );
                let encoded = serde_json::to_string(&err_resp)
                    .map_err(|e| CliError::internal(format!("JSON serialization failed: {e}")))?;
                writeln!(writer, "{encoded}")
                    .map_err(|e| CliError::io("could not write MCP response to stdout", &e))?;
                writer
                    .flush()
                    .map_err(|e| CliError::io("could not flush MCP response to stdout", &e))?;
                continue;
            }
            Some(true) => {}
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(response) = handle_line_with_audit(db, config, trimmed, audit_file.as_deref_mut()) {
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
    let config = McpConfig::new(default_branch, read_only);
    handle_line_with_audit(db, &config, line, None)
}

/// Process a single JSON-RPC 2.0 message line with [`McpConfig`] and optional audit log sink.
pub fn handle_line_with_audit(
    db: &Database,
    config: &McpConfig,
    line: &str,
    audit_file: Option<&mut File>,
) -> Option<Value> {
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
            let negotiated = params
                .and_then(Value::as_object)
                .and_then(|p| p.get("protocolVersion"))
                .and_then(Value::as_str)
                .filter(|v| SUPPORTED_PROTOCOL_VERSIONS.contains(v))
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);
            Some(rpc_ok(
                req_id,
                json!({
                    "protocolVersion": negotiated,
                    "capabilities": {
                        "tools": {},
                        "resources": {
                            "subscribe": false,
                            "listChanged": false
                        },
                        "prompts": {
                            "listChanged": false
                        }
                    },
                    "serverInfo": {
                        "name": "pgarbor-mcp",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }),
            ))
        }
        "notifications/initialized" | "notifications/cancelled" => None,
        "ping" => Some(rpc_ok(req_id, json!({}))),
        "tools/list" => Some(rpc_ok(req_id, json!({ "tools": tool_definitions() }))),
        "tools/call" => Some(handle_tool_call(db, config, req_id, params, audit_file)),
        "resources/list" => Some(rpc_ok(req_id, resource_list(config))),
        "resources/templates/list" => Some(rpc_ok(req_id, resource_templates_list())),
        "resources/read" => Some(handle_resource_read(db, config, req_id, params)),
        "prompts/list" => Some(rpc_ok(req_id, json!({ "prompts": prompt_definitions() }))),
        "prompts/get" => Some(handle_prompt_get(config, req_id, params)),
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

fn rpc_error_data(id: Value, code: i64, message: impl Into<String>, data: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
            "data": data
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
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": true,
                "idempotentHint": false,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sql": { "type": "string", "description": "SQL statement(s) to execute." },
                    "branch": { "type": "string", "description": "Optional target branch name." },
                    "confirm_protected": { "type": "boolean", "description": "Explicitly confirm a mutating SQL statement against a protected branch." }
                },
                "required": ["sql"]
            }
        },
        {
            "name": "pgarbor_schema",
            "description": "Inspect tables, views, indexes, and column types in a PGArbor branch.",
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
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
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sql": { "type": "string", "description": "SQL query to explain." },
                    "analyze": { "type": "boolean", "description": "Run EXPLAIN (ANALYZE) when true." },
                    "branch": { "type": "string", "description": "Optional target branch name." },
                    "confirm_protected": { "type": "boolean", "description": "Explicitly confirm EXPLAIN (ANALYZE) of mutating SQL against a protected branch." }
                },
                "required": ["sql"]
            }
        },
        {
            "name": "pgarbor_branch_list",
            "description": "List branches in the PGArbor database.",
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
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
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": false
            },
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
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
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
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": true,
                "idempotentHint": false,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Branch to reset." },
                    "to": { "type": "string", "description": "Source branch to reset to." },
                    "confirm_protected": { "type": "boolean", "description": "Explicitly confirm resetting a protected branch." }
                },
                "required": ["name", "to"]
            }
        },
        {
            "name": "pgarbor_vector_search",
            "description": "Run a read-only pgvector similarity search with optional WHERE filter, HNSW iterative scan mode, and hybrid BM25 + RRF lexical reranking.",
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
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
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": false
            },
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
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": false
            },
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
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": true,
                "idempotentHint": false,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "branch": { "type": "string", "description": "Branch to rewind." },
                    "to": { "type": "string", "description": "Optional timestamp (with offset), LSN, snapshot label, or branch name to rewind to." },
                    "undo_backup": { "type": "string", "description": "Optional name for the safety backup branch storing the previous head." },
                    "confirm_protected": { "type": "boolean", "description": "Explicitly confirm rewinding a protected branch." }
                },
                "required": ["branch"]
            }
        },
        {
            "name": "pgarbor_branch_delete",
            "description": "Delete a non-default, non-protected branch cleanly (respects --read-only).",
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": true,
                "idempotentHint": false,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "branch": { "type": "string", "description": "Name of the branch to delete." },
                    "confirm_protected": { "type": "boolean", "description": "Explicitly confirm deleting a non-default protected branch." }
                },
                "required": ["branch"]
            }
        },
        {
            "name": "pgarbor_branch_status",
            "description": "Return rich status for one or all branches (head commit seq, parent, default/protected flags, expiry, page and diff summary).",
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "branch": { "type": "string", "description": "Optional branch name; omit to return status for all active branches." }
                }
            }
        }
    ])
}

fn tool_audit_branch<'a>(name: &str, args: &'a Map<String, Value>, default_branch: &'a str) -> Option<&'a str> {
    match name {
        "pgarbor_query" | "pgarbor_schema" | "pgarbor_explain" | "pgarbor_vector_search"
        | "pgarbor_migration_dry_run" => args
            .get("branch")
            .and_then(Value::as_str)
            .or(Some(default_branch)),
        "pgarbor_branch_ephemeral_query" => args
            .get("from")
            .and_then(Value::as_str)
            .or(Some(default_branch)),
        "pgarbor_branch_create" | "pgarbor_branch_reset" => {
            args.get("name").and_then(Value::as_str)
        }
        "pgarbor_branch_diff" => args.get("to").and_then(Value::as_str),
        "pgarbor_branch_undo" | "pgarbor_branch_delete" | "pgarbor_branch_status" => {
            args.get("branch").and_then(Value::as_str)
        }
        _ => None,
    }
}

fn extract_tool_outcome_meta(tool_result: &Value) -> (bool, Option<String>) {
    let is_error = tool_result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let undo_snapshot = tool_result
        .get("content")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|item| item.get("text"))
        .and_then(Value::as_str)
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .and_then(|payload| {
            payload
                .get("undo_snapshot")
                .and_then(Value::as_str)
                .map(str::to_string)
        });
    (is_error, undo_snapshot)
}

fn handle_tool_call(
    db: &Database,
    config: &McpConfig,
    req_id: Value,
    params: Option<&Value>,
    audit_file: Option<&mut File>,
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

    let started = Instant::now();
    let audit_branch = tool_audit_branch(name, args, &config.default_branch);
    let is_protected = audit_branch.is_some_and(|b| branch_is_protected(db, config, b));

    let result = match name {
        "pgarbor_query" => call_query(db, config, args),
        "pgarbor_schema" => call_schema(db, &config.default_branch, config.read_only, args),
        "pgarbor_explain" => call_explain(db, config, args),
        "pgarbor_branch_list" => call_branch_list(db, args),
        "pgarbor_branch_create" => call_branch_create(db, &config.default_branch, config.read_only, args),
        "pgarbor_branch_diff" => call_branch_diff(db, args),
        "pgarbor_branch_reset" => call_branch_reset(db, config, args),
        "pgarbor_vector_search" => call_vector_search(db, &config.default_branch, args),
        "pgarbor_branch_ephemeral_query" => {
            call_branch_ephemeral_query(db, &config.default_branch, config.read_only, args)
        }
        "pgarbor_migration_dry_run" => {
            call_migration_dry_run(db, &config.default_branch, config.read_only, args)
        }
        "pgarbor_branch_undo" => call_branch_undo(db, config, args),
        "pgarbor_branch_delete" => call_branch_delete(db, config, args),
        "pgarbor_branch_status" => call_branch_status(db, config, args),
        _ => {
            return rpc_error(req_id, INVALID_PARAMS, format!("unknown tool: {name}"));
        }
    };

    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match result {
        Ok(val) => {
            if let Some(file) = audit_file {
                let (is_error, undo_snapshot) = extract_tool_outcome_meta(&val);
                append_audit_entry(
                    file,
                    name,
                    audit_branch,
                    is_protected,
                    undo_snapshot.as_deref(),
                    duration_ms,
                    is_error,
                );
            }
            rpc_ok(req_id, val)
        }
        Err(msg) => {
            if let Some(file) = audit_file {
                append_audit_entry(file, name, audit_branch, is_protected, None, duration_ms, true);
            }
            rpc_error(req_id, INVALID_PARAMS, msg)
        }
    }
}

fn branch_is_protected(db: &Database, config: &McpConfig, branch_name: &str) -> bool {
    if config.protected_branches.contains(branch_name) {
        return true;
    }
    let mgr = db.engine().branches();
    let Ok(rec) = mgr.get(&BranchRef::name(branch_name)) else {
        return false;
    };
    let is_default = mgr
        .default_branch()
        .ok()
        .flatten()
        .is_some_and(|d| d.id == rec.id);
    is_default || mgr.is_protected(&rec.id).unwrap_or(false)
}

fn protected_branch_error(branch: &str, tool: &str) -> Value {
    tool_err(json!({
        "error": format!("branch \"{branch}\" is protected; direct {tool} mutation refused"),
        "sqlstate": SqlState::READ_ONLY_SQL_TRANSACTION.code(),
        "protected": true,
        "branch": branch,
        "hint": "Use pgarbor_branch_create to work on a separate branch, pgarbor_migration_dry_run to preview SQL/DDL, or pass \"confirm_protected\": true (or start with --allow-protected-writes)."
    }))
}

fn next_safety_snapshot_label(db: &Database, branch: &str, allow_reuse: bool) -> Result<Option<(String, bool)>, PgError> {
    let mgr = db.engine().branches();
    let rec = match mgr.get(&BranchRef::name(branch)) {
        Ok(r) => r,
        Err(e) if e.sqlstate == SqlState::UNDEFINED_OBJECT => return Ok(None),
        Err(e) => return Err(e),
    };
    let base = format!("mcp-before-{}", rec.head_seq.0);
    if let Some(existing) = rec.snapshot(&base) {
        if allow_reuse && existing.root == rec.data_root {
            return Ok(Some((base, false)));
        }
        let mut suffix = 1u64;
        loop {
            let candidate = format!("{base}-{suffix}");
            if let Some(existing_n) = rec.snapshot(&candidate) {
                if allow_reuse && existing_n.root == rec.data_root {
                    return Ok(Some((candidate, false)));
                }
                suffix = suffix.saturating_add(1);
                continue;
            }
            return Ok(Some((candidate, true)));
        }
    }
    Ok(Some((base, true)))
}

fn create_safety_snapshot(db: &Database, branch: &str, allow_reuse: bool) -> Result<Option<String>, PgError> {
    let Some((label, needs_create)) = next_safety_snapshot_label(db, branch, allow_reuse)? else {
        return Ok(None);
    };
    if needs_create {
        db.create_snapshot(branch, &label)?;
    }
    Ok(Some(label))
}

const FORBIDDEN_READ_ONLY_TOKENS: &[&str] = &[
    "insert", "update", "delete", "merge", "drop", "create", "alter", "truncate", "copy",
    "grant", "revoke", "do", "call", "set", "reset", "vacuum", "analyze", "reindex",
    "lock", "into", "commit", "rollback", "begin", "savepoint", "prepare", "execute",
    "deallocate", "discard", "load", "listen", "notify", "unlisten", "cluster",
    "checkpoint", "refresh", "reassign", "abort",
    // Mutating / side-effecting SQL functions callable from SELECT / WHERE.
    "set_config", "pgarbor_delete_branch", "pgarbor_reset_branch", "pgarbor_rename_branch",
    "pgarbor_create_branch", "nextval", "setval", "lo_unlink",
    "pg_create_logical_replication_slot", "pg_terminate_backend",
];

/// Conservative single-statement checker sharing the same lexer rules as [`is_read_only_sql`].
/// Allows an optional trailing semicolon followed only by whitespace/comments.
fn is_single_statement_sql(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut i = 0usize;
    let mut saw_semi = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if depth != 0 {
                return false;
            }
            continue;
        }
        if saw_semi {
            return false;
        }
        if b == b';' {
            saw_semi = true;
            i += 1;
            continue;
        }
        if (b == b'E' || b == b'e') && bytes.get(i + 1) == Some(&b'\'') {
            i += 2;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = i.saturating_add(2);
                } else if bytes[i] == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                    } else {
                        i += 1;
                        closed = true;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            if !closed {
                return false;
            }
            continue;
        }
        if b == b'\'' || b == b'"' {
            let quote = b;
            i += 1;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == quote {
                    if bytes.get(i + 1) == Some(&quote) {
                        i += 2;
                    } else {
                        i += 1;
                        closed = true;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            if !closed {
                return false;
            }
            continue;
        }
        if b == b'$' {
            let mut end = i + 1;
            let valid_start = end < bytes.len()
                && (bytes[end] == b'$' || bytes[end].is_ascii_alphabetic() || bytes[end] == b'_');
            if valid_start {
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_')
                {
                    end += 1;
                }
                if end < bytes.len() && bytes[end] == b'$' {
                    let delim = &bytes[i..=end];
                    let mut search = end + 1;
                    let mut found = None;
                    while search + delim.len() <= bytes.len() {
                        if &bytes[search..search + delim.len()] == delim {
                            found = Some(search + delim.len());
                            break;
                        }
                        search += 1;
                    }
                    let Some(next_i) = found else {
                        return false;
                    };
                    i = next_i;
                    continue;
                }
            }
            i += 1;
            continue;
        }
        i += 1;
    }
    true
}

/// Conservative SQL read-only classifier handling line comments, nested block comments,
/// single-quoted strings (`''` and `E'...'` escapes), double-quoted identifiers, and `$tag$...$tag$`
/// dollar-quoted strings. Returns `false` if any statement may mutate data, schema, or session state.
pub fn is_read_only_sql(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut i = 0usize;
    let mut stmt_tokens: Vec<String> = Vec::new();

    let check_stmt = |tokens: &[String]| -> bool {
        if tokens.is_empty() {
            return true;
        }
        let first = tokens[0].as_str();
        if !matches!(first, "select" | "with" | "values" | "table" | "show" | "explain") {
            return false;
        }
        for (idx, tok) in tokens.iter().enumerate() {
            let s = tok.as_str();
            if FORBIDDEN_READ_ONLY_TOKENS.contains(&s) {
                return false;
            }
            if s == "share" {
                let prev = idx.checked_sub(1).and_then(|p| tokens.get(p)).map(String::as_str);
                if matches!(prev, Some("for" | "key")) {
                    return false;
                }
            }
        }
        true
    };

    while i < bytes.len() {
        let b = bytes[i];
        // Whitespace.
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comment `-- ...`.
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Nested block comment `/* ... */`.
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if depth != 0 {
                return false;
            }
            continue;
        }
        // Statement separator.
        if b == b';' {
            if !check_stmt(&stmt_tokens) {
                return false;
            }
            stmt_tokens.clear();
            i += 1;
            continue;
        }
        // Escape string literal `E'...'` / `e'...'`.
        if (b == b'E' || b == b'e') && bytes.get(i + 1) == Some(&b'\'') {
            i += 2;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = i.saturating_add(2);
                } else if bytes[i] == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                    } else {
                        i += 1;
                        closed = true;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            if !closed {
                return false;
            }
            continue;
        }
        // Single-quoted string literal `'...'`.
        if b == b'\'' {
            i += 1;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                    } else {
                        i += 1;
                        closed = true;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            if !closed {
                return false;
            }
            continue;
        }
        // Double-quoted identifier `"..."` (never treated as a SQL keyword).
        if b == b'"' {
            i += 1;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    if bytes.get(i + 1) == Some(&b'"') {
                        i += 2;
                    } else {
                        i += 1;
                        closed = true;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            if !closed {
                return false;
            }
            continue;
        }
        // Dollar-quoted string `$tag$...$tag$`.
        if b == b'$' {
            let mut end = i + 1;
            let valid_start = end < bytes.len()
                && (bytes[end] == b'$' || bytes[end].is_ascii_alphabetic() || bytes[end] == b'_');
            if valid_start {
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_')
                {
                    end += 1;
                }
                if end < bytes.len() && bytes[end] == b'$' {
                    let delim = &bytes[i..=end];
                    let mut search = end + 1;
                    let mut found = None;
                    while search + delim.len() <= bytes.len() {
                        if &bytes[search..search + delim.len()] == delim {
                            found = Some(search + delim.len());
                            break;
                        }
                        search += 1;
                    }
                    let Some(next_i) = found else {
                        return false;
                    };
                    i = next_i;
                    continue;
                }
            }
            i += 1;
            continue;
        }
        // Unquoted identifier / keyword.
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$')
            {
                i += 1;
            }
            let word = String::from_utf8_lossy(&bytes[start..i]).to_ascii_lowercase();
            stmt_tokens.push(word);
            continue;
        }
        // Skip parentheses/punctuation/digits (leading `(` before `SELECT` is fine).
        i += 1;
    }

    check_stmt(&stmt_tokens)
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
    config: &McpConfig,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let sql = req_str(args, "sql")?;
    let branch = opt_str(args, "branch")?.unwrap_or(&config.default_branch);
    let confirm_protected = opt_bool(args, "confirm_protected")?;
    let sql_ro = is_read_only_sql(sql);
    let is_protected = branch_is_protected(db, config, branch);

    if !config.read_only
        && !sql_ro
        && is_protected
        && !config.allow_protected_writes
        && !confirm_protected
    {
        return Ok(protected_branch_error(branch, "pgarbor_query"));
    }

    let undo_snapshot = if !config.read_only && !sql_ro {
        match create_safety_snapshot(db, branch, true) {
            Ok(label) => label,
            Err(err) => return Ok(tool_err(pg_error_value(&err))),
        }
    } else {
        None
    };

    let effective_read_only = config.read_only || (is_protected && sql_ro);
    let mut session = match open_session(db, branch, effective_read_only) {
        Ok(s) => s,
        Err(err_val) => return Ok(err_val),
    };

    let output = session.simple_query_raw(sql);
    if let Some(err) = output.error {
        session.close();
        let mut payload = pg_error_value(&err);
        if let (Some(label), Some(obj)) = (undo_snapshot.as_deref(), payload.as_object_mut()) {
            obj.insert("undo_snapshot".into(), json!(label));
        }
        return Ok(tool_err(payload));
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
    let mut payload = json!({
        "branch": branch,
        "tag": last_tag,
        "columns": last_cols,
        "rows": last_rows,
        "row_count": last_rows.len(),
        "statements": statements
    });
    if let (Some(label), Some(obj)) = (undo_snapshot.as_deref(), payload.as_object_mut()) {
        obj.insert("undo_snapshot".into(), json!(label));
    }
    Ok(tool_ok(payload))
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

fn inspect_schema(
    db: &Database,
    branch: &str,
    schema_filter: Option<&str>,
    read_only: bool,
) -> Result<Value, Value> {
    let mut session = open_session(db, branch, read_only)?;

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
        return Err(tool_err(pg_error_value(&err)));
    }
    let mut tables_map: BTreeMap<(String, String), Vec<Value>> = BTreeMap::new();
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
        return Err(tool_err(pg_error_value(&err)));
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
        return Err(tool_err(pg_error_value(&err)));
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
    Ok(json!({
        "branch": branch,
        "tables": tables,
        "views": views,
        "indexes": indexes
    }))
}

fn call_schema(
    db: &Database,
    default_branch: &str,
    read_only: bool,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let schema_filter = opt_str(args, "schema")?;
    let branch = opt_str(args, "branch")?.unwrap_or(default_branch);
    match inspect_schema(db, branch, schema_filter, read_only) {
        Ok(payload) => Ok(tool_ok(payload)),
        Err(err_val) => Ok(err_val),
    }
}

fn call_explain(
    db: &Database,
    config: &McpConfig,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let sql = req_str(args, "sql")?.trim();
    if sql.is_empty() {
        return Err("argument \"sql\" must not be empty".to_string());
    }
    let analyze = opt_bool(args, "analyze")?;
    let confirm_protected = opt_bool(args, "confirm_protected")?;
    let branch = opt_str(args, "branch")?.unwrap_or(&config.default_branch);
    if !is_single_statement_sql(sql) {
        return Ok(tool_err(pg_error_value(&PgError::new(
            SqlState::SYNTAX_ERROR,
            "pgarbor_explain accepts only a single SQL statement",
        ))));
    }
    let sql_ro = is_read_only_sql(sql);
    if !analyze && !sql_ro {
        return Ok(tool_err(pg_error_value(&PgError::new(
            SqlState::READ_ONLY_SQL_TRANSACTION,
            "pgarbor_explain with analyze=false only accepts read-only SQL",
        ))));
    }
    let mutates = analyze && !sql_ro;
    let is_protected = branch_is_protected(db, config, branch);

    if !config.read_only
        && mutates
        && is_protected
        && !config.allow_protected_writes
        && !confirm_protected
    {
        return Ok(protected_branch_error(branch, "pgarbor_explain"));
    }

    let undo_snapshot = if !config.read_only && mutates {
        match create_safety_snapshot(db, branch, true) {
            Ok(label) => label,
            Err(err) => return Ok(tool_err(pg_error_value(&err))),
        }
    } else {
        None
    };

    let effective_read_only = config.read_only || (is_protected && !mutates);
    let mut session = match open_session(db, branch, effective_read_only) {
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
        let mut payload = pg_error_value(&err);
        if let (Some(label), Some(obj)) = (undo_snapshot.as_deref(), payload.as_object_mut()) {
            obj.insert("undo_snapshot".into(), json!(label));
        }
        return Ok(tool_err(payload));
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
    let mut payload = json!({
        "branch": branch,
        "analyze": analyze,
        "plan": lines,
        "text": text
    });
    if let (Some(label), Some(obj)) = (undo_snapshot.as_deref(), payload.as_object_mut()) {
        obj.insert("undo_snapshot".into(), json!(label));
    }
    Ok(tool_ok(payload))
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
    config: &McpConfig,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let name = req_str(args, "name")?;
    let to = req_str(args, "to")?;
    let confirm_protected = opt_bool(args, "confirm_protected")?;
    if config.read_only {
        return Ok(tool_err(pg_error_value(&PgError::new(
            SqlState::READ_ONLY_SQL_TRANSACTION,
            "branch reset is not permitted in read-only mode",
        ))));
    }
    let is_protected = branch_is_protected(db, config, name);
    let allow_protected = config.allow_protected_writes || confirm_protected;
    if is_protected && !allow_protected {
        return Ok(protected_branch_error(name, "pgarbor_branch_reset"));
    }
    let undo_snapshot = match next_safety_snapshot_label(db, name, false) {
        Ok(Some((label, _))) => Some(label),
        Ok(None) => None,
        Err(err) => return Ok(tool_err(pg_error_value(&err))),
    };
    let target = ResetTarget::Branch(BranchRef::name(to.to_string()));
    match db.reset_branch_with_recovery(name, target, undo_snapshot.as_deref(), allow_protected) {
        Ok(info) => {
            let mut payload = json!({
                "name": info.name,
                "id": info.id,
                "head_seq": info.head_seq,
                "reset_to": to
            });
            if let (Some(label), Some(obj)) = (undo_snapshot.as_deref(), payload.as_object_mut()) {
                obj.insert("undo_snapshot".into(), json!(label));
            }
            Ok(tool_ok(payload))
        }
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
    let bytes = filter.as_bytes();
    let mut i = 0usize;
    let check_word = |word: &str| -> Result<(), PgError> {
        let lower = word.to_ascii_lowercase();
        if FORBIDDEN_READ_ONLY_TOKENS.contains(&lower.as_str()) {
            return Err(PgError::new(
                SqlState::READ_ONLY_SQL_TRANSACTION,
                format!("forbidden keyword \"{word}\" in read-only vector search filter"),
            ));
        }
        Ok(())
    };
    while i < bytes.len() {
        let b = bytes[i];
        // Escape string literal `E'...'` / `e'...'`.
        if (b == b'E' || b == b'e') && bytes.get(i + 1) == Some(&b'\'') {
            i += 2;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = i.saturating_add(2);
                } else if bytes[i] == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                    } else {
                        i += 1;
                        closed = true;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            if !closed {
                return Err(PgError::new(
                    SqlState::SYNTAX_ERROR,
                    "unterminated escape string literal in filter",
                ));
            }
            continue;
        }
        // Single-quoted string literal `'...'`.
        if b == b'\'' {
            i += 1;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                    } else {
                        i += 1;
                        closed = true;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            if !closed {
                return Err(PgError::new(
                    SqlState::SYNTAX_ERROR,
                    "unterminated string literal in filter",
                ));
            }
            continue;
        }
        // Double-quoted identifier `"..."`.
        if b == b'"' {
            i += 1;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    if bytes.get(i + 1) == Some(&b'"') {
                        i += 2;
                    } else {
                        i += 1;
                        closed = true;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            if !closed {
                return Err(PgError::new(
                    SqlState::SYNTAX_ERROR,
                    "unterminated quoted identifier in filter",
                ));
            }
            continue;
        }
        // Dollar-quoted string `$tag$...$tag$`.
        if b == b'$' {
            let mut end = i + 1;
            let valid_start = end < bytes.len()
                && (bytes[end] == b'$' || bytes[end].is_ascii_alphabetic() || bytes[end] == b'_');
            if valid_start {
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_')
                {
                    end += 1;
                }
                if end < bytes.len() && bytes[end] == b'$' {
                    let delim = &bytes[i..=end];
                    let mut search = end + 1;
                    let mut found = None;
                    while search + delim.len() <= bytes.len() {
                        if &bytes[search..search + delim.len()] == delim {
                            found = Some(search + delim.len());
                            break;
                        }
                        search += 1;
                    }
                    let Some(next_i) = found else {
                        return Err(PgError::new(
                            SqlState::SYNTAX_ERROR,
                            "unterminated dollar-quoted string in filter",
                        ));
                    };
                    i = next_i;
                    continue;
                }
            }
            i += 1;
            continue;
        }
        // Unquoted identifier / keyword.
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$')
            {
                i += 1;
            }
            check_word(&filter[start..i])?;
            continue;
        }
        i += 1;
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

    // Always delete and purge the scratch branch before returning.
    let (deleted, cleanup_error) = match delete_and_purge_scratch_result(db, &scratch) {
        Ok(()) => (true, Value::Null),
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

fn delete_and_purge_scratch_result(db: &Database, scratch: &str) -> Result<(), PgError> {
    let info = db.delete_branch(scratch, true)?;
    if let Some(id) = BranchId::parse(&info.id) {
        let _ = db.engine().branches().purge_deleted(&PurgeFilter::Id(id));
    }
    Ok(())
}

fn delete_and_purge_scratch(db: &Database, scratch: &str) {
    let _ = delete_and_purge_scratch_result(db, scratch);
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
    config: &McpConfig,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let branch = req_str(args, "branch")?;
    let to_opt = opt_str(args, "to")?;
    let undo_backup = opt_str(args, "undo_backup")?;
    let confirm_protected = opt_bool(args, "confirm_protected")?;
    if config.read_only {
        return Ok(tool_err(pg_error_value(&PgError::new(
            SqlState::READ_ONLY_SQL_TRANSACTION,
            "branch undo is not permitted in read-only mode",
        ))));
    }

    let is_protected = branch_is_protected(db, config, branch);
    let allow_protected = config.allow_protected_writes || confirm_protected;
    if is_protected && !allow_protected {
        return Ok(protected_branch_error(branch, "pgarbor_branch_undo"));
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
                mgr.reset_at(&BranchRef::name(branch), &at_target, &backup_name, allow_protected)
                    .map(|(report, undo)| (target_str.to_string(), report, undo))
            } else if rec.snapshot(target_str).is_some() {
                mgr.reset_with_undo(
                    &BranchRef::name(branch),
                    &ResetTarget::Snapshot(target_str.to_string()),
                    &backup_name,
                    allow_protected,
                )
                .map(|(report, undo)| (target_str.to_string(), report, undo))
            } else if mgr.get(&BranchRef::name(target_str)).is_ok() {
                mgr.reset_with_undo(
                    &BranchRef::name(branch),
                    &ResetTarget::Branch(BranchRef::name(target_str)),
                    &backup_name,
                    allow_protected,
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
            mgr.reset_at(&BranchRef::name(branch), &at_target, &backup_name, allow_protected)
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
    config: &McpConfig,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let branch = req_str(args, "branch")?;
    let confirm_protected = opt_bool(args, "confirm_protected")?;
    if config.read_only {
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
    let is_protected = branch_is_protected(db, config, branch);
    if is_protected && !config.allow_protected_writes && !confirm_protected {
        return Ok(protected_branch_error(branch, "pgarbor_branch_delete"));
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

fn collect_branch_statuses(db: &Database, config: &McpConfig) -> Result<Vec<Value>, PgError> {
    let branches = db.list_branches(false)?;
    let mgr = db.engine().branches();
    let spaces = mgr.space().ok().map(|(s, _)| s);
    let items = branches
        .iter()
        .map(|info| build_branch_status(db, config, &mgr, spaces.as_deref(), info))
        .collect();
    Ok(items)
}

fn build_branch_status(
    db: &Database,
    config: &McpConfig,
    mgr: &pgarbor_branches::BranchManager,
    spaces: Option<&[pgarbor_branches::space::BranchSpace]>,
    info: &pgarbor::BranchInfo,
) -> Value {
    let bid = BranchId::parse(&info.id);
    let db_protected = bid
        .as_ref()
        .and_then(|id| mgr.is_protected(id).ok())
        .unwrap_or(info.is_default);
    let protected = db_protected || info.is_default || config.protected_branches.contains(&info.name);
    let dx = bid.as_ref().and_then(|id| mgr.dx_meta(id).ok());
    let pages = bid.as_ref().and_then(|id| {
        spaces.and_then(|all| {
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
}

fn call_branch_status(
    db: &Database,
    config: &McpConfig,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let target = opt_str(args, "branch")?;
    let branches = match db.list_branches(false) {
        Ok(b) => b,
        Err(err) => return Ok(tool_err(pg_error_value(&err))),
    };
    let mgr = db.engine().branches();
    let spaces = mgr.space().ok().map(|(s, _)| s);

    if let Some(name) = target {
        let Some(info) = branches.iter().find(|b| b.name == name) else {
            return Ok(tool_err(pg_error_value(&pgarbor_branches::error::branch_not_found(name))));
        };
        return Ok(tool_ok(build_branch_status(db, config, &mgr, spaces.as_deref(), info)));
    }

    let items: Vec<Value> = branches
        .iter()
        .map(|info| build_branch_status(db, config, &mgr, spaces.as_deref(), info))
        .collect();
    Ok(tool_ok(json!({ "branches": items })))
}

// ---------------------------------------------------------------------------
// MCP Resources & Resource Templates
// ---------------------------------------------------------------------------

fn encode_uri_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn decode_uri_segment(s: &str) -> Result<String, String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let (Some(&h1), Some(&h2)) = (bytes.get(i + 1), bytes.get(i + 2)) else {
                return Err(format!("invalid percent-encoding in URI segment \"{s}\""));
            };
            let hex = [h1, h2];
            let hex_str = std::str::from_utf8(&hex)
                .map_err(|_| format!("invalid percent-encoding in URI segment \"{s}\""))?;
            let val = u8::from_str_radix(hex_str, 16)
                .map_err(|_| format!("invalid percent-encoding in URI segment \"{s}\""))?;
            out.push(val);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| format!("URI segment \"{s}\" is not valid UTF-8"))
}

fn resource_list(config: &McpConfig) -> Value {
    let schema_uri = format!("pgarbor://schema/{}", encode_uri_segment(&config.default_branch));
    json!({
        "resources": [
            {
                "uri": "pgarbor://status",
                "name": "Database Status",
                "description": "Default branch, protection policy, and status summary of all active branches.",
                "mimeType": "application/json"
            },
            {
                "uri": "pgarbor://branches",
                "name": "Branches",
                "description": "Active branches with head commit sequence, parent, default/protected flags, and snapshots.",
                "mimeType": "application/json"
            },
            {
                "uri": schema_uri,
                "name": format!("Schema ({})", config.default_branch),
                "description": "Tables, views, indexes, and column types for the default branch.",
                "mimeType": "application/json"
            }
        ]
    })
}

fn resource_templates_list() -> Value {
    json!({
        "resourceTemplates": [
            {
                "uriTemplate": "pgarbor://schema/{branch}",
                "name": "Branch Schema",
                "description": "Tables, views, indexes, and column types for a specific branch.",
                "mimeType": "application/json"
            },
            {
                "uriTemplate": "pgarbor://table/{branch}/{table}",
                "name": "Table Schema",
                "description": "Columns, indexes, and row count for a table or view (optionally schema.table) on a branch.",
                "mimeType": "application/json"
            },
            {
                "uriTemplate": "pgarbor://diff/{branch}",
                "name": "Branch Diff",
                "description": "Schema diff of a branch against its fork point.",
                "mimeType": "application/json"
            }
        ]
    })
}

fn resource_ok(uri: &str, payload: Value) -> Value {
    let text = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
    json!({
        "contents": [{
            "uri": uri,
            "mimeType": "application/json",
            "text": text
        }]
    })
}

fn handle_resource_read(
    db: &Database,
    config: &McpConfig,
    req_id: Value,
    params: Option<&Value>,
) -> Value {
    let Some(uri) = params
        .and_then(Value::as_object)
        .and_then(|p| p.get("uri"))
        .and_then(Value::as_str)
    else {
        return rpc_error(req_id, INVALID_PARAMS, "resources/read requires a string \"uri\"");
    };

    if uri == "pgarbor://status" {
        return match collect_branch_statuses(db, config) {
            Ok(branches) => {
                let cli_protected: Vec<&str> = config
                    .protected_branches
                    .iter()
                    .map(String::as_str)
                    .collect();
                rpc_ok(
                    req_id,
                    resource_ok(
                        uri,
                        json!({
                            "default_branch": config.default_branch,
                            "read_only": config.read_only,
                            "allow_protected_writes": config.allow_protected_writes,
                            "protected_branches_cli": cli_protected,
                            "branch_count": branches.len(),
                            "branches": branches
                        }),
                    ),
                )
            }
            Err(err) => rpc_error_data(req_id, RESOURCE_NOT_FOUND, err.message.clone(), json!({ "uri": uri })),
        };
    }

    if uri == "pgarbor://branches" {
        return match db.list_branches(false) {
            Ok(branches) => {
                let mgr = db.engine().branches();
                let items: Vec<Value> = branches
                    .into_iter()
                    .map(|b| {
                        let is_protected = branch_is_protected(db, config, &b.name);
                        let bid = BranchId::parse(&b.id);
                        let db_protected = bid
                            .as_ref()
                            .and_then(|id| mgr.is_protected(id).ok())
                            .unwrap_or(b.is_default);
                        json!({
                            "name": b.name,
                            "id": b.id,
                            "parent": b.parent,
                            "is_default": b.is_default,
                            "is_protected": db_protected,
                            "protected": is_protected,
                            "head_seq": b.head_seq,
                            "snapshots": b.snapshots,
                            "created_unix_ms": b.created_unix_ms,
                            "updated_unix_ms": b.updated_unix_ms
                        })
                    })
                    .collect();
                rpc_ok(
                    req_id,
                    resource_ok(
                        uri,
                        json!({
                            "default_branch": config.default_branch,
                            "branches": items
                        }),
                    ),
                )
            }
            Err(err) => rpc_error_data(req_id, RESOURCE_NOT_FOUND, err.message.clone(), json!({ "uri": uri })),
        };
    }

    if let Some(raw_branch) = uri.strip_prefix("pgarbor://schema/") {
        let branch = match decode_uri_segment(raw_branch) {
            Ok(b) => b,
            Err(msg) => return rpc_error(req_id, INVALID_PARAMS, msg),
        };
        if let Err(err) = pgarbor_branches::name::validate_branch_name(&branch) {
            return rpc_error(req_id, INVALID_PARAMS, err.message.clone());
        }
        if db.engine().branches().get(&BranchRef::name(&branch)).is_err() {
            return rpc_error_data(
                req_id,
                RESOURCE_NOT_FOUND,
                format!("branch \"{branch}\" not found"),
                json!({ "uri": uri }),
            );
        }
        return match inspect_schema(db, &branch, None, true) {
            Ok(payload) => rpc_ok(req_id, resource_ok(uri, payload)),
            Err(err_val) => rpc_error_data(
                req_id,
                RESOURCE_NOT_FOUND,
                format!("could not read schema for branch \"{branch}\""),
                json!({ "uri": uri, "detail": err_val }),
            ),
        };
    }

    if let Some(rest) = uri.strip_prefix("pgarbor://table/") {
        let Some((raw_branch, raw_table)) = rest.rsplit_once('/') else {
            return rpc_error(
                req_id,
                INVALID_PARAMS,
                "table resource URI must match pgarbor://table/{branch}/{table}",
            );
        };
        let branch = match decode_uri_segment(raw_branch) {
            Ok(b) => b,
            Err(msg) => return rpc_error(req_id, INVALID_PARAMS, msg),
        };
        let table = match decode_uri_segment(raw_table) {
            Ok(t) => t,
            Err(msg) => return rpc_error(req_id, INVALID_PARAMS, msg),
        };
        if let Err(err) = pgarbor_branches::name::validate_branch_name(&branch) {
            return rpc_error(req_id, INVALID_PARAMS, err.message.clone());
        }
        let (schema_opt, raw_tbl, _) = match validate_table_name(&table) {
            Ok(parts) => parts,
            Err(msg) => return rpc_error(req_id, INVALID_PARAMS, msg),
        };
        if db.engine().branches().get(&BranchRef::name(&branch)).is_err() {
            return rpc_error_data(
                req_id,
                RESOURCE_NOT_FOUND,
                format!("branch \"{branch}\" not found"),
                json!({ "uri": uri }),
            );
        }
        return match read_table_resource(db, &branch, schema_opt.as_deref(), &raw_tbl) {
            Ok(Some(payload)) => rpc_ok(req_id, resource_ok(uri, payload)),
            Ok(None) => rpc_error_data(
                req_id,
                RESOURCE_NOT_FOUND,
                format!("table \"{table}\" not found on branch \"{branch}\""),
                json!({ "uri": uri }),
            ),
            Err(msg) => rpc_error_data(req_id, RESOURCE_NOT_FOUND, msg, json!({ "uri": uri })),
        };
    }

    if let Some(raw_branch) = uri.strip_prefix("pgarbor://diff/") {
        let branch = match decode_uri_segment(raw_branch) {
            Ok(b) => b,
            Err(msg) => return rpc_error(req_id, INVALID_PARAMS, msg),
        };
        if let Err(err) = pgarbor_branches::name::validate_branch_name(&branch) {
            return rpc_error(req_id, INVALID_PARAMS, err.message.clone());
        }
        if db.engine().branches().get(&BranchRef::name(&branch)).is_err() {
            return rpc_error_data(
                req_id,
                RESOURCE_NOT_FOUND,
                format!("branch \"{branch}\" not found"),
                json!({ "uri": uri }),
            );
        }
        let payload = match db.diff_branch(&branch, &DiffBase::ForkPoint) {
            Ok(diff) => json!({
                "branch": diff.branch,
                "has_fork_point": true,
                "base_seq": diff.base_seq,
                "head_seq": diff.head_seq,
                "schema": diff.schema,
                "rendered": render_diff(&diff.schema)
            }),
            Err(_) => json!({
                "branch": branch,
                "has_fork_point": false,
                "schema": [],
                "rendered": ""
            }),
        };
        return rpc_ok(req_id, resource_ok(uri, payload));
    }

    rpc_error_data(
        req_id,
        RESOURCE_NOT_FOUND,
        format!("resource not found: {uri}"),
        json!({ "uri": uri }),
    )
}

fn read_table_resource(
    db: &Database,
    branch: &str,
    schema_opt: Option<&str>,
    table_name: &str,
) -> Result<Option<Value>, String> {
    let mut session = open_session(db, branch, true)
        .map_err(|_| format!("could not open read-only session on branch \"{branch}\""))?;
    let ns_pred = match schema_opt {
        Some(s) => format!("n.nspname = {}", sql_quote_literal(s)),
        None => "pg_catalog.pg_table_is_visible(c.oid)".to_string(),
    };
    let rel_sql = format!(
        "SELECT n.nspname, c.relname, c.relkind \
         FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE {ns_pred} AND c.relname = {} AND c.relkind IN ('r', 'p', 'v', 'm') \
         ORDER BY n.nspname \
         LIMIT 1",
        sql_quote_literal(table_name)
    );
    let rel_out = session.simple_query_raw(&rel_sql);
    if let Some(err) = rel_out.error {
        session.close();
        return Err(err.message.clone());
    }
    let mut found: Option<(String, String, String)> = None;
    for stmt in &rel_out.statements {
        if let StatementResult::Rows { columns, rows, .. } = &stmt.result {
            if let Some(row) = rows.first() {
                if columns.len() >= 3 && row.len() >= 3 {
                    let sname = text_col(&session, &columns[0], &row[0]);
                    let rname = text_col(&session, &columns[1], &row[1]);
                    let kind = match text_col(&session, &columns[2], &row[2]).as_str() {
                        "v" => "view",
                        "m" => "materialized_view",
                        "p" => "partitioned_table",
                        _ => "table",
                    };
                    found = Some((sname, rname, kind.to_string()));
                }
            }
        }
    }
    let Some((schema_name, rel_name, kind)) = found else {
        session.close();
        return Ok(None);
    };

    let col_sql = format!(
        "SELECT a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull, a.attnum \
         FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped \
         WHERE n.nspname = {} AND c.relname = {} \
         ORDER BY a.attnum",
        sql_quote_literal(&schema_name),
        sql_quote_literal(&rel_name)
    );
    let col_out = session.simple_query_raw(&col_sql);
    if let Some(err) = col_out.error {
        session.close();
        return Err(err.message.clone());
    }
    let mut cols = Vec::new();
    for stmt in &col_out.statements {
        if let StatementResult::Rows { columns, rows, .. } = &stmt.result {
            for row in rows {
                if columns.len() >= 4 && row.len() >= 4 {
                    let pos = datum_to_json(&session, &columns[3], &row[3]).unwrap_or(Value::Null);
                    cols.push(json!({
                        "name": text_col(&session, &columns[0], &row[0]),
                        "type": text_col(&session, &columns[1], &row[1]),
                        "not_null": bool_col(&session, &columns[2], &row[2]),
                        "position": pos
                    }));
                }
            }
        }
    }

    let idx_sql = format!(
        "SELECT indexname, indexdef FROM pg_catalog.pg_indexes \
         WHERE schemaname = {} AND tablename = {} \
         ORDER BY indexname",
        sql_quote_literal(&schema_name),
        sql_quote_literal(&rel_name)
    );
    let idx_out = session.simple_query_raw(&idx_sql);
    let mut indexes = Vec::new();
    if idx_out.error.is_none() {
        for stmt in &idx_out.statements {
            if let StatementResult::Rows { columns, rows, .. } = &stmt.result {
                for row in rows {
                    if columns.len() >= 2 && row.len() >= 2 {
                        indexes.push(json!({
                            "name": text_col(&session, &columns[0], &row[0]),
                            "definition": text_col(&session, &columns[1], &row[1])
                        }));
                    }
                }
            }
        }
    }

    let qschema = validate_simple_ident(&schema_name, "schema")?;
    let qtable = validate_simple_ident(&rel_name, "table")?;
    let count_sql = format!("SELECT count(*) FROM {qschema}.{qtable}");
    let count_out = session.simple_query_raw(&count_sql);
    let mut row_count = Value::Null;
    if count_out.error.is_none() {
        for stmt in &count_out.statements {
            if let StatementResult::Rows { columns, rows, .. } = &stmt.result {
                if let (Some(col), Some(val)) = (columns.first(), rows.first().and_then(|r| r.first())) {
                    row_count = datum_to_json(&session, col, val).unwrap_or(Value::Null);
                }
            }
        }
    }

    session.close();
    Ok(Some(json!({
        "branch": branch,
        "schema": schema_name,
        "table": rel_name,
        "kind": kind,
        "columns": cols,
        "indexes": indexes,
        "row_count": row_count
    })))
}

// ---------------------------------------------------------------------------
// MCP Prompts
// ---------------------------------------------------------------------------

fn prompt_definitions() -> Value {
    json!([
        {
            "name": "safe-migration",
            "description": "Dry-run a SQL schema migration on an ephemeral branch, review table/schema diffs, apply on a feature branch, and keep instant undo available.",
            "arguments": [
                { "name": "migration_sql", "description": "Migration SQL to validate and apply safely.", "required": true },
                { "name": "branch", "description": "Target branch name (defaults to server default branch).", "required": false }
            ]
        },
        {
            "name": "debug-slow-query",
            "description": "Inspect schema, EXPLAIN plan, and indexes for a slow SQL query, and test proposed index improvements safely on an ephemeral branch.",
            "arguments": [
                { "name": "sql", "description": "SQL query to analyze.", "required": true },
                { "name": "branch", "description": "Branch to inspect (defaults to server default branch).", "required": false }
            ]
        },
        {
            "name": "review-branch-diff",
            "description": "Review branch status, schema diff, and bounded row sanity checks between two PGArbor branches.",
            "arguments": [
                { "name": "from", "description": "Base branch name.", "required": true },
                { "name": "to", "description": "Candidate branch name to review.", "required": true }
            ]
        },
        {
            "name": "semantic-search",
            "description": "Inspect a vector-enabled table and run pgvector similarity search (optionally hybrid BM25 + RRF).",
            "arguments": [
                { "name": "table", "description": "Target table name (or schema.table).", "required": true },
                { "name": "query", "description": "Natural-language search query.", "required": true },
                { "name": "vector_column", "description": "Embedding column name.", "required": false },
                { "name": "text_column", "description": "Text or tsvector column for hybrid BM25 + RRF reranking.", "required": false },
                { "name": "branch", "description": "Target branch name (defaults to server default branch).", "required": false }
            ]
        }
    ])
}

fn handle_prompt_get(config: &McpConfig, req_id: Value, params: Option<&Value>) -> Value {
    let Some(params_obj) = params.and_then(Value::as_object) else {
        return rpc_error(req_id, INVALID_PARAMS, "prompts/get requires a params object");
    };
    let Some(name) = params_obj.get("name").and_then(Value::as_str) else {
        return rpc_error(req_id, INVALID_PARAMS, "prompts/get requires a string \"name\"");
    };
    let empty_map = Map::new();
    let args = match params_obj.get("arguments") {
        None | Some(Value::Null) => &empty_map,
        Some(Value::Object(m)) => m,
        Some(_) => {
            return rpc_error(req_id, INVALID_PARAMS, "prompts/get \"arguments\" must be an object");
        }
    };

    let get_req = |key: &str| -> Result<&str, Value> {
        args.get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                rpc_error(
                    req_id.clone(),
                    INVALID_PARAMS,
                    format!("prompt \"{name}\" requires non-empty string argument \"{key}\""),
                )
            })
    };
    let get_opt = |key: &str| -> Option<&str> {
        args.get(key).and_then(Value::as_str).filter(|s| !s.trim().is_empty())
    };

    let (description, text) = match name {
        "safe-migration" => {
            let sql = match get_req("migration_sql") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let branch = get_opt("branch").unwrap_or(&config.default_branch);
            (
                "Plan and safely validate a PGArbor migration before mutating a protected branch.",
                format!(
                    "Perform a safe migration workflow against branch `{branch}`:\n\
                     1. Call `pgarbor_branch_status` for `{branch}` to confirm protection status and head sequence.\n\
                     2. Call `pgarbor_migration_dry_run` with `branch: \"{branch}\"` and the migration SQL below.\n\
                     3. Review `ok`, `error`, `tables_added`, `tables_removed`, `tables_modified`, and `diff_summary`.\n\
                     4. Do NOT mutate a protected branch directly unless explicitly confirmed. Create a working branch with `pgarbor_branch_create` (from `{branch}`), apply the SQL via `pgarbor_query`, verify schema with `pgarbor_schema`, and compare using `pgarbor_branch_diff`.\n\
                     5. Record the returned `undo_snapshot` label so the change can be reversed in one call with `pgarbor_branch_undo`.\n\n\
                     Migration SQL:\n```sql\n{sql}\n```"
                ),
            )
        }
        "debug-slow-query" => {
            let sql = match get_req("sql") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let branch = get_opt("branch").unwrap_or(&config.default_branch);
            (
                "Analyze a slow query using PGArbor schema inspection, EXPLAIN plans, and ephemeral index experiments.",
                format!(
                    "Diagnose and optimize this query on branch `{branch}`:\n\
                     1. Call `pgarbor_schema` with `branch: \"{branch}\"` (or read `pgarbor://schema/{branch}`) to review tables, columns, and existing indexes.\n\
                     2. Call `pgarbor_explain` with `branch: \"{branch}\"` and `analyze: false` first to inspect the planned scan/join operators.\n\
                     3. For execution timing on a query or to test candidate indexes/rewrites safely without touching `{branch}`, use `pgarbor_branch_ephemeral_query` with `from: \"{branch}\"`.\n\
                     4. Present the bottleneck, proposed SQL or index change, expected before/after plan, and any schema diff.\n\n\
                     Query:\n```sql\n{sql}\n```"
                ),
            )
        }
        "review-branch-diff" => {
            let from = match get_req("from") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let to = match get_req("to") {
                Ok(v) => v,
                Err(e) => return e,
            };
            (
                "Review schema and data-impact differences between two PGArbor branches.",
                format!(
                    "Review branch `{to}` against base branch `{from}`:\n\
                     1. Call `pgarbor_branch_status` for `{from}` and `{to}` (or read `pgarbor://branches`) to verify head sequences, parents, and protection flags.\n\
                     2. Call `pgarbor_branch_diff` with `from: \"{from}\"` and `to: \"{to}\"` (and optionally read `pgarbor://diff/{to}` and `pgarbor://schema/{to}`).\n\
                     3. Run bounded read-only `pgarbor_query` checks (`LIMIT` clauses) on affected tables on both branches.\n\
                     4. Summarize breaking schema changes, risk areas, and how to roll back using `pgarbor_branch_undo` or `pgarbor_branch_reset`."
                ),
            )
        }
        "semantic-search" => {
            let table = match get_req("table") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let query = match get_req("query") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let branch = get_opt("branch").unwrap_or(&config.default_branch);
            let vec_col = get_opt("vector_column").unwrap_or("<vector_column>");
            let hybrid_note = match get_opt("text_column") {
                Some(tc) => format!(
                    "Include hybrid BM25 + RRF lexical reranking by passing `text_column: \"{tc}\"` and `text_query: \"{query}\"`."
                ),
                None => "If a text or tsvector column exists in the table, pass `text_column` and `text_query` for hybrid BM25 + RRF reranking.".to_string(),
            };
            (
                "Inspect table metadata and run pgvector similarity search on PGArbor.",
                format!(
                    "Run semantic search on `{table}` (branch `{branch}`) for: \"{query}\"\n\
                     1. Read `pgarbor://table/{branch}/{table}` (or call `pgarbor_schema`) to verify the embedding column (`{vec_col}`), dimensions, HNSW index, and filterable columns.\n\
                     2. Call `pgarbor_vector_search` with `branch: \"{branch}\"`, `table: \"{table}\"`, `vector_column: \"{vec_col}\"`, `metric: \"cosine\"`, `iterative_scan: \"relaxed_order\"`, and the computed `query_vector` embedding.\n\
                     3. {hybrid_note}\n\
                     4. Summarize top matches with distance (and `bm25_score` / `rrf_score` when hybrid mode is used)."
                ),
            )
        }
        _ => {
            return rpc_error(req_id, INVALID_PARAMS, format!("unknown prompt: {name}"));
        }
    };

    rpc_ok(
        req_id,
        json!({
            "description": description,
            "messages": [{
                "role": "user",
                "content": {
                    "type": "text",
                    "text": text
                }
            }]
        }),
    )
}

// ---------------------------------------------------------------------------
// `--setup <CLIENT>` config generation & `--write`
// ---------------------------------------------------------------------------

struct SetupTarget {
    client: &'static str,
    path: PathBuf,
    format: &'static str,
    content: String,
}

fn resolve_home_dir() -> CliResult<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .ok_or_else(|| CliError::usage("could not determine home directory (HOME/USERPROFILE is unset)"))
}

fn resolve_abs_path(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

fn build_setup_command_args(args: &McpArgs) -> (String, Vec<String>) {
    let bin = std::env::current_exe()
        .ok()
        .map(|p| fs::canonicalize(&p).unwrap_or(p))
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "pgarbor".to_string());
    let db_path = resolve_abs_path(&args.file);
    let mut mcp_args = vec!["mcp".to_string(), db_path.display().to_string()];
    if let Some(branch) = args.branch.as_deref() {
        mcp_args.push("--branch".to_string());
        mcp_args.push(branch.to_string());
    }
    if args.read_only {
        mcp_args.push("--read-only".to_string());
    }
    for branch in &args.protect {
        mcp_args.push("--protect".to_string());
        mcp_args.push(branch.clone());
    }
    if args.allow_protected_writes {
        mcp_args.push("--allow-protected-writes".to_string());
    }
    if let Some(audit) = args.audit_log.as_deref() {
        mcp_args.push("--audit-log".to_string());
        mcp_args.push(resolve_abs_path(audit).display().to_string());
    }
    (bin, mcp_args)
}

fn build_setup_target(client: &'static str, bin: &str, mcp_args: &[String]) -> CliResult<SetupTarget> {
    let cwd = std::env::current_dir()
        .map_err(|e| CliError::io("could not determine current directory", &e))?;
    match client {
        "claude" => {
            let content = format!(
                "{}\n",
                serde_json::to_string_pretty(&json!({
                    "mcpServers": {
                        "pgarbor": {
                            "command": bin,
                            "args": mcp_args
                        }
                    }
                }))
                .map_err(|e| CliError::internal(format!("JSON serialization failed: {e}")))?
            );
            Ok(SetupTarget {
                client,
                path: cwd.join(".mcp.json"),
                format: "json",
                content,
            })
        }
        "cursor" => {
            let home = resolve_home_dir()?;
            let content = format!(
                "{}\n",
                serde_json::to_string_pretty(&json!({
                    "mcpServers": {
                        "pgarbor": {
                            "command": bin,
                            "args": mcp_args
                        }
                    }
                }))
                .map_err(|e| CliError::internal(format!("JSON serialization failed: {e}")))?
            );
            Ok(SetupTarget {
                client,
                path: home.join(".cursor").join("mcp.json"),
                format: "json",
                content,
            })
        }
        "windsurf" => {
            let home = resolve_home_dir()?;
            let content = format!(
                "{}\n",
                serde_json::to_string_pretty(&json!({
                    "mcpServers": {
                        "pgarbor": {
                            "command": bin,
                            "args": mcp_args
                        }
                    }
                }))
                .map_err(|e| CliError::internal(format!("JSON serialization failed: {e}")))?
            );
            Ok(SetupTarget {
                client,
                path: home.join(".codeium").join("windsurf").join("mcp_config.json"),
                format: "json",
                content,
            })
        }
        "vscode" => {
            let content = format!(
                "{}\n",
                serde_json::to_string_pretty(&json!({
                    "servers": {
                        "pgarbor": {
                            "type": "stdio",
                            "command": bin,
                            "args": mcp_args
                        }
                    }
                }))
                .map_err(|e| CliError::internal(format!("JSON serialization failed: {e}")))?
            );
            Ok(SetupTarget {
                client,
                path: cwd.join(".vscode").join("mcp.json"),
                format: "json",
                content,
            })
        }
        "codex" => {
            let home = resolve_home_dir()?;
            let content = render_codex_mcp_section(bin, mcp_args);
            Ok(SetupTarget {
                client,
                path: home.join(".codex").join("config.toml"),
                format: "toml",
                content,
            })
        }
        other => Err(CliError::usage(format!("unsupported MCP client \"{other}\""))),
    }
}

fn toml_basic_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\x7f' => {
                out.push_str(&format!("\\u{:04X}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn render_codex_mcp_section(bin: &str, mcp_args: &[String]) -> String {
    let args_toml: Vec<String> = mcp_args.iter().map(|s| toml_basic_string(s)).collect();
    format!(
        "[mcp_servers.pgarbor]\ncommand = {}\nargs = [{}]\n",
        toml_basic_string(bin),
        args_toml.join(", ")
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TomlMlState {
    None,
    Basic,
    Literal,
}

/// Advance TOML multi-line string state across one line (outside comments and single-line strings).
fn advance_toml_ml_state(mut state: TomlMlState, line: &str) -> TomlMlState {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match state {
            TomlMlState::None => match bytes[i] {
                b'#' => return TomlMlState::None,
                b'"' if bytes.get(i + 1) == Some(&b'"') && bytes.get(i + 2) == Some(&b'"') => {
                    state = TomlMlState::Basic;
                    i += 3;
                }
                b'"' => {
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == b'\\' {
                            i = (i + 2).min(bytes.len());
                        } else if bytes[i] == b'"' {
                            i += 1;
                            break;
                        } else {
                            i += 1;
                        }
                    }
                }
                b'\'' if bytes.get(i + 1) == Some(&b'\'') && bytes.get(i + 2) == Some(&b'\'') => {
                    state = TomlMlState::Literal;
                    i += 3;
                }
                b'\'' => {
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == b'\'' {
                            i += 1;
                            break;
                        }
                        i += 1;
                    }
                }
                _ => i += 1,
            },
            TomlMlState::Basic => {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                } else if bytes[i] == b'"'
                    && bytes.get(i + 1) == Some(&b'"')
                    && bytes.get(i + 2) == Some(&b'"')
                {
                    let mut run = 3;
                    while i + run < bytes.len() && bytes[i + run] == b'"' {
                        run += 1;
                    }
                    // TOML allows 0..=2 extra quote chars immediately before the closing `"""`.
                    i += run;
                    state = TomlMlState::None;
                } else {
                    i += 1;
                }
            }
            TomlMlState::Literal => {
                if bytes[i] == b'\''
                    && bytes.get(i + 1) == Some(&b'\'')
                    && bytes.get(i + 2) == Some(&b'\'')
                {
                    let mut run = 3;
                    while i + run < bytes.len() && bytes[i + run] == b'\'' {
                        run += 1;
                    }
                    i += run;
                    state = TomlMlState::None;
                } else {
                    i += 1;
                }
            }
        }
    }
    state
}

/// Parse a TOML table header (`[a.b]` or `[[a.b]]`, allowing trailing `# comment`) into key parts.
fn parse_toml_header_path(line: &str) -> Option<Vec<String>> {
    let s = line.trim_start();
    let (double, mut rest) = if let Some(r) = s.strip_prefix("[[") {
        (true, r)
    } else if let Some(r) = s.strip_prefix('[') {
        (false, r)
    } else {
        return None;
    };
    let mut keys = Vec::new();
    loop {
        rest = rest.trim_start();
        let key = if let Some(after) = rest.strip_prefix('"') {
            let mut val = String::new();
            let mut chars = after.char_indices();
            let mut end = None;
            while let Some((idx, ch)) = chars.next() {
                if ch == '\\' {
                    let (_, esc) = chars.next()?;
                    val.push(match esc {
                        'n' => '\n',
                        'r' => '\r',
                        't' => '\t',
                        '\\' => '\\',
                        '"' => '"',
                        other => other,
                    });
                } else if ch == '"' {
                    end = Some(idx + 1);
                    break;
                } else {
                    val.push(ch);
                }
            }
            rest = &after[end?..];
            val
        } else if let Some(after) = rest.strip_prefix('\'') {
            let close = after.find('\'')?;
            let val = after[..close].to_string();
            rest = &after[close + 1..];
            val
        } else {
            let len = rest
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
                .count();
            if len == 0 {
                return None;
            }
            let val = rest[..len].to_string();
            rest = &rest[len..];
            val
        };
        keys.push(key);
        rest = rest.trim_start();
        if let Some(after_dot) = rest.strip_prefix('.') {
            rest = after_dot;
            continue;
        }
        let after_close = if double {
            rest.strip_prefix("]]")?
        } else {
            rest.strip_prefix(']')?
        };
        let tail = after_close.trim_start();
        if tail.is_empty() || tail.starts_with('#') {
            return Some(keys);
        }
        return None;
    }
}

fn is_pgarbor_mcp_section(path: &[String]) -> bool {
    path.len() >= 2 && path[0] == "mcp_servers" && path[1] == "pgarbor"
}

fn merge_codex_toml(existing: &str, bin: &str, mcp_args: &[String], path: &Path) -> CliResult<String> {
    if !existing.trim().is_empty() {
        existing.parse::<toml_edit::DocumentMut>().map_err(|e| {
            CliError::usage(format!("existing TOML in \"{}\" is invalid: {e}", path.display()))
        })?;
    }
    let section = render_codex_mcp_section(bin, mcp_args);
    let mut kept = Vec::new();
    let mut skipping = false;
    let mut ml_state = TomlMlState::None;
    for line in existing.lines() {
        if ml_state == TomlMlState::None {
            if let Some(header_path) = parse_toml_header_path(line) {
                skipping = is_pgarbor_mcp_section(&header_path);
                if !skipping {
                    kept.push(line);
                }
                ml_state = advance_toml_ml_state(ml_state, line);
                continue;
            }
        }
        ml_state = advance_toml_ml_state(ml_state, line);
        if !skipping {
            kept.push(line);
        }
    }
    while kept.last().is_some_and(|l| l.trim().is_empty()) {
        kept.pop();
    }
    let merged = if kept.is_empty() {
        section
    } else {
        format!("{}\n\n{section}", kept.join("\n"))
    };
    merged.parse::<toml_edit::DocumentMut>().map_err(|e| {
        CliError::usage(format!(
            "could not safely merge [mcp_servers.pgarbor] into \"{}\": {e}",
            path.display()
        ))
    })?;
    Ok(merged)
}

fn write_setup_target(target: &SetupTarget, bin: &str, mcp_args: &[String]) -> CliResult<()> {
    if let Some(parent) = target.path.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            CliError::io(&format!("could not create directory \"{}\"", parent.display()), &e)
        })?;
    }
    if target.format == "toml" {
        let existing = if target.path.exists() {
            fs::read_to_string(&target.path).map_err(|e| {
                CliError::io(&format!("could not read \"{}\"", target.path.display()), &e)
            })?
        } else {
            String::new()
        };
        let out = merge_codex_toml(&existing, bin, mcp_args, &target.path)?;
        fs::write(&target.path, out).map_err(|e| {
            CliError::io(&format!("could not write \"{}\"", target.path.display()), &e)
        })?;
        return Ok(());
    }

    let root_key = if target.client == "vscode" { "servers" } else { "mcpServers" };
    let mut root: Value = if target.path.exists() {
        let raw = fs::read_to_string(&target.path).map_err(|e| {
            CliError::io(&format!("could not read \"{}\"", target.path.display()), &e)
        })?;
        if raw.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&raw).map_err(|e| {
                CliError::usage(format!("existing JSON in \"{}\" is invalid: {e}", target.path.display()))
            })?
        }
    } else {
        json!({})
    };
    let Some(root_obj) = root.as_object_mut() else {
        return Err(CliError::usage(format!(
            "existing JSON root in \"{}\" must be an object",
            target.path.display()
        )));
    };
    let servers_entry = root_obj.entry(root_key.to_string()).or_insert_with(|| json!({}));
    let Some(servers_obj) = servers_entry.as_object_mut() else {
        return Err(CliError::usage(format!(
            "\"{root_key}\" in \"{}\" must be an object",
            target.path.display()
        )));
    };
    let entry = if target.client == "vscode" {
        json!({ "type": "stdio", "command": bin, "args": mcp_args })
    } else {
        json!({ "command": bin, "args": mcp_args })
    };
    servers_obj.insert("pgarbor".to_string(), entry);
    let mut out = serde_json::to_string_pretty(&root)
        .map_err(|e| CliError::internal(format!("JSON serialization failed: {e}")))?;
    out.push('\n');
    fs::write(&target.path, out).map_err(|e| {
        CliError::io(&format!("could not write \"{}\"", target.path.display()), &e)
    })?;
    Ok(())
}

fn run_setup(ctx: &mut Ctx, args: &McpArgs, client: &str) -> CliResult<Exit> {
    let clients: &[&'static str] = match client {
        "claude" => &["claude"],
        "cursor" => &["cursor"],
        "codex" => &["codex"],
        "windsurf" => &["windsurf"],
        "vscode" => &["vscode"],
        "all" => &["claude", "cursor", "codex", "windsurf", "vscode"],
        other => return Err(CliError::usage(format!("unsupported MCP client \"{other}\""))),
    };
    let (bin, mcp_args) = build_setup_command_args(args);
    let mut targets = Vec::with_capacity(clients.len());
    for c in clients {
        targets.push(build_setup_target(c, &bin, &mcp_args)?);
    }

    if args.write {
        let mut written = Vec::with_capacity(targets.len());
        for t in &targets {
            write_setup_target(t, &bin, &mcp_args)?;
            written.push(json!({
                "client": t.client,
                "path": t.path.display().to_string(),
                "format": t.format
            }));
        }
        if ctx.json {
            ctx.emit_json(&json!({ "written": written }))?;
        } else {
            for t in &targets {
                ctx.out_line(&format!("wrote {} MCP config to {}", t.client, t.path.display()));
            }
        }
        return Ok(Exit::OK);
    }

    if ctx.json {
        if targets.len() == 1 {
            let t = &targets[0];
            ctx.emit_json(&json!({
                "client": t.client,
                "path": t.path.display().to_string(),
                "format": t.format,
                "content": t.content
            }))?;
        } else {
            let map: Map<String, Value> = targets
                .iter()
                .map(|t| {
                    (
                        t.client.to_string(),
                        json!({
                            "path": t.path.display().to_string(),
                            "format": t.format,
                            "content": t.content
                        }),
                    )
                })
                .collect();
            ctx.emit_json(&Value::Object(map))?;
        }
        return Ok(Exit::OK);
    }

    if targets.len() == 1 {
        ctx.out_line(targets[0].content.trim_end_matches('\n'));
    } else {
        for (i, t) in targets.iter().enumerate() {
            if i > 0 {
                ctx.out_line("");
            }
            ctx.out_line(&format!("# {} ({})", t.client, t.path.display()));
            ctx.out_line(t.content.trim_end_matches('\n'));
        }
    }
    Ok(Exit::OK)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_read_only_and_mutating_sql() {
        assert!(is_read_only_sql("SELECT 1"));
        assert!(is_read_only_sql("  /* nested /* comment */ */ SELECT * FROM t; -- done\n"));
        assert!(is_read_only_sql("SELECT 'DROP TABLE x; DELETE FROM y' AS s"));
        assert!(is_read_only_sql("SELECT $$INSERT INTO t VALUES (1)$$"));
        assert!(is_read_only_sql("SELECT \"delete\", \"update\" FROM notes"));
        assert!(is_read_only_sql("SELECT CASE WHEN a = 1 THEN 'ok' ELSE 'no' END FROM t"));
        assert!(is_read_only_sql("WITH c AS (SELECT 1 AS n) SELECT * FROM c"));
        assert!(is_read_only_sql("VALUES (1), (2)"));
        assert!(is_read_only_sql("SHOW search_path"));
        assert!(is_read_only_sql("EXPLAIN SELECT * FROM notes"));
        assert!(is_read_only_sql("SELECT 1; SELECT 2;"));
        assert!(is_read_only_sql("   -- comment only"));

        assert!(!is_read_only_sql("INSERT INTO t VALUES (1)"));
        assert!(!is_read_only_sql("UPDATE t SET a = 1"));
        assert!(!is_read_only_sql("DELETE FROM t"));
        assert!(!is_read_only_sql("CREATE TABLE t (id int)"));
        assert!(!is_read_only_sql("ALTER TABLE t ADD COLUMN b text"));
        assert!(!is_read_only_sql("DROP TABLE t"));
        assert!(!is_read_only_sql("TRUNCATE t"));
        assert!(!is_read_only_sql("SELECT 1 INTO new_tbl"));
        assert!(!is_read_only_sql("SELECT 1; DROP TABLE t"));
        assert!(!is_read_only_sql("WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d"));
        assert!(!is_read_only_sql("EXPLAIN ANALYZE SELECT 1"));
        assert!(!is_read_only_sql("SELECT * FROM t FOR SHARE"));
        assert!(!is_read_only_sql("SELECT * FROM t FOR UPDATE"));
        assert!(!is_read_only_sql("SET search_path = public"));
        assert!(!is_read_only_sql("BEGIN; SELECT 1; COMMIT"));
        assert!(!is_read_only_sql("SELECT 'unterminated"));
        assert!(!is_read_only_sql("SELECT /* unterminated"));
        assert!(!is_read_only_sql("SELECT $$unterminated"));
        assert!(!is_read_only_sql("SELECT set_config('default_transaction_read_only', 'off', false)"));
        assert!(!is_read_only_sql("SELECT pg_catalog.set_config('a', 'b', false)"));
        assert!(!is_read_only_sql("SELECT pgarbor_delete_branch('main')"));
        assert!(!is_read_only_sql("SELECT pgarbor_reset_branch('main', 'x')"));
        assert!(!is_read_only_sql("SELECT pgarbor_rename_branch('main', 'x')"));
        assert!(!is_read_only_sql("SELECT pgarbor_create_branch('x', 'main')"));
        assert!(!is_read_only_sql("SELECT nextval('s')"));
        assert!(!is_read_only_sql("SELECT setval('s', 1)"));
        assert!(!is_read_only_sql("SELECT lo_unlink(1)"));
        assert!(!is_read_only_sql("SELECT pg_create_logical_replication_slot('s', 'pgoutput')"));
        assert!(!is_read_only_sql("SELECT pg_terminate_backend(1)"));
    }

    #[test]
    fn explain_rejects_multi_statement_and_mutating_sql_without_analyze() {
        let db = Database::in_memory().expect("db");
        let cfg = McpConfig::new("main", false);
        let mut s = db.session("main", SessionOptions::default()).expect("session");
        s.simple_query("CREATE TABLE users (id int); INSERT INTO users VALUES (1);").expect("seed");
        s.close();

        // Multi-statement bypass with analyze=false must be rejected.
        let mut args = Map::new();
        args.insert("sql".into(), json!("SELECT 1; SET default_transaction_read_only = off; DROP TABLE users"));
        args.insert("analyze".into(), json!(false));
        let res = call_explain(&db, &cfg, &args).expect("call_explain");
        assert_eq!(res["isError"], true, "multi-statement explain must fail: {res}");

        // Mutating SQL with analyze=false must be rejected.
        let mut args2 = Map::new();
        args2.insert("sql".into(), json!("DELETE FROM users WHERE id = 1"));
        args2.insert("analyze".into(), json!(false));
        let res2 = call_explain(&db, &cfg, &args2).expect("call_explain mut");
        assert_eq!(res2["isError"], true, "mutating explain without analyze must fail: {res2}");

        // Read-only single-statement explain works (including trailing semicolon).
        let mut args3 = Map::new();
        args3.insert("sql".into(), json!("SELECT * FROM users;"));
        args3.insert("analyze".into(), json!(false));
        let res3 = call_explain(&db, &cfg, &args3).expect("call_explain ok");
        assert_ne!(res3["isError"], true, "valid read-only explain failed: {res3}");

        // `users` table must still exist untouched.
        let mut s = db.session("main", SessionOptions::default()).expect("check session");
        let out = s.simple_query_raw("SELECT count(*) FROM users");
        assert!(out.error.is_none());
        s.close();
        db.close().expect("close");
    }

    #[test]
    fn filter_validator_handles_escape_and_dollar_quotes_and_blocks_mutating_funcs() {
        assert!(validate_read_only_filter("note = E'it\\'s ok'").is_ok());
        assert!(validate_read_only_filter("note = $$DROP TABLE x$$").is_ok());
        assert!(validate_read_only_filter("note = E'a\\' OR pgarbor_delete_branch('main') IS NOT NULL").is_err());
        assert!(validate_read_only_filter("note = $$ok$$ OR set_config('x','y',false) = 'y'").is_err());
        assert!(validate_read_only_filter("note = $$unterminated").is_err());
        assert!(validate_read_only_filter("note = E'unterminated\\'").is_err());
        assert!(validate_read_only_filter("pgarbor_delete_branch('main') IS NOT NULL").is_err());
        assert!(validate_read_only_filter("nextval('s') > 0").is_err());
    }

    #[test]
    fn bounded_line_reader_rejects_oversized_line_and_recovers() {
        let input = format!("{}\n{{\"ok\":true}}\n", "a".repeat(64));
        let mut cursor = io::Cursor::new(input.into_bytes());
        let mut buf = String::new();
        assert_eq!(read_bounded_line(&mut cursor, &mut buf, 32).expect("read 1"), Some(false));
        assert_eq!(read_bounded_line(&mut cursor, &mut buf, 32).expect("read 2"), Some(true));
        assert_eq!(buf.trim(), "{\"ok\":true}");
        assert_eq!(read_bounded_line(&mut cursor, &mut buf, 32).expect("eof"), None);
    }

    #[cfg(unix)]
    #[test]
    fn audit_log_is_created_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");
        let _f = open_audit_log(&path).expect("open audit log");
        let mode = std::fs::metadata(&path).expect("stat").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "expected 0600, got {:o}", mode);
    }

    #[test]
    fn percent_decodes_and_encodes_uri_segments() {
        let encoded = encode_uri_segment("feature/login@v1");
        assert_eq!(encoded, "feature%2Flogin%40v1");
        assert_eq!(decode_uri_segment(&encoded).unwrap(), "feature/login@v1");
        assert_eq!(decode_uri_segment("main").unwrap(), "main");
        assert!(decode_uri_segment("bad%2").is_err());
        assert!(decode_uri_segment("bad%ZZ").is_err());
    }

    #[test]
    fn merge_codex_toml_handles_inline_comments_multiline_strings_and_subtables() {
        let existing = r#"model = "gpt-5"
banner = """
[mcp_servers.pgarbor]
command = "decoy"
"""
notes = '''
[other]
stay = true
'''

[mcp_servers.pgarbor] # managed comment
command = "old-pgarbor"
args = ["old"]

[mcp_servers.pgarbor.env] # subtable comment
PGARBOR_DEBUG = "1"

[mcp_servers.pgarbor_extra]
command = "keep-me"
"#;
        let path = Path::new("/tmp/codex.toml");
        let merged = merge_codex_toml(
            existing,
            "/usr/local/bin/pgarbor",
            &["mcp".to_string()],
            path,
        )
        .expect("merge");

        // Decoy inside multiline string must stay intact.
        assert!(merged.contains("command = \"decoy\""));
        assert!(merged.contains("notes = '''\n[other]\nstay = true\n'''"));
        // Sibling table with shared prefix must stay intact.
        assert!(merged.contains("[mcp_servers.pgarbor_extra]\ncommand = \"keep-me\""));
        // Old section and subtable must be gone.
        assert!(!merged.contains("old-pgarbor"));
        assert!(!merged.contains("PGARBOR_DEBUG"));
        // Exactly one [mcp_servers.pgarbor] table header in the parsed document.
        let doc: toml_edit::DocumentMut = merged.parse().expect("valid merged toml");
        let server = doc["mcp_servers"]["pgarbor"].as_table().expect("table");
        assert_eq!(server["command"].as_str(), Some("/usr/local/bin/pgarbor"));
        assert!(server.get("env").is_none());

        // Quoted header key is also replaced cleanly.
        let quoted_existing = "[mcp_servers.\"pgarbor\"]\ncommand = \"dup-quoted\"\n";
        let quoted_merged = merge_codex_toml(
            quoted_existing,
            "/usr/local/bin/pgarbor",
            &["mcp".to_string()],
            path,
        )
        .expect("merge quoted");
        assert!(!quoted_merged.contains("dup-quoted"));
        let qdoc: toml_edit::DocumentMut = quoted_merged.parse().expect("valid quoted toml");
        assert_eq!(qdoc["mcp_servers"]["pgarbor"]["command"].as_str(), Some("/usr/local/bin/pgarbor"));
    }
}
