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
use super::mcp_sql::{contains_branch_mutation_sql, is_single_statement_sql, validate_read_only_filter};
pub use super::mcp_sql::is_read_only_sql;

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
        return mcp_setup::run_setup(ctx, args, client);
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
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts.open(path)
        .map_err(|e| CliError::io(&format!("could not open MCP audit log \"{}\"", path.display()), &e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let meta = file.metadata()
            .map_err(|e| CliError::io(&format!("could not stat MCP audit log \"{}\"", path.display()), &e))?;
        if !meta.is_file() {
            return Err(CliError::usage(format!("MCP audit log \"{}\" must be a regular file", path.display())));
        }
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|e| CliError::io(&format!("could not chmod 0600 MCP audit log \"{}\"", path.display()), &e))?;
    }
    Ok(file)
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
    let mut raw = Vec::new();
    let n = reader.take(max_bytes.saturating_add(1) as u64).read_until(b'\n', &mut raw)?;
    if n == 0 {
        return Ok(None);
    }
    if raw.len() > max_bytes && !raw.ends_with(b"\n") {
        loop {
            let chunk = reader.fill_buf()?;
            if chunk.is_empty() { break; }
            if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
                reader.consume(pos + 1);
                break;
            }
            let len = chunk.len();
            reader.consume(len);
        }
        return Ok(Some(false));
    }
    *buf = String::from_utf8(raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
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
    let req_id = id?;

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
        "tools/call" => Some(mcp_tools::handle_tool_call(db, config, req_id, params, audit_file)),
        "resources/list" => Some(rpc_ok(req_id, mcp_resources::resource_list(config))),
        "resources/templates/list" => Some(rpc_ok(req_id, mcp_resources::resource_templates_list())),
        "resources/read" => Some(mcp_resources::handle_resource_read(db, config, req_id, params)),
        "prompts/list" => Some(rpc_ok(req_id, json!({ "prompts": mcp_prompts::prompt_definitions() }))),
        "prompts/get" => Some(mcp_prompts::handle_prompt_get(config, req_id, params)),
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

#[path = "mcp_tools.rs"]
mod mcp_tools;
#[path = "mcp_branch.rs"]
mod mcp_branch;
#[path = "mcp_resources.rs"]
mod mcp_resources;
#[path = "mcp_prompts.rs"]
mod mcp_prompts;
#[path = "mcp_setup.rs"]
mod mcp_setup;
#[cfg(test)]
#[path = "mcp_tests.rs"]
mod tests;
