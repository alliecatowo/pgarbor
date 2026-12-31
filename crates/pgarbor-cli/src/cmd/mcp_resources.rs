//! Branch undo/delete/status tools and MCP resources split from `mcp.rs`.
use super::*;
use super::mcp_branch::{validate_simple_ident, validate_table_name};
use super::mcp_tools::{bool_col, branch_is_protected, inspect_schema, open_session, sql_quote_literal, text_col};

#[path = "mcp_branch_ops.rs"]
mod mcp_branch_ops;
pub(super) use mcp_branch_ops::{call_branch_delete, call_branch_status, call_branch_undo};
use mcp_branch_ops::collect_branch_statuses;

// ---------------------------------------------------------------------------
// MCP Resources & Resource Templates
// ---------------------------------------------------------------------------

pub(super) fn encode_uri_segment(s: &str) -> String {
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

pub(super) fn decode_uri_segment(s: &str) -> Result<String, String> {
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

pub(super) fn resource_list(config: &McpConfig) -> Value {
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

pub(super) fn resource_templates_list() -> Value {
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

pub(super) fn handle_resource_read(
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
                "table resource URI must match pgarbor://table/<branch>/<table>",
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
        if let StatementResult::Rows { columns, rows, .. } = &stmt.result
            && let Some(row) = rows.first()
            && columns.len() >= 3
            && row.len() >= 3
        {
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
            if let StatementResult::Rows { columns, rows, .. } = &stmt.result
                && let (Some(col), Some(val)) = (columns.first(), rows.first().and_then(|r| r.first()))
            {
                row_count = datum_to_json(&session, col, val).unwrap_or(Value::Null);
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
