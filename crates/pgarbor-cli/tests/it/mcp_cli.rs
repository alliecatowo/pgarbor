use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};

use serde_json::{json, Value};

use crate::support::{path, Cli};

struct McpClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: i64,
}

impl McpClient {
    fn spawn(cli: &Cli, extra_args: &[&str]) -> Self {
        let mut cmd = cli.command();
        cmd.arg("mcp")
            .arg(path(&cli.db))
            .args(extra_args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn pgarbor mcp");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        Self { child, stdin, stdout, next_id: 1 }
    }

    fn send_raw(&mut self, line: &str) {
        writeln!(self.stdin, "{line}").expect("write mcp line");
        self.stdin.flush().expect("flush mcp stdin");
    }

    fn read_json(&mut self) -> Value {
        let mut buf = String::new();
        let n = self.stdout.read_line(&mut buf).expect("read mcp line");
        assert!(n > 0, "unexpected EOF from pgarbor mcp");
        serde_json::from_str(&buf).unwrap_or_else(|e| panic!("invalid JSON from mcp: {e}; raw={buf}"))
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        self.send_raw(&req.to_string());
        let resp = self.read_json();
        assert_eq!(resp["jsonrpc"], "2.0");
        assert_eq!(resp["id"], id, "mismatched id in {resp}");
        resp
    }

    fn tool(&mut self, name: &str, arguments: Value) -> (bool, Value) {
        let resp = self.call("tools/call", json!({ "name": name, "arguments": arguments }));
        assert!(resp.get("error").is_none(), "unexpected json-rpc error for {name}: {resp}");
        let result = &resp["result"];
        let is_error = result["isError"].as_bool().expect("isError bool");
        let text = result["content"][0]["text"].as_str().expect("content text");
        let payload: Value = serde_json::from_str(text)
            .unwrap_or_else(|e| panic!("invalid tool payload JSON: {e}; text={text}"));
        (is_error, payload)
    }

    fn finish(mut self) {
        drop(self.stdin);
        let status = self.child.wait().expect("wait for pgarbor mcp");
        assert!(status.success(), "pgarbor mcp exited with {status}");
    }
}

#[test]
fn mcp_end_to_end_lifecycle_tools_and_branching() {
    let cli = Cli::new();
    let mut mcp = McpClient::spawn(&cli, &["--create", "--allow-protected-writes"]);

    // 1. Initialize + initialized/cancelled notifications (must emit no response) + ping.
    let init = mcp.call(
        "initialize",
        json!({ "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": { "name": "test", "version": "0.1" } }),
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(
        init["result"]["capabilities"],
        json!({
            "tools": {},
            "resources": { "subscribe": false, "listChanged": false },
            "prompts": { "listChanged": false }
        })
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "pgarbor-mcp");

    mcp.send_raw(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    mcp.send_raw(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":999}}"#);
    let ping = mcp.call("ping", json!({}));
    assert_eq!(ping["result"], json!({}));

    // 2. Malformed JSON, unknown method, and invalid tool params never crash server.
    mcp.send_raw("{not valid json");
    let parse_err = mcp.read_json();
    assert_eq!(parse_err["error"]["code"], -32700);
    assert!(parse_err["id"].is_null());

    let bad_method = mcp.call("no/such/method", json!({}));
    assert_eq!(bad_method["error"]["code"], -32601);

    let bad_tool = mcp.call("tools/call", json!({ "name": "pgarbor_does_not_exist" }));
    assert_eq!(bad_tool["error"]["code"], -32602);

    // 3. tools/list advertises all 13 tools (9 original unchanged + 4 new).
    let list = mcp.call("tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().expect("tools array");
    let tool_names: Vec<&str> = tools
        .iter()
        .map(|t| t["name"].as_str().expect("tool name"))
        .collect();
    assert_eq!(tool_names.len(), 13, "expected 13 MCP tools, got {tool_names:?}");
    let tool_by_name = |name: &str| -> &Value {
        tools
            .iter()
            .find(|t| t["name"].as_str() == Some(name))
            .unwrap_or_else(|| panic!("missing tool {name} in {tool_names:?}"))
    };
    let original_signatures: &[(&str, &[&str])] = &[
        ("pgarbor_query", &["sql"]),
        ("pgarbor_schema", &[]),
        ("pgarbor_explain", &["sql"]),
        ("pgarbor_branch_list", &[]),
        ("pgarbor_branch_create", &["name"]),
        ("pgarbor_branch_diff", &["from", "to"]),
        ("pgarbor_branch_reset", &["name", "to"]),
        ("pgarbor_vector_search", &["table", "vector_column", "query_vector"]),
        ("pgarbor_branch_ephemeral_query", &["sql"]),
    ];
    for (name, required) in original_signatures {
        let def = tool_by_name(name);
        let actual_req: Vec<&str> = def["inputSchema"]["required"]
            .as_array()
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        assert_eq!(actual_req.as_slice(), *required, "required signature changed for {name}");
    }
    for expected in [
        "pgarbor_migration_dry_run",
        "pgarbor_branch_undo",
        "pgarbor_branch_delete",
        "pgarbor_branch_status",
    ] {
        let _ = tool_by_name(expected);
    }
    // Every tool advertises MCP annotations.
    for def in tools {
        let ann = def["annotations"].as_object().expect("tool annotations object");
        for flag in ["readOnlyHint", "destructiveHint", "idempotentHint", "openWorldHint"] {
            assert!(ann.get(flag).and_then(Value::as_bool).is_some(), "missing {flag} on {}", def["name"]);
        }
    }
    for read_only_tool in [
        "pgarbor_schema",
        "pgarbor_explain",
        "pgarbor_branch_list",
        "pgarbor_branch_diff",
        "pgarbor_branch_status",
        "pgarbor_vector_search",
    ] {
        assert_eq!(tool_by_name(read_only_tool)["annotations"]["readOnlyHint"], true, "{read_only_tool}");
    }
    for destructive_tool in ["pgarbor_branch_delete", "pgarbor_branch_reset", "pgarbor_branch_undo"] {
        assert_eq!(tool_by_name(destructive_tool)["annotations"]["destructiveHint"], true, "{destructive_tool}");
    }
    for scratch_tool in ["pgarbor_migration_dry_run", "pgarbor_branch_ephemeral_query"] {
        assert_eq!(tool_by_name(scratch_tool)["annotations"]["destructiveHint"], false, "{scratch_tool}");
        assert_eq!(tool_by_name(scratch_tool)["annotations"]["idempotentHint"], false, "{scratch_tool}");
    }
    for confirm_tool in ["pgarbor_query", "pgarbor_branch_reset", "pgarbor_branch_undo", "pgarbor_branch_delete"] {
        assert_eq!(
            tool_by_name(confirm_tool)["inputSchema"]["properties"]["confirm_protected"]["type"],
            "boolean",
            "missing confirm_protected on {confirm_tool}"
        );
    }

    // 4. Query DDL + DML + SELECT + SQL error handling.
    let (is_err, _) = mcp.tool(
        "pgarbor_query",
        json!({ "sql": "CREATE TABLE notes (id int PRIMARY KEY, body text NOT NULL); INSERT INTO notes VALUES (1, 'hello'), (2, 'world'); CREATE VIEW note_ids AS SELECT id FROM notes; CREATE INDEX notes_body_idx ON notes (body)" }),
    );
    assert!(!is_err);

    let (is_err, q) = mcp.tool(
        "pgarbor_query",
        json!({ "sql": "SELECT id, body FROM notes ORDER BY id" }),
    );
    assert!(!is_err);
    assert_eq!(q["row_count"], 2);
    assert_eq!(q["columns"][0]["name"], "id");
    assert_eq!(q["rows"], json!([[1, "hello"], [2, "world"]]));

    let (is_err, sql_err) = mcp.tool("pgarbor_query", json!({ "sql": "SELECT * FROM missing_tbl" }));
    assert!(is_err);
    assert_eq!(sql_err["sqlstate"], "42P01");

    // 5. Create branch `feat` and write isolated data + schema change on `feat`.
    let (is_err, created) = mcp.tool("pgarbor_branch_create", json!({ "name": "feat", "from": "main" }));
    assert!(!is_err, "{created}");
    assert_eq!(created["name"], "feat");

    let (is_err, _) = mcp.tool(
        "pgarbor_query",
        json!({ "branch": "feat", "sql": "CREATE TABLE feat_only (k int PRIMARY KEY); INSERT INTO notes VALUES (3, 'branch-only')" }),
    );
    assert!(!is_err);

    // Main stays untouched; feat sees the new row.
    let (is_err, main_q) = mcp.tool("pgarbor_query", json!({ "branch": "main", "sql": "SELECT count(*) FROM notes" }));
    assert!(!is_err);
    assert_eq!(main_q["rows"][0][0], 2);

    let (is_err, feat_q) = mcp.tool("pgarbor_query", json!({ "branch": "feat", "sql": "SELECT count(*) FROM notes" }));
    assert!(!is_err);
    assert_eq!(feat_q["rows"][0][0], 3);

    // 6. Branch list + diff.
    let (is_err, branches) = mcp.tool("pgarbor_branch_list", json!({}));
    assert!(!is_err);
    let bnames: Vec<&str> = branches["branches"]
        .as_array()
        .expect("branches array")
        .iter()
        .map(|b| b["name"].as_str().expect("branch name"))
        .collect();
    assert!(bnames.contains(&"main") && bnames.contains(&"feat"), "{bnames:?}");

    let (is_err, diff) = mcp.tool("pgarbor_branch_diff", json!({ "from": "main", "to": "feat" }));
    assert!(!is_err, "{diff}");
    assert!(
        diff["rendered"].as_str().unwrap_or("").contains("feat_only"),
        "expected feat_only in diff: {diff}"
    );

    // 7. Schema introspection + EXPLAIN.
    let (is_err, schema) = mcp.tool("pgarbor_schema", json!({ "schema": "public", "branch": "main" }));
    assert!(!is_err, "{schema}");
    assert!(schema["tables"].as_array().expect("tables").iter().any(|t| t["name"] == "notes"), "{schema}");
    assert!(schema["views"].as_array().expect("views").iter().any(|v| v["name"] == "note_ids"), "{schema}");
    assert!(schema["indexes"].as_array().expect("indexes").iter().any(|i| i["name"] == "notes_body_idx"), "{schema}");

    let (is_err, exp) = mcp.tool("pgarbor_explain", json!({ "sql": "SELECT * FROM notes WHERE id = 1" }));
    assert!(!is_err, "{exp}");
    assert!(!exp["text"].as_str().unwrap_or("").is_empty(), "{exp}");

    // 8. Reset `feat` back to `main`.
    let (is_err, reset) = mcp.tool("pgarbor_branch_reset", json!({ "name": "feat", "to": "main" }));
    assert!(!is_err, "{reset}");
    let (is_err, feat_after) = mcp.tool("pgarbor_query", json!({ "branch": "feat", "sql": "SELECT count(*) FROM notes" }));
    assert!(!is_err);
    assert_eq!(feat_after["rows"][0][0], 2);

    // 8b. pgarbor_vector_search: cosine, l2, filter, iterative_scan, hybrid BM25+RRF, and mutation rejection.
    let (is_err, setup) = mcp.tool(
        "pgarbor_query",
        json!({
            "sql": "CREATE EXTENSION vector; \
                    CREATE TABLE docs (id int PRIMARY KEY, tag text NOT NULL, content text NOT NULL, emb vector(3)); \
                    INSERT INTO docs VALUES \
                      (1, 'db', 'postgres vector search hnsw index', '[1,0,0]'), \
                      (2, 'db', 'relational sql joins transactions', '[0.9,0.1,0]'), \
                      (3, 'ml', 'neural embedding cosine similarity', '[0,1,0]'), \
                      (4, 'db', 'hybrid bm25 rrf ranking search', '[0,0,1]'); \
                    CREATE INDEX docs_emb_hnsw ON docs USING hnsw (emb vector_cosine_ops);"
        }),
    );
    assert!(!is_err, "vector setup failed: {setup}");

    let (is_err, vs_cos) = mcp.tool(
        "pgarbor_vector_search",
        json!({
            "table": "docs",
            "vector_column": "emb",
            "query_vector": [1.0, 0.0, 0.0],
            "limit": 2,
            "metric": "cosine",
            "filter": "tag = 'db'",
            "iterative_scan": "relaxed_order"
        }),
    );
    assert!(!is_err, "cosine vector search failed: {vs_cos}");
    assert_eq!(vs_cos["row_count"], 2);
    assert_eq!(vs_cos["rows"][0][0], 1, "closest doc must be id=1: {vs_cos}");
    assert_eq!(vs_cos["hybrid"], false);

    let (is_err, vs_l2) = mcp.tool(
        "pgarbor_vector_search",
        json!({
            "table": "public.docs",
            "vector_column": "emb",
            "query_vector": [0.0, 1.0, 0.0],
            "limit": 1,
            "metric": "l2"
        }),
    );
    assert!(!is_err, "l2 vector search failed: {vs_l2}");
    assert_eq!(vs_l2["rows"][0][0], 3, "closest l2 doc must be id=3: {vs_l2}");

    let (is_err, vs_hybrid) = mcp.tool(
        "pgarbor_vector_search",
        json!({
            "table": "docs",
            "vector_column": "emb",
            "query_vector": [1.0, 0.0, 0.0],
            "limit": 4,
            "metric": "cosine",
            "text_column": "content",
            "text_query": "hybrid bm25 rrf"
        }),
    );
    assert!(!is_err, "hybrid vector search failed: {vs_hybrid}");
    assert_eq!(vs_hybrid["hybrid"], true);
    assert_eq!(vs_hybrid["row_count"], 4);
    let col_names: Vec<&str> = vs_hybrid["columns"]
        .as_array()
        .expect("columns")
        .iter()
        .map(|c| c["name"].as_str().expect("col name"))
        .collect();
    assert!(
        col_names.contains(&"distance") && col_names.contains(&"bm25_score") && col_names.contains(&"rrf_score"),
        "expected hybrid score columns in {col_names:?}"
    );

    // Mutating filter must be rejected.
    let (is_err, bad_filter) = mcp.tool(
        "pgarbor_vector_search",
        json!({
            "table": "docs",
            "vector_column": "emb",
            "query_vector": [1.0, 0.0, 0.0],
            "filter": "true; DROP TABLE docs"
        }),
    );
    assert!(is_err, "mutating filter must fail: {bad_filter}");
    assert_eq!(bad_filter["sqlstate"], "25006");

    let (is_err, bad_kw) = mcp.tool(
        "pgarbor_vector_search",
        json!({
            "table": "docs",
            "vector_column": "emb",
            "query_vector": [1.0, 0.0, 0.0],
            "filter": "id IN (DELETE FROM docs RETURNING id)"
        }),
    );
    assert!(is_err, "DELETE keyword in filter must fail: {bad_kw}");
    assert_eq!(bad_kw["sqlstate"], "25006");

    // 8c. pgarbor_branch_ephemeral_query: runs DDL/DML, captures results + diff, always deletes scratch branch.
    let (is_err, before_list) = mcp.tool("pgarbor_branch_list", json!({}));
    assert!(!is_err);
    let before_count = before_list["branches"].as_array().expect("branches").len();

    let (is_err, eph) = mcp.tool(
        "pgarbor_branch_ephemeral_query",
        json!({
            "from": "main",
            "sql": "CREATE TABLE sandbox_tbl (k int PRIMARY KEY, v text); INSERT INTO sandbox_tbl VALUES (42, 'ok'); SELECT k, v FROM sandbox_tbl"
        }),
    );
    assert!(!is_err, "ephemeral query failed: {eph}");
    assert_eq!(eph["deleted"], true);
    assert_eq!(eph["base_branch"], "main");
    assert_eq!(eph["rows"], json!([[42, "ok"]]));
    assert!(
        eph["diff"]["rendered"].as_str().unwrap_or("").contains("sandbox_tbl"),
        "expected sandbox_tbl in ephemeral diff: {eph}"
    );

    // Scratch branch must be deleted and main must remain untouched.
    let (is_err, after_list) = mcp.tool("pgarbor_branch_list", json!({}));
    assert!(!is_err);
    assert_eq!(
        after_list["branches"].as_array().expect("branches").len(),
        before_count,
        "scratch branch leaked: {after_list}"
    );
    let (is_err, main_missing) = mcp.tool("pgarbor_query", json!({ "branch": "main", "sql": "SELECT * FROM sandbox_tbl" }));
    assert!(is_err);
    assert_eq!(main_missing["sqlstate"], "42P01");

    // Even on SQL error, scratch branch must still be deleted.
    let (is_err, eph_err) = mcp.tool(
        "pgarbor_branch_ephemeral_query",
        json!({ "sql": "SELECT * FROM nonexistent_sandbox" }),
    );
    assert!(is_err);
    assert_eq!(eph_err["deleted"], true);
    assert_eq!(eph_err["sqlstate"], "42P01");
    let (is_err, after_err_list) = mcp.tool("pgarbor_branch_list", json!({}));
    assert!(!is_err);
    assert_eq!(after_err_list["branches"].as_array().expect("branches").len(), before_count);

    // 8d. pgarbor_migration_dry_run: added, modified, removed tables; unconditional cleanup on success & error.
    let (is_err, setup_drop) = mcp.tool(
        "pgarbor_query",
        json!({ "sql": "CREATE TABLE old_tmp (id int PRIMARY KEY)" }),
    );
    assert!(!is_err, "setup old_tmp failed: {setup_drop}");
    let (is_err, pre_dry_all) = mcp.tool("pgarbor_branch_list", json!({ "include_deleted": true }));
    assert!(!is_err);
    let pre_dry_count = pre_dry_all["branches"].as_array().expect("branches").len();

    let (is_err, dry_ok) = mcp.tool(
        "pgarbor_migration_dry_run",
        json!({
            "branch": "main",
            "sql": "CREATE TABLE dry_new (id int PRIMARY KEY); ALTER TABLE notes ADD COLUMN tag text; DROP TABLE old_tmp"
        }),
    );
    assert!(!is_err, "dry run failed: {dry_ok}");
    assert_eq!(dry_ok["ok"], true);
    assert!(dry_ok.get("error").is_none(), "expected no error: {dry_ok}");
    assert_eq!(dry_ok["statements_executed"], 3);
    assert_eq!(dry_ok["tables_added"], json!(["public.dry_new"]));
    assert_eq!(dry_ok["tables_removed"], json!(["public.old_tmp"]));
    assert_eq!(dry_ok["tables_modified"], json!(["public.notes"]));
    assert!(dry_ok["diff_summary"].as_str().unwrap_or("").contains("dry_new"));

    let (is_err, dry_err) = mcp.tool(
        "pgarbor_migration_dry_run",
        json!({ "sql": "CREATE TABLE dry_fail (id int); SELECT * FROM no_such_table_xyz" }),
    );
    assert!(!is_err, "dry run with bad SQL should return ok=false payload: {dry_err}");
    assert_eq!(dry_err["ok"], false);
    assert_eq!(dry_err["sqlstate"], "42P01");
    assert!(dry_err["error"].as_str().is_some_and(|s| !s.is_empty()));

    let (is_err, post_dry_all) = mcp.tool("pgarbor_branch_list", json!({ "include_deleted": true }));
    assert!(!is_err);
    assert_eq!(
        post_dry_all["branches"].as_array().expect("branches").len(),
        pre_dry_count,
        "dry-run scratch branch leaked: {post_dry_all}"
    );
    let (is_err, main_still_has_old) = mcp.tool("pgarbor_query", json!({ "branch": "main", "sql": "SELECT count(*) FROM old_tmp" }));
    assert!(!is_err, "main must still have old_tmp: {main_still_has_old}");

    // 8e. pgarbor_branch_status: all branches & single branch.
    let (is_err, status_all) = mcp.tool("pgarbor_branch_status", json!({}));
    assert!(!is_err, "branch status all failed: {status_all}");
    let status_items = status_all["branches"].as_array().expect("status branches");
    let main_status = status_items.iter().find(|b| b["name"] == "main").expect("main status");
    assert_eq!(main_status["is_default"], true);
    assert_eq!(main_status["protected"], true);
    assert!(main_status["head_seq"].as_u64().is_some());
    assert!(main_status["pages"]["pages"].as_u64().is_some());
    assert_eq!(main_status["diff_summary"]["has_fork_point"], false);

    // 8f. pgarbor_branch_undo: rewind to prior fork point while keeping safety backup branch.
    let (is_err, _) = mcp.tool("pgarbor_branch_create", json!({ "name": "undo_work", "from": "main" }));
    assert!(!is_err);
    let (is_err, _) = mcp.tool(
        "pgarbor_query",
        json!({ "branch": "undo_work", "sql": "CREATE TABLE undo_tbl (k int PRIMARY KEY); INSERT INTO notes VALUES (9, 'undo-me')" }),
    );
    assert!(!is_err);

    let (is_err, undo_status) = mcp.tool("pgarbor_branch_status", json!({ "branch": "undo_work" }));
    assert!(!is_err, "single branch status failed: {undo_status}");
    assert_eq!(undo_status["name"], "undo_work");
    assert_eq!(undo_status["parent"], "main");
    assert_eq!(undo_status["protected"], false);
    assert_eq!(undo_status["diff_summary"]["has_fork_point"], true);
    assert!(undo_status["diff_summary"]["rendered"].as_str().unwrap_or("").contains("undo_tbl"));

    let (is_err, undone) = mcp.tool(
        "pgarbor_branch_undo",
        json!({ "branch": "undo_work", "undo_backup": "undo_saved" }),
    );
    assert!(!is_err, "branch undo failed: {undone}");
    assert_eq!(undone["branch"], "undo_work");
    assert_eq!(undone["backup_branch"], "undo_saved");
    assert!(undone["restored_to"].as_str().is_some_and(|s| !s.is_empty()));

    let (is_err, after_undo) = mcp.tool("pgarbor_query", json!({ "branch": "undo_work", "sql": "SELECT count(*) FROM notes" }));
    assert!(!is_err);
    assert_eq!(after_undo["rows"][0][0], 2);
    let (is_err, backup_rows) = mcp.tool("pgarbor_query", json!({ "branch": "undo_saved", "sql": "SELECT count(*) FROM notes" }));
    assert!(!is_err);
    assert_eq!(backup_rows["rows"][0][0], 3);

    // Undo to explicit branch target works and saves another backup branch.
    let (is_err, reapplied) = mcp.tool(
        "pgarbor_branch_undo",
        json!({ "branch": "undo_work", "to": "undo_saved", "undo_backup": "undo_saved_2" }),
    );
    assert!(!is_err, "branch undo to branch failed: {reapplied}");
    assert_eq!(reapplied["restored_to"], "undo_saved");
    assert_eq!(reapplied["backup_branch"], "undo_saved_2");
    let (is_err, restored_rows) = mcp.tool("pgarbor_query", json!({ "branch": "undo_work", "sql": "SELECT count(*) FROM notes" }));
    assert!(!is_err);
    assert_eq!(restored_rows["rows"][0][0], 3);

    // Protected default branch refuses delete even with --allow-protected-writes.
    let (is_err, del_main) = mcp.tool("pgarbor_branch_delete", json!({ "branch": "main" }));
    assert!(is_err, "main delete should fail: {del_main}");

    // 8g. pgarbor_branch_delete removes non-default, non-protected branches cleanly.
    for b in ["undo_work", "undo_saved", "undo_saved_2"] {
        let (is_err, del) = mcp.tool("pgarbor_branch_delete", json!({ "branch": b }));
        assert!(!is_err, "branch delete {b} failed: {del}");
        assert_eq!(del["branch"], b);
        assert_eq!(del["deleted"], true);
    }
    let (is_err, del_missing) = mcp.tool("pgarbor_branch_delete", json!({ "branch": "no_such_branch" }));
    assert!(is_err);
    assert_eq!(del_missing["sqlstate"], "42704");

    let (is_err, status_missing) = mcp.tool("pgarbor_branch_status", json!({ "branch": "no_such_branch" }));
    assert!(is_err);
    assert_eq!(status_missing["sqlstate"], "42704");

    mcp.finish();

    // 9. Read-only mode enforcement.
    let mut ro = McpClient::spawn(&cli, &["--read-only"]);
    let _ = ro.call("initialize", json!({ "protocolVersion": "2024-11-05" }));

    let (is_err, q) = ro.tool("pgarbor_query", json!({ "sql": "SELECT count(*) FROM notes" }));
    assert!(!is_err, "{q}");
    assert_eq!(q["rows"][0][0], 2);

    let (is_err, ro_write) = ro.tool("pgarbor_query", json!({ "sql": "INSERT INTO notes VALUES (99, 'nope')" }));
    assert!(is_err, "read-only write must fail: {ro_write}");
    assert_eq!(ro_write["sqlstate"], "25006");

    let (is_err, ro_create) = ro.tool("pgarbor_branch_create", json!({ "name": "ro-branch" }));
    assert!(is_err, "read-only branch create must fail: {ro_create}");
    assert_eq!(ro_create["sqlstate"], "25006");

    let (is_err, ro_reset) = ro.tool("pgarbor_branch_reset", json!({ "name": "feat", "to": "main" }));
    assert!(is_err, "read-only branch reset must fail: {ro_reset}");
    assert_eq!(ro_reset["sqlstate"], "25006");

    let (is_err, ro_eph) = ro.tool("pgarbor_branch_ephemeral_query", json!({ "sql": "SELECT 1" }));
    assert!(is_err, "read-only ephemeral branch query must fail: {ro_eph}");
    assert_eq!(ro_eph["sqlstate"], "25006");

    let (is_err, ro_dry) = ro.tool("pgarbor_migration_dry_run", json!({ "sql": "SELECT 1" }));
    assert!(is_err, "read-only migration dry run must fail: {ro_dry}");
    assert_eq!(ro_dry["sqlstate"], "25006");

    let (is_err, ro_undo) = ro.tool("pgarbor_branch_undo", json!({ "branch": "feat", "to": "main" }));
    assert!(is_err, "read-only branch undo must fail: {ro_undo}");
    assert_eq!(ro_undo["sqlstate"], "25006");

    let (is_err, ro_del) = ro.tool("pgarbor_branch_delete", json!({ "branch": "feat" }));
    assert!(is_err, "read-only branch delete must fail: {ro_del}");
    assert_eq!(ro_del["sqlstate"], "25006");

    // Branch status and vector search stay allowed in read-only mode.
    let (is_err, ro_status) = ro.tool("pgarbor_branch_status", json!({ "branch": "main" }));
    assert!(!is_err, "read-only branch status should succeed: {ro_status}");
    assert_eq!(ro_status["name"], "main");

    let (is_err, ro_vs) = ro.tool(
        "pgarbor_vector_search",
        json!({ "table": "docs", "vector_column": "emb", "query_vector": [1.0, 0.0, 0.0], "limit": 1 }),
    );
    assert!(!is_err, "read-only vector search should succeed: {ro_vs}");
    assert_eq!(ro_vs["rows"][0][0], 1);

    ro.finish();
}

#[test]
fn branch_for_git_creates_and_reports_url_hint() {
    let cli = Cli::new();
    cli.init();

    let out = cli
        .command()
        .args([
            "--json",
            "branch",
            "for-git",
            "--db",
            path(&cli.db),
            "--git-branch",
            "feat/multi agent@v1",
            "--create",
            "--from",
            "main",
        ])
        .output()
        .expect("run branch for-git");
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let report: Value = serde_json::from_slice(&out.stdout).expect("for-git json");
    assert_eq!(report["branch"], "git/feat/multi-agent-v1");
    assert_eq!(report["prefix"], "git/");
    assert_eq!(report["from"], "main");
    assert_eq!(report["exists"], true);
    assert_eq!(report["created"], true);
    assert!(
        report["database_url"]
            .as_str()
            .unwrap_or("")
            .contains("postgres@git%2Ffeat%2Fmulti-agent-v1"),
        "unexpected database_url: {report}"
    );

    // Running again reports exists=true, created=false.
    let out2 = cli
        .command()
        .args([
            "--json",
            "branch",
            "for-git",
            "--db",
            path(&cli.db),
            "--git-branch",
            "feat/multi agent@v1",
            "--prefix",
            "git/",
            "--create",
        ])
        .output()
        .expect("run branch for-git again");
    assert!(out2.status.success());
    let report2: Value = serde_json::from_slice(&out2.stdout).expect("for-git json 2");
    assert_eq!(report2["exists"], true);
    assert_eq!(report2["created"], false);

    // Missing branch without --create reports exists=false without failing.
    let out3 = cli
        .command()
        .args([
            "--json",
            "branch",
            "for-git",
            "--db",
            path(&cli.db),
            "--git-branch",
            "chore/preview",
            "--prefix",
            "work/",
        ])
        .output()
        .expect("run branch for-git dry");
    assert!(out3.status.success());
    let report3: Value = serde_json::from_slice(&out3.stdout).expect("for-git json 3");
    assert_eq!(report3["branch"], "work/chore/preview");
    assert_eq!(report3["exists"], false);
    assert_eq!(report3["created"], false);
}

#[test]
fn mcp_protocol_resources_prompts_hybrid_protection_and_audit() {
    let cli = Cli::new();
    let audit_path = cli.dir.path().join("mcp-audit.jsonl");
    let audit_str = path(&audit_path);

    // Seed DB with protected-write override via CLI init + exec so MCP runs under default guard.
    cli.init();
    let seed = cli
        .command()
        .args([
            "exec",
            path(&cli.db),
            "-c",
            "CREATE TABLE items (id int PRIMARY KEY, label text NOT NULL); INSERT INTO items VALUES (1, 'alpha'), (2, 'beta');",
        ])
        .output()
        .expect("seed db");
    assert!(seed.status.success(), "stderr: {}", String::from_utf8_lossy(&seed.stderr));

    let mut mcp = McpClient::spawn(
        &cli,
        &["--protect", "staging", "--audit-log", audit_str],
    );

    // 1. Protocol version negotiation across all supported versions + fallback.
    for ver in ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"] {
        let resp = mcp.call("initialize", json!({ "protocolVersion": ver }));
        assert_eq!(resp["result"]["protocolVersion"], ver);
    }
    let fallback = mcp.call("initialize", json!({ "protocolVersion": "2099-01-01" }));
    assert_eq!(fallback["result"]["protocolVersion"], "2025-11-25");

    // 2. Hybrid protected-branch guard on default protected `main`.
    let (is_err, ro_main) = mcp.tool("pgarbor_query", json!({ "sql": "SELECT count(*) FROM items" }));
    assert!(!is_err, "read on protected main should succeed: {ro_main}");
    assert_eq!(ro_main["rows"][0][0], 2);

    let secret = "s3cr3t-pw-do-not-log";
    let (is_err, blocked_main) = mcp.tool(
        "pgarbor_query",
        json!({ "sql": format!("INSERT INTO items VALUES (99, '{secret}')") }),
    );
    assert!(is_err, "unconfirmed write on protected main must be refused: {blocked_main}");
    assert_eq!(blocked_main["protected"], true);
    assert_eq!(blocked_main["sqlstate"], "25006");
    let hint = blocked_main["hint"].as_str().unwrap_or("");
    assert!(hint.contains("pgarbor_branch_create"), "{blocked_main}");
    assert!(hint.contains("pgarbor_migration_dry_run"), "{blocked_main}");
    assert!(hint.contains("confirm_protected"), "{blocked_main}");

    let (is_err, blocked_explain) = mcp.tool(
        "pgarbor_explain",
        json!({ "sql": "DELETE FROM items WHERE id = 1", "analyze": true }),
    );
    assert!(is_err, "mutating EXPLAIN ANALYZE on main must be refused: {blocked_explain}");
    assert_eq!(blocked_explain["protected"], true);

    let (is_err, blocked_undo) = mcp.tool(
        "pgarbor_branch_undo",
        json!({ "branch": "main" }),
    );
    assert!(is_err, "unconfirmed undo on main must be refused: {blocked_undo}");
    assert_eq!(blocked_undo["protected"], true);

    // Safe tools work freely on protected `main`.
    let (is_err, dry_main) = mcp.tool(
        "pgarbor_migration_dry_run",
        json!({ "branch": "main", "sql": "ALTER TABLE items ADD COLUMN extra text" }),
    );
    assert!(!is_err, "dry run on protected main failed: {dry_main}");
    assert_eq!(dry_main["ok"], true);
    assert_eq!(dry_main["tables_modified"], json!(["public.items"]));

    let (is_err, eph_main) = mcp.tool(
        "pgarbor_branch_ephemeral_query",
        json!({ "from": "main", "sql": "INSERT INTO items VALUES (5, 'eph'); SELECT count(*) FROM items" }),
    );
    assert!(!is_err, "ephemeral query on protected main failed: {eph_main}");
    assert_eq!(eph_main["rows"][0][0], 3);
    assert_eq!(eph_main["deleted"], true);

    // Create unprotected `work` and CLI-protected `staging` freely off `main`.
    let (is_err, _) = mcp.tool("pgarbor_branch_create", json!({ "name": "work", "from": "main" }));
    assert!(!is_err);
    let (is_err, _) = mcp.tool("pgarbor_branch_create", json!({ "name": "staging", "from": "main" }));
    assert!(!is_err);

    // CLI `--protect staging` guards `staging` even though its DB flag is unprotected.
    let (is_err, staging_blocked) = mcp.tool(
        "pgarbor_query",
        json!({ "branch": "staging", "sql": "INSERT INTO items VALUES (3, 'nope')" }),
    );
    assert!(is_err, "CLI-protected staging write must be refused: {staging_blocked}");
    assert_eq!(staging_blocked["protected"], true);

    let (is_err, staging_del_blocked) = mcp.tool("pgarbor_branch_delete", json!({ "branch": "staging" }));
    assert!(is_err, "CLI-protected staging delete must be refused: {staging_del_blocked}");
    assert_eq!(staging_del_blocked["protected"], true);

    let (is_err, staging_del_ok) = mcp.tool(
        "pgarbor_branch_delete",
        json!({ "branch": "staging", "confirm_protected": true }),
    );
    assert!(!is_err, "confirmed delete of non-default protected branch failed: {staging_del_ok}");
    assert_eq!(staging_del_ok["deleted"], true);

    // 3. Unprotected branch auto-creates `undo_snapshot` and is 1-call undoable.
    let (is_err, wrote) = mcp.tool(
        "pgarbor_query",
        json!({ "branch": "work", "sql": "CREATE TABLE work_extra (k int PRIMARY KEY); INSERT INTO items VALUES (3, 'gamma')" }),
    );
    assert!(!is_err, "write on work failed: {wrote}");
    let undo_snap = wrote["undo_snapshot"].as_str().expect("undo_snapshot label").to_string();
    assert!(undo_snap.starts_with("mcp-before-"), "unexpected snapshot label: {undo_snap}");

    let (is_err, work_cnt) = mcp.tool("pgarbor_query", json!({ "branch": "work", "sql": "SELECT count(*) FROM items" }));
    assert!(!is_err);
    assert_eq!(work_cnt["rows"][0][0], 3);

    // Confirmed write on protected `main` also works and emits `undo_snapshot`.
    let (is_err, confirmed_main) = mcp.tool(
        "pgarbor_query",
        json!({ "branch": "main", "sql": "INSERT INTO items VALUES (10, 'confirmed')", "confirm_protected": true }),
    );
    assert!(!is_err, "confirmed write on main failed: {confirmed_main}");
    assert!(confirmed_main["undo_snapshot"].as_str().is_some_and(|s| s.starts_with("mcp-before-")));

    // 4. Resources & Resource Templates.
    let res_list = mcp.call("resources/list", json!({}));
    let uris: Vec<&str> = res_list["result"]["resources"]
        .as_array()
        .expect("resources array")
        .iter()
        .filter_map(|r| r["uri"].as_str())
        .collect();
    assert!(uris.contains(&"pgarbor://status"));
    assert!(uris.contains(&"pgarbor://branches"));
    assert!(uris.contains(&"pgarbor://schema/main"));

    let tpl_list = mcp.call("resources/templates/list", json!({}));
    let tpls: Vec<&str> = tpl_list["result"]["resourceTemplates"]
        .as_array()
        .expect("resourceTemplates array")
        .iter()
        .filter_map(|t| t["uriTemplate"].as_str())
        .collect();
    assert_eq!(
        tpls,
        vec![
            "pgarbor://schema/{branch}",
            "pgarbor://table/{branch}/{table}",
            "pgarbor://diff/{branch}"
        ]
    );

    let read_res = |mcp: &mut McpClient, uri: &str| -> Value {
        let resp = mcp.call("resources/read", json!({ "uri": uri }));
        assert!(resp.get("error").is_none(), "resources/read {uri} failed: {resp}");
        let item = &resp["result"]["contents"][0];
        assert_eq!(item["uri"], uri);
        assert_eq!(item["mimeType"], "application/json");
        serde_json::from_str(item["text"].as_str().expect("resource text")).expect("resource JSON")
    };
    let status_doc = read_res(&mut mcp, "pgarbor://status");
    assert_eq!(status_doc["default_branch"], "main");
    let branches_doc = read_res(&mut mcp, "pgarbor://branches");
    assert!(branches_doc["branches"].as_array().expect("branches").iter().any(|b| b["name"] == "work"));
    let schema_doc = read_res(&mut mcp, "pgarbor://schema/work");
    assert!(schema_doc["tables"].as_array().expect("tables").iter().any(|t| t["name"] == "work_extra"));
    let table_doc = read_res(&mut mcp, "pgarbor://table/main/items");
    assert_eq!(table_doc["table"], "items");
    assert_eq!(table_doc["row_count"], 3);
    let table_qual = read_res(&mut mcp, "pgarbor://table/main/public.items");
    assert_eq!(table_qual["schema"], "public");
    let diff_doc = read_res(&mut mcp, "pgarbor://diff/work");
    assert_eq!(diff_doc["has_fork_point"], true);
    assert!(diff_doc["rendered"].as_str().unwrap_or("").contains("work_extra"));

    let missing_res = mcp.call("resources/read", json!({ "uri": "pgarbor://table/main/no_such_tbl" }));
    assert_eq!(missing_res["error"]["code"], -32002);
    let bad_res = mcp.call("resources/read", json!({ "uri": "pgarbor://table/main/bad;drop" }));
    assert_eq!(bad_res["error"]["code"], -32602);

    // 5. Undo `work` using auto-created `undo_snapshot`, and confirm `branch_reset` emits `undo_snapshot`.
    let (is_err, undone) = mcp.tool("pgarbor_branch_undo", json!({ "branch": "work", "to": undo_snap }));
    assert!(!is_err, "undo via auto snapshot failed: {undone}");
    let (is_err, work_restored) = mcp.tool("pgarbor_query", json!({ "branch": "work", "sql": "SELECT count(*) FROM items" }));
    assert!(!is_err);
    assert_eq!(work_restored["rows"][0][0], 2);

    let (is_err, reset_res) = mcp.tool("pgarbor_branch_reset", json!({ "name": "work", "to": "main" }));
    assert!(!is_err, "reset failed: {reset_res}");
    assert!(reset_res["undo_snapshot"].as_str().is_some_and(|s| s.starts_with("mcp-before-")));

    // 6. Prompts.
    let plist = mcp.call("prompts/list", json!({}));
    let pnames: Vec<&str> = plist["result"]["prompts"]
        .as_array()
        .expect("prompts")
        .iter()
        .filter_map(|p| p["name"].as_str())
        .collect();
    assert_eq!(
        pnames,
        vec!["safe-migration", "debug-slow-query", "review-branch-diff", "semantic-search"]
    );
    let p_mig = mcp.call("prompts/get", json!({ "name": "safe-migration", "arguments": { "migration_sql": "ALTER TABLE items ADD COLUMN v int" } }));
    assert!(p_mig["result"]["messages"][0]["content"]["text"].as_str().unwrap_or("").contains("pgarbor_migration_dry_run"));
    let p_dbg = mcp.call("prompts/get", json!({ "name": "debug-slow-query", "arguments": { "sql": "SELECT * FROM items" } }));
    assert!(p_dbg["result"]["messages"][0]["content"]["text"].as_str().unwrap_or("").contains("pgarbor_explain"));
    let p_rev = mcp.call("prompts/get", json!({ "name": "review-branch-diff", "arguments": { "from": "main", "to": "work" } }));
    assert!(p_rev["result"]["messages"][0]["content"]["text"].as_str().unwrap_or("").contains("pgarbor_branch_diff"));
    let p_sem = mcp.call("prompts/get", json!({ "name": "semantic-search", "arguments": { "table": "items", "query": "alpha", "text_column": "label" } }));
    assert!(p_sem["result"]["messages"][0]["content"]["text"].as_str().unwrap_or("").contains("pgarbor_vector_search"));
    let p_bad = mcp.call("prompts/get", json!({ "name": "safe-migration", "arguments": {} }));
    assert_eq!(p_bad["error"]["code"], -32602);
    let p_unknown = mcp.call("prompts/get", json!({ "name": "nope" }));
    assert_eq!(p_unknown["error"]["code"], -32602);

    mcp.finish();

    // 7. Audit log records metadata without logging secrets or SQL text.
    let audit_raw = std::fs::read_to_string(&audit_path).expect("read audit log");
    assert!(!audit_raw.contains(secret), "audit log leaked SQL literal: {audit_raw}");
    assert!(!audit_raw.contains("INSERT INTO"), "audit log leaked SQL statement: {audit_raw}");
    let entries: Vec<Value> = audit_raw
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid audit jsonl"))
        .collect();
    assert!(entries.iter().any(|e| {
        e["tool"] == "pgarbor_query"
            && e["branch"] == "main"
            && e["is_protected"] == true
            && e["is_error"] == true
            && e["timestamp_ms"].is_u64()
            && e["duration_ms"].is_u64()
    }));
    assert!(entries.iter().any(|e| {
        e["tool"] == "pgarbor_query"
            && e["branch"] == "work"
            && e["is_protected"] == false
            && e["is_error"] == false
            && e["undo_snapshot"].as_str().is_some_and(|s| s.starts_with("mcp-before-"))
    }));
}

#[test]
fn mcp_setup_prints_and_writes_client_configs() {
    let cli = Cli::new();
    let fake_home = cli.dir.path().join("home");
    let fake_cwd = cli.dir.path().join("proj");
    std::fs::create_dir_all(&fake_home).unwrap();
    std::fs::create_dir_all(&fake_cwd).unwrap();

    // Printing config works without creating the database file.
    for client in ["claude", "cursor", "codex", "windsurf", "vscode", "all"] {
        let out = cli
            .command()
            .current_dir(&fake_cwd)
            .env("HOME", &fake_home)
            .args([
                "mcp",
                path(&cli.db),
                "--setup",
                client,
                "--branch",
                "dev",
                "--protect",
                "release",
                "--read-only",
            ])
            .output()
            .expect("run mcp --setup");
        assert!(out.status.success(), "setup {client} stderr: {}", String::from_utf8_lossy(&out.stderr));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("pgarbor"), "setup {client} missing pgarbor: {stdout}");
        assert!(stdout.contains("--protect"), "setup {client} missing --protect: {stdout}");
        assert!(stdout.contains("release"), "setup {client} missing release: {stdout}");
        assert!(stdout.contains("--read-only"), "setup {client} missing --read-only: {stdout}");
    }
    assert!(!cli.db.exists(), "--setup must not create db file");

    // Pre-seed existing JSON and TOML files to verify merge preserves unrelated servers.
    std::fs::write(
        fake_cwd.join(".mcp.json"),
        r#"{"mcpServers":{"other":{"command":"echo","args":["hi"]}}}"#,
    )
    .unwrap();
    std::fs::create_dir_all(fake_home.join(".codex")).unwrap();
    std::fs::write(
        fake_home.join(".codex").join("config.toml"),
        "[mcp_servers.other]\ncommand = \"echo\"\nargs = [\"hi\"]\n",
    )
    .unwrap();

    let write_out = cli
        .command()
        .current_dir(&fake_cwd)
        .env("HOME", &fake_home)
        .args(["--json", "mcp", path(&cli.db), "--setup", "all", "--write"])
        .output()
        .expect("run mcp --setup all --write");
    assert!(write_out.status.success(), "stderr: {}", String::from_utf8_lossy(&write_out.stderr));
    let summary: Value = serde_json::from_slice(&write_out.stdout).expect("setup write json");
    assert_eq!(summary["written"].as_array().expect("written").len(), 5);

    let claude_json: Value = serde_json::from_str(&std::fs::read_to_string(fake_cwd.join(".mcp.json")).unwrap()).unwrap();
    assert!(claude_json["mcpServers"]["other"].is_object());
    assert!(claude_json["mcpServers"]["pgarbor"]["command"].is_string());

    let vscode_json: Value = serde_json::from_str(&std::fs::read_to_string(fake_cwd.join(".vscode/mcp.json")).unwrap()).unwrap();
    assert_eq!(vscode_json["servers"]["pgarbor"]["type"], "stdio");

    let codex_toml = std::fs::read_to_string(fake_home.join(".codex/config.toml")).unwrap();
    assert!(codex_toml.contains("[mcp_servers.other]"), "{codex_toml}");
    assert!(codex_toml.contains("[mcp_servers.pgarbor]"), "{codex_toml}");
    assert!(fake_home.join(".cursor/mcp.json").exists());
    assert!(fake_home.join(".codeium/windsurf/mcp_config.json").exists());
}
