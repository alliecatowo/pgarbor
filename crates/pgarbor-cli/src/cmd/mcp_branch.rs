//! Branch lifecycle, vector search, ephemeral query, and dry-run tools split from `mcp.rs`.
use super::*;
use super::mcp_tools::{branch_is_protected, branch_mutation_blocked_error, next_safety_snapshot_label, open_session, opt_bool, opt_str, protected_branch_error, req_str, rows_payload, sql_quote_literal, text_col};

pub(super) fn call_branch_list(db: &Database, args: &Map<String, Value>) -> Result<Value, String> {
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

pub(super) fn call_branch_create(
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

pub(super) fn call_branch_diff(db: &Database, args: &Map<String, Value>) -> Result<Value, String> {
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

pub(super) fn call_branch_reset(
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

pub(super) fn validate_simple_ident(ident: &str, field: &str) -> Result<String, String> {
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

pub(super) fn validate_table_name(table: &str) -> Result<(Option<String>, String, String), String> {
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

pub(super) fn call_vector_search(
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
    if let Some(mode) = iterative_scan
        && !matches!(mode, "off" | "relaxed_order" | "strict_order")
    {
        return Err(format!(
            "unsupported iterative_scan \"{mode}\": expected off, relaxed_order, or strict_order"
        ));
    }
    let filter = opt_str(args, "filter")?.map(str::trim).filter(|s| !s.is_empty());
    if let Some(pred) = filter
        && let Err(err) = validate_read_only_filter(pred)
    {
        return Ok(tool_err(pg_error_value(&err)));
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
                if let StatementResult::Rows { columns, rows, .. } = &stmt.result
                    && let (Some(col), Some(row)) = (columns.first(), rows.first())
                    && let Some(val) = row.first()
                {
                    is_tsvector = text_col(&session, col, val) == "tsvector";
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
    if let Some(stmt) = output.statements.last()
        && let StatementResult::Rows { columns, rows, .. } = &stmt.result
    {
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

pub(super) static EPHEMERAL_BRANCH_SEQ: AtomicU64 = AtomicU64::new(1);

pub(super) fn call_branch_ephemeral_query(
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
    if contains_branch_mutation_sql(sql) {
        return Ok(branch_mutation_blocked_error(
            "pgarbor_* branch-mutation SQL is not permitted in ephemeral branch queries",
        ));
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
            delete_and_purge_scratch(db, &scratch);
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

pub(super) fn call_migration_dry_run(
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
    if contains_branch_mutation_sql(sql) {
        return Ok(branch_mutation_blocked_error(
            "pgarbor_* branch-mutation SQL is not permitted in migration dry runs",
        ));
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

    if error_msg.is_none()
        && let Ok(diff) = db.diff_branch(&scratch, &DiffBase::Branch(BranchRef::name(base_branch.to_string())))
    {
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
