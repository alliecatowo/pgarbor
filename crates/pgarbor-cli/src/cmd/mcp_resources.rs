//! Branch undo/delete/status tools and MCP resources split from `mcp.rs`.
use super::*;
use super::mcp_branch::{EPHEMERAL_BRANCH_SEQ, validate_simple_ident, validate_table_name};
use super::mcp_tools::{bool_col, branch_is_protected, inspect_schema, open_session, opt_bool, opt_str, protected_branch_error, req_str, sql_quote_literal, text_col};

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

pub(super) fn call_branch_undo(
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

pub(super) fn call_branch_delete(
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
    if let Ok(Some(def)) = mgr.default_branch()
        && def.id == rec.id
    {
        return Ok(tool_err(pg_error_value(&pgarbor_branches::error::cannot_delete_default(branch))));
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
        .map(|info| build_branch_status(db, config, mgr, spaces.as_deref(), info))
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

pub(super) fn call_branch_status(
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
        return Ok(tool_ok(build_branch_status(db, config, mgr, spaces.as_deref(), info)));
    }

    let items: Vec<Value> = branches
        .iter()
        .map(|info| build_branch_status(db, config, mgr, spaces.as_deref(), info))
        .collect();
    Ok(tool_ok(json!({ "branches": items })))
}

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
