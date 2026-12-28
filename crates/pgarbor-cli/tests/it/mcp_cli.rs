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
    let mut mcp = McpClient::spawn(&cli, &["--create"]);

    // 1. Initialize + initialized notification (must emit no response) + ping.
    let init = mcp.call(
        "initialize",
        json!({ "protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": { "name": "test", "version": "0.1" } }),
    );
    assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
    assert!(init["result"]["capabilities"]["tools"].is_object());
    assert_eq!(init["result"]["serverInfo"]["name"], "pgarbor-mcp");

    mcp.send_raw(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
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

    // 3. tools/list advertises all 9 tools.
    let list = mcp.call("tools/list", json!({}));
    let tool_names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|t| t["name"].as_str().expect("tool name"))
        .collect();
    assert_eq!(tool_names.len(), 9, "expected 9 MCP tools, got {tool_names:?}");
    for expected in [
        "pgarbor_query",
        "pgarbor_schema",
        "pgarbor_explain",
        "pgarbor_branch_list",
        "pgarbor_branch_create",
        "pgarbor_branch_diff",
        "pgarbor_branch_reset",
        "pgarbor_vector_search",
        "pgarbor_branch_ephemeral_query",
    ] {
        assert!(tool_names.contains(&expected), "missing tool {expected} in {tool_names:?}");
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

    // Vector search stays allowed in read-only mode.
    let (is_err, ro_vs) = ro.tool(
        "pgarbor_vector_search",
        json!({ "table": "docs", "vector_column": "emb", "query_vector": [1.0, 0.0, 0.0], "limit": 1 }),
    );
    assert!(!is_err, "read-only vector search should succeed: {ro_vs}");
    assert_eq!(ro_vs["rows"][0][0], 1);

    ro.finish();
}
