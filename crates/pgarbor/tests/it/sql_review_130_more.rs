use super::*;

#[test]
fn extension_bare_procedure_and_schema_members_relocate() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE SCHEMA start; CREATE SCHEMA member; CREATE SCHEMA dest;
        CREATE EXTENSION hstore WITH SCHEMA start;
        CREATE PROCEDURE start.p(int) LANGUAGE sql AS 'SELECT 1';
        CREATE FUNCTION start.p(text) RETURNS int LANGUAGE sql AS 'SELECT 1';
        ALTER EXTENSION hstore ADD PROCEDURE start.p;
        ALTER EXTENSION hstore ADD SCHEMA member");
    fails(&mut s, "ALTER EXTENSION hstore SET SCHEMA member", "55000",
        "cannot move extension \"hstore\" into schema \"member\" because the extension contains the schema");
    execute(&mut s, "ALTER EXTENSION hstore SET SCHEMA dest");
    assert_eq!(rows(&mut s, "SELECT n.nspname FROM pg_extension e JOIN pg_namespace n ON e.extnamespace=n.oid WHERE extname='hstore'"),
        vec![vec![Datum::Text("dest".into())]]);
}

#[test]
fn extension_schema_move_waits_for_member_relation_readers() {
    let (db, mut reader) = crate::support::open_main();
    let mut ddl = session(&db, "main");
    execute(&mut ddl, "CREATE SCHEMA dest; CREATE EXTENSION hstore;
        CREATE TABLE t(a int); ALTER EXTENSION hstore ADD TABLE t");
    execute(&mut reader, "BEGIN; SELECT a FROM t");
    execute(&mut ddl, "SET lock_timeout='100ms'");
    let err = ddl.simple_query("ALTER EXTENSION hstore SET SCHEMA dest").expect_err("must wait for table lock");
    assert_eq!(err.sqlstate.code(), "55P03");
    execute(&mut reader, "COMMIT");
    execute(&mut ddl, "ALTER EXTENSION hstore SET SCHEMA dest");
    assert!(rows(&mut ddl, "SELECT * FROM dest.t").is_empty());
}

#[test]
fn drop_wrong_relation_kind_does_not_wait_for_lock() {
    let (db, mut reader) = crate::support::open_main();
    let mut ddl = session(&db, "main");
    execute(&mut ddl, "CREATE TABLE t(a int)");
    execute(&mut reader, "BEGIN; SELECT a FROM t");
    execute(&mut ddl, "SET lock_timeout='100ms'");
    fails(&mut ddl, "DROP VIEW t", "42809", "\"t\" is not a view");
    execute(&mut reader, "COMMIT");
}

#[test]
fn lock_security_invoker_view_checks_source_privileges() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE t(a int); CREATE VIEW vi WITH (security_invoker=true) AS SELECT * FROM t;
        CREATE VIEW vo AS SELECT * FROM t; CREATE ROLE caller;
        GRANT SELECT ON vi,vo TO caller; REVOKE ALL ON t FROM PUBLIC; SET ROLE caller");
    execute(&mut s, "BEGIN");
    fails(&mut s, "LOCK TABLE vi IN ACCESS SHARE MODE", "42501", "permission denied for table t");
    execute(&mut s, "ROLLBACK; BEGIN; LOCK TABLE vo IN ACCESS SHARE MODE; COMMIT");
}

#[test]
fn drop_type_cascade_rewrites_stored_composites() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TYPE inner_e AS ENUM ('x')");
    execute(&mut s, "CREATE TYPE pair AS (a int, e inner_e, b int)");
    execute(&mut s, "CREATE TABLE t(p pair, ps pair[])");
    execute(&mut s, "INSERT INTO t VALUES (ROW(1, 'x', 2), ARRAY[ROW(3, 'x', 4)::pair])");
    execute(&mut s, "DROP TYPE inner_e CASCADE");
    let got = rows(&mut s, "SELECT p::text, ps::text, (p).b FROM t");
    let want = vec![Datum::Text("(1,2)".into()), Datum::Text("{\"(3,4)\"}".into()), Datum::Int4(2)];
    assert_eq!(got, vec![want]);
}

#[test]
fn input_collation_passes_through_ctes_and_computed_columns() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE ct(x text COLLATE \"C\")");
    execute(&mut s, "INSERT INTO ct VALUES ('É')");
    for sql in [
        "WITH c AS (SELECT x FROM ct) SELECT lower(x) FROM c",
        "SELECT lower(y) FROM (SELECT x || '' AS y FROM ct) s",
        "WITH c AS (SELECT x || '' AS y FROM ct) SELECT lower(y) FROM c",
    ] {
        assert_eq!(rows(&mut s, sql), vec![vec![Datum::Text("É".into())]], "{sql}");
    }
}

#[test]
fn on_conflict_on_a_view_maps_expressions_and_sub_queries_to_the_base_table() {
    let (_db, mut s) = crate::support::open_main();
    crate::support::execute(
        &mut s,
        "CREATE TABLE u(a int PRIMARY KEY, b text);
         CREATE UNIQUE INDEX ON u(lower(b));
         CREATE VIEW v AS SELECT b AS name, a AS id FROM u;
         INSERT INTO u VALUES (1, 'x');
         INSERT INTO v VALUES ('X', 2) ON CONFLICT (lower(name)) DO NOTHING;
         INSERT INTO v VALUES ('y', 1) ON CONFLICT (id) DO UPDATE SET name = (SELECT excluded.name || v.name)",
    );
    let found = crate::support::rows(&mut s, "SELECT a, b FROM u");
    assert_eq!(found, vec![vec![pgarbor_types::Datum::Int4(1), pgarbor_types::Datum::Text("yx".into())]]);
}

#[test]
fn copy_evaluates_defaults_of_rows_it_skips() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE c (id serial, a int, b int)");
    for input in ["x\t1\n", "1\t1\n2\tx\n3\t3\n"] {
        s.set_copy_channel(Some(Box::new(pgarbor::MemChannel { input: Some(input.into()), output: Vec::new() })));
        execute(&mut s, "COPY c (a, b) FROM STDIN (ON_ERROR ignore)");
    }
    assert_eq!(rows(&mut s, "SELECT id FROM c ORDER BY id"), [[Datum::Int4(2)], [Datum::Int4(4)]]);
}

#[test]
fn legacy_strings_decode_backslashes_in_plain_literals() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "SET standard_conforming_strings = off");
    execute(&mut s, "SET escape_string_warning = off");
    let got = rows(&mut s, r"SELECT 'a\nb' = E'a\nb', 'it\'s', $$a\n$$, '\\'");
    assert_eq!(got, [[Datum::Bool(true), Datum::text("it's"), Datum::text(r"a\n"), Datum::text(r"\")]]);
}

#[test]
fn legacy_strings_check_a_continued_literal_as_a_whole() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "SET standard_conforming_strings = off");
    execute(&mut s, "SET escape_string_warning = off");
    let got = rows(&mut s, "SELECT '\\303'\n'\\251', 'a\\303'\n'\\251' -- c\n'b', N'\\303'\n'\\251'");
    assert_eq!(got, [[Datum::text("é"), Datum::text("aéb"), Datum::text("é")]]);
    for sql in ["SELECT '\\303' ''", "SELECT '\\303'\n'x'"] {
        assert_eq!(s.simple_query(sql).unwrap_err().sqlstate.code(), "22021", "{sql}");
    }
}

#[test]
fn plpgsql_statements_keep_the_now_literal_of_their_cached_plan() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE stamps (x timestamptz, y timestamptz)");
    execute(
        &mut s,
        "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS \
         $$ BEGIN INSERT INTO stamps VALUES ('now'::timestamptz, 'now'::text::timestamptz); END $$",
    );
    execute(&mut s, "SELECT f()");
    execute(&mut s, "SELECT pg_sleep(0.05)");
    execute(&mut s, "SELECT f()");
    let got = rows(&mut s, "SELECT count(DISTINCT x), count(DISTINCT y) FROM stamps");
    assert_eq!(got, [[Datum::Int8(1), Datum::Int8(2)]]);
}

#[test]
fn a_rule_keeps_its_returning_row_alias() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE t(id int, a int)");
    execute(&mut s, "INSERT INTO t VALUES (1, 1)");
    execute(&mut s, "CREATE VIEW v AS SELECT * FROM t");
    execute(
        &mut s,
        "CREATE RULE r AS ON UPDATE TO v DO INSTEAD UPDATE t SET a = NEW.a WHERE id = OLD.id \
         RETURNING WITH (NEW AS after_row) after_row.id, after_row.a",
    );
    let got = rows(&mut s, "UPDATE v SET a = 5 WHERE id = 1 RETURNING *");
    assert_eq!(got, vec![vec![Datum::Int4(1), Datum::Int4(5)]]);
}

#[test]
fn every_role_reads_pg_subscription_but_its_connection_string() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE ROLE reader");
    execute(&mut s, "SET ROLE reader");
    execute(&mut s, "SELECT count(*) FROM pg_subscription");
    execute(&mut s, "SELECT subname, subenabled FROM pg_subscription WHERE subowner = 10");
    for sql in ["SELECT subconninfo FROM pg_subscription", "SELECT * FROM pg_subscription"] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!(
            (error.sqlstate.code(), error.message.clone()),
            ("42501", "permission denied for table pg_subscription".to_string())
        );
    }
    let got = rows(
        &mut s,
        "SELECT has_table_privilege('pg_class', 'SELECT'), has_table_privilege('pg_authid', 'SELECT'), \
         has_table_privilege('pg_subscription', 'SELECT'), \
         has_any_column_privilege('pg_subscription', 'SELECT'), \
         has_column_privilege('pg_subscription', 'subname', 'SELECT'), \
         has_column_privilege('pg_subscription', 'subconninfo', 'SELECT')",
    );
    let want = [true, false, false, true, true, false].map(Datum::Bool).to_vec();
    assert_eq!(got, vec![want]);
}

#[test]
fn sql_drop_fires_only_for_the_command_that_dropped() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE victim(a int)");
    execute(&mut s, "CREATE TABLE ev(tag text, schema_name text)");
    execute(
        &mut s,
        "CREATE FUNCTION etf() RETURNS event_trigger LANGUAGE plpgsql AS $$BEGIN \
         INSERT INTO ev SELECT tg_tag, schema_name FROM pg_event_trigger_dropped_objects() \
         WHERE original; END$$",
    );
    execute(&mut s, "CREATE EVENT TRIGGER et ON sql_drop EXECUTE FUNCTION etf()");
    execute(
        &mut s,
        "CREATE FUNCTION dropper() RETURNS int LANGUAGE plpgsql AS $$BEGIN DROP TABLE victim; \
         RETURN 1; END$$",
    );
    execute(&mut s, "CREATE TABLE z AS SELECT dropper()");
    execute(&mut s, "CREATE FUNCTION tf() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END'");
    execute(&mut s, "CREATE TRIGGER tr BEFORE INSERT ON z FOR EACH ROW EXECUTE FUNCTION tf()");
    execute(&mut s, "DROP TRIGGER tr ON z");
    let text = |v: &str| Datum::Text(v.into());
    assert_eq!(
        rows(&mut s, "SELECT tag, schema_name FROM ev ORDER BY tag"),
        vec![vec![text("DROP TABLE"), text("public")], vec![text("DROP TRIGGER"), text("public")]]
    );
}

#[test]
fn column_grants_cover_counting_but_not_whole_rows() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE t(a int, b int)");
    execute(&mut s, "INSERT INTO t VALUES (1, 2)");
    execute(&mut s, "CREATE ROLE col_reader");
    execute(&mut s, "GRANT SELECT (a) ON t TO col_reader");
    execute(&mut s, "SET ROLE col_reader");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM t"), vec![vec![Datum::Int8(1)]]);
    for sql in ["SELECT t FROM t", "SELECT count(t.*) FROM t", "SELECT b FROM t"] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!(error.sqlstate.code(), "42501", "{sql}");
    }
}

#[test]
fn a_column_grant_lets_the_role_read_that_column_only() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE cg(a int, b int)");
    execute(&mut s, "INSERT INTO cg VALUES (1, 2)");
    execute(&mut s, "CREATE ROLE cgr");
    execute(&mut s, "GRANT SELECT (a) ON cg TO cgr");
    execute(&mut s, "SET ROLE cgr");
    assert_eq!(rows(&mut s, "SELECT a FROM cg"), vec![vec![Datum::Int4(1)]]);
    assert_eq!(rows(&mut s, "SELECT count(*) FROM cg"), vec![vec![Datum::Int8(1)]]);
    for sql in [
        "SELECT b FROM cg",
        "SELECT * FROM cg",
        "SELECT a FROM cg WHERE b = 2",
        "SELECT cg FROM cg",
        "SELECT x.a FROM cg x JOIN cg y ON x.b = y.b",
        "COPY cg TO STDOUT",
    ] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!((error.sqlstate.code(), error.message.clone()), ("42501", "permission denied for table cg".to_string()), "{sql}");
    }
}

#[test]
fn role_settings_forms_are_stored_per_database() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE ROLE r");
    execute(&mut s, "SET work_mem = '2MB'");
    execute(&mut s, "ALTER ROLE r SET work_mem FROM CURRENT");
    execute(&mut s, "ALTER ROLE r IN DATABASE postgres SET work_mem = '3MB'");
    let count = "SELECT count(*) FROM pg_db_role_setting WHERE setrole = 'r'::regrole";
    assert_eq!(rows(&mut s, count), vec![vec![Datum::Int8(2)]]);
    execute(&mut s, "ALTER ROLE r IN DATABASE postgres RESET ALL");
    assert_eq!(rows(&mut s, count), vec![vec![Datum::Int8(1)]]);
    execute(&mut s, "ALTER ROLE r RESET ALL");
    assert_eq!(rows(&mut s, count), vec![vec![Datum::Int8(0)]]);
}

#[test]
fn role_reset_validates_the_name_only_when_the_targeted_settings_row_exists() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE ROLE r");
    let resets = |role: &str| format!("ALTER ROLE {role} RESET nonexistent_parameter");
    execute(&mut s, "ALTER ROLE r SET work_mem = '1MB'");
    for role in ["r IN DATABASE postgres", "ALL", "ALL IN DATABASE postgres"] {
        execute(&mut s, &resets(role));
    }
    for (stored, target) in [
        ("r", "r"),
        ("r IN DATABASE postgres", "r IN DATABASE postgres"),
        ("ALL", "ALL"),
        ("ALL IN DATABASE postgres", "ALL IN DATABASE postgres"),
    ] {
        execute(&mut s, &format!("ALTER ROLE {stored} SET work_mem = '1MB'"));
        let error = s.simple_query(&resets(target)).expect_err(target);
        assert_eq!(error.sqlstate.code(), "42704", "{target}");
    }
}

#[test]
fn a_failed_concurrent_build_leaves_an_invalid_index() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE t(a int)");
    execute(&mut s, "INSERT INTO t VALUES (1), (1)");
    s.simple_query("CREATE UNIQUE INDEX CONCURRENTLY i ON t(a)").expect_err("duplicates");
    let valid = "SELECT indisvalid FROM pg_index WHERE indrelid = 't'::regclass";
    assert_eq!(rows(&mut s, valid), vec![vec![Datum::Bool(false)]]);
    execute(&mut s, "INSERT INTO t VALUES (1)");
    execute(&mut s, "DELETE FROM t");
    execute(&mut s, "REINDEX INDEX i");
    assert_eq!(rows(&mut s, valid), vec![vec![Datum::Bool(true)]]);
}

#[test]
fn a_record_function_must_return_its_column_definition_list() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE FUNCTION f() RETURNS record LANGUAGE plpgsql AS 'begin return row(1,2); end'");
    for (columns, ty) in [("a int, b bigint", "bigint"), ("a int, b text", "text")] {
        let sql = format!("SELECT * FROM f() AS x({columns})");
        let error = s.simple_query(&sql).expect_err(&sql);
        assert_eq!(error.message, "returned record type does not match expected record type");
        let detail = format!("Returned type integer does not match expected type {ty} in column \"b\" (position 2).");
        assert_eq!(error.detail.as_deref(), Some(detail.as_str()));
    }
    let got = rows(&mut s, "SELECT * FROM f() AS x(a int, b int)");
    assert_eq!(got, vec![vec![Datum::Int4(1), Datum::Int4(2)]]);
}

#[test]
fn skip_locked_with_order_and_limit_locks_only_the_rows_returned() {
    let (db, mut a) = crate::support::open_main();
    let mut b = session(&db, "main");
    execute(&mut a, "CREATE TABLE q(id int)");
    execute(&mut a, "INSERT INTO q VALUES (3), (1), (2)");
    let take = "SELECT id FROM q ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED";
    for (s, id) in [(&mut a, 1), (&mut b, 2)] {
        execute(s, "BEGIN");
        assert_eq!(rows(s, take), vec![vec![Datum::Int4(id)]]);
    }
}

#[test]
fn distinct_records_compare_only_as_far_as_they_must() {
    let (_db, mut s) = crate::support::open_main();
    let count = |s: &mut Session, sql: &str| rows(s, sql).len();
    assert_eq!(count(&mut s, "SELECT DISTINCT row(point '(1,1)')"), 1);
    assert_eq!(count(&mut s, "SELECT DISTINCT row(x, point '(1,1)') FROM generate_series(1,3) x"), 3);
    fails(
        &mut s,
        "SELECT DISTINCT row(x % 2, point '(1,1)') FROM generate_series(1,3) x",
        "42883",
        "could not identify a comparison function for type point",
    );
}

#[test]
fn returned_rows_are_checked_against_declared_types() {
    let (_db, mut s) = crate::support::open_main();
    execute(
        &mut s,
        "CREATE FUNCTION f() RETURNS TABLE(a text) LANGUAGE plpgsql AS \
         $$ DECLARE r record; BEGIN SELECT 'x'::varchar(3) AS a INTO r; RETURN QUERY SELECT (row(r.a)).*; END $$",
    );
    fails(&mut s, "SELECT * FROM f()", "42804", "structure of query does not match function result type");
    execute(&mut s, "CREATE TYPE ct AS (a text, b int)");
    execute(&mut s, "CREATE DOMAIN dct AS ct");
    execute(
        &mut s,
        "CREATE FUNCTION g() RETURNS dct LANGUAGE plpgsql AS \
         $$ DECLARE r record; BEGIN SELECT 'x'::varchar AS a, 1 AS b INTO r; RETURN r; END $$",
    );
    fails(&mut s, "SELECT g()", "42804", "returned record type does not match expected record type");
}

#[test]
fn prepare_keeps_the_lexing_of_its_query_string() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE t(a text)");
    execute(&mut s, r"SET standard_conforming_strings = off; PREPARE q AS SELECT 'x\' FROM t");
    execute(&mut s, "INSERT INTO t VALUES ('row')");
    assert_eq!(rows(&mut s, "EXECUTE q"), [[Datum::text(r"x\")]]);
    // A rebind after DDL reads the same parse tree.
    execute(&mut s, "ALTER TABLE t ADD b int");
    assert_eq!(rows(&mut s, "EXECUTE q"), [[Datum::text(r"x\")]]);
}

#[test]
fn whole_rows_in_on_conflict_on_a_view_have_the_view_shape() {
    let (_db, mut s) = crate::support::open_main();
    crate::support::execute(
        &mut s,
        "CREATE TABLE b(id int PRIMARY KEY, extra int DEFAULT 7, observed text, note text DEFAULT 'x');
         CREATE VIEW v AS SELECT observed, note AS n2, id, id * 10 AS ten FROM b;
         INSERT INTO v(id) VALUES (1)",
    );
    for (value, want) in [
        ("row_to_json(excluded)::text", r#"{"observed":null,"n2":"p","id":1,"ten":10}"#),
        ("(excluded)::text || pg_typeof(excluded)::text", "(,p,1,10)v"),
        ("(SELECT (excluded).n2 || (excluded).ten)", "p10"),
    ] {
        crate::support::execute(
            &mut s,
            &format!("INSERT INTO v(id, n2) VALUES (1, 'p') ON CONFLICT (id) DO UPDATE SET observed = {value}"),
        );
        let got = crate::support::rows(&mut s, "SELECT observed FROM b");
        assert_eq!(got, vec![vec![pgarbor_types::Datum::text(want)]], "{value}");
    }
}
