//! Tool dispatch, safety helpers, and query/schema/explain tools split from `mcp.rs`.
use super::*;
use super::mcp_branch::{call_branch_create, call_branch_diff, call_branch_ephemeral_query, call_branch_list, call_branch_reset, call_migration_dry_run, call_vector_search};
use super::mcp_resources::{call_branch_delete, call_branch_status, call_branch_undo};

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

pub(super) fn handle_tool_call(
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

pub(super) fn branch_is_protected(db: &Database, config: &McpConfig, branch_name: &str) -> bool {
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

pub(super) fn protected_branch_error(branch: &str, tool: &str) -> Value {
    tool_err(json!({
        "error": format!("branch \"{branch}\" is protected; direct {tool} mutation refused"),
        "sqlstate": SqlState::READ_ONLY_SQL_TRANSACTION.code(),
        "protected": true,
        "branch": branch,
        "hint": "Use pgarbor_branch_create to work on a separate branch, pgarbor_migration_dry_run to preview SQL/DDL, or pass \"confirm_protected\": true (or start with --allow-protected-writes)."
    }))
}

pub(super) fn next_safety_snapshot_label(db: &Database, branch: &str, allow_reuse: bool) -> Result<Option<(String, bool)>, PgError> {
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

fn has_any_protected_branch(db: &Database, config: &McpConfig) -> bool {
    if !config.protected_branches.is_empty() { return true; }
    let mgr = db.engine().branches();
    let default_id = mgr.default_branch().ok().flatten().map(|d| d.id);
    mgr.list(false).ok().is_some_and(|list| {
        list.iter().any(|b| default_id == Some(b.id) || mgr.is_protected(&b.id).unwrap_or(false))
    })
}

pub(super) fn branch_mutation_blocked_error(msg: &str) -> Value {
    tool_err(json!({
        "error": msg,
        "sqlstate": SqlState::READ_ONLY_SQL_TRANSACTION.code(),
        "protected": true
    }))
}

pub(super) fn req_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing or non-string required argument \"{key}\""))
}

pub(super) fn opt_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_str()
            .map(Some)
            .ok_or_else(|| format!("argument \"{key}\" must be a string")),
    }
}

pub(super) fn opt_bool(args: &Map<String, Value>, key: &str) -> Result<bool, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(v) => v
            .as_bool()
            .ok_or_else(|| format!("argument \"{key}\" must be a boolean")),
    }
}

pub(super) fn open_session(db: &Database, branch: &str, read_only: bool) -> Result<Session, Value> {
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

pub(super) fn rows_payload(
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

pub(super) fn call_query(
    db: &Database,
    config: &McpConfig,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let sql = req_str(args, "sql")?;
    let branch = opt_str(args, "branch")?.unwrap_or(&config.default_branch);
    let confirm_protected = opt_bool(args, "confirm_protected")?;
    let sql_ro = is_read_only_sql(sql);
    if config.read_only && !sql_ro {
        return Ok(tool_err(pg_error_value(&PgError::new(SqlState::READ_ONLY_SQL_TRANSACTION, "non-read-only SQL is refused in --read-only mode"))));
    }
    let is_protected = branch_is_protected(db, config, branch);
    if !config.read_only && !config.allow_protected_writes && !confirm_protected
        && contains_branch_mutation_sql(sql) && has_any_protected_branch(db, config) {
        return Ok(branch_mutation_blocked_error("database-wide pgarbor_* branch-mutation SQL refused while protected branches exist"));
    }
    if !config.read_only && !sql_ro && is_protected && !config.allow_protected_writes && !confirm_protected {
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

pub(super) fn sql_quote_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

pub(super) fn text_col(session: &Session, col: &ColumnInfo, val: &Datum) -> String {
    match datum_to_json(session, col, val) {
        Ok(Value::String(s)) => s,
        Ok(Value::Null) => String::new(),
        Ok(other) => other.to_string(),
        Err(_) => String::new(),
    }
}

pub(super) fn bool_col(session: &Session, col: &ColumnInfo, val: &Datum) -> bool {
    matches!(datum_to_json(session, col, val), Ok(Value::Bool(true)))
}

pub(super) fn inspect_schema(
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

pub(super) fn call_explain(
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
    if (config.read_only || !analyze) && !sql_ro {
        let msg = if config.read_only { "non-read-only SQL is refused in --read-only mode" } else { "pgarbor_explain with analyze=false only accepts read-only SQL" };
        return Ok(tool_err(pg_error_value(&PgError::new(SqlState::READ_ONLY_SQL_TRANSACTION, msg))));
    }
    let mutates = analyze && !sql_ro;
    let is_protected = branch_is_protected(db, config, branch);
    if !config.read_only && analyze && !config.allow_protected_writes && !confirm_protected
        && contains_branch_mutation_sql(sql) && has_any_protected_branch(db, config) {
        return Ok(branch_mutation_blocked_error("database-wide pgarbor_* branch-mutation SQL refused while protected branches exist"));
    }
    if !config.read_only && mutates && is_protected && !config.allow_protected_writes && !confirm_protected {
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
