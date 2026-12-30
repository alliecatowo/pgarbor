//! MCP prompt definitions and rendering split from `mcp.rs`.
use super::*;

// ---------------------------------------------------------------------------
// MCP Prompts
// ---------------------------------------------------------------------------

pub(super) fn prompt_definitions() -> Value {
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

pub(super) fn handle_prompt_get(config: &McpConfig, req_id: Value, params: Option<&Value>) -> Value {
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
