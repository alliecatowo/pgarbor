use super::*;
use super::mcp_branch::{call_branch_ephemeral_query, call_migration_dry_run};
use super::mcp_resources::{decode_uri_segment, encode_uri_segment};
use super::mcp_setup::merge_codex_toml;
use super::mcp_tools::{call_explain, call_query};

#[test]
fn classifies_read_only_and_mutating_sql() {
    assert!(is_read_only_sql("SELECT 1"));
    assert!(is_read_only_sql("  /* nested /* comment */ */ SELECT * FROM t; -- done\n"));
    assert!(is_read_only_sql("SELECT 'DROP TABLE x; DELETE FROM y' AS s"));
    assert!(is_read_only_sql("SELECT $$INSERT INTO t VALUES (1)$$"));
    assert!(is_read_only_sql("SELECT \"delete\", \"update\" FROM notes"));
    assert!(is_read_only_sql("SELECT CASE WHEN a = 1 THEN 'ok' ELSE 'no' END FROM t"));
    assert!(is_read_only_sql("WITH c AS (SELECT 1 AS n) SELECT * FROM c"));
    assert!(is_read_only_sql("VALUES (1), (2)"));
    assert!(is_read_only_sql("SHOW search_path"));
    assert!(is_read_only_sql("EXPLAIN SELECT * FROM notes"));
    assert!(is_read_only_sql("SELECT 1; SELECT 2;"));
    assert!(is_read_only_sql("   -- comment only"));

    assert!(!is_read_only_sql("INSERT INTO t VALUES (1)"));
    assert!(!is_read_only_sql("UPDATE t SET a = 1"));
    assert!(!is_read_only_sql("DELETE FROM t"));
    assert!(!is_read_only_sql("CREATE TABLE t (id int)"));
    assert!(!is_read_only_sql("ALTER TABLE t ADD COLUMN b text"));
    assert!(!is_read_only_sql("DROP TABLE t"));
    assert!(!is_read_only_sql("TRUNCATE t"));
    assert!(!is_read_only_sql("SELECT 1 INTO new_tbl"));
    assert!(!is_read_only_sql("SELECT 1; DROP TABLE t"));
    assert!(!is_read_only_sql("WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d"));
    assert!(!is_read_only_sql("EXPLAIN ANALYZE SELECT 1"));
    assert!(!is_read_only_sql("SELECT * FROM t FOR SHARE"));
    assert!(!is_read_only_sql("SELECT * FROM t FOR UPDATE"));
    assert!(!is_read_only_sql("SET search_path = public"));
    assert!(!is_read_only_sql("BEGIN; SELECT 1; COMMIT"));
    assert!(!is_read_only_sql("SELECT 'unterminated"));
    assert!(!is_read_only_sql("SELECT /* unterminated"));
    assert!(!is_read_only_sql("SELECT $$unterminated"));
    assert!(!is_read_only_sql("SELECT set_config('default_transaction_read_only', 'off', false)"));
    assert!(!is_read_only_sql("SELECT pg_catalog.set_config('a', 'b', false)"));
    assert!(!is_read_only_sql("SELECT pgarbor_delete_branch('main')"));
    assert!(!is_read_only_sql("SELECT pgarbor_reset_branch('main', 'x')"));
    assert!(!is_read_only_sql("SELECT pgarbor_rename_branch('main', 'x')"));
    assert!(!is_read_only_sql("SELECT pgarbor_create_branch('x', 'main')"));
    assert!(!is_read_only_sql("SELECT nextval('s')"));
    assert!(!is_read_only_sql("SELECT setval('s', 1)"));
    assert!(!is_read_only_sql("SELECT lo_unlink(1)"));
    assert!(!is_read_only_sql("SELECT pg_create_logical_replication_slot('s', 'pgoutput')"));
    assert!(!is_read_only_sql("SELECT pg_terminate_backend(1)"));
    for f in [
        "pgarbor_create_branch_at('x','0/1')", "pgarbor_reset_branch_to_snapshot('x','s')",
        "pgarbor_rewind_branch('x','0/1')", "pgarbor_create_snapshot('x','s')",
        "pgarbor_read_csv('/etc/passwd')", "pgarbor_read_jsonl('/etc/passwd')",
        "pgarbor_file_schema('/etc/passwd')", "pg_read_file('/etc/passwd')",
        "pg_read_binary_file('/etc/passwd')", "pg_ls_dir('.')", "pg_advisory_lock(1)",
        "pg_advisory_xact_lock(1)", "pg_try_advisory_lock(1)", "pg_try_advisory_xact_lock(1)",
        "pg_cancel_backend(1)", "lo_import('/etc/passwd')", "lo_export(1,'/tmp/x')",
        "lo_create(0)", "lo_unlink(1)", "pg_stat_reset()",
        "lo_creat", "lo_from_bytea", "lo_put", "lo_truncate", "lo_truncate64",
        "pg_notify", "pg_reload_conf", "pg_rotate_logfile", "pg_stat_file",
        "pg_ls_logdir", "pg_ls_waldir", "pg_ls_tmpdir", "pg_ls_replslotdir",
        "pg_ls_archive_statusdir", "pg_ls_logicalmapdir", "pg_ls_logicalsnapdir",
        "pg_ls_summariesdir", "pg_advisory_lock_shared", "pg_advisory_xact_lock_shared",
        "pg_advisory_unlock", "pg_advisory_unlock_shared", "pg_advisory_unlock_all",
        "query_to_xml_and_xmlschema", "query_to_xmlschema",
    ] {
        let call = if f.contains('(') { f.to_string() } else { format!("{f}()") };
        assert!(!is_read_only_sql(&format!("SELECT {call}")), "expected blocked: {f}");
    }
    assert!(!is_read_only_sql("SELECT \"pgarbor_delete_branch\"('main')"));
    assert!(!is_read_only_sql("SELECT \"set_config\"('a','b',false)"));
    assert!(contains_branch_mutation_sql("SELECT \"pgarbor_reset_branch\"('main','dev')"));
    assert!(contains_branch_mutation_sql("SELECT \"pgarbor_create_branch_at\"('x','0/1')"));
    assert!(contains_branch_mutation_sql("SELECT 'pgarbor_delete_branch(''main'')'"));
    assert!(contains_branch_mutation_sql("DO $$ BEGIN PERFORM pgarbor_delete_branch('main'); END $$"));
    assert!(contains_branch_mutation_sql("DO $$ BEGIN NULL; END $$"));
    assert!(contains_branch_mutation_sql("CREATE FUNCTION f() RETURNS void AS $$ SELECT 1 $$ LANGUAGE sql"));
    assert!(contains_branch_mutation_sql("CREATE OR REPLACE PROCEDURE p() AS $$ BEGIN END $$ LANGUAGE plpgsql"));
    assert!(contains_branch_mutation_sql("PREPARE q AS SELECT 1"));
    assert!(contains_branch_mutation_sql("EXECUTE q"));
    assert!(contains_branch_mutation_sql("CALL p()"));
    assert!(contains_branch_mutation_sql("COPY t FROM PROGRAM 'id'"));
    assert!(contains_branch_mutation_sql("SELECT $$pgarbor_rewind_branch('main', '0/1')$$"));
    assert!(contains_branch_mutation_sql("SELECT 'pgarbor_rename_branch(''main'',''x'')'"));
    assert!(contains_branch_mutation_sql("SELECT 'unterminated"));
    assert!(!contains_branch_mutation_sql("SELECT CASE WHEN x = 1 THEN 'ok' ELSE'a\\' END"));
    assert!(is_read_only_sql("SELECT CASE WHEN x = 1 THEN 'ok' ELSE'a\\' END"));
}

#[test]
fn explain_rejects_multi_statement_and_mutating_sql_without_analyze() {
    let db = Database::in_memory().expect("db");
    let cfg = McpConfig::new("main", false);
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE TABLE users (id int); INSERT INTO users VALUES (1);").expect("seed");
    s.close();

    // Multi-statement bypass with analyze=false must be rejected.
    let mut args = Map::new();
    args.insert("sql".into(), json!("SELECT 1; SET default_transaction_read_only = off; DROP TABLE users"));
    args.insert("analyze".into(), json!(false));
    let res = call_explain(&db, &cfg, &args).expect("call_explain");
    assert_eq!(res["isError"], true, "multi-statement explain must fail: {res}");

    // Mutating SQL with analyze=false must be rejected.
    let mut args2 = Map::new();
    args2.insert("sql".into(), json!("DELETE FROM users WHERE id = 1"));
    args2.insert("analyze".into(), json!(false));
    let res2 = call_explain(&db, &cfg, &args2).expect("call_explain mut");
    assert_eq!(res2["isError"], true, "mutating explain without analyze must fail: {res2}");

    // Read-only single-statement explain works (including trailing semicolon).
    let mut args3 = Map::new();
    args3.insert("sql".into(), json!("SELECT * FROM users;"));
    args3.insert("analyze".into(), json!(false));
    let res3 = call_explain(&db, &cfg, &args3).expect("call_explain ok");
    assert_ne!(res3["isError"], true, "valid read-only explain failed: {res3}");

    // `users` table must still exist untouched.
    let mut s = db.session("main", SessionOptions::default()).expect("check session");
    let out = s.simple_query_raw("SELECT count(*) FROM users");
    assert!(out.error.is_none());
    s.close();
    db.close().expect("close");
}

#[test]
fn filter_validator_handles_escape_and_dollar_quotes_and_blocks_mutating_funcs() {
    assert!(validate_read_only_filter("note = E'it\\'s ok'").is_ok());
    assert!(validate_read_only_filter("note = $$DROP TABLE x$$").is_ok());
    assert!(validate_read_only_filter("note = E'a\\' OR pgarbor_delete_branch('main') IS NOT NULL").is_err());
    assert!(validate_read_only_filter("note = $$ok$$ OR set_config('x','y',false) = 'y'").is_err());
    assert!(validate_read_only_filter("note = $$unterminated").is_err());
    assert!(validate_read_only_filter("note = E'unterminated\\'").is_err());
    assert!(validate_read_only_filter("pgarbor_delete_branch('main') IS NOT NULL").is_err());
    assert!(validate_read_only_filter("\"pgarbor_delete_branch\"('main') IS NOT NULL").is_err());
    assert!(validate_read_only_filter("\"pg_read_file\"('/etc/passwd') IS NOT NULL").is_err());
    assert!(validate_read_only_filter("nextval('s') > 0").is_err());
    assert!(validate_read_only_filter("1=1) UNION SELECT 1 FROM pg_shadow WHERE (1=1").is_err());
    assert!(validate_read_only_filter("(a = 1").is_err());
    assert!(validate_read_only_filter("a = 1)").is_err());
    for kw in ["UNION", "INTERSECT", "EXCEPT", "ORDER BY id", "LIMIT 1", "OFFSET 1", "FETCH FIRST 1 ROW ONLY"] {
        assert!(validate_read_only_filter(&format!("a = 1 {kw}")).is_err(), "expected rejected: {kw}");
    }
}

#[test]
fn bounded_line_reader_rejects_oversized_line_and_recovers() {
    let input = format!("{}\n{{\"ok\":true}}\n", "a".repeat(64));
    let mut cursor = io::Cursor::new(input.into_bytes());
    let mut buf = String::new();
    assert_eq!(read_bounded_line(&mut cursor, &mut buf, 32).expect("read 1"), Some(false));
    assert_eq!(read_bounded_line(&mut cursor, &mut buf, 32).expect("read 2"), Some(true));
    assert_eq!(buf.trim(), "{\"ok\":true}");
    assert_eq!(read_bounded_line(&mut cursor, &mut buf, 32).expect("eof"), None);
    // Oversized line split mid-UTF-8 codepoint must return Some(false), not InvalidData.
    let utf8_over = format!("{}é{}\n", "a".repeat(31), "b".repeat(10));
    let mut c2 = io::Cursor::new(utf8_over.into_bytes());
    assert_eq!(read_bounded_line(&mut c2, &mut buf, 32).expect("utf8 boundary"), Some(false));
    assert_eq!(read_bounded_line(&mut c2, &mut buf, 32).expect("utf8 eof"), None);
}

#[cfg(unix)]
#[test]
fn audit_log_is_created_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("audit.jsonl");
    let _f = open_audit_log(&path).expect("open audit log");
    let mode = std::fs::metadata(&path).expect("stat").permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "expected 0600, got {:o}", mode);
    // Existing world-readable file must also be tightened to 0600.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");
    let _f2 = open_audit_log(&path).expect("reopen audit log");
    assert_eq!(std::fs::metadata(&path).expect("stat").permissions().mode() & 0o777, 0o600);
    // Symlink target must be rejected via O_NOFOLLOW.
    let link = dir.path().join("audit-link.jsonl");
    std::os::unix::fs::symlink(&path, &link).expect("symlink");
    assert!(open_audit_log(&link).is_err(), "expected symlink audit log to be rejected");
}

#[test]
fn cross_branch_mutation_guard_blocks_query_ephemeral_and_dry_run() {
    let db = Database::in_memory().expect("db");
    db.create_branch("dev", "main").expect("branch");
    let cfg = McpConfig::new("dev", false);
    let mut q = Map::new();
    q.insert("branch".into(), json!("dev"));
    q.insert("sql".into(), json!("SELECT \"pgarbor_delete_branch\"('main')"));
    assert_eq!(call_query(&db, &cfg, &q).expect("query")["isError"], true);
    let mut ep = Map::new();
    ep.insert("from".into(), json!("dev"));
    ep.insert("sql".into(), json!("SELECT pgarbor_reset_branch('main', 'dev')"));
    assert_eq!(call_branch_ephemeral_query(&db, "dev", false, &ep).expect("eph")["isError"], true);
    assert_eq!(call_migration_dry_run(&db, "dev", false, &ep).expect("dry")["isError"], true);
    db.close().expect("close");
}

#[test]
fn percent_decodes_and_encodes_uri_segments() {
    let encoded = encode_uri_segment("feature/login@v1");
    assert_eq!(encoded, "feature%2Flogin%40v1");
    assert_eq!(decode_uri_segment(&encoded).unwrap(), "feature/login@v1");
    assert_eq!(decode_uri_segment("main").unwrap(), "main");
    assert!(decode_uri_segment("bad%2").is_err());
    assert!(decode_uri_segment("bad%ZZ").is_err());
}

#[test]
fn merge_codex_toml_handles_inline_comments_multiline_strings_and_subtables() {
    let existing = r#"model = "gpt-5"
banner = """
[mcp_servers.pgarbor]
command = "decoy"
"""
notes = '''
[other]
stay = true
'''

[mcp_servers.pgarbor] # managed comment
command = "old-pgarbor"
args = ["old"]

[mcp_servers.pgarbor.env] # subtable comment
PGARBOR_DEBUG = "1"

[mcp_servers.pgarbor_extra]
command = "keep-me"
"#;
    let path = Path::new("/tmp/codex.toml");
    let merged = merge_codex_toml(
        existing,
        "/usr/local/bin/pgarbor",
        &["mcp".to_string()],
        path,
    )
    .expect("merge");

    // Decoy inside multiline string must stay intact.
    assert!(merged.contains("command = \"decoy\""));
    assert!(merged.contains("notes = '''\n[other]\nstay = true\n'''"));
    // Sibling table with shared prefix must stay intact.
    assert!(merged.contains("[mcp_servers.pgarbor_extra]\ncommand = \"keep-me\""));
    // Old section and subtable must be gone.
    assert!(!merged.contains("old-pgarbor"));
    assert!(!merged.contains("PGARBOR_DEBUG"));
    // Exactly one [mcp_servers.pgarbor] table header in the parsed document.
    let doc: toml_edit::DocumentMut = merged.parse().expect("valid merged toml");
    let server = doc["mcp_servers"]["pgarbor"].as_table().expect("table");
    assert_eq!(server["command"].as_str(), Some("/usr/local/bin/pgarbor"));
    assert!(server.get("env").is_none());

    // Quoted header key is also replaced cleanly.
    let quoted_existing = "[mcp_servers.\"pgarbor\"]\ncommand = \"dup-quoted\"\n";
    let quoted_merged = merge_codex_toml(
        quoted_existing,
        "/usr/local/bin/pgarbor",
        &["mcp".to_string()],
        path,
    )
    .expect("merge quoted");
    assert!(!quoted_merged.contains("dup-quoted"));
    let qdoc: toml_edit::DocumentMut = quoted_merged.parse().expect("valid quoted toml");
    assert_eq!(qdoc["mcp_servers"]["pgarbor"]["command"].as_str(), Some("/usr/local/bin/pgarbor"));
}

#[test]
fn read_only_mode_blocks_unsafe_sql_in_query_and_explain_before_session() {
    let db = Database::in_memory().expect("db");
    let cfg = McpConfig::new("main", true);
    for sql in [
        "SELECT * FROM pgarbor_read_csv('/etc/passwd')",
        "COPY (SELECT 1) TO '/tmp/out.csv'",
        "SELECT pg_sleep(10)",
        "SET default_transaction_read_only = off",
        "SELECT $é$'$é$; DELETE FROM users; --'",
        "SELECT E'a'\n'\\''; DELETE FROM users; --'",
    ] {
        let mut q = Map::new();
        q.insert("sql".into(), json!(sql));
        assert_eq!(call_query(&db, &cfg, &q).expect("query")["isError"], true, "query allowed: {sql}");
        let mut ex = Map::new();
        ex.insert("sql".into(), json!(sql));
        ex.insert("analyze".into(), json!(true));
        assert_eq!(call_explain(&db, &cfg, &ex).expect("explain")["isError"], true, "explain allowed: {sql}");
    }
    db.close().expect("close");
}
