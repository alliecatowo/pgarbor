use super::*;

#[test]
fn unicode_escape_identifiers_and_strings_fail_closed() {
    for q in [
        r#"SELECT U&"pgarbor_\0064elete_branch"('main')"#,
        r#"SELECT u&"set_config"('a', 'b', false)"#,
        r#"SELECT U&'pgarbor_\0064elete_branch'"#,
        r#"SELECT u&'\0073elect'"#,
    ] {
        assert!(scan_sql_tokens(q).is_err(), "expected lexer reject: {q}");
        assert!(!is_read_only_sql(q), "expected not read-only: {q}");
        assert!(contains_branch_mutation_sql(q), "expected branch mutation blocked: {q}");
        assert!(!is_single_statement_sql(q), "expected single-stmt reject: {q}");
        assert!(validate_read_only_filter(q).is_err(), "expected filter reject: {q}");
    }
}

#[test]
fn forbidden_read_only_functions_cover_sleep_xml_slot_wal_and_dblink() {
    for f in [
        "pg_sleep", "pg_sleep_for", "pg_sleep_until",
        "query_to_xml", "query_to_xmlschema", "query_to_xml_and_xmlschema",
        "table_to_xml", "table_to_xmlschema", "table_to_xml_and_xmlschema",
        "schema_to_xml", "schema_to_xmlschema", "schema_to_xml_and_xmlschema",
        "database_to_xml", "database_to_xmlschema", "database_to_xml_and_xmlschema",
        "cursor_to_xml", "cursor_to_xmlschema", "cursor_to_xml_and_xmlschema",
        "pg_logical_emit_message", "pg_create_physical_replication_slot",
        "pg_drop_replication_slot", "pg_copy_logical_replication_slot",
        "pg_copy_physical_replication_slot", "pg_logical_slot_get_changes",
        "pg_logical_slot_get_binary_changes", "pg_logical_slot_peek_changes",
        "pg_logical_slot_peek_binary_changes", "pg_replication_slot_advance",
        "pg_replication_origin_create", "pg_replication_origin_drop",
        "pg_replication_origin_advance", "pg_switch_wal", "pg_wal_replay_pause",
        "pg_wal_replay_resume", "pg_promote", "pg_export_snapshot",
        "pg_stat_reset_shared", "pg_stat_statements_reset", "dblink", "dblink_exec",
        "dblink_connect", "dblink_connect_u", "dblink_disconnect",
    ] {
        let sql = format!("SELECT {f}('x')");
        assert!(!is_read_only_sql(&sql), "expected blocked in read-only: {f}");
        assert!(validate_read_only_filter(&format!("{f}('x') IS NOT NULL")).is_err(), "expected blocked in filter: {f}");
    }
}

#[test]
fn filter_rejects_subquery_keywords_and_pg_sleep() {
    for f in [
        "EXISTS (SELECT 1)",
        "id IN (SELECT id FROM other)",
        "EXISTS (WITH c AS (SELECT 1) SELECT * FROM c)",
        "id IN (VALUES (1), (2))",
        "id IN (TABLE other)",
        "pg_sleep(5) IS NULL",
        "pg_sleep_for('5 seconds') IS NULL",
        "pg_sleep_until(now()) IS NULL",
    ] {
        assert!(validate_read_only_filter(f).is_err(), "expected filter rejected: {f}");
    }
    assert!(validate_read_only_filter("category = 'trees' AND score > 0.5").is_ok());
}

#[test]
fn branch_mutation_catches_ddl_copy_and_concatenated_literals() {
    for s in [
        "ALTER SYSTEM SET work_mem = '64MB'",
        "ALTER ROLE app SUPERUSER",
        "ALTER DATABASE prod CONNECTION LIMIT 0",
        "CREATE TRIGGER tr AFTER INSERT ON t EXECUTE FUNCTION f()",
        "CREATE EVENT TRIGGER et ON ddl_command_end EXECUTE FUNCTION f()",
        "CREATE RULE r AS ON INSERT TO t DO NOTHING",
        "CREATE EXTENSION dblink",
        "CREATE AGGREGATE myagg(int) (SFUNC = s, STYPE = int)",
        "CREATE OPERATOR === (LEFTARG = int, RIGHTARG = int, PROCEDURE = int4eq)",
        "COPY t TO '/tmp/out.csv'",
        "COPY t FROM '/tmp/in.csv'",
        "SELECT 'pgarbor_' || 'delete_branch'",
        "SELECT 'pgarbor_' 'reset' || '_branch'",
    ] {
        assert!(contains_branch_mutation_sql(s), "expected mutation blocked: {s}");
    }
}

#[test]
fn dollar_quote_unicode_and_e_string_continuations_close_auditor_b_repros() {
    // Repro 1: Non-ASCII UTF-8 dollar-quote tag hiding a quote before DELETE.
    let r1 = "SELECT $é$'$é$; DELETE FROM users; --'";
    assert!(!is_read_only_sql(r1), "expected non-ASCII dollar quote repro blocked");
    assert!(!is_single_statement_sql(r1));
    assert!(contains_branch_mutation_sql("SELECT $é$'$é$; DO $x$ BEGIN END $x$; --'"));
    assert!(validate_read_only_filter("x = $é$'$é$; DELETE FROM users; --'").is_err());

    // Repro 2: E'...' newline-separated continuation containing \' before DELETE.
    let r2 = "SELECT E'a'\n'\\''; DELETE FROM users; --'";
    assert!(!is_read_only_sql(r2), "expected E-string continuation repro blocked");
    assert!(!is_single_statement_sql(r2));
    let r2_comment = "SELECT E'a' -- comment\n'\\''; DELETE FROM users; --'";
    assert!(!is_read_only_sql(r2_comment), "expected E-string comment-continuation repro blocked");

    // Repro 3: vector_search filter injection with E-string continuation and non-ASCII dollar quote.
    assert!(validate_read_only_filter("category = E'a'\n'\\'' OR pg_sleep(5) IS NULL --'").is_err());
    assert!(validate_read_only_filter("category = $é$'$é$ OR pg_sleep(5) IS NULL --'").is_err());
    assert!(validate_read_only_filter("category = $é$safe$é$").is_ok());

    // Repro 4: DO $x$ bypass hidden after unicode dollar quote or E-string continuation.
    let r4a = "SELECT $é$'$é$; DO $x$ BEGIN PERFORM pgarbor_delete_branch('main'); END $x$; --'";
    let r4b = "SELECT E'a'\n'\\''; DO $x$ BEGIN END $x$; --'";
    assert!(!is_read_only_sql(r4a) && contains_branch_mutation_sql(r4a));
    assert!(!is_read_only_sql(r4b) && contains_branch_mutation_sql(r4b));
}

#[test]
fn branch_mutation_blocks_xml_dblink_and_obfuscated_escape_strings() {
    for s in [
        "SELECT query_to_xml('DELETE FROM t', true, false, '')",
        "SELECT \"query_to_xmlschema\"('SELECT 1', true, false, '')",
        "SELECT query_to_xml_and_xmlschema('SELECT 1', true, false, '')",
        "SELECT dblink('dbname=prod', 'DELETE FROM t')",
        "SELECT \"dblink_exec\"('conn', 'DROP TABLE t')",
        "SELECT dblink_connect_u('conn', 'host=evil')",
        r"SELECT E'\x70garbor_delete_branch'",
        r"SELECT E'\u0070garbor_delete_branch'",
        r"SELECT E'\U00000070garbor_delete_branch'",
        r"SELECT E'\160garbor_delete_branch'",
    ] {
        assert!(contains_branch_mutation_sql(s), "expected branch mutation blocked: {s}");
    }
    assert!(!contains_branch_mutation_sql(r"SELECT E'hello\nworld'"));
}

#[test]
fn bare_cr_terminates_line_comments_and_continuations() {
    let bare_cr = "SELECT 1 -- hi\r; DROP TABLE x";
    assert!(!is_read_only_sql(bare_cr), "bare CR must end -- comment");
    assert!(!is_single_statement_sql(bare_cr), "bare CR must reveal second statement");
    assert!(contains_branch_mutation_sql("SELECT 1 -- hi\r; DO $$ BEGIN END $$"));
    assert!(is_read_only_sql("-- hi\r\nSELECT 1"));
    assert!(is_single_statement_sql("-- hi\r\nSELECT 1"));
    let e_cont_cr = "SELECT E'a' -- comment\r'\\''; DELETE FROM users; --'";
    assert!(!is_read_only_sql(e_cont_cr), "bare CR inside E-string continuation comment");
    assert!(!is_single_statement_sql(e_cont_cr));
    assert!(!is_read_only_sql("ANALYSE users"));
    assert!(!is_read_only_sql("EXPLAIN ANALYSE SELECT 1"));
    assert!(!is_read_only_sql("/* multi\rline\ncomment */ ANALYSE users"));
}

#[test]
fn lexer_desync_gucs_and_set_config_are_rejected() {
    for q in [
        "SET standard_conforming_strings = off",
        "set local Standard_Conforming_Strings to 'off'",
        "SET SESSION backslash_quote = on",
        "SET \"standard_conforming_strings\" = off",
        "RESET standard_conforming_strings",
        "RESET backslash_quote",
        "RESET ALL",
        "SELECT set_config('standard_conforming_strings', 'off', false)",
        "SELECT pg_catalog.set_config('STANDARD_CONFORMING_STRINGS', 'off', true)",
        "SELECT \"set_config\"('backslash_quote', 'on', false)",
        "SELECT pg_catalog.\"set_config\"($tag$standard_conforming_strings$tag$, 'off', false)",
        "SELECT set_config(E'standard_conforming_strings', 'off', false)",
        "SELECT set_config(E'\\x73tandard_conforming_strings', 'off', false)",
        "SELECT set_config(U&'\\0073tandard_conforming_strings', 'off', false)",
        "SELECT set_config('standard_' || 'conforming_strings', 'off', false)",
    ] {
        assert!(!is_read_only_sql(q), "expected not read-only: {q}");
        assert!(contains_branch_mutation_sql(q), "expected blocked in branch mutation: {q}");
        assert!(validate_read_only_filter(q).is_err(), "expected blocked in filter: {q}");
    }
    // Wave 48: B-P2-1 benign set_config stops scanning at first-argument comma.
    assert!(!contains_branch_mutation_sql("SELECT set_config('search_path', 'public', true)"));
    assert!(!is_read_only_sql("SELECT set_config('search_path', 'public', true)"));
    assert!(contains_branch_mutation_sql("SELECT set_config('standard_conforming_strings', 'off', false)"));
    assert!(contains_branch_mutation_sql("SELECT set_config('backslash_quote', 'on', true)"));
}
