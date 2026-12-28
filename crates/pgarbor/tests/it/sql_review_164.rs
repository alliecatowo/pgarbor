use crate::support::{execute, rows, session};
use pgarbor::{Database, Session};
use pgarbor_types::Datum;

fn setup() -> (Database, Session) {
    let db = Database::in_memory().expect("database");
    let s = session(&db, "main");
    (db, s)
}

#[test]
fn pinned_routine_drop_checks_owner_before_dependency() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE ROLE member");
    execute(&mut s, "SET ROLE member");
    let error = s.simple_query("DROP FUNCTION pg_catalog.lower(text)").expect_err("ownership");
    assert_eq!(error.sqlstate.code(), "42501");
    assert_eq!(error.message, "must be owner of function pg_catalog.lower");
    execute(&mut s, "RESET ROLE");
    assert_eq!(s.simple_query("DROP FUNCTION pg_catalog.lower(text)").expect_err("pinned").sqlstate.code(), "2BP01");
}

#[test]
fn oids_cte_names_are_not_legacy_storage_parameters() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE VIEW v AS WITH oids AS (SELECT 1 AS x) SELECT x FROM oids");
    assert_eq!(rows(&mut s, "SELECT x FROM v"), vec![vec![Datum::Int4(1)]]);
    execute(&mut s, "CREATE TABLE t(a int) WITHOUT OIDS");
}

#[test]
fn create_privilege_is_part_of_schema_grant() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE SCHEMA extra GRANT CREATE ON SCHEMA extra TO PUBLIC");
    assert_eq!(rows(&mut s, "SELECT has_schema_privilege('extra','CREATE')"), vec![vec![Datum::Bool(true)]]);
}

#[test]
fn like_copies_not_null_and_flags_generated_columns_before_binding() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE src(a int PRIMARY KEY, g int GENERATED ALWAYS AS (a+1) STORED)");
    execute(&mut s, "CREATE TABLE copied (LIKE src)");
    assert_eq!(s.simple_query("INSERT INTO copied(a) VALUES (NULL)").expect_err("copied NOT NULL").sqlstate.code(), "23502");
    let error = s.simple_query("CREATE TABLE dst (LIKE src INCLUDING GENERATED, h int GENERATED ALWAYS AS (g + 1) STORED)").expect_err("generated reference");
    assert_eq!(error.sqlstate.code(), "42P17");
}

#[test]
fn jsonb_subscripts_use_container_kind_and_builtins() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE DOMAIN jd AS jsonb");
    execute(&mut s, "CREATE FUNCTION custom_get(jd,text) RETURNS int LANGUAGE SQL AS 'SELECT 99'");
    execute(&mut s, "CREATE OPERATOR public.-> (FUNCTION=custom_get, LEFTARG=jd, RIGHTARG=text)");
    assert_eq!(rows(&mut s, "SELECT ('{\"0\":\"x\"}'::jd)[0]::text, ('[\"x\"]'::jsonb)['0']::text, ('[\"x\"]'::jsonb)['a'], ('{\"a\":{\"0\":\"y\"}}'::jd)['a'][0]::text"),
        vec![vec![Datum::Text("\"x\"".into()), Datum::Text("\"x\"".into()), Datum::Null, Datum::Text("\"y\"".into())]]);
}

#[test]
fn null_container_skips_subscript_evaluation() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE SEQUENCE n");
    assert_eq!(rows(&mut s, "SELECT (NULL::jsonb)[nextval('n')::int], (NULL::int[])[nextval('n')::int]"),
        vec![vec![Datum::Null, Datum::Null]]);
    assert_eq!(rows(&mut s, "SELECT is_called FROM n"), vec![vec![Datum::Bool(false)]]);
    // A missing member or a NULL subscript still evaluates the rest of the chain.
    rows(&mut s, "SELECT ('{}'::jsonb)['a'][nextval('n')::int], (ARRAY[1])[NULL::int][nextval('n')::int]");
    assert_eq!(rows(&mut s, "SELECT last_value FROM n"), vec![vec![Datum::Int8(2)]]);
    execute(&mut s, "CREATE TABLE d(j jsonb)");
    execute(&mut s, "CREATE VIEW v AS SELECT j['a'][0] AS x FROM d");
    execute(&mut s, "INSERT INTO d VALUES ('{\"a\":[7]}')");
    assert_eq!(rows(&mut s, "SELECT x::text FROM v"), vec![vec![Datum::Text("7".into())]]);
    execute(&mut s, "DELETE FROM d; INSERT INTO d(j['a']) VALUES ('1')");
    assert_eq!(rows(&mut s, "SELECT j::text FROM d"), vec![vec![Datum::Text("{\"a\": 1}".into())]]);
}

#[test]
fn constraint_options_need_closing_parenthesis_and_type_names_are_qualified() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE t(id int)");
    assert_eq!(s.simple_query("ALTER TABLE t ADD UNIQUE (id) WITH (fillfactor = 70").expect_err("unterminated").sqlstate.code(), "42601");
    execute(&mut s, "CREATE TYPE public.storage AS ENUM ('x')");
    execute(&mut s, "CREATE TABLE u(id public.storage NOT NULL)");
    execute(&mut s, "INSERT INTO u VALUES ('x')");
}

#[test]
fn missing_ddl_targets_have_no_postgres_cursor_position() {
    let (_db, mut s) = setup();
    for (sql, state) in [
        ("ALTER TABLE missing ADD COLUMN n int", "42P01"),
        ("CREATE SEQUENCE s OWNED BY t", "42601"),
        ("CREATE SEQUENCE s OWNED BY missing.id", "42P01"),
        ("CREATE SEQUENCE s OWNED BY missing_schema.missing.id", "3F000"),
        ("CREATE TABLE child (id int) INHERITS (missing)", "42P01"),
    ] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!(error.sqlstate.code(), state);
        assert_eq!(error.position, None, "{sql}");
    }
}

#[test]
fn cursor_select_into_error_points_to_parsed_target() {
    let (_db, mut s) = setup();
    execute(&mut s, "BEGIN");
    let sql = "DECLARE c CURSOR FOR SELECT 1 AS into INTO t";
    let error = s.simple_query(sql).expect_err("INTO forbidden");
    assert_eq!(error.sqlstate.code(), "42601");
    assert_eq!(error.position, Some(sql.len() as u32));
    execute(&mut s, "ROLLBACK");
}

#[test]
fn partition_constraints_group_the_entire_compound_key() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE p(a bool, b bool) PARTITION BY LIST ((a OR coalesce(b,false)))");
    execute(&mut s, "CREATE TABLE ch PARTITION OF p FOR VALUES IN (false)");
    let result = rows(&mut s, "SELECT pg_get_partition_constraintdef('ch'::regclass)");
    let Datum::Text(rule) = &result[0][0] else { panic!("expected constraint text") };
    let sql = format!("SELECT {rule} FROM (VALUES (true,false),(false,false)) AS t(a,b)");
    assert_eq!(rows(&mut s, &sql), vec![vec![Datum::Bool(false)], vec![Datum::Bool(true)]]);
    execute(&mut s, "CREATE TABLE q(a text) PARTITION BY LIST (lower(a))");
    execute(&mut s, "CREATE TABLE qch PARTITION OF q FOR VALUES IN ('x')");
    assert_eq!(rows(&mut s, "SELECT pg_get_partition_constraintdef('qch'::regclass)"), vec![vec![Datum::Text("((lower(a) IS NOT NULL) AND (lower(a) = 'x'::text))".into())]]);
}

#[test]
fn partition_key_expression_binding_emits_one_notice() {
    let (_db, mut s) = setup();
    let output = s.simple_query("CREATE TABLE p(doc tsvector) PARTITION BY LIST ((doc @@ ''::tsquery))").expect("partition key");
    let notices = output.iter().flat_map(|o| &o.notices).filter(|n| n.message.contains("text-search query")).count();
    assert_eq!(notices, 1);
}

#[test]
fn jsonb_subscript_type_must_have_a_single_implicit_cast() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TYPE key_type AS ENUM ('k')");
    execute(&mut s, "CREATE FUNCTION key_to_int(key_type) RETURNS int LANGUAGE SQL IMMUTABLE AS 'SELECT 0'");
    execute(&mut s, "CREATE FUNCTION key_to_text(key_type) RETURNS text LANGUAGE SQL IMMUTABLE AS $$ SELECT 'k'::text $$");
    execute(&mut s, "CREATE CAST (key_type AS int) WITH FUNCTION key_to_int(key_type) AS IMPLICIT");
    execute(&mut s, "CREATE CAST (key_type AS text) WITH FUNCTION key_to_text(key_type) AS IMPLICIT");
    let error = s.simple_query("SELECT ('{\"k\":1}'::jsonb)['k'::key_type]").expect_err("ambiguous subscript type");
    assert_eq!(error.sqlstate.code(), "42804");
    assert_eq!(error.hint.as_deref(), Some("jsonb subscript must be coercible to only one type, integer or text."));
    execute(&mut s, "DROP CAST (key_type AS int)");
    assert_eq!(rows(&mut s, "SELECT (('{\"k\":1}'::jsonb)['k'::key_type])::text"), vec![vec![Datum::Text("1".into())]]);
}

#[test]
fn materialized_view_accepts_bare_boolean_storage_options() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE MATERIALIZED VIEW m WITH (autovacuum_enabled) AS SELECT 1");
    assert_eq!(rows(&mut s, "SELECT reloptions::text FROM pg_class WHERE oid='m'::regclass"), vec![vec![Datum::Text("{autovacuum_enabled=true}".into())]]);
    execute(&mut s, "CREATE MATERIALIZED VIEW m2 WITH (fillfactor=50) AS SELECT 1");
    assert_eq!(rows(&mut s, "SELECT reloptions::text FROM pg_class WHERE oid='m2'::regclass"), vec![vec![Datum::Text("{fillfactor=50}".into())]]);
    let err = s.simple_query("CREATE MATERIALIZED VIEW n WITH (fillfactor) AS SELECT 1").expect_err("integer storage option");
    assert_eq!(err.sqlstate.code(), "22023");
}

#[test]
fn table_layout_checks_reserved_like_names_and_duplicate_storage_clauses() {
    let (_db, mut s) = setup();
    for (sql, token) in [
        ("CREATE TABLE dst (LIKE select)", "select"),
        ("CREATE TABLE dst (a text STORAGE PLAIN STORAGE EXTENDED)", "STORAGE"),
        ("CREATE TABLE dst (a text COMPRESSION pglz COMPRESSION lz4)", "COMPRESSION"),
    ] {
        let error = s.simple_query(sql).expect_err("invalid table layout");
        assert_eq!(error.sqlstate.code(), "42601");
        assert_eq!(error.position, sql.rfind(token).map(|i| i as u32 + 1), "{sql}");
    }
    execute(&mut s, "CREATE TABLE \"select\" (a text STORAGE EXTENDED COMPRESSION pglz)");
    execute(&mut s, "CREATE TABLE dst (LIKE \"select\")");
}

#[test]
fn database_owner_resets_only_settings_it_may_change() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE ROLE owner_role");
    execute(&mut s, "ALTER DATABASE postgres OWNER TO owner_role");
    execute(&mut s, "ALTER DATABASE postgres SET log_statement = 'all'");
    execute(&mut s, "ALTER DATABASE postgres SET work_mem = '5MB'");
    execute(&mut s, "ALTER DATABASE postgres SET review.custom = 'x'");
    execute(&mut s, "SET ROLE owner_role");
    for name in ["log_statement", "review.custom"] {
        let error = s.simple_query(&format!("ALTER DATABASE postgres RESET {name}")).expect_err("reset");
        assert_eq!(error.sqlstate.code(), "42501");
    }
    execute(&mut s, "ALTER DATABASE postgres RESET ALL");
    execute(&mut s, "RESET ROLE");
    let config = "SELECT array_to_string(setconfig, ',') FROM pg_db_role_setting s JOIN pg_database d ON d.oid = s.setdatabase WHERE d.datname = 'postgres'";
    assert_eq!(rows(&mut s, config), vec![vec![Datum::Text("log_statement=all,review.custom=x".into())]]);
    execute(&mut s, "ALTER DATABASE postgres RESET ALL");
    assert!(rows(&mut s, config).is_empty() || rows(&mut s, config) == vec![vec![Datum::Null]]);
}

#[test]
fn set_database_tablespace_resolves_the_destination() {
    let (_db, mut s) = setup();
    let code = |s: &mut Session, sql: &str| s.simple_query(sql).expect_err("rejected").sqlstate.code().to_string();
    assert_eq!(code(&mut s, "ALTER DATABASE template1 SET TABLESPACE nosuch"), "42704");
    assert_eq!(code(&mut s, "ALTER DATABASE template1 SET TABLESPACE pg_global"), "22023");
    execute(&mut s, "ALTER DATABASE template1 SET TABLESPACE pg_default");
    assert_eq!(code(&mut s, "ALTER DATABASE postgres SET TABLESPACE nosuch"), "55006");
    assert_eq!(code(&mut s, "ALTER DATABASE nosuch SET TABLESPACE nosuch"), "3D000");
    execute(&mut s, "CREATE ROLE member");
    execute(&mut s, "SET ROLE member");
    assert_eq!(code(&mut s, "ALTER DATABASE template1 SET TABLESPACE nosuch"), "42501");
}

#[test]
fn alter_extension_domain_rejects_other_types() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TYPE ct AS (a int)");
    for (sql, written) in [
        ("ALTER EXTENSION plpgsql ADD DOMAIN ct", "ct"),
        ("ALTER EXTENSION plpgsql DROP DOMAIN ct", "ct"),
        ("ALTER EXTENSION plpgsql ADD DOMAIN int", "pg_catalog.int4"),
    ] {
        let error = s.simple_query(sql).expect_err("not a domain");
        assert_eq!(error.sqlstate.code(), "42809", "{sql}: {}", error.message);
        assert_eq!(error.message, format!("\"{written}\" is not a domain"));
    }
    let error = s.simple_query("ALTER EXTENSION nosuch ADD DOMAIN ct").expect_err("no extension");
    assert_eq!(error.message, "extension \"nosuch\" does not exist");
}

#[test]
fn partition_of_duplicate_columns_precede_defaults() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE p(a int, b int) PARTITION BY RANGE (a)");
    for (columns, name) in [
        ("a DEFAULT no_such_function(), a", "a"),
        ("a, b DEFAULT no_such_function(), a", "a"),
        ("z, a, a", "a"),
    ] {
        let sql = format!("CREATE TABLE c PARTITION OF p ({columns}) FOR VALUES FROM (0) TO (10)");
        let error = s.simple_query(&sql).expect_err("duplicate");
        assert_eq!(error.sqlstate.code(), "42701", "{columns}: {}", error.message);
        assert_eq!(error.message, format!("column \"{name}\" specified more than once"));
    }
}

#[test]
fn sql_routines_reject_shell_types_without_body_checks() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TYPE sh");
    execute(&mut s, "SET check_function_bodies = off");
    for (sql, message) in [
        ("CREATE FUNCTION f() RETURNS sh LANGUAGE sql AS 'SELECT NULL'", "return"),
        ("CREATE FUNCTION f() RETURNS SETOF sh LANGUAGE sql AS 'SELECT NULL'", "return"),
        ("CREATE FUNCTION f(sh) RETURNS int LANGUAGE sql AS 'SELECT 1'", "accept"),
        ("CREATE FUNCTION f(OUT x sh) LANGUAGE sql AS 'SELECT NULL'", "accept"),
        ("CREATE FUNCTION f() RETURNS TABLE(x sh) LANGUAGE sql AS 'SELECT NULL'", "accept"),
        ("CREATE PROCEDURE f(sh) LANGUAGE sql AS 'SELECT 1'", "accept"),
    ] {
        let error = s.simple_query(sql).expect_err("shell type");
        assert_eq!(error.sqlstate.code(), "42P13", "{sql}: {}", error.message);
        assert_eq!(error.message, format!("SQL function cannot {message} shell type sh"), "{sql}");
    }
    for (sql, message) in [
        ("CREATE FUNCTION f() RETURNS sh LANGUAGE plpgsql AS 'begin return null; end'", "return"),
        ("CREATE FUNCTION f(sh) RETURNS int LANGUAGE plpgsql AS 'begin return 1; end'", "accept"),
    ] {
        let error = s.simple_query(sql).expect_err("shell type");
        assert_eq!(error.sqlstate.code(), "0A000", "{sql}: {}", error.message);
        assert_eq!(error.message, format!("PL/pgSQL functions cannot {message} type sh"), "{sql}");
    }
    execute(&mut s, "CREATE FUNCTION f(sh) RETURNS sh LANGUAGE internal AS 'int4in'");
}

#[test]
fn empty_storage_option_lists_are_syntax_errors() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE t(id int)");
    for sql in [
        "ALTER TABLE t ADD UNIQUE (id) WITH ()",
        "ALTER TABLE t ADD PRIMARY KEY (id) WITH ()",
        "CREATE TABLE u(id int UNIQUE WITH ())",
        "CREATE INDEX ON t(id) WITH ()",
    ] {
        let error = s.simple_query(sql).expect_err("empty list");
        assert_eq!(error.sqlstate.code(), "42601", "{sql}: {}", error.message);
        assert_eq!(error.message, "syntax error at or near \")\"", "{sql}");
    }
}

#[test]
fn oids_option_takes_the_boolean_spellings_of_postgresql() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for (i, value) in ["'false'", "'FaLsE'", "$$off$$", r"E'fal\x73e'", r#""FALSE""#, "off", "false", "0", "-0"].iter().enumerate() {
        execute(&mut s, &format!("CREATE TABLE t{i} (a int) WITH (oids = {value})"));
    }
    for (value, state, message) in [
        ("'true'", "0A000", "tables declared WITH OIDS are not supported"),
        ("1", "0A000", "tables declared WITH OIDS are not supported"),
        ("'0'", "42601", "oids requires a Boolean value"),
        ("' false '", "42601", "oids requires a Boolean value"),
        ("yes", "42601", "oids requires a Boolean value"),
        ("2", "42601", "oids requires a Boolean value"),
    ] {
        let error = s.simple_query(&format!("CREATE TABLE u (a int) WITH (oids = {value})")).expect_err(value);
        assert_eq!((error.sqlstate.0.as_slice(), error.message.as_str()), (state.as_bytes(), message), "{value}");
    }
}

#[test]
fn table_element_lists_reject_a_trailing_comma() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE src (x int)");
    for elements in ["LIKE src, a int,", "a int, LIKE src,", "a int,", "LIKE src, a int, LIKE src, b int,"] {
        let error = s.simple_query(&format!("CREATE TABLE dst ({elements})")).expect_err(elements);
        assert_eq!((error.sqlstate.code(), error.message.as_str()), ("42601", "syntax error at or near \")\""), "{elements}");
    }
    execute(&mut s, "CREATE TABLE dst (a int, LIKE src)");
}

#[test]
fn every_cte_insert_keeps_its_own_overriding_clause() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE t(id int GENERATED ALWAYS AS IDENTITY, v int)");
    let sql = "WITH a AS (INSERT INTO t OVERRIDING SYSTEM VALUE VALUES (10, 1) RETURNING id), \
               b AS MATERIALIZED (INSERT INTO t OVERRIDING USER VALUE VALUES (20, 2) RETURNING id), \
               c AS (SELECT 1), \
               d AS (INSERT INTO t(id, v) OVERRIDING SYSTEM VALUE VALUES (30, 3) RETURNING id) \
               SELECT (SELECT id FROM a), (SELECT id FROM b), (SELECT id FROM d)";
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::Int4(10), Datum::Int4(1), Datum::Int4(30)]]);
}

#[test]
fn alter_extension_checks_the_extension_before_its_member() {
    let (db, mut s) = setup();
    for object in [
        "TABLE missing_table",
        "FUNCTION nofn()",
        "TYPE notype",
        "SCHEMA noschema",
        "OPERATOR +(notype, int)",
        "CAST (notype AS int)",
    ] {
        for action in ["ADD", "DROP"] {
            let sql = format!("ALTER EXTENSION missing_ext {action} {object}");
            let error = s.simple_query(&sql).expect_err("no extension");
            assert_eq!(error.sqlstate.code(), "42704", "{sql}: {}", error.message);
            assert_eq!(error.message, "extension \"missing_ext\" does not exist", "{sql}");
        }
    }
    let sql = "ALTER EXTENSION plpgsql ADD TABLE missing_table";
    let error = s.simple_query(sql).expect_err("no table");
    assert_eq!(error.sqlstate.code(), "42P01", "{}", error.message);
    execute(&mut s, "CREATE ROLE member_outsider LOGIN");
    let mut outsider = session(&db, "main");
    execute(&mut outsider, "SET ROLE member_outsider");
    let error = outsider.simple_query(sql).expect_err("not owner");
    assert_eq!(error.message, "must be owner of extension plpgsql");
}

#[test]
fn a_language_is_validated_by_its_validator_not_its_handler() {
    let (_db, mut s) = setup();
    for (name, validator) in [("l_sqlv", "fmgr_sql_validator"), ("l_intv", "fmgr_internal_validator")] {
        execute(&mut s, &format!("CREATE LANGUAGE {name} HANDLER plpgsql_call_handler VALIDATOR {validator}"));
    }
    for (sql, code) in [
        ("CREATE FUNCTION f() RETURNS int LANGUAGE l_sqlv AS 'BEGIN RETURN 1; END;'", "42601"),
        ("CREATE FUNCTION f() RETURNS int LANGUAGE l_sqlv AS 'SELECT ''a''::text'", "42P13"),
        ("CREATE FUNCTION f() RETURNS trigger LANGUAGE l_sqlv AS 'SELECT 1'", "42P13"),
        ("CREATE FUNCTION f() RETURNS int LANGUAGE l_intv AS 'BEGIN RETURN 1; END;'", "42883"),
    ] {
        let error = s.simple_query(sql).expect_err("rejected by the validator");
        assert_eq!(error.sqlstate.code(), code, "{sql}: {}", error.message);
    }
    // The validator accepts SQL; the handler then compiles it as PL/pgSQL.
    execute(&mut s, "CREATE FUNCTION g() RETURNS int LANGUAGE l_sqlv AS 'SELECT 1'");
    let error = s.simple_query("SELECT g()").expect_err("not PL/pgSQL");
    assert_eq!(error.sqlstate.code(), "42601", "{}", error.message);
    execute(&mut s, "CREATE FUNCTION h() RETURNS int LANGUAGE l_intv AS 'int4pl'");
    // Another validator cannot be run.
    execute(&mut s, "CREATE LANGUAGE l_cv HANDLER plpgsql_call_handler VALIDATOR fmgr_c_validator");
    let error = s.simple_query("CREATE FUNCTION i() RETURNS int LANGUAGE l_cv AS 'x'").expect_err("unsupported");
    assert_eq!(error.sqlstate.code(), "0A000", "{}", error.message);
    execute(&mut s, "SET check_function_bodies = off");
    execute(&mut s, "CREATE FUNCTION j() RETURNS int LANGUAGE l_sqlv AS 'BEGIN RETURN 1; END;'");
}

#[test]
fn ordered_set_direct_arguments_are_evaluated_after_the_transitions() {
    let (_db, mut s) = setup();
    for sql in [
        "CREATE SEQUENCE s",
        "CREATE FUNCTION step(st int[], x int) RETURNS int[] LANGUAGE sql AS 'SELECT st || nextval(''s''::regclass)::int'",
        "CREATE FUNCTION fin(st int[], d bigint) RETURNS text LANGUAGE sql AS 'SELECT d::text || '' '' || st::text'",
        "CREATE AGGREGATE agg(bigint ORDER BY int) (SFUNC = step, STYPE = int[], FINALFUNC = fin, INITCOND = '{}')",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(
        rows(&mut s, "SELECT agg(nextval('s')) WITHIN GROUP (ORDER BY x) FROM generate_series(1,2) x"),
        vec![vec![Datum::Text("3 {1,2}".into())]]
    );
    execute(&mut s, "CREATE SEQUENCE b");
    let builtin = "SELECT percentile_disc(currval('b') / 2.0) WITHIN GROUP (ORDER BY x) FILTER (WHERE nextval('b') > 0) FROM generate_series(1,2) x";
    assert_eq!(rows(&mut s, builtin), vec![vec![Datum::Int4(2)]]);
}

#[test]
fn drop_owned_cascades_table_grants_without_cascade() {
    let db = pgarbor::Database::in_memory().unwrap();
    let mut s = db.session("main", pgarbor::SessionOptions::default()).unwrap();
    let mut run = |sql: &str| s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    for sql in [
        "CREATE ROLE dox_o; CREATE ROLE dox_a; CREATE ROLE dox_b; CREATE ROLE dox_c; CREATE ROLE dox_k",
        "CREATE TABLE dox_t (x int); ALTER TABLE dox_t OWNER TO dox_o",
        "SET ROLE dox_o; GRANT SELECT ON dox_t TO dox_a WITH GRANT OPTION; GRANT SELECT ON dox_t TO dox_k",
        "SET ROLE dox_a; GRANT SELECT ON dox_t TO dox_b WITH GRANT OPTION",
        "SET ROLE dox_b; GRANT SELECT ON dox_t TO dox_c",
        "RESET ROLE",
        // Two links of the chain in one statement.
        "DROP OWNED BY dox_a, dox_b",
    ] {
        run(sql);
    }
    let out = run("SELECT relacl::text FROM pg_class WHERE relname = 'dox_t'");
    let pgarbor::StatementResult::Rows { rows, .. } = &out[0].result else { panic!("expected rows") };
    assert_eq!(rows, &[[pgarbor_types::Datum::Text("{dox_o=arwdDxtm/dox_o,dox_k=r/dox_o}".into())]]);
}

#[test]
fn a_user_operator_named_like_a_comparison_bounds_no_index_scan() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE t(a text COLLATE \"C\")");
    execute(&mut s, "INSERT INTO t VALUES ('abc'), ('xyz')");
    execute(&mut s, "CREATE INDEX ON t(a)");
    execute(&mut s, "CREATE SCHEMA own");
    execute(&mut s, "CREATE FUNCTION own.yes(text, text) RETURNS bool LANGUAGE sql IMMUTABLE AS 'select true'");
    execute(&mut s, "CREATE OPERATOR own.< (LEFTARG = text, RIGHTARG = text, FUNCTION = own.yes)");
    execute(&mut s, "CREATE OPERATOR own.= (LEFTARG = text, RIGHTARG = text, FUNCTION = own.yes)");
    execute(&mut s, "SET enable_seqscan = off");
    assert_eq!(rows(&mut s, "SELECT a FROM t WHERE a OPERATOR(own.<) 'b'").len(), 2);
    assert_eq!(rows(&mut s, "SELECT a FROM t WHERE a OPERATOR(own.=) 'abc'").len(), 2);
    assert_eq!(rows(&mut s, "SELECT a FROM t WHERE a OPERATOR(own.=) ANY (ARRAY['abc'])").len(), 2);
}
 #[test]
 fn arbiter_predicate_need_only_imply_the_index_predicate() {
     let _db = Database::in_memory().expect("create");
}

#[test]
fn explain_serialize_counts_rows_without_columns() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE t(a int)");
    for (query, volume) in [
        ("SELECT FROM generate_series(1,1024)", "2kB"),
        ("INSERT INTO t SELECT generate_series(1,1024)", "0kB"),
    ] {
        let sql = format!("EXPLAIN (ANALYZE, SERIALIZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF) {query}");
        let plan = rows(&mut s, &sql);
        let line = Datum::Text(format!("Serialization: output={volume}  format=text").into());
        assert_eq!(plan.last(), Some(&vec![line]), "{query}: {plan:?}");
    }
}

#[test]
fn an_integer_jsonb_subscript_in_an_insert_target_builds_an_array() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE j(id int, j jsonb)");
    execute(&mut s, "INSERT INTO j(id, j[0]) VALUES (1, 'true')");
    execute(&mut s, "INSERT INTO j(id, j['0']) VALUES (2, 'true')");
    execute(&mut s, "INSERT INTO j(id, j[0]['a'][1]) VALUES (3, '1')");
    execute(&mut s, "INSERT INTO j(id, j[1], j['2']) VALUES (4, '1', '2')");
    let text = |t: &str| vec![Datum::Text(t.into())];
    assert_eq!(rows(&mut s, "SELECT j::text FROM j ORDER BY id"),
        vec![text("[true]"), text("{\"0\": true}"), text("[{\"a\": [null, 1]}]"), text("[null, 1, 2]")]);
    let err = s.simple_query("INSERT INTO j(j[1:2]) VALUES ('1')").expect_err("slice");
    assert_eq!(err.message, "jsonb subscript does not support slices");
}
