use serde_json::{json, Value};

use super::McpClient;
use crate::support::{path, Cli};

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
