//! Integration tests for `pgarbor migrate check`, `pgarbor diff-sql`, and `pgarbor plan-diff`.
use crate::support;
use support::*;

#[test]
fn migrate_check_safe_migration_passes_and_cleans_up_scratch_branch() {
    let c = Cli::new();
    c.init();
    c.sql(
        "main",
        "CREATE TABLE users (id int PRIMARY KEY, email text);
         INSERT INTO users VALUES (1, 'a@example.com'), (2, 'b@example.com');",
    );

    let mig = c.dir.path().join("safe.sql");
    std::fs::write(
        &mig,
        "ALTER TABLE users ADD COLUMN nickname text;
         INSERT INTO users (id, email, nickname) VALUES (3, 'c@example.com', 'cee');",
    )
    .expect("write migration");

    let out = c.run(&[
        "--json",
        "migrate",
        "check",
        path(&mig),
        "--db",
        path(&c.db),
        "--branch",
        "main",
        "--strict",
    ]);
    code(&out, 0);
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json report");
    assert_eq!(report["ok"], true, "{report}");
    assert_eq!(report["sql_ok"], true, "{report}");
    assert_eq!(report["scratch_deleted"], true, "{report}");
    assert_eq!(report["high_hazards"], 0, "{report}");
    assert!(
        report["schema"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|ch| ch["name"] == "public.users.nickname")),
        "{report}"
    );
    let delta = report["row_deltas"]
        .as_array()
        .and_then(|arr| arr.iter().find(|d| d["table"] == "public.users"))
        .expect("users row delta");
    assert_eq!(delta["before"], 2);
    assert_eq!(delta["after"], 3);
    assert_eq!(delta["delta"], 1);

    // Scratch branch must be deleted AND purged (not visible even with --all).
    let branches = c.run(&["--json", "branch", "list", "--all", "--db", path(&c.db)]);
    code(&branches, 0);
    let list: serde_json::Value = serde_json::from_slice(&branches.stdout).expect("branches json");
    let names: Vec<&str> = list["branches"]
        .as_array()
        .expect("branches array")
        .iter()
        .filter_map(|b| b["name"].as_str())
        .collect();
    assert_eq!(names, vec!["main"], "scratch branch leaked: {names:?}");

    // Source branch main must be untouched.
    let rows = c.rows("main", "SELECT count(*) FROM users");
    assert_eq!(rows, serde_json::json!([[2]]));
}

#[test]
fn migrate_check_strict_rejects_high_hazard_and_cleans_up() {
    let c = Cli::new();
    c.init();
    c.sql("main", "CREATE TABLE items (id int PRIMARY KEY, note text);");

    let mig = c.dir.path().join("drop_col.sql");
    std::fs::write(&mig, "ALTER TABLE items DROP COLUMN note;").expect("write migration");

    // Without --strict: succeeds with hazard warning.
    let ok_out = c.run(&["--json", "migrate", "check", path(&mig), "--db", path(&c.db)]);
    code(&ok_out, 0);
    let ok_rep: serde_json::Value = serde_json::from_slice(&ok_out.stdout).expect("json");
    assert_eq!(ok_rep["high_hazards"], 1);
    assert_eq!(ok_rep["ok"], true);

    // With --strict: exits non-zero and still cleans up scratch branch.
    let strict_out = c.run(&[
        "--json",
        "migrate",
        "check",
        path(&mig),
        "--db",
        path(&c.db),
        "--strict",
    ]);
    code(&strict_out, 1);
    let strict_rep: serde_json::Value = serde_json::from_slice(&strict_out.stdout).expect("json");
    assert_eq!(strict_rep["sql_ok"], true);
    assert_eq!(strict_rep["high_hazards"], 1);
    assert_eq!(strict_rep["scratch_deleted"], true);
    assert_eq!(strict_rep["ok"], false);

    let branches = c.run(&["--json", "branch", "list", "--all", "--db", path(&c.db)]);
    code(&branches, 0);
    let list: serde_json::Value = serde_json::from_slice(&branches.stdout).expect("branches json");
    assert_eq!(list["branches"].as_array().map(|a| a.len()), Some(1), "{list}");
}

#[test]
fn migrate_check_sql_error_exits_nonzero_and_purges_scratch_branch() {
    let c = Cli::new();
    c.init();
    c.sql("main", "CREATE TABLE t (id int PRIMARY KEY);");

    let mig = c.dir.path().join("broken.sql");
    std::fs::write(&mig, "ALTER TABLE nonexistent ADD COLUMN x int;").expect("write migration");

    let out = c.run(&["--json", "migrate", "check", path(&mig), "--db", path(&c.db)]);
    code(&out, 1);
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(report["sql_ok"], false, "{report}");
    assert_eq!(report["scratch_deleted"], true, "{report}");
    assert!(report["error"]["sqlstate"].is_string(), "{report}");

    let branches = c.run(&["--json", "branch", "list", "--all", "--db", path(&c.db)]);
    code(&branches, 0);
    let list: serde_json::Value = serde_json::from_slice(&branches.stdout).expect("branches json");
    assert_eq!(list["branches"].as_array().map(|a| a.len()), Some(1), "{list}");
}

#[test]
fn diff_sql_emits_runnable_ddl_that_recreates_branch_changes() {
    let c = Cli::new();
    c.init();
    c.sql(
        "main",
        "CREATE TABLE accounts (id int PRIMARY KEY, age int, old_col text);",
    );
    code(&c.run(&["branch", "create", "feat", "--from", "main", "--db", path(&c.db)]), 0);
    c.sql(
        "feat",
        "CREATE TABLE sessions (id int PRIMARY KEY, account_id int NOT NULL);
         ALTER TABLE accounts ADD COLUMN email text NOT NULL DEFAULT '';
         ALTER TABLE accounts ALTER COLUMN age TYPE bigint;
         ALTER TABLE accounts DROP COLUMN old_col;
         CREATE INDEX idx_sessions_account ON sessions (account_id);
         CREATE INDEX idx_accounts_email ON accounts (email);",
    );

    let out = c.run(&["diff-sql", "feat", "--against", "main", "--db", path(&c.db)]);
    code(&out, 0);
    let ddl = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(ddl.contains("-- branch: feat (commit "), "{ddl}");
    assert!(ddl.contains("-- base: branch \"main\" (commit "), "{ddl}");
    assert!(ddl.contains("CREATE TABLE public.sessions"), "{ddl}");
    assert!(ddl.contains("ALTER TABLE public.accounts ADD COLUMN email text"), "{ddl}");
    assert!(ddl.contains("ALTER TABLE public.accounts ALTER COLUMN age TYPE bigint;"), "{ddl}");
    assert!(ddl.contains("ALTER TABLE public.accounts DROP COLUMN old_col;"), "{ddl}");
    assert!(ddl.contains("CREATE INDEX idx_sessions_account"), "{ddl}");
    assert!(ddl.contains("CREATE INDEX idx_accounts_email"), "{ddl}");

    // Apply the emitted DDL onto a fresh branch forked from main and verify zero remaining diff!
    let ddl_file = c.dir.path().join("diff.sql");
    std::fs::write(&ddl_file, &ddl).expect("write diff.sql");
    code(&c.run(&["branch", "create", "replay", "--from", "main", "--db", path(&c.db)]), 0);
    code(&c.run(&["exec", path(&c.db), "--branch", "replay", "-f", path(&ddl_file)]), 0);
    let after = c.run(&["--json", "branch", "diff", "replay", "--against", "feat", "--db", path(&c.db)]);
    code(&after, 0);
    let diff_json: serde_json::Value = serde_json::from_slice(&after.stdout).expect("diff json");
    assert_eq!(diff_json["schema"].as_array().map(|a| a.len()), Some(0), "{diff_json}\nddl:\n{ddl}");
}

#[test]
fn plan_diff_detects_index_to_seq_scan_regression() {
    let c = Cli::new();
    c.init();
    c.sql(
        "main",
        "CREATE TABLE events (id int PRIMARY KEY, tenant int, payload text);
         INSERT INTO events SELECT g, g % 100, repeat('x', 40) FROM generate_series(1, 500) g;
         CREATE INDEX idx_events_tenant ON events (tenant);
         ANALYZE events;",
    );
    code(&c.run(&["branch", "create", "no_idx", "--from", "main", "--db", path(&c.db)]), 0);
    c.sql("no_idx", "DROP INDEX idx_events_tenant;");

    let out = c.run(&[
        "--json",
        "plan-diff",
        "main",
        "no_idx",
        "--sql",
        "SELECT id FROM events WHERE tenant = 7",
        "--db",
        path(&c.db),
        "--analyze",
    ]);
    code(&out, 0);
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).expect("plan-diff json");
    assert_eq!(report["any_shape_change"], true, "{report}");
    assert_eq!(report["any_regression"], true, "{report}");
    let entry = &report["entries"][0];
    assert_eq!(entry["shape_changed"], true, "{entry}");
    assert_eq!(entry["regressed"], true, "{entry}");
    assert!(entry["branch_a"]["execution_time_ms"].is_number(), "{entry}");
    assert!(entry["branch_b"]["execution_time_ms"].is_number(), "{entry}");

    // Human mode also runs cleanly and prints REGRESSION.
    let human = c.run(&[
        "plan-diff",
        "main",
        "no_idx",
        "--sql",
        "SELECT id FROM events WHERE tenant = 7",
        "--db",
        path(&c.db),
    ]);
    code(&human, 0);
    let text = String::from_utf8_lossy(&human.stdout);
    assert!(text.contains("REGRESSION") || text.contains("CHANGE"), "{text}");
}
